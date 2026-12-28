#[path = "../../src/emoji.rs"]
mod emoji;
#[path = "../../src/protocol.rs"]
mod protocol;

use std::{
    collections::{HashMap, HashSet},
    env,
    future::Future,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use protocol::{Attachment, Command, Event, Mapping, PREFIX};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, Semaphore, mpsc},
    task::JoinSet,
};
use vector_sdk::{BotEvent, Message, PostOptions, SlimProfile, VectorBot};

fn profile_name(profile: &SlimProfile) -> Option<String> {
    [&profile.display_name, &profile.name, &profile.nickname]
        .into_iter()
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|name| !name.is_empty())
}

fn format_sender(npub: &str, profile: Option<&SlimProfile>) -> String {
    match profile.and_then(profile_name) {
        Some(name) => format!("{name} ({npub})"),
        None => npub.to_owned(),
    }
}

async fn resolve_profile(bot: &VectorBot, npub: &str) -> Option<SlimProfile> {
    let mut profile = bot.cached_profile(npub).await;
    if profile.as_ref().and_then(profile_name).is_none() {
        match tokio::time::timeout(Duration::from_secs(20), bot.fetch_profile(npub)).await {
            Ok(fetched) => profile = fetched,
            Err(_) => eprintln!("Timed out fetching Vector profile for {npub}"),
        }
    }
    profile
}

async fn sender_label(bot: &VectorBot, npub: Option<&str>) -> String {
    let Some(npub) = npub.filter(|npub| !npub.is_empty()) else {
        return "Vector".into();
    };
    format_sender(npub, resolve_profile(bot, npub).await.as_ref())
}

fn mention_spans(message: &Message) -> Vec<(usize, &str)> {
    let text = &message.content;
    message
        .mentioned_npubs()
        .into_iter()
        .filter_map(|npub| {
            let start = npub.as_ptr() as usize - text.as_ptr() as usize;
            let at = start.checked_sub(1)?;
            if text.as_bytes()[at] != b'@' {
                return None;
            }
            if text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| matches!(c, '/' | '=' | '?' | '&' | '#' | '%' | '.' | '-' | '_'))
            {
                return None;
            }
            Some((at, npub))
        })
        .collect()
}

fn render_mentions(
    message: &Message,
    names: &HashMap<String, String>,
) -> (String, Vec<protocol::UserMention>) {
    let text = &message.content;
    let custom = message
        .emoji_tags
        .iter()
        .map(|tag| tag.shortcode.clone())
        .collect();
    let mut rendered = String::new();
    let mut mentions = Vec::new();
    let mut cursor = 0;
    for (at, npub) in mention_spans(message) {
        rendered.push_str(&emoji::convert_shortcodes(&text[cursor..at], &custom));
        let start = rendered.len();
        rendered.push('@');
        let name = names
            .get(npub)
            .map(|name| name.trim_start_matches('@'))
            .filter(|name| !name.is_empty());
        if let Some(name) = name {
            rendered.push_str(name);
        } else {
            rendered.push_str(npub);
        }
        mentions.push(protocol::UserMention {
            start,
            end: rendered.len(),
            npub: npub.to_owned(),
        });
        if name.is_some() {
            rendered.push_str(" (");
            rendered.push_str(npub);
            rendered.push(')');
        }
        cursor = at + 1 + npub.len();
    }
    rendered.push_str(&emoji::convert_shortcodes(&text[cursor..], &custom));
    (rendered, mentions)
}

async fn render_message(
    bot: &VectorBot,
    message: &Message,
) -> (String, Vec<protocol::UserMention>) {
    let mut tasks = JoinSet::new();
    let mut seen = HashSet::new();
    let limit = Arc::new(Semaphore::new(8));
    for (_, npub) in mention_spans(message) {
        if !seen.insert(npub.to_owned()) {
            continue;
        }
        let npub = npub.to_owned();
        let bot = bot.clone();
        let limit = limit.clone();
        tasks.spawn(async move {
            let _permit = match limit.acquire_owned().await {
                Ok(permit) => permit,
                Err(error) => {
                    eprintln!("Cannot resolve Vector mention profile: {error}");
                    return (npub, None);
                }
            };
            let name = resolve_profile(&bot, &npub)
                .await
                .as_ref()
                .and_then(profile_name);
            (npub, name)
        });
    }

    let mut names = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(Ok((npub, Some(name))))) => {
                names.insert(npub, name);
            }
            Ok(Some(Ok((_, None)))) => {}
            Ok(Some(Err(error))) => eprintln!("Vector mention profile lookup failed: {error}"),
            Ok(None) => break,
            Err(_) => {
                eprintln!("Timed out resolving Vector mention profiles");
                break;
            }
        }
    }
    render_mentions(message, &names)
}

async fn ensure_membership<F, Fut, J, JoinFut>(
    joined: bool,
    invite_index: usize,
    community_id: &str,
    restore: F,
    join: J,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<bool>>,
    J: FnOnce() -> JoinFut,
    JoinFut: Future<Output = Result<String>>,
{
    if joined || restore().await? {
        return Ok(());
    }
    let joined_id = join().await.with_context(|| {
        format!(
            "could not join Vector community for invite {}",
            invite_index + 1
        )
    })?;
    if joined_id != community_id {
        bail!(
            "Vector invite {} joined a different community than its preview",
            invite_index + 1
        );
    }
    Ok(())
}

async fn set_reaction(
    bot: &VectorBot,
    mappings: &[Mapping],
    community_id: &str,
    channel_id: &str,
    target: &str,
    emoji: &str,
    remove: bool,
) -> Result<bool> {
    if !mappings
        .iter()
        .any(|m| m.community_id == community_id && m.channel_id == channel_id)
    {
        bail!("refusing to react in an unmapped Vector channel");
    }
    let message = bot
        .message(target)
        .await
        .context("Vector reaction target is unavailable")?;
    if message.chat_id != channel_id || message.message.unauthorized {
        bail!("Vector reaction target is not an authorized message in the mapped channel");
    }
    let channel = bot.community(community_id).channel(channel_id);
    if remove {
        if !channel.unreact(target, emoji).await? {
            bail!("Vector reaction was not found locally; removal could not be confirmed");
        }
        return Ok(true);
    }
    if message
        .message
        .reactions
        .iter()
        .any(|r| r.author_id == bot.npub() && r.emoji == emoji)
    {
        return Ok(false);
    }
    channel.react(target, emoji).await?;
    Ok(true)
}

async fn delete_vector_message(
    bot: &VectorBot,
    mappings: &[Mapping],
    community_id: &str,
    channel_id: &str,
    target: &str,
) -> Result<()> {
    if !mappings
        .iter()
        .any(|m| m.community_id == community_id && m.channel_id == channel_id)
    {
        bail!("refusing to delete in an unmapped Vector channel");
    }
    let message = bot
        .message(target)
        .await
        .context("Vector delete target is unavailable")?;
    if message.chat_id != channel_id || message.message.unauthorized {
        bail!("Vector delete target is not an authorized message in the mapped channel");
    }
    let community = bot.community(community_id);
    if !community
        .channel_infos()
        .context("cannot read Vector community")?
        .iter()
        .any(|channel| channel.channel_id == channel_id && channel.view == "chat")
    {
        bail!("Vector delete target is not in a mapped text channel");
    }
    let channel = community.channel(channel_id);
    if message.message.npub.as_deref() == Some(bot.npub()) {
        channel.delete(target).await
    } else {
        channel.hide(target).await
    }
    .context("Vector rejected message deletion")
}

#[tokio::main]
async fn main() -> Result<()> {
    let max_attachment_size = protocol::read_max_attachment_size()?;
    let mappings: Vec<Mapping> =
        serde_json::from_str(&env::var("BRIDGE_MAPPINGS").context("BRIDGE_MAPPINGS missing")?)
            .context("invalid BRIDGE_MAPPINGS")?;
    if mappings.is_empty() || mappings.iter().any(|m| m.matrix_room.is_empty()) {
        bail!("BRIDGE_MAPPINGS must contain nonempty Matrix room IDs");
    }
    let invites: Vec<String> =
        serde_json::from_str(&env::var("VECTOR_INVITE_LINKS").unwrap_or_else(|_| "[]".into()))
            .context("invalid VECTOR_INVITE_LINKS")?;
    let nsec = env::var("NOSTR_NSEC").context("NOSTR_NSEC missing")?;
    let data_dir = env::var("VECTOR_DATA_DIR").unwrap_or_else(|_| "./vector_store".into());
    let bot = VectorBot::builder()
        .nsec(nsec)
        .data_dir(data_dir)
        .build()
        .await?;

    let communities: HashSet<_> = mappings.iter().map(|m| m.community_id.as_str()).collect();
    for (index, link) in invites.iter().enumerate() {
        let preview = bot
            .preview_link(link)
            .await
            .with_context(|| format!("could not preview Vector invite {}", index + 1))?;
        if !communities.contains(preview.community_id.as_str()) {
            bail!("Vector invite {} is not for a mapped community", index + 1);
        }
        ensure_membership(
            preview.joined,
            index,
            &preview.community_id,
            || async {
                for warning in bot
                    .sync_communities()
                    .await
                    .context("could not synchronize Vector community memberships")?
                {
                    eprintln!("Vector community synchronization warning: {warning}");
                }
                Ok(bot
                    .communities()
                    .await
                    .iter()
                    .any(|community| community.id() == preview.community_id))
            },
            || async {
                let community = bot.join(link).await?;
                Ok(community.id().to_owned())
            },
        )
        .await?;
    }

    let mapped_channels: Arc<HashMap<String, String>> = Arc::new(
        mappings
            .iter()
            .map(|m| (m.channel_id.clone(), m.community_id.clone()))
            .collect(),
    );
    let (events_tx, mut events_rx) = mpsc::channel::<Event>(2);
    let attachment_transfers = Arc::new(Semaphore::new(2));
    let delete_echoes = Arc::new(Mutex::new(HashSet::new()));
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(event) = events_rx.recv().await {
            let data = serde_json::to_string(&event)?;
            stdout
                .write_all(format!("{PREFIX}{data}\n").as_bytes())
                .await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });

    let listener_events = events_tx.clone();
    let listener_delete_echoes = delete_echoes.clone();
    let listener = bot.on_event(move |bot, event| {
        let events_tx = listener_events.clone();
        let mapped_channels = mapped_channels.clone();
        let attachment_transfers = attachment_transfers.clone();
        let delete_echoes = listener_delete_echoes.clone();
        async move {
            let event = match event {
                BotEvent::Ready { .. } => {
                    for (channel_id, community_id) in mapped_channels.iter() {
                        match bot.community(community_id).channel_infos() {
                            Ok(channels) if channels.iter().any(|c| c.channel_id == *channel_id && c.view == "chat") => {}
                            Ok(_) => eprintln!("Mapped Vector text channel {channel_id} is not available in community {community_id}"),
                            Err(e) => eprintln!("Mapped Vector community {community_id} is not available: {e}"),
                        }
                    }
                    Some(Event::Ready)
                }
                BotEvent::Message(msg)
                    if msg.is_group
                        && !msg.is_mine()
                        && !msg.message.unauthorized
                        && (!msg.text().is_empty() || !msg.message.attachments.is_empty())
                        && mapped_channels.contains_key(&msg.chat_id) =>
                {
                    let Some(community) = msg.community() else {
                        eprintln!(
                            "Cannot resolve Vector community for channel {}",
                            msg.chat_id
                        );
                        return;
                    };
                    if mapped_channels.get(&msg.chat_id).map(String::as_str) != Some(community.id())
                    {
                        eprintln!("Unexpected community for Vector channel {}", msg.chat_id);
                        return;
                    }
                    match community.channel_infos() {
                        Ok(channels)
                            if channels
                                .iter()
                                .any(|c| c.channel_id == msg.chat_id && c.view == "chat") => {}
                        Ok(_) => {
                            eprintln!(
                                "Vector channel {} is not a mapped text channel",
                                msg.chat_id
                            );
                            return;
                        }
                        Err(e) => {
                            eprintln!(
                                "Cannot read Vector community for channel {}: {e}",
                                msg.chat_id
                            );
                            return;
                        }
                    }
                    let (sender, (text, mentions)) = tokio::join!(
                        sender_label(&bot, msg.message.npub.as_deref()),
                        render_message(&bot, &msg.message),
                    );
                    let reply_to = (!msg.message.replied_to.is_empty()
                        && msg.message.replied_to.bytes().any(|b| b != b'0'))
                        .then(|| msg.message.replied_to.clone());
                    let mut reply_content = msg.message.replied_to_content.clone();
                    let mut reply_sender = msg.message.replied_to_npub.clone();
                    let mut reply_emoji = msg.message.replied_to_emoji_tags.clone().unwrap_or_default();
                    if reply_content.is_none() {
                        if let Some(parent) = &reply_to {
                            if let Some(original) = bot.message(parent).await.filter(|m| m.chat_id == msg.chat_id) {
                                reply_content = Some(original.message.content);
                                reply_sender = original.message.npub;
                                reply_emoji = original.message.emoji_tags;
                            }
                        }
                    }
                    let reply_quote = reply_content.filter(|s| !s.is_empty()).map(|content| {
                        let custom = reply_emoji.iter().map(|tag| tag.shortcode.clone()).collect();
                        let content = emoji::convert_shortcodes(&content, &custom);
                        match reply_sender.filter(|s| !s.is_empty()) {
                            Some(sender) => format!("{sender}: {content}"),
                            None => content,
                        }
                    });
                    if msg.message.attachments.is_empty() {
                        Some(Event::Message {
                            channel_id: msg.chat_id.clone(),
                            vector_event_id: msg.message.id.clone(),
                            reply_to,
                            reply_quote,
                            sender,
                            text,
                            mentions,
                            attachment: None,
                            part: 0,
                            part_count: 1,
                        })
                    } else {
                        let _permit = match attachment_transfers.acquire_owned().await {
                            Ok(permit) => permit,
                            Err(error) => {
                                eprintln!("Vector attachment transfer unavailable: {error}");
                                return;
                            }
                        };
                        for (part, file) in msg.message.attachments.iter().enumerate() {
                            let name = protocol::attachment_name(&file.name, Some(&file.extension));
                            let mime_type = mime_guess::from_path(&name).first_or_octet_stream().to_string();
                            let data = if file.size > max_attachment_size.saturating_add(64) as u64 {
                                eprintln!("Vector attachment {name} exceeds configured size limit");
                                None
                            } else {
                                match tokio::time::timeout(
                                    Duration::from_secs(180),
                                    bot.core().download_attachment_within(
                                        file, msg.message.npub.as_deref(), max_attachment_size.saturating_add(64),
                                    ),
                                ).await {
                                    Ok(Ok(bytes)) if bytes.len() <= max_attachment_size => Some(STANDARD.encode(bytes)),
                                    Ok(Ok(_)) => {
                                        eprintln!("Vector attachment {name} exceeds configured size limit");
                                        None
                                    }
                                    Ok(Err(error)) => {
                                        eprintln!("Could not download Vector attachment {name}: {error}");
                                        None
                                    }
                                    Err(_) => {
                                        eprintln!("Timed out downloading Vector attachment {name}");
                                        None
                                    }
                                }
                            };
                            let event = Event::Message {
                                channel_id: msg.chat_id.clone(),
                                vector_event_id: msg.message.id.clone(),
                                reply_to: reply_to.clone(),
                                reply_quote: reply_quote.clone(),
                                sender: sender.clone(),
                                text: if part == 0 { text.clone() } else { String::new() },
                                mentions: if part == 0 { mentions.clone() } else { Vec::new() },
                                attachment: Some(Attachment { name, mime_type, data }),
                                part,
                                part_count: msg.message.attachments.len(),
                            };
                            if events_tx.send(event).await.is_err() {
                                eprintln!("Vector bridge event channel closed");
                                break;
                            }
                        }
                        None
                    }
                }
                BotEvent::Reaction { chat_id, message, reaction, .. }
                    if mapped_channels.contains_key(&chat_id)
                        && !message.unauthorized
                        && reaction.author_id != bot.npub()
                        && reaction.emoji_url.is_none() =>
                {
                    if reaction.reference_id != message.id {
                        eprintln!("Ignoring Vector reaction with a mismatched target in {chat_id}");
                        return;
                    }
                    match emoji::reaction(&reaction.emoji) {
                        Some(emoji) => Some(Event::Reaction {
                            channel_id: chat_id,
                            reaction_id: reaction.id,
                            target: message.id,
                            emoji,
                            removed: false,
                        }),
                        None => {
                            eprintln!("Ignoring unsupported Vector reaction in {chat_id}");
                            None
                        }
                    }
                }
                BotEvent::Edit { chat_id, message, at } => {
                    if !mapped_channels.contains_key(&chat_id)
                        || message.unauthorized
                        || message.mine
                    {
                        None
                    } else {
                        let (sender, (text, mentions)) = tokio::join!(
                            sender_label(&bot, message.npub.as_deref()),
                            render_message(&bot, &message),
                        );
                        Some(Event::Edit {
                            channel_id: chat_id,
                            vector_event_id: message.id,
                            sender,
                            text,
                            mentions,
                            edited_at: at,
                        })
                    }
                }
                BotEvent::Delete {
                    chat_id,
                    message_id,
                    by,
                    ..
                } => {
                    if !mapped_channels.contains_key(&chat_id) {
                        None
                    } else if by.as_deref() == Some(bot.npub())
                        && delete_echoes
                            .lock()
                            .await
                            .remove(&(chat_id.clone(), message_id.clone()))
                    {
                        None
                    } else {
                        Some(Event::Delete {
                            channel_id: chat_id,
                            vector_event_id: message_id,
                        })
                    }
                }
                BotEvent::ReactionRemoved { chat_id, message, reaction_id, by, .. }
                    if mapped_channels.contains_key(&chat_id)
                        && !message.unauthorized
                        && by != bot.npub() =>
                {
                    Some(Event::Reaction {
                        channel_id: chat_id,
                        reaction_id,
                        target: message.id,
                        emoji: String::new(),
                        removed: true,
                    })
                }
                _ => None,
            };
            if let Some(event) = event {
                if events_tx.send(event).await.is_err() {
                    eprintln!("Vector bridge event channel closed");
                }
            }
        }
    });

    let commands = async {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Some(line) = lines.next_line().await? {
            let command: Command = serde_json::from_str(&line).context("invalid bridge command")?;
            if let Command::Delete {
                community_id,
                channel_id,
                matrix_event_id,
                vector_event_id,
            } = command
            {
                let delete_key = (channel_id.clone(), vector_event_id.clone());
                delete_echoes.lock().await.insert(delete_key.clone());
                let result = delete_vector_message(
                    &bot,
                    &mappings,
                    &community_id,
                    &channel_id,
                    &vector_event_id,
                )
                .await;
                let error = result.err().map(|error| format!("{error:#}"));
                if error.is_some() {
                    delete_echoes.lock().await.remove(&delete_key);
                }
                events_tx
                    .send(Event::DeleteResult {
                        channel_id,
                        matrix_event_id,
                        vector_event_id,
                        error,
                    })
                    .await
                    .context("Vector bridge event channel closed")?;
                continue;
            }
            if let Command::Edit {
                community_id,
                channel_id,
                vector_event_id,
                text,
            } = command
            {
                if !mappings
                    .iter()
                    .any(|m| m.community_id == community_id && m.channel_id == channel_id)
                {
                    bail!("refusing to edit in an unmapped Vector channel");
                }
                let community = bot.community(&community_id);
                let channels = community
                    .channel_infos()
                    .context("cannot read Vector community")?;
                if !channels
                    .iter()
                    .any(|c| c.channel_id == channel_id && c.view == "chat")
                {
                    eprintln!(
                        "Vector channel {channel_id} is not a text channel in community {community_id}"
                    );
                    continue;
                }
                if let Err(error) = community
                    .channel(&channel_id)
                    .edit(&vector_event_id, &text)
                    .await
                {
                    eprintln!("Failed to edit Vector message {vector_event_id}: {error}");
                }
                continue;
            }
            if let Command::React {
                community_id,
                channel_id,
                request_id,
                target,
                emoji,
                remove,
            } = command
            {
                let result = set_reaction(
                    &bot,
                    &mappings,
                    &community_id,
                    &channel_id,
                    &target,
                    &emoji,
                    remove,
                )
                .await;
                let (owned, error) = match result {
                    Ok(owned) => (Some(owned), None),
                    Err(error) => (None, Some(format!("{error:#}"))),
                };
                events_tx
                    .send(Event::ReactionResult {
                        request_id,
                        owned,
                        error,
                    })
                    .await
                    .context("Vector bridge event channel closed")?;
                continue;
            }
            let Command::Send {
                community_id,
                channel_id,
                matrix_event_id,
                reply_to,
                text,
                attachment,
            } = command
            else {
                unreachable!("delete, edit, and reaction commands are handled above")
            };
            if !mappings
                .iter()
                .any(|m| m.community_id == community_id && m.channel_id == channel_id)
            {
                bail!("refusing to send to an unmapped Vector channel");
            }
            let community = bot.community(&community_id);
            let channels = community
                .channel_infos()
                .context("cannot read Vector community")?;
            if !channels
                .iter()
                .any(|c| c.channel_id == channel_id && c.view == "chat")
            {
                eprintln!(
                    "Vector channel {channel_id} is not a text channel in community {community_id}"
                );
                continue;
            }
            let channel = community.channel(&channel_id);
            let send_text = |text: String| {
                let channel = &channel;
                let reply_to = &reply_to;
                async move {
                    match reply_to {
                        Some(parent) => channel.reply(parent, &text).await,
                        None => channel.send(&text).await,
                    }
                }
            };
            let result = if let Some(attachment) = attachment {
                if let Ok(bytes) = attachment.decode(max_attachment_size) {
                    let mut opts = PostOptions::default().compress(false).caption(text.clone());
                    if let Some(parent) = &reply_to {
                        opts = opts.reply_to(parent);
                    }
                    match channel.send_bytes(bytes, &attachment.name, opts).await {
                        Ok(id) => Ok(id),
                        Err(error) => {
                            eprintln!(
                                "Failed to send Vector attachment {}: {error}",
                                attachment.name
                            );
                            send_text(attachment.unavailable_notice(&text)).await
                        }
                    }
                } else {
                    eprintln!(
                        "Vector attachment {} was unavailable or exceeded the size limit",
                        attachment.name
                    );
                    send_text(attachment.unavailable_notice(&text)).await
                }
            } else {
                send_text(text).await
            };
            match result {
                Ok(vector_event_id) if !vector_event_id.is_empty() => {
                    events_tx
                        .send(Event::Sent {
                            channel_id,
                            matrix_event_id,
                            vector_event_id,
                        })
                        .await
                        .context("Vector bridge event channel closed")?;
                }
                Ok(_) => eprintln!("Vector returned an empty message ID for channel {channel_id}"),
                Err(e) => eprintln!("Failed to send to Vector channel {channel_id}: {e}"),
            }
        }
        bail!("Matrix bridge input closed")
    };

    tokio::select! {
        result = listener => result.context("Vector listener stopped"),
        result = commands => result,
        result = writer => result.context("Vector output task failed")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_label_includes_available_name_and_npub() {
        let mut profile = SlimProfile {
            display_name: "  Alice\nSmith  ".into(),
            name: "alice".into(),
            nickname: "Al".into(),
            ..Default::default()
        };
        assert_eq!(
            format_sender("npub1example", Some(&profile)),
            "Alice Smith (npub1example)"
        );
        profile.display_name.clear();
        assert_eq!(
            format_sender("npub1example", Some(&profile)),
            "alice (npub1example)"
        );
        profile.name.clear();
        assert_eq!(
            format_sender("npub1example", Some(&profile)),
            "Al (npub1example)"
        );
        profile.nickname = "  ".into();
        assert_eq!(
            format_sender("npub1example", Some(&profile)),
            "npub1example"
        );
        assert_eq!(format_sender("npub1example", None), "npub1example");
    }

    #[test]
    fn mentions_include_resolved_names_without_changing_other_text() {
        let alice = format!("npub1{}", "q".repeat(58));
        let bob = format!("npub1{}", "p".repeat(58));
        let message = Message {
            content: format!(
                "Hi @{alice}, @{bob}! @{alice}\n`@{alice}` https://example.org/@{alice} {alice} λ"
            ),
            ..Default::default()
        };
        let names = HashMap::from([(alice.clone(), "@Alice".to_owned())]);
        let (rendered, mentions) = render_mentions(&message, &names);
        assert_eq!(
            rendered,
            format!(
                "Hi @Alice ({alice}), @{bob}! @Alice ({alice})\n`@{alice}` https://example.org/@{alice} {alice} λ"
            )
        );
        assert_eq!(&rendered[mentions[0].start..mentions[0].end], "@Alice");
        assert_eq!(mentions[0].npub, alice);
        assert_eq!(
            &rendered[mentions[1].start..mentions[1].end],
            format!("@{bob}")
        );
        assert_eq!(
            render_mentions(&message, &HashMap::new()).0,
            message.content
        );
    }

    #[test]
    fn standard_emoji_convert_without_replacing_custom_emoji_or_names() {
        let alice = format!("npub1{}", "q".repeat(58));
        let message = Message {
            content: format!("@{alice} :fire: :rocket: `:rocket:`"),
            emoji_tags: serde_json::from_value(serde_json::json!([
                {"shortcode": "fire", "url": "https://example.org/custom"}
            ]))
            .unwrap(),
            ..Default::default()
        };
        let names = HashMap::from([(alice.clone(), ":rocket: Alice".to_owned())]);
        assert_eq!(
            render_mentions(&message, &names).0,
            format!("@:rocket: Alice ({alice}) :fire: 🚀 `:rocket:`")
        );
    }

    #[test]
    fn mention_offsets_follow_emoji_and_unicode_profile_names() {
        let npub = format!("npub1{}", "q".repeat(58));
        let message = Message {
            content: format!(":rocket: @{npub}"),
            ..Default::default()
        };
        let names = HashMap::from([(npub.clone(), "Élodie (Example)".to_owned())]);
        let (text, mentions) = render_mentions(&message, &names);
        assert_eq!(
            &text[mentions[0].start..mentions[0].end],
            "@Élodie (Example)"
        );
        assert_eq!(mentions[0].npub, npub);
        assert!(text.starts_with("🚀 "));
    }

    #[tokio::test]
    async fn existing_membership_does_not_trigger_restoration_or_join() {
        ensure_membership(
            true,
            0,
            "community",
            || async { panic!("existing membership should not be synchronized") },
            || async { panic!("existing membership should not be joined again") },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn restored_membership_is_not_joined_again() {
        ensure_membership(
            false,
            0,
            "community",
            || async { Ok(true) },
            || async { panic!("restored membership should not be joined again") },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn missing_membership_joins_the_expected_community() {
        let called = std::cell::Cell::new(false);
        ensure_membership(
            false,
            0,
            "community",
            || async { Ok(false) },
            || async {
                called.set(true);
                Ok("community".into())
            },
        )
        .await
        .unwrap();
        assert!(called.get());
        let error = ensure_membership(
            false,
            1,
            "community",
            || async { Ok(false) },
            || async { Ok("other".into()) },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("invite 2"));
        assert!(error.to_string().contains("different community"));
    }

    #[tokio::test]
    async fn membership_restoration_and_join_errors_are_not_ignored() {
        let error = ensure_membership(
            false,
            0,
            "community",
            || async { bail!("synchronization failed") },
            || async { panic!("must not join after synchronization fails") },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("synchronization failed"));
        let error = ensure_membership(
            false,
            1,
            "community",
            || async { Ok(false) },
            || async { bail!("join failed") },
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("invite 2"));
        assert!(format!("{error:#}").contains("join failed"));
    }
}
