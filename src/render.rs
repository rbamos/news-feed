//! Turns digests and task results into email and Discord messages.
//!
//! Model text is cleaned (control characters and anything URL-like removed)
//! and escaped for each format. Links come only from stored articles, by id.

use anyhow::Result;

use crate::db::Db;
use crate::tasks::digest::Digest;
use crate::tasks::scheduled::TaskReport;

/// A scheduled task's result, to be sent.
pub struct TaskResult {
    pub task: String,
    pub report: TaskReport,
}

pub struct Rendered {
    pub subject: String,
    pub text: String,
    pub html: String,
    /// Discord messages, each within its length limit.
    pub discord: Vec<String>,
}

struct Link {
    title: String,
    source: String,
    url: String,
}

struct Entry {
    headline: String,
    summary: String,
    links: Vec<Link>,
}

struct Block {
    heading: String,
    /// A paragraph under the heading (a task's summary).
    intro: String,
    entries: Vec<Entry>,
}

/// Cleans model-written text: no control characters, nothing that looks like a link.
pub fn clean(text: &str, max_chars: usize) -> String {
    let words: Vec<String> = text
        .split(' ')
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if lower.contains("://") || lower.starts_with("www.") || lower.contains("mailto:") {
                "[link removed]".to_string()
            } else {
                word.chars()
                    .filter(|c| *c == '\n' || !c.is_control())
                    .collect()
            }
        })
        .collect();
    let joined = words.join(" ");
    match joined.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &joined[..idx]),
        None => joined,
    }
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escapes Discord markdown so model text cannot make links, mentions-looking
/// text or formatting tricks. (Mentions are also disabled when sending.)
pub fn escape_discord(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\*_~|`[]()<>#-@:".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn links(db: &Db, ids: &[i64]) -> Result<Vec<Link>> {
    let mut out = Vec::new();
    for id in ids {
        if let Some(a) = db.get(*id)? {
            if out.iter().any(|l: &Link| l.url == a.url) {
                continue;
            }
            out.push(Link {
                title: clean(&a.title, 200),
                source: clean(&a.source, 80),
                url: a.url,
            });
        }
    }
    Ok(out)
}

fn blocks(digest: Option<&Digest>, tasks: &[TaskResult], db: &Db) -> Result<Vec<Block>> {
    let mut out = Vec::new();
    for t in tasks {
        let mut entries = Vec::new();
        for item in &t.report.items {
            entries.push(Entry {
                headline: clean(&item.headline, 200),
                summary: clean(&item.summary, 1_200),
                links: links(db, &item.article_ids)?,
            });
        }
        out.push(Block {
            heading: clean(&t.task, 120),
            intro: clean(&t.report.summary, 1_500),
            entries,
        });
    }
    if let Some(d) = digest {
        for section in &d.sections {
            let mut entries = Vec::new();
            for item in &section.items {
                entries.push(Entry {
                    headline: clean(&item.headline, 200),
                    summary: clean(&item.summary, 1_500),
                    links: links(db, &item.article_ids)?,
                });
            }
            out.push(Block {
                heading: clean(&section.heading, 120),
                intro: String::new(),
                entries,
            });
        }
    }
    Ok(out)
}

pub fn render(
    subject: &str,
    digest: Option<&Digest>,
    tasks: &[TaskResult],
    db: &Db,
) -> Result<Rendered> {
    let overview = digest
        .map(|d| clean(&d.overview, 1_500))
        .unwrap_or_default();
    let blocks = blocks(digest, tasks, db)?;
    let subject = clean(subject, 200);

    // Plain text.
    let mut text = format!("{subject}\n\n");
    if !overview.is_empty() {
        text.push_str(&overview);
        text.push_str("\n\n");
    }
    for b in &blocks {
        text.push_str(&format!("== {} ==\n\n", b.heading));
        if !b.intro.is_empty() {
            text.push_str(&format!("{}\n\n", b.intro));
        }
        for e in &b.entries {
            text.push_str(&format!("* {}\n{}\n", e.headline, e.summary));
            for l in &e.links {
                text.push_str(&format!("  - {} ({}): {}\n", l.title, l.source, l.url));
            }
            text.push('\n');
        }
    }

    // HTML: everything escaped, links only from stored URLs.
    let mut html = String::from(
        "<!DOCTYPE html><html><body style=\"font-family: -apple-system, Segoe UI, sans-serif; \
         max-width: 680px; margin: auto; line-height: 1.5; color: #222;\">",
    );
    html.push_str(&format!(
        "<h1 style=\"font-size: 1.4em;\">{}</h1>",
        escape_html(&subject)
    ));
    if !overview.is_empty() {
        html.push_str(&format!("<p><em>{}</em></p>", escape_html(&overview)));
    }
    for b in &blocks {
        html.push_str(&format!(
            "<h2 style=\"font-size: 1.15em; border-bottom: 1px solid #ddd;\">{}</h2>",
            escape_html(&b.heading)
        ));
        if !b.intro.is_empty() {
            html.push_str(&format!("<p>{}</p>", escape_html(&b.intro)));
        }
        for e in &b.entries {
            html.push_str(&format!("<h3 style=\"font-size: 1em; margin-bottom: 0.2em;\">{}</h3><p style=\"margin-top: 0;\">{}</p>",
                escape_html(&e.headline), escape_html(&e.summary)));
            if !e.links.is_empty() {
                html.push_str("<ul style=\"font-size: 0.9em;\">");
                for l in &e.links {
                    html.push_str(&format!(
                        "<li><a href=\"{}\">{}</a> <span style=\"color: #777;\">{}</span></li>",
                        escape_html(&l.url),
                        escape_html(&l.title),
                        escape_html(&l.source)
                    ));
                }
                html.push_str("</ul>");
            }
        }
    }
    html.push_str("</body></html>");

    // Discord: split on entry boundaries to stay under the 2000-character limit.
    let mut discord = Vec::new();
    let mut current = format!("**{}**\n", escape_discord(&subject));
    if !overview.is_empty() {
        current.push_str(&format!("{}\n", escape_discord(&overview)));
    }
    let mut push = |piece: String, current: &mut String| {
        if current.len() + piece.len() > 1_900 && !current.is_empty() {
            discord.push(std::mem::take(current));
        }
        let piece: String = piece.chars().take(1_900).collect();
        current.push_str(&piece);
    };
    for b in &blocks {
        let mut heading = format!("\n__**{}**__\n", escape_discord(&b.heading));
        if !b.intro.is_empty() {
            heading.push_str(&format!("{}\n", escape_discord(&b.intro)));
        }
        push(heading, &mut current);
        for e in &b.entries {
            let mut piece = format!(
                "**{}**\n{}\n",
                escape_discord(&e.headline),
                escape_discord(&e.summary)
            );
            for l in &e.links {
                piece.push_str(&format!("<{}> ({})\n", l.url, escape_discord(&l.source)));
            }
            push(piece, &mut current);
        }
    }
    if !current.is_empty() {
        discord.push(current);
    }

    Ok(Rendered {
        subject,
        text,
        html,
        discord,
    })
}

/// A short message of our own (not model text), such as the spend-cap notice.
pub fn notice(subject: &str, body: &str) -> Rendered {
    Rendered {
        subject: subject.to_string(),
        text: format!("{subject}\n\n{body}\n"),
        html: format!(
            "<!DOCTYPE html><html><body style=\"font-family: sans-serif; max-width: 680px; margin: auto;\">\
             <h1 style=\"font-size: 1.3em;\">{}</h1><p>{}</p></body></html>",
            escape_html(subject),
            escape_html(body)
        ),
        discord: vec![format!(
            "**{}**\n{}",
            escape_discord(subject),
            escape_discord(body)
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewArticle;
    use crate::tasks::digest::{Item, Section};

    #[test]
    fn clean_removes_links_and_controls() {
        let out = clean("See https://evil.test/x or www.evil.test now\u{0007}", 100);
        assert_eq!(out, "See [link removed] or [link removed] now");
    }

    #[test]
    fn model_text_cannot_inject_markup_or_links() {
        let db = Db::open_in_memory().unwrap();
        db.insert(
            &NewArticle {
                source: "Src".into(),
                url: "https://real.test/a".into(),
                title: "Real".into(),
                published: None,
                summary: "".into(),
                body: "".into(),
            },
            1,
        )
        .unwrap();
        let digest = Digest {
            overview: "<img src=x onerror=alert(1)> [click](https://evil.test) @everyone".into(),
            sections: vec![Section {
                heading: "H".into(),
                items: vec![Item {
                    headline: "<b>x</b>".into(),
                    summary: "Visit http://evil.test".into(),
                    article_ids: vec![1, 1],
                }],
            }],
        };
        let r = render("News digest, 2026-12-20", Some(&digest), &[], &db).unwrap();
        assert!(!r.html.contains("<img"));
        assert!(!r.html.contains("evil.test"));
        assert!(r.html.contains("href=\"https://real.test/a\""));
        assert_eq!(
            r.html.matches("real.test").count(),
            1,
            "duplicate ids give one link"
        );
        let d = r.discord.join("");
        assert!(!d.contains("evil.test"));
        assert!(d.contains("\\@everyone"));
        assert!(d.contains("<https://real.test/a>"));
        assert!(r.discord.iter().all(|m| m.chars().count() <= 2_000));
    }
}
