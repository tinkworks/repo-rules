//! The links to other sites: which of them a rule checks, and what a site's answers mean.
//!
//! Nothing here opens a connection. The caller fetches one URL at a time ([`Request`] to [`Answer`]); this follows the
//! redirects, tries again, keeps to the limits and reads the anchors, so tests need no network.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use regex::Regex;
use serde::Deserialize;

use crate::links;
use crate::report::{Budget, Kept, Limits, Problem, Problems, Quote};
use crate::rules::{Allow, excused, globs};

/// The longest wait before another try. A site that asks for more is not asked again.
const LONGEST_WAIT: u64 = 60;

/// The longest URL a redirect may lead to, in bytes. Servers refuse one of half that length.
const LONGEST_URL: usize = 16 * 1024;

/// How a `link` rule checks links to other sites.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct External {
    accept: Vec<Codes>,
    method: Method,
    /// Seconds one request may take, its body included.
    timeout: u64,
    max_redirects: usize,
    max_retries: u32,
    /// Seconds before the second try. Each later wait is twice the one before.
    retry_wait: u64,
    user_agent: String,
    max_concurrency: usize,
    host_concurrency: usize,
    /// Patterns of URLs to check, whatever `exclude` says. Without an `exclude`, only these.
    include: Vec<String>,
    exclude: Vec<Exclude>,
    exclude_path: Vec<Allow>,
    /// Check that a page has the `#anchor` of a link to it.
    anchors: bool,
    /// Check URLs in code too.
    pub(crate) code: bool,
    cache: Option<CacheRule>,
}

impl Default for External {
    fn default() -> Self {
        Self {
            accept: vec![Codes { from: 200, to: 299 }],
            method: Method::Get,
            timeout: 20,
            max_redirects: 5,
            max_retries: 3,
            retry_wait: 1,
            user_agent: concat!("repo-rules/", env!("CARGO_PKG_VERSION")).to_owned(),
            max_concurrency: 16,
            host_concurrency: 4,
            include: Vec::new(),
            exclude: Vec::new(),
            exclude_path: Vec::new(),
            anchors: false,
            code: false,
            cache: None,
        }
    }
}

/// How to ask for a page.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    /// The page.
    Get,
    /// Its headers alone.
    Head,
}

/// URLs not to check.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Exclude {
    url: String,
    why: String,
}

/// Where good answers are kept, and for how long.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct CacheRule {
    file: String,
    max_age: Age,
}

/// Status codes, both ends included: `200` or `"200..=299"`.
#[derive(Deserialize, Clone, Copy)]
#[serde(try_from = "Code")]
struct Codes {
    from: u16,
    to: u16,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Code {
    One(u16),
    Text(String),
}

impl TryFrom<Code> for Codes {
    type Error = anyhow::Error;

    fn try_from(code: Code) -> anyhow::Result<Self> {
        let (from, to) = match &code {
            Code::One(one) => (*one, *one),
            Code::Text(text) => {
                let (from, to) = text.split_once("..=").unwrap_or((text, text));
                let number = |n: &str| n.parse::<u16>().with_context(|| format!("`{text}` is not a status code or a range `200..=299`"));
                (number(from)?, number(to)?)
            }
        };
        ensure!((100..=999).contains(&from) && from <= to && to <= 999, "`{from}..={to}` is not a range of status codes");
        Ok(Self { from, to })
    }
}

/// Seconds, written `30s`, `15m`, `12h` or `7d`.
#[derive(Deserialize, Clone, Copy)]
#[serde(try_from = "String")]
struct Age(u64);

impl TryFrom<String> for Age {
    type Error = anyhow::Error;

    fn try_from(text: String) -> anyhow::Result<Self> {
        let unit = match text.chars().last() {
            Some('s') => 1,
            Some('m') => 60,
            Some('h') => 60 * 60,
            Some('d') => 24 * 60 * 60,
            _ => 0,
        };
        let number = if unit == 0 { None } else { text[..text.len() - 1].parse::<u64>().ok() };
        let age = number.and_then(|n| n.checked_mul(unit)).with_context(|| format!("`{text}` is not an age such as `12h` or `7d`"))?;
        Ok(Self(age))
    }
}

/// One link to another site.
struct Link {
    /// The file it is in, which its other links share.
    file: Arc<str>,
    line: usize,
    url: String,
}

/// Picks the links a rule checks, file by file.
pub(crate) struct Picker<'r> {
    external: &'r External,
    include: Vec<Regex>,
    exclude: Vec<Regex>,
    exclude_path: globset::GlobSet,
    used: Vec<bool>,
    used_path: Vec<bool>,
    any: bool,
    /// The links to fetch, and how many there are, kept or not.
    links: Vec<Link>,
    count: usize,
}

impl External {
    /// What the settings must be, checked once when the rules are read.
    pub(crate) fn config(&self) -> anyhow::Result<()> {
        ensure!(!self.accept.is_empty(), "`accept` needs a status code");
        for (name, value) in [("timeout", self.timeout), ("max_concurrency", self.max_concurrency as u64)] {
            ensure!(value > 0, "`{name}` can't be 0");
        }
        ensure!(self.host_concurrency > 0, "`host_concurrency` can't be 0");
        ensure!(!self.user_agent.contains(char::is_control), "`user_agent` must be one line");
        if let Some(cache) = &self.cache {
            let inside = !cache.file.is_empty() && !cache.file.split('/').any(|part| part == ".." || part.is_empty());
            ensure!(inside, "`{}` is not a file in the folder being checked", cache.file);
        }
        self.picker().map(|_| ())
    }

    pub(crate) fn picker(&self) -> anyhow::Result<Picker<'_>> {
        let regexes = |patterns: &mut dyn Iterator<Item = &String>| -> anyhow::Result<Vec<Regex>> {
            patterns
                .map(|p| {
                    let regex = Regex::new(p)?;
                    ensure!(!regex.is_match(""), "`{p}` matches every URL");
                    Ok(regex)
                })
                .collect()
        };
        Ok(Picker {
            external: self,
            include: regexes(&mut self.include.iter())?,
            exclude: regexes(&mut self.exclude.iter().map(|e| &e.url))?,
            exclude_path: globs(self.exclude_path.iter().map(|a| &a.files))?,
            used: vec![false; self.exclude.len()],
            used_path: vec![false; self.exclude_path.len()],
            any: false,
            links: Vec::new(),
            count: 0,
        })
    }

    fn accepts(&self, status: u16) -> bool {
        self.accept.iter().any(|codes| (codes.from..=codes.to).contains(&status))
    }

    /// How long to wait before try number `tries` + 1, or none if there is none.
    fn wait(&self, tries: u32, asked: Option<u64>) -> Option<Duration> {
        if tries > self.max_retries || asked.is_some_and(|asked| asked > LONGEST_WAIT) {
            return None;
        }
        let twice = 1_u64.checked_shl(tries.saturating_sub(1)).unwrap_or(u64::MAX);
        let wait = self.retry_wait.saturating_mul(twice).min(LONGEST_WAIT);
        Some(Duration::from_secs(wait.max(asked.unwrap_or(0))))
    }
}

impl Picker<'_> {
    /// Takes the links of one file. What is wrong with a link that needs no network is a problem at once. One to fetch is kept
    /// as far as `room` goes, and past it is an error; without a `room` it is only counted.
    pub(crate) fn file(
        &mut self,
        path: &str,
        links: Vec<(usize, String)>,
        limits: Limits,
        mut room: Option<&mut Budget>,
        problems: &mut Problems,
    ) -> anyhow::Result<()> {
        let mut links = links.into_iter().filter(|(_, url)| kind(url).is_some()).peekable();
        if links.peek().is_none() || excused(&self.exclude_path, path, &mut self.used_path) {
            return Ok(());
        }
        // Its links share the file's name, so it counts once, with the first.
        let mut file: Option<Arc<str>> = None;
        for (line, url) in links {
            let included = self.include.iter().any(|p| p.is_match(&url));
            let mut excluded = false;
            for (pattern, used) in self.exclude.iter().zip(&mut self.used) {
                if pattern.is_match(&url) {
                    *used = true;
                    excluded = true;
                }
            }
            if !included && (excluded || (!self.include.is_empty() && self.exclude.is_empty())) {
                continue;
            }
            self.any = true;
            let wrong = match kind(&url) {
                Some(Kind::Mail(address)) => wrong_address(address),
                Some(Kind::File) => Some("a `file:` link leads somewhere only on the machine it was written on".to_owned()),
                Some(Kind::Web) => {
                    self.count += 1;
                    if let Some(room) = &mut room {
                        let name = if file.is_none() { path.len() } else { 0 };
                        ensure!(
                            room.take(url.len() + name),
                            "{path}:{line}: more than {} links to other sites, or {} bytes of them, for all rules",
                            limits.links,
                            limits.link_bytes
                        );
                        self.links.push(Link { file: Arc::clone(file.get_or_insert_with(|| path.into())), line, url });
                    }
                    continue;
                }
                None => None,
            };
            if let Some(why) = wrong {
                problems.says(format_args!("{path}:{line}"), format_args!("{}: {why}", Quote(&url)));
            }
        }
        Ok(())
    }

    /// The links to fetch. An exception that excuses nothing is a problem, and so is, as an error, a rule with no link.
    pub(crate) fn finish(self, id: &str, problems: &mut Problems) -> anyhow::Result<Sites> {
        ensure!(self.any, "`external` finds no link to check");
        let urls = self.external.exclude.iter().zip(self.used).map(|(e, used)| (("exclude", &e.url, &e.why), used));
        let paths = self.external.exclude_path.iter().zip(self.used_path).map(|(a, used)| (("exclude_path", &a.files, &a.why), used));
        for ((what, name, why), _) in urls.chain(paths).filter(|(_, used)| !used) {
            problems.says(
                format_args!("{what} `{name}`"),
                format_args!("no link to another site needs this exception any more; delete it ({why})"),
            );
        }
        Ok(Sites { id: id.to_owned(), external: self.external.clone(), links: self.links, count: self.count })
    }
}

/// What a link to another site is.
enum Kind<'a> {
    Web,
    Mail(&'a str),
    File,
}

/// The kind of link, or none for one that nobody can check (`tel:`, `data:`) or that is relative.
fn kind(url: &str) -> Option<Kind<'_>> {
    if url.starts_with("//") {
        return Some(Kind::Web);
    }
    let (scheme, rest) = url.split_once(':')?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => Some(Kind::Web),
        "mailto" => Some(Kind::Mail(rest)),
        "file" => Some(Kind::File),
        _ => None,
    }
}

/// Why the rest of a `mailto:` is no address, or none if it is one, or a list of them.
fn wrong_address(rest: &str) -> Option<String> {
    let (to, query) = rest.split_once('?').unwrap_or((rest, ""));
    // `mailto:?subject=x` leaves the address to whoever writes.
    if to.is_empty() && !query.is_empty() {
        return None;
    }
    let good = |address: &str| {
        address.rsplit_once('@').is_some_and(|(local, domain)| {
            let word = |c: char| c.is_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c);
            let label =
                |l: &str| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && l.chars().all(|c| c.is_alphanumeric() || c == '-');
            local.split('.').all(|part| !part.is_empty() && part.chars().all(word)) && domain.contains('.') && domain.split('.').all(label)
        })
    };
    to.split(',')
        .map(links::unquote)
        .find(|address| !good(address.trim()))
        .map(|address| format!("`{}` is not a mail address", Quote(&address)))
}

/// One page to ask for. A redirect is not followed: it is an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    /// An `http` or `https` URL without a `#`, in ASCII but for its host.
    pub url: &'a str,
    /// How to ask.
    pub method: Method,
    /// Whether the text of the page is needed too.
    pub body: bool,
    /// Seconds the whole request may take.
    pub timeout: u64,
    /// What to call ourselves.
    pub user_agent: &'a str,
}

/// What a site answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// The `Location` header.
    pub location: Option<String>,
    /// The `Retry-After` header, if it is a number of seconds.
    pub retry_after: Option<u64>,
    /// The `Content-Type` header.
    pub content_type: Option<String>,
    /// The page, if it was asked for.
    pub body: String,
    /// The page was longer than what was read.
    pub cut: bool,
}

/// What came of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The site answered.
    Response(Response),
    /// It didn't.
    Failed {
        /// What went wrong.
        why: String,
        /// Whether it may work the next time.
        again: bool,
    },
}

/// Fetches a page, from several threads at once. An `Err` means that no page can be fetched, and ends the check.
pub type Fetch<'a> = dyn Fn(&Request<'_>) -> anyhow::Result<Answer> + Sync + 'a;

/// The links to other sites that one rule checks.
pub struct Sites {
    id: String,
    external: External,
    /// All `count` of them, or none if they were only counted.
    links: Vec<Link>,
    count: usize,
}

/// What checking them found.
#[derive(Default)]
#[non_exhaustive]
pub struct Visited {
    /// The broken links, the first ones if there are very many.
    pub problems: Vec<Problem>,
    /// How many more there are, which were not kept.
    pub problems_left_out: usize,
    /// How many pages were asked for, however many links lead there.
    pub fetched: usize,
    /// How many pages the cache knew.
    pub cached: usize,
}

/// Good answers from before, one on each line: the URL, its status and when (seconds since 1970), with tabs between.
#[derive(Default)]
pub struct Cache(BTreeMap<String, (u16, u64)>);

impl Cache {
    /// Reads the text of a cache file. A line that isn't one, such as one cut short, is left out: its URL is fetched again.
    pub fn parse(text: &str) -> Self {
        let line = |line: &str| {
            let mut parts = line.strip_suffix('\n')?.split('\t');
            let entry = (parts.next()?.to_owned(), (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?));
            parts.next().is_none().then_some(entry)
        };
        Self(text.split_inclusive('\n').filter_map(line).collect())
    }

    /// Takes the newer entries of the other.
    pub fn merge(&mut self, other: &Self) {
        for (url, new) in &other.0 {
            let entry = self.0.entry(url.clone()).or_insert(*new);
            if entry.1 < new.1 {
                *entry = *new;
            }
        }
    }

    /// The text of a cache file.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for (url, (status, at)) in &self.0 {
            text.push_str(&format!("{url}\t{status}\t{at}\n"));
        }
        text
    }

    fn knows(&self, url: &str, external: &External, now: u64) -> bool {
        let Some(rule) = &external.cache else { return false };
        // An entry from the future is no entry.
        self.0.get(url).is_some_and(|&(status, at)| external.accepts(status) && now.checked_sub(at).is_some_and(|age| age < rule.max_age.0))
    }
}

/// A page, and the links that lead to it.
struct Page {
    /// Where the first request goes.
    start: String,
    view: View,
    /// The anchors to look for.
    anchors: BTreeSet<String>,
}

/// How a page's anchors are found.
#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    /// The `id`s of the HTML.
    Html,
    /// The headings of a Markdown file, as GitHub shows it.
    Markdown,
    /// The lines of a file.
    Source,
}

/// What is known of a page in the end.
#[derive(Default)]
struct Verdict {
    /// Why links to it are broken.
    broken: Option<String>,
    /// Why a link to one of its anchors is broken.
    anchors: BTreeMap<String, String>,
    status: u16,
}

/// A request that is still to be made.
struct Job {
    page: usize,
    url: String,
    hops: usize,
    tries: u32,
    method: Method,
    not_before: Instant,
}

struct Queue {
    waiting: VecDeque<Job>,
    running: usize,
    /// How many requests each host is answering.
    hosts: BTreeMap<String, usize>,
    /// When a host that asked for patience may be asked again.
    quiet: BTreeMap<String, Instant>,
    done: Vec<Option<Verdict>>,
    fatal: Option<anyhow::Error>,
}

enum Next {
    Job(Job),
    /// None can start yet; the time says when one may.
    Wait(Option<Instant>),
    Done,
}

impl Queue {
    fn next(&mut self, per_host: usize, now: Instant) -> Next {
        if self.fatal.is_some() || (self.waiting.is_empty() && self.running == 0) {
            return Next::Done;
        }
        let mut soonest: Option<Instant> = None;
        for i in 0..self.waiting.len() {
            let job = &self.waiting[i];
            let host = host(&job.url);
            // A job that waits for its host's limit starts when another ends, and that wakes the threads.
            if self.hosts.get(&host).is_some_and(|n| *n >= per_host) {
                continue;
            }
            let at = self.quiet.get(&host).map_or(job.not_before, |quiet| job.not_before.max(*quiet));
            if at > now {
                soonest = Some(soonest.map_or(at, |s| s.min(at)));
                continue;
            }
            if let Some(job) = self.waiting.remove(i) {
                self.running += 1;
                *self.hosts.entry(host).or_insert(0) += 1;
                return Next::Job(job);
            }
        }
        Next::Wait(soonest)
    }
}

impl Sites {
    /// The rule's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// How many links there are.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Where the rule keeps good answers, relative to the repository. The text there is a [`Cache`]'s.
    pub fn cache_file(&self) -> Option<&str> {
        self.external.cache.as_ref().map(|cache| cache.file.as_str())
    }

    /// Drops the answers that are too old for the rule, or from the future. `now` is in seconds since 1970.
    pub fn forget(&self, cache: &mut Cache, now: u64) {
        if let Some(rule) = &self.external.cache {
            cache.0.retain(|_, (_, at)| now.checked_sub(*at).is_some_and(|age| age < rule.max_age.0));
        }
    }

    /// Fetches every page once and says which links are broken. `now` is in seconds since 1970. The good answers
    /// replace what `cache` had, and those too old for the rule leave it.
    pub fn visit(&self, fetch: &Fetch<'_>, cache: &mut Cache, now: u64) -> anyhow::Result<Visited> {
        self.visit_within(Limits::USUAL, fetch, cache, now)
    }

    fn visit_within(&self, limits: Limits, fetch: &Fetch<'_>, cache: &mut Cache, now: u64) -> anyhow::Result<Visited> {
        ensure!(self.links.len() == self.count, "the links to other sites were only counted, so none can be fetched");
        let mut pages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for link in &self.links {
            let (url, anchor) = self.parts(&link.url);
            pages.entry(url).or_default().extend(anchor);
        }
        let all = pages.len();
        pages.retain(|url, anchors| {
            let known = cache.knows(url, &self.external, now)
                && anchors.iter().all(|anchor| cache.knows(&format!("{url}#{anchor}"), &self.external, now));
            !known
        });
        let mut out = Visited { fetched: pages.len(), cached: all - pages.len(), ..Visited::default() };
        let (urls, pages): (Vec<String>, Vec<Page>) =
            pages.into_iter().map(|(url, anchors)| (url.clone(), Page::new(url, anchors))).unzip();
        let verdicts = self.run(&pages, fetch)?;
        self.forget(cache, now);
        if self.external.cache.is_some() {
            for ((url, page), verdict) in urls.iter().zip(&pages).zip(&verdicts) {
                if verdict.broken.is_some() || !(200..300).contains(&verdict.status) {
                    continue;
                }
                cache.0.insert(url.clone(), (verdict.status, now));
                for anchor in page.anchors.iter().filter(|a| !verdict.anchors.contains_key(*a)) {
                    cache.0.insert(format!("{url}#{anchor}"), (verdict.status, now));
                }
            }
        }
        let verdicts: BTreeMap<String, Verdict> = urls.into_iter().zip(verdicts).collect();
        let mut problems = Problems::new(limits);
        problems.rule(&self.id, "");
        for link in &self.links {
            let (url, anchor) = self.parts(&link.url);
            let Some(verdict) = verdicts.get(&url) else { continue };
            if let Some(why) = verdict.broken.as_ref().or_else(|| verdict.anchors.get(&anchor?)) {
                problems.says(format_args!("{}:{}", link.file, link.line), format_args!("{}: {why}", Quote(&link.url)));
            }
        }
        let Kept { lines, left_out, .. } = problems.kept;
        (out.problems, out.problems_left_out) = (lines, left_out);
        Ok(out)
    }

    /// The page a link leads to, and the anchor to look for there.
    fn parts(&self, link: &str) -> (String, Option<String>) {
        let (url, anchor) = link.split_once('#').map_or((link, None), |(url, anchor)| (url, Some(anchor)));
        // A bare `#` and `#top` are the top of any page, and `#:~:text=` marks a text for the browser.
        let anchor =
            anchor.map(|a| a.split(":~:").next().unwrap_or_default()).filter(|a| self.external.anchors && !a.is_empty() && *a != "top");
        let url = if url.starts_with("//") { format!("https:{url}") } else { url.to_owned() };
        (encode(&url), anchor.map(encode))
    }

    fn run(&self, pages: &[Page], fetch: &Fetch<'_>) -> anyhow::Result<Vec<Verdict>> {
        let start = Instant::now();
        let waiting = pages.iter().enumerate().map(|(i, page)| self.first(i, page, 1, start)).collect();
        let queue = Mutex::new(Queue {
            waiting,
            running: 0,
            hosts: BTreeMap::new(),
            quiet: BTreeMap::new(),
            done: pages.iter().map(|_| None).collect(),
            fatal: None,
        });
        let changed = Condvar::new();
        thread::scope(|threads| {
            for _ in 0..self.external.max_concurrency.min(pages.len()) {
                threads.spawn(|| self.work(pages, fetch, &queue, &changed));
            }
        });
        let queue = queue.into_inner().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = queue.fatal {
            return Err(e);
        }
        queue.done.into_iter().collect::<Option<Vec<_>>>().context("a page was not judged")
    }

    /// The first request of a try.
    fn first(&self, i: usize, page: &Page, tries: u32, not_before: Instant) -> Job {
        // The text of the page is in a GET's answer alone.
        let method = if page.anchors.is_empty() { self.external.method } else { Method::Get };
        Job { page: i, url: page.start.clone(), hops: 0, tries, method, not_before }
    }

    /// One thread: takes requests until none is left and none runs that could lead to another.
    fn work(&self, pages: &[Page], fetch: &Fetch<'_>, queue: &Mutex<Queue>, changed: &Condvar) {
        let lock = || -> MutexGuard<'_, Queue> { queue.lock().unwrap_or_else(PoisonError::into_inner) };
        let mut held = lock();
        loop {
            let now = Instant::now();
            match held.next(self.external.host_concurrency, now) {
                Next::Done => return,
                Next::Wait(None) => held = changed.wait(held).unwrap_or_else(PoisonError::into_inner),
                Next::Wait(Some(at)) => {
                    held = changed.wait_timeout(held, at.saturating_duration_since(now)).unwrap_or_else(PoisonError::into_inner).0;
                }
                Next::Job(job) => {
                    drop(held);
                    let page = &pages[job.page];
                    let answer = fetch(&Request {
                        url: &job.url,
                        method: job.method,
                        body: !page.anchors.is_empty(),
                        timeout: self.external.timeout,
                        user_agent: &self.external.user_agent,
                    });
                    held = lock();
                    let host = host(&job.url);
                    held.running -= 1;
                    if let Some(n) = held.hosts.get_mut(&host) {
                        *n -= 1;
                    }
                    match answer {
                        Err(e) => held.fatal = Some(e),
                        Ok(answer) => {
                            // An accepted 429 is good enough: waiting would only make the check long.
                            if let Answer::Response(Response { retry_after: Some(wait @ 1..=LONGEST_WAIT), status, .. }) = &answer
                                && !self.external.accepts(*status)
                            {
                                held.quiet.insert(host, Instant::now() + Duration::from_secs(*wait));
                            }
                            drop(held);
                            // Reading a long page takes a while, and needs no lock.
                            let step = self.judge(&job, page, answer);
                            held = lock();
                            match step {
                                Step::Ask(next) => held.waiting.push_back(next),
                                Step::Done(verdict) => held.done[job.page] = Some(verdict),
                            }
                        }
                    }
                    changed.notify_all();
                }
            }
        }
    }

    /// What an answer leads to: another request, or a verdict.
    fn judge(&self, job: &Job, page: &Page, answer: Answer) -> Step {
        let now = Instant::now();
        let via = if job.hops > 0 { format!(" (redirected to {})", Quote(&job.url)) } else { String::new() };
        let (why, wait) = match answer {
            Answer::Failed { why, again } => (why, if again { self.external.wait(job.tries, None) } else { None }),
            Answer::Response(r) => {
                let redirect = if matches!(r.status, 301 | 302 | 303 | 307 | 308) { r.location.as_deref() } else { None };
                if let Some(to) = redirect.filter(|_| job.hops < self.external.max_redirects) {
                    return match join(&job.url, to) {
                        Some(url) if url.len() > LONGEST_URL => {
                            Step::Done(Verdict::broken(format!("redirects to a URL of more than {LONGEST_URL} bytes{via}")))
                        }
                        Some(url) => Step::Ask(Job { url, hops: job.hops + 1, not_before: now, ..*job }),
                        None => Step::Done(Verdict::broken(format!("redirects to `{}`, which is no page{via}", Quote(to)))),
                    };
                }
                if self.external.accepts(r.status) {
                    return Step::Done(page.read(&r));
                }
                if redirect.is_some() {
                    return Step::Done(Verdict::broken(format!("more than {} redirect(s){via}", self.external.max_redirects)));
                }
                let again = matches!(r.status, 408 | 429 | 500..=599);
                (status(r.status), if again { self.external.wait(job.tries, r.retry_after) } else { None })
            }
        };
        // Many a site answers a HEAD wrongly, so only a GET's answer counts against it.
        if job.method == Method::Head {
            return Step::Ask(Job { url: page.start.clone(), hops: 0, method: Method::Get, not_before: now, ..*job });
        }
        match wait {
            Some(wait) => Step::Ask(self.first(job.page, page, job.tries + 1, now + wait)),
            None if job.tries > 1 => Step::Done(Verdict::broken(format!("{why}{via}, {} times", job.tries))),
            None => Step::Done(Verdict::broken(format!("{why}{via}"))),
        }
    }
}

enum Step {
    Ask(Job),
    Done(Verdict),
}

impl Verdict {
    fn broken(why: String) -> Self {
        Self { broken: Some(why), ..Self::default() }
    }
}

impl Page {
    fn new(url: String, anchors: BTreeSet<String>) -> Self {
        // GitHub's page of a file makes its anchors with a script, so read the file itself. It is there when the page is.
        if !anchors.is_empty()
            && let Some((start, view)) = github_file(&url)
        {
            return Self { start, view, anchors };
        }
        Self { start: url, view: View::Html, anchors }
    }

    /// Looks for the anchors in an accepted answer.
    fn read(&self, r: &Response) -> Verdict {
        let mut verdict = Verdict { status: r.status, ..Verdict::default() };
        let html = r.content_type.as_deref().is_some_and(|t| t.to_ascii_lowercase().contains("html"));
        // A login page or a PDF says nothing about the anchor.
        if self.anchors.is_empty() || !(200..300).contains(&r.status) || (self.view == View::Html && !html) {
            return verdict;
        }
        let ids = match self.view {
            View::Html => links::ids(&r.body),
            View::Markdown => links::anchors(&r.body, false),
            View::Source => BTreeSet::new(),
        };
        let lines = r.body.lines().count();
        for anchor in &self.anchors {
            let name = links::unquote(anchor);
            let missing = match self.view {
                View::Html => !ids.contains(&name) && !ids.contains(anchor) && !ids.contains(&format!("user-content-{name}")),
                View::Markdown => !ids.contains(&links::lowercase(&name)),
                // An anchor that is no line is a script's.
                View::Source => links::missing_line(&name, lines).is_some(),
            };
            if missing {
                let what = if self.view == View::Source { "line" } else { "anchor" };
                let cut = if r.cut { " in the part that was read (the page is too long)" } else { "" };
                verdict.anchors.insert(anchor.clone(), format!("no {what} #{}{cut}", Quote(&name)));
            }
        }
        verdict
    }
}

/// Where the text of a file is that `https://github.com/o/r/blob/ref/path` shows, and how the page shows it.
fn github_file(url: &str) -> Option<(String, View)> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let (owner, rest) = path.strip_prefix("https://github.com/")?.split_once('/')?;
    let (repo, rest) = rest.split_once('/')?;
    let file = rest.strip_prefix("blob/")?;
    let markdown = file.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"));
    let plain = query.split('&').any(|part| part == "plain=1");
    let view = if markdown && !plain { View::Markdown } else { View::Source };
    Some((format!("https://raw.githubusercontent.com/{owner}/{repo}/{file}"), view))
}

/// Where the host of a URL starts and ends, its port included.
fn authority(url: &str) -> std::ops::Range<usize> {
    let start = url.find("://").map_or(0, |at| at + 3);
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |at| start + at);
    start..end
}

fn host(url: &str) -> String {
    let authority = &url[authority(url)];
    authority.rsplit_once('@').map_or(authority, |(_, host)| host).to_ascii_lowercase()
}

/// `url` with what a request can't hold (a space, a letter outside ASCII) written `%20`. A host stays as it is.
fn encode(url: &str) -> String {
    let keep = if url.contains("://") { authority(url).end } else { 0 };
    let mut out = String::with_capacity(url.len());
    for (at, c) in url.char_indices() {
        if c.is_ascii_graphic() || (at < keep && !c.is_whitespace() && !c.is_control()) {
            out.push(c);
        } else {
            let mut bytes = [0; 4];
            for byte in c.encode_utf8(&mut bytes).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

/// The URL a `Location` leads to from `base`, or none if it is no `http` or `https` one.
fn join(base: &str, to: &str) -> Option<String> {
    let to = to.trim().split('#').next().unwrap_or_default();
    let (scheme, _) = base.split_once(':')?;
    let host = authority(base).end;
    let path = base[host..].split('?').next().unwrap_or_default();
    let url = if to.starts_with("//") {
        format!("{scheme}:{to}")
    } else if links::is_external(to) {
        to.to_owned()
    } else if to.starts_with('/') {
        format!("{}{to}", &base[..host])
    } else if to.is_empty() || to.starts_with('?') {
        format!("{}{path}{to}", &base[..host])
    } else {
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        // Whoever fetches folds the `..` out.
        format!("{}{folder}/{to}", &base[..host])
    };
    (matches!(kind(&url), Some(Kind::Web)) && !authority(&url).is_empty()).then(|| encode(&url))
}

/// A status with its name, as in `404 Not Found`.
fn status(code: u16) -> String {
    let name = match code {
        400 => " Bad Request",
        401 => " Unauthorized",
        403 => " Forbidden",
        404 => " Not Found",
        405 => " Method Not Allowed",
        406 => " Not Acceptable",
        408 => " Request Timeout",
        410 => " Gone",
        429 => " Too Many Requests",
        500 => " Internal Server Error",
        502 => " Bad Gateway",
        503 => " Service Unavailable",
        504 => " Gateway Timeout",
        _ => "",
    };
    format!("{code}{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn external(text: &str) -> External {
        let external: External = toml::from_str(text).expect("settings");
        external.config().expect("good settings");
        external
    }

    fn sites(settings: &str, links: &[&str]) -> Sites {
        let links: Vec<_> =
            links.iter().enumerate().map(|(i, url)| Link { file: "a.md".into(), line: i + 1, url: (*url).to_owned() }).collect();
        Sites { id: "web".to_owned(), external: external(settings), count: links.len(), links }
    }

    fn page(status: u16, content_type: &str, body: &str) -> Answer {
        Answer::Response(Response { status, content_type: Some(content_type.to_owned()), body: body.to_owned(), ..Response::default() })
    }

    fn shown(visited: &Visited) -> Vec<String> {
        visited.problems.iter().map(ToString::to_string).collect()
    }

    /// Which links are left to fetch, and the problems found without fetching.
    fn picked(settings: &str, files: &[(&str, &[&str])]) -> (Vec<String>, Vec<String>) {
        let external = external(settings);
        let mut picker = external.picker().expect("a picker");
        let mut problems = Problems::new(Limits::USUAL);
        problems.rule("web", "");
        for (path, links) in files {
            let links = links.iter().map(|l| (1, (*l).to_owned())).collect();
            picker.file(path, links, Limits::USUAL, Some(&mut Budget::new(99, 9999)), &mut problems).expect("room");
        }
        let sites = picker.finish("web", &mut problems).expect("links");
        (sites.links.into_iter().map(|link| link.url).collect(), problems.kept.lines.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn settings_that_make_no_sense_are_refused() {
        for bad in [
            "accept = []",
            "accept = ['2xx']",
            "accept = ['299..=200']",
            "accept = [20]",
            "timeout = 0",
            "max_concurrency = 0",
            "host_concurrency = 0",
            "include = ['']",
            "exclude = [{ url = '(', why = 'x' }]",
            "exclude = [{ url = 'x' }]",
            "cache = { file = '../x', max_age = '1d' }",
            "cache = { file = '/x', max_age = '1d' }",
            "cache = { file = 'x', max_age = '1' }",
            "cache = { file = 'x', max_age = 'é' }",
            "user_agent = \"a\\nb\"",
            "retries = 1",
        ] {
            let good = toml::from_str::<External>(bad).map_err(anyhow::Error::from).and_then(|e| e.config());
            assert!(good.is_err(), "{bad}");
        }
        let accept = external("accept = [200, '403', '500..=503']");
        assert_eq!([200, 201, 403, 499, 500, 503, 504].map(|s| accept.accepts(s)), [true, false, true, false, true, true, false]);
    }

    #[test]
    fn exclude_and_include_choose_the_links() {
        let links: &[&str] = &["https://a.com/x", "https://b.com/", "http://a.com/y", "tel:1", "docs/x.md"];
        assert_eq!(picked("", &[("a.md", links)]).0, ["https://a.com/x", "https://b.com/", "http://a.com/y"]);
        assert_eq!(picked("include = ['//a\\.com']", &[("a.md", links)]).0, ["https://a.com/x", "http://a.com/y"]);
        let exclude = "exclude = [{ url = '//a\\.com', why = 'slow' }]";
        assert_eq!(picked(exclude, &[("a.md", links)]).0, ["https://b.com/"]);
        assert_eq!(picked(&format!("include = ['/y$']\n{exclude}"), &[("a.md", links)]).0, ["https://b.com/", "http://a.com/y"]);
        let path = "exclude_path = [{ files = 'old/**', why = 'old' }]";
        assert_eq!(picked(path, &[("old/a.md", links), ("b.md", &["https://c.com"])]), (vec!["https://c.com".to_owned()], vec![]));
    }

    #[test]
    fn an_exception_nothing_needs_is_a_problem_and_no_link_is_an_error() {
        let settings = "exclude = [{ url = 'gone', why = 'x' }]\nexclude_path = [{ files = 'old/**', why = 'y' }]";
        let end = "no link to another site needs this exception any more; delete it";
        assert_eq!(
            picked(settings, &[("a.md", &["https://a.com"]), ("old/a.md", &["b.md"])]).1,
            [format!("exclude `gone`: [web] {end} (x)"), format!("exclude_path `old/**`: [web] {end} (y)")]
        );
        assert!(external("").picker().expect("a picker").finish("web", &mut Problems::new(Limits::USUAL)).is_err());
    }

    #[test]
    fn mail_and_file_links_need_no_network() {
        let good = ["mailto:a.b+c@x-y.example.com", "mailto:a@b.com,c%40d.com?subject=x", "mailto:?subject=x", "MAILTO:a@b.com"];
        assert_eq!(picked("", &[("a.md", &good)]), (vec![], vec![]));
        for bad in ["", "a", "a@b", "@b.com", "a@.com", "a@b..com", "a..b@c.com", "a b@c.com", "a@b.com,", "a@-b.com"] {
            assert_eq!(picked("", &[("a.md", &[&format!("mailto:{bad}")])]).1.len(), 1, "{bad}");
        }
        assert_eq!(
            picked("", &[("a.md", &["file:///etc/hosts"])]).1,
            ["a.md:1: [web] file:///etc/hosts: a `file:` link leads somewhere only on the machine it was written on"]
        );
    }

    #[test]
    fn waits_double_up_to_a_limit() {
        let external = external("retry_wait = 2\nmax_retries = 40");
        let secs = |tries, asked| external.wait(tries, asked).map(|w| w.as_secs());
        assert_eq!([1, 2, 3, 4, 5, 6, 40].map(|t| secs(t, None)), [2, 4, 8, 16, 32, 60, 60].map(Some));
        assert_eq!((secs(1, Some(30)), secs(3, Some(1)), secs(1, Some(61)), secs(41, None)), (Some(30), Some(8), None, None));
    }

    #[test]
    fn a_host_has_a_limit_and_may_ask_for_patience() {
        let now = Instant::now();
        let job = |url: &str| Job { page: 0, url: url.to_owned(), hops: 0, tries: 1, method: Method::Get, not_before: now };
        let mut queue = Queue {
            waiting: ["https://a.com/1", "https://u:p@A.com/2", "https://b.com/", "https://c.com/"].map(job).into(),
            running: 0,
            hosts: BTreeMap::new(),
            quiet: BTreeMap::from([("b.com".to_owned(), now + Duration::from_secs(5))]),
            done: Vec::new(),
            fatal: None,
        };
        let mut next = |at| match queue.next(1, at) {
            Next::Job(job) => job.url,
            Next::Wait(at) => format!("{:?}", at.map(|at| at - now)),
            Next::Done => "done".to_owned(),
        };
        assert_eq!([now; 3].map(&mut next), ["https://a.com/1", "https://c.com/", "Some(5s)"]);
        assert_eq!([now + Duration::from_secs(5); 2].map(&mut next), ["https://b.com/", "None"]);
    }

    #[test]
    fn a_location_is_read_from_where_it_was_sent() {
        let base = "https://a.com:8/x/y?q=1";
        for (to, want) in [
            ("https://b.com/z#top", "https://b.com/z"),
            ("//b.com/z", "https://b.com/z"),
            ("/z", "https://a.com:8/z"),
            ("z", "https://a.com:8/x/z"),
            ("?r", "https://a.com:8/x/y?r"),
            ("/a b/é", "https://a.com:8/a%20b/%C3%A9"),
        ] {
            assert_eq!(join(base, to).as_deref(), Some(want), "{to}");
        }
        assert_eq!(join("https://a.com", "z").as_deref(), Some("https://a.com/z"));
        assert_eq!((join(base, "file:///etc/passwd"), join(base, "https:///x")), (None, None));
        assert_eq!(encode("https://bücher.example/ü"), "https://bücher.example/%C3%BC");
    }

    #[test]
    fn broken_links_past_the_limit_are_counted() {
        let sites = sites("", &["https://a.com/1", "https://a.com/2", "https://a.com/3"]);
        let limits = Limits { lines: 2, ..Limits::USUAL };
        let visited = sites.visit_within(limits, &|_| Ok(page(404, "", "")), &mut Cache::default(), 0).expect("visited");
        assert_eq!((visited.problems.len(), visited.problems_left_out, visited.fetched), (2, 1, 3));
    }

    #[test]
    fn a_redirect_to_a_very_long_url_is_not_followed() {
        let to = |len: usize| format!("https://b.com/{}", "x".repeat(len - "https://b.com/".len()));
        for (len, broken) in [(LONGEST_URL, 0), (LONGEST_URL + 1, 1)] {
            let fetch = |r: &Request<'_>| {
                let location = r.url.starts_with("https://a.com/").then(|| to(len));
                Ok(Answer::Response(Response { status: if location.is_some() { 302 } else { 200 }, location, ..Response::default() }))
            };
            let visited = sites("", &["https://a.com/"]).visit(&fetch, &mut Cache::default(), 0).expect("visited");
            assert_eq!(visited.problems.len(), broken, "{len}");
        }
    }

    #[test]
    fn a_page_is_fetched_once_for_all_its_links() {
        let asked = Mutex::new(Vec::new());
        let fetch = |r: &Request<'_>| {
            asked.lock().expect("a lock").push(format!("{} {}", r.url, r.body));
            Ok(page(200, "text/html; charset=utf-8", "<h2 id='user-content-one'>1</h2><a name=two></a><!-- <p id=gone> -->"))
        };
        let links =
            ["https://a.com/#one", "https://a.com/#two", "https://a.com/", "https://a.com/#gone", "//a.com/#top", "https://a.com/#"];
        let visited = sites("anchors = true", &links).visit(&fetch, &mut Cache::default(), 0).expect("visited");
        assert_eq!(shown(&visited), ["a.md:4: [web] https://a.com/#gone: no anchor #gone"]);
        assert_eq!(visited.fetched, 1);
        // Without `anchors`, the page isn't read.
        assert_eq!(shown(&sites("", &links).visit(&fetch, &mut Cache::default(), 0).expect("visited")), [""; 0]);
        assert_eq!(asked.into_inner().expect("a lock"), ["https://a.com/ true", "https://a.com/ false"]);
    }

    #[test]
    fn the_anchors_of_a_file_on_github_are_read_from_the_file() {
        let fetch = |r: &Request<'_>| {
            Ok(match r.url {
                "https://raw.githubusercontent.com/o/r/main/docs/README.md" => page(200, "text/plain", "# Usage\n\n## C# & Co\n"),
                "https://raw.githubusercontent.com/o/r/main/a.rs" => page(200, "text/plain", "one\ntwo\n"),
                _ => page(404, "text/plain", ""),
            })
        };
        let links = [
            "https://github.com/o/r/blob/main/docs/README.md#usage",
            "https://github.com/o/r/blob/main/docs/README.md#nope",
            "https://github.com/o/r/blob/main/docs/README.md?plain=1#L3",
            "https://github.com/o/r/blob/main/docs/README.md?plain=1#L4",
            "https://github.com/o/r/blob/main/a.rs#L1-L2",
            "https://github.com/o/r/blob/main/a.rs#L2-L3",
            "https://github.com/o/r/blob/main/gone.md#x",
        ];
        let visited = sites("anchors = true", &links).visit(&fetch, &mut Cache::default(), 0).expect("visited");
        assert_eq!(
            shown(&visited),
            [
                format!("a.md:2: [web] {}: no anchor #nope", links[1]),
                format!("a.md:4: [web] {}: no line #L4", links[3]),
                format!("a.md:6: [web] {}: no line #L2-L3", links[5]),
                format!("a.md:7: [web] {}: 404 Not Found", links[6]),
            ]
        );
    }

    #[test]
    fn the_cache_forgets_and_never_keeps_a_broken_link() {
        let count = Mutex::new(0);
        let fetch = |r: &Request<'_>| {
            *count.lock().expect("a lock") += 1;
            Ok(page(if r.url.ends_with("gone") { 404 } else { 200 }, "text/html", "<p id=x>"))
        };
        let sites = sites(
            "anchors = true\ncache = { file = 'c', max_age = '1h' }",
            &["https://a.com/#x", "https://a.com/gone", "https://b.com/#y"],
        );
        let mut cache = Cache::default();
        let visit = |cache: &mut Cache, now| {
            let visited = sites.visit(&fetch, cache, now).expect("visited");
            (visited.fetched, visited.cached, visited.problems.len())
        };
        assert_eq!(visit(&mut cache, 1000), (3, 0, 2));
        assert_eq!(cache.text(), "https://a.com/\t200\t1000\nhttps://a.com/#x\t200\t1000\nhttps://b.com/\t200\t1000\n");
        assert_eq!(visit(&mut cache, 1000 + 3599), (2, 1, 2));
        assert_eq!(visit(&mut Cache::parse(&cache.text()), 1000 + 3600), (3, 0, 2), "too old");
        assert_eq!(visit(&mut Cache::parse(&cache.text()), 999), (3, 0, 2), "from the future");
        assert_eq!(count.into_inner().expect("a lock"), 11);
    }

    #[test]
    fn a_cache_line_cut_short_is_no_entry() {
        let mut cache = Cache::parse("https://a.com/\t200\t5\nnonsense\nhttps://b.com/\t200\t17");
        assert_eq!(cache.text(), "https://a.com/\t200\t5\n");
        cache.merge(&Cache::parse("https://a.com/\t204\t9\nhttps://c.com/\t200\t1\n"));
        cache.merge(&Cache::parse("https://a.com/\t200\t7\n"));
        assert_eq!(cache.text(), "https://a.com/\t204\t9\nhttps://c.com/\t200\t1\n");
    }

    #[test]
    fn a_page_that_cannot_be_fetched_at_all_ends_the_check() {
        let fetch = |_: &Request<'_>| Err(anyhow::anyhow!("no curl"));
        let links = ["https://a.com/1", "https://a.com/2", "https://b.com/"];
        assert!(sites("", &links).visit(&fetch, &mut Cache::default(), 0).is_err());
    }
}
