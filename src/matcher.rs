//! Agenda matcher expressions (`org-tags-view` / custom-command
//! matching): a boolean search string tested against entries.
//!
//! Grammar (Org Manual 11.3.3): an OR of AND clauses, `|` binding
//! weaker than the implicit AND (and `&`); parentheses are not part
//! of the syntax, as in Emacs. A term is an optionally signed atom:
//!
//! * `+work`, `-boss`, `work` — tag present/absent (tested against
//!   the inherited `tags_all`, case-insensitive);
//! * `{regexp}` — any tag matches the Emacs regexp;
//! * `/regexp/` — the headline matches the regexp;
//! * `KEY<op>value`, `KEY="str"`, `KEY={regexp}` — property tests
//!   (`<`, `<=`, `>`, `>=`, `=`, `==`, `<>`, `!=`, `/=`, each
//!   optionally starred `<*` … to require the property present).
//!   Special keys: `TODO` (value may list states with `|`),
//!   `PRIORITY` (by rank), `LEVEL`, `EFFORT` (by duration),
//!   `SCHEDULED`/`DEADLINE` (quoted `"<date>"`, by date),
//!   `CATEGORY` (the entry's resolved category);
//! * a trailing `/TODOEXPR` (legacy form: `work/WAITING`,
//!   `work/!-WAITING-NEXT`) desugars to TODO tests.
//!
//! Compilation is pure; matching needs the entry slice (for
//! top-headline and ancestor tests) plus the config (priority
//! default). Syntactic errors are returned to the caller, which
//! keeps the previous matcher.

use crate::config::CoreConfig;
use crate::date::Date;
use crate::model::Entry;
use crate::regexp::EmacsRegexp;

/// Comparison operators in property terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn test_ord(self, ord: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::*;
        match self {
            CmpOp::Eq => ord == Equal,
            CmpOp::Ne => ord != Equal,
            CmpOp::Lt => ord == Less,
            CmpOp::Le => ord != Greater,
            CmpOp::Gt => ord == Greater,
            CmpOp::Ge => ord != Less,
        }
    }
    fn test_num(self, a: f64, b: f64) -> bool {
        self.test_ord(a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal))
    }
}

#[derive(Debug, Clone)]
enum PropVal {
    Str(String),
    Re(EmacsRegexp),
}

#[derive(Debug, Clone)]
enum Term {
    Tag {
        neg: bool,
        name: String,
    },
    TagRe {
        neg: bool,
        re: EmacsRegexp,
    },
    TitleRe {
        neg: bool,
        re: EmacsRegexp,
    },
    Prop {
        neg: bool,
        key: String,
        op: CmpOp,
        starred: bool,
        value: PropVal,
    },
    /// Legacy `/TODOEXPR` desugared: `only_todo` is the `!` form;
    /// choices are (negated, keyword) pairs.
    LegacyTodo {
        neg: bool,
        only_todo: bool,
        choices: Vec<(bool, String)>,
    },
    TopHeadline {
        neg: bool,
        title: String,
    },
}

impl Term {
    fn negated(&self) -> bool {
        match self {
            Term::Tag { neg, .. }
            | Term::TagRe { neg, .. }
            | Term::TitleRe { neg, .. }
            | Term::Prop { neg, .. }
            | Term::LegacyTodo { neg, .. }
            | Term::TopHeadline { neg, .. } => *neg,
        }
    }

    fn warning(&self) -> Option<&str> {
        match self {
            Term::TagRe { re, .. } | Term::TitleRe { re, .. } => re.warning.as_deref(),
            Term::Prop {
                value: PropVal::Re(re),
                ..
            } => re.warning.as_deref(),
            _ => None,
        }
    }
}

/// A compiled matcher expression.
#[derive(Debug, Clone)]
pub struct AgendaMatcher {
    or: Vec<Vec<Term>>,
    raw: String,
    /// Set when some regexp term fell back to literal search.
    pub warning: Option<String>,
}

impl AgendaMatcher {
    /// A matcher that accepts everything (empty clause).
    pub fn all() -> AgendaMatcher {
        AgendaMatcher {
            or: vec![Vec::new()],
            raw: String::new(),
            warning: None,
        }
    }

    /// The raw expression this matcher was compiled from.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Conjunction with another matcher (cross-product of clauses),
    /// used to layer a live agenda filter over a command's matcher.
    pub fn and(&self, other: &AgendaMatcher) -> AgendaMatcher {
        let mut or = Vec::new();
        for a in &self.or {
            for b in &other.or {
                let mut clause = a.clone();
                clause.extend(b.iter().cloned());
                or.push(clause);
            }
        }
        let mut m = AgendaMatcher {
            or,
            raw: format!("{}+{}", self.raw, other.raw),
            warning: None,
        };
        m.refresh_warning();
        m
    }

    /// Compile a matcher expression. Errors carry a readable message;
    /// an empty expression compiles to accept-all.
    pub fn compile(expr: &str) -> Result<AgendaMatcher, String> {
        let mut p = Parser {
            chars: expr.chars().collect(),
            pos: 0,
            raw: expr.to_string(),
        };
        let or = p.parse_expr()?;
        let mut m = AgendaMatcher {
            or,
            raw: expr.to_string(),
            warning: None,
        };
        m.refresh_warning();
        Ok(m)
    }

    fn refresh_warning(&mut self) {
        let mut warns: Vec<String> = Vec::new();
        for clause in &self.or {
            for t in clause {
                if let Some(w) = t.warning() {
                    warns.push(w.to_string());
                }
            }
        }
        self.warning = if warns.is_empty() {
            None
        } else {
            Some(warns.join("; "))
        };
    }

    /// OR of ANDs: some clause whose terms all hold (negation applied
    /// per term).
    pub fn matches(&self, entries: &[Entry], idx: usize, cfg: &CoreConfig) -> bool {
        self.or.iter().any(|clause| {
            clause
                .iter()
                .all(|t| term_matches(t, entries, idx, cfg) != t.negated())
        })
    }

    /// Filter helper: indices of entries matching, commented entries
    /// included in the caller's decision (this fn does not skip them).
    pub fn filter_indices(&self, entries: &[Entry], cfg: &CoreConfig) -> Vec<usize> {
        (0..entries.len())
            .filter(|&i| self.matches(entries, i, cfg))
            .collect()
    }
}

/// Matcher restricting to one top-level headline (the `^` agenda
/// filter). Built programmatically because titles may contain
/// matcher syntax characters.
pub fn top_headline_matcher(title: &str) -> AgendaMatcher {
    let mut m = AgendaMatcher {
        or: vec![vec![Term::TopHeadline {
            neg: false,
            title: title.to_string(),
        }]],
        raw: format!("^{title}"),
        warning: None,
    };
    m.refresh_warning();
    m
}

fn top_headline_title(entries: &[Entry], idx: usize) -> String {
    let e = &entries[idx];
    if e.level == 1 {
        return e.title.clone();
    }
    let mut top = String::new();
    for a in &entries[..idx] {
        if a.file == e.file && a.level == 1 && a.start < e.start && e.start < a.subtree_end {
            top = a.title.clone();
        }
    }
    top
}

fn term_matches(t: &Term, entries: &[Entry], idx: usize, cfg: &CoreConfig) -> bool {
    let e = &entries[idx];
    match t {
        Term::Tag { name, .. } => e.tags_all.iter().any(|x| x.eq_ignore_ascii_case(name)),
        Term::TagRe { re, .. } => e.tags_all.iter().any(|x| re.is_match(x)),
        Term::TitleRe { re, .. } => re.is_match(&e.title),
        Term::TopHeadline { title, .. } => {
            top_headline_title(entries, idx).eq_ignore_ascii_case(title)
        }
        Term::LegacyTodo {
            only_todo, choices, ..
        } => {
            if *only_todo && (e.todo.is_none() || e.is_done) {
                return false;
            }
            let kw = e.todo.as_deref();
            let mut any_pos = false;
            let mut pos_hit = false;
            for (neg, name) in choices {
                let hit = kw.map(|k| k.eq_ignore_ascii_case(name)).unwrap_or(false);
                if *neg {
                    if hit {
                        return false;
                    }
                } else {
                    any_pos = true;
                    pos_hit |= hit;
                }
            }
            !any_pos || pos_hit
        }
        Term::Prop {
            key,
            op,
            starred,
            value,
            ..
        } => prop_matches(e, entries, idx, cfg, key, *op, *starred, value),
    }
}

fn prop_str_value(v: &PropVal) -> Option<&str> {
    match v {
        PropVal::Str(s) => Some(s),
        PropVal::Re(_) => None,
    }
}

fn prop_matches(
    e: &Entry,
    entries: &[Entry],
    idx: usize,
    cfg: &CoreConfig,
    key: &str,
    op: CmpOp,
    starred: bool,
    value: &PropVal,
) -> bool {
    let ukey = key.to_ascii_uppercase();
    let vs = prop_str_value(value);

    // Regexp-valued comparison: `KEY={regexp}`.
    if let PropVal::Re(re) = value {
        let lhs = special_prop_string(e, entries, idx, cfg, &ukey);
        let hit = lhs.map(|s| re.is_match(&s)).unwrap_or(false);
        return match op {
            CmpOp::Eq => hit,
            CmpOp::Ne => !hit,
            _ => false,
        };
    }
    let vs = vs.unwrap_or("");
    match ukey.as_str() {
        "TODO" => {
            let hit = e
                .todo
                .as_deref()
                .map(|kw| vs.split('|').any(|s| kw.eq_ignore_ascii_case(s.trim())))
                .unwrap_or(false);
            match op {
                CmpOp::Eq => hit,
                CmpOp::Ne => !hit,
                _ => false,
            }
        }
        "LEVEL" => match vs.trim().parse::<f64>() {
            Ok(n) => op.test_num(e.level as f64, n),
            Err(_) => false,
        },
        "PRIORITY" => {
            let eff = e.effective_priority(cfg);
            match crate::model::Priority::parse(vs.trim()) {
                Some(p) => op.test_ord(eff.rank().cmp(&p.rank())),
                None => op.test_ord(eff.label().cmp(&vs.trim().to_string())),
            }
        }
        "EFFORT" => {
            let lhs = e.effective_effort().and_then(parse_duration_minutes);
            if starred && lhs.is_none() {
                return false;
            }
            let rhs = parse_duration_minutes(vs)
                .or_else(|| vs.trim().parse::<f64>().ok().map(|n| (n * 60.0) as i64));
            match (lhs, rhs) {
                (Some(a), Some(b)) => op.test_ord(a.cmp(&b)),
                _ => false,
            }
        }
        "SCHEDULED" | "DEADLINE" => {
            let ts = if ukey == "SCHEDULED" {
                &e.scheduled
            } else {
                &e.deadline
            };
            let day = ts.as_ref().and_then(|t| t.date_parsed());
            let want = vs.trim().trim_start_matches('<').trim_end_matches('>');
            match (day, parse_date_loose(want)) {
                (Some(a), Some(b)) => op.test_ord(a.cmp(&b)),
                _ => false,
            }
        }
        // Resolved once at extraction (model.rs); the matcher only
        // compares. Always present (file-stem fallback), so a starred
        // test degenerates to the plain comparison.
        "CATEGORY" => op.test_ord(e.category.as_str().cmp(vs)),
        _ => {
            let lhs = e.effective_property(key);
            if starred && lhs.is_none() {
                return false;
            }
            let lhs_s = lhs.unwrap_or("");
            // Numeric comparison when both sides read as numbers
            // (the `Effort<2` Emacs case works through EFFORT above;
            // generic numeric properties compare numerically).
            if let (Ok(a), Ok(b)) = (lhs_s.trim().parse::<f64>(), vs.trim().parse::<f64>()) {
                op.test_num(a, b)
            } else {
                op.test_ord(lhs_s.cmp(vs))
            }
        }
    }
}

fn parse_date_loose(s: &str) -> Option<Date> {
    let s = s.trim().split_whitespace().next()?;
    Date::parse(s)
}

fn special_prop_string(
    e: &Entry,
    _entries: &[Entry],
    _idx: usize,
    cfg: &CoreConfig,
    ukey: &str,
) -> Option<String> {
    match ukey {
        "TODO" => e.todo.clone(),
        "PRIORITY" => Some(e.effective_priority(cfg).label()),
        "LEVEL" => Some(e.level.to_string()),
        "EFFORT" => e.effective_effort().map(|s| s.to_string()),
        "SCHEDULED" => e.scheduled.as_ref().map(|t| t.date.clone()),
        "DEADLINE" => e.deadline.as_ref().map(|t| t.date.clone()),
        "CATEGORY" => Some(e.category.clone()),
        other => e.effective_property(other).map(|s| s.to_string()),
    }
}

/// Parse an Org duration (`1:30`, `1:30:00`, `1d3h5min`, `30min`) or a
/// bare number (minutes) to minutes. This is the matcher-side reading
/// of `Effort` values: `Effort>1:00` compares durations, not Emacs's
/// `string-to-number` prefix (documented deviation).
pub fn parse_duration_minutes(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains(':') {
        let mut it = s.split(':');
        let h: i64 = it.next()?.trim().parse().ok()?;
        let m: i64 = it.next()?.trim().parse().ok()?;
        let sec: i64 = match it.next() {
            Some(x) => x.trim().parse().ok()?,
            None => 0,
        };
        if it.next().is_some() {
            return None;
        }
        return Some(h * 60 + m + sec / 60);
    }
    // Number+unit groups; a bare trailing number is minutes.
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut total: f64 = 0.0;
    let mut any = false;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let mut seen_digit = false;
        let mut seen_dot = false;
        while i < chars.len() && (chars[i].is_ascii_digit() || (chars[i] == '.' && !seen_dot)) {
            seen_digit = true;
            seen_dot |= chars[i] == '.';
            i += 1;
        }
        if !seen_digit {
            return None;
        }
        let num: f64 = s[start..i].parse().ok()?;
        let ustart = i;
        while i < chars.len() && chars[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[ustart..i];
        let factor = match unit {
            "" => 1.0,
            "y" => 365.25 * 24.0 * 60.0,
            "w" => 7.0 * 24.0 * 60.0,
            "d" => 24.0 * 60.0,
            "h" => 60.0,
            "min" | "m" => 1.0,
            "s" => 1.0 / 60.0,
            _ => return None,
        };
        total += num * factor;
        any = true;
    }
    if any {
        Some(total.round() as i64)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Parser

struct Parser {
    chars: Vec<char>,
    pos: usize,
    raw: String,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn err(&self, msg: &str) -> String {
        format!("{msg} in matcher {:?} at position {}", self.raw, self.pos)
    }

    fn skip_separators(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '&')) {
            self.pos += 1;
        }
    }

    fn parse_expr(&mut self) -> Result<Vec<Vec<Term>>, String> {
        let mut clauses: Vec<Vec<Term>> = vec![Vec::new()];
        loop {
            self.skip_separators();
            let Some(c) = self.peek() else { break };
            if c == '|' {
                self.pos += 1;
                clauses.push(Vec::new());
                continue;
            }
            let neg = match c {
                '+' => {
                    self.pos += 1;
                    false
                }
                '-' => {
                    self.pos += 1;
                    true
                }
                _ => false,
            };
            self.skip_separators();
            if self.peek().is_none() {
                return Err(self.err("sign with no term"));
            }
            let term = self.parse_atom(neg)?;
            clauses.last_mut().expect("clause").push(term);
        }
        Ok(clauses)
    }

    fn parse_atom(&mut self, neg: bool) -> Result<Term, String> {
        match self.peek() {
            Some('/') => self.parse_slash_atom(neg),
            Some('{') => {
                let content = self.read_braced()?;
                Ok(Term::TagRe {
                    neg,
                    re: EmacsRegexp::new(&content),
                })
            }
            Some(_) => self.parse_word_atom(neg),
            None => Err(self.err("expected a term")),
        }
    }

    /// `/regexp/` title term, or the legacy `/TODOEXPR` suffix when no
    /// closing slash exists.
    fn parse_slash_atom(&mut self, neg: bool) -> Result<Term, String> {
        // Look for an unescaped closing slash.
        let mut j = self.pos + 1;
        let mut closing = None;
        while j < self.chars.len() {
            match self.chars[j] {
                '\\' => j += 2,
                '/' => {
                    closing = Some(j);
                    break;
                }
                _ => j += 1,
            }
        }
        if let Some(end) = closing {
            let content: String = self.chars[self.pos + 1..end].iter().collect();
            self.pos = end + 1;
            return Ok(Term::TitleRe {
                neg,
                re: EmacsRegexp::new(&content),
            });
        }
        // Legacy TODO expression: rest of the string.
        let rest: String = self.chars[self.pos + 1..].iter().collect();
        self.pos = self.chars.len();
        let rest = rest.trim();
        let (only_todo, rest) = match rest.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        // Each `|` group tokenizes into signed keywords written
        // back-to-back (`!-WAIT-NEXT`); a sign starts a new choice.
        // Keywords containing `-` cannot be segmented this way (nor
        // in Emacs without consulting the keyword table) — the
        // `TODO="…"` form covers those.
        let mut choices = Vec::new();
        for group in rest.split('|') {
            let group = group.trim();
            let mut cur: Option<(bool, String)> = None;
            let flush = |cur: &mut Option<(bool, String)>, choices: &mut Vec<(bool, String)>| {
                if let Some((n, kw)) = cur.take() {
                    if !kw.is_empty() {
                        choices.push((n, kw));
                    }
                }
            };
            for ch in group.chars() {
                match ch {
                    '+' | '-' => {
                        flush(&mut cur, &mut choices);
                        cur = Some((ch == '-', String::new()));
                    }
                    c if c.is_whitespace() => {}
                    c => {
                        let e = cur.get_or_insert_with(|| (false, String::new()));
                        e.1.push(c);
                    }
                }
            }
            flush(&mut cur, &mut choices);
        }
        if choices.is_empty() {
            return Err(self.err("empty legacy TODO term"));
        }
        Ok(Term::LegacyTodo {
            neg,
            only_todo,
            choices,
        })
    }

    /// Read `{…}` contents (backslash escapes preserved for the
    /// regexp translator).
    fn read_braced(&mut self) -> Result<String, String> {
        debug_assert_eq!(self.peek(), Some('{'));
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(self.err("unterminated {…}")),
                Some('\\') => {
                    out.push('\\');
                    self.pos += 1;
                    if let Some(c) = self.peek() {
                        out.push(c);
                        self.pos += 1;
                    }
                }
                Some('}') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn read_quoted(&mut self) -> Result<String, String> {
        debug_assert_eq!(self.peek(), Some('"'));
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(self.err("unterminated quoted value")),
                Some('\\') => {
                    self.pos += 1;
                    match self.peek() {
                        Some(c) => {
                            out.push(c);
                            self.pos += 1;
                        }
                        None => return Err(self.err("unterminated quoted value")),
                    }
                }
                Some('"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn parse_word_atom(&mut self, neg: bool) -> Result<Term, String> {
        // Read the head up to a delimiter, a quote, or a `{` that
        // follows a comparison operator. Escapes ride along verbatim.
        let mut head = String::new();
        let mut mode = PropVal::Str(String::new());
        let mut has_quoted = false;
        let mut has_braced = false;
        loop {
            let Some(c) = self.peek() else { break };
            if c == '"' {
                has_quoted = true;
                break;
            }
            if c == '{' && head_has_op(&head) {
                has_braced = true;
                break;
            }
            if matches!(c, '+' | '-' | '&' | '|' | ' ' | '\t') {
                break;
            }
            // `/` starts a regexp term or the legacy TODO part; it is
            // a delimiter unless a property operator already began
            // (bare values may contain `/`, e.g. dates).
            if c == '/' && !head_has_op(&head) {
                break;
            }
            if c == '\\' {
                head.push(c);
                self.pos += 1;
                if let Some(n) = self.peek() {
                    head.push(n);
                    self.pos += 1;
                }
                continue;
            }
            head.push(c);
            self.pos += 1;
        }
        if has_quoted {
            mode = PropVal::Str(self.read_quoted()?);
        } else if has_braced {
            mode = PropVal::Re(EmacsRegexp::new(&self.read_braced()?));
        }
        if head.is_empty() && !has_quoted && !has_braced {
            return Err(self.err("expected a term"));
        }

        // Split key / operator / bare value inside the head.
        let Some(op_at) = find_op(&head) else {
            if has_quoted || has_braced {
                return Err(self.err("quoted/regexp value without a property operator"));
            }
            return Ok(Term::Tag {
                neg,
                name: unescape_key(&head),
            });
        };
        let key = unescape_key(&head[..op_at]);
        if key.is_empty() {
            return Err(self.err("property term with no key"));
        }
        let (op, oplen) = parse_op(&head[op_at..])?;
        let rest = &head[op_at + oplen..];
        let (starred, bare) = match rest.strip_prefix('*') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let value = if has_quoted || has_braced {
            mode
        } else {
            PropVal::Str(bare.to_string())
        };
        Ok(Term::Prop {
            neg,
            key,
            op,
            starred,
            value,
        })
    }
}

fn head_has_op(head: &str) -> bool {
    find_op(head).is_some()
}

/// Byte index of the first unescaped comparison-operator char.
fn find_op(head: &str) -> Option<usize> {
    let bytes: Vec<char> = head.chars().collect();
    let mut byte_at = Vec::with_capacity(bytes.len());
    let mut b = 0;
    for c in &bytes {
        byte_at.push(b);
        b += c.len_utf8();
    }
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            '\\' => i += 2,
            '<' | '>' | '=' | '!' => return Some(byte_at[i]),
            _ => i += 1,
        }
    }
    None
}

fn parse_op(s: &str) -> Result<(CmpOp, usize), String> {
    for (txt, op) in [
        ("<=", CmpOp::Le),
        (">=", CmpOp::Ge),
        ("<>", CmpOp::Ne),
        ("!=", CmpOp::Ne),
        ("/=", CmpOp::Ne),
        ("==", CmpOp::Eq),
        ("=", CmpOp::Eq),
        ("<", CmpOp::Lt),
        (">", CmpOp::Gt),
    ] {
        if let Some(rest) = s.strip_prefix(txt) {
            let _ = rest;
            return Ok((op, txt.len()));
        }
    }
    Err(format!("bad comparison operator in {s:?}"))
}

/// Property-key unescaping: a backslash before any character is
/// dropped (Manual 11.3.3 fn 97).
fn unescape_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some(n) => out.push(n),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse_entries;
    use std::path::Path;

    fn fixture() -> (Vec<Entry>, CoreConfig) {
        let mut cfg = CoreConfig::default();
        cfg.todo = vec![crate::config::TodoSequenceCfg::sequence(
            &["TODO", "NEXT", "WAIT"],
            &["DONE"],
        )];
        let src = "\
* TODO [#A] Ship it :work:urgent:\n:PROPERTIES:\n:Effort: 1:30\n:END:\n\
* NEXT Write docs :work:\n\
* WAIT Review pr :work:boss:\n:PROPERTIES:\n:Effort: 0:10\n:END:\n\
* TODO Private thing :home:\n\
* Plain heading :work:\n\
** TODO Child task\n:PROPERTIES:\n:Team: alpha\n:END:\n\
* Project One\n** TODO Kid\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        (es, cfg)
    }

    fn titles(es: &[Entry], m: &AgendaMatcher, cfg: &CoreConfig) -> Vec<String> {
        m.filter_indices(es, cfg)
            .into_iter()
            .map(|i| es[i].title.clone())
            .collect()
    }

    #[test]
    fn and_not_or_tags() {
        let (es, cfg) = fixture();
        let m = AgendaMatcher::compile("+work-John").unwrap();
        assert!(titles(&es, &m, &cfg).contains(&"Ship it".to_string()));
        let m = AgendaMatcher::compile("+work-boss").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(!t.contains(&"Review pr".to_string()), "{t:?}");
        assert!(t.contains(&"Write docs".to_string()));
        // Inherited: Child task carries :work: from... no, parent has none here.
        let m = AgendaMatcher::compile("work|home").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(t.contains(&"Private thing".to_string()));
        assert!(t.contains(&"Plain heading".to_string()));
        // AND binds stronger than OR: work|laptop+night shape.
        let m = AgendaMatcher::compile("+work-boss|home").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(t.contains(&"Private thing".to_string()));
        assert!(!t.contains(&"Review pr".to_string()));
    }

    #[test]
    fn todo_and_effort_and_props() {
        let (es, cfg) = fixture();
        let m = AgendaMatcher::compile("+work+TODO=\"NEXT|WAIT\"").unwrap();
        let t = titles(&es, &m, &cfg);
        assert_eq!(
            t,
            vec!["Write docs".to_string(), "Review pr".to_string()],
            "{t:?}"
        );
        let m = AgendaMatcher::compile("+TODO=\"NEXT\"").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["Write docs".to_string()]);
        let m = AgendaMatcher::compile("Effort>1:00").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["Ship it".to_string()]);
        // Starred: present required.
        let m = AgendaMatcher::compile("Effort<*0:20").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["Review pr".to_string()]);
        let m = AgendaMatcher::compile("PRIORITY=\"A\"").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["Ship it".to_string()]);
        // Inherited property via parent lookup in Child task: Kid has no Team; Child task has own.
        let m = AgendaMatcher::compile("Team=\"alpha\"").unwrap();
        assert!(titles(&es, &m, &cfg).contains(&"Child task".to_string()));
        let m = AgendaMatcher::compile("+LEVEL=2").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(t.contains(&"Child task".to_string()), "{t:?}");
        assert!(t.contains(&"Kid".to_string()));
    }

    #[test]
    fn regexp_terms_and_legacy() {
        let (es, cfg) = fixture();
        let m = AgendaMatcher::compile("+/[Ss]hip/").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["Ship it".to_string()]);
        let m = AgendaMatcher::compile("+work/WAIT").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["Review pr".to_string()]);
        let m = AgendaMatcher::compile("+work/!-WAIT-NEXT").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(t.contains(&"Ship it".to_string()), "{t:?}");
        assert!(!t.contains(&"Review pr".to_string()));
        assert!(!t.contains(&"Write docs".to_string()));
        // Top headline: Kid sits under Project One; a level-1 entry
        // is its own top headline.
        let m = top_headline_matcher("Project One");
        assert_eq!(
            titles(&es, &m, &cfg),
            vec!["Project One".to_string(), "Kid".to_string()]
        );
    }

    #[test]
    fn inherited_effort_visible() {
        let cfg = CoreConfig::default();
        let src = "* TODO Parent :work:\n:PROPERTIES:\n:Effort: 2:00\n:END:\n** TODO Kid\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        let kid = es.iter().find(|e| e.title == "Kid").unwrap();
        assert_eq!(kid.effective_effort(), Some("2:00"));
        let m = AgendaMatcher::compile("Effort>1:00").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(t.contains(&"Kid".to_string()), "{t:?}");
    }

    #[test]
    fn compile_errors_are_readable() {
        assert!(AgendaMatcher::compile("+work+").is_err());
        assert!(AgendaMatcher::compile("Effort>\"unterminated").is_err());
        assert!(AgendaMatcher::compile("=\"x\"").is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_minutes("1:30"), Some(90));
        assert_eq!(parse_duration_minutes("0:10"), Some(10));
        assert_eq!(parse_duration_minutes("2h"), Some(120));
        assert_eq!(parse_duration_minutes("1d3h5min"), Some(1625));
        assert_eq!(parse_duration_minutes("45"), Some(45));
        assert_eq!(parse_duration_minutes(""), None);
        assert_eq!(parse_duration_minutes("soon"), None);
    }

    #[test]
    fn category_chain_property_file_and_stem() {
        // B2.1: the category is resolved once at extraction into
        // Entry.category (own/inherited :CATEGORY: property, else the
        // file's #+CATEGORY:, else the file stem); the matcher only
        // compares against it.
        let cfg = CoreConfig::default();
        let src = "\
#+CATEGORY: filecat
* TODO Own prop
:PROPERTIES:
:CATEGORY: owncat
:END:
* TODO Inherited prop parent
:PROPERTIES:
:CATEGORY: parentcat
:END:
** TODO Kid inherits
* TODO Plain in filecat file
";
        let es = parse_entries(src, Path::new("notes.org"), &cfg);
        let by_title = |t: &str| es.iter().find(|e| e.title == t).unwrap().category.clone();
        assert_eq!(by_title("Own prop"), "owncat");
        assert_eq!(by_title("Kid inherits"), "parentcat");
        assert_eq!(by_title("Plain in filecat file"), "filecat");

        // No property, no #+CATEGORY:: file stem.
        let es = parse_entries("* TODO T\n", Path::new("work.org"), &cfg);
        assert_eq!(es[0].category, "work");

        for (expr, hit) in [
            ("+CATEGORY=\"owncat\"", true),
            ("CATEGORY={own}", true),
            ("CATEGORY<>\"owncat\"", false),
        ] {
            let src_es = parse_entries(src, Path::new("notes.org"), &cfg);
            let m = AgendaMatcher::compile(expr).unwrap();
            let t = titles(&src_es, &m, &cfg);
            assert_eq!(t.contains(&"Own prop".to_string()), hit, "{expr}: {t:?}");
        }
        let m = AgendaMatcher::compile("CATEGORY={^filecat$}").unwrap();
        let t = titles(&es, &m, &cfg);
        assert!(t.is_empty(), "{t:?}");
        let m = AgendaMatcher::compile("CATEGORY=\"work\"").unwrap();
        assert_eq!(titles(&es, &m, &cfg), vec!["T".to_string()]);
    }
}
