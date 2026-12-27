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
        text: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Ready,
    Message {
        channel_id: String,
        sender: String,
        text: String,
    },
}
