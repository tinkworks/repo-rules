//! The relative links in Markdown, checked against the repository's files and their headings.
//!
//! It reads Markdown the way GitHub does, with a `CommonMark` parser: `[text](target)` and `![alt](target)` inline and
//! `[ref]: target` definitions, never in code or a footnote, and in HTML only when asked. A link to another site is not
//! checked here: `sites.rs` has those.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, bail};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use regex::Regex;

use crate::report::Quote;
use crate::tree::{Found, Tree};

/// Checks the relative links of one rule, file by file.
pub(crate) struct Checker<'t, 'a> {
    /// What the repository has, and where its symlinks lead.
    tree: &'t Tree<'a>,
    /// Whether mdBook's `## Title {#id}` names its heading `#id`.
    heading_ids: bool,
    /// Whether links in HTML count too.
    html: bool,
    /// The anchors of each file a link named one of, and the number of lines likewise: each is read once.
    headings: BTreeMap<String, BTreeSet<String>>,
    lines: BTreeMap<String, usize>,
}

impl<'t, 'a> Checker<'t, 'a> {
    pub(crate) fn new(tree: &'t Tree<'a>, heading_ids: bool, html: bool) -> Self {
        Self { tree, heading_ids, html, headings: BTreeMap::new(), lines: BTreeMap::new() }
    }

    /// Gives `broken` every relative link in the Markdown file `md` (whose text is `text`) that doesn't resolve: its line, and
    /// the link as written with why it is broken.
    ///
    /// `read` gives any file's text, for the headings of a linked Markdown file. A link that can't be told (it leads out of the
    /// repository, or into a submodule) is an error.
    pub(crate) fn file(
        &mut self,
        md: &str,
        text: &str,
        read: &mut (dyn FnMut(&str) -> anyhow::Result<String> + '_),
        broken: &mut dyn FnMut(usize, fmt::Arguments<'_>),
    ) -> anyhow::Result<()> {
        for (line, link) in links(md, text, self.html) {
            let shown = Quote(&link);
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
            let leads_to = match self.tree.target(&path)? {
                Found::File(file) => Some(file),
                Found::Dir(_) => None,
                Found::Missing(why) => {
                    match why {
                        None => broken(line, format_args!("{shown}: no such file")),
                        Some(why) => broken(line, format_args!("{shown}: no such file: {why}")),
                    }
                    continue;
                }
                Found::Loop(via) => {
                    broken(line, format_args!("{shown}: no such file: {via} is a loop of symlinks"));
                    continue;
                }
                Found::Long(why) => {
                    broken(line, format_args!("{shown}: no such file: {why}"));
                    continue;
                }
                Found::Cant(why) => bail!("{md}:{line}: {shown}: can't tell where it leads: {why}"),
            };
            // A bare `#` is the top of the page.
            let Some(anchor) = anchor.filter(|anchor| !anchor.is_empty()) else { continue };
            // A symlink named `guide` that leads to `g.md` has the headings of `g.md`.
            let is_md = |p: &str| Path::new(p).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
            let Some(file) = leads_to.filter(|file| is_md(file) || is_md(&path)) else { continue };
            // `?plain=1` shows the source, where GitHub numbers the lines: `#L10`, `#L10-L20`.
            if query.split('&').any(|part| part == "plain=1") && LINES.is_match(anchor) {
                let has = match self.lines.get(&file) {
                    Some(has) => *has,
                    None => read(&path).with_context(|| format!("read {path} for its lines"))?.lines().count(),
                };
                self.lines.insert(file, has);
                if let Some(n) = missing_line(anchor, has) {
                    broken(line, format_args!("{shown}: no line {} in {path}", Quote(n)));
                }
                continue;
            }
            if !self.headings.contains_key(&file) {
                let text = read(&path).with_context(|| format!("read {path} for its headings"))?;
                self.headings.insert(file.clone(), anchors(&text, self.heading_ids));
            }
            let want = lowercase(&unquote(anchor));
            if !self.headings[&file].contains(&want) {
                broken(line, format_args!("{shown}: no heading #{} in {path}", Quote(anchor)));
            }
        }
        Ok(())
    }
}

/// The line an anchor such as `#L10` or `#L10-L20` names that a file of `has` lines doesn't have.
pub(crate) fn missing_line(anchor: &str, has: usize) -> Option<&str> {
    let gone = |n: &&str| !n.parse().is_ok_and(|n: usize| (1..=has).contains(&n));
    LINES.captures(anchor)?.iter().skip(1).flatten().map(|n| n.as_str()).find(gone)
}

/// The line of each place in a text, from 1.
pub(crate) struct Lines(Vec<usize>);

impl Lines {
    pub(crate) fn of(text: &str) -> Self {
        Self(std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1)).collect())
    }

    pub(crate) fn at(&self, at: usize) -> usize {
        self.0.partition_point(|start| *start <= at)
    }
}

/// Every link target in the file `path`, with the line it starts on: inline links and images, and reference definitions,
/// read as `CommonMark` does. A link through a definition (`[x][ref]`) is checked once, at its definition. With `html`, also
/// what [`html_links`] finds in a Markdown file's HTML, or in an HTML file.
fn links(path: &str, text: &str, html: bool) -> Vec<(usize, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines = Lines::of(text);
    if html && is_html(path) {
        return html_links(text).into_iter().map(|(at, link)| (lines.at(at), link)).collect();
    }
    let mut found = Vec::new();
    let mut events = Parser::new_ext(text, options(false)).into_offset_iter();
    for (event, range) in events.by_ref() {
        match event {
            Event::Start(
                Tag::Link { link_type: LinkType::Inline, dest_url, .. } | Tag::Image { link_type: LinkType::Inline, dest_url, .. },
            ) => found.push((lines.at(range.start), dest_url.into_string())),
            // A block whole, as a tag may wrap; an inline tag is an event of its own.
            Event::Start(Tag::HtmlBlock) | Event::InlineHtml(_) if html => {
                found.extend(html_links(&text[range.clone()]).into_iter().map(|(at, link)| (lines.at(range.start + at), link)));
            }
            _ => {}
        }
    }
    for (_, definition) in events.reference_definitions().iter() {
        found.push((lines.at(definition.span.start), definition.dest.to_string()));
    }
    found.sort_by_key(|(line, _)| *line);
    found
}

fn is_html(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// Every link in the file `path` that names another site: those of [`links`], and in Markdown also `<https://...>`,
/// `<me@example.com>` and a URL written as text, which GitHub makes a link. With `code`, also URLs in code.
pub(crate) fn external(path: &str, text: &str, html: bool, code: bool) -> Vec<(usize, String)> {
    let mut found = links(path, text, html);
    found.retain(|(_, link)| is_external(link));
    if !(html && is_html(path)) {
        found.extend(written(text.strip_prefix('\u{feff}').unwrap_or(text), code));
    }
    found.sort();
    found.dedup();
    found
}

/// The URLs in a Markdown file that are written as they are: `<https://...>`, text and, with `code`, code.
fn written(text: &str, code: bool) -> Vec<(usize, String)> {
    let lines = Lines::of(text);
    let mut found = Vec::new();
    // Text comes in pieces: an entity or an escape is one of its own.
    let mut run: Option<(usize, String)> = None;
    let (mut inside, mut block) = (0_usize, false);
    for (event, range) in Parser::new_ext(text, options(false)).into_offset_iter() {
        if let Event::Text(piece) = &event {
            if inside == 0 && (code || !block) {
                run.get_or_insert_with(|| (lines.at(range.start), String::new())).1.push_str(piece);
            }
            continue;
        }
        if let Some((mut line, run)) = run.take() {
            let mut from = 0;
            for (at, url) in urls(&run, block) {
                line += run[from..at].matches('\n').count();
                from = at;
                found.push((line, url));
            }
        }
        match event {
            Event::Start(Tag::Link { link_type, dest_url, .. }) => {
                inside += 1;
                match link_type {
                    LinkType::Autolink => found.push((lines.at(range.start), dest_url.into_string())),
                    LinkType::Email => found.push((lines.at(range.start), format!("mailto:{dest_url}"))),
                    _ => {}
                }
            }
            Event::Start(Tag::Image { .. }) => inside += 1,
            Event::End(TagEnd::Link | TagEnd::Image) => inside = inside.saturating_sub(1),
            Event::Start(Tag::CodeBlock(_)) => block = true,
            Event::End(TagEnd::CodeBlock) => block = false,
            Event::Code(text) if code && inside == 0 => {
                found.extend(urls(&text, true).map(|(_, url)| (lines.at(range.start), url)));
            }
            _ => {}
        }
    }
    found
}

/// The `http` and `https` URLs in a text, with where each starts. As GitHub has it, punctuation at the end is the
/// sentence's, and so is a bracket that nothing in the URL opens. In code, a quote or a backslash ends one too.
fn urls(text: &str, code: bool) -> impl Iterator<Item = (usize, String)> {
    URL.find_iter(text).filter_map(move |m| {
        let mut url = m.as_str();
        if code {
            url = url.split(['\'', '\\']).next().unwrap_or_default();
        }
        // How many more of each bracket close than open, counted once for the whole URL.
        let spare = |open: char, close: char| url.matches(close).count().saturating_sub(url.matches(open).count());
        let mut spare = [spare('(', ')'), spare('[', ']'), spare('{', '}')];
        while let Some(last) = url.chars().last() {
            let kind = match last {
                ')' => 0,
                ']' => 1,
                '}' => 2,
                '?' | '!' | '.' | ',' | ':' | ';' | '*' | '_' | '~' | '\'' => 3,
                _ => break,
            };
            if let Some(spare) = spare.get_mut(kind) {
                if *spare == 0 {
                    break;
                }
                *spare -= 1;
            }
            url = &url[..url.len() - last.len_utf8()];
        }
        // Nothing but the scheme is no URL.
        url.split_once("://").is_some_and(|(_, rest)| !rest.is_empty()).then(|| (m.start(), url.to_owned()))
    })
}

/// The `href` of each `<a>` and `<area>` in a piece of HTML and the `src` of any other tag, with where the tag starts. Nothing in a
/// comment, a script or a style counts.
fn html_links(html: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    tags(html, |at, tag, name, value| {
        let link = if matches!(tag, "a" | "area") { "href" } else { "src" };
        if name == link {
            found.push((at, value.trim().to_owned()));
        }
    });
    found
}

/// The `id`s of a page, and each `<a name>`.
pub(crate) fn ids(html: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    tags(html, |_, tag, name, value| {
        if name == "id" || (name == "name" && tag == "a") {
            found.insert(value);
        }
    });
    found
}

/// Gives each attribute that has a value: where its tag starts, the tag's name, its own name, both in lowercase, and the value.
fn tags(html: &str, mut each: impl FnMut(usize, &str, &str, String)) {
    let html = seen(html);
    for found in Tags::of(&html).filter(|tag| !html[tag.start..].starts_with("</")) {
        let inner = &html[found.start + 1..found.end - 1];
        let (tag, rest) = inner.split_at(inner.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(inner.len()));
        let tag = tag.to_ascii_lowercase();
        for a in ATTRIBUTE.captures_iter(rest) {
            if let Some(value) = a.get(2).or_else(|| a.get(3)).or_else(|| a.get(4)) {
                each(found.start, &tag, &a[1].to_ascii_lowercase(), unescape(value.as_str()));
            }
        }
    }
}

/// `html` with each comment blanked, and the text of each script and style, which is no HTML. The opening tag stays: it may
/// have a `src`. Whichever starts first hides the other: a script may hold `<!--`, and a comment `<script>`. Blanked and not
/// dropped, so that every place stays where it is.
fn seen(html: &str) -> String {
    let mut seen = String::with_capacity(html.len());
    // Whether there may still be an end tag of a script, and of a style: one that isn't found is not looked for again.
    let mut ends = [true; 2];
    let mut at = 0;
    while let Some(c) = HIDES.captures_at(html, at) {
        let whole = c.get_match();
        at = whole.end();
        let hidden = if let Some(kind) = (1..=2).find(|kind| c.get(*kind).is_some()).map(|group| group - 1) {
            if !ends[kind] {
                continue;
            }
            let text = html[at..].find('>').map(|end| at + end + 1);
            let hidden = text.and_then(|text| Some(text..RAW_END[kind].find_at(html, text)?.end()));
            ends[kind] = hidden.is_some();
            hidden
        } else {
            COMMENT.find_at(html, whole.start()).map(|comment| comment.range())
        };
        if let Some(hidden) = hidden {
            at = hidden.end;
            seen.push_str(&html[seen.len()..hidden.start]);
            seen.extend(std::iter::repeat_n(' ', hidden.len()));
        }
    }
    seen.push_str(&html[seen.len()..]);
    seen
}

/// Where each tag of a piece of HTML is, in order: from its `<` to the first `>` that is in no quotes. One that has no such
/// end is no tag.
struct Tags<'h> {
    html: &'h str,
    at: usize,
    /// For each byte, the states ([`Tags::end`]) from which no end follows. Empty until a tag has none.
    endless: Vec<u8>,
}

impl<'h> Tags<'h> {
    fn of(html: &'h str) -> Self {
        Self { html, at: 0, endless: Vec::new() }
    }

    /// The end of the tag whose name has started before `from`.
    fn end(&mut self, from: usize) -> Option<usize> {
        // In no quotes, in double ones, or in single ones: a bit each.
        const NONE: u8 = 1;
        const DOUBLE: u8 = 2;
        const SINGLE: u8 = 4;
        let after = |state, byte| match (state, byte) {
            (NONE, b'"') => DOUBLE,
            (NONE, b'\'') => SINGLE,
            (DOUBLE, b'"') | (SINGLE, b'\'') => NONE,
            _ => state,
        };
        let bytes = self.html.as_bytes();
        let (mut at, mut state) = (from, NONE);
        while at < bytes.len() && self.endless.get(at).is_none_or(|endless| endless & state == 0) {
            if state == NONE && bytes[at] == b'>' {
                return Some(at + 1);
            }
            state = after(state, bytes[at]);
            at += 1;
        }
        // The same way again, to remember it: each byte is passed at most once in each state.
        self.endless.resize(bytes.len(), 0);
        state = NONE;
        for (byte, endless) in bytes[from..at].iter().zip(&mut self.endless[from..at]) {
            *endless |= state;
            state = after(state, *byte);
        }
        None
    }
}

impl Iterator for Tags<'_> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Range<usize>> {
        while let Some(start) = TAG_START.find_at(self.html, self.at) {
            self.at = start.end();
            if let Some(end) = self.end(start.end()) {
                self.at = end;
                return Some(start.start()..end);
            }
        }
        None
    }
}

/// `text` with the entities a URL or an `id` may hold read as what they stand for: `&amp;`, `&quot;`, `&#39;`, `&#x2F;`.
fn unescape(text: &str) -> String {
    let one = |c: &regex::Captures<'_>| {
        let entity = &c[0];
        let name = entity[1..entity.len() - 1].to_ascii_lowercase();
        let number = name
            .strip_prefix("#x")
            .map_or_else(|| name.strip_prefix('#').and_then(|n| n.parse().ok()), |n| u32::from_str_radix(n, 16).ok());
        let c = match name.as_str() {
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            _ => number.and_then(char::from_u32),
        };
        c.map_or_else(|| entity.to_owned(), String::from)
    };
    ENTITY.replace_all(text, one).into_owned()
}

/// How GitHub reads Markdown; with `heading_ids`, also mdBook's `## Title {#id}` and `MkDocs`' `## Title {: #id }`.
pub(crate) fn options(heading_ids: bool) -> Options {
    let mut options = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    if heading_ids {
        options |= Options::ENABLE_HEADING_ATTRIBUTES;
    }
    options
}

/// The anchors GitHub gives the headings of a Markdown file, and the `id`s of its HTML (and `<a name>`). With
/// `heading_ids`, a heading's `{#id}` or `{: #id }` is its anchor instead.
pub(crate) fn anchors(text: &str, heading_ids: bool) -> BTreeSet<String> {
    let mut found = Anchors::default();
    // An HTML block comes a line at a time, and a tag or a comment may wrap.
    let mut block: Option<String> = None;
    for event in Parser::new_ext(text.strip_prefix('\u{feff}').unwrap_or(text), options(heading_ids)) {
        match event {
            Event::Start(Tag::Heading { id, attrs, .. }) => {
                // The parser skips the `:` of `{: #id }`, but takes the `:#id` of `{:#id}` for a key.
                let id = id.as_deref().or_else(|| attrs.iter().find_map(|(key, _)| key.strip_prefix(":#")));
                found.id = id.map(lowercase);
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
    /// The footnotes' numbers, in the order they are first referred to: GitHub shows a reference as that.
    footnotes: BTreeMap<String, usize>,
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
        let next = self.footnotes.len() + 1;
        let number = *self.footnotes.entry(label).or_insert(next);
        self.text(&number.to_string());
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
        for tag in Tags::of(&html) {
            self.html_text(&html[from..tag.start]);
            from = tag.end;
            let tag = lowercase(&html[tag]);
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
pub(crate) fn lowercase(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Whether the link names another site (`https:`, `mailto:`, or `//host`), which is not checked.
pub(crate) fn is_external(link: &str) -> bool {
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
pub(crate) fn unquote(s: &str) -> String {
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
static TAG_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?[a-zA-Z]").expect("a valid pattern"));
// What starts a part that is no HTML: a comment, a script or a style.
static HIDES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<!--|<(?:((?i-u:script))|((?i-u:style)))\b").expect("a valid pattern"));
static RAW_END: LazyLock<[Regex; 2]> =
    LazyLock::new(|| ["script", "style"].map(|name| Regex::new(&format!("</(?i-u:{name})")).expect("a valid pattern")));
static ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"([^\s"'>/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`][^\s"'<>`]*)))?"#).expect("a valid pattern"));
static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\b[hH][tT][tT][pP][sS]?://[^\s<>"`]+"#).expect("a valid pattern"));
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
        let mut checker = Checker::new(&tree, heading_ids, false);
        let mut found = Vec::new();
        for (path, text) in files.iter().filter(|(path, _)| Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))) {
            let mut report = |line, what: fmt::Arguments<'_>| found.push(format!("{path}:{line}: {what}"));
            checker.file(path, text, &mut read, &mut report).expect("checked");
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

    /// #90: so does the `{: #id }` of Python-Markdown's `attr_list`, which `MkDocs` sites use, with its spaces or without.
    #[test]
    fn a_python_markdown_heading_id_is_an_anchor_only_with_the_option() {
        let text = "### `preview` {: #format_preview }\n\n## Tight {:#tight-id}\n\n## Class {: .wide #Classed }\n\nSetext {:#under }\n---\n\n## None {: .wide }\n";
        assert_eq!(anchors(text, true), ["format_preview", "tight-id", "classed", "under", "none"].map(str::to_owned).into());
        let as_text = ["preview--format_preview-", "tight-tight-id", "class--wide-classed-", "setext-under-", "none--wide-"];
        assert_eq!(anchors(text, false), as_text.map(str::to_owned).into());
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

    fn found(path: &str, text: &str, html: bool, code: bool) -> Vec<String> {
        external(path, text, html, code).into_iter().map(|(line, url)| format!("{line} {url}")).collect()
    }

    #[test]
    fn a_url_written_as_text_is_a_link_to_another_site() {
        let text = "[a](https://a.com/x) <https://b.com> <me@c.com>\n\
            See https://d.com/a_b(c)?x=1&amp;y=2, (https://e.com/) or **https://f.com**.\n\
            [https://shown.com](https://g.com) ![https://alt.com](b.png) [r]\n\n\
            [r]: https://h.com\n\n`https://code.com`\n\n```sh\ncurl 'https://i.com/x' \\\n  \"https://j.com/${V}\" https://\n```\n\
            <!-- https://comment.com -->\n";
        let want = [
            "1 https://a.com/x",
            "1 https://b.com",
            "1 mailto:me@c.com",
            "2 https://d.com/a_b(c)?x=1&y=2",
            "2 https://e.com/",
            "2 https://f.com",
            "3 https://g.com",
            "5 https://h.com",
        ];
        assert_eq!(found("a.md", text, false, false), want);
        let code = ["7 https://code.com", "10 https://i.com/x", "11 https://j.com/${V}"];
        assert_eq!(found("a.md", text, false, true), [&want[..], &code].concat());
    }

    #[test]
    fn a_script_and_a_comment_hide_what_starts_inside_them() {
        let seen = |html| ids(html).into_iter().collect::<Vec<_>>();
        assert_eq!(seen("<script>var a = \"<!--\";</script><p id=x>"), ["x"]);
        assert_eq!(seen("<!-- <script> --><p id=x><script></script>"), ["x"]);
        assert_eq!(seen("<script>'<p id=no>'</script><!-- <p id=no> --><p id=x>"), ["x"]);
    }

    /// Every text of up to `most` of the `pieces`.
    fn texts(pieces: &[&str], most: usize) -> Vec<String> {
        let mut all = vec![String::new()];
        let mut from = 0;
        for _ in 0..most {
            let longer: Vec<String> =
                all[from..].iter().flat_map(|text| pieces.iter().map(move |piece| format!("{text}{piece}"))).collect();
            from = all.len();
            all.extend(longer);
        }
        all
    }

    /// What [`Tags`] and [`seen`] find, said as patterns.
    #[test]
    fn tags_and_hidden_parts_are_what_the_patterns_say() {
        let tag = Regex::new(r#"</?[a-zA-Z](?:"[^"]*"|'[^']*'|[^>"'])*>"#).unwrap();
        for text in texts(&["<a ", "</b", ">", "\"", "'", "é"], 5) {
            assert_eq!(Tags::of(&text).collect::<Vec<_>>(), tag.find_iter(&text).map(|m| m.range()).collect::<Vec<_>>(), "{text}");
        }
        let raw = r"(?s)(<(?i-u:script)\b[^>]*>).*?</(?i-u:script)|(<(?i-u:style)\b[^>]*>).*?</(?i-u:style)";
        let hidden = Regex::new(&format!("(?:{})|(?:{raw})", COMMENT.as_str())).unwrap();
        for text in texts(&["<!--", "-->", "<script", "</SCRIPT", "<Style", "</style", ">", "é"], 4) {
            let want = hidden.replace_all(&text, |c: &regex::Captures<'_>| {
                let open = c.get(1).or_else(|| c.get(2)).map_or("", |open| open.as_str());
                format!("{open}{}", " ".repeat(c[0].len() - open.len()))
            });
            assert_eq!(seen(&text), want, "{text}");
        }
    }

    #[test]
    fn each_url_in_a_block_has_its_own_line() {
        let text = "a\n\n```\nhttps://a.com https://b.com\n\nhttps://c.com\n```\n\nhttps://d.com\nx https://e.com\n";
        let want = ["4 https://a.com", "4 https://b.com", "6 https://c.com", "9 https://d.com", "10 https://e.com"];
        assert_eq!(found("a.md", text, false, true), want);
    }

    #[test]
    fn links_in_html_count_when_asked() {
        let text = "<p>\n  <a title=\" href='no' \"\n    href='https://a.com/?x&amp;y'>a</a>\n<!-- <a href=\"https://no.com\"> --></p>\n\n\
            Text <IMG SRC=https://b.com/i.png> and <link href=\"https://no.com\">\n";
        assert_eq!(found("a.md", text, true, false), ["2 https://a.com/?x&y", "6 https://b.com/i.png"]);
        assert_eq!(found("a.md", text, false, false), [""; 0]);
        // A value without quotes goes on to the next space, as in a browser.
        assert_eq!(found("a.html", "<a href=https://a.com/?a=b&c=d class=x>a</a>\n", true, false), ["1 https://a.com/?a=b&c=d"]);
        let page = "<script src=\"https://c.com/s.js\">\n  '<a href=\"https://no.com\">'\n</script>\n<style>a{}</style>\n<a href=\"https://d.com\">é</a>\n";
        assert_eq!(found("a.html", page, true, false), ["1 https://c.com/s.js", "5 https://d.com"]);
        // Relative ones are checked like those in Markdown.
        let files = [("docs/a.md", "<a href=\"b.md#b\">b</a>\n\n<img src=\"no.png\">\n"), ("docs/b.md", "# B\n")];
        let tree = Tree::new(files.iter().map(|(path, _)| ((*path).to_owned(), crate::tree::Entry::File)));
        let mut read = |_: &str| Ok("# B\n".to_owned());
        let mut broken = |html| {
            let mut found = Vec::new();
            let mut report = |line, what: fmt::Arguments<'_>| found.push(format!("{line}: {what}"));
            Checker::new(&tree, false, html).file(files[0].0, files[0].1, &mut read, &mut report).expect("checked");
            found
        };
        assert_eq!(broken(true), ["3: no.png: no such file"]);
        assert_eq!(broken(false), [""; 0]);
    }

    #[test]
    fn a_bracket_at_the_end_of_a_url_is_its_own_if_it_opens_there() {
        for (text, want) in [
            ("https://a.com/x_(y))).", "https://a.com/x_(y)"),
            ("https://a.com/[x]{y}])", "https://a.com/[x]{y}"),
            ("https://a.com/((x)", "https://a.com/((x)"),
            ("https://a.com/)x)", "https://a.com/)x"),
        ] {
            assert_eq!(urls(text, false).map(|(_, url)| url).collect::<Vec<_>>(), [want], "{text}");
        }
    }

    #[test]
    fn a_linked_file_is_read_once_for_a_rule() {
        let tree = Tree::new(["a.md", "b.md", "g.md"].map(|p| (p.to_owned(), crate::tree::Entry::File)));
        let mut checker = Checker::new(&tree, false, false);
        let (mut asked, mut found) = (Vec::new(), Vec::new());
        for md in ["a.md", "b.md"] {
            let mut read = |path: &str| {
                asked.push(path.to_owned());
                Ok("# One\n\n# Two\n".to_owned())
            };
            let text = "[x](g.md#one) [x](g.md#three) [x](g.md?plain=1#L2) [x](g.md?plain=1#L4)\n";
            checker.file(md, text, &mut read, &mut |line, what| found.push(format!("{md}:{line}: {what}"))).expect("checked");
        }
        assert_eq!(asked, ["g.md", "g.md"], "for its headings and for its lines");
        assert_eq!(found.len(), 4, "{found:?}");
        assert_eq!(found[3], "b.md:1: g.md?plain=1#L4: no line 4 in g.md");
    }
}
