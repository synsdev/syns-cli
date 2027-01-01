use syns_cli::{auth, commands, config, errors, output, read, write};

use clap::{CommandFactory, Parser, Subcommand};
use syns_cli::commands::collaborators::CollaboratorsAction;
use syns_cli::commands::grep::{GrepArgs, GrepOutput};
use syns_cli::commands::history::HistoryAction;
use syns_cli::commands::links::LinksAction;
use syns_cli::commands::push::PushArgs;
use syns_cli::commands::repo::{CliRepoStatus, CliVisibility, RepoAction};
use syns_cli::commands::repos::ReposArgs;
use syns_cli::commands::sync::ResolutionAction;
use syns_cli::commands::teams::TeamsAction;
use syns_cli::commands::upgrade::UpgradeArgs;
use syns_cli::commands::webhooks::WebhooksAction;
use syns_cli::read::RepoScopeArgs;

/// The environment a run reads beside its flags (roadmap 277).
const ENVIRONMENT_HELP: &str = "\
Environment:
  SYNS_URL     The server URL, as --server
  SYNS_TOKEN   A token from 'syns setup-token', used in place of the stored login
  SYNS_CALLER  A name the program running syns gives itself, sent in the User-Agent as
               `syns/<version> (<name>)` and used in the server's logs only. Syns defines
               no values and reads no meaning from it; a name outside 1-32 characters of
               a-z 0-9 . _ - (starting with a letter or digit) is not sent

Every request also carries X-Syns-Install-Id, an anonymous random id kept beside the
credential in the configuration folder (none is sent where it cannot be kept).";

/// The changeset `syns commit` reads, named on its `-h` and `--help`
/// (issue 376; `cli-commands/commit/COMMAND_SPEC.md` § Stream Composition).
const COMMIT_HELP: &str = "\
Changeset (one JSON object on standard input; every member optional):
  files      [{path, content | contentBase64}]  write a file whole (contentBase64: standard padded base64)
  deletions  [{path}]                           remove a file or folder
  moves      [{from, to}]                       move a file or folder, its history following
  copies     [{from, to}]                       copy a file or folder
  edits      [{path, old, new, replaceAll?}]    replace an exact string in a text file at the parent

Example:
  echo '{\"edits\":[{\"path\":\"README.md\",\"old\":\"v1\",\"new\":\"v2\"}]}' | syns commit --parent 12 -m \"Bump to v2\"";

#[derive(Parser)]
#[command(
    name = "syns",
    version,
    about = "Push, pull, and manage versioned file repositories",
    after_help = ENVIRONMENT_HELP
)]
struct Cli {
    /// Override server URL
    #[arg(long, global = true, env = "SYNS_URL")]
    server: Option<String>,

    /// Output as JSON instead of tables
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

/// The three options every read verb carries, spelt and bound
/// identically on each (SPEC u270 Contract Surface, `ReadOptions`).
#[derive(clap::Args, Clone)]
struct ReadOpts {
    /// Read another repository, as OWNER/NAME
    #[arg(long, value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
    repo: Option<String>,
    /// Read at a specific version (number or SHA)
    #[arg(long)]
    version: Option<String>,
    /// Silently skip (exit 0) when no Syns repo identity resolves
    #[arg(long)]
    if_repo: bool,
}

impl From<ReadOpts> for read::ReadOptions {
    fn from(opts: ReadOpts) -> read::ReadOptions {
        read::ReadOptions {
            repo: opts.repo,
            version: opts.version,
            if_repo: opts.if_repo,
        }
    }
}

/// The options every write verb carries, spelt and bound identically on
/// each (SPEC u271 Contract Surface, `WriteOptions`). `--parent` is
/// required by the parser on all of them — `syns revert` among them since
/// issue 160 — and carries no single-letter alias.
#[derive(clap::Args, Clone)]
struct WriteOpts {
    /// Write to another repository, as OWNER/NAME
    #[arg(long, value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
    repo: Option<String>,
    /// The commit this write is made against (number or SHA)
    #[arg(long, value_name = "REF")]
    parent: String,
    /// Commit message
    #[arg(long, short = 'm')]
    message: Option<String>,
    /// What integration is publishing this commit
    #[arg(long)]
    integration: Option<String>,
    /// The run publishing this commit
    #[arg(long)]
    run: Option<String>,
    /// What triggered this commit
    #[arg(long)]
    trigger: Option<String>,
    /// The task this commit belongs to
    #[arg(long)]
    task_ref: Option<String>,
}

impl From<WriteOpts> for write::WriteOptions {
    fn from(opts: WriteOpts) -> write::WriteOptions {
        write::WriteOptions {
            repo: opts.repo,
            parent: opts.parent,
            message: opts.message,
            provenance: write::ProvenanceOptions {
                integration: opts.integration,
                run: opts.run,
                trigger: opts.trigger,
                task_ref: opts.task_ref,
            },
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// How Syns works, and how to build pages for syns.dev
    ///
    /// Print how Syns works, and how to build pages for syns.dev, as the server serves it
    Guide,
    #[command(hide = true)]
    AgentHook {
        #[arg(value_name = "HOST")]
        host: String,
    },
    /// Push files to a repository
    Push(PushArgs),
    /// Pull files from a repository
    Pull {
        /// Repository in OWNER/NAME format; a lone value not spelt that way is the PATH
        #[arg(value_name = "OWNER/NAME")]
        repo: Option<String>,
        /// Target directory (defaults to current directory)
        #[arg(value_name = "PATH")]
        path: Option<String>,
        /// Pull files at a specific version (number or SHA)
        #[arg(long)]
        version: Option<String>,
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
        /// Rewrite local edits with the repository head (a snapshot of each is kept)
        #[arg(long)]
        overwrite: bool,
        /// Check out this folder of the named repository alone, as a working copy of its own
        #[arg(long = "path", value_name = "FOLDER")]
        folder: Option<String>,
    },
    /// Converge this working copy with the repository head, publishing reviewed local work
    Sync {
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
    },
    /// Show, continue or discard a pending resolution
    Resolution {
        #[command(subcommand)]
        action: ResolutionCommand,
    },
    /// List files in a repository
    Ls {
        /// Subdirectory path to list
        #[arg()]
        path: Option<String>,
        /// List the whole subtree rather than one directory
        #[arg(long)]
        recursive: bool,
        #[command(flatten)]
        read: ReadOpts,
    },
    /// View one file's content, or many files' at one commit
    Cat {
        /// File paths to display; two or more, --paths-from or --max-bytes under --json answer one files document
        #[arg(value_name = "PATH", required_unless_present = "paths_from")]
        paths: Vec<String>,
        /// Read the paths from standard input, one per line (only - is accepted)
        #[arg(long, value_name = "-", value_parser = parse_paths_from, conflicts_with = "paths")]
        paths_from: Option<String>,
        /// Under --json, defer every path from the first that would take the answer past this many bytes
        #[arg(long, value_name = "N")]
        max_bytes: Option<u64>,
        #[command(flatten)]
        read: ReadOpts,
    },
    /// Print a file's numbered lines over a window
    Read {
        /// File path to read
        #[arg()]
        path: String,
        /// First line to print, counting from 1
        #[arg(long, default_value_t = commands::read::DEFAULT_OFFSET)]
        offset: u32,
        /// How many lines to print
        #[arg(long, default_value_t = commands::read::DEFAULT_LIMIT)]
        limit: u32,
        #[command(flatten)]
        read: ReadOpts,
    },
    /// Match a repository's paths against a pattern
    Glob {
        /// Glob pattern, matched against each whole repository-relative path
        #[arg(value_name = "PATTERN")]
        pattern: String,
        /// Narrow the tree read to a subdirectory
        #[arg(long)]
        path: Option<String>,
        #[command(flatten)]
        read: ReadOpts,
    },
    /// Search a repository's file contents
    Grep {
        /// Regular expression to search for
        #[arg(value_name = "PATTERN")]
        pattern: String,
        /// Search only under this path
        #[arg(long)]
        path: Option<String>,
        /// Only search paths matching this glob (repeatable)
        #[arg(long)]
        glob: Vec<String>,
        /// Match case-insensitively
        #[arg(long, short = 'i')]
        ignore_case: bool,
        /// Show line numbers
        #[arg(long, short = 'n')]
        line_number: bool,
        /// Lines to show after each match
        #[arg(long, short = 'A', value_name = "NUM")]
        after_context: Option<u32>,
        /// Lines to show before each match
        #[arg(long, short = 'B', value_name = "NUM")]
        before_context: Option<u32>,
        /// Lines to show either side of each match
        #[arg(long, short = 'C', value_name = "NUM")]
        context: Option<u32>,
        /// What the search answers with
        #[arg(long, value_enum, default_value = "content")]
        output: GrepOutput,
        /// Carry at most this many rows; the JSON answer's limited is true where it cut the answer
        #[arg(long, value_name = "NUM")]
        head_limit: Option<u32>,
        #[arg(long, value_name = "NUM", default_value_t = 0, help = syns_cli::commands::grep::offset_help())]
        offset: u32,
        #[command(flatten)]
        read: ReadOpts,
    },
    /// Replace text in one file and publish the result as one commit
    Edit {
        /// File path to edit
        #[arg()]
        path: String,
        /// The exact text to replace
        #[arg(long)]
        old: String,
        /// The text to put in its place
        #[arg(long)]
        new: String,
        /// Replace every occurrence rather than refusing more than one
        #[arg(long)]
        replace_all: bool,
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Write one file's whole content, read from standard input
    Write {
        /// File path to write
        #[arg()]
        path: String,
        /// Publish standard input's bytes exactly, whatever they hold
        #[arg(long)]
        bytes: bool,
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Remove one path from a repository
    Rm {
        /// File or directory path to remove
        #[arg()]
        path: String,
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Move a file or a folder to a new path as one commit, sending no content
    Mv {
        /// The path the file or folder stands at
        #[arg(value_name = "FROM")]
        from: String,
        /// The new path itself (never a folder to move into)
        #[arg(value_name = "TO")]
        to: String,
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Copy a file or a folder to a new path as one commit, sending no content
    Cp {
        /// The path the file or folder stands at
        #[arg(value_name = "FROM")]
        from: String,
        /// The new path itself (never a folder to copy into)
        #[arg(value_name = "TO")]
        to: String,
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Publish a changeset read from standard input as one commit
    #[command(after_help = COMMIT_HELP)]
    Commit {
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Show repository status
    Status {
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
    },
    /// View version history
    History {
        /// Filter to a specific file path
        #[arg(long)]
        file: Option<String>,
        /// Maximum number of entries to show
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Number of versions to skip before the first one shown
        #[arg(long, default_value_t = 0)]
        offset: u32,
        #[command(flatten)]
        scope: RepoScopeArgs,
        #[command(subcommand)]
        action: Option<HistoryAction>,
    },
    /// Show changes between versions
    Diff {
        /// Starting version (number or SHA); given alone, compared with the head
        #[arg(long)]
        from: Option<String>,
        /// Ending version (number or SHA), only beside --from
        #[arg(long)]
        to: Option<String>,
        /// Give each changed path the provenance of the newest version after --from that changed it
        #[arg(long)]
        provenance: bool,
        /// Give each changed path still standing its whole text at the newer end (needs --json)
        #[arg(long)]
        content: bool,
        /// Only paths at or under PATH at either end
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
        #[command(flatten)]
        scope: RepoScopeArgs,
    },
    /// Print one line per change to the files, frontmatter keys or sections named
    ///
    /// Print one line per change to the files, frontmatter keys or sections named, polling the
    /// repository's head every 15 seconds, until a signal, a refusal or, under --once, the first
    /// poll that printed. Each line names the version, the path, what changed and who published
    /// it through what.
    Watch {
        /// Watch these paths and what lies under them, or a pattern such as 'docs/*' or
        /// 'work/*/messages/**' (all where none is given)
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        /// Report a path only when this frontmatter key's value changed (repeatable)
        #[arg(long = "field", value_name = "KEY")]
        fields: Vec<String>,
        /// Report a path only when the body of this `## ` section changed (repeatable)
        #[arg(long = "section", value_name = "HEADING")]
        sections: Vec<String>,
        /// Start from this version (number or SHA): what changed since it prints at once
        #[arg(long, value_name = "VERSION")]
        since: Option<String>,
        /// Exit 0 after the first poll that printed
        #[arg(long)]
        once: bool,
        /// Watch another repository, as OWNER/NAME
        #[arg(long, value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
        repo: Option<String>,
    },
    /// Call another service when files change, and list your webhooks
    ///
    /// List your webhooks, in every workspace, each calling an address of yours when files
    /// change; add, resume or remove one with the commands below. Nothing has to stay running
    /// here: the server sends the calls. To follow changes in this terminal, use `syns watch`.
    Webhooks {
        #[command(subcommand)]
        action: Option<WebhooksAction>,
    },
    /// Revert a file to a previous version, published as one commit against --parent
    Revert {
        /// File path to revert
        #[arg()]
        path: String,
        /// Target version (number or SHA) to restore
        #[arg(long)]
        to: String,
        /// Silently skip (exit 0) when no Syns repo identity resolves and no --repo is given
        #[arg(long)]
        if_repo: bool,
        #[command(flatten)]
        write: WriteOpts,
    },
    /// Repository management
    Repo {
        /// Update repository description
        #[arg(long)]
        description: Option<String>,
        /// Update repository status
        #[arg(long)]
        status: Option<CliRepoStatus>,
        /// Update repository visibility
        #[arg(long)]
        visibility: Option<CliVisibility>,
        /// Set repository tags (replaces existing)
        #[arg(long, short = 't')]
        tag: Vec<String>,
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
        /// Also answer whether this folder lies inside ROOT in the same repository ("within")
        #[arg(
            long,
            value_name = "ROOT",
            long_help = "Also answer whether this folder lies inside ROOT and both belong to the \
                         same repository, a placed folder counting as its holder's: \
                         \"within\": true or false under --json. It is read from the identity \
                         files on disk and sends no request; a ROOT that does not exist, or is \
                         no folder, holds nothing"
        )]
        within: Option<std::path::PathBuf>,
        #[command(subcommand)]
        action: Option<RepoAction>,
    },
    /// List the caller's repositories
    Repos(ReposArgs),
    /// List the checkouts on this machine, and where a new copy of a repository goes
    Checkouts {
        /// Only this repository's checkouts, as OWNER/NAME
        #[arg(value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
        repo: Option<String>,
    },
    /// Manage repository collaborators
    Collaborators {
        #[command(subcommand)]
        action: Option<CollaboratorsAction>,
        /// Maximum number of collaborators to list
        #[arg(long, default_value_t = commands::collaborators::DEFAULT_COLLABORATOR_LIMIT)]
        limit: u32,
        /// Number of collaborators to skip
        #[arg(long, default_value_t = commands::collaborators::DEFAULT_COLLABORATOR_OFFSET)]
        offset: u32,
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
        /// The repository whose collaborators to manage, a shared folder's identity included, as OWNER/NAME
        #[arg(long, global = true, value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
        repo: Option<String>,
    },
    /// Delete a repository
    Delete {
        /// Skip confirmation prompt
        #[arg(long, short)]
        yes: bool,
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
    },
    /// Browse public repositories
    Explore {
        /// Search repositories by name or description
        #[arg(long, short = 'q')]
        query: Option<String>,
        /// Filter by tag (repeatable)
        #[arg(long, short = 't')]
        tag: Vec<String>,
        /// Filter by status
        #[arg(long)]
        status: Option<CliRepoStatus>,
        /// Maximum number of results
        #[arg(long, default_value = "20")]
        limit: u32,
        /// Number of results to skip
        #[arg(long, default_value = "0")]
        offset: u32,
    },
    /// Fork a repository
    Fork {
        /// Source repository in owner/name format
        #[arg(value_name = "REPO")]
        repo: String,
        /// Custom name for the forked repository
        #[arg(long, short = 'n')]
        name: Option<String>,
    },
    /// Place a template into a new folder of this repository
    Place {
        /// The template repository, as OWNER/NAME
        #[arg(value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
        template: String,
        /// The new folder, counted from the checkout's root or from the folder the run stands in
        #[arg(value_name = "PATH")]
        path: String,
        /// Place the template at a specific version (number or SHA)
        #[arg(long)]
        version: Option<String>,
    },
    /// Share a folder of this repository under an identity of its own, or show which it stands under
    Share {
        /// The folder, counted as syns place counts its own; . names the folder the run stands in
        #[arg(value_name = "PATH")]
        path: String,
        /// The identity's name; offered as <holder name>-<folder name> where absent, and as <folder name> on a marking in a private holder
        #[arg(long, short = 'n')]
        name: Option<String>,
        /// The repository the folder stands in, as OWNER/NAME
        #[arg(long, value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
        repo: Option<String>,
        /// Show the identity the folder stands shared under, sharing nothing
        #[arg(long, conflicts_with = "name")]
        show: bool,
        /// Mark the folder with a visibility of its own, sharing it under an identity where it stands under none
        #[arg(long, conflicts_with = "show")]
        visibility: Option<CliVisibility>,
    },
    /// Stop sharing a folder, removing its collaborators and retiring its identity unless it carries a visibility of its own
    Unshare {
        /// The folder, counted as syns place counts its own; . names the folder the run stands in
        #[arg(value_name = "PATH")]
        path: String,
        /// The repository the folder stands in, as OWNER/NAME
        #[arg(long, value_name = "OWNER/NAME", value_parser = read::parse_repo_id)]
        repo: Option<String>,
        /// Skip confirmation prompt
        #[arg(long, short)]
        yes: bool,
    },
    /// List the repositories copied from a repository
    Forks {
        /// Maximum number of forks to show
        #[arg(long, default_value_t = commands::forks::DEFAULT_LIMIT)]
        limit: u32,
        /// Number of forks to skip
        #[arg(long, default_value_t = commands::forks::DEFAULT_OFFSET)]
        offset: u32,
        #[command(flatten)]
        scope: RepoScopeArgs,
    },
    /// Search people by handle or display name
    Users {
        /// What to match against a handle or a display name
        #[arg(value_name = "QUERY")]
        query: String,
        /// Maximum number of matches to show
        #[arg(long, default_value_t = commands::users::DEFAULT_SEARCH_LIMIT)]
        limit: u32,
    },
    /// Show a person's profile, the caller's own where none is named
    User {
        /// The handle to show; the caller's own where it is absent
        #[arg(value_name = "USERNAME")]
        username: Option<String>,
    },
    /// Manage the links on the caller's own profile
    Links {
        #[command(subcommand)]
        action: LinksAction,
    },
    /// Manage teams
    Teams {
        #[command(subcommand)]
        action: Option<TeamsAction>,
    },
    /// Upgrade the syns CLI binary to the latest release
    Upgrade(UpgradeArgs),
    /// Print a token that signs in a cloud environment for a year, as SYNS_TOKEN
    SetupToken {},
    /// Authenticate with the server
    Login {},
    /// Clear stored credentials
    Logout {
        /// Also remove every file of this machine's content store, for every account and server
        #[arg(long)]
        purge: bool,
    },
    /// Show current authenticated user
    Whoami {},
}

#[derive(Subcommand)]
enum ResolutionCommand {
    /// Show the pending resolution: both commits, the changed paths, the markers left and the snapshots
    Show {
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
    },
    /// Publish the folder as it stands as the reviewed resolution
    Continue {
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
    },
    /// Put the folder back as it stood before the resolution rewrote it
    Discard {
        /// Silently skip (exit 0) when no Syns repo identity resolves
        #[arg(long)]
        if_repo: bool,
    },
}

/// Ends the process with the parser's refusal of `--max-bytes` given
/// without `--json` (D-242 §6): `deferred` stands only in the `files`
/// document. Exit `2`, as every parser refusal.
fn refuse_max_bytes_without_json() -> ! {
    let mut command = Cli::command();
    command.build();
    let cat = command
        .find_subcommand_mut("cat")
        .expect("the cat subcommand is declared");
    cat.error(
        clap::error::ErrorKind::MissingRequiredArgument,
        "--max-bytes needs --json: the paths it defers are named in the JSON answer's deferred",
    )
    .exit()
}

/// Ends the process with the parser's refusal of `syns diff --content`
/// given without `--json` (roadmap 224, D-254 §2): the texts stand only in
/// the JSON answer. Exit `2`, as every parser refusal.
fn refuse_content_without_json() -> ! {
    let mut command = Cli::command();
    command.build();
    let diff = command
        .find_subcommand_mut("diff")
        .expect("the diff subcommand is declared");
    diff.error(
        clap::error::ErrorKind::MissingRequiredArgument,
        "--content needs --json: the texts are carried only in the JSON answer",
    )
    .exit()
}

/// `--paths-from`'s one value (D-242 §6): `-`, standard input. A file
/// path can be admitted later under the same flag.
fn parse_paths_from(value: &str) -> Result<String, String> {
    if value == "-" {
        Ok(value.to_string())
    } else {
        Err("only - (standard input) is accepted".to_string())
    }
}

/// The stack `syns` runs on, reserved by this program rather than by
/// the linker. Windows reserves 1 MiB for a process's main thread — the
/// MSVC and GNU linker defaults — where Linux and macOS reserve 8 MiB,
/// and the whole clap command tree is built on that thread before the
/// first argument is read. An unoptimised build of `Commands` already
/// stands within 2% of 1 MiB, so a subcommand added to it overflows the
/// Windows binary on `syns --help` (CI run 35555203821, job
/// `convergence-windows`). Reserving it here rather than through a
/// linker argument keeps it out of reach of a `RUSTFLAGS` the release
/// build sets, which makes cargo discard every `[target.*]` section of
/// a `.cargo/config.toml`.
const RUN_STACK_BYTES: usize = 8 * 1024 * 1024;

/// The exit code an unwinding `main` takes, which a panic on the run
/// thread must still reach the caller as.
const PANIC_EXIT: i32 = 101;

fn main() {
    let run = std::thread::Builder::new()
        .name("syns".to_string())
        .stack_size(RUN_STACK_BYTES)
        .spawn(run_cli)
        .expect("the run thread spawns");
    // The panic hook has already written whatever a panic on that
    // thread had to say, so the join answer carries nothing left to
    // report and only the exit code is owed.
    if run.join().is_err() {
        std::process::exit(PANIC_EXIT);
    }
}

#[tokio::main]
async fn run_cli() {
    // The run's start, which a write sibling must be older than to be
    // swept as a killed run's (issue 368).
    syns_cli::push::converge::run_started();
    let cli = Cli::parse();
    if let Commands::Cat {
        max_bytes: Some(_), ..
    } = &cli.command
        && !cli.json
    {
        refuse_max_bytes_without_json();
    }
    if let Commands::Diff { content: true, .. } = &cli.command
        && !cli.json
    {
        refuse_content_without_json();
    }
    let output = output::Output::new(cli.json);

    let config = match config::Config::new(cli.server.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            output.error(&e);
            std::process::exit(e.exit_code());
        }
    };

    let result = run(cli.command, &config, &output).await;

    if let Err(e) = result {
        let e = auth::token::or_refused_env_token(e, &config).await;
        output.error(&e);
        std::process::exit(e.exit_code());
    }
}

async fn run(
    command: Commands,
    config: &config::Config,
    output: &output::Output,
) -> Result<(), errors::CliError> {
    match command {
        Commands::Guide => commands::guide::cmd_guide(config, output).await?,
        Commands::AgentHook { host } if host == "grok-build" => {
            commands::agent_hook::cmd_grok_build()
        }
        Commands::AgentHook { host } => {
            return Err(errors::CliError::Config {
                message: format!("unknown agent hook host: {host}"),
            });
        }
        Commands::Push(args) => commands::push::cmd_push(config, output, &args).await?,
        Commands::Pull {
            repo,
            path,
            version,
            if_repo,
            overwrite,
            folder,
        } => {
            // SPEC u262 `run` 1: the positionals bind by spelling before any
            // identity or credential is read; a malformed first of two ends
            // the process through the parser, never as a `CliError`.
            let bound = match commands::pull::bind_pull_positionals(repo, path) {
                Ok(bound) => bound,
                Err(refusal) => refuse_pull_positionals(&refusal),
            };
            commands::pull::cmd_pull(
                config,
                output,
                bound.repository,
                bound.path,
                version,
                if_repo,
                overwrite,
                folder,
            )
            .await?
        }
        Commands::Sync { if_repo } => commands::sync::cmd_sync(config, output, if_repo).await?,
        Commands::Resolution { action } => {
            let (action, if_repo) = match action {
                ResolutionCommand::Show { if_repo } => (ResolutionAction::Show, if_repo),
                ResolutionCommand::Continue { if_repo } => (ResolutionAction::Continue, if_repo),
                ResolutionCommand::Discard { if_repo } => (ResolutionAction::Discard, if_repo),
            };
            commands::sync::cmd_resolution(config, output, action, if_repo).await?
        }
        Commands::Ls {
            path,
            recursive,
            read,
        } => commands::ls::cmd_ls(config, output, path, recursive, read.into()).await?,
        Commands::Cat {
            paths,
            paths_from,
            max_bytes,
            read,
        } => {
            let request = commands::cat::CatPaths {
                paths,
                from_stdin: paths_from.is_some(),
                max_bytes,
            };
            commands::cat::cmd_cat_paths(config, output, request, read.into()).await?
        }
        Commands::Read {
            path,
            offset,
            limit,
            read,
        } => commands::read::cmd_read(config, output, path, offset, limit, read.into()).await?,
        Commands::Glob {
            pattern,
            path,
            read,
        } => commands::glob::cmd_glob(config, output, pattern, path, read.into()).await?,
        Commands::Grep {
            pattern,
            path,
            glob,
            ignore_case,
            line_number,
            after_context,
            before_context,
            context,
            output: mode,
            head_limit,
            offset,
            read,
        } => {
            let args = GrepArgs {
                path,
                glob,
                ignore_case,
                line_number,
                after: after_context,
                before: before_context,
                context,
                output: mode,
                head_limit,
                offset,
            };
            commands::grep::cmd_grep(config, output, pattern, args, read.into()).await?
        }
        Commands::Edit {
            path,
            old,
            new,
            replace_all,
            write,
        } => {
            commands::edit::cmd_edit(config, output, path, old, new, replace_all, write.into())
                .await?
        }
        Commands::Write { path, bytes, write } => {
            commands::write::cmd_write(config, output, path, bytes, write.into()).await?
        }
        Commands::Rm { path, write } => {
            commands::rm::cmd_rm(config, output, path, write.into()).await?
        }
        Commands::Mv { from, to, write } => {
            commands::mv::cmd_member(
                config,
                output,
                write::MemberKind::Move,
                from,
                to,
                write.into(),
            )
            .await?
        }
        Commands::Cp { from, to, write } => {
            commands::mv::cmd_member(
                config,
                output,
                write::MemberKind::Copy,
                from,
                to,
                write.into(),
            )
            .await?
        }
        Commands::Commit { write } => {
            commands::commit::cmd_commit(config, output, write.into()).await?
        }
        Commands::Status { if_repo } => {
            commands::status::cmd_status(config, output, if_repo).await?
        }
        Commands::History {
            file,
            limit,
            offset,
            scope,
            action,
        } => match action {
            Some(HistoryAction::Show {
                reference,
                scope: mut own,
            }) => {
                // `--if-repo` and `--repo` written ahead of the subcommand
                // word are the noun's own, and the arm it routes to reads
                // both (CR1-1), `show`'s own `--repo` taking the run where
                // both stand (SPEC u329, the history command).
                own.if_repo = own.if_repo || scope.if_repo;
                own.repo = own.repo.or(scope.repo);
                commands::history::cmd_history_show(config, output, reference, own).await?
            }
            None => {
                commands::history::cmd_history(config, output, file, limit, offset, scope).await?
            }
        },
        Commands::Watch {
            paths,
            fields,
            sections,
            since,
            once,
            repo,
        } => {
            let args = commands::watch::WatchArgs {
                paths,
                fields,
                sections,
                since,
                once,
                repo,
            };
            commands::watch::cmd_watch(config, output, args).await?
        }
        Commands::Webhooks { action } => {
            commands::webhooks::cmd_webhooks(config, output, action).await?
        }
        Commands::Diff {
            from,
            to,
            provenance,
            content,
            path,
            scope,
        } => {
            let flags = commands::diff::DiffFlags {
                provenance,
                content,
                path,
            };
            commands::diff::cmd_diff_with(config, output, from, to, flags, scope).await?
        }
        Commands::Revert {
            path,
            to,
            if_repo,
            write,
        } => commands::revert::cmd_revert(config, output, path, to, if_repo, write.into()).await?,
        Commands::Repo {
            description,
            status,
            visibility,
            tag,
            if_repo,
            within,
            action,
        } => {
            commands::repo::cmd_repo(
                config,
                output,
                description,
                status,
                visibility,
                tag,
                if_repo,
                within,
                action,
            )
            .await?
        }
        Commands::Repos(args) => commands::repos::cmd_repos(config, output, &args).await?,
        Commands::Checkouts { repo } => commands::checkouts::cmd_checkouts(config, output, repo)?,
        Commands::Collaborators {
            action,
            limit,
            offset,
            if_repo: parent_if_repo,
            repo,
        } => {
            let action_if_repo = match &action {
                Some(CollaboratorsAction::Add { if_repo, .. }) => *if_repo,
                Some(CollaboratorsAction::Role { if_repo, .. }) => *if_repo,
                Some(CollaboratorsAction::Remove { if_repo, .. }) => *if_repo,
                None => false,
            };
            // Every arm of the noun goes one way, `cmd_collaborators`
            // routing the role change ahead of its own identity read
            // (CR1-4), so one route carries the folded `--if-repo`.
            commands::collaborators::cmd_collaborators(
                config,
                output,
                action,
                repo,
                parent_if_repo || action_if_repo,
                limit,
                offset,
            )
            .await?
        }
        Commands::Delete { yes, if_repo } => {
            commands::delete::cmd_delete(config, output, yes, if_repo).await?
        }
        Commands::Explore {
            query,
            tag,
            status,
            limit,
            offset,
        } => {
            commands::explore::cmd_explore(config, output, query, tag, status, limit, offset)
                .await?
        }
        Commands::Fork { repo, name } => {
            commands::fork::cmd_fork(config, output, repo, name).await?
        }
        Commands::Place {
            template,
            path,
            version,
        } => commands::place::cmd_place(config, output, template, path, version).await?,
        Commands::Share {
            path,
            name,
            repo,
            show,
            visibility,
        } => match (show, visibility) {
            (true, _) => commands::share::cmd_share_show(config, output, path, repo).await?,
            (false, Some(visibility)) => {
                commands::share::cmd_mark_folder(config, output, path, visibility, name, repo)
                    .await?
            }
            (false, None) => commands::share::cmd_share(config, output, path, name, repo).await?,
        },
        Commands::Unshare { path, repo, yes } => {
            commands::share::cmd_unshare(config, output, path, repo, yes).await?
        }
        Commands::Forks {
            limit,
            offset,
            scope,
        } => commands::forks::cmd_forks(config, output, limit, offset, scope).await?,
        Commands::Users { query, limit } => {
            commands::users::cmd_users(config, output, query, limit).await?
        }
        Commands::User { username } => commands::users::cmd_user(config, output, username).await?,
        Commands::Links { action } => commands::links::cmd_links(config, output, action).await?,
        Commands::Teams { action } => commands::teams::cmd_teams(config, output, action).await?,
        Commands::Upgrade(args) => commands::upgrade::run(args, output).await?,
        Commands::SetupToken {} => commands::setup_token::cmd_setup_token(config, output).await?,
        Commands::Login {} => commands::login::cmd_login(config, output).await?,
        Commands::Logout { purge } => commands::logout::cmd_logout(config, output, purge).await?,
        Commands::Whoami {} => commands::whoami::cmd_whoami(config, output).await?,
    }
    Ok(())
}

/// Ends the process with the parser's refusal of a first `syns pull`
/// positional lacking the repository shape: the message and the `pull`
/// usage block on the diagnostic stream, exit `2`, in both output modes.
fn refuse_pull_positionals(refusal: &commands::pull::PositionalRefusal) -> ! {
    let mut command = Cli::command();
    command.build();
    let pull = command
        .find_subcommand_mut("pull")
        .expect("the pull subcommand is declared");
    pull.error(
        clap::error::ErrorKind::ValueValidation,
        format!(
            "invalid value '{}' for '[OWNER/NAME]': expected OWNER/NAME, or a lone PATH",
            refusal.value
        ),
    )
    .exit()
}
