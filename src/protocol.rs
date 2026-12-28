use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "VECTOR_BRIDGE:";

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
    },
    Sent {
        channel_id: String,
        matrix_event_id: String,
        vector_event_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_commands_and_acknowledgements_preserve_message_ids() {
        let command = Command::Send {
            community_id: "community".into(),
            channel_id: "channel".into(),
            matrix_event_id: "$matrix".into(),
            reply_to: Some("vector-parent".into()),
            text: "reply".into(),
        };
        let encoded = serde_json::to_string(&command).unwrap();
        let Command::Send {
            matrix_event_id,
            reply_to,
            ..
        } = serde_json::from_str(&encoded).unwrap();
        assert_eq!(matrix_event_id, "$matrix");
        assert_eq!(reply_to.as_deref(), Some("vector-parent"));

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
            text: "reply".into(),
        };
        let encoded = serde_json::to_string(&event).unwrap();
        match serde_json::from_str(&encoded).unwrap() {
            Event::Message {
                vector_event_id,
                reply_to,
                reply_quote,
                ..
            } => {
                assert_eq!(vector_event_id, "vector-reply");
                assert_eq!(reply_to.as_deref(), Some("vector-parent"));
                assert_eq!(reply_quote.as_deref(), Some("parent text"));
            }
            _ => panic!("expected Vector message"),
        }
    }
}
