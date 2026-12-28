use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "VECTOR_BRIDGE:";
pub const DEFAULT_MAX_ATTACHMENT_SIZE: usize = 20 * 1024 * 1024;

pub fn max_attachment_size(value: Option<&str>) -> anyhow::Result<usize> {
    let Some(value) = value else {
        return Ok(DEFAULT_MAX_ATTACHMENT_SIZE);
    };
    let mib: usize = value
        .parse()
        .map_err(|_| anyhow::anyhow!("MAX_ATTACHMENT_SIZE_MiB must be a positive integer"))?;
    let size = mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| anyhow::anyhow!("MAX_ATTACHMENT_SIZE_MiB is outside the supported range"))?;
    if size == 0 || size > (usize::MAX / 4) * 3 - 64 {
        anyhow::bail!("MAX_ATTACHMENT_SIZE_MiB is outside the supported range");
    }
    Ok(size)
}

pub fn read_max_attachment_size() -> anyhow::Result<usize> {
    match std::env::var("MAX_ATTACHMENT_SIZE_MiB") {
        Ok(value) => max_attachment_size(Some(&value)),
        Err(std::env::VarError::NotPresent) => max_attachment_size(None),
        Err(error) => Err(anyhow::anyhow!("invalid MAX_ATTACHMENT_SIZE_MiB: {error}")),
    }
}

pub fn attachment_name(name: &str, extension: Option<&str>) -> String {
    let basename = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut name: String = basename.chars().filter(|ch| !ch.is_control()).collect();
    if name.is_empty() || name == "." || name == ".." {
        name = "attachment".into();
    }
    if std::path::Path::new(&name).extension().is_none() {
        if let Some(extension) =
            extension
                .map(|value| value.trim_start_matches('.'))
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= 16
                        && value.bytes().all(|c| c.is_ascii_alphanumeric())
                })
        {
            name.push('.');
            name.push_str(extension);
        }
    }
    name
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    pub mime_type: String,
    pub data: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMention {
    pub start: usize,
    pub end: usize,
    pub npub: String,
}

impl Attachment {
    pub fn decode(&self, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
        let encoded = self
            .data
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("attachment data unavailable"))?;
        if encoded.len() > max_bytes.saturating_add(2) / 3 * 4 {
            anyhow::bail!("attachment exceeds the configured size limit");
        }
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|error| anyhow::anyhow!("invalid attachment encoding: {error}"))?;
        if bytes.len() > max_bytes {
            anyhow::bail!("attachment exceeds the configured size limit");
        }
        Ok(bytes)
    }

    pub fn unavailable_notice(&self, caption: &str) -> String {
        if caption.is_empty() {
            format!("[Attachment unavailable: {}]", self.name)
        } else {
            format!("{caption}\n[Attachment unavailable: {}]", self.name)
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub matrix_room: String,
    pub community_id: String,
    pub channel_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Send {
        community_id: String,
        channel_id: String,
        matrix_event_id: String,
        reply_to: Option<String>,
        text: String,
        attachment: Option<Attachment>,
    },
    Edit {
        community_id: String,
        channel_id: String,
        vector_event_id: String,
        text: String,
    },
    Delete {
        community_id: String,
        channel_id: String,
        matrix_event_id: String,
        vector_event_id: String,
    },
    React {
        community_id: String,
        channel_id: String,
        request_id: String,
        target: String,
        emoji: String,
        remove: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Ready,
    Message {
        channel_id: String,
        vector_event_id: String,
        reply_to: Option<String>,
        reply_quote: Option<String>,
        sender: String,
        text: String,
        #[serde(default)]
        mentions: Vec<UserMention>,
        attachment: Option<Attachment>,
        part: usize,
        part_count: usize,
    },
    Edit {
        channel_id: String,
        vector_event_id: String,
        sender: String,
        text: String,
        #[serde(default)]
        mentions: Vec<UserMention>,
        edited_at: u64,
    },
    Delete {
        channel_id: String,
        vector_event_id: String,
    },
    DeleteResult {
        channel_id: String,
        matrix_event_id: String,
        vector_event_id: String,
        error: Option<String>,
    },
    Sent {
        channel_id: String,
        matrix_event_id: String,
        vector_event_id: String,
    },
    Reaction {
        channel_id: String,
        reaction_id: String,
        target: String,
        emoji: String,
        removed: bool,
    },
    ReactionResult {
        request_id: String,
        owned: Option<bool>,
        error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_commands_and_events_preserve_targets_and_timestamps() {
        let command = Command::Edit {
            community_id: "community".into(),
            channel_id: "channel".into(),
            vector_event_id: "vector-original".into(),
            text: "[alice]: edited".into(),
        };
        let json = serde_json::to_string(&command).unwrap();
        match serde_json::from_str(&json).unwrap() {
            Command::Edit {
                vector_event_id,
                text,
                ..
            } => {
                assert_eq!(vector_event_id, "vector-original");
                assert_eq!(text, "[alice]: edited");
            }
            _ => panic!("expected edit command"),
        }

        let event = Event::Edit {
            channel_id: "channel".into(),
            vector_event_id: "vector-original".into(),
            sender: "alice (npub1example)".into(),
            text: "edited".into(),
            mentions: vec![],
            edited_at: 1234,
        };
        let json = serde_json::to_string(&event).unwrap();
        match serde_json::from_str(&json).unwrap() {
            Event::Edit {
                vector_event_id,
                text,
                edited_at,
                ..
            } => {
                assert_eq!(vector_event_id, "vector-original");
                assert_eq!(text, "edited");
                assert_eq!(edited_at, 1234);
            }
            _ => panic!("expected edit event"),
        }
    }

    #[test]
    fn deletion_commands_and_events_preserve_message_ids_and_errors() {
        let command = Command::Delete {
            community_id: "community".into(),
            channel_id: "channel".into(),
            matrix_event_id: "$matrix".into(),
            vector_event_id: "vector".into(),
        };
        let json = serde_json::to_string(&command).unwrap();
        match serde_json::from_str(&json).unwrap() {
            Command::Delete {
                matrix_event_id,
                vector_event_id,
                ..
            } => {
                assert_eq!(matrix_event_id, "$matrix");
                assert_eq!(vector_event_id, "vector");
            }
            _ => panic!("expected delete command"),
        }

        let event = Event::DeleteResult {
            channel_id: "channel".into(),
            matrix_event_id: "$matrix".into(),
            vector_event_id: "vector".into(),
            error: Some("permission denied".into()),
        };
        let json = serde_json::to_string(&event).unwrap();
        match serde_json::from_str(&json).unwrap() {
            Event::DeleteResult {
                matrix_event_id,
                vector_event_id,
                error,
                ..
            } => {
                assert_eq!(matrix_event_id, "$matrix");
                assert_eq!(vector_event_id, "vector");
                assert_eq!(error.as_deref(), Some("permission denied"));
            }
            _ => panic!("expected delete result"),
        }
    }

    #[test]
    fn attachment_limit_uses_mib_and_rejects_invalid_values() {
        assert_eq!(max_attachment_size(None).unwrap(), 20 * 1024 * 1024);
        assert_eq!(max_attachment_size(Some("1")).unwrap(), 1024 * 1024);
        for value in ["0", "-1", "2.5", "bad", "999999999999999999999999999999999"] {
            assert!(max_attachment_size(Some(value)).is_err(), "{value}");
        }
    }

    #[test]
    fn attachment_names_do_not_include_paths_or_control_characters() {
        assert_eq!(attachment_name("../../photo", Some("png")), "photo.png");
        assert_eq!(attachment_name("C:\\tmp\\a.jpg", Some("png")), "a.jpg");
        assert_eq!(attachment_name("..\n", Some("../bad")), "attachment");
    }

    #[test]
    fn attachments_enforce_actual_size_and_report_missing_or_invalid_data() {
        let mut file = Attachment {
            name: "test.txt".into(),
            mime_type: "text/plain".into(),
            data: Some("YWJjZA==".into()),
        };
        assert_eq!(file.decode(4).unwrap(), b"abcd");
        assert!(file.decode(3).is_err());
        file.data = Some("!".into());
        assert!(file.decode(4).is_err());
        file.data = None;
        assert!(file.decode(4).is_err());
        assert_eq!(
            file.unavailable_notice("caption"),
            "caption\n[Attachment unavailable: test.txt]"
        );
    }

    #[test]
    fn reaction_commands_and_events_preserve_ids_and_removal_state() {
        let command = Command::React {
            community_id: "community".into(),
            channel_id: "channel".into(),
            request_id: "request".into(),
            target: "target".into(),
            emoji: "👍".into(),
            remove: true,
        };
        let json = serde_json::to_string(&command).unwrap();
        match serde_json::from_str(&json).unwrap() {
            Command::React {
                request_id,
                target,
                emoji,
                remove,
                ..
            } => {
                assert_eq!(
                    (request_id.as_str(), target.as_str(), emoji.as_str(), remove),
                    ("request", "target", "👍", true)
                );
            }
            _ => panic!("expected reaction command"),
        }
        let event = Event::Reaction {
            channel_id: "channel".into(),
            reaction_id: "reaction".into(),
            target: "target".into(),
            emoji: String::new(),
            removed: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        match serde_json::from_str(&json).unwrap() {
            Event::Reaction {
                reaction_id,
                target,
                removed,
                ..
            } => {
                assert_eq!(
                    (reaction_id.as_str(), target.as_str(), removed),
                    ("reaction", "target", true)
                );
            }
            _ => panic!("expected reaction event"),
        }
    }

    #[test]
    fn reply_commands_and_acknowledgements_preserve_message_ids() {
        let command = Command::Send {
            community_id: "community".into(),
            channel_id: "channel".into(),
            matrix_event_id: "$matrix".into(),
            reply_to: Some("vector-parent".into()),
            text: "reply".into(),
            attachment: Some(Attachment {
                name: "photo.png".into(),
                mime_type: "image/png".into(),
                data: Some("YWJj".into()),
            }),
        };
        let encoded = serde_json::to_string(&command).unwrap();
        let Command::Send {
            matrix_event_id,
            reply_to,
            attachment,
            ..
        } = serde_json::from_str(&encoded).unwrap()
        else {
            panic!("expected send command")
        };
        assert_eq!(matrix_event_id, "$matrix");
        assert_eq!(reply_to.as_deref(), Some("vector-parent"));
        assert_eq!(attachment.unwrap().data.as_deref(), Some("YWJj"));

        let event = Event::Sent {
            channel_id: "channel".into(),
            matrix_event_id,
            vector_event_id: "vector-reply".into(),
        };
        let encoded = serde_json::to_string(&event).unwrap();
        match serde_json::from_str(&encoded).unwrap() {
            Event::Sent {
                channel_id,
                matrix_event_id,
                vector_event_id,
            } => {
                assert_eq!(
                    (
                        channel_id.as_str(),
                        matrix_event_id.as_str(),
                        vector_event_id.as_str()
                    ),
                    ("channel", "$matrix", "vector-reply")
                );
            }
            _ => panic!("expected send acknowledgement"),
        }
        let event = Event::Message {
            channel_id: "channel".into(),
            vector_event_id: "vector-reply".into(),
            reply_to: Some("vector-parent".into()),
            reply_quote: Some("parent text".into()),
            sender: "alice".into(),
            text: "reply @roger".into(),
            mentions: vec![UserMention {
                start: 6,
                end: 12,
                npub: "npub1example".into(),
            }],
            attachment: None,
            part: 0,
            part_count: 1,
        };
        let encoded = serde_json::to_string(&event).unwrap();
        match serde_json::from_str(&encoded).unwrap() {
            Event::Message {
                vector_event_id,
                reply_to,
                reply_quote,
                mentions,
                ..
            } => {
                assert_eq!(vector_event_id, "vector-reply");
                assert_eq!(reply_to.as_deref(), Some("vector-parent"));
                assert_eq!(reply_quote.as_deref(), Some("parent text"));
                assert_eq!(mentions[0].start, 6);
                assert_eq!(mentions[0].end, 12);
                assert_eq!(mentions[0].npub, "npub1example");
            }
            _ => panic!("expected Vector message"),
        }
    }
}
