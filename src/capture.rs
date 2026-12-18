//! Org capture templates (v1 subset) and insertion into documents.
//!
//! Supported escapes: `%? %U %T %u %t %i %a %A %l %L %c %x %k %K %n %f %F
//! %<fmt>` and the prompt forms `%^{prompt|default}`, `%^g`, `%^t`/`%^T`/
//! `%^u`/`%^U` (answered through `prompt_answers`, otherwise recorded in
//! [`Expanded::prompts`] for the UI to ask and re-expand). `%(sexp)`,
//! `%[file]` and `%:keyword` have no Rust equivalent and are errors.

use std::collections::HashMap;
use std::path::PathBuf;

use orgcst::{AstNode, Headline};

use crate::config::CoreConfig;
use crate::date::{Date, DateTime, month_short};

#[derive(Debug, Clone, Default)]
pub struct CaptureCtx {
    pub now: Option<DateTime>,
    pub initial: String,
    pub annotation: String,
    /// Link for `%a`/`%l` when the capture comes from a link.
    pub link: Option<String>,
    pub file: Option<PathBuf>,
    pub user: String,
    pub clocked_title: Option<String>,
    pub kill_ring_head: Option<String>,
    pub clipboard: Option<String>,
    /// Answers to `%^{…}` / `%^g` prompts, keyed by prompt text.
    pub prompt_answers: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expanded {
    pub text: String,
    /// Byte offset of `%?` inside `text`, when present.
    pub cursor: Option<usize>,
    /// Prompts the UI should ask (in order), when unanswered.
    pub prompts: Vec<String>,
}

fn fmt_time(fmt: &str, now: DateTime) -> String {
    let d = now.date;
    let (h, m) = now.time.unwrap_or((0, 0));
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{:04}", d.year)),
            Some('m') => out.push_str(&format!("{:02}", d.month)),
            Some('d') => out.push_str(&format!("{:02}", d.day)),
            Some('e') => out.push_str(&format!("{:2}", d.day)),
            Some('H') => out.push_str(&format!("{:02}", h)),
            Some('M') => out.push_str(&format!("{:02}", m)),
            Some('S') => out.push_str("00"),
            Some('I') => {
                let h12 = match h % 12 {
                    0 => 12,
                    x => x,
                };
                out.push_str(&format!("{:02}", h12));
            }
            Some('p') => out.push_str(if h < 12 { "AM" } else { "PM" }),
            Some('a') => out.push_str(d.weekday().short()),
            Some('A') => out.push_str(d.weekday().long()),
            Some('b') | Some('h') => out.push_str(month_short(d.month)),
            Some('B') => out.push_str(month_long(d.month)),
            Some('j') => out.push_str(&format!(
                "{:03}",
                d.to_days() - Date::new(d.year, 1, 1).unwrap().to_days() + 1
            )),
            Some('F') => out.push_str(&d.format()),
            Some('T') => out.push_str(&format!("{:02}:{:02}:00", h, m)),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

fn month_long(m: u8) -> &'static str {
    [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ]
    .get((m.saturating_sub(1)) as usize)
    .copied()
    .unwrap_or("")
}

fn stamp(now: DateTime, active: bool, with_time: bool) -> String {
    // %U/%T include the time when the context has one; date-only otherwise.
    let dt = if with_time {
        now
    } else {
        DateTime::new(now.date, None)
    };
    dt.format_stamp(active)
}

/// Expand a capture template.
pub fn expand(template: &str, ctx: &CaptureCtx) -> Result<Expanded, String> {
    let now = ctx
        .now
        .unwrap_or(DateTime::new(Date::new(1970, 1, 1).unwrap(), None));
    let mut out = String::with_capacity(template.len());
    let mut cursor: Option<usize> = None;
    let mut prompts: Vec<String> = Vec::new();
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    let answer = |prompts: &mut Vec<String>, key: &str, default: &str| -> String {
        match ctx.prompt_answers.get(key) {
            Some(v) => v.clone(),
            None => {
                if !prompts.iter().any(|p| p == key) {
                    prompts.push(key.to_string());
                }
                default.to_string()
            }
        }
    };
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(&esc) = chars.get(i) else {
            out.push('%');
            break;
        };
        i += 1;
        match esc {
            '%' => out.push('%'),
            '?' => {
                if cursor.is_none() {
                    cursor = Some(out.len());
                }
            }
            'U' => out.push_str(&stamp(now, false, true)),
            'T' => out.push_str(&stamp(now, true, true)),
            'u' => out.push_str(&stamp(now, false, false)),
            't' => out.push_str(&stamp(now, true, false)),
            'i' => out.push_str(&ctx.initial),
            'a' | 'A' => out.push_str(if ctx.annotation.is_empty() {
                ctx.link.as_deref().unwrap_or("")
            } else {
                &ctx.annotation
            }),
            'l' => out.push_str(ctx.link.as_deref().unwrap_or(&ctx.annotation)),
            'L' => out.push_str(ctx.link.as_deref().unwrap_or("")),
            'c' => out.push_str(ctx.kill_ring_head.as_deref().unwrap_or("")),
            'x' => out.push_str(ctx.clipboard.as_deref().unwrap_or("")),
            'k' | 'K' => out.push_str(ctx.clocked_title.as_deref().unwrap_or("")),
            'n' => out.push_str(&ctx.user),
            'f' => out.push_str(
                ctx.file
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .as_str(),
            ),
            'F' => out.push_str(
                ctx.file
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
                    .as_str(),
            ),
            '<' => {
                let start = i;
                while i < chars.len() && chars[i] != '>' {
                    i += 1;
                }
                if i >= chars.len() {
                    return Err("unterminated %<…> in capture template".into());
                }
                let fmt: String = chars[start..i].iter().collect();
                i += 1; // consume '>'
                out.push_str(&fmt_time(&fmt, now));
            }
            '^' => {
                let Some(&kind) = chars.get(i) else {
                    return Err("dangling %^ in capture template".into());
                };
                match kind {
                    '{' => {
                        i += 1;
                        let start = i;
                        while i < chars.len() && chars[i] != '}' {
                            i += 1;
                        }
                        if i >= chars.len() {
                            return Err("unterminated %^{…} in capture template".into());
                        }
                        let inner: String = chars[start..i].iter().collect();
                        i += 1;
                        let (prompt, default) = match inner.split_once('|') {
                            Some((p, d)) => (p.trim().to_string(), d.to_string()),
                            None => (inner.trim().to_string(), String::new()),
                        };
                        let v = answer(&mut prompts, &prompt, &default);
                        out.push_str(&v);
                    }
                    'g' | 'G' => {
                        i += 1;
                        let v = answer(&mut prompts, "Tags", "");
                        out.push_str(&v);
                    }
                    't' | 'T' | 'u' | 'U' => {
                        i += 1;
                        let active = kind == 't' || kind == 'T';
                        let with_time = kind == 'T' || kind == 'U';
                        let default = stamp(now, active, with_time);
                        let v = answer(&mut prompts, "Date", &default);
                        out.push_str(&v);
                    }
                    other => return Err(format!("unsupported capture escape %^{other}")),
                }
            }
            '(' => return Err("%(sexp) capture escapes need Elisp and are unsupported".into()),
            '[' => return Err("%[file] capture escapes are unsupported in v1".into()),
            ':' => return Err("%:keyword capture escapes are unsupported in v1".into()),
            other => return Err(format!("unknown capture escape %{other}")),
        }
    }
    Ok(Expanded {
        text: out,
        cursor,
        prompts,
    })
}

/// Where a capture lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    /// End of file.
    Eof,
    /// As the last child of the heading with this exact title (created at
    /// EOF when absent).
    Headline(String),
}

pub struct CaptureInsert {
    pub text: String,
    pub cursor: usize,
}

fn releveled_first_heading(text: &str, level: usize) -> String {
    let stripped = text.trim_start_matches('*');
    if text.starts_with('*') && stripped.starts_with(' ') {
        let mut s = "*".repeat(level);
        s.push_str(stripped);
        return s;
    }
    text.to_string()
}

/// Insert expanded capture `text` into `doc_text` at `target`.
/// Heading entries are separated from what precedes them by exactly one
/// blank line (normalized); a missing target headline is created at EOF.
pub fn insert_capture(
    doc_text: &str,
    cfg: &CoreConfig,
    target: &CaptureTarget,
    expanded: &Expanded,
) -> CaptureInsert {
    let mut body = expanded.text.clone();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    let doc = orgcst::parse_with(doc_text, &cfg.parse_config());
    let (insert_at, headline_level) = match target {
        CaptureTarget::Eof => (doc_text.len(), None),
        CaptureTarget::Headline(title) => {
            let found = doc.outlines().find(|o| {
                o.heading()
                    .title()
                    .text()
                    .to_string()
                    .trim()
                    .eq_ignore_ascii_case(title.trim())
            });
            match found {
                Some(o) => {
                    let lvl = o.level();
                    let end = u32::from(o.subtree_range().end()) as usize;
                    (end, Some(lvl + 1))
                }
                None => (doc_text.len(), Some(2)), // created parent is level 1
            }
        }
    };
    let orig_body_len = body.len();
    if let Some(level) = headline_level {
        if body.starts_with('*') {
            body = releveled_first_heading(&body, level);
        }
    }
    let relevel_delta = body.len() as i64 - orig_body_len as i64;
    let mut prefix = &doc_text[..insert_at];
    // Normalize trailing blank lines at the insertion point to none
    // (the blank separator is added explicitly below for headings).
    while prefix.ends_with("\n\n") {
        prefix = &prefix[..prefix.len() - 1];
    }
    let needs_blank = body.starts_with('*') && !prefix.is_empty();
    let separator = if needs_blank {
        if prefix.ends_with("\n\n") {
            ""
        } else if prefix.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        }
    } else if !prefix.is_empty() && !prefix.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let mut out = String::with_capacity(prefix.len() + separator.len() + body.len());
    // When the target headline had to be created, splice it in first.
    let mut pre_headline = String::new();
    if let CaptureTarget::Headline(title) = target {
        let exists = doc.outlines().any(|o| {
            o.heading()
                .title()
                .text()
                .to_string()
                .trim()
                .eq_ignore_ascii_case(title.trim())
        });
        if !exists {
            let head = format!("* {}\n", title.trim());
            // Level created is 1; the entry body above was leveled to 2
            // relative to a level-1 parent.
            pre_headline = head;
        }
    }
    out.push_str(prefix);
    out.push_str(separator);
    let base = out.len();
    out.push_str(&pre_headline);
    out.push_str(&body);
    out.push_str(&doc_text[insert_at..]);
    let cursor = (base + pre_headline.len()) as i64
        + expanded
            .cursor
            .map(|c| c as i64 + relevel_delta)
            .unwrap_or(0);
    CaptureInsert {
        text: out,
        cursor: cursor.max(0) as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::date::Date;

    fn ctx() -> CaptureCtx {
        CaptureCtx {
            now: Some(DateTime::new(
                Date::new(2026, 12, 15).unwrap(),
                Some((10, 30)),
            )),
            initial: "selected text".into(),
            annotation: "[[file:a.org::*H]]".into(),
            user: "judaew".into(),
            ..Default::default()
        }
    }

    #[test]
    fn expands_escapes() {
        let e = expand("* TODO %? %U %t %i %a %< %Y-%m-%d>", &ctx()).unwrap();
        assert_eq!(
            e.text,
            "* TODO  [2026-12-15 Tue 10:30] <2026-12-15 Tue> selected text [[file:a.org::*H]]  2026-12-15"
        );
        assert_eq!(e.cursor, Some(7));
    }

    #[test]
    fn prompts_and_reexpansion() {
        let e = expand("* %^{Task|Untitled} %^g", &ctx()).unwrap();
        assert_eq!(e.prompts, vec!["Task".to_string(), "Tags".to_string()]);
        assert!(e.text.contains("Untitled"));
        let mut c = ctx();
        c.prompt_answers.insert("Task".into(), "Call mom".into());
        c.prompt_answers.insert("Tags".into(), ":family:".into());
        let e2 = expand("* %^{Task|Untitled} %^g", &c).unwrap();
        assert_eq!(e2.text, "* Call mom :family:");
        assert!(e2.prompts.is_empty());
    }

    #[test]
    fn rejects_elisp_escape() {
        assert!(expand("%(message 1)", &ctx()).is_err());
    }

    #[test]
    fn inserts_under_headline_with_blank() {
        let cfg = CoreConfig::default();
        let src = "* Inbox\nold note\n* Other\n";
        let e = expand("* TODO new thing %?", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("Inbox".into()), &e);
        assert!(
            out.text.contains("old note\n\n** TODO new thing"),
            "{}",
            out.text
        );
        assert!(out.text.contains("* Other"));
        assert_eq!(&out.text[out.cursor..out.cursor + 9], "\n* Other\n");
    }

    #[test]
    fn creates_missing_headline_at_eof() {
        let cfg = CoreConfig::default();
        let src = "* Other\n";
        let e = expand("* TODO new thing", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("Inbox".into()), &e);
        assert!(
            out.text.contains("* Inbox\n** TODO new thing"),
            "{}",
            out.text
        );
    }
}
