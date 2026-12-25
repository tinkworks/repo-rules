# Links to other sites, compared with lychee

`repo-rules check --external` and [lychee](https://github.com/lycheeverse/lychee) 0.24.2 on the Markdown of two repositories that
run lychee in CI, checked on 2026-12-25 with a build of the change that added `--external`. Each rules file says what the
repository's `.lycherc.toml` says, and the files are those its script gives lychee: `docs/` and the Markdown at the top, for auto-mobile
also `.github/*.md`, with anchors and URLs in code.

## The same broken links

To compare more than a few links, both ran with only 200 to 299 accepted. A row counts a link once for each file it is in.

| Repository | Commit | Broken for both | Only repo-rules | Only lychee |
| --- | --- | --- | --- | --- |
| [tinkworks/spectra](https://github.com/tinkworks/spectra) | c5c3b39 | 71 | 0 | 0 |
| [auto-mobile-oss/auto-mobile](https://github.com/auto-mobile-oss/auto-mobile) | 9caa4f6 | 107 | 1 | 0 |

**What this doesn't show.** All 71 in spectra and 104 of the 107 in auto-mobile are links to github.com, which the network of the machine
answered with 403 for both tools. So both found and reported these links, but whether the pages exist, or have the anchor, was
not compared there: see [Links to github.com](#links-to-githubcom). The other three are two pages that are gone (404) and one that answers 403.

Both asked for the same pages: repo-rules fetched every URL that lychee did, and beyond those only the targets of redirects and
the one link below.

With what the repositories themselves accept (403 among it), spectra has no broken link and auto-mobile the two that are gone,
for both tools. One of lychee's first three timed runs on spectra ended with exit 2, a broken link that its other runs didn't have;
its output wasn't kept, so which one is not known.

### What differs

| Difference | Why | What to do |
| --- | --- | --- |
| `https://github.com/kaeawc/auto-mobile/releases/download/${VERSION}` is broken only for repo-rules | lychee matches `exclude` against the percent-encoded URL (`$%7BVERSION%7D`), repo-rules against the URL as the file has it | write the pattern for `\$\{VERSION\}` |
| repo-rules reports 6 patterns in spectra's `exclude` and 3 in auto-mobile's | no link needs them: an exception that excuses nothing is a problem here | delete them |
| Mail addresses | lychee leaves them out by default, repo-rules checks how they are written | nothing: none was wrong |
| `file:` links | lychee looks on the disk, repo-rules always reports them | nothing: there was none |

Settings lychee has and these repositories use, but repo-rules doesn't have: `--remap`, `--offline` on a built site, and a GitHub token. So
auto-mobile's second pass, over its built site, still needs lychee. Neither repository has reStructuredText, so it isn't read.

## Links to github.com

A later run, on 2026-12-25 with repo-rules 0.6.0 and lychee 0.24.2, had a network that reaches two repositories on github.com, repo-rules
at 34adc03 and waaagh at 6e3e202. Any other repository still answered 403, spectra and auto-mobile among them.

| Links | How many | repo-rules | lychee |
| --- | --- | --- | --- |
| Each anchor GitHub gives a heading, in all 117 Markdown files of the two | 592 | all good | all good |
| `#no-such-heading` in each of those files | 117 | all broken | all broken |
| Pages, folders, issues, releases, lines, comments and front pages, 9 of them broken | 20 | 9 broken | 8 broken |
| The links in repo-rules' own Markdown | 28 | 10 broken, all 403 | the same 10 |
| The links in waaagh's own Markdown | 63 | 8 broken, all 403 | the same 8 |

The one difference is `src/lib.rs#L9999`: the file has fewer lines, which only repo-rules reports. One of the 9 is a folder with a `/` at
its end, which the network's proxy refused with 400. The counts of a repository's own links are lychee's, relative links included.

The anchors to expect came from GitHub and from neither tool: the `user-content-` ids in what
`gh api -H 'Accept: application/vnd.github.html' repos/<owner>/<repo>/contents/<path>?ref=<commit>` answers. The links were written as
`<URL>` into one Markdown file for each of the first three rows. In that folder, with `anchors = true` in the rules file:

```bash
repo-rules check --external
lychee --include-fragments --max-retries 1 --no-progress good.md
```

## Time and memory

The repositories' own settings (10 requests at once), three runs of each in turn, the median. "Again" is with the cache of a run just
before.

| Repository | Tool | Time | Time, again | CPU time | Most memory |
| --- | --- | --- | --- | --- | --- |
| spectra | repo-rules | 5.8 s | 1.2 s | 2.3 s | 56 MB |
| spectra | lychee | 8.6 s | 3.2 s | 0.3 s | 21 MB |
| auto-mobile | repo-rules | 6.5 s | 1.6 s | 4.3 s | 66 MB |
| auto-mobile | lychee | 8.6 s | 5.1 s | 0.8 s | 47 MB |

repo-rules uses more CPU time and memory, as it starts a `curl` for each request, up to 10 at once; the memory is that of all of them
together. What it takes no time for is a page's content: it stops after the headers. Again, the pages that answered 403 were
fetched anew, as repo-rules caches only 2xx. Answers of 403 come fast, so on a network that reaches github.com both take longer.

Measured on a cloud VM (4 vCPUs of an Intel Xeon at 2.10 GHz, 15 GB, Linux) behind a proxy, with a release build, curl 8.5.0, and these
commands in each clone, for auto-mobile with lychee's `--include-fragments` and `.github/*.md`. The memory is the highest sum of `Pss` in
`/proc/<pid>/smaps_rollup` over the process and its children, read every 20 ms.

```bash
repo-rules --rules <rules file> check --external
lychee --config .lycherc.toml --no-progress docs/ ./*.md
```
