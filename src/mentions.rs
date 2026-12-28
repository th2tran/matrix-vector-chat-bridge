use std::{collections::HashMap, fs, io::ErrorKind, path::Path};

use anyhow::{Context, Result, bail};
use matrix_sdk::ruma::{MatrixToUri, UserId, matrix_uri::MatrixId};
use nostr_sdk::prelude::{PublicKey, ToBech32};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;

#[derive(Default)]
pub struct UserMappings(HashMap<String, String>);

#[derive(Default)]
pub struct MatrixUserMappings(HashMap<String, String>);

pub struct VectorSender {
    pub label: String,
    pub matrix_user_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserMappingEntry {
    matrix_id: Option<String>,
    #[serde(default)]
    matrix_mentions: Vec<String>,
}

pub fn load_user_mappings(path: &Path) -> Result<(UserMappings, MatrixUserMappings)> {
    let json = match fs::read_to_string(path) {
        Ok(json) => json,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            for name in ["nostr-user-mappings.json", "matrix-user-mappings.json"] {
                let legacy = parent.join(name);
                if legacy
                    .try_exists()
                    .with_context(|| format!("failed to check {}", legacy.display()))?
                {
                    bail!(
                        "legacy user mapping file {} exists, but {} is missing; migrate the mappings to the combined file",
                        legacy.display(),
                        path.display()
                    );
                }
            }
            tracing::info!(
                "No user mapping file at {}; mapped mentions are disabled",
                path.display()
            );
            return Ok((UserMappings::default(), MatrixUserMappings::default()));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    parse_user_mappings(&json)
        .with_context(|| format!("invalid user mapping file {}", path.display()))
}

fn validate_matrix_mention(user: &str) -> Result<()> {
    let id = if user.contains(':') {
        user.to_owned()
    } else {
        format!("{user}:example.org")
    };
    if !user.starts_with('@') || UserId::parse(&id).is_err() {
        bail!("invalid Matrix user mapping key {user:?}");
    }
    Ok(())
}

fn parse_user_mappings(json: &str) -> Result<(UserMappings, MatrixUserMappings)> {
    let entries: HashMap<String, UserMappingEntry> = serde_json::from_str(json)?;
    let mut to_vector = HashMap::new();
    let mut to_matrix = HashMap::new();
    for (npub, entry) in entries {
        if !npub.starts_with("npub1") {
            bail!("user mapping key must be a Nostr npub: {npub:?}");
        }
        let public_key =
            PublicKey::parse(&npub).with_context(|| format!("invalid npub {npub:?}"))?;
        let npub = public_key.to_bech32()?;
        if entry.matrix_id.is_none() && entry.matrix_mentions.is_empty() {
            bail!("mapping for {npub} must contain a Matrix ID or mention alias");
        }
        if let Some(user_id) = entry.matrix_id.as_ref() {
            UserId::parse(user_id).with_context(|| format!("invalid Matrix user ID for {npub}"))?;
            if to_matrix.insert(npub.clone(), user_id.clone()).is_some() {
                bail!("duplicate mapping for {npub}");
            }
        }
        for user in entry.matrix_id.into_iter().chain(entry.matrix_mentions) {
            validate_matrix_mention(&user)?;
            if let Some(previous) = to_vector.insert(user.clone(), npub.clone()) {
                if previous != npub {
                    bail!("Matrix mention {user:?} maps to multiple npubs");
                }
            }
        }
    }
    Ok((UserMappings(to_vector), MatrixUserMappings(to_matrix)))
}

impl MatrixUserMappings {
    #[cfg(test)]
    pub(crate) fn parse(json: &str) -> Result<Self> {
        let mappings: HashMap<String, String> = serde_json::from_str(json)?;
        for (key, user_id) in &mappings {
            if !key.starts_with("npub1") {
                bail!("Matrix mapping key must be a Nostr npub: {key:?}");
            }
            PublicKey::parse(key).with_context(|| format!("invalid npub {key:?}"))?;
            UserId::parse(user_id).with_context(|| format!("invalid Matrix user ID for {key}"))?;
        }
        Ok(Self(mappings))
    }

    pub(crate) fn for_npub(&self, npub: &str) -> Option<&str> {
        self.0.get(npub).map(String::as_str)
    }
}

impl UserMappings {
    #[cfg(test)]
    pub(crate) fn parse(json: &str) -> Result<Self> {
        let mappings: HashMap<String, String> = serde_json::from_str(json)?;
        let mut result = HashMap::new();
        for (user, npub) in mappings {
            validate_matrix_mention(&user)?;
            if !npub.starts_with("npub1") {
                bail!("mapping for {user} must be a Nostr npub");
            }
            let public_key =
                PublicKey::parse(&npub).with_context(|| format!("invalid npub for {user}"))?;
            result.insert(user, public_key.to_bech32()?);
        }
        Ok(Self(result))
    }

    fn for_user(&self, user: &str) -> Option<&str> {
        self.0
            .get(user)
            .or_else(|| {
                user.split_once(':')
                    .and_then(|(local, _)| self.0.get(local))
            })
            .map(String::as_str)
    }

    pub(crate) fn vector_sender(
        &self,
        sender: &str,
        matrix_mappings: &MatrixUserMappings,
    ) -> VectorSender {
        let named = sender
            .strip_suffix(')')
            .and_then(|value| value.rsplit_once(" ("));
        let (name, npub) = named.unwrap_or(("", sender));
        if npub.starts_with("npub1") {
            let name = name.trim_start_matches('@');
            if let Ok(key) = PublicKey::parse(npub) {
                let Ok(npub) = key.to_bech32();
                if let Some(user_id) = matrix_mappings.for_npub(&npub) {
                    return VectorSender {
                        label: if name.is_empty() {
                            user_id.to_owned()
                        } else {
                            format!("@{name}")
                        },
                        matrix_user_id: Some(user_id.to_owned()),
                    };
                }
                if !name.is_empty() && !self.0.values().any(|mapped| mapped == &npub) {
                    return VectorSender {
                        label: format!("@{name}"),
                        matrix_user_id: None,
                    };
                }
            }
        }
        VectorSender {
            label: format!("[{sender}]"),
            matrix_user_id: None,
        }
    }

    fn replace_text(&self, text: &str) -> String {
        let mut out = String::new();
        let mut cursor = 0;
        for (at, ch) in text.char_indices() {
            if ch != '@' || at < cursor {
                continue;
            }
            if text[..at].chars().next_back().is_some_and(|c| {
                c.is_alphanumeric()
                    || matches!(
                        c,
                        '@' | '/' | '=' | '?' | '&' | '#' | '%' | '.' | '-' | '_' | '\\'
                    )
            }) {
                continue;
            }
            let remainder = &text[at..];
            let candidate = self
                .0
                .iter()
                .filter_map(|(key, npub)| {
                    let mut consumed = 0;
                    for expected in key.chars() {
                        let rest = &remainder[consumed..];
                        if expected.is_ascii_punctuation()
                            && rest.starts_with('\\')
                            && rest[1..].starts_with(expected)
                        {
                            consumed += 1;
                        }
                        if !remainder[consumed..].starts_with(expected) {
                            return None;
                        }
                        consumed += expected.len_utf8();
                    }
                    let tail = &remainder[consumed..];
                    let tail = tail.strip_prefix('\\').unwrap_or(tail);
                    let mut chars = tail.chars();
                    let boundary = match chars.next() {
                        Some(c)
                            if c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '@' | '/') =>
                        {
                            false
                        }
                        Some('.') if chars.next().is_some_and(|c| c.is_alphanumeric()) => false,
                        _ => true,
                    };
                    boundary.then_some((consumed, npub))
                })
                .max_by_key(|(consumed, _)| *consumed);
            if let Some((consumed, npub)) = candidate {
                out.push_str(&text[cursor..at]);
                out.push('@');
                out.push_str(npub);
                cursor = at + consumed;
            }
        }
        out.push_str(&text[cursor..]);
        out
    }

    pub fn convert(&self, markdown: &str) -> String {
        if self.0.is_empty() {
            return markdown.to_owned();
        }
        let mut replacements = Vec::new();
        let mut text_ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut protected = 0usize;
        for (event, range) in Parser::new_ext(markdown, Options::all()).into_offset_iter() {
            match event {
                Event::Start(Tag::Link { dest_url, .. }) if protected == 0 => {
                    if let Ok(uri) = MatrixToUri::parse(&dest_url) {
                        if let MatrixId::User(user) = uri.id() {
                            if let Some(npub) = self.for_user(user.as_str()) {
                                replacements.push((range.clone(), format!("@{npub}")));
                            }
                        }
                    }
                    protected += 1;
                }
                Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_)) => {
                    protected += 1
                }
                Event::End(TagEnd::Link | TagEnd::Image | TagEnd::CodeBlock) => protected -= 1,
                Event::Text(_) if protected == 0 => {
                    if let Some(last) = text_ranges.last_mut().filter(|last| {
                        last.end == range.start
                            || (last.end < range.start && &markdown[last.end..range.start] == "\\")
                    }) {
                        last.end = range.end;
                    } else {
                        let start = if range.start > 0
                            && markdown.as_bytes()[range.start - 1] == b'\\'
                            && markdown[range.clone()]
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_punctuation())
                        {
                            range.start - 1
                        } else {
                            range.start
                        };
                        text_ranges.push(start..range.end);
                    }
                }
                _ => {}
            }
        }
        for range in text_ranges {
            let original = &markdown[range.clone()];
            let converted = self.replace_text(original);
            if converted != original {
                replacements.push((range, converted));
            }
        }
        replacements.sort_by_key(|(range, _)| range.start);
        let mut result = String::new();
        let mut cursor = 0;
        for (range, replacement) in replacements {
            if range.start < cursor {
                continue;
            }
            result.push_str(&markdown[cursor..range.start]);
            result.push_str(&replacement);
            cursor = range.end;
        }
        result.push_str(&markdown[cursor..]);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::Keys;

    #[test]
    fn formats_sender_with_unmapped_npub_as_display_name() {
        let npub = "npub10unfk7ljxnkqqtc5rklgrf5732crycv3lzmjza96da4aha00532qjtscra";
        let sender = format!("Thanh-Hai Tran ({npub})");
        let empty = UserMappings::default();
        let no_matrix = MatrixUserMappings::default();
        assert_eq!(
            empty.vector_sender(&sender, &no_matrix).label,
            "@Thanh-Hai Tran"
        );
        assert_eq!(
            empty.vector_sender(&format!("@{sender}"), &no_matrix).label,
            "@Thanh-Hai Tran"
        );
        let mappings =
            UserMappings::parse(&serde_json::json!({"@th2tran": npub}).to_string()).unwrap();
        assert_eq!(
            mappings.vector_sender(&sender, &no_matrix).label,
            format!("[{sender}]")
        );
        assert_eq!(
            empty.vector_sender(npub, &no_matrix).label,
            format!("[{npub}]")
        );
        assert_eq!(
            empty
                .vector_sender("Alice (npub1invalid)", &no_matrix)
                .label,
            "[Alice (npub1invalid)]"
        );
        assert_eq!(empty.vector_sender("Vector", &no_matrix).label, "[Vector]");

        let matrix = MatrixUserMappings::parse(
            &serde_json::json!({ npub: "@alice:example.org" }).to_string(),
        )
        .unwrap();
        let linked = mappings.vector_sender(&sender, &matrix);
        assert_eq!(linked.label, "@Thanh-Hai Tran");
        assert_eq!(linked.matrix_user_id.as_deref(), Some("@alice:example.org"));
        let no_name = empty.vector_sender(npub, &matrix);
        assert_eq!(no_name.label, "@alice:example.org");
        assert_eq!(
            no_name.matrix_user_id.as_deref(),
            Some("@alice:example.org")
        );
    }

    #[test]
    fn validates_matrix_mappings_and_handles_missing_file() {
        assert!(MatrixUserMappings::parse(r#"{"@Alice":"@alice:example.org"}"#).is_err());
        assert!(MatrixUserMappings::parse(r#"{"Alice":"@alice:example.org"}"#).is_err());
        assert!(MatrixUserMappings::parse(r#"{"@":"@alice:example.org"}"#).is_err());
        assert!(MatrixUserMappings::parse(r#"{"@Alice":"alice"}"#).is_err());
        assert!(MatrixUserMappings::parse(r#"{"@Alice":42}"#).is_err());
        assert!(MatrixUserMappings::parse(r#"{"npub1invalid":"@alice:example.org"}"#).is_err());
    }

    #[test]
    fn converts_mentions_and_matrix_links_without_touching_code_or_other_links() {
        let npub = Keys::generate().public_key().to_bech32().unwrap();
        let other = Keys::generate().public_key().to_bech32().unwrap();
        let mappings = UserMappings::parse(
            &serde_json::json!({
                "@alice": npub,
                "@alice:other.org": other
            })
            .to_string(),
        )
        .unwrap();
        let input = "Hi @alice, @alice:other.org! @alice2 @alice:unknown.org x@alice \\@alice @alice\\_name `@alice` [@alice](https://example.org/@alice) [Alice](https://matrix.to/#/%40alice%3Aother.org) [Bob](https://matrix.to/#/@bob:example.org)";
        let output = mappings.convert(input);
        assert_eq!(
            output,
            format!(
                "Hi @{npub}, @{other}! @alice2 @alice:unknown.org x@alice \\@alice @alice\\_name `@alice` [@alice](https://example.org/@alice) @{other} [Bob](https://matrix.to/#/@bob:example.org)"
            )
        );
    }

    #[test]
    fn validates_config_and_handles_missing_file() {
        let npub = Keys::generate().public_key().to_bech32().unwrap();
        assert!(UserMappings::parse(&format!(r#"{{"alice":"{npub}"}}"#)).is_err());
        assert!(UserMappings::parse(r#"{"@alice":"npub1invalid"}"#).is_err());
        assert!(UserMappings::parse(r#"{"@alice":42}"#).is_err());
        assert!(UserMappings::parse(&format!(r#"{{"@alice:example.org":"{npub}"}}"#)).is_ok());
    }

    #[test]
    fn combined_mappings_support_both_directions_and_alias_only_entries() {
        let npub = Keys::generate().public_key().to_bech32().unwrap();
        let alias_only = Keys::generate().public_key().to_bech32().unwrap();
        let json = serde_json::json!({
            npub.clone(): {
                "matrix_id": "@alice:example.org",
                "matrix_mentions": ["@Alice_Vector"]
            },
            alias_only.clone(): { "matrix_mentions": ["@other"] }
        });
        let (to_vector, to_matrix) = parse_user_mappings(&json.to_string()).unwrap();
        assert_eq!(
            to_vector.convert("@Alice_Vector @alice:example.org @other"),
            format!("@{npub} @{npub} @{alias_only}")
        );
        assert_eq!(to_matrix.for_npub(&npub), Some("@alice:example.org"));
        assert_eq!(to_matrix.for_npub(&alias_only), None);
        assert_eq!(
            to_vector
                .vector_sender(&format!("Alice ({npub})"), &to_matrix)
                .matrix_user_id
                .as_deref(),
            Some("@alice:example.org")
        );
    }

    #[test]
    fn combined_mappings_reject_invalid_entries_and_conflicts() {
        let first = Keys::generate().public_key().to_bech32().unwrap();
        let second = Keys::generate().public_key().to_bech32().unwrap();
        for invalid in [
            serde_json::json!({"not-an-npub": {"matrix_id": "@alice:example.org"}}),
            serde_json::json!({"npub1invalid": {"matrix_id": "@alice:example.org"}}),
            serde_json::json!({first.clone(): {"matrix_id": "@alice"}}),
            serde_json::json!({first.clone(): {"matrix_mentions": ["alice"]}}),
            serde_json::json!({first.clone(): {}}),
            serde_json::json!({first.clone(): {"matrix_id": "@alice:example.org", "typo": 1}}),
            serde_json::json!({
                first.clone(): {"matrix_mentions": ["@alice"]},
                second.clone(): {"matrix_mentions": ["@alice"]}
            }),
            serde_json::json!({
                first.clone(): {"matrix_id": "@alice:example.org"},
                second.clone(): {"matrix_mentions": ["@alice:example.org"]}
            }),
        ] {
            assert!(
                parse_user_mappings(&invalid.to_string()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn missing_combined_file_detects_legacy_configuration() {
        let dir = std::env::temp_dir().join(format!(
            "bridge-user-mappings-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("user-mappings.json");
        let (to_vector, to_matrix) = load_user_mappings(&path).unwrap();
        assert!(to_vector.0.is_empty());
        assert!(to_matrix.0.is_empty());
        let legacy = dir.join("nostr-user-mappings.json");
        fs::write(&legacy, "{}").unwrap();
        let error = match load_user_mappings(&path) {
            Err(error) => error,
            Ok(_) => panic!("missing combined configuration unexpectedly accepted"),
        };
        assert!(error.to_string().contains("migrate"));
        fs::write(&path, "{}").unwrap();
        assert!(load_user_mappings(&path).is_ok());
        fs::remove_file(path).unwrap();
        fs::remove_file(legacy).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn converts_formatted_matrix_mentions_and_preserves_reply_fallback_and_code() {
        use matrix_sdk::ruma::events::room::message::FormattedBody;

        let npub = Keys::generate().public_key().to_bech32().unwrap();
        let mappings =
            UserMappings::parse(&serde_json::json!({ "@alice:example.org": npub }).to_string())
                .unwrap();
        let html = FormattedBody::html(
            r#"<mx-reply><blockquote>@alice:example.org</blockquote></mx-reply><p>Hello <a href="https://matrix.to/#/@alice:example.org">Alice</a> <code>@alice:example.org</code></p>"#,
        );
        let message =
            crate::matrix_to_vector_message("sender", "fallback", Some(&html), true, &mappings);
        assert_eq!(
            message,
            format!("[sender]:\n\nHello @{npub} `@alice:example.org`")
        );
    }

    #[test]
    fn converts_localparts_with_underscores_in_plain_and_formatted_text() {
        use matrix_sdk::ruma::events::room::message::FormattedBody;

        let npub = Keys::generate().public_key().to_bech32().unwrap();
        let mappings =
            UserMappings::parse(&serde_json::json!({ "@alice_name": npub }).to_string()).unwrap();
        assert_eq!(
            mappings.convert("hello @alice_name"),
            format!("hello @{npub}")
        );
        let html = FormattedBody::html("<p>hello @alice_name</p>");
        assert_eq!(
            crate::matrix_to_vector_message("sender", "", Some(&html), false, &mappings),
            format!("[sender]:\n\nhello @{npub}")
        );
    }
}
