//! `syns watch` (work/syns-watch FEATURE_SPEC § Expected), the built
//! binary against one wiremock deployment of its own per test.
//!
//! Every run sets `_INTERNAL_SYNS_WAIT_PERCENT=1`: the interval is 150 ms
//! and a `Retry-After: 40` waits 0.4–0.6 s (row 19). Timed verdicts rest
//! on lower bounds (a wait is at least so long) and on counts of requests
//! the deployment saw, never on an upper bound tighter than seconds, so a
//! loaded two-core runner moves no verdict. `alice/notes` is addressed
//! through `--repo` unless a test stands in a checkout. Version `n`'s
//! commit is `c(n)`, which holds letters, so its first 8 characters are a
//! hash prefix rather than a number.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use syns_cli::push::hash::blob_sha1;
use tempfile::TempDir;
use wiremock::matchers::{method, path as path_matcher, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const REPO: &str = "alice/notes";
const V1: &str = "/api/v1/repos/alice/notes";
const V2: &str = "/api/v2/repos/alice/notes";
const ITEM: &str = "work/x/work.md";

/// The commit of version `n`.
fn c(n: u32) -> String {
    format!("abcdef{n:034x}")
}

/// **I** of § Words, with `status`, `order` and the answer given.
fn item(status: &str, order: &str, answer: &str) -> String {
    format!(
        "---\nstatus: {status}\nkind: fix\norder: {order}\n---\n# X\n\n## What\nA thing.\n\n\
         ## Questions\n### Which one?\nOptions: a \u{b7} b. Recommendation: a.\n\nAnswer:{answer}\n\n\
         ## Log\n- 2026-12-01 \u{b7} filed\n"
    )
}

// ---- the deployment ---------------------------------------------------------

/// One step of the head's script.
#[derive(Clone, Debug)]
enum Step {
    /// The head stands at version `n`: `304` where the tag names it.
    At(u32),
    /// `{commit: null, version: null}`.
    Null,
    /// A refusal of `status`, with a `Retry-After` of seconds where given.
    Status(u16, Option<&'static str>),
    /// A `200` page of another media type.
    Html,
    /// A `302` elsewhere.
    Redirect,
    /// The server's refusal envelope at `404`.
    RepoGone,
}

/// Each head request's arrival and `If-None-Match`.
type Seen = Vec<(Instant, Option<String>)>;

/// The head, answering its script one step per request, the last step
/// standing; each request's arrival and tag recorded.
#[derive(Clone)]
struct Heads {
    steps: Arc<Mutex<VecDeque<Step>>>,
    seen: Arc<Mutex<Seen>>,
}

impl Heads {
    fn new(steps: Vec<Step>) -> Heads {
        Heads {
            steps: Arc::new(Mutex::new(steps.into())),
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn seen(&self) -> Seen {
        self.seen.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl Respond for Heads {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let tag = request
            .headers
            .get("if-none-match")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        self.seen
            .lock()
            .unwrap()
            .push((Instant::now(), tag.clone()));
        let step = {
            let mut steps = self.steps.lock().unwrap();
            if steps.len() > 1 {
                steps.pop_front().unwrap()
            } else {
                steps.front().cloned().unwrap()
            }
        };
        match step {
            Step::At(n) => {
                let etag = format!("\"{}\"", c(n));
                if tag.as_deref() == Some(etag.as_str()) {
                    ResponseTemplate::new(304).insert_header("etag", etag.as_str())
                } else {
                    ResponseTemplate::new(200)
                        .insert_header("etag", etag.as_str())
                        .set_body_json(json!({"commit": c(n), "version": n}))
                }
            }
            Step::Null => {
                ResponseTemplate::new(200).set_body_json(json!({"commit": null, "version": null}))
            }
            Step::Status(status, retry_after) => {
                let mut answer = ResponseTemplate::new(status)
                    .set_body_json(json!({"error": "engine_busy", "message": "busy"}));
                if let Some(seconds) = retry_after {
                    answer = answer.insert_header("retry-after", seconds);
                }
                answer
            }
            Step::Html => ResponseTemplate::new(200)
                .insert_header("content-type", "text/html")
                .set_body_string("<html>portal</html>"),
            Step::Redirect => {
                ResponseTemplate::new(302).insert_header("location", "https://portal.example/")
            }
            Step::RepoGone => ResponseTemplate::new(404).set_body_json(
                json!({"error": "repo_not_found", "message": "Repository not found"}),
            ),
        }
    }
}

/// `EP-v2-read`: each asked path's bytes at the commit asked, `not_found`
/// for a path that commit does not hold.
#[derive(Clone, Default)]
struct Frames {
    at: HashMap<String, HashMap<String, Vec<u8>>>,
    /// Paths answered `too_large` the first time they are asked, as the
    /// answer's budget leaves a file out.
    left_out_once: Arc<Mutex<Vec<String>>>,
}

impl Frames {
    fn with(mut self, version: u32, path: &str, bytes: &[u8]) -> Frames {
        self.at
            .entry(c(version))
            .or_default()
            .insert(path.to_string(), bytes.to_vec());
        self
    }
}

impl Respond for Frames {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).expect("read body");
        let at = body["at"].as_str().expect("at is a commit").to_string();
        let files = self.at.get(&at).cloned().unwrap_or_default();
        let mut out = format!("{}\n", json!({"commit": at, "version": null})).into_bytes();
        for asked in body["paths"].as_array().expect("paths") {
            let path = asked["path"].as_str().unwrap();
            let Some(bytes) = files.get(path) else {
                out.extend(format!("{}\n", json!({"path": path, "status": "not_found"})).bytes());
                continue;
            };
            let mut left_out = self.left_out_once.lock().unwrap();
            if let Some(at) = left_out.iter().position(|p| p == path) {
                left_out.remove(at);
                out.extend(
                    format!(
                        "{}\n",
                        json!({"path": path, "sha": blob_sha1(bytes), "size": bytes.len(), "status": "too_large"})
                    )
                    .bytes(),
                );
                continue;
            }
            drop(left_out);
            out.extend(
                format!(
                    "{}\n",
                    json!({"path": path, "sha": blob_sha1(bytes), "size": bytes.len(), "mode": "100644", "status": "ok"})
                )
                .bytes(),
            );
            out.extend_from_slice(bytes);
        }
        ResponseTemplate::new(200)
            .insert_header("content-type", "application/x-syns-frames")
            .set_body_bytes(out)
    }
}

struct Deployment {
    rt: tokio::runtime::Runtime,
    server: MockServer,
    home: TempDir,
    cache: TempDir,
    work: TempDir,
    heads: Heads,
}

impl Deployment {
    fn new(steps: Vec<Step>) -> Deployment {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let server = rt.block_on(MockServer::start());
        let heads = Heads::new(steps);
        let d = Deployment {
            rt,
            server,
            home: tempfile::tempdir().expect("config dir"),
            cache: tempfile::tempdir().expect("cache dir"),
            work: tempfile::tempdir().expect("working dir"),
            heads: heads.clone(),
        };
        std::fs::write(
            d.home.path().join("credentials.json"),
            json!({"token": "test-token", "username": "ben"}).to_string(),
        )
        .expect("credential");
        // The install id stands already, as after any earlier run.
        std::fs::write(
            d.home.path().join("install-id"),
            "0123456789abcdef0123456789abcdef\n",
        )
        .ok();
        d.mount(
            Mock::given(method("GET"))
                .and(path_matcher(format!("{V2}/head")))
                .respond_with(heads),
        );
        d
    }

    fn mount(&self, mock: Mock) {
        self.rt.block_on(async { mock.mount(&self.server).await });
    }

    fn requests(&self) -> Vec<Request> {
        self.rt
            .block_on(async { self.server.received_requests().await.expect("requests") })
    }

    /// Each request as `METHOD path`, in the order received.
    fn log(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    fn requests_to(&self, suffix: &str) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| r.url.path().ends_with(suffix))
            .collect()
    }

    /// `EP-v2-changes` from `from` to `to` as sent, with `path` or none.
    fn changes(&self, from: &str, to: &str, path: Option<&str>, body: Value) {
        let mock = Mock::given(method("GET"))
            .and(path_matcher(format!("{V2}/changes")))
            .and(query_param("from", from))
            .and(query_param("to", to));
        let mock = match path {
            Some(p) => mock.and(query_param("path", p)),
            None => mock.and(query_param_is_missing("path")),
        };
        self.mount(mock.respond_with(ResponseTemplate::new(200).set_body_json(body)));
    }

    /// The whole list's first page.
    fn page(&self, data: Vec<Value>) {
        let total = data.len();
        self.mount(
            Mock::given(method("GET"))
                .and(path_matcher(format!("{V1}/versions")))
                .and(query_param("limit", "100"))
                .and(query_param("offset", "0"))
                .and(query_param_is_missing("path"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": data, "total": total, "limit": 100, "offset": 0,
                }))),
        );
    }

    fn read(&self, frames: Frames) {
        self.mount(
            Mock::given(method("POST"))
                .and(path_matcher(format!("{V2}/read")))
                .respond_with(frames),
        );
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("syns"));
        command
            .current_dir(cwd)
            .env("SYNS_CONFIG_DIR", self.home.path())
            .env("SYNS_CACHE_DIR", self.cache.path())
            .env("_INTERNAL_SYNS_WAIT_PERCENT", "1")
            .env_remove("SYNS_URL")
            .arg("--server")
            .arg(self.server.uri())
            .args(args);
        command
    }

    /// A run to its end (at most 30 s).
    fn run(&self, args: &[&str]) -> Ended {
        self.run_in(self.work.path(), args)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Ended {
        self.start_in(cwd, args)
            .wait_exit(Duration::from_secs(30))
            .expect("the run ends")
    }

    /// A run going on in the background.
    fn start(&self, args: &[&str]) -> Watcher {
        self.start_in(self.work.path(), args)
    }

    fn start_in(&self, cwd: &Path, args: &[&str]) -> Watcher {
        Watcher::spawn(self.command(cwd, args))
    }

    /// Waits until `done` holds, at most `within`.
    fn wait_until(&self, within: Duration, done: impl Fn(&Deployment) -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < within {
            if done(self) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        done(self)
    }

    /// Waits until the head has been asked `n` times in all.
    fn heads_reach(&self, n: usize) {
        assert!(
            self.wait_until(Duration::from_secs(30), |d| d.heads.count() >= n),
            "the head was asked {} times, not {n}",
            self.heads.count()
        );
    }
}

/// What a run that ended left.
struct Ended {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// A running watch: its stdout read line by line as it comes.
struct Watcher {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    stderr: tempfile::NamedTempFile,
}

impl Watcher {
    fn spawn(mut command: Command) -> Watcher {
        let stderr = tempfile::NamedTempFile::new().expect("stderr file");
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr.reopen().expect("stderr")))
            .spawn()
            .expect("run syns");
        let stdout = child.stdout.take().expect("stdout");
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => sink.lock().unwrap().push(line),
                    Err(_) => break,
                }
            }
        });
        Watcher {
            child,
            lines,
            reader: Some(reader),
            stderr,
        }
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    /// Waits for `n` lines, at most `within`.
    fn wait_lines(&self, n: usize, within: Duration) -> Vec<String> {
        let start = Instant::now();
        while start.elapsed() < within && self.lines.lock().unwrap().len() < n {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.lines()
    }

    /// Whether the run is still going.
    fn running(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_none()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.stderr.path()).unwrap_or_default()
    }

    /// The run's end, none where it outlives `within`.
    fn wait_exit(mut self, within: Duration) -> Option<Ended> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                if let Some(reader) = self.reader.take() {
                    reader.join().ok();
                }
                return Some(Ended {
                    code: status.code(),
                    stdout: self.lines().iter().map(|l| format!("{l}\n")).collect(),
                    stderr: self.stderr(),
                });
            }
            if start.elapsed() >= within {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops the run, answering what it printed.
    fn stop(mut self) -> (Vec<String>, String) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            reader.join().ok();
        }
        (self.lines(), self.stderr())
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- answers -------------------------------------------------------------------

fn prov(publisher: &str, names: Option<(&str, &str, &str)>) -> Value {
    match names {
        Some((integration, run, trigger)) => json!({
            "publisher": publisher, "integration": integration, "run": run,
            "trigger": trigger, "taskRef": null,
        }),
        None => json!({
            "publisher": publisher, "integration": null, "run": null,
            "trigger": null, "taskRef": null,
        }),
    }
}

const PAGE_NAMES: Option<(&str, &str, &str)> = Some(("syns-pages", "work/index.html", "page"));

/// One `RepoVersion`.
fn ver(n: u32, files: &[&str], provenance: Value) -> Value {
    json!({
        "version": n, "sha": c(n), "parentSha": c(n.saturating_sub(1)), "message": format!("v{n}"),
        "messageBody": null, "author": "ana-t", "createdAt": "2026-12-01T00:00:00Z",
        "filesChanged": files, "provenance": provenance,
    })
}

fn end(n: u32) -> Value {
    json!({"commit": c(n), "version": n})
}

fn changes_body(from: u32, to: u32, entries: Vec<Value>) -> Value {
    json!({"from": end(from), "to": end(to), "entries": entries})
}

fn modified(path: &str, old: &[u8], bytes: &[u8]) -> Value {
    json!({"path": path, "status": "modified", "oldSha": blob_sha1(old), "newSha": blob_sha1(bytes), "size": bytes.len()})
}

fn added(path: &str, bytes: &[u8]) -> Value {
    json!({"path": path, "status": "added", "newSha": blob_sha1(bytes), "size": bytes.len()})
}

fn deleted(path: &str, old: &[u8]) -> Value {
    json!({"path": path, "status": "deleted", "oldSha": blob_sha1(old)})
}

fn renamed(old: &str, path: &str, bytes: &[u8]) -> Value {
    json!({"path": path, "oldPath": old, "status": "renamed", "oldSha": blob_sha1(bytes), "newSha": blob_sha1(bytes), "size": bytes.len()})
}

/// Every request the run sent carries `Syns-Lane: bulk` (§ 2 step 6).
fn all_bulk(d: &Deployment) {
    for r in d.requests() {
        assert_eq!(
            r.headers.get("syns-lane").and_then(|v| v.to_str().ok()),
            Some("bulk"),
            "{} {}",
            r.method,
            r.url
        );
    }
}

// ---- rows ------------------------------------------------------------------------

/// Rows 1 and 5's change: I answered from the work app, V1 → V2.
fn answered(d: &Deployment) {
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(
            1,
            2,
            vec![modified(
                ITEM,
                item("waiting", "3", "").as_bytes(),
                item("ready", "3", " a").as_bytes(),
            )],
        ),
    );
    d.read(
        Frames::default()
            .with(1, ITEM, item("waiting", "3", "").as_bytes())
            .with(2, ITEM, item("ready", "3", " a").as_bytes()),
    );
    d.page(vec![
        ver(2, &[ITEM], prov("ana-t", PAGE_NAMES)),
        ver(1, &[ITEM], prov("ana-t", None)),
    ]);
}

/// A snapshot of every file under `dir`: path and bytes.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for entry in std::fs::read_dir(&at).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.clone(), std::fs::read(&path).unwrap_or_default()));
            }
        }
    }
    out.sort();
    out
}

// Rows 1, 18 (the tag and the lane), 23: one line naming the version, the
// field and the section changed and the work app's names; nothing on
// stderr; no file written.
#[test]
fn a_field_and_a_section_change_print_one_line_with_its_provenance() {
    let d = Deployment::new(vec![Step::At(1), Step::At(1), Step::At(2)]);
    answered(&d);
    let before = [d.home.path(), d.cache.path(), d.work.path()].map(snapshot);
    let out = d.run(&[
        "watch",
        ITEM,
        "--field",
        "status",
        "--section",
        "Questions",
        "--once",
        "--repo",
        REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "2 work/x/work.md status waiting\u{2192}ready \u{b7} ## Questions changed by ana-t \
         (syns-pages \u{b7} run work/index.html \u{b7} trigger page)\n"
    );
    assert_eq!(out.stderr, "");
    // The start asks with no tag; every later poll names the held commit.
    let seen = d.heads.seen();
    assert_eq!(seen[0].1, None);
    for (_, tag) in &seen[1..] {
        assert_eq!(tag.as_deref(), Some(format!("\"{}\"", c(1)).as_str()));
    }
    assert_eq!(d.requests_to("/changes").len(), 1);
    assert_eq!(d.requests_to("/read").len(), 2);
    all_bulk(&d);
    let after = [d.home.path(), d.cache.path(), d.work.path()].map(snapshot);
    assert_eq!(before, after);
}

// Row 5: one compact JSON object per reported path.
#[test]
fn json_prints_one_compact_object_per_change() {
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    answered(&d);
    let out = d.run(&[
        "watch",
        ITEM,
        "--field",
        "status",
        "--section",
        "Questions",
        "--once",
        "--json",
        "--repo",
        REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stderr, "");
    let expected = json!({
        "version": 2, "commit": c(2), "path": ITEM, "status": "modified",
        "fields": [{"key": "status", "from": "waiting", "to": "ready"}],
        "sections": [{
            "heading": "Questions",
            "from": "### Which one?\nOptions: a \u{b7} b. Recommendation: a.\n\nAnswer:",
            "to": "### Which one?\nOptions: a \u{b7} b. Recommendation: a.\n\nAnswer: a",
        }],
        "provenance": {
            "version": 2, "publisher": "ana-t", "integration": "syns-pages",
            "run": "work/index.html", "trigger": "page", "recorded": true,
        },
    });
    assert_eq!(out.stdout.lines().count(), 1, "{}", out.stdout);
    let line: Value = serde_json::from_str(out.stdout.trim_end()).expect("one object");
    assert_eq!(line, expected);
    // Compact, its keys in § 3's order.
    assert!(
        !out.stdout.contains("\": ") && !out.stdout.contains(", \""),
        "{}",
        out.stdout
    );
    let at = |key: &str| out.stdout.find(&format!("\"{key}\":")).expect(key);
    let order = [
        "version",
        "commit",
        "path",
        "status",
        "fields",
        "sections",
        "provenance",
    ];
    assert!(
        order.windows(2).all(|w| at(w[0]) < at(w[1])),
        "{}",
        out.stdout
    );
    assert!(out.stdout.starts_with("{\"version\":2,"));
}

// Row 6: `--since` a number, and a hash prefix resolved through
// `EP-get-version` before the changes request.
#[test]
fn since_a_number_and_a_hash_prefix_print_a_change_made_before_the_run() {
    let d = Deployment::new(vec![Step::At(2)]);
    let line = "2 work/x/work.md status waiting\u{2192}ready by ana-t \
                (syns-pages \u{b7} run work/index.html \u{b7} trigger page)\n";
    for from in ["1", &c(1)] {
        d.changes(
            from,
            &c(2),
            None,
            changes_body(
                1,
                2,
                vec![modified(
                    ITEM,
                    item("waiting", "3", "").as_bytes(),
                    item("ready", "3", "").as_bytes(),
                )],
            ),
        );
    }
    d.read(
        Frames::default()
            .with(1, ITEM, item("waiting", "3", "").as_bytes())
            .with(2, ITEM, item("ready", "3", "").as_bytes()),
    );
    d.page(vec![
        ver(2, &[ITEM], prov("ana-t", PAGE_NAMES)),
        ver(1, &[ITEM], prov("ana-t", None)),
    ]);
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V1}/versions/{}", &c(1)[..8])))
            .respond_with(ResponseTemplate::new(200).set_body_json(ver(
                1,
                &[ITEM],
                prov("ana-t", None),
            ))),
    );
    let out = d.run(&[
        "watch", ITEM, "--field", "status", "--since", "1", "--once", "--repo", REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, line);
    assert_eq!(d.heads.count(), 1, "the change printed at the start");

    let prefix = &c(1)[..8];
    let out = d.run(&[
        "watch", ITEM, "--field", "status", "--since", prefix, "--once", "--repo", REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, line);
    let log = d.log();
    let second_run = &log[log.iter().rposition(|l| l.ends_with("/head")).unwrap()..];
    let resolved = second_run
        .iter()
        .position(|l| l == &format!("GET {V1}/versions/{prefix}"))
        .expect("the prefix resolved");
    let changed = second_run
        .iter()
        .position(|l| l.ends_with("/changes"))
        .expect("the changes read");
    assert!(resolved < changed, "{second_run:?}");
    let last_changes = d.requests_to("/changes").pop().unwrap();
    assert_eq!(
        last_changes
            .url
            .query_pairs()
            .find(|(k, _)| k == "from")
            .unwrap()
            .1,
        "1"
    );
    all_bulk(&d);
}

// Row 7: `--since` the head waits, sending only heads until it moves, and
// a write elsewhere costs one changes request and prints nothing.
#[test]
fn since_the_head_waits_and_reads_no_changes_until_the_head_moves() {
    let mut steps = vec![Step::At(5); 6];
    steps.extend(vec![Step::At(6); 24]);
    steps.push(Step::At(7));
    let d = Deployment::new(steps);
    d.changes(
        &c(5),
        &c(6),
        None,
        changes_body(5, 6, vec![modified("work/y/work.md", b"y0", b"y")]),
    );
    d.changes(
        &c(6),
        &c(7),
        None,
        changes_body(
            6,
            7,
            vec![modified(
                ITEM,
                item("waiting", "3", "").as_bytes(),
                item("ready", "3", "").as_bytes(),
            )],
        ),
    );
    d.read(
        Frames::default()
            .with(6, ITEM, item("waiting", "3", "").as_bytes())
            .with(7, ITEM, item("ready", "3", "").as_bytes()),
    );
    d.page(vec![ver(7, &[ITEM], prov("ana-t", None))]);
    let mut watcher = d.start(&[
        "watch", ITEM, "--field", "status", "--since", "5", "--once", "--repo", REPO,
    ]);
    d.heads_reach(10);
    assert!(watcher.running());
    assert!(watcher.lines().is_empty());
    let ended = watcher.wait_exit(Duration::from_secs(30)).expect("ends");
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(
        ended.stdout,
        "7 work/x/work.md status waiting\u{2192}ready by ana-t\n"
    );
    let log = d.log();
    let changes: Vec<&String> = log.iter().filter(|l| l.ends_with("/changes")).collect();
    assert_eq!(changes.len(), 2, "{log:?}");
    // Before the head moved, heads alone.
    let first_changes = log.iter().position(|l| l.ends_with("/changes")).unwrap();
    assert!(log[..first_changes].iter().all(|l| l.ends_with("/head")));
    assert!(first_changes >= 6);
    // `work/y` was not read at either end.
    for body in d.requests_to("/read") {
        assert!(!String::from_utf8_lossy(&body.body).contains("work/y"));
    }
}

// Row 8: the net change over a span of four versions, crediting the newest
// version that changed the path, and nothing for a value set and set back.
#[test]
fn a_span_prints_its_net_change_crediting_the_newest_version() {
    let d = Deployment::new(vec![Step::At(14)]);
    d.changes(
        "10",
        &c(14),
        None,
        changes_body(
            10,
            14,
            vec![
                modified(
                    ITEM,
                    item("waiting", "3", "").as_bytes(),
                    item("doing", "3", "").as_bytes(),
                ),
                modified(
                    "work/y/work.md",
                    b"---\nstatus: waiting\n---\n# Y\n",
                    b"---\nstatus: waiting\n---\n# Y\n",
                ),
            ],
        ),
    );
    d.read(
        Frames::default()
            .with(10, ITEM, item("waiting", "3", "").as_bytes())
            .with(14, ITEM, item("doing", "3", "").as_bytes())
            .with(10, "work/y/work.md", b"---\nstatus: waiting\n---\n# Y\n")
            .with(14, "work/y/work.md", b"---\nstatus: waiting\n---\n# Y\n"),
    );
    d.page(vec![
        ver(14, &["work/y/work.md"], prov("ana-t", None)),
        ver(13, &["work/y/work.md"], prov("ana-t", None)),
        ver(12, &[ITEM], prov("ana-t", None)),
        ver(11, &[ITEM], prov("ana-t", PAGE_NAMES)),
        ver(10, &["README.md"], prov("ana-t", None)),
    ]);
    let out = d.run(&[
        "watch", "work", "--field", "status", "--since", "10", "--once", "--repo", REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "12 work/x/work.md status waiting\u{2192}doing by ana-t\n"
    );
}

// Row 2: a status changed elsewhere, a line added to `## Log` with
// `order`, and a new file under the item's folder print nothing, and
// paths outside the watched one are never read.
#[test]
fn writes_elsewhere_print_nothing_and_read_nothing() {
    let mut steps = vec![Step::At(1); 3];
    steps.extend(vec![Step::At(2); 3]);
    steps.extend(vec![Step::At(3); 3]);
    steps.push(Step::At(4));
    let d = Deployment::new(steps);
    let logged = item("waiting", "4", "").replace("filed\n", "filed\n- 2026-12-02 \u{b7} more\n");
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(1, 2, vec![modified("work/y/work.md", b"y0", b"y")]),
    );
    d.changes(
        &c(2),
        &c(3),
        None,
        changes_body(
            2,
            3,
            vec![modified(
                ITEM,
                item("waiting", "3", "").as_bytes(),
                logged.as_bytes(),
            )],
        ),
    );
    d.changes(
        &c(3),
        &c(4),
        None,
        changes_body(3, 4, vec![added("work/x/notes.md", b"n")]),
    );
    d.read(
        Frames::default()
            .with(2, ITEM, item("waiting", "3", "").as_bytes())
            .with(3, ITEM, logged.as_bytes()),
    );
    let watcher = d.start(&[
        "watch",
        ITEM,
        "--field",
        "status",
        "--section",
        "Questions",
        "--repo",
        REPO,
    ]);
    d.heads_reach(16);
    let (lines, stderr) = watcher.stop();
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(stderr, "");
    assert_eq!(d.requests_to("/changes").len(), 3);
    let reads = d.requests_to("/read");
    assert_eq!(reads.len(), 2, "(b) is read at each end, (a) and (c) never");
    assert!(d.requests_to("/versions").is_empty());
}

// Rows 3 and 12: a status line per kept path, a move with either end
// under the watched path one `renamed` line, in version order; a version
// with no names ends at its publisher.
#[test]
fn status_lines_for_each_kind_of_change_in_version_order() {
    let d = Deployment::new(vec![Step::At(1), Step::At(6)]);
    d.changes(
        &c(1),
        &c(6),
        None,
        changes_body(
            1,
            6,
            vec![
                deleted("work/x/b.md", b"b"),
                added("work/x/a.md", b"a"),
                modified(ITEM, b"h", b"i"),
                renamed("work/x/notes.md", "docs/notes.md", b"n"),
                renamed("work/x/c.md", "work/x/d.md", b"c"),
                modified("work/xy/other.md", b"p", b"o"),
                modified("README.md", b"q", b"r"),
            ],
        ),
    );
    d.page(vec![
        ver(
            6,
            &["work/x/notes.md", "docs/notes.md", "README.md"],
            json!(null),
        ),
        ver(5, &["work/x/b.md"], prov("ana-t", None)),
        ver(4, &["work/x/d.md", "work/x/c.md"], prov("ana-t", None)),
        ver(
            3,
            &["work/x/a.md"],
            prov("ana-t", Some(("bb", "r3", "manual"))),
        ),
        ver(2, &[ITEM, "work/xy/other.md"], prov("ana-t", None)),
    ]);
    let out = d.run(&["watch", "work/x/", "--once", "--repo", REPO]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "2 work/x/work.md modified by ana-t\n\
         3 work/x/a.md added by ana-t (bb \u{b7} run r3 \u{b7} trigger manual)\n\
         4 work/x/c.md \u{2192} work/x/d.md renamed by ana-t\n\
         5 work/x/b.md deleted by ana-t\n\
         6 work/x/notes.md \u{2192} docs/notes.md renamed by ana-t (no provenance recorded)\n"
    );
    // No field or section: nothing is read.
    assert!(d.requests_to("/read").is_empty());
}

// A path no listed version changed is credited to the span's top, with
// no publisher.
#[test]
fn a_path_no_listed_version_changed_names_the_top() {
    let d = Deployment::new(vec![Step::At(1), Step::At(3)]);
    d.changes(
        &c(1),
        &c(3),
        None,
        changes_body(1, 3, vec![modified("a.md", b"z", b"a")]),
    );
    d.page(vec![
        ver(3, &["b.md"], prov("ana-t", None)),
        ver(2, &["c.md"], prov("ana-t", None)),
    ]);
    let out = d.run(&["watch", "--once", "--repo", REPO]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "3 a.md modified (no listed version changed it)\n"
    );
    *d.heads.steps.lock().unwrap() = vec![Step::At(1), Step::At(3)].into();
    let out = d.run(&["watch", "--once", "--json", "--repo", REPO]);
    let line: Value = serde_json::from_str(out.stdout.trim_end()).unwrap();
    assert_eq!(line["version"], json!(3));
    assert_eq!(line["commit"], json!(c(3)));
    assert_eq!(line["provenance"], json!(null));
}

// Row 4: no PATH watches everything, and a run in a subdirectory of a root
// checkout names paths counted from the root.
#[test]
fn no_path_watches_everything_counted_from_the_root() {
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(
            1,
            2,
            vec![
                modified("README.md", b"q", b"r"),
                modified("drafts/a.md", b"z", b"a"),
            ],
        ),
    );
    d.page(vec![ver(
        2,
        &["README.md", "drafts/a.md"],
        prov("ana-t", None),
    )]);
    let root = std::fs::canonicalize(d.work.path()).unwrap();
    std::fs::write(root.join(".syns.yaml"), "owner: alice\nname: notes\n").unwrap();
    std::fs::create_dir_all(root.join("drafts")).unwrap();
    let expected = "2 README.md modified by ana-t\n2 drafts/a.md modified by ana-t\n";
    let out = d.run_in(&root, &["watch", "--once"]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, expected);
    *d.heads.steps.lock().unwrap() = vec![Step::At(1), Step::At(2)].into();
    let out = d.run_in(&root.join("drafts"), &["watch", "--once"]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, expected);
    *d.heads.steps.lock().unwrap() = vec![Step::At(1), Step::At(2)].into();
    let out = d.run_in(&root.join("drafts"), &["watch", "drafts", "--once"]);
    assert_eq!(out.stdout, "2 drafts/a.md modified by ana-t\n");
}

// Row 11: an added and a removed item under `--field` and `--section`; a
// PNG added and removed prints nothing.
#[test]
fn added_and_deleted_files_and_a_png() {
    let z = "work/z/work.md";
    let text = b"---\nstatus: new\n---\n# Z\n\n## Questions\n### Why?\n";
    let png: &[u8] = &[0x89, b'P', b'N', b'G', 0, 0, 0, 0];
    let d = Deployment::new(vec![
        Step::At(1),
        Step::At(1),
        Step::At(2),
        Step::At(2),
        Step::At(3),
    ]);
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(1, 2, vec![added(z, text), added("work/z/a.png", png)]),
    );
    d.changes(
        &c(2),
        &c(3),
        None,
        changes_body(2, 3, vec![deleted(z, text), deleted("work/z/a.png", png)]),
    );
    d.read(
        Frames::default()
            .with(2, z, text)
            .with(2, "work/z/a.png", png),
    );
    d.page(vec![
        ver(3, &[z, "work/z/a.png"], prov("ana-t", None)),
        ver(2, &[z, "work/z/a.png"], prov("ana-t", None)),
    ]);
    let watcher = d.start(&[
        "watch",
        "work/z",
        "--field",
        "status",
        "--section",
        "Questions",
        "--repo",
        REPO,
    ]);
    let lines = watcher.wait_lines(2, Duration::from_secs(30));
    d.heads_reach(8);
    let (lines_after, _) = watcher.stop();
    assert_eq!(
        lines,
        vec![
            "2 work/z/work.md status (none)\u{2192}new \u{b7} ## Questions added by ana-t",
            "3 work/z/work.md status new\u{2192}(none) \u{b7} ## Questions removed by ana-t",
        ]
    );
    assert_eq!(lines_after, lines);
}

// Row 27: the parts come in the order the flags were typed.
#[test]
fn field_parts_come_in_the_order_typed() {
    let d = Deployment::new(vec![
        Step::At(1),
        Step::At(1),
        Step::At(2),
        Step::At(2),
        Step::At(3),
    ]);
    let (v1, v2, v3) = (
        item("ready", "4", ""),
        item("doing", "5", ""),
        item("doing", "6", ""),
    );
    let (v1, v2, v3) = (v1.as_bytes(), v2.as_bytes(), v3.as_bytes());
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(1, 2, vec![modified(ITEM, v1, v2)]),
    );
    d.changes(
        &c(2),
        &c(3),
        None,
        changes_body(2, 3, vec![modified(ITEM, v2, v3)]),
    );
    d.read(
        Frames::default()
            .with(1, ITEM, item("ready", "4", "").as_bytes())
            .with(2, ITEM, item("doing", "5", "").as_bytes())
            .with(3, ITEM, item("doing", "6", "").as_bytes()),
    );
    d.page(vec![
        ver(3, &[ITEM], prov("ana-t", None)),
        ver(2, &[ITEM], prov("ana-t", None)),
    ]);
    let watcher = d.start(&[
        "watch", ITEM, "--field", "order", "--field", "status", "--repo", REPO,
    ]);
    let lines = watcher.wait_lines(2, Duration::from_secs(30));
    watcher.stop();
    assert_eq!(
        lines,
        vec![
            "2 work/x/work.md order 4\u{2192}5 \u{b7} status ready\u{2192}doing by ana-t",
            "3 work/x/work.md order 5\u{2192}6 by ana-t",
        ]
    );
}

// Row 9's fifth case: a number against a string shows in the JSON line.
#[test]
fn a_type_change_shows_in_the_json_line() {
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    let (v1, v2) = (item("ready", "3", ""), item("ready", "\"3\"", ""));
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(1, 2, vec![modified(ITEM, v1.as_bytes(), v2.as_bytes())]),
    );
    d.read(
        Frames::default()
            .with(1, ITEM, item("ready", "3", "").as_bytes())
            .with(2, ITEM, item("ready", "\"3\"", "").as_bytes()),
    );
    d.page(vec![ver(2, &[ITEM], prov("ana-t", None))]);
    let out = d.run(&[
        "watch", ITEM, "--field", "order", "--json", "--once", "--repo", REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let line: Value = serde_json::from_str(out.stdout.trim_end()).unwrap();
    assert_eq!(
        line["fields"],
        json!([{"key": "order", "from": 3, "to": "3"}])
    );
    assert!(line.get("sections").is_none());
    *d.heads.steps.lock().unwrap() = vec![Step::At(1), Step::At(2)].into();
    let out = d.run(&["watch", ITEM, "--field", "order", "--once", "--repo", REPO]);
    assert_eq!(out.stdout, "2 work/x/work.md order 3\u{2192}3 by ana-t\n");
}

// Row 13: every refusal before any request.
#[test]
fn every_refusal_is_made_before_any_request() {
    let d = Deployment::new(vec![Step::At(1)]);
    let at_root: Vec<(Vec<&str>, String)> = vec![
        (vec!["--since", ""], "configuration error: version cannot be empty".into()),
        (vec!["--since", "0"], "configuration error: version must be \u{2265} 1".into()),
        (vec!["--field", ""], "configuration error: --field cannot be empty".into()),
        (vec!["--section", ""], "configuration error: --section cannot be empty".into()),
        (
            vec!["../x"],
            "configuration error: ../x names no path inside the repository; name one counted from its root".into(),
        ),
        (
            vec!["/x"],
            "configuration error: /x names no path inside the repository; name one counted from its root".into(),
        ),
        (vec![""], "configuration error: path cannot be empty".into()),
    ];
    for (args, line) in at_root {
        let mut all = vec!["watch", "--repo", REPO];
        all.extend(args.iter());
        let out = d.run(&all);
        assert_eq!(out.code, Some(1), "{args:?}: {}", out.stderr);
        assert_eq!(out.stdout, "");
        assert_eq!(out.stderr.trim_end().lines().count(), 1, "{}", out.stderr);
        assert!(out.stderr.contains(&line), "{args:?}: {}", out.stderr);
        let mut all = vec!["watch", "--json", "--repo", REPO];
        all.extend(args.iter());
        let out = d.run(&all);
        assert_eq!(out.code, Some(1));
        assert_eq!(
            out.stdout,
            format!("{}\n", json!({"error": line, "code": "config_error"}))
        );
    }
    // Inside a folder bound to its holder.
    let folder = checkout_with_folder(&d);
    let out = d.run_in(&folder, &["watch", "/x"]);
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("/x names no path inside the folder"),
        "{}",
        out.stderr
    );
    let out = d.run_in(&folder, &["watch", ""]);
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("path cannot be empty"),
        "{}",
        out.stderr
    );
    assert!(d.requests().is_empty(), "{:?}", d.log());
}

// Row 13: outside any checkout, the identity line at exit 2; `--if-repo`
// is the parser's refusal.
#[test]
fn outside_any_checkout_and_if_repo_exit_2() {
    let d = Deployment::new(vec![Step::At(1)]);
    let out = d.run(&["watch"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("--repo"), "{}", out.stderr);
    let out = d.run(&["watch", "--if-repo"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("--if-repo"), "{}", out.stderr);
    assert!(d.requests().is_empty());
}

// Row 13: `--since` a version the address does not hold is refused by the
// changes answer, after one head.
#[test]
fn since_a_version_not_held_is_refused_after_one_head_and_one_changes() {
    let d = Deployment::new(vec![Step::At(3)]);
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V2}/changes")))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "not_found", "message": "Version not found"})),
            ),
    );
    let out = d.run(&["watch", "--since", "999999", "--repo", REPO]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains("version not found: 999999"),
        "{}",
        out.stderr
    );
    assert_eq!(
        d.log(),
        vec![format!("GET {V2}/head"), format!("GET {V2}/changes")]
    );
}

/// A checkout of `alice/notes` holding the folder `kit`, bound to its
/// holder.
fn checkout_with_folder(d: &Deployment) -> PathBuf {
    let w = std::fs::canonicalize(d.work.path()).expect("W");
    std::fs::write(w.join(".syns.yaml"), "owner: alice\nname: notes\n").expect("W identity");
    let folder = w.join("kit");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(
        folder.join(".syns.yaml"),
        "holder: alice/notes\npath: kit\n",
    )
    .expect("folder identity");
    folder
}

// Row 14: inside a folder bound to its holder the changes request carries
// its path, PATH is counted from it, and so is every printed path; a move
// out of the folder reads as the engine answers it there.
#[test]
fn inside_a_folder_bound_to_its_holder() {
    let d = Deployment::new(vec![
        Step::At(1),
        Step::At(1),
        Step::At(2),
        Step::At(2),
        Step::At(3),
    ]);
    d.changes(
        &c(1),
        &c(2),
        Some("kit"),
        changes_body(
            1,
            2,
            vec![
                modified("kit/notes.md", b"m", b"n"),
                modified("kit/other.md", b"p", b"o"),
            ],
        ),
    );
    d.changes(
        &c(2),
        &c(3),
        Some("kit"),
        changes_body(2, 3, vec![deleted("kit/notes.md", b"n")]),
    );
    d.page(vec![
        ver(3, &["kit/notes.md", "notes.md"], prov("ana-t", None)),
        ver(2, &["kit/notes.md", "kit/other.md"], prov("ana-t", None)),
    ]);
    let folder = checkout_with_folder(&d);
    let watcher = d.start_in(&folder, &["watch", "notes.md"]);
    let lines = watcher.wait_lines(2, Duration::from_secs(30));
    watcher.stop();
    assert_eq!(
        lines,
        vec![
            "2 notes.md modified by ana-t",
            "3 notes.md deleted by ana-t"
        ]
    );
}

// Rows 16 and 19: a `429` and a `503` naming `Retry-After: 40` hold the
// next poll back 0.4 s at 1 %, not the 150 ms interval; nothing prints and
// the run goes on.
#[test]
fn retry_after_on_429_and_503_delays_the_next_poll() {
    let d = Deployment::new(vec![
        Step::At(1),
        Step::At(1),
        Step::Status(429, Some("40")),
        Step::At(1),
        Step::Status(503, Some("40")),
        Step::At(1),
        Step::At(1),
    ]);
    let mut watcher = d.start(&["watch", "--repo", REPO]);
    d.heads_reach(7);
    assert!(watcher.running());
    let (lines, stderr) = watcher.stop();
    assert!(lines.is_empty() && stderr.is_empty(), "{lines:?} {stderr}");
    let seen = d.heads.seen();
    let gap = |i: usize| seen[i + 1].0 - seen[i].0;
    for refused in [2, 4] {
        assert!(
            gap(refused) >= Duration::from_millis(400),
            "{:?}",
            gap(refused)
        );
    }
    // An ordinary interval is far shorter.
    assert!(gap(0) >= Duration::from_millis(150));
}

// Row 17: transient answers are waited out silently, the held head kept,
// and the change they held back prints once.
#[test]
fn transient_answers_are_waited_out_and_one_line_follows() {
    let d = Deployment::new(vec![
        Step::At(1),
        Step::Html,
        Step::Redirect,
        Step::Status(500, None),
        Step::Status(503, None),
        Step::Status(502, None),
        Step::At(2),
    ]);
    // The cycle's changes request: a `429` once, then a page of another
    // media type once, then the answer.
    let tries = Arc::new(Mutex::new(0u32));
    let counted = tries.clone();
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V2}/changes")))
            .respond_with(move |_: &Request| {
                let mut n = counted.lock().unwrap();
                *n += 1;
                match *n {
                    1 => ResponseTemplate::new(429).insert_header("retry-after", "20"),
                    2 => ResponseTemplate::new(200)
                        .insert_header("content-type", "text/html")
                        .set_body_string("<html/>"),
                    _ => ResponseTemplate::new(200).set_body_json(changes_body(
                        1,
                        2,
                        vec![modified("a.md", b"z", b"a")],
                    )),
                }
            }),
    );
    d.page(vec![ver(2, &["a.md"], prov("ana-t", None))]);
    let mut watcher = d.start(&["watch", "--repo", REPO]);
    let lines = watcher.wait_lines(1, Duration::from_secs(30));
    d.heads_reach(12);
    assert!(watcher.running());
    let (after, stderr) = watcher.stop();
    assert_eq!(lines, vec!["2 a.md modified by ana-t"]);
    assert_eq!(after, lines, "exactly one line, never two");
    assert_eq!(stderr, "");
    assert_eq!(*tries.lock().unwrap(), 3);
}

// Row 17: a `4xx` without the server's envelope is waited out, as an
// edge's page is.
#[test]
fn a_4xx_without_the_envelope_is_waited_out() {
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V2}/changes")))
            .respond_with(
                ResponseTemplate::new(404)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<html>not here</html>"),
            ),
    );
    let mut watcher = d.start(&["watch", "--repo", REPO]);
    d.heads_reach(6);
    assert!(watcher.running());
    let (lines, stderr) = watcher.stop();
    assert!(lines.is_empty() && stderr.is_empty());
    assert!(d.requests_to("/changes").len() >= 3);
}

// Row 17: a run started where nothing listens waits silently.
#[test]
fn an_unreachable_server_is_waited_out_silently() {
    // A listener that closes every connection it takes, unanswered: each
    // poll meets no answer. Busy resends would end the run at exit `3`
    // after four sends; a watch keeps polling one interval apart.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let taken = Arc::new(Mutex::new(0usize));
    let counted = taken.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
            *counted.lock().unwrap() += 1;
        }
    });
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut command = Command::new(assert_cmd::cargo::cargo_bin("syns"));
    command
        .current_dir(work.path())
        .env("SYNS_CONFIG_DIR", home.path())
        .env("SYNS_CACHE_DIR", home.path())
        .env("_INTERNAL_SYNS_WAIT_PERCENT", "1")
        .env_remove("SYNS_URL")
        .args(["--server", &format!("http://127.0.0.1:{port}")])
        .args(["watch", "--repo", REPO]);
    let mut watcher = Watcher::spawn(command);
    let start = Instant::now();
    while *taken.lock().unwrap() < 10 {
        assert!(
            watcher.running(),
            "an unreachable server never ends the run"
        );
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the run stopped polling"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        watcher.running(),
        "an unreachable server never ends the run"
    );
    let (lines, stderr) = watcher.stop();
    assert!(lines.is_empty() && stderr.is_empty(), "{lines:?} {stderr}");
}

// Row 18 at 1 %: an unchanged repository costs one `200` head, then
// conditional heads alone, each answered `304`, all in the bulk lane.
#[test]
fn an_unchanged_repository_costs_only_conditional_heads() {
    let d = Deployment::new(vec![Step::At(1)]);
    let watcher = d.start(&["watch", "--field", "status", "--repo", REPO]);
    d.heads_reach(10);
    let started = d.heads.seen()[0].0;
    let (lines, _) = watcher.stop();
    assert!(lines.is_empty());
    let seen = d.heads.seen();
    assert_eq!(seen[0].1, None);
    assert!(
        seen[1..]
            .iter()
            .all(|(_, tag)| tag.as_deref() == Some(format!("\"{}\"", c(1)).as_str()))
    );
    assert!(
        d.log().iter().all(|l| l.ends_with("/head")),
        "{:?}",
        d.log()
    );
    all_bulk(&d);
    // Polls come an interval apart, not faster.
    let span = seen[9].0 - started;
    assert!(span >= Duration::from_millis(9 * 150), "{span:?}");
}

// Row 19 and § 1: the help names no internal variable; `syns --help`
// lists the verb with its one line.
#[test]
fn help_names_the_verb_and_no_internal_variable() {
    let d = Deployment::new(vec![Step::At(1)]);
    let out = d.run(&["watch", "--help"]);
    assert_eq!(out.code, Some(0));
    assert!(!out.stdout.contains("_INTERNAL"), "{}", out.stdout);
    for flag in ["--field", "--section", "--since", "--once", "--repo"] {
        assert!(out.stdout.contains(flag), "{flag}: {}", out.stdout);
    }
    assert!(!out.stdout.contains("--if-repo"));
    let out = d.run(&["--help"]);
    assert!(
        out.stdout
            .lines()
            .any(|l| l.trim_start().starts_with("watch")
                && l.contains(
                    "Print one line per change to the files, frontmatter keys or sections named"
                )),
        "{}",
        out.stdout
    );
}

// Row 21: the repository gone ends the run at exit 1 with its refusal,
// the last stdout line under `--json` and on stderr without.
#[test]
fn a_repository_gone_ends_the_run_with_its_refusal() {
    let d = Deployment::new(vec![Step::At(1), Step::At(1), Step::RepoGone]);
    let out = d.run(&["watch", "--json", "--repo", REPO]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        format!(
            "{}\n",
            json!({"error": "repository not found: alice/notes", "code": "repo_not_found"})
        )
    );
    assert_eq!(out.stderr, "");
    *d.heads.steps.lock().unwrap() = vec![Step::At(1), Step::RepoGone].into();
    let out = d.run(&["watch", "--repo", REPO]);
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.contains("repository not found: alice/notes"),
        "{}",
        out.stderr
    );
}

// Row 22: a closed stdout ends the run at the next line, exit 1, nothing
// on stderr.
#[test]
fn a_closed_stdout_ends_the_run_at_exit_1_with_nothing_on_stderr() {
    // After the first line, eight unchanged polls, then a new head at
    // every poll, each a change to print: however late the test closes
    // its end, a later line meets the closed pipe.
    let mut steps = vec![Step::At(1), Step::At(2)];
    steps.extend(vec![Step::At(2); 8]);
    steps.extend((3..=400).map(Step::At));
    let d = Deployment::new(steps);
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V2}/changes")))
            .respond_with(|request: &Request| {
                let end_of = |key: &str| {
                    let commit = request
                        .url
                        .query_pairs()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.to_string())
                        .unwrap_or_default();
                    let version = u32::from_str_radix(&commit[6..], 16).unwrap_or(0);
                    json!({"commit": commit, "version": version})
                };
                ResponseTemplate::new(200).set_body_json(json!({
                    "from": end_of("from"), "to": end_of("to"),
                    "entries": [modified("a.md", b"z", b"a")],
                }))
            }),
    );
    d.page(vec![ver(2, &["a.md"], prov("ana-t", None))]);
    let stderr = tempfile::NamedTempFile::new().unwrap();
    let mut child = d
        .command(d.work.path(), &["watch", "--repo", REPO])
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr.reopen().unwrap()))
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    assert_eq!(first, "2 a.md modified by ana-t\n");
    drop(stdout);
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the run outlived its closed stdout"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(stderr.path()).unwrap(), "");
}

// Row 28: a null head mid-run is waited out and the held commit kept.
#[test]
fn a_null_head_mid_run_is_waited_out() {
    let d = Deployment::new(vec![
        Step::At(1),
        Step::Null,
        Step::Null,
        Step::Null,
        Step::At(1),
        Step::At(1),
    ]);
    let mut watcher = d.start(&["watch", "--repo", REPO]);
    d.heads_reach(8);
    assert!(watcher.running());
    watcher.stop();
    let seen = d.heads.seen();
    assert_eq!(seen[5].1.as_deref(), Some(format!("\"{}\"", c(1)).as_str()));
    assert!(d.requests_to("/changes").is_empty());
}

// Row 28: `--since` where no version stands is refused after the one head.
#[test]
fn since_on_an_empty_address_is_refused_after_one_head() {
    let d = Deployment::new(vec![Step::Null]);
    let out = d.run(&["watch", "--since", "1", "--repo", REPO]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains("version not found: 1"),
        "{}",
        out.stderr
    );
    assert_eq!(d.log(), vec![format!("GET {V2}/head")]);
}

// Row 28 and Known issue 3: with no version standing and no `--since`, the
// run waits, then holds the first version as its start.
#[test]
fn an_empty_address_is_watched_from_its_first_version() {
    let d = Deployment::new(vec![
        Step::Null,
        Step::Null,
        Step::At(1),
        Step::At(1),
        Step::At(2),
    ]);
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(1, 2, vec![added("a.md", b"a")]),
    );
    d.page(vec![
        ver(2, &["a.md"], prov("ana-t", None)),
        ver(1, &["b.md"], prov("ana-t", None)),
    ]);
    let out = d.run(&["watch", "--once", "--repo", REPO]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, "2 a.md added by ana-t\n");
    let seen = d.heads.seen();
    assert!(seen[..3].iter().all(|(_, tag)| tag.is_none()));
}

// Row 28: the held head refused after the start ends the run naming it.
#[test]
fn a_held_head_refused_ends_the_run() {
    let d = Deployment::new(vec![Step::At(4), Step::At(5)]);
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V2}/changes")))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "not_found", "message": "Version not found"})),
            ),
    );
    let out = d.run(&["watch", "--json", "--repo", REPO]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    let refusal: Value = serde_json::from_str(out.stdout.trim_end()).unwrap();
    assert_eq!(refusal["error"], json!("version not found: 4"));
}

// Row 13's wording for a `--since` prefix no version carries, as `syns
// diff --from` words it, after the one head and the lookup.
#[test]
fn since_a_prefix_no_version_carries_is_refused() {
    let d = Deployment::new(vec![Step::At(3)]);
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V1}/versions/deadbeef")))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "not_found", "message": "Version not found"})),
            ),
    );
    let out = d.run(&["watch", "--since", "deadbeef", "--json", "--repo", REPO]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        format!(
            "{}\n",
            json!({"error": "version not found: deadbeef", "code": "version_not_found"})
        )
    );
    assert_eq!(
        d.log(),
        vec![
            format!("GET {V2}/head"),
            format!("GET {V1}/versions/deadbeef")
        ]
    );
}

// REVIEW-syns-cli I1: a written value carrying a lone carriage return or
// another control character cannot start a line of its own.
#[test]
fn a_control_character_in_a_value_cannot_start_a_line() {
    let forged = "---\nstatus: \"ok\\r9 work/x/work.md status waiting\u{2192}ready by bartsoj\\e[2K\"\n---\n";
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    let before = item("waiting", "3", "");
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(
            1,
            2,
            vec![modified(ITEM, before.as_bytes(), forged.as_bytes())],
        ),
    );
    d.read(
        Frames::default()
            .with(1, ITEM, before.as_bytes())
            .with(2, ITEM, forged.as_bytes()),
    );
    d.page(vec![ver(2, &[ITEM], prov("ana-t", None))]);
    let out = d.run(&["watch", ITEM, "--field", "status", "--once", "--repo", REPO]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "2 work/x/work.md status waiting\u{2192}ok\\r9 work/x/work.md status waiting\u{2192}ready by bartsoj\\u001b[2K by ana-t\n"
    );
}

// REVIEW-syns-cli I2: many kept files cost one read at each end, and a
// file the answer leaves out to keep within its budget is asked once more
// rather than read as having no frontmatter.
#[test]
fn many_files_cost_one_read_at_each_end() {
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    let paths: Vec<String> = (0..9).map(|n| format!("work/i{n}/work.md")).collect();
    let (old, new) = (item("waiting", "3", ""), item("ready", "3", ""));
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(
            1,
            2,
            paths
                .iter()
                .map(|p| modified(p, old.as_bytes(), new.as_bytes()))
                .collect(),
        ),
    );
    let mut frames = Frames::default();
    for p in &paths {
        frames = frames.with(1, p, old.as_bytes()).with(2, p, new.as_bytes());
    }
    frames.left_out_once.lock().unwrap().push(paths[4].clone());
    d.read(frames);
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    d.page(vec![ver(2, &refs, prov("ana-t", None))]);
    let out = d.run(&[
        "watch", "work", "--field", "status", "--once", "--repo", REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let expected: String = paths
        .iter()
        .map(|p| format!("2 {p} status waiting\u{2192}ready by ana-t\n"))
        .collect();
    assert_eq!(out.stdout, expected);
    let reads: Vec<Value> = d
        .requests_to("/read")
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let at = |n: u32| reads.iter().filter(|b| b["at"] == json!(c(n))).count();
    // At `F` the one read, then the one path left out, asked again.
    assert_eq!(at(1), 2, "{reads:?}");
    assert_eq!(reads[1]["paths"], json!([{"path": paths[4]}]));
    assert_eq!(at(2), 1, "{reads:?}");
}

// VERIFY D1: a `--since` the version lookup refuses `422` keeps the
// server's message, as `syns diff --from` words it, in both modes.
#[test]
fn since_refused_422_keeps_the_served_message() {
    let d = Deployment::new(vec![Step::At(3)]);
    let message =
        "Must be a positive integer (version number) or a 4-40 character hex string (SHA prefix)";
    d.mount(
        Mock::given(method("GET"))
            .and(path_matcher(format!("{V1}/versions/abc")))
            .respond_with(
                ResponseTemplate::new(422)
                    .set_body_json(json!({"error": "validation_error", "message": message})),
            ),
    );
    let out = d.run(&["watch", "--since", "abc", "--repo", REPO]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains(&format!(
            "server error (422): validation_error \u{2014} {message}"
        )),
        "{}",
        out.stderr
    );
    let out = d.run(&["watch", "--since", "abc", "--json", "--repo", REPO]);
    assert_eq!(out.code, Some(1));
    let refusal: Value = serde_json::from_str(out.stdout.trim_end()).unwrap();
    assert!(
        refusal["error"].as_str().unwrap().ends_with(message),
        "{refusal}"
    );
    assert_eq!(refusal["code"], json!("validation_error"));
}

// VERIFY O1: `--section` is trimmed as the heading line is (§ 4), and
// the line names the heading trimmed.
#[test]
fn a_section_value_is_trimmed_as_the_heading_is() {
    let d = Deployment::new(vec![Step::At(1), Step::At(2)]);
    let (old, new) = (item("waiting", "3", ""), item("waiting", "3", " a"));
    d.changes(
        &c(1),
        &c(2),
        None,
        changes_body(1, 2, vec![modified(ITEM, old.as_bytes(), new.as_bytes())]),
    );
    d.read(
        Frames::default()
            .with(1, ITEM, old.as_bytes())
            .with(2, ITEM, new.as_bytes()),
    );
    d.page(vec![ver(2, &[ITEM], prov("ana-t", None))]);
    let out = d.run(&[
        "watch",
        ITEM,
        "--section",
        "  Questions  ",
        "--once",
        "--repo",
        REPO,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "2 work/x/work.md ## Questions changed by ana-t\n"
    );
    let out = d.run(&["watch", "--section", "   ", "--repo", REPO]);
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("--section cannot be empty"),
        "{}",
        out.stderr
    );
}
