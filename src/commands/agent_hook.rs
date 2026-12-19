use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use super::sync::AGENT_HOOK_FAIL_ON_KEPT_WORK;

const GROK_INTEGRATION: &str = "grok-build";
const SYNS_ENV: [&str; 3] = ["SYNS_INTEGRATION", "SYNS_RUN", "SYNS_TRIGGER"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookProcessEnv {
    grok_workspace_root: Option<Result<String, String>>,
    syns_integration: bool,
    syns_run: bool,
    syns_trigger: bool,
}

impl HookProcessEnv {
    fn current() -> Self {
        Self {
            grok_workspace_root: env_string("GROK_WORKSPACE_ROOT"),
            syns_integration: std::env::var_os(SYNS_ENV[0]).is_some(),
            syns_run: std::env::var_os(SYNS_ENV[1]).is_some(),
            syns_trigger: std::env::var_os(SYNS_ENV[2]).is_some(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookExit {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookInvocation {
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

pub trait HookRunner {
    fn run(&mut self, invocation: HookInvocation) -> HookExit;
}

pub struct ProcessRunner;

impl HookRunner for ProcessRunner {
    fn run(&mut self, invocation: HookInvocation) -> HookExit {
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                return HookExit {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("syns Grok Build hook: cannot find syns executable: {error}\n"),
                };
            }
        };
        let output = Command::new(executable)
            .args(&invocation.args)
            .current_dir(&invocation.cwd)
            .envs(&invocation.env)
            .stdin(Stdio::null())
            .output();
        match output {
            Ok(output) => HookExit {
                code: output.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            Err(error) => HookExit {
                code: 1,
                stdout: String::new(),
                stderr: format!("syns Grok Build hook: cannot run syns: {error}\n"),
            },
        }
    }
}

pub fn cmd_grok_build() -> ! {
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        let _ = writeln!(
            std::io::stderr(),
            "syns Grok Build hook: cannot read hook input: {error}"
        );
        std::process::exit(2);
    }
    let env = HookProcessEnv::current();
    let mut runner = ProcessRunner;
    let result = run_grok_build(&input, &env, &mut runner);
    if !result.stdout.is_empty() {
        let _ = std::io::stdout().write_all(result.stdout.as_bytes());
    }
    if !result.stderr.is_empty() {
        let _ = std::io::stderr().write_all(result.stderr.as_bytes());
    }
    std::process::exit(result.code);
}

pub fn run_grok_build<R: HookRunner>(
    input: &str,
    process_env: &HookProcessEnv,
    runner: &mut R,
) -> HookExit {
    let envelope: Value = match serde_json::from_str(input) {
        Ok(value) => value,
        Err(error) => return diagnostic(format!("malformed JSON: {error}"), 2),
    };
    match event_at(&envelope) {
        Some(HookEvent::UserPromptSubmit) => {
            act(&envelope, process_env, runner, "pull", "start", false)
        }
        Some(HookEvent::Stop)
            if string_at(&envelope, &["reason"]).as_deref() == Some("end_turn") =>
        {
            let active = bool_at(&envelope, &["stopHookActive", "stop_hook_active"]);
            act(&envelope, process_env, runner, "sync", "finish", active)
        }
        _ => HookExit {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
    }
}

fn act<R: HookRunner>(
    envelope: &Value,
    process_env: &HookProcessEnv,
    runner: &mut R,
    verb: &str,
    trigger: &str,
    stop_hook_active: bool,
) -> HookExit {
    let root = match root(envelope, process_env) {
        Ok(root) => root,
        Err(message) => {
            if stop_hook_active {
                return HookExit {
                    code: 0,
                    stdout: String::new(),
                    stderr: format!("syns sync still fails: {message}; files are kept.\n"),
                };
            }
            return diagnostic(message, 2);
        }
    };
    let session_id = string_at(envelope, &["sessionId", "session_id"]);
    let mut env = BTreeMap::new();
    defaults(process_env, session_id.as_deref(), trigger, &mut env);
    if verb == "sync" {
        env.insert(AGENT_HOOK_FAIL_ON_KEPT_WORK.to_string(), "1".to_string());
    }
    let child = runner.run(HookInvocation {
        cwd: root,
        args: vec![verb.to_string(), "--if-repo".to_string()],
        env,
    });
    if child.code == 0 {
        return HookExit {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
    }

    // Grok relays only stderr on exit 2. The CLI prints resolution steps on stdout.
    let mut stderr = child.stderr;
    stderr.push_str(&child.stdout);
    if stop_hook_active {
        stderr.push_str("syns sync still fails; files are kept.\n");
    }
    HookExit {
        code: if stop_hook_active { 0 } else { 2 },
        stdout: String::new(),
        stderr,
    }
}

fn defaults(
    process_env: &HookProcessEnv,
    session_id: Option<&str>,
    trigger: &str,
    env: &mut BTreeMap<String, String>,
) {
    if !process_env.syns_integration {
        env.insert(SYNS_ENV[0].to_string(), GROK_INTEGRATION.to_string());
    }
    if !process_env.syns_run {
        env.insert(
            SYNS_ENV[1].to_string(),
            session_id.unwrap_or("").to_string(),
        );
    }
    if !process_env.syns_trigger {
        env.insert(SYNS_ENV[2].to_string(), trigger.to_string());
    }
}

fn root(envelope: &Value, process_env: &HookProcessEnv) -> Result<PathBuf, String> {
    let root = if let Some(value) = envelope.get("workspaceRoot") {
        let Some(root) = value.as_str() else {
            return Err("bad workspaceRoot: not a string".to_string());
        };
        non_empty_root(root)?
    } else {
        let root = process_env
            .grok_workspace_root
            .as_ref()
            .ok_or_else(|| "missing workspaceRoot".to_string())?
            .as_ref()
            .map_err(|message| message.clone())?;
        non_empty_root(root)?
    };
    let path = Path::new(&root);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(path)
    };
    let canonical = absolute
        .canonicalize()
        .map_err(|error| format!("bad workspaceRoot {root}: {error}"))?;
    if !canonical.is_dir() {
        return Err(format!(
            "bad workspaceRoot {}: not a directory",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn string_at(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookEvent {
    UserPromptSubmit,
    Stop,
}

fn event_at(value: &Value) -> Option<HookEvent> {
    ["hookEventName", "hook_event_name"]
        .iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .find_map(
            |event| match event.replace('_', "").to_ascii_lowercase().as_str() {
                "userpromptsubmit" => Some(HookEvent::UserPromptSubmit),
                "stop" => Some(HookEvent::Stop),
                _ => None,
            },
        )
}

fn bool_at(value: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn non_empty_root(root: &str) -> Result<String, String> {
    if root.trim().is_empty() {
        Err("missing workspaceRoot".to_string())
    } else {
        Ok(root.to_string())
    }
}

fn env_string(key: &str) -> Option<Result<String, String>> {
    std::env::var_os(key).map(|value| {
        value
            .into_string()
            .map_err(|_| format!("bad {key}: not UTF-8"))
    })
}

fn diagnostic(message: String, code: i32) -> HookExit {
    HookExit {
        code,
        stdout: String::new(),
        stderr: format!("syns Grok Build hook: {message}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeRunner {
        exits: Vec<HookExit>,
        invocations: Vec<HookInvocation>,
    }

    impl HookRunner for FakeRunner {
        fn run(&mut self, invocation: HookInvocation) -> HookExit {
            self.invocations.push(invocation);
            self.exits.pop().unwrap_or(HookExit {
                code: 0,
                stdout: "success should be hidden".to_string(),
                stderr: String::new(),
            })
        }
    }

    fn env() -> HookProcessEnv {
        HookProcessEnv::default()
    }

    fn envelope(event: &str, root: &Path) -> String {
        serde_json::json!({
            "hookEventName": event,
            "workspaceRoot": root,
            "sessionId": "grok-session"
        })
        .to_string()
    }

    #[test]
    fn user_prompt_submit_pulls_at_the_hook_root_with_start_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = FakeRunner::default();
        let out = run_grok_build(
            &envelope("UserPromptSubmit", dir.path()),
            &env(),
            &mut runner,
        );
        assert_eq!(out.code, 0);
        assert!(out.stdout.is_empty());
        assert!(out.stderr.is_empty());
        let invocation = runner.invocations.pop().unwrap();
        assert_eq!(invocation.cwd, dir.path().canonicalize().unwrap());
        assert_eq!(invocation.args, ["pull", "--if-repo"]);
        assert_eq!(invocation.env["SYNS_INTEGRATION"], "grok-build");
        assert_eq!(invocation.env["SYNS_RUN"], "grok-session");
        assert_eq!(invocation.env["SYNS_TRIGGER"], "start");
    }

    #[test]
    fn stop_end_turn_syncs_with_finish_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let input = serde_json::json!({
            "hook_event_name": "Stop",
            "workspaceRoot": dir.path(),
            "reason": "end_turn",
            "stop_hook_active": false,
            "session_id": "s2"
        })
        .to_string();
        let mut runner = FakeRunner::default();
        let out = run_grok_build(&input, &env(), &mut runner);
        assert_eq!(out.code, 0);
        let invocation = runner.invocations.pop().unwrap();
        assert_eq!(invocation.args, ["sync", "--if-repo"]);
        assert_eq!(invocation.env["SYNS_INTEGRATION"], "grok-build");
        assert_eq!(invocation.env["SYNS_RUN"], "s2");
        assert_eq!(invocation.env["SYNS_TRIGGER"], "finish");
        assert_eq!(invocation.env[AGENT_HOOK_FAIL_ON_KEPT_WORK], "1");
    }

    #[test]
    fn real_grok_event_spelling_uses_the_canonical_field_where_the_other_is_lowercase() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = FakeRunner::default();
        let prompt = serde_json::json!({
            "hookEventName": "user_prompt_submit",
            "hook_event_name": "UserPromptSubmit",
            "workspaceRoot": dir.path(),
            "sessionId": "real-session"
        })
        .to_string();
        assert_eq!(run_grok_build(&prompt, &env(), &mut runner).code, 0);
        let invocation = runner.invocations.pop().unwrap();
        assert_eq!(invocation.args, ["pull", "--if-repo"]);
        assert_eq!(invocation.env["SYNS_TRIGGER"], "start");

        let stop = serde_json::json!({
            "hookEventName": "stop",
            "hook_event_name": "Stop",
            "workspaceRoot": dir.path(),
            "reason": "end_turn",
            "stopHookActive": false,
            "sessionId": "real-session"
        })
        .to_string();
        assert_eq!(run_grok_build(&stop, &env(), &mut runner).code, 0);
        let invocation = runner.invocations.pop().unwrap();
        assert_eq!(invocation.args, ["sync", "--if-repo"]);
        assert_eq!(invocation.env["SYNS_TRIGGER"], "finish");
        assert_eq!(invocation.env[AGENT_HOOK_FAIL_ON_KEPT_WORK], "1");
    }

    #[test]
    fn non_end_turn_stop_and_unknown_events_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = FakeRunner::default();
        let shutdown = serde_json::json!({
            "hookEventName": "Stop",
            "workspaceRoot": dir.path(),
            "reason": "shutdown"
        })
        .to_string();
        assert_eq!(run_grok_build(&shutdown, &env(), &mut runner).code, 0);
        assert_eq!(
            run_grok_build(&envelope("PostToolUse", dir.path()), &env(), &mut runner).code,
            0
        );
        assert!(runner.invocations.is_empty());
    }

    #[test]
    fn failure_exits_two_with_cli_output_until_stop_is_already_active() {
        let dir = tempfile::tempdir().unwrap();
        let failing = HookExit {
            code: 4,
            stdout: "syns resolution show\n".to_string(),
            stderr: "resolution required\n".to_string(),
        };
        let input = serde_json::json!({
            "hookEventName": "Stop",
            "workspaceRoot": dir.path(),
            "reason": "end_turn",
            "stopHookActive": false
        })
        .to_string();
        for event in [envelope("UserPromptSubmit", dir.path()), input.clone()] {
            let mut runner = FakeRunner {
                exits: vec![failing.clone()],
                invocations: vec![],
            };
            let out = run_grok_build(&event, &env(), &mut runner);
            assert_eq!(out.code, 2);
            assert_eq!(out.stderr, "resolution required\nsyns resolution show\n");
            assert!(out.stdout.is_empty());
        }

        let active = input.replace("false", "true");
        let mut runner = FakeRunner {
            exits: vec![failing],
            invocations: vec![],
        };
        let out = run_grok_build(&active, &env(), &mut runner);
        assert_eq!(out.code, 0);
        assert!(out.stdout.is_empty());
        assert_eq!(
            out.stderr,
            "resolution required\nsyns resolution show\nsyns sync still fails; files are kept.\n"
        );
    }

    #[test]
    fn malformed_json_and_missing_roots_are_visible_failures() {
        let mut runner = FakeRunner::default();
        let out = run_grok_build("{", &env(), &mut runner);
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains("malformed JSON"));
        for input in [
            serde_json::json!({"hookEventName": "UserPromptSubmit"}),
            serde_json::json!({"hookEventName": "UserPromptSubmit", "workspaceRoot": ""}),
            serde_json::json!({"hookEventName": "UserPromptSubmit", "workspaceRoot": "  "}),
        ] {
            let out = run_grok_build(&input.to_string(), &env(), &mut runner);
            assert_eq!(out.code, 2);
            assert!(out.stderr.contains("missing workspaceRoot"));
        }
        let out = run_grok_build(
            &serde_json::json!({"hookEventName": "UserPromptSubmit", "workspaceRoot": 4})
                .to_string(),
            &env(),
            &mut runner,
        );
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains("bad workspaceRoot"));
        assert!(runner.invocations.is_empty());
    }

    #[test]
    fn bad_environment_root_is_a_visible_failure() {
        let process_env = HookProcessEnv {
            grok_workspace_root: Some(Err("bad GROK_WORKSPACE_ROOT: not UTF-8".to_string())),
            ..HookProcessEnv::default()
        };
        let mut runner = FakeRunner::default();
        let input =
            serde_json::json!({"hookEventName": "UserPromptSubmit", "sessionId": "s"}).to_string();
        let out = run_grok_build(&input, &process_env, &mut runner);
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains("bad GROK_WORKSPACE_ROOT"));
        assert!(runner.invocations.is_empty());
    }

    #[test]
    fn environment_root_fallback_and_existing_provenance_values_win() {
        let dir = tempfile::tempdir().unwrap();
        let process_env = HookProcessEnv {
            grok_workspace_root: Some(Ok(dir.path().display().to_string())),
            syns_integration: true,
            syns_run: true,
            syns_trigger: true,
        };
        let mut runner = FakeRunner::default();
        let input =
            serde_json::json!({"hookEventName": "UserPromptSubmit", "sessionId": "s"}).to_string();
        let out = run_grok_build(&input, &process_env, &mut runner);
        assert_eq!(out.code, 0);
        let invocation = runner.invocations.pop().unwrap();
        assert_eq!(invocation.cwd, dir.path().canonicalize().unwrap());
        assert!(invocation.env.is_empty());
    }

    #[test]
    fn normalizes_dot_dot_roots() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("1child");
        std::fs::create_dir(&child).unwrap();
        let root = child.join("..").join("1child");
        let mut runner = FakeRunner::default();
        let out = run_grok_build(&envelope("UserPromptSubmit", &root), &env(), &mut runner);
        assert_eq!(out.code, 0);
        assert_eq!(
            runner.invocations.pop().unwrap().cwd,
            child.canonicalize().unwrap()
        );
    }
}
