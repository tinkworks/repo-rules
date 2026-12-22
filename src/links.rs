//! The relative links in Markdown, checked against the repository's files and their headings.
//!
//! It reads Markdown the way GitHub does, with a `CommonMark` parser: `[text](target)` and `![alt](target)` inline and
//! `[ref]: target` definitions, never in code, HTML or a footnote. A link to another site is not checked: no network.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, bail};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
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
/// linked Markdown file. With `heading_ids`, mdBook's `## Title {#id}` names its heading `#id`. A link that can't be told (it leads out of the
/// repository, or into a submodule) is an error.
pub(crate) fn broken(
    md: &str,
    text: &str,
    tree: &Tree<'_>,
    read: &mut (dyn FnMut(&str) -> anyhow::Result<String> + '_),
    heading_ids: bool,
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
        // A query (`guide.md?plain=1`) is for the server: the file is the path before it.
        let (target, query) = target.split_once('?').unwrap_or((target, ""));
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
        // A bare `#` is the top of the page.
        let Some(anchor) = anchor.filter(|anchor| !anchor.is_empty()) else { continue };
        // A symlink named `guide` that leads to `g.md` has the headings of `g.md`.
        let is_md = |p: &str| Path::new(p).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
        if !leads_to.is_some_and(|file| is_md(&file) || is_md(&path)) {
            continue;
        }
        // `?plain=1` shows the source, where GitHub numbers the lines: `#L10`, `#L10-L20`.
        if query.split('&').any(|part| part == "plain=1")
            && let Some(lines) = LINES.captures(anchor)
        {
            let has = read(&path).with_context(|| format!("read {path} for its lines"))?.lines().count();
            let gone = lines.iter().skip(1).flatten().find(|n| !n.as_str().parse().is_ok_and(|n: usize| (1..=has).contains(&n)));
            if let Some(n) = gone {
                found.push(Broken { line, link: link.clone(), reason: format!("no line {} in {path}", n.as_str()) });
            }
            continue;
        }
        if !headings.contains_key(&path) {
            let text = read(&path).with_context(|| format!("read {path} for its headings"))?;
            headings.insert(path.clone(), anchors(&text, heading_ids));
        }
        let want = lowercase(&unquote(anchor));
        if !headings[&path].contains(&want) {
            found.push(Broken { line, link: link.clone(), reason: format!("no heading #{anchor} in {path}") });
        }
    }
    Ok(found)
}

/// Every link target in `text`, with the line it starts on: inline links and images, and reference definitions, read
/// as `CommonMark` does. A link through a definition (`[x][ref]`) is checked once, at its definition.
fn links(text: &str) -> Vec<(usize, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1)).collect();
    let line = |at: usize| starts.partition_point(|start| *start <= at);
    let mut found = Vec::new();
    let mut events = Parser::new_ext(text, options(false)).into_offset_iter();
    for (event, range) in events.by_ref() {
        if let Event::Start(
            Tag::Link { link_type: LinkType::Inline, dest_url, .. } | Tag::Image { link_type: LinkType::Inline, dest_url, .. },
        ) = event
        {
            found.push((line(range.start), dest_url.into_string()));
        }
    }
    for (_, definition) in events.reference_definitions().iter() {
        found.push((line(definition.span.start), definition.dest.to_string()));
    }
    found.sort_by_key(|(line, _)| *line);
    found
}

/// How GitHub reads Markdown; with `heading_ids`, also mdBook's `## Title {#id}`.
fn options(heading_ids: bool) -> Options {
    let mut options = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    if heading_ids {
        options |= Options::ENABLE_HEADING_ATTRIBUTES;
    }
    options
}

/// The anchors GitHub gives the headings of a Markdown file, and the `id`s of its HTML (and `<a name>`). With
/// `heading_ids`, a heading's `{#id}` is its anchor instead.
fn anchors(text: &str, heading_ids: bool) -> BTreeSet<String> {
    let mut found = Anchors::default();
    // An HTML block comes a line at a time, and a tag or a comment may wrap.
    let mut block: Option<String> = None;
    for event in Parser::new_ext(text.strip_prefix('\u{feff}').unwrap_or(text), options(heading_ids)) {
        match event {
            Event::Start(Tag::Heading { id, .. }) => {
                found.id = id.map(|id| lowercase(&id));
                found.title = Some(String::new());
            }
            Event::End(TagEnd::Heading(_)) => found.end_heading(),
            // An image's alt text is no text of the heading: GitHub renders an `<img>`.
            Event::Start(Tag::Image { .. }) => found.images += 1,
            Event::End(TagEnd::Image) => found.images = found.images.saturating_sub(1),
            Event::Text(text) | Event::Code(text) => found.text(&text),
            Event::FootnoteReference(label) => found.footnote(&label),
            Event::Start(Tag::HtmlBlock) => block = Some(String::new()),
            Event::End(TagEnd::HtmlBlock) => found.html(&block.take().unwrap_or_default()),
            Event::Html(html) | Event::InlineHtml(html) => match block.as_mut() {
                Some(block) => block.push_str(&html),
                None => found.html(&html),
            },
            _ => {}
        }
    }
    found.found
}

/// What [`anchors`] has found, and the heading it is in.
#[derive(Default)]
struct Anchors {
    found: BTreeSet<String>,
    slugs: Slugger,
    /// The text of the heading being read, a Markdown one or an HTML `<h2>`.
    title: Option<String>,
    /// That heading's `{#id}`.
    id: Option<String>,
    /// How many images the text is in.
    images: usize,
    /// The footnotes, in the order they are first referred to: GitHub shows a reference as the footnote's number.
    footnotes: Vec<String>,
}

impl Anchors {
    fn text(&mut self, text: &str) {
        if let Some(title) = self.title.as_mut()
            && self.images == 0
        {
            title.push_str(text);
        }
    }

    fn footnote(&mut self, label: &str) {
        let label = lowercase(label);
        let at = self.footnotes.iter().position(|known| *known == label).unwrap_or_else(|| {
            self.footnotes.push(label);
            self.footnotes.len() - 1
        });
        self.text(&(at + 1).to_string());
    }

    fn end_heading(&mut self) {
        if let Some(title) = self.title.take() {
            let anchor = self.id.take().unwrap_or_else(|| self.slugs.slug(&title));
            self.found.insert(anchor);
        }
    }

    /// Reads a piece of HTML: a whole block, or one inline tag. A comment in it names nothing.
    fn html(&mut self, html: &str) {
        let html = COMMENT.replace_all(html, "");
        let mut from = 0;
        for tag in TAG.find_iter(&html) {
            self.html_text(&html[from..tag.start()]);
            from = tag.end();
            let tag = lowercase(tag.as_str());
            for capture in EXPLICIT_ID.captures_iter(&tag).chain(EXPLICIT_NAME.captures_iter(&tag)) {
                if let Some(id) = capture.get(1).or_else(|| capture.get(2)) {
                    self.found.insert(id.as_str().to_owned());
                }
            }
            if HEADING_START.is_match(&tag) {
                self.id = None;
                self.title = Some(String::new());
            } else if HEADING_END.is_match(&tag) {
                self.end_heading();
            }
        }
        self.html_text(&html[from..]);
    }

    /// Text of an HTML block. An entity is taken for punctuation (`&amp;`, `&nbsp;`), which a slug drops.
    fn html_text(&mut self, text: &str) {
        self.text(&ENTITY.replace_all(text, ""));
    }
}

/// GitHub's anchors for a file's headings, in order: a repeated one gets `-1`, `-2`, and so on, as github-slugger has it.
#[derive(Default)]
struct Slugger {
    /// Each anchor given, and how often its heading's slug came again.
    seen: BTreeMap<String, usize>,
}

impl Slugger {
    fn slug(&mut self, heading: &str) -> String {
        let base = slug(heading);
        let mut anchor = base.clone();
        while self.seen.contains_key(&anchor) {
            let again = self.seen.entry(base.clone()).or_insert(0);
            *again += 1;
            anchor = format!("{base}-{again}");
        }
        self.seen.insert(anchor.clone(), 0);
        anchor
    }
}

/// GitHub's slug of a heading's text: lowercase, with every character dropped but letters, marks, decimal digits,
/// connector punctuation (`_`), `-` and spaces, and each space a `-`.
fn slug(heading: &str) -> String {
    DROPPED.replace_all(&lowercase(heading), "").replace(' ', "-")
}

/// Lowercase as GitHub has it, a character at a time: `str::to_lowercase` ends a Greek word in `ς`.
fn lowercase(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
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

// Lowercase first: without the `unicode-case` feature of the regex crate, `(?i)` doesn't compile. The id is
// lowercased anyway, as GitHub compares anchors that way.
static EXPLICIT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<[a-z][a-z0-9-]*\s(?:[^>]*\s)?id\s*=\s*(?:["']([^"']+)["']|([^\s"'=<>`]+))"#).expect("a valid pattern"));
static EXPLICIT_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a\s(?:[^>]*\s)?name\s*=\s*(?:["']([^"']+)["']|([^\s"'=<>`]+))"#).expect("a valid pattern"));
// What a browser takes for a comment, up to the end if nothing closes it.
static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--(?:-?>|.*?(?:-->|\z))").expect("a valid pattern"));
// A quoted attribute may hold a `>`.
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"</?[a-zA-Z](?:"[^"]*"|'[^']*'|[^>"'])*>"#).expect("a valid pattern"));
static HEADING_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^<h[1-6][\s>]").expect("a valid pattern"));
static HEADING_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^</h[1-6][\s>]").expect("a valid pattern"));
static ENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&#?[a-zA-Z0-9]+;").expect("a valid pattern"));
// GitHub keeps `\w` (alphabetic, marks, decimal digits, connector punctuation, joiners), `-` and space.
static DROPPED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w\- ]").expect("a valid pattern"));
static LINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^L([0-9]+)(?:C[0-9]+)?(?:-L([0-9]+)(?:C[0-9]+)?)?$").expect("a valid pattern"));
static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").expect("a valid pattern"));

#[cfg(test)]
mod tests {
    use super::*;

    /// Every broken link in the Markdown files of a repository given in memory.
    fn broken_in(files: &[(&str, &str)]) -> Vec<String> {
        broken_with(files, false)
    }

    /// The same, with mdBook's heading ids on or off.
    fn broken_with(files: &[(&str, &str)], heading_ids: bool) -> Vec<String> {
        let tree = Tree::new(files.iter().map(|(path, _)| ((*path).to_owned(), crate::tree::Entry::File)));
        let mut read =
            |path: &str| files.iter().find(|(p, _)| *p == path).map(|(_, text)| (*text).to_owned()).with_context(|| format!("no {path}"));
        let mut found = Vec::new();
        for (path, text) in files.iter().filter(|(path, _)| Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))) {
            for b in broken(path, text, &tree, &mut read, heading_ids).expect("checked") {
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
        let files = [("docs/a/b.md", "[file](b.md) [percent](b%2Emd) [query](../a/b.md?raw=1) [top](#) [missing](c.md?plain=1#x)\n")];
        // A query is for the server: the file is the path before it.
        assert_eq!(broken_in(&files), ["docs/a/b.md:1: c.md?plain=1#x: no such file"]);
    }

    #[test]
    fn a_heading_is_a_slug_or_an_explicit_id_and_duplicates_count() {
        let text = "# One\n\n## One\n\n<a name=\"Named\"></a>\n\nSetext\n===\n\n```\n# No\n```\n";
        let got = anchors(text, false);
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

    /// #63: each of these is broken, and none was read.
    #[test]
    fn a_link_over_two_lines_around_an_image_spaced_in_angle_brackets_or_nested_is_read() {
        let text = "[wrapped link\ntext](missing-wrapped.md)\n\n\
            [![i](missing-img.png)](docs/guide.md)\n\n\
            [a]( missing-spaced.md )\n\n\
            [a](<no such file.md>)\n\n\
            [a [b [c]]](missing-nested.md)\n";
        assert_eq!(
            broken_in(&[("README.md", text), ("docs/guide.md", "# Guide\n")]),
            [
                "README.md:1: missing-wrapped.md: no such file",
                "README.md:4: missing-img.png: no such file",
                "README.md:6: missing-spaced.md: no such file",
                "README.md:8: no such file.md: no such file",
                "README.md:10: missing-nested.md: no such file",
            ]
        );
    }

    /// #64: code, comments, escapes and footnotes are no links, and a target may have balanced parentheses or a query.
    #[test]
    fn code_comments_escapes_and_footnotes_are_no_links() {
        let text = "1. item\n\n    ```\n    [x](missing.md)\n    ```\n\n\
            > ```\n> [x](missing.md)\n> ```\n\n\
            Para.\n\n    [x](missing.md)\n\n\
            <!-- [x](missing.md) -->\n\n\
            \\[x](missing.md)\n\n\
            Text[^1] and [a](paren_(1).md) and [b](docs/guide.md?plain=1).\n\n\
            [^1]: Windows uses (missing.md)\n";
        let files = [("README.md", text), ("paren_(1).md", "# P\n"), ("docs/guide.md", "# Guide\n")];
        assert_eq!(broken_in(&files), [""; 0]);
    }

    /// Links that must keep working: references, a definition in a block quote, tables, a link in a heading.
    #[test]
    fn references_tables_and_quoted_definitions_are_still_read() {
        let text = "# [Up](missing-heading.md)\n\n| a | b |\n|---|---|\n| [t](missing-table.md) | x |\n\n\
            [used][r] and [r]\n\n[r]: missing-ref.md\n\n> [q]: missing-quoted.md\n";
        assert_eq!(
            broken_in(&[("README.md", text)]),
            [
                "README.md:1: missing-heading.md: no such file",
                "README.md:5: missing-table.md: no such file",
                "README.md:9: missing-ref.md: no such file",
                "README.md:11: missing-quoted.md: no such file",
            ]
        );
    }

    /// #65: the anchors GitHub makes, from the heading's rendered text.
    #[test]
    fn every_anchor_github_makes_for_markup_code_html_unicode_and_emoji_resolves() {
        let guide = "\u{feff}# First\n\n## _Note_\n\n## `target.<tuple>.linker`\n\n<dt id=\"dt-id\">x</dt>\n\n<h2 id=\"h2-id\">H</h2>\n\n\
            ## Café über\n\n## 🚀 Launch\n\n## :tada: Fun\n\n## What's new? (2.0)\n\n## <code>x</code> y\n\n\
            ## [Guide](x.md) intro\n\n## ![logo](l.png) Title\n\n## a\n\n## a\n\n## a-1\n\n## snake_case &amp; more\n";
        let want = [
            "first",
            "note",
            "targettuplelinker",
            "dt-id",
            "h2-id",
            "café-über",
            "-launch",
            "tada-fun",
            "whats-new-20",
            "x-y",
            "guide-intro",
            "-title",
            "a",
            "a-1",
            "a-1-1",
            "snake_case--more",
        ];
        let readme: String = want.iter().map(|anchor| ["[x](docs/guide.md#", anchor, ")\n"].concat()).collect();
        assert_eq!(broken_in(&[("README.md", &readme), ("docs/guide.md", guide), ("docs/x.md", ""), ("docs/l.png", "")]), [""; 0]);
        // What GitHub doesn't make stays broken.
        let readme = "[x](docs/guide.md#_note_) [y](docs/guide.md#targetlinker) [z](docs/guide.md#a-2) [w](docs/guide.md#logo-title)\n";
        assert_eq!(broken_in(&[("README.md", readme), ("docs/guide.md", guide), ("docs/x.md", ""), ("docs/l.png", "")]).len(), 4);
        // A comment's id is no anchor.
        let commented = [("README.md", "[x](#gone)\n\n<!-- <a id=\"gone\"></a> -->\n")];
        assert_eq!(broken_in(&commented), ["README.md:1: #gone: no heading #gone in README.md"]);
    }

    /// #66: mdBook's `{#id}` names the heading only with the option on; off, it is part of the text, as on GitHub.
    #[test]
    fn an_mdbook_heading_id_is_an_anchor_only_with_the_option() {
        let files = [("README.md", "## Config {#cfg}\n\n[id](#cfg) [text](#config-cfg) [plain](#config)\n")];
        assert_eq!(
            broken_with(&files, false),
            ["README.md:3: #cfg: no heading #cfg in README.md", "README.md:3: #config: no heading #config in README.md"]
        );
        assert_eq!(
            broken_with(&files, true),
            ["README.md:3: #config-cfg: no heading #config-cfg in README.md", "README.md:3: #config: no heading #config in README.md"]
        );
    }

    /// #70: a footnote's number is part of the heading, counted in the order of the references.
    #[test]
    fn a_footnote_in_a_heading_adds_its_number() {
        let text = "Text[^b].\n\n## Title[^a]\n\n## Other[^B]\n\n## None[^c]\n\n[^a]: one\n[^b]: two\n";
        assert_eq!(anchors(text, false), ["title2", "other1", "nonec"].map(str::to_owned).into());
    }

    /// #70: a comment names nothing, also over several lines or in a block; a tag over two lines does.
    #[test]
    fn an_id_in_a_comment_over_several_lines_is_no_anchor() {
        let text = "<!--\n<a id=\"gone\"></a>\n\n<a id=\"gone-too\"></a>\n-->\n\n<div>\n<!-- <a\nid=\"in\"> --><a\n  id=\"kept\"></a>\n</div>\n\n<!-->\n\nx <a id=\"after\"></a>\n";
        assert_eq!(anchors(text, false), ["kept", "after"].map(str::to_owned).into());
    }

    /// #70: GitHub keeps a joiner, and lowercases a character at a time.
    #[test]
    fn joiners_stay_and_a_final_sigma_is_a_sigma() {
        let text = "## \u{3a3}\u{391}\u{3a3}\n\n## a\u{200d}b\n";
        assert_eq!(anchors(text, false), ["\u{3c3}\u{3b1}\u{3c3}", "a\u{200d}b"].map(str::to_owned).into());
    }

    /// #70: an HTML heading has an anchor from its text, spaces and all, as GitHub renders the READMEs of zellij and gitui.
    #[test]
    fn an_html_heading_has_an_anchor() {
        let text = "<h1 align=\"center\">\n  <br>\n  Zellij &amp; <b title=\"a > b\">co</b>\n</h1>\n\n<h2>\n\n**Split** `x`\n\n</h2>\n\n\
            ## Split x\n\nText <h3>In line</h3>\n\n<h2 id=\"own\">Own</h2>\n\n<header>No</header>\n\n<h2>Open\n\n# Next\n";
        let want = ["----zellij--co", "split-x", "split-x-1", "in-line", "own", "next"];
        assert_eq!(anchors(text, false), want.map(str::to_owned).into());
    }

    /// #70: `?plain=1` is the source, whose lines are anchors.
    #[test]
    fn a_line_of_the_source_view_is_an_anchor() {
        let links = "[a](g.md?plain=1#L2) [b](g.md?plain=1#L1C1-L2C3) [c](g.md?plain=1#L3) [d](g.md#L1) [e](g.md?plain=1#L0)\n";
        assert_eq!(
            broken_in(&[("README.md", links), ("g.md", "# G\n\n")]),
            [
                "README.md:1: g.md?plain=1#L3: no line 3 in g.md",
                "README.md:1: g.md#L1: no heading #L1 in g.md",
                "README.md:1: g.md?plain=1#L0: no line 0 in g.md",
            ]
        );
    }
}
