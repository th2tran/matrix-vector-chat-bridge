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

use crate::mentions::UserMappings;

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

fn matrix_user_id(
    handle: &str,
    associated_npub: Option<&str>,
    server_name: &str,
    mappings: &UserMappings,
) -> Option<String> {
    let mapped_user = match associated_npub {
        Some(npub) => mappings.matrix_user_for_npub(npub)?,
        None if handle.starts_with("npub1") => mappings.matrix_user_for_npub(handle)?,
        None => {
            return UserId::parse(format!("@{handle}:{server_name}"))
                .ok()
                .map(|id| id.to_string());
        }
    };
    let user_id = if mapped_user.contains(':') {
        mapped_user.to_owned()
    } else {
        format!("{mapped_user}:{server_name}")
    };
    UserId::parse(&user_id).ok().map(|id| id.to_string())
}

fn associated_npub(text: &str, end: usize) -> Option<&str> {
    let suffix = text.get(end..)?.strip_prefix(" (")?;
    let close = suffix.find(')')?;
    let npub = &suffix[..close];
    npub.starts_with("npub1").then_some(npub)
}

fn link_user_handles_in_text(
    markdown: &str,
    range: std::ops::Range<usize>,
    server_name: &str,
    mappings: &UserMappings,
) -> Vec<(std::ops::Range<usize>, String)> {
    let text = &markdown[range.clone()];
    let mut replacements = Vec::new();
    let mut cursor = 0;
    for (offset, ch) in text.char_indices() {
        if ch != '@' || offset < cursor {
            continue;
        }
        let at = range.start + offset;
        if markdown[..at].chars().next_back().is_some_and(|previous| {
            previous.is_alphanumeric()
                || matches!(
                    previous,
                    '@' | '/' | '=' | '?' | '&' | '#' | '%' | '.' | '-' | '_' | '\\'
                )
        }) || markdown[..at].ends_with('\\')
        {
            continue;
        }

        let handle_start = offset + 1;
        let handle_end = text[handle_start..]
            .char_indices()
            .find_map(|(relative, character)| {
                (!character.is_ascii_alphanumeric() && !matches!(character, '_' | '.' | '-' | '='))
                    .then_some(handle_start + relative)
            })
            .unwrap_or(text.len());
        if handle_end == handle_start
            || text[handle_end..]
                .chars()
                .next()
                .is_some_and(|next| matches!(next, ':' | '@' | '/'))
        {
            continue;
        }

        let handle = &text[handle_start..handle_end];
        let npub = associated_npub(text, handle_end);
        let Some(user_id) = matrix_user_id(handle, npub, server_name, mappings) else {
            continue;
        };
        let label = &text[offset..handle_end];
        let link = format!("[{label}](https://matrix.to/#/{user_id})");
        replacements.push((at..range.start + handle_end, link));
        cursor = handle_end;
    }
    replacements
}

fn link_user_handles(markdown: &str, server_name: &str, mappings: &UserMappings) -> String {
    let mut replacements = Vec::new();
    let mut protected = 0usize;
    for (event, range) in Parser::new_ext(markdown, markdown_options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_)) => {
                protected += 1
            }
            Event::End(TagEnd::Link | TagEnd::Image | TagEnd::CodeBlock) => protected -= 1,
            Event::Text(_) if protected == 0 => replacements.extend(link_user_handles_in_text(
                markdown,
                range,
                server_name,
                mappings,
            )),
            _ => {}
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
    text: &str,
    quote: Option<&str>,
    server_name: &str,
    mappings: &UserMappings,
) -> String {
    let mut result = String::new();
    if let Some(quote) = quote {
        result.push_str("<blockquote>");
        result.push_str(&escape_text(quote).replace('\n', "<br>"));
        result.push_str("</blockquote>\n");
    }
    let label = if text.is_empty() {
        format!("[{sender}]")
    } else {
        format!("[{sender}]:")
    };
    let linked_text = link_user_handles(text, server_name, mappings);
    let rendered = markdown_to_html(&linked_text);
    if let Some(rest) = rendered.strip_prefix("<p>") {
        result.push_str("<p>");
        result.push_str(&escape_text(&label));
        result.push(' ');
        result.push_str(rest);
    } else {
        result.push_str("<p>");
        result.push_str(&escape_text(&label));
        result.push_str("</p>\n");
        result.push_str(&rendered);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::{Keys, ToBech32};

    #[test]
    fn renders_vector_markdown_and_escapes_sender_and_html() {
        let html = vector_to_html(
            "<alice>",
            "# Heading\n\n**bold** and `code`\nnext\n\n- item",
            None,
            "example.org",
            &UserMappings::default(),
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
    fn links_bare_handles_and_preserves_handles_in_code_and_links() {
        let html = vector_to_html(
            "alice",
            "Hi @medworthy, email me@example.org, `@codeuser` and [@linked](https://example.org)",
            None,
            "example.org",
            &UserMappings::default(),
        );
        assert!(
            html.contains(
                r#"<a href="https://matrix.to/#/@medworthy:example.org">@medworthy</a>,"#
            ),
            "{html}"
        );
        assert!(html.contains("me@example.org"), "{html}");
        assert!(html.contains("<code>@codeuser</code>"), "{html}");
        assert!(
            html.contains(r#"<a href="https://example.org">@linked</a>"#),
            "{html}"
        );
        assert_eq!(html.matches("matrix.to").count(), 1);
    }

    #[test]
    fn links_npub_mentions_to_their_mapped_matrix_user() {
        let npub = Keys::generate().public_key().to_bech32().unwrap();
        let mappings = UserMappings::parse(
            &serde_json::json!({ "@medworthy:elsewhere.org": npub }).to_string(),
        )
        .unwrap();
        let html = vector_to_html(
            "alice",
            &format!("@medworthy ({npub})"),
            None,
            "example.org",
            &mappings,
        );
        assert!(
            html.contains("https://matrix.to/#/@medworthy:elsewhere.org"),
            "{html}"
        );
        assert!(html.contains("@medworthy</a> (npub1"), "{html}");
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
