use htmd::{
    HtmlToMarkdown,
    element_handler::{Element, Handlers},
    options::{NestingDepthLimit, Options as HtmlOptions},
};
use matrix_sdk::ruma::{
    UserId,
    events::room::message::{FormattedBody, MessageFormat},
};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};

use crate::{mentions::MatrixUserMappings, protocol::UserMention};

pub fn matrix_to_markdown(body: &str, formatted: Option<&FormattedBody>, is_reply: bool) -> String {
    let Some(formatted) = formatted.filter(|body| body.format == MessageFormat::Html) else {
        return body.to_owned();
    };
    let options = HtmlOptions {
        nesting_depth_limit: NestingDepthLimit::Error(100),
        bare_pre_as_code_block: true,
        ..Default::default()
    };
    let mut builder = HtmlToMarkdown::builder().options(options).add_handler(
        vec!["img"],
        |_: &dyn Handlers, element: &Element<'_>| {
            Some(
                element
                    .node
                    .attr("alt")
                    .map(|alt| alt.to_string())
                    .unwrap_or_default()
                    .into(),
            )
        },
    );
    if is_reply {
        builder = builder.skip_tags(vec!["mx-reply"]);
    }
    let markdown = match builder.build().convert(formatted.body.as_str()) {
        Ok(markdown) => markdown,
        Err(error) => {
            tracing::warn!("Cannot convert Matrix formatted message to Markdown: {error}");
            return body.to_owned();
        }
    };
    if markdown.is_empty() && !body.is_empty() {
        tracing::warn!("Matrix formatted message produced no Markdown; using plain text");
        body.to_owned()
    } else {
        markdown
    }
}

pub fn markdown_to_html(markdown: &str) -> String {
    let events = Parser::new_ext(markdown, markdown_options()).map(|event| match event {
        Event::Html(text) | Event::InlineHtml(text) => Event::Text(text),
        Event::SoftBreak => Event::HardBreak,
        other => other,
    });
    let mut result = String::new();
    html::push_html(&mut result, events);
    result
}

pub fn escape_text(text: &str) -> String {
    let mut result = String::new();
    html::push_html(&mut result, std::iter::once(Event::Text(text.into())));
    result
}

fn markdown_options() -> Options {
    Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES
}

fn matrix_user_url(user_id: &str) -> String {
    let mut url = String::from("https://matrix.to/#/");
    for byte in user_id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'@' | b':' | b'-' | b'.' | b'_' | b'~') {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(url, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    url
}

fn link_user_mentions(
    markdown: &str,
    mentions: &[UserMention],
    mappings: &MatrixUserMappings,
    server_name: &str,
) -> String {
    let protected: Vec<_> = Parser::new_ext(markdown, markdown_options())
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_))
            | Event::Code(_)
            | Event::Html(_)
            | Event::InlineHtml(_) => Some(range),
            _ => None,
        })
        .collect();
    let mut replacements = Vec::new();
    let mut ordered: Vec<_> = mentions.iter().collect();
    ordered.sort_by_key(|mention| mention.start);
    let mut cursor = 0;
    for mention in ordered {
        let Some(label) = markdown.get(mention.start..mention.end) else {
            tracing::warn!("Ignoring Vector mention with invalid text range");
            continue;
        };
        if mention.start < cursor || !label.starts_with('@') || label.len() < 2 {
            tracing::warn!("Ignoring invalid or overlapping Vector mention");
            continue;
        }
        cursor = mention.end;
        let Some(user_id) = mappings.for_npub(&mention.npub) else {
            continue;
        };
        if protected
            .iter()
            .any(|range| mention.start < range.end && range.start < mention.end)
        {
            continue;
        }
        let mut escaped_label = String::new();
        for ch in label.chars() {
            if ch.is_ascii_punctuation() {
                escaped_label.push('\\');
            }
            escaped_label.push(ch);
        }
        replacements.push((
            mention.start..mention.end,
            format!("[{escaped_label}]({})", matrix_user_url(user_id)),
        ));
    }

    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut depth = 0;
    for (event, range) in Parser::new_ext(markdown, markdown_options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_)) => depth += 1,
            Event::End(TagEnd::Link | TagEnd::Image | TagEnd::CodeBlock) => depth -= 1,
            Event::Text(_) if depth == 0 => {
                if let Some(last) = ranges.last_mut().filter(|last| {
                    last.end == range.start
                        || (last.end < range.start && &markdown[last.end..range.start] == "\\")
                }) {
                    last.end = range.end;
                } else {
                    ranges.push(range);
                }
            }
            _ => {}
        }
    }
    for range in ranges {
        let text = &markdown[range.clone()];
        for (offset, ch) in text.char_indices() {
            if ch != '@' {
                continue;
            }
            let start = range.start + offset;
            if markdown[..start].chars().next_back().is_some_and(|c| {
                c.is_alphanumeric()
                    || matches!(
                        c,
                        '@' | '/' | '=' | '?' | '&' | '#' | '%' | '.' | '-' | '_' | '\\'
                    )
            }) {
                continue;
            }
            let mut handle = String::new();
            let mut consumed = 1;
            while let Some(c) = text[offset + consumed..].chars().next() {
                if c == '\\' {
                    if let Some(next) = text[offset + consumed + 1..].chars().next() {
                        if matches!(next, '_' | '.' | '-' | '=') {
                            handle.push(next);
                            consumed += 1 + next.len_utf8();
                            continue;
                        }
                    }
                    break;
                }
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '=') {
                    handle.push(c);
                    consumed += c.len_utf8();
                } else {
                    break;
                }
            }
            while handle.ends_with('.') {
                handle.pop();
                consumed -= 1;
                if text[..offset + consumed].ends_with('\\') {
                    consumed -= 1;
                }
            }
            let end = start + consumed;
            if handle.is_empty()
                || text[offset + consumed..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || matches!(c, ':' | '@' | '/'))
                || mentions
                    .iter()
                    .any(|mention| start < mention.end && mention.start < end)
                || protected
                    .iter()
                    .any(|range| start < range.end && range.start < end)
            {
                continue;
            }
            let Ok(user_id) = UserId::parse(format!("@{handle}:{server_name}")) else {
                continue;
            };
            replacements.push((
                start..end,
                format!(
                    "[{}]({})",
                    &markdown[start..end],
                    matrix_user_url(user_id.as_str())
                ),
            ));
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

pub fn vector_to_html(
    sender: &str,
    sender_user_id: Option<&str>,
    text: &str,
    mentions: &[UserMention],
    quote: Option<&str>,
    mappings: &MatrixUserMappings,
    server_name: &str,
) -> String {
    let mut result = String::new();
    if let Some(quote) = quote {
        result.push_str("<blockquote>");
        result.push_str(&escape_text(quote).replace('\n', "<br>"));
        result.push_str("</blockquote>\n");
    }
    let mut label = if let Some(user_id) = sender_user_id {
        format!(
            "<a href=\"{}\">{}</a>",
            matrix_user_url(user_id),
            escape_text(sender)
        )
    } else {
        escape_text(sender)
    };
    if !text.is_empty() {
        label.push(':');
    }
    let linked_text = link_user_mentions(text, mentions, mappings, server_name);
    let rendered = markdown_to_html(&linked_text);
    if let Some(rest) = rendered.strip_prefix("<p>") {
        result.push_str("<p>");
        result.push_str(&label);
        result.push(' ');
        result.push_str(rest);
    } else {
        result.push_str("<p>");
        result.push_str(&label);
        result.push_str("</p>\n");
        result.push_str(&rendered);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_vector_markdown_and_escapes_sender_and_html() {
        let html = vector_to_html(
            "<alice>",
            None,
            "# Heading\n\n**bold** and `code`\nnext\n\n- item",
            &[],
            None,
            &MatrixUserMappings::default(),
            "example.org",
        );
        assert!(html.contains("&lt;alice&gt;"));
        assert!(html.contains("<h1>Heading</h1>"));
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("<br />"));
        assert!(html.contains("<li>item</li>"));
        assert!(markdown_to_html("<script>alert(1)</script>").contains("&lt;script&gt;"));
    }

    #[test]
    fn escapes_linked_sender_and_encodes_matrix_user_id() {
        let html = vector_to_html(
            "@<Alice & Bob>",
            Some("@alice&bob:example.org"),
            "",
            &[],
            None,
            &MatrixUserMappings::default(),
            "example.org",
        );
        assert!(html.contains(r#"<a href="https://matrix.to/#/@alice%26bob:example.org">@&lt;Alice &amp; Bob&gt;</a>"#), "{html}");
    }

    #[test]
    fn links_plain_handles_and_preserves_code_and_links() {
        let html = vector_to_html(
            "alice",
            None,
            "Hi @medworthy, @Roger_Hanson! @Mero.xdc. @medworthy:example.org email me@example.org \\@medworthy `@medworthy` [@medworthy](https://example.org)",
            &[],
            None,
            &MatrixUserMappings::default(),
            "example.org",
        );
        assert!(
            html.contains(
                r#"<a href="https://matrix.to/#/@medworthy:example.org">@medworthy</a>,"#
            ),
            "{html}"
        );
        assert!(
            html.contains(
                r#"<a href="https://matrix.to/#/@Roger_Hanson:example.org">@Roger_Hanson</a>!"#
            ),
            "{html}"
        );
        assert!(
            html.contains(r#"<a href="https://matrix.to/#/@Mero.xdc:example.org">@Mero.xdc</a>."#),
            "{html}"
        );
        assert!(html.contains("@medworthy:example.org"), "{html}");
        assert!(html.contains("me@example.org"), "{html}");
        assert!(html.contains("<code>@medworthy</code>"), "{html}");
        assert!(
            html.contains(r#"<a href="https://example.org">@medworthy</a>"#),
            "{html}"
        );
        assert_eq!(html.matches("matrix.to").count(), 3);
    }

    #[test]
    fn npub_mentions_use_mappings_and_leave_unmapped_mentions_unlinked() {
        let npub = "npub1cpfcgp5pegcre5q9gxxl2am34yznvxz74n2ucqmlefnxta5mwdvsgqkxg8";
        let mappings = MatrixUserMappings::parse(
            &serde_json::json!({ npub: "@roger:elsewhere.org" }).to_string(),
        )
        .unwrap();
        let text = "@Roger Hanson (InfamousOG1973) and @Other Person and @plain";
        let mentions = [
            UserMention {
                start: 0,
                end: "@Roger Hanson (InfamousOG1973)".len(),
                npub: npub.into(),
            },
            UserMention {
                start: text.find("@Other").unwrap(),
                end: text.find(" and @plain").unwrap(),
                npub: "npub1unmapped".into(),
            },
        ];
        let html = vector_to_html(
            "alice",
            None,
            text,
            &mentions,
            None,
            &mappings,
            "example.org",
        );
        assert!(html.contains(r#"<a href="https://matrix.to/#/@roger:elsewhere.org">@Roger Hanson (InfamousOG1973)</a>"#), "{html}");
        assert!(html.contains("@Other Person"), "{html}");
        assert!(
            html.contains(r#"<a href="https://matrix.to/#/@plain:example.org">@plain</a>"#),
            "{html}"
        );
    }

    #[test]
    fn npub_mention_ranges_do_not_link_code_or_existing_links() {
        let npub = "npub1cpfcgp5pegcre5q9gxxl2am34yznvxz74n2ucqmlefnxta5mwdvsgqkxg8";
        let mappings = MatrixUserMappings::parse(
            &serde_json::json!({ npub: "@roger:elsewhere.org" }).to_string(),
        )
        .unwrap();
        let text = "`@Roger` [@Roger](https://example.org) @Roger";
        let mentions: Vec<_> = text
            .match_indices("@Roger")
            .map(|(start, label)| UserMention {
                start,
                end: start + label.len(),
                npub: npub.into(),
            })
            .collect();
        let html = vector_to_html(
            "sender",
            None,
            text,
            &mentions,
            None,
            &mappings,
            "example.org",
        );
        assert!(html.contains("<code>@Roger</code>"), "{html}");
        assert!(
            html.contains(r#"<a href="https://example.org">@Roger</a>"#),
            "{html}"
        );
        assert_eq!(html.matches("matrix.to").count(), 1, "{html}");
    }

    #[test]
    fn plain_handles_support_escaped_underscores_and_trailing_punctuation() {
        let html = vector_to_html(
            "sender",
            None,
            "@alice\\_name @alice.name @alice.",
            &[],
            None,
            &MatrixUserMappings::default(),
            "example.org",
        );
        assert!(
            html.contains(
                r#"<a href="https://matrix.to/#/@alice_name:example.org">@alice_name</a>"#
            ),
            "{html}"
        );
        assert!(
            html.contains(r#"<a href="https://matrix.to/#/@alice:example.org">@alice</a>."#),
            "{html}"
        );
    }

    #[test]
    fn converts_matrix_html_and_removes_only_reply_fallback() {
        let html = FormattedBody::html(
            r#"<mx-reply><blockquote>previous message</blockquote></mx-reply><p><strong>bold</strong> <em>italics</em> <a href="https://example.org">link</a> <code>code</code> <img alt=":custom:" src="mxc://example/image"></p>"#,
        );
        let text = matrix_to_markdown("fallback", Some(&html), true);
        assert!(!text.contains("previous message"), "{text}");
        assert!(text.contains("**bold**"), "{text}");
        assert!(text.contains("*italics*"), "{text}");
        assert!(text.contains("[link](https://example.org)"), "{text}");
        assert!(text.contains("`code`"), "{text}");
        assert!(text.contains(":custom:"), "{text}");
        assert_eq!(matrix_to_markdown("plain", None, false), "plain");
    }

    #[test]
    fn preserves_code_containing_backticks_and_blank_lines() {
        let html = FormattedBody::html("<pre><code>one\n\n\n```\ntwo\n</code></pre>");
        let markdown = matrix_to_markdown("fallback", Some(&html), false);
        let rendered = markdown_to_html(&markdown);
        assert!(
            rendered.contains("one\n\n\n```\ntwo\n"),
            "{markdown:?} -> {rendered:?}"
        );
    }

    #[test]
    fn falls_back_to_plain_text_for_excessive_nesting() {
        let html = format!("{}text{}", "<span>".repeat(105), "</span>".repeat(105));
        assert_eq!(
            matrix_to_markdown("safe fallback", Some(&FormattedBody::html(html)), false),
            "safe fallback"
        );
    }
}
