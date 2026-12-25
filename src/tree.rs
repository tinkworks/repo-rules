//! What git lists at each path, and where its symlinks lead.
//!
//! A symlink leads where the file system would take it, except that it never leaves the repository (a target
//! outside is not read, not judged) and only what git lists, or would add, is there: an ignored target is none.
//! A link written in Markdown is resolved as GitHub does, which doesn't follow a symlinked folder in the middle of
//! a path (it shows the symlink where the path goes on).

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;

use anyhow::bail;

/// Symlinks followed before giving up: the file system's own limit is 40 too.
const HOPS: usize = 40;

/// What git lists at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A regular file.
    File,
    /// A symlink, with the target as written. A checkout that has no symlinks has a small file instead, and the caller says
    /// what git has in it.
    Symlink(String),
    /// A submodule: a folder whose files are not in this repository.
    Submodule,
}

/// Where a path leads.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// A file, at this path with no symlink left in it.
    File(String),
    /// A folder (or a submodule), at this path.
    Dir(String),
    /// Nothing is there. With the symlink that led there, if one did.
    Missing(Option<String>),
    /// A symlink that leads back to itself.
    Loop(String),
    /// It leads where this tool can't see: out of the repository, or into a submodule. Why.
    Cant(String),
}

/// A listed path. Every read of its text goes through `text` or `borrow`, which tests count: a lookup that scans every
/// path then shows as a count that grows with the repository (`a_link_is_found_without_scanning_every_path`).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Key(String);

impl Key {
    fn text(&self) -> &str {
        #[cfg(test)]
        reads::count();
        &self.0
    }
}

impl Borrow<str> for Key {
    fn borrow(&self) -> &str {
        self.text()
    }
}

/// Reads of listed paths' text on this thread, for tests.
#[cfg(test)]
mod reads {
    use std::cell::Cell;

    thread_local!(static N: Cell<u64> = const { Cell::new(0) });

    pub(super) fn count() {
        N.with(|n| n.set(n.get() + 1));
    }

    pub(super) fn take() -> u64 {
        N.with(Cell::take)
    }
}

/// What a lookup of one path finds.
enum At {
    Nothing,
    Dir,
    Entry(Entry),
}

/// Lists what git has at or below a path that isn't in the tree yet.
type More<'a> = dyn FnMut(&str) -> anyhow::Result<Vec<(String, Entry)>> + 'a;

/// The paths git lists and where their symlinks lead.
pub struct Tree<'a>(RefCell<Inner<'a>>);

struct Inner<'a> {
    entries: BTreeMap<Key, Entry>,
    asked: BTreeSet<String>,
    more: Option<Box<More<'a>>>,
    /// The folders from the top of the repository down to the root the paths are relative to: they start with `..` when a
    /// symlink leads above that root and stays in the repository.
    prefix: Vec<String>,
}

impl<'a> Tree<'a> {
    /// A tree of exactly these entries.
    pub fn new(entries: impl IntoIterator<Item = (String, Entry)>) -> Self {
        Tree(RefCell::new(Inner {
            entries: entries.into_iter().map(|(path, entry)| (Key(path), entry)).collect(),
            asked: BTreeSet::new(),
            more: None,
            prefix: Vec::new(),
        }))
    }

    /// Asks `more` about a path the entries don't have, for a caller that listed only part of the repository.
    #[must_use]
    pub fn asking(self, more: impl FnMut(&str) -> anyhow::Result<Vec<(String, Entry)>> + 'a) -> Self {
        self.0.borrow_mut().more = Some(Box::new(more));
        self
    }

    /// Says that the paths are relative to a folder below the top of the repository, `prefix` being its path from the top as
    /// `git rev-parse --show-prefix` prints it (`a/b/`, or nothing).
    #[must_use]
    pub fn within(self, prefix: &str) -> Self {
        self.0.borrow_mut().prefix = prefix.split('/').filter(|p| !p.is_empty()).map(str::to_owned).collect();
        self
    }

    /// `full`, a path from the top of the repository, as the paths here are written: from the root.
    fn written(&self, full: &[String]) -> String {
        let me = self.0.borrow();
        let common = me.prefix.iter().zip(full).take_while(|(a, b)| a == b).count();
        let ups = std::iter::repeat_n("..", me.prefix.len() - common);
        ups.chain(full[common..].iter().map(String::as_str)).collect::<Vec<_>>().join("/")
    }

    fn at(&self, path: &str) -> anyhow::Result<At> {
        let mut me = self.0.borrow_mut();
        if path.is_empty() {
            return Ok(At::Dir);
        }
        // Above the root: the folders on the way down to it are there; nothing is above the top.
        let ups = path.split('/').take_while(|p| *p == "..").count();
        if ups > me.prefix.len() {
            return Ok(At::Nothing);
        }
        if ups > 0 && path.split('/').all(|p| p == "..") {
            return Ok(At::Dir);
        }
        let dir = format!("{path}/");
        loop {
            if let Some(entry) = me.entries.get(path) {
                return Ok(At::Entry(entry.clone()));
            }
            if me
                .entries
                .range::<str, _>((Bound::Included(dir.as_str()), Bound::Unbounded))
                .next()
                .is_some_and(|(k, _)| k.text().starts_with(&dir))
            {
                return Ok(At::Dir);
            }
            if me.more.is_none() || !me.asked.insert(path.to_owned()) {
                return Ok(At::Nothing);
            }
            let ask = me.more.as_mut().expect("checked");
            let found = ask(path)?;
            me.entries.extend(found.into_iter().map(|(path, entry)| (Key(path), entry)));
        }
    }

    /// Gives `see` every path listed so far.
    pub(crate) fn each(&self, mut see: impl FnMut(&str)) {
        for path in self.0.borrow().entries.keys() {
            see(path.text());
        }
    }

    /// Whether git lists a symlink at `path`.
    pub(crate) fn is_symlink(&self, path: &str) -> anyhow::Result<bool> {
        Ok(matches!(self.at(path)?, At::Entry(Entry::Symlink(_))))
    }

    /// Where `path` leads, following every symlink on the way as the file system does.
    pub fn resolve(&self, path: &str) -> anyhow::Result<Found> {
        let mut todo: VecDeque<String> = path.split('/').map(str::to_owned).collect();
        // From the top of the repository, so that `..` can leave the root and stay inside.
        let mut done: Vec<String> = self.0.borrow().prefix.clone();
        let (mut hops, mut via) = (0, None);
        while let Some(part) = todo.pop_front() {
            match part.as_str() {
                "" | "." => continue,
                ".." => {
                    if done.pop().is_none() {
                        return Ok(Found::Cant(format!("{} leads outside the repository", via.unwrap_or_else(|| path.to_owned()))));
                    }
                    continue;
                }
                _ => done.push(part),
            }
            let here = self.written(&done);
            let last = todo.iter().all(|p| p.is_empty() || p == ".");
            match self.at(&here)? {
                At::Nothing => return Ok(Found::Missing(via)),
                At::Entry(Entry::File) if !last => return Ok(Found::Missing(via)),
                At::Entry(Entry::Submodule) if !last => {
                    return Ok(Found::Cant(format!("{path} is inside the submodule {here}, whose files this repository doesn't have")));
                }
                At::Dir | At::Entry(Entry::File | Entry::Submodule) => {}
                At::Entry(Entry::Symlink(target)) => {
                    let shown = format!("{here} -> {target}");
                    hops += 1;
                    if hops > HOPS {
                        return Ok(Found::Loop(shown));
                    }
                    if target.starts_with('/') {
                        return Ok(Found::Cant(format!("{shown} leads outside the repository")));
                    }
                    if target.is_empty() {
                        return Ok(Found::Missing(Some(shown)));
                    }
                    done.pop();
                    for part in target.split('/').rev() {
                        todo.push_front(part.to_owned());
                    }
                    via = Some(shown);
                }
            }
        }
        let here = self.written(&done);
        Ok(match self.at(&here)? {
            At::Entry(Entry::File) => Found::File(here),
            At::Dir | At::Entry(Entry::Submodule) => Found::Dir(here),
            At::Nothing | At::Entry(Entry::Symlink(_)) => Found::Missing(via),
        })
    }

    /// The path to read for `path`, with every symlink followed. A path git doesn't list is its own, for the reader to say
    /// what it can't read; a symlink that leads nowhere, out of the repository or in a loop is an error.
    pub(crate) fn file(&self, path: &str) -> anyhow::Result<String> {
        if matches!(self.0.borrow().entries.get(path), Some(Entry::File)) {
            return Ok(path.to_owned());
        }
        match self.resolve(path)? {
            Found::File(real) => Ok(real),
            // Below a folder git doesn't list, `..` can't be folded: it may lead anywhere.
            Found::Missing(None) if path.split('/').any(|p| p == "..") => {
                bail!("{path} can't be read: it goes up with `..` from a folder git doesn't list")
            }
            Found::Missing(None) => Ok(path.to_owned()),
            Found::Dir(_) => bail!("{path} is a folder, not a file"),
            Found::Missing(Some(via)) => {
                bail!("{path} leads nowhere: {via} isn't a file git lists or would add (missing, ignored or not a file)")
            }
            Found::Loop(via) => bail!("{path} is a loop of symlinks: {via}"),
            Found::Cant(why) => bail!("{path} can't be read: {why}"),
        }
    }

    /// Why a symlink in `path` is no file to read, or none if it leads to one. What can't be judged is an error.
    pub(crate) fn why_not_file(&self, path: &str) -> anyhow::Result<Option<String>> {
        Ok(match self.resolve(path)? {
            Found::File(_) => None,
            Found::Dir(_) => Some(format!("{path} is a symlink to a folder, not a file")),
            Found::Missing(Some(via)) => Some(format!("{path} leads nowhere: {via} isn't a file git lists or would add")),
            Found::Missing(None) => Some(format!("{path} is not a file git lists")),
            Found::Loop(via) => Some(format!("{path} is a loop of symlinks: {via}")),
            Found::Cant(why) => bail!("{path} can't be judged: {why}"),
        })
    }

    /// Where a link to `path` in Markdown goes: `path` is the one the link names, with `.` and `..` folded out.
    pub(crate) fn target(&self, path: &str) -> anyhow::Result<Found> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        // GitHub shows a symlinked folder as the symlink, and has nothing below it.
        for end in 1..parts.len() {
            let folder = parts[..end].join("/");
            match self.at(&folder)? {
                At::Entry(Entry::Symlink(_)) => {
                    return Ok(Found::Missing(Some(format!("{folder} is a symlink, which GitHub doesn't follow"))));
                }
                At::Entry(Entry::Submodule) => {
                    return Ok(Found::Cant(format!("{path} is inside the submodule {folder}, whose files this repository doesn't have")));
                }
                At::Entry(Entry::File) | At::Nothing => return Ok(Found::Missing(None)),
                At::Dir => {}
            }
        }
        let path = parts.join("/");
        Ok(match self.at(&path)? {
            At::Nothing => Found::Missing(None),
            At::Dir | At::Entry(Entry::Submodule) => Found::Dir(path),
            At::Entry(Entry::File) => Found::File(path),
            At::Entry(Entry::Symlink(_)) => self.resolve(&path)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(entries: &[(&str, Option<&str>)]) -> Tree<'static> {
        Tree::new(entries.iter().map(|(path, target)| ((*path).to_owned(), target.map_or(Entry::File, |t| Entry::Symlink(t.to_owned())))))
    }

    #[test]
    fn a_symlink_leads_where_the_file_system_takes_it() {
        let t = tree(&[
            ("real.txt", None),
            ("d/x.txt", None),
            ("l", Some("real.txt")),
            ("a/up", Some("../real.txt")),
            ("dl", Some("d")),
            ("c1", Some("c2")),
            ("c2", Some("dl/x.txt")),
        ]);
        assert_eq!(t.resolve("l").unwrap(), Found::File("real.txt".into()));
        assert_eq!(t.resolve("a/up").unwrap(), Found::File("real.txt".into()));
        assert_eq!(t.resolve("dl").unwrap(), Found::Dir("d".into()));
        // The file system goes through a symlinked folder, and so does a chain.
        assert_eq!(t.resolve("dl/x.txt").unwrap(), Found::File("d/x.txt".into()));
        assert_eq!(t.resolve("c1").unwrap(), Found::File("d/x.txt".into()));
        assert_eq!(t.file("c1").unwrap(), "d/x.txt");
    }

    #[test]
    fn what_leads_nowhere_says_so() {
        let t = tree(&[("gone", Some("nope")), ("p", Some("q")), ("q", Some("p")), ("self", Some("self")), ("f", None), ("e", Some(""))]);
        assert_eq!(t.resolve("gone").unwrap(), Found::Missing(Some("gone -> nope".into())));
        assert_eq!(t.resolve("e").unwrap(), Found::Missing(Some("e -> ".into())));
        assert_eq!(t.resolve("f/x").unwrap(), Found::Missing(None));
        for looped in ["p", "self"] {
            assert!(matches!(t.resolve(looped).unwrap(), Found::Loop(_)), "{looped}");
            assert!(t.file(looped).unwrap_err().to_string().contains("loop"));
        }
        assert!(t.file("gone").unwrap_err().to_string().contains("gone -> nope"));
        // A path git doesn't list is left to the reader.
        assert_eq!(t.file("ignored.txt").unwrap(), "ignored.txt");
    }

    #[test]
    fn what_leaves_the_repository_is_not_followed() {
        let t = tree(&[
            ("out", Some("../x")),
            ("abs", Some("/etc/hostname")),
            ("a/deep", Some("../../x")),
            ("a/b/ok", Some("../../real")),
            ("real", None),
        ]);
        for path in ["out", "abs", "a/deep"] {
            let Found::Cant(why) = t.resolve(path).unwrap() else { panic!("{path}") };
            assert!(why.contains("outside the repository"), "{why}");
            assert!(t.file(path).is_err());
        }
        assert_eq!(t.resolve("a/b/ok").unwrap(), Found::File("real".into()));
    }

    #[test]
    fn a_submodule_is_a_folder_whose_files_are_not_here() {
        let t = Tree::new([("sub".to_owned(), Entry::Submodule), ("s".to_owned(), Entry::Symlink("sub/x".to_owned()))]);
        assert_eq!(t.resolve("sub").unwrap(), Found::Dir("sub".into()));
        assert!(matches!(t.resolve("sub/x").unwrap(), Found::Cant(_)));
        assert!(matches!(t.resolve("s").unwrap(), Found::Cant(_)));
        assert!(matches!(t.target("sub/x").unwrap(), Found::Cant(_)));
        assert_eq!(t.target("sub").unwrap(), Found::Dir("sub".into()));
    }

    #[test]
    fn a_link_does_not_go_through_a_symlinked_folder_as_github_has_it() {
        let t = tree(&[("d/x.txt", None), ("dl", Some("d")), ("l", Some("d/x.txt"))]);
        assert_eq!(t.target("dl").unwrap(), Found::Dir("d".into()));
        assert_eq!(t.target("l").unwrap(), Found::File("d/x.txt".into()));
        assert!(matches!(t.target("dl/x.txt").unwrap(), Found::Missing(Some(why)) if why.contains("GitHub")));
        assert_eq!(t.target(".").unwrap(), Found::Dir(String::new()));
    }

    #[test]
    fn a_tree_asks_for_what_it_was_not_given_once() {
        let asked = RefCell::new(Vec::new());
        let t = Tree::new([("x/l".to_owned(), Entry::Symlink("../other/a".to_owned()))]).asking(|path| {
            asked.borrow_mut().push(path.to_owned());
            Ok(if path == "other/a" || path == "other" { vec![("other/a".to_owned(), Entry::File)] } else { Vec::new() })
        });
        assert_eq!(t.resolve("x/l").unwrap(), Found::File("other/a".into()));
        assert_eq!(t.resolve("x/l").unwrap(), Found::File("other/a".into()));
        assert_eq!(asked.borrow().len(), 1, "{:?}", asked.borrow());
    }

    #[test]
    fn a_root_below_the_top_may_lead_up_and_stays_inside() {
        let t = Tree::new([("l".to_owned(), Entry::Symlink("../o".to_owned())), ("up".to_owned(), Entry::Symlink("../../x".to_owned()))])
            .within("sub/")
            .asking(|path| Ok(if path == "../o" { vec![("../o".to_owned(), Entry::File)] } else { Vec::new() }));
        assert_eq!(t.resolve("l").unwrap(), Found::File("../o".into()));
        // Back down through the root's own name is the root.
        assert_eq!(t.resolve("../sub/l").unwrap(), Found::File("../o".into()));
        assert!(matches!(t.resolve("up").unwrap(), Found::Cant(_)));
        assert_eq!(t.resolve("..").unwrap(), Found::Dir("..".into()));
    }

    /// Reads of listed paths while resolving `links` links (one in ten to a folder) on a tree of `files` files.
    fn reads_for(files: usize, links: usize) -> u64 {
        // 100 files to a folder, so there are folders to link to.
        let t = Tree::new((0..files).map(|i| (format!("d{}/f{i}.md", i / 100), Entry::File)));
        reads::take();
        for i in 0..links {
            let n = i * 7 % files;
            let found = if i % 10 == 0 { t.target(&format!("d{}", n / 100)) } else { t.target(&format!("d{}/f{n}.md", n / 100)) };
            assert!(matches!(found.unwrap(), Found::File(_) | Found::Dir(_)), "{n}");
        }
        reads::take()
    }

    /// Never wall time: it counts how often the text of a listed path is read. A lookup that scans the paths for a link reads
    /// them all, `files` reads a link, and the count is quadratic (#62: 62 s on 10,000 files and 100,000 links).
    #[test]
    fn a_link_is_found_without_scanning_every_path() {
        for files in [1_000_usize, 10_000] {
            let links = files * 10;
            let reads = reads_for(files, links);
            // Each link takes a few lookups (its folder, then itself), each one a descent of the tree: `log n` reads.
            let bound = links as u64 * 8 * (u64::from(files.ilog2()) + 1);
            assert!(reads <= bound, "{files} files, {links} links: {reads} reads, more than {bound}: a link scans every path");
        }
    }

    #[test]
    fn a_dotdot_below_a_path_git_does_not_list_is_not_read() {
        let t = tree(&[("a/f", None)]);
        assert_eq!(t.file("a/../a/f").unwrap(), "a/f");
        assert!(t.file("ign/../../o").unwrap_err().to_string().contains(".."));
    }
}
