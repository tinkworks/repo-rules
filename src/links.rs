//! The relative links in Markdown, checked against the repository's files and their headings.
//!
//! It reads links the way GitHub does: `[text](target)` and `![alt](target)` inline, `[ref]: target` definitions,
//! outside fenced code and with inline code spans ignored. A link to another site is not checked: no network.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, bail};
use regex::Regex;

use crate::tree::{Found, Tree};

/// One link that goes nowhere.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Broken {
    /// The line the link is on, from 1.
    pub(crate) line: usize,
    /// The link as written.
    pub(crate) link: String,
    /// Why it is broken.
    pub(crate) reason: String,
}

/// Every relative link in the Markdown file `md` (whose text is `text`) that doesn't resolve.
///
/// `tree` is what the repository has, and where its symlinks lead; `read` gives any file's text, for the headings of a
/// linked Markdown file. A link that can't be told (it leads out of the repository, or into a submodule) is an error.
pub(crate) fn broken(
    md: &str,
    text: &str,
    tree: &Tree<'_>,
    read: &mut (dyn FnMut(&str) -> anyhow::Result<String> + '_),
) -> anyhow::Result<Vec<Broken>> {
    let mut found = Vec::new();
    let mut headings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (line, link) in links(text) {
        if is_external(&link) {
            continue;
        }
        let (target, anchor) = match link.split_once('#') {
            Some((target, anchor)) => (target, Some(anchor)),
            None => (link.as_str(), None),
        };
        let target = unquote(target);
        let path = if let Some(from_root) = target.strip_prefix('/') {
            normalize(from_root)
        } else if target.is_empty() {
            md.to_owned()
        } else {
            // A changelog fragment is folded into CHANGELOG.md at the root, so its links start there.
            let base = if is_fragment(md) { "" } else { parent(md) };
            if base.is_empty() { normalize(&target) } else { normalize(&format!("{base}/{target}")) }
        };
        let leads_to = match tree.target(&path)? {
            Found::File(file) => Some(file),
            Found::Dir(_) => None,
            Found::Missing(why) => {
                let reason = why.map_or_else(|| "no such file".to_owned(), |why| format!("no such file: {why}"));
                found.push(Broken { line, link: link.clone(), reason });
                continue;
            }
            Found::Loop(via) => {
                found.push(Broken { line, link: link.clone(), reason: format!("no such file: {via} is a loop of symlinks") });
                continue;
            }
            Found::Cant(why) => bail!("{md}:{line}: {link}: can't tell where it leads: {why}"),
        };
        let Some(anchor) = anchor else { continue };
        // A symlink named `guide` that leads to `g.md` has the headings of `g.md`.
        let is_md = |p: &str| Path::new(p).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
        if !leads_to.is_some_and(|file| is_md(&file) || is_md(&path)) {
            continue;
        }
        if !headings.contains_key(&path) {
            let text = read(&path).with_context(|| format!("read {path} for its headings"))?;
            headings.insert(path.clone(), anchors(&text));
        }
        let want = unquote(anchor).to_lowercase();
        if !headings[&path].contains(&want) {
            found.push(Broken { line, link: link.clone(), reason: format!("no heading #{anchor} in {path}") });
        }
    }
    Ok(found)
}

/// Every link target in `text`, with the line it is on.
fn links(text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (line, text) in lines_outside_code(text, true) {
        for capture in INLINE.captures_iter(&text) {
            found.push((line, capture[1].to_owned()));
        }
        if let Some(capture) = REFDEF.captures(&text) {
            found.push((line, capture[1].to_owned()));
        }
    }
    found
}

/// The `(line, text)` of every line outside a fenced block, from 1. With `blank_code`, inline code spans
/// are blanked first: a link written in code is no link.
fn lines_outside_code(text: &str, blank_code: bool) -> Vec<(usize, String)> {
    let mut lines = Vec::new();
    let mut fence: Option<String> = None;
    for (n, line) in (1..).zip(text.lines()) {
        if let Some(open) = &fence {
            if let Some(capture) = FENCE.captures(line) {
                let run = &capture[1];
                if run.starts_with(open.chars().next().expect("a fence has a character")) && run.len() >= open.len() {
                    fence = None;
                }
            }
            continue;
        }
        if let Some(capture) = FENCE.captures(line) {
            fence = Some(capture[1].to_owned());
            continue;
        }
        lines.push((n, if blank_code { blank_inline_code(line) } else { line.to_owned() }));
    }
    lines
}

/// `line` with every inline code span replaced by as many spaces.
fn blank_inline_code(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let (mut copied, mut i) = (0, 0);
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let run = i - start;
        // A span closes at a run of exactly as many backticks.
        let mut close = None;
        let mut j = i;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let at = j;
                while j < bytes.len() && bytes[j] == b'`' {
                    j += 1;
                }
                if j - at == run {
                    close = Some(j);
                    break;
                }
            } else {
                j += 1;
            }
        }
        if let Some(end) = close {
            out.push_str(&line[copied..start]);
            out.extend(std::iter::repeat_n(' ', end - start));
            copied = end;
            i = end;
        }
    }
    out.push_str(&line[copied..]);
    out
}

/// The anchors GitHub gives the headings of a Markdown file, and its explicit `<a id="...">`s.
fn anchors(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut previous = String::new();
    for (_, line) in lines_outside_code(text, false) {
        let title = HEADING.captures(&line).map(|capture| capture[2].to_owned()).or_else(|| {
            // A setext heading: a paragraph line underlined with === or ---.
            if SETEXT.is_match(&line) && PARAGRAPH.is_match(&previous) { Some(previous.trim().to_owned()) } else { None }
        });
        if let Some(title) = title {
            let slug = slug(&title);
            let count = seen.entry(slug.clone()).or_insert(0);
            found.insert(if *count == 0 { slug.clone() } else { format!("{slug}-{count}") });
            *count += 1;
        }
        for capture in EXPLICIT.captures_iter(&line.to_lowercase()) {
            found.insert(capture[1].to_owned());
        }
        previous = line;
    }
    found
}

/// GitHub's heading anchor: lowercase, markup and punctuation dropped, spaces to hyphens.
fn slug(heading: &str) -> String {
    let text = LINK_TEXT.replace_all(heading, "$1");
    let text = TAGS.replace_all(&text, "");
    let text = text.replace('`', "").to_lowercase();
    let kept: String = text.chars().filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' ')).collect();
    kept.replace(' ', "-")
}

/// Whether the link names another site (`https:`, `mailto:`, or `//host`), which is not checked.
fn is_external(link: &str) -> bool {
    link.starts_with("//") || SCHEME.is_match(link)
}

/// Whether `md` is a changelog fragment, which is read from the repository root.
fn is_fragment(md: &str) -> bool {
    md.strip_prefix("changelog.d/").is_some_and(|rest| {
        rest != "README.md" && !rest.contains('/') && Path::new(rest).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    })
}

/// The directory of a path, or none at the root.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `path` with `.` and `x/..` folded out, as `os.path.normpath` does.
fn normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            _ => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

/// The percent-decoding of `s`, as `urllib.parse.unquote` does: a bad escape stays as it is.
fn unquote(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(high * 16 + low);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

static INLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"!?\[(?:[^\[\]]|\[[^\]]*\])*\]\(\s*<?([^)\s>]+)>?(?:\s+["'(][^)]*)?\)"#).expect("a valid pattern"));
static REFDEF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s+.*)?$").expect("a valid pattern"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}(#{1,6})\s+(.*?)(?:\s+#+)?\s*$").expect("a valid pattern"));
static SETEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}(=+|-+)\s*$").expect("a valid pattern"));
static PARAGRAPH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}[^\s#>|<*+\-=`~]").expect("a valid pattern"));
// Lowercase first: without the `unicode-case` feature of the regex crate, `(?i)` doesn't compile. The id is
// lowercased anyway, as GitHub compares anchors that way.
static EXPLICIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a\s+[^>]*(?:id|name)\s*=\s*["']([^"']+)["']"#).expect("a valid pattern"));
static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}(`{3,}|~{3,})").expect("a valid pattern"));
static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").expect("a valid pattern"));
static LINK_TEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").expect("a valid pattern"));
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").expect("a valid pattern"));

#[cfg(test)]
mod tests {
    use super::*;

    /// Every broken link in the Markdown files of a repository given in memory.
    fn broken_in(files: &[(&str, &str)]) -> Vec<String> {
        let tree = Tree::new(files.iter().map(|(path, _)| ((*path).to_owned(), crate::tree::Entry::File)));
        let mut read =
            |path: &str| files.iter().find(|(p, _)| *p == path).map(|(_, text)| (*text).to_owned()).with_context(|| format!("no {path}"));
        let mut found = Vec::new();
        for (path, text) in files.iter().filter(|(path, _)| Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))) {
            for b in broken(path, text, &tree, &mut read).expect("checked") {
                found.push(format!("{path}:{}: {}: {}", b.line, b.link, b.reason));
            }
        }
        found
    }

    /// rust-build's `links.test.sh`: the same files and the same two broken links.
    const GUIDE: &str = "# Guide\n\n## Build loop\n\n## Build loop\n\n<a id=\"row-b1\"></a>\n\n## Setup (`docs/`)\n\nUsage notes\n-----------\n\n# C#\n\n## Closed ##\n";
    const README: &str = "# Readme\n\n\
        Good: [guide](docs/guide.md), [anchor](docs/guide.md#build-loop), [second](docs/guide.md#build-loop-1),\n\
        [explicit](docs/guide.md#row-b1), [dir](docs/), [self](#readme), [root](/docs/guide.md),\n\
        [code](docs/guide.md#setup-docs) [setext](docs/guide.md#usage-notes) [sharp](docs/guide.md#c) [closed](docs/guide.md#closed),\n\
        [site](https://example.com/missing), ![img](docs/guide.md \"title\"), `[code](missing.md)`.\n\n\
        ```\n[fenced](missing.md)\n```\n\n\
        [ref]: docs/guide.md#build-loop\n\
        Bad: [file](docs/missing.md) and [anchor](docs/guide.md#nope).\n";

    #[test]
    fn every_anchor_github_makes_resolves_and_a_broken_one_is_reported() {
        let files = [
            ("docs/guide.md", GUIDE),
            ("README.md", README),
            ("changelog.d/x.added.md", "- Docs: [guide](docs/guide.md).\n"),
            ("changelog.d/README.md", "[up](../README.md)\n"),
        ];
        assert_eq!(
            broken_in(&files),
            ["README.md:13: docs/missing.md: no such file", "README.md:13: docs/guide.md#nope: no heading #nope in docs/guide.md"]
        );
        // A fragment is read from the root: the same link from a nested file would break.
        let nested = [("docs/x.md", "[f](../docs/guide.md)\n"), ("docs/guide.md", GUIDE)];
        assert_eq!(broken_in(&nested), [""; 0]);
    }

    #[test]
    fn code_and_links_to_other_sites_are_not_links() {
        let files = [(
            "README.md",
            "```\n[x](missing.md)\n```\n~~~~\n[y](missing.md)\n~~~~\n`[z](missing.md)` and [w](https://example.com/x) [v](//host/x) [u](mailto:a@b)\n",
        )];
        assert_eq!(broken_in(&files), [""; 0]);
    }

    #[test]
    fn a_link_is_read_relative_to_its_file_or_the_root() {
        let files = [("docs/a/b.md", "[up](../../README.md) [root](/docs/a/b.md) [self](#b) [dir](../)\n"), ("README.md", "# R\n")];
        // The link to `README.md` goes up two folders, `docs/a` is a directory, and `#b` is no heading.
        let got = broken_in(&files);
        assert_eq!(got, ["docs/a/b.md:1: #b: no heading #b in docs/a/b.md"]);
        let files = [("docs/a/b.md", "[file](b.md) [percent](b%2Emd) [query](../a/b.md?raw=1)\n")];
        // A query is part of the name, as links.py has it.
        assert_eq!(broken_in(&files)[0], "docs/a/b.md:1: ../a/b.md?raw=1: no such file");
    }

    #[test]
    fn a_heading_is_a_slug_or_an_explicit_id_and_duplicates_count() {
        let text = "# One\n\n## One\n\n<a name=\"Named\"></a>\n\nSetext\n===\n\n```\n# No\n```\n";
        let got = anchors(text);
        for want in ["one", "one-1", "named", "setext"] {
            assert!(got.contains(want), "{want} in {got:?}");
        }
        assert!(!got.contains("no"), "{got:?}");
    }

    #[test]
    fn a_path_is_normalized_like_normpath() {
        for (from, to) in [
            ("a/./b", "a/b"),
            ("a//b", "a/b"),
            ("a/b/../c", "a/c"),
            ("a/../../b", "../b"),
            ("../x", "../x"),
            ("", "."),
            ("/", "/"),
            ("/../x", "/x"),
        ] {
            assert_eq!(normalize(from), to, "{from}");
        }
        assert_eq!(unquote("a%20b%2"), "a b%2");
        assert_eq!(unquote("%C3%A9"), "é");
        assert_eq!(unquote("%FF"), "\u{fffd}");
    }
}
