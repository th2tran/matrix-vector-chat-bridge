use std::{collections::HashMap, fs, io::ErrorKind, path::Path};

use anyhow::{Context, Result, bail};
use matrix_sdk::ruma::{MatrixToUri, UserId, matrix_uri::MatrixId};
use nostr_sdk::prelude::{PublicKey, ToBech32};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

#[derive(Default)]
pub struct UserMappings(HashMap<String, String>);

impl UserMappings {
    pub fn load(path: &Path) -> Result<Self> {
        let json = match fs::read_to_string(path) {
            Ok(json) => json,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                tracing::info!(
                    "No Nostr user mapping file at {}; mentions are disabled",
                    path.display()
                );
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        Self::parse(&json)
            .with_context(|| format!("invalid Nostr user mapping file {}", path.display()))
    }

    pub(crate) fn parse(json: &str) -> Result<Self> {
        let mappings: HashMap<String, String> = serde_json::from_str(json)?;
        let mut result = HashMap::new();
        for (user, npub) in mappings {
            let id = if user.contains(':') {
                user.clone()
            } else {
                format!("{user}:example.org")
            };
            if !user.starts_with('@') || UserId::parse(&id).is_err() {
                bail!("invalid Matrix user mapping key {user:?}");
            }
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

    pub(crate) fn matrix_user_for_npub(&self, npub: &str) -> Option<&str> {
        let mut full_ids = self.0.iter().filter_map(|(user, mapped_npub)| {
            (mapped_npub == npub && user.contains(':')).then_some(user.as_str())
        });
        if let Some(user) = full_ids.next() {
            return full_ids.next().is_none().then_some(user);
        }

        let mut localparts = self.0.iter().filter_map(|(user, mapped_npub)| {
            (mapped_npub == npub && !user.contains(':')).then_some(user.as_str())
        });
        let user = localparts.next()?;
        localparts.next().is_none().then_some(user)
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
        assert!(
            UserMappings::load(Path::new("/nonexistent-nostr-user-mappings-test.json"))
                .unwrap()
                .0
                .is_empty()
        );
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
