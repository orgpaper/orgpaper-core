//! Link classification resolution for the GUI: where a link points, and
//! whether it previews as an inline image.
//!
//! orgcst does the parsing/classification (`ClassifiedLink`); this module
//! turns that into editor actions. `elisp:`/`shell:` links are *never*
//! resolved for execution — they return `Unsupported` (Emacs prompts;
//! we refuse, matching the safe-DSL policy for formulas).

use std::path::{Path, PathBuf};

use orgcst::{AstNode, ClassifiedLink, Document, Headline, Link, LinkTarget};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchOption {
    /// `::*Heading` (also fuzzy heading text).
    Heading(String),
    /// `::/regexp/` — kept verbatim; matching is substring-based in v1.
    Regexp(String),
    /// `::123` line number (1-based).
    Line(u32),
    /// `::(label)` coderef target.
    Coderef(String),
    /// `::#custom-id` — a heading's `CUSTOM_ID` property value.
    CustomId(String),
    /// Anything else, kept raw.
    Raw(String),
}

pub fn parse_search(s: &str) -> SearchOption {
    if let Some(id) = s.strip_prefix('#') {
        if !id.is_empty() {
            return SearchOption::CustomId(id.to_string());
        }
    }
    if let Some(rest) = s.strip_prefix('/') {
        if let Some(inner) = rest.strip_suffix('/') {
            return SearchOption::Regexp(inner.to_string());
        }
        return SearchOption::Raw(s.to_string());
    }
    if s.starts_with('(') && s.ends_with(')') && s.len() >= 2 {
        return SearchOption::Coderef(s[1..s.len() - 1].to_string());
    }
    if let Ok(n) = s.parse::<u32>() {
        return SearchOption::Line(n);
    }
    SearchOption::Heading(s.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Open with the OS (`https:`, `mailto:`, …).
    External(String),
    /// A file on disk, relative paths resolved against `source_file`'s
    /// directory (lexically; symlinks resolved by the OS later).
    File {
        path: PathBuf,
        search: Option<SearchOption>,
    },
    Id(String),
    CustomId(String),
    Coderef(String),
    /// `[[Heading]]` / `[[*Heading]]` in the same file.
    Fuzzy(String),
    Unsupported(String),
}

/// Resolve a classified link found in `source_file`.
pub fn resolve(source_file: &Path, c: &ClassifiedLink) -> Resolution {
    match &c.target {
        LinkTarget::File {
            path,
            search_option,
            ..
        } => {
            let p = PathBuf::from(path);
            let abs = if p.is_absolute() || path.starts_with("~/") {
                p
            } else {
                match source_file.parent() {
                    Some(dir) => dir.join(p),
                    None => p,
                }
            };
            Resolution::File {
                path: normalize_lexical(&abs),
                search: search_option.as_deref().map(parse_search),
            }
        }
        LinkTarget::Id { path } => Resolution::Id(path.clone()),
        LinkTarget::CustomId { path } => Resolution::CustomId(path.clone()),
        // orgcst keeps the surrounding parentheses in the path;
        // the resolution carries the bare label.
        LinkTarget::Coderef { path } => Resolution::Coderef(
            path.strip_prefix('(')
                .and_then(|p| p.strip_suffix(')'))
                .unwrap_or(path.as_str())
                .to_string(),
        ),
        LinkTarget::Url { scheme, path } => Resolution::External(format!("{scheme}:{path}")),
        LinkTarget::Fuzzy { path } => Resolution::Fuzzy(path.clone()),
        LinkTarget::Radio { .. } => {
            Resolution::Unsupported("radio links are not followed in v1".into())
        }
        LinkTarget::Other { type_name, path } => match type_name.as_str() {
            "elisp" | "shell" => {
                Resolution::Unsupported(format!("{type_name}: links are never executed"))
            }
            "help" | "shortdoc" => {
                Resolution::Unsupported(format!("{type_name}: links are unsupported in v1"))
            }
            _ => Resolution::External(format!("{type_name}:{path}")),
        },
    }
}

/// Classify a raw link path string (the part after `[[`, before any
/// `][description]`), as if it were a bracket link. One surrounding
/// pair of angle brackets is stripped first, so an angle link's raw
/// text (`<https://…>`) taken from the buffer classifies as the URL
/// it is instead of as a fuzzy heading named "<https://…>".
pub fn classify_link_for(raw: &str) -> ClassifiedLink {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix('<')
        .and_then(|r| r.strip_suffix('>'))
        .unwrap_or(raw);
    orgcst::classify_link(orgcst::LinkShape::Bracket, raw)
}

/// Percent-encode a link tag for a `#+LINK:` `%h` template piece:
/// unreserved bytes pass through, everything else becomes `%XX`.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Expand a `#+LINK:` abbreviation of `type_name:path` against the
/// document's definitions. `None` = no abbreviation for this type;
/// `Some(Err(_))` = an abbreviation exists but is refused (`%(fn)`
/// would execute code, which we never do). `%s` is the tag verbatim,
/// `%h` the percent-encoded tag, and with neither the tag is appended
/// to the template — Emacs `org-link-expand-abbrev` semantics.
pub fn expand_link_abbrev(
    abbrevs: &[(String, String)],
    type_name: &str,
    path: &str,
) -> Option<Result<String, String>> {
    let (_, template) = abbrevs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(type_name))?;
    if template.contains("%(") {
        return Some(Err(format!(
            "#+LINK: abbreviation for {type_name} uses %(…) function calls, which are never executed"
        )));
    }
    if template.contains("%s") {
        Some(Ok(template.replace("%s", path)))
    } else if template.contains("%h") {
        Some(Ok(template.replace("%h", &percent_encode(path))))
    } else {
        Some(Ok(format!("{template}{path}")))
    }
}

/// Like [`resolve`], but `Other` links whose type matches a
/// `#+LINK:` abbreviation are expanded first (once — an abbreviation
/// that expands to another abbreviated type is handed to the OS
/// literally, never expanded twice).
pub fn resolve_with_abbrevs(
    source_file: &Path,
    c: &ClassifiedLink,
    abbrevs: &[(String, String)],
) -> Resolution {
    if let LinkTarget::Other { type_name, path } = &c.target {
        match expand_link_abbrev(abbrevs, type_name, path) {
            Some(Ok(expanded)) => {
                let c2 = classify_link_for(&expanded);
                return resolve(source_file, &c2);
            }
            Some(Err(msg)) => return Resolution::Unsupported(msg),
            None => {}
        }
    }
    resolve(source_file, c)
}

/// Whether a `::/…/` pattern looks like it uses regexp syntax rather
/// than plain text. Such patterns are translated from Emacs syntax
/// and matched as real regexps where the translation supports them;
/// unsupported constructs fall back to a literal substring search,
/// and callers warn with the status line instead of silently doing
/// something else.
pub fn regexp_looks_like_regexp(pat: &str) -> bool {
    pat.bytes().any(|b| {
        matches!(
            b,
            b'^' | b'$'
                | b'.'
                | b'*'
                | b'+'
                | b'?'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'('
                | b')'
                | b'|'
                | b'\\'
        )
    })
}

fn normalize_lexical(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Extensions Org previews inline (`org-display-inline-images` defers to
/// Emacs image support; the GUI supports this raster set plus SVG).
pub fn is_image_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    [
        "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "avif",
    ]
    .iter()
    .any(|ext| lower.ends_with(&format!(".{ext}")))
}

/// When `link` previews as an inline image, returns the resolved path:
/// a file link to an existing-type image file. A description is
/// allowed — the editor shows it as the image caption instead.
pub fn image_preview_path(source_file: &Path, link: &Link) -> Option<PathBuf> {
    let c = link.classified();
    if let LinkTarget::File { path, .. } = &c.target {
        if is_image_path(path) {
            if let Resolution::File { path, .. } = resolve(source_file, &c) {
                // Only preview when the file actually exists; a
                // missing/non-image target renders as plain link text.
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    None
}

/// Whitespace-collapsed lowercase title, for fuzzy heading matching
/// across files (index titles) as well as within one document.
pub fn normalize_title(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Find a heading by (fuzzy) title in `doc`: case-insensitive,
/// whitespace-normalized, TODO/priority/tags already excluded by the
/// title view (matches `org-link-search`).
pub fn find_heading(doc: &Document, target: &str) -> Option<usize> {
    let want = normalize_title(target.trim_start_matches('*'));
    doc.headings()
        .find(|h| {
            let t = normalize_title(&h.title().text().to_string());
            t == want
        })
        .map(|h| u32::from(h.range().start()) as usize)
}

/// Find the heading carrying `:CUSTOM_ID: id` (its own property
/// drawer only — inheritance never matches a descendant).
pub fn find_custom_id(doc: &Document, id: &str) -> Option<usize> {
    doc.by_custom_id(id)
        .map(|o| u32::from(o.heading().range().start()) as usize)
}

/// Resolve a `::search` option inside an already-parsed target document.
pub fn find_by_search(doc: &Document, search: &SearchOption) -> Option<usize> {
    match search {
        SearchOption::Heading(h) => find_heading(doc, h),
        SearchOption::Line(n) => {
            let src = doc.source();
            if *n == 0 {
                return None;
            }
            let mut line = 1usize;
            if line == *n as usize {
                return Some(0);
            }
            for (i, _) in src.match_indices('\n') {
                line += 1;
                if line == *n as usize {
                    return Some(i + 1);
                }
            }
            None
        }
        SearchOption::Regexp(pat) => crate::regexp::regexp_find(pat, doc.source()).map(|(s, _)| s),
        SearchOption::Coderef(label) => {
            let needle = format!("({label})");
            doc.source().find(&needle)
        }
        SearchOption::CustomId(id) => find_custom_id(doc, id),
        SearchOption::Raw(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orgcst::{LinkShape, classify_link};

    #[test]
    fn resolve_kinds() {
        let src = Path::new("/home/u/org/a.org");
        let c = classify_link(LinkShape::Bracket, "file:./img/pic.png::*Head");
        match resolve(src, &c) {
            Resolution::File { path, search } => {
                assert!(path.ends_with("org/img/pic.png"), "{path:?}");
                assert_eq!(search, Some(SearchOption::Heading("*Head".into())));
            }
            other => panic!("{other:?}"),
        }
        let c = classify_link(LinkShape::Bracket, "id:9f2c");
        assert_eq!(resolve(src, &c), Resolution::Id("9f2c".into()));
        let c = classify_link(LinkShape::Bracket, "elisp:(message 1)");
        assert!(matches!(resolve(src, &c), Resolution::Unsupported(_)));
        let c = classify_link(LinkShape::Bracket, "https://example.com");
        assert_eq!(
            resolve(src, &c),
            Resolution::External("https://example.com".into())
        );
        let c = classify_link(LinkShape::Bracket, "Some heading");
        assert_eq!(resolve(src, &c), Resolution::Fuzzy("Some heading".into()));
    }

    #[test]
    fn parse_search_kinds() {
        assert_eq!(
            parse_search("#installation"),
            SearchOption::CustomId("installation".into())
        );
        assert_eq!(parse_search("/a+b/"), SearchOption::Regexp("a+b".into()));
        assert_eq!(
            parse_search("(setup)"),
            SearchOption::Coderef("setup".into())
        );
        assert_eq!(parse_search("42"), SearchOption::Line(42));
        assert_eq!(parse_search("*Head"), SearchOption::Heading("*Head".into()));
        assert_eq!(parse_search("#"), SearchOption::Heading("#".into()));
        assert!(regexp_looks_like_regexp("^TODO.*"));
        assert!(!regexp_looks_like_regexp("Important heading"));
    }

    #[test]
    fn find_custom_id_local_only() {
        let src = "* Installation\n:PROPERTIES:\n:CUSTOM_ID: installation\n:END:\n** Child\n";
        let doc = orgcst::parse(src);
        assert_eq!(find_custom_id(&doc, "installation"), Some(0));
        assert_eq!(find_custom_id(&doc, "INSTALLATION"), Some(0));
        // A descendant never inherits the ancestor's CUSTOM_ID.
        assert_eq!(find_custom_id(&doc, "child"), None);
        let off = find_by_search(&doc, &SearchOption::CustomId("installation".into()));
        assert_eq!(off, Some(0));
    }

    #[test]
    fn link_abbrev_expansion_and_angle_classify() {
        let abbrevs = vec![
            ("doi".to_string(), "https://doi.org/%s".to_string()),
            (
                "wiki".to_string(),
                "https://en.wikipedia.org/wiki/".to_string(),
            ),
            ("bad".to_string(), "https://x/%(downcase %s)".to_string()),
        ];
        assert_eq!(
            expand_link_abbrev(&abbrevs, "doi", "10.1000/xyz"),
            Some(Ok("https://doi.org/10.1000/xyz".into()))
        );
        assert_eq!(
            expand_link_abbrev(&abbrevs, "wiki", "Org_mode"),
            Some(Ok("https://en.wikipedia.org/wiki/Org_mode".into()))
        );
        assert_eq!(expand_link_abbrev(&abbrevs, "nope", "x"), None);
        assert!(matches!(
            expand_link_abbrev(&abbrevs, "bad", "X"),
            Some(Err(_))
        ));
        let srcf = Path::new("/home/u/org/a.org");
        let c = classify_link(LinkShape::Bracket, "doi:10.1000/xyz");
        assert_eq!(
            resolve_with_abbrevs(srcf, &c, &abbrevs),
            Resolution::External("https://doi.org/10.1000/xyz".into())
        );
        // Angle brackets stripped by classify_link_for.
        let c = classify_link_for("<https://example.com>");
        assert_eq!(
            resolve(srcf, &c),
            Resolution::External("https://example.com".into())
        );
    }

    #[test]
    fn image_preview_needs_bare_image_file_link() {
        let dir = std::env::temp_dir().join(format!("orgpaper-link-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pic.png"), b"not really a png").unwrap();
        let src =
            "[[./pic.png]] and [[./pic.png][a pic]] and [[./notes.org]] and [[./missing.png]]\n";
        let doc = orgcst::parse(src);
        let file = dir.join("a.org");
        let previews: Vec<_> = doc
            .links()
            .filter_map(|l| image_preview_path(&file, &l))
            .collect();
        // Bare and described image links both preview now (the
        // description becomes the caption in the editor); the
        // non-image and missing targets do not.
        assert_eq!(previews.len(), 2, "{previews:?}");
        assert!(previews.iter().all(|p| p.ends_with("pic.png")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_heading_and_search() {
        let doc = orgcst::parse("* TODO Buy milk :home:\nbody\n** Sub\n");
        let off = find_heading(&doc, "buy milk").unwrap();
        assert_eq!(off, 0);
        let line2off = "* TODO Buy milk :home:\n".len();
        assert_eq!(find_by_search(&doc, &SearchOption::Line(2)), Some(line2off));
    }
}
