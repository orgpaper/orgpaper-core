//! Spellcheck tokenization and language resolution over orgcst documents.
//!
//! A word is a maximal run of alphabetic characters in *any* script,
//! with apostrophes (`'` and `ʼ` U+02BC) between letters kept inside
//! the run. Script never decides the language: `pривіт` (Latin `p` +
//! Cyrillic) is one token, checked whole against every active
//! dictionary. Which languages apply is decided by
//! [`resolve_requested`] (buffer override > file settings > user
//! defaults) and [`resolve_against_available`] (wildcard/bare-code
//! resolution against the dictionaries that actually exist).
//!
//! Exclusion ranges (src bodies, link targets, timestamps, `#+KEY:`
//! lines, drawers, `~code~` / `=verbatim=` markup, …) are computed
//! from the orgcst tree by [`exclusions_from_doc`]; the checking
//! itself is behind the [`SpellChecker`] trait so core stays
//! hunspell-free at this layer (the spellbook adapter lives in the
//! service).

use std::fmt;

use orgcst::{AstNode, BlockKind, Document, MarkupKind, Object};
use serde::{Deserialize, Serialize};

/// A dictionary language identifier in canonical form: `uk_UA`,
/// `en_US`, or a bare `uk` / `en` (a wildcard matching the only
/// available dictionary of that language). Input may use hyphens
/// (`uk-UA`); the stored form always uses underscores, lower-case
/// language, upper-case region (`sgn` scripts title-cased).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LanguageId(String);

impl LanguageId {
    /// Parse and canonicalize a language token. `None` when the token
    /// is not language-shaped (2–3 letter language, optional
    /// `-`/`_`-separated alphanumeric segments).
    pub fn parse(raw: &str) -> Option<LanguageId> {
        let raw = raw.trim().trim_matches('"').trim();
        if raw.is_empty() {
            return None;
        }
        let normalized = raw.replace('-', "_");
        let mut parts = normalized.split('_');
        let lang = parts.next()?;
        if !(2..=3).contains(&lang.len()) || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        let mut out = lang.to_lowercase();
        for part in parts {
            // Variants after '@' (de_DE@euro) ride along lower-cased.
            let (seg, suffix) = match part.split_once('@') {
                Some((a, b)) => (a, Some(b)),
                None => (part, None),
            };
            if seg.is_empty() || seg.len() > 8 || !seg.chars().all(|c| c.is_ascii_alphanumeric()) {
                return None;
            }
            out.push('_');
            if seg.len() == 2 && seg.chars().all(|c| c.is_ascii_alphabetic()) {
                out.push_str(&seg.to_uppercase());
            } else if seg.len() == 4 && seg.chars().all(|c| c.is_ascii_alphabetic()) {
                let lower = seg.to_lowercase();
                out.push_str(&lower[..1].to_uppercase());
                out.push_str(&lower[1..]);
            } else if seg.chars().all(|c| c.is_ascii_alphabetic()) {
                out.push_str(&seg.to_uppercase());
            } else {
                out.push_str(seg);
            }
            if let Some(s) = suffix {
                if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return None;
                }
                out.push('@');
                out.push_str(&s.to_lowercase());
            }
        }
        Some(LanguageId(out))
    }

    /// Language id from a dictionary file name stem (`en_US.dic` →
    /// `en_US`, `ukrainian.dic` → `uk`, `english.dic` → `en`).
    pub fn from_dic_stem(stem: &str) -> Option<LanguageId> {
        match stem.to_lowercase().as_str() {
            "english" => return LanguageId::parse("en"),
            "ukrainian" => return LanguageId::parse("uk"),
            _ => {}
        }
        LanguageId::parse(stem)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The language subtag (`uk` for `uk_UA`).
    pub fn language(&self) -> &str {
        self.0.split('_').next().unwrap_or(&self.0)
    }

    /// Bare language with no region (`uk`, `en`): a wildcard.
    pub fn is_bare(&self) -> bool {
        !self.0.contains('_')
    }

    /// The bare-language form of this id (`uk_UA` → `uk`).
    pub fn bare(&self) -> LanguageId {
        LanguageId(self.language().to_string())
    }
}

impl fmt::Display for LanguageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for LanguageId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        LanguageId::parse(s).ok_or_else(|| format!("not a language code: {s}"))
    }
}

/// Parse a comma/whitespace separated list of language codes,
/// keeping the valid ones in order (deduped).
pub fn parse_language_list(s: &str) -> Vec<LanguageId> {
    let mut out: Vec<LanguageId> = Vec::new();
    for tok in s.split(|c: char| c == ',' || c.is_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        if let Some(id) = LanguageId::parse(tok)
            && !out.contains(&id)
        {
            out.push(id);
        }
    }
    out
}

/// Languages a document itself asks for, weakest to strongest:
/// `#+LANGUAGE` < `ispell-local-dictionary` < `jinx-languages` <
/// `#+SPELL_LANGUAGES`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileLanguageSettings {
    /// `#+SPELL_LANGUAGES: uk_UA en_US` — explicit list, accumulated
    /// over repeated lines.
    pub spell_languages: Option<Vec<LanguageId>>,
    /// `# jinx-languages: "uk_UA en_US"` local variable.
    pub jinx_languages: Option<Vec<LanguageId>>,
    /// `# ispell-local-dictionary: "uk_UA,en_US"` local variable.
    pub ispell_local_dictionary: Option<Vec<LanguageId>>,
    /// `#+LANGUAGE: uk` — document language (Org semantics), used as
    /// a spellcheck hint when nothing stronger is present.
    pub language: Option<LanguageId>,
}

impl FileLanguageSettings {
    /// The strongest file-level choice, if any.
    pub fn effective(&self) -> Option<Vec<LanguageId>> {
        self.spell_languages
            .clone()
            .or_else(|| self.jinx_languages.clone())
            .or_else(|| self.ispell_local_dictionary.clone())
            .or_else(|| self.language.clone().map(|l| vec![l]))
    }

    pub fn is_empty(&self) -> bool {
        self.effective().is_none()
    }
}

/// The two supported Emacs local variables, read as static text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalVariables {
    pub ispell_local_dictionary: Option<Vec<LanguageId>>,
    pub jinx_languages: Option<Vec<LanguageId>>,
}

fn local_var_content(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let t = t.strip_prefix('#').or_else(|| t.strip_prefix(';'))?;
    Some(t.trim())
}

/// Parse a `# Local Variables:` block as static `key: value` lines.
/// No evaluation of any kind: values are read as language lists.
pub fn parse_local_variables(text: &str) -> LocalVariables {
    let mut out = LocalVariables::default();
    let mut lines = text.lines();
    let mut in_block = false;
    for line in lines.by_ref() {
        let Some(content) = local_var_content(line) else {
            if in_block {
                break;
            }
            continue;
        };
        if !in_block {
            if content.eq_ignore_ascii_case("Local Variables:") {
                in_block = true;
            }
            continue;
        }
        if content.eq_ignore_ascii_case("End:") {
            break;
        }
        let Some((key, value)) = content.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        let langs = parse_language_list(value);
        if langs.is_empty() {
            continue;
        }
        if key.trim().eq_ignore_ascii_case("ispell-local-dictionary") {
            out.ispell_local_dictionary = Some(langs);
        } else if key.trim().eq_ignore_ascii_case("jinx-languages") {
            out.jinx_languages = Some(langs);
        }
    }
    out
}

/// Read file-level language settings out of an already-parsed
/// document: `#+SPELL_LANGUAGES` / `#+LANGUAGE` keywords plus the
/// Emacs local-variables block.
pub fn file_language_settings(doc: &Document) -> FileLanguageSettings {
    let mut out = FileLanguageSettings::default();
    let mut spell: Vec<LanguageId> = Vec::new();
    for kw in doc.keywords() {
        if kw.key_eq("SPELL_LANGUAGES") {
            for word in kw.value().words() {
                for id in parse_language_list(word.text()) {
                    if !spell.contains(&id) {
                        spell.push(id);
                    }
                }
            }
        } else if kw.key_eq("LANGUAGE")
            && out.language.is_none()
            && let Some(w) = kw.value().words().first()
        {
            out.language = LanguageId::parse(w.text());
        }
    }
    if !spell.is_empty() {
        out.spell_languages = Some(spell);
    }
    let local = parse_local_variables(doc.source());
    out.jinx_languages = local.jinx_languages;
    out.ispell_local_dictionary = local.ispell_local_dictionary;
    out
}

/// Convenience: parse `text`, then read its [`FileLanguageSettings`].
pub fn file_language_settings_from_text(text: &str) -> FileLanguageSettings {
    let doc = orgcst::parse(text);
    file_language_settings(&doc)
}

/// Where a buffer's requested languages came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageSource {
    UserDefaults,
    FileSettings,
    BufferOverride,
}

impl LanguageSource {
    pub fn label(&self) -> &'static str {
        match self {
            LanguageSource::UserDefaults => "user defaults",
            LanguageSource::FileSettings => "this file",
            LanguageSource::BufferOverride => "this buffer",
        }
    }
}

/// The requested languages for a buffer, and which of them could be
/// satisfied by the dictionaries that exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLanguages {
    /// As requested by the winning source (may contain bare codes
    /// and codes with no dictionary).
    pub requested: Vec<LanguageId>,
    /// Concrete dictionary ids that will actually check words.
    pub active: Vec<LanguageId>,
    /// Requested codes with no matching dictionary.
    pub missing: Vec<LanguageId>,
    /// Bare codes matching more than one dictionary.
    pub ambiguous: Vec<LanguageId>,
    pub source: LanguageSource,
}

/// Buffer override > file settings > user defaults.
/// Returns the requested list and its source; availability is
/// resolved separately by [`resolve_against_available`].
pub fn resolve_requested(
    buffer_override: Option<&[LanguageId]>,
    file: &FileLanguageSettings,
    user_defaults: &[LanguageId],
) -> (Vec<LanguageId>, LanguageSource) {
    if let Some(o) = buffer_override {
        return (dedup(o), LanguageSource::BufferOverride);
    }
    if let Some(f) = file.effective() {
        return (dedup(&f), LanguageSource::FileSettings);
    }
    (dedup(user_defaults), LanguageSource::UserDefaults)
}

fn dedup(langs: &[LanguageId]) -> Vec<LanguageId> {
    let mut out: Vec<LanguageId> = Vec::new();
    for l in langs {
        if !out.contains(l) {
            out.push(l.clone());
        }
    }
    out
}

/// Match requested codes against the available dictionary stems:
/// exact stem wins, then the bare-language dictionary, then (for a
/// bare request) the single dictionary of that language.
pub fn resolve_against_available(
    requested: &[LanguageId],
    available: &[LanguageId],
    source: LanguageSource,
) -> ResolvedLanguages {
    let mut active: Vec<LanguageId> = Vec::new();
    let mut missing: Vec<LanguageId> = Vec::new();
    let mut ambiguous: Vec<LanguageId> = Vec::new();
    let push_active = |active: &mut Vec<LanguageId>, id: LanguageId| {
        if !active.contains(&id) {
            active.push(id);
        }
    };
    for req in requested {
        if available.contains(req) {
            push_active(&mut active, req.clone());
            continue;
        }
        if !req.is_bare() {
            let bare = req.bare();
            if available.contains(&bare) {
                push_active(&mut active, bare);
                continue;
            }
            missing.push(req.clone());
            continue;
        }
        let cands: Vec<&LanguageId> = available
            .iter()
            .filter(|a| a.language() == req.language())
            .collect();
        match cands.len() {
            1 => push_active(&mut active, cands[0].clone()),
            0 => missing.push(req.clone()),
            _ => ambiguous.push(req.clone()),
        }
    }
    ResolvedLanguages {
        requested: requested.to_vec(),
        active,
        missing,
        ambiguous,
        source,
    }
}

/// A word candidate: byte range in the source and text. No language:
/// the active set is a property of the buffer, not of the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordToken {
    pub start: usize,
    pub end: usize,
    pub text: String,
    /// At the start of a sentence/line (capitalized words here are
    /// still checked; elsewhere a capitalized word is a proper name).
    pub sentence_start: bool,
    pub capitalized: bool,
}

/// A misspelled word: byte range in the source and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misspelling {
    pub start: usize,
    pub end: usize,
    pub word: String,
}

/// Dictionary backend (the service implements this over spellbook
/// plus the per-language personal dictionaries). A word is correct
/// when *any* active dictionary accepts it — the Jinx rule.
pub trait SpellChecker {
    fn check(&self, word: &str, langs: &[LanguageId]) -> bool;
    fn suggest(&self, word: &str, langs: &[LanguageId]) -> Vec<String> {
        let _ = (word, langs);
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
/// A token is a maximal run of alphabetic characters (any script)
/// with apostrophes between letters kept inside; words glued to a
/// digit on either side are skipped as identifiers.
pub fn tokenize(text: &str, exclusions: &[(usize, usize)]) -> Vec<WordToken> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let (start, c) = chars[i];
        if !c.is_alphabetic() {
            i += 1;
            continue;
        }
        let prev_is_digit = i > 0 && chars[i - 1].1.is_ascii_digit();
        let mut j = i;
        while j < chars.len() {
            let (_, ch) = chars[j];
            if ch.is_alphabetic() {
                j += 1;
                continue;
            }
            if is_joiner(ch) && j > i && j + 1 < chars.len() && chars[j + 1].1.is_alphabetic() {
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

/// Check tokens with a backend against the buffer's active
/// languages, skipping capitalized non-sentence-initial words
/// (proper names) and all-caps acronyms.
pub fn check_tokens(
    tokens: &[WordToken],
    langs: &[LanguageId],
    checker: &dyn SpellChecker,
) -> Vec<Misspelling> {
    let mut out = Vec::new();
    if langs.is_empty() {
        return out;
    }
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
        if !checker.check(&t.text, langs) {
            out.push(Misspelling {
                start: t.start,
                end: t.end,
                word: t.text.clone(),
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
/// clock lines, `#+KEY:` lines, drawers, `~code~` and `=verbatim=`
/// markup (literals: commands, paths, identifiers — prose written
/// in code style trades its typos for fewer false flags), and the
/// meta objects whose words are identifiers rather than prose
/// (entities, footnote refs/labels, macros, citations, targets,
/// export snippets, inline src/babel, LaTeX).
pub fn exclusions_from_doc(doc: &Document) -> Vec<(usize, usize)> {
    use orgcst::{FootnotePart, HasParts};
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
            Object::Markup(m) if matches!(m.kind(), MarkupKind::Code | MarkupKind::Verbatim) => {
                ranges.push(sz(obj.range()))
            }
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

/// Convenience: parse `text` with `core_cfg`, then tokenize, exclude
/// and check in one call.
pub fn spellcheck_text(
    text: &str,
    core_cfg: &crate::config::CoreConfig,
    langs: &[LanguageId],
    checker: &dyn SpellChecker,
) -> Vec<Misspelling> {
    let doc = orgcst::parse_with(text, &core_cfg.parse_config());
    spellcheck_document(text, &doc, langs, checker)
}

/// Tokenize + exclude + check a whole document in one call.
pub fn spellcheck_document(
    text: &str,
    doc: &Document,
    langs: &[LanguageId],
    checker: &dyn SpellChecker,
) -> Vec<Misspelling> {
    let exclusions = exclusions_from_doc(doc);
    let tokens = tokenize(text, &exclusions);
    check_tokens(&tokens, langs, checker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn lid(s: &str) -> LanguageId {
        LanguageId::parse(s).unwrap()
    }

    struct SetChecker(HashSet<String>);
    impl SpellChecker for SetChecker {
        fn check(&self, word: &str, _langs: &[LanguageId]) -> bool {
            self.0.contains(word.to_lowercase().as_str())
        }
    }

    #[test]
    fn language_ids_canonicalize() {
        assert_eq!(lid("uk-UA").as_str(), "uk_UA");
        assert_eq!(lid("EN_us").as_str(), "en_US");
        assert_eq!(lid("uk").as_str(), "uk");
        assert_eq!(lid("zh-hans-cn").as_str(), "zh_Hans_CN");
        assert!(LanguageId::parse("x").is_none());
        assert!(LanguageId::parse("english").is_none());
        assert_eq!(LanguageId::from_dic_stem("english"), Some(lid("en")));
        assert_eq!(LanguageId::from_dic_stem("ukrainian"), Some(lid("uk")));
        assert_eq!(LanguageId::from_dic_stem("en_US"), Some(lid("en_US")));
        assert!(!lid("uk_UA").is_bare());
        assert!(lid("uk").is_bare());
        assert_eq!(lid("uk_UA").bare(), lid("uk"));
    }

    #[test]
    fn mixed_script_is_one_token() {
        let text = "привітworld пʼять don't pривіт Держава";
        let toks = tokenize(text, &[]);
        let words: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            words,
            vec!["привітworld", "пʼять", "don't", "pривіт", "Держава"]
        );
        assert!(!toks[4].sentence_start);
        assert!(toks[4].capitalized);
    }

    #[test]
    fn code_and_verbatim_are_excluded() {
        let src = "Badword here ~badcode word~ and =badpath word= normal teh.\n";
        let doc = orgcst::parse(src);
        let excl = exclusions_from_doc(&doc);
        let toks = tokenize(src, &excl);
        let words: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert!(!words.contains(&"badcode"), "{words:?}");
        assert!(!words.contains(&"badpath"), "{words:?}");
        assert!(words.contains(&"teh"), "{words:?}");
        assert!(words.contains(&"Badword"), "{words:?}");
        // Emphasis still checked.
        let src2 = "*boldword* plain\n";
        let doc2 = orgcst::parse(src2);
        let toks2 = tokenize(src2, &exclusions_from_doc(&doc2));
        assert!(toks2.iter().any(|t| t.text == "boldword"));
    }

    #[test]
    fn exclusions_and_proper_names() {
        let src = "#+TITLE: badtitle\n* Head\n#+begin_src rust\nlet badword = 1;\n#+end_src\nSee [[https://example.com/badurl]] and Kyiv teh word.\n";
        let doc = orgcst::parse(src);
        let excl = exclusions_from_doc(&doc);
        let toks = tokenize(src, &excl);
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
        let bad = check_tokens(&toks, &[lid("en")], &checker);
        assert!(bad.iter().any(|b| b.word == "teh"), "{bad:?}");
        let checker2 = SetChecker(
            ["head", "see", "and", "word"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        let bad2 = check_tokens(&toks, &[lid("en")], &checker2);
        assert!(!bad2.iter().any(|b| b.word == "Kyiv"), "{bad2:?}");
    }

    #[test]
    fn meta_objects_and_block_markers_are_excluded() {
        let src = "Text [fn:1] \\alpha src_rust{badword} [cite:@smith2020] <<anchor>> @@html:<b>x</b>@@ teh.\n\
                   #+begin_customthing\nbody teh word\n#+end_customthing\n\
                   #+begin_export html\n<b>badword</b>\n#+end_export\n\
                   #+begin: clocktable :scope file :maxlevel 2\n#+end:\n\
                   [fn:1] def teh here\n";
        let doc = orgcst::parse(src);
        let excl = exclusions_from_doc(&doc);
        let toks = tokenize(src, &excl);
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

    #[test]
    fn file_settings_priority() {
        let src = "#+LANGUAGE: uk\n#+SPELL_LANGUAGES: en_US\tde_DE\n\nText.\n\
                   # Local Variables:\n# ispell-local-dictionary: \"fr_FR\"\n# jinx-languages: \"es_ES pt_BR\"\n# End:\n";
        let f = file_language_settings_from_text(src);
        assert_eq!(f.language, Some(lid("uk")));
        assert_eq!(f.spell_languages, Some(vec![lid("en_US"), lid("de_DE")]));
        assert_eq!(f.effective(), Some(vec![lid("en_US"), lid("de_DE")]));

        let src2 = "#+LANGUAGE: uk\nText.\n# Local Variables:\n# ispell-local-dictionary: \"fr_FR,de_DE\"\n# End:\n";
        let f2 = file_language_settings_from_text(src2);
        assert_eq!(f2.effective(), Some(vec![lid("fr_FR"), lid("de_DE")]));

        let src3 = "#+LANGUAGE: uk\nText.\n# Local Variables:\n# ispell-local-dictionary: \"fr_FR\"\n# jinx-languages: \"es_ES\"\n# End:\n";
        assert_eq!(
            file_language_settings_from_text(src3).effective(),
            Some(vec![lid("es_ES")])
        );

        let src4 = "#+LANGUAGE: uk\nText.\n";
        assert_eq!(
            file_language_settings_from_text(src4).effective(),
            Some(vec![lid("uk")])
        );
    }

    #[test]
    fn local_variables_are_static_text() {
        let src = "Text\n# Local Variables:\n# eval: (shell-command \"touch /tmp/pwned\")\n# jinx-languages: \"(evil) uk_UA\"\n# End:\n";
        let lv = parse_local_variables(src);
        assert_eq!(lv.jinx_languages, Some(vec![lid("uk_UA")]));
        assert_eq!(lv.ispell_local_dictionary, None);
    }

    #[test]
    fn resolver_priority_and_availability() {
        let user = vec![lid("en")];
        let file = FileLanguageSettings {
            spell_languages: Some(vec![lid("uk_UA"), lid("en_US")]),
            ..Default::default()
        };
        let (req, src) = resolve_requested(Some(&[lid("de_DE")]), &file, &user);
        assert_eq!(src, LanguageSource::BufferOverride);
        assert_eq!(req, vec![lid("de_DE")]);
        let (req, src) = resolve_requested(None, &file, &user);
        assert_eq!(src, LanguageSource::FileSettings);
        assert_eq!(req, vec![lid("uk_UA"), lid("en_US")]);
        let empty = FileLanguageSettings::default();
        let (req, src) = resolve_requested(None, &empty, &user);
        assert_eq!(src, LanguageSource::UserDefaults);
        assert_eq!(req, vec![lid("en")]);

        // Availability: exact, bare fallback, unique wildcard.
        let avail = vec![lid("uk_UA"), lid("en_GB"), lid("de")];
        let r = resolve_against_available(
            &[lid("uk"), lid("en_US"), lid("en"), lid("fr_FR")],
            &avail,
            LanguageSource::FileSettings,
        );
        assert!(r.active.contains(&lid("uk_UA")));
        // en_US: no exact, no bare 'en' (only en_GB) → missing.
        assert!(r.missing.contains(&lid("en_US")));
        // en bare: only en_GB matches → active.
        assert!(r.active.contains(&lid("en_GB")));
        assert_eq!(r.missing, vec![lid("en_US"), lid("fr_FR")]);
        assert!(r.ambiguous.is_empty());

        // Ambiguous bare with two candidates, but exact wins.
        let avail2 = vec![lid("en_US"), lid("en_GB")];
        let r2 = resolve_against_available(&[lid("en")], &avail2, LanguageSource::UserDefaults);
        assert_eq!(r2.ambiguous, vec![lid("en")]);
        assert!(r2.active.is_empty());
        let r3 = resolve_against_available(&[lid("en_GB")], &avail2, LanguageSource::UserDefaults);
        assert_eq!(r3.active, vec![lid("en_GB")]);
    }
}
