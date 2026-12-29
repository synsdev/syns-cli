//! `syns webhooks` (work/roadmap-122-webhooks FEATURE_SPEC § 3.1): a
//! person's own webhooks, each calling an address of theirs when files
//! change in a workspace they can read. The server keeps and sends them;
//! nothing here stays running.

use chrono::{DateTime, Datelike, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::auth::token::TokenStore;
use crate::client::SynsClient;
use crate::commands::watch::{named, watched_paths};
use crate::config::Config;
use crate::errors::CliError;
use crate::output::Output;
use crate::read::bind_repository;
use crate::repo::folder::FolderScope;

#[derive(clap::Subcommand, Debug, Clone)]
pub enum WebhooksAction {
    /// Call an address when files change in this workspace
    ///
    /// Call an https address when files change in this workspace: one signed POST for the
    /// changes of --wait after the first, naming each changed file. The signing secret is
    /// shown this once.
    Add(AddArgs),
    /// Start a stopped or failing webhook again, from where it was
    Resume {
        /// The webhook's id, as `syns webhooks` lists it
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Remove a webhook: nothing more is sent
    Remove {
        /// The webhook's id, as `syns webhooks` lists it
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(clap::Args, Debug, Clone)]
pub struct AddArgs {
    /// The https address to call
    #[arg(value_name = "URL")]
    pub url: String,
    /// Only files at these paths or under them, or matching a pattern such as
    /// 'docs/*' or 'work/*/messages/**' (all where none is given)
    #[arg(value_name = "PATH")]
    pub paths: Vec<String>,
    /// Only when this frontmatter key's value changed (repeatable)
    #[arg(long = "field", value_name = "KEY")]
    pub fields: Vec<String>,
    /// Only when the body of this `## ` section changed (repeatable)
    #[arg(long = "section", value_name = "HEADING")]
    pub sections: Vec<String>,
    /// Leave out versions published by this person or through this integration (repeatable)
    #[arg(long = "skip", value_name = "NAME")]
    pub skip: Vec<String>,
    /// Gather changes this long after the first, from 0s to 1h
    #[arg(long, value_name = "TIME", default_value = "10s")]
    pub wait: String,
    /// Send this header too, never shown again (repeatable)
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub headers: Vec<String>,
    /// Send this JSON instead, {{text}} and {{event}} filled in
    #[arg(long, value_name = "JSON")]
    pub body: Option<String>,
    /// Another workspace or a shared folder, as OWNER/NAME
    #[arg(long, value_name = "OWNER/NAME", value_parser = crate::read::parse_repo_id)]
    pub repo: Option<String>,
}

/// A webhook as the server shows it, the parts read here.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Webhook {
    pub id: String,
    pub workspace: String,
    pub host: String,
    pub paths: Vec<String>,
    pub fields: Vec<String>,
    pub sections: Vec<String>,
    pub skip: Vec<String>,
    pub wait: u32,
    pub state: String,
    pub version: u64,
    pub last_sent_at: Option<DateTime<Utc>>,
    pub last_answer: Option<Answer>,
    pub failing_since: Option<DateTime<Utc>>,
    pub delayed_since: Option<DateTime<Utc>>,
    pub next_try_at: Option<DateTime<Utc>>,
    pub stopped_at: Option<DateTime<Utc>>,
    pub stopped_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Answer {
    pub status: Option<u16>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookList {
    pub webhooks: Vec<Webhook>,
}

#[derive(Debug, Deserialize)]
pub struct Added {
    pub webhook: Webhook,
    pub secret: String,
}

#[derive(Debug, Deserialize)]
pub struct Resumed {
    pub webhook: Webhook,
    pub behind: u64,
}

/// `EP-add-webhook`'s body.
#[derive(Debug, Serialize)]
pub struct AddRequest {
    pub repo: String,
    pub url: String,
    pub paths: Vec<String>,
    pub fields: Vec<String>,
    pub sections: Vec<String>,
    pub skip: Vec<String>,
    pub wait: u32,
    pub headers: Vec<Header>,
    /// As typed, so a number no double holds arrives as it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Box<RawValue>>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: String,
}

pub async fn cmd_webhooks(
    config: &Config,
    output: &Output,
    action: Option<WebhooksAction>,
) -> Result<(), CliError> {
    // What is typed is refused first, before the credential or any request.
    let request = match &action {
        Some(WebhooksAction::Add(args)) => add_request(args, output)?,
        _ => None,
    };
    let token = TokenStore::new(config.credentials_path())
        .read()?
        .ok_or(CliError::AuthRequired)?;
    let client = SynsClient::new(config.server_url())?;
    match action {
        None => list(&client, &token, output).await,
        Some(WebhooksAction::Resume { id }) => resume(&client, &token, output, &id).await,
        Some(WebhooksAction::Remove { id }) => {
            client
                .remove_webhook(&token, &id)
                .await
                .map_err(|e| e.webhook_or(&id))?;
            if output.is_json() {
                output.json(&serde_json::json!({ "id": id }));
            } else {
                println!("Removed {id}");
            }
            Ok(())
        }
        Some(WebhooksAction::Add(_)) => {
            let Some(request) = request else {
                return Ok(());
            };
            let (added, raw): (Added, _) = client
                .add_webhook(&token, &request)
                .await
                .map_err(|e| e.no_webhooks_or().repo_or(&request.repo))?;
            if output.is_json() {
                output.json(&raw);
                return Ok(());
            }
            let Webhook {
                id,
                workspace,
                version,
                ..
            } = added.webhook;
            let from = if version == 0 {
                "from the first version on".to_string()
            } else {
                format!("from version {version} on")
            };
            println!("Added {id} to {workspace}, {from}");
            println!("Signing secret: {}", added.secret);
            println!("Shown only now. A receiver that checks signatures needs it.");
            Ok(())
        }
    }
}

async fn list(client: &SynsClient, token: &str, output: &Output) -> Result<(), CliError> {
    let (WebhookList { webhooks }, raw) = client
        .list_webhooks(token)
        .await
        .map_err(CliError::no_webhooks_or)?;
    if output.is_json() {
        output.json(&raw);
        return Ok(());
    }
    if webhooks.is_empty() {
        println!("No webhooks");
        return Ok(());
    }
    let now = Local::now();
    let rows = webhooks
        .iter()
        .map(|webhook| {
            vec![
                webhook.id.clone(),
                webhook.workspace.clone(),
                webhook.host.clone(),
                watches(webhook),
                state(webhook, now),
            ]
        })
        .collect();
    output.table(&["ID", "WORKSPACE", "SENDS TO", "WATCHES", "STATE"], rows);
    Ok(())
}

async fn resume(
    client: &SynsClient,
    token: &str,
    output: &Output,
    id: &str,
) -> Result<(), CliError> {
    let (Resumed { webhook, behind }, raw) = match client.resume_webhook(token, id).await {
        Ok(answer) => answer,
        Err(err) if err.names_missing_repository() => {
            // Which one is the list's to say: its person cannot read it.
            let (WebhookList { webhooks }, _) = client.list_webhooks(token).await?;
            let workspace = webhooks.into_iter().find(|w| w.id == id);
            return Err(match workspace {
                Some(webhook) => err.repo_or(&webhook.workspace),
                None => err,
            });
        }
        Err(err) => return Err(err.webhook_or(id)),
    };
    if output.is_json() {
        output.json(&raw);
        return Ok(());
    }
    let left = match behind {
        0 => "nothing new".to_string(),
        1 => "1 version to look through".to_string(),
        n => format!("{n} versions to look through"),
    };
    println!("Resumed {id} from version {}: {left}", webhook.version);
    Ok(())
}

/// What `add` sends, everything typed checked as far as it can be here.
fn add_request(args: &AddArgs, output: &Output) -> Result<Option<AddRequest>, CliError> {
    let Some((repo, folder)) = bind_repository(args.repo.as_deref(), false, output)? else {
        return Ok(None);
    };
    Ok(Some(AddRequest {
        repo,
        url: args.url.clone(),
        paths: webhook_paths(folder.as_ref(), &args.paths)?,
        fields: named(args.fields.clone(), "--field", false)?,
        sections: named(args.sections.clone(), "--section", true)?,
        skip: named(args.skip.clone(), "--skip", false)?,
        wait: wait_seconds(&args.wait)?,
        headers: args
            .headers
            .iter()
            .map(|typed| header(typed))
            .collect::<Result<_, _>>()?,
        body: args.body.as_deref().map(json_body).transpose()?,
    }))
}

/// Each PATH as `syns watch` maps it, none for everything; a folder of a
/// workspace bound here is watched through the workspace, so its own path
/// stands where none is typed.
fn webhook_paths(folder: Option<&FolderScope>, typed: &[String]) -> Result<Vec<String>, CliError> {
    Ok(match (watched_paths(folder, typed)?, folder) {
        // A folder typed with its `/` is listed with it.
        (Some(paths), _) => paths
            .into_iter()
            .zip(typed)
            .map(|(path, typed)| {
                if typed.ends_with('/') {
                    path + "/"
                } else {
                    path
                }
            })
            .collect(),
        (None, Some(folder)) if folder.identity.is_none() => vec![folder.path.clone()],
        (None, _) => Vec::new(),
    })
}

/// Digits and one of `s`, `m`, `h`, up to an hour, as seconds.
fn wait_seconds(typed: &str) -> Result<u32, CliError> {
    let refused = || CliError::Config {
        message: "--wait takes 0s to 1h, such as 30s or 5m".to_string(),
    };
    let unit = typed.chars().last().ok_or_else(refused)?;
    let digits = &typed[..typed.len() - unit.len_utf8()];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(refused());
    }
    let each = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        _ => return Err(refused()),
    };
    digits
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(each))
        .filter(|seconds| *seconds <= 3600)
        .ok_or_else(refused)
}

/// `Name: value`, split at the first `:`. The refusal never repeats what
/// was typed, which can be a secret.
fn header(typed: &str) -> Result<Header, CliError> {
    let (name, value) = typed.split_once(':').ok_or_else(|| CliError::Config {
        message: "--header takes 'Name: value'".to_string(),
    })?;
    Ok(Header {
        name: name.trim().to_string(),
        value: value.trim().to_string(),
    })
}

fn json_body(typed: &str) -> Result<Box<RawValue>, CliError> {
    serde_json::from_str(typed).map_err(|e| CliError::Config {
        message: format!("--body is not JSON: {e}"),
    })
}

/// The WATCHES column: what it is for, and its wait where not the usual.
fn watches(webhook: &Webhook) -> String {
    let mut parts = vec![if webhook.paths.is_empty() {
        "everything".to_string()
    } else {
        webhook.paths.join(", ")
    }];
    for (what, names) in [
        ("field", &webhook.fields),
        ("section", &webhook.sections),
        ("skip", &webhook.skip),
    ] {
        parts.extend(names.iter().map(|name| format!("{what} {name}")));
    }
    if webhook.wait != 10 {
        parts.push(format!("wait {}", duration(webhook.wait)));
    }
    parts.join(" \u{b7} ")
}

/// Seconds as `--wait` spells them, in the largest unit that holds them.
fn duration(seconds: u32) -> String {
    match seconds {
        0 => "0s".to_string(),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// The STATE column.
fn state(webhook: &Webhook, now: DateTime<Local>) -> String {
    let why = || match &webhook.last_answer {
        Some(Answer {
            status: Some(status),
            ..
        }) => status.to_string(),
        Some(Answer {
            error: Some(error), ..
        }) => error.clone(),
        _ => "no answer".to_string(),
    };
    let since = |at: Option<DateTime<Utc>>| at.map_or_else(String::new, |at| time(at, now));
    // None while a run is under way.
    let next = webhook
        .next_try_at
        .map_or_else(|| "now".to_string(), |at| time(at, now));
    match webhook.state.as_str() {
        "stopped" => {
            let day = webhook
                .stopped_at
                .map_or_else(String::new, |at| day(at.with_timezone(&Local), now));
            let why = match webhook.stopped_reason.as_deref() {
                Some("gone") => "410".to_string(),
                Some("no_access") => "you can no longer read it".to_string(),
                Some("unreadable") => "its secrets can't be read, add it again".to_string(),
                _ => {
                    let days = match (webhook.failing_since, webhook.stopped_at) {
                        (Some(from), Some(to)) => ((to - from).num_hours() + 12) / 24,
                        _ => 0,
                    };
                    format!("{} for {days} {}", why(), plural(days, "day"))
                }
            };
            format!("stopped {day}: {why}")
        }
        "delayed" => format!(
            "delayed since {}: Syns can't read the changes, next try {next}",
            since(webhook.delayed_since)
        ),
        "failing" => format!(
            "failing since {}: {}, next try {next}",
            since(webhook.failing_since),
            why()
        ),
        _ => match webhook.last_sent_at {
            Some(at) => format!("ok, last sent {}", ago(at, now)),
            None => "ok, nothing sent yet".to_string(),
        },
    }
}

fn plural(n: i64, word: &str) -> String {
    format!("{word}{}", if n == 1 { "" } else { "s" })
}

/// How long ago, in its largest unit.
fn ago(at: DateTime<Utc>, now: DateTime<Local>) -> String {
    let minutes = (now.with_timezone(&Utc) - at).num_minutes();
    match minutes {
        ..1 => "just now".to_string(),
        1..60 => format!("{minutes} min ago"),
        60..1440 => format!("{} h ago", minutes / 60),
        _ => {
            let days = minutes / 1440;
            format!("{days} {} ago", plural(days, "day"))
        }
    }
}

/// A time of today as `14:02`, any other with its day.
fn time(at: DateTime<Utc>, now: DateTime<Local>) -> String {
    let at = at.with_timezone(&Local);
    let clock = at.format("%H:%M");
    if at.date_naive() == now.date_naive() {
        clock.to_string()
    } else {
        format!("{} {clock}", day(at, now))
    }
}

/// `27 Dec`, with its year where not this one.
fn day(at: DateTime<Local>, now: DateTime<Local>) -> String {
    let format = if at.year() == now.year() {
        "%-d %b"
    } else {
        "%-d %b %Y"
    };
    at.format(format).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn webhook(more: serde_json::Value) -> Webhook {
        let mut value = serde_json::json!({
            "id": "wh_7f3k2m", "workspace": "ana/w", "host": "hooks.example.com",
            "paths": [], "fields": [], "sections": [], "skip": [], "wait": 10,
            "headers": [], "body": false, "state": "ok", "version": 3,
            "createdAt": "2026-12-29T10:00:00.000Z", "lastSentAt": null, "lastAnswer": null,
            "failingSince": null, "delayedSince": null, "nextTryAt": null, "stoppedAt": null,
            "stoppedReason": null
        });
        for (key, given) in more.as_object().unwrap() {
            value[key] = given.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_wait_is_digits_and_a_unit_up_to_an_hour() {
        for (typed, seconds) in [
            ("0s", 0),
            ("30s", 30),
            ("5m", 300),
            ("1h", 3600),
            ("60m", 3600),
        ] {
            assert_eq!(wait_seconds(typed).unwrap(), seconds, "{typed}");
        }
        for typed in [
            "",
            "s",
            "10",
            "2h",
            "3601s",
            "-1s",
            "1.5m",
            "5 m",
            "5d",
            "99999999999s",
            "é",
        ] {
            assert_eq!(
                wait_seconds(typed).unwrap_err().to_string(),
                "configuration error: --wait takes 0s to 1h, such as 30s or 5m",
                "{typed}"
            );
        }
    }

    #[test]
    fn a_header_splits_at_its_first_colon_and_a_refusal_repeats_nothing() {
        assert_eq!(
            header("Authorization:  Bearer a:b ").unwrap(),
            Header {
                name: "Authorization".to_string(),
                value: "Bearer a:b".to_string()
            }
        );
        let refused = header("s3cret").unwrap_err().to_string();
        assert!(!refused.contains("s3cret"), "{refused}");
    }

    #[test]
    fn a_body_is_json_and_sent_as_typed() {
        let typed = r#"{"n":12345678901234567890123,"t":"{{text}}"}"#;
        assert_eq!(json_body(typed).unwrap().get(), typed);
        let refused = json_body("{").unwrap_err().to_string();
        assert!(
            refused.starts_with("configuration error: --body is not JSON: "),
            "{refused}"
        );
    }

    #[test]
    fn what_it_watches_in_one_line() {
        assert_eq!(watches(&webhook(serde_json::json!({}))), "everything");
        assert_eq!(
            watches(&webhook(serde_json::json!({
                "paths": ["docs", "work/*/messages/**"], "fields": ["status"],
                "sections": ["Log"], "skip": ["bot"], "wait": 300
            }))),
            "docs, work/*/messages/** \u{b7} field status \u{b7} section Log \u{b7} skip bot \
             \u{b7} wait 5m"
        );
        assert_eq!(duration(3600), "1h");
        assert_eq!(duration(90), "90s");
        assert_eq!(duration(0), "0s");
    }

    #[test]
    fn its_state_in_one_line() {
        let now = Local.with_ymd_and_hms(2026, 12, 29, 15, 0, 0).unwrap();
        let at = |day, hour, minute| {
            Local
                .with_ymd_and_hms(2026, 12, day, hour, minute, 0)
                .unwrap()
                .to_rfc3339()
        };
        let line = |more| state(&webhook(more), now);
        assert_eq!(line(serde_json::json!({})), "ok, nothing sent yet");
        assert_eq!(
            line(serde_json::json!({"lastSentAt": at(29, 14, 56)})),
            "ok, last sent 4 min ago"
        );
        assert_eq!(
            line(serde_json::json!({
                "state": "failing", "failingSince": at(29, 14, 2), "nextTryAt": at(30, 14, 40),
                "lastAnswer": {"status": 503, "at": at(29, 14, 2)}
            })),
            "failing since 14:02: 503, next try 30 Dec 14:40"
        );
        assert_eq!(
            line(serde_json::json!({
                "state": "failing", "failingSince": at(28, 14, 2),
                "lastAnswer": {"error": "can't connect", "at": at(29, 14, 2)}
            })),
            "failing since 28 Dec 14:02: can't connect, next try now"
        );
        assert_eq!(
            line(serde_json::json!({
                "state": "delayed", "delayedSince": at(29, 14, 50), "nextTryAt": at(29, 15, 1)
            })),
            "delayed since 14:50: Syns can't read the changes, next try 15:01"
        );
        for (reason, why) in [
            ("failed", "401 for 3 days"),
            ("gone", "410"),
            ("no_access", "you can no longer read it"),
            ("unreadable", "its secrets can't be read, add it again"),
        ] {
            assert_eq!(
                line(serde_json::json!({
                    "state": "stopped", "stoppedAt": at(27, 9, 0), "stoppedReason": reason,
                    "failingSince": at(24, 9, 0), "lastAnswer": {"status": 401, "at": at(27, 8, 0)}
                })),
                format!("stopped 27 Dec: {why}")
            );
        }
    }

    #[test]
    fn how_long_ago() {
        let now = Local.with_ymd_and_hms(2026, 12, 29, 15, 0, 0).unwrap();
        for (minutes, text) in [
            (0, "just now"),
            (59, "59 min ago"),
            (125, "2 h ago"),
            (1500, "1 day ago"),
            (4000, "2 days ago"),
        ] {
            let at = now.with_timezone(&Utc) - chrono::Duration::minutes(minutes);
            assert_eq!(ago(at, now), text);
        }
    }
}
