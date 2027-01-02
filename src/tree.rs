//! What git lists at each path, and where its symlinks lead.
//!
//! A symlink leads where the file system would take it, except that it never leaves the repository (a target
//! outside is not read, not judged) and only what git lists, or would add, is there: an ignored target is none.
//! A link written in Markdown is resolved as GitHub does, which doesn't follow a symlinked folder in the middle of
//! a path (it shows the symlink where the path goes on).

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;

use anyhow::bail;

/// How far a symlink is followed. Each one is walked once, whatever leads to it, so all of them together take no more than
/// `names` steps for each symlink there is. Tests use small ones.
#[derive(Clone, Copy)]
struct Limits {
    /// Symlinks on the way from a path to what it leads to.
    hops: usize,
    /// Bytes of a symlink's target.
    bytes: usize,
    /// Names in a symlink's target, `.` and `..` among them.
    names: usize,
}

impl Limits {
    const USUAL: Self = Self {
        // The file system's own limit.
        hops: 40,
        // The longest path that Linux takes, so no checkout there has a longer target.
        bytes: 4096,
        // Several times as deep as people nest folders.
        names: 64,
    };
}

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
    /// A symlink that is not followed to its end, as its target is too long or there are too many after it. Which, and why.
    Long(String),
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
#[derive(Clone, Copy)]
enum At {
    Nothing,
    Dir,
    File,
    Symlink,
    Submodule,
}

/// Where a symlink leads, once every one on the way is followed. The texts are shared: many may lead to one place.
#[derive(Clone)]
enum Led {
    /// To what is at this path from the top of the repository, through so many symlinks, this last one (as `link -> target`).
    To {
        real: Arc<str>,
        hops: usize,
        via: Arc<str>,
    },
    Not(Not),
}

/// Why a path leads to nothing here.
#[derive(Clone)]
enum Not {
    Missing(Option<Arc<str>>),
    Loop(Arc<str>),
    Long(Arc<str>),
    /// Out of the repository, through this symlink if it was one.
    Outside(Option<Arc<str>>),
    /// Into this submodule.
    Inside(Arc<str>),
}

/// A path on its way through the tree.
struct Walk {
    /// The symlink whose target it is, or none for the path that was asked for.
    link: Option<String>,
    path: String,
    /// How much of `path` is done.
    at: usize,
    /// Where it is, from the top of the repository, so that `..` can leave the root and stay inside. No symlink is left in it.
    real: String,
    hops: usize,
    via: Option<Arc<str>>,
}

/// How far a [`Walk`] came.
enum Came {
    /// To a symlink that must be walked first.
    Before(String),
    End(Led),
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
    limits: Limits,
    /// Where each symlink that was walked leads.
    led: HashMap<String, Led>,
    /// The places symlinks lead to, each once.
    reals: HashSet<Arc<str>>,
    /// The last path found with nothing but folders on it, so that the next one in there isn't looked up name by name.
    folder: String,
}

impl<'a> Tree<'a> {
    /// A tree of exactly these entries.
    pub fn new(entries: impl IntoIterator<Item = (String, Entry)>) -> Self {
        Tree(RefCell::new(Inner {
            entries: entries.into_iter().map(|(path, entry)| (Key(path), entry)).collect(),
            asked: BTreeSet::new(),
            more: None,
            prefix: Vec::new(),
            limits: Limits::USUAL,
            led: HashMap::new(),
            reals: HashSet::new(),
            folder: String::new(),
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
    fn written(&self, full: &str) -> String {
        let me = self.0.borrow();
        if me.prefix.is_empty() {
            return full.to_owned();
        }
        let full: Vec<&str> = full.split('/').filter(|p| !p.is_empty()).collect();
        let common = me.prefix.iter().zip(&full).take_while(|(a, b)| a == *b).count();
        let ups = std::iter::repeat_n("..", me.prefix.len() - common);
        ups.chain(full[common..].iter().copied()).collect::<Vec<_>>().join("/")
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
        let mut dir = String::new();
        loop {
            if let Some(entry) = me.entries.get(path) {
                return Ok(match entry {
                    Entry::File => At::File,
                    Entry::Symlink(_) => At::Symlink,
                    Entry::Submodule => At::Submodule,
                });
            }
            if dir.is_empty() {
                dir = format!("{path}/");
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
        Ok(matches!(self.at(path)?, At::Symlink))
    }

    /// How much of `path` is known to be nothing but folders: the names it has in common with the last such path.
    fn known(&self, path: &str) -> usize {
        let me = self.0.borrow();
        let same = path.bytes().zip(me.folder.bytes()).take_while(|(a, b)| a == b).count();
        let ends = |text: &str| text.len() == same || text.as_bytes()[same] == b'/';
        if ends(path) && ends(&me.folder) { same } else { path.as_bytes()[..same].iter().rposition(|b| *b == b'/').unwrap_or(0) }
    }

    /// Remembers that there are nothing but folders on `path`. One with `..` is not of use: it can be written in two ways.
    fn learn(&self, path: &str) {
        let mut me = self.0.borrow_mut();
        if me.folder != path && !path.split('/').any(|p| p == "..") {
            path.clone_into(&mut me.folder);
        }
    }

    /// Where `path` leads, following every symlink on the way as the file system does.
    pub fn resolve(&self, path: &str) -> anyhow::Result<Found> {
        let known = self.known(path);
        let mut real = self.0.borrow().prefix.join("/");
        push(&mut real, &path[..known]);
        // The path, and above it each symlink that the one below waits for.
        let mut walks = vec![Walk { link: None, path: path.to_owned(), at: known, real, hops: 0, via: None }];
        let mut open = HashSet::new();
        loop {
            let Some(walk) = walks.last_mut() else { bail!("{path} leads nowhere") };
            let led = match self.go_on(walk)? {
                Came::Before(link) => {
                    let shown = match self.target_of(&link) {
                        Ok(target) => {
                            let shown: Arc<str> = format!("{link} -> {target}").into();
                            if open.contains(&link) {
                                Err(Not::Loop(shown))
                            } else if target.starts_with('/') {
                                Err(Not::Outside(Some(shown)))
                            } else if target.is_empty() {
                                Err(Not::Missing(Some(shown)))
                            } else {
                                Ok((target, shown))
                            }
                        }
                        Err(why) => Err(Not::Long(why.into())),
                    };
                    match shown {
                        Ok((target, shown)) => {
                            let real = walk.real.clone();
                            open.insert(link.clone());
                            walks.push(Walk { link: Some(link), path: target, at: 0, real, hops: 1, via: Some(shown) });
                        }
                        Err(not) => {
                            self.0.borrow_mut().led.insert(link, Led::Not(not));
                        }
                    }
                    continue;
                }
                Came::End(led) => led,
            };
            let Some(walk) = walks.pop() else { continue };
            if let Some(link) = walk.link {
                open.remove(&link);
                self.0.borrow_mut().led.insert(link, led);
                continue;
            }
            return Ok(match led {
                Led::To { real, via, .. } => {
                    let here = self.written(&real);
                    match self.at(&here)? {
                        At::File => Found::File(here),
                        At::Dir | At::Submodule => Found::Dir(here),
                        At::Nothing | At::Symlink => Found::Missing(Some(via.to_string()).filter(|via| !via.is_empty())),
                    }
                }
                Led::Not(Not::Missing(via)) => Found::Missing(via.map(|via| via.to_string())),
                Led::Not(Not::Loop(shown)) => Found::Loop(shown.to_string()),
                Led::Not(Not::Long(why)) => Found::Long(why.to_string()),
                Led::Not(Not::Outside(via)) => Found::Cant(format!("{} leads outside the repository", via.as_deref().unwrap_or(path))),
                Led::Not(Not::Inside(submodule)) => {
                    Found::Cant(format!("{path} is inside the submodule {submodule}, whose files this repository doesn't have"))
                }
            });
        }
    }

    /// Walks until the end, or to a symlink that nobody walked yet.
    fn go_on(&self, walk: &mut Walk) -> anyhow::Result<Came> {
        let not = |not| Ok(Came::End(Led::Not(not)));
        while walk.at < walk.path.len() {
            let rest = &walk.path[walk.at..];
            let (name, next) = rest.find('/').map_or((rest, walk.path.len()), |end| (&rest[..end], walk.at + end + 1));
            match name {
                "" | "." => {
                    walk.at = next;
                    continue;
                }
                ".." => {
                    if walk.real.is_empty() {
                        return not(Not::Outside(walk.via.clone()));
                    }
                    walk.real.truncate(walk.real.rfind('/').unwrap_or(0));
                    walk.at = next;
                    continue;
                }
                _ => {}
            }
            let last = walk.path[next..].split('/').all(|p| p.is_empty() || p == ".");
            let above = walk.real.len();
            push(&mut walk.real, name);
            let mut here = self.written(&walk.real);
            let mut at = self.at(&here)?;
            if matches!(at, At::Symlink) {
                let Some(led) = self.0.borrow().led.get(&here).cloned() else {
                    walk.real.truncate(above);
                    return Ok(Came::Before(here));
                };
                let (real, hops, via) = match led {
                    Led::To { real, hops, via } => (real, hops, via),
                    Led::Not(why) => return not(why),
                };
                walk.hops += hops;
                let most = self.0.borrow().limits.hops;
                if walk.hops > most {
                    let from = walk.link.as_deref().unwrap_or(&walk.path);
                    return not(Not::Long(format!("{from} with more than {most} symlinks to follow").into()));
                }
                (*real).clone_into(&mut walk.real);
                walk.via = Some(via);
                here = self.written(&walk.real);
                at = self.at(&here)?;
            } else if walk.link.is_none() && walk.via.is_none() && matches!(at, At::Dir) {
                self.learn(&here);
            }
            match at {
                At::Nothing | At::Symlink => return not(Not::Missing(walk.via.clone())),
                At::File if !last => return not(Not::Missing(walk.via.clone())),
                At::Submodule if !last => return not(Not::Inside(here.into())),
                At::Dir | At::File | At::Submodule => {}
            }
            walk.at = next;
        }
        let mut me = self.0.borrow_mut();
        let real = me.reals.get(walk.real.as_str()).cloned().unwrap_or_else(|| walk.real.as_str().into());
        if walk.link.is_some() {
            me.reals.insert(Arc::clone(&real));
        }
        Ok(Came::End(Led::To { real, hops: walk.hops, via: walk.via.clone().unwrap_or_default() }))
    }

    /// The target of the symlink at `path`, or why it is too long to follow.
    fn target_of(&self, path: &str) -> Result<String, String> {
        let me = self.0.borrow();
        let target = match me.entries.get(path) {
            Some(Entry::Symlink(target)) => target.as_str(),
            _ => "",
        };
        if target.len() > me.limits.bytes {
            return Err(format!("{path} with a target of more than {} bytes", me.limits.bytes));
        }
        if target.split('/').filter(|name| !name.is_empty()).count() > me.limits.names {
            return Err(format!("{path} with a target of more than {} names", me.limits.names));
        }
        Ok(target.to_owned())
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
            Found::Long(why) => bail!("{path} leads nowhere: {why}"),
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
            Found::Long(why) => Some(format!("{path} leads nowhere: {why}")),
            Found::Cant(why) => bail!("{path} can't be judged: {why}"),
        })
    }

    /// Where a link to `path` in Markdown goes: `path` is the one the link names, with `.` and `..` folded out.
    pub(crate) fn target(&self, path: &str) -> anyhow::Result<Found> {
        let path = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect::<Vec<_>>().join("/");
        let known = self.known(&path);
        // GitHub shows a symlinked folder as the symlink, and has nothing below it.
        for (end, _) in path.match_indices('/').filter(|(end, _)| *end > known) {
            let folder = &path[..end];
            match self.at(folder)? {
                At::Symlink => {
                    return Ok(Found::Missing(Some(format!("{folder} is a symlink, which GitHub doesn't follow"))));
                }
                At::Submodule => {
                    return Ok(Found::Cant(format!("{path} is inside the submodule {folder}, whose files this repository doesn't have")));
                }
                At::File | At::Nothing => return Ok(Found::Missing(None)),
                At::Dir => self.learn(folder),
            }
        }
        Ok(match self.at(&path)? {
            At::Nothing => Found::Missing(None),
            At::Dir | At::Submodule => Found::Dir(path),
            At::File => Found::File(path),
            At::Symlink => self.resolve(&path)?,
        })
    }
}

/// Goes down from the folder `path` to `name`, which may be several names.
fn push(path: &mut String, name: &str) {
    if !path.is_empty() && !name.is_empty() {
        path.push('/');
    }
    path.push_str(name);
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

    /// A tree that follows no more than `hops` symlinks, with targets of no more than `bytes` and `names`.
    fn within(hops: usize, bytes: usize, names: usize, entries: &[(&str, Option<&str>)]) -> Tree<'static> {
        let tree = tree(entries);
        tree.0.borrow_mut().limits = Limits { hops, bytes, names };
        tree
    }

    fn long(why: &str) -> Found {
        Found::Long(why.to_owned())
    }

    #[test]
    fn a_target_is_followed_up_to_its_longest() {
        let entries = [("d/f", None), ("b4", Some("d//f")), ("b5", Some("./d/f")), ("n3", Some("././d/f"))];
        let t = within(9, 4, 9, &entries);
        assert_eq!(t.resolve("b4").unwrap(), Found::File("d/f".into()));
        assert_eq!(t.resolve("b5").unwrap(), long("b5 with a target of more than 4 bytes"));
        let t = within(9, 99, 3, &entries);
        assert_eq!(t.resolve("b5").unwrap(), Found::File("d/f".into()));
        assert_eq!(t.resolve("n3").unwrap(), long("n3 with a target of more than 3 names"));
        // It is never a file to read, and never good to link to.
        assert!(t.file("n3").unwrap_err().to_string().contains("leads nowhere: n3 with a target"));
        assert!(t.why_not_file("n3").unwrap().unwrap().contains("leads nowhere: n3 with a target"));
        assert_eq!(t.target("n3").unwrap(), long("n3 with a target of more than 3 names"));
    }

    #[test]
    fn a_chain_is_followed_up_to_its_longest_in_any_order() {
        let entries = [("f", None), ("a", Some("b")), ("b", Some("c")), ("c", Some("f")), ("d", Some("a/../f"))];
        for order in [["a", "b", "c"], ["c", "b", "a"], ["b", "a", "c"]] {
            let (three, two) = (within(3, 99, 9, &entries), within(2, 99, 9, &entries));
            for path in order {
                assert_eq!(three.resolve(path).unwrap(), Found::File("f".into()), "{path}");
                let want = if path == "a" { long("a with more than 2 symlinks to follow") } else { Found::File("f".into()) };
                assert_eq!(two.resolve(path).unwrap(), want, "{path}");
            }
        }
        // The usual limit is the file system's.
        let names: Vec<String> = (0..=41).map(|i| format!("l{i}")).collect();
        let chain = |len: usize| {
            Tree::new((0..len).map(|i| (names[i].clone(), Entry::Symlink(names[i + 1].clone()))).chain([(names[len].clone(), Entry::File)]))
        };
        assert_eq!(chain(40).resolve("l0").unwrap(), Found::File("l40".into()));
        assert_eq!(chain(41).resolve("l0").unwrap(), long("l0 with more than 40 symlinks to follow"));
    }

    #[test]
    fn what_a_link_was_found_to_lead_to_holds_on_the_way_to_more() {
        let t = tree(&[
            ("d/x", None),
            ("f", None),
            ("dl", Some("d")),
            ("fl", Some("f")),
            ("x", Some("dl/x")),
            ("y", Some("fl/x")),
            ("z", Some("dl/../f")),
        ]);
        for _ in 0..2 {
            assert_eq!(t.resolve("dl").unwrap(), Found::Dir("d".into()));
            assert_eq!(t.resolve("x").unwrap(), Found::File("d/x".into()));
            assert_eq!(t.resolve("z").unwrap(), Found::File("f".into()));
            assert_eq!(t.resolve("y").unwrap(), Found::Missing(Some("fl -> f".into())), "a file has nothing below it");
            assert_eq!(t.resolve("dl/gone").unwrap(), Found::Missing(Some("dl -> d".into())));
            assert_eq!(t.resolve("d/../dl/x").unwrap(), Found::File("d/x".into()));
        }
    }

    #[test]
    fn a_link_is_walked_once_however_many_lead_to_it() {
        let chain: Vec<String> = (0..=30).map(|i| format!("c{i}")).collect();
        let many: Vec<String> = (0..500).map(|i| format!("m{i}")).collect();
        let mut entries = vec![("c30", None)];
        entries.extend(chain.windows(2).map(|pair| (pair[0].as_str(), Some(pair[1].as_str()))));
        entries.extend(many.iter().map(|m| (m.as_str(), Some("c0"))));
        let t = tree(&entries);
        reads::take();
        for m in &many {
            assert_eq!(t.target(m).unwrap(), Found::File("c30".into()));
        }
        let reads = reads::take();
        // A few lookups each, of about `log n` reads.
        assert!(reads < 500 * 100, "{reads} reads");
    }

    #[test]
    fn a_deep_folder_is_looked_up_once_for_all_that_is_in_it() {
        let deep = vec!["d"; 200].join("/");
        let t = Tree::new((0..2).map(|i| (format!("{deep}/f{i}"), Entry::File)));
        reads::take();
        for i in 0..1000 {
            assert_eq!(matches!(t.target(&format!("{deep}/f{i}")).unwrap(), Found::File(_)), i < 2);
            assert_eq!(matches!(t.resolve(&format!("{deep}/f{i}")).unwrap(), Found::File(_)), i < 2);
        }
        let reads = reads::take();
        assert!(reads < 2000 * 20, "{reads} reads");
        // A folder with a name that only starts alike is another one.
        assert_eq!(t.target(&format!("{deep}d")).unwrap(), Found::Missing(None));
        assert_eq!(t.target(&deep).unwrap(), Found::Dir(deep));
    }

    #[test]
    fn a_dotdot_below_a_path_git_does_not_list_is_not_read() {
        let t = tree(&[("a/f", None)]);
        assert_eq!(t.file("a/../a/f").unwrap(), "a/f");
        assert!(t.file("ign/../../o").unwrap_err().to_string().contains(".."));
    }
}
