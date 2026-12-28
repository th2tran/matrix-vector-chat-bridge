mod emoji;
mod media;
mod origins;
mod protocol;

use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{Cursor, ErrorKind, Write},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use matrix_sdk::{
    Client as MatrixClient, Room,
    authentication::matrix::MatrixSession,
    config::SyncSettings,
    ruma::{
        EventId, OwnedEventId, OwnedRoomId, TransactionId,
        events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent,
            relation::Reply as MatrixReply,
            room::{
                MediaSource,
                message::{
                    FormattedBody, MessageFormat, MessageType, OriginalSyncRoomMessageEvent,
                    Relation, RoomMessageEventContent, sanitize::remove_plain_reply_fallback,
                },
            },
        },
    },
};
use nostr_sdk::prelude::{Keys, ToBech32};
use origins::{BridgeOrigins, EventOrigin};
use protocol::{Attachment, Command, Event, Mapping, PREFIX};
use ruma_html::{Html, NodeData};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command as ProcessCommand,
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
};
use tracing::{error, info, warn};
use tracing_subscriber::fmt::writer::MakeWriterExt;

struct Routes {
    to_vector: HashMap<OwnedRoomId, (String, String)>,
    to_matrix: HashMap<String, OwnedRoomId>,
}

fn sequence_attachment(
    order: &mut HashMap<(String, String), oneshot::Receiver<()>>,
    channel: &str,
    event: &str,
    part: usize,
    count: usize,
) -> Result<(Option<oneshot::Receiver<()>>, oneshot::Sender<()>)> {
    if count == 0 || part >= count {
        bail!("Vector worker sent invalid attachment part information");
    }
    let key = (channel.to_owned(), event.to_owned());
    let previous = order.remove(&key);
    if part > 0 && previous.is_none() {
        bail!("Vector worker sent attachment parts out of order");
    }
    let (finished, next) = oneshot::channel();
    if part + 1 < count {
        order.insert(key, next);
    }
    Ok((previous, finished))
}

fn matrix_custom_emoji(formatted: Option<&FormattedBody>) -> HashSet<String> {
    let Some(formatted) = formatted.filter(|body| body.format == MessageFormat::Html) else {
        return HashSet::new();
    };
    let html = Html::parse(&formatted.body);
    let mut nodes: Vec<_> = html.children().map(|node| (node, false)).collect();
    let mut custom = HashSet::new();
    while let Some((node, mut protected)) = nodes.pop() {
        match node.data() {
            NodeData::Element(element) => {
                let tag = element.name.local.as_ref();
                protected |= matches!(tag, "code" | "pre" | "a");
                if tag == "img" {
                    for attr in element.attrs.borrow().iter() {
                        if attr.name.local.as_ref() == "alt" {
                            if let Some(name) = attr
                                .value
                                .strip_prefix(':')
                                .and_then(|value| value.strip_suffix(':'))
                            {
                                custom.insert(name.to_owned());
                            }
                        }
                    }
                }
            }
            NodeData::Text(text) if protected => {
                let text = text.borrow();
                let mut remaining = text.as_ref();
                while let Some((_, rest)) = remaining.split_once(':') {
                    let Some((name, rest)) = rest.split_once(':') else {
                        break;
                    };
                    if !name.is_empty() {
                        custom.insert(name.to_owned());
                    }
                    remaining = rest;
                }
            }
            _ => {}
        }
        nodes.extend(node.children().map(|child| (child, protected)));
    }
    custom
}

fn matrix_reply_target(content: &RoomMessageEventContent) -> Option<&EventId> {
    match content.relates_to.as_ref()? {
        Relation::Reply(reply) => Some(&reply.in_reply_to.event_id),
        Relation::Thread(thread) => Some(
            thread
                .in_reply_to
                .as_ref()
                .filter(|_| !thread.is_falling_back)
                .map_or(thread.event_id.as_ref(), |reply| reply.event_id.as_ref()),
        ),
        _ => None,
    }
}

fn quoted_message(quote: &str, body: &str) -> String {
    let lines = quote
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{lines}\n\n{body}")
}

fn matrix_message(body: String, target: Option<OwnedEventId>) -> RoomMessageEventContent {
    let mut content = RoomMessageEventContent::text_plain(body);
    if let Some(target) = target {
        content.relates_to = Some(Relation::Reply(MatrixReply::with_event_id(target)));
    }
    content
}

async fn wait_for_link<F>(mut lookup: F, timeout: Duration) -> Result<Option<String>>
where
    F: FnMut() -> Result<Option<String>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(link) = lookup()? {
            return Ok(Some(link));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        tokio::time::sleep_until((now + Duration::from_millis(200)).min(deadline)).await;
    }
}

const REPLY_LINK_WAIT: Duration = Duration::from_secs(30);

async fn matrix_quote(room: &Room, event_id: &EventId) -> Option<String> {
    let fetched = tokio::time::timeout(
        Duration::from_secs(10),
        room.load_or_fetch_event(event_id, None),
    )
    .await;
    let event = match fetched {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => {
            warn!("Cannot fetch Matrix reply target {event_id}: {error}");
            return None;
        }
        Err(_) => {
            warn!("Timed out fetching Matrix reply target {event_id}");
            return None;
        }
    };
    let event = match event.raw().deserialize() {
        Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Original(event),
        ))) => event,
        Ok(_) => return None,
        Err(error) => {
            warn!("Cannot read Matrix reply target {event_id}: {error}");
            return None;
        }
    };
    let is_reply = matrix_reply_target(&event.content).is_some();
    if let MessageType::Text(text) = event.content.msgtype {
        let body = if is_reply {
            remove_plain_reply_fallback(&text.body)
        } else {
            &text.body
        };
        let body = emoji::convert_shortcodes(body, &matrix_custom_emoji(text.formatted.as_ref()));
        Some(format!("{}: {body}", event.sender))
    } else {
        None
    }
}

async fn forward_vector_message(
    client: MatrixClient,
    origins: Arc<BridgeOrigins>,
    room_id: OwnedRoomId,
    channel_id: String,
    vector_event_id: String,
    reply_to: Option<String>,
    reply_quote: Option<String>,
    sender: String,
    text: String,
    attachment: Option<Attachment>,
    part: usize,
    max_attachment_size: usize,
) -> Result<()> {
    if vector_event_id.is_empty() {
        bail!("Vector message in channel {channel_id} has no event ID");
    }
    let Some(room) = client.get_room(&room_id) else {
        warn!("Bot is not currently joined to Matrix room {room_id}");
        return Ok(());
    };
    let mut body = if text.is_empty() {
        format!("[{sender}]")
    } else {
        format!("[{sender}]: {text}")
    };
    let target: Option<OwnedEventId> = if let Some(parent) = reply_to {
        match wait_for_link(
            || origins.linked_matrix(room_id.as_str(), &channel_id, &parent),
            REPLY_LINK_WAIT,
        )
        .await?
        {
            Some(id) => Some(
                id.as_str()
                    .try_into()
                    .context("invalid Matrix event ID in message journal")?,
            ),
            None => {
                warn!(
                    "No bridged Matrix message found for Vector reply target {parent} in channel {channel_id}; forwarding without a native reply"
                );
                if let Some(quote) = reply_quote {
                    body = quoted_message(&quote, &body);
                }
                None
            }
        }
    } else {
        None
    };
    if origins
        .linked_part(room_id.as_str(), &channel_id, &vector_event_id, part)?
        .is_some()
    {
        warn!("Ignoring duplicate Vector message {vector_event_id} in channel {channel_id}");
        return Ok(());
    }
    let mut content = match attachment {
        Some(attachment) => {
            let result = if let Ok(bytes) = attachment.decode(max_attachment_size) {
                let mime = attachment
                    .mime_type
                    .parse()
                    .unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM);
                let size = bytes.len();
                let mut reader = Cursor::new(bytes);
                match tokio::time::timeout(Duration::from_secs(180), async {
                    client.upload_encrypted_file(&mut reader).await
                })
                .await
                {
                    Ok(Ok(file)) => media::matrix_media_content(
                        attachment.name.clone(),
                        &mime,
                        size,
                        body.clone(),
                        MediaSource::Encrypted(Box::new(file)),
                    ),
                    Ok(Err(error)) => Err(error.into()),
                    Err(_) => Err(anyhow::anyhow!("Matrix attachment upload timed out")),
                }
            } else {
                Err(anyhow::anyhow!(
                    "attachment was unavailable or exceeded the size limit"
                ))
            };
            match result {
                Ok(content) => content,
                Err(error) => {
                    warn!(
                        "Cannot upload Vector attachment {} to Matrix: {error:#}",
                        attachment.name
                    );
                    RoomMessageEventContent::text_plain(attachment.unavailable_notice(&body))
                }
            }
        }
        None => matrix_message(body, None),
    };
    if let Some(target) = target {
        content.relates_to = Some(Relation::Reply(MatrixReply::with_event_id(target)));
    }
    let _send_guard = origins.send_lock.lock().await;
    if origins
        .linked_part(room_id.as_str(), &channel_id, &vector_event_id, part)?
        .is_some()
    {
        warn!("Ignoring duplicate Vector message {vector_event_id} in channel {channel_id}");
        return Ok(());
    }
    let transaction_id = TransactionId::new();
    origins.record_pending(room_id.as_str(), transaction_id.as_str())?;
    let outcome = room
        .send(content)
        .with_transaction_id(transaction_id.clone())
        .await
        .map(|result| result.response.event_id);
    match outcome {
        Ok(event_id) => {
            if part == 0 {
                origins.record_matrix_send(
                    room_id.as_str(),
                    &channel_id,
                    transaction_id.as_str(),
                    event_id.as_str(),
                    &vector_event_id,
                )?;
            } else {
                origins.record_matrix_part(
                    room_id.as_str(),
                    &channel_id,
                    transaction_id.as_str(),
                    event_id.as_str(),
                    &vector_event_id,
                    part,
                )?;
            }
        }
        Err(error) => {
            error!("Failed to send to Matrix room {room_id}; delivery is uncertain: {error}")
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct StoredMatrixSession {
    homeserver: String,
    username: String,
    session: MatrixSession,
}

fn load_matrix_session(
    path: &Path,
    homeserver: &str,
    username: &str,
) -> Result<Option<MatrixSession>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let saved: StoredMatrixSession = serde_json::from_slice(&data)
        .with_context(|| format!("invalid Matrix session file {}", path.display()))?;
    if saved.homeserver != homeserver || saved.username != username {
        bail!(
            "Matrix session in {} belongs to a different configured homeserver or username; use the matching configuration and store",
            path.display()
        );
    }
    Ok(Some(saved.session))
}

fn save_matrix_session(path: &Path, session: &StoredMatrixSession) -> Result<()> {
    let data = serde_json::to_vec(session).context("failed to serialize Matrix session")?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to create Matrix session file {}", path.display()))?;
    file.write_all(&data)
        .and_then(|_| file.sync_all())
        .with_context(|| format!("failed to save Matrix session file {}", path.display()))?;
    Ok(())
}

async fn authenticate_matrix(
    client: &MatrixClient,
    session_path: &Path,
    username: &str,
    password: &str,
) -> Result<()> {
    let homeserver = client.homeserver().to_string();
    if let Some(session) = load_matrix_session(session_path, &homeserver, username)? {
        client
            .restore_session(session)
            .await
            .context("failed to restore the saved Matrix session")?;
        info!("Restored saved Matrix session");
    } else {
        client
            .matrix_auth()
            .login_username(username, password)
            .initial_device_display_name("Matrix-Vector Bridge")
            .await
            .context("Matrix login failed; an existing store without a saved session may belong to a different device")?;
        let session = client
            .matrix_auth()
            .session()
            .context("Matrix login did not provide a session")?;
        save_matrix_session(
            session_path,
            &StoredMatrixSession {
                homeserver,
                username: username.to_owned(),
                session,
            },
        )?;
        info!("Saved new Matrix session");
    }
    Ok(())
}

fn parse_routes(value: &str) -> Result<Routes> {
    let mappings: Vec<Mapping> =
        serde_json::from_str(value).context("mapping file must contain a JSON array")?;
    if mappings.is_empty() {
        bail!("mapping file must contain at least one mapping");
    }

    let mut routes = Routes {
        to_vector: HashMap::new(),
        to_matrix: HashMap::new(),
    };
    for mapping in mappings {
        let room: OwnedRoomId = mapping
            .matrix_room
            .as_str()
            .try_into()
            .context("invalid Matrix room ID in mapping file")?;
        for id in [&mapping.community_id, &mapping.channel_id] {
            if id.len() != 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                bail!(
                    "Vector community and channel IDs must be 64 lowercase hexadecimal characters"
                );
            }
        }
        if routes
            .to_vector
            .insert(
                room.clone(),
                (mapping.community_id, mapping.channel_id.clone()),
            )
            .is_some()
        {
            bail!("a Matrix room is mapped more than once");
        }
        if routes.to_matrix.insert(mapping.channel_id, room).is_some() {
            bail!("a Vector channel is mapped more than once");
        }
    }
    Ok(routes)
}

fn load_routes(path: &Path) -> Result<(String, Routes)> {
    let mappings = fs::read_to_string(path)
        .with_context(|| format!("failed to read mapping file {}", path.display()))?;
    let routes = parse_routes(&mappings)
        .with_context(|| format!("invalid mapping file {}", path.display()))?;
    Ok((mappings, routes))
}

fn rotate_log_generations() -> std::io::Result<()> {
    const BACKUP_COUNT: u32 = 10;
    let log_path = Path::new("./data/bridge.log");
    let backup = |generation: u32| format!("./data/bridge.log.{generation}");

    let oldest_name = backup(BACKUP_COUNT);
    let oldest = Path::new(&oldest_name);
    if oldest.exists() {
        fs::remove_file(oldest)?;
    }
    for generation in (1..BACKUP_COUNT).rev() {
        let older_name = backup(generation);
        let newer_name = backup(generation + 1);
        let older = Path::new(&older_name);
        let newer = Path::new(&newer_name);
        if older.exists() {
            if newer.exists() {
                fs::remove_file(newer)?;
            }
            fs::rename(older, newer)?;
        }
    }
    if log_path.exists() {
        let latest_backup_name = backup(1);
        fs::rename(log_path, latest_backup_name)?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    dotenvy::dotenv().ok();
    if let Err(error) = fs::create_dir_all("./data") {
        eprintln!("failed to create data directory: {error}");
        return std::process::ExitCode::FAILURE;
    }
    if let Err(error) = rotate_log_generations() {
        eprintln!("failed to rotate bridge log: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let file_appender = tracing_appender::rolling::never("./data", "bridge.log");
    let (log_writer, _log_guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::fmt()
        .with_writer(log_writer.and(std::io::stderr))
        .with_ansi(false)
        .init();

    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            error!("{error:?}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let max_attachment_size = protocol::read_max_attachment_size()?;
    let homeserver = env::var("MATRIX_HOMESERVER").context("MATRIX_HOMESERVER missing")?;
    let username = env::var("MATRIX_USERNAME").context("MATRIX_USERNAME missing")?;
    let password = env::var("MATRIX_PASSWORD").context("MATRIX_PASSWORD missing")?;
    let store_path = env::var("MATRIX_STORE_PATH").unwrap_or_else(|_| "./matrix_store".into());
    let mapping_path =
        env::var_os("BRIDGE_MAPPINGS_FILE").unwrap_or_else(|| "./bridge-mappings.json".into());
    let (mappings, routes) = load_routes(Path::new(&mapping_path))?;
    let routes = Arc::new(routes);
    let nostr_keys = Keys::parse(&env::var("NOSTR_NSEC").context("NOSTR_NSEC missing")?)?;

    let matrix_client = MatrixClient::builder()
        .homeserver_url(&homeserver)
        .sqlite_store(&store_path, None)
        .build()
        .await?;
    authenticate_matrix(
        &matrix_client,
        &Path::new(&store_path).join(".matrix-session.json"),
        &username,
        &password,
    )
    .await?;
    let own_matrix_id = matrix_client
        .user_id()
        .context("Failed to get Matrix user_id")?
        .to_owned();
    let origins = Arc::new(BridgeOrigins::open(
        &Path::new(&store_path).join(".bridge-origins.sqlite3"),
    )?);
    let initial_sync = matrix_client.sync_once(SyncSettings::default()).await?;

    let worker_path = env::current_exe()?
        .parent()
        .context("bridge executable has no parent directory")?
        .join(format!("vector-bridge-worker{}", env::consts::EXE_SUFFIX));
    let mut worker = ProcessCommand::new(worker_path)
        .env("BRIDGE_MAPPINGS", &mappings)
        .env("NOSTR_NSEC", nostr_keys.secret_key().to_bech32()?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to start Vector worker")?;
    let mut stdin = worker
        .stdin
        .take()
        .context("Vector worker stdin unavailable")?;
    let stdout = worker
        .stdout
        .take()
        .context("Vector worker stdout unavailable")?;
    let stderr = worker
        .stderr
        .take()
        .context("Vector worker stderr unavailable")?;
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            error!(target: "vector_worker", "{line}");
        }
    });
    let (tx, mut rx) = mpsc::channel::<Command>(2);
    let mut writer = tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            let line = serde_json::to_string(&command)?;
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
        }
        bail!("Vector command queue closed")
    });

    let receiver_routes = routes.clone();
    let matrix_sender = matrix_client.clone();
    let sender_origins = origins.clone();
    let vector_transfers = Arc::new(Semaphore::new(2));
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut ready_tx = Some(ready_tx);
        let mut forwarding = JoinSet::new();
        let mut attachment_order: HashMap<(String, String), oneshot::Receiver<()>> = HashMap::new();
        loop {
            let line = tokio::select! {
                line = lines.next_line() => match line? {
                    Some(line) => line,
                    None => bail!("Vector worker output closed"),
                },
                Some(result) = forwarding.join_next(), if !forwarding.is_empty() => {
                    result.context("Vector-to-Matrix forwarding task failed")??;
                    continue;
                }
            };
            let Some(payload) = line.strip_prefix(PREFIX) else {
                continue;
            };
            match serde_json::from_str(payload).context("invalid Vector worker event")? {
                Event::Ready => {
                    if let Some(ready) = ready_tx.take() {
                        let _ = ready.send(());
                    }
                }
                Event::Message {
                    channel_id,
                    vector_event_id,
                    reply_to,
                    reply_quote,
                    sender,
                    text,
                    attachment,
                    part,
                    part_count,
                } => {
                    if let Some(room_id) = receiver_routes.to_matrix.get(&channel_id) {
                        let (previous, finished) = sequence_attachment(
                            &mut attachment_order,
                            &channel_id,
                            &vector_event_id,
                            part,
                            part_count,
                        )?;
                        let permit = if attachment.is_some() {
                            Some(
                                vector_transfers
                                    .clone()
                                    .acquire_owned()
                                    .await
                                    .context("Vector transfer semaphore closed")?,
                            )
                        } else {
                            None
                        };
                        let task = forward_vector_message(
                            matrix_sender.clone(),
                            sender_origins.clone(),
                            room_id.clone(),
                            channel_id,
                            vector_event_id,
                            reply_to,
                            reply_quote,
                            sender,
                            text,
                            attachment,
                            part,
                            max_attachment_size,
                        );
                        forwarding.spawn(async move {
                            let _permit = permit;
                            if let Some(previous) = previous {
                                previous
                                    .await
                                    .context("Previous attachment forwarding failed")?;
                            }
                            let result = task.await;
                            let _ = finished.send(());
                            result
                        });
                    } else {
                        warn!("Ignoring Vector message from unmapped channel {channel_id}");
                    }
                }
                Event::Sent {
                    channel_id,
                    matrix_event_id,
                    vector_event_id,
                } => {
                    let room_id = receiver_routes
                        .to_matrix
                        .get(&channel_id)
                        .context("Vector worker acknowledged an unmapped channel")?;
                    if vector_event_id.is_empty() {
                        bail!("Vector worker acknowledged an empty message ID");
                    }
                    sender_origins.record_link(
                        room_id.as_str(),
                        &channel_id,
                        &matrix_event_id,
                        &vector_event_id,
                    )?;
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(180), ready_rx)
        .await
        .context("timed out waiting for Vector subscriptions")?
        .context("Vector worker stopped before becoming ready")?;

    let handler_routes = routes.clone();
    let matrix_transfers = Arc::new(Semaphore::new(2));
    matrix_client.add_event_handler(move |ev: OriginalSyncRoomMessageEvent, room: Room| {
        let tx = tx.clone();
        let routes = handler_routes.clone();
        let own_id = own_matrix_id.clone();
        let origins = origins.clone();
        let client = room.client().clone();
        let matrix_transfers = matrix_transfers.clone();
        async move {
            tokio::spawn(async move {
            let reply_to = matrix_reply_target(&ev.content).map(ToOwned::to_owned);
            if let Some((community_id, channel_id)) = routes.to_vector.get(room.room_id()) {
                let attachment = media::matrix_attachment(&ev.content.msgtype);
                let (body, formatted) = match &ev.content.msgtype {
                    MessageType::Text(text) => (text.body.clone(), text.formatted.clone()),
                    _ => match &attachment {
                        Some(file) => (file.caption.clone().unwrap_or_default(), file.formatted.clone()),
                        None => return,
                    },
                };
                let origin = origins
                    .classify(
                        ev.sender == own_id,
                        room.room_id().as_str(),
                        ev.unsigned.transaction_id.as_deref().map(|id| id.as_str()),
                        ev.event_id.as_str(),
                    )
                    .await;
                match origin {
                    Ok(EventOrigin::Forward) => {}
                    Ok(EventOrigin::Bridge) => return,
                    Ok(EventOrigin::Uncertain) => {
                        warn!(
                            "Not forwarding Matrix event {} in {}: an earlier bridge send has an unresolved outcome",
                            ev.event_id,
                            room.room_id()
                        );
                        return;
                    }
                    Err(error) => {
                        error!("Failed to determine Matrix event origin: {error:#}");
                        return;
                    }
                }
                match origins.linked_vector(room.room_id().as_str(), channel_id, ev.event_id.as_str()) {
                    Ok(Some(_)) => {
                        warn!("Ignoring duplicate Matrix message {} in {}", ev.event_id, room.room_id());
                        return;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        error!("Failed to check Matrix message journal: {error:#}");
                        return;
                    }
                }
                let stripped = if reply_to.is_some() {
                    remove_plain_reply_fallback(&body)
                } else {
                    &body
                };
                let custom_emoji = matrix_custom_emoji(formatted.as_ref());
                let message = format!("[{}]: {}", ev.sender.localpart(), emoji::convert_shortcodes(stripped, &custom_emoji));
                let (reply_to, message) = if let Some(parent) = reply_to {
                    let link = wait_for_link(
                        || origins.linked_vector(room.room_id().as_str(), channel_id, parent.as_str()),
                        REPLY_LINK_WAIT,
                    ).await;
                    match link {
                        Ok(Some(link)) => (Some(link), message),
                        Ok(None) => {
                            warn!("No bridged Vector message found for Matrix reply target {parent} in {}; forwarding without a native reply", room.room_id());
                            let legacy_quote = &body[..body.len() - stripped.len()];
                            let fallback = if !legacy_quote.is_empty() {
                                format!("{}{message}", emoji::convert_shortcodes(legacy_quote, &custom_emoji))
                            } else if let Some(quote) = matrix_quote(&room, &parent).await {
                                quoted_message(&quote, &message)
                            } else {
                                message
                            };
                            (None, fallback)
                        }
                        Err(error) => {
                            error!("Failed to resolve Matrix reply target {parent}: {error:#}");
                            return;
                        }
                    }
                } else {
                    (None, message)
                };
                let _permit = if attachment.is_some() {
                    match matrix_transfers.acquire_owned().await {
                        Ok(permit) => Some(permit),
                        Err(error) => {
                            error!("Matrix attachment transfer unavailable: {error}");
                            return;
                        }
                    }
                } else { None };
                let attachment = if let Some(file) = attachment {
                    let extension = mime_guess::get_mime_extensions_str(&file.mime_type)
                        .and_then(|extensions| extensions.first()).copied();
                    let name = protocol::attachment_name(&file.name, extension);
                    let data = match media::download_matrix(&client, &file, max_attachment_size).await {
                        Ok(bytes) => Some(STANDARD.encode(bytes)),
                        Err(error) => {
                            warn!("Cannot download Matrix attachment {name}: {error:#}");
                            None
                        }
                    };
                    Some(Attachment { name, mime_type: file.mime_type, data })
                } else { None };
                let command = Command::Send {
                    community_id: community_id.clone(),
                    channel_id: channel_id.clone(),
                    matrix_event_id: ev.event_id.to_string(),
                    reply_to,
                    text: message,
                    attachment,
                };
                if let Err(e) = tx.send(command).await {
                    error!("Failed to queue Matrix-to-Vector message: {e}");
                }
            }
            });
        }
    });

    info!(
        "Bridge running with {} room mappings",
        routes.to_vector.len()
    );
    let sync = matrix_client.sync(SyncSettings::default().token(initial_sync.next_batch));
    tokio::select! {
        result = sync => result.context("Matrix sync stopped"),
        result = &mut reader => result.context("Vector reader task failed")?,
        result = &mut writer => result.context("Vector writer task failed")?,
        result = worker.wait() => bail!("Vector worker exited: {}", result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "matrix-vector-bridge-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn test_session() -> MatrixSession {
        serde_json::from_str(
            r#"{"user_id":"@bridge:example.org","device_id":"TESTDEVICE","access_token":"test-token"}"#,
        )
        .unwrap()
    }

    #[test]
    fn matrix_preserves_custom_emoji_and_formatted_code() {
        let formatted = FormattedBody::html(
            r#"<img data-mx-emoticon src="mxc://example/image" alt=":fire:"> <code>:rocket:</code> <a href="https://example.org">:smile:</a>"#,
        );
        let protected = matrix_custom_emoji(Some(&formatted));
        assert_eq!(
            emoji::convert_shortcodes(":fire: :rocket: :smile: :heart:", &protected),
            ":fire: :rocket: :smile: ❤️"
        );
        assert_eq!(
            emoji::convert_shortcodes(":fire:", &matrix_custom_emoji(None)),
            "🔥"
        );
    }

    #[test]
    fn reply_relations_preserve_the_immediate_parent() {
        let content = matrix_message("reply".into(), Some("$parent".try_into().unwrap()));
        assert_eq!(matrix_reply_target(&content).unwrap().as_str(), "$parent");
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json["m.relates_to"]["m.in_reply_to"]["event_id"], "$parent");
        assert_eq!(json["body"], "reply");

        for (relation, expected) in [
            (
                serde_json::json!({"rel_type":"m.thread","event_id":"$root","m.in_reply_to":{"event_id":"$parent"},"is_falling_back":false}),
                "$parent",
            ),
            (
                serde_json::json!({"rel_type":"m.thread","event_id":"$root","m.in_reply_to":{"event_id":"$latest"},"is_falling_back":true}),
                "$root",
            ),
        ] {
            let content: RoomMessageEventContent = serde_json::from_value(serde_json::json!({
                "msgtype":"m.text", "body":"reply", "m.relates_to":relation
            }))
            .unwrap();
            assert_eq!(matrix_reply_target(&content).unwrap().as_str(), expected);
        }
        assert_eq!(
            quoted_message("Alice: first\nsecond", "[Bob]: reply"),
            "> Alice: first\n> second\n\n[Bob]: reply"
        );
        assert_eq!(
            remove_plain_reply_fallback("> <@alice:example.org> original\n\n> keep this"),
            "> keep this"
        );
        assert_eq!(
            remove_plain_reply_fallback("> ordinary quoted text\n\nreply"),
            "> ordinary quoted text\n\nreply"
        );
    }

    #[tokio::test]
    async fn message_links_persist_are_scoped_and_wait_for_in_flight_parents() {
        let dir = TestDir::new();
        let path = dir.0.join("journal.sqlite3");
        let origins = Arc::new(BridgeOrigins::open(&path).unwrap());
        origins.record_pending("!a:example.org", "txn").unwrap();
        let waiting_origins = origins.clone();
        let wait = tokio::spawn(async move {
            wait_for_link(
                || waiting_origins.linked_matrix("!a:example.org", "channel", "vector"),
                Duration::from_secs(2),
            )
            .await
            .unwrap()
        });
        tokio::task::yield_now().await;
        origins
            .record_matrix_send("!a:example.org", "channel", "txn", "$matrix", "vector")
            .unwrap();
        assert_eq!(wait.await.unwrap().as_deref(), Some("$matrix"));
        assert_eq!(
            origins
                .linked_vector("!a:example.org", "channel", "$matrix")
                .unwrap()
                .as_deref(),
            Some("vector")
        );
        assert_eq!(
            origins
                .linked_vector("!other:example.org", "channel", "$matrix")
                .unwrap(),
            None
        );
        assert_eq!(
            origins
                .linked_matrix("!a:example.org", "other", "vector")
                .unwrap(),
            None
        );
        assert!(
            origins
                .record_link("!a:example.org", "channel", "$matrix", "different")
                .is_err()
        );
        assert!(
            origins
                .record_link("!a:example.org", "channel", "$different", "vector")
                .is_err()
        );
        assert_eq!(
            wait_for_link(
                || origins.linked_matrix("!a:example.org", "channel", "missing"),
                Duration::ZERO
            )
            .await
            .unwrap(),
            None
        );
        drop(origins);
        let reopened = BridgeOrigins::open(&path).unwrap();
        assert_eq!(
            reopened
                .linked_matrix("!a:example.org", "channel", "vector")
                .unwrap()
                .as_deref(),
            Some("$matrix")
        );
        assert_eq!(
            reopened
                .classify(true, "!a:example.org", None, "$matrix")
                .await
                .unwrap(),
            EventOrigin::Bridge
        );
    }

    #[tokio::test]
    async fn conflicting_link_does_not_resolve_matrix_send() {
        let dir = TestDir::new();
        let origins = BridgeOrigins::open(&dir.0.join("journal.sqlite3")).unwrap();
        origins
            .record_link("!a:example.org", "channel", "$existing", "vector")
            .unwrap();
        origins.record_pending("!a:example.org", "txn").unwrap();
        assert!(
            origins
                .record_matrix_send("!a:example.org", "channel", "txn", "$new", "vector")
                .is_err()
        );
        assert_eq!(
            origins
                .classify(true, "!a:example.org", None, "$new")
                .await
                .unwrap(),
            EventOrigin::Uncertain
        );
    }

    #[tokio::test]
    async fn vector_attachment_parts_map_back_to_the_same_parent() {
        let dir = TestDir::new();
        let path = dir.0.join("journal.sqlite3");
        let origins = BridgeOrigins::open(&path).unwrap();
        origins.record_pending("!a:example.org", "first").unwrap();
        origins
            .record_matrix_part("!a:example.org", "channel", "first", "$first", "vector", 0)
            .unwrap();
        origins.record_pending("!a:example.org", "second").unwrap();
        origins
            .record_matrix_part(
                "!a:example.org",
                "channel",
                "second",
                "$second",
                "vector",
                1,
            )
            .unwrap();
        drop(origins);
        let origins = BridgeOrigins::open(&path).unwrap();
        assert_eq!(
            origins
                .linked_matrix("!a:example.org", "channel", "vector")
                .unwrap()
                .as_deref(),
            Some("$first")
        );
        assert_eq!(
            origins
                .linked_vector("!a:example.org", "channel", "$second")
                .unwrap()
                .as_deref(),
            Some("vector")
        );
        assert_eq!(
            origins
                .linked_part("!a:example.org", "channel", "vector", 1)
                .unwrap()
                .as_deref(),
            Some("$second")
        );
        assert_eq!(
            origins
                .classify(true, "!a:example.org", None, "$second")
                .await
                .unwrap(),
            EventOrigin::Bridge
        );
        assert_eq!(
            origins
                .linked_vector("!b:example.org", "channel", "$second")
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn vector_attachment_parts_wait_for_previous_parts() {
        let mut order = HashMap::new();
        let (first_previous, first_done) =
            sequence_attachment(&mut order, "channel", "vector", 0, 3).unwrap();
        let (second_previous, second_done) =
            sequence_attachment(&mut order, "channel", "vector", 1, 3).unwrap();
        let (third_previous, _third_done) =
            sequence_attachment(&mut order, "channel", "vector", 2, 3).unwrap();
        assert!(first_previous.is_none());
        assert!(order.is_empty());
        let mut second_previous = second_previous.unwrap();
        let mut third_previous = third_previous.unwrap();
        assert!(matches!(
            second_previous.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            third_previous.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        first_done.send(()).unwrap();
        second_previous.await.unwrap();
        second_done.send(()).unwrap();
        third_previous.await.unwrap();
        assert!(sequence_attachment(&mut order, "channel", "vector", 1, 2).is_err());
    }

    #[test]
    fn matrix_session_round_trips_and_rejects_mismatched_configuration() {
        let dir = TestDir::new();
        let path = dir.0.join(".matrix-session.json");
        let stored = StoredMatrixSession {
            homeserver: "https://example.org/".into(),
            username: "@bridge:example.org".into(),
            session: test_session(),
        };
        assert!(
            load_matrix_session(&path, &stored.homeserver, &stored.username)
                .unwrap()
                .is_none()
        );
        save_matrix_session(&path, &stored).unwrap();
        assert!(
            load_matrix_session(&path, &stored.homeserver, &stored.username)
                .unwrap()
                .unwrap()
                == stored.session
        );
        assert!(load_matrix_session(&path, "https://other.example/", &stored.username).is_err());
        assert!(load_matrix_session(&path, &stored.homeserver, "@other:example.org").is_err());
        assert!(save_matrix_session(&path, &stored).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(&path, b"not a session").unwrap();
        assert!(load_matrix_session(&path, &stored.homeserver, &stored.username).is_err());
    }

    #[tokio::test]
    async fn matrix_session_restores_with_the_same_encryption_store() {
        let dir = TestDir::new();
        let path = dir.0.join(".matrix-session.json");
        let homeserver = "http://127.0.0.1:9/";
        let username = "@bridge:example.org";
        let client = MatrixClient::builder()
            .homeserver_url(homeserver)
            .sqlite_store(&dir.0, None)
            .build()
            .await
            .unwrap();
        client.restore_session(test_session()).await.unwrap();
        save_matrix_session(
            &path,
            &StoredMatrixSession {
                homeserver: homeserver.into(),
                username: username.into(),
                session: client.matrix_auth().session().unwrap(),
            },
        )
        .unwrap();
        drop(client);

        let client = MatrixClient::builder()
            .homeserver_url(homeserver)
            .sqlite_store(&dir.0, None)
            .build()
            .await
            .unwrap();
        authenticate_matrix(&client, &path, username, "unused-password")
            .await
            .unwrap();
        assert_eq!(client.device_id().unwrap().as_str(), "TESTDEVICE");
        assert_eq!(client.user_id().unwrap().as_str(), username);
    }

    #[tokio::test]
    async fn bridge_origins_survive_restart_and_allow_other_devices() {
        let dir = TestDir::new();
        let path = dir.0.join(".bridge-origins.sqlite3");
        let room = "!room:example.org";
        let origins = BridgeOrigins::open(&path).unwrap();
        origins.record_pending(room, "bridge-txn").unwrap();
        assert_eq!(
            origins.classify(false, room, None, "$other").await.unwrap(),
            EventOrigin::Forward
        );
        assert_eq!(
            origins
                .classify(true, room, None, "$unknown")
                .await
                .unwrap(),
            EventOrigin::Uncertain
        );
        assert_eq!(
            origins
                .classify(true, room, Some("bridge-txn"), "$bridge")
                .await
                .unwrap(),
            EventOrigin::Bridge
        );
        drop(origins);

        let origins = BridgeOrigins::open(&path).unwrap();
        assert_eq!(
            origins.classify(true, room, None, "$bridge").await.unwrap(),
            EventOrigin::Bridge
        );
        assert_eq!(
            origins
                .classify(true, room, None, "$other-device")
                .await
                .unwrap(),
            EventOrigin::Forward
        );
        assert_eq!(
            origins
                .classify(false, room, Some("bridge-txn"), "$someone-else")
                .await
                .unwrap(),
            EventOrigin::Forward
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[tokio::test]
    async fn matrix_sync_transaction_marks_bridge_message() {
        let dir = TestDir::new();
        let origins = BridgeOrigins::open(&dir.0.join("origins.sqlite3")).unwrap();
        origins.record_pending("!room:example.org", "txn").unwrap();
        let event: OriginalSyncRoomMessageEvent = serde_json::from_value(serde_json::json!({
            "type": "m.room.message",
            "sender": "@bridge:example.org",
            "event_id": "$bridged",
            "origin_server_ts": 1,
            "content": { "msgtype": "m.text", "body": "forwarded message" },
            "unsigned": { "transaction_id": "txn" }
        }))
        .unwrap();
        assert_eq!(
            origins
                .classify(
                    true,
                    "!room:example.org",
                    event
                        .unsigned
                        .transaction_id
                        .as_deref()
                        .map(|id| id.as_str()),
                    event.event_id.as_str(),
                )
                .await
                .unwrap(),
            EventOrigin::Bridge
        );
        assert_eq!(
            origins
                .classify(true, "!room:example.org", None, "$other-device")
                .await
                .unwrap(),
            EventOrigin::Forward
        );
    }

    #[tokio::test]
    async fn matrix_echo_without_transaction_waits_for_send_response() {
        let dir = TestDir::new();
        let origins = Arc::new(BridgeOrigins::open(&dir.0.join("origins.sqlite3")).unwrap());
        let send_guard = origins.send_lock.lock().await;
        origins.record_pending("!room:example.org", "txn").unwrap();
        let receiver_origins = origins.clone();
        let task = tokio::spawn(async move {
            receiver_origins
                .classify(true, "!room:example.org", None, "$sent")
                .await
        });
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        assert!(
            origins
                .record_event("!room:example.org", "txn", "$sent")
                .unwrap()
        );
        drop(send_guard);
        assert_eq!(task.await.unwrap().unwrap(), EventOrigin::Bridge);
    }

    #[tokio::test]
    async fn unresolved_matrix_send_does_not_block_other_rooms() {
        let dir = TestDir::new();
        let origins = BridgeOrigins::open(&dir.0.join("origins.sqlite3")).unwrap();
        origins.record_pending("!first:example.org", "txn").unwrap();
        assert_eq!(
            origins
                .classify(true, "!second:example.org", None, "$message")
                .await
                .unwrap(),
            EventOrigin::Forward
        );
        assert_eq!(
            origins
                .classify(true, "!first:example.org", None, "$message")
                .await
                .unwrap(),
            EventOrigin::Uncertain
        );
        assert!(
            origins
                .record_event("!first:example.org", "txn", "$delivered")
                .unwrap()
        );
        assert!(
            origins
                .record_event("!first:example.org", "txn", "$different")
                .is_err()
        );
    }

    fn mapping(room: &str, community: char, channel: char) -> String {
        format!(
            r#"{{"matrix_room":"{room}","community_id":"{}","channel_id":"{}"}}"#,
            community.to_string().repeat(64),
            channel.to_string().repeat(64)
        )
    }

    #[test]
    fn maps_multiple_rooms_in_both_directions() {
        let routes = parse_routes(&format!(
            "[{},{}]",
            mapping("!a:example.org", 'a', '1'),
            mapping("!b:example.org", 'a', '2')
        ))
        .unwrap();
        assert_eq!(routes.to_vector.len(), 2);
        assert_eq!(routes.to_matrix[&"2".repeat(64)].as_str(), "!b:example.org");
        let room: OwnedRoomId = "!a:example.org".try_into().unwrap();
        assert_eq!(routes.to_vector[&room], ("a".repeat(64), "1".repeat(64)));
    }

    #[test]
    fn rejects_duplicates_and_invalid_mappings() {
        assert!(parse_routes("[]").is_err());
        assert!(
            parse_routes(&format!(
                "[{},{}]",
                mapping("!a:example.org", 'a', '1'),
                mapping("!a:example.org", 'a', '2')
            ))
            .is_err()
        );
        assert!(
            parse_routes(&format!(
                "[{},{}]",
                mapping("!a:example.org", 'a', '1'),
                mapping("!b:example.org", 'b', '1')
            ))
            .is_err()
        );
        assert!(parse_routes(&format!("[{}]", mapping("!a:example.org", 'a', 'z'))).is_err());
        assert!(parse_routes(&format!("[{}]", mapping("bad-room", 'a', '1'))).is_err());
    }

    #[test]
    fn example_configuration_uses_valid_mapping_syntax() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".env.example");
        let values: HashMap<String, String> = dotenvy::from_path_iter(path)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(values["BRIDGE_MAPPINGS_FILE"], "./bridge-mappings.json");
        assert!(!values.contains_key("BRIDGE_MAPPINGS"));
        let mappings_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("bridge-mappings.example.json");
        let (_, routes) = load_routes(&mappings_path).unwrap();
        assert!(!routes.to_vector.is_empty());
        let _: Vec<String> = serde_json::from_str(&values["VECTOR_INVITE_LINKS"]).unwrap();
    }

    #[test]
    fn missing_mapping_file_reports_path() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".env.example")
            .join("missing-mappings-test.json");
        let error = match load_routes(&path) {
            Ok(_) => panic!("missing mapping file unexpectedly loaded"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("missing-mappings-test.json"));
    }
}
