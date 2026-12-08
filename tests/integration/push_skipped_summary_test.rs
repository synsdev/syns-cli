//! `syns push --no-default-excludes`: a build folder the default excludes
//! would drop is pushed, and no skip summary is written.

use assert_cmd::Command as AssertCommand;
use serial_test::serial;
use std::fs;

use super::common::{SpawnOpts, default_push_response, spawn_mock_env};

#[test]
#[serial]
fn no_default_excludes_flag_re_includes_build_dirs() {
    let env = spawn_mock_env(SpawnOpts {
        put_response: Some(default_push_response()),
        ..Default::default()
    });

    fs::write(env.project_dir.path().join("keep.md"), "keep").unwrap();
    fs::create_dir_all(env.project_dir.path().join("dist")).unwrap();
    fs::write(env.project_dir.path().join("dist/index.html"), "h").unwrap();

    let output = AssertCommand::cargo_bin("syns")
        .expect("syns binary")
        .env("SYNS_CONFIG_DIR", env.config_dir.path())
        .env("SYNS_CACHE_DIR", env.cache_dir.path())
        .args([
            "--server",
            &env.mock_uri,
            "push",
            "--name",
            "repo",
            "--no-default-excludes",
            env.project_dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("subprocess output");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr was: {stderr}");
    assert!(
        !stderr.contains("warning:"),
        "stderr should not contain skip warning when no files were skipped — stderr: {stderr}"
    );

    // PUT body should include BOTH keep.md and dist/index.html.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let requests = env.server.received_requests().await.unwrap();
        let put_request = requests
            .iter()
            .find(|r| r.method == reqwest::Method::PUT)
            .expect("PUT request");
        let body: serde_json::Value = serde_json::from_slice(&put_request.body).unwrap();
        let files = body["files"].as_array().unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert!(paths.contains(&"keep.md"));
        assert!(paths.contains(&"dist/index.html"));
    });
}
