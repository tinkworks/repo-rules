//! Checks a repository's written rules without compiling anything.

mod net;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread::{self, ScopedJoinHandle};

use anyhow::{Context, bail, ensure};
use clap::{Parser, Subcommand};

use repo_rules::{Base, Change, Checked, Entry, Found, Rules, Scope, Sites, Tree, Visited};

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
        /// The commit to compare with, for rules about change (`ratchet`, and `forbid` with `may`). There is no default.
        #[arg(long, value_name = "REV")]
        base: Option<String>,
        /// Also fetch the links to other sites, for `link` rules with `external`. It needs curl and a network.
        #[arg(long)]
        external: bool,
    },
    /// List the rules and why each exists.
    List {
        /// Also count, over the whole repository, the lines each `forbid` with `may = "not-grow"` finds in each file.
        #[arg(long)]
        counts: bool,
    },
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
    let mut rules = Rules::parse(&text).with_context(|| format!("{}", path.display()))?;
    let (only, base_rev, external) = match cli.command {
        Cmd::List { counts: true } => return counts(&cli.root, &rules),
        Cmd::List { counts: false } => {
            for (id, why) in rules.list() {
                println!("{id}: {why}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Cmd::Check { only, base, external } => (only, base, external),
    };
    if !external {
        rules.only_count_links();
    }
    let known = rules.list().count();
    if let Some(id) = only.iter().find(|id| !rules.list().any(|(known, _)| known == id.as_str())) {
        bail!("no rule is called `{id}`: see `repo-rules list`");
    }
    // Starting git costs more than most of its answers, so what doesn't depend on another answer is asked at once. The
    // errors come out in this order whichever is first: a bad `--base` is one even when no rule uses it.
    let scope = rules.scope(&only);
    let (sha, place, listed) = thread::scope(|threads| {
        let sha = base_rev.as_deref().map(|rev| threads.spawn(|| resolve(&cli.root, rev)));
        let place = threads.spawn(|| Place::of(&cli.root));
        let listed = scope.as_ref().ok().map(|scope| listed(&cli.root, scope));
        (sha.map(joined), joined(place), listed)
    });
    let (sha, place, scope) = (sha.transpose()?, place?, scope?);
    let (listed, new) = listed.context("no scope")??;
    let (paths, tree, skipped) = tracked(&cli.root, &place, &scope, listed)?;
    let mut read = BTreeMap::new();
    let mut at_base = BTreeMap::new();
    let mut read_at_base = |path: &str| {
        let sha = sha.as_deref().context("no base")?;
        if !at_base.contains_key(path) {
            at_base.insert(path.to_owned(), show(&cli.root, &place, sha, path)?);
        }
        Ok(at_base[path].clone())
    };
    let mut changes = |wanted: &dyn Fn(&str) -> bool| changes(&cli.root, sha.as_deref().context("no base")?, &scope, &new, wanted);
    let base = base_rev.as_deref().map(|rev| Base { rev, read: &mut read_at_base, changes: &mut changes });
    let mut found = rules.check(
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
    found.notes_before(skipped.iter().map(|name| format!("{name} is a symlink to a folder, so no `files` pattern reads it")));
    ensure!(!external || !found.sites.is_empty(), "`--external`: no rule that was checked has `external`");
    for sites in std::mem::take(&mut found.sites) {
        if external {
            found.add(visit(&cli.root, &sites).with_context(|| format!("rule `{}`", sites.id()))?);
        } else {
            found.note(&format!("[{}] {} link(s) to other sites were not fetched: `--external` does", sites.id(), sites.count()));
        }
    }
    let checked = if only.is_empty() { known } else { only.len() };
    Ok(ExitCode::from(report(&found, checked, &mut std::io::stdout().lock(), &mut std::io::stderr().lock())?))
}

/// Writes what `checked` rules found, and how much of it is left out: problems to `out`, the rest to `err`. Gives the exit code.
fn report(found: &Checked, checked: usize, out: &mut impl Write, err: &mut impl Write) -> anyhow::Result<u8> {
    for p in &found.problems {
        writeln!(out, "{p}")?;
    }
    for note in &found.notes {
        writeln!(err, "repo-rules: note: {note}")?;
    }
    for (left_out, what) in [(found.notes_left_out, "note(s)"), (found.problems_left_out, "problem(s)")] {
        if left_out > 0 {
            writeln!(err, "repo-rules: {left_out} more {what} not shown: there are too many")?;
        }
    }
    let problems = found.problems.len() + found.problems_left_out;
    writeln!(err, "repo-rules: {checked} rule(s), {problems} problem(s)")?;
    Ok(u8::from(problems > 0))
}

/// Fetches the links of a rule to other sites, and says which are broken.
fn visit(root: &Path, sites: &Sites) -> anyhow::Result<Visited> {
    let file = sites.cache_file().map(|file| {
        // A cache in a commit could say that any link is good. Git also refuses a path that leads through a symlink.
        ignored(root, file).with_context(|| format!("the cache `{file}` must be a file that git ignores: add it to .gitignore"))?;
        Ok::<_, anyhow::Error>(root.join(file))
    });
    let file = file.transpose()?;
    let mut cache = file.as_deref().map(net::load).transpose()?.unwrap_or_default();
    let visited = sites.visit(&net::fetch, &mut cache, net::now()?)?;
    if let Some(file) = &file {
        net::save(file, &mut cache, sites)?;
    }
    eprintln!("repo-rules: [{}] {} page(s) fetched, {} known from the cache", sites.id(), visited.fetched, visited.cached);
    Ok(visited)
}

/// Prints the rules, and under each that may not grow the lines it finds in each file, the most first.
fn counts(root: &Path, rules: &Rules) -> anyhow::Result<ExitCode> {
    let ids: Vec<String> = rules.counted().map(str::to_owned).collect();
    ensure!(!ids.is_empty(), "no `forbid` has `may = \"not-grow\"`, so there is nothing to count");
    let place = Place::of(root)?;
    let scope = rules.scope(&ids)?;
    let (paths, tree, _) = tracked(root, &place, &scope, listed(root, &scope)?.0)?;
    // Read each file once, however many rules count in it.
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    let mut read = |path: &str| {
        if !texts.contains_key(path) {
            texts.insert(path.to_owned(), read_real(root, &place, path)?);
        }
        Ok(texts[path].clone())
    };
    let counts: BTreeMap<_, _> = rules.counts(&paths, &tree, &mut read)?.into_iter().collect();
    for (id, why) in rules.list() {
        println!("{id}: {why}");
        let Some(files) = counts.get(id) else { continue };
        for (path, n) in files {
            println!("  {n} {path}");
        }
        println!("  {} in {} file(s)", files.iter().map(|(_, n)| n).sum::<usize>(), files.len());
    }
    Ok(ExitCode::SUCCESS)
}

/// Runs git in `root` and returns what it printed.
fn git(root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    git_given(root, args, Vec::new())
}

/// Runs git in `root`, writes `input` to it, and returns what it printed.
fn git_given(root: &Path, args: &[&str], input: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    // A path that starts with `:` is a path, not a pattern.
    output(git_in(root, args).env("GIT_LITERAL_PATHSPECS", "1"), args[0], input)
}

/// Whether git ignores `file` and doesn't track it: an error if not.
fn ignored(root: &Path, file: &str) -> anyhow::Result<()> {
    // `check-ignore` refuses to run with GIT_LITERAL_PATHSPECS. With `./` first, the name is no pattern.
    let args = ["check-ignore", "--quiet", "--", &format!("./{file}")];
    output(git_in(root, &args).env_remove("GIT_LITERAL_PATHSPECS"), args[0], Vec::new()).map(|_| ())
}

fn git_in(root: &Path, args: &[&str]) -> Command {
    // `-C` alone says which repository. A git hook exports GIT_DIR and friends, which would override it and
    // read another repository's files. GIT_NO_LAZY_FETCH keeps a partial clone from fetching: the tool never does.
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

/// Starts `command`, which is git's `name`, writes `input` to it, and returns what it printed.
fn output(command: &mut Command, name: &str, input: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    let mut child = command
        .stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start git")?;
    let stdin = child.stdin.take();
    let (out, wrote) = thread::scope(|threads| {
        // Git answers while it is still being asked, so writing waits for no answer to be read.
        let wrote = stdin.map(|mut stdin| threads.spawn(move || stdin.write_all(&input)));
        (child.wait_with_output(), wrote.map(joined))
    });
    let out = out.context("read what git printed")?;
    ensure!(out.status.success(), "git {name}: {}", String::from_utf8_lossy(&out.stderr).trim());
    wrote.transpose().with_context(|| format!("write to git {name}"))?;
    Ok(out.stdout)
}

/// What a thread returned. If it panicked, so does this one.
fn joined<T>(thread: ScopedJoinHandle<'_, T>) -> T {
    thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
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
fn show(root: &Path, place: &Place, sha: &str, path: &str) -> anyhow::Result<Option<String>> {
    let full = place.prefix.iter().map(String::as_str).chain([path]).collect::<Vec<_>>().join("/");
    let entry_at = |path: &str| git(root, &["ls-tree", "--full-tree", "-z", sha, "--", path]);
    let blob = format!("{sha}:{full}");
    // All three at once. What the last two say, an error too, counts only once the first says that a file is there.
    let (entry, attr, text) = thread::scope(|threads| {
        let entry = threads.spawn(|| entry_at(&full));
        let attr = threads.spawn(|| git(root, &["check-attr", "-z", "--source", sha, "filter", "--", path]));
        let text = git(root, &["cat-file", "blob", &blob]);
        (joined(entry), joined(attr), text)
    });
    let entry = entry?;
    // A file there has only folders above it.
    if !entry.starts_with(b"100") {
        // From the top down: behind a symlink or a submodule the file may have existed, so it isn't new.
        for (end, _) in full.match_indices('/') {
            let part = &full[..end];
            let above = entry_at(part)?;
            if above.is_empty() || above.starts_with(b"100") {
                return Ok(None);
            }
            ensure!(above.starts_with(b"040000"), "{part} at {sha} is a symlink, a submodule or a directory, not a file");
        }
        ensure!(entry.is_empty(), "{full} at {sha} is a symlink, a submodule or a directory, not a file");
        return Ok(None);
    }
    // Git stores what a filter such as LFS made of the file, which needn't hold the number.
    let attr = attr?;
    let filter = attr.split(|&b| b == 0).nth(2).context("git check-attr said nothing")?;
    ensure!(matches!(filter, b"unspecified" | b"unset"), "{full} at {sha} goes through a git filter, so it can't be compared");
    Ok(Some(String::from_utf8_lossy(&text?).into_owned()))
}

/// The `wanted` files that differ from the commit `sha`, with their text there. `new` are the files git doesn't track.
/// However many there are, git is started three times.
fn changes(root: &Path, sha: &str, scope: &Scope, new: &[String], wanted: &dyn Fn(&str) -> bool) -> anyhow::Result<Vec<Change>> {
    // Without renames, a moved file is one deleted and one added. The index may be out of date about a file nobody edited:
    // then it is here too, and has the same text on both sides.
    let mut args = vec!["diff-index", "--raw", "-z", "--no-abbrev", "--no-renames", "--relative", "--ignore-submodules=dirty", sha, "--"];
    if !everywhere(scope) {
        args.extend(scope.under.iter().map(String::as_str));
    }
    let diff = git(root, &args)?;
    // `:<old mode> <new mode> <old object> <new object> <status>`, then the path. A file git stopped tracking is deleted
    // there, and still among the new ones if it is on disk.
    let mut touched: BTreeMap<&str, Option<&str>> = new.iter().filter(|p| wanted(p)).map(|p| (p.as_str(), None)).collect();
    let mut items = diff.split(|&b| b == 0).filter(|item| !item.is_empty());
    while let (Some(meta), path) = (items.next(), items.next()) {
        let meta = std::str::from_utf8(meta).context("git diff-index printed no text")?;
        let path = std::str::from_utf8(path.context("git diff-index named no file")?).context("a file name isn't UTF-8")?;
        let [mode, _, oid, _, _] = meta.split(' ').collect::<Vec<_>>()[..] else { bail!("git diff-index printed `{meta}`") };
        if wanted(path) {
            // Only a regular file has text of its own: a symlink or a submodule there held none.
            let was = touched.entry(path).or_default();
            *was = was.or(mode.starts_with(":100").then_some(oid));
        }
    }
    let old: Vec<(&str, &str)> = touched.iter().filter_map(|(path, oid)| Some((*path, (*oid)?))).collect();
    let mut texts = blobs(root, sha, &old)?.into_iter();
    let change = |(path, oid): (&str, Option<&str>)| Change { path: path.to_owned(), was: oid.and_then(|_| texts.next()) };
    Ok(touched.into_iter().map(change).collect())
}

/// The text of each of the `files`, a path and its object in the commit `sha`, in their order.
fn blobs(root: &Path, sha: &str, files: &[(&str, &str)]) -> anyhow::Result<Vec<String>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let list = |of: fn(&(&str, &str)) -> String| files.iter().map(of).collect::<String>().into_bytes();
    let (attrs, out) = thread::scope(|threads| {
        let args = ["check-attr", "-z", "--stdin", "--source", sha, "filter"];
        let attrs = threads.spawn(move || git_given(root, &args, list(|(path, _)| format!("{path}\0"))));
        let out = git_given(root, &["cat-file", "--batch"], list(|(_, oid)| format!("{oid}\n")));
        (joined(attrs), out)
    });
    // `<path> filter <value>` for each. What a filter such as LFS made of the file is not its text.
    let attrs = attrs?;
    let values: Vec<&[u8]> = attrs.split(|&b| b == 0).skip(2).step_by(3).collect();
    ensure!(values.len() == files.len(), "git check-attr didn't answer for every file");
    for ((path, _), value) in files.iter().zip(values) {
        ensure!(matches!(value, b"unspecified" | b"unset"), "{path} at {sha} goes through a git filter, so it can't be compared");
    }
    // `<object> blob <size>\n<text>\n` for each, or `<object> missing\n`.
    let out = out?;
    let mut rest = out.as_slice();
    let mut texts = Vec::with_capacity(files.len());
    for (path, _) in files {
        let end = rest.iter().position(|&b| b == b'\n').with_context(|| format!("git cat-file said nothing of {path}"))?;
        let head = String::from_utf8_lossy(&rest[..end]);
        let size = head.split_once(" blob ").and_then(|(_, size)| size.parse::<usize>().ok());
        let size = size.with_context(|| format!("read {path} at {sha}: git cat-file printed `{head}`"))?;
        let text = rest[end + 1..].get(..size).with_context(|| format!("git cat-file cut {path} short"))?;
        texts.push(String::from_utf8_lossy(text).into_owned());
        rest = rest.get(end + size + 2..).with_context(|| format!("git cat-file cut {path} short"))?;
    }
    Ok(texts)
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
        let both = text(&["rev-parse", "--show-prefix", "--show-toplevel"])?;
        let (prefix, top) = match both.split('\n').collect::<Vec<_>>()[..] {
            [prefix, top, ""] => (prefix.to_owned(), top.to_owned()),
            // A folder with a line break in its name: only alone is each answer clear.
            _ => (text(&["rev-parse", "--show-prefix"])?, text(&["rev-parse", "--show-toplevel"])?),
        };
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

/// The files git lists, and the names of those it doesn't track.
type Listing = (Vec<(String, Entry)>, Vec<String>);

/// What git lists under the `pathspecs` (everywhere if none): tracked files, and new ones it doesn't ignore. The two are
/// asked for apart, so that no name can pass for a line of the other's listing. The disk says what each is. A tracked file
/// that was deleted is gone, and so is a folder. The new ones are named again as the second part.
fn listing(root: &Path, pathspecs: &[&str]) -> anyhow::Result<Listing> {
    let ask = |kind: &[&'static str]| {
        let mut args = vec!["ls-files", "-z"];
        args.extend(kind);
        args.push("--");
        args.extend(pathspecs);
        git(root, &args)
    };
    let (tracked, new) = thread::scope(|threads| {
        let new = threads.spawn(|| ask(&["--others", "--exclude-standard"]));
        (ask(&["--cached", "--stage"]), joined(new))
    });
    let (tracked, new) = (tracked?, new?);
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
    let (mut found, mut untracked) = (Vec::new(), Vec::new());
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
        if staged.is_none() {
            untracked.push(name.to_owned());
        }
        found.push((name.to_owned(), entry));
    }
    Ok((found, untracked))
}

/// What git lists where the scope looks: nothing if it names no files.
fn listed(root: &Path, scope: &Scope) -> anyhow::Result<Listing> {
    if scope.under.is_empty() {
        return Ok(Listing::default());
    }
    let mut pathspecs: Vec<&str> = Vec::new();
    // Looking for new files walks every folder git is asked about, so ask only about those the rules name.
    if !everywhere(scope) {
        pathspecs.extend(scope.under.iter().map(String::as_str));
        // A name at the top makes git walk down from there and print each name as the disk has it. Asked about one
        // folder alone, it repeats what it was asked, and where case doesn't count `CI/x` passes for a new file.
        pathspecs.push("repo-rules.toml");
    }
    listing(root, &pathspecs)
}

/// How many paths outside the scope git is asked about one by one. Starting git that often takes longer than listing everything.
const ASKED: usize = 64;

/// Whether the scope looks in every folder.
fn everywhere(scope: &Scope) -> bool {
    scope.under.iter().any(String::is_empty)
}

/// The files in scope that git tracks, and new ones it doesn't ignore, so a rule also holds before `git add`; and the
/// tree of what git lists, to follow symlinks through. A symlink to a file is a file, and one to a folder is none.
///  The symlinks to a folder that the scope matches are named as the third part, to say they were left out.
fn tracked(
    root: &Path,
    place: &Place,
    scope: &Scope,
    mut listed: Vec<(String, Entry)>,
) -> anyhow::Result<(Vec<String>, Tree<'static>, Vec<String>)> {
    let prefix = place.prefix.join("/");
    // With no files in scope, a rule may still read one by name: the tree asks git about it.
    let ask = |root: &Path| {
        let root = root.to_path_buf();
        // The way up to the top of the repository.
        let top = if place.prefix.is_empty() { ".".to_owned() } else { vec![".."; place.prefix.len()].join("/") };
        let (mut asked, mut all) = (0, false);
        move |path: &str| {
            if all {
                return Ok(Vec::new());
            }
            asked += 1;
            // Git starts for each question, so after that many it lists everything once, and nothing is left to ask. That fails
            // on one file it can't take, which may be one that no rule names: then the questions go on one by one.
            if asked == ASKED + 1
                && let Ok((found, _)) = listing(&root, &[&top])
            {
                all = true;
                return Ok(found);
            }
            Ok(listing(&root, &[path])?.0)
        }
    };
    if scope.under.is_empty() {
        return Ok((Vec::new(), Tree::new([]).within(&prefix).asking(ask(root)), Vec::new()));
    }
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    let tree = Tree::new(listed.clone()).within(&prefix);
    // What the listing leaves out is asked for when a symlink leads there.
    let tree = if everywhere(scope) && place.prefix.is_empty() { tree } else { tree.asking(ask(root)) };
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What the command writes for three forbidden lines, of which some are left out, and its exit code.
    fn reported(kept: usize, left_out: usize) -> (u8, String, String) {
        let rules = Rules::parse("[[forbid]]\nid = 'x'\nwhy = 'no x'\nfiles = ['f']\npattern = 'x'\n").unwrap();
        let tree = Tree::new([("f".to_owned(), Entry::File)]);
        let mut found = rules.check(&[], &["f".to_owned()], &tree, &mut |_| Ok("x\n".repeat(kept) + "y"), None).unwrap();
        found.problems_left_out = left_out;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = report(&found, 1, &mut out, &mut err).unwrap();
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    #[test]
    fn what_is_left_out_is_counted_and_fails() {
        let (one, all) = ("f:1: [x] no x\n", "repo-rules: 1 rule(s), 3 problem(s)\n");
        assert_eq!(reported(3, 0), (1, format!("{one}f:2: [x] no x\nf:3: [x] no x\n"), all.to_owned()));
        assert_eq!(reported(1, 2), (1, one.to_owned(), format!("repo-rules: 2 more problem(s) not shown: there are too many\n{all}")));
        assert_eq!(reported(0, 2).0, 1);
        assert_eq!(reported(0, 0), (0, String::new(), "repo-rules: 1 rule(s), 0 problem(s)\n".to_owned()));
    }
}
