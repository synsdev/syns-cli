//! `syns webhooks` (work/roadmap-122-webhooks FEATURE_SPEC § 3.1), the built
//! binary against a wiremock deployment of its own per test.

use assert_cmd::Command as AssertCommand;
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HOOKS: &str = "/api/v1/me/webhooks";

struct Deployment {
    rt: tokio::runtime::Runtime,
    server: MockServer,
    home: tempfile::TempDir,
    work: tempfile::TempDir,
}

impl Deployment {
    fn new() -> Deployment {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let server = rt.block_on(MockServer::start());
        let home = tempfile::tempdir().unwrap();
        syns_cli::auth::token::TokenStore::new(home.path().join("credentials.json"))
            .write("t0ken")
            .unwrap();
        Deployment {
            rt,
            server,
            home,
            work: tempfile::tempdir().unwrap(),
        }
    }

    fn serves(&self, verb: &str, at: &str, status: u16, body: Value) {
        let mut answer = ResponseTemplate::new(status);
        if status != 204 {
            answer = answer.set_body_json(body);
        }
        let mock = Mock::given(method(verb))
            .and(path(at))
            .and(header("authorization", "Bearer t0ken"))
            .respond_with(answer);
        self.rt.block_on(mock.mount(&self.server));
    }

    fn bound(self, identity: &str) -> Deployment {
        std::fs::write(self.work.path().join(".syns.yaml"), identity).unwrap();
        self
    }

    fn sent(&self) -> Vec<Value> {
        self.rt
            .block_on(self.server.received_requests())
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap_or(Value::Null))
            .collect()
    }

    /// The run's exit code and its two streams.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let output = AssertCommand::cargo_bin("syns")
            .unwrap()
            .current_dir(self.work.path())
            .env("SYNS_CONFIG_DIR", self.home.path())
            .env_remove("SYNS_URL")
            .args(["--server", &self.server.uri(), "webhooks"])
            .args(args)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }
}

fn webhook(more: Value) -> Value {
    let mut value = json!({
        "id": "wh_7f3k2m", "workspace": "alice/notes", "host": "hooks.example.com",
        "paths": ["docs/"], "fields": ["status"], "sections": [], "skip": [], "wait": 10,
        "headers": ["Authorization"], "body": false, "state": "ok", "version": 9252,
        "createdAt": "2026-12-29T10:00:00.000Z", "lastSentAt": null, "lastAnswer": null,
        "failingSince": null, "delayedSince": null, "nextTryAt": null, "stoppedAt": null,
        "stoppedReason": null
    });
    for (key, given) in more.as_object().unwrap() {
        value[key] = given.clone();
    }
    value
}

fn not_found(message: &str) -> Value {
    json!({"error": "not_found", "message": message})
}

const URL: &str = "https://hooks.example.com/in";

#[test]
fn add_sends_what_was_typed_and_shows_the_secret_once() {
    let at = Deployment::new().bound("owner: alice\nname: notes\n");
    at.serves(
        "POST",
        HOOKS,
        201,
        json!({"webhook": webhook(json!({})), "secret": "whsec_abc"}),
    );
    let (code, stdout, _) = at.run(&[
        "add",
        URL,
        "docs/",
        "./work/*/messages/**",
        "a[1].md",
        "--field",
        "status",
        "--section",
        " Log ",
        "--skip",
        "bot",
        "--wait",
        "5m",
        "--header",
        "Authorization: Bearer x:y",
        "--body",
        r#"{"n":12345678901234567890123,"t":"{{text}}"}"#,
    ]);
    assert_eq!(code, 0);
    assert_eq!(
        stdout,
        "Added wh_7f3k2m to alice/notes, from version 9252 on\nSigning secret: whsec_abc\n\
         Shown only now. A receiver that checks signatures needs it.\n"
    );
    let requests = at.rt.block_on(at.server.received_requests()).unwrap();
    let text = std::str::from_utf8(&requests[0].body).unwrap();
    assert!(text.contains(r#""body":{"n":12345678901234567890123,"t":"{{text}}"}"#));
    let mut sent = at.sent().remove(0);
    sent.as_object_mut().unwrap().remove("body");
    assert_eq!(
        sent,
        json!({
            "repo": "alice/notes", "url": URL,
            "paths": ["docs/", "work/*/messages/**", "a[1].md"],
            "fields": ["status"], "sections": ["Log"], "skip": ["bot"], "wait": 300,
            "headers": [{"name": "Authorization", "value": "Bearer x:y"}],
        })
    );
}

#[test]
fn add_leaves_out_the_body_and_says_where_no_version_stands() {
    let at = Deployment::new();
    at.serves(
        "POST",
        HOOKS,
        201,
        json!({"webhook": webhook(json!({"version": 0})), "secret": "whsec_abc"}),
    );
    let (_, stdout, _) = at.run(&["add", URL, "--repo", "Alice/Notes"]);
    assert!(stdout.starts_with("Added wh_7f3k2m to alice/notes, from the first version on\n"));
    let sent = at.sent().remove(0);
    assert_eq!(sent["repo"], "alice/notes");
    assert_eq!(sent["paths"], json!([]));
    assert_eq!(sent["wait"], 10);
    assert_eq!(sent.get("body"), None);
}

#[test]
fn a_folder_of_a_workspace_is_named_from_the_workspace() {
    let at = Deployment::new().bound("holder: alice/notes\npath: docs/handbook\n");
    at.serves(
        "POST",
        HOOKS,
        201,
        json!({"webhook": webhook(json!({})), "secret": "whsec_abc"}),
    );
    at.run(&["add", URL]);
    at.run(&["add", URL, "a/*", "."]);
    at.run(&["add", URL, "a/*", "b/"]);
    let sent = at.sent();
    let paths: Vec<&Value> = sent.iter().map(|body| &body["paths"]).collect();
    assert_eq!(sent[0]["repo"], "alice/notes");
    assert_eq!(
        paths,
        [
            &json!(["docs/handbook"]),
            &json!(["docs/handbook"]),
            &json!(["docs/handbook/a/*", "docs/handbook/b/"])
        ]
    );
}

#[test]
fn what_is_typed_wrong_is_refused_before_any_request() {
    let at = Deployment::new().bound("owner: alice\nname: notes\n");
    for (args, line) in [
        (
            vec!["--wait", "2h"],
            "configuration error: --wait takes 0s to 1h, such as 30s or 5m",
        ),
        (
            vec!["--header", "s3cret"],
            "configuration error: --header takes 'Name: value'",
        ),
        (
            vec!["--body", "{"],
            "configuration error: --body is not JSON: ",
        ),
        (
            vec!["--skip", ""],
            "configuration error: --skip cannot be empty",
        ),
        (vec![""], "configuration error: path cannot be empty"),
        (
            vec!["../x"],
            "configuration error: ../x names no path inside",
        ),
    ] {
        let (code, stdout, stderr) = at.run(&[vec!["add", URL], args].concat());
        assert_eq!((code, stdout.as_str()), (1, ""), "{line}");
        assert!(stderr.contains(line), "{stderr}");
        assert!(!stderr.contains("s3cret"), "{stderr}");
    }
    let unbound = Deployment::new();
    assert_eq!(unbound.run(&["add", URL]).0, 2, "no repository identity");
    assert!(at.sent().is_empty() && unbound.sent().is_empty());
}

#[test]
fn the_list_is_a_table_or_the_servers_own_answer() {
    let at = Deployment::new();
    let served = json!({"webhooks": [
        webhook(json!({"skip": ["bot"]})),
        webhook(json!({
            "id": "wh_a81d0q", "paths": [], "fields": [], "state": "stopped",
            "stoppedReason": "gone", "stoppedAt": "2020-12-27T12:00:00.000Z"
        })),
    ]});
    at.serves("GET", HOOKS, 200, served.clone());
    let (code, stdout, _) = at.run(&[]);
    assert_eq!(code, 0);
    for part in [
        "ID",
        "WORKSPACE",
        "SENDS TO",
        "WATCHES",
        "STATE",
        "wh_7f3k2m",
        "hooks.example.com",
        "docs/ \u{b7} field status \u{b7} skip bot",
        "ok, nothing sent yet",
        "everything",
        "stopped 27 Dec 2020: 410",
    ] {
        assert!(stdout.contains(part), "{part} in {stdout}");
    }
    let (_, stdout, _) = at.run(&["--json"]);
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap(), served);

    let none = Deployment::new();
    none.serves("GET", HOOKS, 200, json!({"webhooks": []}));
    assert_eq!(none.run(&[]), (0, "No webhooks\n".into(), String::new()));
}

#[test]
fn resume_says_what_is_left_to_look_through() {
    for (behind, left) in [
        (6, "6 versions to look through"),
        (1, "1 version to look through"),
        (0, "nothing new"),
    ] {
        let at = Deployment::new();
        at.serves(
            "POST",
            &format!("{HOOKS}/wh_a81d0q/resume"),
            200,
            json!({"webhook": webhook(json!({"id": "wh_a81d0q", "version": 311})), "behind": behind}),
        );
        assert_eq!(
            at.run(&["resume", "wh_a81d0q"]).1,
            format!("Resumed wh_a81d0q from version 311: {left}\n")
        );
    }
}

#[test]
fn remove_answers_the_id() {
    let at = Deployment::new();
    at.serves("DELETE", &format!("{HOOKS}/wh_p20c9x"), 204, Value::Null);
    assert_eq!(
        at.run(&["remove", "wh_p20c9x"]).1,
        "Removed wh_p20c9x\n".to_string()
    );
    let (_, stdout, _) = at.run(&["remove", "wh_p20c9x", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap(),
        json!({"id": "wh_p20c9x"})
    );
}

#[test]
fn a_404_says_which_is_missing() {
    let resume = format!("{HOOKS}/wh_7f3k2m/resume");
    let line = |at: &Deployment, args: &[&str]| {
        let (code, stdout, stderr) = at.run(args);
        assert_eq!((code, stdout.as_str()), (1, ""));
        stderr.trim().trim_start_matches("error: ").to_string()
    };

    let at = Deployment::new();
    at.serves("POST", &resume, 404, not_found("Webhook not found"));
    assert_eq!(
        line(&at, &["resume", "wh_7f3k2m"]),
        "webhook not found: wh_7f3k2m"
    );

    let at = Deployment::new();
    at.serves("POST", &resume, 404, not_found("Repository not found"));
    at.serves("GET", HOOKS, 200, json!({"webhooks": [webhook(json!({}))]}));
    assert_eq!(
        line(&at, &["resume", "wh_7f3k2m"]),
        "repository not found: alice/notes"
    );

    let at = Deployment::new();
    at.serves("POST", HOOKS, 404, not_found("Repository not found"));
    assert_eq!(
        line(&at, &["add", URL, "--repo", "alice/absent"]),
        "repository not found: alice/absent"
    );

    let at = Deployment::new();
    for (verb, path) in [("GET", HOOKS), ("POST", HOOKS), ("POST", &resume)] {
        at.serves(verb, path, 404, not_found("Not found"));
    }
    for args in [
        vec![],
        vec!["add", URL, "--repo", "alice/notes"],
        vec!["resume", "wh_7f3k2m"],
    ] {
        assert_eq!(line(&at, &args), "this server has no webhooks");
    }
}

#[test]
fn a_refusal_of_the_servers_is_told_in_its_words() {
    let at = Deployment::new();
    at.serves(
        "POST",
        HOOKS,
        403,
        json!({"error": "forbidden", "message": "Webhook limit reached (20)"}),
    );
    let (code, _, stderr) = at.run(&["add", URL, "--repo", "alice/notes"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("Webhook limit reached (20)"), "{stderr}");
}

#[test]
fn every_one_needs_a_sign_in() {
    let at = Deployment::new();
    std::fs::remove_file(at.home.path().join("credentials.json")).unwrap();
    for args in [
        vec![],
        vec!["add", URL, "--repo", "alice/notes"],
        vec!["resume", "wh_7f3k2m"],
        vec!["remove", "wh_7f3k2m"],
    ] {
        assert_eq!(at.run(&args).0, 1);
    }
    assert!(at.sent().is_empty());
}
