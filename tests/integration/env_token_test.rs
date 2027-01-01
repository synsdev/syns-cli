//! `syns setup-token` and `SYNS_TOKEN` at the binary
//! (work/a-token-for-reusable-cloud-environments). Every run is a process
//! of its own, since the variable belongs to the whole process and the
//! library's other tests read credentials beside these.

use std::ffi::{OsStr, OsString};
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{any, body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const REFUSED: &str =
    "error: SYNS_TOKEN was refused \u{2014} make a new one with 'syns setup-token'\n";
const STORED: &str = r#"{"token": "stored-login", "username": "ana-t"}"#;

/// One deployment, and a machine holding `STORED` as its login.
struct Machine {
    rt: tokio::runtime::Runtime,
    server: MockServer,
    home: TempDir,
    cache: TempDir,
    work: TempDir,
    /// How many requests `requests` has answered.
    seen: std::cell::Cell<usize>,
}

fn session_of(username: &str) -> Value {
    json!({
        "session": {"id": "s", "userId": "u", "expiresAt": "2030-01-01T00:00:00.000Z"},
        "user": {"id": "u", "username": username, "name": "N", "email": "n@example.com", "image": null},
    })
}

/// `EP-get-session` as the server answers it: `stored-login` is `ana-t`'s
/// and `good` is `ben-t`'s until `ended`; any other credential is no one's.
struct Sessions {
    ended: Arc<AtomicBool>,
}

impl Respond for Sessions {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = match bearer(request).as_deref() {
            Some("stored-login") => session_of("ana-t"),
            Some("good") if !self.ended.load(Ordering::SeqCst) => session_of("ben-t"),
            _ => Value::Null,
        };
        ResponseTemplate::new(200).set_body_json(body)
    }
}

/// `EP-sign-out`: `200` whatever it did, and `good` ended where it `ends`.
struct SignOut {
    ended: Arc<AtomicBool>,
    ends: bool,
}

impl Respond for SignOut {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.ended.store(self.ends, Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_json(json!({"success": self.ends}))
    }
}

fn bearer(request: &Request) -> Option<String> {
    let header = request.headers.get("authorization")?.to_str().ok()?;
    header.strip_prefix("Bearer ").map(str::to_string)
}

impl Machine {
    /// A server of no readable workspace: each is answered `404` as one
    /// the caller can't read, and each publication `401`.
    fn new(sign_out_ends: bool) -> Machine {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let ended = Arc::new(AtomicBool::new(false));
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/auth/get-session"))
                .respond_with(Sessions {
                    ended: ended.clone(),
                })
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/auth/sign-out"))
                .respond_with(SignOut {
                    ended,
                    ends: sign_out_ends,
                })
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                    "error": "unauthorized", "message": "Authentication required"
                })))
                .mount(&server)
                .await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                    "error": "not_found", "message": "Repository not found"
                })))
                .with_priority(200)
                .mount(&server)
                .await;
            server
        });
        let machine = Machine {
            rt,
            server,
            home: tempfile::tempdir().expect("config dir"),
            cache: tempfile::tempdir().expect("cache dir"),
            work: tempfile::tempdir().expect("working dir"),
            seen: std::cell::Cell::new(0),
        };
        std::fs::write(machine.credentials(), STORED).expect("a login");
        machine
    }

    fn credentials(&self) -> std::path::PathBuf {
        self.home.path().join("credentials.json")
    }

    fn login_stands(&self) -> bool {
        std::fs::read_to_string(self.credentials()).is_ok_and(|text| text == STORED)
    }

    fn mount(&self, mock: Mock) {
        self.rt.block_on(mock.mount(&self.server));
    }

    /// `syns args` with `SYNS_TOKEN` at `token`, or unset. Every root a
    /// content store can stand under is this machine's, as `--purge` walks
    /// them all.
    fn command(&self, token: Option<&OsStr>, args: &[&str]) -> assert_cmd::Command {
        let mut command = assert_cmd::Command::cargo_bin("syns").expect("syns binary");
        command
            .current_dir(self.work.path())
            .env("SYNS_CONFIG_DIR", self.home.path())
            .env("SYNS_CACHE_DIR", self.cache.path())
            .env("HOME", self.home.path())
            .env("XDG_CACHE_HOME", self.home.path())
            .env("TMPDIR", self.home.path())
            .env("SYNS_URL", self.server.uri())
            .env_remove("SYNS_TOKEN")
            .args(args);
        if let Some(token) = token {
            command.env("SYNS_TOKEN", token);
        }
        command
    }

    fn run(&self, token: Option<&OsStr>, args: &[&str]) -> Output {
        self.command(token, args).output().expect("run syns")
    }

    /// Every request since the last call.
    fn requests(&self) -> Vec<Request> {
        self.rt.block_on(async {
            let all = self.server.received_requests().await.expect("requests");
            let seen = self.seen.replace(all.len());
            all[seen..].to_vec()
        })
    }
}

fn token(value: &str) -> Option<&OsStr> {
    Some(OsStr::new(value))
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("no one document ({e}): {}", stdout_of(output)))
}

fn device_code(server: &str, expires_in: u64) -> Mock {
    Mock::given(method("POST"))
        .and(path("/api/auth/device/code"))
        .and(body_partial_json(json!({"client_id": server})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "d", "user_code": "WXYZ2345",
            // Another origin than the server's, so no browser opens.
            "verification_uri": "https://example.invalid/verify",
            "expires_in": expires_in, "interval": 5
        })))
}

fn device_token(answer: ResponseTemplate) -> Mock {
    Mock::given(method("POST"))
        .and(path("/api/auth/device/token"))
        .and(body_partial_json(
            json!({"client_id": "syns-token", "device_code": "d"}),
        ))
        .respond_with(answer)
}

const PROMPT: &str = "Open this URL to authenticate: https://example.invalid/verify\nEnter code: WXYZ2345\nWaiting for authorization...\n";

// E1 to E5 and E24: the token alone on stdout, whatever else is read or
// fails after the approval, nothing stored, and `SYNS_TOKEN` never sent.
// One poll is 5 s, so the four runs wait for it together.
#[test]
fn setup_token_prints_the_token_alone_and_stores_nothing() {
    let granted =
        |token: &str| ResponseTemplate::new(200).set_body_json(json!({"access_token": token}));
    let run = |answer: ResponseTemplate, args: &'static [&'static str]| {
        std::thread::spawn(move || {
            let machine = Machine::new(true);
            machine.mount(device_code("syns-token", 60));
            machine.mount(device_token(answer));
            let output = machine.run(token("stale"), args);
            assert!(machine.login_stands(), "{args:?} changed the stored login");
            for request in machine.requests() {
                assert_ne!(bearer(&request).as_deref(), Some("stale"), "{args:?}");
                assert_ne!(
                    bearer(&request).as_deref(),
                    Some("stored-login"),
                    "{args:?}"
                );
            }
            output
        })
    };
    let named = run(granted("good"), &["setup-token"]);
    let as_json = run(granted("good"), &["setup-token", "--json"]);
    let unnamed = run(granted("unread"), &["setup-token"]);
    let unnamed_json = run(granted("unread"), &["--json", "setup-token"]);
    let denied = run(
        ResponseTemplate::new(400).set_body_json(json!({"error": "access_denied"})),
        &["setup-token"],
    );

    let named = named.join().unwrap();
    assert_eq!(named.status.code(), Some(0), "{}", stderr_of(&named));
    assert_eq!(stdout_of(&named), "good\n");
    assert_eq!(
        stderr_of(&named),
        format!(
            "{PROMPT}Token for ben-t, valid for a year. Set it as SYNS_TOKEN where you want to be signed in:\n"
        )
    );

    let as_json = as_json.join().unwrap();
    assert_eq!(as_json.status.code(), Some(0));
    assert_eq!(
        document(&as_json),
        json!({"token": "good", "username": "ben-t"})
    );
    assert_eq!(stderr_of(&as_json), PROMPT);

    let unnamed = unnamed.join().unwrap();
    assert_eq!(unnamed.status.code(), Some(0));
    assert_eq!(stdout_of(&unnamed), "unread\n");
    assert_eq!(
        stderr_of(&unnamed),
        format!(
            "{PROMPT}Token valid for a year. Set it as SYNS_TOKEN where you want to be signed in:\n"
        )
    );
    assert_eq!(
        document(&unnamed_json.join().unwrap()),
        json!({"token": "unread", "username": null})
    );

    let denied = denied.join().unwrap();
    assert_eq!(denied.status.code(), Some(1));
    assert_eq!(stdout_of(&denied), "");
    assert_eq!(
        stderr_of(&denied),
        format!("{PROMPT}error: authorization was denied\n")
    );
}

// E5: a code that runs out names this command; a server without the client
// is named as it answers, and one answering `404` sends `SYNS_TOKEN`
// nowhere to find out why.
#[test]
fn setup_token_says_why_it_made_none() {
    let machine = Machine::new(true);
    machine.mount(device_code("syns-token", 1).up_to_n_times(1));
    let expired = machine.run(None, &["setup-token"]);
    assert_eq!(expired.status.code(), Some(1));
    assert_eq!(stdout_of(&expired), "");
    assert!(
        stderr_of(&expired)
            .ends_with("error: device code expired \u{2014} please run 'syns setup-token' again\n"),
        "{}",
        stderr_of(&expired)
    );

    machine.requests();
    let absent = machine.run(token("refused"), &["setup-token"]);
    assert_eq!(stderr_of(&absent), "error: server error (404): not_found\n");
    assert_eq!(machine.requests().len(), 1);

    machine.mount(
        Mock::given(method("POST"))
            .and(path("/api/auth/device/code"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_client"})),
            ),
    );
    let older = machine.run(None, &["setup-token", "--json"]);
    assert_eq!(older.status.code(), Some(1));
    assert_eq!(
        document(&older)["error"],
        "server error (400): invalid_client"
    );
}

// E7, E8, E9, E11: whose account a run is, and that a file it does not use
// is not opened. `user` takes the name from the stored login where that is
// the credential.
#[test]
fn the_variable_is_used_in_place_of_the_stored_login() {
    let machine = Machine::new(true);
    let account = |value: Option<&OsStr>| {
        let output = machine.run(value, &["whoami", "--json"]);
        assert_eq!(output.status.code(), Some(0), "{}", stdout_of(&output));
        document(&output)["username"].as_str().unwrap().to_string()
    };
    for unset in [None, token(""), token(" \n")] {
        assert_eq!(account(unset), "ana-t", "{unset:?}");
    }
    assert_eq!(account(token("good")), "ben-t");
    assert_eq!(account(token(" good\r\n")), "ben-t");

    machine.requests();
    machine.run(token("good"), &["user"]);
    let asked: Vec<String> = machine
        .requests()
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    assert!(
        asked.contains(&"/api/v1/users/ben-t".to_string()),
        "{asked:?}"
    );

    std::fs::write(machine.credentials(), "{ not json").unwrap();
    assert_eq!(account(token("good")), "ben-t");
}

// E20, E22, E25: a refused token is named as the cause by every command,
// its value nowhere in what they print; one that is no token at all is sent
// nowhere, and the stored login never stands in for it.
#[test]
fn a_refused_token_is_named_by_every_command() {
    let machine = Machine::new(true);
    std::fs::write(
        machine.work.path().join(".syns.yaml"),
        "owner: alice\nname: proj\n",
    )
    .unwrap();
    std::fs::write(machine.work.path().join("a.md"), "a\n").unwrap();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut values: Vec<(OsString, bool)> = vec![
        ("refused-token".into(), true),
        ("two words".into(), false),
        ("t\u{f6}ken".into(), false),
        ("tok\u{1}en".into(), false),
    ];
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        values.push((OsStr::from_bytes(b"tok\xffen").to_os_string(), false));
    }
    for (value, sent) in &values {
        let shown = value.to_string_lossy();
        for args in [
            &["whoami"][..],
            &["push"],
            &["sync"],
            &["pull"],
            &["status"],
            &["pull", "alice/other", "elsewhere", "--path", "docs"],
        ] {
            // Only the folder pull names another workspace than the one it stands in.
            let outside = tempfile::tempdir().unwrap();
            let mut command = machine.command(Some(value.as_os_str()), args);
            if args.contains(&"--path") {
                command.current_dir(outside.path());
            }
            let output = command.output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{shown}: {args:?}");
            assert_eq!(stderr_of(&output), REFUSED, "{shown}: {args:?}");
            assert!(!stdout_of(&output).contains(shown.as_ref()), "{args:?}");
        }
        let synced = document(&machine.run(Some(value.as_os_str()), &["sync", "--json"]));
        assert_eq!(synced["outcome"], "credential_failure", "{synced}");
        let read = document(&machine.run(Some(value.as_os_str()), &["status", "--json"]));
        assert_eq!(read["code"], "auth_required", "{read}");
        let watched =
            document(&machine.run(Some(value.as_os_str()), &["watch", "--once", "--json"]));
        assert_eq!(watched["code"], "auth_required", "{watched}");
        let credentials: std::collections::BTreeSet<String> =
            machine.requests().iter().filter_map(bearer).collect();
        let expected = sent.then(|| shown.to_string());
        assert_eq!(credentials, expected.into_iter().collect(), "{shown}");
    }

    let help = machine.run(token("refused-token"), &["--help"]);
    assert!(stdout_of(&help).contains("SYNS_TOKEN"));
    assert!(!stdout_of(&help).contains("refused-token"));
}

// Where the token is good the `404` stands as the answer, found out with
// one session read; without the variable nothing more is asked. A folder's
// pull says what a whole one does.
#[test]
fn a_workspace_that_is_not_there_is_still_said_not_to_be() {
    let machine = Machine::new(true);
    for (value, session_reads) in [(token("good"), 1), (None, 0)] {
        let whole = machine.run(value, &["pull", "alice/proj"]);
        assert_eq!(whole.status.code(), Some(1));
        assert!(
            stderr_of(&whole).contains("not found") || stderr_of(&whole).contains("not_found"),
            "{}",
            stderr_of(&whole)
        );
        machine.requests();
        let folder = machine.run(value, &["pull", "alice/proj", "--path", "docs"]);
        assert_eq!(stderr_of(&folder), stderr_of(&whole));
        let asked = machine.requests();
        let sessions = asked
            .iter()
            .filter(|request| request.url.path() == "/api/auth/get-session")
            .count();
        assert_eq!(sessions, session_reads, "{value:?}");
    }
}

// E23.
#[test]
fn login_stores_nothing_while_the_variable_is_set() {
    let machine = Machine::new(true);
    for value in ["good", "two words"] {
        let output = machine.run(token(value), &["login"]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            stderr_of(&output),
            "error: configuration error: SYNS_TOKEN is set and used in place of a login \u{2014} unset it, then run 'syns login'\n"
        );
    }
    assert!(machine.requests().is_empty());
    assert!(machine.login_stands());
}

// E17 to E19, E30: the variable's token is ended only where the server no
// longer takes it, and only then is anything purged. The login stays.
#[cfg(unix)] // Windows' default store root is no environment variable's, and --purge walks it.
#[test]
fn logout_ends_the_variables_token_and_keeps_the_stored_login() {
    let purging = ["logout", "--purge"];
    let stored = |machine: &Machine| {
        let blob = machine.cache.path().join("store/s/t-1/blob");
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, "12345").unwrap();
        blob
    };

    let machine = Machine::new(true);
    let blob = stored(&machine);
    let ended = machine.run(token("good"), &["logout", "--json"]);
    assert_eq!(ended.status.code(), Some(0), "{}", stdout_of(&ended));
    assert_eq!(
        document(&ended),
        json!({"message": "Ended the token in SYNS_TOKEN"})
    );
    assert!(blob.exists());
    let again = machine.run(token("good"), &purging);
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(stderr_of(&again), REFUSED);
    assert!(blob.exists());
    assert!(machine.login_stands());

    let machine = Machine::new(true);
    let blob = stored(&machine);
    let purged = machine.run(token("good"), &purging);
    assert_eq!(
        stdout_of(&purged),
        "Ended the token in SYNS_TOKEN; removed the local content store (5 B)\n"
    );
    assert!(!blob.exists());
    assert!(machine.login_stands());

    let machine = Machine::new(false);
    let blob = stored(&machine);
    let stands = machine.run(token("good"), &purging);
    assert_eq!(stands.status.code(), Some(1));
    assert_eq!(
        stderr_of(&stands),
        "error: could not end the token in SYNS_TOKEN\n"
    );
    let offline = machine
        .command(token("good"), &purging)
        .env("SYNS_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert_eq!(offline.status.code(), Some(3), "{}", stderr_of(&offline));
    assert!(blob.exists());
    assert!(machine.login_stands());
}
