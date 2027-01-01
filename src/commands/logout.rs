use crate::auth::token::{TokenStore, check_env_token, env_token_is_set};
use crate::client::{SynsClient, check_response};
use crate::config::Config;
use crate::errors::CliError;
use crate::output::Output;
use serde_json::json;
use std::time::Duration;

const SIGN_OUT_PATH: &str = "/api/auth/sign-out";
const SIGN_OUT_TIMEOUT_SECS: u64 = 5;

/// `syns logout [--purge]`: the credential gone from the machine, and
/// under `--purge` every file of this OS user's content store too, for
/// every account and server, whether or not a credential stood (D-242 §8).
/// Under `SYNS_TOKEN` it ends that token and leaves the stored login alone.
pub async fn cmd_logout(config: &Config, output: &Output, purge: bool) -> Result<(), CliError> {
    let store = TokenStore::new(config.credentials_path());
    let message = if env_token_is_set() {
        end_env_token(config, &store).await?;
        "Ended the token in SYNS_TOKEN"
    } else {
        if let Ok(Some(token)) = store.read() {
            let _ = sign_out(config, &token).await;
        }
        store.clear()?;
        "Logged out"
    };

    if purge {
        let removed = crate::read::store::purge(&config.store_roots())?;
        if output.is_json() {
            output.json(&json!({"message": message, "removedBytes": removed}));
        } else {
            output.success(&format!(
                "{message}; removed the local content store ({})",
                crate::read::store::human_bytes(removed)
            ));
        }
        return Ok(());
    }

    if output.is_json() {
        output.json(&json!({"message": message}));
    } else {
        output.success(message);
    }

    Ok(())
}

/// Ends the session of `token`. Roadmap 277: sent through the one client
/// every request shares, held to its own short bound.
async fn sign_out(config: &Config, token: &str) -> Result<(), CliError> {
    let url = format!("{}{SIGN_OUT_PATH}", config.server_url());
    // better-auth's sign-out route declares a body schema and answers a
    // body-less POST with 415, leaving the session live (issue 317).
    let response = crate::client::api_client(config.server_url())?
        .post(&url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(SIGN_OUT_TIMEOUT_SECS))
        .json(&json!({}))
        .send()
        .await?;
    check_response(response).await.map(|_| ())
}

/// Ends the token in `SYNS_TOKEN`, which nothing else lists or ends. The
/// server answers `200` to a sign-out that ended nothing, so the token is
/// known to be a session before it and to be none after it.
async fn end_env_token(config: &Config, store: &TokenStore) -> Result<(), CliError> {
    let client = SynsClient::new(config.server_url())?;
    check_env_token(&client).await?;
    if let Some(token) = store.read()? {
        sign_out(config, &token).await?;
    }
    match check_env_token(&client).await {
        Err(CliError::AuthRequired) => Ok(()),
        Ok(()) => Err(CliError::Io {
            message: "could not end the token in SYNS_TOKEN".into(),
        }),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[tokio::test]
    #[serial]
    async fn logout_clears_credentials_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path().join("credentials.json"));
        store.write("existing-token").unwrap();

        unsafe { std::env::set_var("SYNS_CONFIG_DIR", dir.path()) };
        let config = Config::new(Some("http://127.0.0.1:1")).unwrap();
        let output = Output::new(false);

        let result = cmd_logout(&config, &output, false).await;
        unsafe { std::env::remove_var("SYNS_CONFIG_DIR") };

        assert!(result.is_ok());
        assert!(!config.credentials_path().exists());
        let read_result = TokenStore::new(config.credentials_path()).read().unwrap();
        assert_eq!(read_result, None);
    }

    #[tokio::test]
    #[serial]
    async fn logout_posts_sign_out_as_json_empty_object_with_bearer() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(SIGN_OUT_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("SYNS_CONFIG_DIR", dir.path()) };
        let config = Config::new(Some(&server.uri())).unwrap();
        TokenStore::new(config.credentials_path())
            .write("live-token")
            .unwrap();
        let output = Output::new(false);

        let result = cmd_logout(&config, &output, false).await;
        unsafe { std::env::remove_var("SYNS_CONFIG_DIR") };
        assert!(result.is_ok());
        assert!(!config.credentials_path().exists());

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "one sign-out request");
        let req = &requests[0];
        assert_eq!(
            req.headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer live-token")
        );
        let content_type = req
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "sign-out must be sent as JSON (better-auth answers 415 otherwise), got {content_type:?}"
        );
        let body: serde_json::Value = serde_json::from_slice(&req.body).expect("JSON body");
        assert_eq!(body, json!({}));
    }

    #[tokio::test]
    #[serial]
    async fn logout_succeeds_when_not_logged_in() {
        let dir = tempfile::tempdir().unwrap();

        unsafe { std::env::set_var("SYNS_CONFIG_DIR", dir.path()) };
        let config = Config::new(Some("http://127.0.0.1:1")).unwrap();
        let output = Output::new(false);

        let result = cmd_logout(&config, &output, false).await;
        unsafe { std::env::remove_var("SYNS_CONFIG_DIR") };

        assert!(result.is_ok());
    }
}
