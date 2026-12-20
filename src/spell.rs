//! Spellcheck tokenization over orgcst documents.
//!
//! A word is a maximal single-script run of letters (Unicode Script):
//! Latin → `en`, Cyrillic → `uk` by default. Apostrophes (`'` and `ʼ`
//! U+02BC, both Common script) between same-script letters do not split
//! a token (`пʼять` is one token), while a script change does
//! (`привітworld` is two). Exclusion ranges (src bodies, link targets,
//! timestamps, `#+KEY:` lines, drawers, clocks) are computed from the
//! orgcst tree by [`exclusions_from_doc`]; the checking itself is behind
//! the [`SpellChecker`] trait so core stays hunspell-free at this layer
//! (the spellbook adapter lives in the service).

use orgcst::{AstNode, BlockKind, Document};
use serde::{Deserialize, Serialize};
use unicode_script::{Script, UnicodeScript};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpellConfig {
    #[serde(default = "default_en")]
    pub latin_lang: String,
    #[serde(default = "default_uk")]
    pub cyrillic_lang: String,
}

fn default_en() -> String {
    "en".into()
}

fn default_uk() -> String {
    "uk".into()
}

impl Default for SpellConfig {
    fn default() -> Self {
        SpellConfig {
            latin_lang: default_en(),
            cyrillic_lang: default_uk(),
        }
    }
}

impl SpellConfig {
    fn lang_for(&self, script: Script) -> Option<String> {
        match script {
            Script::Latin => Some(self.latin_lang.clone()),
            Script::Cyrillic => Some(self.cyrillic_lang.clone()),
            _ => None,
        }
    }
}

/// A word candidate: byte range in the source, text, dictionary language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordToken {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub lang: String,
    /// At the start of a sentence/line (capitalized words here are still
    /// checked; elsewhere a capitalized word is treated as a proper name).
    pub sentence_start: bool,
    pub capitalized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misspelling {
    pub start: usize,
    pub end: usize,
    pub word: String,
    pub lang: String,
}

/// Dictionary backend (spellbook in the service layer implements this).
pub trait SpellChecker {
    fn check(&self, word: &str, lang: &str) -> bool;
    fn suggest(&self, word: &str, lang: &str) -> Vec<String> {
        let _ = (word, lang);
        Vec::new()
    }
}

fn is_joiner(c: char) -> bool {
    matches!(c, '\'' | 'ʼ' | '’')
}

fn intersects(ranges: &[(usize, usize)], start: usize, end: usize) -> bool {
    ranges.iter().any(|(s, e)| start < *e && *s < end)
}

/// Tokenize `text`, skipping tokens that intersect `exclusions`.
pub fn tokenize(text: &str, exclusions: &[(usize, usize)], cfg: &SpellConfig) -> Vec<WordToken> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let script_of = |c: char| c.script();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let (start, c) = chars[i];
        if !c.is_alphabetic() {
            i += 1;
            continue;
        }
        let script = script_of(c);
        let Some(lang) = cfg.lang_for(script) else {
            i += 1;
            continue;
        };
        // Start of a run: previous char must not be a digit (words glued
        // to digits are skipped as identifiers/numbers).
        let prev_is_digit = i > 0 && chars[i - 1].1.is_ascii_digit();
        let mut j = i;
        while j < chars.len() {
            let (_, ch) = chars[j];
            if ch.is_alphabetic() && script_of(ch) == script {
                j += 1;
                continue;
            }
            if is_joiner(ch)
                && j > i
                && j + 1 < chars.len()
                && chars[j + 1].1.is_alphabetic()
                && script_of(chars[j + 1].1) == script
            {
                j += 1;
                continue;
            }
            break;
        }
        let end = chars.get(j).map(|(p, _)| *p).unwrap_or(text.len());
        let next_is_digit = chars
            .get(j)
            .map(|(_, ch)| ch.is_ascii_digit())
            .unwrap_or(false);
        if !prev_is_digit && !next_is_digit && !intersects(exclusions, start, end) {
            let word = &text[start..end];
            tokens.push(WordToken {
                start,
                end,
                text: word.to_string(),
                lang,
                sentence_start: is_sentence_start(text, start),
                capitalized: word
                    .chars()
                    .next()
                    .map(|c| c.is_uppercase())
                    .unwrap_or(false),
            });
        }
        i = j.max(i + 1);
    }
    tokens
}

fn is_sentence_start(text: &str, start: usize) -> bool {
    let mut chars = text[..start].chars().rev();
    // Skip spaces/tabs (not newlines).
    for c in chars.by_ref() {
        match c {
            ' ' | '\t' => continue,
            '\n' => return true,
            '.' | '!' | '?' => return true,
            _ => return false,
        }
    }
    true
}

/// Check tokens with a backend, skipping capitalized non-sentence-initial
/// words (proper names) and all-caps acronyms.
pub fn check_tokens(tokens: &[WordToken], checker: &dyn SpellChecker) -> Vec<Misspelling> {
    let mut out = Vec::new();
    for t in tokens {
        if t.capitalized && !t.sentence_start {
            continue;
        }
        if t.text.chars().filter(|c| c.is_alphabetic()).count() > 1
            && t.text
                .chars()
                .all(|c| !c.is_alphabetic() || c.is_uppercase())
            && t.capitalized
        {
            continue; // acronym
        }
        if !checker.check(&t.text, &t.lang) {
            out.push(Misspelling {
                start: t.start,
                end: t.end,
                word: t.text.clone(),
                lang: t.lang.clone(),
            });
        }
    }
    out
}

fn sz(r: orgcst::TextRange) -> (usize, usize) {
    (u32::from(r.start()) as usize, u32::from(r.end()) as usize)
}

fn line_range(src: &str, pos: usize) -> (usize, usize) {
    let start = src[..pos.min(src.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let end = src[pos.min(src.len())..]
        .find('\n')
        .map(|i| pos + i)
        .unwrap_or(src.len());
    (start, end)
}

/// Ranges never spellchecked: src/example/comment/export block
/// bodies, block marker lines (names/params like `clocktable`,
/// `:maxlevel`, a custom `#+begin_foo`), whole links, timestamps,
/// clock lines, `#+KEY:` lines, drawers, and the meta objects
/// whose words are identifiers rather than prose (entities,
/// footnote refs/labels, macros, citations, targets, export
/// snippets, inline src/babel, LaTeX).
pub fn exclusions_from_doc(doc: &Document) -> Vec<(usize, usize)> {
    use orgcst::{FootnotePart, HasParts, Object};
    let src = doc.source();
    let mut ranges = Vec::new();
    for block in doc.map::<orgcst::Block>() {
        if matches!(
            block.kind(),
            BlockKind::Src | BlockKind::Example | BlockKind::Comment | BlockKind::Export
        ) {
            ranges.push(sz(block.interior_range()));
        }
        // Marker lines themselves (begin line with language/params,
        // end line) are syntax, never prose. The end marker line is
        // the one starting at interior_range().1 — the block range
        // end can sit on trailing blank lines after it.
        let (bs, be) = sz(block.range());
        if be > bs {
            ranges.push(line_range(src, bs));
            ranges.push(line_range(src, sz(block.interior_range()).1));
        }
    }
    for link in doc.links() {
        ranges.push(sz(link.range()));
    }
    for obj in doc.objects() {
        match &obj {
            Object::Entity(_)
            | Object::FootnoteReference(_)
            | Object::Macro(_)
            | Object::Citation(_)
            | Object::CitationReference(_)
            | Object::Target(_)
            | Object::RadioTarget(_)
            | Object::ExportSnippet(_)
            | Object::InlineSrcBlock(_)
            | Object::InlineBabelCall(_)
            | Object::LatexFragment(_)
            | Object::LineBreak(_) => ranges.push(sz(obj.range())),
            _ => {}
        }
    }
    for def in doc.footnote_definitions() {
        if let Some(lr) = def.part_range(FootnotePart::Label) {
            ranges.push(sz(lr));
        }
    }
    for env in doc.map::<orgcst::LatexEnvironment>() {
        ranges.push(sz(env.latex_range()));
    }
    for bc in doc.map::<orgcst::BabelCall>() {
        ranges.push(sz(bc.range()));
    }
    for ts in doc.timestamps() {
        ranges.push(sz(ts.range()));
    }
    for clock in doc.clocks() {
        ranges.push(sz(clock.range()));
    }
    for kw in doc.keywords() {
        ranges.push(sz(kw.range()));
    }
    for drawer in doc.drawers() {
        ranges.push(sz(drawer.range()));
    }
    ranges.sort();
    ranges
}

/// Convenience: parse `text` with `core_cfg`, then tokenize, exclude and
/// check in one call.
pub fn spellcheck_text(
    text: &str,
    core_cfg: &crate::config::CoreConfig,
    cfg: &SpellConfig,
    checker: &dyn SpellChecker,
) -> Vec<Misspelling> {
    let doc = orgcst::parse_with(text, &core_cfg.parse_config());
    spellcheck_document(text, &doc, cfg, checker)
}

/// Tokenize + exclude + check a whole document in one call.
pub fn spellcheck_document(
    text: &str,
    doc: &Document,
    cfg: &SpellConfig,
    checker: &dyn SpellChecker,
) -> Vec<Misspelling> {
    let exclusions = exclusions_from_doc(doc);
    let tokens = tokenize(text, &exclusions, cfg);
    check_tokens(&tokens, checker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    struct SetChecker(HashSet<String>);
    impl SpellChecker for SetChecker {
        fn check(&self, word: &str, _lang: &str) -> bool {
            self.0.contains(word.to_lowercase().as_str())
        }
    }

    #[test]
    fn script_runs_split_and_join() {
        let cfg = SpellConfig::default();
        let text = "привітworld пʼять don't Держава";
        let toks = tokenize(text, &[], &cfg);
        let words: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(words, vec!["привіт", "world", "пʼять", "don't", "Держава"]);
        assert_eq!(toks[0].lang, "uk");
        assert_eq!(toks[1].lang, "en");
        assert!(!toks[4].sentence_start); // after space, previous word letter
        assert!(toks[4].capitalized);
    }

    #[test]
    fn exclusions_and_proper_names() {
        let cfg = SpellConfig::default();
        let src = "#+TITLE: badtitle\n* Head\n#+begin_src rust\nlet badword = 1;\n#+end_src\nSee [[https://example.com/badurl]] and Kyiv teh word.\n";
        let doc = orgcst::parse(src);
        let excl = exclusions_from_doc(&doc);
        let toks = tokenize(src, &excl, &cfg);
        let words: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert!(!words.contains(&"badtitle"), "{words:?}");
        assert!(!words.contains(&"badword"), "{words:?}");
        assert!(!words.contains(&"badurl"), "{words:?}");
        assert!(words.contains(&"teh"), "{words:?}");
        assert!(words.contains(&"Kyiv"), "{words:?}");

        let checker = SetChecker(
            ["head", "see", "and", "word", "kyiv"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        let bad = check_tokens(&toks, &checker);
        // "teh" flagged; "Kyiv" (capitalized mid-sentence) skipped even
        // though it's in the set it would pass anyway — remove it and it
        // must still be skipped.
        assert!(bad.iter().any(|b| b.word == "teh"), "{bad:?}");
        let checker2 = SetChecker(
            ["head", "see", "and", "word"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        let bad2 = check_tokens(&toks, &checker2);
        assert!(!bad2.iter().any(|b| b.word == "Kyiv"), "{bad2:?}");
    }

    #[test]
    fn meta_objects_and_block_markers_are_excluded() {
        let cfg = SpellConfig::default();
        let src = "Text [fn:1] \\alpha src_rust{badword} [cite:@smith2020] <<anchor>> @@html:<b>x</b>@@ teh.\n\
                   #+begin_customthing\nbody teh word\n#+end_customthing\n\
                   #+begin_export html\n<b>badword</b>\n#+end_export\n\
                   #+begin: clocktable :scope file :maxlevel 2\n#+end:\n\
                   [fn:1] def teh here\n";
        let doc = orgcst::parse(src);
        let excl = exclusions_from_doc(&doc);
        let toks = tokenize(src, &excl, &cfg);
        let words: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        for banned in [
            "fn",
            "alpha",
            "rust",
            "badword",
            "smith",
            "anchor",
            "html",
            "b",
            "x",
            "customthing",
            "clocktable",
            "maxlevel",
        ] {
            assert!(!words.contains(&banned), "{banned} in {words:?}");
        }
        // Prose still checked, incl. footnote definition body.
        assert_eq!(
            words.iter().filter(|w| **w == "teh").count(),
            3,
            "{words:?}"
        );
    }
}
