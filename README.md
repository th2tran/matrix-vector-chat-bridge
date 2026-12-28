# Matrix-Vector Chat Bridge

Bidirectionally bridge messages, edits, and deletions between Matrix rooms and
Vector Concord community channels. Multiple one-to-one room/channel mappings
are supported. Vector direct messages and voice channels are not bridged.

The bridge uses the Matrix SDK and Vector's official SDK in separate processes:
their current SQLite dependencies cannot be linked into one process. Both keep
persistent local stores. Vector handles channel encryption, membership, and
reconnection; the bridge does not implement Concord itself.

## Features

- **Multiple bridges:** Map multiple Matrix rooms to Vector community text
  channels, with one room per channel and multiple channels per community.
  Public and private channels are supported when the bot has access and the
  required keys. Vector direct messages and voice channels are not bridged.
- **Messages and replies:** Forward new messages in both directions. Replies
  to bridged text messages retain their native reply relationship when the
  parent can be found; otherwise, the bridge forwards the reply without the
  relationship and includes a quote when available.
- **Formatting:** Translate Matrix formatted HTML to Vector Markdown and
  render Vector Markdown as Matrix HTML for messages, captions, and edits.
  Common formatting includes emphasis, links, lists, headings, quotes, and
  code. Platform-specific formatting may not translate exactly.
- **Mentions and sender identity:** Map Matrix user mentions to Vector npubs
  and Vector npubs to Matrix user links using one optional mapping file.
  Plain Vector `@UserName` mentions link to the same localpart on the Matrix
  bot's homeserver. Mapped Vector senders link to their Matrix users; other
  senders retain a display label. Profile names are not verified identities.
- **Emoji:** Preserve Unicode emoji and convert recognized standard shortcodes
  such as `:fire:` on both sides. Unknown or custom image emoji shortcodes are
  left as text; custom emoji images are not bridged.
- **Attachments:** Transfer images, audio, video, and other files in both
  directions, including captions and encrypted Matrix media. Multiple Vector
  attachments become separate Matrix messages, with the caption on the first.
  A configurable per-file size limit defaults to 20 MiB; unavailable or
  oversized files are replaced with a notice while retaining the caption.
- **Edits:** Mirror edits to bridged text and media captions in both
  directions, updating the original destination message. Attachment
  replacement and adding or removing attachments are not bridged.
- **Deletions:** Mirror message deletions and Matrix redactions in both
  directions, including image and other attachment messages. Deleting a
  Matrix part of a multi-attachment Vector post also removes its other
  bridged Matrix parts. Deleting another user's Vector post requires the
  appropriate community permissions and role hierarchy.
- **Reactions:** Forward standard emoji reactions and their removal in both
  directions. Reactions appear under the bridge account; identical reactions
  from multiple people share one bridged reaction until the last is removed.
  Custom image reactions and reactions to unbridged messages are not bridged;
  reactions missed while the bridge is offline are not reconciled.
- **Membership and sessions:** Optionally restore or join mapped Vector
  communities from invite links. Support encrypted Matrix rooms and persist
  Vector state, the Matrix login session and encryption store, and message
  mappings across restarts.
- **Loop prevention and operations:** Track bridged events to suppress echoes
  and duplicates while allowing messages from other Matrix devices on the
  bridge account. Log bridge and worker activity with rotation. Delivery is
  best effort: failures are logged and are not automatically retried.

The bridge republishes content to the destination audience, even for encrypted
rooms and channels; both audiences must be authorized to receive it.

## Setup

1. Install a recent Rust toolchain, C/C++ build tools, `pkg-config`, SQLite, and
   OpenSSL development headers.
2. Copy `.env.example` to `.env` and `bridge-mappings.example.json` to
   `bridge-mappings.json`. Fill in the Matrix account credentials, the
   bot's Nostr `nsec`, and the mappings and invite links described below. An
   existing configuration using `MATRIX_ROOM_ID` and `VECTOR_TARGET_NPUB`
   must be migrated; those settings configure a DM, not a Vector channel.
3. Invite the Matrix bot to each mapped room. Join the Vector bot account to
   each mapped community using a Vector client or the public invite links below,
   and give it permission to read and send messages in each mapped channel. For
   private channels, also grant the bot access to the channel key.
4. Run `cargo run`. Cargo builds the Vector worker automatically and places it
   beside the bridge executable. The first build may take a while.

For development, install `cargo-watch` with `cargo install cargo-watch`, then run
`cargo watch -x run` to rebuild and restart on source changes. Stop any existing
bridge instance first; only one instance should use the Matrix store.

In interactive Bash shells, `cargo build`, `cargo check`, and `cargo test`
automatically increment the package version in `Cargo.toml` and `Cargo.lock`
when run from this repository or one of its subdirectories. The default bump is
patch; set `CARGO_VERSION_BUMP=major`, `minor`, or `patch` for a specific bump
(for example, `CARGO_VERSION_BUMP=minor cargo build`). Major bumps reset minor
and patch to zero; minor bumps reset patch to zero. This hook is loaded from
`~/.bashrc`; open a new shell or run `source ~/.bashrc` to enable it. Other
Cargo commands and commands run outside this repository do not bump the version.

### Debugging in Visual Studio Code

1. Stop any running bridge or `cargo watch` session. Only one instance should
   use the Matrix store.
2. Install the **CodeLLDB** extension and run `cargo build` from the project
   root. This also builds the Vector worker.
3. Create `.vscode/launch.json`:

   ```json
   {
     "version": "0.2.0",
     "configurations": [{
       "name": "Debug bridge",
       "type": "lldb",
       "request": "launch",
       "program": "${workspaceFolder}/target/debug/matrix-vector-bridge",
       "cwd": "${workspaceFolder}"
     }]
   }
   ```

   On Windows, append `.exe` to the program path.
4. Set a breakpoint in `src/main.rs`, press **F5**, and reproduce the issue.
   Inspect values in the Variables panel. This configuration debugs the Matrix
   bridge process, not the separate Vector worker.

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

### Mapping users and mentions

Optionally copy `user-mappings.example.json` to `user-mappings.json`. Each
key is a valid Vector user's Nostr `npub`. Its optional `matrix_id` is the full
Matrix ID used for Vector-to-Matrix sender and mention links. Its optional
`matrix_mentions` array contains Matrix `@localpart` or full-ID aliases to
convert to that npub when bridging to Vector. The `matrix_id` itself is also
recognized in Matrix-to-Vector mentions. Each entry must have a Matrix ID,
at least one mention alias, or both; an alias cannot map to multiple npubs.

Full IDs take precedence over localpart aliases for Matrix user links, and
localpart aliases for links apply to all homeservers. Plain-text mentions must
match an ID or alias exactly. Use full IDs to distinguish users. Mapped
mentions in Matrix text, replies, captions, and edits become Vector `@npub...`
mentions. The Vector SDK recognizes the npub in message content; it does not
add a separate Nostr `p` tag for user mentions.

Mapped Vector mentions and senders become Matrix user links when a `matrix_id`
is configured. Unmapped Vector npub mentions remain plain text. Plain Vector
`@UserName` mentions without an npub link to the same localpart on the bot's
homeserver. Mentions inside code and existing links are left unchanged.
Changes take effect on restart; malformed mappings prevent startup.
If the file is missing, mapped mentions are disabled unless an existing
legacy configuration is detected, in which case startup reports a migration
error.

### Switching the Matrix bridge account

The Matrix store and saved session are tied to the configured account and
device. To switch accounts:

1. Stop the bridge. Back up the existing `MATRIX_STORE_PATH`, including its
   session, encryption state, and `.bridge-origins.sqlite3` journal. Keep the
   backup private.
2. Update `MATRIX_USERNAME` and `MATRIX_PASSWORD` in `.env`, and set
   `MATRIX_STORE_PATH` to a new, empty, writable directory outside the
   repository. Update `MATRIX_HOMESERVER` too if the new account uses a
   different homeserver.
3. Invite the new account to every mapped Matrix room and have it join.
   Ensure it has the required room permissions. For encrypted rooms, verify
   its new device and ensure it receives the room keys.
4. Leave `VECTOR_DATA_DIR` and `NOSTR_NSEC` unchanged, then restart the bridge.

The new store starts with an empty message journal. Replies, edits, deletions,
and reactions involving messages bridged before the switch may not
synchronize. Keep the old store if you need to switch back; do not reuse it
with the new account or delete only its session file.

### Community invites

`VECTOR_INVITE_LINKS` is an optional JSON array of **community invite links**
copied from Vector, not channel links or the community and channel IDs used in
the mapping file. Each invite must be for a community listed in
`bridge-mappings.json`. The bot previews each invite and checks its existing
membership. If membership is not stored locally, it attempts to restore the
account's communities and then joins using the invite if still absent. Joining
can publish a membership event and consume an invite. If synchronization or
joining fails, startup fails. An invalid invite or an invite for an unmapped
community also prevents startup.
An error mentioning "invite 1" refers to the first entry in the array.

Replace the placeholder below with a real community invite; it is not itself
a valid invite:

```env
VECTOR_INVITE_LINKS='["https://vectorapp.io/invite/replace-me"]'
```

For multiple communities, include one invite per community in the array, or
use `VECTOR_INVITE_LINKS='[]'` or omit the variable. Joined communities are
stored in `VECTOR_DATA_DIR`; keep that store between runs. The bot still needs
access to each mapped channel, including its key for private channels. Invite
links can grant access; keep them private.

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
| `MAX_ATTACHMENT_SIZE_MiB` | Maximum size per attachment in MiB (default `20`). |

Use the community's configured relays; the previous `NOSTR_RELAYS` DM setting
is not used by the Vector SDK. Do not delete either store between runs. Keep
`.env`, both stores, mappings, and invite links private; the default paths are gitignored.

The bridge saves its Matrix login session in `.matrix-session.json` inside
`MATRIX_STORE_PATH` and restores it on restart with the same encryption store.
This file contains an access token: keep it private, and back it up together
with the store. On Unix it is created with owner-only permissions. Use the same
homeserver and username configuration when restoring it.

The bridge also keeps `.bridge-origins.sqlite3` in the Matrix store to identify
messages it sent. This allows messages sent from another Matrix device on the
same account to be forwarded without echoing bridged messages. Keep the journal
with the store and run only one bridge instance per store. If a Matrix send
fails with an uncertain outcome and its echo cannot be identified, the bridge
logs a warning and does not forward ambiguous messages from its own account in
that room until the send is resolved.

Replies to successfully bridged text messages use native reply relationships on
both platforms. Message ID mappings are kept in the same journal across
restarts and are scoped to each mapped room and channel. A reply may wait up to
30 seconds for an in-flight parent to be bridged. If its parent has no mapping
(for example, because it predates the bridge), the reply is sent without a
native relationship, with a plain-text quote if the original text is available;
the bridge logs a warning. Failed sends are not retried.

Images, audio, video, and other files are bridged in both directions, including
captions. A Vector message containing multiple attachments is sent as separate
Matrix messages, with its caption on the first. Attachments exceeding
`MAX_ATTACHMENT_SIZE_MiB`, or unavailable during transfer, are replaced with a
notice and the caption is retained. The limit must be a positive whole number.
The Vector SDK cannot send empty files; those are reported as unavailable.
Matrix media downloads use the authenticated media endpoint and do not follow
redirects. Files are re-uploaded to the destination service; keep both
audiences authorized to receive them.

Text edits and media-caption edits are bridged in both directions. Editing a
bridged message changes the original message rather than sending a second
message. Attachment changes, attachment replacement, and adding or removing
attachments are not bridged. Edits to unmapped or pre-bridge messages are
ignored. Edits sent through the bridge account are ignored to prevent loops.

Message deletions are bridged in both directions. Deleting any Matrix message
part associated with a Vector post deletes the Vector post and removes its
other bridged Matrix attachment parts. Vector deletions redact all corresponding
Matrix messages. To delete another user's Vector post, the bridge needs the
community's message-management permission and must outrank that author;
otherwise the deletion fails and is logged.

Markdown formatting is bridged for text, captions, and edits. Vector Markdown
is rendered as Matrix HTML, and Matrix formatted HTML is converted to Markdown
for Vector. Common formatting such as emphasis, links, lists, headings, quotes,
and code is supported; platform-specific formatting may not translate exactly.
Matrix plain-text messages are forwarded as written. Raw HTML in Vector messages
is treated as text rather than passed through as HTML.

Standard emoji reactions to bridged messages are forwarded in both directions.
They appear under the bridge account rather than the original reactor, and
multiple people reacting with the same emoji share one bridged reaction.
Removing the last such reaction removes the bridged reaction; an existing
Vector reaction belonging to the bridge account is left untouched. Custom
image emoji and reactions to messages without a bridge mapping are not bridged.
As with messages, reactions from the Vector bridge account itself are ignored
to prevent echoes. Only reactions observed while the bridge is running are
counted; older or missed reactions are not reconciled. Failed reaction sends
or removals are logged, not retried.

Stores created before session persistence do not contain this session file and
cannot automatically recover their original device session. If login fails with
a device mismatch, keep the old store and configure a new, empty store; the new
device may need verification and recovery of encryption keys. If a saved
session is invalid or revoked, the bridge reports the error rather than silently
creating a new device.

The bridge writes main-process and Vector worker logs to the console (stderr)
and `./data/bridge.log`. On startup, it retains the 10 previous generations as
`bridge.log.1` through `bridge.log.10`.

**Privacy:** bridging republishes messages to the other room's members. Both
audiences must be authorized to see the messages, even when both sides use
end-to-end encryption. The bridge forwards new messages and mirrors edits and
deletions, while ignoring its own bridged messages to avoid loops. Vector
messages with an npub and Matrix ID in `user-mappings.json` link the sender's
profile name to the mapped Matrix user. Otherwise, they show `@` followed by
the sender's profile name when their npub is not in `user-mappings.json`, or
retain the existing bracketed sender label. If no profile name is available,
the mapped Matrix ID or the npub is shown. Profile names are not verified
identities. Vector user
mentions also include the resolved profile name alongside the npub when
available. Unicode emoji are
preserved, and recognized GitHub-style standard shortcodes such as `:fire:`
are converted to Unicode on both sides. Unknown and custom image emoji
shortcodes are left as text; custom emoji images are not bridged. Shortcodes in
code and links are preserved. When a Matrix message uses the same shortcode for
an image or protected text and a standard emoji, it is left unchanged to avoid
altering the protected content. Delivery is best effort; failed sends are logged
and are not retried.

## Release

Run `cargo build --release`, then deploy both
`target/release/matrix-vector-bridge` and
`target/release/vector-bridge-worker` in the same directory. Run the bridge
from the directory containing `.env`.
