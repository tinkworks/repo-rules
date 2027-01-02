//! The rules file, and checking it against the files' text.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Display};
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::Deserialize;

use crate::blocks::{self, Blocks};
use crate::config;
use crate::links;
use crate::report::{Budget, Kept, Limits, Problem, Problems, Quote, listed};
use crate::sites::{self, External};
use crate::tokens::{self, Tokens};
use crate::tree::{Found, Tree};

/// A parsed rules file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    #[serde(default)]
    forbid: Vec<Forbid>,
    #[serde(default)]
    link: Vec<Link>,
    #[serde(default)]
    agree: Vec<Agree>,
    #[serde(default)]
    ratchet: Vec<Ratchet>,
    #[serde(default)]
    require: Vec<Require>,
    #[serde(default)]
    mention: Vec<Mention>,
    /// Links to other sites are counted and not kept.
    #[serde(skip)]
    only_count_links: bool,
}

/// Text that must not appear, or without a `pattern`, files that must not be there, outside the listed exceptions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forbid {
    id: String,
    why: String,
    files: Vec<String>,
    /// Without it, each of `files` is a problem, whatever is in it.
    pattern: Option<String>,
    /// Match only this line of each file. Only 1 can be asked for: a shebang, say.
    line: Option<usize>,
    /// A line that also matches this is fine.
    unless: Option<String>,
    /// A line is also fine when it or the line above matches this: a reason in a comment. With `tokens`, only comments count.
    excuse: Option<String>,
    /// Match the file's tokens instead of its lines.
    tokens: Option<Lexer>,
    /// Match only the lines inside a Markdown file's fenced code blocks in these languages; `*` is any block.
    code: Option<Vec<String>>,
    /// Parts of a Rust file that don't count.
    #[serde(default)]
    skip: Vec<Skip>,
    #[serde(default)]
    allow: Vec<Allow>,
    /// Each `allow` entry is one crate that may use what the pattern forbids, and sets these lints.
    boundary: Option<Boundary>,
    /// Let old text stay, and forbid only more of it in the files a change touches.
    may: Option<Growth>,
}

/// How much forbidden text a change may leave.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum Growth {
    /// No more than the files it touches had before.
    NotGrow,
}

/// What a boundary crate must set in its manifest.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Boundary {
    /// `tool::lint` for each lint the crate must deny or forbid.
    lints: Vec<String>,
}

/// A relative link in Markdown that must resolve.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    id: String,
    why: String,
    files: Vec<String>,
    /// Take mdBook's `## Title {#id}`, or `MkDocs`' `## Title {: #id }`, as the heading's anchor `#id`. GitHub renders
    /// neither, so it is off by default.
    #[serde(default)]
    heading_ids: bool,
    /// Also check links in HTML, in Markdown or in an HTML file.
    #[serde(default)]
    html: bool,
    /// Also check links to other sites.
    external: Option<External>,
    /// Files whose links something else resolves, such as a site generator with roots of its own.
    #[serde(default)]
    allow: Vec<Allow>,
}

/// How to read a file as tokens.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Lexer {
    Rust,
}

/// A part of a Rust file that a `forbid` leaves out.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Skip {
    Comments,
    /// The items under `#[cfg(test)]`, written just so.
    Tests,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct Allow {
    pub(crate) files: String,
    pub(crate) why: String,
}

/// One value written in several places that must be the same in all of them, or values in one place that must each
/// be among those in the others, or places that must all have the same values.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agree {
    id: String,
    why: String,
    #[serde(default)]
    each: Each,
    at: Vec<Place>,
    /// No place may have a value twice. Not with `each = "same"`, where every value is the same one.
    #[serde(default)]
    once: bool,
    /// Values that may be missing: with `each = "in"` those of the first place from the others, with `each = "set"` those
    /// of any place from any other.
    #[serde(default)]
    allow: Vec<AllowValue>,
}

/// How the values of an `agree` relate.
#[derive(Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Each {
    /// Every value is the first one.
    #[default]
    Same,
    /// Every value of the first place is among the values of the rest.
    In,
    /// Every place has the values of all the others, in any order.
    Set,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Place {
    /// A file, or a glob: then the values are those of every file it matches.
    file: String,
    /// The first group is the value. Without it, the value is the whole file, in every place of the rule.
    pattern: Option<String>,
    /// Read from the line after the first one this matches.
    after: Option<String>,
    /// Stop at the first line this matches, after `after`.
    until: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowValue {
    value: String,
    why: String,
}

/// A file that every matching folder has, in it or in a folder above it; or lines that every matching file holds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Require {
    id: String,
    why: String,
    /// Globs of the folders to check. A folder counts when it holds a file itself. Not with `files`.
    #[serde(default)]
    dirs: Vec<String>,
    /// The name of the file each of `dirs` must have.
    file: Option<String>,
    /// Globs of the files to check, in place of `dirs` and `file`. Needs `pattern`.
    #[serde(default)]
    files: Vec<String>,
    /// The file must hold a line that matches this, or for each of several, one that matches it.
    pattern: Option<Strings>,
    /// A file is also fine when a line of it matches this: a reason in a comment. With `tokens`, only comments count.
    excuse: Option<String>,
    /// Match the file's tokens instead of its lines.
    tokens: Option<Lexer>,
    /// A folder above also counts, up to and including the nearest one with one of these names.
    #[serde(default)]
    up_to: Vec<String>,
    #[serde(default)]
    allow: Vec<AllowRequire>,
}

/// An exception to a `require`: `dirs` or `files`, whichever the rule has.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowRequire {
    dirs: Option<String>,
    files: Option<String>,
    why: String,
}

impl AllowRequire {
    fn glob(&self) -> &str {
        self.dirs.as_deref().or(self.files.as_deref()).unwrap_or_default()
    }
}

/// Files that a document must name, and names in it that must be files.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mention {
    id: String,
    why: String,
    files: Vec<String>,
    /// The document that names a file. `{crate}` is the part of the file's path up to the glob's first wildcard.
    #[serde(rename = "in")]
    doc: String,
    /// How the document names a file: the one group is its path, relative to `from`. Each must be a file or folder,
    /// unless `exist` says which must.
    #[serde(rename = "as")]
    name: String,
    /// The folder names are relative to; the document's folder if not given. May use `{crate}`.
    from: Option<String>,
    /// The names that must be files or folders, if not every name: prose may name a file in a word that is no path.
    exist: Option<Exist>,
    /// A file whose name is a folder's with one of these after it is part of that folder: `foo.rs` beside `foo/`.
    #[serde(default)]
    suffixes: Vec<String>,
    #[serde(default)]
    allow: Vec<Allow>,
}

/// Names in a document that must be files or folders.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exist {
    /// The one group is a name.
    #[serde(rename = "as")]
    name: String,
    /// The folders a name may be in, tried in turn; the rule's `from` if not given. May use `{crate}`.
    from: Option<Strings>,
}

/// One string, or several.
#[derive(Deserialize)]
#[serde(untagged)]
enum Strings {
    One(String),
    Many(Vec<String>),
}

impl Strings {
    fn list(&self) -> &[String] {
        match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(many) => many,
        }
    }
}

/// A number that may only move one way since the base commit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ratchet {
    id: String,
    why: String,
    file: String,
    /// The one group is the number.
    pattern: String,
    may: Way,
    #[serde(default)]
    allow: Vec<Move>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Way {
    Rise,
    Fall,
}

/// One move, from exactly this number to exactly that one, that is let through.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    from: f64,
    to: f64,
    why: String,
}

/// Reads a file by its path relative to the repository. Rules read through this, so a caller can serve files from anywhere.
///
/// It reads a real file, never a symlink: [`Rules::check`] follows those itself, through the [`Tree`].
/// A file that isn't there is an `Err`, never `Ok("")`. Some rules (`agree`) read files by name that are not in `paths`,
/// so the reader must serve any path of the repository, not only the scoped ones.
pub type Read<'a> = dyn FnMut(&str) -> anyhow::Result<String> + 'a;

/// The commit to compare with. The reader gives `None` for a file that isn't there.
pub struct Base<'a> {
    /// As the user named it, for messages.
    pub rev: &'a str,
    /// Reads a file at the base: its text, or `None` if the base doesn't have it.
    pub read: &'a mut (dyn FnMut(&str) -> anyhow::Result<Option<String>> + 'a),
    /// What changed since, for `forbid` rules with `may = "not-grow"`. It is asked at most once.
    pub changes: &'a mut Changes<'a>,
}

/// Gives the files that differ from the base, of those whose path the function it is given wants.
///
/// That is every path whose file was added, edited, replaced or deleted, new files git doesn't track yet among them. A
/// renamed file is two: its old path and its new one. A file left out is not checked, so a caller that can't tell is an `Err`.
pub type Changes<'a> = dyn FnMut(&dyn Fn(&str) -> bool) -> anyhow::Result<Vec<Change>> + 'a;

/// A file that differs from the base.
pub struct Change {
    /// Its path relative to the repository.
    pub path: String,
    /// Its text at the base, or `None` if the base has no regular file there.
    pub was: Option<String>,
}

/// A rule's id, and how many lines each file has that its pattern finds: the most first.
pub type Count<'a> = (&'a str, Vec<(&'a str, usize)>);

/// Which files some rules look at, so that nobody lists or stats the rest of the repository.
#[derive(Default)]
pub struct Scope {
    /// Every file in scope is one of these or below one. An empty path is the whole repository.
    pub under: Vec<String>,
    /// A rule needs to know every file, to resolve the targets of links.
    all: bool,
    globs: Vec<Globs>,
    files: Vec<String>,
    /// Folders whose own files are in scope.
    dirs: Vec<Globs>,
    /// Names of files in scope wherever they are.
    names: Vec<String>,
}

impl Scope {
    /// Whether the rules in scope look at `path`.
    pub fn has(&self, path: &str) -> bool {
        let (dir, name) = split(path);
        self.all
            || self.globs.iter().any(|g| g.is_match(path))
            || self.files.iter().any(|f| f == path)
            || self.dirs.iter().any(|g| g.is_match(dir))
            || self.names.iter().any(|n| n == name)
    }
}

/// What a check found. Notes aren't problems: they say what was not compared.
///
/// Of very many problems or notes only the first are here, and how many more there are. A broken rule always has a problem
/// here or is counted, and with none at all in `problems`, none was left out.
#[derive(Default)]
#[non_exhaustive]
pub struct Checked {
    /// The rules that are broken.
    pub problems: Vec<Problem>,
    /// How many more problems there are, which were not kept.
    pub problems_left_out: usize,
    /// What was not compared.
    pub notes: Vec<String>,
    /// How many more notes there are, which were not kept.
    pub notes_left_out: usize,
    /// The links to other sites, of each rule that checks them. They were not visited: that takes a network.
    pub sites: Vec<sites::Sites>,
}

impl Checked {
    /// Takes the broken links that visiting one of the [`sites`](Self::sites) found, as far as there is room.
    pub fn add(&mut self, visited: sites::Visited) {
        self.add_within(Limits::USUAL, visited);
    }

    fn add_within(&mut self, limits: Limits, visited: sites::Visited) {
        let mut kept = Kept::after(std::mem::take(&mut self.problems), self.problems_left_out, limits);
        for problem in visited.problems {
            kept.offer(|| problem);
        }
        (self.problems, self.problems_left_out) = (kept.lines, kept.left_out + visited.problems_left_out);
    }

    /// Adds a note after the others, if there is room.
    pub fn note(&mut self, text: &str) {
        let mut kept = Kept::after(std::mem::take(&mut self.notes), self.notes_left_out, Limits::USUAL);
        kept.note(format_args!("{text}"));
        (self.notes, self.notes_left_out) = (kept.lines, kept.left_out);
    }

    /// Puts notes before the others, as far as there is room for all of them.
    pub fn notes_before(&mut self, texts: impl IntoIterator<Item = String>) {
        self.notes_before_within(Limits::USUAL, texts);
    }

    fn notes_before_within(&mut self, limits: Limits, texts: impl IntoIterator<Item = String>) {
        let mut kept = Kept::new(limits);
        for text in texts.into_iter().chain(std::mem::take(&mut self.notes)) {
            kept.offer(|| text);
        }
        (self.notes, self.notes_left_out) = (kept.lines, kept.left_out + self.notes_left_out);
    }
}

/// What the rules checked so far found.
struct Out {
    problems: Problems,
    notes: Kept<String>,
    sites: Vec<sites::Sites>,
    /// Room for the links of all `sites` together, or none if they are only counted.
    links: Option<Budget>,
}

/// The base, or the error every rule that compares with it gives when there is none.
fn need<'a, 'b>(base: &'a mut Option<Base<'b>>) -> anyhow::Result<&'a mut Base<'b>> {
    base.as_mut().context("needs a base revision to compare with (`--base <rev>` on the command line)")
}

impl Rules {
    /// Parses the text of a rules file. Fails on an unknown key, a duplicate id or a path that leaves the folder.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let rules: Self = config::parse(text)?;
        let mut ids: Vec<&str> = rules.list().map(|(id, _)| id).collect();
        ensure!(!ids.is_empty(), "no rules");
        ids.sort_unstable();
        if let Some([id, _]) = ids.windows(2).find(|w| w[0] == w[1]) {
            bail!("two rules are called `{id}`");
        }
        let files = rules.forbid.iter().flat_map(|r| r.files.iter().map(|f| (&r.id, f)));
        let links = rules.link.iter().flat_map(|r| r.files.iter().map(|f| (&r.id, f)));
        let required = rules.require.iter().flat_map(|r| {
            let allow = r.allow.iter().flat_map(|a| a.dirs.iter().chain(&a.files));
            r.dirs.iter().chain(&r.files).chain(allow).map(|g| (&r.id, g))
        });
        let named = rules.mention.iter().flat_map(|r| r.files.iter().chain([&r.doc]).chain(r.from()).map(|f| (&r.id, f)));
        for (id, file) in files.chain(links).chain(required).chain(named).chain(rules.ratchet.iter().map(|r| (&r.id, &r.file))) {
            let path = file.strip_prefix('!').unwrap_or(file);
            ensure!(!path.split('/').any(|part| part == ".."), "{id}: `{file}` leads out of the folder being checked");
        }
        for (id, key, globs) in rules.lists() {
            ensure!(!globs.iter().any(|g| g == "!"), "{id}: `!` in `{key}` needs a glob after it");
            ensure!(globs.is_empty() || included(globs).next().is_some(), "{id}: `{key}` only leaves out, so it names nothing to check");
        }
        if let Some(r) = rules.forbid.iter().find(|r| r.tokens.is_some() && r.unless.is_some()) {
            bail!("{}: `unless` excuses a line, and with `tokens` there are no lines (`excuse` reads the comments)", r.id);
        }
        if let Some(r) = rules.forbid.iter().find(|r| r.tokens.is_some() && r.skip.contains(&Skip::Comments)) {
            bail!("{}: `tokens` has no comments, so `skip` can't leave them out", r.id);
        }
        for r in &rules.forbid {
            r.config().with_context(|| format!("rule `{}`", r.id))?;
            ensure!(r.may.is_none() || r.boundary.is_none(), "{}: `boundary` says who may use it, so it can't have `may`", r.id);
            ensure!(r.excuse.is_none() || r.boundary.is_none(), "{}: `boundary` says who may use it, so it can't have `excuse`", r.id);
            r.code_config().with_context(|| format!("rule `{}`", r.id))?;
            r.boundary_config().with_context(|| format!("rule `{}`", r.id))?;
        }
        for r in &rules.link {
            r.external.as_ref().map_or(Ok(()), External::config).with_context(|| format!("rule `{}`", r.id))?;
        }
        for a in &rules.agree {
            ensure!(!a.at.is_empty(), "{}: needs a place to look in", a.id);
            for place in &a.at {
                place.config().with_context(|| format!("rule `{}`", a.id))?;
            }
            if a.whole() {
                ensure!(a.each == Each::Same, "{}: a place without `pattern` is a whole file, which needs `each = \"same\"`", a.id);
                ensure!(
                    a.at.iter().all(|p| p.pattern.is_none()),
                    "{}: a whole file is no value of a `pattern`: give every place one, or none",
                    a.id
                );
            }
            match a.each {
                Each::Same => {
                    ensure!(a.allow.is_empty(), "{}: `allow` excuses a value only with `each = \"in\"` or `each = \"set\"`", a.id);
                    ensure!(!a.once, "{}: `once` needs `each = \"in\"` or `each = \"set\"`: without, every value is the same one", a.id);
                }
                Each::In => ensure!(a.at.len() > 1, "{}: `each = \"in\"` needs a place to look in and one to look for it", a.id),
                Each::Set => ensure!(a.at.len() > 1, "{}: `each = \"set\"` needs two places to compare", a.id),
            }
        }
        for r in &rules.require {
            r.config().with_context(|| format!("rule `{}`", r.id))?;
        }
        for r in &rules.mention {
            r.config().with_context(|| format!("rule `{}`", r.id))?;
        }
        Ok(rules)
    }

    /// The lists of globs that may leave some out: the rule's id, the key and the globs.
    fn lists(&self) -> impl Iterator<Item = (&str, &'static str, &[String])> {
        let forbid = self.forbid.iter().map(|r| (r.id.as_str(), "files", r.files.as_slice()));
        let link = self.link.iter().map(|r| (r.id.as_str(), "files", r.files.as_slice()));
        let require = self.require.iter().map(|r| {
            let (key, globs) = r.looks_at();
            (r.id.as_str(), key, globs)
        });
        let mention = self.mention.iter().map(|r| (r.id.as_str(), "files", r.files.as_slice()));
        forbid.chain(link).chain(require).chain(mention)
    }

    /// Every rule's id and reason.
    pub fn list(&self) -> impl Iterator<Item = (&str, &str)> {
        let forbid = self.forbid.iter().map(|r| (r.id.as_str(), r.why.as_str()));
        let link = self.link.iter().map(|r| (r.id.as_str(), r.why.as_str()));
        let agree = self.agree.iter().map(|r| (r.id.as_str(), r.why.as_str()));
        let ratchet = self.ratchet.iter().map(|r| (r.id.as_str(), r.why.as_str()));
        let require = self.require.iter().map(|r| (r.id.as_str(), r.why.as_str()));
        let mention = self.mention.iter().map(|r| (r.id.as_str(), r.why.as_str()));
        forbid.chain(link).chain(agree).chain(ratchet).chain(require).chain(mention)
    }

    /// The ids of the rules [`counts`](Self::counts) counts for: each `forbid` with `may = "not-grow"`.
    pub fn counted(&self) -> impl Iterator<Item = &str> {
        self.forbid.iter().filter(|r| r.may.is_some()).map(|r| r.id.as_str())
    }

    /// Makes [`check`](Self::check) count the links to other sites and not keep them, for a caller that won't fetch them:
    /// each of [`Checked::sites`] then has its count, and visiting it is an error.
    pub fn only_count_links(&mut self) {
        self.only_count_links = true;
    }

    /// How many lines each file has now that a [`counted`](Self::counted) rule finds, for every such rule. The arguments are
    /// those of [`check`](Self::check), with `paths` in the scope of those rules. Too many numbers in all are an error.
    pub fn counts<'a>(&'a self, paths: &'a [String], tree: &Tree<'_>, read: &mut Read<'_>) -> anyhow::Result<Vec<Count<'a>>> {
        self.counts_within(Limits::USUAL, paths, tree, read)
    }

    fn counts_within<'a>(
        &'a self,
        limits: Limits,
        paths: &'a [String],
        tree: &Tree<'_>,
        read: &mut Read<'_>,
    ) -> anyhow::Result<Vec<Count<'a>>> {
        let mut left = limits.counts;
        let mut all = Vec::new();
        for r in self.forbid.iter().filter(|r| r.may.is_some()) {
            let counts = r.count(paths, tree, read, left).with_context(|| format!("rule `{}`", r.id))?;
            let counts = counts.with_context(|| format!("rule `{}`: more than {} counts of a file, for all rules", r.id, limits.counts))?;
            left -= counts.len();
            all.push((r.id.as_str(), counts));
        }
        Ok(all)
    }

    /// The files the rules named in `only` (all of them if empty) ask git about.
    pub fn scope(&self, only: &[String]) -> anyhow::Result<Scope> {
        let on = |id: &String| only.is_empty() || only.contains(id);
        let mut scope = Scope::default();
        for r in self.forbid.iter().filter(|r| on(&r.id)) {
            scope.globs.push(Globs::new(&r.files).with_context(|| format!("rule `{}`", r.id))?);
            scope.under.extend(included(&r.files).map(folder));
        }
        // A link may point anywhere, so a link rule needs every file's name, not only the Markdown ones'.
        for r in self.link.iter().filter(|r| on(&r.id)) {
            scope.globs.push(Globs::new(&r.files).with_context(|| format!("rule `{}`", r.id))?);
            scope.all = true;
            scope.under.push(String::new());
        }
        // `agree` reads a file by its name, so it asks only about globs.
        for r in self.agree.iter().filter(|r| on(&r.id)) {
            for place in r.at.iter().filter(|p| p.is_glob()) {
                scope.globs.push(place.glob().with_context(|| format!("rule `{}`", r.id))?);
                scope.files.push(place.file.clone());
                scope.under.push(folder(&place.file));
            }
        }
        for r in self.ratchet.iter().filter(|r| on(&r.id)) {
            scope.files.push(r.file.clone());
            scope.under.push(r.file.clone());
        }
        // The files themselves; or the folders' own files, and the required file in the folders above them.
        for r in self.require.iter().filter(|r| on(&r.id)) {
            let Some(file) = &r.file else {
                scope.globs.push(Globs::new(&r.files).with_context(|| format!("rule `{}`", r.id))?);
                scope.under.extend(included(&r.files).map(folder));
                continue;
            };
            scope.dirs.push(Globs::new(&r.dirs).with_context(|| format!("rule `{}`", r.id))?);
            scope.names.push(file.clone());
            for glob in included(&r.dirs) {
                // A folder above, up to a root the glob names, may hold the file.
                let folder = folder(glob);
                let parts: Vec<&str> = folder.split('/').collect();
                let root = parts.iter().position(|part| r.up_to.iter().any(|u| u == part)).map_or(parts.len(), |i| i + 1);
                scope.under.push(parts[..root].join("/"));
            }
        }
        // A name may be any file, as a link's target may.
        for r in self.mention.iter().filter(|r| on(&r.id)) {
            scope.globs.push(Globs::new(&r.files).with_context(|| format!("rule `{}`", r.id))?);
            scope.all = true;
            scope.under.push(String::new());
        }
        Ok(scope)
    }

    /// Checks the rules named in `only` (all of them if empty) and returns what they found.
    ///
    /// `paths` are the files in their [`scope`](Self::scope), a symlink to a file among them; `tree` is what git lists, to follow
    /// symlinks and to resolve links. `read` gives a file's text, from disk or anywhere else.
    /// A rule about change (`ratchet`, or `forbid` with `may`) needs `base`; without one it is an error. `read` must serve any repository path
    /// (see [`Read`]); a ratchet's file must also be in `paths`, which is the list of files git tracks for a command line caller.
    pub fn check(
        &self,
        only: &[String],
        paths: &[String],
        tree: &Tree<'_>,
        read: &mut Read<'_>,
        base: Option<Base<'_>>,
    ) -> anyhow::Result<Checked> {
        self.check_within(Limits::USUAL, only, paths, tree, read, base)
    }

    fn check_within(
        &self,
        limits: Limits,
        only: &[String],
        paths: &[String],
        tree: &Tree<'_>,
        read: &mut Read<'_>,
        mut base: Option<Base<'_>>,
    ) -> anyhow::Result<Checked> {
        // The caller reads real files; a symlink is followed here, so that nothing outside the repository is read.
        let mut linked = 0_usize;
        let mut through = |path: &str| -> anyhow::Result<String> {
            let file = tree.file(path)?;
            let text = read(&file)?;
            if file != path {
                linked = linked.saturating_add(text.len());
                let most = limits.linked_bytes;
                ensure!(linked <= most, "{path}: the symlinks that the rules read lead to more than {most} bytes in all");
            }
            Ok(text)
        };
        let read: &mut Read<'_> = &mut through;
        let on = |id: &String| only.is_empty() || only.contains(id);
        let links = (!self.only_count_links).then(|| Budget::new(limits.links, limits.link_bytes));
        let mut out = Out { problems: Problems::new(limits), notes: Kept::new(limits), sites: Vec::new(), links };
        for (id, key, globs) in self.lists().filter(|(id, ..)| only.is_empty() || only.iter().any(|o| o == id)) {
            let dirs = key == "dirs";
            let what = if dirs { "folder that holds a file" } else { "file" };
            for glob in idle(globs, dirs, tree).with_context(|| format!("rule `{id}`"))? {
                out.notes.note(format_args!("[{id}] `{glob}` leaves out nothing: it matches no {what} where the rule looks"));
            }
        }
        for r in self.forbid.iter().filter(|r| on(&r.id)) {
            out.problems.rule(&r.id, &r.why);
            if r.pattern.is_none() {
                r.check_files(paths, tree, &mut out).with_context(|| format!("rule `{}`", r.id))?;
            } else if r.may.is_none() {
                r.check(paths, read, &mut out).with_context(|| format!("rule `{}`", r.id))?;
            }
        }
        let growing: Vec<&Forbid> = self.forbid.iter().filter(|r| r.may.is_some() && on(&r.id)).collect();
        if let Some(first) = growing.first() {
            let base = need(&mut base).with_context(|| format!("rule `{}`", first.id))?;
            // One by one: what one rule leaves out, another may look at.
            let files = growing.iter().map(|r| Globs::new(&r.files)).collect::<anyhow::Result<Vec<_>>>()?;
            let changes = (base.changes)(&|path| files.iter().any(|g| g.is_match(path)))
                .with_context(|| format!("what changed since {}", base.rev))?;
            let now: HashSet<&str> = paths.iter().map(String::as_str).collect();
            for r in growing {
                out.problems.rule(&r.id, &r.why);
                r.check_growth(paths, &now, &changes, base.rev, tree, read, &mut out).with_context(|| format!("rule `{}`", r.id))?;
            }
        }
        for r in self.link.iter().filter(|r| on(&r.id)) {
            out.problems.rule(&r.id, &r.why);
            r.check(limits, paths, tree, read, &mut out).with_context(|| format!("rule `{}`", r.id))?;
        }
        for r in self.agree.iter().filter(|r| on(&r.id)) {
            out.problems.rule(&r.id, &r.why);
            r.check(limits, paths, read, &mut out).with_context(|| format!("rule `{}`", r.id))?;
        }
        for r in self.ratchet.iter().filter(|r| on(&r.id)) {
            out.problems.rule(&r.id, &r.why);
            let base = need(&mut base).with_context(|| format!("rule `{}`", r.id))?;
            // The base is read from git, so the file must be one git lists: not ignored, not a symlink.
            ensure!(
                paths.contains(&r.file) && !tree.is_symlink(&r.file)?,
                "rule `{}`: {} is not a file git tracks or would add (symlinks and ignored files don't count)",
                r.id,
                r.file
            );
            r.check(read, base, &mut out).with_context(|| format!("rule `{}`", r.id))?;
        }
        for r in self.require.iter().filter(|r| on(&r.id)) {
            out.problems.rule(&r.id, &r.why);
            let files = r.files(paths, tree, &mut out.problems).with_context(|| format!("rule `{}`", r.id))?;
            r.check(&files, read, &mut out).with_context(|| format!("rule `{}`", r.id))?;
        }
        for r in self.mention.iter().filter(|r| on(&r.id)) {
            out.problems.rule(&r.id, &r.why);
            let files = Globs::new(&r.files).and_then(|g| real_files(paths, tree, |p| g.is_match(p), &mut out.problems));
            let files = files.with_context(|| format!("rule `{}`", r.id))?;
            r.check(&files, tree, read, &mut out.problems).with_context(|| format!("rule `{}`", r.id))?;
        }
        let Out { problems: Problems { kept: problems, .. }, notes, sites, .. } = out;
        Ok(Checked {
            problems: problems.lines,
            problems_left_out: problems.left_out,
            notes: notes.lines,
            notes_left_out: notes.left_out,
            sites,
        })
    }
}

/// The files among `paths` for a rule that asks which files there are. Of those it `names`, a symlink counts only where it leads to
/// a file, and one that doesn't is a problem of the rule, said once. One that can't be judged (it leaves the repository)
/// is an error.
fn real_files(paths: &[String], tree: &Tree<'_>, names: impl Fn(&str) -> bool, problems: &mut Problems) -> anyhow::Result<Vec<String>> {
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        match if names(path) && tree.is_symlink(path)? { tree.why_not_file(path)? } else { None } {
            None => files.push(path.clone()),
            Some(why) => problems.says(format_args!("{path}"), format_args!("{why}")),
        }
    }
    Ok(files)
}

/// Said when `code` would pass forever, as a misspelled language does.
const NO_BLOCK: &str = "no file has a fenced code block in a language `code` names";

/// Finds what a `forbid` forbids in a file's text.
struct Finder {
    pattern: Regex,
    /// The last line it looks at, if not the file's last.
    line: Option<usize>,
    unless: Option<Regex>,
    excuse: Option<Regex>,
    tokens: Option<Lexer>,
    code: Option<Vec<String>>,
    skip: Vec<Skip>,
}

/// What a [`Finder`] found in one file.
#[derive(Default)]
struct Sites {
    /// The lines with forbidden text that nothing excuses.
    lines: Vec<usize>,
    /// How many lines `excuse` let through.
    excused: usize,
    /// Whether the pattern matched at all, excused lines too.
    found: bool,
    /// Whether there was anything to match: with `code`, a block in one of its languages.
    looked: bool,
}

impl Finder {
    fn sites(&self, path: &str, text: &str) -> anyhow::Result<Sites> {
        let mut sites = Sites { looked: true, ..Sites::default() };
        let blocks = self.code.as_ref().map(|languages| {
            // Another format's text could have no block, and pass without a word.
            let is_md = std::path::Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
            ensure!(is_md, "`code` reads Markdown, and {path} is not a `.md` file");
            Ok(blocks::fenced(text, languages))
        });
        let mut code = match blocks.transpose()? {
            Some(Blocks { any, lines }) => {
                sites.looked = any;
                Some(lines.into_iter().peekable())
            }
            None => None,
        };
        // `excuse` reads the file as it is: a reason is often in what `skip` leaves out, or above a block's first line.
        let whole = text;
        let text = &*if self.skip.is_empty() {
            Cow::Borrowed(text)
        } else {
            // Another language's text could read as a comment, and be left out without a word.
            ensure!(
                std::path::Path::new(path).extension().is_some_and(|ext| ext == "rs"),
                "`skip` reads Rust, and {path} is not a `.rs` file"
            );
            let on = |part| self.skip.contains(&part);
            let left = tokens::without(text, on(Skip::Comments), on(Skip::Tests));
            Cow::Owned(left.with_context(|| format!("reading {path} as Rust tokens"))?)
        };
        match self.tokens {
            None => {
                let mut above = None;
                for ((n, raw), as_is) in (1..).zip(text.lines()).zip(whole.lines()).take(self.line.unwrap_or(usize::MAX)) {
                    let above = above.replace((n, as_is));
                    let inside;
                    let raw = match &mut code {
                        None => raw,
                        Some(code) => match code.next_if(|(line, _)| *line == n) {
                            Some((_, line)) => {
                                inside = line;
                                &*inside
                            }
                            None => continue,
                        },
                    };
                    if !on_line(&self.pattern, n, raw) {
                        continue;
                    }
                    sites.found = true;
                    if self.unless.as_ref().is_some_and(|u| on_line(u, n, raw)) {
                        continue;
                    }
                    let near = [Some((n, as_is)), above];
                    if self.excuse.as_ref().is_some_and(|e| near.into_iter().flatten().any(|(n, raw)| on_line(e, n, raw))) {
                        sites.excused += 1;
                    } else {
                        sites.lines.push(n);
                    }
                }
            }
            Some(Lexer::Rust) => {
                let tokens = Tokens::rust(text).with_context(|| format!("reading {path} as Rust tokens"))?;
                let mut lines: Vec<usize> = self.pattern.find_iter(&tokens.text).map(|m| tokens.line(m.start())).collect();
                lines.dedup();
                sites.found = !lines.is_empty();
                if let Some(excuse) = &self.excuse {
                    let all = lines.len();
                    let left;
                    let tokens = if self.skip.is_empty() {
                        &tokens
                    } else {
                        left = Tokens::rust(whole).with_context(|| format!("reading {path} as Rust tokens"))?;
                        &left
                    };
                    // Lines count from 1, so there is one before each, if only line 0, which has no comment.
                    lines.retain(|&n| !tokens.comments_on(n - 1).chain(tokens.comments_on(n)).any(|c| excuse.is_match(c)));
                    sites.excused = all - lines.len();
                }
                sites.lines = lines;
            }
        }
        Ok(sites)
    }
}

/// Whether `p` matches line `n`. Line 1 also as it is in the file: a rule may forbid the byte-order mark itself.
fn on_line(p: &Regex, n: usize, raw: &str) -> bool {
    let line = if n == 1 { raw.strip_prefix(BOM).unwrap_or(raw) } else { raw };
    p.is_match(line) || (line.len() < raw.len() && p.is_match(raw))
}

impl Forbid {
    /// What `line` and a missing `pattern` can't be used with, checked once when the rules are read.
    fn config(&self) -> anyhow::Result<()> {
        if let Some(line) = self.line {
            ensure!(line == 1, "`line` can only be 1, the first line");
            ensure!(self.tokens.is_none(), "with `tokens` there are no lines, so it can't have `line`");
            ensure!(self.boundary.is_none(), "a boundary rule reads whole files, so it can't have `line`");
            ensure!(self.code.is_none(), "a file's first line is never inside a code block, so `code` can't have `line`");
        }
        if self.pattern.is_none() {
            let keys = [
                ("line", self.line.is_some()),
                ("unless", self.unless.is_some()),
                ("excuse", self.excuse.is_some()),
                ("tokens", self.tokens.is_some()),
                ("code", self.code.is_some()),
                ("skip", !self.skip.is_empty()),
                ("boundary", self.boundary.is_some()),
                ("may", self.may.is_some()),
            ];
            if let Some((key, _)) = keys.iter().find(|(_, set)| *set) {
                bail!("without `pattern`, each file is a problem and none is read, so it can't have `{key}`");
            }
        }
        Ok(())
    }

    /// The pattern of a rule that reads files.
    fn pattern(&self) -> anyhow::Result<Regex> {
        Ok(Regex::new(self.pattern.as_deref().context("needs a `pattern`")?)?)
    }

    fn finder(&self) -> anyhow::Result<Finder> {
        let unless = self.unless.as_deref().map(Regex::new).transpose()?;
        let excuse = self.excuse.as_deref().map(Regex::new).transpose()?;
        // An empty pattern, say: it would excuse every line.
        ensure!(!unless.as_ref().is_some_and(|u| u.is_match("")), "`unless` matches an empty line");
        ensure!(!excuse.as_ref().is_some_and(|e| e.is_match("")), "`excuse` matches an empty line");
        Ok(Finder {
            pattern: self.pattern()?,
            line: self.line,
            unless,
            excuse,
            tokens: self.tokens,
            skip: self.skip.clone(),
            code: self.code.clone(),
        })
    }

    /// What `code` must be, checked once when the rules are read.
    fn code_config(&self) -> anyhow::Result<()> {
        let Some(code) = &self.code else { return Ok(()) };
        ensure!(!code.is_empty(), "`code` needs a language, or `*` for any block");
        if let Some(bad) = code.iter().find(|name| !blocks::is_language(name)) {
            bail!("`{bad}` in `code` is no language: a block's is the first word after its fence");
        }
        ensure!(self.tokens.is_none(), "`code` reads Markdown and `tokens` reads Rust, so they can't be used together");
        ensure!(self.skip.is_empty(), "`code` reads Markdown and `skip` reads Rust, so they can't be used together");
        ensure!(self.boundary.is_none(), "a boundary rule reads Cargo.toml, so it can't use `code`");
        Ok(())
    }

    /// Says how many sites `excuse` let through, so that they stay visible.
    fn note_excused(&self, excused: usize, place: &str, out: &mut Out) {
        if excused > 0 {
            out.notes.note(format_args!("[{}] `excuse` let {excused} line(s) through{place}", self.id));
        }
    }

    /// With `may = "not-grow"`: the files a change touches have, together, no more forbidden lines than they had. `now` is
    /// `paths` as a set. Only the changed files are read, and those `allow` names, to tell whether an entry is still needed.
    #[expect(clippy::too_many_arguments, reason = "what a rule can read, and the change")]
    fn check_growth(
        &self,
        paths: &[String],
        now: &HashSet<&str>,
        changes: &[Change],
        rev: &str,
        tree: &Tree<'_>,
        read: &mut Read<'_>,
        out: &mut Out,
    ) -> anyhow::Result<()> {
        let files = Globs::new(&self.files)?;
        let allow = globs(self.allow.iter().map(|a| &a.files))?;
        let finder = self.finder()?;
        // A rule that looks at nothing would pass forever.
        ensure!(paths.iter().any(|p| files.is_match(p)), "`files` matches no file");
        let (mut before, mut after, mut excused) = (0, 0, 0);
        let mut compared = false;
        let mut sites = Vec::new();
        for change in changes.iter().filter(|c| files.is_match(&c.path) && !allow.is_match(&c.path)) {
            let path = change.path.as_str();
            let was = match &change.was {
                Some(text) => {
                    let was = finder.sites(path, text).with_context(|| format!("{path} at {rev}"))?;
                    compared |= was.looked;
                    was.lines.len()
                }
                None => 0,
            };
            before += was;
            let is_link = now.contains(path) && tree.is_symlink(path)?;
            if is_link {
                // Its text is another file's, which has its own count.
                out.notes.note(format_args!("[{}] {path} is a symlink, so nothing in it was counted", self.id));
            }
            if is_link || !now.contains(path) {
                continue;
            }
            let Sites { lines, excused: here, looked, .. } = finder.sites(path, &read(path)?)?;
            compared |= looked;
            excused += here;
            after += lines.len();
            if lines.len() > was {
                sites.push((path, lines));
            }
        }
        if !compared {
            out.notes.note(format_args!("[{}] no file it counts in changed since {rev}, nothing was compared", self.id));
        }
        self.note_excused(excused, " in the files that changed", out);
        if after > before {
            for (path, n) in sites.iter().flat_map(|(path, lines)| lines.iter().map(move |n| (path, n))) {
                out.problems.why(format_args!("{path}:{n}"));
            }
            out.problems.says(
                format_args!("since {rev}"),
                format_args!("{before} before, {after} now in the files that changed; a change may not add one"),
            );
        }
        let mut used = vec![false; self.allow.len()];
        for path in paths.iter().filter(|p| files.is_match(p)) {
            let entries = allow.matches(path);
            // Read only for an entry that no file before this one needs.
            if entries.iter().any(|&i| !used[i]) && !finder.sites(path, &read(path)?)?.lines.is_empty() {
                for i in entries {
                    used[i] = true;
                }
            }
        }
        self.unneeded(&used, out);
        Ok(())
    }

    /// The forbidden lines of each file that has some, outside the exceptions: the most first. None if more than `most` have.
    fn count<'p>(
        &self,
        paths: &'p [String],
        tree: &Tree<'_>,
        read: &mut Read<'_>,
        most: usize,
    ) -> anyhow::Result<Option<Vec<(&'p str, usize)>>> {
        let files = Globs::new(&self.files)?;
        let allow = globs(self.allow.iter().map(|a| &a.files))?;
        let finder = self.finder()?;
        let (mut looked, mut read_any, mut blocks) = (false, false, false);
        let mut counts = Vec::new();
        for path in paths.iter().filter(|p| files.is_match(p)) {
            looked = true;
            if allow.is_match(path) || tree.is_symlink(path)? {
                continue;
            }
            let sites = finder.sites(path, &read(path)?)?;
            read_any = true;
            blocks |= sites.looked;
            let n = sites.lines.len();
            if n > 0 {
                if counts.len() == most {
                    return Ok(None);
                }
                counts.push((path.as_str(), n));
            }
        }
        ensure!(looked, "`files` matches no file");
        if read_any && !blocks {
            // The language is spelled right if an excepted file has such a block.
            for path in paths.iter().filter(|p| files.is_match(p) && allow.is_match(p)) {
                blocks = finder.sites(path, &read(&tree.file(path)?)?)?.looked;
                if blocks {
                    break;
                }
            }
            ensure!(blocks, NO_BLOCK);
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        Ok(Some(counts))
    }

    /// Reports the exceptions with nothing to excuse.
    fn unneeded(&self, used: &[bool], out: &mut Out) {
        for (a, _) in self.allow.iter().zip(used).filter(|(_, used)| !**used) {
            out.problems.says(
                format_args!("allow `{}`", a.files),
                format_args!("nothing there needs this exception any more; delete it ({})", a.why),
            );
        }
    }

    /// Without a `pattern`: no file matches, outside the exceptions. No file is read. That none matches is what the rule
    /// asks for, so it is no error; a glob that starts in a folder that isn't there is a note, as it may be a typo.
    fn check_files(&self, paths: &[String], tree: &Tree<'_>, out: &mut Out) -> anyhow::Result<()> {
        let files = Globs::new(&self.files)?;
        let allow = globs(self.allow.iter().map(|a| &a.files))?;
        let mut used = vec![false; self.allow.len()];
        for path in paths.iter().filter(|p| files.is_match(p)) {
            if !excused(&allow, path, &mut used) {
                out.problems.why(format_args!("{path}"));
            }
        }
        for glob in included(&self.files) {
            let folder = folder(glob);
            // One file, or a whole folder: that it is gone is the point, so ask about the folder above.
            let whole = glob.strip_prefix(folder.as_str()).is_some_and(|rest| matches!(rest, "" | "/**"));
            let folder = if whole { split(&folder).0 } else { &folder };
            if matches!(tree.resolve(folder)?, Found::Missing(_) | Found::Long(_)) {
                out.notes.note(format_args!("[{}] `{glob}` can match nothing: there is no folder `{folder}`", self.id));
            }
        }
        self.unneeded(&used, out);
        Ok(())
    }

    fn check(&self, paths: &[String], read: &mut Read<'_>, out: &mut Out) -> anyhow::Result<()> {
        let files = Globs::new(&self.files)?;
        let allow = globs(self.allow.iter().map(|a| &a.files))?;
        let finder = self.finder()?;
        let (mut found, mut excused) = (false, 0);
        let mut used = vec![false; self.allow.len()];
        let (mut looked, mut blocks) = (false, false);
        for path in paths.iter().filter(|p| files.is_match(p)) {
            looked = true;
            let allowed = allow.matches(path);
            let text = read(path)?;
            let sites = finder.sites(path, &text)?;
            found |= sites.found;
            blocks |= sites.looked;
            excused += sites.excused;
            if allowed.is_empty() {
                for n in sites.lines {
                    out.problems.why(format_args!("{path}:{n}"));
                }
            } else if !sites.lines.is_empty() {
                for i in allowed {
                    used[i] = true;
                }
            }
        }
        // A rule that looks at nothing would pass forever.
        ensure!(looked, "`files` matches no file");
        ensure!(blocks, NO_BLOCK);
        self.note_excused(excused, "", out);
        // With `unless`, lines that match are expected, so none at all is worth saying.
        if self.unless.is_some() && !found {
            out.notes.note(format_args!("[{}] `{}` matches nothing, so `unless` was not needed", self.id, finder.pattern));
        }
        match &self.boundary {
            // With a boundary, each entry is a crate and gets its own, more precise, stale report.
            Some(boundary) => self.check_boundary(boundary, paths, read, out)?,
            None => self.unneeded(&used, out),
        }
        Ok(())
    }

    /// What a boundary rule must be, checked once when the rules are read.
    fn boundary_config(&self) -> anyhow::Result<()> {
        let Some(boundary) = &self.boundary else { return Ok(()) };
        ensure!(!boundary.lints.is_empty(), "`boundary` needs at least one lint");
        for lint in &boundary.lints {
            let (tool, name) = lint.split_once("::").with_context(|| format!("`{lint}` is not `tool::lint`"))?;
            ensure!(!tool.is_empty() && !name.is_empty() && !name.contains("::"), "`{lint}` is not `tool::lint`");
        }
        ensure!(self.tokens.is_none(), "a boundary rule reads Cargo.toml, so it can't use `tokens`");
        ensure!(self.skip.is_empty(), "a boundary rule reads Cargo.toml, so it can't use `skip`");
        for need in ["**/*.rs", "**/Cargo.toml"] {
            ensure!(self.files.iter().any(|f| f.as_str() == need), "a boundary rule must read `{need}`");
        }
        if let Some(out) = self.files.iter().find(|f| f.starts_with('!')) {
            bail!("a boundary rule reads every crate, so `files` can't leave out `{out}`");
        }
        let pattern = self.pattern()?;
        ensure!(pattern.is_match("unsafe_code = \"allow\""), "`pattern` must match `unsafe_code`, or a crate could opt in unseen");
        Ok(())
    }

    /// Each allowed crate exists, uses what the rule forbids, and sets the boundary lints.
    fn check_boundary(&self, boundary: &Boundary, paths: &[String], read: &mut Read<'_>, out: &mut Out) -> anyhow::Result<()> {
        let pattern = self.pattern()?;
        for a in &self.allow {
            let dir = a.files.strip_suffix("/**").filter(|d| !d.is_empty() && !d.contains(['*', '?', '[', ']', '{', '}', '\\']));
            let Some(dir) = dir else {
                out.problems.says(
                    format_args!("allow `{}`", a.files),
                    format_args!("a boundary entry is one crate: write it as `<crate directory>/**`"),
                );
                continue;
            };
            let manifest = format!("{dir}/Cargo.toml");
            if !paths.iter().any(|p| p == &manifest) {
                out.problems.says(format_args!("allow `{}`", a.files), format_args!("{manifest} does not exist"));
                continue;
            }
            let doc: toml::Value = config::parse(&read(&manifest)?).with_context(|| format!("reading {manifest}"))?;
            for lint in &boundary.lints {
                let (tool, name) = lint.split_once("::").expect("checked when the rules were read");
                if !sets(&doc, tool, name) {
                    out.problems
                        .says(format_args!("{manifest}"), format_args!("a boundary crate must set {name} = \"deny\" in [lints.{tool}]"));
                }
            }
            // To the rule, the opt-out in the manifest is already a use of the crate, so ask the sources.
            let prefix = format!("{dir}/");
            let mut uses = false;
            let rust = |p: &&String| {
                p.starts_with(&prefix) && std::path::Path::new(p.as_str()).extension().is_some_and(|e| e.eq_ignore_ascii_case("rs"))
            };
            for path in paths.iter().filter(rust) {
                if pattern.is_match(&read(path)?.replace("unsafe_code", "")) {
                    uses = true;
                    break;
                }
            }
            if !uses {
                out.problems.says(
                    format_args!("allow `{}`", a.files),
                    format_args!("allows `{}`, which uses no `unsafe`: delete the entry", a.files),
                );
            }
        }
        Ok(())
    }
}

/// Whether the manifest sets `[lints.<tool>] <name>` to deny or forbid at a level nothing overrides.
fn sets(doc: &toml::Value, tool: &str, name: &str) -> bool {
    let Some(entry) = doc.get("lints").and_then(|lints| lints.get(tool)).and_then(|tool| tool.get(name)) else {
        return false;
    };
    match entry {
        toml::Value::String(level) => matches!(level.as_str(), "deny" | "forbid"),
        // Below 0, a lint group at the default priority would override it.
        toml::Value::Table(table) => {
            table.get("priority").and_then(toml::Value::as_integer).unwrap_or(0) >= 0
                && matches!(table.get("level").and_then(toml::Value::as_str), Some("deny" | "forbid"))
        }
        _ => false,
    }
}

impl Link {
    fn check(&self, limits: Limits, paths: &[String], tree: &Tree<'_>, read: &mut Read<'_>, out: &mut Out) -> anyhow::Result<()> {
        let files = Globs::new(&self.files)?;
        let allow = globs(self.allow.iter().map(|a| &a.files))?;
        let mut used = vec![false; self.allow.len()];
        let mut looked = false;
        let mut external = self.external.as_ref().map(|e| Ok::<_, anyhow::Error>((e, e.picker()?))).transpose()?;
        let mut checker = links::Checker::new(tree, self.heading_ids, self.html);
        for path in paths.iter().filter(|p| files.is_match(p)) {
            looked = true;
            let text = read(path)?;
            if let Some((external, picker)) = &mut external {
                let links = links::external(path, &text, self.html, external.code);
                picker.file(path, links, limits, out.links.as_mut(), &mut out.problems)?;
            }
            let (allowed, mut broken) = (allow.is_match(path), false);
            checker.file(path, &text, read, &mut |line, what| {
                broken = true;
                if !allowed {
                    out.problems.says(format_args!("{path}:{line}"), what);
                }
            })?;
            if broken {
                excused(&allow, path, &mut used);
            }
        }
        ensure!(looked, "`files` matches no file");
        for (a, _) in self.allow.iter().zip(used).filter(|(_, used)| !used) {
            out.problems.says(format_args!("allow `{}`", a.files), format_args!("no link there is broken any more; delete it ({})", a.why));
        }
        if let Some((_, picker)) = external {
            out.sites.push(picker.finish(&self.id, &mut out.problems)?);
        }
        Ok(())
    }
}

impl Agree {
    /// Whether the values are whole files.
    fn whole(&self) -> bool {
        self.at.iter().any(|p| p.pattern.is_none())
    }

    fn check(&self, limits: Limits, paths: &[String], read: &mut Read<'_>, out: &mut Out) -> anyhow::Result<()> {
        if self.whole() {
            return self.identical(paths, read, &mut out.problems);
        }
        let mut budget = Budget::new(limits.values, limits.value_bytes);
        let mut found = Vec::new();
        // What two places read alike is one value: compared with itself, it would agree forever.
        let mut seen = HashSet::new();
        for place in &self.at {
            let files = place.files(paths)?;
            let (mut values, mut without) = (Vec::new(), Vec::new());
            for file in &files {
                let here = place.values(file, read, limits, &mut budget)?;
                if here.is_empty() {
                    without.push(*file);
                }
                if self.each != Each::Same || seen.insert((*file, &place.pattern, &place.after, &place.until)) {
                    values.extend(here);
                }
            }
            let pattern = place.pattern.as_deref().unwrap_or_default();
            ensure!(without.len() < files.len(), "`{pattern}` matches nothing in {}", place.file);
            if let Some(first) = without.first() {
                out.notes.note(format_args!(
                    "[{}] `{pattern}` matches nothing in {} of the {} files of `{}`, {first} the first",
                    self.id,
                    without.len(),
                    files.len(),
                    place.file
                ));
            }
            found.push(values);
        }
        let problems = &mut out.problems;
        if self.once {
            self.repeated(&found, problems);
        }
        match self.each {
            Each::Same => self.same(&found, problems)?,
            Each::In => self.within(&found, problems),
            Each::Set => self.unshared(&found, problems),
        }
        Ok(())
    }

    /// Every file has the text of the first one: another is a problem, once, at the first line that differs.
    fn identical(&self, paths: &[String], read: &mut Read<'_>, problems: &mut Problems) -> anyhow::Result<()> {
        let mut files = Vec::new();
        for place in &self.at {
            files.extend(place.files(paths)?);
        }
        let mut seen = HashSet::new();
        files.retain(|file| seen.insert(*file));
        ensure!(files.len() > 1, "found one file, so there is nothing to compare it with");
        let mut text = |file: &str| {
            let text = read(file)?;
            // The reader puts this mark in place of what isn't text, so two files that differ there would look the same.
            ensure!(!text.contains(char::REPLACEMENT_CHARACTER), "{file} isn't UTF-8 (or holds U+FFFD), so it can't be compared");
            Ok(text)
        };
        let first = files[0];
        let want = text(first)?;
        for file in &files[1..] {
            if let Some((line, message)) = difference(&text(file)?, &want, first) {
                problems.says(format_args!("{file}:{line}"), format_args!("{message}: {}", self.why));
            }
        }
        Ok(())
    }

    /// Every value is the first one.
    fn same(&self, found: &[Vec<Value>], problems: &mut Problems) -> anyhow::Result<()> {
        let mut all = found.iter().flatten();
        let want = all.next().expect("every place found a value");
        let mut values = 1;
        for value in all {
            values += 1;
            if value.text != want.text {
                problems.says(
                    format_args!("{}", value.at()),
                    format_args!("`{}` here, `{}` at {}: {}", Quote(&value.text), Quote(&want.text), want.at(), self.why),
                );
            }
        }
        ensure!(values > 1, "found one value, so there is nothing to compare it with");
        Ok(())
    }

    /// A place has a value once: every later one is a problem.
    fn repeated(&self, found: &[Vec<Value>], problems: &mut Problems) {
        for values in found {
            let mut first = HashMap::new();
            for value in values {
                match first.entry(value.text.as_str()) {
                    Entry::Vacant(e) => {
                        e.insert(value);
                    }
                    Entry::Occupied(e) => problems.says(
                        format_args!("{}", value.at()),
                        format_args!("`{}` again, first at {}: {}", Quote(&value.text), e.get().at(), self.why),
                    ),
                }
            }
        }
    }

    /// The values of the first place that are not among the values of the rest.
    fn within(&self, found: &[Vec<Value>], problems: &mut Problems) {
        let among: HashSet<&str> = found[1..].iter().flatten().map(|value| value.text.as_str()).collect();
        let mut files: Vec<&str> = self.at[1..].iter().map(|p| p.file.as_str()).collect();
        files.dedup();
        let missing = found[0].iter().filter(|value| !among.contains(value.text.as_str()));
        self.excuse(missing, |_| format!("is not one of the values in {}", listed(files.iter())), problems);
    }

    /// The values that some place has and another doesn't, each where it is first found.
    fn unshared(&self, found: &[Vec<Value>], problems: &mut Problems) {
        let sets: Vec<HashSet<&str>> = found.iter().map(|values| values.iter().map(|value| value.text.as_str()).collect()).collect();
        // How many places have each value, so that only one that is missing is looked for in every place.
        let mut have: HashMap<&str, usize> = HashMap::new();
        for value in sets.iter().flatten() {
            *have.entry(value).or_default() += 1;
        }
        // Two places in one file are told apart by their patterns.
        let mut places: HashMap<&str, usize> = HashMap::new();
        for place in &self.at {
            *places.entry(&place.file).or_default() += 1;
        }
        let name = |place: &Place| match places[place.file.as_str()] {
            1 => place.file.clone(),
            _ => format!("{} (`{}`)", place.file, place.pattern.as_deref().unwrap_or_default()),
        };
        let mut seen = HashSet::new();
        let first = found.iter().flatten().filter(|value| seen.insert(value.text.as_str()));
        let lack = |value: &Value| {
            let lack = self.at.iter().zip(&sets).filter(|(_, set)| !set.contains(value.text.as_str()));
            format!("is missing from {}", listed(lack.map(|(place, _)| name(place))))
        };
        self.excuse(first.filter(|value| have[value.text.as_str()] < sets.len()), lack, problems);
    }

    /// Reports the values that no `allow` entry lets be missing, and the entries nothing needs. `says` is what is wrong with one.
    fn excuse<'v>(&self, missing: impl Iterator<Item = &'v Value>, says: impl Fn(&Value) -> String, problems: &mut Problems) {
        let mut used = vec![false; self.allow.len()];
        let mut entries = HashMap::new();
        for (i, a) in self.allow.iter().enumerate() {
            entries.entry(a.value.as_str()).or_insert(i);
        }
        for value in missing {
            match entries.get(value.text.as_str()) {
                Some(&i) => used[i] = true,
                None => problems.says(
                    format_args!("{}", value.at()),
                    format_args!("`{}` {}: {}", Quote(&value.text), fmt::from_fn(|f| f.write_str(&says(value))), self.why),
                ),
            }
        }
        for (a, _) in self.allow.iter().zip(used).filter(|(_, used)| !used) {
            problems
                .says(format_args!("allow `{}`", a.value), format_args!("nothing needs this exception any more; delete it ({})", a.why));
        }
    }
}

/// A value that a place of an `agree` finds, and where. The file's name is shared by all its values.
struct Value {
    text: String,
    file: Arc<str>,
    line: usize,
}

impl Value {
    fn at(&self) -> impl Display {
        fmt::from_fn(|f| write!(f, "{}:{}", self.file, self.line))
    }
}

/// The first line where a file's text is not that of the file `first`, and how they differ there.
fn difference(text: &str, want: &str, first: &str) -> Option<(usize, String)> {
    let (mut here, mut there) = (text.split_inclusive('\n'), want.split_inclusive('\n'));
    let shown = |line: &str| Quote(line.trim_end_matches(['\r', '\n'])).to_string();
    let same = |a: &str, b: &str| a.trim_end_matches(['\r', '\n']) == b.trim_end_matches(['\r', '\n']);
    for n in 1.. {
        return Some(match (here.next(), there.next()) {
            (None, None) => return None,
            (a, b) if a == b => continue,
            (Some(a), Some(b)) if same(a, b) => (n, format!("the line ends differently here and at {first}:{n}")),
            (Some(a), Some(b)) => (n, format!("`{}` here, `{}` at {first}:{n}", shown(a), shown(b))),
            (Some(a), None) => (n, format!("`{}` here, where {first} has ended", shown(a))),
            // There is no such line here, so it is said at the last one.
            (None, b) => ((n - 1).max(1), format!("the file ends here, `{}` at {first}:{n}", shown(b.unwrap_or_default()))),
        });
    }
    None
}

impl Place {
    fn config(&self) -> anyhow::Result<()> {
        ensure!(
            self.pattern.is_some() || (self.after.is_none() && self.until.is_none()),
            "`after` and `until` say where `pattern` looks, and without it the value is the whole file"
        );
        if self.is_glob() {
            ensure!(!self.file.split('/').any(|part| part == ".."), "`{}` leads out of the folder being checked", self.file);
            self.glob()?;
        }
        Ok(())
    }

    /// Whether `file` has a wildcard. It may still be a file's own name, such as `app/[id]/page.tsx`.
    fn is_glob(&self) -> bool {
        self.file.contains(['*', '?', '[', '{'])
    }

    fn glob(&self) -> anyhow::Result<Globs> {
        Ok(Globs { names: globs([&self.file])?, out: GlobSet::empty() })
    }

    /// The files to read: the one of that very name, or else those of `paths` the glob matches. None is an error.
    fn files<'a>(&'a self, paths: &'a [String]) -> anyhow::Result<Vec<&'a str>> {
        if !self.is_glob() || paths.contains(&self.file) {
            return Ok(vec![&self.file]);
        }
        let glob = self.glob()?;
        let files: Vec<&str> = paths.iter().map(String::as_str).filter(|p| glob.is_match(p)).collect();
        ensure!(!files.is_empty(), "`{}` matches no file", self.file);
        Ok(files)
    }

    /// Every value the pattern finds in `file` between `after` and `until`, and where.
    fn values(&self, file: &str, read: &mut Read<'_>, limits: Limits, budget: &mut Budget) -> anyhow::Result<Vec<Value>> {
        let pattern = one_group(self.pattern.as_deref().unwrap_or_default())?;
        let after = self.after.as_deref().map(Regex::new).transpose()?;
        let until = self.until.as_deref().map(Regex::new).transpose()?;
        let text = read(file)?;
        let mut lines = lines_of(&text);
        if let Some(after) = &after {
            lines
                .find(|(_, line)| after.is_match(line))
                .with_context(|| format!("`after` `{}` matches no line in {}", after.as_str(), file))?;
        }
        let name: Arc<str> = file.into();
        let mut found = Vec::new();
        let mut ended = until.is_none();
        for (n, line) in lines {
            if until.as_ref().is_some_and(|u| u.is_match(line)) {
                ended = true;
                break;
            }
            for value in pattern.captures_iter(line).filter_map(|c| c.get(1)) {
                let Limits { values, value_bytes, .. } = limits;
                ensure!(
                    budget.take(value.as_str().len()),
                    "`{}` at {file}:{n}: finds more than {values} values or {value_bytes} bytes of them",
                    pattern.as_str()
                );
                found.push(Value { text: value.as_str().to_owned(), file: Arc::clone(&name), line: n });
            }
        }
        ensure!(ended, "`until` `{}` matches no line after the start in {}", self.until.as_deref().unwrap_or_default(), file);
        Ok(found)
    }
}

impl Ratchet {
    fn check(&self, read: &mut Read<'_>, base: &mut Base<'_>, out: &mut Out) -> anyhow::Result<()> {
        let pattern = one_group(&self.pattern)?;
        let file = &self.file;
        let (line, now_text, now) =
            number(&pattern, file, &read(file)?)?.with_context(|| format!("`{}` matches nothing in {file}", self.pattern))?;
        match (base.read)(file)? {
            None => out.notes.note(format_args!("[{}] {file} is new, nothing was compared", self.id)),
            Some(text) => match number(&pattern, file, &text)? {
                None => out.notes.note(format_args!("[{}] the number is new in {file}, nothing was compared", self.id)),
                Some((_, was_text, was)) => {
                    let wrong = match self.may {
                        Way::Rise => now < was,
                        Way::Fall => now > was,
                    };
                    if wrong && !self.allow.iter().any(|a| same(a.from, was) && same(a.to, now)) {
                        out.problems.says(
                            format_args!("{file}:{line}"),
                            format_args!("`{}` here, `{}` at {}: {}", Quote(&now_text), Quote(&was_text), base.rev, self.why),
                        );
                    }
                }
            },
        }
        for a in self.allow.iter().filter(|a| !same(a.to, now)) {
            out.problems.says(
                format_args!("allow `{}` to `{}`", a.from, a.to),
                format_args!("the number is not `{}` any more; delete it ({})", a.to, a.why),
            );
        }
        Ok(())
    }
}

/// What a `require` asks of a file's text.
struct Holds {
    patterns: Vec<Regex>,
    excuse: Option<Regex>,
    tokens: Option<Lexer>,
}

/// What a file lacks of what it must hold.
enum Lack {
    Nothing,
    /// Something, but a line says why.
    Excused,
    /// These patterns match nothing in it, written for a message.
    Patterns(String),
}

impl Holds {
    fn lack(&self, path: &str, text: &str) -> anyhow::Result<Lack> {
        let lacking = |found: &dyn Fn(&Regex) -> bool| -> Vec<String> {
            self.patterns.iter().filter(|p| !found(p)).map(|p| format!("`{}`", p.as_str())).collect()
        };
        let any_line = |p: &Regex| lines_of(text).any(|(_, line)| p.is_match(line));
        let (lacks, excused) = match self.tokens {
            None => (lacking(&any_line), self.excuse.as_ref().is_some_and(any_line)),
            Some(Lexer::Rust) => {
                let tokens = Tokens::rust(text).with_context(|| format!("reading {path} as Rust tokens"))?;
                let excused = self.excuse.as_ref().is_some_and(|e| tokens.comments().any(|c| e.is_match(c)));
                (lacking(&|p| p.is_match(&tokens.text)), excused)
            }
        };
        Ok(match (lacks.is_empty(), excused) {
            (true, _) => Lack::Nothing,
            (false, true) => Lack::Excused,
            (false, false) => Lack::Patterns(lacks.join(", ")),
        })
    }
}

impl Require {
    /// The key that says where the rule looks, and its globs.
    fn looks_at(&self) -> (&'static str, &[String]) {
        if self.file.is_some() { ("dirs", &self.dirs) } else { ("files", &self.files) }
    }

    /// What the rule must be, checked once when the rules are read.
    fn config(&self) -> anyhow::Result<()> {
        if let Some(file) = &self.file {
            ensure!(self.files.is_empty(), "`files` says which files to check, so it can't have `file`");
            ensure!(!self.dirs.is_empty(), "`dirs` needs a glob");
            for name in std::iter::once(file).chain(&self.up_to) {
                ensure!(plain(name), "`{name}` is not the name of one file or folder");
            }
        } else {
            ensure!(self.dirs.is_empty(), "`dirs` needs `file`, the name of the file each folder must have");
            ensure!(!self.files.is_empty(), "needs `dirs` and `file`, or `files` and `pattern`");
            ensure!(self.pattern.is_some(), "`files` needs a `pattern` that each file must hold");
            ensure!(self.up_to.is_empty(), "`up-to` is for `dirs`");
        }
        ensure!(
            self.pattern.is_some() || (self.excuse.is_none() && self.tokens.is_none()),
            "`excuse` and `tokens` say how to read a file for `pattern`, and there is none"
        );
        let (key, _) = self.looks_at();
        for a in &self.allow {
            let (same, other) = if key == "dirs" { (&a.dirs, &a.files) } else { (&a.files, &a.dirs) };
            ensure!(same.is_some() && other.is_none(), "an `allow` entry needs `{key}`, as the rule has");
        }
        Ok(())
    }

    /// What each file must hold, if the rule says so.
    fn holds(&self) -> anyhow::Result<Option<Holds>> {
        let Some(patterns) = &self.pattern else { return Ok(None) };
        let patterns = patterns.list().iter().map(|p| Regex::new(p)).collect::<Result<Vec<_>, _>>()?;
        let excuse = self.excuse.as_deref().map(Regex::new).transpose()?;
        ensure!(!patterns.is_empty(), "`pattern` is an empty list");
        // It would hold for about any file, so the rule would check nothing.
        if let Some(p) = patterns.iter().find(|p| p.is_match("")) {
            bail!("`pattern` `{}` matches an empty line", p.as_str());
        }
        ensure!(!excuse.as_ref().is_some_and(|e| e.is_match("")), "`excuse` matches an empty line");
        Ok(Some(Holds { patterns, excuse, tokens: self.tokens }))
    }

    /// The files among `paths`, without the symlinks that are no file. One in a folder `dirs` leaves out is not the rule's
    /// business, so it is no problem and no error there; it just isn't the file for a folder below.
    fn files(&self, paths: &[String], tree: &Tree<'_>, problems: &mut Problems) -> anyhow::Result<Vec<String>> {
        let Some(file) = &self.file else {
            let files = Globs::new(&self.files)?;
            return real_files(paths, tree, |p| files.is_match(p), problems);
        };
        let dirs = Globs::new(&self.dirs)?;
        let mut judged = Vec::with_capacity(paths.len());
        for path in paths {
            let (dir, name) = split(path);
            if name == file && dirs.leaves_out(dir) && tree.is_symlink(path)? && !matches!(tree.why_not_file(path), Ok(None)) {
                continue;
            }
            judged.push(path.clone());
        }
        real_files(&judged, tree, |p| split(p).1 == file, problems)
    }

    fn check(&self, paths: &[String], read: &mut Read<'_>, out: &mut Out) -> anyhow::Result<()> {
        let allow = globs(self.allow.iter().map(AllowRequire::glob))?;
        let holds = self.holds()?;
        let mut used = vec![false; self.allow.len()];
        // Whether an entry excuses this folder or file, which breaks the rule.
        let mut allowed = |path: &str| {
            let entries = allow.matches(path);
            for &i in &entries {
                used[i] = true;
            }
            !entries.is_empty()
        };
        let mut excused = 0;
        let mut lack = |path: &str| -> anyhow::Result<Option<String>> {
            let Some(holds) = &holds else { return Ok(None) };
            Ok(match holds.lack(path, &read(path)?)? {
                Lack::Nothing => None,
                Lack::Excused => {
                    excused += 1;
                    None
                }
                Lack::Patterns(patterns) => Some(patterns),
            })
        };
        if let Some(file) = &self.file {
            self.check_dirs(file, paths, &mut lack, &mut allowed, |at, lacks| {
                out.problems.says(at, format_args!("no {lacks}: {}", self.why));
            })?;
        } else {
            let files = Globs::new(&self.files)?;
            let mut looked = false;
            for path in paths.iter().filter(|p| files.is_match(p)) {
                looked = true;
                if let Some(patterns) = lack(path)?
                    && !allowed(path)
                {
                    out.problems.says(format_args!("{path}:1"), format_args!("no match for {patterns}: {}", self.why));
                }
            }
            // A rule that looks at nothing would pass forever.
            ensure!(looked, "`files` matches no file");
        }
        if excused > 0 {
            out.notes.note(format_args!("[{}] `excuse` let {excused} file(s) through", self.id));
        }
        let has = match (&self.file, &self.pattern) {
            (Some(file), None) => format!("folder there has {file}"),
            (Some(file), Some(_)) => format!("folder there has {file} with a match for `pattern`"),
            (None, _) => "file there has a match for `pattern`".to_owned(),
        };
        for (a, _) in self.allow.iter().zip(used).filter(|(_, used)| !used) {
            out.problems.says(format_args!("allow `{}`", a.glob()), format_args!("every {has} now, or is gone; delete it ({})", a.why));
        }
        Ok(())
    }

    /// Each folder has `file`, and `lack` finds nothing that the nearest one lacks. `report` gets where, and what is missing.
    fn check_dirs(
        &self,
        file: &str,
        paths: &[String],
        lack: &mut dyn FnMut(&str) -> anyhow::Result<Option<String>>,
        allowed: &mut dyn FnMut(&str) -> bool,
        mut report: impl FnMut(fmt::Arguments<'_>, fmt::Arguments<'_>),
    ) -> anyhow::Result<()> {
        let dirs = Globs::new(&self.dirs)?;
        let mut held = std::collections::BTreeSet::new();
        let mut has = std::collections::BTreeSet::new();
        for (dir, name) in paths.iter().map(|p| split(p)) {
            held.insert(dir);
            if name == file {
                has.insert(dir);
            }
        }
        // Whether each file read lacks something, and whether that was reported: several folders may share one file above them.
        let mut judged = std::collections::BTreeMap::new();
        let mut looked = false;
        // The top of the repository has no name, so no glob can name it.
        for dir in held.into_iter().filter(|d| !d.is_empty() && dirs.is_match(d)) {
            looked = true;
            let parts: Vec<&str> = dir.split('/').collect();
            // The nearest root at or above the folder; with none, the folder alone.
            let root = parts.iter().rposition(|part| self.up_to.iter().any(|u| u == part)).map_or(parts.len(), |i| i + 1);
            let nearest = (root..=parts.len()).rev().map(|n| parts[..n].join("/")).find(|d| has.contains(d.as_str()));
            if let Some(nearest) = nearest {
                let path = format!("{nearest}/{file}");
                let mut patterns = None;
                if !judged.contains_key(&path) {
                    patterns = lack(&path)?;
                    judged.insert(path.clone(), (patterns.is_some(), false));
                }
                if let Some((true, reported)) = judged.get_mut(&path)
                    && !allowed(dir)
                    && !std::mem::replace(reported, true)
                {
                    // Seen first from a folder that an entry excuses: what it lacks wasn't kept, so look again.
                    let patterns = if patterns.is_some() { patterns } else { lack(&path)? };
                    report(format_args!("{path}:1"), format_args!("match for {}", patterns.unwrap_or_default()));
                }
            } else if !allowed(dir) {
                let above = if root < parts.len() { format!(" or above it, up to {}", parts[..root].join("/")) } else { String::new() };
                report(format_args!("{dir}"), format_args!("{file}{above}"));
            }
        }
        // A rule that looks at nothing would pass forever.
        ensure!(looked, "`dirs` matches no folder that holds a file");
        Ok(())
    }
}

const CRATE: &str = "{crate}";

/// The files each document must name, by document.
type Wanted<'p> = std::collections::BTreeMap<String, Vec<&'p str>>;

/// The paths that `name` in a document may stand for: in each of `folders` of the crate, or in `from` if there are none. One that
/// leads out of the repository is none.
fn stands_for<'a>(
    name: &'a str,
    folders: Option<&'a [String]>,
    krate: &'a str,
    from: &'a str,
) -> impl Iterator<Item = String> + Clone + 'a {
    let listed = folders.unwrap_or_default().iter().map(move |f| Cow::Owned(f.replace(CRATE, krate)));
    let only = folders.is_none().then_some(Cow::Borrowed(from));
    listed.chain(only).filter_map(move |f| join(&f, name))
}

/// Whether a name that must be a file or a folder is one: an `Err` if not, with the symlink that leads nowhere if there is one.
/// `paths` are those it may stand for. The file system finds it, so a symlink counts where it leads to something git lists or would
/// add. What can't be told (it leaves the repository) is an error.
fn missing(paths: impl Iterator<Item = String>, tree: &Tree<'_>) -> anyhow::Result<Result<(), Option<String>>> {
    let mut via = None;
    for p in paths {
        match tree.resolve(&p)? {
            Found::File(_) | Found::Dir(_) => return Ok(Ok(())),
            Found::Missing(at) => via = via.or(at),
            Found::Long(why) => via = via.or(Some(why)),
            Found::Loop(at) => via = via.or(Some(format!("{at} is a loop of symlinks"))),
            Found::Cant(why) => bail!("can't tell if it exists: {why}"),
        }
    }
    Ok(Err(via))
}

impl Mention {
    /// Every folder the rule reads a name relative to, as written.
    fn from(&self) -> impl Iterator<Item = &String> {
        let exist = self.exist.iter().flat_map(|e| e.from.as_ref().map_or(&[][..], Strings::list));
        self.from.iter().chain(exist)
    }

    /// What the rule must be, checked once when the rules are read.
    fn config(&self) -> anyhow::Result<()> {
        ensure!(!self.files.is_empty(), "`files` needs a glob");
        one_group(&self.name)?;
        if let Some(exist) = &self.exist {
            one_group(&exist.name)?;
            ensure!(exist.from.as_ref().is_none_or(|f| !f.list().is_empty()), "`exist.from` needs a folder");
        }
        for suffix in &self.suffixes {
            ensure!(!suffix.is_empty() && !suffix.contains('/'), "`{suffix}` can't end a file's name");
        }
        ensure!(self.doc.matches(CRATE).count() < 2, "`in` may use `{CRATE}` once");
        let from_crate = self.from().any(|f| f.contains(CRATE));
        if self.doc.contains(CRATE) || from_crate {
            for glob in included(&self.files) {
                crate_parts(glob)?;
            }
        }
        if from_crate {
            ensure!(self.doc.contains(CRATE), "`from` may use `{CRATE}` only when `in` does");
        }
        for rest in self.from().filter_map(|f| f.strip_prefix(CRATE)) {
            ensure!(rest.is_empty() || rest.starts_with('/'), "`from` must start with a whole `{CRATE}` folder");
        }
        Globs::new(&self.files)?;
        globs(self.allow.iter().map(|a| &a.files))?;
        Ok(())
    }

    /// The files each document must name, and the documents to read: those the files need, and every other one the
    /// template finds, so a stale document is read too. One whose files are all left out is not the rule's business.
    fn documents<'p>(
        &self,
        paths: &'p [String],
        known: &std::collections::BTreeSet<&str>,
    ) -> anyhow::Result<(Wanted<'p>, std::collections::BTreeSet<String>)> {
        let (before, after) = self.doc.split_once(CRATE).unwrap_or((&self.doc, ""));
        let mut wanted = Wanted::new();
        let mut doc_globs = Vec::new();
        let mut left_out = std::collections::BTreeSet::new();
        let files = Globs::new(&self.files)?;
        let mut looked = false;
        for glob in included(&self.files) {
            let matcher = globs([glob])?;
            let mut parts = 0;
            if self.doc.contains(CRATE) {
                let krate = crate_parts(glob)?;
                parts = krate.len();
                doc_globs.push(format!("{before}{}{after}", krate.join("/")));
            }
            for path in paths.iter().filter(|p| matcher.is_match(p)) {
                let krate = path.split('/').take(parts).collect::<Vec<_>>().join("/");
                let doc = self.doc.replace(CRATE, &krate);
                if files.is_match(path) {
                    looked = true;
                    wanted.entry(doc).or_default().push(path);
                } else if *path != doc {
                    // A document often leaves out itself: that says nothing about the files it names.
                    left_out.insert(doc);
                }
            }
        }
        ensure!(looked, "`files` matches no file");
        let others = globs(&doc_globs)?;
        let mut docs: std::collections::BTreeSet<String> = wanted.keys().cloned().collect();
        docs.extend(known.iter().filter(|p| others.is_match(p) && !left_out.contains(**p)).map(|p| (*p).to_owned()));
        Ok((wanted, docs))
    }

    fn check(&self, paths: &[String], tree: &Tree<'_>, read: &mut Read<'_>, problems: &mut Problems) -> anyhow::Result<()> {
        use std::collections::BTreeSet;
        let name = one_group(&self.name)?;
        let exist = self.exist.as_ref().map(|e| one_group(&e.name)).transpose()?;
        let allow = globs(self.allow.iter().map(|a| &a.files))?;
        let known: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        let is_folder = |p: &str| {
            let folder = format!("{p}/");
            known.range(folder.as_str()..).next().is_some_and(|k| k.starts_with(&folder))
        };
        // Whether a name for this path names a file at all. The others needn't be remembered.
        let can_name =
            |p: &str| known.contains(p) || is_folder(p) || self.suffixes.iter().any(|s| p.strip_suffix(s.as_str()).is_some_and(is_folder));
        let (before, after) = self.doc.split_once(CRATE).unwrap_or((&self.doc, ""));
        let (wanted, docs) = self.documents(paths, &known)?;
        let mut used = vec![false; self.allow.len()];
        let (mut found, mut found_exist) = (0, 0);
        for doc in docs.iter().map(String::as_str) {
            let krate = doc.strip_prefix(before).and_then(|d| d.strip_suffix(after)).unwrap_or_default();
            let from = self.from.as_ref().map_or_else(|| split(doc).0.to_owned(), |f| f.replace(CRATE, krate));
            let exist_from = self.exist.as_ref().and_then(|e| e.from.as_ref()).map(Strings::list);
            let files = wanted.get(doc).map_or(&[][..], Vec::as_slice);
            if !known.contains(doc) {
                let unexcused = files.iter().filter(|f| !excused(&allow, f, &mut used)).count();
                if unexcused > 0 {
                    problems.says(
                        format_args!("{doc}"),
                        format_args!("doesn't exist, so it names none of the {unexcused} file(s) it must: {}", self.why),
                    );
                }
                continue;
            }
            // The paths the names stand for; a file is named when it or a folder above it is one of them.
            let mut covered = BTreeSet::new();
            let mut must = Vec::new();
            let text = read(doc)?;
            for (line, text) in lines_of(&text) {
                for n in name.captures_iter(text).filter_map(|c| c.get(1)).filter(|n| !n.is_empty()) {
                    found += 1;
                    let path = join(&from, n.as_str());
                    if exist.is_none() {
                        must.push((line, n.as_str()));
                    }
                    // `.` or `..` is no file's description: the folder names are read in, or one above it, names nothing.
                    let path = path.filter(|p| !(from == *p || from.starts_with(&format!("{p}/")) || p.is_empty()));
                    covered.extend(path.filter(|p| can_name(p)));
                }
                for n in exist.iter().flat_map(|e| e.captures_iter(text)).filter_map(|c| c.get(1)).filter(|n| !n.is_empty()) {
                    found_exist += 1;
                    must.push((line, n.as_str()));
                }
            }
            // `foo.rs` beside `foo/` is part of it, and either name names both.
            let named = |file: &str| {
                let whole = self.suffixes.iter().find_map(|s| file.strip_suffix(s.as_str()).filter(|f| !f.ends_with('/') && is_folder(f)));
                let mut folders = file.match_indices('/').map(|(i, _)| &file[..i]).chain(whole);
                covered.contains(file)
                    || folders.any(|f| covered.contains(f) || self.suffixes.iter().any(|s| covered.contains(&format!("{f}{s}"))))
            };
            for file in files {
                if !named(file) && !excused(&allow, file, &mut used) {
                    problems.says(format_args!("{file}"), format_args!("not named in {doc}: {}", self.why));
                }
            }
            for (line, name) in must {
                let paths = || stands_for(name, exist_from, krate, &from);
                let via = missing(paths(), tree).with_context(|| format!("{doc}:{line}: `{}`", Quote(name)))?;
                let Err(via) = via else { continue };
                let what = fmt::from_fn(|f| match paths().take(2).count() {
                    0 => write!(f, "leads out of the repository"),
                    1 => write!(f, "{} does not exist", listed(paths())),
                    _ => write!(f, "none of {} exists", listed(paths())),
                });
                let via = fmt::from_fn(|f| via.as_ref().map_or(Ok(()), |via| write!(f, " ({via} leads nowhere)")));
                problems.says(format_args!("{doc}:{line}"), format_args!("`{}`: {what}{via}: {}", Quote(name), self.why));
            }
        }
        // A pattern that finds nothing would report every file, so it is wrong, not the documents.
        ensure!(found > 0, "`as` finds no name in any document");
        ensure!(exist.is_none() || found_exist > 0, "`exist.as` finds no name in any document");
        for (a, _) in self.allow.iter().zip(used).filter(|(_, used)| !used) {
            problems.says(
                format_args!("allow `{}`", a.files),
                format_args!("every file there is named now, or is gone; delete it ({})", a.why),
            );
        }
        Ok(())
    }
}

/// Whether an `allow` entry excuses the file, marking the entries that do.
pub(crate) fn excused(allow: &GlobSet, file: &str, used: &mut [bool]) -> bool {
    let matched = allow.matches(file);
    for &i in &matched {
        used[i] = true;
    }
    !matched.is_empty()
}

/// The glob's components that `{crate}` stands for: up to its first wildcard, or the folder before it when the
/// wildcard is in the file's name. Each matches exactly one component of a path.
fn crate_parts(glob: &str) -> anyhow::Result<Vec<&str>> {
    let parts: Vec<&str> = glob.split('/').collect();
    let wild = parts.iter().position(|p| p.contains(['*', '?', '[', ']', '{', '}', '\\'])).unwrap_or(parts.len() - 1);
    let end = if wild + 1 == parts.len() { wild } else { wild + 1 };
    let parts = &parts[..end];
    ensure!(!parts.is_empty(), "`{glob}` has no folder for `{CRATE}`");
    // `**` may match many folders, and a brace may hold a `/`, so neither says how long the crate's path is.
    let unbalanced = |p: &str| p.matches('{').count() != p.matches('}').count();
    ensure!(!parts.iter().any(|p| p.contains("**") || unbalanced(p)), "`{glob}`: `{CRATE}` needs one folder before any `**`");
    Ok(parts.to_vec())
}

/// `name` relative to the folder `from`, with `.` and `..` folded out; none if it leads out of the repository.
fn join(from: &str, name: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for part in from.split('/').chain(name.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            part => out.push(part),
        }
    }
    Some(out.join("/"))
}

/// A path's folder (empty at the top) and its name.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// One name, not a path.
fn plain(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// A byte-order mark. Some editors write one at the start of a file; it is no part of the first line.
const BOM: char = '\u{feff}';

/// The lines of a file, numbered from 1, without a byte-order mark before the first, which would hide it from a `^`.
fn lines_of(text: &str) -> impl Iterator<Item = (usize, &str)> {
    (1..).zip(text.strip_prefix(BOM).unwrap_or(text).lines())
}

/// The one number the pattern finds in `text`, with its line and as written; none if it finds nothing.
/// Several matches are an error, even on one line.
fn number(pattern: &Regex, file: &str, text: &str) -> anyhow::Result<Option<(usize, String, f64)>> {
    let mut found = Vec::new();
    for (n, line) in lines_of(text) {
        for value in pattern.captures_iter(line).filter_map(|c| c.get(1)) {
            let number = value.as_str().parse::<f64>().ok().filter(|n| n.is_finite());
            found.push((
                n,
                value.as_str().to_owned(),
                number.with_context(|| format!("`{}` at {file}:{n} isn't a finite number", value.as_str()))?,
            ));
        }
    }
    ensure!(found.len() < 2, "`{}` matches {} times in {file}, not once", pattern.as_str(), found.len());
    Ok(found.pop())
}

fn same(a: f64, b: f64) -> bool {
    a.total_cmp(&b).is_eq()
}

fn one_group(pattern: &str) -> anyhow::Result<Regex> {
    let regex = Regex::new(pattern)?;
    ensure!(regex.captures_len() == 2, "`{pattern}` needs exactly one group");
    Ok(regex)
}

/// The part of a glob before its first wildcard, in whole path components: a folder, or the file itself.
fn folder(glob: &str) -> String {
    let literal = glob.split('/').take_while(|part| !part.contains(['*', '?', '[', ']', '{', '}', '\\']));
    literal.collect::<Vec<_>>().join("/")
}

/// The globs of a `files` or `dirs` that name what to check, without those that leave some of it out (`!glob`).
fn included(globs: &[String]) -> impl Iterator<Item = &str> {
    globs.iter().map(String::as_str).filter(|g| !g.starts_with('!'))
}

/// The globs of a `files` or `dirs` that leave some out, without their `!`.
fn excluded(globs: &[String]) -> impl Iterator<Item = &str> {
    globs.iter().filter_map(|g| g.strip_prefix('!'))
}

/// What a `files` or `dirs` matches: a path one of its globs names and no `!glob` does, in whatever order they are.
struct Globs {
    names: GlobSet,
    out: GlobSet,
}

impl Globs {
    fn new(patterns: &[String]) -> anyhow::Result<Self> {
        Ok(Self { names: globs(included(patterns))?, out: globs(excluded(patterns))? })
    }

    fn is_match(&self, path: &str) -> bool {
        self.names.is_match(path) && !self.out.is_match(path)
    }

    fn leaves_out(&self, path: &str) -> bool {
        self.out.is_match(path)
    }
}

/// The `!glob`s that match nothing git lists in the folders the other globs start in, as written: most likely a typo.
/// With `dirs`, they match the folders that hold a file. What other rules look at makes no difference.
fn idle(patterns: &[String], dirs: bool, tree: &Tree<'_>) -> anyhow::Result<Vec<String>> {
    let out: Vec<&str> = excluded(patterns).collect();
    if out.is_empty() {
        return Ok(Vec::new());
    }
    let set = globs(&out)?;
    let under: Vec<String> = included(patterns).map(folder).collect();
    let looks_at = |path: &str| {
        under.iter().any(|f| f.is_empty() || path.strip_prefix(f.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
    };
    let mut used = vec![false; out.len()];
    tree.each(|path| {
        if looks_at(path) {
            for i in set.matches(if dirs { split(path).0 } else { path }) {
                used[i] = true;
            }
        }
    });
    Ok(out.iter().zip(used).filter(|(_, used)| !used).map(|(glob, _)| format!("!{glob}")).collect())
}

/// `*` stops at `/`; `**` doesn't.
pub(crate) fn globs<S: AsRef<str>>(patterns: impl IntoIterator<Item = S>) -> anyhow::Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for p in patterns {
        set.add(GlobBuilder::new(p.as_ref()).literal_separator(true).build()?);
    }
    Ok(set.build()?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::tree::Entry;

    fn run(rules: &str, files: &[(&str, &str)], base: Option<&[(&str, &str)]>) -> anyhow::Result<Checked> {
        run_within(Limits::USUAL, rules, files, base)
    }

    fn run_within(limits: Limits, rules: &str, files: &[(&str, &str)], base: Option<&[(&str, &str)]>) -> anyhow::Result<Checked> {
        let paths: Vec<String> = files.iter().map(|(p, _)| (*p).to_owned()).collect();
        let mut read = |path: &str| {
            let file = files.iter().find(|(p, _)| *p == path).with_context(|| format!("no {path}"))?;
            Ok(file.1.to_owned())
        };
        let mut at_base = |path: &str| Ok(base.and_then(|b| b.iter().find(|(p, _)| *p == path)).map(|f| f.1.to_owned()));
        let mut changes = |wanted: &dyn Fn(&str) -> bool| {
            let find = |files: &[(&str, &str)], path: &str| files.iter().find(|(p, _)| *p == path).map(|f| f.1.to_owned());
            let was = base.unwrap_or_default();
            let all: BTreeSet<&str> = files.iter().chain(was).map(|f| f.0).filter(|p| wanted(p)).collect();
            let changed = all.into_iter().filter(|p| find(files, p) != find(was, p));
            Ok(changed.map(|p| Change { path: p.to_owned(), was: find(was, p) }).collect())
        };
        let base = base.map(|_| Base { rev: "abc123", read: &mut at_base, changes: &mut changes });
        let tree = Tree::new(paths.iter().map(|p| (p.clone(), Entry::File)));
        Rules::parse(rules)?.check_within(limits, &[], &paths, &tree, &mut read, base)
    }

    /// The problems kept with room for `lines`, and how many were left out.
    fn first(lines: usize, rules: &str, files: &[(&str, &str)], base: Option<&[(&str, &str)]>) -> (Vec<String>, usize) {
        let got = run_within(Limits { lines, ..Limits::USUAL }, rules, files, base).unwrap();
        (got.problems.iter().map(ToString::to_string).collect(), got.problems_left_out)
    }

    #[test]
    fn what_is_left_out_is_the_end_of_the_whole_report() {
        let rules = format!(
            "{NO_SLEEP}allow = [{{ files = 'src/c.rs', why = 'x' }}, {{ files = 'src/d.rs', why = 'y' }}]\n\
             [[forbid]]\nid = 'no-b'\nwhy = 'gone'\nfiles = ['src/b*']\n"
        );
        let files = [("src/a.rs", "sleep(\nsleep("), ("src/b.rs", "sleep("), ("src/c.rs", "sleep("), ("src/d.rs", "")];
        let (all, none) = first(99, &rules, &files, None);
        assert_eq!((all.len(), none), (5, 0), "{all:?}");
        // `c.rs` needs its entry, and that is known though its line comes after the last one kept.
        assert!(all[3].starts_with("allow `src/d.rs`"), "{all:?}");
        for lines in 1..5 {
            assert_eq!(first(lines, &rules, &files, None), (all[..lines].to_vec(), 5 - lines));
        }
        let limits = Limits { bytes: all[0].len() + all[1].len() + 2, ..Limits::USUAL };
        let got = run_within(limits, &rules, &files, None).unwrap();
        assert_eq!((got.problems.len(), got.problems_left_out), (2, 3));
    }

    #[test]
    fn a_long_reason_is_kept_once_for_all_its_findings() {
        let got = run(NO_SLEEP, &[("src/a.rs", "sleep(\nsleep(")], None).unwrap();
        assert!(std::ptr::eq(got.problems[0].message(), got.problems[1].message()));
        assert!(std::ptr::eq(got.problems[0].id(), got.problems[1].id()));
    }

    #[test]
    fn growth_is_counted_in_full_when_the_report_is_not() {
        let rules = format!("{NO_SLEEP}may = 'not-grow'\nallow = [{{ files = 'src/c.rs', why = 'x' }}]\n");
        let now = [("src/a.rs", "sleep(\nsleep(\nsleep("), ("src/b.rs", ""), ("src/c.rs", "sleep(")];
        let fewer = [("src/a.rs", "sleep("), ("src/b.rs", "sleep("), ("src/c.rs", "sleep(")];
        let (all, _) = first(99, &rules, &now, Some(&fewer));
        assert_eq!(all.last().unwrap(), "since abc123: [sleep] 2 before, 3 now in the files that changed; a change may not add one");
        assert_eq!(all.len(), 4, "the entry is needed: {all:?}");
        assert_eq!(first(1, &rules, &now, Some(&fewer)), (all[..1].to_vec(), 3));
        // As many as before is fine, whatever the limit.
        let same = [("src/a.rs", "sleep("), ("src/b.rs", "sleep(\nsleep("), ("src/c.rs", "sleep(")];
        assert_eq!(first(1, &rules, &now, Some(&same)), (Vec::new(), 0));
    }

    #[test]
    fn a_long_target_is_cut_in_a_message() {
        let links = "[[link]]\nid = 'links'\nwhy = 'x'\nfiles = ['*.md']\n";
        let gone = "g".repeat(5000);
        let text = format!("{}\n[r]: {gone}\n", "[x](gone)\n\n".repeat(20));
        let (all, _) = first(99, links, &[("a.md", &text)], None);
        assert_eq!(all.len(), 21);
        assert!(all[20].len() < 4200 && all[20].ends_with("... (5000 bytes): no such file"), "{}", all[20].len());
        assert_eq!(first(3, links, &[("a.md", &text)], None), (all[..3].to_vec(), 18));
        // A file that is excused still needs its entry, and one that isn't broken doesn't.
        let allow = format!("{links}allow = [{{ files = 'a.md', why = 'x' }}, {{ files = 'b.md', why = 'y' }}]\n");
        let (got, left_out) = first(1, &allow, &[("a.md", &text), ("b.md", "")], None);
        assert_eq!((got.len(), left_out), (1, 0));
        assert!(got[0].starts_with("allow `b.md`"), "{got:?}");
    }

    #[test]
    fn a_link_to_a_symlink_that_is_not_followed_is_a_problem() {
        let rules = Rules::parse("[[link]]\nid = 'links'\nwhy = 'x'\nfiles = ['*.md']\n").unwrap();
        let far = format!("{}a.md", "./".repeat(64));
        let tree = Tree::new([("a.md".to_owned(), Entry::File), ("far".to_owned(), Entry::Symlink(far))]);
        let mut read = |_: &str| Ok("[x](far)\n".to_owned());
        let got = rules.check(&[], &["a.md".to_owned()], &tree, &mut read, None).unwrap();
        let got: Vec<String> = got.problems.iter().map(ToString::to_string).collect();
        assert_eq!(got, ["a.md:1: [links] far: no such file: far with a target of more than 64 names"]);
    }

    #[test]
    fn toml_that_nests_too_deep_is_an_error_and_not_a_pass() {
        let deep = |levels: usize| format!("x = {}{}\n", "[".repeat(levels), "]".repeat(levels));
        assert!(format!("{:#}", Rules::parse(&deep(33)).err().unwrap()).contains("line 1 nests more than 32 levels deep"));
        // And so is a manifest that a boundary rule reads.
        let rules = "[[forbid]]\nid = 'u'\nwhy = 'x'\nfiles = ['**/*.rs', '**/Cargo.toml']\npattern = 'unsafe'\n\
            allow = [{ files = 'a/**', why = 'x' }]\nboundary = { lints = ['rust::x'] }\n";
        let manifest = |levels| format!("{}[lints.rust]\nx = 'deny'\n", deep(levels));
        let check = |levels| check(rules, &[("a/Cargo.toml", &manifest(levels)), ("a/b.rs", "unsafe {}")]);
        assert_eq!(check(32).unwrap(), [""; 0]);
        let error = format!("{:#}", check(33).unwrap_err());
        assert!(error.contains("reading a/Cargo.toml: line 1 nests more than 32 levels deep"), "{error}");
    }

    #[test]
    fn too_many_values_are_an_error_and_not_a_pass() {
        let rules = "[[agree]]\nid = 'v'\nwhy = 'x'\nat = [{ file = 'f', pattern = '^(.+)$' }]\n";
        let values = |values, value_bytes, text: &str| {
            run_within(Limits { values, value_bytes, ..Limits::USUAL }, rules, &[("f", text)], None).map(|c| c.problems.len())
        };
        assert_eq!(values(3, 99, "ab\nab\nab").unwrap(), 0);
        assert!(format!("{:#}", values(2, 99, "ab\nab\nab").unwrap_err()).contains("`^(.+)$` at f:3: finds more than 2 values"));
        assert_eq!(values(9, 6, "ab\nab\nab").unwrap(), 0);
        assert!(values(9, 5, "ab\nab\nab").is_err());
    }

    #[test]
    fn the_links_of_all_rules_share_one_limit() {
        let rule = |id: &str| format!("[[link]]\nid = '{id}'\nwhy = 'x'\nfiles = ['*.md']\n[link.external]\n");
        let rules = format!("{}{}", rule("a"), rule("b"));
        let files = [("a.md", "https://a.com\n\nhttps://b.com\n")];
        let counts = |links, link_bytes| {
            let found = run_within(Limits { links, link_bytes, ..Limits::USUAL }, &rules, &files, None)?;
            anyhow::Ok(found.sites.iter().map(sites::Sites::count).collect::<Vec<_>>())
        };
        // For each rule two URLs of 13 bytes, and the file's name once.
        assert_eq!(counts(4, 60).unwrap(), [2, 2], "just at both limits");
        let error = format!("{:#}", counts(3, 60).unwrap_err());
        assert!(error.contains("rule `b`: a.md:3: more than 3 links to other sites, or 60 bytes of them, for all rules"), "{error}");
        assert!(counts(4, 59).is_err());
    }

    #[test]
    fn links_that_nobody_fetches_are_counted_and_not_kept() {
        let mut rules = Rules::parse("[[link]]\nid = 'a'\nwhy = 'x'\nfiles = ['*.md']\n[link.external]\n").unwrap();
        rules.only_count_links();
        let tree = Tree::new([("a.md".to_owned(), Entry::File)]);
        let limits = Limits { links: 0, link_bytes: 0, ..Limits::USUAL };
        let mut read = |_: &str| Ok("https://a.com\n\nhttps://b.com\n".to_owned());
        let found = rules.check_within(limits, &[], &["a.md".to_owned()], &tree, &mut read, None).unwrap();
        assert_eq!((found.sites.len(), found.sites[0].count()), (1, 2));
        // There is nothing to fetch, and that must not pass for good links.
        let fetch = |_: &sites::Request<'_>| unreachable!("no link was kept");
        assert!(found.sites[0].visit(&fetch, &mut sites::Cache::default(), 0).is_err());
    }

    #[test]
    fn the_counts_of_all_rules_share_one_limit() {
        let rule = |id: &str| format!("{}may = 'not-grow'\n", NO_SLEEP.replace("'sleep'", &format!("'{id}'")));
        let rules = Rules::parse(&format!("{}{}", rule("a"), rule("b"))).unwrap();
        let paths = ["src/a.rs", "src/b.rs"].map(str::to_owned);
        let tree = Tree::new(paths.iter().map(|p| (p.clone(), Entry::File)));
        let counts = |counts| {
            let limits = Limits { counts, ..Limits::USUAL };
            rules.counts_within(limits, &paths, &tree, &mut |_| Ok("sleep(".to_owned())).map(|all| all.len())
        };
        assert_eq!(counts(4).unwrap(), 2);
        let error = format!("{:#}", counts(3).unwrap_err());
        assert!(error.contains("rule `b`: more than 3 counts of a file, for all rules"), "{error}");
    }

    #[test]
    fn notes_are_limited_apart_from_problems() {
        let rules = "[[forbid]]\nid = 'x'\nwhy = 'x'\nfiles = ['f', '!a', '!b', '!c']\npattern = 'x'\n";
        let got = run_within(Limits { lines: 2, ..Limits::USUAL }, rules, &[("f", "x")], None).unwrap();
        assert_eq!((got.notes.len(), got.notes_left_out, got.problems.len(), got.problems_left_out), (2, 1, 1, 0));
    }

    #[test]
    fn notes_put_first_count_toward_the_limit() {
        let limits = Limits { lines: 3, ..Limits::USUAL };
        let notes = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect::<Vec<_>>();
        let mut checked = Checked { notes: notes(&["c", "d"]), ..Checked::default() };
        checked.notes_before_within(limits, notes(&["a"]));
        assert_eq!((&checked.notes, checked.notes_left_out), (&notes(&["a", "c", "d"]), 0));
        checked.notes_before_within(limits, notes(&["x", "y"]));
        assert_eq!((&checked.notes, checked.notes_left_out), (&notes(&["x", "y", "a"]), 2));
        checked.note("z");
        assert_eq!((checked.notes.len(), checked.notes_left_out), (3, 3));
    }

    #[test]
    fn what_is_read_through_symlinks_has_a_limit() {
        let rules = Rules::parse("[[forbid]]\nid = 'x'\nwhy = 'x'\nfiles = ['*']\npattern = 'x'\n").unwrap();
        let link = |name: &str| (name.to_owned(), Entry::Symlink("f".to_owned()));
        let tree = Tree::new([("f".to_owned(), Entry::File), link("a"), link("b")]);
        let paths = ["a", "b", "f"].map(str::to_owned);
        let check = |linked_bytes| {
            let limits = Limits { linked_bytes, ..Limits::USUAL };
            rules.check_within(limits, &[], &paths, &tree, &mut |_| Ok("four".to_owned()), None).map(|found| found.problems.len())
        };
        assert_eq!(check(8).unwrap(), 0, "the file itself doesn't count");
        let error = format!("{:#}", check(7).unwrap_err());
        assert!(error.contains("b: the symlinks that the rules read lead to more than 7 bytes in all"), "{error}");
    }

    #[test]
    fn what_a_visit_finds_is_kept_as_far_as_there_is_room() {
        let limits = Limits { lines: 3, ..Limits::USUAL };
        let found = |lines: usize| run(NO_SLEEP, &[("src/a.rs", &"sleep(\n".repeat(lines))], None).unwrap();
        let visited = |lines: usize, problems_left_out: usize| sites::Visited {
            problems: found(lines).problems,
            problems_left_out,
            ..sites::Visited::default()
        };
        let mut checked = found(2);
        checked.add_within(limits, visited(2, 5));
        assert_eq!((checked.problems.len(), checked.problems_left_out), (3, 6));
        checked.add_within(limits, visited(1, 0));
        assert_eq!((checked.problems.len(), checked.problems_left_out), (3, 7));
    }

    fn check(rules: &str, files: &[(&str, &str)]) -> anyhow::Result<Vec<String>> {
        Ok(run(rules, files, None)?.problems.iter().map(ToString::to_string).collect())
    }

    /// Problems and notes of one ratchet, comparing the file `f` now and at the base.
    fn ratchet(extra: &str, now: &str, base: Option<&[(&str, &str)]>) -> anyhow::Result<(Vec<String>, usize)> {
        let rules = format!("[[ratchet]]\nid = 'cov'\nwhy = 'only up'\nfile = 'f'\npattern = '^target: (.+)%'\nmay = 'rise'\n{extra}");
        let got = run(&rules, &[("f", now)], base)?;
        Ok((got.problems.iter().map(ToString::to_string).collect(), got.notes.len()))
    }

    const NO_SLEEP: &str = "[[forbid]]\nid = 'sleep'\nwhy = 'wait on the event'\nfiles = ['src/**/*.rs']\npattern = 'sleep\\('\n";

    #[test]
    fn forbidden_text_is_reported_where_it_is() {
        let got = check(NO_SLEEP, &[("src/a/b.rs", "fn f() {\n    sleep(1);\n}"), ("tests/x.rs", "sleep(1)")]).unwrap();
        assert_eq!(got, ["src/a/b.rs:2: [sleep] wait on the event"]);
    }

    #[test]
    fn a_byte_order_mark_does_not_hide_the_first_line() {
        let bad = "[[forbid]]\nid = 'bad'\nwhy = 'no'\nfiles = ['*']\npattern = '^BAD'\n";
        let marked = [("f", "\u{feff}BAD\nBAD")];
        assert_eq!(check(bad, &marked).unwrap(), ["f:1: [bad] no", "f:2: [bad] no"]);
        assert_eq!(check(&format!("{bad}tokens = 'rust'\n"), &marked).unwrap(), ["f:1: [bad] no"]);
        assert_eq!(check(&format!("{bad}unless = '^BAD$'\n"), &marked).unwrap(), [""; 0]);
        // The mark itself can still be forbidden, at the start of the file only.
        let mark = bad.replace("^BAD", "^\\x{FEFF}");
        assert_eq!(check(&mark, &marked).unwrap(), ["f:1: [bad] no"]);
        assert_eq!(check(&mark, &[("f", "BAD\nBAD")]).unwrap(), [""; 0]);
        // A mark that comes or goes is no new site.
        let grow = format!("{bad}may = 'not-grow'\n");
        assert_eq!(run(&grow, &marked, Some(&[("f", "BAD\nBAD")])).unwrap().problems, []);
        assert_eq!(run(&grow, &marked, Some(&[("f", "\u{feff}\nBAD")])).unwrap().problems.len(), 3);
        // Also when the file holds nothing else.
        assert_eq!(check(&mark, &[("f", "\u{feff}")]).unwrap(), ["f:1: [bad] no"]);

        let agree =
            "[[agree]]\nid = 'v'\nwhy = 'one version'\nat = [{ file = 'a', pattern = '^v(.+)' }, { file = 'b', pattern = '^v(.+)' }]\n";
        assert_eq!(check(agree, &[("a", "v1"), ("b", "\u{feff}v2\nv1")]).unwrap().len(), 1);
        let (problems, notes) = ratchet("", "\u{feff}target: 80%", Some(&[("f", "\u{feff}target: 90%")])).unwrap();
        assert_eq!((problems.len(), notes), (1, 0));
        let mention = "[[mention]]\nid = 'map'\nwhy = 'map it'\nfiles = ['src/*.rs']\nin = 'MAP.md'\nas = '^- `([^`]+)`'\n";
        let files = [("MAP.md", "\u{feff}- `src/a.rs`\n- `src/b.rs`"), ("src/a.rs", ""), ("src/b.rs", "")];
        assert_eq!(check(mention, &files).unwrap(), [""; 0]);
    }

    const SHEBANG: &str =
        "[[forbid]]\nid = 'home'\nwhy = 'in scripts/'\nfiles = ['tools/**']\npattern = '^#!.*\\b(bash|dash|zsh|sh)\\b'\nline = 1\n";

    #[test]
    fn only_the_first_line_can_be_matched() {
        let files = [("tools/run", "#!/bin/bash\nset -e\n#!/bin/sh\n"), ("tools/data.txt", "x\n#!/bin/sh in a heredoc\n")];
        assert_eq!(check(SHEBANG, &files).unwrap(), ["tools/run:1: [home] in scripts/"]);
        assert_eq!(check(&SHEBANG.replace("line = 1\n", ""), &files).unwrap().len(), 3);
        assert_eq!(check(SHEBANG, &[("tools/run", "\u{feff}#!/bin/sh\r\n"), ("tools/empty", "")]).unwrap().len(), 1);
        // The rest of the rule works as on any line.
        assert_eq!(check(&format!("{SHEBANG}unless = 'bash'\n"), &files).unwrap(), [""; 0]);
        assert_eq!(check(&format!("{SHEBANG}allow = [{{ files = 'tools/data.txt', why = 'data' }}]\n"), &files).unwrap().len(), 2);
        let grow = format!("{SHEBANG}may = 'not-grow'\n");
        assert_eq!(run(&grow, &files, Some(&[("tools/run", "#!/bin/sh")])).unwrap().problems, []);
        assert_eq!(run(&grow, &files, Some(&[("tools/run", "\n#!/bin/sh")])).unwrap().problems.len(), 2);
        assert!(check(SHEBANG, &[("x", "")]).is_err(), "no file matches");
        for bad in [
            SHEBANG.replace("line = 1", "line = 0"),
            SHEBANG.replace("line = 1", "line = 2"),
            format!("{SHEBANG}tokens = 'rust'\n"),
            format!("{SHEBANG}code = ['sh']\n"),
            boundary("'rust::x'").replacen("[[forbid]]\n", "[[forbid]]\nline = 1\n", 1),
        ] {
            assert!(Rules::parse(&bad).is_err(), "{bad}");
        }
    }

    const NO_SH: &str = "[[forbid]]\nid = 'sh'\nwhy = 'in scripts/'\nfiles = ['tools/**/*.sh', '!tools/gen/**']\n";

    #[test]
    fn without_a_pattern_each_file_is_a_problem_once_and_none_is_read() {
        let check = |rules: &str, paths: &[&str]| {
            let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
            let tree = Tree::new(paths.iter().map(|p| (p.clone(), Entry::File)));
            let mut read = |_: &str| -> anyhow::Result<String> { panic!("reads no file") };
            let got = Rules::parse(rules).unwrap().check(&[], &paths, &tree, &mut read, None).unwrap();
            (got.problems.iter().map(ToString::to_string).collect::<Vec<_>>(), got.notes)
        };
        let some = ["tools/a.sh", "tools/b/c.sh", "tools/gen/d.sh", "tools/run", "scripts/e.sh"];
        let (problems, notes) = check(NO_SH, &some);
        assert_eq!(problems, ["tools/a.sh: [sh] in scripts/", "tools/b/c.sh: [sh] in scripts/"]);
        assert_eq!(notes, [""; 0]);
        // An exception goes stale once its files are gone.
        let allow = format!("{NO_SH}allow = [{{ files = 'tools/a.sh', why = 'old' }}]\n");
        assert_eq!(check(&allow, &some).0, ["tools/b/c.sh: [sh] in scripts/"]);
        let stale = "allow `tools/a.sh`: [sh] nothing there needs this exception any more; delete it (old)";
        assert_eq!(check(&allow, &["tools/run", "tools/gen/d.sh"]).0, [stale]);
    }

    #[test]
    fn no_forbidden_file_holds_and_a_folder_that_is_not_there_is_a_note() {
        let notes = |glob: &str| {
            let (problems, notes) = both(&NO_SH.replace("'tools/**/*.sh', '!tools/gen/**'", glob), &[("tools/run", "")]);
            assert_eq!(problems, [""; 0], "{glob}");
            notes
        };
        for fine in ["'tools/*.sh'", "'**/*.sh'", "'.env'", "'tools/.env'", "'old/**'"] {
            assert_eq!(notes(fine), [""; 0], "{fine}");
        }
        assert_eq!(notes("'tols/*.sh', 'tools/*.sh'"), ["[sh] `tols/*.sh` can match nothing: there is no folder `tols`"]);
        assert_eq!(notes("'tols/.env'"), ["[sh] `tols/.env` can match nothing: there is no folder `tols`"]);
    }

    #[test]
    fn what_reads_a_file_needs_a_pattern() {
        assert!(Rules::parse(NO_SH).is_ok());
        for key in [
            "line = 1",
            "unless = 'x'",
            "excuse = 'x'",
            "tokens = 'rust'",
            "code = ['sh']",
            "skip = ['tests']",
            "may = 'not-grow'",
            "boundary = { lints = ['a::b'] }",
        ] {
            let Err(error) = Rules::parse(&format!("{NO_SH}{key}\n")) else { panic!("{key} is read") };
            let error = format!("{error:#}");
            assert!(error.contains("without `pattern`"), "{key}: {error}");
        }
    }

    #[test]
    fn an_exception_covers_its_files_and_goes_stale() {
        let rules = format!("{NO_SLEEP}allow = [{{ files = 'src/clock.rs', why = 'the one clock' }}]\n");
        assert_eq!(check(&rules, &[("src/clock.rs", "sleep(1)")]).unwrap(), [""; 0]);
        let got = check(&rules, &[("src/clock.rs", "fn f() {}")]).unwrap();
        assert_eq!(got, ["allow `src/clock.rs`: [sleep] nothing there needs this exception any more; delete it (the one clock)"]);
    }

    /// Problems and notes of one `forbid` that may not grow, now and at the base.
    fn growth(extra: &str, now: &[(&str, &str)], was: &[(&str, &str)]) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        let got = run(&format!("{NO_SLEEP}may = 'not-grow'\n{extra}"), now, Some(was))?;
        Ok((got.problems.iter().map(ToString::to_string).collect(), got.notes))
    }

    const OLD: (&str, &str) = ("src/a.rs", "sleep(1)\nsleep(2)\n");

    #[test]
    fn a_new_site_is_reported_and_old_ones_are_not() {
        let (problems, notes) = growth("", &[OLD, ("src/b.rs", "sleep(3)")], &[OLD]).unwrap();
        let since = "since abc123: [sleep] 0 before, 1 now in the files that changed; a change may not add one";
        assert_eq!(problems, ["src/b.rs:1: [sleep] wait on the event", since]);
        assert!(notes.is_empty(), "{notes:?}");
        // A touched file whose count didn't rise is in the sum, not in the list.
        let (problems, _) = growth("", &[("src/a.rs", "\nsleep(1)\nsleep(2)"), ("src/b.rs", "sleep(3)")], &[OLD]).unwrap();
        let since = "since abc123: [sleep] 2 before, 3 now in the files that changed; a change may not add one";
        assert_eq!(problems, ["src/b.rs:1: [sleep] wait on the event", since]);
    }

    #[test]
    fn sites_may_move_between_the_files_a_change_touches() {
        let clean = [""; 0];
        let moved = [("src/a.rs", "sleep(1)"), ("src/b.rs", "sleep(2)")];
        assert_eq!(growth("", &moved, &[OLD]).unwrap().0, clean, "one moved");
        assert_eq!(growth("", &[("src/b.rs", OLD.1)], &[OLD]).unwrap().0, clean, "renamed");
        assert_eq!(growth("", &[("src/b.rs", "sleep(1)\nsleep(2)\nsleep(3)")], &[OLD]).unwrap().0.len(), 4, "renamed, with one more");
        assert_eq!(growth("", &[("src/b.rs", "")], &[OLD, ("src/b.rs", "")]).unwrap().0, clean, "deleted");
        // What the rule doesn't read at the base brings its sites in.
        assert_eq!(growth("", &[("src/a.rs", "sleep(1)")], &[("old/a.rs", "sleep(1)")]).unwrap().0.len(), 2);
    }

    #[test]
    fn growth_keeps_unless_tokens_and_allow() {
        let b = |text: &'static str| [("src/a.rs", "sleep(0)"), ("src/b.rs", text)];
        let count = |extra: &str, now: &'static str, was: &'static str| growth(extra, &b(now), &b(was)).unwrap().0.len();
        assert_eq!(count("unless = 'ok'\n", "sleep(1) // ok", ""), 0);
        assert_eq!(count("unless = 'ok'\n", "sleep(1)", "sleep(1) // ok"), 2);
        assert_eq!(count("tokens = 'rust'\n", "sleep\n(1)", "// sleep(1)"), 2);
        let allow = |file: &str| format!("allow = [{{ files = 'src/{file}.rs', why = 'the clock' }}]\n");
        assert_eq!(count(&allow("b"), "sleep(1)", ""), 0);
        assert_eq!(count(&allow("a"), "sleep(1)", ""), 2);
        // Stale, though nothing changed.
        let (problems, _) = growth(&allow("b"), &b(""), &b("")).unwrap();
        assert_eq!(problems, ["allow `src/b.rs`: [sleep] nothing there needs this exception any more; delete it (the clock)"]);
    }

    #[test]
    fn growth_that_compares_nothing_says_so_and_what_can_not_be_checked_is_an_error() {
        let (problems, notes) = growth("", &[OLD, ("x", "1")], &[OLD]).unwrap();
        assert_eq!((problems.len(), notes), (0, vec!["[sleep] no file it counts in changed since abc123, nothing was compared".into()]));
        let rules = format!("{NO_SLEEP}may = 'not-grow'\n");
        assert!(format!("{:#}", check(&rules, &[OLD]).unwrap_err()).contains("--base"));
        assert!(growth("", &[("x", "")], &[OLD]).is_err(), "no file");
        assert!(growth("tokens = 'rust'\n", &[OLD], &[("src/a.rs", "\"")]).is_err(), "no tokens at the base");
        assert!(Rules::parse(&format!("{NO_SLEEP}may = 'rise'\n")).is_err());
        assert!(Rules::parse(&format!("{}may = 'not-grow'\n", boundary("'rust::x'"))).is_err());
    }

    #[test]
    fn a_line_can_excuse_itself() {
        let rules = "[[forbid]]\nid = 'pin'\nwhy = 'pin it'\nfiles = ['*.toml']\npattern = 'path = '\nunless = 'version = \"='\n";
        let pinned = "a = { path = 'a', version = \"=1\" }";
        assert_eq!(check(rules, &[("a.toml", pinned)]).unwrap(), [""; 0]);
        let got = check(rules, &[("a.toml", pinned), ("b.toml", "version = \"=1\"\nb = { path = 'b' }")]).unwrap();
        assert_eq!(got, ["b.toml:2: [pin] pin it"], "the exception must be on the same line");
        let got = run(rules, &[("a.toml", "version = \"=1\"")], None).unwrap();
        assert_eq!((got.problems.len(), got.notes.len()), (0, 1), "nothing to excuse holds, and says so");
        assert_eq!(run(rules, &[("a.toml", pinned)], None).unwrap().notes.len(), 0);
        // A line that excuses itself doesn't need an `allow` entry as well.
        let both = format!("{rules}allow = [{{ files = 'a.toml', why = 'old' }}]\n");
        assert_eq!(check(&both, &[("a.toml", pinned)]).unwrap().len(), 1);
        for bad in ["(", "", "x*"] {
            assert!(check(&rules.replace("version = \"=", bad), &[("a.toml", pinned)]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn comments_and_test_items_can_be_left_out() {
        const SRC: &str = "fn main() {\n    let v = parse().unwrap();\n    // .unwrap() in a comment\n}\n\n#[cfg(test)]\n\
            mod tests {\n    #[test]\n    fn t() { super::parse().unwrap(); }\n}\n";
        const RULE: &str = "[[forbid]]\nid = 'unwrap'\nwhy = 'use ?'\nfiles = ['src/**']\npattern = '\\.unwrap\\(\\)'\n";
        let lines = |extra: &str, src: &str| {
            let got = run(&format!("{RULE}{extra}\n"), &[("src/a.rs", src)], None).unwrap();
            got.problems.iter().map(|p| p.at().strip_prefix("src/a.rs:").unwrap().parse().unwrap()).collect::<Vec<usize>>()
        };
        assert_eq!(lines("", SRC), [2, 3, 9]);
        assert_eq!(lines("skip = ['comments']", SRC), [2, 9]);
        assert_eq!(lines("skip = ['tests']", SRC), [2, 3]);
        assert_eq!(lines("skip = ['comments', 'tests']", SRC), [2]);
        assert_eq!(lines("skip = ['tests']\ntokens = 'rust'", SRC), [2]);
        let middle = "#[cfg(test)]\nfn t() {\n    a.unwrap();\n}\nfn f() {\n    b.unwrap();\n}\n";
        assert_eq!(lines("skip = ['tests']", middle), [6], "the code after it still counts");
        let excused = "a.unwrap(); // CONST\nCONST.unwrap(); // why\n";
        assert_eq!(lines("skip = ['comments']\nunless = 'CONST'", excused), [1], "`unless` doesn't see the comment either");
    }

    #[test]
    fn what_skip_can_not_read_is_an_error() {
        let rule = |extra: &str| format!("[[forbid]]\nid = 'a'\nwhy = 'b'\nfiles = ['src/*']\npattern = 'x'\n{extra}\n");
        assert!(check(&rule("skip = ['comments']"), &[("src/a.rs", "/* x")]).is_err(), "a comment without an end");
        assert!(check(&rule("skip = ['comments']"), &[("src/a.md", "https://x")]).is_err(), "not Rust");
        assert!(Rules::parse(&rule("skip = ['strings']")).is_err());
        assert!(Rules::parse(&rule("skip = ['comments']\ntokens = 'rust'")).is_err(), "there are none to leave out");
    }

    #[test]
    fn an_excuse_is_read_in_what_skip_leaves_out() {
        let got = |extra: &str, src: &str| {
            let got = run(&format!("{UNWRAP}{extra}\n"), &[("src/a.rs", src)], None).unwrap();
            (got.problems.iter().map(|p| p.at().to_owned()).collect::<Vec<_>>(), got.notes.len())
        };
        let above = "// unwrap-ok: a\nw.unwrap();\n\nx.unwrap(); // why\n// .unwrap()";
        let in_item = "#[cfg(test)]\nfn t() { a.unwrap(); } // unwrap-ok: a\nw.unwrap();\n\nx.unwrap();";
        let inside = "#[cfg(test)]\nfn t() {\n} /* unwrap-ok: a */ fn f() { w.unwrap(); }\n\nx.unwrap();";
        let last = "#[cfg(test)]\nfn t() {\n    // unwrap-ok: a\n} fn f() { w.unwrap(); }\n\nx.unwrap();";
        for skip in ["skip = ['comments']", "skip = ['comments', 'tests']"] {
            assert_eq!(got(skip, above), (vec!["src/a.rs:4".to_owned()], 1), "{skip}");
            assert_eq!(got(skip, "w.unwrap(); // unwrap-ok: a"), (vec![], 1), "{skip}");
        }
        for skip in ["skip = ['tests']", "skip = ['comments', 'tests']", "skip = ['tests']\ntokens = 'rust'"] {
            assert_eq!(got(skip, in_item), (vec!["src/a.rs:5".to_owned()], 1), "{skip}");
            assert_eq!(got(skip, inside), (vec!["src/a.rs:5".to_owned()], 1), "{skip}");
            assert_eq!(got(skip, last), (vec!["src/a.rs:6".to_owned()], 1), "{skip}: the comment is in the item");
        }
    }

    /// The case the issue gives, with a comment that says why.
    const UNWRAP: &str =
        "[[forbid]]\nid = 'unwrap'\nwhy = 'use ?'\nfiles = ['src/**/*.rs']\npattern = '\\.unwrap\\(\\)'\nexcuse = 'unwrap-ok:'\n";

    #[test]
    fn a_comment_on_the_line_or_the_line_above_excuses_a_site() {
        for tokens in ["", "tokens = 'rust'\n"] {
            let rules = format!("{UNWRAP}{tokens}");
            // The lines still reported, and the notes.
            let got = |src: &str| {
                let got = run(&rules, &[("src/a.rs", src)], None).unwrap();
                (got.problems.iter().map(|p| p.at().to_owned()).collect::<Vec<_>>(), got.notes)
            };
            let one = vec!["[unwrap] `excuse` let 1 line(s) through".to_owned()];
            assert_eq!(got("// unwrap-ok: a constant\nlet w = CONST.parse().unwrap();"), (vec![], one.clone()), "{tokens}");
            assert_eq!(got("w.unwrap(); // unwrap-ok: a constant"), (vec![], one.clone()), "{tokens}");
            assert_eq!(got("// unwrap-ok: a constant\r\nw.unwrap();\r\n\r\nx.unwrap();"), (vec!["src/a.rs:4".to_owned()], one), "{tokens}");
            for far in
                ["// unwrap-ok: a\n\nw.unwrap();", "// unwrap-ok: a\n// more\nw.unwrap();", "x();\ny();\nw.unwrap();\n// unwrap-ok: a"]
            {
                assert_eq!(got(far), (vec!["src/a.rs:3".to_owned()], vec![]), "{tokens}{far}");
            }
        }
    }

    #[test]
    fn with_tokens_only_a_comment_excuses_and_at_the_line_of_the_first_token() {
        let rules = format!("{UNWRAP}tokens = 'rust'\n").replace("\\.unwrap", "parse\\(\\)\\.unwrap");
        let found = |src: &str| check(&rules, &[("src/a.rs", src)]).unwrap().len();
        assert_eq!(found("// unwrap-ok: a\nC.parse()\n    .unwrap();"), 0, "a call split over lines");
        assert_eq!(found("C.parse()\n    .unwrap(); // unwrap-ok: a"), 1, "below the first token");
        assert_eq!(found("/* why:\n unwrap-ok: a */\nC.parse().unwrap();"), 0, "the last line of a block comment");
        assert_eq!(found("/* unwrap-ok: a\n */\nC.parse().unwrap();"), 1, "two lines up in a block comment");
        assert_eq!(found("f(\"unwrap-ok:\");\nC.parse().unwrap();"), 1, "a string");
    }

    #[test]
    fn an_excused_site_is_none_for_growth_and_allow() {
        const EXCUSED: &str = "// ok: a\nsleep(1)";
        let grow = |now, was| growth("excuse = 'ok:'\n", &[("src/a.rs", now)], &[("src/a.rs", was)]).unwrap();
        let (problems, notes) = grow(EXCUSED, "");
        assert_eq!((problems.len(), notes), (0, vec!["[sleep] `excuse` let 1 line(s) through in the files that changed".into()]));
        assert_eq!(grow("sleep(1)", EXCUSED).0.len(), 2, "the excuse went away");
        let rules = format!("{UNWRAP}allow = [{{ files = 'src/a.rs', why = 'old' }}]\n");
        assert_eq!(check(&rules, &[("src/a.rs", "w.unwrap(); // unwrap-ok: a")]).unwrap().len(), 1, "`allow` is not needed");
    }

    /// The case issue #79 gives.
    const DOC_SHELL: &str = "[[forbid]]\nid = 'doc-shell'\nwhy = 'one call into tools/'\nfiles = ['docs/**/*.md']\n\
        pattern = '&&|\\|\\||;|\\$\\('\ncode = ['bash', 'sh']\n";
    const DOC: &str = "# Guide\n\nRun `cd x && make` in prose.\n\n```bash\nmake build\ncd x && make\n```\n\n```rust\na && b;\n```\n";

    #[test]
    fn only_code_blocks_in_the_named_languages_are_matched() {
        let doc = [("docs/a.md", DOC)];
        assert_eq!(check(DOC_SHELL, &doc).unwrap(), ["docs/a.md:7: [doc-shell] one call into tools/"]);
        let any = DOC_SHELL.replace("'bash', 'sh'", "'*'");
        assert_eq!(check(&any, &doc).unwrap().len(), 2, "the Rust block too");
        assert_eq!(check(&DOC_SHELL.replace("code = ['bash', 'sh']\n", ""), &doc).unwrap().len(), 3, "without `code`, prose too");
    }

    #[test]
    fn the_other_keys_of_a_forbid_work_in_code_blocks() {
        // What a line must be: a pattern for any line, and `unless` for the good ones, also in a list.
        let must =
            "[[forbid]]\nid = 'a'\nwhy = 'b'\nfiles = ['*.md']\npattern = '\\S'\nunless = '^(\\$ )?(make|scripts/)'\ncode = ['sh']\n";
        let text = "prose\n\n1. x\n\n   ```sh\n   $ make a\n   scripts/b\n\n   cargo c\n   ```\n";
        assert_eq!(check(must, &[("a.md", text)]).unwrap(), ["a.md:9: [a] b"]);

        let allow = format!("{DOC_SHELL}allow = [{{ files = 'docs/a.md', why = 'old' }}]\n");
        assert_eq!(check(&allow, &[("docs/a.md", DOC)]).unwrap(), [""; 0]);
        let prose = [("docs/a.md", "a && b\n\n```sh\nmake\n```\n")];
        assert_eq!(check(&allow, &prose).unwrap().len(), 1, "prose doesn't need the entry");

        let excuse = format!("{DOC_SHELL}excuse = 'chain-ok:'\n");
        let text = "```sh chain-ok: a\na && b\nc && d # chain-ok: e\nf\ng && h\n```\n";
        assert_eq!(check(&excuse, &[("docs/a.md", text)]).unwrap(), ["docs/a.md:5: [doc-shell] one call into tools/"]);

        let grow = format!("{DOC_SHELL}may = 'not-grow'\n");
        let now = DOC.replace("make build", "a; b");
        let got = |now: &str, was: &str| {
            let got = run(&grow, &[("docs/a.md", now)], Some(&[("docs/a.md", was)])).unwrap();
            (got.problems.len(), got.notes.len())
        };
        assert_eq!(got(&now, DOC), (3, 0), "both sites and the sums");
        assert_eq!(got(&DOC.replace("in prose", "&& in; prose"), DOC), (0, 0));
        assert_eq!(got("a && b", "a"), (0, 1), "no block, so nothing was compared");
    }

    #[test]
    fn code_that_can_check_nothing_is_an_error() {
        let none = check(DOC_SHELL, &[("docs/a.md", "a && b\n\n```rust\n```\n")]).unwrap_err();
        assert!(format!("{none:#}").contains("no file has a fenced code block"), "{none:#}");
        assert!(check(DOC_SHELL, &[("docs/a.md", "x"), ("docs/b.md", "```sh\n```\n")]).is_ok(), "one file has a block");
        assert!(check(&DOC_SHELL.replace("*.md", "*"), &[("docs/a.rst", DOC)]).is_err(), "not Markdown");
        for bad in ["", "''", "'sh '", "'sh,bash'"] {
            assert!(Rules::parse(&DOC_SHELL.replace("'bash', 'sh'", bad)).is_err(), "{bad}");
        }
        assert!(Rules::parse(&format!("{DOC_SHELL}tokens = 'rust'\n")).is_err());
        assert!(Rules::parse(&format!("{DOC_SHELL}skip = ['tests']\n")).is_err());
        let rule = boundary("'rust::x'");
        assert!(Rules::parse(&format!("{rule}code = ['sh']\n")).is_err());
    }

    #[test]
    fn counting_in_no_code_block_is_an_error() {
        let counts = |rules: &str, files: &[(&str, &str)]| {
            let paths: Vec<String> = files.iter().map(|(p, _)| (*p).to_owned()).collect();
            let tree = Tree::new(paths.iter().map(|p| (p.clone(), Entry::File)));
            let mut read = |path: &str| Ok(files.iter().find(|(p, _)| *p == path).expect("listed").1.to_owned());
            let rules = Rules::parse(rules)?;
            let counts = rules.counts(&paths, &tree, &mut read)?;
            anyhow::Ok(counts[0].1.iter().map(|(_, n)| n).sum::<usize>())
        };
        let grow = format!("{DOC_SHELL}may = 'not-grow'\n");
        let doc = ("docs/a.md", DOC);
        assert_eq!(counts(&grow, &[doc]).unwrap(), 1);
        let typo = counts(&grow.replace("'bash', 'sh'", "'bsah'"), &[doc]).unwrap_err();
        assert!(format!("{typo:#}").contains(NO_BLOCK), "{typo:#}");
        let allow = format!("{grow}allow = [{{ files = 'docs/a.md', why = 'old' }}]\n");
        assert_eq!(counts(&allow, &[doc, ("docs/b.md", "x")]).unwrap(), 0, "the excepted file has the block");
        assert!(counts(&allow, &[("docs/a.md", "x"), ("docs/b.md", "x")]).is_err());
        assert_eq!(counts(&allow, &[doc]).unwrap(), 0, "nothing to count in");
    }

    #[test]
    fn an_excuse_that_excuses_everything_is_an_error() {
        for bad in ["(", "", "x*"] {
            assert!(check(&UNWRAP.replace("unwrap-ok:", bad), &[("src/a.rs", "")]).is_err(), "{bad:?}");
        }
        assert!(Rules::parse(&boundary("'rust::x'")).is_ok());
        assert!(Rules::parse(&format!("{}excuse = 'ok:'\n", boundary("'rust::x'"))).is_err(), "`boundary` says who may");
    }

    /// rust-build's rule, and the cases its compiled test `no_crate_embeds_files_from_outside_its_directory` catches.
    const INCLUDE: &str = "[[forbid]]\nid = 'include'\nwhy = 'stay in the crate'\nfiles = ['crates/*/src/*.rs']\n\
        pattern = 'include_(str|bytes)!\\((concat!\\()?\"(\\.\\./){2}'\ntokens = 'rust'\n";

    #[test]
    fn tokens_see_through_lines_and_spelled_out_paths() {
        let found = |src: &str| check(INCLUDE, &[("crates/a/src/lib.rs", src)]).unwrap();
        assert_eq!(found("let a = include_str!(\"../x.sql\");"), [""; 0], "inside the crate");
        assert_eq!(found("let b = include_bytes!(concat!(\"../../sql/\", $f));"), ["crates/a/src/lib.rs:1: [include] stay in the crate"]);
        assert_eq!(found("x();\nlet a = include_str!(\n    \"../../x\",\n);"), ["crates/a/src/lib.rs:2: [include] stay in the crate"]);
        assert_eq!(found("include_str!(\"./../../x\")"), ["crates/a/src/lib.rs:1: [include] stay in the crate"]);
        assert_eq!(found("include_str!(\"../src/../../x\")"), ["crates/a/src/lib.rs:1: [include] stay in the crate"]);
        assert_eq!(found("include_str!(\"../a/../x\")"), [""; 0], "folds back in");
        assert_eq!(found("// include_str!(\"../../x\")\n/* include_str!(\"../../x\") */"), [""; 0], "comments");
        assert_eq!(found("let s = \"include_str!(\\\"../../x\\\")\";"), [""; 0], "a string");
        let two = "include_str!(\"../../a\"); include_str!(\"../../b\");\ninclude_str!(\"../../c\")";
        assert_eq!(found(two).len(), 2, "once per line");
        assert!(check(INCLUDE, &[("crates/a/src/lib.rs", "let s = \"open")]).is_err(), "can't read it, so can't say");
        assert!(Rules::parse(&format!("{INCLUDE}unless = 'x'\n")).is_err(), "no lines to excuse");
        assert!(Rules::parse(&INCLUDE.replace("'rust'", "'go'")).is_err());
    }

    #[test]
    fn values_that_must_agree_are_compared_with_the_first() {
        let rules = "[[agree]]\nid = 'msrv'\nwhy = 'one version'\nat = [\n\
            { file = 'Cargo.toml', pattern = '^rust-version = \"(.+)\"' },\n\
            { file = 'clippy.toml', pattern = '^msrv = \"(.+)\"' },\n]\n";
        assert_eq!(check(rules, &[("Cargo.toml", "rust-version = \"1.99\""), ("clippy.toml", "msrv = \"1.99\"")]).unwrap(), [""; 0]);
        let got = check(rules, &[("Cargo.toml", "\nrust-version = \"1.99\""), ("clippy.toml", "msrv = \"1.98\"")]).unwrap();
        assert_eq!(got, ["clippy.toml:1: [msrv] `1.98` here, `1.99` at Cargo.toml:2: one version"]);
        assert!(check(rules, &[("Cargo.toml", "rust-version = \"1.99\""), ("clippy.toml", "")]).is_err(), "a value that went missing");
    }

    #[test]
    fn one_pattern_can_find_every_value() {
        let rules = "[[agree]]\nid = 'rev'\nwhy = 'bump them together'\nat = [{ file = 'a.toml', pattern = 'rev = \"(\\w+)\"' }]\n";
        assert_eq!(check(rules, &[("a.toml", "x = { rev = \"a1\" }\ny = { rev = \"a1\" }")]).unwrap(), [""; 0]);
        let got = check(rules, &[("a.toml", "x = { rev = \"a1\" }\ny = { rev = \"b2\" }")]).unwrap();
        assert_eq!(got, ["a.toml:2: [rev] `b2` here, `a1` at a.toml:1: bump them together"]);
        let got = check(rules, &[("a.toml", "x = { rev = \"a1\" }, y = { rev = \"b2\" }")]).unwrap();
        assert_eq!(got, ["a.toml:1: [rev] `b2` here, `a1` at a.toml:1: bump them together"], "two on one line");
        assert!(check(rules, &[("a.toml", "x = { rev = \"a1\" }")]).is_err(), "one value agrees with itself forever");
    }

    const MSRVS: &str = "[[agree]]\nid = 'msrv'\nwhy = 'one version'\nat = [\n\
        { file = 'crates/a/clippy.toml', pattern = '^msrv = \"(.+)\"' },\n\
        { file = 'crates/*/clippy.toml', pattern = '^msrv = \"(.+)\"' },\n]\n";

    #[test]
    fn a_place_can_be_every_file_a_glob_matches() {
        let a = ("crates/a/clippy.toml", "msrv = \"1.85\"\n");
        let got = check(MSRVS, &[a, ("crates/b/clippy.toml", "msrv = \"1.84\"\n"), ("crates/c/d/clippy.toml", "msrv = \"1\"")]).unwrap();
        assert_eq!(got, ["crates/b/clippy.toml:1: [msrv] `1.84` here, `1.85` at crates/a/clippy.toml:1: one version"]);
        assert!(check(MSRVS, &[a]).is_err(), "a file that both places read agrees with itself forever");
        // A file with no value is said, and is an error only when no file has one.
        let (problems, notes) = both(MSRVS, &[a, ("crates/b/clippy.toml", a.1), ("crates/c/clippy.toml", "")]);
        assert_eq!(problems, [""; 0]);
        let note =
            "[msrv] `^msrv = \"(.+)\"` matches nothing in 1 of the 3 files of `crates/*/clippy.toml`, crates/c/clippy.toml the first";
        assert_eq!(notes, [note]);
        let error = |rules: &str, files: &[(&str, &str)]| format!("{:#}", check(rules, files).expect_err("can't check"));
        let libs = MSRVS.replace("crates/*/", "libs/*/");
        assert!(error(&libs, &[a]).contains("`libs/*/clippy.toml` matches no file"));
        assert!(error(&libs, &[a, ("libs/x/clippy.toml", "")]).contains("matches nothing in libs/*/clippy.toml"));
    }

    #[test]
    fn a_glob_is_one_place_of_an_in_or_a_set() {
        let rules = |each: &str| {
            format!(
                "[[agree]]\nid = 's'\nwhy = 'listed'\neach = '{each}'\nat = [\n\
                 {{ file = 'list', pattern = '^(\\w+)' }},\n{{ file = 'src/*.rs', pattern = '^fn (\\w+)' }},\n]\n"
            )
        };
        let files = [("list", "a\nb\nc\n"), ("src/x.rs", "fn a\n"), ("src/y.rs", "fn b\n\nfn d\n")];
        assert_eq!(check(&rules("in"), &files).unwrap(), ["list:3: [s] `c` is not one of the values in src/*.rs: listed"]);
        let got = check(&rules("set"), &files).unwrap();
        assert_eq!(got, ["list:3: [s] `c` is missing from src/*.rs: listed", "src/y.rs:3: [s] `d` is missing from list: listed"]);
    }

    #[test]
    fn a_file_whose_name_reads_as_a_glob_is_that_file() {
        let rules =
            "[[agree]]\nid = 'v'\nwhy = 'same'\nat = [{ file = 'app/[id]/p', pattern = '(.+)' }, { file = 'q', pattern = '(.+)' }]\n";
        let files = [("app/[id]/p", "1"), ("app/i/p", "2"), ("q", "1")];
        assert_eq!(check(rules, &files).unwrap(), [""; 0]);
        assert_eq!(check(rules, &files[1..]).unwrap(), ["q:1: [v] `1` here, `2` at app/i/p:1: same"]);
        assert!(Rules::parse(rules).unwrap().scope(&[]).unwrap().has("app/[id]/p"));
    }

    #[test]
    fn whole_files_are_the_same_or_differ_at_a_line() {
        let rules = "[[agree]]\nid = 'lints'\nwhy = 'one file'\nat = [{ file = 'c/*/x' }]\n";
        let second = |text: &str| check(rules, &[("c/a/x", "1\n2\n"), ("c/b/x", text)]).unwrap();
        assert_eq!(second("1\n2\n"), [""; 0]);
        assert_eq!(second("1\n3\n4\n"), ["c/b/x:2: [lints] `3` here, `2` at c/a/x:2: one file"]);
        assert_eq!(second("1\n2\n3\n"), ["c/b/x:3: [lints] `3` here, where c/a/x has ended: one file"]);
        assert_eq!(second("1\n"), ["c/b/x:1: [lints] the file ends here, `2` at c/a/x:2: one file"]);
        assert_eq!(second(""), ["c/b/x:1: [lints] the file ends here, `1` at c/a/x:1: one file"]);
        for ends in ["1\n2", "1\n2\r\n"] {
            assert_eq!(second(ends), ["c/b/x:2: [lints] the line ends differently here and at c/a/x:2: one file"]);
        }
        // The reference can be named first, and is then compared with the rest once.
        let named = rules.replace("[{ file", "[{ file = 'c/b/x' }, { file");
        let got = check(&named, &[("c/a/x", "1"), ("c/b/x", "2")]).unwrap();
        assert_eq!(got, ["c/a/x:1: [lints] `1` here, `2` at c/b/x:1: one file"]);
        assert!(check(&named, &[("c/b/x", "2")]).is_err(), "one file is the same as itself forever");
        assert!(check(rules, &[("c/a/x", "\u{fffd}"), ("c/b/x", "\u{fffd}")]).is_err(), "bytes that aren't text can't be compared");
    }

    #[test]
    fn a_whole_file_is_compared_only_with_whole_files() {
        let rule = |extra: &str, at: &str| format!("[[agree]]\nid = 'a'\nwhy = ''\n{extra}\nat = [{at}]\n");
        assert!(Rules::parse(&rule("", "{ file = 'a' }, { file = 'b' }")).is_ok());
        for bad in [
            rule("each = 'set'", "{ file = 'a' }, { file = 'b' }"),
            rule("each = 'in'", "{ file = 'a' }, { file = 'b' }"),
            rule("", "{ file = 'a' }, { file = 'b', pattern = '(.)' }"),
            rule("", "{ file = 'a', after = 'x' }, { file = 'b' }"),
            rule("", "{ file = 'a' }, { file = 'b', until = 'x' }"),
            rule("", "{ file = '../*/a' }"),
        ] {
            assert!(Rules::parse(&bad).is_err(), "{bad}");
        }
    }

    const PORTING: &str = "[[agree]]\nid = 'porting'\nwhy = 'name a method that exists'\neach = 'in'\nat = [\n\
        { file = 'map.md', pattern = '^\\| [^|]*\\| `([a-z_]+)`', after = '^## Porting map' },\n\
        { file = 'methods.rs', pattern = '^    \\(\"([a-z_]+)\",', after = 'METHODS', until = '^\\];' },\n\
        { file = 'more.rs', pattern = '^    \"([a-z_]+)\",' },\n]\n";

    const MAP: &str = "| `gone` | `x` |\n## Porting map\n| a | `tap` |\n| b | `swipe` |\n| c | `none` |\n| d | `typo` |\n";
    const METHODS: &str = "    (\"before\",\nconst METHODS = &[\n    (\"tap\",\n];\n    (\"after\",\n";

    #[test]
    fn each_value_of_the_first_place_is_among_the_rest() {
        let files = [("map.md", MAP), ("methods.rs", METHODS), ("more.rs", "    \"swipe\",\n    \"extra\",\n")];
        let got = check(PORTING, &files).unwrap();
        let not = |v: &str, line: u32| {
            format!("map.md:{line}: [porting] `{v}` is not one of the values in methods.rs, more.rs: name a method that exists")
        };
        assert_eq!(got, [not("none", 5), not("typo", 6)], "`gone` is above `after`; `before` and `after` are outside the table");
        let allowed = format!("{PORTING}allow = [{{ value = 'none', why = 'no method' }}, {{ value = 'swipe', why = 'old' }}]\n");
        let got = check(&allowed, &files).unwrap();
        assert_eq!(got, [not("typo", 6), "allow `swipe`: [porting] nothing needs this exception any more; delete it (old)".to_owned()]);
    }

    const FIELDS: &str = "[[agree]]\nid = 'fields'\nwhy = 'one line for each'\neach = 'set'\nonce = true\nat = [\n\
        { file = 'state.rs', pattern = '^    pub ([a-z_]+):' },\n\
        { file = 'table.rs', pattern = '^    ([a-z_]+) =>' },\n]\n";

    #[test]
    fn places_that_are_one_set_have_the_same_values() {
        let state = ("state.rs", "    pub a: u8,\n    pub b: u8,\n");
        assert_eq!(check(FIELDS, &[state, ("table.rs", "    b => 1,\n    a => 2,\n")]).unwrap(), [""; 0], "in any order");
        let files = [state, ("table.rs", "    a => 1,\n    a => 2,\n    gone => 3,\n    gone => 4,\n")];
        let again = [
            "table.rs:2: [fields] `a` again, first at table.rs:1: one line for each",
            "table.rs:4: [fields] `gone` again, first at table.rs:3: one line for each",
        ];
        let b = "state.rs:2: [fields] `b` is missing from table.rs: one line for each";
        let gone = "table.rs:3: [fields] `gone` is missing from state.rs: one line for each";
        assert_eq!(check(FIELDS, &files).unwrap(), [again[0], again[1], b, gone]);
        assert_eq!(check(&FIELDS.replace("once = true\n", ""), &files).unwrap(), [b, gone]);
        // `allow` lets a value be missing from either side, not be there twice.
        let allowed = format!(
            "{FIELDS}allow = [{{ value = 'b', why = '' }}, {{ value = 'gone', why = '' }}, {{ value = 'a', why = 'old' }}, {{ value = 'x', why = 'old' }}]\n"
        );
        let unused = |v: &str| format!("allow `{v}`: [fields] nothing needs this exception any more; delete it (old)");
        assert_eq!(check(&allowed, &files).unwrap(), [again[0], again[1], &unused("a"), &unused("x")]);
    }

    #[test]
    fn a_value_names_every_place_of_the_set_that_lacks_it() {
        let rules = "[[agree]]\nid = 's'\nwhy = 'same'\neach = 'set'\nat = [\n\
            { file = 'a', pattern = '^x (.)' },\n{ file = 'a', pattern = '^y (.)' },\n{ file = 'b', pattern = '(.)' },\n]\n";
        let got = check(rules, &[("a", "x 1\nx 2\ny 1\ny 3"), ("b", "1\n3")]).unwrap();
        assert_eq!(got, ["a:2: [s] `2` is missing from a (`^y (.)`), b: same", "a:4: [s] `3` is missing from a (`^x (.)`): same"]);
    }

    #[test]
    fn once_counts_in_each_place_of_an_in() {
        let once = PORTING.replace("each = 'in'", "each = 'in'\nonce = true");
        let files = |more: &'static str| [("map.md", "## Porting map\n| a | `tap` |\n"), ("methods.rs", METHODS), ("more.rs", more)];
        assert_eq!(check(&once, &files("    \"tap\",\n")).unwrap(), [""; 0], "once in each of two places");
        let got = check(&once, &files("    \"x\",\n    \"x\",\n    \"x\",\n")).unwrap();
        let again = |line: u32| format!("more.rs:{line}: [porting] `x` again, first at more.rs:1: name a method that exists");
        assert_eq!(got, [again(2), again(3)]);
    }

    #[test]
    fn a_place_that_can_not_be_read_as_written_is_an_error() {
        let files = |map: &'static str, methods: &'static str| [("map.md", map), ("methods.rs", methods), ("more.rs", "    \"x\",\n")];
        assert!(check(PORTING, &files(MAP, METHODS)).is_ok());
        assert!(check(PORTING, &files("| a | `tap` |\n", METHODS)).is_err(), "no `after` line");
        assert!(check(PORTING, &files("## Porting map\n", METHODS)).is_err(), "nothing after it");
        assert!(check(PORTING, &files(MAP, "const METHODS = &[\n    (\"tap\",\n")).is_err(), "no `until` line");
        assert!(check(PORTING, &files(MAP, "const METHODS = &[\n];\n    (\"tap\",\n")).is_err(), "nothing before it");
        for bad in [
            PORTING.replace("each = 'in'", "each = 'some'"),
            PORTING.replace("each = 'in'", "allow = [{ value = 'none', why = '' }]"),
            PORTING.replace("each = 'in'", "once = true"),
            "[[agree]]\nid = 'a'\nwhy = ''\neach = 'in'\nat = [{ file = 'a', pattern = '(.)' }]\n".to_owned(),
            "[[agree]]\nid = 'a'\nwhy = ''\neach = 'set'\nat = [{ file = 'a', pattern = '(.)' }]\n".to_owned(),
            format!("{PORTING}allow = [{{ value = 'none' }}]\n"),
        ] {
            assert!(Rules::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_scope_is_no_wider_than_its_rules() {
        for (glob, want) in [
            ("src/**/*.rs", "src"),
            ("crates/*/src/a.rs", "crates"),
            ("a/b{c,d}/e", "a"),
            ("a/[b]/c", "a"),
            (r"a/\*/c", "a"),
            ("Cargo.toml", "Cargo.toml"),
            (".github/workflows/ci.yml", ".github/workflows/ci.yml"),
            ("**/*.rs", ""),
            ("{apps,crates}/**", ""),
        ] {
            assert_eq!(folder(glob), want, "{glob}");
        }
        let rules = Rules::parse(&format!(
            "{NO_SLEEP}[[agree]]\nid = 'b'\nwhy = ''\nat = [{{ file = 'x', pattern = '(.)' }}]\n\
            [[ratchet]]\nid = 'c'\nwhy = ''\nfile = '[c].yml'\npattern = '(.)'\nmay = 'rise'\n"
        ))
        .unwrap();
        let only = |id: &str| rules.scope(&[id.to_owned()]).unwrap();
        assert!(only("b").under.is_empty(), "`agree` asks nothing about a file it names");
        assert!(only("c").has("[c].yml") && !only("c").has("c.yml"), "a ratchet's file is a name, not a glob");
        assert_eq!(rules.scope(&[]).unwrap().under.len(), only(rules.list().next().unwrap().0).under.len() + 1);
    }

    #[test]
    fn a_number_may_only_move_one_way() {
        let was: Option<&[(&str, &str)]> = Some(&[("f", "x\ntarget: 80%")]);
        assert_eq!(ratchet("", "target: 80%", was).unwrap(), (vec![], 0), "unchanged");
        assert_eq!(ratchet("", "\n\ntarget: 81.5%", was).unwrap(), (vec![], 0), "the right way");
        let got = ratchet("", "\n\ntarget: 78%", was).unwrap();
        assert_eq!(got.0, ["f:3: [cov] `78` here, `80` at abc123: only up"]);
        let fall = "[[ratchet]]\nid = 'size'\nwhy = 'only down'\nfile = 'f'\npattern = '^target: (.+)%'\nmay = 'fall'\n";
        assert_eq!(run(fall, &[("f", "target: 81%")], Some(&[("f", "target: 80%")])).unwrap().problems.len(), 1);
        assert_eq!(run(fall, &[("f", "target: 79%")], Some(&[("f", "target: 80%")])).unwrap().problems.len(), 0);
    }

    #[test]
    fn an_exception_is_one_exact_move_and_goes_stale() {
        let was: Option<&[(&str, &str)]> = Some(&[("f", "target: 80%")]);
        let allow = "allow = [{ from = 80, to = 78.0, why = 'generated code' }]\n";
        assert_eq!(ratchet(allow, "target: 78%", was).unwrap(), (vec![], 0));
        let got = ratchet(allow, "target: 77%", was).unwrap();
        assert_eq!(got.0.len(), 2, "another move is not excused, and the entry is out of date: {got:?}");
        assert!(got.0[0].starts_with("f:1: [cov] `77` here"));
        assert_eq!(got.0[1], "allow `80` to `78`: [cov] the number is not `78` any more; delete it (generated code)");
        let got = ratchet(allow, "target: 79%", Some(&[("f", "target: 81%")])).unwrap();
        assert_eq!(got.0.len(), 2, "from must match too");
        assert_eq!(ratchet(allow, "target: 90%", was).unwrap().0.len(), 1, "stale after it rose");
    }

    #[test]
    fn nothing_to_compare_with_holds_but_says_so() {
        assert_eq!(ratchet("", "target: 1%", Some(&[])).unwrap(), (vec![], 1), "no file at the base");
        assert_eq!(ratchet("", "target: 1%", Some(&[("f", "nothing")])).unwrap(), (vec![], 1), "no number at the base");
    }

    #[test]
    fn several_matches_are_an_error_even_on_one_line() {
        let was: Option<&[(&str, &str)]> = Some(&[("f", "target: 80%")]);
        assert!(ratchet("", "target: 80%", was).is_ok());
        let both = "[[ratchet]]\nid = 'a'\nwhy = ''\nfile = 'f'\npattern = '(\\d+)%'\nmay = 'rise'\n";
        assert!(run(both, &[("f", "80% 90%")], Some(&[("f", "80%")])).is_err(), "two now, on one line");
        assert!(run(both, &[("f", "80%")], Some(&[("f", "80% 90%")])).is_err(), "two at the base, on one line");
    }

    #[test]
    fn a_ratchet_file_must_be_one_git_tracks() {
        let rules = Rules::parse("[[ratchet]]\nid = 'a'\nwhy = ''\nfile = 'f'\npattern = '(\\d+)%'\nmay = 'rise'\n").unwrap();
        let mut read = |_: &str| Ok("80%".to_owned());
        let mut at_base = |_: &str| Ok(None);
        let base = Some(Base { rev: "abc123", read: &mut at_base, changes: &mut |_| Ok(Vec::new()) });
        let err = rules.check(&[], &[], &Tree::new([]), &mut read, base).err().expect("an error");
        assert!(format!("{err:#}").contains("symlinks"), "{err:#}");
    }

    #[test]
    fn a_ratchet_that_cannot_compare_is_an_error() {
        let was: Option<&[(&str, &str)]> = Some(&[("f", "target: 80%")]);
        assert!(ratchet("", "target: 80%", None).is_err(), "no base");
        assert!(ratchet("", "nothing", was).is_err(), "missing now");
        assert!(ratchet("", "target: 80%\ntarget: 81%", was).is_err(), "two now");
        assert!(ratchet("", "target: 80%", Some(&[("f", "target: 1%\ntarget: 2%")])).is_err(), "two at the base");
        for bad in ["target: NaN%", "target: inf%", "target: high%"] {
            assert!(ratchet("", bad, was).is_err(), "{bad} now");
            assert!(ratchet("", "target: 80%", Some(&[("f", bad)])).is_err(), "{bad} at the base");
        }
        let ids = "[[ratchet]]\nid = 'a'\nwhy = ''\nfile = 'f'\npattern = '(.)'\nmay = 'rise'\n";
        assert!(Rules::parse(&format!("{ids}{ids}")).is_err(), "ids are unique across the kinds");
        assert!(Rules::parse(&ids.replace("rise", "stay")).is_err());
        assert!(run(&ids.replace("(.)", "."), &[("f", "1")], Some(&[])).is_err(), "no group");
    }

    /// A boundary rule with these lints, allowing `crates/edge/**`.
    fn boundary(lints: &str) -> String {
        let head = r#"[[forbid]]
id = "unsafe"
why = "keep it in the boundary"
files = ["**/*.rs", "**/Cargo.toml"]
pattern = '\bunsafe\s*\{|\bunsafe_code\b'
"#;
        format!("{head}boundary = {{ lints = [{lints}] }}\nallow = [{{ files = \"crates/edge/**\", why = \"the edge\" }}]\n")
    }

    const LINTS: &str =
        "\"rust::unsafe_op_in_unsafe_fn\", \"clippy::undocumented_unsafe_blocks\", \"clippy::multiple_unsafe_ops_per_block\"";
    const MANIFEST: &str = "[lints.rust]\nunsafe_op_in_unsafe_fn = \"deny\"\n\n[lints.clippy]\n\
        undocumented_unsafe_blocks = \"forbid\"\nmultiple_unsafe_ops_per_block = { level = \"deny\", priority = 1 }\n";
    const SOURCE: &str = "#![expect(unsafe_code)]\nfn f() { unsafe { g() } }\n";

    #[test]
    fn a_boundary_crate_sets_its_lints_and_uses_unsafe() {
        let with = |manifest: &str, source: &str| {
            let files = [("crates/edge/Cargo.toml", manifest), ("crates/edge/src/lib.rs", source)];
            check(&boundary(LINTS), &files).unwrap()
        };
        assert_eq!(with(MANIFEST, SOURCE), [""; 0]);
        let want = |manifest: &str, source: &str, message: &str| {
            let got = with(manifest, source);
            assert!(got.iter().any(|p| p.contains(message)), "{message}: {got:?}");
        };
        for lint in ["unsafe_op_in_unsafe_fn", "undocumented_unsafe_blocks", "multiple_unsafe_ops_per_block"] {
            let without: Vec<&str> = MANIFEST.lines().filter(|line| !line.starts_with(lint)).collect();
            let without = without.join("\n");
            want(&without, SOURCE, &format!("must set {lint}"));
            // At the right level, but in a table rustc never sees.
            want(&format!("{without}\n[package.metadata]\n{lint} = \"deny\"\n"), SOURCE, &format!("must set {lint}"));
        }
        want(&MANIFEST.replace("priority = 1", "priority = -1"), SOURCE, "must set multiple_unsafe_ops_per_block");
        want("[lints]\nworkspace = true\n", SOURCE, "must set undocumented_unsafe_blocks");
        want(&MANIFEST.replace("\"forbid\"", "\"warn\""), SOURCE, "must set undocumented_unsafe_blocks");
        want(MANIFEST, "#![expect(unsafe_code)]\n", "uses no `unsafe`");
    }

    #[test]
    fn a_boundary_entry_is_a_crate_that_has_a_manifest() {
        let rules = boundary(LINTS);
        let got = check(&rules, &[("crates/edge/src/lib.rs", SOURCE)]).unwrap();
        assert!(got.iter().any(|p| p.contains("crates/edge/Cargo.toml does not exist")), "{got:?}");
        let files = [("crates/edge/Cargo.toml", MANIFEST), ("crates/edge/src/lib.rs", SOURCE)];
        let got = check(&rules.replace("crates/edge/**", "crates/*/**"), &files).unwrap();
        assert!(got.iter().any(|p| p.contains("one crate")), "{got:?}");
    }

    #[test]
    fn a_boundary_rule_must_be_able_to_check() {
        let good = boundary(LINTS);
        assert!(Rules::parse(&good).is_ok());
        for (n, bad) in [
            good.replace(", \"**/Cargo.toml\"", ""),
            good.replace(r"\bunsafe_code\b", "nothing"),
            good.replace("boundary =", "tokens = \"rust\"\nboundary ="),
            good.replace("boundary =", "skip = [\"tests\"]\nboundary ="),
            good.replace("rust::unsafe_op_in_unsafe_fn", "no-colon"),
            good.replace("\"**/*.rs\", ", "\"**/*.rs\", \"!vendor/**\", "),
            boundary(""),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(Rules::parse(&bad).is_err(), "{n}: {bad}");
        }
    }

    const PROVENANCE: &str = "[[require]]\nid = 'prov'\nwhy = 'say where it came from'\n\
        dirs = ['**/testdata', '**/testdata/**']\nfile = 'provenance.jsonc'\nup-to = ['testdata']\n";

    #[test]
    fn a_folder_has_the_file_in_it_or_above_it_up_to_the_root() {
        let files = [
            ("a/testdata/provenance.jsonc", ""),
            ("a/testdata/x/y/f.json", ""),
            ("b/testdata/f.json", ""),
            ("b/testdata/x/f.json", ""),
            ("b/testdata/z/provenance.jsonc", ""),
            ("b/testdata/z/f.json", ""),
            ("provenance.jsonc", ""),
            ("c/f.json", ""),
        ];
        let got = check(PROVENANCE, &files).unwrap();
        assert_eq!(
            got,
            [
                "b/testdata: [prov] no provenance.jsonc: say where it came from",
                "b/testdata/x: [prov] no provenance.jsonc or above it, up to b/testdata: say where it came from",
            ],
            "a record above the root doesn't count"
        );
        // Without `up-to`, only the folder itself.
        let got = check(&PROVENANCE.replace("up-to = ['testdata']\n", ""), &files).unwrap();
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].starts_with("a/testdata/x/y: [prov] no provenance.jsonc: "), "{got:?}");
    }

    #[test]
    fn a_folder_is_one_that_holds_a_file() {
        // `a` holds only folders, so it doesn't need the file; `crates/b` does.
        let rules = "[[require]]\nid = 'map'\nwhy = 'map it'\ndirs = ['crates/*']\nfile = 'MAP.md'\n";
        let files = [("crates/a/src/lib.rs", ""), ("crates/b/Cargo.toml", ""), ("crates/c/Cargo.toml", ""), ("crates/c/MAP.md", "")];
        assert_eq!(check(rules, &files).unwrap(), ["crates/b: [map] no MAP.md: map it"]);
        assert!(check(rules, &[("crates/a/src/lib.rs", "")]).is_err(), "no folder to check");
        assert!(check(rules, &[("MAP.md", "")]).is_err());
    }

    #[test]
    fn an_excused_folder_goes_stale_when_it_has_the_file_or_is_gone() {
        let rules = format!("{PROVENANCE}allow = [{{ dirs = 'a/testdata/**', why = 'old' }}]\n");
        assert_eq!(check(&rules, &[("a/testdata/x/f", "")]).unwrap(), [""; 0]);
        let stale = "allow `a/testdata/**`: [prov] every folder there has provenance.jsonc now, or is gone; delete it (old)";
        assert_eq!(check(&rules, &[("a/testdata/x/f", ""), ("a/testdata/provenance.jsonc", "")]).unwrap(), [stale]);
        assert_eq!(check(&rules, &[("b/testdata/provenance.jsonc", "")]).unwrap(), [stale]);
    }

    #[test]
    fn a_require_rule_names_a_file_not_a_path() {
        let rule =
            |dirs: &str, file: &str, extra: &str| format!("[[require]]\nid = 'r'\nwhy = ''\ndirs = {dirs}\nfile = '{file}'\n{extra}");
        assert!(Rules::parse(&rule("['a']", "MAP.md", "up-to = ['b']")).is_ok());
        for bad in [
            rule("['a']", "a/MAP.md", ""),
            rule("['a']", "", ""),
            rule("['a']", "..", ""),
            rule("['a']", "MAP.md", "up-to = ['a/b']"),
            rule("['a']", "MAP.md", "up_to = ['b']"),
            rule("[]", "MAP.md", ""),
            rule("['../a']", "MAP.md", ""),
            rule("['a']", "MAP.md", "allow = [{ dirs = 'a/../..', why = '' }]"),
        ] {
            assert!(Rules::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_require_scope_is_the_folders_and_the_file_above_them() {
        let rules =
            Rules::parse(&format!("{PROVENANCE}[[require]]\nid = 'map'\nwhy = ''\ndirs = ['crates/*/testdata/x/**']\nfile = 'M'\n"))
                .unwrap();
        let scope = rules.scope(&[]).unwrap();
        assert_eq!(scope.under, ["", "", "crates"]);
        assert!(scope.has("a/testdata/f") && scope.has("provenance.jsonc") && scope.has("q/M"));
        assert!(!scope.has("a/f") && !scope.has("crates/b/f"));
        let up = Rules::parse(&PROVENANCE.replace("'**/testdata', '**/testdata/**'", "'crates/testdata/a/**'")).unwrap();
        assert_eq!(up.scope(&[]).unwrap().under, ["crates/testdata"], "the root the folder's file may be in");
    }

    /// The case the issue gives.
    const POLICY: &str = "[[require]]\nid = 'unsafe-policy'\nwhy = 'say it'\ndirs = ['crates/*/src']\nfile = 'lib.rs'\n\
        pattern = '^#!\\[forbid\\(unsafe_code\\)\\]|^// unsafe: \\S'\n";
    const NO_MATCH: &str = "[unsafe-policy] no match for `^#!\\[forbid\\(unsafe_code\\)\\]|^// unsafe: \\S`: say it";

    #[test]
    fn a_required_file_holds_a_line_that_matches() {
        let files = [
            ("crates/a/src/lib.rs", "\u{feff}#![forbid(unsafe_code)]\n"),
            ("crates/b/src/lib.rs", "//! Docs.\n// unsafe:\n"),
            ("crates/c/src/lib.rs", "//! Docs.\n// unsafe: mmap\n"),
            ("crates/d/src/lib.rs", ""),
            ("crates/d/src/other.rs", "#![forbid(unsafe_code)]"),
        ];
        assert_eq!(
            check(POLICY, &files).unwrap(),
            [format!("crates/b/src/lib.rs:1: {NO_MATCH}"), format!("crates/d/src/lib.rs:1: {NO_MATCH}")]
        );
        let got = check(POLICY, &[("crates/a/src/main.rs", "#![forbid(unsafe_code)]")]).unwrap();
        assert_eq!(got, ["crates/a/src: [unsafe-policy] no lib.rs: say it"], "the file must still be there");
    }

    #[test]
    fn every_matching_file_holds_a_line_that_matches_each_pattern() {
        let rules = "[[require]]\nid = 'sh'\nwhy = 'fail early'\nfiles = ['**/*.sh', '!gen/**']\npattern = ['^set -eu', 'pipefail']\n";
        let files = [
            ("a.sh", "set -euo pipefail"),
            ("b/c.sh", "#!/bin/sh\nset -eu\n"),
            ("d.sh", ""),
            ("e.sh", "set -eu\nset -o pipefail"),
            ("gen/f.sh", ""),
            ("g.md", ""),
        ];
        let got = check(rules, &files).unwrap();
        assert_eq!(
            got,
            ["b/c.sh:1: [sh] no match for `pipefail`: fail early", "d.sh:1: [sh] no match for `^set -eu`, `pipefail`: fail early"]
        );
        assert!(check(rules, &[("g.md", ""), ("gen/f.sh", "")]).is_err(), "no file to check");
        let scope = Rules::parse(&rules.replace("**/*.sh", "bin/*.sh")).unwrap().scope(&[]).unwrap();
        assert_eq!(scope.under, ["bin"]);
        assert!(scope.has("bin/a.sh") && !scope.has("bin/a.md") && !scope.has("gen/f.sh"));
    }

    #[test]
    fn a_required_match_can_span_lines_with_tokens_and_a_comment_excuses() {
        let rules = "[[require]]\nid = 'lints'\nwhy = 'w'\nfiles = ['*.rs']\ntokens = 'rust'\nexcuse = '^// lints: \\S'\n\
            pattern = ['#!\\[deny\\([^)]*\\bclippy::a\\b', '#!\\[deny\\([^)]*\\bclippy::b\\b']\n";
        let got = |src: &str| {
            let got = run(rules, &[("a.rs", src)], None).unwrap();
            (got.problems.len(), got.notes)
        };
        assert_eq!(got("//! Docs.\n#![deny(\n    clippy::a, // why\n    clippy::b,\n)]\n"), (0, vec![]));
        assert_eq!(got("#![deny(clippy::a)]"), (1, vec![]));
        assert_eq!(got("// #![deny(clippy::a, clippy::b)]"), (1, vec![]), "commented out");
        assert_eq!(got("fn f() {}\n// lints: generated"), (0, vec!["[lints] `excuse` let 1 file(s) through".to_owned()]));
        assert_eq!(got("const S: &str = \"\n// lints: no\";"), (1, vec![]), "a string is no comment");
        assert_eq!(got("#![deny(clippy::a, clippy::b)]\n// lints: more"), (0, vec![]), "nothing to excuse");
        assert!(check(rules, &[("a.rs", "\"open")]).is_err(), "can't read it, so can't say");
        // Without tokens, any line excuses.
        let lines = rules.replace("tokens = 'rust'\n", "");
        assert_eq!(check(&lines, &[("a.rs", "x\n// lints: old")]).unwrap(), [""; 0]);
    }

    #[test]
    fn an_exception_to_a_required_match_goes_stale() {
        let rules = format!("{POLICY}allow = [{{ dirs = 'crates/b/*', why = 'old' }}]\n");
        assert_eq!(check(&rules, &[("crates/b/src/lib.rs", "")]).unwrap(), [""; 0]);
        let got = check(&rules, &[("crates/b/src/lib.rs", "// unsafe: mmap")]).unwrap();
        let stale =
            "allow `crates/b/*`: [unsafe-policy] every folder there has lib.rs with a match for `pattern` now, or is gone; delete it (old)";
        assert_eq!(got, [stale]);

        let rules = "[[require]]\nid = 'sh'\nwhy = 'w'\nfiles = ['*.sh']\npattern = 'set -e'\nallow = [{ files = 'a.sh', why = 'old' }]\n";
        assert_eq!(check(rules, &[("a.sh", ""), ("b.sh", "")]).unwrap(), ["b.sh:1: [sh] no match for `set -e`: w"]);
        let stale = "allow `a.sh`: [sh] every file there has a match for `pattern` now, or is gone; delete it (old)";
        assert_eq!(check(rules, &[("a.sh", "set -e")]).unwrap(), [stale]);
        assert_eq!(check(rules, &[("b.sh", "set -e")]).unwrap(), [stale]);
    }

    #[test]
    fn folders_that_share_a_file_above_them_report_it_once() {
        let rules = format!("{PROVENANCE}pattern = '\"source\"'\n");
        let files = [
            ("a/testdata/provenance.jsonc", "{}"),
            ("a/testdata/x/f", ""),
            ("a/testdata/y/f", ""),
            ("a/testdata/y/provenance.jsonc", "\"source\""),
        ];
        let found = "a/testdata/provenance.jsonc:1: [prov] no match for `\"source\"`: say where it came from";
        assert_eq!(check(&rules, &files).unwrap(), [found], "the nearest file is the one a folder has");
        // Another folder still needs the line that one is excused from.
        let some = format!("{rules}allow = [{{ dirs = 'a/testdata', why = 'old' }}]\n");
        assert_eq!(check(&some, &files).unwrap(), [found]);
        let all = format!("{rules}allow = [{{ dirs = 'a/{{testdata,testdata/x}}', why = 'old' }}]\n");
        assert_eq!(check(&all, &files).unwrap(), [""; 0]);
    }

    #[test]
    fn a_required_match_must_be_able_to_check() {
        let files = "[[require]]\nid = 'r'\nwhy = ''\nfiles = ['*']\npattern = 'x'\n";
        assert!(Rules::parse(files).is_ok());
        for bad in [
            "[[require]]\nid = 'r'\nwhy = ''\npattern = 'x'\n",
            "[[require]]\nid = 'r'\nwhy = ''\ndirs = ['a']\npattern = 'x'\n",
            "[[require]]\nid = 'r'\nwhy = ''\nfiles = ['*']\n",
            "[[require]]\nid = 'r'\nwhy = ''\ndirs = ['a']\nfile = 'f'\ntokens = 'rust'\n",
            "[[require]]\nid = 'r'\nwhy = ''\ndirs = ['a']\nfile = 'f'\nexcuse = 'x'\n",
            &format!("{files}dirs = ['a']\n"),
            &format!("{files}file = 'f'\n"),
            &format!("{files}up-to = ['a']\n"),
            &format!("{files}allow = [{{ dirs = 'a', why = '' }}]\n"),
            &format!("{files}allow = [{{ why = '' }}]\n"),
            &format!("{files}allow = [{{ files = '../a', why = '' }}]\n"),
            &format!("{POLICY}allow = [{{ files = 'a', why = '' }}]\n"),
            &files.replace("'*'", "'../*'"),
            &files.replace("'*'", "'!a'"),
        ] {
            assert!(Rules::parse(bad).is_err(), "{bad}");
        }
        for bad in ["''", "'x*'", "'('", "[]", "['x', '']"] {
            assert!(check(&files.replace("'x'", bad), &[("f", "x")]).is_err(), "{bad}");
        }
        assert!(check(&format!("{files}excuse = 'y*'\n"), &[("f", "x")]).is_err());
    }

    const CRATE_MAP: &str = "[[mention]]\nid = 'map'\nwhy = 'describe it'\nfiles = ['crates/*/src/*.rs', 'crates/*/src/*/*.rs']\n\
        in = '{crate}/MAP.md'\nas = '^- `([^`]+)`'\nfrom = '{crate}/src'\n";

    #[test]
    fn every_file_is_named_in_its_crates_document_and_every_name_is_a_file() {
        let files = [
            ("crates/a/MAP.md", "# a\n- `one.rs`: one\n- `sub/`: a folder\n- `gone.rs`: was here\n- `../tests/t.rs`: a test\n"),
            ("crates/a/src/one.rs", ""),
            ("crates/a/src/two.rs", ""),
            ("crates/a/src/sub/x.rs", ""),
            ("crates/a/tests/t.rs", ""),
            ("crates/b/MAP.md", "- `../../../../x`\n- `b.rs`\n"),
            ("crates/b/src/b.rs", ""),
            ("crates/c/src/c.rs", ""),
            ("crates/d/MAP.md", "- `old.rs`\n"),
        ];
        assert_eq!(
            check(CRATE_MAP, &files).unwrap(),
            [
                "crates/a/src/two.rs: [map] not named in crates/a/MAP.md: describe it",
                "crates/a/MAP.md:4: [map] `gone.rs`: crates/a/src/gone.rs does not exist: describe it",
                "crates/b/MAP.md:1: [map] `../../../../x`: leads out of the repository: describe it",
                "crates/c/MAP.md: [map] doesn't exist, so it names none of the 1 file(s) it must: describe it",
                "crates/d/MAP.md:1: [map] `old.rs`: crates/d/src/old.rs does not exist: describe it",
            ]
        );
        // Without `from`, names are relative to the document, and one glob can fix the crate in the file's name.
        let scripts = "[[mention]]\nid = 's'\nwhy = 'map it'\nfiles = ['scripts/*']\nin = '{crate}/MAP.md'\nas = '`([^`]+)`'\n";
        let files = [("scripts/MAP.md", "`a.sh` `MAP.md`"), ("scripts/a.sh", ""), ("scripts/b.sh", "")];
        assert_eq!(check(scripts, &files).unwrap(), ["scripts/b.sh: [s] not named in scripts/MAP.md: map it"]);
    }

    #[test]
    fn prose_may_name_a_file_and_only_some_names_must_be_files() {
        let rules = "[[mention]]\nid = 'map'\nwhy = 'describe it'\nfiles = ['crates/*/src/*.rs', 'crates/*/src/*/**']\n\
            in = '{crate}/MAP.md'\nas = '`([^`]+)`'\nfrom = '{crate}/src'\nsuffixes = ['.rs']\n\
            exist = { as = '^- `([^`]+)`', from = ['{crate}/src', '{crate}'] }\n";
        let map = "# Modules under `src/`, from `..` up\n\
            - `one.rs`: one, beside `two`, `src/three.rs` and `sub.rs`, a folder\n\
            - `tests/t.rs`: a test, in the crate\n\
            - `dir/`: its file too\n\
            - `gone.rs`: was here\n";
        let files = [
            ("crates/a/MAP.md", map),
            ("crates/a/src/one.rs", ""),
            ("crates/a/src/two.rs", ""),
            ("crates/a/src/three.rs", ""),
            ("crates/a/src/sub/x.rs", ""),
            ("crates/a/src/dir.rs", ""),
            ("crates/a/src/dir/y.rs", ""),
            ("crates/a/tests/t.rs", ""),
        ];
        // `two` is no folder, so it doesn't name `two.rs`; `src/` and `..` are the folder names are read in and one above it.
        assert_eq!(
            check(rules, &files).unwrap(),
            [
                "crates/a/src/two.rs: [map] not named in crates/a/MAP.md: describe it",
                "crates/a/src/three.rs: [map] not named in crates/a/MAP.md: describe it",
                "crates/a/MAP.md:5: [map] `gone.rs`: none of crates/a/src/gone.rs, crates/a/gone.rs exists: describe it",
            ]
        );
        let none = rules.replace("'^- `([^`]+)`'", "'^\\* `([^`]+)`'");
        assert!(check(&none, &files).is_err(), "`exist.as` finds no name");
        for bad in [
            rules.replace("from = ['{crate}/src', '{crate}']", "from = []"),
            rules.replace("from = ['{crate}/src', '{crate}']", "from = ['../x']"),
            rules.replace("'^- `([^`]+)`'", "'^- `[^`]+`'"),
            rules.replace("['.rs']", "['/x']"),
            rules.replace("['.rs']", "['']"),
            rules.replace("exist = {", "exist = { typo = 1, "),
        ] {
            assert!(Rules::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_excused_file_goes_stale_when_it_is_named_or_gone() {
        let rules = format!(
            "{CRATE_MAP}allow = [{{ files = 'crates/*/src/lib.rs', why = 'the crate itself' }}, {{ files = 'crates/a/src/x.rs', why = 'old' }}]\n"
        );
        let files = [("crates/a/MAP.md", "- `x.rs`\n"), ("crates/a/src/x.rs", ""), ("crates/a/src/lib.rs", "")];
        assert_eq!(
            check(&rules, &files).unwrap(),
            ["allow `crates/a/src/x.rs`: [map] every file there is named now, or is gone; delete it (old)"]
        );
        let files = [("crates/a/MAP.md", "- `y.rs`\n"), ("crates/a/src/x.rs", ""), ("crates/a/src/y.rs", ""), ("crates/b/src/lib.rs", "")];
        assert_eq!(check(&rules, &files).unwrap(), [""; 0], "a missing document's excused files need nothing");
    }

    #[test]
    fn a_mention_that_can_not_check_is_an_error() {
        assert!(check(CRATE_MAP, &[("crates/a/MAP.md", "- `x.rs`\n")]).is_err(), "no file");
        assert!(check(CRATE_MAP, &[("crates/a/MAP.md", "* x.rs\n"), ("crates/a/src/x.rs", "")]).is_err(), "`as` finds no name");
        for bad in [
            CRATE_MAP.replace("'^- `([^`]+)`'", "'^- `[^`]+`'"),
            CRATE_MAP.replace("'crates/*/src/*.rs', ", "'**/src/*.rs', "),
            CRATE_MAP.replace("'crates/*/src/*.rs', ", "'{crates/a,apps/b}/src/*.rs', "),
            CRATE_MAP.replace("in = '{crate}/MAP.md'", "in = 'MAP.md'"),
            CRATE_MAP.replace("in = '{crate}/MAP.md'", "in = '{crate}/{crate}.md'"),
            CRATE_MAP.replace("from = '{crate}/src'", "from = '{crate}src'"),
            CRATE_MAP.replace("from = '{crate}/src'", "from = '../src'"),
            CRATE_MAP.replace("files = ['crates/*/src/*.rs', 'crates/*/src/*/*.rs']", "files = []"),
        ] {
            assert!(Rules::parse(&bad).is_err(), "{bad}");
        }
        assert!(Rules::parse(&CRATE_MAP.replace("'crates/*/src/*.rs', ", "'crates/*/**/*.rs', ")).is_ok(), "`**` after the crate");
    }

    /// Problems and notes, without a base.
    fn both(rules: &str, files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
        let got = run(rules, files, None).unwrap();
        (got.problems.iter().map(ToString::to_string).collect(), got.notes)
    }

    #[test]
    fn a_folder_left_out_is_never_stale() {
        // In either order: what is left out stays out.
        for files in ["['src/**/*.rs', '!src/gen/**']", "['!src/gen/**', 'src/**/*.rs']"] {
            let rules = NO_SLEEP.replace("['src/**/*.rs']", files);
            for text in ["sleep(1)", "fn f() {}"] {
                let (problems, notes) = both(&rules, &[("src/a.rs", "sleep(1)"), ("src/gen/b.rs", text)]);
                assert_eq!((problems, notes), (vec!["src/a.rs:1: [sleep] wait on the event".to_owned()], vec![]), "{files} {text}");
                assert_eq!(both(&rules, &[("src/a.rs", ""), ("src/gen/b.rs", text)]), (vec![], vec![]), "{files} {text}");
            }
        }
        let rules = NO_SLEEP.replace("['src/**/*.rs']", "['src/**/*.rs', '!src/gen/**']");
        assert!(check(&rules, &[("src/gen/b.rs", "")]).is_err(), "nothing is left to check");
        let allow = format!("{rules}allow = [{{ files = 'src/gen/**', why = 'old' }}]\n");
        assert_eq!(check(&allow, &[("src/a.rs", ""), ("src/gen/b.rs", "sleep(1)")]).unwrap().len(), 1, "nothing there needs it");
    }

    #[test]
    fn what_is_left_out_is_not_read() {
        let rules = Rules::parse(&NO_SLEEP.replace("['src/**/*.rs']", "['src/**/*.rs', '!src/gen/**']")).unwrap();
        let scope = rules.scope(&[]).unwrap();
        assert_eq!(scope.under, ["src"]);
        assert!(scope.has("src/a.rs") && !scope.has("src/gen/b.rs"));
        let paths = ["src/a.rs".to_owned(), "src/gen/b.rs".to_owned()];
        let tree = Tree::new(paths.iter().map(|p| (p.clone(), Entry::File)));
        let mut read = |path: &str| {
            assert_eq!(path, "src/a.rs");
            Ok(String::new())
        };
        assert_eq!(rules.check(&[], &paths, &tree, &mut read, None).unwrap().problems, []);
    }

    #[test]
    fn leaving_out_nothing_is_a_note() {
        let rules = NO_SLEEP.replace("['src/**/*.rs']", "['src/**/*.rs', '!src/none/**', '!src/gen/**', '!lib/**']");
        // `src/gen` has no Rust file, but it is there. `lib` is too, but not where the rule looks, whatever other rules read.
        let files = [("src/a.rs", ""), ("src/gen/b.txt", ""), ("lib/c.rs", "")];
        let (problems, notes) = both(&rules, &files);
        assert_eq!(problems, [""; 0]);
        assert_eq!(
            notes,
            [
                "[sleep] `!src/none/**` leaves out nothing: it matches no file where the rule looks",
                "[sleep] `!lib/**` leaves out nothing: it matches no file where the rule looks",
            ]
        );
        let dirs = "[[require]]\nid = 'map'\nwhy = ''\ndirs = ['crates/*', '!crates/x', '!crates/b/*']\nfile = 'M'\n";
        let (problems, notes) = both(dirs, &[("crates/a/M", ""), ("crates/b/f", ""), ("crates/x/f", "")]);
        assert_eq!(problems, ["crates/b: [map] no M: "]);
        assert_eq!(notes, ["[map] `!crates/b/*` leaves out nothing: it matches no folder that holds a file where the rule looks"]);
    }

    #[test]
    fn growth_does_not_count_what_a_rule_leaves_out() {
        let one = format!("{NO_SLEEP}may = 'not-grow'\n").replace("['src/**/*.rs']", "['src/**/*.rs', '!src/gen/**']");
        let now = [("src/a.rs", ""), ("src/gen/b.rs", "sleep(1)")];
        let was = [("src/a.rs", "x"), ("src/gen/b.rs", "")];
        assert_eq!(run(&one, &now, Some(&was)).unwrap().problems, []);
        // Another rule may look at just that.
        let two = format!("{one}[[forbid]]\nid = 'gen'\nwhy = ''\nfiles = ['src/gen/*']\npattern = 'sleep'\nmay = 'not-grow'\n");
        let got: Vec<String> = run(&two, &now, Some(&was)).unwrap().problems.iter().map(ToString::to_string).collect();
        assert_eq!(got[0], "src/gen/b.rs:1: [gen] ");
        assert_eq!(got.len(), 2, "{got:?}");
    }

    #[test]
    fn a_link_rule_leaves_out_files_but_still_finds_them() {
        let rules = "[[link]]\nid = 'l'\nwhy = ''\nfiles = ['**/*.md', '!site/**']\n";
        let files = [("a.md", "[x](site/b.md#there)"), ("site/b.md", "# There\n[y](/gone)")];
        assert_eq!(both(rules, &files).0, [""; 0]);
    }

    #[test]
    fn a_mention_leaves_out_files_and_the_documents_of_nothing_else() {
        let with = |out: &str| CRATE_MAP.replace("'crates/*/src/*/*.rs'", &format!("'crates/*/src/*/*.rs', {out}"));
        let files = [
            ("crates/a/MAP.md", "- `one.rs`\n"),
            ("crates/a/src/one.rs", ""),
            ("crates/a/src/gen.rs", ""),
            ("crates/old/MAP.md", "- `gone.rs`\n"),
            ("crates/old/src/x.rs", ""),
        ];
        assert_eq!(check(CRATE_MAP, &files).unwrap().len(), 3);
        assert_eq!(check(&with("'!**/gen.rs', '!crates/old/**'"), &files).unwrap(), [""; 0]);
        // A document that leaves out itself is still read when no file is left in its folder.
        let own = "[[mention]]\nid = 'm'\nwhy = 'w'\nfiles = ['d/*/*', '!**/MAP.md']\nin = '{crate}/MAP.md'\nas = '`(.+)`'\n";
        let files = [("d/a/MAP.md", "`f`"), ("d/a/f", ""), ("d/b/MAP.md", "`gone`")];
        assert_eq!(check(own, &files).unwrap(), ["d/b/MAP.md:1: [m] `gone`: d/b/gone does not exist: w"]);
    }

    #[test]
    fn a_require_does_not_judge_symlinks_in_folders_it_leaves_out() {
        let run = |dirs: &str| {
            let rules = format!("[[require]]\nid = 'r'\nwhy = 'w'\ndirs = {dirs}\nfile = 'M'\nup-to = ['v']\n");
            let entries = [
                ("a/M", Entry::File),
                ("v/M", Entry::Symlink("gone".into())),
                ("v/x/f", Entry::File),
                ("v/y/M", Entry::Symlink("../../../out".into())),
            ];
            let paths: Vec<String> = entries.iter().map(|(p, _)| (*p).to_owned()).collect();
            let tree = Tree::new(entries.into_iter().map(|(p, e)| (p.to_owned(), e)));
            let mut read = |_: &str| -> anyhow::Result<String> { panic!("reads no file") };
            let got = Rules::parse(&rules)?.check(&[], &paths, &tree, &mut read, None)?;
            anyhow::Ok(got.problems.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        assert!(run("['**']").is_err(), "one leads out of the repository");
        assert_eq!(run("['**', '!v', '!v/**']").unwrap(), [""; 0]);
        assert_eq!(run("['**', '!v', '!v/y']").unwrap(), ["v/x: [r] no M or above it, up to v: w"], "it is no file for a folder below");
    }

    #[test]
    fn a_list_that_only_leaves_out_is_an_error() {
        let with = |files: &str| Rules::parse(&NO_SLEEP.replace("['src/**/*.rs']", files));
        assert!(with(r"['\!a/*.rs', '!b']").is_ok(), "a name that starts with `!`");
        for bad in ["['!src/gen/**']", "['src/**', '!']", "['src/**', '!../x']"] {
            assert!(with(bad).is_err(), "{bad}");
        }
        assert!(Rules::parse(&PROVENANCE.replace("'**/testdata', '**/testdata/**'", "'!a'")).is_err());
    }

    #[test]
    fn a_rule_that_can_check_nothing_is_an_error() {
        assert!(check(NO_SLEEP, &[("lib/a.rs", "")]).is_err(), "no file matches");
        for rules in [
            "",
            "[[forbid]]\nid = 'a'\n",
            "[[agree]]\nid = 'a'\nwhy = ''\nat = []",
            &format!("{NO_SLEEP}{NO_SLEEP}"),
            &format!("{NO_SLEEP}typo = 1"),
            &NO_SLEEP.replace("src/", "../src/"),
            "[[ratchet]]\nid = 'a'\nwhy = ''\nfile = 'a/../b'\npattern = '(.)'\nmay = 'rise'\n",
        ] {
            assert!(Rules::parse(rules).is_err(), "{rules}");
        }
    }
}
