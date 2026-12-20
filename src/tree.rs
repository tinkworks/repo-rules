//! What git lists at each path, and where its symlinks lead.
//!
//! A symlink leads where the file system would take it, except that it never leaves the repository (a target
//! outside is not read, not judged) and only what git lists, or would add, is there: an ignored target is none.
//! A link written in Markdown is resolved as GitHub does, which doesn't follow a symlinked folder in the middle of
//! a path (it shows the symlink where the path goes on).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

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
    entries: BTreeMap<String, Entry>,
    asked: BTreeSet<String>,
    more: Option<Box<More<'a>>>,
}

impl<'a> Tree<'a> {
    /// A tree of exactly these entries.
    pub fn new(entries: impl IntoIterator<Item = (String, Entry)>) -> Self {
        Tree(RefCell::new(Inner { entries: entries.into_iter().collect(), asked: BTreeSet::new(), more: None }))
    }

    /// Asks `more` about a path the entries don't have, for a caller that listed only part of the repository.
    #[must_use]
    pub fn asking(self, more: impl FnMut(&str) -> anyhow::Result<Vec<(String, Entry)>> + 'a) -> Self {
        self.0.borrow_mut().more = Some(Box::new(more));
        self
    }

    fn at(&self, path: &str) -> anyhow::Result<At> {
        let mut me = self.0.borrow_mut();
        if path.is_empty() {
            return Ok(At::Dir);
        }
        let dir = format!("{path}/");
        loop {
            if let Some(entry) = me.entries.get(path) {
                return Ok(At::Entry(entry.clone()));
            }
            if me.entries.range(dir.clone()..).next().is_some_and(|(k, _)| k.starts_with(&dir)) {
                return Ok(At::Dir);
            }
            if me.more.is_none() || !me.asked.insert(path.to_owned()) {
                return Ok(At::Nothing);
            }
            let ask = me.more.as_mut().expect("checked");
            let found = ask(path)?;
            me.entries.extend(found);
        }
    }

    /// Whether git lists a symlink at `path`.
    pub(crate) fn is_symlink(&self, path: &str) -> anyhow::Result<bool> {
        Ok(matches!(self.at(path)?, At::Entry(Entry::Symlink(_))))
    }

    /// Where `path` leads, following every symlink on the way as the file system does.
    pub fn resolve(&self, path: &str) -> anyhow::Result<Found> {
        let mut todo: VecDeque<String> = path.split('/').map(str::to_owned).collect();
        let mut done: Vec<String> = Vec::new();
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
            let here = done.join("/");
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
        let here = done.join("/");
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
            Found::Missing(None) => Ok(path.to_owned()),
            Found::Dir(_) => bail!("{path} is a folder, not a file"),
            Found::Missing(Some(via)) => {
                bail!("{path} leads nowhere: {via} isn't a file git lists or would add (missing, ignored or not a file)")
            }
            Found::Loop(via) => bail!("{path} is a loop of symlinks: {via}"),
            Found::Cant(why) => bail!("{path} can't be read: {why}"),
        }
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
}
