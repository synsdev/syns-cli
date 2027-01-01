use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::client::SynsClient;
use crate::config::Config;
use crate::errors::CliError;

#[cfg(unix)]
const CREDENTIALS_FILE_MODE: u32 = 0o600;

/// Whether `TokenStore::read` answered this run from `SYNS_TOKEN`.
static ENV_TOKEN_READ: AtomicBool = AtomicBool::new(false);

/// The token `SYNS_TOKEN` gives, white space around it dropped: none where
/// it is unset or empty, and refused where it is no token, one being
/// printable ASCII throughout. The one place that reads the variable. Its
/// value goes into no message, and so neither does a `VarError`, which
/// prints it.
fn env_token() -> Option<Result<String, CliError>> {
    let value = std::env::var_os("SYNS_TOKEN")?;
    match value.to_str().map(str::trim) {
        Some("") => None,
        Some(token) if token.bytes().all(|b| b.is_ascii_graphic()) => Some(Ok(token.to_string())),
        _ => Some(Err(CliError::AuthRequired)),
    }
}

/// Whether `SYNS_TOKEN` stands in place of the stored login.
pub fn env_token_is_set() -> bool {
    env_token().is_some()
}

/// Asks the server whose session the token in `SYNS_TOKEN` is:
/// `AuthRequired` where it is no one's, or is no token, which is sent
/// nowhere. Nothing is asked where the variable is not set.
pub async fn check_env_token(client: &SynsClient) -> Result<(), CliError> {
    match env_token() {
        Some(token) => client.get_session(&token?).await.map(|_| ()),
        None => Ok(()),
    }
}

/// The refusal a run ends on, a `404` traced to its cause where the run's
/// credential was `SYNS_TOKEN`: the server answers a read under a refused
/// token as a signed-out one, so a private workspace is not found.
pub async fn or_refused_env_token(err: CliError, config: &Config) -> CliError {
    let not_found = matches!(
        err,
        CliError::Api {
            status: Some(404),
            ..
        }
    );
    if !not_found || !ENV_TOKEN_READ.load(Ordering::Relaxed) {
        return err;
    }
    match SynsClient::new(config.server_url()) {
        Ok(client) if matches!(check_env_token(&client).await, Err(CliError::AuthRequired)) => {
            CliError::AuthRequired
        }
        _ => err,
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Credentials {
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
}

/// The credential a run signs in with: `SYNS_TOKEN` where it is set, and the
/// login stored at `credentials_path` otherwise. Only the login is written
/// and cleared.
pub struct TokenStore {
    credentials_path: PathBuf,
}

impl TokenStore {
    pub fn new(credentials_path: PathBuf) -> TokenStore {
        TokenStore { credentials_path }
    }

    /// The token, none where the run is signed out. The stored login is not
    /// opened where `SYNS_TOKEN` is set, whatever that holds.
    pub fn read(&self) -> Result<Option<String>, CliError> {
        if let Some(token) = env_token() {
            ENV_TOKEN_READ.store(true, Ordering::Relaxed);
            return token.map(Some);
        }

        let contents = match std::fs::read_to_string(&self.credentials_path) {
            Ok(c) => c,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(CliError::Io {
                    message: format!("could not read credentials: {err}"),
                });
            }
        };

        let credentials: Credentials =
            serde_json::from_str(&contents).map_err(|err| CliError::Config {
                message: format!("invalid credentials file: {err}"),
            })?;

        if credentials.token.trim().is_empty() {
            return Ok(None);
        }

        Ok(Some(credentials.token))
    }

    /// The username stored beside the login, none under `SYNS_TOKEN`, whose
    /// account only its session names.
    pub fn read_username(&self) -> Result<Option<String>, CliError> {
        if env_token_is_set() {
            return Ok(None);
        }

        let contents = match std::fs::read_to_string(&self.credentials_path) {
            Ok(c) => c,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(CliError::Io {
                    message: format!("could not read credentials: {err}"),
                });
            }
        };

        let credentials: Credentials =
            serde_json::from_str(&contents).map_err(|err| CliError::Config {
                message: format!("invalid credentials file: {err}"),
            })?;

        Ok(credentials.username)
    }

    pub fn write(&self, token: &str) -> Result<(), CliError> {
        self.write_with_username(token, None)
    }

    pub fn write_with_username(&self, token: &str, username: Option<&str>) -> Result<(), CliError> {
        if token.trim().is_empty() {
            return Err(CliError::Config {
                message: "token must not be empty".into(),
            });
        }

        if let Some(parent) = self.credentials_path.parent() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(parent)
                    .map_err(|err| CliError::Io {
                        message: format!("could not create config directory: {err}"),
                    })?;
            }

            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(parent).map_err(|err| CliError::Io {
                    message: format!("could not create config directory: {err}"),
                })?;
            }
        }

        let json = serde_json::to_string_pretty(&Credentials {
            token: token.to_string(),
            username: username.map(String::from),
        })
        .expect("Credentials serialization should never fail");

        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::PermissionsExt;
            use tempfile::NamedTempFile;

            let parent = self
                .credentials_path
                .parent()
                .expect("credentials path should have a parent directory");

            let mut tmp = NamedTempFile::new_in(parent).map_err(|err| CliError::Io {
                message: format!("could not write credentials: {err}"),
            })?;

            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(CREDENTIALS_FILE_MODE))
                .map_err(|err| CliError::Io {
                    message: format!("could not write credentials: {err}"),
                })?;

            tmp.write_all(json.as_bytes()).map_err(|err| CliError::Io {
                message: format!("could not write credentials: {err}"),
            })?;

            tmp.persist(&self.credentials_path)
                .map_err(|err| CliError::Io {
                    message: format!("could not write credentials: {err}"),
                })?;
        }

        #[cfg(not(unix))]
        {
            use std::io::Write;
            use tempfile::NamedTempFile;

            let parent = self
                .credentials_path
                .parent()
                .expect("credentials path should have a parent directory");

            let mut tmp = NamedTempFile::new_in(parent).map_err(|err| CliError::Io {
                message: format!("could not write credentials: {err}"),
            })?;

            tmp.write_all(json.as_bytes()).map_err(|err| CliError::Io {
                message: format!("could not write credentials: {err}"),
            })?;

            tmp.persist(&self.credentials_path)
                .map_err(|err| CliError::Io {
                    message: format!("could not write credentials: {err}"),
                })?;
        }

        Ok(())
    }

    pub fn clear(&self) -> Result<(), CliError> {
        match std::fs::remove_file(&self.credentials_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CliError::Io {
                message: format!("could not remove credentials: {err}"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_creates_file_with_correct_content_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = TokenStore::new(path.clone());

        store.write("test-token-abc").unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let creds: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(creds["token"], "test-token-abc");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn write_then_read_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = TokenStore::new(path);

        store.write("my-bearer-token").unwrap();
        let result = store.read().unwrap();
        assert_eq!(result, Some("my-bearer-token".to_string()));
    }

    #[test]
    fn read_returns_none_when_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent").join("credentials.json");
        let store = TokenStore::new(path);

        let result = store.read().unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn clear_removes_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = TokenStore::new(path.clone());

        store.write("to-be-cleared").unwrap();
        assert!(path.exists());

        store.clear().unwrap();
        assert!(!path.exists());
        assert_eq!(store.read().unwrap(), None);
    }

    #[test]
    fn write_rejects_empty_and_whitespace_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = TokenStore::new(path.clone());

        let err_empty = store.write("").unwrap_err();
        assert!(matches!(err_empty, CliError::Config { .. }));

        let err_ws = store.write("   ").unwrap_err();
        assert!(matches!(err_ws, CliError::Config { .. }));

        assert!(!path.exists());
    }

    #[test]
    fn read_returns_error_for_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(&path, "not valid json").unwrap();

        let store = TokenStore::new(path);
        let err = store.read().unwrap_err();
        assert!(matches!(err, CliError::Config { .. }));
    }

    #[test]
    fn read_returns_none_for_empty_token_in_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(&path, r#"{"token": ""}"#).unwrap();

        let store = TokenStore::new(path);
        assert_eq!(store.read().unwrap(), None);
    }

    #[test]
    fn read_returns_none_for_whitespace_token_in_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(&path, r#"{"token": "   "}"#).unwrap();

        let store = TokenStore::new(path);
        assert_eq!(store.read().unwrap(), None);
    }

    #[test]
    fn write_with_username_stores_both_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = TokenStore::new(path.clone());

        store
            .write_with_username("my-token", Some("alice"))
            .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let creds: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(creds["token"], "my-token");
        assert_eq!(creds["username"], "alice");

        assert_eq!(store.read().unwrap(), Some("my-token".to_string()));
        assert_eq!(store.read_username().unwrap(), Some("alice".to_string()));
    }

    #[test]
    fn write_with_username_none_omits_username_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = TokenStore::new(path.clone());

        store.write_with_username("my-token", None).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let creds: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(creds["token"], "my-token");
        assert!(creds.get("username").is_none());

        assert_eq!(store.read_username().unwrap(), None);
    }

    #[test]
    fn read_username_returns_none_when_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent").join("credentials.json");
        let store = TokenStore::new(path);

        assert_eq!(store.read_username().unwrap(), None);
    }

    #[test]
    fn read_username_returns_none_for_legacy_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        // Legacy format: only token, no username field
        std::fs::write(&path, r#"{"token": "old-token"}"#).unwrap();

        let store = TokenStore::new(path);
        assert_eq!(store.read_username().unwrap(), None);
    }
}
