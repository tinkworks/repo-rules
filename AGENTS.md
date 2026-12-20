# repo-rules

Checks a repository's written rules without compiling anything.

## Map

- `src/rules.rs`: the rules file and checking it. Files come in through a closure, so tests need no disk.
- `src/links.rs`: the relative links in Markdown: their targets, and the headings a `#anchor` may name.
- `src/tree.rs`: what git lists at each path and where symlinks lead; nothing outside the repository is read.
- `src/main.rs`: commands; lists files with `git ls-files` and reads each at most once.
- `repo-rules.toml`: this repository's own rules, checked by `tests/cli.rs`.
- `.github/workflows/release.yml`: releases main's newest green commit when dispatched.

A new kind of rule must earn its place: it can't be said with `forbid` or `agree`, and ast-grep can't do it. Every
kind needs an answer to "how does this rule go stale, and who notices?".

## Rules

- Work on a branch and open a pull request. Never push to `main`.
- A check answers in under a second. Work grows with the change or the named target, never with the
  size of the repository.
- Never report success for work that didn't happen: no match, no input or an unreadable file is an
  error with its own exit code.
- A new dependency needs a reason: `default-features = false`, only the features used, one version
  of every crate (`deny.toml`).
- No `unsafe`.
- Unit tests live in the module. `tests/cli.rs` runs the built binary. Tests write only under
  `CARGO_TARGET_TMPDIR`.
- A number in the README names the machine, the date and the command that reproduces it.

## Validate

```bash
cargo fmt --check && cargo lint && cargo t
```

CI also runs `cargo deny`, `cargo shear`, actionlint, zizmor, shellcheck and typos. `ci` is the one check to
require.

## Releasing

Dispatching the Release workflow publishes main's newest green commit, and its bump pull request moves main to the
next version. Do it without asking once the version is ready and has proven its value:
[RELEASING.md](RELEASING.md), which is the same in every tool, says what that takes. The workflow runs the released
release-plan that `ci/tools.txt` pins (`scripts/pinned-binary.sh`), never the one in the tree.

## Main is red

The run summary lists the merges it covers and has the command that reruns each failed test alone at
the middle one. Repeat until one merge is left, then fix forward. By hand:

```bash
gh workflow run ci.yml -f job=rust -f ref=<full sha> -f test='test(=name)'
```

If it also fails on your machine, [one-unit](https://github.com/tinkworks/one-unit) finds the merge in seconds:

```bash
one-unit test repo-rules rules::tests::<name> --range <last green sha>..origin/main
one-unit test repo-rules::cli <name> --range <last green sha>..origin/main
```
