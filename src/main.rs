mod protocol;

use std::{collections::HashMap, env, fs, path::Path, process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use matrix_sdk::{
    Client as MatrixClient, Room,
    config::SyncSettings,
    ruma::{
        OwnedRoomId,
        events::room::message::{
            MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
        },
    },
};
use nostr_sdk::prelude::{Keys, ToBech32};
use protocol::{Command, Event, Mapping, PREFIX};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command as ProcessCommand,
    sync::{mpsc, oneshot},
};
use tracing::{error, info, warn};

struct Routes {
    to_vector: HashMap<OwnedRoomId, (String, String)>,
    to_matrix: HashMap<String, OwnedRoomId>,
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
        .with_writer(log_writer)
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
    matrix_client
        .matrix_auth()
        .login_username(&username, &password)
        .initial_device_display_name("Matrix-Vector Bridge")
        .await?;
    let own_matrix_id = matrix_client
        .user_id()
        .context("Failed to get Matrix user_id")?
        .to_owned();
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
    let (tx, mut rx) = mpsc::channel::<Command>(100);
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
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut ready_tx = Some(ready_tx);
        while let Some(line) = lines.next_line().await? {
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
                    sender,
                    text,
                } => {
                    if let Some(room_id) = receiver_routes.to_matrix.get(&channel_id) {
                        if let Some(room) = matrix_sender.get_room(room_id) {
                            let content =
                                RoomMessageEventContent::text_plain(format!("[{sender}]: {text}"));
                            if let Err(e) = room.send(content).await {
                                error!("Failed to send to Matrix room {room_id}: {e}");
                            }
                        } else {
                            warn!("Bot is not currently joined to Matrix room {room_id}");
                        }
                    }
                }
            }
        }
        bail!("Vector worker output closed")
    });
    tokio::time::timeout(Duration::from_secs(180), ready_rx)
        .await
        .context("timed out waiting for Vector subscriptions")?
        .context("Vector worker stopped before becoming ready")?;

    let handler_routes = routes.clone();
    matrix_client.add_event_handler(move |ev: OriginalSyncRoomMessageEvent, room: Room| {
        let tx = tx.clone();
        let routes = handler_routes.clone();
        let own_id = own_matrix_id.clone();
        async move {
            if ev.sender == own_id {
                return;
            }
            if let (Some((community_id, channel_id)), MessageType::Text(text)) =
                (routes.to_vector.get(room.room_id()), ev.content.msgtype)
            {
                let command = Command::Send {
                    community_id: community_id.clone(),
                    channel_id: channel_id.clone(),
                    text: format!("[{}]: {}", ev.sender.localpart(), text.body),
                };
                if let Err(e) = tx.send(command).await {
                    error!("Failed to queue Matrix-to-Vector message: {e}");
                }
            }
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
