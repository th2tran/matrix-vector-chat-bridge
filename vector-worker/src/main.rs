#[path = "../../src/protocol.rs"]
mod protocol;

use std::{
    collections::{HashMap, HashSet},
    env,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use protocol::{Command, Event, Mapping, PREFIX};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};
use vector_sdk::{BotEvent, VectorBot};

#[tokio::main]
async fn main() -> Result<()> {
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
        if !preview.joined {
            let joined = bot
                .join(link)
                .await
                .with_context(|| format!("could not join Vector invite {}", index + 1))?;
            if joined.id() != preview.community_id {
                bail!("Vector invite {} joined an unexpected community", index + 1);
            }
        }
    }

    let mapped_channels: Arc<HashMap<String, String>> = Arc::new(
        mappings
            .iter()
            .map(|m| (m.channel_id.clone(), m.community_id.clone()))
            .collect(),
    );
    let (events_tx, mut events_rx) = mpsc::channel::<Event>(100);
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

    let listener = bot.on_event(move |bot, event| {
        let events_tx = events_tx.clone();
        let mapped_channels = mapped_channels.clone();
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
                        && !msg.text().is_empty()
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
                    Some(Event::Message {
                        channel_id: msg.chat_id.clone(),
                        sender: msg.message.npub.clone().unwrap_or_else(|| "Vector".into()),
                        text: msg.text().to_owned(),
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
            let Command::Send {
                community_id,
                channel_id,
                text,
            } = serde_json::from_str(&line).context("invalid bridge command")?;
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
            if let Err(e) = community.channel(&channel_id).send(&text).await {
                eprintln!("Failed to send to Vector channel {channel_id}: {e}");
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
