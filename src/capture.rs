//! Org capture templates and insertion into documents.
//!
//! Escape compatibility with Emacs Org (see docs/capture.org for the
//! full matrix): timestamps `%t %T %u %U %<fmt>` (the context carries
//! local wall-clock time), `%?`, `%i` (with the template line prefix
//! repeated on continuation lines), `\%` (literal percent; `%%` is
//! an Org Paper extension), `%n`, `%f`, `%F`, prompts
//! `%^{prompt|default|completions…}` plus the specialized `X` forms
//! (`g/G/t/T/u/U/C/L/p` after `}` and the bare `%^g`/`%^t`/… forms),
//! back-references `%\N` (ordinary prompts only) and `%\*N` (all
//! prompts), `%[file]` (contents preloaded by the service into
//! `ctx.files`, inserted verbatim — never rescanned, a conscious
//! deviation: Emacs would feed the result to `%(sexp)`),
//! link-at-point contexts `%a %A %l %L` and the limited
//! `%:keyword` set {link, description, annotation}, `%c`/`%x` from
//! a kill-ring/clipboard snapshot taken at capture start, and
//! `%k`/`%K` from the active-clock context (`ctx.clock_title` /
//! `ctx.clock_link`, empty when no clock runs, as in Emacs).
//! Inserted values are never rescanned for escapes.
//!
//! Deliberate refusal: `%(sexp)` (code execution, any form).
//! Unknown escapes and missing contexts are errors, never silent
//! empty substitutions (the clock escapes are the Emacs-matching
//! exception: no running clock expands to empty text).

use std::collections::HashMap;
use std::path::PathBuf;

use orgcst::{AstNode, EditSet, Headline, TextRange, TextSize};

use crate::config::CoreConfig;
use crate::date::{Date, DateTime, month_short};

/// Link-at-point context for `%a %A %l %L` and `%:keyword`: the
/// link under the caret when capture was invoked (a deliberate
/// subset of Emacs `org-store-link`, which can also come from
/// non-Org buffers and message modes this app does not have).
#[derive(Debug, Clone, Default)]
pub struct CaptureLink {
    pub raw_target: String,
    pub description: String,
    /// `[[raw][description]]`, or `[[raw]]` without a description.
    pub annotation: String,
    /// The link in literal bracket form (same text as annotation).
    pub literal: String,
    /// Link content without brackets: description, else the target.
    pub content: String,
}

/// What kind of prompt an occurrence is (drives UI affordances:
/// date parsing, tag/property completion, kill-ring picker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    Text,
    Tags,
    Date {
        active: bool,
        with_time: bool,
    },
    /// `%^{NAME}p`: ask for the value of Org property NAME.
    Property(String),
    KillClipboard {
        as_link: bool,
    },
    LinkDescription,
}

/// One unanswered prompt occurrence. Occurrences are distinct even
/// when their labels repeat (two `%^{Name}` ask twice, as in Emacs);
/// `key` is the stable per-occurrence answer key (`prompt#3:Name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRequest {
    pub key: String,
    pub label: String,
    pub default: String,
    pub completions: Vec<String>,
    pub kind: PromptKind,
}

#[derive(Debug, Clone, Default)]
pub struct CaptureCtx {
    /// Local wall-clock moment for timestamps (the service supplies
    /// the platform timezone offset; core stays timezone-free).
    pub now: Option<DateTime>,
    pub initial: String,
    pub file: Option<PathBuf>,
    pub user: String,
    /// Answers keyed by [`PromptRequest::key`] from a prior expansion.
    pub prompt_answers: HashMap<String, String>,
    /// `%[file]` contents preloaded by the service, keyed by the
    /// path as written in the template.
    pub files: HashMap<String, String>,
    /// Link at the caret when capture launched, if any.
    pub link: Option<CaptureLink>,
    /// Kill-ring head snapshot at capture start (`%c`).
    pub kill_ring_head: Option<String>,
    /// System clipboard snapshot at capture start (`%x`; a conscious
    /// extension of Emacs' X clipboard to any platform clipboard).
    pub clipboard: Option<String>,
    /// Limited `%:keyword` values ({link, description, annotation}).
    pub link_keywords: HashMap<String, String>,
    /// Property names offered as completions for `%^{PROP}p`.
    pub property_completions: Vec<String>,
    /// Directory relative `%[file]` paths resolve against: the
    /// directory of the buffer capture was invoked from (the GUI
    /// analogue of Emacs `default-directory`), set by the app.
    pub base_dir: Option<PathBuf>,
    /// Title of the currently clocked task (`%k`, Emacs
    /// `org-clock-heading`); `None` expands to empty text.
    pub clock_title: Option<String>,
    /// Link to the currently clocked task (`%K`, Emacs
    /// `org-store-link` at the clock marker); `None` expands to
    /// empty text.
    pub clock_link: Option<CaptureLink>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expanded {
    pub text: String,
    /// Byte offset of `%?` inside `text`, when present.
    pub cursor: Option<usize>,
    /// Unanswered prompt occurrences, in template order.
    pub prompts: Vec<PromptRequest>,
}

/// Occurrence bookkeeping for one expansion pass: each prompt
/// occurrence gets a stable key, a resolved value (answer or
/// default), and a slot in the ordinary (`%\N`) and/or all
/// (`%\*N`) back-reference pools.
struct PromptBook<'a> {
    answers: &'a HashMap<String, String>,
    prompts: Vec<PromptRequest>,
    ordinary: Vec<String>,
    all: Vec<String>,
    occ: usize,
}

impl PromptBook<'_> {
    fn ask(
        &mut self,
        label: &str,
        default: &str,
        completions: Vec<String>,
        kind: PromptKind,
        ordinary: bool,
    ) -> String {
        self.occ += 1;
        let key = format!("prompt#{}:{label}", self.occ);
        let val = match self.answers.get(&key) {
            Some(v) => v.clone(),
            None => {
                self.prompts.push(PromptRequest {
                    key: key.clone(),
                    label: label.to_string(),
                    default: default.to_string(),
                    completions,
                    kind,
                });
                default.to_string()
            }
        };
        self.all.push(val.clone());
        if ordinary {
            self.ordinary.push(val.clone());
        }
        val
    }
}

fn kill_default(ctx: &CaptureCtx) -> String {
    ctx.kill_ring_head
        .clone()
        .or_else(|| ctx.clipboard.clone())
        .unwrap_or_default()
}

fn wrap_as_link(v: &str) -> String {
    if v.is_empty() || v.starts_with("[[") {
        v.to_string()
    } else {
        format!("[[{v}]]")
    }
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
///
/// Single pass over the template text only: values inserted from
/// contexts (prompt answers, `%i`, `%[file]` contents, link
/// annotations) are never rescanned for escapes, so a `%?` inside
/// any of them stays literal text.
pub fn expand(template: &str, ctx: &CaptureCtx) -> Result<Expanded, String> {
    let now = ctx
        .now
        .unwrap_or(DateTime::new(Date::new(1970, 1, 1).unwrap(), None));
    let mut out = String::with_capacity(template.len());
    let mut cursor: Option<usize> = None;
    let mut book = PromptBook {
        answers: &ctx.prompt_answers,
        prompts: Vec::new(),
        ordinary: Vec::new(),
        all: Vec::new(),
        occ: 0,
    };
    // Literal template text on the current line, for the `%i`
    // continuation prefix. Escapes do not extend it.
    let mut line_prefix = String::new();
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c == '\\' {
            if chars.get(i) == Some(&'%') {
                out.push('%');
                line_prefix.push('%');
                i += 1;
            } else {
                out.push('\\');
                line_prefix.push('\\');
            }
            continue;
        }
        if c != '%' {
            out.push(c);
            if c == '\n' {
                line_prefix.clear();
            } else {
                line_prefix.push(c);
            }
            continue;
        }
        let Some(&esc) = chars.get(i) else {
            out.push('%');
            break;
        };
        i += 1;
        match esc {
            '%' => {
                out.push('%');
                line_prefix.push('%');
            }
            '?' => {
                if cursor.is_none() {
                    cursor = Some(out.len());
                }
            }
            'U' => out.push_str(&stamp(now, false, true)),
            'T' => out.push_str(&stamp(now, true, true)),
            'u' => out.push_str(&stamp(now, false, false)),
            't' => out.push_str(&stamp(now, true, false)),
            'i' => {
                let init = &ctx.initial;
                if line_prefix.is_empty() || !init.contains('\n') {
                    out.push_str(init);
                } else {
                    // Repeat the template line's prefix at the start
                    // of every continuation line of `%i` (Emacs).
                    let parts: Vec<&str> = init.split('\n').collect();
                    let last = parts.len() - 1;
                    for (idx, part) in parts.iter().enumerate() {
                        if idx > 0 {
                            out.push('\n');
                            let trailing_empty =
                                idx == last && part.is_empty() && init.ends_with('\n');
                            if !trailing_empty {
                                out.push_str(&line_prefix);
                            }
                        }
                        out.push_str(part);
                    }
                }
            }
            'a' | 'l' | 'L' => {
                let Some(link) = &ctx.link else {
                    return Err(format!(
                        "unsupported capture escape %{esc} (no link at point in Org Paper)"
                    ));
                };
                out.push_str(match esc {
                    'a' => &link.annotation,
                    'l' => &link.literal,
                    _ => &link.content,
                });
            }
            'A' => {
                let Some(link) = &ctx.link else {
                    return Err(
                        "unsupported capture escape %A (no link at point in Org Paper)".into(),
                    );
                };
                let raw = link.raw_target.clone();
                let v = book.ask(
                    "Link description",
                    &link.description,
                    Vec::new(),
                    PromptKind::LinkDescription,
                    false,
                );
                if v.is_empty() {
                    out.push_str(&format!("[[{raw}]]"));
                } else {
                    out.push_str(&format!("[[{raw}][{v}]]"));
                }
            }
            'c' => match &ctx.kill_ring_head {
                Some(v) => out.push_str(v),
                None => return Err("unsupported capture escape %c (kill ring is empty)".into()),
            },
            'x' => match &ctx.clipboard {
                Some(v) => out.push_str(v),
                None => return Err("unsupported capture escape %x (clipboard is empty)".into()),
            },
            'k' => {
                if let Some(title) = &ctx.clock_title {
                    out.push_str(title);
                }
            }
            'K' => {
                if let Some(link) = &ctx.clock_link {
                    if !link.annotation.is_empty() {
                        out.push_str(&link.annotation);
                    } else {
                        out.push_str(&link.literal);
                    }
                }
            }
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
                        i += 1; // consume '}'
                        // Optional specialized-kind suffix: g G t T u U C L p.
                        let suffix = chars
                            .get(i)
                            .filter(|c| {
                                matches!(c, 'g' | 'G' | 't' | 'T' | 'u' | 'U' | 'C' | 'L' | 'p')
                            })
                            .copied();
                        if suffix.is_some() {
                            i += 1;
                        }
                        let mut parts = inner.split('|');
                        let label = parts.next().unwrap_or("").trim().to_string();
                        let default_part = parts.next().map(|s| s.to_string());
                        let completions: Vec<String> =
                            parts.map(|s| s.trim().to_string()).collect();
                        let named = |label: &str, fallback: &str| -> String {
                            if label.is_empty() {
                                fallback.to_string()
                            } else {
                                label.to_string()
                            }
                        };
                        let (prompt_label, def, comps, pkind, ordinary) = match suffix {
                            Some('g') | Some('G') => (
                                named(&label, "Tags"),
                                default_part.unwrap_or_default(),
                                completions,
                                PromptKind::Tags,
                                false,
                            ),
                            Some(k @ ('t' | 'T' | 'u' | 'U')) => {
                                let active = k.is_ascii_lowercase();
                                let with_time = k.is_ascii_uppercase();
                                (
                                    named(&label, "Date"),
                                    default_part.unwrap_or_else(|| stamp(now, active, with_time)),
                                    completions,
                                    PromptKind::Date { active, with_time },
                                    false,
                                )
                            }
                            Some('C') => (
                                named(&label, "Kill/clipboard"),
                                default_part.unwrap_or_else(|| kill_default(ctx)),
                                completions,
                                PromptKind::KillClipboard { as_link: false },
                                false,
                            ),
                            Some('L') => (
                                named(&label, "Kill/clipboard"),
                                default_part.unwrap_or_else(|| kill_default(ctx)),
                                completions,
                                PromptKind::KillClipboard { as_link: true },
                                false,
                            ),
                            Some('p') => (
                                label.clone(),
                                default_part.unwrap_or_default(),
                                if completions.is_empty() {
                                    ctx.property_completions.clone()
                                } else {
                                    completions
                                },
                                PromptKind::Property(label.clone()),
                                false,
                            ),
                            _ => (
                                label.clone(),
                                default_part.unwrap_or_default(),
                                completions,
                                PromptKind::Text,
                                true,
                            ),
                        };
                        let v = book.ask(&prompt_label, &def, comps, pkind, ordinary);
                        if suffix == Some('L') {
                            out.push_str(&wrap_as_link(&v));
                        } else {
                            out.push_str(&v);
                        }
                    }
                    'g' | 'G' => {
                        i += 1;
                        let v = book.ask("Tags", "", Vec::new(), PromptKind::Tags, false);
                        out.push_str(&v);
                    }
                    't' | 'T' | 'u' | 'U' => {
                        i += 1;
                        let active = kind == 't' || kind == 'T';
                        let with_time = kind == 'T' || kind == 'U';
                        let def = stamp(now, active, with_time);
                        let v = book.ask(
                            "Date",
                            &def,
                            Vec::new(),
                            PromptKind::Date { active, with_time },
                            false,
                        );
                        out.push_str(&v);
                    }
                    'C' | 'L' => {
                        i += 1;
                        let as_link = kind == 'L';
                        let def = kill_default(ctx);
                        let v = book.ask(
                            "Kill/clipboard",
                            &def,
                            Vec::new(),
                            PromptKind::KillClipboard { as_link },
                            false,
                        );
                        if as_link {
                            out.push_str(&wrap_as_link(&v));
                        } else {
                            out.push_str(&v);
                        }
                    }
                    other => return Err(format!("unsupported capture escape %^{other}")),
                }
            }
            '(' => {
                return Err(
                    "%(sexp) capture escapes need Elisp execution and are refused in v1".into(),
                );
            }
            '[' => {
                let start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                if i >= chars.len() {
                    return Err("unterminated %[…] in capture template".into());
                }
                let path: String = chars[start..i].iter().collect();
                i += 1; // consume ']'
                match ctx.files.get(&path) {
                    Some(content) => out.push_str(content),
                    None => {
                        return Err(format!(
                            "%[{path}] was not preloaded by the service (missing or unreadable file)"
                        ));
                    }
                }
            }
            ':' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '-')
                {
                    i += 1;
                }
                if start == i {
                    return Err("malformed %: capture escape (no keyword)".into());
                }
                let kw: String = chars[start..i].iter().collect();
                match ctx.link_keywords.get(&kw) {
                    Some(v) => out.push_str(v),
                    None => {
                        return Err(format!(
                            "%:{kw} is not available in this capture context (supported: link, description, annotation)"
                        ));
                    }
                }
            }
            '\\' => {
                // %\N (ordinary prompts) / %\*N (all prompts).
                let all = if chars.get(i) == Some(&'*') {
                    i += 1;
                    true
                } else {
                    false
                };
                let start = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if start == i {
                    return Err("malformed %\\ capture escape (expected a number)".into());
                }
                let digits: String = chars[start..i].iter().collect();
                let n: usize = digits.parse().unwrap_or(0);
                let pool = if all { &book.all } else { &book.ordinary };
                match n.checked_sub(1).and_then(|idx| pool.get(idx)).cloned() {
                    Some(v) => out.push_str(&v),
                    None => {
                        let star = if all { "*" } else { "" };
                        return Err(format!(
                            "%\\{star}{n} refers to prompt {n}, which this template has not asked"
                        ));
                    }
                }
            }
            other => return Err(format!("unknown capture escape %{other}")),
        }
    }
    Ok(Expanded {
        text: out,
        cursor,
        prompts: book.prompts,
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
    // Headline targets match exactly (after trimming), as in Emacs:
    // "INBOX" and "Inbox" are different headlines. The found flag is
    // reused below for the created-headline splice instead of
    // scanning the outlines a second time.
    let mut headline_found = false;
    let (insert_at, headline_level) = match target {
        CaptureTarget::Eof => (doc_text.len(), None),
        CaptureTarget::Headline(title) => {
            let found = doc
                .outlines()
                .find(|o| o.heading().title().text().to_string().trim() == title.trim());
            match found {
                Some(o) => {
                    headline_found = true;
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
    // When the target headline had to be created, splice it in first.
    let mut pre_headline = String::new();
    if let CaptureTarget::Headline(title) = target {
        if !headline_found {
            let head = format!("* {}\n", title.trim());
            // Level created is 1; the entry body above was leveled to 2
            // relative to a level-1 parent.
            pre_headline = head;
        }
    }
    let base = prefix.len() + separator.len();
    // One edit replaces the trimmed blank lines at the insertion point
    // with the separator, the created headline and the body. The
    // EditSet is only the construction mechanism here: `CaptureInsert`
    // stays text plus cursor, as no consumer maps positions through a
    // capture.
    let mut replacement = String::with_capacity(separator.len() + pre_headline.len() + body.len());
    replacement.push_str(separator);
    replacement.push_str(&pre_headline);
    replacement.push_str(&body);
    let ts = |n: usize| TextSize::from(u32::try_from(n).unwrap_or(u32::MAX));
    let edits = EditSet::single(
        doc_text,
        TextRange::new(ts(prefix.len()), ts(insert_at)),
        replacement,
    )
    .expect("capture splice range is inside the document by construction");
    let out = edits.apply_to_text(doc_text);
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

/// Insert `subtree` (a heading-led text block, e.g. the archived text
/// from `ops::archive_subtree`) into `doc_text` under the headline
/// named `heading`, releveled as the heading's child. The subtree
/// lands as the heading's last child, at the end of its subtree —
/// the Emacs `org-archive` placement for a `::Heading` location. A
/// missing heading is created at the end of the document (level 1).
/// Headline matching is exact, as for capture targets.
pub fn insert_under_heading(
    doc_text: &str,
    cfg: &CoreConfig,
    heading: &str,
    subtree: &str,
) -> String {
    let expanded = Expanded {
        text: subtree.to_string(),
        cursor: None,
        prompts: Vec::new(),
    };
    insert_capture(
        doc_text,
        cfg,
        &CaptureTarget::Headline(heading.to_string()),
        &expanded,
    )
    .text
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
            user: "judaew".into(),
            ..Default::default()
        }
    }

    #[test]
    fn expands_escapes() {
        let e = expand("* TODO %? %U %t %i %< %Y-%m-%d>", &ctx()).unwrap();
        assert_eq!(
            e.text,
            "* TODO  [2026-12-15 Tue 10:30] <2026-12-15 Tue> selected text  2026-12-15"
        );
        assert_eq!(e.cursor, Some(7));
    }

    #[test]
    fn prompts_and_reexpansion() {
        let e = expand("* %^{Task|Untitled} %^g", &ctx()).unwrap();
        let labels: Vec<&str> = e.prompts.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, vec!["Task", "Tags"]);
        assert!(e.text.contains("Untitled"));
        let mut c = ctx();
        c.prompt_answers
            .insert("prompt#1:Task".into(), "Call mom".into());
        c.prompt_answers
            .insert("prompt#2:Tags".into(), ":family:".into());
        let e2 = expand("* %^{Task|Untitled} %^g", &c).unwrap();
        assert_eq!(e2.text, "* Call mom :family:");
        assert!(e2.prompts.is_empty());
    }

    #[test]
    fn repeated_prompts_are_distinct_occurrences() {
        let mut c = ctx();
        c.prompt_answers
            .insert("prompt#1:Name".into(), "Ada".into());
        c.prompt_answers
            .insert("prompt#2:Name".into(), "Bob".into());
        let e = expand("%^{Name} %^{Name}", &c).unwrap();
        assert_eq!(e.text, "Ada Bob");
        assert!(e.prompts.is_empty());
        // Unanswered: two prompts, two keys.
        let e = expand("%^{Name} %^{Name}", &ctx()).unwrap();
        assert_eq!(e.prompts.len(), 2);
        assert_ne!(e.prompts[0].key, e.prompts[1].key);
    }

    #[test]
    fn prompt_backreferences() {
        // %\N counts ordinary prompts only; %\*N counts all.
        let mut c = ctx();
        c.prompt_answers.insert("prompt#1:A".into(), "ANS".into());
        c.prompt_answers.insert("prompt#2:Tags".into(), "T".into());
        let e = expand("%^{A|one} %^g %\\1 %\\*2", &c).unwrap();
        assert_eq!(e.text, "ANS T ANS T");
        assert!(expand("%\\2", &ctx()).is_err());
        assert!(expand("%\\*1", &ctx()).is_err());
    }

    #[test]
    fn specialized_prompt_suffixes_are_consumed() {
        let e = expand("%^{Birthday}t %^{Topic}g", &ctx()).unwrap();
        assert!(!e.text.contains("Birthday"), "{}", e.text);
        assert_eq!(e.prompts.len(), 2);
        assert_eq!(e.prompts[0].label, "Birthday");
        assert!(matches!(
            e.prompts[0].kind,
            PromptKind::Date {
                active: true,
                with_time: false
            }
        ));
        assert_eq!(e.prompts[1].label, "Topic");
        assert_eq!(e.prompts[1].kind, PromptKind::Tags);
    }

    #[test]
    fn prompt_default_and_completions() {
        let e = expand("%^{Pick|def|alpha|beta}", &ctx()).unwrap();
        assert_eq!(e.text, "def");
        assert_eq!(e.prompts[0].default, "def");
        assert_eq!(e.prompts[0].completions, vec!["alpha", "beta"]);
    }

    #[test]
    fn property_prompt_kind() {
        let mut c = ctx();
        c.property_completions = vec!["Effort".into()];
        let e = expand("%^{Effort}p", &c).unwrap();
        assert_eq!(e.prompts[0].kind, PromptKind::Property("Effort".into()));
        assert_eq!(e.prompts[0].completions, vec!["Effort"]);
        assert_eq!(e.text, "");
    }

    #[test]
    fn literal_percent_forms() {
        // \% is the Emacs literal-percent escape; %% is an Org
        // Paper extension. Neither starts an escape.
        let e = expand("\\%U %%", &ctx()).unwrap();
        assert_eq!(e.text, "%U %");
    }

    #[test]
    fn initial_content_gets_line_prefix() {
        let mut c = ctx();
        c.initial = "one\ntwo".into();
        let e = expand("- %i", &c).unwrap();
        assert_eq!(e.text, "- one\n- two");
        // No prefix when %i starts the line.
        let e = expand("%i", &c).unwrap();
        assert_eq!(e.text, "one\ntwo");
    }

    #[test]
    fn file_include_is_verbatim_not_rescanned() {
        let mut c = ctx();
        c.files.insert("note.txt".into(), "content %U %?".into());
        let e = expand("* %[note.txt] end", &c).unwrap();
        assert_eq!(e.text, "* content %U %? end");
        assert_eq!(e.cursor, None);
        // Not preloaded -> whole capture errors.
        assert!(expand("* %[note.txt]", &ctx()).is_err());
        assert!(expand("* %[note.txt", &ctx()).is_err());
    }

    #[test]
    fn inserted_answers_are_not_rescanned() {
        let mut c = ctx();
        c.prompt_answers
            .insert("prompt#1:X".into(), "50%? %U".into());
        let e = expand("%^{X}", &c).unwrap();
        assert_eq!(e.text, "50%? %U");
        assert_eq!(e.cursor, None);
    }

    fn link_ctx() -> CaptureCtx {
        let mut c = ctx();
        c.link = Some(CaptureLink {
            raw_target: "https://example.com/page".into(),
            description: "Example".into(),
            annotation: "[[https://example.com/page][Example]]".into(),
            literal: "[[https://example.com/page][Example]]".into(),
            content: "Example".into(),
        });
        c.link_keywords
            .insert("link".into(), "https://example.com/page".into());
        c.link_keywords
            .insert("description".into(), "Example".into());
        c.link_keywords.insert(
            "annotation".into(),
            "[[https://example.com/page][Example]]".into(),
        );
        c
    }

    #[test]
    fn link_context_escapes() {
        let e = expand("%a|%l|%L|%:link|%:description", &link_ctx()).unwrap();
        assert_eq!(
            e.text,
            "[[https://example.com/page][Example]]|[[https://example.com/page][Example]]|Example|https://example.com/page|Example"
        );
        // Unknown keyword fails fast, never empty.
        assert!(expand("%:url", &link_ctx()).is_err());
        // %A defaults to the current description, answer replaces it
        // while keeping the raw target.
        let e = expand("%A", &link_ctx()).unwrap();
        assert_eq!(e.text, "[[https://example.com/page][Example]]");
        assert_eq!(e.prompts[0].label, "Link description");
        let mut c = link_ctx();
        c.prompt_answers
            .insert("prompt#1:Link description".into(), "New desc".into());
        let e = expand("%A", &c).unwrap();
        assert_eq!(e.text, "[[https://example.com/page][New desc]]");
    }

    #[test]
    fn kill_and_clipboard_escapes() {
        let mut c = ctx();
        c.kill_ring_head = Some("killed".into());
        c.clipboard = Some("clipped".into());
        let e = expand("%c %x %^C", &c).unwrap();
        assert_eq!(e.text, "killed clipped killed");
        assert_eq!(
            e.prompts[0].kind,
            PromptKind::KillClipboard { as_link: false }
        );
        let e = expand("%^L", &c).unwrap();
        assert_eq!(e.text, "[[killed]]");
        let mut c2 = ctx();
        c2.prompt_answers
            .insert("prompt#1:Kill/clipboard".into(), "chosen".into());
        let e = expand("%^L", &c2).unwrap();
        assert_eq!(e.text, "[[chosen]]");
    }

    #[test]
    fn rejects_elisp_escape() {
        assert!(expand("%(message 1)", &ctx()).is_err());
    }

    #[test]
    fn rejects_context_escapes_without_source() {
        // No annotation/link/kill-ring/clipboard contexts exist;
        // these error instead of expanding to empty text. The
        // clock escapes are the Emacs-matching exception below.
        for esc in ["%a", "%A", "%l", "%L", "%c", "%x"] {
            assert!(expand(esc, &ctx()).is_err(), "{esc} should error");
        }
    }

    #[test]
    fn expands_clock_escapes() {
        // No running clock: both expand to empty, as in Emacs.
        let e = expand("[%k][%K]", &ctx()).unwrap();
        assert_eq!(e.text, "[][]");
        let mut c = ctx();
        c.clock_title = Some("Write report".into());
        c.clock_link = Some(CaptureLink {
            raw_target: "id:abc-123".into(),
            description: "Write report".into(),
            annotation: "[[id:abc-123][Write report]]".into(),
            literal: "[[id:abc-123][Write report]]".into(),
            content: "Write report".into(),
        });
        let e = expand("%k %K", &c).unwrap();
        assert_eq!(e.text, "Write report [[id:abc-123][Write report]]");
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

    // -- geometry oracle for the EditSet migration (phase 2) -----------------
    // Pins insertion geometry as-is: last-child placement under a
    // headline, blank-line normalization, releveling, cursor mapping.
    // The exact-match headline rule is pinned separately with B2.8.

    #[test]
    fn inserts_at_eof_with_blank_separator() {
        let cfg = CoreConfig::default();
        let src = "* A\n";
        let e = expand("* TODO new", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Eof, &e);
        assert_eq!(out.text, "* A\n\n* TODO new\n");
    }

    #[test]
    fn inserts_under_nested_headline_releveled() {
        let cfg = CoreConfig::default();
        let src = "* Top\n** Mid\n*** Deep\nold\n* Next\n";
        let e = expand("* TODO new thing", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("Deep".into()), &e);
        assert!(
            out.text
                .contains("*** Deep\nold\n\n**** TODO new thing\n* Next\n"),
            "{}",
            out.text
        );
    }

    #[test]
    fn inserts_under_last_headline_at_eof() {
        let cfg = CoreConfig::default();
        let src = "* A\nbody\n";
        let e = expand("* TODO new", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("A".into()), &e);
        assert_eq!(out.text, "* A\nbody\n\n** TODO new\n");
    }

    #[test]
    fn inserts_into_empty_document_creating_headline() {
        let cfg = CoreConfig::default();
        let e = expand("* TODO new", &ctx()).unwrap();
        let out = insert_capture("", &cfg, &CaptureTarget::Headline("Inbox".into()), &e);
        assert_eq!(out.text, "* Inbox\n** TODO new\n");
        // No %? in the template: cursor lands at the inserted body start
        // (releveled to level 2 under the created level-1 headline).
        assert!(
            out.text[out.cursor..].starts_with("** TODO new"),
            "{}",
            out.text
        );
    }

    #[test]
    fn inserts_when_document_has_no_trailing_newline() {
        let cfg = CoreConfig::default();
        let src = "* A\nbody";
        let e = expand("* TODO new", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("A".into()), &e);
        assert_eq!(out.text, "* A\nbody\n\n** TODO new\n");
    }

    #[test]
    fn cursor_tracks_relevel_delta() {
        let cfg = CoreConfig::default();
        let src = "* Inbox\nold note\n* Other\n";
        let e = expand("* TODO %?new thing", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("Inbox".into()), &e);
        assert!(out.text.contains("** TODO new thing"), "{}", out.text);
        assert_eq!(&out.text[out.cursor..out.cursor + 3], "new", "{}", out.text);
    }

    #[test]
    fn plain_body_appends_to_the_section() {
        let cfg = CoreConfig::default();
        let src = "* Inbox\nold\n";
        let e = expand("plain note", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("Inbox".into()), &e);
        assert_eq!(out.text, "* Inbox\nold\nplain note\n");
    }

    #[test]
    fn headline_targets_match_exactly_not_case_insensitively() {
        // B2.8: with both "Inbox" and "INBOX" present, the exact one
        // wins; with only one present, a differently-cased target
        // creates a new headline instead of capturing into it.
        let cfg = CoreConfig::default();
        let src = "* Inbox\nfirst\n* INBOX\nsecond\n";
        let e = expand("* TODO new thing", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("INBOX".into()), &e);
        assert!(
            out.text.contains("* INBOX\nsecond\n\n** TODO new thing"),
            "{}",
            out.text
        );
        assert!(
            !out.text.contains("first\n\n** TODO new thing"),
            "{}",
            out.text
        );

        let src = "* Inbox\nold\n";
        let e = expand("* TODO new thing", &ctx()).unwrap();
        let out = insert_capture(src, &cfg, &CaptureTarget::Headline("INBOX".into()), &e);
        assert_eq!(out.text, "* Inbox\nold\n\n* INBOX\n** TODO new thing\n");
    }

    #[test]
    fn insert_under_heading_existing_missing_and_nested() {
        let cfg = CoreConfig::default();
        let subtree = "* TODO Old\nbody\n";

        // Existing level-1 heading: last child, releveled to level 2.
        let out = insert_under_heading("* Archive\n", &cfg, "Archive", subtree);
        assert_eq!(out, "* Archive\n\n** TODO Old\nbody\n");

        // Missing heading: created at level 1 at EOF, subtree level 2.
        let out = insert_under_heading("* Other\n", &cfg, "Archive", subtree);
        assert_eq!(out, "* Other\n\n* Archive\n** TODO Old\nbody\n");

        // Nested heading: subtree releveled below it, before the next
        // top-level headline.
        let doc = "* Top\n** Archive\nold\n* Next\n";
        let out = insert_under_heading(doc, &cfg, "Archive", subtree);
        assert_eq!(
            out,
            "* Top\n** Archive\nold\n\n*** TODO Old\nbody\n* Next\n"
        );

        // Empty archive document.
        let out = insert_under_heading("", &cfg, "Archive", subtree);
        assert_eq!(out, "* Archive\n** TODO Old\nbody\n");

        // Exact matching: a differently-cased heading is missing.
        let out = insert_under_heading("* archive\n", &cfg, "Archive", subtree);
        assert_eq!(out, "* archive\n\n* Archive\n** TODO Old\nbody\n");
    }
}
