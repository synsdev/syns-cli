//! `syns guide` (`cli-commands/guide/COMMAND_SPEC.md`): the agent guide the
//! server serves at `/guide.md` (`EP-guide`), printed exactly as served. The
//! run reads no credential, working copy, identity file, store or cache, so it
//! answers alike in every directory.

use std::io::Write;

use crate::client::{ANSWER_STALL, SynsClient};
use crate::config::Config;
use crate::errors::CliError;
use crate::output::Output;

/// The largest guide the run takes: a body past it is no guide.
pub const GUIDE_MAX: usize = 1024 * 1024;

pub async fn cmd_guide(config: &Config, output: &Output) -> Result<(), CliError> {
    let server = config.server_url().trim_end_matches('/').to_string();
    let guide = read_guide(&server).await?;
    if output.is_json() {
        output.json(&serde_json::json!({ "guide": String::from_utf8_lossy(&guide) }));
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&guide)
            .and_then(|()| stdout.flush())
            .map_err(|e| CliError::Io {
                message: format!("could not write the guide: {e}"),
            })?;
    }
    Ok(())
}

/// The guide's bytes, or the refusal its answer earns: a `404`, a `200` that
/// is not markdown and a body past `GUIDE_MAX` are no guide; any other
/// refusal is answered as on every other command.
async fn read_guide(server: &str) -> Result<Vec<u8>, CliError> {
    let client = SynsClient::new(server)?;
    let response = client.get_guide().await?;
    let status = response.status();
    let media = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let none = || CliError::NoGuide {
        server: server.to_string(),
        answered: format!(
            "{} {}",
            status.as_u16(),
            media.as_deref().unwrap_or("no type")
        ),
    };
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(none());
    }
    let response = crate::client::check_response(response).await?;
    if !response.status().is_success() || media.as_deref() != Some("text/markdown") {
        return Err(none());
    }
    if response
        .content_length()
        .is_some_and(|length| length > GUIDE_MAX as u64)
    {
        return Err(none());
    }
    match read_bounded(response).await? {
        Some(body) => Ok(body),
        None => Err(none()),
    }
}

/// The body chunk by chunk, each arriving within `ANSWER_STALL`; `None` the
/// moment it passes `GUIDE_MAX`. A stalled or failed body is the server
/// unreachable, as on every other read.
async fn read_bounded(mut response: reqwest::Response) -> Result<Option<Vec<u8>>, CliError> {
    let url = response.url().to_string();
    let unreachable = || CliError::ServerUnreachable { url: url.clone() };
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout(ANSWER_STALL, response.chunk()).await {
            Err(_) | Ok(Err(_)) => return Err(unreachable()),
            Ok(Ok(None)) => return Ok(Some(body)),
            Ok(Ok(Some(chunk))) => {
                if body.len() + chunk.len() > GUIDE_MAX {
                    return Ok(None);
                }
                body.extend_from_slice(&chunk);
            }
        }
    }
}
