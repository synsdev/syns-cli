//! `syns sync` and `syns resolution` — the one idempotent hook entry, the
//! resolution operation's show, continue and discard, and how every
//! convergence outcome renders (SPEC u256 § Contract Surface).
//!
//! Every outcome renders as one document carrying the `outcome` key
//! (Q-02). Exit `0` stands for synced, no changes and the skip; a
//! resolution required exits `4`, an attention required `5`, and every
//! failure keeps its wrapped error's exit. A non-zero outcome is returned
//! as `CliError::SyncRefusal`, which `main` renders and exits with.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::auth::token::{TokenStore, or_refused_env_token};
use crate::client::{PushProvenance, SynsClient};
use crate::commands::push::DEFAULT_COMMIT_MESSAGE;
use crate::config::Config;
use crate::errors::CliError;
use crate::output::Output;
use crate::push::converge::{
    ConvergeMode, KeptWork, PublishRight, SyncOutcome, continue_resolution_with, converge_with,
    discard_resolution,
};
use crate::push::reconcile::{CONFLICT_MARKERS, CollisionKind};
use crate::push::smart::SmartPushOptions;
use crate::push::working_copy::{Resolution, WorkingCopy};
use crate::read::run::RunReads;
use crate::repo::folder::{FolderScope, resolve_scoped_or_skip};
use crate::repo::identity::return_to_holder;
use crate::repo::root::push_scope;
use crate::repo::syns_yaml::write_syns_yaml_where_none_stands;

/// Hidden: a Syns-owned agent hook asks `syns sync` to surface kept
/// local work as a Stop failure without changing public sync semantics.
pub(crate) const AGENT_HOOK_FAIL_ON_KEPT_WORK: &str = "_SYNS_AGENT_HOOK_FAIL_ON_KEPT_WORK";

/// The exit a resolution required renders with (Q-02).
pub const EXIT_RESOLUTION_REQUIRED: i32 = 4;
/// The exit an attention required renders with (Q-02).
pub const EXIT_ATTENTION_REQUIRED: i32 = 5;

/// The actions the resolution operation carries (Q-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionAction {
    Show,
    Continue,
    Discard,
}

/// The provenance block a publication sends, read from `SYNS_INTEGRATION`,
/// `SYNS_RUN`, `SYNS_TRIGGER` and the optional `SYNS_TASK`.
pub fn provenance_from_env() -> Option<PushProvenance> {
    provenance_from(|name| std::env::var(name).ok())
}

/// A block only where integration, run and trigger are all set, a value
/// empty once trimmed reading as unset; a value the server's form refuses
/// is left to its `VALIDATION_ERROR`.
pub fn provenance_from(lookup: impl Fn(&str) -> Option<String>) -> Option<PushProvenance> {
    let read = |name: &str| -> Option<String> {
        lookup(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    Some(PushProvenance {
        integration: read("SYNS_INTEGRATION")?,
        run: read("SYNS_RUN")?,
        trigger: read("SYNS_TRIGGER")?,
        task_ref: read("SYNS_TASK"),
    })
}

/// The publication knobs every convergence a command starts runs with.
pub fn convergence_options(config: &Config) -> SmartPushOptions {
    SmartPushOptions {
        force: false,
        message: DEFAULT_COMMIT_MESSAGE.to_string(),
        author: None,
        parent_sha: None,
        excludes: Vec::new(),
        stores: config.stores().clone(),
        description: None,
        tags: None,
        status: None,
        visibility: None,
        strict: false,
        allow_empty: false,
        debug: false,
        no_default_excludes: false,
        prefix: None,
        reference: None,
        expected: None,
        provenance: provenance_from_env(),
        collected: None,
        held: None,
        json_output: false,
        renders_publication_summary: false,
        folder: None,
        declined_parent: None,
        base_record: None,
    }
}

/// `convergence_options` for a command writing in `output`'s mode.
pub fn convergence_options_for(config: &Config, output: &Output) -> SmartPushOptions {
    SmartPushOptions {
        json_output: output.is_json(),
        ..convergence_options(config)
    }
}

/// Write the identity file at `root` where a publication would, before
/// the folder is collected, so the set a convergence records is the set
/// it sends.
pub fn ensure_identity_file(root: &Path, owner: &str, name: &str) -> Result<(), CliError> {
    write_syns_yaml_where_none_stands(root, owner, name).map(|_| ())
}

// ---- the error classes a failure outcome follows ----------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorClass {
    Transient,
    Authentication,
    Authorization,
    NotFound,
    Validation,
    Local,
    Conflict,
    Internal,
}

/// The class `ERRORS.md` registers for the code a failure carries, none
/// where it carries no registered code. SPEC u292: reachable from the
/// folder check, which answers a `transient` refusal as a folder that
/// moved and ends on any other.
pub(crate) fn error_class(err: &CliError) -> Option<ErrorClass> {
    match err {
        CliError::ServerUnreachable { .. } => Some(ErrorClass::Transient),
        CliError::AuthRequired => Some(ErrorClass::Authentication),
        CliError::RepoIdentityUnknown { .. }
        | CliError::PushEmpty { .. }
        | CliError::PushPartial { .. }
        // SPEC u291 `cmd_sync` 1: a misplaced folder is a local failure,
        // ending as the validation failure outcome.
        | CliError::FolderMoved { .. }
        | CliError::FolderInAnotherCheckout { .. }
        // SPEC u298: a TLS-layer refusal is a local failure no retry
        // clears (`D-114`).
        | CliError::TlsRefused { .. } => Some(ErrorClass::Local),
        CliError::PayloadTooLarge { .. } => Some(ErrorClass::Validation),
        // SPEC u292 `error_class`: a server that cannot narrow the
        // version list to a folder refuses a write inside it as a
        // validation failure, never as a folder that moved.
        CliError::FolderWriteUnsupported { .. } => Some(ErrorClass::Validation),
        CliError::Api {
            status: Some(_),
            error,
            ..
        } => match error.as_str() {
            "rate_limited" | "authorization_pending" | "slow_down" => Some(ErrorClass::Transient),
            "unauthorized" | "access_denied" | "expired_token" | "expired_code"
            | "invalid_code" => Some(ErrorClass::Authentication),
            "forbidden" => Some(ErrorClass::Authorization),
            "not_found" | "repo_not_found" | "ref_not_found" | "user_not_found"
            | "file_not_found" => Some(ErrorClass::NotFound),
            "validation_error" | "payload_too_large" | "empty_repo" | "file_too_large"
            | "invalid_author" | "invalid_message" | "invalid_path" | "invalid_sha"
            | "push_too_large" | "sha_mismatch" | "symlink_rejected" | "too_many_files"
            | "tree_too_deep" => Some(ErrorClass::Validation),
            "conflict" | "missing_blobs" | "already_approved" | "head_mismatch" | "repo_exists"
            | "target_exists" => Some(ErrorClass::Conflict),
            "internal_error" => Some(ErrorClass::Internal),
            _ => None,
        },
        _ => None,
    }
}

/// The outcome a failure raised at any step of a run renders as
/// (`cmd_sync` 4).
pub fn outcome_for_error(err: CliError) -> SyncOutcome {
    match error_class(&err) {
        Some(ErrorClass::Transient) => SyncOutcome::RetryableFailure(err),
        Some(ErrorClass::Authentication | ErrorClass::Authorization | ErrorClass::NotFound) => {
            SyncOutcome::CredentialFailure(err)
        }
        Some(ErrorClass::Validation | ErrorClass::Local) => SyncOutcome::ValidationFailure(err),
        Some(ErrorClass::Conflict | ErrorClass::Internal) | None => {
            SyncOutcome::AttentionRequired(None)
        }
    }
}

// ---- rendering --------------------------------------------------------

fn collision_key(kind: CollisionKind) -> &'static str {
    match kind {
        CollisionKind::ModifyModify => "modify_modify",
        CollisionKind::AddAdd => "add_add",
        CollisionKind::ModifyDelete => "modify_delete",
        CollisionKind::DeleteModify => "delete_modify",
        CollisionKind::FolderFile => "folder_file",
        CollisionKind::FileFolder => "file_folder",
    }
}

fn collision_label(kind: CollisionKind) -> &'static str {
    match kind {
        CollisionKind::ModifyModify => "changed on both sides",
        CollisionKind::AddAdd => "added on both sides",
        CollisionKind::ModifyDelete => "changed locally, deleted in the repository",
        CollisionKind::DeleteModify => "deleted locally, changed in the repository",
        CollisionKind::FolderFile => "a folder holding local work here, a file in the repository",
        CollisionKind::FileFolder => "a file here, a folder in the repository",
    }
}

fn resolution_document(resolution: &Resolution) -> Value {
    json!({
        "recoveryId": resolution.recovery_id,
        "baseCommit": resolution.base_commit,
        "headCommit": resolution.head_commit,
        "round": resolution.round,
        "localPaths": resolution.local_paths,
        "remotePaths": resolution.remote_paths,
        "collisions": resolution
            .collisions
            .iter()
            .map(|(path, kind)| json!({"path": path, "kind": collision_key(*kind)}))
            .collect::<Vec<_>>(),
        "combinedPaths": resolution.combined_paths,
        "reviewed": resolution.reviewed_tree.is_some(),
    })
}

fn path_list(paths: &[String]) -> String {
    if paths.is_empty() {
        "none".to_string()
    } else {
        paths.join(", ")
    }
}

/// The elsewhere-review line (SPEC u291 Contract Surface): the review a
/// run answered with stands in another working copy of the holder, whose
/// absolute directory stands for `{root}`.
pub const ELSEWHERE_REVIEW: &str = "This review stands in the working copy at {root}; run syns resolution show and syns resolution continue there.";

/// The elsewhere-review line naming `root`.
pub fn elsewhere_review_line(root: &Path) -> String {
    ELSEWHERE_REVIEW.replace("{root}", &root.display().to_string())
}

/// The text an agent is handed when the repository advanced past its
/// working copy's base while local work stood, opening with the
/// elsewhere-review line where the review stands in the working copy at
/// `elsewhere` rather than the run's own (SPEC u291).
fn render_resolution_instruction(
    repo_id: &str,
    resolution: &Resolution,
    elsewhere: Option<&Path>,
) -> String {
    let mut text = String::new();
    if let Some(root) = elsewhere {
        let _ = writeln!(text, "{}", elsewhere_review_line(root));
        let _ = writeln!(text);
    }
    let _ = writeln!(
        text,
        "The repository {repo_id} advanced while this working copy held local work. \
         Your local work is preserved: nothing was published and nothing was discarded."
    );
    let _ = writeln!(text);
    let _ = writeln!(
        text,
        "Base commit: {}",
        resolution
            .base_commit
            .as_deref()
            .unwrap_or("(none recorded)")
    );
    let _ = writeln!(text, "Head commit: {}", resolution.head_commit);
    let _ = writeln!(text, "Recovery id: {}", resolution.recovery_id);
    let _ = writeln!(text, "Round: {}", resolution.round);
    let _ = writeln!(
        text,
        "Changed locally: {}",
        path_list(&resolution.local_paths)
    );
    let _ = writeln!(
        text,
        "Changed in the repository: {}",
        path_list(&resolution.remote_paths)
    );
    if resolution.collisions.is_empty() {
        let _ = writeln!(text, "Collisions: none");
    } else {
        let _ = writeln!(text, "Collisions:");
        for (path, kind) in &resolution.collisions {
            let _ = writeln!(text, "  - {path} ({})", collision_label(*kind));
        }
    }
    let _ = writeln!(
        text,
        "Differs from the head once published: {}",
        path_list(&resolution.combined_paths)
    );
    let _ = writeln!(text);
    let _ = writeln!(text, "To finish it:");
    let _ = writeln!(
        text,
        "1. Read the repository's own instructions and use the workflows they require."
    );
    let _ = writeln!(
        text,
        "2. Inspect both change sets, and the neighbouring material and cross-references they touch."
    );
    let _ = writeln!(
        text,
        "3. In every collision path keep the compatible intent of both sides, remove contradiction \
         and duplication, and delete each marker block's `{}`, `{}`, `{}` and `{}` lines.",
        CONFLICT_MARKERS[0], CONFLICT_MARKERS[1], CONFLICT_MARKERS[2], CONFLICT_MARKERS[3]
    );
    if resolution
        .collisions
        .iter()
        .any(|(_, kind)| matches!(kind, CollisionKind::FolderFile | CollisionKind::FileFolder))
    {
        let _ = writeln!(
            text,
            "   Where a folder and a file of one name collide, the local work stays where it stood \
             and the repository's side is held in the remote snapshot `syns resolution show` \
             names: keep either side, or both under different names, and leave no folder and \
             file of one name."
        );
    }
    let _ = writeln!(
        text,
        "4. Run the repository's required checks. Do not force a publication, and do not discard either side."
    );
    let _ = writeln!(text);
    let _ = writeln!(text, "Show it again with: syns resolution show");
    let _ = write!(
        text,
        "Publish it with: syns resolution continue — continuing is what publishes; nothing is \
         published until it runs."
    );
    text
}

fn failure_document(key: &str, repo_id: Option<&str>, err: &CliError) -> Value {
    // Issue 160 (D-250 §2): the cause's code beside `error`.
    let mut document =
        json!({"outcome": key, "repo": repo_id, "error": err.to_string(), "code": err.code()});
    if let Some(detail) = err.json_value() {
        document["detail"] = detail;
    }
    document
}

/// Render `outcome` as the run's one document (Q-02), returning every
/// non-zero outcome as `CliError::SyncRefusal`.
pub fn render_outcome(
    output: &Output,
    repo_id: Option<&str>,
    outcome: SyncOutcome,
    cause: Option<String>,
) -> Result<(), CliError> {
    let repo_label = repo_id.unwrap_or("this repository");
    match outcome {
        SyncOutcome::NoRepository => Ok(()),
        SyncOutcome::Synced {
            written,
            removed,
            published,
        } => {
            if output.is_json() {
                let publication = published.as_ref().map(|(_, raw, meta)| {
                    let mut raw = raw.clone();
                    if !meta.skipped.is_empty()
                        && let Some(object) = raw.as_object_mut()
                    {
                        object.insert("skipped".into(), json!(meta.skipped));
                    }
                    raw
                });
                output.json(&json!({
                    "outcome": "synced",
                    "repo": repo_id,
                    "written": written,
                    "removed": removed,
                    "publication": publication,
                }));
            } else {
                render_transfer_lines(&written, &removed);
                match &published {
                    Some((response, _, _)) => output.success(&format!(
                        "Synced {repo_label}: published {} (version {})",
                        &response.commit_sha[..response.commit_sha.len().min(8)],
                        response.version
                    )),
                    None => output.success(&format!("Synced {repo_label}")),
                }
            }
            Ok(())
        }
        SyncOutcome::NoChanges => {
            if output.is_json() {
                output.json(&json!({"outcome": "no_changes", "repo": repo_id}));
            } else {
                output.success(&format!("No changes — {repo_label} is up to date"));
            }
            Ok(())
        }
        SyncOutcome::ResolutionRequired(resolution, elsewhere) => {
            let instruction =
                render_resolution_instruction(repo_label, &resolution, elsewhere.as_deref());
            if !output.is_json() {
                println!("{instruction}");
            }
            Err(CliError::SyncRefusal {
                document: json!({
                    "outcome": "resolution_required",
                    "repo": repo_id,
                    "resolution": resolution_document(&resolution),
                    "instruction": instruction,
                }),
                line: format!(
                    "resolution required for {repo_label} (recovery id {})",
                    resolution.recovery_id
                ),
                exit: EXIT_RESOLUTION_REQUIRED,
            })
        }
        SyncOutcome::AttentionRequired(resolution) => {
            let reason = cause.clone().unwrap_or_else(|| match &resolution {
                Some(r) if r.round > crate::push::converge::ROUND_BOUND => {
                    "the repository kept moving past every continuation round".to_string()
                }
                _ => "the run could not settle the working copy on its own".to_string(),
            });
            Err(CliError::SyncRefusal {
                document: json!({
                    "outcome": "attention_required",
                    "repo": repo_id,
                    "resolution": resolution.as_ref().map(resolution_document),
                    "error": reason,
                }),
                line: format!("attention required for {repo_label}: {reason}"),
                exit: EXIT_ATTENTION_REQUIRED,
            })
        }
        SyncOutcome::RetryableFailure(err) => Err(CliError::SyncRefusal {
            document: failure_document("retryable_failure", repo_id, &err),
            line: err.to_string(),
            exit: err.exit_code(),
        }),
        SyncOutcome::CredentialFailure(err) => Err(CliError::SyncRefusal {
            document: failure_document("credential_failure", repo_id, &err),
            line: err.to_string(),
            exit: err.exit_code(),
        }),
        SyncOutcome::ValidationFailure(err) => Err(CliError::SyncRefusal {
            document: failure_document("validation_failure", repo_id, &err),
            line: err.to_string(),
            exit: err.exit_code(),
        }),
    }
}

/// The transfer progress lines a convergence's writes and removals
/// render as.
pub fn render_transfer_lines(written: &[String], removed: &[String]) {
    for path in written {
        eprintln!(
            "  {}",
            console::style(format!("downloaded: {path}")).green()
        );
    }
    for path in removed {
        eprintln!("  {}", console::style(format!("deleted: {path}")).red());
    }
}

fn render_error(output: &Output, repo_id: Option<&str>, err: CliError) -> Result<(), CliError> {
    let cause = err.to_string();
    render_outcome(output, repo_id, outcome_for_error(err), Some(cause))
}

/// The working directory, the holder and the folder a run stands in
/// (SPEC u291 `cmd_sync` 1): through `resolve_scoped_or_skip`, so a
/// misplaced folder is refused rather than read as a skip.
type Bound = (PathBuf, String, String, Option<FolderScope>);

fn resolve_identity(output: &Output, if_repo: bool) -> Result<Option<Bound>, CliError> {
    let cwd = std::env::current_dir().map_err(|err| CliError::Io {
        message: format!("could not determine current directory: {err}"),
    })?;
    Ok(resolve_scoped_or_skip(&cwd, if_repo, output)?
        .map(|(owner, name, folder)| (cwd, owner, name, folder)))
}

/// The folder copy inside a folder, and the copy at `push_scope`'s root
/// otherwise.
fn open_copy(
    config: &Config,
    cwd: &Path,
    owner: &str,
    name: &str,
    folder: Option<&FolderScope>,
) -> Result<WorkingCopy, CliError> {
    if let Some(scope) = folder {
        return WorkingCopy::open_folder(config.stores(), scope);
    }
    let scope = push_scope(None, cwd, owner, name)?;
    WorkingCopy::open(config.stores(), owner, name, &scope.root)
}

/// Write the identity file where a publication from `copy` would: never
/// inside a folder, whose own identity file is the folder form.
fn ensure_copy_identity(copy: &WorkingCopy, owner: &str, name: &str) -> Result<(), CliError> {
    if copy.folder.is_some() {
        return Ok(());
    }
    ensure_identity_file(&copy.root, owner, name)
}

/// The line a sync or a continue by a person who cannot publish writes on
/// the diagnostic stream where local work stands (items
/// a-readers-sync-fails-at-every-turn-end,
/// a-readers-resolution-continue-sticks-at-every-turn-end): none where none
/// stands.
pub fn kept_work_line(kept: &KeptWork, signed_in: bool) -> Option<String> {
    if kept.local == 0 && kept.collided.is_empty() {
        return None;
    }
    let reason = if signed_in {
        format!("you can read {} but not write to it", kept.repo)
    } else {
        "not signed in (syns login)".to_string()
    };
    let mut line = format!(
        "warning: {} local change(s) kept here, not published — {reason}",
        kept.local
    );
    if !kept.collided.is_empty() {
        let _ = write!(
            line,
            "; kept your version of {}, which the workspace also changed",
            kept.collided.join(", ")
        );
    }
    Some(line)
}

/// The right a run holding `token` converges with: none, asked of no one,
/// where it holds no credential; read through `EP-get-repo` when first
/// asked otherwise.
fn publish_right(token: Option<&str>) -> PublishRight {
    match token {
        Some(_) => PublishRight::publishing(),
        None => PublishRight::signed_out(),
    }
}

/// A run holding no credential is answered not found by a repository it
/// may not read: it asks for a sign-in instead.
fn signed_out_refusal(
    ran: Result<SyncOutcome, CliError>,
    signed_in: bool,
) -> Result<SyncOutcome, CliError> {
    match ran {
        Err(err) if !signed_in && (is_not_found(&err) || is_repo_not_found(&err)) => {
            Err(CliError::AuthRequired)
        }
        ran => ran,
    }
}

/// Write the kept-work line on the diagnostic stream where a run by a
/// person who cannot publish ended synced or with no changes and left
/// local work standing.
fn warn_kept_work(ran: &Result<SyncOutcome, CliError>, right: &PublishRight, signed_in: bool) {
    if let Ok(SyncOutcome::Synced { .. } | SyncOutcome::NoChanges) = ran
        && right.publishes() == Some(false)
        && let Some(line) = right
            .kept()
            .and_then(|kept| kept_work_line(&kept, signed_in))
    {
        eprintln!("{line}");
    }
}

fn hook_kept_work_refusal(repo_id: &str, kept: &KeptWork, signed_in: bool) -> Option<CliError> {
    let line = kept_work_line(kept, signed_in)?;
    Some(CliError::SyncRefusal {
        document: json!({
            "outcome": "kept_work",
            "repo": repo_id,
            "kept": {
                "local": kept.local,
                "collided": kept.collided,
            },
            "instruction": line,
        }),
        line,
        exit: 2,
    })
}

fn hook_kept_work_refusal_for(
    repo_id: &str,
    ran: &Result<SyncOutcome, CliError>,
    right: &PublishRight,
    signed_in: bool,
) -> Option<CliError> {
    if std::env::var_os(AGENT_HOOK_FAIL_ON_KEPT_WORK).is_some()
        && matches!(ran, Ok(SyncOutcome::Synced { .. } | SyncOutcome::NoChanges))
        && right.publishes() == Some(false)
    {
        right
            .kept()
            .and_then(|kept| hook_kept_work_refusal(repo_id, &kept, signed_in))
    } else {
        None
    }
}

// ---- syns sync --------------------------------------------------------

/// Converge the working copy the working directory stands in, publishing
/// past the head, and render the one outcome.
pub async fn cmd_sync(config: &Config, output: &Output, if_repo: bool) -> Result<(), CliError> {
    // 1
    let (cwd, owner, name, folder) = match resolve_identity(output, if_repo) {
        Ok(Some(identity)) => identity,
        Ok(None) => return render_outcome(output, None, SyncOutcome::NoRepository, None),
        Err(err) => return render_error(output, None, err),
    };
    let mut repo_id = format!("{owner}/{name}");

    // A reader's sync (item a-readers-sync-fails-at-every-turn-end): a run
    // holding no credential, or one whose person the repository admits
    // below `write`, converges as a retrieval and keeps local work here.
    let mut right = PublishRight::new();
    let mut signed_in = true;
    let run = async {
        // 2
        let copy = open_copy(config, &cwd, &owner, &name, folder.as_ref())?;
        // 3
        let token = TokenStore::new(config.credentials_path()).read()?;
        signed_in = token.is_some();
        right = publish_right(token.as_deref());
        let mode = match &token {
            Some(_) => ConvergeMode::Publish,
            None => ConvergeMode::Retrieve { overwrite: false },
        };
        // 4
        // Roadmap 279: the head and the blobs through v2 where served.
        let client = SynsClient::new(config.server_url())?
            .bulk_reads()
            .with_v2(RunReads::new(config, token.as_deref()));
        ensure_copy_identity(&copy, &owner, &name)?;
        let converged = converge_with(
            &client,
            token.as_deref(),
            &copy,
            mode,
            convergence_options_for(config, output),
            &right,
        )
        .await;
        // SPEC u302 `cmd_sync` 2: an identity answering `NOT_FOUND` before
        // anything is written returns the folder to its holder where the
        // holder's file no longer names it, and the holder's copy converges.
        // A run holding no credential is answered not found by a
        // repository it may not read: it asks for a sign-in instead.
        match (converged, folder.as_ref(), token.as_deref()) {
            (converged, _, None) => signed_out_refusal(converged, false),
            (Err(err), Some(scope), Some(token))
                if scope.identity.is_some() && is_not_found(&err) =>
            {
                match return_to_holder(config.stores(), &client, Some(token), scope).await? {
                    Some(holder) => {
                        repo_id = holder.holder();
                        let copy = WorkingCopy::open_folder(config.stores(), &holder)?;
                        right = PublishRight::publishing();
                        converge_with(
                            &client,
                            Some(token),
                            &copy,
                            ConvergeMode::Publish,
                            convergence_options_for(config, output),
                            &right,
                        )
                        .await
                    }
                    None => Err(err),
                }
            }
            (converged, _, _) => converged,
        }
    };

    let ran = run.await;
    if let Some(err) = hook_kept_work_refusal_for(&repo_id, &ran, &right, signed_in) {
        return Err(err);
    }
    warn_kept_work(&ran, &right, signed_in);
    match ran {
        Ok(outcome) => render_outcome(output, Some(&repo_id), outcome, None),
        Err(err) => {
            let err = or_refused_env_token(err, config).await;
            render_error(output, Some(&repo_id), err)
        }
    }
}

/// Whether a refusal is `NOT_FOUND`.
fn is_not_found(err: &CliError) -> bool {
    matches!(err, CliError::Api { status: Some(404), error, .. } if error == "not_found")
}

/// Whether a refusal is `REPO_NOT_FOUND`.
fn is_repo_not_found(err: &CliError) -> bool {
    matches!(err, CliError::Api { status: Some(404), error, .. } if error == "repo_not_found")
}

// ---- syns resolution --------------------------------------------------

enum Rendered {
    Outcome(SyncOutcome),
    Shown(Box<WorkingCopy>, Resolution),
    Discarded(Resolution),
}

/// The marker blocks `text` still holds, each from its opening marker
/// line through its closing one.
fn marker_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if line.starts_with(CONFLICT_MARKERS[0]) {
            current = Some(String::new());
        }
        if let Some(block) = current.as_mut() {
            block.push_str(line);
            block.push('\n');
            if line.starts_with(CONFLICT_MARKERS[3]) {
                blocks.extend(current.take());
            }
        }
    }
    blocks
}

fn render_shown(
    output: &Output,
    repo_id: &str,
    copy: &WorkingCopy,
    resolution: Resolution,
) -> Result<(), CliError> {
    let instruction = render_resolution_instruction(repo_id, &resolution, None);
    let mut markers = serde_json::Map::new();
    for (path, _kind) in &resolution.collisions {
        let text = std::fs::read_to_string(copy.root.join(path)).unwrap_or_default();
        let blocks = marker_blocks(&text);
        if !blocks.is_empty() {
            markers.insert(path.clone(), json!(blocks));
        }
    }

    if !output.is_json() {
        println!("{instruction}");
        println!();
        println!("Local snapshot: {}", copy.local_snapshot_path().display());
        println!("Remote snapshot: {}", copy.remote_snapshot_path().display());
        for (path, blocks) in &markers {
            println!();
            println!("Markers still in {path}:");
            for block in blocks.as_array().into_iter().flatten() {
                print!("{}", block.as_str().unwrap_or_default());
            }
        }
    }

    Err(CliError::SyncRefusal {
        document: json!({
            "outcome": "resolution_required",
            "repo": repo_id,
            "resolution": resolution_document(&resolution),
            "markers": markers,
            "snapshots": {
                "local": copy.local_snapshot_path(),
                "remote": copy.remote_snapshot_path(),
            },
            "instruction": instruction,
        }),
        line: format!(
            "resolution required for {repo_id} (recovery id {})",
            resolution.recovery_id
        ),
        exit: EXIT_RESOLUTION_REQUIRED,
    })
}

/// Show, continue or discard the resolution standing for the working copy
/// the working directory stands in. `Show` and `Discard` make no request.
pub async fn cmd_resolution(
    config: &Config,
    output: &Output,
    action: ResolutionAction,
    if_repo: bool,
) -> Result<(), CliError> {
    // 1
    let (cwd, owner, name, folder) = match resolve_identity(output, if_repo) {
        Ok(Some(identity)) => identity,
        Ok(None) => return render_outcome(output, None, SyncOutcome::NoRepository, None),
        Err(err) => return render_error(output, None, err),
    };
    let repo_id = format!("{owner}/{name}");

    let run = async {
        let copy = open_copy(config, &cwd, &owner, &name, folder.as_ref())?;
        match action {
            // 2
            ResolutionAction::Show => Ok(match copy.resolution()? {
                Some(resolution) => Rendered::Shown(Box::new(copy), resolution),
                None => Rendered::Outcome(SyncOutcome::NoChanges),
            }),
            // 3
            ResolutionAction::Continue => {
                // A continue by a person who cannot publish ends as their
                // sync does (item
                // a-readers-resolution-continue-sticks-at-every-turn-end).
                let token = TokenStore::new(config.credentials_path()).read()?;
                let signed_in = token.is_some();
                let right = publish_right(token.as_deref());
                // `resolution` is a verb of its own: its reads carry no
                // lane (roadmap 271, C-2).
                let client = SynsClient::new(config.server_url())?;
                ensure_copy_identity(&copy, &owner, &name)?;
                let continued = continue_resolution_with(
                    &client,
                    token.as_deref(),
                    &copy,
                    convergence_options_for(config, output),
                    &right,
                )
                .await;
                let continued = signed_out_refusal(continued, signed_in);
                warn_kept_work(&continued, &right, signed_in);
                Ok(Rendered::Outcome(continued?))
            }
            // 4
            ResolutionAction::Discard => match copy.resolution()? {
                Some(resolution) => {
                    discard_resolution(&copy)?;
                    Ok(Rendered::Discarded(resolution))
                }
                None => Ok(Rendered::Outcome(SyncOutcome::NoChanges)),
            },
        }
    };

    match run.await {
        Ok(Rendered::Outcome(outcome)) => render_outcome(output, Some(&repo_id), outcome, None),
        Ok(Rendered::Shown(copy, resolution)) => render_shown(output, &repo_id, &copy, resolution),
        Ok(Rendered::Discarded(resolution)) => {
            if output.is_json() {
                output.json(&json!({
                    "outcome": "no_changes",
                    "repo": repo_id,
                    "discarded": resolution.recovery_id,
                }));
            } else {
                output.success(&format!(
                    "Discarded resolution {} for {repo_id}; the folder holds what it held before it",
                    resolution.recovery_id
                ));
            }
            Ok(())
        }
        Err(err) => {
            let err = or_refused_env_token(err, config).await;
            render_error(output, Some(&repo_id), err)
        }
    }
}

#[cfg(test)]
mod tests {
    // SPEC u298 Contract Surface, `CliError::TlsRefused`: a sync ends it
    // as the validation-failure outcome, class `local`.
    #[test]
    fn a_tls_refusal_ends_a_sync_as_a_validation_failure() {
        let err = super::CliError::TlsRefused {
            url: "https://localhost:9/".into(),
            reason: "invalid peer certificate: UnknownIssuer".into(),
        };
        assert_eq!(super::error_class(&err), Some(super::ErrorClass::Local));
        assert!(matches!(
            super::outcome_for_error(err),
            super::SyncOutcome::ValidationFailure(super::CliError::TlsRefused { .. })
        ));
    }

    use super::*;
    use std::collections::HashMap;

    fn api(status: u16, error: &str) -> CliError {
        CliError::Api {
            status: Some(status),
            error: error.into(),
            context: None,
        }
    }

    #[test]
    fn agent_hook_kept_work_refusal_uses_structured_kept_work() {
        let kept = KeptWork {
            repo: "ana/notes".to_string(),
            local: 1,
            collided: vec!["note.md".to_string()],
        };
        let err = hook_kept_work_refusal("ana/notes", &kept, true).expect("kept work refused");
        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            err.to_string(),
            "warning: 1 local change(s) kept here, not published — you can read ana/notes but not write to it; kept your version of note.md, which the workspace also changed"
        );
        let document = err.json_value().expect("sync refusal document");
        assert_eq!(document["outcome"], "kept_work");
        assert_eq!(document["repo"], "ana/notes");
        assert_eq!(document["kept"]["local"], 1);
        assert_eq!(document["kept"]["collided"], json!(["note.md"]));
    }

    fn key(outcome: &SyncOutcome) -> &'static str {
        match outcome {
            SyncOutcome::RetryableFailure(_) => "retryable",
            SyncOutcome::CredentialFailure(_) => "credential",
            SyncOutcome::ValidationFailure(_) => "validation",
            SyncOutcome::AttentionRequired(_) => "attention",
            _ => "other",
        }
    }

    #[test]
    fn outcome_for_error_follows_each_code_class() {
        let cases: Vec<(CliError, &str)> = vec![
            (CliError::ServerUnreachable { url: "u".into() }, "retryable"),
            (api(429, "rate_limited"), "retryable"),
            (CliError::AuthRequired, "credential"),
            (api(403, "forbidden"), "credential"),
            (api(404, "repo_not_found"), "credential"),
            (api(422, "validation_error"), "validation"),
            (api(413, "payload_too_large"), "validation"),
            (
                CliError::RepoIdentityUnknown {
                    remedy: crate::errors::IdentityRemedy::IdentityFile,
                },
                "validation",
            ),
            (
                CliError::PushEmpty {
                    path: "p".into(),
                    total_walked: 0,
                    cause: "c".into(),
                },
                "validation",
            ),
            (
                CliError::FolderMoved {
                    dir: "/w/a/q3".into(),
                    holder: "alice/work".into(),
                    recorded: "q3".into(),
                    actual: "a/q3".into(),
                    checkout: "/w".into(),
                    back: "/w/q3".into(),
                },
                "validation",
            ),
            (
                CliError::FolderInAnotherCheckout {
                    dir: "/v/q3".into(),
                    holder: "alice/work".into(),
                    checkout: "/v".into(),
                    standing: "bob/other".into(),
                },
                "validation",
            ),
            (
                CliError::FolderWriteUnsupported {
                    folder: "clients/vela/q3-board".into(),
                },
                "validation",
            ),
            (api(409, "conflict"), "attention"),
            (api(500, "internal_error"), "attention"),
            (api(502, "unknown error"), "attention"),
            (
                CliError::Io {
                    message: "m".into(),
                },
                "attention",
            ),
            (
                CliError::Config {
                    message: "m".into(),
                },
                "attention",
            ),
            (
                CliError::Api {
                    status: None,
                    error: "invalid response body".into(),
                    context: None,
                },
                "attention",
            ),
        ];
        for (err, expected) in cases {
            let label = format!("{err:?}");
            assert_eq!(key(&outcome_for_error(err)), expected, "{label}");
        }
    }

    fn resolution() -> Resolution {
        Resolution {
            recovery_id: "rec-1234".into(),
            base_commit: Some("base-sha".into()),
            head_commit: "head-sha".into(),
            round: 2,
            local_paths: vec!["notes.md".into()],
            remote_paths: vec!["remote.md".into()],
            collisions: vec![("docs/a.md".into(), CollisionKind::ModifyModify)],
            combined_paths: vec!["docs/a.md".into(), "notes.md".into()],
            reviewed_tree: None,
            pending_writes: None,
        }
    }

    #[test]
    fn render_outcome_exits_as_each_outcome_registers() {
        let output = Output::new(true);
        let refusal = |result: Result<(), CliError>| match result {
            Err(CliError::SyncRefusal { document, exit, .. }) => (document, exit),
            other => panic!("expected a refusal, got {other:?}"),
        };

        let (doc, exit) = refusal(render_outcome(
            &output,
            Some("alice/proj"),
            SyncOutcome::ResolutionRequired(resolution(), None),
            None,
        ));
        assert_eq!(
            (doc["outcome"].as_str(), exit),
            (Some("resolution_required"), 4)
        );
        assert_eq!(doc["resolution"]["recoveryId"], "rec-1234");
        assert_eq!(doc["resolution"]["collisions"][0]["kind"], "modify_modify");

        let (doc, exit) = refusal(render_outcome(
            &output,
            Some("alice/proj"),
            SyncOutcome::AttentionRequired(None),
            Some("server error (409): conflict".into()),
        ));
        assert_eq!(
            (doc["outcome"].as_str(), exit),
            (Some("attention_required"), 5)
        );

        let (doc, exit) = refusal(render_outcome(
            &output,
            Some("alice/proj"),
            SyncOutcome::RetryableFailure(CliError::ServerUnreachable { url: "u".into() }),
            None,
        ));
        assert_eq!(
            (doc["outcome"].as_str(), exit),
            (Some("retryable_failure"), 3)
        );

        let (doc, exit) = refusal(render_outcome(
            &output,
            None,
            SyncOutcome::ValidationFailure(CliError::RepoIdentityUnknown {
                remedy: crate::errors::IdentityRemedy::IdentityFile,
            }),
            None,
        ));
        assert_eq!(
            (doc["outcome"].as_str(), exit),
            (Some("validation_failure"), 2)
        );

        assert!(render_outcome(&output, Some("alice/proj"), SyncOutcome::NoChanges, None).is_ok());
        assert!(render_outcome(&output, None, SyncOutcome::NoRepository, None).is_ok());
        assert!(
            render_outcome(
                &output,
                Some("alice/proj"),
                SyncOutcome::Synced {
                    written: vec![],
                    removed: vec![],
                    published: None
                },
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn instruction_names_everything_a_reviewer_needs() {
        let text = render_resolution_instruction("alice/proj", &resolution(), None);
        for needle in [
            "alice/proj",
            "advanced",
            "preserved",
            "base-sha",
            "head-sha",
            "rec-1234",
            "notes.md",
            "remote.md",
            "docs/a.md",
            "syns resolution show",
            "syns resolution continue",
            "continuing is what publishes",
            "instructions",
            "workflows",
            "both change sets",
            "cross-references",
            "compatible intent",
            "contradiction",
            "duplication",
            "required checks",
            "Do not force",
            "discard either side",
        ] {
            assert!(
                text.contains(needle),
                "the instruction lacks {needle:?}:\n{text}"
            );
        }
    }

    // SPEC u291 Contract Surface, the elsewhere-review line: it opens the
    // instruction, and the document's `instruction`, only where the
    // outcome carries a directory.
    #[test]
    fn the_elsewhere_line_opens_the_instruction_only_where_a_directory_stands() {
        let own = render_resolution_instruction("alice/proj", &resolution(), None);
        assert!(!own.contains("This review stands"), "{own}");
        let there = render_resolution_instruction(
            "alice/proj",
            &resolution(),
            Some(Path::new("/w/clients/q3")),
        );
        assert!(
            there.starts_with(
                "This review stands in the working copy at /w/clients/q3; run syns resolution show and syns resolution continue there.\n"
            ),
            "{there}"
        );
        assert!(there.ends_with(&own), "the rest of the instruction stands");

        let output = Output::new(true);
        match render_outcome(
            &output,
            Some("alice/proj"),
            SyncOutcome::ResolutionRequired(resolution(), Some("/w/clients/q3".into())),
            None,
        ) {
            Err(CliError::SyncRefusal { document, exit, .. }) => {
                assert_eq!(exit, 4);
                assert!(
                    document["instruction"]
                        .as_str()
                        .unwrap()
                        .starts_with("This review stands in the working copy at /w/clients/q3;")
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn provenance_is_sent_only_where_all_three_fields_are_set() {
        let env = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            provenance_from(move |name| map.get(name).cloned())
        };

        assert_eq!(env(&[]), None);
        assert_eq!(
            env(&[("SYNS_INTEGRATION", "tool-b"), ("SYNS_RUN", "r1")]),
            None
        );
        assert_eq!(
            env(&[
                ("SYNS_INTEGRATION", "tool-b"),
                ("SYNS_RUN", "   "),
                ("SYNS_TRIGGER", "stop")
            ]),
            None
        );
        assert_eq!(
            env(&[
                ("SYNS_INTEGRATION", " tool-b "),
                ("SYNS_RUN", "r1"),
                ("SYNS_TRIGGER", "stop"),
                ("SYNS_TASK", "  ")
            ]),
            Some(PushProvenance {
                integration: "tool-b".into(),
                run: "r1".into(),
                trigger: "stop".into(),
                task_ref: None,
            })
        );
        assert_eq!(
            env(&[
                ("SYNS_INTEGRATION", "tool-b"),
                ("SYNS_RUN", "r1"),
                ("SYNS_TRIGGER", "stop"),
                ("SYNS_TASK", "T-9")
            ])
            .and_then(|p| p.task_ref),
            Some("T-9".to_string())
        );
    }

    #[test]
    fn marker_blocks_reads_each_block_whole() {
        let text = "intro\n<<<<<<< local\nL\n||||||| base\nB\n=======\nR\n>>>>>>> remote\nmid\n";
        assert_eq!(
            marker_blocks(text),
            vec!["<<<<<<< local\nL\n||||||| base\nB\n=======\nR\n>>>>>>> remote\n".to_string()]
        );
        assert!(marker_blocks("Title\n=======\n").is_empty());
    }
}
