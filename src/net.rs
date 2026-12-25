//! What checking links to other sites needs from the machine: `curl` for the pages, and the file that keeps good answers.
//!
//! curl is run as git is: it is on every machine that runs the checks, and it knows the system's proxies and certificates.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};

use repo_rules::{Answer, Cache, Method, Request, Response, Sites};

/// The most that is read of a page to look for its anchors.
const LONGEST_PAGE: u64 = 16 * 1024 * 1024;
/// The most that is read of the headers.
const LONGEST_HEADERS: u64 = 256 * 1024;

/// A running curl. It is stopped once nothing needs it, so that no page is downloaded for its status alone.
struct Curl(Child);

impl Drop for Curl {
    fn drop(&mut self) {
        // Both fail only when it has ended.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Asks for one page. An error means that curl can't be run at all.
pub(crate) fn fetch(request: &Request<'_>) -> anyhow::Result<Answer> {
    let mut command = Command::new("curl");
    // `--disable` counts only in first place: nobody's `.curlrc` changes what is checked.
    command.args(["--disable", "--silent", "--show-error", "--include", "--suppress-connect-headers", "--globoff"]);
    command.args(["--proto", "=http,https", "--max-time", &request.timeout.to_string(), "--user-agent", request.user_agent]);
    if request.method == Method::Head {
        command.arg("--head");
    }
    command.args(["--url", request.url]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut curl = Curl(command.spawn().context("start curl, which fetches the links to other sites")?);
    let mut out = BufReader::new(curl.0.stdout.take().context("curl has no output")?);
    let mut answer = headers(&mut out)?;
    if let Some(response) = &mut answer {
        if !request.body {
            return Ok(Answer::Response(std::mem::take(response)));
        }
        let mut body = Vec::new();
        (&mut out).take(LONGEST_PAGE).read_to_end(&mut body).context("read what curl printed")?;
        response.cut = !out.fill_buf().context("read what curl printed")?.is_empty();
        response.body = String::from_utf8_lossy(&body).into_owned();
        if response.cut {
            return Ok(Answer::Response(std::mem::take(response)));
        }
    }
    // With headers past the limit there is more to come. curl would wait for it to be read, past its own `--max-time`.
    drop(out);
    let mut said = String::new();
    curl.0.stderr.take().context("curl has no error output")?.read_to_string(&mut said).context("read curl's error")?;
    let status = curl.0.wait().context("wait for curl")?;
    if let (true, Some(response)) = (status.success(), answer) {
        return Ok(Answer::Response(response));
    }
    // `curl: (6) Could not resolve host: x`
    let said = said.trim();
    let why = said.strip_prefix("curl: (").and_then(|s| s.split_once(") ")).map_or(said, |(_, why)| why);
    let why = why.lines().next().unwrap_or_default();
    match status.code() {
        // An option it doesn't know: no page would work.
        Some(2) => bail!("curl can't be used: {said}"),
        // Not a URL, not a protocol, or a certificate nobody vouches for: the same the next time.
        Some(1 | 3 | 60) => Ok(Answer::Failed { why: why.to_owned(), again: false }),
        _ => Ok(Answer::Failed { why: if why.is_empty() { "no answer".to_owned() } else { why.to_owned() }, again: true }),
    }
}

/// The status and the headers of the answer, or none if curl printed none.
fn headers(out: &mut impl BufRead) -> anyhow::Result<Option<Response>> {
    let mut out = out.take(LONGEST_HEADERS);
    let mut found: Option<Response> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        out.read_until(b'\n', &mut line).context("read what curl printed")?;
        if !line.ends_with(b"\n") {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        let Some(response) = &mut found else {
            // `HTTP/1.1 404 Not Found`, `HTTP/2 404`
            let status = text.strip_prefix("HTTP/").and_then(|rest| rest.split_whitespace().nth(1)).and_then(|code| code.parse().ok());
            found = Some(Response { status: status.with_context(|| format!("curl printed `{text}`"))?, ..Response::default() });
            continue;
        };
        if text.is_empty() {
            // `103 Early Hints`: the answer comes after it.
            if (100..200).contains(&response.status) {
                found = None;
                continue;
            }
            return Ok(found);
        }
        let Some((name, value)) = text.split_once(':') else { continue };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "location" => response.location = Some(value.to_owned()),
            "retry-after" => response.retry_after = value.parse().ok(),
            "content-type" => response.content_type = Some(value.to_owned()),
            _ => {}
        }
    }
}

/// The good answers a file keeps: none if there is no file yet.
pub(crate) fn load(path: &Path) -> anyhow::Result<Cache> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        file.lock_shared()?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok(text)
    };
    match read() {
        Ok(text) => Ok(Cache::parse(&String::from_utf8_lossy(&text))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Cache::default()),
        Err(e) => Err(e).with_context(|| format!("read the cache {}", path.display())),
    }
}

/// Seconds since 1970.
pub(crate) fn now() -> anyhow::Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH).context("the clock is before 1970")?.as_secs())
}

/// Writes the good answers, with those another run wrote since [`load`], and without those too old for the rule.
pub(crate) fn save(path: &Path, cache: &mut Cache, sites: &Sites) -> anyhow::Result<()> {
    let mut write = || -> anyhow::Result<()> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let mut file = File::options().read(true).write(true).create(true).truncate(false).open(path)?;
        file.lock()?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        cache.merge(&Cache::parse(&String::from_utf8_lossy(&text)));
        // The time now, not when this run began: what another run wrote since is not from the future.
        sites.forget(cache, now()?);
        // In place, as the lock is on this file. If it is cut short, the line that isn't whole doesn't count.
        file.rewind()?;
        file.set_len(0)?;
        file.write_all(cache.text().as_bytes())?;
        Ok(())
    };
    write().with_context(|| format!("write the cache {}", path.display()))
}
