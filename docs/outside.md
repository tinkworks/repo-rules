# Tried on repositories outside tinkworks

Five public Rust repositories that share no template with ours, checked on 2026-12-25 with repo-rules 0.5.4 (built from
743b234). Everything ran on local shallow clones; nothing was pushed to those repositories or opened on them.

| Repository | Commit | Why this one | Rules |
| --- | --- | --- | --- |
| [sharkdp/fd](https://github.com/sharkdp/fd) | d5e5384 | a single crate | [fd.toml](outside/fd.toml) |
| [GitoxideLabs/gitoxide](https://github.com/GitoxideLabs/gitoxide) | 07b0625 | 101 packages; also 142 symlinks and three `Cargo.lock` | [gitoxide.toml](outside/gitoxide.toml) |
| [sharkdp/bat](https://github.com/sharkdp/bat) | 61398f0 | a build script; also 94 submodules, not checked out | [bat.toml](outside/bat.toml) |
| [astral-sh/ruff](https://github.com/astral-sh/ruff) | c43b2af | a git dependency; also 57 packages and 9,563 files | [ruff.toml](outside/ruff.toml) |
| [rustls/rustls](https://github.com/rustls/rustls) | e3b09ee | two `Cargo.lock` | [rustls.toml](outside/rustls.toml) |

## Without a rules file

There are no default rules. In all five, `repo-rules check` is exit 2: `read <repository>/repo-rules.toml: No such file or
directory`.

## With a short rules file

Each file has two rules in common, `links` and `pinned-actions` (copied from this repository's `repo-rules.toml`), and
one or two that fit the repository. No run crashed or ended in exit 2. "Right" means that what the report says is true
of the file, not that its owner would want it changed.

| Repository | Rules | Reports | Right | Wrong | Not settled | Time (median of 20) |
| --- | --- | --- | --- | --- | --- | --- |
| fd | 4 | 11 | 11 | 0 | 0 | 9 ms |
| gitoxide | 4 | 10 | 8 | 2 | 0 | 130 ms |
| bat | 4 | 16 | 16 | 0 | 0 | 21 ms |
| ruff | 3 | 183 | 12 | 169 | 2 | 164 ms |
| rustls | 4 | 89 | 70 | 19 | 0 | 27 ms |

Measured on 2026-12-25 on a cloud VM (4 vCPUs of an Intel Xeon at 2.10 GHz, 15 GB, Linux), files in the page cache, with
a release build and this command, timed 22 times with the first two left out:

```bash
repo-rules -C <clone> --rules "$PWD/docs/outside/<name>.toml" check
```

The slowest single run was 199 ms, on ruff, so no case was slow.

### What was right

- **fd**: 9 actions pinned to a tag or branch, and 2 `#[allow]`. Its README and `Cargo.toml` agree on the Rust version.
- **gitoxide**: 5 broken links (four to `###Linux` and the like, one with doubled parentheses), 2 actions at `@master`, which
  the repository excuses for zizmor, and `gix-fsmonitor-daemon` without a changelog.
- **bat**: 15 broken links, all in the translated READMEs in `doc/`: paths written as if from the top, a syntax file that
  moved, and anchors of headings that were translated. One `thread::sleep` in a test. The build script fetches nothing.
- **ruff**: `libfuzzer-sys` in `fuzz/Cargo.toml` is a git dependency without a commit; 6 workflows used at `@main`; 4 links in the
  vendored typeshed to files that were not vendored; 1 link in a changelog that was meant as an example.
- **rustls**: 70 actions pinned to a tag or branch. The Rust version agrees in three manifests and CI, and the library has no
  `unsafe`.

### What was wrong

| Where | Reports | Why | What to do |
| --- | --- | --- | --- |
| rustls, `website/content/` | 19 | the site generator resolves `/x.svg` and `@/page.md` | an `allow` entry for the folder: then none is left |
| ruff, `docs/` | 92 | links to pages written when the site is built, which git ignores | an `allow` entry for the folder |
| ruff, `docs/editors/migration.md` | 5 | the site reads `{: #id }` as a heading's id | `heading_ids = true`, which wasn't set ([#90](https://github.com/tinkworks/repo-rules/issues/90)) |
| ruff, `.agents/` | 7 | a template whose targets are placeholders | an `allow` entry for the folder |
| ruff, `pinned-actions` | 65 | `uses: $/...` is the same repository | [#89](https://github.com/tinkworks/repo-rules/issues/89) |
| gitoxide, `pinned-actions` | 1 | the `uses:` line is commented out | [#88](https://github.com/tinkworks/repo-rules/issues/88) |
| gitoxide, `license` | 1 | our rule: `gix-imara-diff` is under Apache-2.0 alone, and has that license | a better rule |

With `docs/` and `.agents/` allowed and `$/` accepted, ruff has the 12 right reports left. The price is that nothing in
`docs/` is checked any more. Some of the 92 may be broken on the site too: that takes building it, which wasn't done.

Not settled: 2 reports in ruff's `docs/` depend on the anchor GitHub makes for a heading that ends in an empty `<span>`
([#91](https://github.com/tinkworks/repo-rules/issues/91)).

### What was missed

A second, cruder search (a regular expression over the same Markdown files) found no link to a missing file that
`repo-rules` had not reported, but for one line of prose that only looks like a link definition. It did not look at
anchors. Links written in HTML were not checked: bat has 50 relative ones, gitoxide 3 and ruff 209. A rule can ask for them
since, with `html = true`.

## With external links

Not run: repo-rules 0.5.4 can't check them. [lychee.md](lychee.md) has two of our own repositories, checked since.
