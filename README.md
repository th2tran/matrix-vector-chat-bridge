# Matrix-Vector Chat Bridge

Bidirectionally bridge text messages between Matrix rooms and Vector Concord
community channels. Multiple one-to-one room/channel mappings are supported.
Vector direct messages, files, edits, reactions, and voice channels are not bridged.

The bridge uses the Matrix SDK and Vector's official SDK in separate processes:
their current SQLite dependencies cannot be linked into one process. Both keep
persistent local stores. Vector handles channel encryption, membership, and
reconnection; the bridge does not implement Concord itself.

## Setup

1. Install a recent Rust toolchain, C/C++ build tools, `pkg-config`, SQLite, and
   OpenSSL development headers.
2. Copy `.env.example` to `.env` and `bridge-mappings.example.json` to
   `bridge-mappings.json`. Fill in the Matrix account credentials, the
   bot's Nostr `nsec`, and the mappings and invite links described below. An
   existing configuration using `MATRIX_ROOM_ID` and `VECTOR_TARGET_NPUB`
   must be migrated; those settings configure a DM, not a Vector channel.
3. Invite the Matrix bot to each mapped room. Give the Vector bot permission to
   read and send messages in each mapped channel. For private channels, also
   grant the bot access to the channel key.
4. Run `cargo run`. Cargo builds the Vector worker automatically and places it
   beside the bridge executable. The first build may take a while.

### Mapping rooms to channels

Edit `bridge-mappings.json`, a JSON array of mappings. Set
`BRIDGE_MAPPINGS_FILE` in `.env` to use a different file; relative paths are
resolved from the directory where you run the bridge. If you previously used
`BRIDGE_MAPPINGS` in `.env`, move its array into the JSON file and remove
that variable.

Replace the example IDs. In Vector, copy a channel link from its context menu;
its `https://vectorapp.io/go#c/<community_id>/<channel_id>` path contains both
64-character lowercase hex IDs. A Matrix room and a Vector channel may each
appear only once, but multiple channels may belong to the same community.
Mappings take effect on restart.

`VECTOR_INVITE_LINKS` is a JSON array of **community invite links**, not channel
links. The bot joins only mapped communities named by these links. Already
joined communities remain in `VECTOR_DATA_DIR`, so links may be removed after
joining. Invite links can grant access; keep them private.

```env
VECTOR_INVITE_LINKS='["https://vectorapp.io/invite/replace-me"]'
```

| Variable | Description |
| --- | --- |
| `MATRIX_HOMESERVER` | Matrix homeserver URL. |
| `MATRIX_USERNAME` | Matrix bot user ID or localpart. |
| `MATRIX_PASSWORD` | Matrix bot password. |
| `MATRIX_STORE_PATH` | Matrix state and E2EE store (default `./matrix_store`). |
| `NOSTR_NSEC` | Vector bot's Nostr secret key, `nsec` or hex. |
| `VECTOR_DATA_DIR` | Vector account and community state (default `./vector_store`). |
| `VECTOR_INVITE_LINKS` | JSON array of community invites (default `[]`). |
| `BRIDGE_MAPPINGS_FILE` | Path to the mapping JSON file (default `./bridge-mappings.json`). |

Use the community's configured relays; the previous `NOSTR_RELAYS` DM setting
is not used by the Vector SDK. Do not delete either store between runs. Keep
`.env`, both stores, mappings, and invite links private; the default paths are gitignored.

The bridge writes main-process and Vector worker logs to `./data/bridge.log`.
On startup, it retains the 10 previous generations as `bridge.log.1` through
`bridge.log.10`.

**Privacy:** bridging republishes messages to the other room's members. Both
audiences must be authorized to see the messages, even when both sides use
end-to-end encryption. The bridge only forwards new text messages and ignores
its own messages to avoid loops. Delivery is best effort; failed sends are
logged and are not retried.

## Release

Run `cargo build --release`, then deploy both
`target/release/matrix-vector-bridge` and
`target/release/vector-bridge-worker` in the same directory. Run the bridge
from the directory containing `.env`.
