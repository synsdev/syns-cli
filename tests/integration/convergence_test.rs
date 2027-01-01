//! u256 — a working copy converges with the repository head through one
//! guarded, resumable reconciliation.
//!
//! The tests here drive a fake server of their own rather than wiremock:
//! a stateful repository answering `EP-tree`, `EP-file-read` and
//! `EP-push` the way the head moves under publications, guarding every
//! publication by the parent it names, and able to close a publication's
//! connection unanswered — which no wiremock responder can do.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use serial_test::serial;
use syns_cli::client::{PushRequest, SynsClient};
use syns_cli::commands::pull::cmd_pull;
use syns_cli::commands::push::{PushArgs, cmd_push};
use syns_cli::commands::status::cmd_status;
use syns_cli::commands::sync::{ResolutionAction, cmd_resolution, cmd_sync};
use syns_cli::config::Config;
use syns_cli::errors::CliError;
use syns_cli::output::Output;
use syns_cli::push::collector::{CollectOptions, HELD_BYTES_BUDGET, HeldBytes, collect_files};
use syns_cli::push::converge::{
    ConvergeMode, ROUND_BOUND, SyncOutcome, WorkingCopyState, continue_resolution, converge,
    discard_resolution, working_copy_state,
};
use syns_cli::push::hash::blob_sha1;
use syns_cli::push::reconcile::CollisionKind;
use syns_cli::push::smart::SmartPushOptions;
use syns_cli::push::working_copy::{Outbox, Resolution, WorkingCopy};
use syns_cli::repo::folder::resolve_scoped_or_skip;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::{TestContext, seed_credentials, setup};

const TOKEN: &str = "test-token";

// ---- a raw HTTP/1.1 listener ------------------------------------------

/// One request read off a raw connection: its method, target and body.
struct RawRequest {
    method: String,
    target: String,
    body: Vec<u8>,
    /// Its `Syns-Lane` header, where it carried one (roadmap 271).
    lane: Option<String>,
    /// Whether it carried a credential.
    authorized: bool,
}

/// Reads one HTTP/1.1 request, or `None` where the peer closed first.
async fn read_raw_request(sock: &mut TcpStream) -> Option<RawRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_string();
    let target = request_line.next()?.to_string();
    let headers: Vec<(&str, &str)> = lines.filter_map(|l| l.split_once(':')).collect();
    let lane = headers
        .iter()
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("syns-lane"))
        .map(|(_, v)| v.trim().to_string());
    let authorized = headers
        .iter()
        .any(|(k, _)| k.trim().eq_ignore_ascii_case("authorization"));
    let length = headers
        .iter()
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < length {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(RawRequest {
        method,
        target,
        body,
        lane,
        authorized,
    })
}

/// A listener answering every `EP-tree` read on a kept-alive connection
/// and closing the connection unanswered on every `EP-push`.
async fn spawn_push_dropping_listener() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                while let Some(req) = read_raw_request(&mut sock).await {
                    if req.method == "PUT" {
                        return;
                    }
                    let body = r#"{"entries":[],"commitSha":"1111111111111111111111111111111111111111","truncated":false}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if sock.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn empty_push_request() -> PushRequest {
    PushRequest {
        files: vec![],
        deletions: None,
        message: Some("push".into()),
        author: None,
        parent_sha: None,
        description: None,
        tags: None,
        status: None,
        visibility: None,
        provenance: None,
    }
}

/// A publication closed unanswered after its body left arrives as
/// `SERVER_UNREACHABLE`, on a fresh connection and on a kept-alive one
/// alike, although reqwest reports it as neither a connect nor a timeout
/// failure.
#[tokio::test(flavor = "multi_thread")]
async fn dropped_push_connection_classifies_as_server_unreachable() {
    let uri = spawn_push_dropping_listener().await;

    let bare = reqwest::Client::new()
        .put(format!("{uri}/api/v1/repos/alice/proj/push"))
        .body("{}")
        .send()
        .await
        .expect_err("the listener answers no publication");
    println!(
        "bare reqwest: is_connect={} is_timeout={} is_request={} error={bare:?}",
        bare.is_connect(),
        bare.is_timeout(),
        bare.is_request()
    );

    let fresh = SynsClient::new(&uri).unwrap();
    let fresh_err = fresh
        .push_body(
            "alice/proj",
            "t",
            bytes::Bytes::from(serde_json::to_vec(&empty_push_request()).unwrap()),
        )
        .await
        .expect_err("fresh connection");
    println!("fresh connection: {fresh_err:?}");

    let kept = SynsClient::new(&uri).unwrap();
    kept.get_tree("alice/proj", Some("t"), None, true, None)
        .await
        .expect("the tree read answers");
    let kept_err = kept
        .push_body(
            "alice/proj",
            "t",
            bytes::Bytes::from(serde_json::to_vec(&empty_push_request()).unwrap()),
        )
        .await
        .expect_err("kept-alive connection");
    println!("kept-alive connection: {kept_err:?}");

    assert!(!bare.is_connect() && !bare.is_timeout() && bare.is_request());
    assert!(
        matches!(fresh_err, CliError::ServerUnreachable { .. }),
        "fresh: {fresh_err:?}"
    );
    assert!(
        matches!(kept_err, CliError::ServerUnreachable { .. }),
        "kept-alive: {kept_err:?}"
    );
}

// ---- a stateful fake repository ----------------------------------------

/// One move of the head: each path and its new bytes, `None` removing it.
type HeadMove<'a> = [(&'a str, Option<&'a [u8]>)];

#[derive(Default)]
struct FakeRepo {
    /// Every commit oldest first: its sha and its whole tree, path to bytes.
    commits: Vec<(String, BTreeMap<String, Vec<u8>>)>,
    /// Every request received: method, target and body.
    requests: Vec<(String, String, Vec<u8>)>,
    /// Every request received: method, target and its `Syns-Lane`.
    lanes: Vec<(String, String, Option<String>)>,
    drop_next_push: bool,
    /// Changes laid over the head as a fresh commit before the next
    /// publication is answered, so that publication meets a moved head.
    move_head_before_next_push: Option<Vec<(String, Option<Vec<u8>>)>>,
    /// Issue 242: changes laid over the head as a fresh commit before each
    /// of the next publications in turn, one entry per publication — a
    /// live writer moving the head every time a send goes out.
    head_moves: VecDeque<Vec<(String, Option<Vec<u8>>)>>,
    /// Issue 242 CR H1: a folder file written with these bytes as the next
    /// publication arrives — a local write landing while a send is out.
    write_on_next_push: Option<(PathBuf, Vec<u8>)>,
    /// SPEC u318 Contract Surface, `FakeRepo::rewrite_on_push`: each
    /// publication carrying this path is committed with these bytes there
    /// in place of the ones it sent, its acknowledgment otherwise
    /// unchanged — as the server rewrites a moved shared folder's
    /// identity file.
    rewrite_on_push: Option<(String, Vec<u8>)>,
    /// Refuse every publication as the server refuses a first push over a
    /// content store already holding commits: `CONFLICT` naming no head.
    identity_taken: bool,
    /// A writer rewriting a folder file as a raw read of its path is
    /// answered.
    racing_writer: Option<RacingWriter>,
    /// Issue 270 M2: the next raw read of this path is closed unanswered,
    /// a brief outage the read is resent over.
    drop_next_raw: Option<String>,
    /// Roadmap 277: the next requests of this method whose route ends in
    /// a tail starting with this prefix are refused `503 engine_busy`
    /// with `Retry-After: 1`, this many of them (`D-230`).
    busy: Option<(String, String, usize)>,
    /// Roadmap 277: when each request of `requests` arrived.
    arrived: Vec<std::time::Instant>,
    /// A reader's sync: the role the record answers in place of `owner`,
    /// every publication refused `403 forbidden` while it stands.
    reader_role: Option<Value>,
    /// A reader's sync: every request carrying no credential answered
    /// `404 not_found`, as a private repository answers a stranger.
    private: bool,
    /// The account every credential is read as, no one where none is set.
    account: Option<String>,
}

/// A writer landing in the folder while a run reads the head: each raw
/// read of `path` rewrites `target` to `a\nagent {n}\nc\n`, `n` counting
/// its writes, on the first read alone unless `every` holds.
struct RacingWriter {
    path: String,
    target: PathBuf,
    every: bool,
    writes: usize,
}

/// One answer the fake writes: its status, body, content type, `ETag`
/// and `Retry-After`.
struct Answer {
    status: u16,
    body: Vec<u8>,
    content_type: &'static str,
    etag: Option<String>,
    retry_after: Option<u32>,
}

impl Answer {
    fn json(status: u16, body: String) -> Answer {
        Answer {
            status,
            body: body.into_bytes(),
            content_type: "application/json",
            etag: None,
            retry_after: None,
        }
    }
}

fn error_body(code: &str) -> String {
    json!({"error": code, "message": code}).to_string()
}

/// Text as the server classifies it: valid UTF-8 holding no NUL byte.
fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

fn lossy(tree: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    tree.iter()
        .map(|(p, b)| (p.clone(), String::from_utf8_lossy(b).to_string()))
        .collect()
}

impl FakeRepo {
    fn answer(&mut self, req: &RawRequest) -> Option<Answer> {
        // Roadmap 279: a server answering no v2, as every route here is
        // v1's; the v2 reads it refuses go unrecorded (D-243 §7).
        if req.target.starts_with("/api/v2/") {
            return Some(Answer::json(404, error_body("not_found")));
        }
        self.requests
            .push((req.method.clone(), req.target.clone(), req.body.clone()));
        self.lanes
            .push((req.method.clone(), req.target.clone(), req.lane.clone()));
        self.arrived.push(std::time::Instant::now());
        if self.private && !req.authorized {
            return Some(Answer::json(404, error_body("not_found")));
        }
        if req.target == "/api/auth/get-session" {
            let session = self.account.as_ref().map(|username| {
                json!({"user": {"id": "u", "username": username, "name": "N",
                                "email": "n@example.com", "image": null}})
            });
            return Some(Answer::json(200, json!(session).to_string()));
        }
        let (route, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
        let params: HashMap<String, String> = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), urlencoding::decode(v).unwrap().to_string()))
            .collect();
        let tail = route
            .strip_prefix("/api/v1/repos/")
            .and_then(|rest| rest.splitn(3, '/').nth(2))
            .unwrap_or("");
        if let Some((method, prefix, left)) = self.busy.as_mut()
            && *left > 0
            && *method == req.method
            && tail.starts_with(prefix.as_str())
        {
            *left -= 1;
            let mut answer = Answer::json(503, error_body("engine_busy"));
            answer.retry_after = Some(1);
            return Some(answer);
        }
        match (req.method.as_str(), tail) {
            // SPEC u302 `cmd_pull` 2: the record a retrieval naming its
            // repository reads, marking no shared folder.
            ("GET", "") => Some(self.record(route)),
            ("GET", "tree") => Some(self.tree(params.get("ref"))),
            ("GET", files) if files.starts_with("files/") => {
                let path = urlencoding::decode(&files["files/".len()..])
                    .unwrap()
                    .to_string();
                Some(self.file(&path, params.get("ref")))
            }
            ("GET", raw) if raw.starts_with("raw/") => {
                let path = urlencoding::decode(&raw["raw/".len()..])
                    .unwrap()
                    .to_string();
                if self.drop_next_raw.as_deref() == Some(path.as_str()) {
                    self.drop_next_raw = None;
                    return None;
                }
                if let Some(writer) = self.racing_writer.as_mut()
                    && writer.path == path
                    && (writer.every || writer.writes == 0)
                {
                    writer.writes += 1;
                    std::fs::write(&writer.target, format!("a\nagent {}\nc\n", writer.writes))
                        .unwrap();
                }
                Some(self.raw(&path, params.get("ref")))
            }
            ("PUT", "push") if self.reader_role.is_some() => {
                Some(Answer::json(403, error_body("forbidden")))
            }
            ("PUT", "push") => {
                if let Some((target, bytes)) = self.write_on_next_push.take() {
                    std::fs::write(target, bytes).unwrap();
                }
                if self.drop_next_push {
                    self.drop_next_push = false;
                    return None;
                }
                if let Some(changes) = self
                    .move_head_before_next_push
                    .take()
                    .or_else(|| self.head_moves.pop_front())
                {
                    let mut tree = self
                        .commits
                        .last()
                        .map(|(_, f)| f.clone())
                        .unwrap_or_default();
                    for (path, content) in changes {
                        match content {
                            Some(content) => tree.insert(path, content),
                            None => tree.remove(&path),
                        };
                    }
                    self.add_commit(tree);
                }
                if self.identity_taken {
                    return Some(Answer::json(409, error_body("conflict")));
                }
                Some(self.push(&req.body))
            }
            _ => Some(Answer::json(404, error_body("not_found"))),
        }
    }

    /// The repository's record at `route`, its head the newest commit and
    /// `sharedFolder` false.
    fn record(&self, route: &str) -> Answer {
        let mut pair = route.trim_start_matches("/api/v1/repos/").splitn(2, '/');
        let (owner, name) = (pair.next().unwrap_or(""), pair.next().unwrap_or(""));
        Answer::json(
            200,
            json!({
                "owner": owner, "name": name, "description": null,
                "commitSha": self.commits.last().map(|(sha, _)| sha.clone()),
                "status": "active", "author": null, "tags": [],
                "visibility": "private", "forkedFrom": null, "forkCount": 0,
                "fileCount": 0,
                "role": self.reader_role.clone().unwrap_or_else(|| json!("owner")),
                "sharedFolder": false,
                "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z",
            })
            .to_string(),
        )
    }

    fn find(&self, reference: Option<&String>) -> Option<&(String, BTreeMap<String, Vec<u8>>)> {
        match reference {
            Some(sha) => self.commits.iter().find(|(s, _)| s == sha),
            None => self.commits.last(),
        }
    }

    fn tree(&self, reference: Option<&String>) -> Answer {
        if self.commits.is_empty() {
            return Answer::json(422, error_body("validation_error"));
        }
        let Some((sha, files)) = self.find(reference) else {
            return Answer::json(404, error_body("ref_not_found"));
        };
        let entries: Vec<Value> = files
            .iter()
            .map(|(path, content)| {
                json!({
                    "name": path.rsplit('/').next().unwrap(),
                    "path": path,
                    "type": "file",
                    "size": content.len(),
                    "sha": blob_sha1(content),
                })
            })
            .collect();
        Answer::json(
            200,
            json!({"entries": entries, "commitSha": sha, "truncated": false}).to_string(),
        )
    }

    fn file(&self, path: &str, reference: Option<&String>) -> Answer {
        match self.find(reference).and_then(|(_, files)| files.get(path)) {
            Some(content) => Answer::json(
                200,
                json!({
                    "content": is_text(content).then(|| String::from_utf8_lossy(content).to_string()),
                    "sha": blob_sha1(content),
                    "size": content.len(),
                })
                .to_string(),
            ),
            None => Answer::json(404, error_body("not_found")),
        }
    }

    /// The raw entry: the stored bytes exactly, under an `ETag` of their
    /// blob hash (SPEC u280, `GET /raw/{path}` from u279).
    fn raw(&self, path: &str, reference: Option<&String>) -> Answer {
        match self.find(reference).and_then(|(_, files)| files.get(path)) {
            Some(content) => Answer {
                status: 200,
                body: content.clone(),
                content_type: "application/octet-stream",
                etag: Some(blob_sha1(content)),
                retry_after: None,
            },
            None => Answer::json(404, error_body("not_found")),
        }
    }

    fn push(&mut self, body: &[u8]) -> Answer {
        use base64::Engine as _;
        let body: Value = serde_json::from_slice(body).unwrap();
        let head = self.commits.last().cloned();
        if let Some(parent) = body.get("parentSha").and_then(Value::as_str)
            && head.as_ref().map(|(sha, _)| sha.as_str()) != Some(parent)
        {
            let current = head.as_ref().map(|(sha, _)| sha.as_str()).unwrap_or("");
            return Answer::json(
                409,
                json!({"error": "conflict", "message": "Head mismatch", "currentSha": current})
                    .to_string(),
            );
        }
        let known: HashMap<String, Vec<u8>> = self
            .commits
            .iter()
            .flat_map(|(_, files)| files.values())
            .map(|content| (blob_sha1(content), content.clone()))
            .collect();
        let mut files = head.map(|(_, files)| files).unwrap_or_default();
        // Every hash-only entry whose bytes no commit holds, named in one
        // `missing` map from path to hash, as `EP-push` answers it.
        let missing: serde_json::Map<String, Value> = body["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry.get("content").is_none() && entry.get("contentBase64").is_none())
            .filter(|entry| !known.contains_key(entry["sha"].as_str().unwrap()))
            .map(|entry| {
                (
                    entry["path"].as_str().unwrap().to_string(),
                    entry["sha"].clone(),
                )
            })
            .collect();
        if !missing.is_empty() {
            return Answer::json(
                409,
                json!({"error": "missing_blobs", "message": "some referenced blobs are missing", "missing": missing})
                    .to_string(),
            );
        }
        for entry in body["files"].as_array().unwrap() {
            let path = entry["path"].as_str().unwrap().to_string();
            let text = entry.get("content").and_then(Value::as_str);
            let encoded = entry.get("contentBase64").and_then(Value::as_str);
            assert!(
                text.is_none() || encoded.is_none(),
                "an entry carried both content fields: {entry}"
            );
            match (text, encoded) {
                (Some(content), _) => {
                    files.insert(path, content.as_bytes().to_vec());
                }
                (None, Some(encoded)) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .unwrap();
                    files.insert(path, bytes);
                }
                (None, None) => {
                    files.insert(path, known[entry["sha"].as_str().unwrap()].clone());
                }
            }
        }
        for deletion in body
            .get("deletions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            files.remove(deletion["path"].as_str().unwrap());
        }
        if let Some((path, bytes)) = &self.rewrite_on_push
            && body["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["path"] == path.as_str())
        {
            files.insert(path.clone(), bytes.clone());
        }
        let sha = self.add_commit(files);
        Answer::json(
            200,
            json!({
                "commitSha": sha,
                "version": self.commits.len(),
                "filesChanged": 1,
                "created": self.commits.len() == 1,
            })
            .to_string(),
        )
    }

    fn add_commit(&mut self, files: BTreeMap<String, Vec<u8>>) -> String {
        let sha = blob_sha1(format!("commit {} {files:?}", self.commits.len()).as_bytes());
        self.commits.push((sha.clone(), files));
        sha
    }
}

/// The stateful fake repository, shared with `binary_content_test`.
#[derive(Clone)]
pub(crate) struct Fake {
    pub(crate) uri: String,
    repo: Arc<Mutex<FakeRepo>>,
}

impl Fake {
    pub(crate) async fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let repo = Arc::new(Mutex::new(FakeRepo::default()));
        let shared = repo.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    while let Some(req) = read_raw_request(&mut sock).await {
                        let answer = shared.lock().unwrap().answer(&req);
                        let Some(answer) = answer else {
                            return;
                        };
                        let etag = answer
                            .etag
                            .map(|etag| format!("etag: \"{etag}\"\r\n"))
                            .unwrap_or_default();
                        let retry_after = answer
                            .retry_after
                            .map(|seconds| format!("retry-after: {seconds}\r\n"))
                            .unwrap_or_default();
                        let mut response = format!(
                            "HTTP/1.1 {} FAKE\r\ncontent-type: {}\r\n{etag}{retry_after}content-length: {}\r\n\r\n",
                            answer.status,
                            answer.content_type,
                            answer.body.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(&answer.body);
                        if sock.write_all(&response).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Fake { uri, repo }
    }

    pub(crate) fn client(&self) -> SynsClient {
        SynsClient::new(&self.uri).unwrap()
    }

    /// A commit holding exactly `files`.
    pub(crate) fn commit(&self, files: &[(&str, &str)]) -> String {
        let tree = files
            .iter()
            .map(|(p, c)| (p.to_string(), c.as_bytes().to_vec()))
            .collect();
        self.repo.lock().unwrap().add_commit(tree)
    }

    /// A commit holding exactly `files`, as bytes.
    pub(crate) fn commit_bytes(&self, files: &[(&str, &[u8])]) -> String {
        let tree = files
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_vec()))
            .collect();
        self.repo.lock().unwrap().add_commit(tree)
    }

    /// A commit laying `changes` over the head, `None` removing a path.
    pub(crate) fn commit_changes(&self, changes: &[(&str, Option<&str>)]) -> String {
        let changes: Vec<(&str, Option<&[u8]>)> = changes
            .iter()
            .map(|(p, c)| (*p, c.map(str::as_bytes)))
            .collect();
        self.commit_byte_changes(&changes)
    }

    /// `commit_changes` over bytes.
    pub(crate) fn commit_byte_changes(&self, changes: &[(&str, Option<&[u8]>)]) -> String {
        let mut repo = self.repo.lock().unwrap();
        let mut tree = repo
            .commits
            .last()
            .map(|(_, f)| f.clone())
            .unwrap_or_default();
        for (path, content) in changes {
            match content {
                Some(content) => tree.insert(path.to_string(), content.to_vec()),
                None => tree.remove(*path),
            };
        }
        repo.add_commit(tree)
    }

    pub(crate) fn head(&self) -> (String, BTreeMap<String, String>) {
        let (sha, tree) = self.head_bytes();
        (sha, lossy(&tree))
    }

    pub(crate) fn head_bytes(&self) -> (String, BTreeMap<String, Vec<u8>>) {
        self.repo.lock().unwrap().commits.last().cloned().unwrap()
    }

    pub(crate) fn tree_at(&self, sha: &str) -> BTreeMap<String, String> {
        lossy(&self.tree_bytes_at(sha))
    }

    pub(crate) fn tree_bytes_at(&self, sha: &str) -> BTreeMap<String, Vec<u8>> {
        let repo = self.repo.lock().unwrap();
        repo.commits
            .iter()
            .find(|(s, _)| s == sha)
            .map(|(_, f)| f.clone())
            .unwrap()
    }

    pub(crate) fn push_bodies(&self) -> Vec<Value> {
        self.repo
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(method, _, _)| method == "PUT")
            .map(|(_, _, body)| serde_json::from_slice(body).unwrap())
            .collect()
    }

    /// Every request received so far, its method, target and `Syns-Lane`
    /// (roadmap 271); `clear` empties the record.
    pub(crate) fn lanes(&self, clear: bool) -> Vec<(String, String, Option<String>)> {
        let mut repo = self.repo.lock().unwrap();
        if clear {
            std::mem::take(&mut repo.lanes)
        } else {
            repo.lanes.clone()
        }
    }

    /// Refuse the next `times` requests of `method` whose route tail
    /// starts with `tail` as `503 engine_busy` with `Retry-After: 1`
    /// (roadmap 277, `D-230`).
    pub(crate) fn busy_next(&self, method: &str, tail: &str, times: usize) {
        self.repo.lock().unwrap().busy = Some((method.to_string(), tail.to_string(), times));
    }

    /// Every request received so far, its method, target and when it
    /// arrived (roadmap 277).
    pub(crate) fn arrivals(&self) -> Vec<(String, String, std::time::Instant)> {
        let repo = self.repo.lock().unwrap();
        repo.requests
            .iter()
            .zip(&repo.arrived)
            .map(|((method, target, _), at)| (method.clone(), target.clone(), *at))
            .collect()
    }

    /// Close the next raw read of `path` unanswered (issue 270 M2).
    pub(crate) fn drop_next_raw(&self, path: &str) {
        self.repo.lock().unwrap().drop_next_raw = Some(path.to_string());
    }

    pub(crate) fn drop_next_push(&self) {
        self.repo.lock().unwrap().drop_next_push = true;
    }

    /// Lay `changes` over the head, `None` removing a path, as a fresh
    /// commit just before the next publication is answered.
    pub(crate) fn move_head_before_next_push(&self, changes: &[(&str, Option<&str>)]) {
        self.repo.lock().unwrap().move_head_before_next_push = Some(
            changes
                .iter()
                .map(|(p, c)| (p.to_string(), c.map(|c| c.as_bytes().to_vec())))
                .collect(),
        );
    }

    /// Issue 242: lay each entry of `moves` over the head as a fresh commit
    /// before the next publications in turn, one entry per publication.
    pub(crate) fn move_head_before_pushes(&self, moves: &[&HeadMove]) {
        self.repo.lock().unwrap().head_moves = moves
            .iter()
            .map(|changes| {
                changes
                    .iter()
                    .map(|(p, c)| (p.to_string(), c.map(<[u8]>::to_vec)))
                    .collect()
            })
            .collect();
    }

    /// Issue 242 CR H1: write `bytes` at `target` as the next publication
    /// arrives, before it is answered.
    pub(crate) fn write_on_next_push(&self, target: PathBuf, bytes: &[u8]) {
        self.repo.lock().unwrap().write_on_next_push = Some((target, bytes.to_vec()));
    }

    /// Commit `text` at `path` in place of what each publication carrying
    /// that path sent (SPEC u318 Contract Surface, `FakeRepo::rewrite_on_push`).
    pub(crate) fn rewrite_on_push(&self, path: &str, text: &str) {
        self.repo.lock().unwrap().rewrite_on_push =
            Some((path.to_string(), text.as_bytes().to_vec()));
    }

    /// Answer the record with `role` (`null` or `read`) and refuse every
    /// publication `403 forbidden`; `None` restores the owner.
    pub(crate) fn admit_as(&self, role: Option<Value>) {
        self.repo.lock().unwrap().reader_role = role;
    }

    /// Answer every request carrying no credential `404 not_found`.
    pub(crate) fn make_private(&self) {
        self.repo.lock().unwrap().private = true;
    }

    /// Read every credential as `username`'s.
    pub(crate) fn sign_in(&self, username: &str) {
        self.repo.lock().unwrap().account = Some(username.to_string());
    }

    /// How many times the repository's record (`EP-get-repo`) was read.
    pub(crate) fn record_reads(&self) -> usize {
        self.repo
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(method, target, _)| method == "GET" && target == "/api/v1/repos/alice/proj")
            .count()
    }

    pub(crate) fn take_identity(&self) {
        self.repo.lock().unwrap().identity_taken = true;
    }

    /// Rewrite `target` as each raw read of `path` is answered, on the
    /// first read alone unless `every` holds.
    pub(crate) fn race_raw_reads(&self, path: &str, target: PathBuf, every: bool) {
        self.repo.lock().unwrap().racing_writer = Some(RacingWriter {
            path: path.to_string(),
            target,
            every,
            writes: 0,
        });
    }

    /// How many raw reads of `path` at the commit `at` the fake answered.
    pub(crate) fn raw_reads(&self, path: &str, at: &str) -> usize {
        let route = format!("/raw/{}", urlencoding::encode(path));
        self.repo
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(method, target, _)| {
                let (target_route, query) = target.split_once('?').unwrap_or((target, ""));
                method == "GET"
                    && target_route.ends_with(&route)
                    && query.split('&').any(|kv| kv == format!("ref={at}"))
            })
            .count()
    }
}

// ---- helpers ------------------------------------------------------------

struct Env {
    ctx: TestContext,
    fake: Fake,
    config: Config,
    output: Output,
}

async fn env() -> Env {
    let ctx = setup().await;
    seed_credentials(&ctx, TOKEN, "alice");
    let fake = Fake::start().await;
    let config = Config::new(Some(&fake.uri)).unwrap();
    Env {
        ctx,
        fake,
        config,
        output: Output::new(false),
    }
}

impl Env {
    fn dir(&self) -> PathBuf {
        self.ctx.project_dir.path().to_path_buf()
    }

    fn copy(&self, dir: &Path) -> WorkingCopy {
        WorkingCopy::open(self.config.stores(), "alice", "proj", dir).unwrap()
    }

    fn opts(&self) -> SmartPushOptions {
        opts_at(self.config.cache_dir())
    }
}

fn opts_at(cache_dir: &Path) -> SmartPushOptions {
    SmartPushOptions {
        force: false,
        message: "push".into(),
        author: None,
        parent_sha: None,
        excludes: vec![],
        stores: syns_cli::config::StoreRoots::resolve(Some(cache_dir), cache_dir, cache_dir),
        description: None,
        tags: None,
        status: None,
        visibility: None,
        strict: false,
        allow_empty: false,
        debug: false,
        no_default_excludes: false,
        prefix: None,
        reference: None,
        expected: None,
        provenance: None,
        collected: None,
        held: None,
        json_output: false,
        renders_publication_summary: false,
        folder: None,
        declined_parent: None,
        base_record: None,
    }
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let target = dir.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, content).unwrap();
    }
}

fn read(dir: &Path, path: &str) -> String {
    std::fs::read_to_string(dir.join(path)).unwrap()
}

fn hashes(tree: &BTreeMap<String, String>) -> HashMap<String, String> {
    tree.iter()
        .map(|(p, c)| (p.clone(), blob_sha1(c.as_bytes())))
        .collect()
}

/// Write the tree of commit `sha` into the working copy and record it as
/// the base.
fn checkout(fake: &Fake, copy: &WorkingCopy, sha: &str) {
    let tree = fake.tree_bytes_at(sha);
    for (path, content) in &tree {
        let target = copy.root.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, content).unwrap();
    }
    copy.record_base(
        sha,
        tree.iter()
            .map(|(p, c)| (p.clone(), blob_sha1(c)))
            .collect(),
    )
    .unwrap();
}

fn folder_hashes(dir: &Path) -> BTreeMap<String, String> {
    collect_files(
        dir,
        &[],
        CollectOptions::default(),
        None,
        &HeldBytes::new(HELD_BYTES_BUDGET),
    )
    .unwrap()
    .hashes()
    .into_iter()
    .collect()
}

fn body_content<'a>(body: &'a Value, path: &str) -> Option<&'a str> {
    body["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .and_then(|f| f.get("content"))
        .and_then(Value::as_str)
}

fn expect_resolution(outcome: SyncOutcome) -> Resolution {
    match outcome {
        SyncOutcome::ResolutionRequired(resolution, _) => resolution,
        other => panic!("expected ResolutionRequired, got {other:?}"),
    }
}

fn dummy_resolution(head: &str) -> Resolution {
    Resolution {
        recovery_id: "rec".into(),
        base_commit: None,
        head_commit: head.into(),
        round: 1,
        local_paths: vec![],
        remote_paths: vec![],
        collisions: vec![],
        combined_paths: vec![],
        reviewed_tree: None,
        pending_writes: None,
    }
}

struct CwdGuard(PathBuf);

impl CwdGuard {
    fn enter(dir: &Path) -> Self {
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(dir).expect("set cwd");
        CwdGuard(previous)
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

fn push_args(path: Option<PathBuf>) -> PushArgs {
    PushArgs {
        name: None,
        path,
        message: None,
        force: false,
        exclude: vec![],
        description: None,
        tag: vec![],
        status: None,
        visibility: None,
        if_repo: false,
        strict: false,
        allow_empty: false,
        debug: false,
        no_default_excludes: false,
    }
}

const IDENTITY: &str = "owner: alice\nname: proj\n";

// ---- retrieval ------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_without_local_edits_takes_the_moved_head() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n")]);
    checkout(&e.fake, &copy, &h0);
    let h1 = e.fake.commit(&[("a.md", "a1\n"), ("b.md", "b1\n")]);
    let client = e.fake.client();

    let outcome = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(read(&dir, "a.md"), "a1\n");
    assert_eq!(read(&dir, "b.md"), "b1\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(
        working_copy_state(&client, Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_keeps_local_edits_beside_remote_only_paths() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("local.md", "l0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("local.md", "edited\n")]);
    let h1 = e.fake.commit_changes(&[("remote.md", Some("r1\n"))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(read(&dir, "local.md"), "edited\n");
    assert_eq!(read(&dir, "remote.md"), "r1\n");
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
}

// ---- the root identity file (u263) ----------------------------------------

/// The identity file a head edit declares a check in.
const IDENTITY_WITH_CHECK: &str = "owner: alice\nname: proj\nchecks:\n  - exit 0\n";

/// A retrieval over a folder holding the root identity file unedited takes
/// the head's edit to it, snapshotting the file first.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_takes_a_head_edit_to_an_unedited_identity_file() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[(".syns.yaml", IDENTITY), ("a.md", "a\n")]);
    checkout(&e.fake, &copy, &h0);
    let h1 = e
        .fake
        .commit_changes(&[(".syns.yaml", Some(IDENTITY_WITH_CHECK))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();

    match &outcome {
        SyncOutcome::Synced { written, .. } => {
            assert_eq!(written, &vec![".syns.yaml".to_string()], "{outcome:?}")
        }
        other => panic!("expected Synced, got {other:?}"),
    }
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(
        snapshot_bytes(&copy, &copy.local_snapshot().unwrap(), ".syns.yaml"),
        Some(IDENTITY.as_bytes().to_vec())
    );
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
}

/// A retrieval keeps a locally edited root identity file over a head edit
/// to it, with and without its overwrite option, marking nothing and
/// recording the head as the base.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_keeps_an_edited_identity_file_over_a_head_edit() {
    let e = env().await;
    let edited = "owner: alice\nname: proj\nchecks:\n  - make local\n";
    for overwrite in [false, true] {
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let copy = e.copy(folder.path());
        let h0 = fake.commit(&[(".syns.yaml", IDENTITY), ("a.md", "a\n")]);
        checkout(&fake, &copy, &h0);
        write_files(folder.path(), &[(".syns.yaml", edited)]);
        let h1 = fake.commit_changes(&[(".syns.yaml", Some(IDENTITY_WITH_CHECK))]);

        let outcome = converge(
            &fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite },
            e.opts(),
        )
        .await
        .unwrap();

        assert!(
            matches!(outcome, SyncOutcome::Synced { .. }),
            "overwrite {overwrite}: {outcome:?}"
        );
        assert!(
            copy.resolution().unwrap().is_none(),
            "overwrite {overwrite}"
        );
        let kept = read(folder.path(), ".syns.yaml");
        assert_eq!(kept, edited, "overwrite {overwrite}");
        assert!(!kept.contains("<<<<<<<"), "overwrite {overwrite}");
        assert_eq!(
            copy.base().unwrap().commit_sha(),
            Some(h1.as_str()),
            "overwrite {overwrite}"
        );
    }
}

/// A retrieval keeps the root identity file a moved head removed, with and
/// without its overwrite option.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_keeps_the_identity_file_a_moved_head_removed() {
    let e = env().await;
    for overwrite in [false, true] {
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let copy = e.copy(folder.path());
        let h0 = fake.commit(&[(".syns.yaml", IDENTITY), ("a.md", "a\n")]);
        checkout(&fake, &copy, &h0);
        let h1 = fake.commit(&[("a.md", "a\n")]);

        let outcome = converge(
            &fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite },
            e.opts(),
        )
        .await
        .unwrap();

        match &outcome {
            SyncOutcome::Synced { removed, .. } => {
                assert!(removed.is_empty(), "overwrite {overwrite}: {outcome:?}")
            }
            other => panic!("overwrite {overwrite}: expected Synced, got {other:?}"),
        }
        assert_eq!(
            read(folder.path(), ".syns.yaml"),
            IDENTITY,
            "overwrite {overwrite}"
        );
        assert_eq!(
            copy.base().unwrap().commit_sha(),
            Some(h1.as_str()),
            "overwrite {overwrite}"
        );
    }
}

/// A retrieval finishing a preparation a killed run left half-written
/// decides the root identity hold from its own collection, keeping a
/// locally edited identity file over a head edit to it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_half_written_retrieval_keeps_an_edited_identity_file() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let edited = "owner: alice\nname: proj\nchecks:\n  - make local\n";
    let h0 = e.fake.commit(&[(".syns.yaml", IDENTITY), ("a.md", "a0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[(".syns.yaml", edited)]);
    let h1 = e.fake.commit_changes(&[
        (".syns.yaml", Some(IDENTITY_WITH_CHECK)),
        ("a.md", Some("a1\n")),
    ]);
    let mut half_written = dummy_resolution(&h1);
    half_written.base_commit = Some(h0);
    half_written.pending_writes = Some(BTreeMap::from([(
        "a.md".to_string(),
        Some(blob_sha1(b"a1\n")),
    )]));
    copy.write_resolution(&half_written).unwrap();

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();

    let resolution = expect_resolution(outcome);
    let kept = read(&dir, ".syns.yaml");
    assert_eq!(kept, edited);
    assert!(!kept.contains("<<<<<<<"));
    assert!(
        resolution.collisions.iter().all(|(p, _)| p != ".syns.yaml"),
        "{:?}",
        resolution.collisions
    );
    assert_eq!(read(&dir, "a.md"), "a1\n");
}

/// A publication carries a locally edited root identity file as it carries
/// every other path.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn publication_carries_an_edited_identity_file() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[(".syns.yaml", IDENTITY), ("a.md", "a\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[(".syns.yaml", IDENTITY_WITH_CHECK)]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(
        body_content(&bodies[0], ".syns.yaml"),
        Some(IDENTITY_WITH_CHECK)
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_with_lost_base_prepares_every_differing_path() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    e.fake
        .commit(&[("a.md", "remote a\n"), ("same.md", "same\n")]);
    write_files(&dir, &[("a.md", "local a\n"), ("same.md", "same\n")]);

    let resolution = expect_resolution(
        converge(
            &e.fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            e.opts(),
        )
        .await
        .unwrap(),
    );

    assert_eq!(
        resolution.collisions,
        vec![("a.md".to_string(), CollisionKind::AddAdd)]
    );
    assert!(!resolution.collisions.iter().any(|(p, _)| p == "same.md"));
    assert!(read(&dir, "a.md").lines().any(|l| l == "<<<<<<< local"));
    let snapshot = copy.local_snapshot().unwrap();
    assert_eq!(
        copy.content_bytes(&snapshot["a.md"].clone().unwrap())
            .unwrap(),
        b"local a\n".to_vec()
    );
}

// SPEC u304 Open Questions, Q-01, its recommended option: a base laid
// with a path its kept commit does not hold at that hash — absent there,
// as a placed path, or held at other bytes, as a turned-on identity file —
// meeting a collision both sides modified reads as added on both sides,
// put to the person with both contents, the convergence going on.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_collision_on_a_base_path_its_commit_does_not_hold_reads_as_both_added() {
    let at_base: [&[(&str, &str)]; 2] =
        [&[("k.md", "k\n")], &[("k.md", "k\n"), ("x.md", "old x\n")]];
    for files in at_base {
        let e = env().await;
        let dir = e.dir();
        let copy = e.copy(&dir);
        let base = e.fake.commit(files);
        checkout(&e.fake, &copy, &base);
        let laid = HashMap::from([("x.md".to_string(), blob_sha1(b"laid x\n"))]);
        assert!(copy.lay_files(&laid, None, "unused").unwrap());
        write_files(&dir, &[("x.md", "local x\n")]);
        e.fake.commit_changes(&[("x.md", Some("remote x\n"))]);

        let resolution = expect_resolution(
            converge(
                &e.fake.client(),
                Some(TOKEN),
                &copy,
                ConvergeMode::Retrieve { overwrite: false },
                e.opts(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(
            resolution.collisions,
            vec![("x.md".to_string(), CollisionKind::AddAdd)],
            "{files:?}"
        );
        assert!(
            read(&dir, "x.md").lines().any(|l| l == "<<<<<<< local"),
            "{files:?}"
        );
    }
}

// CR1-2, CR2-1: where the base read meets a path its commit does not
// hold, a path beside it that commit does hold keeps its base contents,
// stands as modified on both sides, and merges its two sides' changes to
// different lines against that base.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_held_base_path_beside_an_unheld_one_keeps_its_base() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let base = e.fake.commit(&[("k.md", "1\n2\n3\n")]);
    checkout(&e.fake, &copy, &base);
    let laid = HashMap::from([("x.md".to_string(), blob_sha1(b"laid x\n"))]);
    assert!(copy.lay_files(&laid, None, "unused").unwrap());
    write_files(&dir, &[("x.md", "local x\n"), ("k.md", "L\n2\n3\n")]);
    e.fake
        .commit_changes(&[("x.md", Some("remote x\n")), ("k.md", Some("1\n2\nR\n"))]);

    let resolution = expect_resolution(
        converge(
            &e.fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            e.opts(),
        )
        .await
        .unwrap(),
    );

    assert_eq!(
        resolution.collisions,
        vec![
            ("k.md".to_string(), CollisionKind::ModifyModify),
            ("x.md".to_string(), CollisionKind::AddAdd),
        ]
    );
    assert_eq!(read(&dir, "k.md"), "L\n2\nR\n");
}

/// A tree before and after a head swaps a file and a folder of one name.
type Swap = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [(&'static str, &'static str)],
);

const SWAPS: [Swap; 2] = [
    (
        "a file replaced by a folder",
        &[("d", "file\n"), ("k.md", "k\n")],
        &[("d/x.md", "x\n"), ("k.md", "k\n")],
    ),
    (
        "a folder replaced by a file",
        &[("d/x.md", "x\n"), ("d/sub/y.md", "y\n"), ("k.md", "k\n")],
        &[("d", "file\n"), ("k.md", "k\n")],
    ),
];

/// A head replacing a file with a folder of the same name, or a folder with
/// a file, is taken by a retrieval with and without its overwrite option.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_takes_a_head_swapping_a_file_and_a_folder() {
    let e = env().await;
    for (label, before, after) in SWAPS {
        for overwrite in [false, true] {
            let fake = Fake::start().await;
            let folder = tempfile::tempdir().unwrap();
            let copy = e.copy(folder.path());
            let h0 = fake.commit(before);
            checkout(&fake, &copy, &h0);
            let h1 = fake.commit(after);

            let outcome = converge(
                &fake.client(),
                Some(TOKEN),
                &copy,
                ConvergeMode::Retrieve { overwrite },
                e.opts(),
            )
            .await;

            assert!(
                matches!(outcome, Ok(SyncOutcome::Synced { .. })),
                "{label}, overwrite {overwrite}: {outcome:?}"
            );
            let expected: BTreeMap<String, String> =
                hashes(&fake.tree_at(&h1)).into_iter().collect();
            assert_eq!(
                folder_hashes(folder.path()),
                expected,
                "{label}, overwrite {overwrite}"
            );
            assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
        }
    }
}

/// A discard after a candidate swapped a file and a folder puts each back as
/// it stood before the resolution.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn discard_restores_a_file_and_a_folder_a_candidate_swapped() {
    let e = env().await;
    for (label, before, after) in SWAPS {
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let copy = e.copy(folder.path());
        let mut h0_tree = before.to_vec();
        h0_tree.push(("a.md", "a\nb\nc\n"));
        let h0 = fake.commit(&h0_tree);
        checkout(&fake, &copy, &h0);
        write_files(folder.path(), &[("a.md", "a\nL\nc\n")]);
        let prior = folder_hashes(folder.path());
        let mut h1_tree = after.to_vec();
        h1_tree.push(("a.md", "a\nR\nc\n"));
        fake.commit(&h1_tree);

        let prepared = converge(
            &fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            e.opts(),
        )
        .await;
        assert!(
            matches!(prepared, Ok(SyncOutcome::ResolutionRequired(_, _))),
            "{label}: {prepared:?}"
        );

        let discarded = discard_resolution(&copy);

        assert!(discarded.is_ok(), "{label}: {discarded:?}");
        assert_eq!(folder_hashes(folder.path()), prior, "{label}");
        assert!(copy.resolution().unwrap().is_none(), "{label}");
    }
}

/// CR4-1 and V5-08: a discard after a head replaced a folder holding local
/// work with a file puts the folder back and clears the resolution, even
/// where the resolver took the repository's file in the folder's place.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn discard_restores_a_folder_a_head_replaced_with_a_file_over_local_work() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("d/x.md", "x\n"), ("k.md", "k\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("d/new.md", "new\n")]);
    e.fake.commit(&[("d", "file\n"), ("k.md", "k\n")]);

    let prepared = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await;
    assert!(
        matches!(prepared, Ok(SyncOutcome::ResolutionRequired(_, _))),
        "{prepared:?}"
    );
    std::fs::remove_dir_all(dir.join("d")).unwrap();
    write_files(&dir, &[("d", "file\n")]);

    let discarded = discard_resolution(&copy);

    assert!(discarded.is_ok(), "{discarded:?}");
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(read(&dir, "d/x.md"), "x\n");
    assert_eq!(read(&dir, "d/new.md"), "new\n");
}

/// Local work standing inside the folder `d` a head replaces with a file:
/// its label, the files written by hand, and the tree a continue publishes.
type FolderWork = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [(&'static str, &'static str)],
);

const FOLDER_WORK: [FolderWork; 2] = [
    (
        "a file added inside the folder",
        &[("d/new.md", "new\n")],
        &[("d/new.md", "new\n"), ("k.md", "k\n")],
    ),
    (
        "a file edited inside the folder",
        &[("d/x.md", "x edited\n")],
        &[("d/x.md", "x edited\n"), ("k.md", "k\n")],
    ),
];

fn snapshot_bytes(
    copy: &WorkingCopy,
    snapshot: &syns_cli::push::working_copy::Snapshot,
    path: &str,
) -> Option<Vec<u8>> {
    snapshot
        .get(path)
        .cloned()
        .flatten()
        .map(|c| copy.content_bytes(&c).unwrap())
}

fn names_collision(resolution: &Resolution, path: &str, kind: &str) -> bool {
    json!(resolution.collisions)
        .as_array()
        .unwrap()
        .contains(&json!([path, kind]))
}

/// V5-08: a sync or a retrieval meeting a head that replaces a folder with a
/// file while local work stands inside it prepares a resolution — the folder
/// kept, the repository's file held in the remote snapshot — which status
/// agrees with, a re-run answers again, and a continue publishes.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_replacing_a_folder_holding_local_work_with_a_file_prepares_a_resolution() {
    let e = env().await;
    for (work_label, work, published) in FOLDER_WORK {
        for mode in [
            ConvergeMode::Publish,
            ConvergeMode::Retrieve { overwrite: false },
        ] {
            let label = format!("{work_label}, {mode:?}");
            let fake = Fake::start().await;
            let folder = tempfile::tempdir().unwrap();
            let dir = folder.path();
            let copy = e.copy(dir);
            let client = fake.client();
            let h0 = fake.commit(&[("d/x.md", "x\n"), ("k.md", "k\n")]);
            checkout(&fake, &copy, &h0);
            write_files(dir, work);
            fake.commit(&[("d", "file\n"), ("k.md", "k\n")]);

            let prepared = converge(&client, Some(TOKEN), &copy, mode, e.opts()).await;

            let resolution = match prepared {
                Ok(SyncOutcome::ResolutionRequired(resolution, _)) => resolution,
                other => panic!("{label}: expected ResolutionRequired, got {other:?}"),
            };
            assert!(
                names_collision(&resolution, "d", "folder_file"),
                "{label}: {:?}",
                resolution.collisions
            );
            assert!(dir.join("d").is_dir(), "{label}");
            let local = copy.local_snapshot().unwrap();
            for (path, content) in work {
                assert_eq!(read(dir, path), *content, "{label}");
                assert_eq!(
                    snapshot_bytes(&copy, &local, path),
                    Some(content.as_bytes().to_vec()),
                    "{label}"
                );
            }
            assert_eq!(local.get("d"), Some(&None), "{label}");
            assert_eq!(
                snapshot_bytes(&copy, &copy.remote_snapshot().unwrap(), "d"),
                Some(b"file\n".to_vec()),
                "{label}"
            );
            assert!(fake.push_bodies().is_empty(), "{label}");
            assert_eq!(
                working_copy_state(&client, Some(TOKEN), &copy)
                    .await
                    .unwrap(),
                WorkingCopyState::ResolutionRequired,
                "{label}"
            );

            let again = converge(&client, Some(TOKEN), &copy, mode, e.opts()).await;
            match again {
                Ok(SyncOutcome::ResolutionRequired(rerun, _)) => {
                    assert_eq!(rerun.recovery_id, resolution.recovery_id, "{label}")
                }
                other => panic!("{label}: expected ResolutionRequired again, got {other:?}"),
            }

            let continued = continue_resolution(&client, TOKEN, &copy, e.opts()).await;

            assert!(
                matches!(
                    continued,
                    Ok(SyncOutcome::Synced {
                        published: Some(_),
                        ..
                    })
                ),
                "{label}: {continued:?}"
            );
            let expected: BTreeMap<String, String> = published
                .iter()
                .map(|(path, content)| (path.to_string(), content.to_string()))
                .collect();
            assert_eq!(fake.head().1, expected, "{label}");
            assert_eq!(
                working_copy_state(&client, Some(TOKEN), &copy)
                    .await
                    .unwrap(),
                WorkingCopyState::Converged,
                "{label}"
            );
        }
    }
}

/// A head swapping a folder and a file of one name over local work: its
/// label, the tree before, the files written by hand, the tree after, and
/// the collision kind the resolution document names.
type SwapOverWork = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [(&'static str, &'static str)],
    &'static [(&'static str, &'static str)],
    &'static str,
);

const SWAPS_OVER_WORK: [SwapOverWork; 4] = [
    (
        "a file added inside the folder",
        &[("d/x.md", "x\n"), ("k.md", "k\n")],
        &[("d/new.md", "new\n")],
        &[("d", "file\n"), ("k.md", "k\n")],
        "folder_file",
    ),
    (
        "a file edited inside the folder",
        &[("d/x.md", "x\n"), ("k.md", "k\n")],
        &[("d/x.md", "x edited\n")],
        &[("d", "file\n"), ("k.md", "k\n")],
        "folder_file",
    ),
    (
        "the file edited",
        &[("d", "file\n"), ("k.md", "k\n")],
        &[("d", "file edited\n")],
        &[("d/x.md", "x\n"), ("k.md", "k\n")],
        "file_folder",
    ),
    (
        "a file added where the head adds a folder",
        &[("k.md", "k\n")],
        &[("d", "mine\n")],
        &[("d/x.md", "x\n"), ("k.md", "k\n")],
        "file_folder",
    ),
];

/// V5-08 through the commands: `syns sync` and `syns pull` answer resolution
/// required, exit 4, over local work a head swapped between a folder and a
/// file, naming the collision kind and where the repository's side is held.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_and_pull_answer_resolution_required_over_local_work_a_head_swapped_between_folder_and_file()
 {
    let e = env().await;
    for (work_label, before, work, after, kind) in SWAPS_OVER_WORK {
        for command in ["sync", "pull"] {
            let label = format!("{work_label}, {command}");
            let fake = Fake::start().await;
            let config = Config::new(Some(&fake.uri)).unwrap();
            let folder = tempfile::tempdir().unwrap();
            let dir = std::fs::canonicalize(folder.path()).unwrap();
            let copy = e.copy(&dir);
            let with_identity = |tree: &[(&'static str, &'static str)]| {
                let mut tree = tree.to_vec();
                tree.push((".syns.yaml", IDENTITY));
                tree
            };
            let h0 = fake.commit(&with_identity(before));
            checkout(&fake, &copy, &h0);
            write_files(&dir, work);
            fake.commit(&with_identity(after));

            let refused = match command {
                "sync" => {
                    let _cwd = CwdGuard::enter(&dir);
                    cmd_sync(&config, &e.output, false).await
                }
                _ => {
                    cmd_pull(
                        &config,
                        &e.output,
                        Some(("alice".into(), "proj".into())),
                        Some(dir.display().to_string()),
                        None,
                        false,
                        false,
                        None,
                    )
                    .await
                }
            };

            let document = match refused {
                Err(CliError::SyncRefusal {
                    document, exit: 4, ..
                }) => document,
                other => panic!("{label}: expected exit 4, got {other:?}"),
            };
            assert!(
                document["resolution"]["collisions"]
                    .as_array()
                    .unwrap()
                    .contains(&json!({"path": "d", "kind": kind})),
                "{label}: {document}"
            );
            assert!(
                document["instruction"]
                    .as_str()
                    .unwrap()
                    .contains("remote snapshot"),
                "{label}: {document}"
            );
            for (path, content) in work {
                assert_eq!(read(&dir, path), *content, "{label}");
            }
            assert!(fake.push_bodies().is_empty(), "{label}");
            assert_eq!(
                working_copy_state(&fake.client(), Some(TOKEN), &copy)
                    .await
                    .unwrap(),
                WorkingCopyState::ResolutionRequired,
                "{label}"
            );
        }
    }
}

/// The mirror of V5-08: a head replacing a file with a folder while local
/// work stands at that file prepares a resolution — the file kept, the
/// repository's files under the folder held in the remote snapshot.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_replacing_a_file_holding_local_work_with_a_folder_prepares_a_resolution() {
    let e = env().await;
    type FileWork = (
        &'static str,
        &'static [(&'static str, &'static str)],
        &'static str,
    );
    let cases: [FileWork; 2] = [
        (
            "the file edited",
            &[("d", "file\n"), ("k.md", "k\n")],
            "file edited\n",
        ),
        ("a file added", &[("k.md", "k\n")], "mine\n"),
    ];
    for (label, before, local) in cases {
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let copy = e.copy(dir);
        let client = fake.client();
        let h0 = fake.commit(before);
        checkout(&fake, &copy, &h0);
        write_files(dir, &[("d", local)]);
        fake.commit(&[("d/x.md", "x\n"), ("k.md", "k\n")]);

        let prepared = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts()).await;

        let resolution = match prepared {
            Ok(SyncOutcome::ResolutionRequired(resolution, _)) => resolution,
            other => panic!("{label}: expected ResolutionRequired, got {other:?}"),
        };
        assert!(
            names_collision(&resolution, "d", "file_folder"),
            "{label}: {:?}",
            resolution.collisions
        );
        assert_eq!(read(dir, "d"), local, "{label}");
        assert_eq!(
            snapshot_bytes(&copy, &copy.remote_snapshot().unwrap(), "d/x.md"),
            Some(b"x\n".to_vec()),
            "{label}"
        );

        let continued = continue_resolution(&client, TOKEN, &copy, e.opts()).await;

        assert!(
            matches!(
                continued,
                Ok(SyncOutcome::Synced {
                    published: Some(_),
                    ..
                })
            ),
            "{label}: {continued:?}"
        );
        let expected = BTreeMap::from([
            ("d".to_string(), local.to_string()),
            ("k.md".to_string(), "k\n".to_string()),
        ]);
        assert_eq!(fake.head().1, expected, "{label}");
    }
}

/// A discard after a head replaced a file holding local work with a folder
/// puts the file back, even where the resolver took the repository's folder.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn discard_restores_a_file_a_head_replaced_with_a_folder_over_local_work() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("d", "file\n"), ("k.md", "k\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("d", "file edited\n")]);
    e.fake.commit(&[("d/x.md", "x\n"), ("k.md", "k\n")]);
    let prepared = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await;
    assert!(
        matches!(prepared, Ok(SyncOutcome::ResolutionRequired(_, _))),
        "{prepared:?}"
    );
    std::fs::remove_file(dir.join("d")).unwrap();
    write_files(&dir, &[("d/x.md", "x\n")]);

    let discarded = discard_resolution(&copy);

    assert!(discarded.is_ok(), "{discarded:?}");
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(read(&dir, "d"), "file edited\n");
}

/// A head file takes the place of a folder holding folders alone — files
/// both sides deleted leaving them empty — rather than failing its write.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_file_takes_the_place_of_a_folder_holding_only_empty_folders() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("d/x.md", "x\n"), ("d/sub/y.md", "y\n"), ("k.md", "k\n")]);
    checkout(&e.fake, &copy, &h0);
    std::fs::remove_file(dir.join("d/x.md")).unwrap();
    std::fs::remove_file(dir.join("d/sub/y.md")).unwrap();
    let h1 = e.fake.commit(&[("d", "file\n"), ("k.md", "k\n")]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await;

    assert!(
        matches!(outcome, Ok(SyncOutcome::Synced { .. })),
        "{outcome:?}"
    );
    assert_eq!(read(&dir, "d"), "file\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
}

/// CR5-1: files the collection leaves out, alone inside a folder a head
/// replaces with a file, withhold no head file — nothing publishes, no
/// resolution stands, and those files keep their bytes.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_file_over_a_folder_holding_only_excluded_files_publishes_nothing() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("d/x.md", "x\n"), ("k.md", "k\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("d/node_modules/p.js", "p\n")]);
    e.fake.commit(&[("d", "file\n"), ("k.md", "k\n")]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await;

    // SPEC u280: the left-out refusal names what the folder still holds.
    match &outcome {
        Err(CliError::LeftOut { path, entries }) => {
            assert_eq!(path, "d");
            assert_eq!(entries, &vec!["d/node_modules/".to_string()]);
        }
        other => panic!("expected the left-out refusal, got {other:?}"),
    }
    assert!(copy.resolution().unwrap().is_none());
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(read(&dir, "d/node_modules/p.js"), "p\n");
}

/// CR5-2: a round a guard refusal recomputes over a newer head replacing a
/// folder holding local work with a file names that folder's collision, and
/// holds its work in the local snapshot, so a discard after the resolver
/// took the repository's file puts the work back.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_recomputed_round_snapshots_folder_work_a_newer_head_replaced_with_a_file() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let h0 = e
        .fake
        .commit(&[("a.md", "a\nb\nc\n"), ("d/x.md", "x\n"), ("z.md", "z\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a\nL\nc\n"), ("d/x.md", "x edited\n")]);
    e.fake.commit_changes(&[("a.md", Some("a\nR\nc\n"))]);
    expect_resolution(
        converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap(),
    );
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    e.fake
        .commit_changes(&[("d/x.md", None), ("d", Some("file\n"))]);

    let recomputed = expect_resolution(
        continue_resolution(&client, TOKEN, &copy, e.opts())
            .await
            .unwrap(),
    );

    assert!(
        recomputed
            .collisions
            .contains(&("d".to_string(), CollisionKind::FolderFile)),
        "{:?}",
        recomputed.collisions
    );
    assert!(
        recomputed.combined_paths.contains(&"d".to_string()),
        "{:?}",
        recomputed.combined_paths
    );
    std::fs::remove_dir_all(dir.join("d")).unwrap();
    write_files(&dir, &[("d", "file\n")]);
    discard_resolution(&copy).unwrap();
    assert_eq!(read(&dir, "d/x.md"), "x edited\n");
}

/// A head adding a file where an earlier convergence left an emptied folder
/// takes that folder's place.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_writes_a_file_where_an_earlier_run_left_an_empty_folder() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let retrieval = ConvergeMode::Retrieve { overwrite: false };
    let h0 = e.fake.commit(&[("d/x.md", "x\n"), ("k.md", "k\n")]);
    checkout(&e.fake, &copy, &h0);
    e.fake.commit_changes(&[("d/x.md", None)]);
    let emptied = converge(&client, Some(TOKEN), &copy, retrieval, e.opts()).await;
    assert!(
        matches!(emptied, Ok(SyncOutcome::Synced { .. })),
        "{emptied:?}"
    );
    assert!(dir.join("d").is_dir());
    let h2 = e.fake.commit_changes(&[("d", Some("file\n"))]);

    let outcome = converge(&client, Some(TOKEN), &copy, retrieval, e.opts()).await;

    assert!(
        matches!(outcome, Ok(SyncOutcome::Synced { .. })),
        "{outcome:?}"
    );
    assert_eq!(read(&dir, "d"), "file\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h2.as_str()));
}

// ---- publication ------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn publication_past_a_moved_head_requires_resolution_for_every_change_shape() {
    let e = env().await;
    type Shape = (
        &'static str,
        &'static [(&'static str, &'static str)],
        fn(&Path),
        &'static [(&'static str, &'static str)],
    );
    let shapes: [Shape; 5] = [
        (
            "modify/modify",
            &[("x.md", "0\n")],
            |d| write_files(d, &[("x.md", "L\n")]),
            &[("x.md", "R\n")],
        ),
        (
            "add/add",
            &[("k.md", "k\n")],
            |d| write_files(d, &[("n.md", "L\n")]),
            &[("k.md", "k\n"), ("n.md", "R\n")],
        ),
        (
            "modify/delete",
            &[("x.md", "0\n"), ("k.md", "k\n")],
            |d| write_files(d, &[("x.md", "L\n")]),
            &[("k.md", "k\n")],
        ),
        (
            "delete/modify",
            &[("x.md", "0\n"), ("k.md", "k\n")],
            |d| std::fs::remove_file(d.join("x.md")).unwrap(),
            &[("x.md", "R\n"), ("k.md", "k\n")],
        ),
        (
            "disjoint",
            &[("x.md", "0\n"), ("y.md", "0\n")],
            |d| write_files(d, &[("x.md", "L\n")]),
            &[("x.md", "0\n"), ("y.md", "R\n")],
        ),
    ];

    for (label, h0_tree, edit, h1_tree) in shapes {
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let copy = e.copy(folder.path());
        let h0 = fake.commit(h0_tree);
        checkout(&fake, &copy, &h0);
        edit(folder.path());
        let h1 = fake.commit(h1_tree);

        let outcome = converge(
            &fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Publish,
            e.opts(),
        )
        .await
        .unwrap();

        let resolution = match outcome {
            SyncOutcome::ResolutionRequired(r, _) => r,
            other => panic!("{label}: expected ResolutionRequired, got {other:?}"),
        };
        assert_eq!(
            resolution.base_commit.as_deref(),
            Some(h0.as_str()),
            "{label}"
        );
        assert_eq!(resolution.head_commit, h1, "{label}");
        assert!(
            fake.push_bodies().is_empty(),
            "{label}: a publication was sent"
        );
    }
}

/// A resolution on H1 over one collision, `a.md` edited on both sides.
async fn collided(e: &Env, dir: &Path, copy: &WorkingCopy) -> (String, Resolution) {
    let h0 = e.fake.commit(&[("a.md", "a\nb\nc\n"), ("z.md", "z0\n")]);
    checkout(&e.fake, copy, &h0);
    write_files(dir, &[("a.md", "a\nL\nc\n")]);
    let h1 = e.fake.commit_changes(&[("a.md", Some("a\nR\nc\n"))]);
    let resolution = expect_resolution(
        converge(
            &e.fake.client(),
            Some(TOKEN),
            copy,
            ConvergeMode::Publish,
            e.opts(),
        )
        .await
        .unwrap(),
    );
    (h1, resolution)
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn continued_resolution_publishes_the_reviewed_folder() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (h1, _resolution) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let returned = match outcome {
        SyncOutcome::Synced {
            published: Some((response, _, _)),
            ..
        } => response.commit_sha,
        other => panic!("expected a publication, got {other:?}"),
    };
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["parentSha"], h1.as_str());
    assert!(bodies[0].get("author").is_none(), "{}", bodies[0]);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(returned.as_str()));
    assert_eq!(e.fake.head().1["a.md"], "a\nL and R\nc\n");
    assert!(copy.resolution().unwrap().is_none());
    assert!(copy.outbox().unwrap().is_none());
    assert!(!copy.local_snapshot_path().exists());
    assert!(!copy.remote_snapshot_path().exists());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn marker_in_a_collision_path_blocks_publication() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    collided(&e, &dir, &copy).await;
    assert!(read(&dir, "a.md").contains("<<<<<<< local"));

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    expect_resolution(outcome);
    assert!(e.fake.push_bodies().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn publication_carries_every_writer_edit_in_the_folder() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n"), ("b.md", "b0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a1\n")]);
    let other_writer = dir.clone();
    std::thread::spawn(move || write_files(&other_writer, &[("b.md", "b1\n")]))
        .join()
        .unwrap();

    let first = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();
    let h1 = match first {
        SyncOutcome::Synced {
            published: Some((response, _, _)),
            ..
        } => response.commit_sha,
        other => panic!("expected a publication, got {other:?}"),
    };
    write_files(&dir, &[("c.md", "c1\n")]);
    converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(body_content(&bodies[0], "a.md"), Some("a1\n"));
    assert_eq!(body_content(&bodies[0], "b.md"), Some("b1\n"));
    assert_eq!(bodies[0]["parentSha"], h0.as_str());
    assert_eq!(body_content(&bodies[1], "c.md"), Some("c1\n"));
    assert_eq!(body_content(&bodies[1], "a.md"), None);
    assert_eq!(body_content(&bodies[1], "b.md"), None);
    assert_eq!(bodies[1]["parentSha"], h1.as_str());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn publication_without_local_changes_takes_the_moved_head() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n")]);
    checkout(&e.fake, &copy, &h0);
    e.fake.commit_changes(&[("b.md", Some("b1\n"))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(read(&dir, "b.md"), "b1\n");
    assert!(copy.resolution().unwrap().is_none());
    assert!(e.fake.push_bodies().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn bare_push_past_a_moved_head_converges_hand_edits() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[(".syns.yaml", IDENTITY), ("x.md", "x0\n"), ("y.md", "y0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("y.md", "y by hand\n")]);
    e.fake.commit_changes(&[("x.md", Some("x1\n"))]);

    let refused = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_push(&e.config, &e.output, &push_args(None)).await
    };
    assert!(
        matches!(refused, Err(CliError::SyncRefusal { exit: 4, .. })),
        "{refused:?}"
    );
    assert!(e.fake.push_bodies().is_empty());

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let (_, published) = e.fake.head();
    assert_eq!(published["x.md"], "x1\n");
    assert_eq!(published["y.md"], "y by hand\n");
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn first_push_refused_as_a_taken_identity_prepares_no_resolution() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    write_files(&dir, &[(".syns.yaml", IDENTITY), ("fresh.md", "fresh\n")]);
    e.fake.take_identity();

    let refused = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_push(&e.config, &e.output, &push_args(None)).await
    };

    match &refused {
        Err(
            err @ CliError::Api {
                status: Some(409),
                error,
                ..
            },
        ) if error == "conflict" => assert_eq!(err.exit_code(), 1),
        other => panic!("expected the push refused as a conflict, got {other:?}"),
    }
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert!(copy.resolution().unwrap().is_none());
    assert!(copy.outbox().unwrap().is_none());
    assert_eq!(read(&dir, "fresh.md"), "fresh\n");
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn killed_resolution_resumes_under_its_recovery_id() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (_h1, earlier) = collided(&e, &dir, &copy).await;

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    let resumed = expect_resolution(outcome);
    assert_eq!(resumed.recovery_id, earlier.recovery_id);
    assert_eq!(
        copy.content_bytes(&copy.local_snapshot().unwrap()["a.md"].clone().unwrap())
            .unwrap(),
        b"a\nL\nc\n".to_vec()
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn interrupted_publication_reads_as_pending_then_completes() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a1\n")]);
    e.fake.drop_next_push();
    let client = e.fake.client();

    let dropped = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts()).await;
    assert!(
        matches!(dropped, Err(CliError::ServerUnreachable { .. })),
        "{dropped:?}"
    );
    assert_eq!(
        working_copy_state(&client, Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::PublicationPending
    );

    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let (head, tree) = e.fake.head();
    assert_ne!(head, h0);
    assert_eq!(tree["a.md"], "a1\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(head.as_str()));
    assert!(copy.outbox().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn acknowledged_publication_completes_without_a_second_commit() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n")]);
    checkout(&e.fake, &copy, &h0);
    let h1 = e.fake.commit(&[("a.md", "a1\n")]);
    write_files(&dir, &[("a.md", "a1\n")]);
    copy.write_outbox(&Outbox {
        parent_commit: Some(h0.clone()),
        tree: hashes(&e.fake.tree_at(&h1)).into_iter().collect(),
    })
    .unwrap();

    converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert!(copy.outbox().unwrap().is_none());
}

/// No publication the fake recorded carries a conflict marker line.
fn assert_no_marker_published(e: &Env) {
    for body in e.fake.push_bodies() {
        for file in body["files"].as_array().unwrap() {
            let content = file.get("content").and_then(Value::as_str).unwrap_or("");
            assert!(
                !content.lines().any(|l| l == "<<<<<<< local"),
                "a candidate's markers were published in {}",
                file["path"]
            );
        }
    }
}

/// A publication of `a.md` landed unacknowledged on H1, its outbox standing,
/// and `a.md` edited again since; answers H0 and H1.
fn landed_unacknowledged(e: &Env, dir: &Path, copy: &WorkingCopy) -> (String, String) {
    let h0 = e.fake.commit(&[("a.md", "a\nb\nc\n"), ("b.md", "b0\n")]);
    checkout(&e.fake, copy, &h0);
    write_files(dir, &[("a.md", "a\nP\nc\n")]);
    copy.write_outbox(&Outbox {
        parent_commit: Some(h0.clone()),
        tree: folder_hashes(dir),
    })
    .unwrap();
    let h1 = e.fake.commit_changes(&[("a.md", Some("a\nP\nc\n"))]);
    write_files(dir, &[("a.md", "a\nQ\nc\n")]);
    (h0, h1)
}

/// A retrieval holding no credential settles a publication that landed
/// unacknowledged before it compares, so the edit made since reads as local
/// work on the landed commit rather than a collision whose markers a later
/// sync publishes.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_retrieval_without_a_credential_settles_a_landed_publication_first() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let (_h0, h1) = landed_unacknowledged(&e, &dir, &copy);

    let retrieved = converge(
        &client,
        None,
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();

    assert!(
        !matches!(retrieved, SyncOutcome::ResolutionRequired(_, _)),
        "{retrieved:?}"
    );
    assert_eq!(read(&dir, "a.md"), "a\nQ\nc\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert!(copy.outbox().unwrap().is_none());
    for _ in 0..2 {
        converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap();
    }
    assert_no_marker_published(&e);
    assert_eq!(e.fake.head().1["a.md"], "a\nQ\nc\n");
}

/// A bare publication finding its earlier publication landed unacknowledged
/// records that commit as the base and goes on to publish the edit the
/// folder took since, as one commit, rather than answering no changes over
/// it (issue 196).
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_publication_past_a_landed_outbox_publishes_the_edit_made_since() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let (_h0, h1) = landed_unacknowledged(&e, &dir, &copy);

    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["parentSha"], h1.as_str());
    let (head, tree) = e.fake.head();
    assert_eq!(tree["a.md"], "a\nQ\nc\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(head.as_str()));
    assert!(copy.outbox().unwrap().is_none());
}

/// A continue finding an earlier publication landed unacknowledged
/// publishes the edit the folder took since, as a bare publication does
/// (issue 196).
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_continue_past_a_landed_outbox_publishes_the_edit_made_since() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    landed_unacknowledged(&e, &dir, &copy);

    let outcome = continue_resolution(&client, TOKEN, &copy, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(e.fake.push_bodies().len(), 1);
    let (head, tree) = e.fake.head();
    assert_eq!(tree["a.md"], "a\nQ\nc\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(head.as_str()));
    assert!(copy.outbox().unwrap().is_none());
}

/// A publication found landed once the head comes back to its tree keeps a
/// resolution a run holding no credential prepared after it, rather than
/// leaving that candidate's markers in the folder for the next sync to
/// publish.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_landed_publication_keeps_a_resolution_prepared_after_it() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    landed_unacknowledged(&e, &dir, &copy);
    e.fake.commit_changes(&[("b.md", Some("b2\n"))]);
    let prepared = expect_resolution(
        converge(
            &client,
            None,
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            e.opts(),
        )
        .await
        .unwrap(),
    );
    assert!(read(&dir, "a.md").lines().any(|l| l == "<<<<<<< local"));
    let h3 = e.fake.commit_changes(&[("b.md", Some("b0\n"))]);

    for _ in 0..2 {
        let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap();
        match outcome {
            SyncOutcome::ResolutionRequired(r, _) => {
                assert_eq!(r.recovery_id, prepared.recovery_id)
            }
            other => panic!("expected the prepared resolution, got {other:?}"),
        }
    }

    assert_no_marker_published(&e);
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h3.as_str()));
    assert!(copy.outbox().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn guard_refusal_recomputes_against_the_newest_head() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (_h1, earlier) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    // Issue 242 (D-148): the move touches the reviewed `a.md`, so the
    // review does not hold across it.
    let h2 = e
        .fake
        .commit_changes(&[("a.md", Some("a\nR2\nc\n")), ("z.md", Some("z2\n"))]);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let recomputed = expect_resolution(outcome);
    assert_eq!(recomputed.head_commit, h2);
    assert_eq!(recomputed.round, 2);
    assert_eq!(recomputed.recovery_id, earlier.recovery_id);
    assert!(recomputed.reviewed_tree.is_none());
    assert_eq!(read(&dir, "z.md"), "z2\n");
}

// Issue 391: a checkout and a folder copy inside it send the same edit at
// once; the refused send's recomputation against the head finds no local
// work and no collision, so the run takes in the head's other changes,
// records the head and answers synced, writing no resolution and sending
// nothing more.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_send_refused_by_a_head_holding_its_change_ends_synced() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n"), ("b.md", "b0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a1\n")]);
    e.fake
        .move_head_before_next_push(&[("a.md", Some("a1\n")), ("b.md", Some("b1\n"))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(read(&dir, "a.md"), "a1\n");
    assert_eq!(read(&dir, "b.md"), "b1\n");
    assert_eq!(e.fake.push_bodies().len(), 1, "a send after the refusal");
    let (h1, _) = e.fake.head();
    assert_eq!(e.fake.tree_at(&h1).len(), 2);

    // The next run finds nothing to do and publishes nothing.
    let again = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();
    assert!(matches!(again, SyncOutcome::NoChanges), "{again:?}");
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert_eq!(e.fake.head().0, h1);
}

// Issue 391: a refused send whose copy holds local work the head lacks
// still asks for review, the resolution naming that work alone.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_send_refused_by_a_head_holding_part_of_its_work_names_the_rest() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a0\n"), ("c.md", "c0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a1\n"), ("c.md", "c1\n")]);
    e.fake.move_head_before_next_push(&[("a.md", Some("a1\n"))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    let resolution = expect_resolution(outcome);
    assert_eq!(resolution.local_paths, vec!["c.md".to_string()]);
    assert!(resolution.collisions.is_empty());
    assert_eq!(e.fake.push_bodies().len(), 1);
}

// ---- issue 242 (D-148): a review holds across disjoint head moves ------

/// The published commit and its response, or a panic naming the outcome.
fn published_sha(outcome: SyncOutcome) -> String {
    match outcome {
        SyncOutcome::Synced {
            published: Some((response, _, _)),
            ..
        } => response.commit_sha,
        other => panic!("expected a publication, got {other:?}"),
    }
}

// Issue 242 E1: a continue refused once by a head that moved only on a
// path the reviewed work left alone publishes in the same run, at the
// newest head, with no wait and no further review.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_continue_refused_by_a_head_moved_on_other_paths_publishes_in_the_same_run() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (h1, _) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    let h2 = e.fake.commit_changes(&[("z.md", Some("z2\n"))]);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let published = published_sha(outcome);
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["parentSha"], h1.as_str());
    assert_eq!(bodies[1]["parentSha"], h2.as_str());
    let (head, tree) = e.fake.head();
    assert_eq!(head, published);
    assert_eq!(tree["a.md"], "a\nL and R\nc\n");
    assert_eq!(tree["z.md"], "z2\n");
    assert_eq!(read(&dir, "z.md"), "z2\n");
    assert_eq!(read(&dir, "a.md"), "a\nL and R\nc\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(published.as_str()));
    assert!(copy.resolution().unwrap().is_none());
    assert!(copy.outbox().unwrap().is_none());
    assert!(!copy.local_snapshot_path().exists());
    assert!(!copy.remote_snapshot_path().exists());
}

// Issue 242 E1: a head a live writer moves before every send, each time on
// paths the reviewed work left alone — a path starting with a digit and a
// file that is not UTF-8 among them — is taken in send after send, and
// the reviewed work published in the same run.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_continue_under_a_live_writer_on_other_paths_publishes_in_the_same_run() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    let binary: &[u8] = &[0xff, 0xfe, 0x00, 0x01];
    e.fake.move_head_before_pushes(&[
        &[("1-notes.md", Some(b"one\n"))],
        &[
            ("1-notes.md", Some(b"one\ntwo\n")),
            ("bin.dat", Some(binary)),
        ],
        &[("1-notes.md", Some(b"one\ntwo\nthree\n")), ("z.md", None)],
    ]);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let published = published_sha(outcome);
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 4);
    let (head, tree) = e.fake.head_bytes();
    assert_eq!(head, published);
    assert_eq!(tree["a.md"], b"a\nL and R\nc\n");
    assert_eq!(tree["1-notes.md"], b"one\ntwo\nthree\n");
    assert_eq!(tree["bin.dat"], binary);
    assert!(!tree.contains_key("z.md"));
    assert_eq!(read(&dir, "1-notes.md"), "one\ntwo\nthree\n");
    assert_eq!(std::fs::read(dir.join("bin.dat")).unwrap(), binary);
    assert!(!dir.join("z.md").exists());
    assert_eq!(copy.base().unwrap().commit_sha(), Some(published.as_str()));
    assert!(copy.resolution().unwrap().is_none());
    assert!(copy.outbox().unwrap().is_none());
}

// Issue 242 E2: a move during the continue touching a path the reviewed
// work changed still raises the round and asks for another review.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_continue_refused_by_a_head_moved_on_a_reviewed_path_raises_the_round() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (_h1, earlier) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n"), ("z.md", "z local\n")]);
    e.fake.move_head_before_next_push(&[("z.md", Some("z2\n"))]);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let raised = expect_resolution(outcome);
    assert_eq!(raised.round, 2);
    assert_eq!(raised.recovery_id, earlier.recovery_id);
    assert_eq!(raised.head_commit, e.fake.head().0);
    assert!(raised.reviewed_tree.is_none());
    assert!(
        names_collision(&raised, "z.md", "modify_modify"),
        "{raised:?}"
    );
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert!(copy.outbox().unwrap().is_none());
}

// Issue 242 E3: a local write landing while the head's changes are taken
// in goes back for review, named, and nothing more is sent.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_write_while_a_disjoint_move_is_taken_in_goes_back_for_review() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    let h2 = e.fake.commit_changes(&[("m.md", Some("m\n"))]);
    e.fake.race_raw_reads("m.md", dir.join("late.md"), false);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let fresh = expect_resolution(outcome);
    assert!(
        fresh.local_paths.contains(&"late.md".to_string()),
        "{fresh:?}"
    );
    assert!(
        fresh.combined_paths.contains(&"late.md".to_string()),
        "{fresh:?}"
    );
    assert!(fresh.reviewed_tree.is_none());
    assert_eq!(fresh.round, 1);
    assert_eq!(fresh.head_commit, h2);
    assert_eq!(read(&dir, "m.md"), "m\n");
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert_eq!(e.fake.head().0, h2);
    assert!(copy.outbox().unwrap().is_none());
}

// Issue 242 CR H1: a local write onto the path a disjoint move adds,
// landing while the send is out, is a collision the take-in names at the
// next round, so a second continue over its markers publishes nothing.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_write_onto_a_moved_path_while_the_send_is_out_is_named_a_collision() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (_h1, earlier) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    e.fake
        .move_head_before_next_push(&[("m.md", Some("a\nhead\nc\n"))]);
    e.fake
        .write_on_next_push(dir.join("m.md"), b"a\nagent\nc\n");

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let raised = expect_resolution(outcome);
    assert_eq!(raised.round, 2);
    assert_eq!(raised.recovery_id, earlier.recovery_id);
    assert!(names_collision(&raised, "m.md", "add_add"), "{raised:?}");
    assert!(raised.reviewed_tree.is_none());
    assert!(read(&dir, "m.md").contains("<<<<<<< local"));
    let head = e.fake.head().0;

    let again = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    expect_resolution(again);
    assert_eq!(e.fake.head().0, head, "a publication landed over the head");
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert_no_marker_published(&e);
}

// Issue 242 CR H1: the same with a file that is not text — the local
// bytes stand, the head's go to the remote snapshot, the collision named.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_binary_write_onto_a_moved_path_while_the_send_is_out_is_named_a_collision() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    let theirs: &[u8] = &[0xff, 0x01, 0x00];
    let ours: &[u8] = &[0xfe, 0x02, 0x00];
    e.fake
        .move_head_before_pushes(&[&[("m.bin", Some(theirs))]]);
    e.fake.write_on_next_push(dir.join("m.bin"), ours);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let raised = expect_resolution(outcome);
    assert_eq!(raised.round, 2);
    assert!(names_collision(&raised, "m.bin", "add_add"), "{raised:?}");
    assert!(raised.reviewed_tree.is_none());
    assert_eq!(std::fs::read(dir.join("m.bin")).unwrap(), ours);
    assert!(copy.remote_snapshot_path().exists());
    assert_eq!(e.fake.push_bodies().len(), 1);
}

// Issue 242: past the run's pass bound a head still moving falls to the
// round raise, as any refused send did before.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_moving_past_the_pass_bound_raises_the_round() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    let lines: Vec<Vec<u8>> = (1..=12)
        .map(|n| format!("line {n}\n").into_bytes())
        .collect();
    let moves: Vec<Box<HeadMove>> = lines
        .iter()
        .map(|line| Box::new([("live.md", Some(line.as_slice()))]) as Box<HeadMove>)
        .collect();
    let moves: Vec<&HeadMove> = moves.iter().map(|m| &**m).collect();
    e.fake.move_head_before_pushes(&moves);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let raised = expect_resolution(outcome);
    assert_eq!(raised.round, 2);
    assert!(raised.reviewed_tree.is_none());
    let sends = e.fake.push_bodies().len();
    assert!((2..12).contains(&sends), "{sends} sends");
    assert_eq!(raised.head_commit, e.fake.head().0);
}

// Issue 242 E4 (`INV-59`): a sync with local work over a moved head still
// asks for a review first, however disjoint the move.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_sync_over_a_disjoint_move_still_asks_for_a_review_first() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a\n"), ("z.md", "z0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a local\n")]);
    e.fake.move_head_before_next_push(&[("z.md", Some("z2\n"))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    let resolution = expect_resolution(outcome);
    assert_eq!(resolution.local_paths, vec!["a.md".to_string()]);
    assert!(resolution.reviewed_tree.is_none());
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert_eq!(read(&dir, "z.md"), "z2\n");
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn write_after_the_continue_puts_up_a_fresh_candidate() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (_h1, mut resolution) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    resolution.reviewed_tree = Some(folder_hashes(&dir));
    copy.write_resolution(&resolution).unwrap();
    write_files(&dir, &[("late.md", "late\n")]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    let fresh = expect_resolution(outcome);
    assert!(
        fresh.local_paths.contains(&"late.md".to_string()),
        "{fresh:?}"
    );
    assert!(
        fresh.combined_paths.contains(&"late.md".to_string()),
        "{fresh:?}"
    );
    assert!(fresh.reviewed_tree.is_none());
    assert_eq!(read(&dir, "late.md"), "late\n");
    assert!(e.fake.push_bodies().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn forced_or_scoped_push_refused_while_a_resolution_stands() {
    let e = env().await;
    let dir = e.dir();
    write_files(&dir, &[(".syns.yaml", IDENTITY), ("sub/a.md", "a\n")]);
    let copy = e.copy(&dir);
    copy.write_resolution(&dummy_resolution("h1")).unwrap();

    let _cwd = CwdGuard::enter(&dir);
    let mut forced = push_args(None);
    forced.force = true;
    let forced = cmd_push(&e.config, &e.output, &forced).await;
    let scoped = cmd_push(&e.config, &e.output, &push_args(Some(dir.join("sub")))).await;

    assert!(
        matches!(forced, Err(CliError::SyncRefusal { exit: 4, .. })),
        "{forced:?}"
    );
    assert!(
        matches!(scoped, Err(CliError::SyncRefusal { exit: 4, .. })),
        "{scoped:?}"
    );
    assert!(e.fake.push_bodies().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn scoped_push_lays_its_published_paths_over_the_base() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[
        (".syns.yaml", IDENTITY),
        ("a.md", "a0\n"),
        ("sub/x.md", "x0\n"),
    ]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a1\n"), ("sub/x.md", "x1\n")]);

    {
        let _cwd = CwdGuard::enter(&dir);
        cmd_push(&e.config, &e.output, &push_args(Some(dir.join("sub"))))
            .await
            .unwrap();
    }
    let (h1, _) = e.fake.head();
    let base = copy.base().unwrap();
    assert_eq!(base.commit_sha(), Some(h1.as_str()));
    assert_eq!(base.file_sha("sub/x.md"), Some(blob_sha1(b"x1\n").as_str()));
    assert_eq!(base.file_sha("a.md"), Some(blob_sha1(b"a0\n").as_str()));

    converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(body_content(&bodies[1], "a.md"), Some("a1\n"));
    assert_eq!(body_content(&bodies[1], "sub/x.md"), None);
    assert_eq!(bodies[1]["parentSha"], h1.as_str());
}

// ---- state, discard, atomic writes ------------------------------------------

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn status_names_each_working_copy_state() {
    let e = env().await;
    let h0 = e.fake.commit(&[("a.md", "a0\n")]);
    let h1 = e.fake.commit(&[("a.md", "a1\n")]);
    let client = e.fake.client();

    let folders: Vec<tempfile::TempDir> = (0..6).map(|_| tempfile::tempdir().unwrap()).collect();
    let copies: Vec<WorkingCopy> = folders.iter().map(|f| e.copy(f.path())).collect();

    checkout(&e.fake, &copies[0], &h1);
    checkout(&e.fake, &copies[1], &h1);
    write_files(folders[1].path(), &[("a.md", "edited\n")]);
    checkout(&e.fake, &copies[2], &h0);
    checkout(&e.fake, &copies[3], &h0);
    write_files(folders[3].path(), &[("a.md", "edited\n")]);
    checkout(&e.fake, &copies[4], &h0);
    copies[4].write_resolution(&dummy_resolution(&h1)).unwrap();
    checkout(&e.fake, &copies[5], &h0);
    copies[5]
        .write_outbox(&Outbox {
            parent_commit: Some(h0.clone()),
            tree: BTreeMap::new(),
        })
        .unwrap();

    let mut states = Vec::new();
    for copy in &copies {
        states.push(
            working_copy_state(&client, Some(TOKEN), copy)
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        states,
        vec![
            WorkingCopyState::Converged,
            WorkingCopyState::LocalChanges,
            WorkingCopyState::RemoteChanges,
            WorkingCopyState::Diverged,
            WorkingCopyState::ResolutionRequired,
            WorkingCopyState::PublicationPending,
        ]
    );
}

/// A write sibling a killed run left reads as no local change.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn status_ignores_a_partial_write_sibling() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a\n"), ("b.md", "b0\n")]);
    checkout(&e.fake, &copy, &h0);
    e.fake.commit_changes(&[("b.md", Some("b1\n"))]);
    write_files(&dir, &[(".syns-partial-0123456789abcdef", "torn")]);

    let state = working_copy_state(&e.fake.client(), Some(TOKEN), &copy)
        .await
        .unwrap();

    assert_eq!(state, WorkingCopyState::RemoteChanges);
}

// ---- u305: the identity file a retrieval wrote, in the state --------------

/// The working-copy state of the copy of `alice/proj` at `e.dir()`.
async fn state_of(e: &Env) -> WorkingCopyState {
    working_copy_state(&e.fake.client(), Some(TOKEN), &e.copy(&e.dir()))
        .await
        .unwrap()
}

/// A copy recording base `h0` holding `a.md` alone, the head standing
/// there, and `.syns.yaml` written beside `a.md` reading `identity`.
fn based_beside_identity(e: &Env, identity: &str) -> String {
    let h0 = e.fake.commit(&[("a.md", "a0\n")]);
    checkout(&e.fake, &e.copy(&e.dir()), &h0);
    write_files(&e.dir(), &[(".syns.yaml", identity)]);
    h0
}

// SPEC u305 Tests, `state_holds_out_an_identity_file_a_retrieval_wrote`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_holds_out_an_identity_file_a_retrieval_wrote() {
    let e = env().await;
    based_beside_identity(&e, IDENTITY);

    assert_eq!(state_of(&e).await, WorkingCopyState::Converged);

    write_files(&e.dir(), &[(".syns.yaml", "owner: Alice\nname: Proj\n")]);
    assert_eq!(state_of(&e).await, WorkingCopyState::Converged);
}

// SPEC u305 Tests, `state_counts_an_edited_identity_file_the_base_lacks`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_counts_an_edited_identity_file_the_base_lacks() {
    let e = env().await;
    based_beside_identity(&e, IDENTITY_WITH_CHECK);

    assert_eq!(state_of(&e).await, WorkingCopyState::LocalChanges);
}

// SPEC u305 Tests, `state_counts_an_edit_beside_a_held_identity_file`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_counts_an_edit_beside_a_held_identity_file() {
    let e = env().await;
    based_beside_identity(&e, IDENTITY);
    write_files(&e.dir(), &[("a.md", "edited\n")]);

    assert_eq!(state_of(&e).await, WorkingCopyState::LocalChanges);
}

// SPEC u305 Tests, `state_counts_an_identity_file_the_base_names_at_other_bytes`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_counts_an_identity_file_the_base_names_at_other_bytes() {
    let e = env().await;
    let h0 = e
        .fake
        .commit(&[("a.md", "a0\n"), (".syns.yaml", IDENTITY_WITH_CHECK)]);
    checkout(&e.fake, &e.copy(&e.dir()), &h0);
    write_files(&e.dir(), &[(".syns.yaml", IDENTITY)]);

    assert_eq!(state_of(&e).await, WorkingCopyState::LocalChanges);
}

// SPEC u305 Tests, `state_with_no_recorded_base_holds_no_identity_file_out`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_with_no_recorded_base_holds_no_identity_file_out() {
    let e = env().await;
    e.fake.commit(&[("a.md", "a0\n")]);
    write_files(&e.dir(), &[("a.md", "a0\n"), (".syns.yaml", IDENTITY)]);

    assert_eq!(state_of(&e).await, WorkingCopyState::Diverged);
}

// SPEC u305 Tests, `state_reads_a_head_adding_the_written_identity_file_as_converged`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_reads_a_head_adding_the_written_identity_file_as_converged() {
    let e = env().await;
    based_beside_identity(&e, IDENTITY);
    e.fake.commit(&[("a.md", "a0\n"), (".syns.yaml", IDENTITY)]);

    assert_eq!(state_of(&e).await, WorkingCopyState::Converged);
}

// SPEC u305 Tests, `state_reads_a_head_adding_another_identity_file_as_remote_changes`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn state_reads_a_head_adding_another_identity_file_as_remote_changes() {
    let e = env().await;
    based_beside_identity(&e, IDENTITY);
    e.fake
        .commit(&[("a.md", "a0\n"), (".syns.yaml", IDENTITY_WITH_CHECK)]);

    assert_eq!(state_of(&e).await, WorkingCopyState::RemoteChanges);
}

// ---- u306: a retrieval over the root identity file it wrote or a local edit

/// The identity file a local edit declares a check in.
const IDENTITY_WITH_LOCAL_CHECK: &str = "owner: alice\nname: proj\nchecks:\n  - make local\n";

/// The `.syns.yaml` entry the base of `copy` records.
fn base_identity_entry(copy: &WorkingCopy) -> Option<String> {
    copy.base()
        .unwrap()
        .file_sha(".syns.yaml")
        .map(str::to_string)
}

/// A copy at a fresh folder against a fresh fake, its base `h0` holding
/// `base` and the folder holding `h0`'s tree with `.syns.yaml` written
/// over it reading `local`, the head `h1` laying `changes` over `h0`.
async fn identity_setup(
    e: &Env,
    base: &[(&str, &str)],
    local: &str,
    changes: &[(&str, Option<&str>)],
) -> (Fake, tempfile::TempDir, WorkingCopy, String) {
    let fake = Fake::start().await;
    let folder = tempfile::tempdir().unwrap();
    let copy = e.copy(folder.path());
    let h0 = fake.commit(base);
    checkout(&fake, &copy, &h0);
    write_files(folder.path(), &[(".syns.yaml", local)]);
    let h1 = fake.commit_changes(changes);
    (fake, folder, copy, h1)
}

async fn retrieve(fake: &Fake, copy: &WorkingCopy, overwrite: bool, e: &Env) -> SyncOutcome {
    converge(
        &fake.client(),
        Some(TOKEN),
        copy,
        ConvergeMode::Retrieve { overwrite },
        e.opts(),
    )
    .await
    .unwrap()
}

async fn publish(fake: &Fake, copy: &WorkingCopy, e: &Env) -> SyncOutcome {
    converge(
        &fake.client(),
        Some(TOKEN),
        copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap()
}

fn written_paths(outcome: &SyncOutcome) -> Vec<String> {
    match outcome {
        SyncOutcome::Synced { written, .. } => written.clone(),
        other => panic!("expected Synced, got {other:?}"),
    }
}

// SPEC u306 Tests, `retrieval_takes_a_head_identity_file_over_the_written_one`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_takes_a_head_identity_file_over_the_written_one() {
    let e = env().await;
    for overwrite in [false, true] {
        let (fake, folder, copy, h1) = identity_setup(
            &e,
            &[("a.md", "a\n")],
            IDENTITY,
            &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
        )
        .await;

        let outcome = retrieve(&fake, &copy, overwrite, &e).await;

        assert!(
            written_paths(&outcome).contains(&".syns.yaml".to_string()),
            "overwrite {overwrite}: {outcome:?}"
        );
        assert_eq!(
            read(folder.path(), ".syns.yaml"),
            IDENTITY_WITH_CHECK,
            "overwrite {overwrite}"
        );
        assert_eq!(
            snapshot_bytes(&copy, &copy.local_snapshot().unwrap(), ".syns.yaml"),
            Some(IDENTITY.as_bytes().to_vec()),
            "overwrite {overwrite}"
        );
        assert_eq!(
            copy.base().unwrap().commit_sha(),
            Some(h1.as_str()),
            "overwrite {overwrite}"
        );
        assert_eq!(
            base_identity_entry(&copy),
            Some(blob_sha1(IDENTITY_WITH_CHECK.as_bytes())),
            "overwrite {overwrite}"
        );
        assert_eq!(
            working_copy_state(&fake.client(), Some(TOKEN), &copy)
                .await
                .unwrap(),
            WorkingCopyState::Converged,
            "overwrite {overwrite}"
        );
    }
}

// SPEC u306 Tests, `retrieval_takes_a_head_identity_file_over_a_letter_case_written_one`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_takes_a_head_identity_file_over_a_letter_case_written_one() {
    let e = env().await;
    let (fake, folder, copy, _) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        "owner: Alice\nname: Proj\n",
        &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
    )
    .await;

    let outcome = retrieve(&fake, &copy, false, &e).await;

    assert!(
        written_paths(&outcome).contains(&".syns.yaml".to_string()),
        "{outcome:?}"
    );
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_CHECK);
}

// SPEC u306 Tests, `sync_after_taking_the_head_identity_file_publishes_nothing`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_after_taking_the_head_identity_file_publishes_nothing() {
    let e = env().await;
    let (fake, _folder, copy, _) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        IDENTITY,
        &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
    )
    .await;
    retrieve(&fake, &copy, false, &e).await;

    let outcome = publish(&fake, &copy, &e).await;

    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert!(fake.push_bodies().is_empty());
    assert_eq!(fake.head().1[".syns.yaml"], IDENTITY_WITH_CHECK);
}

// SPEC u306 Tests, `retrieval_keeps_the_base_entry_for_an_edited_identity_file_the_head_edits`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_keeps_the_base_entry_for_an_edited_identity_file_the_head_edits() {
    let e = env().await;
    for overwrite in [false, true] {
        let (fake, folder, copy, h1) = identity_setup(
            &e,
            &[("a.md", "a\n"), (".syns.yaml", IDENTITY)],
            IDENTITY_WITH_LOCAL_CHECK,
            &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
        )
        .await;

        let outcome = retrieve(&fake, &copy, overwrite, &e).await;

        assert!(
            matches!(outcome, SyncOutcome::Synced { .. }),
            "overwrite {overwrite}: {outcome:?}"
        );
        assert!(
            copy.resolution().unwrap().is_none(),
            "overwrite {overwrite}"
        );
        assert_eq!(
            read(folder.path(), ".syns.yaml"),
            IDENTITY_WITH_LOCAL_CHECK,
            "overwrite {overwrite}"
        );
        assert_eq!(
            copy.base().unwrap().commit_sha(),
            Some(h1.as_str()),
            "overwrite {overwrite}"
        );
        assert_eq!(
            base_identity_entry(&copy),
            Some(blob_sha1(IDENTITY.as_bytes())),
            "overwrite {overwrite}"
        );
        assert_eq!(
            working_copy_state(&fake.client(), Some(TOKEN), &copy)
                .await
                .unwrap(),
            WorkingCopyState::Diverged,
            "overwrite {overwrite}"
        );
    }
}

// SPEC u306 Tests, `retrieval_over_an_edited_identity_file_the_base_lacks_records_no_entry`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_over_an_edited_identity_file_the_base_lacks_records_no_entry() {
    let e = env().await;
    let (fake, folder, copy, h1) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        IDENTITY_WITH_LOCAL_CHECK,
        &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
    )
    .await;

    let outcome = retrieve(&fake, &copy, false, &e).await;

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_LOCAL_CHECK);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(base_identity_entry(&copy), None);
    assert_eq!(
        working_copy_state(&fake.client(), Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Diverged
    );
}

// SPEC u306 Tests, `sync_after_keeping_an_edited_identity_file_writes_a_resolution`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_after_keeping_an_edited_identity_file_writes_a_resolution() {
    let e = env().await;
    let (fake, _folder, copy, _) = identity_setup(
        &e,
        &[("a.md", "a\n"), (".syns.yaml", IDENTITY)],
        IDENTITY_WITH_LOCAL_CHECK,
        &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
    )
    .await;
    retrieve(&fake, &copy, false, &e).await;

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert!(
        resolution.collisions.iter().any(|(p, _)| p == ".syns.yaml"),
        "{:?}",
        resolution.collisions
    );
    assert!(fake.push_bodies().is_empty());
    assert_eq!(fake.head().1[".syns.yaml"], IDENTITY_WITH_CHECK);
}

// SPEC u306 Tests, `retrieval_keeps_the_base_entry_for_an_edited_identity_file_the_head_removed`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_keeps_the_base_entry_for_an_edited_identity_file_the_head_removed() {
    let e = env().await;
    let (fake, folder, copy, h1) = identity_setup(
        &e,
        &[("a.md", "a\n"), (".syns.yaml", IDENTITY)],
        IDENTITY_WITH_LOCAL_CHECK,
        &[(".syns.yaml", None)],
    )
    .await;

    let outcome = retrieve(&fake, &copy, false, &e).await;

    match &outcome {
        SyncOutcome::Synced { removed, .. } => assert!(removed.is_empty(), "{outcome:?}"),
        other => panic!("expected Synced, got {other:?}"),
    }
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_LOCAL_CHECK);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY.as_bytes()))
    );
    assert_eq!(
        working_copy_state(&fake.client(), Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Diverged
    );
}

// SPEC u306 Tests, `sync_after_keeping_an_edited_identity_file_the_head_removed_writes_a_resolution`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_after_keeping_an_edited_identity_file_the_head_removed_writes_a_resolution() {
    let e = env().await;
    let (fake, _folder, copy, _) = identity_setup(
        &e,
        &[("a.md", "a\n"), (".syns.yaml", IDENTITY)],
        IDENTITY_WITH_LOCAL_CHECK,
        &[(".syns.yaml", None)],
    )
    .await;
    retrieve(&fake, &copy, false, &e).await;

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert!(
        resolution.collisions.iter().any(|(p, _)| p == ".syns.yaml"),
        "{:?}",
        resolution.collisions
    );
    assert!(fake.push_bodies().is_empty());
    assert!(!fake.head().1.contains_key(".syns.yaml"));
}

// SPEC u306 Tests, `retrieval_with_no_recorded_base_records_the_head_identity_entry`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_with_no_recorded_base_records_the_head_identity_entry() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("a.md", "a\n"), (".syns.yaml", IDENTITY_WITH_CHECK)]);
    write_files(
        &dir,
        &[("a.md", "a\n"), (".syns.yaml", IDENTITY_WITH_LOCAL_CHECK)],
    );

    let outcome = retrieve(&e.fake, &copy, false, &e).await;

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY_WITH_LOCAL_CHECK);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h0.as_str()));
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY_WITH_CHECK.as_bytes()))
    );
}

// SPEC u306 Tests, `retrieval_at_the_base_commit_takes_the_head_identity_file_over_a_written_one`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_at_the_base_commit_takes_the_head_identity_file_over_a_written_one() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h1 = e
        .fake
        .commit(&[("a.md", "a\n"), (".syns.yaml", IDENTITY_WITH_CHECK)]);
    write_files(&dir, &[("a.md", "a\n"), (".syns.yaml", IDENTITY)]);
    copy.record_base(
        &h1,
        HashMap::from([("a.md".to_string(), blob_sha1(b"a\n"))]),
    )
    .unwrap();

    let outcome = retrieve(&e.fake, &copy, false, &e).await;

    assert!(
        written_paths(&outcome).contains(&".syns.yaml".to_string()),
        "{outcome:?}"
    );
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY_WITH_CHECK.as_bytes()))
    );
}

// u306 CR1-1, CR1-2: a retrieval keeping an edited identity file over a
// head that also moves another path keeps the base's own entry, with and
// without its overwrite option, so the next sync goes to review.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_keeps_the_base_entry_for_an_edited_identity_file_when_the_head_moves_another_file()
 {
    let e = env().await;
    for overwrite in [false, true] {
        let (fake, folder, copy, _) = identity_setup(
            &e,
            &[("a.md", "a\n"), (".syns.yaml", IDENTITY)],
            IDENTITY_WITH_LOCAL_CHECK,
            &[
                (".syns.yaml", Some(IDENTITY_WITH_CHECK)),
                ("a.md", Some("b\n")),
            ],
        )
        .await;

        let outcome = retrieve(&fake, &copy, overwrite, &e).await;

        assert!(
            matches!(outcome, SyncOutcome::Synced { .. }),
            "overwrite {overwrite}: {outcome:?}"
        );
        assert_eq!(read(folder.path(), "a.md"), "b\n", "overwrite {overwrite}");
        assert_eq!(
            read(folder.path(), ".syns.yaml"),
            IDENTITY_WITH_LOCAL_CHECK,
            "overwrite {overwrite}"
        );
        assert_eq!(
            base_identity_entry(&copy),
            Some(blob_sha1(IDENTITY.as_bytes())),
            "overwrite {overwrite}"
        );
        let published = publish(&fake, &copy, &e).await;
        assert!(
            matches!(published, SyncOutcome::ResolutionRequired(..)),
            "overwrite {overwrite}: {published:?}"
        );
        assert!(fake.push_bodies().is_empty(), "overwrite {overwrite}");
    }
}

// u306 CR1-1: a second retrieval at the unmoved head, over a local edit
// beside the kept identity file, keeps the base's own entry.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_second_retrieval_after_keeping_an_edited_identity_file_keeps_the_base_entry() {
    let e = env().await;
    let (fake, folder, copy, _) = identity_setup(
        &e,
        &[("a.md", "a\n"), (".syns.yaml", IDENTITY)],
        IDENTITY_WITH_LOCAL_CHECK,
        &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
    )
    .await;
    retrieve(&fake, &copy, false, &e).await;
    write_files(folder.path(), &[("a.md", "a local\n")]);

    let outcome = retrieve(&fake, &copy, false, &e).await;

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY.as_bytes()))
    );
    let published = publish(&fake, &copy, &e).await;
    assert!(
        matches!(published, SyncOutcome::ResolutionRequired(..)),
        "{published:?}"
    );
    assert!(fake.push_bodies().is_empty());
}

// SPEC u306 Tests, `pull_then_sync_over_a_head_gaining_an_identity_file_publishes_nothing`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn pull_then_sync_over_a_head_gaining_an_identity_file_publishes_nothing() {
    let e = env().await;
    let folder = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(folder.path()).unwrap();
    e.fake.commit(&[("a.md", "a\n")]);
    let pull = || {
        cmd_pull(
            &e.config,
            &e.output,
            Some(("alice".into(), "proj".into())),
            Some(dir.display().to_string()),
            None,
            false,
            false,
            None,
        )
    };

    let first = pull().await;
    assert!(first.is_ok(), "{first:?}");
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY);
    let h1 = e
        .fake
        .commit_changes(&[(".syns.yaml", Some(IDENTITY_WITH_CHECK))]);
    let second = pull().await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(
        working_copy_state(&e.fake.client(), Some(TOKEN), &e.copy(&dir))
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );
    let synced = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_sync(&e.config, &e.output, false).await
    };

    assert!(synced.is_ok(), "{synced:?}");
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(e.fake.head().0, h1);
}

/// `R`: a copy at a fresh folder against a fresh fake, the head `h1`
/// holding `a.md` beside `.syns.yaml` reading `IDENTITY_WITH_CHECK`,
/// checked out as the base a released binary's retrieval records, and
/// `.syns.yaml` then written over it reading `local`, as that retrieval
/// leaves it.
async fn released_setup(e: &Env, local: &str) -> (Fake, tempfile::TempDir, WorkingCopy, String) {
    let fake = Fake::start().await;
    let folder = tempfile::tempdir().unwrap();
    let copy = e.copy(folder.path());
    let h1 = fake.commit(&[("a.md", "a\n"), (".syns.yaml", IDENTITY_WITH_CHECK)]);
    checkout(&fake, &copy, &h1);
    write_files(folder.path(), &[(".syns.yaml", local)]);
    (fake, folder, copy, h1)
}

// SPEC u306 Tests, `retrieval_takes_a_head_identity_file_over_a_written_one_a_released_binary_recorded`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_takes_a_head_identity_file_over_a_written_one_a_released_binary_recorded() {
    let e = env().await;
    for local in [IDENTITY, "owner: Alice\nname: Proj\n"] {
        for overwrite in [false, true] {
            let label = format!("{local:?}, overwrite {overwrite}");
            let (fake, folder, copy, h1) = released_setup(&e, local).await;

            let outcome = retrieve(&fake, &copy, overwrite, &e).await;

            assert!(
                written_paths(&outcome).contains(&".syns.yaml".to_string()),
                "{label}: {outcome:?}"
            );
            assert_eq!(
                read(folder.path(), ".syns.yaml"),
                IDENTITY_WITH_CHECK,
                "{label}"
            );
            assert_eq!(
                snapshot_bytes(&copy, &copy.local_snapshot().unwrap(), ".syns.yaml"),
                Some(local.as_bytes().to_vec()),
                "{label}"
            );
            assert_eq!(
                copy.base().unwrap().commit_sha(),
                Some(h1.as_str()),
                "{label}"
            );
            assert_eq!(
                base_identity_entry(&copy),
                Some(blob_sha1(IDENTITY_WITH_CHECK.as_bytes())),
                "{label}"
            );
            assert_eq!(
                working_copy_state(&fake.client(), Some(TOKEN), &copy)
                    .await
                    .unwrap(),
                WorkingCopyState::Converged,
                "{label}"
            );
        }
    }
}

// SPEC u306 Tests, `retrieval_over_a_moved_head_takes_the_identity_file_a_released_binary_recorded`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_over_a_moved_head_takes_the_identity_file_a_released_binary_recorded() {
    let e = env().await;
    let (fake, folder, copy, _) = released_setup(&e, IDENTITY).await;
    let h2 = fake.commit_changes(&[("a.md", Some("b\n"))]);

    let outcome = retrieve(&fake, &copy, false, &e).await;

    let written = written_paths(&outcome);
    assert!(
        written.contains(&".syns.yaml".to_string()) && written.contains(&"a.md".to_string()),
        "{outcome:?}"
    );
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(read(folder.path(), "a.md"), "b\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h2.as_str()));
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY_WITH_CHECK.as_bytes()))
    );
}

// SPEC u306 Tests, `sync_from_a_checkout_a_released_binary_left_takes_the_head_identity_file`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_from_a_checkout_a_released_binary_left_takes_the_head_identity_file() {
    let e = env().await;
    let (fake, folder, copy, _) = released_setup(&e, IDENTITY).await;

    let outcome = publish(&fake, &copy, &e).await;

    assert!(
        matches!(
            &outcome,
            SyncOutcome::Synced { written, published: None, .. }
                if written.contains(&".syns.yaml".to_string())
        ),
        "{outcome:?}"
    );
    assert!(fake.push_bodies().is_empty());
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(
        working_copy_state(&fake.client(), Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );

    let (fake, folder, copy, _) = released_setup(&e, IDENTITY).await;
    write_files(folder.path(), &[("a.md", "b\n")]);

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert!(
        resolution.local_paths.contains(&"a.md".to_string()),
        "{resolution:?}"
    );
    assert!(resolution.collisions.is_empty(), "{resolution:?}");
    assert!(fake.push_bodies().is_empty());
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_CHECK);
}

// SPEC u306 Tests, `sync_over_a_head_gaining_an_identity_file_takes_it_over_a_written_one`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_over_a_head_gaining_an_identity_file_takes_it_over_a_written_one() {
    let e = env().await;
    let (fake, folder, copy, h1) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        IDENTITY,
        &[(".syns.yaml", Some(IDENTITY_WITH_CHECK))],
    )
    .await;

    let outcome = publish(&fake, &copy, &e).await;

    assert!(
        matches!(
            &outcome,
            SyncOutcome::Synced { written, published: None, .. }
                if written.contains(&".syns.yaml".to_string())
        ),
        "{outcome:?}"
    );
    assert!(fake.push_bodies().is_empty());
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY_WITH_CHECK.as_bytes()))
    );
}

// SPEC u306 Tests, `pull_then_sync_in_a_checkout_a_released_binary_left_publishes_nothing`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn pull_then_sync_in_a_checkout_a_released_binary_left_publishes_nothing() {
    let e = env().await;
    let folder = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(folder.path()).unwrap();
    let copy = e.copy(&dir);
    let h1 = e
        .fake
        .commit(&[("a.md", "a\n"), (".syns.yaml", IDENTITY_WITH_CHECK)]);
    checkout(&e.fake, &copy, &h1);
    write_files(&dir, &[(".syns.yaml", IDENTITY)]);

    let pulled = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_pull(&e.config, &e.output, None, None, None, false, false, None).await
    };
    assert!(pulled.is_ok(), "{pulled:?}");
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(
        working_copy_state(&e.fake.client(), Some(TOKEN), &e.copy(&dir))
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );
    let synced = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_sync(&e.config, &e.output, false).await
    };

    assert!(synced.is_ok(), "{synced:?}");
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(e.fake.head().0, h1);
}

// SPEC u306 Behaviour, `converge` 5: `publish_reviewed` 8's recomputation
// over the refused parent, past a head that gained a declaring
// `.syns.yaml`, takes the head's file over the identity text a retrieval
// wrote as a remote-only change rather than a marked collision.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_recomputation_past_a_head_gaining_an_identity_file_takes_it_over_a_written_one() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("a.md", "a\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[(".syns.yaml", IDENTITY), ("b.md", "b\n")]);
    e.fake.commit_changes(&[("c.md", Some("c\n"))]);
    expect_resolution(publish(&e.fake, &copy, &e).await);
    let h2 = e
        .fake
        .commit_changes(&[(".syns.yaml", Some(IDENTITY_WITH_CHECK))]);

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let recomputed = expect_resolution(outcome);
    assert_eq!(recomputed.head_commit, h2);
    assert!(recomputed.collisions.is_empty(), "{recomputed:?}");
    assert!(
        recomputed.remote_paths.contains(&".syns.yaml".to_string()),
        "{recomputed:?}"
    );
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY_WITH_CHECK);
    assert_eq!(e.fake.head().0, h2);
}

// SPEC u306 Behaviour, `converge` 5: a publication past a moved head that
// names no `.syns.yaml` leaves the identity text a retrieval wrote in the
// comparison as it stands, rather than reading the head as removing it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_publication_past_a_head_naming_no_identity_file_keeps_the_written_one() {
    let e = env().await;
    let (fake, folder, copy, _) =
        identity_setup(&e, &[("a.md", "a\n")], IDENTITY, &[("c.md", Some("c\n"))]).await;
    write_files(folder.path(), &[("b.md", "b\n")]);

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY);
    assert!(
        !resolution.remote_paths.contains(&".syns.yaml".to_string()),
        "{resolution:?}"
    );
    assert!(resolution.collisions.is_empty(), "{resolution:?}");
    assert!(fake.push_bodies().is_empty());
}

// u306 CR3-1: a publication at the base's commit beside the identity text
// a retrieval wrote, the head naming no `.syns.yaml`, publishes as it did
// before u306 rather than going on to the candidate.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_publication_at_the_base_commit_beside_a_written_identity_file_the_head_lacks_publishes()
{
    let e = env().await;
    let fake = Fake::start().await;
    let folder = tempfile::tempdir().unwrap();
    let copy = e.copy(folder.path());
    let h0 = fake.commit(&[("a.md", "a\n")]);
    checkout(&fake, &copy, &h0);
    write_files(folder.path(), &[(".syns.yaml", IDENTITY), ("a.md", "b\n")]);

    let outcome = publish(&fake, &copy, &e).await;

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_ne!(fake.head().0, h0);
    assert_eq!(fake.head().1["a.md"], "b\n");
}

// u306 CR3-2: a half-written preparation finished over `R` reads the
// identity text as the record a retrieval wrote, under a retrieval and a
// publication alike, so the head's `.syns.yaml` replaces it and no
// resolution carries it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn finishing_a_half_written_preparation_takes_the_head_identity_file_over_a_written_one() {
    let e = env().await;
    for mode in [
        ConvergeMode::Retrieve { overwrite: false },
        ConvergeMode::Publish,
    ] {
        let (fake, folder, copy, h1) = released_setup(&e, IDENTITY).await;
        let mut half_written = dummy_resolution(&h1);
        half_written.base_commit = Some(h1.clone());
        half_written.pending_writes = Some(BTreeMap::from([(
            "a.md".to_string(),
            Some(blob_sha1(b"a\n")),
        )]));
        copy.write_resolution(&half_written).unwrap();

        let outcome = converge(&fake.client(), Some(TOKEN), &copy, mode, e.opts())
            .await
            .unwrap();

        let resolution = expect_resolution(outcome);
        assert!(
            !resolution.local_paths.contains(&".syns.yaml".to_string())
                && resolution.collisions.iter().all(|(p, _)| p != ".syns.yaml"),
            "{mode:?}: {resolution:?}"
        );
        assert_eq!(
            read(folder.path(), ".syns.yaml"),
            IDENTITY_WITH_CHECK,
            "{mode:?}"
        );
        assert!(fake.push_bodies().is_empty(), "{mode:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn discard_restores_the_folder_before_the_resolution() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let h0 = e.fake.commit(&[("a.md", "a\nb\nc\n")]);
    checkout(&e.fake, &copy, &h0);
    let h1 = e.fake.commit_changes(&[("old.md", Some("old\n"))]);
    let first = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert!(matches!(first, SyncOutcome::Synced { .. }), "{first:?}");
    assert_eq!(read(&dir, "old.md"), "old\n");

    write_files(&dir, &[("a.md", "a\nL\nc\n")]);
    e.fake
        .commit_changes(&[("a.md", Some("a\nR\nc\n")), ("remote.md", Some("remote\n"))]);
    expect_resolution(
        converge(
            &client,
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            e.opts(),
        )
        .await
        .unwrap(),
    );
    assert!(read(&dir, "a.md").contains("<<<<<<< local"));
    assert_eq!(read(&dir, "remote.md"), "remote\n");

    discard_resolution(&copy).unwrap();

    assert_eq!(read(&dir, "a.md"), "a\nL\nc\n");
    assert!(!dir.join("remote.md").exists());
    assert_eq!(read(&dir, "old.md"), "old\n");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert!(copy.resolution().unwrap().is_none());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn discard_after_a_dropped_continue_publishes_nothing_over_the_head() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let (h1, _) = collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    e.fake.drop_next_push();
    let dropped = continue_resolution(&client, TOKEN, &copy, e.opts()).await;
    assert!(
        matches!(dropped, Err(CliError::ServerUnreachable { .. })),
        "{dropped:?}"
    );
    assert!(copy.outbox().unwrap().is_some());

    discard_resolution(&copy).unwrap();
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();

    expect_resolution(outcome);
    assert!(copy.outbox().unwrap().is_none());
    assert_eq!(e.fake.head().0, h1, "a publication landed over the head");
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_write_after_a_dropped_continue_is_reviewed_again_then_published() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    collided(&e, &dir, &copy).await;
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    e.fake.drop_next_push();
    let dropped = continue_resolution(&client, TOKEN, &copy, e.opts()).await;
    assert!(
        matches!(dropped, Err(CliError::ServerUnreachable { .. })),
        "{dropped:?}"
    );
    write_files(&dir, &[("late.md", "late\n")]);

    let fresh = expect_resolution(
        converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap(),
    );
    assert!(
        fresh.local_paths.contains(&"late.md".to_string()),
        "{fresh:?}"
    );
    assert!(copy.outbox().unwrap().is_none());

    let outcome = continue_resolution(&client, TOKEN, &copy, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let (_, tree) = e.fake.head();
    assert_eq!(tree["late.md"], "late\n");
    assert_eq!(tree["a.md"], "a\nL and R\nc\n");
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_failing_required_check_blocks_publication() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let h0 = e.fake.commit(&[
        (
            ".syns.yaml",
            "owner: alice\nname: proj\nchecks:\n  - exit 3\n",
        ),
        ("a.md", "a\nb\nc\n"),
    ]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a\nL\nc\n")]);
    e.fake.commit_changes(&[("a.md", Some("a\nR\nc\n"))]);
    expect_resolution(
        converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap(),
    );
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);

    let refused = continue_resolution(&client, TOKEN, &copy, e.opts())
        .await
        .unwrap();
    expect_resolution(refused);
    assert!(e.fake.push_bodies().is_empty());

    write_files(
        &dir,
        &[(
            ".syns.yaml",
            "owner: alice\nname: proj\nchecks:\n  - exit 0\n",
        )],
    );
    let passed = continue_resolution(&client, TOKEN, &copy, e.opts())
        .await
        .unwrap();
    assert!(
        matches!(
            passed,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{passed:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_leaves_an_excluded_local_file_untouched() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let h0 = e.fake.commit(&[(".gitignore", ".env\n"), ("a.md", "a0\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[(".env", "local secret\n")]);
    e.fake
        .commit_changes(&[(".env", Some("remote value\n")), ("b.md", Some("b1\n"))]);

    let retrieved = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert!(
        matches!(retrieved, SyncOutcome::Synced { .. }),
        "{retrieved:?}"
    );
    assert_eq!(read(&dir, ".env"), "local secret\n");
    assert_eq!(read(&dir, "b.md"), "b1\n");

    write_files(&dir, &[("a.md", "a1\n")]);
    let published = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            published,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{published:?}"
    );
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].get("deletions").is_none(), "{}", bodies[0]);
    assert_eq!(read(&dir, ".env"), "local secret\n");
    let (_, tree) = e.fake.head();
    assert_eq!(tree[".env"], "remote value\n");
    assert_eq!(tree["a.md"], "a1\n");
}

/// Run `syns pull alice/proj <dir> --version <version>`.
async fn pull_version(e: &Env, dir: &Path, version: &str) -> Result<(), CliError> {
    cmd_pull(
        &e.config,
        &e.output,
        Some(("alice".into(), "proj".into())),
        Some(dir.display().to_string()),
        Some(version.into()),
        false,
        false,
        None,
    )
    .await
}

/// A retrieval at a version leaves a local file an ignore rule excludes
/// untouched, as a convergence does, and writes an excluded path no local
/// file stands at.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn version_retrieval_leaves_an_excluded_local_file_untouched() {
    let e = env().await;
    let dir = e.dir();
    let h0 = e.fake.commit(&[
        (".gitignore", ".env\nlogs/\n"),
        (".env", "remote value\n"),
        ("logs/run.log", "remote log\n"),
        ("a.md", "a0\n"),
    ]);
    e.fake.commit_changes(&[("a.md", Some("a1\n"))]);
    write_files(
        &dir,
        &[(".gitignore", ".env\nlogs/\n"), (".env", "local secret\n")],
    );

    let pulled = pull_version(&e, &dir, &h0).await;

    assert!(pulled.is_ok(), "{pulled:?}");
    assert_eq!(read(&dir, ".env"), "local secret\n");
    assert_eq!(read(&dir, "a.md"), "a0\n");
    assert_eq!(read(&dir, "logs/run.log"), "remote log\n");
}

/// CR4-2: the binary's retrieval at a version names each path it leaves to
/// an ignore rule in both output modes, and counts only what it wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn version_retrieval_names_each_excluded_path() {
    let e = env().await;
    let dir = e.dir();
    let h0 = e.fake.commit(&[
        (".gitignore", ".env\nlogs/\n"),
        (".env", "remote value\n"),
        ("logs/run.log", "remote log\n"),
        ("a.md", "a0\n"),
    ]);
    write_files(
        &dir,
        &[(".gitignore", ".env\nlogs/\n"), (".env", "local secret\n")],
    );
    let syns = |json: bool| {
        let uri = e.fake.uri.clone();
        let target = dir.display().to_string();
        let version = h0.clone();
        let cwd = dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut args = vec!["pull", "alice/proj", target.as_str(), "--version", &version];
            if json {
                args.insert(0, "--json");
            }
            assert_cmd::Command::cargo_bin("syns")
                .unwrap()
                .env("SYNS_URL", uri)
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap()
        })
    };

    let machine = syns(true).await.unwrap();
    let human = syns(false).await.unwrap();

    assert!(
        machine.status.success(),
        "{}",
        String::from_utf8_lossy(&machine.stderr)
    );
    let document: Value = serde_json::from_slice(&machine.stdout).unwrap();
    assert_eq!(document["excluded"], json!([".env"]), "{document}");
    assert_eq!(document["downloaded"], 3, "{document}");
    let diagnostics = String::from_utf8_lossy(&human.stderr);
    assert!(human.status.success(), "{diagnostics}");
    assert!(
        diagnostics.lines().any(|l| l.trim() == "excluded: .env"),
        "{diagnostics}"
    );
}

// u306 TR-01, SV-17: a publication meeting a head past the base, the
// base and the head naming no `.syns.yaml` and the identity text a
// retrieval wrote the folder's only difference from the base, letter case
// aside, writes no resolution: it writes the head's changes, records the
// head as the base and publishes nothing, the state then reading
// converged, and the identity text goes out with the next publication,
// which finds the head at the base's commit.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_over_a_moved_head_beside_a_written_identity_file_both_lack_publishes_nothing() {
    let e = env().await;
    for local in [IDENTITY, "owner: Alice\nname: Proj\n"] {
        for (change, moved) in [(("c.md", None), "c.md"), (("d.md", Some("d\n")), "d.md")] {
            let (fake, folder, copy, h1) =
                identity_setup(&e, &[("a.md", "a\n"), ("c.md", "c\n")], local, &[change]).await;

            let outcome = publish(&fake, &copy, &e).await;

            match &outcome {
                SyncOutcome::Synced {
                    written,
                    removed,
                    published: None,
                } => assert!(
                    written.iter().chain(removed).any(|p| p == moved),
                    "{local:?} {moved}: {outcome:?}"
                ),
                other => panic!("{local:?} {moved}: expected Synced, got {other:?}"),
            }
            assert!(copy.resolution().unwrap().is_none(), "{local:?} {moved}");
            assert!(fake.push_bodies().is_empty(), "{local:?} {moved}");
            assert_eq!(fake.head().0, h1, "{local:?} {moved}");
            assert_eq!(
                read(folder.path(), ".syns.yaml"),
                local,
                "{local:?} {moved}"
            );
            assert_eq!(
                copy.base().unwrap().commit_sha(),
                Some(h1.as_str()),
                "{local:?} {moved}"
            );
            assert_eq!(base_identity_entry(&copy), None, "{local:?} {moved}");
            assert_eq!(
                working_copy_state(&fake.client(), Some(TOKEN), &copy)
                    .await
                    .unwrap(),
                WorkingCopyState::Converged,
                "{local:?} {moved}"
            );

            let next = publish(&fake, &copy, &e).await;

            assert!(
                matches!(
                    next,
                    SyncOutcome::Synced {
                        published: Some(_),
                        ..
                    }
                ),
                "{local:?} {moved}: {next:?}"
            );
            assert_ne!(fake.head().0, h1, "{local:?} {moved}");
            assert_eq!(
                fake.head().1.get(".syns.yaml").map(String::as_str),
                Some(local),
                "{local:?} {moved}"
            );
        }
    }
}

// u306 TR-01: a publication meeting a head past the base beside local work
// and the identity text a retrieval wrote, the base and the head naming no
// `.syns.yaml`, writes the resolution its local work asks for, holding the
// identity text out of its local paths.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_over_a_moved_head_holds_a_written_identity_file_out_of_the_local_paths() {
    let e = env().await;
    let (fake, folder, copy, _) =
        identity_setup(&e, &[("a.md", "a\n")], IDENTITY, &[("c.md", Some("c\n"))]).await;
    write_files(folder.path(), &[("b.md", "b\n")]);

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert_eq!(resolution.local_paths, vec!["b.md".to_string()]);
    assert!(
        !resolution
            .combined_paths
            .contains(&".syns.yaml".to_string()),
        "{resolution:?}"
    );
    assert!(resolution.collisions.is_empty(), "{resolution:?}");
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY);
    assert!(fake.push_bodies().is_empty());
}

// u306 CR4-1: finishing the half-written resolution such a publication
// left holds the identity text out of its local paths alike.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn finishing_a_half_written_publication_holds_a_written_identity_file_out_of_the_local_paths()
{
    let e = env().await;
    let (fake, folder, copy, _) =
        identity_setup(&e, &[("a.md", "a\n")], IDENTITY, &[("c.md", Some("c\n"))]).await;
    write_files(folder.path(), &[("b.md", "b\n")]);
    let mut half_written = expect_resolution(publish(&fake, &copy, &e).await);
    half_written.pending_writes = Some(BTreeMap::from([(
        "c.md".to_string(),
        Some(blob_sha1(b"c\n")),
    )]));
    std::fs::remove_file(folder.path().join("c.md")).unwrap();
    copy.write_resolution(&half_written).unwrap();

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert_eq!(resolution.local_paths, vec!["b.md".to_string()]);
    assert!(
        !resolution
            .combined_paths
            .contains(&".syns.yaml".to_string()),
        "{resolution:?}"
    );
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY);
    assert!(fake.push_bodies().is_empty());
}

// u306 CR4-2: a person's own root `.syns.yaml`, neither the base nor the
// head naming it, is local work a publication past a moved head takes to
// review rather than holding it out.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_over_a_moved_head_beside_an_added_identity_file_both_lack_writes_a_resolution() {
    let e = env().await;
    let (fake, folder, copy, h1) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        IDENTITY_WITH_LOCAL_CHECK,
        &[("c.md", Some("c\n"))],
    )
    .await;

    let resolution = expect_resolution(publish(&fake, &copy, &e).await);

    assert_eq!(resolution.local_paths, vec![".syns.yaml".to_string()]);
    assert_eq!(fake.head().0, h1);
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY_WITH_LOCAL_CHECK);
}

// SPEC u306 Tests, `continuing_a_resolution_that_held_a_written_identity_file_out_publishes_it`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn continuing_a_resolution_that_held_a_written_identity_file_out_publishes_it() {
    let e = env().await;
    let (fake, folder, copy, h1) =
        identity_setup(&e, &[("a.md", "a\n")], IDENTITY, &[("c.md", Some("c\n"))]).await;
    write_files(folder.path(), &[("b.md", "b\n")]);
    expect_resolution(publish(&fake, &copy, &e).await);

    let outcome = continue_resolution(&fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let (head, files) = fake.head();
    assert_ne!(head, h1);
    assert_eq!(files.get(".syns.yaml").map(String::as_str), Some(IDENTITY));
    assert_eq!(files.get("b.md").map(String::as_str), Some("b\n"));
    assert_eq!(files.get("c.md").map(String::as_str), Some("c\n"));
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(
        base_identity_entry(&copy),
        Some(blob_sha1(IDENTITY.as_bytes()))
    );
    assert_eq!(
        working_copy_state(&fake.client(), Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );
}

// SPEC u306 Tests, `continuing_a_resolution_that_held_a_written_identity_file_out_past_a_refusal_keeps_it_out`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn continuing_a_resolution_that_held_a_written_identity_file_out_past_a_refusal_keeps_it_out()
{
    let e = env().await;
    let (fake, folder, copy, _) =
        identity_setup(&e, &[("a.md", "a\n")], IDENTITY, &[("c.md", Some("c\n"))]).await;
    write_files(folder.path(), &[("b.md", "b\n")]);
    expect_resolution(publish(&fake, &copy, &e).await);
    let h2 = fake.commit_changes(&[("d.md", Some("d\n"))]);

    let outcome = continue_resolution(&fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let resolution = expect_resolution(outcome);
    assert_eq!(resolution.round, 2);
    assert_eq!(resolution.head_commit, h2);
    assert_eq!(resolution.local_paths, vec!["b.md".to_string()]);
    assert!(
        !resolution
            .combined_paths
            .contains(&".syns.yaml".to_string()),
        "{resolution:?}"
    );
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY);
}

// SPEC u306 `converge` 5 under Q-01: a sync at the base's commit sending
// the identity text a retrieval wrote alone, refused at a head past it
// naming no `.syns.yaml`, writes no resolution — the recomputation writes
// the head's changes, records the head as the base naming no `.syns.yaml`
// and publishes nothing, the next publication at the base's commit
// carrying the file.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_refused_sync_sending_only_a_written_identity_file_writes_no_resolution() {
    let e = env().await;
    let fake = Fake::start().await;
    let folder = tempfile::tempdir().unwrap();
    let copy = e.copy(folder.path());
    let h0 = fake.commit(&[("a.md", "a\n")]);
    checkout(&fake, &copy, &h0);
    write_files(folder.path(), &[(".syns.yaml", IDENTITY)]);
    fake.move_head_before_next_push(&[("c.md", Some("c\n"))]);

    let outcome = publish(&fake, &copy, &e).await;

    match &outcome {
        SyncOutcome::Synced {
            written,
            published: None,
            ..
        } => assert_eq!(written, &vec!["c.md".to_string()], "{outcome:?}"),
        other => panic!("expected Synced carrying no publication, got {other:?}"),
    }
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(fake.push_bodies().len(), 1);
    let (h1, files) = fake.head();
    assert_ne!(h1, h0);
    assert!(!files.contains_key(".syns.yaml"), "{files:?}");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(base_identity_entry(&copy), None);
    assert_eq!(read(folder.path(), "c.md"), "c\n");
    assert_eq!(
        working_copy_state(&fake.client(), Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );

    let next = publish(&fake, &copy, &e).await;

    assert!(
        matches!(
            next,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{next:?}"
    );
    assert_ne!(fake.head().0, h1);
    assert_eq!(
        fake.head().1.get(".syns.yaml").map(String::as_str),
        Some(IDENTITY)
    );
}

// u306 CR5-1, issue 391 (Q-0218): a refused sync sending the identity text
// a retrieval wrote beside other work the head took alike finds no local
// work and no collision against that head, so it writes no resolution, as
// the identity text sent alone does: the head recorded as the base and
// nothing published, the next publication at the base's commit carrying
// the file.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_refused_sync_sending_a_written_identity_file_beside_work_the_head_took_writes_no_resolution()
 {
    let e = env().await;
    let fake = Fake::start().await;
    let folder = tempfile::tempdir().unwrap();
    let copy = e.copy(folder.path());
    let h0 = fake.commit(&[("a.md", "a\n")]);
    checkout(&fake, &copy, &h0);
    write_files(folder.path(), &[(".syns.yaml", IDENTITY), ("b.md", "b\n")]);
    fake.move_head_before_next_push(&[("b.md", Some("b\n"))]);

    let outcome = publish(&fake, &copy, &e).await;

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(fake.push_bodies().len(), 1);
    let (h1, files) = fake.head();
    assert_ne!(h1, h0);
    assert!(!files.contains_key(".syns.yaml"), "{files:?}");
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(base_identity_entry(&copy), None);
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY);

    let next = publish(&fake, &copy, &e).await;

    assert!(
        matches!(
            next,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{next:?}"
    );
    assert_eq!(
        fake.head().1.get(".syns.yaml").map(String::as_str),
        Some(IDENTITY)
    );
}

// ---- u318: a head at the base's commit naming a path otherwise ------------

/// SPEC u318 Tests, `P`: the identity file a shared folder at `q3-plan`
/// carries.
const Q3_PLAN_IDENTITY: &str = "holder: alice/proj\npath: q3-plan\nshared_as: proj-q3-plan\n";
/// SPEC u318 Tests, `R`: the identity file the server rewrote for the
/// folder moved to `q3-review`.
const Q3_REVIEW_IDENTITY: &str = "holder: alice/proj\npath: q3-review\nshared_as: proj-q3-plan\n";

/// SPEC u318 Tests, `M`: the copy at `e.dir()` a publication of a move
/// leaves — head `h2` holding `q3-review/.syns.yaml` at `R`, the base at
/// `h2`'s commit naming it at `P`'s hash, the folder holding `P` — and
/// answering `h2`.
fn moved_publication(e: &Env) -> String {
    let h2 = e.fake.commit(&[
        ("q3-review/a.md", "a\n"),
        ("q3-review/.syns.yaml", Q3_REVIEW_IDENTITY),
    ]);
    write_files(
        &e.dir(),
        &[
            ("q3-review/a.md", "a\n"),
            ("q3-review/.syns.yaml", Q3_PLAN_IDENTITY),
        ],
    );
    e.copy(&e.dir())
        .record_base(
            &h2,
            HashMap::from([
                ("q3-review/a.md".to_string(), blob_sha1(b"a\n")),
                (
                    "q3-review/.syns.yaml".to_string(),
                    blob_sha1(Q3_PLAN_IDENTITY.as_bytes()),
                ),
            ]),
        )
        .unwrap();
    h2
}

/// The hash the copy's base records at `path`, none where it names none.
fn base_sha(copy: &WorkingCopy, path: &str) -> Option<String> {
    copy.base().unwrap().file_sha(path).map(str::to_string)
}

// SPEC u318 Tests, `sync_after_publishing_a_move_takes_the_rewritten_identity_file`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_after_publishing_a_move_takes_the_rewritten_identity_file() {
    let e = env().await;
    let h2 = moved_publication(&e);
    let copy = e.copy(&e.dir());

    let first = publish(&e.fake, &copy, &e).await;

    assert_eq!(
        written_paths(&first),
        vec!["q3-review/.syns.yaml".to_string()]
    );
    assert!(
        matches!(
            first,
            SyncOutcome::Synced {
                published: None,
                ..
            }
        ),
        "{first:?}"
    );
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(read(&e.dir(), "q3-review/.syns.yaml"), Q3_REVIEW_IDENTITY);
    assert_eq!(
        snapshot_bytes(
            &copy,
            &copy.local_snapshot().unwrap(),
            "q3-review/.syns.yaml"
        ),
        Some(Q3_PLAN_IDENTITY.as_bytes().to_vec())
    );
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h2.as_str()));
    assert_eq!(
        base_sha(&copy, "q3-review/.syns.yaml"),
        Some(blob_sha1(Q3_REVIEW_IDENTITY.as_bytes()))
    );
    assert_eq!(state_of(&e).await, WorkingCopyState::Converged);

    let second = publish(&e.fake, &copy, &e).await;

    assert!(matches!(second, SyncOutcome::NoChanges), "{second:?}");
    assert!(e.fake.push_bodies().is_empty());
}

// SPEC u318 Tests, `retrieval_after_publishing_a_move_takes_the_rewritten_identity_file`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_after_publishing_a_move_takes_the_rewritten_identity_file() {
    let e = env().await;
    let h2 = moved_publication(&e);
    let copy = e.copy(&e.dir());

    let first = retrieve(&e.fake, &copy, false, &e).await;

    assert_eq!(
        written_paths(&first),
        vec!["q3-review/.syns.yaml".to_string()]
    );
    assert_eq!(read(&e.dir(), "q3-review/.syns.yaml"), Q3_REVIEW_IDENTITY);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h2.as_str()));
    assert_eq!(
        base_sha(&copy, "q3-review/.syns.yaml"),
        Some(blob_sha1(Q3_REVIEW_IDENTITY.as_bytes()))
    );

    let second = retrieve(&e.fake, &copy, false, &e).await;

    assert!(matches!(second, SyncOutcome::NoChanges), "{second:?}");
}

// SPEC u318 Tests, `sync_after_publishing_a_move_beside_local_work_writes_a_resolution`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_after_publishing_a_move_beside_local_work_writes_a_resolution() {
    let e = env().await;
    let h2 = moved_publication(&e);
    write_files(&e.dir(), &[("b.md", "b\n")]);
    let copy = e.copy(&e.dir());

    let resolution = expect_resolution(publish(&e.fake, &copy, &e).await);

    assert_eq!(resolution.local_paths, vec!["b.md".to_string()]);
    assert!(resolution.collisions.is_empty(), "{resolution:?}");
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(read(&e.dir(), "q3-review/.syns.yaml"), Q3_REVIEW_IDENTITY);

    let continued = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            continued,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{continued:?}"
    );
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["parentSha"], h2.as_str());
    let (head, files) = e.fake.head();
    assert_ne!(head, h2);
    assert_eq!(files["b.md"], "b\n");
    assert_eq!(files["q3-review/.syns.yaml"], Q3_REVIEW_IDENTITY);
}

// SPEC u318 Tests, `a_move_acknowledged_at_rewritten_bytes_is_not_published_back`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_move_acknowledged_at_rewritten_bytes_is_not_published_back() {
    let e = env().await;
    let h1 = e.fake.commit(&[
        ("q3-plan/a.md", "a\n"),
        ("q3-plan/.syns.yaml", Q3_PLAN_IDENTITY),
    ]);
    let copy = e.copy(&e.dir());
    checkout(&e.fake, &copy, &h1);
    std::fs::rename(e.dir().join("q3-plan"), e.dir().join("q3-review")).unwrap();
    e.fake
        .rewrite_on_push("q3-review/.syns.yaml", Q3_REVIEW_IDENTITY);

    let first = publish(&e.fake, &copy, &e).await;

    assert!(
        matches!(
            first,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{first:?}"
    );
    assert_eq!(e.fake.head().1["q3-review/.syns.yaml"], Q3_REVIEW_IDENTITY);
    assert_eq!(read(&e.dir(), "q3-review/.syns.yaml"), Q3_PLAN_IDENTITY);

    let second = publish(&e.fake, &copy, &e).await;

    assert_eq!(
        written_paths(&second),
        vec!["q3-review/.syns.yaml".to_string()]
    );
    assert!(
        matches!(
            second,
            SyncOutcome::Synced {
                published: None,
                ..
            }
        ),
        "{second:?}"
    );
    assert_eq!(read(&e.dir(), "q3-review/.syns.yaml"), Q3_REVIEW_IDENTITY);

    let third = publish(&e.fake, &copy, &e).await;

    assert!(matches!(third, SyncOutcome::NoChanges), "{third:?}");
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert_eq!(e.fake.head().1["q3-review/.syns.yaml"], Q3_REVIEW_IDENTITY);
}

// SPEC u318 Tests, `sync_over_a_folder_already_holding_the_rewritten_identity_file_records_the_head`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_over_a_folder_already_holding_the_rewritten_identity_file_records_the_head() {
    let e = env().await;
    let h2 = moved_publication(&e);
    write_files(&e.dir(), &[("q3-review/.syns.yaml", Q3_REVIEW_IDENTITY)]);
    let copy = e.copy(&e.dir());

    let first = publish(&e.fake, &copy, &e).await;

    assert!(matches!(first, SyncOutcome::NoChanges), "{first:?}");
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h2.as_str()));
    assert_eq!(
        base_sha(&copy, "q3-review/.syns.yaml"),
        Some(blob_sha1(Q3_REVIEW_IDENTITY.as_bytes()))
    );

    write_files(&e.dir(), &[("b.md", "b\n")]);
    let second = publish(&e.fake, &copy, &e).await;

    assert!(
        matches!(
            second,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{second:?}"
    );
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["parentSha"], h2.as_str());
    assert!(copy.resolution().unwrap().is_none());
}

// SPEC u318 Tests, `a_head_at_the_base_commit_differing_only_in_an_excluded_path_publishes_at_once`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_at_the_base_commit_differing_only_in_an_excluded_path_publishes_at_once() {
    let e = env().await;
    let h1 = e.fake.commit(&[
        ("a.md", "a\n"),
        (".synsignore", "notes.md\n"),
        ("notes.md", "n\n"),
    ]);
    write_files(
        &e.dir(),
        &[
            ("a.md", "b\n"),
            (".synsignore", "notes.md\n"),
            ("notes.md", "n\n"),
        ],
    );
    let copy = e.copy(&e.dir());
    copy.record_base(
        &h1,
        HashMap::from([
            ("a.md".to_string(), blob_sha1(b"a\n")),
            (".synsignore".to_string(), blob_sha1(b"notes.md\n")),
            ("notes.md".to_string(), blob_sha1(b"old\n")),
        ]),
    )
    .unwrap();

    let outcome = publish(&e.fake, &copy, &e).await;

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let bodies = e.fake.push_bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["parentSha"], h1.as_str());
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(e.fake.head().1["a.md"], "b\n");
}

// ---- an interrupted preparation -------------------------------------------

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(readonly);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// Run `converge` in `mode` with `path` read-only, so its candidate write is
/// refused after the resolution is recorded, then make it writable again;
/// false where this process writes a read-only file anyway.
async fn refuse_preparation_at(
    e: &Env,
    copy: &WorkingCopy,
    path: &str,
    mode: ConvergeMode,
) -> bool {
    let target = copy.root.join(path);
    set_readonly(&target, true);
    if std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .is_ok()
    {
        set_readonly(&target, false);
        eprintln!("skipped: this process may write a read-only file");
        return false;
    }
    let failed = converge(&e.fake.client(), Some(TOKEN), copy, mode, e.opts()).await;
    set_readonly(&target, false);
    assert!(matches!(failed, Err(CliError::Io { .. })), "{failed:?}");
    assert!(copy.resolution().unwrap().unwrap().pending_writes.is_some());
    true
}

/// A publication past a head changing `a.md` on both sides and `r.md`
/// remotely, its write to `r.md` refused: the head, none where skipped.
async fn half_written_publication(e: &Env, dir: &Path, copy: &WorkingCopy) -> Option<String> {
    let h0 = e.fake.commit(&[("a.md", "a\nb\nc\n"), ("r.md", "r0\n")]);
    checkout(&e.fake, copy, &h0);
    write_files(dir, &[("a.md", "a\nL\nc\n")]);
    let h1 = e
        .fake
        .commit_changes(&[("a.md", Some("a\nR\nc\n")), ("r.md", Some("r1\n"))]);
    refuse_preparation_at(e, copy, "r.md", ConvergeMode::Publish)
        .await
        .then_some(h1)
}

/// A folder write refused after the resolution is recorded leaves the
/// candidate half-written; a continue finishes the preparation instead of
/// publishing the folder over the head's changes.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn continue_after_a_failed_preparation_write_publishes_nothing() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let Some(h1) = half_written_publication(&e, &dir, &copy).await else {
        return;
    };

    let outcome = continue_resolution(&client, TOKEN, &copy, e.opts())
        .await
        .unwrap();

    expect_resolution(outcome);
    assert!(
        e.fake.push_bodies().is_empty(),
        "the continue published a half-prepared folder: {:?}",
        e.fake.push_bodies()
    );
    assert_eq!(e.fake.head().0, h1);
    assert_eq!(read(&dir, "r.md"), "r1\n");
    assert!(read(&dir, "a.md").lines().any(|l| l == "<<<<<<< local"));
}

/// A re-run finishing a half-written preparation leaves a candidate that
/// already landed as it stands, rather than merging its markers again.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_resumed_preparation_keeps_a_candidate_that_already_landed() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let h0 = e
        .fake
        .commit(&[("a.md", "a\nb\nc\n"), ("b.md", "x\ny\nz\n")]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a\nL\nc\n"), ("b.md", "x\nL\nz\n")]);
    e.fake
        .commit_changes(&[("a.md", Some("a\nR\nc\n")), ("b.md", Some("x\nR\nz\n"))]);
    if !refuse_preparation_at(&e, &copy, "b.md", ConvergeMode::Publish).await {
        return;
    }
    let landed = "a\n<<<<<<< local\nL\n||||||| base\nb\n=======\nR\n>>>>>>> remote\nc\n";
    assert_eq!(read(&dir, "a.md"), landed);

    let resumed = expect_resolution(
        converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap(),
    );

    assert_eq!(read(&dir, "a.md"), landed);
    assert_eq!(
        read(&dir, "b.md"),
        "x\n<<<<<<< local\nL\n||||||| base\ny\n=======\nR\n>>>>>>> remote\nz\n"
    );
    assert_eq!(
        resumed.collisions,
        vec![
            ("a.md".to_string(), CollisionKind::ModifyModify),
            ("b.md".to_string(), CollisionKind::ModifyModify),
        ]
    );
    assert!(copy.resolution().unwrap().unwrap().pending_writes.is_none());
    assert_eq!(
        copy.content_bytes(&copy.local_snapshot().unwrap()["a.md"].clone().unwrap())
            .unwrap(),
        b"a\nL\nc\n".to_vec()
    );
    assert!(e.fake.push_bodies().is_empty());
}

/// A re-run finishing a half-written preparation keeps naming the
/// delete/modify candidate and the remote-only change that landed before
/// the refusal, although both now read as identical.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_resumed_preparation_keeps_the_summaries_of_its_landed_writes() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("d.md", "d0\n"), ("r.md", "r0\n"), ("z.md", "a\nb\nc\n")]);
    checkout(&e.fake, &copy, &h0);
    std::fs::remove_file(dir.join("d.md")).unwrap();
    write_files(&dir, &[("z.md", "a\nL\nc\n")]);
    e.fake.commit_changes(&[
        ("d.md", Some("d1\n")),
        ("r.md", Some("r1\n")),
        ("z.md", Some("a\nR\nc\n")),
    ]);
    let retrieval = ConvergeMode::Retrieve { overwrite: false };
    if !refuse_preparation_at(&e, &copy, "z.md", retrieval).await {
        return;
    }
    assert_eq!(read(&dir, "d.md"), "d1\n");
    assert_eq!(read(&dir, "r.md"), "r1\n");

    let resumed = expect_resolution(
        converge(&e.fake.client(), Some(TOKEN), &copy, retrieval, e.opts())
            .await
            .unwrap(),
    );

    assert!(
        resumed
            .collisions
            .contains(&("d.md".to_string(), CollisionKind::DeleteModify)),
        "{resumed:?}"
    );
    assert!(
        resumed.remote_paths.contains(&"r.md".to_string()),
        "{resumed:?}"
    );
    assert!(read(&dir, "z.md").lines().any(|l| l == "<<<<<<< local"));
}

/// A retrieval asked to overwrite writes the head over a half-written
/// candidate rather than finishing its preparation.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn overwrite_retrieval_replaces_a_half_written_candidate() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    if half_written_publication(&e, &dir, &copy).await.is_none() {
        return;
    }

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: true },
        e.opts(),
    )
    .await
    .unwrap();

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(read(&dir, "a.md"), "a\nR\nc\n");
    assert_eq!(read(&dir, "r.md"), "r1\n");
}

/// A half-written resolution past the round bound is finished and handed
/// to a person, not answered as resolution required.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_half_written_resolution_past_the_round_bound_requires_attention() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    if half_written_publication(&e, &dir, &copy).await.is_none() {
        return;
    }
    let mut standing = copy.resolution().unwrap().unwrap();
    standing.round = ROUND_BOUND + 1;
    copy.write_resolution(&standing).unwrap();

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap();

    match outcome {
        SyncOutcome::AttentionRequired(Some(resolution)) => {
            assert!(resolution.pending_writes.is_none(), "{resolution:?}")
        }
        other => panic!("expected AttentionRequired, got {other:?}"),
    }
    assert_eq!(read(&dir, "r.md"), "r1\n");
}

const PREPARER_ENV: &str = "SYNS_U256_PREPARER";
const KILLED_FILES: usize = 2000;

/// The preparer half runs in a child process re-running this test binary:
/// it converges the folder as a retrieval against the parent's fake, and
/// the parent kills it once the resolution is recorded, before the
/// preparation clears the writes it still owes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_preparation_killed_after_recording_its_resolution_is_finished_before_publishing() {
    if let Ok(spec) = std::env::var(PREPARER_ENV) {
        let spec: Value = serde_json::from_str(&spec).unwrap();
        let cache = PathBuf::from(spec["cache"].as_str().unwrap());
        let dir = PathBuf::from(spec["dir"].as_str().unwrap());
        let client = SynsClient::new(spec["uri"].as_str().unwrap()).unwrap();
        let copy = WorkingCopy::open(
            &syns_cli::config::StoreRoots::resolve(Some(&cache), &cache, &cache),
            "alice",
            "proj",
            &dir,
        )
        .unwrap();
        let _ = converge(
            &client,
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            opts_at(&cache),
        )
        .await;
        return;
    }

    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let client = e.fake.client();
    let names: Vec<String> = (1..=KILLED_FILES).map(|i| format!("f{i:04}.md")).collect();
    let mut h0_tree = vec![("a.md", "one\ntwo\nthree\n")];
    h0_tree.extend(names.iter().map(|n| (n.as_str(), "base\n")));
    let h0 = e.fake.commit(&h0_tree);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "one\nLOCAL two\nthree\n")]);
    let mut changes = vec![("a.md", Some("one\nREMOTE two\nthree\n"))];
    changes.extend(names.iter().map(|n| (n.as_str(), Some("remote\n"))));
    e.fake.commit_changes(&changes);

    let spec = json!({"uri": e.fake.uri, "cache": e.config.cache_dir(), "dir": dir}).to_string();
    let mut preparer = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "integration::convergence_test::a_preparation_killed_after_recording_its_resolution_is_finished_before_publishing",
            "--test-threads=1",
        ])
        .env(PREPARER_ENV, spec)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let recorded = copy.state_dir.join("resolution.json");
    let started = std::time::Instant::now();
    while !recorded.exists() {
        if let Some(status) = preparer.try_wait().unwrap() {
            panic!("the preparer exited {status} before recording a resolution");
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(120),
            "the preparer recorded no resolution"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let _ = preparer.kill();
    preparer.wait().unwrap();
    assert!(
        copy.resolution().unwrap().unwrap().pending_writes.is_some(),
        "the kill landed after the preparation finished, so nothing interrupted it"
    );
    let landed = names.iter().filter(|n| read(&dir, n) == "remote\n").count();
    println!("the kill landed with {landed} of {KILLED_FILES} remote-only writes taken");
    let recovery_id = copy.resolution().unwrap().unwrap().recovery_id;

    let rerun = expect_resolution(
        converge(
            &client,
            Some(TOKEN),
            &copy,
            ConvergeMode::Retrieve { overwrite: false },
            e.opts(),
        )
        .await
        .unwrap(),
    );

    assert_eq!(rerun.recovery_id, recovery_id);
    let unwritten: Vec<&String> = names
        .iter()
        .filter(|n| read(&dir, n) != "remote\n")
        .collect();
    assert!(
        unwritten.is_empty(),
        "the re-run left {} remote-only changes unwritten",
        unwritten.len()
    );
    assert!(read(&dir, "a.md").lines().any(|l| l == "<<<<<<< local"));
    assert_eq!(
        copy.content_bytes(&copy.local_snapshot().unwrap()["a.md"].clone().unwrap())
            .unwrap(),
        b"one\nLOCAL two\nthree\n".to_vec()
    );

    write_files(&dir, &[("a.md", "one\nLOCAL and REMOTE two\nthree\n")]);
    let outcome = continue_resolution(&client, TOKEN, &copy, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let (_, tree) = e.fake.head();
    let undone: Vec<&String> = names.iter().filter(|n| tree[*n] != "remote\n").collect();
    assert!(
        undone.is_empty(),
        "the continue undid {} remote changes",
        undone.len()
    );
    assert_eq!(tree["a.md"], "one\nLOCAL and REMOTE two\nthree\n");
}

// ---- a kill between a folder file's truncation and its write --------------

#[cfg(unix)]
const TORN_WRITER_ENV: &str = "SYNS_U256_TORN_WRITER";

/// The most bytes the torn writer may write to one file: above every state
/// file its run writes, below the head's `c.md`.
#[cfg(unix)]
const TORN_WRITE_LIMIT: u64 = 16 * 1024;

#[cfg(unix)]
fn torn_remote() -> String {
    "remote\n".repeat(TORN_WRITE_LIMIT as usize)
}

/// The writer half runs in a child process re-running the named test: it
/// converges the folder against the parent's fake and returns true.
#[cfg(unix)]
async fn run_as_torn_writer() -> bool {
    let Ok(spec) = std::env::var(TORN_WRITER_ENV) else {
        return false;
    };
    // This thread polls the run and so writes `c.md`; every other thread
    // keeps `SIGXFSZ` blocked as `stop_writer_mid_write` started the child.
    file_size_signal(libc::SIG_UNBLOCK);
    let spec: Value = serde_json::from_str(&spec).unwrap();
    let cache = PathBuf::from(spec["cache"].as_str().unwrap());
    let dir = PathBuf::from(spec["dir"].as_str().unwrap());
    if let Some(version) = spec["version"].as_str() {
        let config = Config::new(Some(spec["uri"].as_str().unwrap())).unwrap();
        let _ = cmd_pull(
            &config,
            &Output::new(true),
            Some(("alice".into(), "proj".into())),
            Some(dir.display().to_string()),
            Some(version.into()),
            false,
            false,
            None,
        )
        .await;
        return true;
    }
    let client = SynsClient::new(spec["uri"].as_str().unwrap()).unwrap();
    let copy = WorkingCopy::open(
        &syns_cli::config::StoreRoots::resolve(Some(&cache), &cache, &cache),
        "alice",
        "proj",
        &dir,
    )
    .unwrap();
    let mode = if spec["publish"].as_bool().unwrap() {
        ConvergeMode::Publish
    } else {
        ConvergeMode::Retrieve { overwrite: false }
    };
    let _ = converge(&client, Some(TOKEN), &copy, mode, opts_at(&cache)).await;
    true
}

/// A base holding `a.md`, `b.md`, `c.md` and `d.md`, and a head changing
/// all four, `c.md` past the torn writer's limit; `a.md` edited on disk
/// where `edited`, so the preparation records a resolution first.
#[cfg(unix)]
fn seed_torn_write(e: &Env, copy: &WorkingCopy, edited: bool) -> String {
    let h0 = e.fake.commit(&[
        ("a.md", "one\ntwo\nthree\n"),
        ("b.md", "base\n"),
        ("c.md", "base\n"),
        ("d.md", "base\n"),
    ]);
    checkout(&e.fake, copy, &h0);
    if edited {
        write_files(&copy.root, &[("a.md", "one\nLOCAL two\nthree\n")]);
    }
    let big = torn_remote();
    e.fake.commit_changes(&[
        ("a.md", Some("one\nREMOTE two\nthree\n")),
        ("b.md", Some("remote\n")),
        ("c.md", Some(big.as_str())),
        ("d.md", Some("remote\n")),
    ])
}

/// Run `converge` in a child process whose file size limit stops it with
/// `SIGXFSZ` once its write of `c.md` passes the limit — after the target
/// was opened for that write and before the write finished.
#[cfg(unix)]
async fn kill_mid_write(e: &Env, dir: &Path, test: &str, publish: bool) {
    stop_writer_mid_write(e, dir, test, json!({"publish": publish})).await;
}

/// `kill_mid_write` over a retrieval at `version` rather than a convergence.
#[cfg(unix)]
async fn kill_mid_version_write(e: &Env, dir: &Path, test: &str, version: &str) {
    stop_writer_mid_write(e, dir, test, json!({"version": version})).await;
}

/// A retrieval at a version killed part-way through writing `c.md` leaves
/// `c.md` as it stood, and its re-run writes the version's `c.md` and leaves
/// no write sibling.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_version_retrieval_killed_mid_write_leaves_the_file_as_it_stood() {
    if run_as_torn_writer().await {
        return;
    }
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h1 = seed_torn_write(&e, &copy, false);
    kill_mid_version_write(
        &e,
        &dir,
        "a_version_retrieval_killed_mid_write_leaves_the_file_as_it_stood",
        &h1,
    )
    .await;

    let rerun = pull_version(&e, &dir, &h1).await;

    assert!(rerun.is_ok(), "{rerun:?}");
    assert!(read(&dir, "c.md") == torn_remote());
    assert!(
        partial_writes(&dir).is_empty(),
        "{:?}",
        partial_writes(&dir)
    );
}

#[cfg(unix)]
async fn stop_writer_mid_write(e: &Env, dir: &Path, test: &str, run: Value) {
    use std::os::unix::process::ExitStatusExt;
    let mut spec = json!({
        "uri": e.fake.uri,
        "cache": e.config.cache_dir(),
        "dir": dir,
        "publish": false,
    });
    spec.as_object_mut()
        .unwrap()
        .extend(run.as_object().unwrap().clone());
    let spec = spec.to_string();
    let mut writer = tokio::process::Command::new(std::env::current_exe().unwrap());
    writer
        .args([
            "--exact",
            &format!("integration::convergence_test::{test}"),
            "--test-threads=1",
        ])
        .env(TORN_WRITER_ENV, spec)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: `setrlimit` and `pthread_sigmask` are async-signal-safe and
    // change the child alone.
    unsafe {
        writer.pre_exec(|| {
            // The kernel hands the over-limit write's `SIGXFSZ` to the
            // first thread not blocking it, which is not the writing thread
            // unless every other blocks it; delivered elsewhere, the writer
            // runs on past its failed write and removes the sibling.
            file_size_signal(libc::SIG_BLOCK);
            let limit = libc::rlimit {
                rlim_cur: TORN_WRITE_LIMIT as libc::rlim_t,
                rlim_max: TORN_WRITE_LIMIT as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let status = writer.status().await.unwrap();
    assert_eq!(
        status.signal(),
        Some(libc::SIGXFSZ),
        "the writer was not stopped part-way through a write: {status}"
    );
    assert_eq!(read(dir, "c.md"), "base\n");
    assert_eq!(partial_writes(dir).len(), 1, "{:?}", partial_writes(dir));
}

/// Block or unblock `SIGXFSZ` on the calling thread, every thread it
/// starts afterwards inheriting the mask.
#[cfg(unix)]
fn file_size_signal(how: libc::c_int) {
    // SAFETY: the set is initialised by `sigemptyset` before it is read.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGXFSZ);
        libc::pthread_sigmask(how, &set, std::ptr::null_mut());
    }
}

/// The folder siblings a write interrupted part-way leaves behind.
#[cfg(unix)]
fn partial_writes(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".syns-partial-"))
        .collect()
}

/// The re-run wrote every remote-only change, the one the kill tore
/// included, and names `a.md` alone as a collision.
#[cfg(unix)]
fn assert_torn_write_finished(dir: &Path, rerun: &Resolution) {
    let torn = read(dir, "c.md");
    assert!(
        torn == torn_remote(),
        "c.md holds {} bytes opening {:?}, not the head's remote-only change",
        torn.len(),
        torn.lines().take(2).collect::<Vec<_>>()
    );
    assert_eq!(read(dir, "b.md"), "remote\n");
    assert_eq!(read(dir, "d.md"), "remote\n");
    assert_eq!(
        rerun.collisions,
        vec![("a.md".to_string(), CollisionKind::ModifyModify)]
    );
    assert!(rerun.local_paths.is_empty(), "{:?}", rerun.local_paths);
    assert!(rerun.remote_paths.contains(&"c.md".to_string()));
    assert!(read(dir, "a.md").lines().any(|l| l == "<<<<<<< local"));
    assert!(partial_writes(dir).is_empty(), "{:?}", partial_writes(dir));
}

/// V3-08: a retrieval killed between `c.md`'s truncation and its write is
/// re-run, and writes the head's `c.md` rather than merging what the kill
/// left as a local edit.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_retrieval_killed_mid_write_writes_the_torn_file_on_its_rerun() {
    if run_as_torn_writer().await {
        return;
    }
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    seed_torn_write(&e, &copy, true);
    kill_mid_write(
        &e,
        &dir,
        "a_retrieval_killed_mid_write_writes_the_torn_file_on_its_rerun",
        false,
    )
    .await;
    assert!(copy.resolution().unwrap().unwrap().pending_writes.is_some());

    let retrieval = ConvergeMode::Retrieve { overwrite: false };
    let rerun = expect_resolution(
        converge(&e.fake.client(), Some(TOKEN), &copy, retrieval, e.opts())
            .await
            .unwrap(),
    );

    assert_torn_write_finished(&dir, &rerun);
}

/// V3-06: a sync killed between `c.md`'s truncation and its write is
/// followed by the next sync, which writes the head's `c.md` and publishes
/// nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_sync_killed_mid_write_writes_the_torn_file_on_the_next_sync() {
    if run_as_torn_writer().await {
        return;
    }
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    seed_torn_write(&e, &copy, true);
    kill_mid_write(
        &e,
        &dir,
        "a_sync_killed_mid_write_writes_the_torn_file_on_the_next_sync",
        true,
    )
    .await;
    assert!(copy.resolution().unwrap().unwrap().pending_writes.is_some());

    let rerun = expect_resolution(
        converge(
            &e.fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Publish,
            e.opts(),
        )
        .await
        .unwrap(),
    );

    assert_torn_write_finished(&dir, &rerun);
    assert!(e.fake.push_bodies().is_empty());
}

/// A retrieval with no local edit records no resolution before it writes;
/// killed between `c.md`'s truncation and its write, its re-run still
/// takes the head rather than reading the torn file as a local edit.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_retrieval_without_a_resolution_killed_mid_write_takes_the_head_on_its_rerun() {
    if run_as_torn_writer().await {
        return;
    }
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h1 = seed_torn_write(&e, &copy, false);
    kill_mid_write(
        &e,
        &dir,
        "a_retrieval_without_a_resolution_killed_mid_write_takes_the_head_on_its_rerun",
        false,
    )
    .await;
    assert!(copy.resolution().unwrap().is_none());

    let retrieval = ConvergeMode::Retrieve { overwrite: false };
    let outcome = converge(&e.fake.client(), Some(TOKEN), &copy, retrieval, e.opts())
        .await
        .unwrap();

    assert!(
        matches!(outcome, SyncOutcome::Synced { .. }),
        "{:?}",
        match &outcome {
            SyncOutcome::ResolutionRequired(r, _) => format!("resolution over {:?}", r.collisions),
            other => format!("{other:?}"),
        }
    );
    assert!(read(&dir, "c.md") == torn_remote());
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert!(
        partial_writes(&dir).is_empty(),
        "{:?}",
        partial_writes(&dir)
    );
}

/// A retrieval with no local edit killed mid-write leaves its write sibling
/// and no resolution; a forced publication then sends no sibling.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn forced_push_sends_no_partial_write_sibling() {
    if run_as_torn_writer().await {
        return;
    }
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    seed_torn_write(&e, &copy, false);
    kill_mid_write(
        &e,
        &dir,
        "forced_push_sends_no_partial_write_sibling",
        false,
    )
    .await;
    write_files(&dir, &[(".syns.yaml", IDENTITY)]);

    {
        let _cwd = CwdGuard::enter(&dir);
        let mut forced = push_args(None);
        forced.force = true;
        let _ = cmd_push(&e.config, &e.output, &forced).await;
    }

    let bodies = e.fake.push_bodies();
    assert!(!bodies.is_empty(), "the forced publication sent nothing");
    let sent: Vec<&str> = bodies
        .iter()
        .flat_map(|body| body["files"].as_array().unwrap())
        .filter_map(|file| file["path"].as_str())
        .filter(|path| {
            path.rsplit('/')
                .next()
                .unwrap()
                .starts_with(".syns-partial-")
        })
        .collect();
    assert!(sent.is_empty(), "{sent:?}");
}

const HOLDER_ENV: &str = "SYNS_U256_BASE_HOLDER";
const HOLDING: &str = "u256-holder: holding";
const HELD: &str = "u256-holder: read ";

/// The holder half runs in a child process re-running this test binary:
/// it opens the base, reports it holds it, waits for the parent's word,
/// then reads what its open handle still sees.
#[test]
fn state_write_replaces_a_base_another_process_holds_open() {
    if let Ok(path) = std::env::var(HOLDER_ENV) {
        let mut held = std::fs::File::open(&path).unwrap();
        println!("{HOLDING}");
        std::io::stdout().flush().unwrap();
        let mut word = String::new();
        std::io::stdin().read_line(&mut word).unwrap();
        let mut content = String::new();
        held.read_to_string(&mut content).unwrap();
        println!("{HELD}{}", content.replace('\n', " "));
        return;
    }

    let cache = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let copy = WorkingCopy::open(
        &syns_cli::config::StoreRoots::resolve(Some(cache.path()), cache.path(), cache.path()),
        "alice",
        "proj",
        folder.path(),
    )
    .unwrap();
    copy.record_base("h0-commit", HashMap::from([("a.md".into(), "1".into())]))
        .unwrap();

    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "integration::convergence_test::state_write_replaces_a_base_another_process_holds_open",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HOLDER_ENV, copy.state_dir.join("base.json"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(holder.stdout.take().unwrap()).lines();
    lines
        .by_ref()
        .map(|l| l.unwrap())
        .find(|l| l.contains(HOLDING))
        .expect("the holder never opened the base");

    let written = copy.record_base("h1-commit", HashMap::from([("a.md".into(), "2".into())]));

    holder.stdin.take().unwrap().write_all(b"read\n").unwrap();
    // Read the holder's output to its end, so its closing lines meet no
    // closed pipe.
    let rest: Vec<String> = lines.map(|l| l.unwrap()).collect();
    holder.wait().unwrap();
    let held = rest
        .iter()
        .find(|l| l.contains(HELD))
        .expect("the holder reported nothing");

    assert!(written.is_ok(), "{written:?}");
    assert_eq!(copy.base().unwrap().commit_sha(), Some("h1-commit"));
    assert!(held.contains("h0-commit"), "{held}");
    assert!(!held.contains("h1-commit"), "{held}");
}

// ---- u280: the budget at zero, and a text merge outside it --------------

fn opts_held_at(e: &Env, budget: u64) -> SmartPushOptions {
    SmartPushOptions {
        held: Some(HeldBytes::new(budget)),
        ..e.opts()
    }
}

/// SPEC u280 `a_zero_budget_snapshot_restores_the_same_bytes`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_zero_budget_snapshot_restores_the_same_bytes() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let base: &[u8] = b"\x89PNG\x00base";
    let local: &[u8] = b"\x89PNG\x00local";
    let head: &[u8] = b"\x89PNG\x00head";
    let h0 = e.fake.commit_bytes(&[
        (".syns.yaml", b"owner: alice\nname: proj\n"),
        ("image.png", base),
    ]);
    checkout(&e.fake, &copy, &h0);
    std::fs::write(dir.join("image.png"), local).unwrap();
    e.fake.commit_byte_changes(&[("image.png", Some(head))]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Publish,
        opts_held_at(&e, 0),
    )
    .await
    .unwrap();

    expect_resolution(outcome);
    let remote = copy.remote_snapshot().unwrap();
    let head_side = remote["image.png"].clone().unwrap();
    assert!(matches!(
        head_side,
        syns_cli::push::working_copy::SnapshotContent::Stored { .. }
    ));
    assert_eq!(copy.content_bytes(&head_side).unwrap(), head);

    discard_resolution(&copy).unwrap();

    assert_eq!(std::fs::read(dir.join("image.png")).unwrap(), local);
}

/// SPEC u280 `a_zero_budget_overwrite_snapshots_by_hash`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_zero_budget_overwrite_snapshots_by_hash() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit_bytes(&[
        (".syns.yaml", b"owner: alice\nname: proj\n"),
        ("image.png", b"\x89PNG\x00zero"),
        ("a.md", b"a\n"),
    ]);
    checkout(&e.fake, &copy, &h0);
    std::fs::write(dir.join("image.png"), b"\x89PNG\x00local").unwrap();
    std::fs::write(dir.join("a.md"), b"a local\n").unwrap();
    e.fake.commit_byte_changes(&[
        ("image.png", Some(b"\x89PNG\x00head")),
        ("a.md", Some(b"a head\n")),
    ]);

    let outcome = converge(
        &e.fake.client(),
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: true },
        opts_held_at(&e, 0),
    )
    .await
    .unwrap();

    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(
        std::fs::read(dir.join("image.png")).unwrap(),
        b"\x89PNG\x00head"
    );
    assert_eq!(std::fs::read(dir.join("a.md")).unwrap(), b"a head\n");
    let snapshot = copy.local_snapshot().unwrap();
    for (path, prior) in [
        ("image.png", &b"\x89PNG\x00local"[..]),
        ("a.md", &b"a local\n"[..]),
    ] {
        let content = snapshot[path].clone().unwrap();
        match &content {
            syns_cli::push::working_copy::SnapshotContent::Stored { stored } => {
                assert_eq!(
                    std::fs::read(copy.snapshot_content_dir().join(stored)).unwrap(),
                    prior,
                    "{path}"
                );
            }
            other => panic!("{path} was snapshotted inline: {other:?}"),
        }
    }
}

/// SPEC u280 `a_large_text_collision_merges_outside_the_budget`: two
/// copies of one working copy, a text collision past 11 MiB a side,
/// merged under the full budget in the first and under none in the
/// second, answer the same candidate.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_large_text_collision_merges_outside_the_budget() {
    let e = env().await;
    let line = |i: usize, tag: &str| format!("line {i:07} of the shared text {tag}\n");
    let base: String = (0..11_534_336 / 40).map(|i| line(i, "base")).collect();
    let mut base = base.into_bytes();
    base.resize(11_534_336, b'\n');
    let edit = |tag: &str| -> Vec<u8> {
        let mut bytes = base.clone();
        let mut tail = format!("{tag} changed this middle line\n").into_bytes();
        let middle = bytes.len() / 2 / 40 * 40;
        bytes.splice(middle..middle + 40, tail.drain(..));
        bytes.extend_from_slice(format!("{tag} appends a line past the base\n").as_bytes());
        bytes
    };
    let (local, head) = (edit("LOCAL"), edit("HEAD"));
    assert!(local.len() > 11 * 1024 * 1024 && head.len() > 11 * 1024 * 1024);
    let identity: &[u8] = b"owner: alice\nname: proj\n";
    let h0 = e
        .fake
        .commit_bytes(&[(".syns.yaml", identity), ("a.md", &base)]);
    e.fake.commit_byte_changes(&[("a.md", Some(&head))]);

    let mut merged = Vec::new();
    for budget in [syns_cli::push::collector::HELD_BYTES_BUDGET, 0] {
        let dir = tempfile::tempdir().unwrap();
        let copy = e.copy(dir.path());
        checkout(&e.fake, &copy, &h0);
        std::fs::write(dir.path().join("a.md"), &local).unwrap();

        let outcome = converge(
            &e.fake.client(),
            Some(TOKEN),
            &copy,
            ConvergeMode::Publish,
            opts_held_at(&e, budget),
        )
        .await
        .unwrap();

        expect_resolution(outcome);
        let text = std::fs::read(dir.path().join("a.md")).unwrap();
        let shown = String::from_utf8_lossy(&text);
        assert!(
            shown.contains("<<<<<<< local\n"),
            "budget {budget}: no markers"
        );
        assert!(shown.contains("LOCAL changed this middle line"));
        assert!(shown.contains("HEAD changed this middle line"));
        assert!(shown.contains(">>>>>>> remote"));
        merged.push(text);
    }
    assert!(merged[0] == merged[1], "the two candidates differ");
}

// ---- a checkout whose sync left markers in its root identity file ---------

/// SPEC u308 Tests preamble, `M`: a copy of `alice/proj` at `dir` holding
/// an empty `dir/sub`, against a fake and a config of its own, whose
/// `cmd_sync` from `dir` answered resolution required under `recovery`,
/// leaving `marked` in `dir/.syns.yaml`.
struct MarkedCheckout {
    fake: Fake,
    config: Config,
    _folder: tempfile::TempDir,
    dir: PathBuf,
    copy: WorkingCopy,
    recovery: String,
    h1: String,
    marked: Vec<u8>,
}

impl MarkedCheckout {
    fn sub(&self) -> PathBuf {
        self.dir.join("sub")
    }

    fn identity_bytes(&self) -> Vec<u8> {
        std::fs::read(self.dir.join(".syns.yaml")).unwrap()
    }
}

/// The exit-`4` refusal's outcome document, a panic naming any other
/// answer.
fn refusal_document(answer: Result<(), CliError>) -> Value {
    match answer {
        Err(CliError::SyncRefusal {
            document, exit: 4, ..
        }) => document,
        other => panic!("expected the exit-4 refusal, got {other:?}"),
    }
}

async fn marked_identity_checkout(e: &Env) -> MarkedCheckout {
    let fake = Fake::start().await;
    let config = Config::new(Some(&fake.uri)).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(folder.path()).unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let copy = e.copy(&dir);
    let h0 = fake.commit(&[("a.md", "a\n"), (".syns.yaml", IDENTITY)]);
    checkout(&fake, &copy, &h0);
    write_files(&dir, &[(".syns.yaml", IDENTITY_WITH_LOCAL_CHECK)]);
    let h1 = fake.commit_changes(&[(".syns.yaml", Some(IDENTITY_WITH_CHECK))]);

    let synced = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_sync(&config, &e.output, false).await
    };
    let document = refusal_document(synced);
    let recovery = document["resolution"]["recoveryId"]
        .as_str()
        .unwrap()
        .to_string();
    let marked = std::fs::read(dir.join(".syns.yaml")).unwrap();
    assert!(
        String::from_utf8_lossy(&marked)
            .lines()
            .any(|l| l.starts_with("<<<<<<< ")),
        "{}",
        String::from_utf8_lossy(&marked)
    );
    MarkedCheckout {
        fake,
        config,
        _folder: folder,
        dir,
        copy,
        recovery,
        h1,
        marked,
    }
}

// SPEC u308 Tests, `resolution_show_in_a_marked_checkout_renders_the_standing_resolution`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn resolution_show_in_a_marked_checkout_renders_the_standing_resolution() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let shown = {
        let _cwd = CwdGuard::enter(&m.sub());
        cmd_resolution(&m.config, &e.output, ResolutionAction::Show, false).await
    };

    let document = refusal_document(shown);
    assert_eq!(document["outcome"], "resolution_required", "{document}");
    assert_eq!(document["repo"], "alice/proj", "{document}");
    assert_eq!(
        document["resolution"]["recoveryId"],
        m.recovery.as_str(),
        "{document}"
    );
    assert!(
        document["resolution"]["collisions"]
            .as_array()
            .unwrap()
            .contains(&json!({"path": ".syns.yaml", "kind": "modify_modify"})),
        "{document}"
    );
    assert!(
        document["markers"].get(".syns.yaml").is_some(),
        "{document}"
    );
}

// SPEC u308 Tests, `resolution_continue_in_a_marked_checkout_publishes_nothing`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn resolution_continue_in_a_marked_checkout_publishes_nothing() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let continued = {
        let _cwd = CwdGuard::enter(&m.sub());
        cmd_resolution(&m.config, &e.output, ResolutionAction::Continue, false).await
    };

    let document = refusal_document(continued);
    assert_eq!(document["outcome"], "resolution_required", "{document}");
    assert_eq!(
        document["resolution"]["recoveryId"],
        m.recovery.as_str(),
        "{document}"
    );
    assert!(m.fake.push_bodies().is_empty());
    assert_eq!(m.identity_bytes(), m.marked);
}

// SPEC u308 Tests, `resolution_discard_in_a_marked_checkout_restores_the_local_edit`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn resolution_discard_in_a_marked_checkout_restores_the_local_edit() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let discarded = {
        let _cwd = CwdGuard::enter(&m.sub());
        cmd_resolution(&m.config, &e.output, ResolutionAction::Discard, false).await
    };

    assert!(discarded.is_ok(), "{discarded:?}");
    assert_eq!(read(&m.dir, ".syns.yaml"), IDENTITY_WITH_LOCAL_CHECK);
    assert_eq!(read(&m.dir, "a.md"), "a\n");
    assert!(m.copy.resolution().unwrap().is_none());
}

// SPEC u308 Tests, `sync_in_a_marked_checkout_answers_the_standing_resolution`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_in_a_marked_checkout_answers_the_standing_resolution() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let synced = {
        let _cwd = CwdGuard::enter(&m.sub());
        cmd_sync(&m.config, &e.output, false).await
    };

    let document = refusal_document(synced);
    assert_eq!(document["outcome"], "resolution_required", "{document}");
    assert_eq!(
        document["resolution"]["recoveryId"],
        m.recovery.as_str(),
        "{document}"
    );
    assert!(m.fake.push_bodies().is_empty());
    assert_eq!(m.fake.head().0, m.h1);
}

// SPEC u308 Tests, `bare_pull_in_a_marked_checkout_answers_the_standing_resolution`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn bare_pull_in_a_marked_checkout_answers_the_standing_resolution() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let pulled = {
        let _cwd = CwdGuard::enter(&m.sub());
        cmd_pull(&m.config, &e.output, None, None, None, false, false, None).await
    };

    let document = refusal_document(pulled);
    assert_eq!(
        document["resolution"]["recoveryId"],
        m.recovery.as_str(),
        "{document}"
    );
    assert_eq!(m.identity_bytes(), m.marked);
    assert_eq!(read(&m.dir, "a.md"), "a\n");
}

// SPEC u308 Tests, `status_in_a_marked_checkout_reads_its_repository`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn status_in_a_marked_checkout_reads_its_repository() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let status = {
        let _cwd = CwdGuard::enter(&m.sub());
        cmd_status(&m.config, &e.output, false).await
    };

    assert!(status.is_ok(), "{status:?}");
}

// SPEC u308 Tests, `reading_verbs_in_a_marked_checkout_resolve_its_repository`.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn reading_verbs_in_a_marked_checkout_resolve_its_repository() {
    let e = env().await;
    let m = marked_identity_checkout(&e).await;

    let resolved = resolve_scoped_or_skip(&m.sub(), true, &e.output).unwrap();

    assert_eq!(resolved, Some(("alice".into(), "proj".into(), None)));
}

// ---- a marked root identity file while no resolution stands --------------

/// u308 round 2, ruled: a root identity file a git merge marked, its block
/// labelled other than a convergence's `local`, over `I`.
const IDENTITY_MERGE_MARKED: &str = "owner: alice\nname: proj\n<<<<<<< HEAD\nchecks:\n  - make local\n=======\nchecks:\n  - exit 0\n>>>>>>> feature\n";

/// A copy of `alice/proj` at the environment's folder, checked out at a
/// base holding `a.md`, `sub/b.md` and `I`, whose `.syns.yaml` then reads
/// `IDENTITY_MERGE_MARKED` with `a.md` edited, and no resolution standing.
fn merge_marked_checkout(e: &Env) -> (PathBuf, WorkingCopy, String) {
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[
        ("a.md", "a\n"),
        ("sub/b.md", "b\n"),
        (".syns.yaml", IDENTITY),
    ]);
    checkout(&e.fake, &copy, &h0);
    write_files(
        &dir,
        &[(".syns.yaml", IDENTITY_MERGE_MARKED), ("a.md", "a1\n")],
    );
    assert!(copy.resolution().unwrap().is_none());
    (dir, copy, h0)
}

/// The malformed-file refusal's line, a panic naming any other answer.
fn malformed_refusal(answer: Result<(), CliError>) -> String {
    let line = match answer {
        Err(CliError::SyncRefusal { line, .. }) => line,
        Err(err) => err.to_string(),
        Ok(()) => panic!("expected the malformed-file refusal, got Ok"),
    };
    assert!(line.contains("invalid .syns.yaml: "), "{line}");
    line
}

/// Nothing published, the head still at the base, and the marked file
/// as written.
fn published_nothing(e: &Env, dir: &Path, h0: &str) {
    assert!(e.fake.push_bodies().is_empty());
    assert_eq!(e.fake.head().0, h0);
    assert_eq!(read(dir, ".syns.yaml"), IDENTITY_MERGE_MARKED);
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_refuses_a_merge_marked_root_identity_while_no_resolution_stands() {
    let e = env().await;
    let (dir, _copy, h0) = merge_marked_checkout(&e);

    let synced = {
        let _cwd = CwdGuard::enter(&dir.join("sub"));
        cmd_sync(&e.config, &e.output, false).await
    };

    malformed_refusal(synced);
    published_nothing(&e, &dir, &h0);
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn bare_push_refuses_a_merge_marked_root_identity_while_no_resolution_stands() {
    let e = env().await;
    let (dir, _copy, h0) = merge_marked_checkout(&e);

    let pushed = {
        let _cwd = CwdGuard::enter(&dir.join("sub"));
        cmd_push(&e.config, &e.output, &push_args(None)).await
    };

    malformed_refusal(pushed);
    published_nothing(&e, &dir, &h0);
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn forced_or_scoped_push_refuses_a_merge_marked_root_identity() {
    let e = env().await;
    let (dir, _copy, h0) = merge_marked_checkout(&e);
    write_files(&dir, &[("sub/b.md", "b1\n")]);

    let _cwd = CwdGuard::enter(&dir);
    let mut forced = push_args(None);
    forced.force = true;
    let forced = cmd_push(&e.config, &e.output, &forced).await;
    let scoped = cmd_push(&e.config, &e.output, &push_args(Some(dir.join("sub")))).await;

    malformed_refusal(forced);
    malformed_refusal(scoped);
    published_nothing(&e, &dir, &h0);
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn continue_refuses_a_merge_marked_root_identity_while_no_resolution_stands() {
    let e = env().await;
    let (dir, _copy, h0) = merge_marked_checkout(&e);

    let continued = {
        let _cwd = CwdGuard::enter(&dir.join("sub"));
        cmd_resolution(&e.config, &e.output, ResolutionAction::Continue, false).await
    };

    malformed_refusal(continued);
    published_nothing(&e, &dir, &h0);
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn sync_or_continue_resuming_an_outbox_refuses_a_merge_marked_root_identity() {
    let e = env().await;
    let (dir, copy, h0) = merge_marked_checkout(&e);
    copy.write_outbox(&Outbox {
        parent_commit: Some(h0.clone()),
        tree: folder_hashes(&dir),
    })
    .unwrap();

    let _cwd = CwdGuard::enter(&dir.join("sub"));
    let synced = cmd_sync(&e.config, &e.output, false).await;
    let continued = cmd_resolution(&e.config, &e.output, ResolutionAction::Continue, false).await;

    malformed_refusal(synced);
    malformed_refusal(continued);
    published_nothing(&e, &dir, &h0);
    assert!(copy.outbox().unwrap().is_some());
}

// u308 CR2-1: a retrieval resuming an interrupted publication publishes,
// so it refuses the marked root identity file as a publication does.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn bare_pull_resuming_an_outbox_refuses_a_merge_marked_root_identity() {
    let e = env().await;
    let (dir, copy, h0) = merge_marked_checkout(&e);
    copy.write_outbox(&Outbox {
        parent_commit: Some(h0.clone()),
        tree: folder_hashes(&dir),
    })
    .unwrap();

    let pulled = {
        let _cwd = CwdGuard::enter(&dir.join("sub"));
        cmd_pull(&e.config, &e.output, None, None, None, false, false, None).await
    };

    malformed_refusal(pulled);
    published_nothing(&e, &dir, &h0);
}

// ---- issue 270 (D-155): a root identity file corrected to name the copy's
// own repository, where the head's file names another, is local work.

/// A root identity file naming another repository: a fork's checkout
/// whose retrieval took the template's file.
const TEMPLATE_IDENTITY: &str = "owner: tmpl\nname: template\nchecks:\n  - exit 0\n";

/// Head files that answer no identity naming the bound repository:
/// another repository's, one naming the bound owner with another name,
/// unparseable, not a mapping, the folder form, and not UTF-8.
const FOREIGN_HEAD_FILES: [&[u8]; 6] = [
    TEMPLATE_IDENTITY.as_bytes(),
    b"owner: alice\nname: other\n",
    b"owner: [alice\nname: proj\n",
    b"- owner\n- alice\n",
    b"holder: alice/proj\npath: q\n",
    b"owner: alice\nname: proj\xff\n",
];

/// `e.fake`'s head `h1` holding `a.md` beside `.syns.yaml` reading
/// `head_identity`, checked out at a fresh folder as its base, and
/// `.syns.yaml` then corrected by hand to read `local`.
fn corrected_checkout(e: &Env, head_identity: &[u8], local: &str) -> (PathBuf, String) {
    let dir = std::fs::canonicalize(e.dir()).unwrap();
    let h1 = e
        .fake
        .commit_bytes(&[("a.md", b"a\n"), (".syns.yaml", head_identity)]);
    checkout(&e.fake, &e.copy(&dir), &h1);
    write_files(&dir, &[(".syns.yaml", local)]);
    (dir, h1)
}

// Issue 270 Expected row 1 (and row 4 for the head files that do not
// parse): `syns push` publishes the corrected file, keeps it, and a
// second push finds nothing to publish.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn push_publishes_an_identity_file_corrected_over_another_repositorys() {
    for head_identity in FOREIGN_HEAD_FILES {
        for local in [IDENTITY, "owner: Alice\nname: Proj\n"] {
            let e = env().await;
            let label = format!("{:?} -> {local:?}", String::from_utf8_lossy(head_identity));
            let (dir, h1) = corrected_checkout(&e, head_identity, local);

            let pushed = {
                let _cwd = CwdGuard::enter(&dir);
                cmd_push(&e.config, &e.output, &push_args(None)).await
            };

            assert!(pushed.is_ok(), "{label}: {pushed:?}");
            assert_eq!(e.fake.push_bodies().len(), 1, "{label}");
            let (published, tree) = e.fake.head();
            assert_ne!(published, h1, "{label}");
            assert_eq!(tree[".syns.yaml"], local, "{label}");
            assert_eq!(tree["a.md"], "a\n", "{label}");
            assert_eq!(read(&dir, ".syns.yaml"), local, "{label}");

            let again = {
                let _cwd = CwdGuard::enter(&dir);
                cmd_push(&e.config, &e.output, &push_args(None)).await
            };
            assert!(again.is_ok(), "{label}: {again:?}");
            assert_eq!(e.fake.push_bodies().len(), 1, "{label}");
            assert_eq!(e.fake.head().0, published, "{label}");
            assert_eq!(read(&dir, ".syns.yaml"), local, "{label}");
        }
    }
}

// Issue 270 Expected row 2: `syns pull` keeps the corrected file, status
// reads it as local work, and `syns sync` publishes it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn pull_keeps_and_sync_publishes_an_identity_file_corrected_over_another_repositorys() {
    for head_identity in FOREIGN_HEAD_FILES {
        let e = env().await;
        let label = format!("{:?}", String::from_utf8_lossy(head_identity));
        let (dir, h1) = corrected_checkout(&e, head_identity, IDENTITY);

        let pulled = {
            let _cwd = CwdGuard::enter(&dir);
            cmd_pull(&e.config, &e.output, None, None, None, false, false, None).await
        };
        assert!(pulled.is_ok(), "{label}: {pulled:?}");
        assert_eq!(read(&dir, ".syns.yaml"), IDENTITY, "{label}");
        assert!(e.fake.push_bodies().is_empty(), "{label}");
        assert_eq!(
            working_copy_state(&e.fake.client(), Some(TOKEN), &e.copy(&dir))
                .await
                .unwrap(),
            WorkingCopyState::LocalChanges,
            "{label}"
        );

        let synced = {
            let _cwd = CwdGuard::enter(&dir);
            cmd_sync(&e.config, &e.output, false).await
        };

        assert!(synced.is_ok(), "{label}: {synced:?}");
        assert_eq!(e.fake.push_bodies().len(), 1, "{label}");
        let (published, tree) = e.fake.head();
        assert_ne!(published, h1, "{label}");
        assert_eq!(tree[".syns.yaml"], IDENTITY, "{label}");
        assert_eq!(read(&dir, ".syns.yaml"), IDENTITY, "{label}");
        assert_eq!(
            working_copy_state(&e.fake.client(), Some(TOKEN), &e.copy(&dir))
                .await
                .unwrap(),
            WorkingCopyState::Converged,
            "{label}"
        );
    }
}

// Issue 270 rows 1-2 under the convergence itself: a retrieval of either
// overwrite-free kind keeps the corrected file and records no base over
// it; a publication sends it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn converge_reads_an_identity_file_corrected_over_another_repositorys_as_local_work() {
    let e = env().await;
    for head_identity in FOREIGN_HEAD_FILES {
        let label = format!("{:?}", String::from_utf8_lossy(head_identity));
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let copy = e.copy(folder.path());
        let h1 = fake.commit_bytes(&[("a.md", b"a\n"), (".syns.yaml", head_identity)]);
        checkout(&fake, &copy, &h1);
        write_files(folder.path(), &[(".syns.yaml", IDENTITY)]);

        let kept = retrieve(&fake, &copy, false, &e).await;
        assert!(
            !matches!(&kept, SyncOutcome::Synced { written, .. }
                if written.contains(&".syns.yaml".to_string())),
            "{label}: {kept:?}"
        );
        assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY, "{label}");
        assert_eq!(
            base_identity_entry(&copy),
            Some(blob_sha1(head_identity)),
            "{label}"
        );

        let outcome = publish(&fake, &copy, &e).await;

        assert!(
            matches!(
                &outcome,
                SyncOutcome::Synced {
                    published: Some(_),
                    ..
                }
            ),
            "{label}: {outcome:?}"
        );
        assert_eq!(fake.head().1[".syns.yaml"], IDENTITY, "{label}");
        assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY, "{label}");
    }
}

// Issue 270 row 3 (u306 kept): the head's file naming the bound
// repository with more keys still takes the bare identity text's place,
// under either mode, publishing nothing; the corrected file of a
// repository whose name starts with a digit is read alike.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn the_head_file_of_the_bound_repository_still_replaces_the_identity_text() {
    let e = env().await;
    for name in ["proj", "9proj"] {
        for publishing in [false, true] {
            let label = format!("{name}, publishing {publishing}");
            let fake = Fake::start().await;
            let folder = tempfile::tempdir().unwrap();
            let copy = WorkingCopy::open(e.config.stores(), "alice", name, folder.path()).unwrap();
            let rich = format!("owner: alice\nname: {name}\nchecks:\n  - exit 0\n");
            let h1 = fake.commit(&[("a.md", "a\n"), (".syns.yaml", &rich)]);
            checkout(&fake, &copy, &h1);
            write_files(
                folder.path(),
                &[(".syns.yaml", &format!("owner: alice\nname: {name}\n"))],
            );

            let outcome = if publishing {
                publish(&fake, &copy, &e).await
            } else {
                retrieve(&fake, &copy, false, &e).await
            };

            assert!(
                written_paths(&outcome).contains(&".syns.yaml".to_string()),
                "{label}: {outcome:?}"
            );
            assert!(fake.push_bodies().is_empty(), "{label}");
            assert_eq!(read(folder.path(), ".syns.yaml"), rich, "{label}");
        }
    }
}

// Issue 270: finishing a half-written preparation reads the corrected
// file as local work alike (`finish_preparation`'s read).
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn finishing_a_half_written_preparation_keeps_an_identity_file_corrected_over_another_repositorys()
 {
    let e = env().await;
    for mode in [
        ConvergeMode::Retrieve { overwrite: false },
        ConvergeMode::Publish,
    ] {
        let fake = Fake::start().await;
        let folder = tempfile::tempdir().unwrap();
        let copy = e.copy(folder.path());
        let h1 = fake.commit(&[("a.md", "a\n"), (".syns.yaml", TEMPLATE_IDENTITY)]);
        checkout(&fake, &copy, &h1);
        write_files(folder.path(), &[(".syns.yaml", IDENTITY)]);
        let mut half_written = dummy_resolution(&h1);
        half_written.base_commit = Some(h1.clone());
        half_written.pending_writes = Some(BTreeMap::from([(
            "a.md".to_string(),
            Some(blob_sha1(b"a\n")),
        )]));
        copy.write_resolution(&half_written).unwrap();

        let outcome = converge(&fake.client(), Some(TOKEN), &copy, mode, e.opts())
            .await
            .unwrap();

        // A retrieval holds the person's file out of its comparison; a
        // publication lists it as local work. Neither takes the head's.
        let resolution = expect_resolution(outcome);
        let identity = ".syns.yaml".to_string();
        assert!(
            !resolution.remote_paths.contains(&identity)
                && resolution.collisions.iter().all(|(p, _)| *p != identity)
                && (mode != ConvergeMode::Publish || resolution.local_paths.contains(&identity)),
            "{mode:?}: {resolution:?}"
        );
        assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY, "{mode:?}");
        assert!(fake.push_bodies().is_empty(), "{mode:?}");
    }
}

// Issue 270: a publication the head's move refused recomputes over the
// newest head reading the corrected file as local work (`guard_refused`'s
// read), and never takes the other repository's file over it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_refused_publication_keeps_an_identity_file_corrected_over_another_repositorys() {
    let e = env().await;
    let (dir, _h1) = corrected_checkout(&e, TEMPLATE_IDENTITY.as_bytes(), IDENTITY);
    e.fake.move_head_before_next_push(&[("z.md", Some("z\n"))]);

    let outcome = publish(&e.fake, &e.copy(&dir), &e).await;

    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY, "{outcome:?}");
    match &outcome {
        SyncOutcome::Synced {
            published: Some(_), ..
        } => assert_eq!(e.fake.head().1[".syns.yaml"], IDENTITY),
        SyncOutcome::ResolutionRequired(resolution, _) => assert!(
            resolution.local_paths.contains(&".syns.yaml".to_string()),
            "{resolution:?}"
        ),
        other => panic!("expected a publication or a resolution, got {other:?}"),
    }
    let first = e.fake.push_bodies();
    assert_eq!(
        body_content(&first[0], ".syns.yaml"),
        Some(IDENTITY),
        "{first:?}"
    );
}

// Issue 270 M2: the head-file read is resent over a brief outage, as
// content reads are, rather than ending the run.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn the_head_identity_read_is_resent_over_a_dropped_answer() {
    let e = env().await;
    let (dir, h1) = corrected_checkout(&e, TEMPLATE_IDENTITY.as_bytes(), IDENTITY);
    e.fake.drop_next_raw(".syns.yaml");

    let pushed = {
        let _cwd = CwdGuard::enter(&dir);
        cmd_push(&e.config, &e.output, &push_args(None)).await
    };

    assert!(pushed.is_ok(), "{pushed:?}");
    assert_eq!(e.fake.raw_reads(".syns.yaml", &h1), 2);
    assert_eq!(e.fake.push_bodies().len(), 1);
    assert_eq!(e.fake.head().1[".syns.yaml"], IDENTITY);
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY);
}

// Issue 270 M1 (`take_in_disjoint_move`'s read): the person corrects the
// identity file while a reviewed continue's send is out, and the head
// moves on a path the review left alone. The take-in keeps the correction
// as local work written since the review — it goes back for review rather
// than being replaced by the other repository's file — and the next
// continue publishes it.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_correction_while_a_disjoint_move_is_taken_in_stands_and_publishes() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[
        ("a.md", "a\nb\nc\n"),
        ("z.md", "z0\n"),
        (".syns.yaml", TEMPLATE_IDENTITY),
    ]);
    checkout(&e.fake, &copy, &h0);
    write_files(&dir, &[("a.md", "a\nL\nc\n")]);
    e.fake.commit_changes(&[("a.md", Some("a\nR\nc\n"))]);
    expect_resolution(publish(&e.fake, &copy, &e).await);
    write_files(&dir, &[("a.md", "a\nL and R\nc\n")]);
    e.fake.move_head_before_next_push(&[("z.md", Some("z2\n"))]);
    e.fake
        .write_on_next_push(dir.join(".syns.yaml"), IDENTITY.as_bytes());

    let outcome = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let identity = ".syns.yaml".to_string();
    let fresh = expect_resolution(outcome);
    assert!(fresh.local_paths.contains(&identity), "{fresh:?}");
    assert!(!fresh.remote_paths.contains(&identity), "{fresh:?}");
    assert!(fresh.reviewed_tree.is_none(), "{fresh:?}");
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY);
    assert_eq!(read(&dir, "z.md"), "z2\n");
    assert_eq!(e.fake.push_bodies().len(), 1);

    let again = continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
        .await
        .unwrap();

    let published = published_sha(again);
    let (head, tree) = e.fake.head();
    assert_eq!(head, published);
    assert_eq!(tree[".syns.yaml"], IDENTITY);
    assert_eq!(tree["a.md"], "a\nL and R\nc\n");
    assert_eq!(tree["z.md"], "z2\n");
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY);
}

// Issue 270 M3: the base names no `.syns.yaml` (a fresh retrieval wrote
// the identity text), and the head later gains one naming another
// repository. A retrieval keeps the local identity file, holding it out;
// a publication finds an add/add collision on it, marks the file with
// both sides and publishes nothing. Neither re-addresses the checkout.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_head_gaining_another_repositorys_identity_file_does_not_replace_the_written_one() {
    let e = env().await;
    let identity = ".syns.yaml".to_string();

    let (fake, folder, copy, h1) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        IDENTITY,
        &[(".syns.yaml", Some(TEMPLATE_IDENTITY))],
    )
    .await;
    let kept = retrieve(&fake, &copy, false, &e).await;
    assert!(!written_paths(&kept).contains(&identity), "{kept:?}");
    assert_eq!(read(folder.path(), ".syns.yaml"), IDENTITY);
    assert_eq!(copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(base_identity_entry(&copy), None);

    let (fake, folder, copy, h1) = identity_setup(
        &e,
        &[("a.md", "a\n")],
        IDENTITY,
        &[(".syns.yaml", Some(TEMPLATE_IDENTITY))],
    )
    .await;
    let resolution = expect_resolution(publish(&fake, &copy, &e).await);
    assert!(
        names_collision(&resolution, ".syns.yaml", "add_add"),
        "{resolution:?}"
    );
    assert!(fake.push_bodies().is_empty());
    assert_eq!(fake.head().0, h1);
    // The collision's markers stand in the file as for any add/add text
    // collision; its local side still names the copy's repository, so the
    // checkout resolves as before.
    let marked = read(folder.path(), ".syns.yaml");
    assert!(
        marked.starts_with(&format!("<<<<<<< local\n{IDENTITY}"))
            && marked.contains(TEMPLATE_IDENTITY),
        "{marked:?}"
    );
    let resolved = syns_cli::repo::syns_yaml::read_syns_yaml(folder.path())
        .unwrap()
        .unwrap();
    assert_eq!(
        (resolved.owner.as_deref(), resolved.name.as_str()),
        (Some("alice"), "proj")
    );
}

// Issue 173: a directory re-created at the path of a removed working copy
// begins a working copy of its own, so a retrieval into it takes every
// head path rather than reading each path it lacks as removed locally —
// against a head moved past the removed copy's base and an unmoved one.
async fn re_created_directory_retrieval(move_head: bool) {
    let e = env().await;
    let folder = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(folder.path()).unwrap().join("nwout");
    e.fake.commit(&[("a.md", "a0\n"), ("b.md", "b0\n")]);
    let pull = || {
        cmd_pull(
            &e.config,
            &e.output,
            Some(("alice".into(), "proj".into())),
            Some(dir.display().to_string()),
            None,
            false,
            false,
            None,
        )
    };
    let first = pull().await;
    assert!(first.is_ok(), "{first:?}");
    assert_eq!(read(&dir, "a.md"), "a0\n");

    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    if move_head {
        e.fake.commit_changes(&[("c.md", Some("c1\n"))]);
    }

    let second = pull().await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(read(&dir, "a.md"), "a0\n");
    assert_eq!(read(&dir, "b.md"), "b0\n");
    if move_head {
        assert_eq!(read(&dir, "c.md"), "c1\n");
    }
    assert_eq!(read(&dir, ".syns.yaml"), IDENTITY);
    let copy = e.copy(&dir);
    assert!(copy.resolution().unwrap().is_none());
    assert_eq!(
        working_copy_state(&e.fake.client(), Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );
    assert!(e.fake.push_bodies().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_into_a_re_created_directory_past_a_moved_head_takes_every_head_path() {
    re_created_directory_retrieval(true).await;
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn retrieval_into_a_re_created_directory_at_an_unmoved_head_takes_every_head_path() {
    re_created_directory_retrieval(false).await;
}

// cli-checkouts-on-this-machine, rows M3 and M4: a checkout moved by hand
// within its file system keeps its base and its pending resolution at the
// new path, so the first command run there meets them as the unmoved
// checkout would.

/// A checkout of `alice/proj` pulled to `<scratch>/p` from `files`, the
/// scratch folder beside it.
async fn pulled_to_p(e: &Env, files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, String) {
    let scratch = tempfile::tempdir().unwrap();
    let p = std::fs::canonicalize(scratch.path()).unwrap().join("p");
    let h0 = e.fake.commit(files);
    let pulled = cmd_pull(
        &e.config,
        &e.output,
        Some(("alice".into(), "proj".into())),
        Some(p.display().to_string()),
        None,
        false,
        false,
        None,
    )
    .await;
    assert!(pulled.is_ok(), "{pulled:?}");
    (scratch, p, h0)
}

/// Whether the file system answers a folder's birth time: where it does
/// not, a moved folder is not recognised.
fn births_known(dir: &Path) -> bool {
    std::fs::metadata(dir)
        .and_then(|meta| meta.created())
        .is_ok()
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_checkout_moved_by_hand_syncs_against_its_recorded_base() {
    let e = env().await;
    let (_scratch, p, h0) =
        pulled_to_p(&e, &[("a.md", "a0\n"), ("b.md", "b0\n"), ("c.md", "c0\n")]).await;
    if !births_known(&p) {
        return;
    }
    write_files(&p, &[("a.md", "a local\n"), ("new.md", "new\n")]);
    e.fake
        .commit_changes(&[("b.md", Some("b remote\n")), ("c.md", None)]);
    let q = p.with_file_name("q");
    std::fs::rename(&p, &q).unwrap();

    let synced = {
        let _cwd = CwdGuard::enter(&q);
        cmd_sync(&e.config, &e.output, false).await
    };
    let document = refusal_document(synced);
    let resolution = &document["resolution"];
    assert_eq!(resolution["baseCommit"], json!(h0), "{document}");
    assert_eq!(
        resolution["localPaths"],
        json!(["a.md", "new.md"]),
        "{document}"
    );
    assert_eq!(
        resolution["remotePaths"],
        json!(["b.md", "c.md"]),
        "{document}"
    );
    assert_eq!(resolution["collisions"], json!([]), "{document}");
    assert!(e.fake.push_bodies().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_checkout_moved_by_hand_keeps_its_pending_resolution() {
    let e = env().await;
    let (_scratch, p, _) = pulled_to_p(&e, &[("a.md", "a0\n")]).await;
    if !births_known(&p) {
        return;
    }
    write_files(&p, &[("a.md", "a local\n")]);
    e.fake.commit_changes(&[("a.md", Some("a remote\n"))]);
    let prepared = {
        let _cwd = CwdGuard::enter(&p);
        cmd_sync(&e.config, &e.output, false).await
    };
    let recovery = refusal_document(prepared)["resolution"]["recoveryId"]
        .as_str()
        .unwrap()
        .to_string();
    let q = p.with_file_name("q");
    std::fs::rename(&p, &q).unwrap();

    let shown = {
        let _cwd = CwdGuard::enter(&q);
        cmd_resolution(&e.config, &e.output, ResolutionAction::Show, false).await
    };
    assert_eq!(
        refusal_document(shown)["resolution"]["recoveryId"],
        json!(recovery)
    );
    let synced = {
        let _cwd = CwdGuard::enter(&q);
        cmd_sync(&e.config, &e.output, false).await
    };
    assert_eq!(
        refusal_document(synced)["resolution"]["recoveryId"],
        json!(recovery)
    );
    let marked = read(&q, "a.md");
    assert_eq!(
        marked.lines().filter(|l| l.starts_with("<<<<<<< ")).count(),
        1,
        "{marked}"
    );
    assert!(e.fake.push_bodies().is_empty());
}

// Verify D2: a pull in a folder is a use of it, one that downloads
// nothing too: it restamps the copy, which orders the checkouts listed.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn a_pull_that_changes_nothing_restamps_the_copy() {
    let e = env().await;
    let (_scratch, p, _) = pulled_to_p(&e, &[("a.md", "a0\n")]).await;
    let stamp =
        || std::fs::read_to_string(e.copy(&p).state_dir.join("state.stamp")).expect("a stamp");
    let pull_here = || async {
        let _cwd = CwdGuard::enter(&p);
        cmd_pull(&e.config, &e.output, None, None, None, false, false, None).await
    };
    // The first pull after the retrieval may still record what it read;
    // the one after it has nothing left to write.
    let settled = pull_here().await;
    assert!(settled.is_ok(), "{settled:?}");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let before = stamp();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let pulled = pull_here().await;
    assert!(pulled.is_ok(), "{pulled:?}");
    assert_ne!(stamp(), before);
}

// ---- a path is taken as written ---------------------------------------------

/// A head's paths with white space at an end, each beside the sibling it
/// would name trimmed, and a name of white space alone.
const PATH_ENDS: [(&str, &str); 8] = [
    (" lead.md", "lead space\n"),
    ("lead.md", "plain lead\n"),
    ("trail.md ", "trail space\n"),
    ("trail.md", "plain trail\n"),
    (" sub/x.md", "x in space-sub\n"),
    ("sub/y.md", "y in sub\n"),
    (" ", "white space alone\n"),
    ("ok.md", "ok\n"),
];

/// Whether this platform's file system holds `path`: Windows cannot hold
/// a name ending in a space.
fn held_here(path: &str) -> bool {
    !(cfg!(windows) && path.split('/').any(|segment| segment.ends_with(' ')))
}

fn tree_of(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect()
}

// A retrieval writes each path with white space at an end as its own
// file, its sibling untouched; a name the platform cannot hold (Windows:
// one ending in a space) is left out and the rest still written. A
// publication after it names no deletion, so the server keeps every path.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_takes_each_path_with_white_space_at_an_end_as_its_own_file() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    e.fake.commit(&PATH_ENDS);
    let client = e.fake.client();

    let outcome = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    let held: Vec<(&str, &str)> = PATH_ENDS
        .into_iter()
        .filter(|(path, _)| held_here(path))
        .collect();
    assert_eq!(lossy_folder(&dir), tree_of(&held));

    std::fs::write(dir.join("ok.md"), "ok again\n").unwrap();
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let bodies = e.fake.push_bodies();
    let sent = bodies.last().unwrap();
    assert!(
        sent.get("deletions")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "{sent}"
    );
    let mut want = tree_of(&PATH_ENDS);
    want.insert("ok.md".into(), "ok again\n".into());
    assert_eq!(e.fake.head().1, want);
    assert_eq!(
        working_copy_state(&client, Some(TOKEN), &copy)
            .await
            .unwrap(),
        WorkingCopyState::Converged
    );
}

/// Every file under `dir` and its text, read from disk.
fn lossy_folder(dir: &Path) -> BTreeMap<String, String> {
    folder_hashes(dir)
        .into_keys()
        .map(|path| {
            let text = read(dir, &path);
            (path, text)
        })
        .collect()
}

// A publication sends each local path with white space at an end as
// written, beside its sibling, and the next retrieval keeps every one.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_each_local_path_with_white_space_at_an_end_as_written() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("lead.md", "plain lead\n"), ("sub/y.md", "y in sub\n")]);
    checkout(&e.fake, &copy, &h0);
    let local: Vec<(&str, &str)> = PATH_ENDS
        .into_iter()
        .filter(|(path, _)| held_here(path))
        .collect();
    write_files(&dir, &local);
    let client = e.fake.client();

    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(e.fake.head().1, tree_of(&local));

    // Another writer moves the head; the retrieval takes its change and
    // keeps every path the publication sent.
    e.fake.commit_changes(&[("more.md", Some("more\n"))]);
    let outcome = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    let mut want = tree_of(&local);
    want.insert("more.md".into(), "more\n".into());
    assert_eq!(lossy_folder(&dir), want);
}

// The binary's retrieval of a head holding names Windows cannot hold:
// on Windows each is named on stderr with its reason and left out, its
// sibling untouched and the rest written, and the run succeeds; elsewhere
// every path is written and none is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn convergence_pull_names_each_file_this_platform_cannot_hold() {
    let e = env().await;
    let dir = e.dir();
    let mut head = PATH_ENDS.to_vec();
    head.extend([
        ("con.md", "reserved\n"),
        ("notes.", "dot\n"),
        ("x/a:b.md", "colon\n"),
        ("a:b.md", "root colon\n"),
        ("d-sp /c.md", "inner\n"),
    ]);
    e.fake.commit(&head);
    let uri = e.fake.uri.clone();
    let target = dir.join("w");
    let at = target.display().to_string();
    let cwd = dir.clone();
    let out = tokio::task::spawn_blocking(move || {
        assert_cmd::Command::cargo_bin("syns")
            .unwrap()
            .env("SYNS_URL", uri)
            .current_dir(cwd)
            .args(["pull", "alice/proj", at.as_str()])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let left_out = [
        ("trail.md ", "a name ending in a space"),
        (" ", "a name ending in a space"),
        ("con.md", "the reserved name con"),
        ("notes.", "a name ending in a dot"),
        ("x/a:b.md", "a name holding ':'"),
        ("a:b.md", "a name holding ':'"),
        ("d-sp /c.md", "a name ending in a space"),
    ];
    for (path, reason) in left_out {
        let line = format!("  warning: could not write {path:?}: Windows cannot hold {reason}");
        assert_eq!(
            stderr.lines().filter(|l| *l == line).count(),
            usize::from(cfg!(windows)),
            "{line}\n{stderr}"
        );
    }
    let written: Vec<(&str, &str)> = head
        .iter()
        .copied()
        .filter(|(path, _)| !cfg!(windows) || !left_out.iter().any(|(l, _)| l == path))
        .collect();
    let mut on_disk = lossy_folder(&target);
    on_disk.remove(".syns.yaml");
    assert_eq!(on_disk, tree_of(&written));
}

// ---- names one file system holds as one ------------------------------------

/// What the volume holding `dir` does with two spellings of one name,
/// asked of the volume itself: letter case, then normalisation.
fn volume_holds_as_one(dir: &Path) -> (bool, bool) {
    let probe = dir.join("Twin-Probe-\u{e9}");
    std::fs::write(&probe, "probe").unwrap();
    let case = dir.join("twin-probe-\u{e9}").exists();
    let normalization = dir.join("Twin-Probe-e\u{301}").exists();
    std::fs::remove_file(&probe).unwrap();
    (case, normalization)
}

/// A head holding letter-case, folder and normalisation twins.
const TWINS: [(&str, &str); 7] = [
    ("README.md", "README upper\n"),
    ("Readme.md", "Readme mixed\n"),
    ("Dir/a.md", "a in Dir\n"),
    ("dir/b.md", "b in dir\n"),
    ("cafe\u{301}.md", "cafe NFD\n"),
    ("caf\u{e9}.md", "cafe NFC\n"),
    ("ok.md", "ok\n"),
];

/// The twins a volume holding them as one leaves out: every spelling but
/// the bytewise-smallest of each set.
fn left_out_twins(case: bool, normalization: bool) -> Vec<&'static str> {
    let mut out = Vec::new();
    if case {
        out.extend(["Readme.md", "dir/b.md"]);
    }
    if normalization {
        out.push("caf\u{e9}.md");
    }
    out
}

/// Every file on disk under `dir`, its exact spelling and its text.
fn spelled_on_disk(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

// A head holding two spellings a volume holds as one: a retrieval writes
// the bytewise-smallest, names none silently and records only what it
// wrote; a publication after it sends no copy of a twin and no deletion;
// a removal of the kept twin publishes that removal alone, and the next
// retrieval writes the other. Where the volume holds both, every spelling
// is written, as before.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_writes_one_of_two_spellings_the_volume_holds_as_one() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (case, normalization) = volume_holds_as_one(&dir);
    e.fake.commit(&TWINS);
    let client = e.fake.client();

    let outcome = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    let left_out = left_out_twins(case, normalization);
    let held: BTreeMap<String, String> = TWINS
        .iter()
        .filter(|(path, _)| !left_out.contains(path))
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect();
    assert_eq!(spelled_on_disk(&dir), held);

    // Nothing edited: a publication sends nothing.
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert!(
        e.fake.push_bodies().is_empty(),
        "{:?}",
        e.fake.push_bodies()
    );

    // The kept README removed here: its removal alone is published.
    std::fs::remove_file(dir.join("README.md")).unwrap();
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    let sent = e.fake.push_bodies().pop().unwrap();
    assert_eq!(sent["deletions"], json!([{"path": "README.md"}]), "{sent}");
    assert!(sent["files"].as_array().is_none_or(Vec::is_empty), "{sent}");
    let mut want = tree_of(&TWINS);
    want.remove("README.md");
    assert_eq!(e.fake.head().1, want);

    // Alone on the server now, the other spelling is written.
    converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert_eq!(read(&dir, "Readme.md"), "Readme mixed\n");
}

// A file renamed on the server in letter case alone: the retrieval
// removes the old spelling before it writes the new, so the folder holds
// the file under its new spelling with its text, and the next publication
// sends nothing — on a volume holding both spellings as one, the old
// removal took the new file with it, and the next sync published its
// deletion.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_takes_a_rename_in_letter_case_alone() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("Readme.md", "readme text\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    let h1 = e
        .fake
        .commit_changes(&[("Readme.md", None), ("README.md", Some("readme text\n"))]);
    let client = e.fake.client();

    let outcome = converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, SyncOutcome::Synced { .. }), "{outcome:?}");
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[("README.md", "readme text\n"), ("ok.md", "ok\n")])
    );
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert_eq!(e.fake.head().0, h1);
}

// A file renamed here in letter case alone is published as one rename:
// the new spelling and the removal of the old, never the new beside the
// old.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_a_rename_in_letter_case_alone() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("Readme.md", "readme text\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    std::fs::rename(dir.join("Readme.md"), dir.join("README.md")).unwrap();
    let client = e.fake.client();

    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        e.fake.head().1,
        tree_of(&[("README.md", "readme text\n"), ("ok.md", "ok\n")])
    );
}

/// Whether the volume holding `dir` holds `a` and `b` as one, asked of the
/// volume itself.
fn volume_holds_pair_as_one(dir: &Path, a: &str, b: &str) -> bool {
    let probe = dir.join(format!("pair-probe-{a}"));
    std::fs::write(&probe, "probe").unwrap();
    let one = dir.join(format!("pair-probe-{b}")).exists();
    std::fs::remove_file(&probe).unwrap();
    one
}

// A pair the volume holds as one though no key the run computes says so
// (`ß` and `ss` on macOS): the first spelling written stays with its own
// text, the other is never written over it, and no publication names a
// deletion or a change of either; the server keeps both.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_never_writes_a_name_over_another_the_volume_holds_as_one() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let one = volume_holds_pair_as_one(&dir, "Strasse.md", "Stra\u{df}e.md");
    let files = [
        ("Strasse.md", "with ss\n"),
        ("Stra\u{df}e.md", "with sharp s\n"),
        ("ok.md", "ok\n"),
    ];
    e.fake.commit(&files);
    let client = e.fake.client();

    converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    let mut held = tree_of(&files);
    if one {
        held.remove("Stra\u{df}e.md");
    }
    assert_eq!(spelled_on_disk(&dir), held);

    for _ in 0..2 {
        let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap();
        assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    }
    assert!(
        e.fake.push_bodies().is_empty(),
        "{:?}",
        e.fake.push_bodies()
    );
    assert_eq!(e.fake.head().1, tree_of(&files));
    assert_eq!(spelled_on_disk(&dir), held);
}

// A folder renamed on the server in letter case alone: its files stand
// under the new spelling with their text, and the next publication sends
// nothing.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_takes_a_folder_renamed_in_letter_case_alone() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("dir/a.md", "a\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    let h1 = e
        .fake
        .commit_changes(&[("dir/a.md", None), ("Dir/a.md", Some("a\n"))]);
    let client = e.fake.client();

    converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[("Dir/a.md", "a\n"), ("ok.md", "ok\n")])
    );
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert_eq!(e.fake.head().0, h1);
}

// A working copy whose base names both twins, as a release before this one
// recorded them over the one file it wrote: the next publication sends no
// deletion and no copy of either, and the twin on disk keeps its text.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_nothing_of_twins_an_earlier_base_recorded() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let (case, _) = volume_holds_as_one(&dir);
    let files = [
        ("README.md", "README upper\n"),
        ("Readme.md", "Readme mixed\n"),
        ("ok.md", "ok\n"),
    ];
    let h0 = e.fake.commit(&files);
    // As 0.3.30 left it on such a volume: the first spelling written, the
    // other read as standing there, both recorded.
    write_files(&dir, &[("README.md", "README upper\n"), ("ok.md", "ok\n")]);
    if !case {
        write_files(&dir, &[("Readme.md", "Readme mixed\n")]);
    }
    copy.record_base(&h0, hashes(&tree_of(&files))).unwrap();
    let on_disk = spelled_on_disk(&dir);
    let client = e.fake.client();

    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert!(
        e.fake.push_bodies().is_empty(),
        "{:?}",
        e.fake.push_bodies()
    );
    assert_eq!(spelled_on_disk(&dir), on_disk);
}

// A folder renamed on the server in letter case alone while the folder
// holds a file no publication carries (a Finder `.DS_Store`): the folder
// takes the new spelling on disk with that file inside, its files stand
// with their text, and no publication names a deletion.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_respells_a_folder_renamed_in_letter_case_over_other_files() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("dir/a.md", "a\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    std::fs::write(dir.join("dir/.DS_Store"), "finder").unwrap();
    let h1 = e
        .fake
        .commit_changes(&[("dir/a.md", None), ("Dir/a.md", Some("a\n"))]);
    let client = e.fake.client();

    converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    // Where the volume holds the two spellings apart (Linux), `dir/` is
    // another folder, and keeps what the server never held.
    let (case, _) = volume_holds_as_one(&dir);
    let finder = if case {
        "Dir/.DS_Store"
    } else {
        "dir/.DS_Store"
    };
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[(finder, "finder"), ("Dir/a.md", "a\n"), ("ok.md", "ok\n")])
    );
    for _ in 0..2 {
        let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
            .await
            .unwrap();
        assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    }
    assert_eq!(e.fake.head().0, h1);
}

// A file and a folder renamed on the server in Unicode normalisation alone
// (composed `é` to `e` and a combining acute): each stands under its new
// spelling with its text, and no publication names a deletion.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_takes_a_rename_in_normalisation_alone() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[
        ("caf\u{e9}.md", "cafe text\n"),
        ("d\u{e9}j\u{e0}/a.md", "a\n"),
        ("ok.md", "ok\n"),
    ]);
    checkout(&e.fake, &copy, &h0);
    std::fs::write(dir.join("d\u{e9}j\u{e0}/.DS_Store"), "finder").unwrap();
    let h1 = e.fake.commit_changes(&[
        ("caf\u{e9}.md", None),
        ("cafe\u{301}.md", Some("cafe text\n")),
        ("d\u{e9}j\u{e0}/a.md", None),
        ("de\u{301}ja\u{300}/a.md", Some("a\n")),
    ]);
    let client = e.fake.client();

    converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    // Where the volume holds the two spellings apart (NTFS, Linux), the
    // folder of the old spelling is another folder, and keeps what the
    // server never held.
    let (_, normalization) = volume_holds_as_one(&dir);
    let finder = if normalization {
        "de\u{301}ja\u{300}/.DS_Store"
    } else {
        "d\u{e9}j\u{e0}/.DS_Store"
    };
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[
            ("cafe\u{301}.md", "cafe text\n"),
            (finder, "finder"),
            ("de\u{301}ja\u{300}/a.md", "a\n"),
            ("ok.md", "ok\n"),
        ])
    );
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert_eq!(e.fake.head().0, h1);
}

// Two folder levels renamed on the server in letter case alone, each
// holding a file no publication carries: both levels take their new
// spelling, the files stand with their text, and no publication names a
// deletion.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_respells_every_level_of_a_folder_renamed_in_letter_case() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[
        ("Dir/Sub/x.md", "x\n"),
        ("Dir/y.md", "y\n"),
        ("ok.md", "ok\n"),
    ]);
    checkout(&e.fake, &copy, &h0);
    std::fs::write(dir.join("Dir/.DS_Store"), "finder").unwrap();
    std::fs::write(dir.join("Dir/Sub/.DS_Store"), "finder").unwrap();
    let h1 = e.fake.commit_changes(&[
        ("Dir/Sub/x.md", None),
        ("Dir/y.md", None),
        ("dir/sub/x.md", Some("x\n")),
        ("dir/y.md", Some("y\n")),
    ]);
    let client = e.fake.client();

    converge(
        &client,
        Some(TOKEN),
        &copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap();
    let (case, _) = volume_holds_as_one(&dir);
    let (outer, inner) = if case {
        ("dir/.DS_Store", "dir/sub/.DS_Store")
    } else {
        ("Dir/.DS_Store", "Dir/Sub/.DS_Store")
    };
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[
            (outer, "finder"),
            (inner, "finder"),
            ("dir/sub/x.md", "x\n"),
            ("dir/y.md", "y\n"),
            ("ok.md", "ok\n"),
        ])
    );
    let outcome = converge(&client, Some(TOKEN), &copy, ConvergeMode::Publish, e.opts())
        .await
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert_eq!(e.fake.head().0, h1);
}

/// A retrieval into `copy`, answered as it lands.
async fn retrieve_twins(e: &Env, copy: &WorkingCopy) -> SyncOutcome {
    converge(
        &e.fake.client(),
        Some(TOKEN),
        copy,
        ConvergeMode::Retrieve { overwrite: false },
        e.opts(),
    )
    .await
    .unwrap()
}

/// A publication of `copy`, answered as it lands.
async fn publish_twins(e: &Env, copy: &WorkingCopy) -> SyncOutcome {
    converge(
        &e.fake.client(),
        Some(TOKEN),
        copy,
        ConvergeMode::Publish,
        e.opts(),
    )
    .await
    .unwrap()
}

// The twin this copy kept is a fact of the copy once chosen: with the
// larger spelling kept (`Readme.md`, on disk before `README.md` reached
// the server) and then removed here, that removal is published, and the
// other spelling, alone on the server then, is written and no longer left
// out. Read again from the smallest spelling, the removal was dropped and
// `README.md` written in its place.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_the_removal_of_the_twin_this_copy_kept() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e
        .fake
        .commit(&[("Readme.md", "mixed\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    e.fake.commit_changes(&[("README.md", Some("upper\n"))]);
    retrieve_twins(&e, &copy).await;
    assert_eq!(read(&dir, "Readme.md"), "mixed\n");

    std::fs::remove_file(dir.join("Readme.md")).unwrap();
    let outcome = publish_twins(&e, &copy).await;
    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        e.fake.head().1,
        tree_of(&[("README.md", "upper\n"), ("ok.md", "ok\n")])
    );
    retrieve_twins(&e, &copy).await;
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[("README.md", "upper\n"), ("ok.md", "ok\n")])
    );
    let outcome = publish_twins(&e, &copy).await;
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
}

// The kept twin removed here while the other is edited, or removed, on the
// server: the removal is published either way, and the other twin's edit
// reaches the disk once it stands alone.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_the_kept_twins_removal_beside_a_server_change_to_the_other() {
    for edited in [true, false] {
        let e = env().await;
        let dir = e.dir();
        let copy = e.copy(&dir);
        let h0 = e
            .fake
            .commit(&[("Readme.md", "mixed\n"), ("ok.md", "ok\n")]);
        checkout(&e.fake, &copy, &h0);
        e.fake.commit_changes(&[("README.md", Some("upper\n"))]);
        retrieve_twins(&e, &copy).await;
        if edited {
            e.fake
                .commit_changes(&[("README.md", Some("upper, edited\n"))]);
        } else {
            e.fake.commit_changes(&[("README.md", None)]);
        }
        std::fs::remove_file(dir.join("Readme.md")).unwrap();
        // The head moved under local work: a resolution, then its
        // continuation, as for any head that moved.
        if let SyncOutcome::ResolutionRequired(..) = publish_twins(&e, &copy).await {
            continue_resolution(&e.fake.client(), TOKEN, &copy, e.opts())
                .await
                .unwrap();
        }
        let mut want = tree_of(&[("ok.md", "ok\n")]);
        if edited {
            want.insert("README.md".into(), "upper, edited\n".into());
        }
        assert_eq!(e.fake.head().1, want, "edited {edited}");
        retrieve_twins(&e, &copy).await;
        assert_eq!(spelled_on_disk(&dir), want, "edited {edited}");
    }
}

// A folder twin removed here (`rm -r Dir` where the server's `dir/` was
// left out): the removal of `Dir/` is published, and `dir/` is written
// once it stands alone.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_the_removal_of_a_folder_twin_this_copy_kept() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let h0 = e.fake.commit(&[("Dir/a.md", "a\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    e.fake.commit_changes(&[("dir/b.md", Some("b\n"))]);
    retrieve_twins(&e, &copy).await;
    std::fs::remove_dir_all(dir.join("Dir")).unwrap();
    let outcome = publish_twins(&e, &copy).await;
    assert!(
        matches!(
            outcome,
            SyncOutcome::Synced {
                published: Some(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        e.fake.head().1,
        tree_of(&[("dir/b.md", "b\n"), ("ok.md", "ok\n")])
    );
    retrieve_twins(&e, &copy).await;
    assert_eq!(
        spelled_on_disk(&dir),
        tree_of(&[("dir/b.md", "b\n"), ("ok.md", "ok\n")])
    );
}

// A second copy that kept the same twin converges over the first copy's
// removal of it: its file goes, and the other twin is written there.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_carries_a_kept_twins_removal_to_a_second_copy() {
    let e = env().await;
    let dir = e.dir();
    let copy = e.copy(&dir);
    let other_dir = tempfile::tempdir().unwrap();
    let other = e.copy(other_dir.path());
    let h0 = e
        .fake
        .commit(&[("Readme.md", "mixed\n"), ("ok.md", "ok\n")]);
    checkout(&e.fake, &copy, &h0);
    checkout(&e.fake, &other, &h0);
    e.fake.commit_changes(&[("README.md", Some("upper\n"))]);
    retrieve_twins(&e, &copy).await;
    retrieve_twins(&e, &other).await;
    std::fs::remove_file(dir.join("Readme.md")).unwrap();
    publish_twins(&e, &copy).await;

    retrieve_twins(&e, &other).await;
    assert_eq!(
        spelled_on_disk(other_dir.path()),
        tree_of(&[("README.md", "upper\n"), ("ok.md", "ok\n")])
    );
    let outcome = publish_twins(&e, &other).await;
    assert!(matches!(outcome, SyncOutcome::NoChanges), "{outcome:?}");
    assert_eq!(
        e.fake.head().1,
        tree_of(&[("README.md", "upper\n"), ("ok.md", "ok\n")])
    );
}

// A copy a release before this one wrote, its base naming both twins and
// its disk holding one, the smaller or the larger: once the person removes
// that file, which spelling it was is no longer known, so no deletion of
// either is published, the server keeps both texts, and the twin kept
// afresh (the smallest) is written back. Read through the smallest, the
// removal of the larger deleted the smaller on the server.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn convergence_publishes_no_deletion_of_twins_an_earlier_release_recorded_as_one() {
    for on_disk in ["README.md", "Readme.md"] {
        let e = env().await;
        let dir = e.dir();
        let copy = e.copy(&dir);
        let (case, _) = volume_holds_as_one(&dir);
        let files = [
            ("README.md", "upper\n"),
            ("Readme.md", "mixed\n"),
            ("ok.md", "ok\n"),
        ];
        let h0 = e.fake.commit(&files);
        let text = tree_of(&files)[on_disk].clone();
        write_files(&dir, &[(on_disk, text.as_str()), ("ok.md", "ok\n")]);
        if !case {
            let other = if on_disk == "README.md" {
                "Readme.md"
            } else {
                "README.md"
            };
            let other_text = tree_of(&files)[other].clone();
            write_files(&dir, &[(other, other_text.as_str())]);
        }
        copy.record_base(&h0, hashes(&tree_of(&files))).unwrap();

        std::fs::remove_file(dir.join(on_disk)).unwrap();
        publish_twins(&e, &copy).await;
        let mut want = tree_of(&files);
        if !case {
            // A volume holding both: the removal is one file's, published.
            want.remove(on_disk);
        }
        assert_eq!(e.fake.head().1, want, "{on_disk}");
        retrieve_twins(&e, &copy).await;
        let mut disk = tree_of(&[("ok.md", "ok\n")]);
        if case {
            disk.insert("README.md".into(), "upper\n".into());
        } else {
            let other = if on_disk == "README.md" {
                "Readme.md"
            } else {
                "README.md"
            };
            disk.insert(other.into(), tree_of(&files)[other].clone());
        }
        assert_eq!(spelled_on_disk(&dir), disk, "{on_disk}");
    }
}

// ---- a reader's sync (item a-readers-sync-fails-at-every-turn-end) ------

/// A checkout of `alice/proj` on a fake of its own, at a commit holding
/// `files` beside the identity file, in a folder of its own.
struct ReaderCheckout {
    fake: Fake,
    dir: PathBuf,
    copy: WorkingCopy,
    h0: String,
    _folder: tempfile::TempDir,
}

async fn reader_checkout(e: &Env, files: &[(&str, &str)]) -> ReaderCheckout {
    let fake = Fake::start().await;
    let folder = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(folder.path()).unwrap();
    let copy = e.copy(&dir);
    let mut tree = files.to_vec();
    tree.push((".syns.yaml", IDENTITY));
    let h0 = fake.commit(&tree);
    checkout(&fake, &copy, &h0);
    ReaderCheckout {
        fake,
        dir,
        copy,
        h0,
        _folder: folder,
    }
}

/// The binary run in `dir` against `fake`, holding the environment's
/// credential or none.
async fn syns_at(fake: &Fake, dir: &Path, signed_in: bool, args: &[&str]) -> std::process::Output {
    let uri = fake.uri.clone();
    let cwd = dir.to_path_buf();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let signed_out = tempfile::tempdir().unwrap();
        let mut command = assert_cmd::Command::cargo_bin("syns").unwrap();
        command.env("SYNS_URL", uri).current_dir(cwd).args(&args);
        if !signed_in {
            command.env("SYNS_CONFIG_DIR", signed_out.path());
        }
        command.output().unwrap()
    })
    .await
    .unwrap()
}

/// The binary run in `dir` against `fake` with `SYNS_TOKEN` at `token`.
async fn syns_under(fake: &Fake, dir: &Path, token: &str, args: &[&str]) -> std::process::Output {
    let uri = fake.uri.clone();
    let cwd = dir.to_path_buf();
    let token = token.to_string();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        assert_cmd::Command::cargo_bin("syns")
            .unwrap()
            .env("SYNS_URL", uri)
            .env("SYNS_TOKEN", token)
            .current_dir(cwd)
            .args(&args)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

/// The hidden Grok Build hook adapter run in `dir` against `fake` with the
/// test credential. Its own child `syns` process is the production path.
async fn grok_hook_at(fake: &Fake, dir: &Path, input: String) -> std::process::Output {
    let uri = fake.uri.clone();
    let cwd = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut command = assert_cmd::Command::cargo_bin("syns").unwrap();
        command
            .env("SYNS_URL", uri)
            .current_dir(cwd)
            .args(["agent-hook", "grok-build"])
            .write_stdin(input.into_bytes())
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

/// Every `warning:` line a run wrote on the diagnostic stream.
fn warnings(output: &std::process::Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("warning:"))
        .map(str::to_string)
        .collect()
}

fn exit_of(output: &std::process::Output) -> Option<i32> {
    output.status.code()
}

fn told(output: &std::process::Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

const SIGNED_OUT_WARNING: &str =
    "local change(s) kept here, not published — not signed in (syns login)";
const READER_WARNING: &str =
    "local change(s) kept here, not published — you can read alice/proj but not write to it";

/// R1, R2, R3: a signed-out sync of a public workspace answers no changes,
/// takes a moved head, and keeps an edit with the signed-out warning, at
/// exit 0 every time, publishing nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_signed_out_sync_converges_as_a_retrieval() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;

    let unchanged = syns_at(&r.fake, &r.dir, false, &["sync", "--if-repo"]).await;
    assert_eq!(exit_of(&unchanged), Some(0), "{}", told(&unchanged));
    assert!(
        String::from_utf8_lossy(&unchanged.stdout)
            .contains("No changes — alice/proj is up to date"),
        "{}",
        told(&unchanged)
    );
    assert!(warnings(&unchanged).is_empty(), "{}", told(&unchanged));

    let h1 = r.fake.commit_changes(&[("b.md", Some("b1\n"))]);
    let moved = syns_at(&r.fake, &r.dir, false, &["sync"]).await;
    assert_eq!(exit_of(&moved), Some(0), "{}", told(&moved));
    assert_eq!(read(&r.dir, "b.md"), "b1\n");
    assert_eq!(r.copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert!(warnings(&moved).is_empty(), "{}", told(&moved));

    write_files(&r.dir, &[("a.md", "mine\n")]);
    let edited = syns_at(&r.fake, &r.dir, false, &["sync"]).await;
    assert_eq!(exit_of(&edited), Some(0), "{}", told(&edited));
    assert_eq!(
        warnings(&edited),
        vec![format!("warning: 1 {SIGNED_OUT_WARNING}")],
        "{}",
        told(&edited)
    );
    assert_eq!(read(&r.dir, "a.md"), "mine\n");
    assert_eq!(r.fake.head().0, h1);
    assert!(r.fake.push_bodies().is_empty());
    assert_eq!(r.fake.record_reads(), 0);
}

/// R4, R5: a reader with no role, and one with the read role, holding an
/// edit and a new file while the head moves on another path: two syncs
/// each exit 0, take the head's change, keep both local changes, warn,
/// raise no resolution and publish nothing; each asks the role once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_sync_takes_the_head_and_keeps_local_work() {
    let e = env().await;
    for role in [Value::Null, json!("read")] {
        let r = reader_checkout(&e, &[("a.md", "a0\n"), ("b.md", "b0\n")]).await;
        r.fake.admit_as(Some(role.clone()));
        // A run with nothing to publish asks nothing more than before.
        let idle = syns_at(&r.fake, &r.dir, true, &["sync", "--if-repo"]).await;
        assert_eq!(exit_of(&idle), Some(0), "{}", told(&idle));
        assert!(warnings(&idle).is_empty(), "{}", told(&idle));
        assert_eq!(r.fake.record_reads(), 0, "{}", told(&idle));
        write_files(&r.dir, &[("a.md", "mine\n"), ("new.md", "new\n")]);
        let h1 = r.fake.commit_changes(&[("b.md", Some("b1\n"))]);

        for run in 1..=2 {
            let synced = syns_at(&r.fake, &r.dir, true, &["sync", "--if-repo"]).await;
            let label = format!("role {role}, run {run}: {}", told(&synced));
            assert_eq!(exit_of(&synced), Some(0), "{label}");
            assert_eq!(
                warnings(&synced),
                vec![format!("warning: 2 {READER_WARNING}")],
                "{label}"
            );
            assert_eq!(read(&r.dir, "b.md"), "b1\n", "{label}");
            assert_eq!(read(&r.dir, "a.md"), "mine\n", "{label}");
            assert_eq!(read(&r.dir, "new.md"), "new\n", "{label}");
            assert!(r.copy.resolution().unwrap().is_none(), "{label}");
            assert_eq!(r.fake.head().0, h1, "{label}");
            assert!(r.fake.push_bodies().is_empty(), "{label}");
            assert_eq!(r.fake.record_reads(), run, "{label}");
        }
        let status = syns_at(&r.fake, &r.dir, true, &["status"]).await;
        assert!(
            !String::from_utf8_lossy(&status.stdout).contains("resolution required"),
            "{}",
            told(&status)
        );
    }
}

/// Grok relays only stderr to the agent when Stop blocks the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grok_build_stop_reports_the_conflict_and_next_move_on_stderr() {
    let e = env().await;
    let r = reader_checkout(&e, &[("conflict.md", "base\n")]).await;
    write_files(&r.dir, &[("conflict.md", "local\n")]);
    r.fake.commit_changes(&[("conflict.md", Some("peer\n"))]);

    let input = json!({
        "hookEventName": "stop",
        "workspaceRoot": r.dir,
        "reason": "end_turn",
        "stopHookActive": false
    });
    let output = grok_hook_at(&r.fake, &r.dir, input.to_string()).await;
    assert_eq!(exit_of(&output), Some(2), "{}", told(&output));
    let feedback = String::from_utf8_lossy(&output.stderr);
    for detail in [
        "recovery id",
        "conflict.md",
        "syns resolution show",
        "syns resolution continue",
    ] {
        assert!(
            feedback.contains(detail),
            "missing {detail}: {}",
            told(&output)
        );
    }
    assert!(output.stdout.is_empty(), "{}", told(&output));
    assert!(r.fake.push_bodies().is_empty());
}

/// The Grok Build Stop hook uses the same reader-sync result, but as an
/// agent turn guard it fails the first time it finds local work still kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grok_build_stop_fails_when_reader_sync_keeps_local_work() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    write_files(&r.dir, &[("a.md", "mine\n")]);

    let input = json!({
        "hookEventName": "stop",
        "hook_event_name": "Stop",
        "workspaceRoot": r.dir,
        "reason": "end_turn",
        "stopHookActive": false,
        "sessionId": "real-session"
    })
    .to_string();
    let output = grok_hook_at(&r.fake, &r.dir, input).await;
    assert_eq!(exit_of(&output), Some(2), "{}", told(&output));
    assert!(
        String::from_utf8_lossy(&output.stdout).is_empty(),
        "{}",
        told(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(READER_WARNING),
        "{}",
        told(&output)
    );
    assert_eq!(read(&r.dir, "a.md"), "mine\n");
    assert!(r.fake.push_bodies().is_empty(), "{}", told(&output));
}

/// R6: a reader whose edited path the head also changes keeps its bytes
/// there, takes the head's other change, and is told so on this run and
/// the next; the base keeps the path's prior entry, so it stays a
/// collision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_sync_keeps_its_side_of_a_collision() {
    let e = env().await;
    for role in [Value::Null, json!("read")] {
        let r = reader_checkout(&e, &[("a.md", "a0\n"), ("c.md", "c0\n")]).await;
        r.fake.admit_as(Some(role.clone()));
        write_files(&r.dir, &[("a.md", "mine\n")]);
        let h1 = r
            .fake
            .commit_changes(&[("a.md", Some("theirs\n")), ("c.md", Some("c1\n"))]);

        for run in 1..=2 {
            let synced = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
            let label = format!("role {role}, run {run}: {}", told(&synced));
            assert_eq!(exit_of(&synced), Some(0), "{label}");
            assert_eq!(
                warnings(&synced),
                vec![format!(
                    "warning: 1 {READER_WARNING}; kept your version of a.md, which the workspace also changed"
                )],
                "{label}"
            );
            assert_eq!(read(&r.dir, "a.md"), "mine\n", "{label}");
            assert_eq!(read(&r.dir, "c.md"), "c1\n", "{label}");
            assert!(r.copy.resolution().unwrap().is_none(), "{label}");
            let base = r.copy.base().unwrap();
            assert_eq!(base.commit_sha(), Some(h1.as_str()), "{label}");
            assert_eq!(
                base.file_sha("a.md"),
                Some(blob_sha1(b"a0\n").as_str()),
                "{label}"
            );
            assert!(r.fake.push_bodies().is_empty(), "{label}");
        }
    }
}

/// R8: the session start's `syns pull --if-repo` meeting a reader's
/// collision keeps the reader's bytes with no resolution and no warning,
/// signed in (the role asked once it finds the collision) and signed out
/// (asked of no one); the sync after it warns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_pull_keeps_its_side_of_a_collision() {
    let e = env().await;
    for signed_in in [true, false] {
        let r = reader_checkout(&e, &[("a.md", "a0\n"), ("c.md", "c0\n")]).await;
        r.fake.admit_as(Some(Value::Null));
        write_files(&r.dir, &[("a.md", "mine\n")]);
        let h1 = r
            .fake
            .commit_changes(&[("a.md", Some("theirs\n")), ("c.md", Some("c1\n"))]);

        let pulled = syns_at(&r.fake, &r.dir, signed_in, &["pull", "--if-repo"]).await;
        let label = format!("signed in {signed_in}: {}", told(&pulled));
        assert_eq!(exit_of(&pulled), Some(0), "{label}");
        assert!(warnings(&pulled).is_empty(), "{label}");
        assert_eq!(read(&r.dir, "a.md"), "mine\n", "{label}");
        assert_eq!(read(&r.dir, "c.md"), "c1\n", "{label}");
        assert!(r.copy.resolution().unwrap().is_none(), "{label}");
        let base = r.copy.base().unwrap();
        assert_eq!(base.commit_sha(), Some(h1.as_str()), "{label}");
        assert_eq!(
            base.file_sha("a.md"),
            Some(blob_sha1(b"a0\n").as_str()),
            "{label}"
        );
        assert_eq!(r.fake.record_reads(), usize::from(signed_in), "{label}");

        let synced = syns_at(&r.fake, &r.dir, signed_in, &["sync"]).await;
        let label = format!("signed in {signed_in}: {}", told(&synced));
        assert_eq!(exit_of(&synced), Some(0), "{label}");
        let reason = if signed_in {
            READER_WARNING
        } else {
            SIGNED_OUT_WARNING
        };
        assert_eq!(
            warnings(&synced),
            vec![format!(
                "warning: 1 {reason}; kept your version of a.md, which the workspace also changed"
            )],
            "{label}"
        );
        assert!(r.fake.push_bodies().is_empty(), "{label}");
    }
}

/// R13, R14: once the person may publish, a kept edit with no collision
/// publishes, and a kept collision answers resolution required with the
/// workspace's change not overwritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_reader_granted_write_publishes_kept_work_and_reviews_a_kept_collision() {
    let e = env().await;

    // A kept edit, no collision: signed out first, then signed in.
    let r = reader_checkout(&e, &[("a.md", "a0\n"), ("b.md", "b0\n")]).await;
    write_files(&r.dir, &[("a.md", "mine\n")]);
    r.fake.commit_changes(&[("b.md", Some("b1\n"))]);
    let kept = syns_at(&r.fake, &r.dir, false, &["sync"]).await;
    assert_eq!(exit_of(&kept), Some(0), "{}", told(&kept));
    assert_eq!(
        warnings(&kept),
        vec![format!("warning: 1 {SIGNED_OUT_WARNING}")]
    );
    assert!(r.fake.push_bodies().is_empty());
    let published = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&published), Some(0), "{}", told(&published));
    assert!(warnings(&published).is_empty(), "{}", told(&published));
    assert_eq!(r.fake.head().1["a.md"], "mine\n");
    assert_eq!(r.fake.head().1["b.md"], "b1\n");

    // A kept collision, then the role raised to `write`.
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    write_files(&r.dir, &[("a.md", "mine\n")]);
    let h1 = r.fake.commit_changes(&[("a.md", Some("theirs\n"))]);
    let kept = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&kept), Some(0), "{}", told(&kept));
    r.fake.admit_as(None);
    let reviewed = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&reviewed), Some(4), "{}", told(&reviewed));
    let resolution = r.copy.resolution().unwrap().expect("a resolution");
    assert!(
        resolution.collisions.iter().any(|(path, _)| path == "a.md"),
        "{resolution:?}"
    );
    assert!(r.fake.push_bodies().is_empty());
    assert_eq!(r.fake.head().0, h1);
    assert_eq!(r.fake.head().1["a.md"], "theirs\n");
}

/// R7: a reader in an empty workspace, after the pull that wrote its
/// identity file, syncs at exit 0 with no warning and nothing sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_sync_in_an_empty_workspace_holds_the_pulled_identity_file() {
    // The environment holds the credential and the state directories.
    let _e = env().await;
    for signed_in in [true, false] {
        let fake = Fake::start().await;
        fake.admit_as(Some(Value::Null));
        let folder = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(folder.path()).unwrap();
        let target = dir.display().to_string();

        let pulled = syns_at(&fake, &dir, signed_in, &["pull", "alice/proj", &target]).await;
        assert_eq!(exit_of(&pulled), Some(0), "{}", told(&pulled));
        assert!(dir.join(".syns.yaml").exists());

        let synced = syns_at(&fake, &dir, signed_in, &["sync", "--if-repo"]).await;
        let label = format!("signed in {signed_in}: {}", told(&synced));
        assert_eq!(exit_of(&synced), Some(0), "{label}");
        assert!(warnings(&synced).is_empty(), "{label}");
        assert!(fake.push_bodies().is_empty(), "{label}");
    }
}

/// R12: a signed-out sync of a private workspace's folder still asks for
/// a sign-in, an edit standing or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_signed_out_sync_of_a_private_workspace_asks_for_a_sign_in() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.make_private();
    for edit in [false, true] {
        if edit {
            write_files(&r.dir, &[("a.md", "mine\n")]);
        }
        let synced = syns_at(&r.fake, &r.dir, false, &["sync"]).await;
        assert_eq!(exit_of(&synced), Some(1), "{}", told(&synced));
        assert!(
            String::from_utf8_lossy(&synced.stderr)
                .contains("authentication required — run 'syns login' first"),
            "{}",
            told(&synced)
        );
    }
}

/// R10: a writer's sync is as before: an edit publishes; a collision
/// answers resolution required.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_writers_sync_publishes_as_before() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    write_files(&r.dir, &[("a.md", "mine\n")]);
    let published = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&published), Some(0), "{}", told(&published));
    assert!(warnings(&published).is_empty(), "{}", told(&published));
    assert_eq!(r.fake.head().1["a.md"], "mine\n");
    // A run holding local work asks the role once.
    assert_eq!(r.fake.record_reads(), 1);

    write_files(&r.dir, &[("a.md", "again\n")]);
    r.fake.commit_changes(&[("a.md", Some("theirs\n"))]);
    let collided = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&collided), Some(4), "{}", told(&collided));
    assert_eq!(r.fake.head().1["a.md"], "theirs\n");
}

/// A writer demoted to `read` while an interrupted publication stands in
/// the outbox: the sync leaves it unsent and converges as a retrieval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_sync_resumes_no_standing_publication() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    write_files(&r.dir, &[("a.md", "mine\n")]);
    r.copy
        .write_outbox(&Outbox {
            parent_commit: Some(r.h0.clone()),
            tree: folder_hashes(&r.dir),
        })
        .unwrap();

    let synced = syns_at(&r.fake, &r.dir, true, &["sync"]).await;

    assert_eq!(exit_of(&synced), Some(0), "{}", told(&synced));
    assert_eq!(
        warnings(&synced),
        vec![format!("warning: 1 {READER_WARNING}")],
        "{}",
        told(&synced)
    );
    assert!(r.fake.push_bodies().is_empty());
    assert_eq!(read(&r.dir, "a.md"), "mine\n");
    assert_eq!(r.fake.record_reads(), 1);
}

/// R16: a reader's edits under edge names — led by a digit, by a dot,
/// spelled beyond ASCII — are each kept and counted as the collector
/// takes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_sync_counts_edge_names_as_the_collector_takes_them() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    let before = folder_hashes(&r.dir);
    let names = ["1st.md", ".hidden.md", "\u{fc}n\u{ef}.md"];
    for name in names {
        write_files(&r.dir, &[(name, "mine\n")]);
    }
    let counted = differing_paths_of(&before, &folder_hashes(&r.dir));

    let synced = syns_at(&r.fake, &r.dir, true, &["sync"]).await;

    assert_eq!(exit_of(&synced), Some(0), "{}", told(&synced));
    assert_eq!(
        warnings(&synced),
        vec![format!("warning: {counted} {READER_WARNING}")],
        "{}",
        told(&synced)
    );
    for name in names {
        assert_eq!(read(&r.dir, name), "mine\n");
    }
    assert!(r.fake.push_bodies().is_empty());
}

fn differing_paths_of(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> usize {
    a.keys()
        .chain(b.keys())
        .filter(|p| a.get(*p) != b.get(*p))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

// ---- a reader's continue (item a-readers-resolution-continue-sticks-at-every-turn-end)

const KEPT_A: &str = "; kept your version of a.md, which the workspace also changed";

/// Whether the run's primary stream names a resolution.
fn names_a_resolution(output: &std::process::Output) -> bool {
    let out = String::from_utf8_lossy(&output.stdout);
    out.contains("Recovery id:") || out.contains("resolution required")
}

/// R1, R2: a reader with no role, one with the read role, and a person
/// signed out, whose edited path the head also changes, run `syns
/// resolution continue` with nothing standing: exit 0, the head's other
/// change taken, their side kept, no resolution and no marker, the sync's
/// warning; a second continue and the sync after it answer alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_continue_keeps_its_side_of_a_collision() {
    let e = env().await;
    for (role, signed_in) in [
        (Some(json!("read")), true),
        (Some(Value::Null), true),
        (None, false),
    ] {
        let r = reader_checkout(&e, &[("a.md", "a0\n"), ("c.md", "c0\n")]).await;
        r.fake.admit_as(role.clone());
        write_files(&r.dir, &[("a.md", "mine\n")]);
        let h1 = r
            .fake
            .commit_changes(&[("a.md", Some("theirs\n")), ("c.md", Some("c1\n"))]);
        let reason = if signed_in {
            READER_WARNING
        } else {
            SIGNED_OUT_WARNING
        };

        for (run, args) in [
            (1, &["resolution", "continue"][..]),
            (2, &["resolution", "continue"][..]),
            (3, &["sync", "--if-repo"][..]),
        ] {
            let ran = syns_at(&r.fake, &r.dir, signed_in, args).await;
            let label = format!(
                "role {role:?}, signed in {signed_in}, run {run}: {}",
                told(&ran)
            );
            assert_eq!(exit_of(&ran), Some(0), "{label}");
            assert_eq!(
                warnings(&ran),
                vec![format!("warning: 1 {reason}{KEPT_A}")],
                "{label}"
            );
            assert!(!names_a_resolution(&ran), "{label}");
            assert_eq!(read(&r.dir, "a.md"), "mine\n", "{label}");
            assert_eq!(read(&r.dir, "c.md"), "c1\n", "{label}");
            assert!(r.copy.resolution().unwrap().is_none(), "{label}");
            let base = r.copy.base().unwrap();
            assert_eq!(base.commit_sha(), Some(h1.as_str()), "{label}");
            assert_eq!(
                base.file_sha("a.md"),
                Some(blob_sha1(b"a0\n").as_str()),
                "{label}"
            );
            assert!(r.fake.push_bodies().is_empty(), "{label}");
            assert_eq!(r.fake.head().0, h1, "{label}");
        }
        // The role is asked once a run, and of no one signed out.
        assert_eq!(r.fake.record_reads(), if signed_in { 3 } else { 0 });
    }
}

/// R1 in machine-readable mode: the reader's continue answers `synced` or
/// `no_changes`, with the warning on the diagnostic stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_continue_answers_a_sync_outcome_in_machine_mode() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n"), ("c.md", "c0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    write_files(&r.dir, &[("a.md", "mine\n")]);
    r.fake
        .commit_changes(&[("a.md", Some("theirs\n")), ("c.md", Some("c1\n"))]);

    let ran = syns_at(&r.fake, &r.dir, true, &["--json", "resolution", "continue"]).await;
    assert_eq!(exit_of(&ran), Some(0), "{}", told(&ran));
    let document: Value =
        serde_json::from_slice(&ran.stdout).unwrap_or_else(|_| panic!("{}", told(&ran)));
    assert_eq!(document["outcome"], "synced", "{}", told(&ran));
    assert_eq!(document["publication"], Value::Null, "{}", told(&ran));
    assert_eq!(
        warnings(&ran),
        vec![format!("warning: 1 {READER_WARNING}{KEPT_A}")],
        "{}",
        told(&ran)
    );
}

/// R3: a reader holding a kept edit and no collision, and a person signed
/// out alike, run `continue`: exit 0 with the sync's warning, not a
/// refusal, nothing sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_continue_keeps_a_kept_edit() {
    let e = env().await;
    for (role, signed_in) in [(Some(json!("read")), true), (None, false)] {
        let r = reader_checkout(&e, &[("a.md", "a0\n"), ("b.md", "b0\n")]).await;
        r.fake.admit_as(role.clone());
        write_files(&r.dir, &[("b.md", "mine\n")]);
        let h1 = r.fake.commit_changes(&[("a.md", Some("a1\n"))]);
        let reason = if signed_in {
            READER_WARNING
        } else {
            SIGNED_OUT_WARNING
        };

        let ran = syns_at(&r.fake, &r.dir, signed_in, &["resolution", "continue"]).await;
        let label = format!("role {role:?}: {}", told(&ran));
        assert_eq!(exit_of(&ran), Some(0), "{label}");
        assert_eq!(
            warnings(&ran),
            vec![format!("warning: 1 {reason}")],
            "{label}"
        );
        assert_eq!(read(&r.dir, "a.md"), "a1\n", "{label}");
        assert_eq!(read(&r.dir, "b.md"), "mine\n", "{label}");
        assert!(r.copy.resolution().unwrap().is_none(), "{label}");
        assert!(r.fake.push_bodies().is_empty(), "{label}");
        assert_eq!(r.fake.head().0, h1, "{label}");
    }
}

/// R4: a reader's copy already holding a resolution — one an earlier
/// release's continue raised over a kept collision, its markers standing,
/// and the same once the markers were taken out and that continue refused
/// — answers a reader's `continue` at exit 0: the resolution and any
/// outbox gone, every file's bytes as they stood, nothing restored, the
/// warning naming the path, and the sync after it at exit 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_continue_drops_a_standing_resolution_and_keeps_the_files() {
    let e = env().await;
    for reviewed in [false, true] {
        let r = reader_checkout(&e, &[("a.md", "a0\n"), ("c.md", "c0\n")]).await;
        r.fake.admit_as(Some(json!("read")));
        write_files(&r.dir, &[("a.md", "mine\n")]);
        let h1 = r
            .fake
            .commit_changes(&[("a.md", Some("theirs\n")), ("c.md", Some("c1\n"))]);
        let kept = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
        assert_eq!(exit_of(&kept), Some(0), "{}", told(&kept));

        // What the continue of an earlier release left: a resolution over
        // the kept collision, markers written into `a.md`.
        let raised = continue_resolution(&r.fake.client(), TOKEN, &r.copy, e.opts())
            .await
            .unwrap();
        assert!(
            matches!(raised, SyncOutcome::ResolutionRequired(..)),
            "{raised:?}"
        );
        assert!(read(&r.dir, "a.md").contains("<<<<<<<"));
        if reviewed {
            // The markers taken out, as the instruction says; that
            // continue is refused and leaves the reviewed tree recorded.
            write_files(&r.dir, &[("a.md", "mine, merged\n")]);
            let refused = continue_resolution(&r.fake.client(), TOKEN, &r.copy, e.opts()).await;
            assert!(refused.is_err(), "{refused:?}");
        }
        assert!(r.copy.resolution().unwrap().is_some());
        let standing = folder_hashes(&r.dir);
        let pushes = r.fake.push_bodies().len();

        let ran = syns_at(&r.fake, &r.dir, true, &["resolution", "continue"]).await;
        let label = format!("reviewed {reviewed}: {}", told(&ran));
        assert_eq!(exit_of(&ran), Some(0), "{label}");
        assert_eq!(
            warnings(&ran),
            vec![format!("warning: 1 {READER_WARNING}{KEPT_A}")],
            "{label}"
        );
        assert!(!names_a_resolution(&ran), "{label}");
        assert!(r.copy.resolution().unwrap().is_none(), "{label}");
        assert!(r.copy.outbox().unwrap().is_none(), "{label}");
        assert_eq!(folder_hashes(&r.dir), standing, "{label}");
        assert_eq!(r.fake.head().0, h1, "{label}");
        // Marked, nothing is sent; reviewed, the one publication refused.
        assert_eq!(
            r.fake.push_bodies().len(),
            pushes + usize::from(reviewed),
            "{label}"
        );

        let synced = syns_at(&r.fake, &r.dir, true, &["sync", "--if-repo"]).await;
        let label = format!("reviewed {reviewed}: {}", told(&synced));
        assert_eq!(exit_of(&synced), Some(0), "{label}");
        assert_eq!(
            warnings(&synced),
            vec![format!("warning: 1 {READER_WARNING}{KEPT_A}")],
            "{label}"
        );
        assert_eq!(folder_hashes(&r.dir), standing, "{label}");
        assert_eq!(r.fake.head().0, h1, "{label}");
    }
}

/// R5: a reader with nothing kept runs `continue` as before: the head's
/// change taken, `Synced`, no warning, no role asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_continue_with_nothing_kept_takes_the_head() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    let h1 = r.fake.commit_changes(&[("a.md", Some("a1\n"))]);

    let ran = syns_at(&r.fake, &r.dir, true, &["resolution", "continue"]).await;
    assert_eq!(exit_of(&ran), Some(0), "{}", told(&ran));
    assert!(
        String::from_utf8_lossy(&ran.stdout).contains("Synced alice/proj"),
        "{}",
        told(&ran)
    );
    assert!(warnings(&ran).is_empty(), "{}", told(&ran));
    assert_eq!(read(&r.dir, "a.md"), "a1\n");
    assert_eq!(r.copy.base().unwrap().commit_sha(), Some(h1.as_str()));
    assert_eq!(r.fake.record_reads(), 0);
}

/// R6: a writer's continue is as before: a collision the sync raised
/// publishes once reviewed, reading no role; a fresh collision met by a
/// continue with nothing standing answers resolution required; a reader
/// made writer meets a kept collision as a resolution; signed out over a
/// standing resolution, a sign-in is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_writers_continue_is_as_before() {
    let e = env().await;

    // A collision raised by the sync, reviewed and continued.
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    write_files(&r.dir, &[("a.md", "mine\n")]);
    r.fake.commit_changes(&[("a.md", Some("theirs\n"))]);
    let collided = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&collided), Some(4), "{}", told(&collided));
    let reads = r.fake.record_reads();
    write_files(&r.dir, &[("a.md", "both\n")]);
    let signed_out = syns_at(&r.fake, &r.dir, false, &["resolution", "continue"]).await;
    assert_eq!(exit_of(&signed_out), Some(1), "{}", told(&signed_out));
    assert!(
        String::from_utf8_lossy(&signed_out.stderr)
            .contains("authentication required — run 'syns login' first"),
        "{}",
        told(&signed_out)
    );
    assert!(r.copy.resolution().unwrap().is_some());
    let published = syns_at(&r.fake, &r.dir, true, &["--json", "resolution", "continue"]).await;
    assert_eq!(exit_of(&published), Some(0), "{}", told(&published));
    let document: Value = serde_json::from_slice(&published.stdout)
        .unwrap_or_else(|_| panic!("{}", told(&published)));
    assert_eq!(document["outcome"], "synced", "{}", told(&published));
    assert!(document["publication"].is_object(), "{}", told(&published));
    assert!(warnings(&published).is_empty(), "{}", told(&published));
    assert_eq!(r.fake.head().1["a.md"], "both\n");
    assert_eq!(
        r.fake.record_reads(),
        reads,
        "no role read over a standing resolution"
    );

    // A fresh collision met by a continue with nothing standing.
    write_files(&r.dir, &[("a.md", "again\n")]);
    let h2 = r.fake.commit_changes(&[("a.md", Some("theirs again\n"))]);
    let fresh = syns_at(&r.fake, &r.dir, true, &["resolution", "continue"]).await;
    assert_eq!(exit_of(&fresh), Some(4), "{}", told(&fresh));
    assert!(r.copy.resolution().unwrap().is_some());
    assert!(read(&r.dir, "a.md").contains("<<<<<<<"));
    assert_eq!(r.fake.head().0, h2);
    // Continued with the markers standing, it is handed back as before.
    let marked = read(&r.dir, "a.md");
    let again = syns_at(&r.fake, &r.dir, true, &["resolution", "continue"]).await;
    assert_eq!(exit_of(&again), Some(4), "{}", told(&again));
    assert!(r.copy.resolution().unwrap().is_some());
    assert_eq!(read(&r.dir, "a.md"), marked);
    assert_eq!(r.fake.head().0, h2);

    // A reader's kept collision, the role then raised to `write`.
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    write_files(&r.dir, &[("a.md", "mine\n")]);
    let h1 = r.fake.commit_changes(&[("a.md", Some("theirs\n"))]);
    let kept = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&kept), Some(0), "{}", told(&kept));
    r.fake.admit_as(None);
    let met = syns_at(&r.fake, &r.dir, true, &["resolution", "continue"]).await;
    assert_eq!(exit_of(&met), Some(4), "{}", told(&met));
    let resolution = r.copy.resolution().unwrap().expect("a resolution");
    assert!(
        resolution.collisions.iter().any(|(path, _)| path == "a.md"),
        "{resolution:?}"
    );
    assert_eq!(r.fake.head().0, h1);
    assert_eq!(r.fake.head().1["a.md"], "theirs\n");
}

/// A writer made a reader while an interrupted publication stands in the
/// outbox, nothing else standing: the continue leaves it unsent and
/// converges as the reader's sync does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_readers_continue_resumes_no_standing_publication() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.admit_as(Some(json!("read")));
    write_files(&r.dir, &[("a.md", "mine\n")]);
    r.copy
        .write_outbox(&Outbox {
            parent_commit: Some(r.h0.clone()),
            tree: folder_hashes(&r.dir),
        })
        .unwrap();

    let ran = syns_at(&r.fake, &r.dir, true, &["resolution", "continue"]).await;

    assert_eq!(exit_of(&ran), Some(0), "{}", told(&ran));
    assert_eq!(
        warnings(&ran),
        vec![format!("warning: 1 {READER_WARNING}")],
        "{}",
        told(&ran)
    );
    assert!(r.fake.push_bodies().is_empty());
    assert_eq!(read(&r.dir, "a.md"), "mine\n");
    assert_eq!(r.fake.record_reads(), 1);
}

/// A signed-out continue of a private workspace's copy still asks for a
/// sign-in, an edit standing or not, raising no resolution.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_signed_out_continue_of_a_private_workspace_asks_for_a_sign_in() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    r.fake.make_private();
    for edit in [false, true] {
        if edit {
            write_files(&r.dir, &[("a.md", "mine\n")]);
        }
        let ran = syns_at(&r.fake, &r.dir, false, &["resolution", "continue"]).await;
        assert_eq!(exit_of(&ran), Some(1), "{}", told(&ran));
        assert!(
            String::from_utf8_lossy(&ran.stderr)
                .contains("authentication required — run 'syns login' first"),
            "{}",
            told(&ran)
        );
        assert!(r.copy.resolution().unwrap().is_none());
        assert!(r.fake.push_bodies().is_empty());
    }
}

// ---- SYNS_TOKEN in a public workspace (item a-token-for-reusable-cloud-environments)

const TOKEN_REFUSED: &str =
    "error: SYNS_TOKEN was refused \u{2014} make a new one with 'syns setup-token'\n";

/// E21, E32: a public workspace answers a refused token as signed out, with
/// no role. A sync that has work to publish says the token was refused and
/// writes nothing; a pull meeting the same collision takes the head as
/// before, and so does the sync of an account that only reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_refused_token_ends_a_sync_with_work_to_publish_and_no_pull() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n"), ("c.md", "c0\n")]).await;
    r.fake.admit_as(Some(Value::Null));
    write_files(&r.dir, &[("a.md", "mine\n")]);
    let h1 = r
        .fake
        .commit_changes(&[("a.md", Some("theirs\n")), ("c.md", Some("c1\n"))]);

    let synced = syns_under(&r.fake, &r.dir, "refused", &["sync"]).await;
    assert_eq!(exit_of(&synced), Some(1), "{}", told(&synced));
    assert_eq!(
        String::from_utf8_lossy(&synced.stderr),
        TOKEN_REFUSED,
        "{}",
        told(&synced)
    );
    assert_eq!(read(&r.dir, "a.md"), "mine\n");
    assert_eq!(read(&r.dir, "c.md"), "c0\n");
    assert_eq!(r.copy.base().unwrap().commit_sha(), Some(r.h0.as_str()));

    let pulled = syns_under(&r.fake, &r.dir, "refused", &["pull"]).await;
    assert_eq!(exit_of(&pulled), Some(0), "{}", told(&pulled));
    assert_eq!(read(&r.dir, "a.md"), "mine\n");
    assert_eq!(read(&r.dir, "c.md"), "c1\n");
    assert_eq!(r.copy.base().unwrap().commit_sha(), Some(h1.as_str()));

    r.fake.sign_in("ben-t");
    let reads = syns_under(&r.fake, &r.dir, "good", &["sync"]).await;
    assert_eq!(exit_of(&reads), Some(0), "{}", told(&reads));
    assert_eq!(
        warnings(&reads),
        vec![format!("warning: 1 {READER_WARNING}{KEPT_A}")]
    );
}

/// E31: a refused token's continue leaves the resolution and its snapshots
/// standing, so the same command under a good token publishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_refused_tokens_continue_keeps_the_resolution() {
    let e = env().await;
    let r = reader_checkout(&e, &[("a.md", "a0\n")]).await;
    write_files(&r.dir, &[("a.md", "mine\n")]);
    r.fake.commit_changes(&[("a.md", Some("theirs\n"))]);
    let raised = syns_at(&r.fake, &r.dir, true, &["sync"]).await;
    assert_eq!(exit_of(&raised), Some(4), "{}", told(&raised));
    write_files(&r.dir, &[("a.md", "merged\n")]);
    let snapshot = r.copy.local_snapshot().unwrap();

    r.fake.admit_as(Some(Value::Null));
    let refused = syns_under(&r.fake, &r.dir, "refused", &["resolution", "continue"]).await;
    assert_eq!(exit_of(&refused), Some(1), "{}", told(&refused));
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        TOKEN_REFUSED,
        "{}",
        told(&refused)
    );
    assert!(r.copy.resolution().unwrap().is_some());
    assert_eq!(r.copy.local_snapshot().unwrap().len(), snapshot.len());
    assert_eq!(read(&r.dir, "a.md"), "merged\n");

    r.fake.admit_as(None);
    r.fake.sign_in("ben-t");
    let landed = syns_under(&r.fake, &r.dir, "good", &["resolution", "continue"]).await;
    assert_eq!(exit_of(&landed), Some(0), "{}", told(&landed));
    assert_eq!(r.fake.head().1["a.md"], "merged\n");
}
