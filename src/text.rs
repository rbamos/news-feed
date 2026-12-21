//! HTML to plain text. Source HTML is only ever read for its text, never rendered.

use scraper::{ElementRef, Html, Selector};

/// Upper bound on stored text per field, in characters.
pub const MAX_TEXT_CHARS: usize = 60_000;

fn clean(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            space = true;
        } else if !c.is_control() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

fn cap(mut text: String) -> String {
    if let Some((idx, _)) = text.char_indices().nth(MAX_TEXT_CHARS) {
        text.truncate(idx);
    }
    text
}

fn element_text(el: ElementRef<'_>) -> String {
    clean(&el.text().collect::<String>())
}

fn blocks(root: ElementRef<'_>, selector: &Selector) -> Vec<String> {
    root.select(selector)
        .map(element_text)
        .filter(|t| !t.is_empty())
        .collect()
}

/// Text of an HTML fragment, such as an RSS description or `content:encoded`.
pub fn fragment_to_text(html: &str) -> String {
    if !html.contains('<') && !html.contains('&') {
        return cap(clean(html));
    }
    let doc = Html::parse_fragment(html);
    let selector = Selector::parse("p, li, h1, h2, h3, h4, blockquote, pre").unwrap();
    let parts = blocks(doc.root_element(), &selector);
    let text = if parts.is_empty() {
        element_text(doc.root_element())
    } else {
        parts.join("\n\n")
    };
    cap(text)
}

/// Main text of a full article page: paragraphs inside `<article>`, else `<main>`, else the page.
pub fn article_to_text(html: &str) -> String {
    let doc = Html::parse_document(html);
    for scope in ["article p", "main p", "p"] {
        let selector = Selector::parse(scope).unwrap();
        let parts = blocks(doc.root_element(), &selector);
        if !parts.is_empty() {
            return cap(parts.join("\n\n"));
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_keeps_paragraphs_and_drops_markup() {
        let html =
            "<p>First <b>bold</b>\n line.</p><script>alert(1)</script><p>Second &amp; last</p>";
        assert_eq!(fragment_to_text(html), "First bold line.\n\nSecond & last");
    }

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(fragment_to_text("  just   text \u{0007} "), "just text");
    }

    #[test]
    fn article_prefers_article_element() {
        let html = "<html><body><nav><p>Menu</p></nav><article><p>Body one.</p><p>Body two.</p></article></body></html>";
        assert_eq!(article_to_text(html), "Body one.\n\nBody two.");
    }
}
