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
    /// Anything else, kept raw.
    Raw(String),
}

pub fn parse_search(s: &str) -> SearchOption {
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
        LinkTarget::Coderef { path } => Resolution::Coderef(path.clone()),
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
/// `][description]`), as if it were a bracket link.
pub fn classify_link_for(raw: &str) -> ClassifiedLink {
    orgcst::classify_link(orgcst::LinkShape::Bracket, raw)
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
    ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico"]
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

/// When `link` previews as an inline image, returns the resolved path:
/// a bare file link (no description) to an existing-type image file.
pub fn image_preview_path(source_file: &Path, link: &Link) -> Option<PathBuf> {
    if link.description().is_some() {
        return None;
    }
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

fn normalize_title(s: &str) -> String {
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
        SearchOption::Regexp(pat) => doc.source().find(pat.as_str()),
        SearchOption::Coderef(label) => {
            let needle = format!("({label})");
            doc.source().find(&needle)
        }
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
        assert_eq!(previews.len(), 1, "{previews:?}");
        assert!(previews[0].ends_with("pic.png"));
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
