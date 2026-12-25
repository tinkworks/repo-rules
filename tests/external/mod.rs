//! Links to other sites, with the real curl and a server of the test's own: nothing leaves this machine.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use super::repo;

/// Given a request (`GET /x`) and how often it came before, the raw answer. None leaves the client waiting.
type Answers = dyn Fn(&str, usize) -> Option<String> + Send + Sync;

/// A server on this machine, each connection on its own thread, until the test's process ends.
struct Site {
    at: String,
    asked: Receiver<String>,
}

impl Site {
    fn new(answers: impl Fn(&str, usize) -> Option<String> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let at = format!("http://{}", listener.local_addr().expect("an address"));
        let (tell, asked) = channel();
        let answers: Arc<Answers> = Arc::new(answers);
        let seen = Arc::new(Mutex::new(BTreeMap::new()));
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (answers, seen, tell) = (answers.clone(), seen.clone(), tell.clone());
                thread::spawn(move || serve(stream, &*answers, &seen, &tell));
            }
        });
        Self { at, asked }
    }

    /// What was asked for so far, sorted.
    fn asked(&self) -> Vec<String> {
        let mut asked: Vec<String> = self.asked.try_iter().collect();
        asked.sort();
        asked
    }
}

fn serve(mut stream: TcpStream, answers: &Answers, seen: &Mutex<BTreeMap<String, usize>>, tell: &Sender<String>) {
    let mut lines = BufReader::new(stream.try_clone().expect("clone")).lines().map_while(Result::ok);
    let Some(first) = lines.next() else { return };
    let request = first.trim_end_matches(" HTTP/1.1").to_owned();
    // To the end of the headers: a client whose request isn't read may lose the answer.
    let headers: Vec<String> = lines.by_ref().take_while(|l| !l.is_empty()).collect();
    let agent = headers.iter().find_map(|l| l.strip_prefix("User-Agent: ").map(str::to_owned));
    let before = {
        let mut seen = seen.lock().expect("a lock");
        let count = seen.entry(request.clone()).or_insert(0);
        *count += 1;
        *count - 1
    };
    let _ = tell.send(format!("{request} {}", agent.unwrap_or_default()));
    match answers(&request, before) {
        // The client may have gone already: it doesn't wait for a page it doesn't need.
        Some(answer) => drop(stream.write_all(answer.as_bytes())),
        // Until the client gives up.
        None => drop(lines.next()),
    }
}

#[expect(clippy::unnecessary_wraps, reason = "what a server's closure returns")]
fn answer(status: &str, headers: &str, body: &str) -> Option<String> {
    Some(format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()))
}

fn run(root: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_repo-rules"));
    // A proxy of this machine's can't reach the server.
    for proxy in ["http_proxy", "all_proxy", "ALL_PROXY"] {
        command.env_remove(proxy);
    }
    let out = command.arg("-C").arg(root).args(args).output().expect("run repo-rules");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn rules(settings: &str) -> String {
    format!(
        "[[link]]\nid = 'web'\nwhy = 'a link goes nowhere'\nfiles = ['**/*.md']\nhtml = true\n[link.external]\nretry_wait = 0\n{settings}\n"
    )
}

/// Checks a file with a link to each path of the site, one on each line. `{}` in a line is the site.
fn check(name: &str, site: &Site, settings: &str, lines: &[&str]) -> (Option<i32>, String, String) {
    let text = lines.iter().map(|l| if l.starts_with('/') { format!("[x]({}{l})\n", site.at) } else { l.replace("{}", &site.at) + "\n" });
    let root = repo(name, &[("repo-rules.toml", &rules(settings)), (".gitignore", "/.cache/\n"), ("a.md", &text.collect::<String>())]);
    let (code, out, err) = run(&root, &["check", "--external"]);
    (code, out.replace(&site.at, ""), err)
}

#[test]
fn nothing_is_fetched_unless_asked() {
    let site = Site::new(|_, _| answer("404 Not Found", "", ""));
    let text = format!("[x]({}/x)\n", site.at);
    let root = repo("external-off", &[("repo-rules.toml", &rules("")), ("a.md", &text)]);
    let (code, out, err) = run(&root, &["check"]);
    assert_eq!((code, out.as_str()), (Some(0), ""));
    assert!(err.contains("note: [web] 1 link(s) to other sites were not fetched"), "{err}");
    assert_eq!(site.asked(), [""; 0]);
    // Asked to fetch with no rule that says what, it can't have checked anything.
    let root = repo("external-none", &[("repo-rules.toml", super::RULES), ("a.rs", "")]);
    assert_eq!(run(&root, &["check", "--external"]).0, Some(2));
}

#[test]
fn a_status_is_accepted_or_reported() {
    let site = Site::new(|request, _| match request {
        "GET /ok" => answer("200 OK", "", "a page"),
        "GET /private" => answer("403 Forbidden", "", ""),
        "GET /hint" => answer("204 No Content", "", "").map(|a| format!("HTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\n{a}")),
        _ => answer("404 Not Found", "", "gone"),
    });
    let lines = ["/ok", "/private", "/hint", "/gone?[1-2]", "<img src=\"{}/gone.png\">", "Text {}/gone."];
    let (code, out, err) = check("external-status", &site, "accept = ['200..=299', 403]\nuser_agent = 'me/1'", &lines);
    let want = "a.md:4: [web] /gone?[1-2]: 404 Not Found\na.md:5: [web] /gone.png: 404 Not Found\na.md:6: [web] /gone: 404 Not Found\n";
    assert_eq!((code, out.as_str()), (Some(1), want), "{err}");
    assert!(err.contains("6 page(s) fetched, 0 known from the cache"), "{err}");
    assert!(site.asked().contains(&"GET /ok me/1".to_owned()));
}

#[test]
fn a_status_line_with_a_tab_is_read() {
    // curl prints the status line as it came.
    let site = Site::new(|request, _| {
        let status = if request == "GET /ok" { "200 OK" } else { "404 Not Found" };
        answer(status, "", "").map(|a| a.replacen("HTTP/1.1 ", "HTTP/1.1\t", 1))
    });
    let (code, out, err) = check("external-tab", &site, "", &["/ok", "/gone"]);
    assert_eq!((code, out.as_str()), (Some(1), "a.md:2: [web] /gone: 404 Not Found\n"), "{err}");
}

#[test]
fn redirects_are_followed_up_to_a_limit() {
    let site = Site::new(|request, _| match request {
        "GET /1" => answer("301 Moved Permanently", "Location: /2\r\n", ""),
        "GET /2" => answer("302 Found", "Location: 3\r\n", ""),
        "GET /3" => answer("200 OK", "", ""),
        "GET /to-gone" => answer("308 Permanent Redirect", "Location: /gone\r\n", ""),
        "GET /loop" => answer("307 Temporary Redirect", "Location: /loop\r\n", ""),
        "GET /file" => answer("302 Found", "Location: file:///etc/hosts\r\n", ""),
        _ => answer("404 Not Found", "", ""),
    });
    let (code, out, _) = check("external-redirect", &site, "max_redirects = 2", &["/1", "/to-gone", "/loop", "/file"]);
    let want = "a.md:2: [web] /to-gone: 404 Not Found (redirected to /gone)\n\
        a.md:3: [web] /loop: more than 2 redirect(s) (redirected to /loop)\n\
        a.md:4: [web] /file: redirects to `file:///etc/hosts`, which is no page\n";
    assert_eq!((code, out.as_str()), (Some(1), want));
    let (_, out, _) = check("external-redirect-less", &site, "max_redirects = 1", &["/1"]);
    assert_eq!(out, "a.md:1: [web] /1: more than 1 redirect(s) (redirected to /2)\n");
}

#[test]
fn a_head_that_fails_is_asked_again_as_a_get() {
    let site = Site::new(|request, _| match request {
        "HEAD /good" | "GET /no-head" => answer("200 OK", "", ""),
        "HEAD /no-head" => answer("405 Method Not Allowed", "", ""),
        _ => answer("404 Not Found", "", ""),
    });
    let (code, out, _) = check("external-head", &site, "method = 'head'\nuser_agent = ''", &["/good", "/no-head", "/gone"]);
    assert_eq!((code, out.as_str()), (Some(1), "a.md:3: [web] /gone: 404 Not Found\n"));
    let asked: Vec<String> = site.asked().iter().map(|r| r.trim_end().to_owned()).collect();
    assert_eq!(asked, ["GET /gone", "GET /no-head", "HEAD /gone", "HEAD /good", "HEAD /no-head"]);
}

#[test]
fn a_failure_that_may_pass_is_tried_again() {
    let site = Site::new(|request, before| match (request, before) {
        ("GET /later", 2) | ("GET /patience", 1) => answer("200 OK", "", ""),
        ("GET /patience", _) => answer("429 Too Many Requests", "Retry-After: 1\r\n", ""),
        // An answer that is none.
        ("GET /later", 1) => Some(String::new()),
        ("GET /later" | "GET /down", _) => answer("503 Service Unavailable", "", ""),
        ("GET /tomorrow", _) => answer("503 Service Unavailable", "Retry-After: 86400\r\n", ""),
        _ => answer("404 Not Found", "", ""),
    });
    let (code, out, _) = check("external-retry", &site, "max_retries = 2", &["/later", "/patience", "/down", "/tomorrow", "/gone"]);
    let want = "a.md:3: [web] /down: 503 Service Unavailable, 3 times\n\
        a.md:4: [web] /tomorrow: 503 Service Unavailable\na.md:5: [web] /gone: 404 Not Found\n";
    assert_eq!((code, out.as_str()), (Some(1), want));
    let asked = site.asked();
    let count = |path: &str| asked.iter().filter(|r| r.starts_with(&format!("GET {path} "))).count();
    assert_eq!(["/later", "/patience", "/down", "/tomorrow", "/gone"].map(count), [3, 2, 3, 1, 1]);
}

#[test]
fn a_site_that_never_answers_runs_out_of_time() {
    let site = Site::new(|_, _| None);
    // A port that nothing listens on: it was free a moment ago.
    let closed = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("an address");
    let lines = ["/slow".to_owned(), format!("[y](http://{closed}/)")];
    let (code, out, _) = check("external-timeout", &site, "timeout = 1\nmax_retries = 0", &lines.each_ref().map(String::as_str));
    assert_eq!(code, Some(1));
    let out: Vec<&str> = out.lines().collect();
    assert!(out[0].starts_with("a.md:1: [web] /slow: Operation timed out"), "{out:?}");
    assert!(out[1].starts_with(&format!("a.md:2: [web] http://{closed}/: Failed to connect")), "{out:?}");
}

#[test]
fn headers_without_end_do_not_hang_the_check() {
    // More than is read of the headers, less than curl refuses, and more after it than a pipe holds.
    let long = format!("X-Long: {}\r\n", "x".repeat(90_000)).repeat(3);
    let body = "x".repeat(5_000_000);
    let site = Site::new(move |_, _| answer("200 OK", &long, &body));
    let (tell, told) = channel();
    thread::spawn(move || tell.send(check("external-long-headers", &site, "timeout = 5\nmax_retries = 0", &["/long"])));
    let (code, out, err) = told.recv_timeout(Duration::from_secs(60)).expect("an end");
    assert!(code == Some(1) && out.starts_with("a.md:1: [web] /long: "), "{out}{err}");
}

#[test]
fn as_many_run_at_once_as_the_rule_says() {
    // Each request waits until `want` are there at once: with a lower limit the test would run out of time, and with a
    // higher one `most` would show it.
    for (name, settings, want) in [
        ("external-in-all", "max_concurrency = 3\nhost_concurrency = 9", 3),
        ("external-per-host", "max_concurrency = 9\nhost_concurrency = 2", 2),
    ] {
        let state = Arc::new((Mutex::new((0_usize, 0_usize)), Condvar::new()));
        let shared = state.clone();
        let site = Site::new(move |_, _| {
            let (count, changed) = &*shared;
            let mut held = count.lock().expect("a lock");
            held.0 += 1;
            held.1 = held.1.max(held.0);
            changed.notify_all();
            // The first to come wait for the others. Once the limit was reached, nobody waits.
            let (mut held, _) = changed.wait_timeout_while(held, Duration::from_secs(10), |held| held.1 < want).expect("a lock");
            held.0 -= 1;
            answer("200 OK", "", "")
        });
        let paths: Vec<String> = (0..12).map(|i| format!("/{i}")).collect();
        let (code, out, _) = check(name, &site, settings, &paths.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!((code, out.as_str(), state.0.lock().expect("a lock").1), (Some(0), "", want), "{name}");
    }
}

#[test]
fn the_cache_spares_a_second_visit() {
    let site = Site::new(|request, _| if request == "GET /ok" { answer("200 OK", "", "") } else { answer("404 Not Found", "", "") });
    let settings = "cache = { file = '.cache/links', max_age = '1d' }";
    let (code, _, err) = check("external-cache", &site, settings, &["/ok", "/gone"]);
    assert!(code == Some(1) && err.contains("2 page(s) fetched, 0 known from the cache"), "{err}");
    site.asked();
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("external-cache");
    let (code, _, err) = run(&root, &["check", "--external"]);
    assert!(code == Some(1) && err.contains("1 page(s) fetched, 1 known from the cache"), "{err}");
    assert_eq!(site.asked().len(), 1, "a broken link is asked for each time");
    // What is too old for the rule leaves the file, and what another rule or run wrote stays.
    let file = root.join(".cache/links");
    let kept = std::fs::read_to_string(&file).expect("read");
    let recent = kept.replace("/ok\t", "/other\t");
    std::fs::write(&file, format!("{kept}{recent}https://old.example/\t200\t1000\n")).expect("write");
    run(&root, &["check", "--external"]);
    assert_eq!(std::fs::read_to_string(&file).expect("read"), format!("{kept}{recent}"));
    // In a commit, anyone could write that a link is good.
    std::fs::write(root.join(".gitignore"), "").expect("write");
    let (code, out, err) = run(&root, &["check", "--external"]);
    assert!((code, out.as_str()) == (Some(2), "") && err.contains("must be a file that git ignores"), "{err}");
}

#[test]
fn an_anchor_is_looked_for_on_its_page() {
    let site = Site::new(|request, _| match request {
        "GET /page" => answer("200 OK", "Content-Type: text/html\r\n", "<h1 id=\"here\">x</h1>"),
        "GET /moved" => answer("301 Moved Permanently", "Location: /page\r\n", ""),
        _ => answer("200 OK", "Content-Type: application/pdf\r\n", "%PDF"),
    });
    let (code, out, _) = check("external-anchor", &site, "anchors = true", &["/page#here", "/moved#gone", "/a.pdf#page=2"]);
    assert_eq!((code, out.as_str()), (Some(1), "a.md:2: [web] /moved#gone: no anchor #gone\n"));
}

#[cfg(unix)]
#[test]
fn without_curl_nothing_was_checked() {
    let root = repo("external-no-curl", &[("repo-rules.toml", &rules("")), ("a.md", "https://example.com\n"), ("bin/x", "")]);
    let path = std::env::var_os("PATH").expect("a PATH");
    let git = std::env::split_paths(&path).map(|dir| dir.join("git")).find(|git| git.is_file()).expect("git");
    std::os::unix::fs::symlink(git, root.join("bin/git")).expect("symlink");
    std::fs::write(root.join(".gitignore"), "/bin/\n").expect("write");
    let mut command = Command::new(env!("CARGO_BIN_EXE_repo-rules"));
    let out = command.arg("-C").arg(&root).args(["check", "--external"]).env("PATH", root.join("bin")).output().expect("run repo-rules");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code() == Some(2) && err.contains("start curl"), "{err}");
}
