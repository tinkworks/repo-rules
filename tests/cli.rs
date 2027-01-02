//! Runs the built binary on throwaway git repositories, and on this one.

mod external;

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_rules(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let (code, stdout, _) = repo_rules_err(root, args);
    (code, stdout)
}

fn repo_rules_err(root: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_repo-rules")).arg("-C").arg(root).args(args).output().expect("run repo-rules");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Commits everything, whatever the user's git config says.
fn commit(root: &Path) {
    let ok = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(root).status().expect("git").success());
    ok(&["add", "-A"]);
    ok(&["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "x"]);
}

const RATCHET: &str = "[[ratchet]]\nid = 'coverage'\nwhy = 'coverage only goes up'\nfile = 'codecov.yml'\n\
    pattern = '^\\s*target: (\\d+(?:\\.\\d+)?)%'\nmay = 'rise'\n";

fn repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&root);
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&root).status().expect("git").success());
    root
}

const RULES: &str = "[[forbid]]\nid = 'todo'\nwhy = 'file an issue'\nfiles = ['**/*.rs']\npattern = 'TODO'\n";

#[test]
fn new_files_count_and_ignored_ones_do_not() {
    let files = [("repo-rules.toml", RULES), (".gitignore", "/target"), ("src/a.rs", "// TODO\n"), ("target/b.rs", "// TODO\n")];
    let root = repo("broken", &files);
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "src/a.rs:1: [todo] file an issue\n".into()));
    std::fs::write(root.join("src/a.rs"), "").expect("write");
    assert_eq!(repo_rules(&root, &["check"]), (Some(0), String::new()));
}

#[test]
fn a_file_can_be_forbidden_by_its_first_line_or_its_name() {
    let rules = "[[forbid]]\nid = 'script-home'\nwhy = 'in scripts/'\nfiles = ['tools/**']\npattern = '^#!.*\\b(bash|dash|zsh|sh)\\b'\nline = 1\n\
        [[forbid]]\nid = 'no-sh-outside'\nwhy = 'in scripts/'\nfiles = ['tools/**/*.sh']\n";
    let files = [
        ("repo-rules.toml", rules),
        ("tools/run", "#!/bin/bash\nset -e\necho\n"),
        ("tools/data.txt", "cat <<X\n#!/bin/sh in a heredoc\nX\n"),
        ("tools/a/b.sh", "one\ntwo\n"),
    ];
    let root = repo("first-line", &files);
    let found = "tools/run:1: [script-home] in scripts/\ntools/a/b.sh: [no-sh-outside] in scripts/\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), found.into()));
    // The folder is asked of git when no rule listed a file in it.
    std::fs::remove_dir_all(root.join("tools/a")).expect("remove");
    let quiet = "repo-rules: 1 rule(s), 0 problem(s)\n";
    let check = || repo_rules_err(&root, &["check", "--rule", "no-sh-outside"]);
    assert_eq!(check(), (Some(0), String::new(), quiet.into()));
    std::fs::remove_dir_all(root.join("tools")).expect("remove");
    let (code, out, err) = check();
    assert_eq!((code, out.as_str()), (Some(0), ""));
    assert!(err.contains("note: [no-sh-outside] `tools/**/*.sh` can match nothing: there is no folder `tools`"), "{err}");
}

#[test]
fn naming_a_folder_finds_what_looking_everywhere_finds() {
    // Git is asked only about the folders a rule names. That must not bring back an ignored file or miss a new one.
    let rules = |glob: &str| RULES.replace("**/*.rs", glob);
    let todo = "// TODO\n";
    let files = [
        ("repo-rules.toml", ""),
        (".gitignore", "/gen\n*.tmp.rs\n"),
        ("gen/out/a.rs", todo),
        ("src/old/a.rs", todo),
        ("src/old/b.tmp.rs", todo),
        ("other/a.rs", todo),
    ];
    let root = repo("folders", &files);
    commit(&root);
    std::fs::write(root.join("src/old/new.rs"), todo).expect("write");
    let check = |glob: &str| {
        std::fs::write(root.join("repo-rules.toml"), rules(glob)).expect("write");
        repo_rules(&root, &["check"])
    };
    let src = "src/old/a.rs:1: [todo] file an issue\nsrc/old/new.rs:1: [todo] file an issue\n";
    let lines = |text: &str| text.lines().map(str::to_owned).collect::<std::collections::BTreeSet<_>>();
    let everywhere = check("**/*.rs");
    assert_eq!((everywhere.0, lines(&everywhere.1)), (Some(1), lines(&format!("other/a.rs:1: [todo] file an issue\n{src}"))));
    for glob in ["src/**/*.rs", "src/old/*.rs"] {
        let got = check(glob);
        assert_eq!((got.0, lines(&got.1)), (Some(1), lines(src)), "{glob}");
    }
    for ignored in ["gen/**/*.rs", "gen/out/a.rs", "src/old/b.tmp.rs"] {
        assert_eq!(check(ignored), (Some(2), String::new()), "{ignored} is ignored, so the rule has no file");
    }
}

#[test]
fn a_folder_left_out_is_not_read_and_a_typo_is_a_note() {
    let rules = |files: &str| RULES.replace("['**/*.rs']", files);
    let files = [("repo-rules.toml", ""), ("src/a.rs", "// TODO\n"), ("src/gen/b.rs", "// TODO\n")];
    let root = repo("left-out", &files);
    commit(&root);
    let check = |files: &str| {
        std::fs::write(root.join("repo-rules.toml"), rules(files)).expect("write");
        repo_rules_err(&root, &["check"])
    };
    let a = "src/a.rs:1: [todo] file an issue\n";
    let quiet = "repo-rules: 1 rule(s), 1 problem(s)\n";
    for text in ["// TODO\n", ""] {
        std::fs::write(root.join("src/gen/b.rs"), text).expect("write");
        assert_eq!(check("['src/**/*.rs', '!src/gen/**']"), (Some(1), a.into(), quiet.into()), "{text:?}");
    }
    let (code, out, err) = check("['src/**/*.rs', '!src/none/**']");
    assert_eq!((code, out.as_str()), (Some(1), a));
    assert!(err.contains("note: [todo] `!src/none/**` leaves out nothing"), "{err}");
    assert_eq!(check("['src/**/*.rs', '!src/**']").0, Some(2), "nothing is left to check");
    assert_eq!(check("['!src/gen/**']").0, Some(2));
}

/// A symlink is followed through 64 names. One with more is a broken link, and no file to read.
#[cfg(unix)]
#[test]
fn a_symlink_is_followed_up_to_a_limit() {
    let links = "[[link]]\nid = 'links'\nwhy = 'x'\nfiles = ['a.md']\n";
    let root = repo("far", &[("repo-rules.toml", links), ("a.md", "[x](near.rs)\n[y](far.rs)\n"), ("f", "// TODO\n")]);
    for (name, dots) in [("near.rs", 63), ("far.rs", 64)] {
        std::os::unix::fs::symlink(format!("{}f", "./".repeat(dots)), root.join(name)).expect("symlink");
    }
    let found = "a.md:2: [links] far.rs: no such file: far.rs with a target of more than 64 names\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), found.into()));
    std::fs::write(root.join("repo-rules.toml"), RULES).expect("write");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""));
    assert!(err.contains("far.rs leads nowhere: far.rs with a target of more than 64 names"), "{err}");
}

/// After 64 questions about paths outside the scope, git lists everything at once, and the answers stay the same: also when
/// that listing fails on a file no rule names.
#[cfg(unix)]
#[test]
fn symlinks_out_of_the_scope_are_all_followed() {
    use std::os::unix::ffi::OsStrExt;
    let rules = RULES.replace("**/*.rs", "src/*.rs");
    let root = repo("out-of-scope", &[("top", ""), ("sub/repo-rules.toml", &rules)]);
    let names: Vec<String> = (0..70).map(|i| format!("{i:02}")).collect();
    std::fs::create_dir_all(root.join("sub/src")).expect("mkdir");
    // Each leads into a folder of its own, so each is a question. Those after the 64th lead to both sides of the root.
    for (i, name) in names.iter().enumerate() {
        let (real, target) = if i % 2 == 1 { ("up", "../../up") } else { ("sub/in", "../in") };
        let dir = root.join(format!("{real}{name}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("f"), "// TODO\n").expect("write");
        std::os::unix::fs::symlink(format!("{target}{name}/f"), root.join(format!("sub/src/{name}.rs"))).expect("symlink");
    }
    let found = names.iter().fold(String::new(), |all, name| all + &format!("src/{name}.rs:1: [todo] file an issue\n"));
    assert_eq!(repo_rules(&root.join("sub"), &["check"]), (Some(1), found.clone()));
    let odd = std::ffi::OsStr::from_bytes(b"\xff");
    std::os::unix::fs::symlink(odd, root.join("odd")).expect("symlink");
    assert_eq!(repo_rules(&root.join("sub"), &["check"]), (Some(1), found));
}

#[test]
fn what_cannot_be_checked_is_not_a_pass() {
    let root = repo("unknown", &[("repo-rules.toml", RULES), ("a.rs", "")]);
    assert_eq!(repo_rules(&root, &["check", "--rule", "no-such-rule"]).0, Some(2));
    assert_eq!(repo_rules(&root, &["--rules", "missing.toml", "check"]).0, Some(2));
}

#[test]
fn forbid_and_agree_need_no_base() {
    let rules = format!(
        "{RULES}[[agree]]\nid = 'same'\nwhy = 'one'\nat = [{{ file = 'a', pattern = '(.+)' }}, {{ file = 'b', pattern = '(.+)' }}]\n"
    );
    let root = repo("no-base", &[("repo-rules.toml", &rules), ("a", "1"), ("b", "1"), ("a.rs", "")]);
    assert_eq!(repo_rules(&root, &["check"]), (Some(0), String::new()));
    commit(&root);
    assert_eq!(repo_rules(&root, &["check", "--base", "HEAD"]), (Some(0), String::new()), "a base nobody uses is fine");
}

#[test]
fn a_ratchet_needs_a_base_that_is_a_commit() {
    let root = repo("ratchet-base", &[("repo-rules.toml", RATCHET), ("codecov.yml", "  target: 80%\n")]);
    commit(&root);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""));
    assert!(err.contains("--base"), "{err}");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "no-such-rev"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("shallow"), "{err}");
    assert_eq!(repo_rules(&root, &["check", "--base", "--help"]).0, Some(2), "a rev is never an option");
    // Even a rule that doesn't use the base can't hide a bad one.
    let root = repo("forbid-bad-base", &[("repo-rules.toml", RULES), ("a.rs", "")]);
    commit(&root);
    assert_eq!(repo_rules(&root, &["check", "--base", "no-such-rev"]).0, Some(2));
}

#[test]
fn a_number_that_moved_the_wrong_way_is_reported() {
    let root = repo("ratchet-move", &[("repo-rules.toml", RATCHET), ("codecov.yml", "a:\n  target: 80%\n")]);
    commit(&root);
    assert_eq!(repo_rules(&root, &["check", "--base", "HEAD"]), (Some(0), String::new()));
    std::fs::write(root.join("codecov.yml"), "\n\n  target: 78%\n").expect("write");
    let (code, out, _) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!((code, out.as_str()), (Some(1), "codecov.yml:3: [coverage] `78` here, `80` at HEAD: coverage only goes up\n"));
    std::fs::write(root.join("codecov.yml"), "  target: 81.5%\n").expect("write");
    assert_eq!(repo_rules(&root, &["check", "--base", "HEAD"]), (Some(0), String::new()));
}

#[test]
fn a_new_file_holds_with_a_note_on_stderr() {
    let root = repo("ratchet-new", &[("repo-rules.toml", RATCHET), ("other", "1")]);
    commit(&root);
    std::fs::write(root.join("codecov.yml"), "  target: 10%\n").expect("write");
    let (code, out, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!((code, out.as_str()), (Some(0), ""));
    assert!(err.contains("note: [coverage] codecov.yml is new, nothing was compared"), "{err}");
}

#[test]
fn the_base_is_read_relative_to_a_root_below_the_repository() {
    let root =
        repo("ratchet-sub", &[("sub/repo-rules.toml", RATCHET), ("sub/codecov.yml", "  target: 80%\n"), ("codecov.yml", "  target: 1%\n")]);
    commit(&root);
    let sub = root.join("sub");
    std::fs::write(sub.join("codecov.yml"), "  target: 79%\n").expect("write");
    let (code, out, _) = repo_rules_err(&sub, &["check", "--base", "HEAD"]);
    assert_eq!((code, out.as_str()), (Some(1), "codecov.yml:1: [coverage] `79` here, `80` at HEAD: coverage only goes up\n"));
}

/// A repository with a committed `codecov.yml` of 80% and its ratchet.
fn ratchet_repo(name: &str) -> PathBuf {
    let root = repo(name, &[("repo-rules.toml", RATCHET), ("codecov.yml", "  target: 80%\n")]);
    commit(&root);
    root
}

#[test]
fn an_inherited_git_dir_does_not_pick_the_repository() {
    // A git hook in a linked worktree exports GIT_DIR; `-C` alone says which repository.
    let root = repo(
        "ratchet-git-dir",
        &[("sub/repo-rules.toml", RATCHET), ("sub/codecov.yml", "  target: 80%\n"), ("codecov.yml", "  target: 1%\n")],
    );
    commit(&root);
    let sub = root.join("sub");
    std::fs::write(sub.join("codecov.yml"), "  target: 10%\n").expect("write");
    let out = Command::new(env!("CARGO_BIN_EXE_repo-rules"))
        .arg("-C")
        .arg(&sub)
        .args(["check", "--base", "HEAD"])
        .env("GIT_DIR", root.join(".git"))
        .output()
        .expect("run repo-rules");
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("`10` here, `80` at HEAD"));
}

/// Runs `check --base HEAD` with a `git` first on PATH that writes down what it is asked. Returns the exit code and the
/// questions, sorted: some are asked at the same time.
#[cfg(unix)]
fn git_launches(name: &str, root: &Path) -> (Option<i32>, Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-bin"));
    let _ = std::fs::remove_dir_all(&bin);
    std::fs::create_dir_all(&bin).expect("mkdir");
    let (git, log) = (bin.join("git"), bin.join("log"));
    std::fs::write(&git, "#!/bin/sh\necho \"$*\" >>\"$GIT_LOG\"\nPATH=$REAL_PATH exec git \"$@\"\n").expect("write");
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = std::env::var_os("PATH").expect("PATH");
    let first = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).expect("PATH");
    let out = Command::new(env!("CARGO_BIN_EXE_repo-rules"))
        .arg("-C")
        .arg(root)
        .args(["check", "--base", "HEAD"])
        .env("PATH", first)
        .env("REAL_PATH", path)
        .env("GIT_LOG", &log)
        .output()
        .expect("run repo-rules");
    let mut asked: Vec<String> = std::fs::read_to_string(log)
        .expect("the log")
        .lines()
        .map(|line| line.split(' ').skip(2).take(2).collect::<Vec<_>>().join(" "))
        .collect();
    asked.sort();
    (out.status.code(), asked)
}

/// Starting git is most of the time a check takes, so one more start is a decision: this list says so.
#[cfg(unix)]
#[test]
fn git_is_started_once_for_each_question() {
    let below = RATCHET.replace("codecov.yml", "a/b/codecov.yml");
    let forbid = RULES.replace("**/*.rs", "a/**/*.rs");
    let files = [
        ("sub/repo-rules.toml", format!("{below}{forbid}")),
        ("sub/a/b/codecov.yml", "  target: 80%\n".into()),
        ("sub/a/x.rs", String::new()),
    ];
    let root = repo("launches", &files.each_ref().map(|(path, text)| (*path, text.as_str())));
    commit(&root);
    let (code, asked) = git_launches("launches", &root.join("sub"));
    assert_eq!(code, Some(0));
    let want = [
        "cat-file blob",
        "check-attr -z",
        "ls-files -z",
        "ls-files -z",
        "ls-tree --full-tree",
        "rev-parse --show-prefix",
        "rev-parse --verify",
    ];
    assert_eq!(asked, want);
}

const UNWRAP: &str =
    "[[forbid]]\nid = 'unwrap'\nwhy = 'use expect or ?'\nfiles = ['src/**/*.rs']\npattern = '\\.unwrap\\(\\)'\nmay = 'not-grow'\n";

/// A repository with two old `.unwrap()` lines in `src/a.rs`, committed.
fn unwrap_repo(name: &str) -> PathBuf {
    let root = repo(name, &[("repo-rules.toml", UNWRAP), ("src/a.rs", "a.unwrap()\nb.unwrap()\n"), ("src/c.rs", "")]);
    commit(&root);
    root
}

fn write(root: &Path, path: &str, text: &str) {
    std::fs::write(root.join(path), text).expect("write");
}

#[test]
fn a_change_may_not_add_a_site_and_old_ones_stay() {
    let root = unwrap_repo("grow");
    let check = || repo_rules_err(&root, &["check", "--base", "HEAD"]);
    let (code, out, err) = check();
    assert_eq!((code, out.as_str()), (Some(0), ""));
    assert!(err.contains("note: [unwrap] no file it counts in changed since HEAD, nothing was compared"), "{err}");
    assert_eq!(repo_rules(&root, &["check"]).0, Some(2), "it needs a base");

    // An added file, before `git add` and after.
    let one_more = "src/b.rs:1: [unwrap] use expect or ?\n\
        since HEAD: [unwrap] 0 before, 1 now in the files that changed; a change may not add one\n";
    write(&root, "src/b.rs", "c.unwrap()\n");
    assert_eq!(check().1, one_more);
    assert!(Command::new("git").args(["add", "-A"]).current_dir(&root).status().expect("git").success());
    let (code, out, _) = check();
    assert_eq!((code, out.as_str()), (Some(1), one_more));

    // The site moved there from another file.
    write(&root, "src/a.rs", "a.unwrap()\n");
    let (code, out, err) = check();
    assert_eq!((code, out.as_str()), (Some(0), ""), "{err}");
    assert!(!err.contains("note"), "{err}");
}

#[test]
fn a_renamed_or_deleted_file_counts_under_its_old_path() {
    let root = unwrap_repo("grow-rename");
    std::fs::rename(root.join("src/a.rs"), root.join("src/b.rs")).expect("rename");
    assert_eq!(repo_rules(&root, &["check", "--base", "HEAD"]), (Some(0), String::new()), "renamed, not added");
    write(&root, "src/b.rs", "a.unwrap()\nb.unwrap()\nc.unwrap()\n");
    let (code, out) = repo_rules(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("2 before, 3 now"), "{out}");
    std::fs::remove_file(root.join("src/b.rs")).expect("remove");
    assert_eq!(repo_rules(&root, &["check", "--base", "HEAD"]), (Some(0), String::new()), "deleted");
}

#[test]
fn a_file_git_stops_tracking_still_counts_at_the_base() {
    let root = unwrap_repo("grow-untracked");
    assert!(Command::new("git").args(["rm", "-q", "--cached", "src/a.rs"]).current_dir(&root).status().expect("git").success());
    assert_eq!(repo_rules(&root, &["check", "--base", "HEAD"]), (Some(0), String::new()));
}

#[test]
fn growth_is_counted_relative_to_a_root_below_the_repository() {
    let files = [("sub/repo-rules.toml", UNWRAP), ("sub/src/a.rs", "a.unwrap()\n"), ("src/a.rs", "")];
    let root = repo("grow-sub", &files);
    commit(&root);
    write(&root, "src/a.rs", "x.unwrap()\ny.unwrap()\n");
    write(&root, "sub/src/a.rs", "\na.unwrap()\n");
    let sub = root.join("sub");
    assert_eq!(repo_rules(&sub, &["check", "--base", "HEAD"]), (Some(0), String::new()));
    write(&root, "sub/src/a.rs", "a.unwrap()\nb.unwrap()\n");
    let (code, out) = repo_rules(&sub, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(1));
    assert!(out.starts_with("src/a.rs:1: ") && out.contains("1 before, 2 now"), "{out}");
}

#[test]
fn growth_through_a_git_filter_is_an_error() {
    let files = [("repo-rules.toml", UNWRAP), (".gitattributes", "*.rs filter=lfs\n"), ("src/a.rs", "a.unwrap()\n")];
    let root = repo("grow-filter", &files);
    commit(&root);
    write(&root, "src/a.rs", "");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("git filter"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_symlink_adds_no_site_and_a_file_in_its_place_does() {
    let root = unwrap_repo("grow-symlink");
    let link = root.join("src/l.rs");
    std::os::unix::fs::symlink("a.rs", &link).expect("symlink");
    let (code, out, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!((code, out.as_str()), (Some(0), ""));
    assert!(err.contains("note: [unwrap] src/l.rs is a symlink"), "{err}");
    commit(&root);
    std::fs::remove_file(&link).expect("remove");
    write(&root, "src/l.rs", "a.unwrap()\n");
    let (code, out) = repo_rules(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("0 before, 1 now"), "{out}");
}

#[cfg(unix)]
#[test]
fn git_is_started_as_often_for_many_changed_files_as_for_one() {
    let root = unwrap_repo("grow-launches");
    // More than a pipe holds, both ways.
    let text = "a.unwrap()\n".repeat(200);
    for n in 0..300 {
        write(&root, &format!("src/a_file_with_a_longer_name_{n}.rs"), &format!("{n}\n{text}"));
    }
    commit(&root);
    for n in 0..300 {
        write(&root, &format!("src/a_file_with_a_longer_name_{n}.rs"), &text);
    }
    let (code, asked) = git_launches("grow-launches", &root);
    assert_eq!(code, Some(0));
    let want = [
        "cat-file --batch",
        "check-attr -z",
        "diff-index --raw",
        "ls-files -z",
        "ls-files -z",
        "rev-parse --show-prefix",
        "rev-parse --verify",
    ];
    assert_eq!(asked, want);
}

#[test]
fn list_counts_the_sites_of_each_file() {
    let root = unwrap_repo("grow-counts");
    write(&root, "src/b.rs", "x\nc.unwrap()\n");
    let want = "unwrap: use expect or ?\n  2 src/a.rs\n  1 src/b.rs\n  3 in 2 file(s)\n";
    assert_eq!(repo_rules(&root, &["list", "--counts"]), (Some(0), want.into()));
    assert_eq!(repo_rules(&root, &["list"]), (Some(0), "unwrap: use expect or ?\n".into()));
    write(&root, "repo-rules.toml", RULES);
    assert_eq!(repo_rules(&root, &["list", "--counts"]), (Some(2), String::new()), "nothing to count is no answer");
}

/// Whether a `code` language is spelled right may be seen only in an excepted file, and that may be a symlink.
#[cfg(unix)]
#[test]
fn a_count_follows_an_excepted_symlink_to_look_for_a_code_block() {
    let rules = "[[forbid]]\nid = 'chain'\nwhy = 'one call'\nfiles = ['docs/**/*.md']\npattern = '&&'\ncode = ['sh']\nmay = 'not-grow'\n\
        allow = [{ files = 'docs/old/**', why = 'old' }]\n";
    let files = [("docs/a.md", "x\n"), ("guide.md", "```sh\na && b\n```\n")];
    let root = linked("count-code-symlink", rules, &files, &[("docs/old/g.md", "../../guide.md")]);
    let (code, out, err) = repo_rules_err(&root, &["list", "--counts"]);
    assert_eq!((code, out.as_str()), (Some(0), "chain: one call\n  0 in 0 file(s)\n"), "{err}");
}

/// Git prints one answer a line, so a line break in a folder's name must not shift them.
#[cfg(unix)]
#[test]
fn a_line_break_in_a_folders_name_does_not_move_the_root() {
    let root = repo("line-break", &[("a\nb/repo-rules.toml", RATCHET), ("a\nb/codecov.yml", "  target: 80%\n")]);
    commit(&root);
    let sub = root.join("a\nb");
    std::fs::write(sub.join("codecov.yml"), "  target: 79%\n").expect("write");
    let (code, out, err) = repo_rules_err(&sub, &["check", "--base", "HEAD"]);
    assert_eq!((code, out.as_str()), (Some(1), "codecov.yml:1: [coverage] `79` here, `80` at HEAD: coverage only goes up\n"), "{err}");
}

#[test]
fn a_file_behind_a_git_filter_is_an_error_not_new() {
    // The filter isn't configured, as on a machine without Git LFS, and the same change drops the attribute.
    let pointer = "version https://git-lfs.github.com/spec/v1\n";
    let files = [("sub/repo-rules.toml", RATCHET), ("sub/codecov.yml", pointer), ("sub/.gitattributes", "codecov.yml filter=none-such\n")];
    let root = repo("ratchet-filter", &files);
    commit(&root);
    let sub = root.join("sub");
    std::fs::write(sub.join("codecov.yml"), "  target: 10%\n").expect("write");
    // Staged too: git falls back to the index for attributes.
    assert!(Command::new("git").args(["rm", "-q", ".gitattributes"]).current_dir(&sub).status().expect("git").success());
    let (code, _, err) = repo_rules_err(&sub, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("git filter"), "{err}");
}

#[test]
fn a_file_git_does_not_track_is_not_a_ratchet_file() {
    let root = ratchet_repo("ratchet-ignored");
    // Untracked and ignored now, though the base has it: it would read as "new" forever.
    std::fs::write(root.join(".gitignore"), "codecov.yml\n").expect("write");
    assert!(Command::new("git").args(["rm", "-q", "--cached", "codecov.yml"]).current_dir(&root).status().expect("git").success());
    std::fs::write(root.join("codecov.yml"), "  target: 10%\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("symlinks"), "{err}");
}

#[test]
fn a_folder_in_the_wrong_case_is_not_a_new_file() {
    // Where case doesn't count, `CI/codecov.yml` opens `ci/codecov.yml`, which the base has under another name.
    let root =
        repo("ratchet-case", &[("repo-rules.toml", &RATCHET.replace("codecov", "CI/codecov")), ("ci/codecov.yml", "  target: 80%\n")]);
    commit(&root);
    std::fs::write(root.join("ci/codecov.yml"), "  target: 10%\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "{err}");
}

#[cfg(unix)]
#[test]
fn a_symlink_is_not_a_ratchet_file_now_or_at_the_base() {
    let root = ratchet_repo("ratchet-symlink");
    std::fs::write(root.join("real.yml"), "  target: 10%\n").expect("write");
    std::fs::remove_file(root.join("codecov.yml")).expect("rm");
    std::os::unix::fs::symlink("real.yml", root.join("codecov.yml")).expect("symlink");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "a symlink now: {err}");
    // A symlink at the base, a regular file now.
    commit(&root);
    std::fs::remove_file(root.join("codecov.yml")).expect("rm");
    std::fs::write(root.join("codecov.yml"), "  target: 1%\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "a symlink at the base: {err}");
}

#[cfg(unix)]
#[test]
fn a_file_under_what_was_a_symlink_is_an_error_not_new() {
    let root = repo("ratchet-parent", &[("real/repo-rules.toml", RATCHET), ("real/codecov.yml", "  target: 80%\n")]);
    std::os::unix::fs::symlink("real", root.join("sub")).expect("symlink");
    commit(&root);
    let sub = root.join("sub");
    std::fs::remove_file(&sub).expect("rm");
    std::fs::rename(root.join("real"), &sub).expect("mv");
    std::fs::write(sub.join("codecov.yml"), "  target: 10%\n").expect("write");
    let (code, _, err) = repo_rules_err(&sub, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "the root itself: {err}");
    assert!(err.contains("is a symlink"), "{err}");
    let rules = RATCHET.replace("codecov.yml", "sub/codecov.yml");
    std::fs::write(root.join("repo-rules.toml"), rules).expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "a directory below the root: {err}");
    assert!(err.contains("is a symlink"), "{err}");
}

#[test]
fn only_a_file_that_was_really_absent_is_new() {
    // `sub` was a file, so nothing can have been below it.
    let root = repo("ratchet-was-file", &[("repo-rules.toml", &RATCHET.replace("codecov.yml", "sub/codecov.yml")), ("sub", "")]);
    commit(&root);
    std::fs::remove_file(root.join("sub")).expect("rm");
    std::fs::create_dir(root.join("sub")).expect("mkdir");
    std::fs::write(root.join("sub/codecov.yml"), "  target: 10%\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("nothing was compared"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_path_is_never_a_git_pattern() {
    let root =
        repo("ratchet-magic", &[("repo-rules.toml", &RATCHET.replace("codecov.yml", ":codecov.yml")), (":codecov.yml", "  target: 80%\n")]);
    commit(&root);
    std::fs::write(root.join(":codecov.yml"), "  target: 10%\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(1), "{err}");
}

#[test]
fn a_directory_at_the_base_is_an_error_not_new() {
    let root = repo("ratchet-dir", &[("repo-rules.toml", RATCHET), ("codecov.yml/x", "  target: 80%\n")]);
    commit(&root);
    std::fs::remove_dir_all(root.join("codecov.yml")).expect("rm");
    std::fs::write(root.join("codecov.yml"), "  target: 1%\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check", "--base", "HEAD"]);
    assert_eq!(code, Some(2), "{err}");
}

/// #66: `heading_ids = true` takes mdBook's `{#id}` as the anchor; without it, the rules file stays as it was.
#[test]
fn a_link_rule_may_take_mdbook_heading_ids() {
    let readme = "## Config {#cfg}\n\n[id](#cfg)\n";
    let root = repo("links-ids", &[("repo-rules.toml", LINKS), ("README.md", readme)]);
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "README.md:3: [links] #cfg: no heading #cfg in README.md\n".into()));
    std::fs::write(root.join("repo-rules.toml"), format!("{LINKS}heading_ids = true\n")).expect("write");
    assert_eq!(repo_rules(&root, &["check"]).0, Some(0));
}

/// #60: a site's pages have links only its generator resolves; an exception that nothing needs is a problem.
#[test]
fn a_link_rule_may_leave_out_files_until_none_has_a_broken_link() {
    let rules = format!("{LINKS}allow = [{{ files = 'site/**', why = 'the site resolves these' }}]\n");
    let files = [("repo-rules.toml", &*rules), ("site/a.md", "[x](@/b.md) [y](/logo.svg)\n"), ("README.md", "[x](gone.md)\n")];
    let root = repo("links-allow", &files);
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "README.md:1: [links] gone.md: no such file\n".into()));
    std::fs::write(root.join("README.md"), "").expect("write");
    assert_eq!(repo_rules(&root, &["check"]), (Some(0), String::new()));
    std::fs::write(root.join("site/a.md"), "").expect("write");
    let stale = "allow `site/**`: [links] no link there is broken any more; delete it (the site resolves these)\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), stale.into()));
}

#[test]
fn a_link_must_resolve_in_the_repository() {
    let rules = "[[link]]\nid = 'links'\nwhy = 'a link goes nowhere'\nfiles = ['**/*.md']\n";
    let readme = "# Readme\n\n[guide](docs/guide.md) [self](#readme) [dir](docs/) [license](LICENSE) \
        [gone](docs/missing.md) [anchor](docs/guide.md#nope)\n";
    let root = repo("links", &[("repo-rules.toml", rules), ("README.md", readme), ("docs/guide.md", "# Guide\n"), ("LICENSE", "x")]);
    assert_eq!(
        repo_rules(&root, &["check"]),
        (
            Some(1),
            "README.md:3: [links] docs/missing.md: no such file\nREADME.md:3: [links] docs/guide.md#nope: no heading #nope in docs/guide.md\n"
                .into()
        )
    );
}

#[test]
fn every_fixture_folder_says_where_it_came_from() {
    let rules = "[[require]]\nid = 'prov'\nwhy = 'say where it came from'\ndirs = ['**/testdata', '**/testdata/**']\n\
        file = 'provenance.jsonc'\nup-to = ['testdata']\nallow = [{ dirs = 'b/testdata', why = 'old' }]\n";
    let files = [
        ("repo-rules.toml", rules),
        ("a/testdata/provenance.jsonc", "{}"),
        ("a/testdata/x/f.json", "{}"),
        ("b/testdata/f.json", "{}"),
        ("c/testdata/x/f.json", "{}"),
    ];
    let root = repo("require", &files);
    let want = "c/testdata/x: [prov] no provenance.jsonc or above it, up to c/testdata: say where it came from\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), want.into()));
    std::fs::write(root.join("c/testdata/provenance.jsonc"), "{}").expect("write");
    std::fs::write(root.join("b/testdata/provenance.jsonc"), "{}").expect("write");
    let stale = "allow `b/testdata`: [prov] every folder there has provenance.jsonc now, or is gone; delete it (old)\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), stale.into()));
    std::fs::write(root.join("repo-rules.toml"), rules.replace("**/testdata", "**/fixtures")).expect("write");
    assert_eq!(repo_rules(&root, &["check"]).0, Some(2), "no folder to check");
}

#[test]
fn agree_reads_every_file_of_a_glob() {
    let rules = "[[agree]]\nid = 'same-msrv'\nwhy = 'one version'\nat = [\n\
        { file = 'crates/a/clippy.toml', pattern = '^msrv = \"(.+)\"' },\n\
        { file = 'crates/*/clippy.toml', pattern = '^msrv = \"(.+)\"' },\n]\n\
        [[agree]]\nid = 'same-file'\nwhy = 'one file'\nat = [{ file = 'crates/*/clippy.toml' }]\n";
    let (a, b) = ("msrv = \"1.85\"\n", "msrv = \"1.84\"\n");
    let files = [("repo-rules.toml", rules), ("crates/a/clippy.toml", a), ("crates/b/clippy.toml", b), ("crates/c/clippy.toml", a)];
    let root = repo("agree-glob", &files);
    let (code, out) = repo_rules(&root, &["check"]);
    assert_eq!(code, Some(1));
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "crates/b/clippy.toml:1: [same-msrv] `1.84` here, `1.85` at crates/a/clippy.toml:1: one version",
            "crates/b/clippy.toml:1: [same-file] `msrv = \"1.84\"` here, `msrv = \"1.85\"` at crates/a/clippy.toml:1: one file",
        ]
    );
}

#[test]
fn every_name_in_the_map_is_a_method() {
    let rules = "[[agree]]\nid = 'porting'\nwhy = 'name a method that exists'\neach = 'in'\nat = [\n\
        { file = 'map.md', pattern = '^\\| [^|]*\\| `([a-z_]+)`', after = '^## Porting map' },\n\
        { file = 'methods.rs', pattern = '^    \\(\"([a-z_]+)\",' },\n]\nallow = [{ value = 'none', why = 'no method' }]\n";
    let map = "| x | `typo` |\n## Porting map\n| a | `tap` |\n| b | `none` |\n| c | `swipe` |\n";
    let root = repo("agree-in", &[("repo-rules.toml", rules), ("map.md", map), ("methods.rs", "    (\"tap\",\n")]);
    let want = "map.md:5: [porting] `swipe` is not one of the values in methods.rs: name a method that exists\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), want.into()));
    std::fs::write(root.join("methods.rs"), "    (\"tap\",\n    (\"swipe\",\n    (\"none\",\n").expect("write");
    let stale = "allow `none`: [porting] nothing needs this exception any more; delete it (no method)\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), stale.into()));
    std::fs::write(root.join("map.md"), "| a | `tap` |\n").expect("write");
    assert_eq!(repo_rules(&root, &["check"]).0, Some(2), "the heading is gone");
}

#[test]
fn every_field_has_one_line_in_the_table() {
    let rules = "[[agree]]\nid = 'fields-listed'\nwhy = 'each field has one line in the table'\neach = 'set'\nonce = true\nat = [\n\
        { file = 'src/state.rs', pattern = '^    pub ([a-z_]+):' },\n\
        { file = 'src/table.rs', pattern = '^    ([a-z_]+) =>' },\n]\n";
    let state = "pub struct S {\n    pub a: u8,\n    pub b: u8,\n}\n";
    let table = "match f {\n    a => 1,\n    a => 2,\n    b => 3,\n    gone => 4,\n}\n";
    let root = repo("agree-set", &[("repo-rules.toml", rules), ("src/state.rs", state), ("src/table.rs", table)]);
    let want = "src/table.rs:3: [fields-listed] `a` again, first at src/table.rs:2: each field has one line in the table\n\
        src/table.rs:5: [fields-listed] `gone` is missing from src/state.rs: each field has one line in the table\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), want.into()));
    std::fs::write(root.join("src/table.rs"), "    b => 3,\n    a => 1,\n").expect("write");
    assert_eq!(repo_rules(&root, &["check"]), (Some(0), String::new()));
}

#[test]
fn every_module_is_named_in_its_crates_map() {
    let rules = "[[mention]]\nid = 'map'\nwhy = 'describe it in MAP.md'\nfiles = ['crates/*/src/*.rs', 'crates/*/src/*/*.rs']\n\
        in = '{crate}/MAP.md'\nas = '^- `([^`]+)`'\nfrom = '{crate}/src'\nallow = [{ files = 'crates/*/src/lib.rs', why = 'the crate' }]\n";
    let files = [
        ("repo-rules.toml", rules),
        ("crates/a/MAP.md", "# a\n\n- `one.rs`: one\n- `sub/`: more\n- `gone.rs`: was here\n"),
        ("crates/a/src/lib.rs", ""),
        ("crates/a/src/one.rs", ""),
        ("crates/a/src/two.rs", ""),
        ("crates/a/src/sub/x.rs", ""),
    ];
    let root = repo("mention", &files);
    let want = "crates/a/src/two.rs: [map] not named in crates/a/MAP.md: describe it in MAP.md\n\
        crates/a/MAP.md:5: [map] `gone.rs`: crates/a/src/gone.rs does not exist: describe it in MAP.md\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), want.into()));
    std::fs::write(root.join("crates/a/MAP.md"), "- `one.rs`\n- `two.rs`\n- `sub/`\n- `lib.rs`\n").expect("write");
    let stale = "allow `crates/*/src/lib.rs`: [map] every file there is named now, or is gone; delete it (the crate)\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), stale.into()));
    std::fs::write(root.join("crates/a/MAP.md"), "nothing\n").expect("write");
    assert_eq!(repo_rules(&root, &["check"]).0, Some(2), "`as` finds no name");
}

#[test]
fn this_repository_keeps_its_own_rules() {
    assert_eq!(repo_rules(Path::new(env!("CARGO_MANIFEST_DIR")), &["check"]), (Some(0), String::new()));
}

#[test]
fn an_unpinned_action_is_reported_unless_it_is_commented_out() {
    let rules = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("repo-rules.toml")).expect("read");
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let workflow = format!(
        "steps:\n  - uses: a/dash@v1\n  - name: x\n    uses: a/key@v1\nuses: a/start@v1\n\
         #   uses: a/comment@v1\n  # - uses: a/comment@v1\n  - run: x # uses: a/comment@v1\n\
         \x20 - uses: a/pinned@{sha} # v1\n  - uses: ./local\n"
    );
    let root = repo("pinned-actions", &[("repo-rules.toml", &*rules), (".github/workflows/a.yml", &*workflow)]);
    let found: String =
        [2, 4, 5].map(|line| format!(".github/workflows/a.yml:{line}: [pinned-actions] pin actions to a full commit SHA\n")).concat();
    assert_eq!(repo_rules(&root, &["check", "--rule", "pinned-actions"]), (Some(1), found));
}

/// The rules `docs/outside.md` was measured with must stay ones that can be run, and each must be on the page.
#[test]
fn the_rules_tried_outside_tinkworks_still_parse_and_are_on_the_page() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let page = std::fs::read_to_string(docs.join("outside.md")).expect("read the page");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(docs.join("outside")).expect("list the rules files") {
        let name = entry.expect("an entry").file_name().into_string().expect("UTF-8");
        let (code, listed) = repo_rules(&docs.join("outside"), &["--rules", &name, "list"]);
        assert_eq!(code, Some(0), "{name}");
        assert!(listed.contains("links: "), "{name}: {listed}");
        assert!(page.contains(&format!("](outside/{name})")), "{name} is not on the page");
        names.push(name);
    }
    assert_eq!(names.len(), 5, "{names:?}");
}

#[test]
fn an_action_of_the_same_repository_needs_no_pin() {
    let rules = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("repo-rules.toml")).expect("read");
    let workflow = "jobs:\n  a:\n    uses: $/.github/workflows/b.yml\n  b:\n    steps:\n      - uses: $/.github/actions/x\n\
        \x20     - uses: \"$/.github/actions/x\"\n      - uses: ./.github/actions/x\n      - uses: a/tag@v1\n      - uses: $a/tag@v1\n";
    let root = repo("same-repository-actions", &[("repo-rules.toml", &*rules), (".github/workflows/a.yml", workflow)]);
    let found = [9, 10].map(|line| format!(".github/workflows/a.yml:{line}: [pinned-actions] pin actions to a full commit SHA\n"));
    assert_eq!(repo_rules(&root, &["check", "--rule", "pinned-actions"]), (Some(1), found.concat()));
}

#[test]
fn license_is_one_choice_everywhere() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(read("LICENSE-FSL.md").contains("FSL-1.1-ALv2"));
    assert!(read("Cargo.toml").contains("license = \"FSL-1.1-ALv2\""));
    assert!(read("deny.toml").contains("\"FSL-1.1-ALv2\""));
    assert!(read("README.md").contains("FSL-1.1-ALv2"));
    for old in ["LICENSE-MIT", "LICENSE-APACHE"] {
        assert!(!root.join(old).exists(), "{old} must not exist");
    }
}

// Symlinks. The rule: a symlink is read as the file it leads to, at its own path, and a link to one resolves when
// that target is a file or folder git lists (or would add). What can't be followed is an error, never a pass.

const LINKS: &str = "[[link]]\nid = 'links'\nwhy = 'x'\nfiles = ['**/*.md']\n";

/// A repository with `repo-rules.toml` holding `rules`, the files, and then the symlinks `(path, target)`.
#[cfg(unix)]
fn linked(name: &str, rules: &str, files: &[(&str, &str)], links: &[(&str, &str)]) -> PathBuf {
    let mut all = vec![("repo-rules.toml", rules)];
    all.extend_from_slice(files);
    let root = repo(name, &all);
    for (path, target) in links {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::os::unix::fs::symlink(target, path).expect("symlink");
    }
    root
}

#[cfg(unix)]
#[test]
fn a_symlinked_markdown_file_is_checked_from_its_own_folder() {
    // The issue's reproduction: `t.md` has a link that breaks from `x/`, and `x/s.md` leads to it.
    let (bad, ok) = ("[bad](nope.md)\n", "[ok](../t.md)\n");
    let root = linked("sym-issue", LINKS, &[("t.md", bad), ("other.md", "x\n")], &[("x/s.md", "../t.md")]);
    let want = "t.md:1: [links] nope.md: no such file\nx/s.md:1: [links] nope.md: no such file\n";
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), want.into()));
    // Only the symlink added: the file it leads to is new and not ignored, so it counts all the same.
    commit(&root);
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), want.into()));
    // Links are read from the symlink's folder, not the target's: this one is good only from `x/`.
    std::fs::write(root.join("t.md"), ok).expect("write");
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "t.md:1: [links] ../t.md: no such file\n".into()));
}

#[cfg(unix)]
#[test]
fn a_rule_that_matches_only_symlinks_still_has_files() {
    let root = linked("sym-only", LINKS, &[], &[("a.md", "real.md")]);
    std::fs::write(root.join("real.md"), "[bad](nope.md)\n").expect("write");
    std::fs::write(root.join(".gitignore"), "real.md\n").expect("write");
    commit(&root);
    // The target is ignored: git doesn't list it, so the symlink can't be read. That is an error, not "no file".
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("a.md") && err.contains("real.md"), "{err}");
    std::fs::write(root.join(".gitignore"), "").expect("write");
    assert_eq!(
        repo_rules(&root, &["check"]),
        (Some(1), "a.md:1: [links] nope.md: no such file\nreal.md:1: [links] nope.md: no such file\n".into())
    );
}

#[cfg(unix)]
#[test]
fn a_link_to_a_symlink_resolves_when_its_target_does() {
    let md = "[l](link.txt) [f](dl) [c](chain1) [slash](dl/) [anchor](link.md#top)\n";
    let files = [("b.md", md), ("real.txt", "x\n"), ("d2/x.txt", "x\n"), ("real.md", "# Top\n")];
    let links = [("link.txt", "real.txt"), ("dl", "d2"), ("chain1", "chain2"), ("chain2", "real.txt"), ("link.md", "real.md")];
    let root = linked("sym-good", LINKS, &files, &links);
    assert_eq!(repo_rules(&root, &["check"]), (Some(0), String::new()));
    // A new untracked target counts, like any new file.
    commit(&root);
    std::fs::write(root.join("new.txt"), "x\n").expect("write");
    std::os::unix::fs::symlink("new.txt", root.join("n.txt")).expect("symlink");
    std::fs::write(root.join("c.md"), "[n](n.txt) [h](link.md#nope)\n").expect("write");
    let (code, out) = repo_rules(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(1), "c.md:1: [links] link.md#nope: no heading #nope in link.md\n"));
}

#[cfg(unix)]
#[test]
fn a_link_to_a_symlink_that_leads_nowhere_is_an_error() {
    let md = "[a](broken) [b](chain1) [c](ign) [d](dl/x.txt) [e](loop1)\n";
    let files = [("b.md", md), ("d2/x.txt", "x\n"), (".gitignore", "ignored.txt\n"), ("ignored.txt", "x\n")];
    let links = [("broken", "gone.txt"), ("chain1", "chain2"), ("chain2", "gone.txt"), ("ign", "ignored.txt"), ("dl", "d2")];
    let root = linked("sym-bad", LINKS, &files, &[&links[..], &[("loop1", "loop2"), ("loop2", "loop1")]].concat());
    let (code, out) = repo_rules(&root, &["check"]);
    let want = "b.md:1: [links] broken: no such file: broken -> gone.txt\n\
        b.md:1: [links] chain1: no such file: chain2 -> gone.txt\n\
        b.md:1: [links] ign: no such file: ign -> ignored.txt\n\
        b.md:1: [links] dl/x.txt: no such file: dl is a symlink, which GitHub doesn't follow\n\
        b.md:1: [links] loop1: no such file: loop1 -> loop2 is a loop of symlinks\n";
    assert_eq!((code, out.as_str()), (Some(1), want));
}

#[cfg(unix)]
#[test]
fn a_symlink_loop_that_must_be_read_is_an_error() {
    let root = linked("sym-loop", LINKS, &[("ok.md", "x\n")], &[("a.md", "b.md"), ("b.md", "a.md")]);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("loop"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_target_outside_the_repository_is_never_read() {
    let name = "sym-outside";
    let root = linked(name, LINKS, &[("ok.md", "[l](out)\n")], &[]);
    let outside = root.parent().expect("a parent").join(format!("{name}-outside.md"));
    std::fs::write(&outside, "[bad](nope.md)\n").expect("write");
    for target in [format!("../{name}-outside.md"), outside.display().to_string()] {
        std::os::unix::fs::symlink(&target, root.join("s.md")).expect("symlink");
        let (code, out, err) = repo_rules_err(&root, &["check"]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{target}: {err}");
        assert!(err.contains("outside the repository"), "{err}");
        // Only a link to it: not read, and not judged either.
        std::fs::remove_file(root.join("s.md")).expect("rm");
        std::os::unix::fs::symlink(&target, root.join("out")).expect("symlink");
        let (code, out, err) = repo_rules_err(&root, &["check"]);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{target}: {err}");
        assert!(err.contains("outside the repository"), "{err}");
        std::fs::remove_file(root.join("out")).expect("rm");
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_into_a_submodule_can_not_be_judged() {
    let root = linked("sym-submodule", LINKS, &[("a.md", "[s](sub) [t](sub/x.md)\n")], &[]);
    std::fs::create_dir_all(root.join("sub")).expect("mkdir");
    let sha = "1234567890123456789012345678901234567890";
    let cached = format!("160000,{sha},sub");
    assert!(
        Command::new("git").args(["update-index", "--add", "--cacheinfo", &cached]).current_dir(&root).status().expect("git").success()
    );
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("submodule"), "{err}");
    // The submodule itself is a good link; only what is inside it can't be told.
    std::fs::write(root.join("a.md"), "[s](sub)\n").expect("write");
    assert_eq!(repo_rules(&root, &["check"]), (Some(0), String::new()));
    std::os::unix::fs::symlink("sub/x.md", root.join("s.md")).expect("symlink");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("submodule"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_checkout_that_writes_symlinks_as_text_follows_them_too() {
    // On Windows, `core.symlinks=false` makes git write a symlink as a small file holding its target.
    let source = linked("sym-win-source", LINKS, &[("t.md", "[bad](nope.md)\n")], &[("x/s.md", "../t.md"), ("x/f", "../t.md")]);
    std::fs::write(source.join("x/g.md"), "[f](f) [t](../t.md)\n").expect("write");
    commit(&source);
    let copy = Path::new(env!("CARGO_TARGET_TMPDIR")).join("sym-win-copy");
    let _ = std::fs::remove_dir_all(&copy);
    let cloned = Command::new("git").args(["clone", "-q", "-c", "core.symlinks=false"]).arg(&source).arg(&copy).status().expect("git");
    assert!(cloned.success());
    assert!(std::fs::symlink_metadata(copy.join("x/s.md")).expect("stat").is_file(), "git wrote a plain file");
    let want = "t.md:1: [links] nope.md: no such file\nx/s.md:1: [links] nope.md: no such file\n";
    assert_eq!(repo_rules(&copy, &["check"]), (Some(1), want.into()));
    // A plain file that has taken the place of a symlink with other text in it can't be told from an edit.
    std::fs::write(copy.join("x/s.md"), "[edited](t.md)\n").expect("write");
    let (code, out, err) = repo_rules_err(&copy, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("x/s.md"), "{err}");
}

#[cfg(unix)]
#[test]
fn every_rule_that_reads_by_pattern_follows_a_symlink() {
    let rules = "[[forbid]]\nid = 'todo'\nwhy = 'file an issue'\nfiles = ['src/**/*.rs']\npattern = 'TODO'\n";
    let files = [("other/a.rs", "// TODO\n"), ("other/dir/b.rs", "x\n")];
    let root = linked("sym-forbid", rules, &files, &[("src/a.rs", "../other/a.rs"), ("src/dir", "../other/dir")]);
    // The target is outside the files the rule names, and is read all the same. A folder symlink is no file.
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "src/a.rs:1: [todo] file an issue\n".into()));
    std::os::unix::fs::symlink("../gone.rs", root.join("src/c.rs")).expect("symlink");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("src/c.rs"), "{err}");
    // An `agree` place that is a symlink out of the repository is not read.
    let agree = "[[agree]]\nid = 'v'\nwhy = 'same'\nat = [{ file = 'a', pattern = '^v (.+)' }, { file = 'l', pattern = '^v (.+)' }]\n";
    let root = linked("sym-agree", agree, &[("a", "v 1\n")], &[("l", "../sym-agree-outside")]);
    std::fs::write(root.parent().expect("a parent").join("sym-agree-outside"), "v 1\n").expect("write");
    let (code, _, err) = repo_rules_err(&root, &["check"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("outside the repository"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_required_match_is_read_from_the_file_a_symlink_leads_to() {
    let rules = "[[require]]\nid = 'unsafe-policy'\nwhy = 'say it'\ndirs = ['crates/*/src']\nfile = 'lib.rs'\n\
        pattern = '^#!\\[forbid\\(unsafe_code\\)\\]|^// unsafe: \\S'\n\
        [[require]]\nid = 'perms'\nwhy = 'least rights'\nfiles = ['.github/workflows/*.yml']\npattern = '^permissions:'\n";
    let files = [
        ("crates/a/src/lib.rs", "#![forbid(unsafe_code)]\n"),
        ("crates/b/src/lib.rs", "//! Neither.\n"),
        (".github/workflows/ci.yml", "permissions: {}\n"),
    ];
    let links = [("crates/c/src/lib.rs", "../../a/src/lib.rs"), ("crates/d/src/lib.rs", "../../b/src/lib.rs")];
    let root = linked("require-match", rules, &files, &links);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    let line =
        |at: &str| format!("{at}/src/lib.rs:1: [unsafe-policy] no match for `^#!\\[forbid\\(unsafe_code\\)\\]|^// unsafe: \\S`: say it\n");
    assert_eq!((code, out), (Some(1), line("crates/b") + &line("crates/d")), "{err}");
    write(&root, ".github/workflows/new.yml", "on: push\n");
    let (code, out) = repo_rules(&root, &["check", "--rule", "perms"]);
    assert_eq!((code, out.as_str()), (Some(1), ".github/workflows/new.yml:1: [perms] no match for `^permissions:`: least rights\n"));
}

// Review of the symlink change: what a symlink that leads nowhere must not pass for, and the paths that must not leave.

#[cfg(unix)]
#[test]
fn require_is_not_met_by_a_symlink_that_leads_nowhere() {
    let rules = "[[require]]\nid = 'req'\nwhy = 'say what it is'\ndirs = ['crates/*']\nfile = 'README.md'\n";
    let files = [("real.md", "x\n"), ("crates/c/README.md", "x\n"), ("crates/d/x.txt", "x\n")];
    let links = [("crates/a/README.md", "gone.md"), ("crates/b/README.md", "../../real.md"), ("crates/d/README.md", "../")];
    let root = linked("sym-require", rules, &files, &links);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(out.contains("crates/a/README.md: [req] crates/a/README.md leads nowhere"), "{out}");
    // A symlink to a folder is no file either; one to a file, and a real file, are.
    assert!(out.contains("crates/d: [req] no README.md"), "{out}");
    assert!(!out.contains("crates/b") && !out.contains("crates/c"), "{out}");
    // One that leaves the repository can't be judged.
    std::fs::create_dir_all(root.join("crates/e")).expect("mkdir");
    std::os::unix::fs::symlink("../../../outside.md", root.join("crates/e/README.md")).expect("symlink");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("outside the repository"), "{err}");
}

#[cfg(unix)]
#[test]
fn mention_does_not_take_a_symlink_that_leads_nowhere_for_a_file() {
    let rules = "[[mention]]\nid = 'map'\nwhy = 'name it'\nfiles = ['src/a.rs']\nin = 'MAP.md'\nas = '^- `([^`]+)`'\n";
    let map = "- `src/a.rs`\n- `src/b`\n- `src/c`\n";
    let root = linked("sym-mention", rules, &[("src/a.rs", "x\n"), ("MAP.md", map)], &[("src/b", "gone"), ("src/c", "a.rs")]);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(out, "MAP.md:2: [map] `src/b`: src/b does not exist (src/b -> gone leads nowhere): name it\n");
    // A file that must be named and is a symlink to nothing is said once, by the rule.
    let rules = "[[mention]]\nid = 'map'\nwhy = 'name it'\nfiles = ['src/*']\nin = 'MAP.md'\nas = '^- `([^`]+)`'\n";
    std::fs::write(root.join("repo-rules.toml"), rules).expect("write");
    std::fs::write(root.join("MAP.md"), "- `src/a.rs`\n- `src/c`\n").expect("write");
    std::fs::remove_file(root.join("src/b")).expect("rm");
    std::os::unix::fs::symlink("gone", root.join("src/b")).expect("symlink");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(out.contains("src/b: [map] src/b leads nowhere"), "{out}");
}

#[cfg(unix)]
#[test]
fn a_dotdot_below_a_folder_git_does_not_list_never_leaves_the_repository() {
    let agree = "[[agree]]\nid = 'v'\nwhy = 'same'\nat = [{ file = 'a', pattern = '^v (.+)' }, { file = 'ign/../../outdir/o.md', pattern = '^v (.+)' }]\n";
    let root = repo("dotdot", &[("repo-rules.toml", agree), (".gitignore", "ign/\n"), ("a", "v 1\n"), ("ign/x", "x\n")]);
    let outdir = root.parent().expect("a parent").join("outdir");
    std::fs::create_dir_all(&outdir).expect("mkdir");
    std::fs::write(outdir.join("o.md"), "v 2\n").expect("write");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    // Read, it would be a disagreement (exit 1); it is not read.
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("..") && err.contains("o.md"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_tracked_symlink_replaced_by_a_file_is_that_file() {
    let rules = "[[forbid]]\nid = 'todo'\nwhy = 'file an issue'\nfiles = ['**/*.md']\npattern = 'TODO'\n";
    let root = linked("sym-replaced", rules, &[("t.md", "ok\n")], &[("s.md", "t.md")]);
    commit(&root);
    std::fs::remove_file(root.join("s.md")).expect("rm");
    std::fs::write(root.join("s.md"), "TODO\n").expect("write");
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "s.md:1: [todo] file an issue\n".into()));
}

#[cfg(unix)]
#[test]
fn a_file_in_conflict_is_listed_once() {
    let rules = "[[forbid]]\nid = 'todo'\nwhy = 'file an issue'\nfiles = ['**/*.rs']\npattern = 'TODO'\n";
    let root = repo("conflict", &[("repo-rules.toml", rules), ("a.rs", "x\n")]);
    commit(&root);
    let git = |args: &[&str]| {
        Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&root)
            .output()
            .expect("git")
    };
    assert!(git(&["checkout", "-q", "-b", "other"]).status.success());
    std::fs::write(root.join("a.rs"), "// TODO one\n").expect("write");
    assert!(git(&["commit", "-qam", "o"]).status.success());
    assert!(git(&["checkout", "-q", "-"]).status.success());
    std::fs::write(root.join("a.rs"), "// TODO two\n").expect("write");
    assert!(git(&["commit", "-qam", "m"]).status.success());
    assert!(!git(&["merge", "other"]).status.success(), "a conflict");
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!(code, Some(1), "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "one for each side, not for each stage: {out}");
}

#[cfg(unix)]
#[test]
fn a_root_below_the_top_follows_a_symlink_to_a_file_elsewhere_in_the_repository() {
    let rules = "[[link]]\nid = 'links'\nwhy = 'x'\nfiles = ['**/*.md']\n";
    let root = linked("sym-below", "", &[("sub/repo-rules.toml", rules), ("other.md", "[bad](nope.md)\n")], &[("sub/s.md", "../other.md")]);
    let sub = root.join("sub");
    let (code, out, err) = repo_rules_err(&sub, &["check"]);
    assert_eq!((code, out.as_str()), (Some(1), "s.md:1: [links] nope.md: no such file\n"), "{err}");
    // Above the top of the repository is still outside.
    std::os::unix::fs::symlink("../../x.md", sub.join("up.md")).expect("symlink");
    let (code, _, err) = repo_rules_err(&sub, &["check"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("outside the repository"), "{err}");
}

#[cfg(unix)]
#[test]
fn an_anchor_in_a_link_to_a_symlinked_markdown_file_is_checked() {
    let root = linked("sym-anchor", LINKS, &[("g.md", "# Real\n"), ("a.md", "[x](guide#nope) [y](guide#real)\n")], &[("guide", "g.md")]);
    assert_eq!(repo_rules(&root, &["check"]), (Some(1), "a.md:1: [links] guide#nope: no heading #nope in guide\n".into()));
}

#[cfg(unix)]
#[test]
fn a_symlink_to_a_folder_is_left_out_with_a_note() {
    let rules = "[[forbid]]\nid = 'todo'\nwhy = 'file an issue'\nfiles = ['**/*.rs']\npattern = 'TODO'\n";
    let root = linked("sym-folder-note", rules, &[("d/a.rs", "ok\n"), ("src/b.rs", "ok\n")], &[("src/dl.rs", "../d")]);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(0), ""), "{err}");
    assert!(err.contains("note: src/dl.rs is a symlink to a folder"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_new_file_named_like_a_line_of_gits_listing_is_new() {
    let rules = "[[forbid]]\nid = 'todo'\nwhy = 'file an issue'\nfiles = ['**/*.rs']\npattern = 'TODO'\n";
    let name = "100644 0000000000000000000000000000000000000000 0\tx.rs";
    let root = repo("sym-listing", &[("repo-rules.toml", rules), (name, "// TODO\n")]);
    let (code, out, err) = repo_rules_err(&root, &["check"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(out.starts_with(name), "{out}");
}
