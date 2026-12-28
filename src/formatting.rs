use htmd::{
    HtmlToMarkdown,
    element_handler::{Element, Handlers},
    options::{NestingDepthLimit, Options as HtmlOptions},
};
use matrix_sdk::ruma::events::room::message::{FormattedBody, MessageFormat};
use pulldown_cmark::{Event, Options, Parser, html};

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
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let events = Parser::new_ext(markdown, options).map(|event| match event {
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

pub fn vector_to_html(sender: &str, text: &str, quote: Option<&str>) -> String {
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
    let rendered = markdown_to_html(text);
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

    #[test]
    fn renders_vector_markdown_and_escapes_sender_and_html() {
        let html = vector_to_html(
            "<alice>",
            "# Heading\n\n**bold** and `code`\nnext\n\n- item",
            None,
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
