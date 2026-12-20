//! Checks a repository's written rules without compiling anything.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, bail, ensure};
use clap::{Parser, Subcommand};

use repo_rules::{Base, Entry, Found, Rules, Scope, Tree};

#[derive(Parser)]
#[command(name = "repo-rules", version, about, after_help = "Exit codes: 0 clean, 1 a rule is broken, 2 can't check.")]
struct Cli {
    /// The repository to check.
    #[arg(long, short = 'C', default_value = ".")]
    root: PathBuf,
    /// The rules file, relative to the repository.
    #[arg(long, default_value = "repo-rules.toml")]
    rules: PathBuf,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check every rule, or only those named.
    Check {
        /// Check only this rule (repeatable).
        #[arg(long = "rule", value_name = "ID")]
        only: Vec<String>,
        /// The commit to compare with, for rules about change (`ratchet`). There is no default.
        #[arg(long, value_name = "REV")]
        base: Option<String>,
    },
    /// List the rules and why each exists.
    List,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("repo-rules: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let path = cli.root.join(&cli.rules);
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let rules = Rules::parse(&text).with_context(|| format!("{}", path.display()))?;
    let (only, base_rev) = match cli.command {
        Cmd::List => {
            for (id, why) in rules.list() {
                println!("{id}: {why}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Check { only, base } => (only, base),
    };
    let known = rules.list().count();
    if let Some(id) = only.iter().find(|id| !rules.list().any(|(known, _)| known == id.as_str())) {
        bail!("no rule is called `{id}`: see `repo-rules list`");
    }
    // A bad `--base` is an error even when no rule uses it.
    let sha = base_rev.as_deref().map(|rev| resolve(&cli.root, rev)).transpose()?;
    let place = Place::of(&cli.root)?;
    let (paths, tree, skipped) = tracked(&cli.root, &place, &rules.scope(&only)?)?;
    let mut read = BTreeMap::new();
    let mut at_base = BTreeMap::new();
    let mut read_at_base = |path: &str| {
        let sha = sha.as_deref().context("no base")?;
        if !at_base.contains_key(path) {
            at_base.insert(path.to_owned(), show(&cli.root, sha, path)?);
        }
        Ok(at_base[path].clone())
    };
    let base = base_rev.as_deref().map(|rev| Base { rev, read: &mut read_at_base });
    let found = rules.check(
        &only,
        &paths,
        &tree,
        &mut |path| {
            // Read each file once, however many rules look at it.
            if !read.contains_key(path) {
                read.insert(path.to_owned(), read_real(&cli.root, &place, path)?);
            }
            Ok(read[path].clone())
        },
        base,
    )?;
    for p in &found.problems {
        println!("{p}");
    }
    for name in &skipped {
        eprintln!("repo-rules: note: {name} is a symlink to a folder, so no `files` pattern reads it");
    }
    for note in &found.notes {
        eprintln!("repo-rules: note: {note}");
    }
    let checked = if only.is_empty() { known } else { only.len() };
    eprintln!("repo-rules: {checked} rule(s), {} problem(s)", found.problems.len());
    Ok(if found.problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

/// Runs git in `root` and returns what it printed.
fn git(root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    // `-C` alone says which repository. A git hook exports GIT_DIR and friends, which would override it and
    // read another repository's files. GIT_NO_LAZY_FETCH keeps a partial clone from fetching: the tool never does.
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_NO_LAZY_FETCH", "1")
        // A path that starts with `:` is a path, not a pattern.
        .env("GIT_LITERAL_PATHSPECS", "1")
        .output()
        .context("start git")?;
    ensure!(out.status.success(), "git {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    Ok(out.stdout)
}

/// The commit `rev` names. It is never fetched: a shallow checkout may not have it.
fn resolve(root: &Path, rev: &str) -> anyhow::Result<String> {
    let commit = format!("{rev}^{{commit}}");
    let sha = git(root, &["rev-parse", "--verify", "--end-of-options", &commit])
        .with_context(|| format!("`--base {rev}` is not a commit here (is the checkout shallow? fetch more history)"))?;
    Ok(String::from_utf8_lossy(&sha).trim().to_owned())
}

/// A file's text in a commit, or none if the commit doesn't have it. `path` is relative to `root`, which
/// may be below the top of the repository.
fn show(root: &Path, sha: &str, path: &str) -> anyhow::Result<Option<String>> {
    let prefix = String::from_utf8(git(root, &["rev-parse", "--show-prefix"])?).context("a directory name isn't UTF-8")?;
    let full = format!("{}{path}", prefix.trim_end_matches('\n'));
    // From the top down: behind a symlink or a submodule the file may have existed, so it isn't new.
    for (end, _) in full.match_indices('/').chain([(full.len(), "")]) {
        let (part, last) = (&full[..end], end == full.len());
        let entry = git(root, &["ls-tree", "--full-tree", "-z", sha, "--", part])?;
        let (is_file, is_dir) = (entry.starts_with(b"100"), entry.starts_with(b"040000"));
        if entry.is_empty() || (is_file && !last) {
            return Ok(None);
        }
        ensure!(if last { is_file } else { is_dir }, "{part} at {sha} is a symlink, a submodule or a directory, not a file");
    }
    // Git stores what a filter such as LFS made of the file, which needn't hold the number.
    let attr = git(root, &["check-attr", "-z", "--source", sha, "filter", "--", path])?;
    let filter = attr.split(|&b| b == 0).nth(2).context("git check-attr said nothing")?;
    ensure!(matches!(filter, b"unspecified" | b"unset"), "{full} at {sha} goes through a git filter, so it can't be compared");
    let text = git(root, &["cat-file", "blob", &format!("{sha}:{full}")])?;
    Ok(Some(String::from_utf8_lossy(&text).into_owned()))
}

/// Where the repository's top is, and the way down from it to the root, for reading what a symlink leads to above the root.
struct Place {
    top: PathBuf,
    /// The folders from the top to the root.
    prefix: Vec<String>,
}

impl Place {
    fn of(root: &Path) -> anyhow::Result<Self> {
        let text = |args: &[&str]| String::from_utf8(git(root, args)?).context("a directory name isn't UTF-8");
        let prefix = text(&["rev-parse", "--show-prefix"])?;
        let top = text(&["rev-parse", "--show-toplevel"])?;
        Ok(Place {
            top: PathBuf::from(top.trim_end_matches('\n')),
            prefix: prefix.trim_end().split('/').filter(|p| !p.is_empty()).map(str::to_owned).collect(),
        })
    }
}

/// The text of a file, which is no symlink and has none above it: the tree has followed those, and one it doesn't
/// list is not followed here. `path` may go up from the root, as far as the top of the repository, and only at its start;
/// a `..` anywhere else is refused, so nothing outside the repository is read.
fn read_real(root: &Path, place: &Place, path: &str) -> anyhow::Result<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let ups = parts.iter().take_while(|p| **p == "..").count();
    ensure!(ups <= place.prefix.len(), "read {path}: it leaves the repository");
    ensure!(!parts[ups..].contains(&".."), "read {path}: `..` below a name is not followed");
    let mut at = if ups == 0 {
        root.to_path_buf()
    } else {
        place.prefix[..place.prefix.len() - ups].iter().fold(place.top.clone(), |at, p| at.join(p))
    };
    for part in &parts[ups..] {
        at.push(part);
        let meta = at.symlink_metadata().with_context(|| format!("read {path}"))?;
        ensure!(!meta.file_type().is_symlink(), "read {path}: {part} is a symlink that git doesn't list, so it is not followed");
    }
    let bytes = std::fs::read(at).with_context(|| format!("read {path}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether this checkout writes a symlink as one. Git says no (`core.symlinks=false`) where the file system has none.
fn writes_symlinks(root: &Path) -> anyhow::Result<bool> {
    let out = git(root, &["config", "--type=bool", "--default", "true", "core.symlinks"])?;
    Ok(String::from_utf8_lossy(&out).trim() != "false")
}

/// What git lists under the `pathspecs` (everywhere if none): tracked files, and new ones it doesn't ignore. The two are
/// asked for apart, so that no name can pass for a line of the other's listing. The disk says what each is. A tracked file
/// that was deleted is gone, and so is a folder.
fn listing(root: &Path, pathspecs: &[&str]) -> anyhow::Result<Vec<(String, Entry)>> {
    let ask = |kind: &[&'static str]| {
        let mut args = vec!["ls-files", "-z"];
        args.extend(kind);
        args.push("--");
        args.extend(pathspecs);
        git(root, &args)
    };
    let tracked = ask(&["--cached", "--stage"])?;
    let new = ask(&["--others", "--exclude-standard"])?;
    // `<mode> <object> <stage>\t<name>`: a file in conflict has one line for each stage, and is one entry.
    let mut items: BTreeMap<&str, Option<(&str, &str)>> = BTreeMap::new();
    for item in tracked.split(|&b| b == 0).filter(|item| !item.is_empty()) {
        let item = std::str::from_utf8(item).context("a file name isn't UTF-8")?;
        let (meta, name) = item.split_once('\t').with_context(|| format!("git ls-files printed `{item}`"))?;
        let mut meta = meta.split(' ');
        let (mode, oid) = (meta.next().unwrap_or_default(), meta.next().unwrap_or_default());
        items.entry(name).or_insert(Some((mode, oid)));
    }
    for name in new.split(|&b| b == 0).filter(|name| !name.is_empty()) {
        items.entry(std::str::from_utf8(name).context("a file name isn't UTF-8")?).or_insert(None);
    }
    let mut found = Vec::new();
    for (name, staged) in items {
        let Ok(meta) = root.join(name).symlink_metadata() else { continue };
        let entry = if staged.is_some_and(|(mode, _)| mode == "160000") {
            Entry::Submodule
        } else if meta.file_type().is_symlink() {
            let target = std::fs::read_link(root.join(name)).with_context(|| format!("read the symlink {name}"))?;
            Entry::Symlink(target.into_os_string().into_string().map_err(|_| anyhow::anyhow!("the target of {name} isn't UTF-8"))?)
        } else if let (true, Some(("120000", oid))) = (meta.is_file(), staged) {
            if writes_symlinks(root)? {
                // This checkout has symlinks, and a regular file took the place of one: it is a file now, as `git add` will have it.
                Entry::File
            } else {
                // Git has a symlink, and this checkout wrote it as a small file holding its target (`core.symlinks` is off).
                let text = std::fs::read(root.join(name)).with_context(|| format!("read {name}"))?;
                let blob = git(root, &["cat-file", "blob", oid])?;
                ensure!(text == blob, "{name} is a symlink in git but a file with other text here: can't tell where it leads");
                Entry::Symlink(String::from_utf8(text).with_context(|| format!("the target of {name} isn't UTF-8"))?)
            }
        } else if meta.is_file() {
            Entry::File
        } else {
            continue;
        };
        found.push((name.to_owned(), entry));
    }
    Ok(found)
}

/// The files in scope that git tracks, and new ones it doesn't ignore, so a rule also holds before `git add`; and the
/// tree of what git lists, to follow symlinks through. A symlink to a file is a file, and one to a folder is none.
///  The symlinks to a folder that the scope matches are named as the third part, to say they were left out.
fn tracked(root: &Path, place: &Place, scope: &Scope) -> anyhow::Result<(Vec<String>, Tree<'static>, Vec<String>)> {
    let prefix = place.prefix.join("/");
    // With no files in scope, a rule may still read one by name: the tree asks git about it.
    let ask = |root: &Path| {
        let root = root.to_path_buf();
        move |path: &str| listing(&root, &[path])
    };
    if scope.under.is_empty() {
        return Ok((Vec::new(), Tree::new([]).within(&prefix).asking(ask(root)), Vec::new()));
    }
    let mut pathspecs: Vec<&str> = Vec::new();
    // Looking for new files walks every folder git is asked about, so ask only about those the rules name.
    let everywhere = scope.under.iter().any(String::is_empty);
    if !everywhere {
        pathspecs.extend(scope.under.iter().map(String::as_str));
        // A name at the top makes git walk down from there and print each name as the disk has it. Asked about one
        // folder alone, it repeats what it was asked, and where case doesn't count `CI/x` passes for a new file.
        pathspecs.push("repo-rules.toml");
    }
    let mut listed = listing(root, &pathspecs)?;
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    let tree = Tree::new(listed.clone()).within(&prefix);
    // What the listing leaves out is asked for when a symlink leads there.
    let tree = if everywhere && place.prefix.is_empty() { tree } else { tree.asking(ask(root)) };
    let (mut paths, mut skipped) = (Vec::new(), Vec::new());
    for (name, entry) in listed.iter().filter(|(name, _)| scope.has(name)) {
        // A submodule is no file. A symlink to a folder is none either; one that leads nowhere is read as a file, to say so.
        if matches!(entry, Entry::Submodule) {
            continue;
        }
        if matches!(entry, Entry::Symlink(_)) && matches!(tree.resolve(name)?, Found::Dir(_)) {
            skipped.push(name.clone());
        } else {
            paths.push(name.clone());
        }
    }
    Ok((paths, tree, skipped))
}
