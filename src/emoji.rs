use std::collections::HashSet;

pub fn reaction(value: &str) -> Option<String> {
    let value = match value {
        "+" => "👍",
        "-" => "👎",
        _ => value,
    };
    let converted = convert_shortcodes(value, &HashSet::new());
    emojis::get(&converted).map(|emoji| emoji.as_str().to_owned())
}

pub fn convert_shortcodes(text: &str, custom: &HashSet<String>) -> String {
    let mut output = String::with_capacity(text.len());
    let mut offset = 0;
    while offset < text.len() {
        let remaining = &text[offset..];
        if remaining.starts_with("https://")
            || remaining.starts_with("http://")
            || remaining.starts_with("www.")
        {
            let len = remaining
                .find(char::is_whitespace)
                .unwrap_or(remaining.len());
            output.push_str(&remaining[..len]);
            offset += len;
            continue;
        }
        let ch = remaining.chars().next().unwrap();
        if ch == '\\' {
            let len = remaining
                .chars()
                .nth(1)
                .map_or(1, |next| 1 + next.len_utf8());
            output.push_str(&remaining[..len]);
            offset += len;
            continue;
        }
        if ch == '`' {
            let ticks = remaining.bytes().take_while(|b| *b == b'`').count();
            let fence = "`".repeat(ticks);
            let after = &remaining[ticks..];
            let end = after
                .match_indices(&fence)
                .find(|(index, _)| {
                    (*index == 0 || after.as_bytes()[index - 1] != b'`')
                        && after.as_bytes().get(index + ticks) != Some(&b'`')
                })
                .map_or(remaining.len(), |(index, _)| ticks + index + ticks);
            output.push_str(&remaining[..end]);
            offset += end;
            continue;
        }
        if ch == ':' {
            if let Some(end) = remaining[1..].find(':').map(|pos| pos + 1) {
                let name = &remaining[1..end];
                let before = text[..offset].chars().next_back();
                let after = remaining[end + 1..].chars().next();
                let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '/' | '\\');
                if !name.is_empty()
                    && name.len() <= 128
                    && !before.is_some_and(is_word)
                    && !after.is_some_and(is_word)
                    && !custom.contains(name)
                {
                    if let Some(emoji) = emojis::get_by_shortcode(name) {
                        output.push_str(emoji.as_str());
                        offset += end + 1;
                        continue;
                    }
                }
            }
        }
        output.push(ch);
        offset += ch.len_utf8();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_standard_shortcodes_and_keeps_unicode() {
        assert_eq!(
            convert_shortcodes("Hi :fire: :+1: :heart: 👩🏽‍💻 :unknown:", &HashSet::new()),
            "Hi 🔥 👍 ❤️ 👩🏽‍💻 :unknown:"
        );
        assert_eq!(convert_shortcodes(":fire::fire:", &HashSet::new()), "🔥🔥");
    }

    #[test]
    fn reactions_accept_only_standard_emoji() {
        assert_eq!(reaction(":fire:").as_deref(), Some("🔥"));
        assert_eq!(reaction("+").as_deref(), Some("👍"));
        assert_eq!(reaction("👩🏽‍💻").as_deref(), Some("👩🏽‍💻"));
        assert_eq!(reaction(":custom:"), None);
        assert_eq!(reaction("hello"), None);
    }

    #[test]
    fn preserves_custom_emoji_code_links_and_escaped_shortcodes() {
        let custom = HashSet::from(["fire".to_owned()]);
        assert_eq!(
            convert_shortcodes(
                ":fire: :rocket: `:rocket:` ```\n:rocket:\n``` https://example.org/:rocket: \\:rocket: word:rocket:word",
                &custom
            ),
            ":fire: 🚀 `:rocket:` ```\n:rocket:\n``` https://example.org/:rocket: \\:rocket: word:rocket:word"
        );
    }
}
