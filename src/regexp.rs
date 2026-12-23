//! Emacs-regexp translation to the `regex` crate.
//!
//! Org patterns written for Emacs (`org-search-view`, tags matching,
//! `[[file::/regexp/]]` searches) must behave the same here, so the
//! pattern language is Emacs's; only its storage form is. Translation
//! happens in memory at compile time; `.org` files keep Emacs syntax.
//!
//! The `regex` crate is a finite-automaton engine: linear time, no
//! backtracking, no lookaround, no backreferences. Constructs without
//! a direct analogue (numbered backreferences, `\<`/`\>` word-edge
//! anchors, unknown `\x` escapes) are reported as unsupported and the
//! caller falls back to a literal substring search with a warning,
//! never to a different engine.

use regex::bytes::Regex;

/// Why an Emacs pattern could not be translated/compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegexpError {
    /// A construct with no `regex`-crate analogue (or invalid syntax
    /// that translation cannot repair).
    Unsupported(String),
    /// The translated pattern does not compile.
    Compile(String),
}

impl std::fmt::Display for RegexpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegexpError::Unsupported(m) => write!(f, "unsupported regexp construct: {m}"),
            RegexpError::Compile(m) => write!(f, "invalid regexp: {m}"),
        }
    }
}

/// Translate an Emacs regexp to `regex`-crate syntax (without the
/// `(?-u)` prefix; compilation adds it).
pub fn translate_emacs_regexp(pat: &str) -> Result<String, RegexpError> {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = String::with_capacity(pat.len());
    let mut i = 0usize;
    let mut in_class = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '[' && !in_class {
            in_class = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == ']' && in_class {
            in_class = false;
            out.push(c);
            i += 1;
            continue;
        }
        if c != '\\' {
            // Bare `(`, `)`, `|`, `+`, `?`, `{`, `}` are literals in
            // Emacs syntax (their special forms are the `\(`-style
            // escapes); escape them for the regex crate. Bare `*`
            // is a quantifier in both languages.
            if matches!(c, '(' | ')' | '|' | '+' | '?' | '{' | '}') {
                out.push('\\');
            }
            out.push(c);
            i += 1;
            continue;
        }
        // Backslash escape.
        let Some(&n) = chars.get(i + 1) else {
            return Err(RegexpError::Unsupported("trailing backslash".to_string()));
        };
        if in_class {
            match n {
                ']' | '-' | '\\' | '^' => {
                    out.push('\\');
                    out.push(n);
                }
                'w' | 'W' | 'd' | 'D' | 's' | 'S' => {
                    out.push('\\');
                    out.push(n);
                }
                _ => {
                    out.push(n);
                }
            }
            i += 2;
            continue;
        }
        match n {
            '(' => {
                // `\(?:` shy group.
                if chars.get(i + 2) == Some(&'?') && chars.get(i + 3) == Some(&':') {
                    out.push_str("(?:");
                    i += 4;
                } else {
                    out.push('(');
                    i += 2;
                }
            }
            ')' => {
                out.push(')');
                i += 2;
            }
            '|' => {
                out.push('|');
                i += 2;
            }
            '{' => {
                // `\{m,n\}` interval (also `\{m,}` / `\{m}`; a plain
                // `}` closing is accepted too).
                let mut j = i + 2;
                let mut body = String::new();
                let mut closed = false;
                let mut close_len = 0usize;
                while j < chars.len() {
                    if chars[j] == '\\' && chars.get(j + 1) == Some(&'}') {
                        closed = true;
                        close_len = 2;
                        break;
                    }
                    if chars[j] == '}' {
                        closed = true;
                        close_len = 1;
                        break;
                    }
                    body.push(chars[j]);
                    j += 1;
                }
                if !closed
                    || body.is_empty()
                    || !body.chars().all(|ch| ch.is_ascii_digit() || ch == ',')
                {
                    return Err(RegexpError::Unsupported(format!(
                        "invalid Emacs interval \\{{{body}"
                    )));
                }
                out.push('{');
                out.push_str(&body);
                out.push('}');
                i = j + close_len;
            }
            // Emacs `\+`/`\?` are quantifiers (bare `+`/`?` are literals there),
            // so they translate to the bare regex quantifiers, not escapes.
            '+' => {
                out.push('+');
                i += 2;
            }
            '?' => {
                out.push('?');
                i += 2;
            }
            'w' | 'W' | 'd' | 'D' | 'b' | 'B' => {
                out.push('\\');
                out.push(n);
                i += 2;
            }
            's' | 'S' => {
                // Emacs syntax classes: only `\s-`/`\S-` (whitespace)
                // have a `regex` analogue.
                if chars.get(i + 2) == Some(&'-') {
                    if n == 's' {
                        out.push_str("[[:space:]]");
                    } else {
                        out.push_str("[^[:space:]]");
                    }
                    i += 3;
                } else {
                    return Err(RegexpError::Unsupported(format!(
                        "Emacs syntax class \\{n}- has no regex analogue"
                    )));
                }
            }
            '`' => {
                out.push_str("\\A");
                i += 2;
            }
            '\'' => {
                out.push_str("\\z");
                i += 2;
            }
            '1'..='9' => {
                return Err(RegexpError::Unsupported(format!(
                    "backreference \\{n} is not supported"
                )));
            }
            '<' | '>' => {
                return Err(RegexpError::Unsupported(format!(
                    "word-edge anchor \\{n} is not supported"
                )));
            }
            'n' => {
                out.push_str("\\n");
                i += 2;
            }
            't' => {
                out.push_str("\\t");
                i += 2;
            }
            'r' => {
                out.push_str("\\r");
                i += 2;
            }
            _ if n.is_ascii_punctuation() => {
                out.push('\\');
                out.push(n);
                i += 2;
            }
            _ => {
                return Err(RegexpError::Unsupported(format!("unknown escape \\{n}")));
            }
        }
    }
    Ok(out)
}

/// Compile an Emacs pattern with ASCII (`(?-u)`) semantics: the
/// translated classes (`\w`, `\b`, `[[:space:]]`) mean what Emacs
/// means for ASCII text. Byte regexes are used because a `str`
/// regex with unicode off rejects patterns (like `.`) that could
/// match invalid UTF-8; subjects here are always valid `&str`, and
/// match ranges are byte offsets into them.
pub fn compile_emacs_regexp(pat: &str) -> Result<Regex, RegexpError> {
    let translated = translate_emacs_regexp(pat)?;
    regex::bytes::RegexBuilder::new(&translated)
        .unicode(false)
        .build()
        .map_err(|e| RegexpError::Compile(e.to_string()))
}

/// A compiled Emacs pattern, or a literal-substring fallback with a
/// warning when translation failed.
#[derive(Debug, Clone)]
pub struct EmacsRegexp {
    re: Option<Regex>,
    literal: String,
    pub warning: Option<String>,
}

impl EmacsRegexp {
    pub fn new(pat: &str) -> EmacsRegexp {
        match compile_emacs_regexp(pat) {
            Ok(re) => EmacsRegexp {
                re: Some(re),
                literal: pat.to_string(),
                warning: None,
            },
            Err(e) => EmacsRegexp {
                re: None,
                literal: pat.to_string(),
                warning: Some(format!("{e}; searched literally")),
            },
        }
    }

    /// Whether the pattern is a real regexp (false = literal fallback).
    pub fn is_regexp(&self) -> bool {
        self.re.is_some()
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// Byte range of the first match (clamped to char boundaries of
    /// `text`, which byte matching could in principle overshoot
    /// inside a multi-byte character for `.`-style patterns).
    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        match &self.re {
            Some(re) => re.find(text.as_bytes()).map(|m| {
                let clamp = |mut i: usize| {
                    while i > 0 && !text.is_char_boundary(i) {
                        i -= 1;
                    }
                    i
                };
                (clamp(m.start()), clamp(m.end()))
            }),
            None => text
                .find(&self.literal)
                .map(|s| (s, s + self.literal.len())),
        }
    }
}

/// First match range of an Emacs pattern in `text` (literal fallback
/// included). For `[[file::/regexp/]]` resolution.
pub fn regexp_find(pat: &str, text: &str) -> Option<(usize, usize)> {
    EmacsRegexp::new(pat).find(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_translations() {
        assert_eq!(
            translate_emacs_regexp(r"\(foo\|bar\)").unwrap(),
            "(foo|bar)"
        );
        assert_eq!(translate_emacs_regexp(r"a\{2,3}").unwrap(), "a{2,3}");
        assert_eq!(translate_emacs_regexp(r"\(?:x\)\+").unwrap(), "(?:x)+");
        assert_eq!(
            translate_emacs_regexp(r"\s-foo\S-").unwrap(),
            "[[:space:]]foo[^[:space:]]"
        );
        assert_eq!(translate_emacs_regexp(r"\`start").unwrap(), r"\Astart");
        assert_eq!(translate_emacs_regexp(r"end\'").unwrap(), r"end\z");
        assert_eq!(translate_emacs_regexp(r"a\.b").unwrap(), r"a\.b");
        assert_eq!(translate_emacs_regexp(r"\w\+").unwrap(), r"\w+");
        assert_eq!(translate_emacs_regexp("a+b").unwrap(), r"a\+b");
    }

    #[test]
    fn unsupported_constructs() {
        assert!(matches!(
            translate_emacs_regexp(r"\(a\)\1"),
            Err(RegexpError::Unsupported(_))
        ));
        assert!(matches!(
            translate_emacs_regexp(r"\<word\>"),
            Err(RegexpError::Unsupported(_))
        ));
        assert!(matches!(
            translate_emacs_regexp(r"\q"),
            Err(RegexpError::Unsupported(_))
        ));
        assert!(matches!(
            translate_emacs_regexp(r"\s("),
            Err(RegexpError::Unsupported(_))
        ));
    }

    #[test]
    fn matching_and_literal_fallback() {
        let re = EmacsRegexp::new(r"\(ship\|fix\) *[0-9]\+");
        assert!(re.is_match("ship 42 now"));
        assert!(!re.is_match("ship now"));
        let lit = EmacsRegexp::new(r"\<fix\>");
        assert!(!lit.is_regexp());
        assert!(lit.warning.is_some());
        assert!(lit.is_match("a \\<fix\\> b"));
        let found = regexp_find(r"b.r", "a bar");
        assert_eq!(
            found,
            Some((2, 5)),
            "translate={:?} compile={:?}",
            translate_emacs_regexp(r"b.r"),
            compile_emacs_regexp(r"b.r").map(|_| "ok")
        );
    }
}
