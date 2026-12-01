//! Binary-level behaviour of `syns guide` (`cli-commands/guide/COMMAND_SPEC.md`,
//! work item syns-guide-for-agents X5–X11): one anonymous `GET /guide.md`
//! printed exactly as served, the guide under `--json`, and its refusals.

use assert_cmd::Command as AssertCommand;
use serde_json::{Value, json};
use serial_test::serial;
use tempfile::TempDir;
use wiremock::matchers::{method, path as path_matcher};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const GUIDE: &str =
    "# Syns, for agents\n\nSyns keeps folders of files as workspaces on syns.dev.\n";

/// One mock deployment, one config directory, one cache directory and one
/// working directory, all derived from the test that made them.
struct Deployment {
    rt: tokio::runtime::Runtime,
    server: MockServer,
    home: TempDir,
    cache: TempDir,
    work: TempDir,
}

impl Deployment {
    fn new() -> Deployment {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let server = rt.block_on(MockServer::start());
        Deployment {
            rt,
            server,
            home: tempfile::tempdir().expect("config dir"),
            cache: tempfile::tempdir().expect("cache dir"),
            work: tempfile::tempdir().expect("working dir"),
        }
    }

    /// The deployment answering `GET /guide.md` with `answer`.
    fn serving(answer: ResponseTemplate) -> Deployment {
        let deployment = Deployment::new();
        deployment.rt.block_on(async {
            Mock::given(method("GET"))
                .and(path_matcher("/guide.md"))
                .respond_with(answer)
                .mount(&deployment.server)
                .await
        });
        deployment
    }

    fn requests(&self) -> Vec<Request> {
        self.rt
            .block_on(async { self.server.received_requests().await.expect("requests") })
    }

    fn command(&self) -> AssertCommand {
        let mut command = AssertCommand::cargo_bin("syns").expect("syns binary");
        command
            .current_dir(self.work.path())
            .env("SYNS_CONFIG_DIR", self.home.path())
            .env("SYNS_CACHE_DIR", self.cache.path())
            .env_remove("SYNS_URL")
            .env_remove("SYNS_CALLER");
        command
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command()
            .arg("--server")
            .arg(self.server.uri())
            .args(args)
            .output()
            .expect("run syns")
    }
}

fn markdown(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_raw(body.as_bytes().to_vec(), "text/markdown; charset=utf-8")
}

fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn document(output: &std::process::Output) -> Value {
    serde_json::from_str(&stdout_of(output)).unwrap_or_else(|e| {
        panic!("stdout is no one document ({e}): {}", stdout_of(output));
    })
}

/// The names of the entries a directory holds.
fn entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

// X5: the body exactly as served, nothing on stderr, exit 0; one request,
// `GET /guide.md`, asking for markdown and carrying no credential though
// one is stored; nothing written but the install id.
#[test]
#[serial]
fn prints_the_guide_exactly_as_served_with_no_credential() {
    let deployment = Deployment::serving(markdown(GUIDE));
    syns_cli::auth::token::TokenStore::new(deployment.home.path().join("credentials.json"))
        .write_with_username("secret-token", Some("ana"))
        .expect("seed a credential");

    let output = deployment.run(&["guide"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(output.stdout, GUIDE.as_bytes());
    assert_eq!(stderr_of(&output), "");
    let requests = deployment.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method.as_str(), "GET");
    assert_eq!(request.url.path(), "/guide.md");
    assert_eq!(request.url.query(), None);
    assert_eq!(
        request.headers.get("accept").map(|v| v.to_str().unwrap()),
        Some("text/markdown")
    );
    assert!(request.headers.get("authorization").is_none());
    assert!(request.headers.get("cookie").is_none());
    assert!(
        request
            .headers
            .get("user-agent")
            .is_some_and(|v| v.to_str().unwrap().starts_with("syns/"))
    );
    assert_eq!(
        entries(deployment.home.path()),
        vec!["credentials.json".to_string(), "install-id".to_string()]
    );
    assert!(entries(deployment.work.path()).is_empty());
}

// X5: inside a Syns folder the run is the same, and the folder is left as it was.
#[test]
#[serial]
fn prints_the_same_inside_a_syns_folder_reading_nothing_of_it() {
    let deployment = Deployment::serving(markdown(GUIDE));
    // An identity naming another deployment: read, it would send the run elsewhere.
    std::fs::write(
        deployment.work.path().join(".syns.yaml"),
        "repo: ana/notes\nserver: https://elsewhere.example\n",
    )
    .expect("identity file");

    let output = deployment.run(&["guide"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(output.stdout, GUIDE.as_bytes());
    assert_eq!(deployment.requests().len(), 1);
    assert_eq!(
        entries(deployment.work.path()),
        vec![".syns.yaml".to_string()]
    );
}

// X6: the server comes from `SYNS_URL` where `--server` is not given.
#[test]
#[serial]
fn reads_the_server_from_syns_url() {
    let deployment = Deployment::serving(markdown(GUIDE));
    let output = deployment
        .command()
        .env("SYNS_URL", deployment.server.uri())
        .arg("guide")
        .output()
        .expect("run syns");
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(output.stdout, GUIDE.as_bytes());
}

// X7: `--json` answers one document whose `guide` is the body.
#[test]
#[serial]
fn answers_the_guide_as_one_document_under_json() {
    let deployment = Deployment::serving(markdown(GUIDE));
    let output = deployment.run(&["--json", "guide"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(document(&output), json!({"guide": GUIDE}));
    assert_eq!(stderr_of(&output), "");
}

// X8: a server not reached is the one unreachable line, exit 3.
#[test]
#[serial]
fn refuses_a_server_not_reached_with_exit_3() {
    let deployment = Deployment::new();
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let server = format!("http://127.0.0.1:{closed}");
    let output = deployment
        .command()
        .args(["--server", &server, "guide"])
        .output()
        .expect("run syns");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(stdout_of(&output), "");
    assert_eq!(
        stderr_of(&output),
        format!("error: could not reach server at {server}/guide.md\n")
    );

    let output = deployment
        .command()
        .args(["--server", &server, "--json", "guide"])
        .output()
        .expect("run syns");
    assert_eq!(output.status.code(), Some(3));
    let refused = document(&output);
    assert_eq!(refused["code"], "server_unreachable");
    assert_eq!(
        refused["error"],
        format!("could not reach server at {server}/guide.md")
    );
}

// X9: a server answering its app shell, as one without the guide does.
#[test]
#[serial]
fn refuses_a_server_answering_no_markdown() {
    let deployment = Deployment::serving(ResponseTemplate::new(200).set_body_raw(
        b"<!doctype html><title>Syns</title>".to_vec(),
        "text/html; charset=utf-8",
    ));
    let server = deployment.server.uri();
    let output = deployment.run(&["guide"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout_of(&output), "");
    assert_eq!(
        stderr_of(&output),
        format!("error: {server} serves no agent guide (it answered 200 text/html)\n")
    );

    let output = deployment.run(&["--json", "guide"]);
    assert_eq!(output.status.code(), Some(1));
    let refused = document(&output);
    assert_eq!(refused["code"], "not_found");
    assert_eq!(
        refused["error"],
        format!("{server} serves no agent guide (it answered 200 text/html)")
    );
}

// X9: a `404` with no media type.
#[test]
#[serial]
fn refuses_a_server_answering_404() {
    let deployment = Deployment::serving(ResponseTemplate::new(404));
    let server = deployment.server.uri();
    let output = deployment.run(&["guide"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout_of(&output), "");
    assert_eq!(
        stderr_of(&output),
        format!("error: {server} serves no agent guide (it answered 404 no type)\n")
    );
}

// A body past 1 MiB is no guide either.
#[test]
#[serial]
fn refuses_a_body_past_one_mib() {
    let deployment = Deployment::serving(markdown(&"a".repeat(1024 * 1024 + 1)));
    let output = deployment.run(&["guide"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout_of(&output), "");
    assert!(
        stderr_of(&output).contains("serves no agent guide (it answered 200 text/markdown)"),
        "{}",
        stderr_of(&output)
    );
}

// A body sent in chunks, with no `Content-Length`, is refused the moment it
// passes 1 MiB while it is read.
#[test]
#[serial]
fn refuses_a_chunked_body_past_one_mib() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let server = format!("http://{}", listener.local_addr().expect("addr"));
    // A run that never connects fails the assertions below rather than leaving the thread in `accept`.
    listener.set_nonblocking(true).expect("non-blocking");
    let serve = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() > deadline {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => return,
            }
        };
        stream.set_nonblocking(false).expect("blocking stream");
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        );
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..17 {
            if stream
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .and_then(|()| stream.write_all(&chunk))
                .and_then(|()| stream.write_all(b"\r\n"))
                .is_err()
            {
                return;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    });
    let deployment = Deployment::new();
    let output = deployment
        .command()
        .args(["--server", &server, "guide"])
        .output()
        .expect("run syns");
    serve.join().expect("server thread");
    assert_eq!(output.status.code(), Some(1), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "");
    assert_eq!(
        stderr_of(&output),
        format!("error: {server} serves no agent guide (it answered 200 text/markdown)\n")
    );
}

// A `5xx` is answered as on every other command, not as a missing guide.
#[test]
#[serial]
fn answers_a_server_error_as_every_command_does() {
    let deployment = Deployment::serving(
        ResponseTemplate::new(500)
            .set_body_json(json!({"error": "internal_error", "message": "boom"})),
    );
    let output = deployment.run(&["--json", "guide"]);
    assert_eq!(output.status.code(), Some(1));
    let refused = document(&output);
    assert_ne!(refused["code"], "not_found");
    assert!(
        !refused["error"]
            .as_str()
            .unwrap_or("")
            .contains("agent guide")
    );
}

// X10: the command takes no argument.
#[test]
#[serial]
fn refuses_an_argument_through_the_parser() {
    let deployment = Deployment::serving(markdown(GUIDE));
    let output = deployment.run(&["guide", "extra"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout_of(&output), "");
    // The parser refuses the argument to `guide`, not an unknown subcommand.
    assert!(
        stderr_of(&output).contains("'extra'"),
        "{}",
        stderr_of(&output)
    );
    assert!(
        !stderr_of(&output).contains("subcommand 'guide'"),
        "{}",
        stderr_of(&output)
    );
    assert!(deployment.requests().is_empty());
}

// X11: `syns --help` lists `guide` as its first command row; `syns guide
// --help` exits 0, which the host plugins test for.
#[test]
#[serial]
fn names_the_guide_first_in_help() {
    let deployment = Deployment::new();
    let output = deployment
        .command()
        .arg("--help")
        .output()
        .expect("run syns");
    assert_eq!(output.status.code(), Some(0));
    let help = stdout_of(&output);
    let rows: Vec<&str> = help
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .collect();
    let first = rows.first().expect("a command row");
    let mut words = first.split_whitespace();
    assert_eq!(words.next(), Some("guide"), "{help}");
    assert_eq!(
        words.collect::<Vec<_>>().join(" "),
        "How Syns works, and how to build pages for syns.dev"
    );
    assert!(
        rows.iter()
            .filter(|row| row.trim_start().starts_with("guide "))
            .count()
            == 1
    );

    let output = deployment
        .command()
        .args(["guide", "--help"])
        .output()
        .expect("run syns");
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout_of(&output).contains("as the server serves it"));
}
