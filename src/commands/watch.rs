//! `syns watch` (work/syns-watch FEATURE_SPEC): one line per change to
//! the files, frontmatter keys and `## ` sections named, polling the head
//! every 15 s.
//!
//! Every request is sent once, in the bulk lane, and answered by § 2's
//! table: a `429` or `503` naming `Retry-After` holds the next poll back by
//! the larger of it and the interval, plus 0–50 % jitter; no answer, a
//! cut or undecodable one, any other `5xx`, any `3xx`, an answer of
//! another media type and a `4xx` without the server's envelope hold it
//! back one interval; a `4xx` refusal envelope ends the run. Nothing is
//! written but stdout: no store, no state, no working copy.

use std::io::Write;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::auth::token::{TokenStore, or_refused_env_token};
use crate::client::{
    ANSWER_STALL, SynsClient, VersionEntry, VersionListResponse, check_response,
    encode_path_segments, hash_mismatch, jittered, read_body, send_unretried,
};
use crate::commands::diff_since::{self, Pages, ProvenanceOut, Span, changes_path, trimmed};
use crate::commands::watch_yaml::aliases_reach_too_much;
use crate::config::Config;
use crate::errors::CliError;
use crate::output::Output;
use crate::push::collector::is_text;
use crate::read::batch::{Ask, FILE_ALONE_BYTES, Frame, Sink, answer_frames, pack};
use crate::read::run::scaled;
use crate::read::store::is_blob_hash;
use crate::read::v2::{Attempt, Change, Changes, is_shaped};
use crate::read::watched::WatchedPath;
use crate::read::{
    bind_repository, counted_from, leaving_repository, refuse_empty_path,
    refuse_reference_spelling, repository_argument, repository_read_refusal,
    version_not_found_refusal,
};
use crate::repo::folder::FolderScope;

/// The interval between the end of one cycle and the next poll, scaled by
/// `_INTERNAL_SYNS_WAIT_PERCENT`.
pub const INTERVAL: Duration = Duration::from_secs(15);

/// What `syns watch` was asked.
#[derive(Debug, Clone, Default)]
pub struct WatchArgs {
    pub paths: Vec<String>,
    pub fields: Vec<String>,
    pub sections: Vec<String>,
    pub since: Option<String>,
    pub once: bool,
    pub repo: Option<String>,
}

/// Runs the watch. A refusal under `--json` is written here, as the last
/// stdout line, so a closed stdout ends the run at exit `1` there too;
/// without `--json` it is `main`'s line on stderr.
pub async fn cmd_watch(config: &Config, output: &Output, args: WatchArgs) -> Result<(), CliError> {
    match watch(config, output, args).await {
        Err(err) if output.is_json() => {
            let err = or_refused_env_token(err, config).await;
            emit(&err.json_document().to_string());
            std::process::exit(err.exit_code());
        }
        answer => answer,
    }
}

/// Writes `line` whole and flushes it; a stdout that takes no write ends
/// the run at exit `1`, nothing written on stderr (rows 22, Known issue 8).
fn emit(line: &str) {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    let mut out = std::io::stdout().lock();
    if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
        std::process::exit(1);
    }
}

async fn watch(config: &Config, output: &Output, args: WatchArgs) -> Result<(), CliError> {
    // 1 — bind, then every refusal, before any request.
    let Some((address, folder)) = bind_repository(args.repo.as_deref(), false, output)? else {
        return Ok(());
    };
    let token = TokenStore::new(config.credentials_path())
        .read()
        .ok()
        .flatten();
    let since = match args.since {
        Some(typed) => Some(Since::of(typed)?),
        None => None,
    };
    let fields = named(args.fields, "--field", false)?;
    // A heading matches trimmed of white space at both ends (§ 4), so the
    // value is trimmed too (VERIFY O1).
    let sections = named(args.sections, "--section", true)?;
    let watched = watched_paths(folder.as_ref(), &args.paths)?
        .map(|paths| paths.into_iter().map(WatchedPath::of).collect())
        .transpose()?;
    let changes_path = changes_path(folder.as_ref(), None)?;
    let client = SynsClient::new(config.server_url())?.bulk_reads();
    let run = Watch {
        client,
        address,
        token,
        folder,
        watched,
        changes_path,
        fields,
        sections,
        json: output.is_json(),
    };
    run.run(since, args.once).await
}

/// Each `--field` or `--section` value, trimmed of white space where
/// `trim`, refused empty, each kept once in the order first typed.
pub(crate) fn named(values: Vec<String>, flag: &str, trim: bool) -> Result<Vec<String>, CliError> {
    let mut kept: Vec<String> = Vec::new();
    for value in values {
        let value = if trim {
            value.trim().to_string()
        } else {
            value
        };
        if value.is_empty() {
            return Err(CliError::Config {
                message: format!("{flag} cannot be empty"),
            });
        }
        if !kept.contains(&value) {
            kept.push(value);
        }
    }
    Ok(kept)
}

/// The watched paths as the address serves them, none where every path is
/// watched: no PATH, or one naming the root or the scoped folder. At a
/// root, an empty PATH and one opening with `/` are refused as inside a
/// folder; every PATH is checked before any is used.
pub(crate) fn watched_paths(
    folder: Option<&FolderScope>,
    typed: &[String],
) -> Result<Option<Vec<String>>, CliError> {
    let mut watched = Vec::new();
    let mut everything = typed.is_empty();
    for path in typed {
        if folder.is_none() {
            refuse_empty_path(path)?;
            if path.starts_with('/') {
                return Err(leaving_repository(path));
            }
        }
        let mapped = repository_argument(folder, Some(path))?.and_then(trimmed);
        let mapped = match (mapped, folder) {
            // The scoped folder itself, which its changes request narrows to.
            (Some(mapped), Some(folder)) if folder.identity.is_none() && mapped == folder.path => {
                None
            }
            (mapped, _) => mapped,
        };
        match mapped {
            Some(mapped) => watched.push(mapped),
            None => everything = true,
        }
    }
    Ok((!everything).then_some(watched))
}

/// `--since` as typed and as the changes request sends it.
#[derive(Debug, Clone)]
struct Since {
    typed: String,
    /// Digits or a full hash as typed; none for a prefix not yet resolved.
    sent: Option<String>,
}

impl Since {
    fn of(typed: String) -> Result<Since, CliError> {
        refuse_reference_spelling(&typed)?;
        let sent = if typed.bytes().all(|b| b.is_ascii_digit()) || is_blob_hash(&typed) {
            Some(typed.clone())
        } else {
            // A spelling its version lookup cannot carry, refused now.
            encode_path_segments(&typed)?;
            None
        };
        Ok(Since { typed, sent })
    }

    /// Whether it names the head `held`.
    fn names(&self, sent: &str, held: &Held) -> bool {
        match sent.parse::<u64>() {
            Ok(n) if !is_blob_hash(sent) => n == u64::from(held.version),
            _ => sent == held.commit,
        }
    }
}

/// The commit and version the run last read the changes up to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    commit: String,
    version: u32,
}

/// What ends a cycle short.
#[derive(Debug)]
enum Failure {
    /// Waited out: the next poll one interval on, or after a `Retry-After`
    /// where one was named.
    Wait(Option<Duration>),
    /// Ends the run.
    Refused(CliError),
}

impl Failure {
    fn refusal(self, map: impl FnOnce(CliError) -> CliError) -> Failure {
        match self {
            Failure::Refused(err) => Failure::Refused(map(err)),
            wait => wait,
        }
    }
}

/// The head's answer to a poll.
enum Head {
    /// `304`, or the held commit.
    Unchanged,
    /// No version stands for the reader.
    Null,
    At(Held),
}

/// A `Retry-After` in seconds, any length (§ 2 table).
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let seconds: u64 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    // Clamped where scaling and jitter cannot overflow; still any length
    // a server means (about 136 years).
    Some(Duration::from_secs(seconds.min(u64::from(u32::MAX))))
}

/// One send of `request` and its status read by § 2's table: a success
/// (or a `304` where `conditional`) answered, anything else a failure.
async fn send(
    request: reqwest::RequestBuilder,
    body_len: usize,
    conditional: bool,
) -> Result<reqwest::Response, Failure> {
    let response = match send_unretried(request, body_len).await {
        Ok(response) => response,
        Err(CliError::ServerUnreachable { .. }) => return Err(Failure::Wait(None)),
        Err(err) => return Err(Failure::Refused(err)),
    };
    let status = response.status();
    if status.is_success() || (conditional && status == reqwest::StatusCode::NOT_MODIFIED) {
        return Ok(response);
    }
    if matches!(
        status,
        reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE
    ) {
        return Err(Failure::Wait(retry_after(&response)));
    }
    if !status.is_client_error() || !is_shaped(&response, "application/json") {
        return Err(Failure::Wait(None));
    }
    match check_response(response).await {
        // The body cut, or no envelope in it: an edge's answer.
        Err(CliError::ServerUnreachable { .. }) | Ok(_) => Err(Failure::Wait(None)),
        Err(CliError::Api { error, .. }) if error == "unknown error" => Err(Failure::Wait(None)),
        Err(err) => Err(Failure::Refused(err)),
    }
}

/// A success's JSON body, of the entry's media type and whole; any other
/// waited out.
async fn json_of<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, Failure> {
    if !is_shaped(&response, "application/json") {
        return Err(Failure::Wait(None));
    }
    let bytes = read_body(response, ANSWER_STALL, None)
        .await
        .map_err(|_| Failure::Wait(None))?;
    serde_json::from_slice(&bytes).map_err(|_| Failure::Wait(None))
}

/// The version-not-found refusal naming `asked`.
fn version_not_found(asked: &str) -> CliError {
    CliError::Api {
        status: Some(404),
        error: "not_found".to_string(),
        context: None,
    }
    .with_version_not_found_context(version_not_found_refusal(asked))
}

/// One run's binding and what it reports.
struct Watch {
    client: SynsClient,
    address: String,
    token: Option<String>,
    folder: Option<FolderScope>,
    watched: Option<Vec<WatchedPath>>,
    changes_path: Option<String>,
    fields: Vec<String>,
    sections: Vec<String>,
    json: bool,
}

impl Watch {
    fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Cycles until a refusal, or under `--once` the first cycle that
    /// printed.
    async fn run(&self, mut since: Option<Since>, once: bool) -> Result<(), CliError> {
        let interval = scaled(INTERVAL);
        let mut held: Option<Held> = None;
        loop {
            let wait = match self.cycle(&mut held, &mut since).await {
                Ok(printed) if printed && once => return Ok(()),
                Ok(_) | Err(Failure::Wait(None)) => interval,
                Err(Failure::Wait(Some(asked))) => jittered(interval.max(scaled(asked))),
                Err(Failure::Refused(err)) => return Err(err),
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// One poll and, where the head moved, its change step; answers
    /// whether it printed.
    async fn cycle(
        &self,
        held: &mut Option<Held>,
        since: &mut Option<Since>,
    ) -> Result<bool, Failure> {
        let head = self
            .head(held.as_ref())
            .await
            .map_err(|f| f.refusal(|e| repository_read_refusal(e, &self.address)))?;
        let top = match head {
            Head::Unchanged => return Ok(false),
            Head::Null => {
                return Err(match (held.as_ref(), since.as_ref()) {
                    (None, Some(since)) => Failure::Refused(version_not_found(&since.typed)),
                    _ => Failure::Wait(None),
                });
            }
            Head::At(top) => top,
        };
        let (from, asked) = match (held.as_ref(), since.as_mut()) {
            (Some(held), _) => (held.commit.clone(), held.version.to_string()),
            (None, Some(pending)) => {
                let sent = match &pending.sent {
                    Some(sent) => sent.clone(),
                    None => {
                        let resolved = self.resolve(&pending.typed).await?;
                        pending.sent = Some(resolved.clone());
                        resolved
                    }
                };
                if pending.names(&sent, &top) {
                    *held = Some(top);
                    *since = None;
                    return Ok(false);
                }
                (sent, pending.typed.clone())
            }
            (None, None) => {
                *held = Some(top);
                return Ok(false);
            }
        };
        let lines = self.change_step(&from, &top).await.map_err(|f| {
            f.refusal(|err| {
                if err.names_missing_repository() {
                    err.repo_or(&self.address)
                } else if err.names_missing_version() {
                    err.with_version_not_found_context(version_not_found_refusal(&asked))
                } else {
                    err
                }
            })
        })?;
        for line in &lines {
            emit(line);
        }
        *held = Some(top);
        *since = None;
        Ok(!lines.is_empty())
    }

    /// `EP-v2-head`, naming the held commit as the tag where one is held.
    async fn head(&self, held: Option<&Held>) -> Result<Head, Failure> {
        let mut request = self.client.v2_get(&self.address, "head", &[], self.token());
        if let Some(held) = held {
            request = request.header(
                reqwest::header::IF_NONE_MATCH,
                format!("\"{}\"", held.commit),
            );
        }
        let response = send(request, 0, held.is_some()).await?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(Head::Unchanged);
        }
        let body: Value = json_of(response).await?;
        let (Some(commit), Some(version)) = (body.get("commit"), body.get("version")) else {
            return Err(Failure::Wait(None));
        };
        if commit.is_null() {
            return Ok(Head::Null);
        }
        let (Some(commit), Some(version)) = (
            commit.as_str().filter(|c| is_blob_hash(c)),
            version.as_u64().and_then(|v| u32::try_from(v).ok()),
        ) else {
            return Err(Failure::Wait(None));
        };
        if held.is_some_and(|held| held.commit == commit) {
            return Ok(Head::Unchanged);
        }
        Ok(Head::At(Held {
            commit: commit.to_string(),
            version,
        }))
    }

    /// A `--since` hash prefix as the number of the version it names
    /// (`EP-get-version`).
    async fn resolve(&self, typed: &str) -> Result<String, Failure> {
        let tail = format!(
            "versions/{}",
            encode_path_segments(typed).map_err(Failure::Refused)?
        );
        let request = self.client.v1_get(&self.address, &tail, &[], self.token());
        let response = send(request, 0, false).await.map_err(|f| {
            // A `404` names the repository or the version typed; every
            // other refusal (a `422` naming the spelling it refuses among
            // them) keeps the server's own words, as `syns diff --from`'s
            // do (VERIFY D1).
            f.refusal(|err| match &err {
                _ if err.names_missing_repository() => err.repo_or(&self.address),
                CliError::Api {
                    status: Some(404), ..
                } => version_not_found(typed),
                _ => err,
            })
        })?;
        let entry: VersionEntry = json_of(response).await?;
        Ok(entry.version.to_string())
    }

    /// Whether a changed entry, or for a move its old path, is watched.
    fn watches(&self, change: &Change) -> bool {
        let Some(watched) = &self.watched else {
            return true;
        };
        let at = |path: &str| watched.iter().any(|w| w.covers(path));
        at(&change.path) || change.old_path.as_deref().is_some_and(at)
    }

    /// The change step from `from` to `top`: the lines it prints, in
    /// credited version order.
    async fn change_step(&self, from: &str, top: &Held) -> Result<Vec<String>, Failure> {
        let mut query = vec![("from", from), ("to", top.commit.as_str())];
        if let Some(path) = &self.changes_path {
            query.push(("path", path.as_str()));
        }
        let request = self
            .client
            .v2_get(&self.address, "changes", &query, self.token());
        let response = send(request, 0, false).await?;
        let Changes {
            from: from_end,
            to: to_end,
            entries,
        } = json_of(response).await?;
        let kept: Vec<Change> = entries.into_iter().filter(|e| self.watches(e)).collect();
        if kept.is_empty() {
            return Ok(Vec::new());
        }

        // The named keys and sections at both ends.
        let mut reports: Vec<Report> = Vec::new();
        if self.fields.is_empty() && self.sections.is_empty() {
            reports.extend(kept.into_iter().map(|change| Report {
                change,
                fields: None,
                sections: None,
            }));
        } else {
            let at_from = self.texts(&from_end.commit, &kept, End::From).await?;
            let at_to = self.texts(&to_end.commit, &kept, End::To).await?;
            for (i, change) in kept.into_iter().enumerate() {
                let before = Doc::parse(at_from[i].as_deref());
                let after = Doc::parse(at_to[i].as_deref());
                let fields: Vec<FieldOut> = self
                    .fields
                    .iter()
                    .filter_map(|key| {
                        let (from, to) = (before.field(key), after.field(key));
                        (from != to).then(|| FieldOut {
                            key: key.clone(),
                            from,
                            to,
                        })
                    })
                    .collect();
                let sections: Vec<SectionOut> = self
                    .sections
                    .iter()
                    .filter_map(|heading| {
                        let (from, to) = (before.section(heading), after.section(heading));
                        (from != to).then(|| SectionOut {
                            heading: heading.clone(),
                            from,
                            to,
                        })
                    })
                    .collect();
                if fields.is_empty() && sections.is_empty() {
                    continue;
                }
                reports.push(Report {
                    change,
                    fields: (!self.fields.is_empty()).then_some(fields),
                    sections: (!self.sections.is_empty()).then_some(sections),
                });
            }
        }
        if reports.is_empty() {
            return Ok(Vec::new());
        }

        // The walk: each path credited the newest version that changed it.
        let span = Span {
            from: from_end.version.unwrap_or(0),
            to: top.version,
            to_commit: top.commit.clone(),
            to_is_head: true,
        };
        let paths: Vec<&str> = reports.iter().map(|r| r.change.path.as_str()).collect();
        let mut pages = WatchPages {
            watch: self,
            failure: None,
        };
        let credits = match diff_since::walk(&mut pages, &span, &paths).await {
            Ok(credits) => credits,
            Err(err) => return Err(pages.failure.take().unwrap_or(Failure::Refused(err))),
        };
        let mut lines: Vec<(u32, String)> = reports
            .into_iter()
            .zip(credits)
            .map(|(report, credit)| {
                let provenance = credit.as_ref().map(ProvenanceOut::of);
                let (version, commit) = match &credit {
                    Some(credit) => (credit.version, credit.commit.clone()),
                    None => (top.version, top.commit.clone()),
                };
                let line = self.line(report, version, &commit, provenance);
                (version, line)
            })
            .collect();
        lines.sort_by_key(|(version, _)| *version);
        Ok(lines.into_iter().map(|(_, line)| line).collect())
    }

    /// The text of each of `kept` standing at `end`, read at `commit`: one
    /// single send where the batch's limits allow, then one more for the
    /// paths answered `too_large` the first time, packed four to a read so
    /// only a file over the per-file limit is answered so again; none for a
    /// path absent there, not text, or over the per-file limit.
    async fn texts(
        &self,
        commit: &str,
        kept: &[Change],
        end: End,
    ) -> Result<Vec<Option<String>>, Failure> {
        // Each ask, the entry it reads for, and the size the changes answer
        // named (none at `F`, which it names no size for).
        let mut asks: Vec<(usize, Ask)> = Vec::new();
        for (i, change) in kept.iter().enumerate() {
            let ask = match end {
                End::From if change.status != "added" => Ask {
                    path: change
                        .old_path
                        .clone()
                        .unwrap_or_else(|| change.path.clone()),
                    have: None,
                    expect: change.old_sha.clone().filter(|s| is_blob_hash(s)),
                    size: None,
                },
                // A standing entry the answer gives no size is a gitlink,
                // never text (as `syns diff --content` reads it).
                End::To
                    if change.status != "deleted"
                        && change.size.is_some_and(|size| size <= FILE_ALONE_BYTES) =>
                {
                    Ask {
                        path: change.path.clone(),
                        have: None,
                        expect: change.new_sha.clone().filter(|s| is_blob_hash(s)),
                        size: change.size,
                    }
                }
                _ => continue,
            };
            asks.push((i, ask));
        }
        let mut texts = vec![None; kept.len()];
        let mut round: Vec<usize> = (0..asks.len()).collect();
        for last in [false, true] {
            if round.is_empty() {
                break;
            }
            // The first read packs a size it does not know as none, so it
            // splits only on the paths and the body; the second as the
            // per-file limit, four to a read.
            let round_asks: Vec<Ask> = round
                .iter()
                .map(|k| {
                    let mut ask = asks[*k].1.clone();
                    if !last {
                        ask.size = Some(ask.size.unwrap_or(0));
                    }
                    ask
                })
                .collect();
            let mut again: Vec<usize> = Vec::new();
            for chunk in pack(&round_asks) {
                let chunk_asks = &round_asks[chunk.clone()];
                let (answered, retry) = self.read_once(commit, chunk_asks, last).await?;
                for (j, text) in answered.into_iter().enumerate() {
                    texts[asks[round[chunk.start + j]].0] = text;
                }
                again.extend(retry.into_iter().map(|j| round[chunk.start + j]));
            }
            round = again;
        }
        Ok(texts)
    }

    /// One `EP-v2-read` of `asks` at `commit`, sent once: each ask's text,
    /// and the asks answered `too_large` to send again where not `last`.
    async fn read_once(
        &self,
        commit: &str,
        asks: &[Ask],
        last: bool,
    ) -> Result<(Vec<Option<String>>, Vec<usize>), Failure> {
        let paths: Vec<Value> = asks
            .iter()
            .map(|a| serde_json::json!({"path": a.path}))
            .collect();
        let body = serde_json::json!({"at": commit, "paths": paths}).to_string();
        let len = body.len();
        let request = self
            .client
            .v2_read(&self.address, self.token(), body.into_bytes());
        let response = send(request, len, false).await?;
        if !is_shaped(&response, "application/x-syns-frames") {
            return Err(Failure::Wait(None));
        }
        let sink = TextSink {
            paths: asks.iter().map(|a| a.path.clone()).collect(),
            got: Mutex::new(vec![None; asks.len()]),
        };
        let again = match answer_frames(response, commit, asks, last, &sink).await {
            Attempt::Done(again) => again,
            // Cut, undecodable or failing its check: read again next cycle.
            _ => return Err(Failure::Wait(None)),
        };
        let got = sink
            .got
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        Ok((got, again))
    }

    /// One reported path's line, human or JSON.
    fn line(
        &self,
        report: Report,
        version: u32,
        commit: &str,
        provenance: Option<ProvenanceOut>,
    ) -> String {
        let folder = self.folder.as_ref();
        let path = counted_from(folder, &report.change.path);
        let old_path = report
            .change
            .old_path
            .as_deref()
            .filter(|_| report.change.status == "renamed")
            .map(|old| counted_from(folder, old));
        if self.json {
            let line = LineOut {
                version,
                commit,
                path,
                old_path,
                status: &report.change.status,
                fields: report.fields,
                sections: report.sections,
                provenance,
            };
            return serde_json::to_string(&line).unwrap_or_default();
        }
        let shown = match &old_path {
            Some(old) => format!("{old} \u{2192} {path}"),
            None => path,
        };
        let change = if report.fields.is_none() && report.sections.is_none() {
            report.change.status.clone()
        } else {
            let mut parts: Vec<String> = Vec::new();
            for field in report.fields.iter().flatten() {
                parts.push(format!(
                    "{} {}\u{2192}{}",
                    field.key,
                    rendered(&field.from),
                    rendered(&field.to)
                ));
            }
            for section in report.sections.iter().flatten() {
                let word = match (&section.from, &section.to) {
                    (None, Some(_)) => "added",
                    (Some(_), None) => "removed",
                    _ => "changed",
                };
                parts.push(format!("## {} {word}", section.heading));
            }
            parts.join(" \u{b7} ")
        };
        let line = match provenance {
            None => format!("{version} {shown} {change} (no listed version changed it)"),
            Some(p) => {
                // `detail` reads `(no provenance recorded)` where none was.
                let detail = p.detail();
                if !p.recorded {
                    format!("{version} {shown} {change} by {} {detail}", p.publisher)
                } else if detail.is_empty() {
                    format!("{version} {shown} {change} by {}", p.publisher)
                } else {
                    format!("{version} {shown} {change} by {} ({detail})", p.publisher)
                }
            }
        };
        escaped(&line)
    }
}

/// `line` with every control character a reader could take for a line's
/// end or a terminal's command written as an escape: a written value or a
/// recorded name cannot start a line of its own (REVIEW-syns-cli I1).
fn escaped(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out
}

/// A value as the human line shows it (§ 3).
fn rendered(value: &Value) -> String {
    match value {
        Value::Null => "(none)".to_string(),
        Value::String(text) => text.replace("\r\n", "\\n").replace('\n', "\\n"),
        other => other.to_string(),
    }
}

/// Which end of a span a read is made at.
#[derive(Debug, Clone, Copy)]
enum End {
    From,
    To,
}

/// A kept entry and what of it differs.
struct Report {
    change: Change,
    fields: Option<Vec<FieldOut>>,
    sections: Option<Vec<SectionOut>>,
}

#[derive(Serialize)]
struct FieldOut {
    key: String,
    from: Value,
    to: Value,
}

#[derive(Serialize)]
struct SectionOut {
    heading: String,
    from: Option<String>,
    to: Option<String>,
}

/// § 3's JSON line, its keys in order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LineOut<'a> {
    version: u32,
    commit: &'a str,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_path: Option<String>,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<Vec<FieldOut>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sections: Option<Vec<SectionOut>>,
    provenance: Option<ProvenanceOut>,
}

/// The batch's frames as text, by ask.
struct TextSink {
    paths: Vec<String>,
    got: Mutex<Vec<Option<String>>>,
}

impl Sink for TextSink {
    fn frame(&self, index: usize, frame: Frame) -> Result<(), CliError> {
        let text = match frame {
            Frame::Ok { bytes, .. } if is_text(&bytes) => String::from_utf8(bytes).ok(),
            Frame::Mismatch { expected, actual } => {
                return Err(hash_mismatch(&self.paths[index], &expected, &actual));
            }
            _ => None,
        };
        self.got.lock().unwrap_or_else(PoisonError::into_inner)[index] = text;
        Ok(())
    }
}

/// The walk's pages, each a single send in the bulk lane; a failure is
/// kept for the cycle to read.
struct WatchPages<'a> {
    watch: &'a Watch,
    failure: Option<Failure>,
}

impl Pages for WatchPages<'_> {
    async fn page(&mut self, offset: u32) -> Result<VersionListResponse, CliError> {
        let watch = self.watch;
        let offset = offset.to_string();
        let query = [("limit", "100"), ("offset", offset.as_str())];
        let request = watch
            .client
            .v1_get(&watch.address, "versions", &query, watch.token());
        let answer = match send(request, 0, false).await {
            Ok(response) => json_of::<VersionListResponse>(response).await,
            Err(failure) => {
                Err(failure.refusal(|err| repository_read_refusal(err, &watch.address)))
            }
        };
        answer.map_err(|failure| {
            self.failure = Some(failure);
            // A stand-in: the cycle reads the failure kept above.
            CliError::Io {
                message: "the version list did not answer".to_string(),
            }
        })
    }

    /// Never asked: the walk's span always ends at the head read.
    async fn place(&mut self, _commit: &str) -> Result<Option<u32>, CliError> {
        Ok(None)
    }
}

// ---- § 4: frontmatter keys and `## ` sections ----------------------------------

/// One end of a file as § 4 reads it.
#[derive(Debug, Default)]
struct Doc {
    front: serde_json::Map<String, Value>,
    body: Vec<String>,
}

impl Doc {
    /// `text` read; none (absent, not text) reads as a file with no
    /// frontmatter and no sections.
    fn parse(text: Option<&str>) -> Doc {
        let Some(text) = text else {
            return Doc::default();
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let text = text.replace("\r\n", "\n");
        let lines: Vec<&str> = text.split('\n').collect();
        let fence_line = |line: &str, marks: &[&str]| {
            let line = line.trim_end_matches([' ', '\t']);
            marks.contains(&line)
        };
        let front = lines
            .first()
            .filter(|l| fence_line(l, &["---"]))
            .and_then(|_| {
                let close = lines
                    .iter()
                    .skip(1)
                    .position(|l| fence_line(l, &["---", "..."]))?
                    + 1;
                let yaml = lines[1..close].join("\n");
                if aliases_reach_too_much(&yaml) {
                    return None;
                }
                match serde_yaml::from_str::<serde_yaml::Value>(&yaml).ok()? {
                    serde_yaml::Value::Mapping(mapping) => Some((close, mapping)),
                    _ => None,
                }
            });
        match front {
            Some((close, mapping)) => Doc {
                front: mapping
                    .into_iter()
                    .filter_map(|(key, value)| {
                        let serde_yaml::Value::String(key) = key else {
                            return None;
                        };
                        Some((key, json_value(&value)))
                    })
                    .collect(),
                body: lines[close + 1..].iter().map(|l| l.to_string()).collect(),
            },
            None => Doc {
                front: serde_json::Map::new(),
                body: lines.iter().map(|l| l.to_string()).collect(),
            },
        }
    }

    /// A top-level key's value as JSON, null where absent.
    fn field(&self, key: &str) -> Value {
        self.front.get(key).cloned().unwrap_or(Value::Null)
    }

    /// The body of the first `## {heading}` outside fenced code, its
    /// leading and trailing blank lines dropped; none where no such
    /// heading stands.
    fn section(&self, heading: &str) -> Option<String> {
        let mut fence: Option<&str> = None;
        let mut start: Option<usize> = None;
        for (i, line) in self.body.iter().enumerate() {
            if let Some(mark) = fence {
                if line.starts_with(mark) {
                    fence = None;
                }
                continue;
            }
            if let Some(mark) = ["```", "~~~"].into_iter().find(|m| line.starts_with(m)) {
                fence = Some(mark);
                continue;
            }
            match start {
                None => {
                    if line
                        .strip_prefix("## ")
                        .is_some_and(|rest| rest.trim() == heading)
                    {
                        start = Some(i + 1);
                    }
                }
                Some(from) => {
                    if line.starts_with("# ") || line.starts_with("## ") {
                        return Some(trimmed_body(&self.body[from..i]));
                    }
                }
            }
        }
        start.map(|from| trimmed_body(&self.body[from..]))
    }
}

/// A YAML value as JSON; one JSON cannot hold is carried as its YAML text.
fn json_value(value: &serde_yaml::Value) -> Value {
    serde_json::to_value(value)
        .unwrap_or_else(|_| Value::String(serde_yaml::to_string(value).unwrap_or_default()))
}

/// `lines` joined, leading and trailing blank lines dropped.
fn trimmed_body(lines: &[String]) -> String {
    let blank = |l: &String| l.trim().is_empty();
    let start = lines.iter().position(|l| !blank(l)).unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !blank(l))
        .map_or(start, |e| e + 1);
    lines[start..end].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const I: &str = "---\nstatus: waiting\nkind: fix\norder: 3\n---\n# X\n\n## What\nA thing.\n\n\
                     ## Questions\n### Which one?\nOptions: a \u{b7} b. Recommendation: a.\n\n\
                     Answer:\n\n## Log\n- 2026-12-01 \u{b7} filed\n";

    fn doc(text: &str) -> Doc {
        Doc::parse(Some(text))
    }

    #[test]
    fn frontmatter_keys_as_parsed_values() {
        let d = doc(I);
        assert_eq!(d.field("status"), json!("waiting"));
        assert_eq!(d.field("order"), json!(3));
        assert_eq!(d.field("absent"), Value::Null);
        assert_eq!(d.field("Status"), Value::Null, "case-sensitive");
    }

    // Row 9: quoting that keeps the value, a comment and key order count
    // for nothing; a number against a string counts.
    #[test]
    fn row_9_frontmatter_edits() {
        let base = doc(I);
        let quoted = doc(&I.replace("status: waiting", "status: \"waiting\""));
        let commented = doc(&I.replace("kind: fix\n", "kind: fix # the kind\n# a note\n"));
        let reordered = doc(&I.replace(
            "status: waiting\nkind: fix\norder: 3\n",
            "order: 3\nkind: fix\nstatus: waiting\n",
        ));
        for d in [&quoted, &commented, &reordered] {
            assert_eq!(d.field("status"), base.field("status"));
            assert_eq!(d.field("order"), base.field("order"));
        }
        let unclosed = doc(&I.replacen("---\n# X", "# X", 1));
        assert_eq!(unclosed.field("status"), Value::Null);
        assert_eq!(
            unclosed.section("Questions"),
            base.section("Questions"),
            "the whole file is body"
        );
        let string = doc(&I.replace("order: 3", "order: \"3\""));
        assert_eq!(string.field("order"), json!("3"));
        assert_ne!(string.field("order"), base.field("order"));
    }

    #[test]
    fn frontmatter_edges() {
        assert_eq!(doc("\u{feff}---\na: 1\n---\n").field("a"), json!(1));
        assert_eq!(doc("---  \na: 1\n...\n").field("a"), json!(1));
        assert_eq!(doc("---\r\na: x\r\n---\r\n").field("a"), json!("x"));
        assert_eq!(
            doc("---\n- a\n---\n").field("a"),
            Value::Null,
            "not a mapping"
        );
        assert_eq!(doc("---\na: [\n---\n").field("a"), Value::Null, "not YAML");
        assert_eq!(
            doc("\n---\na: 1\n---\n").field("a"),
            Value::Null,
            "not the first line"
        );
        assert_eq!(
            doc("---\na.b: 1\n---\n").field("a.b"),
            json!(1),
            "a literal dot"
        );
        assert_eq!(
            doc("---\nlist: [1, two]\nmap: {k: v}\n---\n").field("list"),
            json!([1, "two"])
        );
        assert_eq!(Doc::parse(None).field("a"), Value::Null);
    }

    // Row 10: a fenced heading is not one; `###` blocks belong to the
    // section; the first matching heading counts.
    #[test]
    fn row_10_sections() {
        let base = doc(I);
        assert_eq!(
            base.section("Questions").as_deref(),
            Some("### Which one?\nOptions: a \u{b7} b. Recommendation: a.\n\nAnswer:")
        );
        let fenced = doc(&I.replace("A thing.\n", "A thing.\n```\n## Questions\nfake\n```\n"));
        assert_eq!(fenced.section("Questions"), base.section("Questions"));
        let fenced_edit =
            doc(&I.replace("A thing.\n", "A thing.\n~~~\n## Questions\nedited\n~~~\n"));
        assert_eq!(fenced_edit.section("Questions"), base.section("Questions"));
        let second_block = doc(&I.replace("Answer:\n", "Answer:\n\n### Second?\nOptions: c.\n"));
        assert_ne!(second_block.section("Questions"), base.section("Questions"));
        let twice = doc(&format!("{I}\n## Questions\nlater\n"));
        assert_eq!(twice.section("Questions"), base.section("Questions"));
        assert_eq!(base.section("Missing"), None);
        assert_eq!(base.section("questions"), None, "case-sensitive");
        assert_eq!(
            doc("## Q  \n\nbody\n\n\n").section("Q").as_deref(),
            Some("body")
        );
        assert_eq!(
            doc("## Q\r\nbody\r\n# Top\r\n").section("Q").as_deref(),
            Some("body")
        );
        assert_eq!(doc("## Q\n").section("Q").as_deref(), Some(""));
        // A fence inside the section keeps a `## ` line in it.
        assert_eq!(
            doc("## Q\n```\n## Not\n```\nend\n## R\n")
                .section("Q")
                .as_deref(),
            Some("```\n## Not\n```\nend")
        );
    }

    // The vectors the server reads alike, a webhook's fields and sections
    // being these (work/roadmap-122-webhooks FEATURE_SPEC § 5.2).
    #[test]
    fn the_shared_documents_read_as_the_server_reads_them() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/watch-documents.json"))
                .unwrap();
        for case in fixture["documents"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let read = doc(case["text"].as_str().unwrap());
            match case["fields"].as_object() {
                None => assert!(read.front.is_empty(), "{name}: no frontmatter"),
                Some(fields) => {
                    assert!(!read.front.is_empty(), "{name}: frontmatter");
                    for (key, text) in fields {
                        let value = serde_json::to_string(&read.field(key)).unwrap();
                        assert_eq!(value, text.as_str().unwrap(), "{name}: {key}");
                    }
                }
            }
            for (heading, body) in case["sections"].as_object().into_iter().flatten() {
                assert_eq!(
                    read.section(heading).as_deref(),
                    body.as_str(),
                    "{name}: {heading}"
                );
            }
        }
    }

    #[test]
    fn control_characters_are_escaped_in_a_line() {
        assert_eq!(
            escaped("a\rb\tc\u{1b}d\u{85}e\u{2028}f \u{b7} \u{2192}"),
            "a\\rb\\tc\\u001bd\\u0085e\\u2028f \u{b7} \u{2192}"
        );
    }

    #[test]
    fn values_render_as_the_line_shows_them() {
        assert_eq!(rendered(&json!(null)), "(none)");
        assert_eq!(rendered(&json!("ready")), "ready");
        assert_eq!(rendered(&json!("a\nb\r\nc")), "a\\nb\\nc");
        assert_eq!(rendered(&json!(3)), "3");
        assert_eq!(rendered(&json!(["a", 1])), "[\"a\",1]");
        assert_eq!(rendered(&json!({"k": true})), "{\"k\":true}");
    }

    #[test]
    fn named_values_refuse_empty_and_keep_the_first() {
        assert_eq!(
            named(vec!["b".into(), "a".into(), "b".into()], "--field", false).unwrap(),
            vec!["b", "a"]
        );
        assert_eq!(
            named(vec![String::new()], "--section", true)
                .unwrap_err()
                .to_string(),
            "configuration error: --section cannot be empty"
        );
    }

    #[test]
    fn watched_paths_at_a_root() {
        let w = |typed: &[&str]| {
            watched_paths(
                None,
                &typed.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
        };
        assert_eq!(w(&[]).unwrap(), None);
        assert_eq!(w(&["work/x/"]).unwrap(), Some(vec!["work/x".to_string()]));
        assert_eq!(w(&["a", "."]).unwrap(), None);
        assert_eq!(w(&["a/.."]).unwrap(), None);
        assert!(
            w(&["a", ""])
                .unwrap_err()
                .to_string()
                .contains("path cannot be empty")
        );
        assert!(
            w(&["/x"])
                .unwrap_err()
                .to_string()
                .contains("names no path inside the repository")
        );
        assert!(
            w(&["../x"])
                .unwrap_err()
                .to_string()
                .contains("names no path inside the repository")
        );
    }

    #[test]
    fn since_spellings() {
        assert_eq!(Since::of("12".into()).unwrap().sent.as_deref(), Some("12"));
        let hash = "a".repeat(40);
        assert_eq!(Since::of(hash.clone()).unwrap().sent, Some(hash));
        assert_eq!(Since::of("abc123".into()).unwrap().sent, None);
        assert!(Since::of(String::new()).is_err());
        assert!(Since::of("0".into()).is_err());
        let held = Held {
            commit: "b".repeat(40),
            version: 7,
        };
        let since = Since::of("7".into()).unwrap();
        assert!(since.names("7", &held));
        assert!(!since.names("6", &held));
        assert!(since.names(&"b".repeat(40), &held));
    }
}
