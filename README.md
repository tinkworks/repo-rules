# repo-rules

Checks a repository's written rules without compiling anything: text that must not appear or not spread, files that must
not be there, values that must match across files, numbers that may only move one way, relative links that must resolve,
files every folder of a kind must have, lines every file of a kind must hold, files a document must name, and the crates
allowed to use `unsafe`.

```console
$ repo-rules check
src/worker.rs:41: [sleep] wait on the event, not on time
clippy.toml:2: [msrv] `1.98` here, `1.99` at Cargo.toml:6: clippy must lint for the Rust version we promise
repo-rules: 2 rule(s), 2 problem(s)
```

## Install

```bash
cargo binstall --git https://github.com/tinkworks/repo-rules repo-rules    # a prebuilt binary
```

Or unpack `repo-rules-<target>-v<version>.tar.gz` from the
[releases](https://github.com/tinkworks/repo-rules/releases): Linux on x86_64 and arm64, macOS on Apple silicon.
Elsewhere, build it with `cargo install --locked --git https://github.com/tinkworks/repo-rules`.

## Use

```bash
repo-rules check                 # every rule
repo-rules check --rule sleep    # one rule
repo-rules check --base <rev>    # also compare with a commit, for `ratchet` and `may = "not-grow"`
repo-rules check --external      # also fetch links to other sites, for `link` rules with `external`
repo-rules list                  # the rules, and why each exists
repo-rules list --counts         # also how much is left of what may not grow, file by file
```

Rules live in `repo-rules.toml`:

```toml
[[forbid]]
id = "sleep"
why = "wait on the event, not on time"
files = ["src/**/*.rs"]
pattern = 'thread::sleep\('
allow = [{ files = "src/clock.rs", why = "the one place that sleeps" }]

[[forbid]]
id = "ignored-test"
why = "say why the test is ignored"
files = ["**/*.rs"]
pattern = '#\[ignore'
unless = '#\[ignore = "'                     # a line that also matches this is fine

[[forbid]]
id = "include-outside-crate"
why = "cargo package leaves the file out"
files = ["crates/*/src/*.rs"]
pattern = 'include_(str|bytes)!\("(\.\./){2}'
tokens = "rust"                             # match Rust's tokens, not lines

[[forbid]]
id = "unsafe"
why = "keep `unsafe` in the boundary crates"
files = ["**/*.rs", "**/Cargo.toml"]
pattern = '\bunsafe\s*\{|\bunsafe_code\b'
allow = [{ files = "crates/edge/**", why = "mmap and a signal mask" }]
boundary = { lints = ["rust::unsafe_op_in_unsafe_fn", "clippy::undocumented_unsafe_blocks"] }

[[forbid]]
id = "script-home"
why = "shell scripts live in scripts/"
files = ["tools/**"]
pattern = '^#!.*\b(bash|dash|zsh|sh)\b'
line = 1                                    # match only the first line

[[forbid]]
id = "no-sh-outside"
why = "shell scripts live in scripts/"
files = ["tools/**/*.sh"]                   # no `pattern`: no such file may be there

[[forbid]]
id = "unwrap"
why = "use expect or ?"
files = ["src/**/*.rs", "!src/gen/**"]      # `!`: left out, whatever is in it
pattern = '\.unwrap\(\)'
may = "not-grow"                            # old ones may stay, a change may not add one
skip = ["comments", "tests"]                # leave out comments and `#[cfg(test)]` items
excuse = '// unwrap-ok: \w'                 # fine with this on the line or the line above

[[forbid]]
id = "doc-shell"
why = "a shell block in a doc is one call into tools/"
files = ["docs/**/*.md"]
pattern = '&&|\|\||;|\$\('
code = ["bash", "sh", "console"]            # only inside Markdown code blocks in these languages

[[link]]
id = "links"
why = "a relative link goes nowhere"
files = ["**/*.md"]
allow = [{ files = "website/content/**", why = "the site generator resolves these" }]

[[agree]]
id = "msrv"
why = "clippy must lint for the Rust version we promise"
at = [
    { file = "Cargo.toml", pattern = '^rust-version = "(.+)"' },
    { file = "clippy.toml", pattern = '^msrv = "(.+)"' },
]

[[agree]]
id = "porting-map"
why = "the porting map names methods that exist"
each = "in"                                 # each value of the first place is one of the rest's
at = [
    { file = "docs/porting.md", pattern = '^\| [^|]*\| `([a-z_]+)`', after = '^## Porting map' },
    { file = "src/methods.rs", pattern = '^    \("([a-z_]+)",', after = 'const METHODS', until = '^\];' },
]
allow = [{ value = "none", why = "no method does this" }]

[[agree]]
id = "fields-listed"
why = "each field has one line in the table"
each = "set"                                # every place has the same values, in any order
once = true                                 # and none of them twice
at = [
    { file = "src/state.rs", pattern = '^    pub ([a-z_]+):' },
    { file = "src/table.rs", pattern = '^    ([a-z_]+) =>' },
]

[[agree]]
id = "same-lints"
why = "every crate has the same clippy.toml"
at = [{ file = "crates/*/clippy.toml" }]    # a glob: every file it matches; no `pattern`: the whole file is the value

[[ratchet]]
id = "coverage"
why = "coverage only goes up"
file = "codecov.yml"
pattern = '^\s*target: (\d+(?:\.\d+)?)%'   # exactly one group, matching exactly once
may = "rise"                                # or "fall"
allow = [{ from = 80, to = 78, why = "dropped generated code" }]

[[require]]
id = "fixture-provenance"
why = "say where a fixture came from"
dirs = ["**/testdata", "**/testdata/**"]    # folders that hold a file themselves
file = "provenance.jsonc"
up-to = ["testdata"]                        # a folder above also counts, up to the nearest `testdata`
allow = [{ dirs = "crates/old/testdata/**", why = "predates the rule" }]

[[require]]
id = "unsafe-policy"
why = "every crate says whether it may use unsafe"
dirs = ["crates/*/src"]
file = "lib.rs"
pattern = '^#!\[forbid\(unsafe_code\)\]|^// unsafe: \S'   # the file must also hold a line that matches

[[require]]
id = "crate-lints"
why = "every crate root denies these lints, or says why not"
files = ["crates/*/src/lib.rs"]             # each file these match, in place of `dirs` and `file`
pattern = ['#!\[deny\([^)]*\bclippy::todo\b', '#!\[deny\([^)]*\bclippy::dbg_macro\b']   # a match for each
tokens = "rust"                             # however the attribute is wrapped
excuse = '^// lints: \S'                    # or a comment that says why not

[[mention]]
id = "map"
why = "describe a new module in its crate's MAP.md"
files = ["crates/*/src/*.rs", "crates/*/src/*/*.rs"]
in = "{crate}/MAP.md"                       # {crate}: the file's path up to the glob's first wildcard
as = '^- `([^`]+)`'                         # one group: a name, relative to `from`
from = "{crate}/src"                        # default: the document's folder
allow = [{ files = "crates/*/src/{lib,main}.rs", why = "the crate itself" }]

[[mention]]
id = "map-prose"
why = "describe a new module in its crate's MAP.md"
files = ["crates/*/src/*.rs", "crates/*/src/*/**"]
in = "{crate}/MAP.md"
as = '`([^`]+)`'                             # any name in backticks names a file...
from = "{crate}/src"
suffixes = [".rs"]                          # `foo.rs` beside `foo/` is one module, named by `foo`, `foo/` or `foo.rs`
exist = { as = '^- `([^`]+\.rs)`', from = ["{crate}/src", "{crate}"] }   # ...but only these must be files
```

Patterns are [regular expressions](https://docs.rs/regex/latest/regex/#syntax), matched a line at a time. In
globs, `*` stops at `/` and `**` doesn't. It checks the files git tracks and new ones git doesn't ignore.

A glob that starts with `!` in `files` or `dirs` leaves out what it matches, whatever the order of the list. Use it for
what is not the rule's business, such as vendored or generated code: nothing there is checked, so it can't go out of date.
Use `allow` for an exception with a reason, which must go once nothing needs it.

- A `!glob` that matches nothing in the folders the other globs start in is a note, as it may be a typo. In `dirs` it
  matches folders, as the other globs do.
- What is left out is still there for the rest: a link may lead to it, and a `mention` document may name it. A `mention`
  document whose files are all left out isn't read.
- A list of only `!globs` is an error, and so is one that leaves nothing to check. A `forbid` with `boundary` can't have
  any, or a crate could opt in unseen.
- For a name that starts with `!`, write `\!`.

A UTF-8 byte-order mark at the start of a file is no part of its first line, so `^` matches after it. To forbid the mark
itself, use a `forbid` with `^\x{FEFF}` and without `tokens`.

With `line = 1`, a `forbid` matches only the first line of each file, such as a shebang; no other line can be asked for.
It can't be used with `tokens` or `boundary`, nor with `code`, as a file's first line is never inside a block.

Without `pattern`, a `forbid` says that no file `files` matches may be there: each one is a problem, once, at its path. No
file is read, so a symlink counts as itself, and no other key but `allow` can be used. That nothing matches is what such a
rule asks for, so it holds where another rule would be exit 2. A glob that starts in a folder that isn't there is a note,
as it may be a typo; `old/**` and a file's own name are about the folder above.

With `tokens = "rust"`, a `forbid` matches the file's Rust tokens instead, written out as one line: comments are
gone, two words keep one space between them and there is no other whitespace, and the paths in strings have `.` and
`x/..` folded out. So `include_str!(\n    "./../../x",\n)` reads `include_str!("../../x",)`, and a match is reported
at the line its first token is on. Write the pattern for that form: `unsafe fn`, `f(a,b)`. `^` and `$` are the
start and end of the file, and `unless` is an error, as there are no lines to excuse (use `excuse`).
It is not a parser: it knows
comments, strings and character literals, and a string or comment that doesn't end is exit 2. Paths are folded by
their text, so `concat!` and symlinks are not followed. A string literal that spans lines keeps its newline.

With `code`, a `forbid` matches only the lines inside a Markdown file's fenced code blocks (```` ``` ```` or `~~~`) in
those languages, still a line at a time and reported at the file's own line. A block's language is the first word after
its fence, up to a space or a comma, in any case: `Bash` and `bash,ignore` are `bash`. `code = ["*"]` is any fenced
block, one without a language too. To say what a line must be, forbid every line `unless` it is that:
`pattern = '\S'` with `unless = '^(\$ )?(make|scripts/)'`.

- Blocks are read with the parser `link` uses, so one in a list or a quote counts, and `^` is where its code starts, after
  the `>` or the indentation. One shown inside another block or an HTML comment is no block, and neither is indented code.
- `excuse` sees the file's lines as they are, so for a block's first line the one above is the fence.
- When no file has such a block, that is exit 2, as the languages may be misspelled. With `may = "not-grow"`, a note says
  that nothing was compared when no changed file has one.
- A file that is not `.md` is exit 2. `line`, `tokens`, `skip` and `boundary` can't be used with it.

With `skip`, a `forbid` leaves out parts of a Rust file and still matches a line at a time, at the file's own line
numbers. `"comments"` reads a comment, a doc comment too, as spaces, or as nothing at the end of a line; `unless` doesn't
see it either. `"tests"` does the same to each item under `#[cfg(test)]` (a module, a function, an `impl`, a `use`), from
its first attribute to its closing brace or `;`. What comes after it is checked.

- `"tests"` reads `#[cfg(test)]` literally: not `#[cfg(any(test, ...))]`, not `#![cfg(test)]`, and not a `mod tests;`'s
  own file, which `files` or `allow` can leave out. On what is not an item, such as a field or a statement, it leaves
  nothing out.
- With `tokens`, only `"tests"` can be used, as there are no comments. `boundary` can't be used with `skip`.
- A file that is not `.rs`, or has a string or comment that doesn't end, is exit 2.

With `excuse`, a `forbid` lets a line through when that line or the one above matches: `// unwrap-ok: <why>`, say. A
comment two lines up excuses nothing, and one at the end of a line of code also counts for the line below it. With
`tokens`, the line is the one the match is reported at, and `excuse` is matched against each comment there, a block
comment a line at a time, never against code or strings. A note says how many lines it let through, so they stay
visible; with `may = "not-grow"`, those in the files that changed. An `allow` entry whose files have only excused lines
is not needed. With `skip`, `excuse` still sees the comments and items that are left out. It can't be used with
`boundary`. Leave it out, and only `allow` lets a site through.

With `boundary`, each `allow` entry of a `forbid` is one crate, written `<crate directory>/**`: the manifest there
must exist, the crate's Rust files must match `pattern` (an `unsafe_code` opt-out alone doesn't count), and
`[lints.<tool>]` in the manifest must set each lint to `deny` or `forbid`, at a priority a lint group can't override.
Such a rule must read `**/*.rs` and `**/Cargo.toml`, and its pattern must match `unsafe_code`, so a crate can't opt in
unseen. It can't use `tokens`, as it reads Cargo.toml. An entry a crate no longer needs is a problem, like any other
exception.

With `may = "not-grow"`, a `forbid` lets old sites stay and fails only when a change adds one. It needs `--base`, as a
`ratchet` does, and counts the lines it finds in the files that differ from the base, there and now, new files git
doesn't track yet among them. It is broken when their sum rose: it prints every site in each file whose own count rose,
old ones too, as it can't tell which is new, then both sums. No number is stored, so there is none to update, and a
site that reached the base some other way fails nobody else's change.

- A site may move between the files a change touches. A deleted file counts at the base, and a renamed one there under
  its old path, if `files` matches that and `allow` doesn't: what comes from outside the rule is new to it.
- When none of the files it counts in changed, the rule holds and a note says that nothing was compared.
- `unless`, `excuse`, `tokens`, `skip`, `code` and `allow` work as without it; the files `allow` names are read each time, to
  tell when an entry is no longer needed. `boundary` can't be used with it.
- A symlink is not counted, with a note when the change touches it: its text is another file's.
- `repo-rules list --counts` reads the whole repository and prints each such rule's sites per file, the most first. At
  0, delete `may`: then the rule forbids every site.

A `link` reads the Markdown files it names and checks every relative link and image written in Markdown, and with
`html = true` those in HTML: the file or directory exists, and a `#anchor` on a Markdown file is one of its headings
or the `id` of an HTML element in it (or an `<a name="...">`). Markdown is read with a CommonMark parser
(pulldown-cmark) and GFM's tables and footnotes, as GitHub renders it: a link may wrap over lines, hold an image, nest
brackets or be written `<in angle brackets>`, and nothing in code, an HTML comment, an escaped `\[` or a footnote is a
link. A link through a reference (`[x][ref]`) is checked at its definition. An anchor is GitHub's slug of the heading's
rendered text: lowercase, with markup and inline HTML tags dropped but the text of inline code kept, a footnote as its
number, every character but letters, marks, digits, joiners, `_`, `-` and spaces dropped (punctuation and emoji), each
space a `-`, and `-1`, `-2` for a repeated one. An HTML heading (`<h2>`) has one too, its indentation included. A query
is for the server: `guide.md?plain=1` is `guide.md`, and there `#L10` and `#L10-L20` are lines the file must have.
Links to other sites aren't fetched, unless [asked](#links-to-other-sites). A changelog fragment (`changelog.d/*.md`, but its `README.md`) is read from the
root, where release folds it into `CHANGELOG.md`.

With `heading_ids = true`, a heading written `## Title {#id}`, as mdBook has it, or `## Title {: #id }`, as MkDocs has it
(Python-Markdown's `attr_list`), is `#id` and its text makes no anchor.
A `{.class}` or `{key=value}` there leaves the heading's text too. GitHub renders none of these, so it is off by default,
and then they are part of the text.

With `html = true`, the `href` of an `<a>` or `<area>` and the `src` of any tag (`<img>`, `<script>`, `<iframe>`) count too,
in Markdown and in the `.html` and `.htm` files that `files` matches. Anchors on an HTML file of the repository are not checked.

An `allow` entry of a `link` leaves out the files it matches, such as a site's pages, whose `/logo.svg` and `@/page.md`
only its generator resolves. It is a problem once none of them has a broken link.

A symlink to a file is read as that file, at its own path: a symlinked `x/s.md` is checked like a file with the target's text
in `x/`, so a relative link in it resolves from `x/`, and the target is checked too, from its own folder. That is what
GitHub shows for a README that is a symlink: the folder page renders it with links from the symlink's folder. Its page for
the symlink itself shows only the target path (a "Symbolic link" notice), and a path through a symlinked folder is a
404. So a link to a symlink resolves when what it leads to is a file or folder git lists or would add, and is a problem
when not: nothing there (an ignored file is nothing), or a loop of symlinks. A link through a symlinked folder
(`dl/x.txt` with `dl -> d`) is a problem too, because GitHub doesn't follow it. A symlink to a folder is not a file
and no `files` pattern reads it. The same holds for every rule that reads files, `forbid`, `agree` and the documents of
`mention` among them.

What can't be followed is an error (exit 2) and is never read or judged: a symlink that leads outside the repository (a
`..` past the top, or an absolute target), into a submodule, or nowhere or in a loop when a rule has to read it, a
link to such a symlink, and a link into a submodule. A submodule itself is a good link. A path a rule reads is never
folded through `..` below a folder git doesn't list: that is an error too, so nothing outside the repository is read.
With `-C` below the top of the repository, a symlink may lead up to a file elsewhere in the same repository, but not
above its top. A checkout that writes symlinks as small files (Windows, `core.symlinks=false`) is read as the symlinks
git has, if the file still has what git has; if not, it is an error. With symlinks on (the default), a tracked symlink
replaced by a regular file is that file, as `git add` will have it. A `ratchet` file may not be a symlink. A file in
conflict is one file, however many stages git lists for it. A symlink to a folder that a `files` pattern matches is left
out with a note on stderr.

`require` and `mention` ask which files there are, and don't take a symlink for a file it doesn't lead to. A symlink counts as the
file `require` asks for or one its `files` match, or as a file a `mention` document must name, only where it leads to a file git lists or would
add; one that leads nowhere or in a loop is a problem of the rule, at the symlink, one that leads to a folder is left out
with the note above, and one that leaves the repository is an error. A name a `mention` document gives (`as`, or `exist.as`) must exist as the file system finds it:
`src/b` with `src/b -> gone` does not exist. A link `[x](guide#nope)` to a symlink `guide -> g.md` is checked against
the headings of `g.md`.

An `agree` compares every value its patterns find, so one pattern is enough when the values are in one file. Finding
only one value is an error, but a pattern that stops matching some of them is not noticed.

A place's `file` may be a glob, such as `crates/*/Cargo.toml`: its values are those of every file it matches, each reported
at its own line, so a new file is checked too. A glob that matches no file, or finds no value in any, is an error; a note
says how many files have none. Where there is a file of that very name, such as `app/[id]/page.tsx`, it is that file.

Without `pattern`, the value is the whole file: each file must be the same as the first one, line endings too, and one
that isn't is one problem, at the first line that differs. All places of the rule must then leave `pattern` out, and
`each`, `after` and `until` can't be used. A file that isn't UTF-8 is an error.

With `each = "in"`, an `agree` doesn't ask for one value: each value of the first place must be one of the values the
other places find, together. An `allow` entry lets one value of the first place be missing from the rest, and is a
problem once it is found there or is no longer in the first place.

With `each = "set"`, every place must have the same values, in any order. A value that some place lacks is one problem,
at the first line that has it, and names the places that lack it. An `allow` entry lets one value be missing from any
place, and is a problem once every place has it or none does.

With `once = true`, next to `each = "in"` or `each = "set"`, a value found again in the same place is a problem, at each
line after its first. `allow` doesn't excuse that.

A place reads its whole file, or with `after`, from the line after the first one `after` matches, and with `until`,
up to the first line after that which `until` matches. Both are patterns, and with a glob both
count in each file. Every place must find a value, and an `after` or `until` that matches no line is an error.

In a large repository, start every `files` with a folder, as in `src/**/*.rs`: git then looks for new files only in
those folders. One rule with `**/*.rs` makes it look everywhere.

A `require` looks at every folder `dirs` matches that holds a file itself (a folder of folders doesn't count, nor
does the top of the repository), and each must have `file` in it. With `up-to`, a folder above also counts, up to and
including the nearest one named in `up-to`; a folder with no such name at or above it must have the file itself. A
glob `x/**` doesn't match `x`, so name both, as above. Without `pattern`, it reads no file, only git's list. An `allow` entry excuses
the folders its glob matches, and is a problem once none of them lacks the file, because they have it or are gone. A
`require` whose `dirs` match no folder is an error.

With `pattern`, the file must also hold a line that matches it, or for a list of patterns, a line for each. One that
doesn't is one problem, at `path:1`, that names the patterns it has no match for. With `up-to`, the file read is the
nearest one. For files that don't share one name, such as workflows or scripts, give `files` in place of `dirs` and
`file`: then each file they match must hold it, `files` that match nothing are an error, and an `allow` entry has
`files` too.

- `tokens = "rust"` matches the file's tokens, as for a `forbid`, so an attribute may be wrapped, and one in a comment
  doesn't count.
- `excuse` lets a whole file through when any line matches it, or with `tokens`, any comment line. A note says how many
  files it let through.
- An `allow` entry is a problem once every file it covers has its match or is gone.
- A `pattern` or `excuse` that matches an empty line would hold for about any file, so it is an error.

A `mention` reads a document for each file `files` matches, and checks both ways: each file must be named in its
document, and each name must be a file or a folder git lists. `{crate}` in `in` and `from` is the file's path up to
and including the component the glob's first wildcard is in (`crates/a` for `crates/*/src/x.rs`), or the folder
before it when the wildcard is in the file's name (`scripts` for `scripts/*`); a glob with `**` or a brace holding a
`/` before that point can't say, and is an error. Each match of `as` on a line is a name, read relative to `from`
(`.` and `..` folded out). A name covers the file it names and, as a folder, every file below it, so `sub/` names
`sub/x.rs`; but `from` itself and the folders above it name nothing, so a stray `.` or `..` can't name every file.
With `suffixes`, a file whose name is a folder's with one of them after it is part of that folder: with `[".rs"]`,
`foo.rs` beside `foo/` and every file in `foo/` are named by `foo`, `foo/` or `foo.rs`. `foo` alone doesn't name
`foo.rs` where there is no folder `foo/`. A document that doesn't exist is one problem, not one per file. Every document the template names is
read, so one whose files are all gone still has its names checked. An `allow` entry excuses the files its glob
matches, and is a problem once none of them is unnamed. `files` that match nothing, or an `as` that finds no name in
any document, are errors.

Every name `as` finds must be a file or a folder, unless `exist` says which: then only the names `exist.as` finds must
be, and `as` finds the names that count as naming a file, such as any word in backticks, which prose may use for
things that are not files. An `exist` name may be in any of the folders `exist.from` lists (`from` if not given), and
must be there as written: `suffixes` count only for naming a file. An `exist.as` that finds no name in any document
is an error. Like a `link`, it needs every file's name, not only those `files` matches.

A `ratchet` compares a number now with the same number at the commit given to `--base`, and a move the wrong way
is a problem. There is no default `--base`: `HEAD` would compare nothing in CI, and `origin/main` may not exist.
A `ratchet` without `--base` is an error, and the tool never fetches. A bad `--base` is an error even when no
`ratchet` is checked.

- Locally: `repo-rules check --base "$(git merge-base origin/main HEAD)"`
- GitHub Actions: `fetch-depth: 2` on checkout and `--base HEAD^`, for a pull request's merge commit and for a
  push of one squash or merge commit. A shallower clone has no base to compare with.

If the file, or the number in it, isn't in the base, the rule holds and a note on stderr says nothing was compared.
So changing the pattern or the file in the same commit as the number escapes the check; the note is the only sign.
A `ratchet`'s file must be one git tracks or would add, so a symlink or an ignored file is an error, and so is a
base that has a symlink, a submodule or a directory in its place. A brand new file counts, and holds with the note.
An `allow` entry lets through exactly one move, `from` to `to`, and is a problem once the number is not `to` any
more. Numbers may be written as integers or floats.

A rule can't go quietly out of date. An `allow` entry nothing needs any more is a problem, and a rule whose files or
values are gone is an error, but for a `forbid` without `pattern`, which wants them gone.
If nothing matches the `pattern` of a rule with `unless`, the rule holds and a note says so.

## Links to other sites

A `link` rule with `external` also checks links to other sites, but only when the command says `--external`. Without it
nothing is fetched, and a note on stderr says how many links were left. Keep it so on pull requests, where a check of the
network fails for reasons outside the change, and run `repo-rules check --external --rule links` on a schedule.

```toml
[[link]]
id = "links"
why = "a link goes nowhere"
files = ["**/*.md"]
html = true

[link.external]                             # every setting has a default, shown here unless it says otherwise
accept = ["200..=299"]                      # status codes that are good: `403` or a range
method = "get"                              # or "head", with a "get" when the answer to that is not accepted
timeout = 20                                # seconds for one request
max_redirects = 5
max_retries = 3                             # after 408, 429, 5xx, and no answer
retry_wait = 1                              # seconds, doubled each time, at most 60
user_agent = "repo-rules/<version>"
max_concurrency = 16                        # requests at once, in all...
host_concurrency = 4                        # ...and to one host
anchors = false                             # also check that the page has the `#anchor`
code = false                                # also check URLs in code
# None of these by default:
cache = { file = ".cache/links", max_age = "1d" }
include = ['^https://example\.com/docs/']
exclude = [{ url = '^https?://localhost', why = "an example" }]
exclude_path = [{ files = "docs/old/**", why = "kept as it was" }]
```

It fetches with `curl`, which must be on the `PATH`: it is on GitHub's runners and on macOS, and it uses the system's
certificates and proxy settings (but no `.curlrc`). Each page is fetched once, however many links lead to it, and no more
of it than is needed: only the headers, unless there is an anchor to look for.

- **Which links.** The rule's Markdown links, and also `<https://...>`, a URL written as text (GitHub makes that a link)
  and, with `html`, those in HTML. `//host/x` is read as `https`. `tel:`, `data:` and the like are not checked, nor is `www.x.com`
  without a scheme. A `files` that gives `external` no link to check is an error.
- **`mailto:` and `file:`** need no network, so they are checked without `--external` too: a `mailto:` must hold a mail address
  (or a list), and a `file:` link is always a problem, as it leads somewhere only on the machine it was written on.
- **`include` and `exclude`** are patterns for the URL as the file has it, not percent-encoded. An `include` wins over an
  `exclude`; with an `include` and no `exclude`, only what it matches is checked. `exclude_path` leaves out files. An
  exception that excuses no link is a problem, with or without `--external`. The rule's `allow` excuses relative links only.
- **Retries.** With an answer that isn't accepted, a `Retry-After` in seconds holds back every request to that host. One of more than 60 seconds is not
  waited for.
- **Anchors.** An `id`, an `<a name>` or GitHub's `user-content-` form of it in the page's HTML. For a file on github.com
  (`/blob/`), the file itself is read: the headings of Markdown, and the lines `#L10-L20` of any file. An anchor a script makes
  isn't found: `exclude` such a page. Not checked: `#top`, `#:~:text=`, and an anchor on what isn't HTML or on an answer
  that isn't 2xx.
- **The cache** keeps good answers (2xx), and a broken link is asked for each time. Git must ignore the file, or else a pull request
  could bring one that says a link is good: that is an error. In CI, keep it with `actions/cache`.

A broken link is a line on stdout like any other problem, with the status or curl's reason:

```console
$ repo-rules check --external
docs/guide.md:12: [links] https://example.com/old: 404 Not Found (redirected to https://example.com/gone)
docs/guide.md:40: [links] https://down.example.com/: 503 Service Unavailable, 4 times
repo-rules: [links] 97 page(s) fetched, 0 known from the cache
repo-rules: 1 rule(s), 2 problem(s)
```

It fetches any address the files name, one inside your network too. [docs/lychee.md](docs/lychee.md) compares it with lychee.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Every rule holds (a note on stderr says which rules had nothing to compare or excuse) |
| 1 | A rule is broken, an exception is out of date, a value isn't among those it must be in, a number moved the wrong way, a change added what may not grow, a folder lacks a required file, a file lacks a required match, a document doesn't name a file or names one that is gone, or a boundary crate misses a lint |
| 2 | Can't check: a bad rules file, an unknown rule, a missing file, a `ratchet` or a `may = "not-grow"` without `--base`, `list --counts` with no rule to count for, a `--base` that isn't a commit here, a `ratchet` file that is a symlink or that git ignores, a symlink a rule must read that leads outside the repository, nowhere, into a submodule or in a loop, a link or a name that leads there, a `..` below a folder git doesn't list in a path a rule reads, a file `tokens`, `skip` or `code` can't read, a `code` whose languages no file has a block in, a number that is missing, not a number, or matched more than once, a boundary rule that can't check, a link rule with no Markdown, `--external` with no rule that has `external` or without a working `curl`, an `external` with no link to check or a cache git doesn't ignore, an `agree` place with no value, whose glob matches no file or whose `after` or `until` matches no line, an `agree` that finds too many values to compare, more links to fetch or numbers to print than there is room for, a `require` whose `dirs` match no folder or whose `files` match nothing, a `mention` whose `files` match nothing or whose `as` or `exist.as` finds no name |

## Limits

- A `ratchet` or a `may = "not-grow"` can't compare a file that went through a git filter at the base, such as Git LFS: that is exit 2. It
  needs git 2.40 or newer.
- A report shows the first 100,000 problems, or 16 MiB of them, and as many notes. The rest is counted: stderr says how many were
  left out, and the exit code, the sums of `may = "not-grow"` and whether an `allow` entry is needed are those of all of them.
- A message shows the first 4,096 bytes of a value, a line or a link, and is cut at 64 KiB. Values are compared whole.
- A symlink is not followed when its target is longer than 4,096 bytes or 64 names (`.` and `..` count), or when more than 40
  symlinks are on the way. It then leads nowhere, as one to a missing file does: a problem, or exit 2 when a rule has
  to read it.
- The text that rules read through symlinks is exit 2 when it is more than 256 MiB in all. A file counts again for each symlink to it
  and for each rule that reads it.
- A rules file, or a manifest that a `boundary` rule reads, is exit 2 when it is longer than 1 MiB or nests deeper than 32 levels,
  brackets and the dots of keys together.
- An `agree` that finds more than 1,000,000 values, or 64 MiB of them, is exit 2.
- `--external` is exit 2 when the rules find more than 1,000,000 links to fetch, or 64 MiB of them with their files' names. A link
  counts again for each rule that checks it. Without `--external` they are only counted, and have no limit.
- `list --counts` is exit 2 when it has more than 1,000,000 numbers to print, those of all rules together.
- With `--external`, a redirect to a URL longer than 16 KiB is a broken link.
- Without `tokens` or `skip = ["comments"]`, it reads text, not Rust: a match in a comment counts. One in a string always does.
- For rules about the shape of code, use [ast-grep](https://ast-grep.github.io).

## License

[FSL-1.1-ALv2](LICENSE-FSL.md): the source is available, and no competing commercial service is allowed for two years, after which each release becomes Apache-2.0.
