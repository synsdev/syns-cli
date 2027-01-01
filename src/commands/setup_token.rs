use std::io::Write;

use crate::auth::device::DeviceAuthFlow;
use crate::client::SynsClient;
use crate::config::Config;
use crate::errors::CliError;
use crate::output::Output;
use serde_json::json;

/// `syns setup-token`: a token of a year for the person who approves it,
/// printed and stored nowhere. It stands alone on stdout, so it can be piped
/// into a secret store; the approval's lines and the label go to stderr.
pub async fn cmd_setup_token(config: &Config, output: &Output) -> Result<(), CliError> {
    let token = DeviceAuthFlow::run(config.server_url(), "syns-token", "setup-token").await?;

    // From here the token exists and nothing lists it, so it is printed
    // whether or not its account can be read.
    let username = match SynsClient::new(config.server_url()) {
        Ok(client) => client.get_session(&token).await.ok(),
        Err(_) => None,
    }
    .map(|(session, _raw)| session.user.username);

    let printed = if output.is_json() {
        format!("{:#}", json!({"token": token, "username": username}))
    } else {
        let whose = username.map_or_else(String::new, |name| format!(" for {name},"));
        eprintln!(
            "Token{whose} valid for a year. Set it as SYNS_TOKEN where you want to be signed in:"
        );
        token
    };
    // Not `println!`, which panics where the reader of a pipe is gone.
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{printed}")
        .and_then(|()| stdout.flush())
        .map_err(|err| CliError::Io {
            message: format!("could not write the token: {err}"),
        })
}
