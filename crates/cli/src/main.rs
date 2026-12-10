// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Verification CLI for the sandbox core and the sync engine.
//!
//! Sync commands refuse to run unless the target is a sandbox copy created by
//! `sandbox-copy` or by `--sandbox-copy`, or a real project where sync was
//! started in place with `app start --in-place` (DESIGN §22, 2026-12-02).
//! That start is the only command that writes into a real project folder,
//! and only `.git/`, `.gitignore`, `.gitattributes` and
//! `.vcc-git-sync/project.json`. ALCOM/VCC files are only read through
//! an in-memory copy of a temporary snapshot. Engine commands read and write
//! `refs/vcc-git-sync/lock` unless `--no-engine-lock` is set. `--engine-lock` is
//! accepted and does not turn the lock off. `--no-engine-lock` still refuses
//! to push `main` while another PC holds the lock, unless `--allow-locked-push`
//! is also set. `--with-lock` remains the M0 one-shot acquire, push, and release.
//! `--json` is accepted before or after the sync subcommand.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as OsCommand, ExitCode};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::json;
use vcc_git_sync::autosync::AutoSettings;
use vcc_git_sync::catalog::{default_vcc_root, list_projects, ListOptions, ListReport};
use vcc_git_sync::connection::ConnectionString;
use vcc_git_sync::credentials::CredentialStore;
use vcc_git_sync::engine::{
    Engine, EngineOptions, EngineReport, HistoryReport, RecoverChoice, RestorePlan, RestoreReport,
    HISTORY_DEFAULT_LIMIT,
};
use vcc_git_sync::forgejo::{
    server_base, ForgejoClient, LocalServer, RootUrlStatus, Secret, ServerApi,
};
use vcc_git_sync::git_ops::{
    ConflictSave, Divergence, InitialPushReport, LfsRestoreReport, LockHandle, LockIdentity,
    LockView, Repo, StatusReport,
};
use vcc_git_sync::onboard::{
    abandon_with_server, onboard, prepare_for, CloneToken, OnboardPlan, OnboardReport,
    OnboardRequest, ServerListing,
};
use vcc_git_sync::packages::{
    classify_packages_with, observe_resolve, PackageReport, ResolveObservation,
};
use vcc_git_sync::pathsafe::same_path;
use vcc_git_sync::registry::{
    add_manual, list_registry, registry_options, remove_config, set_enabled, MutationReport,
    ProjectRow, RegistryOptions, RegistryReport,
};
use vcc_git_sync::sandbox::{
    mark_existing_sandbox, require_sandbox, require_sync_target, sandbox_copy, SandboxCopy,
};
use vcc_git_sync::service::{
    clone_listed, engine_options, record_clone, server_listing, AppService, CloneOutcome,
    TokenState,
};
use vcc_git_sync::transport::{site_key, token_transport, UNENCRYPTED_NOTICE};
use vcc_git_sync::unity::{Freshness, ProcessView, UnityDetector, UnityMonitor};
use vcc_git_sync::Error;

#[derive(Parser, Debug)]
#[command(
    name = "vcc-git-sync",
    version,
    about = "Sync CLI. Sync commands run only on a marked sandbox, or on a real project where sync was started in place with `app start --in-place`. The engine lock is on unless --no-engine-lock is set. --json may be placed before or after the subcommand.",
    allow_negative_numbers = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
#[command(allow_negative_numbers = true)]
enum Command {
    /// Read ALCOM/VCC project lists. The original files are snapshotted first.
    ListProjects {
        /// Directory that contains vcc.liteDb / settings.json. Defaults to the platform VCC root.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Extra project folder. Checked for Assets/ and ProjectSettings/ProjectVersion.txt.
        #[arg(long = "manual")]
        manual: Vec<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Show the read attempts, hashes, and journal mode without hiding failures.
    InspectDb {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Mark an existing Git checkout without copying or editing its files.
    ///
    /// Used for the second sandbox after `git clone` of a local bare remote.
    /// `source` must be a real directory that does not overlap `dest`.
    SandboxMark {
        #[arg(long)]
        dest: PathBuf,
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Copy a project and write a sibling `<name>.vcc-git-sync-sandbox.json` mark.
    ///
    /// Library, Temp, Logs, and obj at the project root are left behind.
    /// Symlinks are not recreated. The destination must not overlap the source.
    SandboxCopy {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        destination: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Git operations against a marked sandbox, a real project started in
    /// place (`app start --in-place`), or a copy made first.
    #[command(allow_negative_numbers = true)]
    Sync {
        /// Existing sandbox directory (the sibling mark file must match), or a
        /// real project whose `.git/vcc-git-sync/real-project.json` names it.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Copy this original project and run the command only on the copy.
        #[arg(long)]
        sandbox_copy: Option<PathBuf>,
        /// Destination for --sandbox-copy. Must not equal or contain the source.
        #[arg(long)]
        destination: Option<PathBuf>,
        /// Accepted before the subcommand (`sync --json push`) or after it (`sync push --json`).
        #[arg(long, global = true)]
        json: bool,
        /// Name of an environment variable holding a bearer token. The token is not an argument.
        #[arg(long)]
        token_env: Option<String>,
        /// Send the --token-env token over plain http to this server
        /// (`http://host:port/`) although it is not a LAN or VPN address or
        /// name. LAN servers need no flag. Only this server is allowed.
        #[arg(long, value_name = "URL")]
        allow_plain_http: Option<String>,
        #[command(subcommand)]
        action: Box<SyncAction>,
    },
    /// Show ALCOM projects and record per-project sync on/off, and start sync.
    ///
    /// `list`, `enable`, `disable`, `add`, `remove`, and `plan` do not fetch,
    /// push, create a repository, or write project files. `start` imports
    /// (creates the server repository and sends the first push); with
    /// `--in-place` it does so in a real ALCOM project. Nothing deletes files.
    App {
        /// Config file. Accepted before the subcommand (`app --config f list`)
        /// or after it (`app list --config f`). `VCC_GIT_SYNC_CONFIG` is used when omitted.
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        /// Directory that contains the ALCOM/VCC database. Accepted before or
        /// after the subcommand. `VCC_GIT_SYNC_VCC_ROOT` overrides the default.
        #[arg(long, global = true)]
        root: Option<PathBuf>,
        /// Accepted before the subcommand (`app --json list`) or after it (`app list --json`).
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        action: AppAction,
    },
}

#[derive(Subcommand, Debug)]
enum AppAction {
    /// Show the project list and the tray text.
    List,
    /// Record sync on for a marked sandbox, or a real project started in
    /// place, that already has `main` and `origin`. Does not fetch or push.
    Enable {
        /// Project folder.
        #[arg(long)]
        path: PathBuf,
    },
    /// Record sync off. Does not delete files, Git data, or a lock.
    Disable {
        /// Project folder.
        #[arg(long)]
        path: PathBuf,
    },
    /// Remember a marked sandbox as a manual project. The switch stays off.
    Add {
        /// Project folder with Assets/ and ProjectSettings/ProjectVersion.txt.
        #[arg(long)]
        path: PathBuf,
    },
    /// Remove one config row. The folder and Git data stay.
    Remove {
        /// Project folder.
        #[arg(long)]
        path: PathBuf,
    },
    /// The confirmation of `start`: what would be sent, ignored, and written
    /// into the folder, and what stops it. Writes nothing.
    Plan {
        /// Project folder from the list (ALCOM or manual).
        #[arg(long)]
        path: PathBuf,
        /// Repository name on the server. Defaults to one made from the folder name.
        #[arg(long)]
        name: Option<String>,
        /// Plan "start sync here" for a real ALCOM project (no copy).
        #[arg(long)]
        in_place: bool,
        #[command(flatten)]
        server: ServerOpts,
    },
    /// Start sync after one confirmation: import a marked sandbox, continue a
    /// stopped import, or (with --in-place) start in a real ALCOM project.
    ///
    /// With --in-place the folder gets `.git/`, `.gitignore`,
    /// `.gitattributes` and `.vcc-git-sync/project.json`; an existing
    /// `.gitignore` / `.gitattributes` keeps its lines and gets a block or
    /// lines appended. No other file is deleted, moved, or rewritten. Then the
    /// switch is recorded on, so the resident app syncs it.
    Start {
        /// Project folder from the list (ALCOM or manual).
        #[arg(long)]
        path: PathBuf,
        /// Repository name on the server (as shown by `plan`).
        #[arg(long)]
        name: String,
        /// Required for a real ALCOM project: write the files above into it.
        #[arg(long)]
        in_place: bool,
        #[command(flatten)]
        server: ServerOpts,
    },
    /// Stop a half-made import. Deletes nothing; lists what is left.
    Abandon {
        /// Project folder.
        #[arg(long)]
        path: PathBuf,
    },
    /// The projects on the server that this PC does not have yet (the
    /// app's 「サーバーにあります」). Writes nothing.
    ServerList {
        #[command(flatten)]
        server: ServerOpts,
    },
    /// Receive a project from the server on this PC, as the app's
    /// 「サーバーにあります」 does: clone into a new folder, mark it, restore
    /// LFS and the VPM packages (vrc-get resolve, when vrc-get is on PATH),
    /// add it to the list, and turn sync on when the restore finished.
    Clone {
        /// Repository on the server, `name` or `owner/name` (as `server-list` shows it).
        #[arg(long)]
        repo: String,
        /// New folder for the project. Must not exist, or be empty.
        #[arg(long)]
        dest: PathBuf,
        #[command(flatten)]
        server: ServerOpts,
    },
    /// Register the server from a connection string (`vccsync1:...`, printed
    /// by the server's first start or by `connection-string` on a PC that
    /// is already connected). The string carries the URL, the user name and
    /// the token; the token goes to the OS credential store, as with the
    /// app's token form. The string is read from stdin (one line when typed
    /// or pasted into a terminal), or from the environment variable named
    /// by --from-env. It is never an argument.
    Connect {
        /// Name of an environment variable holding the connection string.
        #[arg(long, value_name = "NAME")]
        from_env: Option<String>,
        /// Send the token over plain http to the server in the string
        /// (`http://host:port/`, the same server) although it is not a LAN or
        /// VPN address or name. LAN servers need no flag.
        #[arg(long, value_name = "URL")]
        allow_plain_http: Option<String>,
    },
    /// Register the server with its address and the one-time passphrase
    /// (合言葉) that `server/setup.sh pair` (or `setup.ps1 pair`) shows on
    /// the server. This PC gets its own token, named after the PC, in the OS
    /// credential store, as with `connect`; the passphrase is not kept and
    /// is not needed again. The passphrase is read from stdin (one line when
    /// typed), or from the environment variable named by --from-env. It is
    /// never an argument.
    Pair {
        /// Server address as setup.sh shows it (`http://192.168.1.20:3000/`).
        #[arg(long)]
        server: String,
        /// User name on the server. Defaults to `vcc`, the one the server
        /// setup creates unless its .env names another.
        #[arg(long)]
        user: Option<String>,
        /// Name of an environment variable holding the passphrase.
        #[arg(long, value_name = "NAME")]
        from_env: Option<String>,
        /// Send the passphrase and the token over plain http to this server
        /// (`http://host:port/`, the same as --server) although it is not a
        /// LAN or VPN address or name. LAN servers need no flag.
        #[arg(long, value_name = "URL")]
        allow_plain_http: Option<String>,
    },
    /// Print the connection string for a server whose token is registered on
    /// this PC, to paste on another PC. It is a secret, like a password.
    ConnectionString {
        /// Forgejo URL. Defaults to the one the app saved.
        #[arg(long)]
        server: Option<String>,
        /// User name. Defaults to the one the app saved for that server.
        #[arg(long)]
        user: Option<String>,
    },
}

/// Where `plan` and `start` reach the server.
#[derive(clap::Args, Debug)]
struct ServerOpts {
    /// Forgejo URL (`https://forgejo.example.test/`). Defaults to the URL the
    /// app saved in settings.json next to the config file.
    #[arg(long)]
    server: Option<String>,
    /// User name for the token. Defaults to the one saved by the app.
    #[arg(long)]
    user: Option<String>,
    /// Name of an environment variable holding an access token. Without it
    /// the OS credential store (Git Credential Manager) is asked.
    #[arg(long)]
    token_env: Option<String>,
    /// Send the token over plain http to this server (`http://host:port/`,
    /// the same as --server) although it is not a LAN or VPN address or
    /// name. LAN servers (192.168.x.x, 10.x.x.x, 100.64-127.x.x, localhost,
    /// `*.local`, single-label names) need no flag. Servers the app allowed
    /// in its settings are allowed here too.
    #[arg(long, value_name = "URL", conflicts_with = "local_server")]
    allow_plain_http: Option<String>,
    /// A folder of bare repositories used instead of a server (tests and
    /// trials without a server). Absolute path.
    #[arg(long, conflicts_with_all = ["server", "token_env"])]
    local_server: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
#[command(allow_negative_numbers = true)]
enum SyncAction {
    /// Engine status. Does not commit, fetch, or push.
    #[command(allow_negative_numbers = true)]
    Status {
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        lock: LockOpts,
    },
    /// Create a main branch. Refuses when .git already exists.
    Init,
    Commit {
        #[arg(long)]
        message: String,
        /// Track Packages/<name>/ as well as the manifest JSON files.
        #[arg(long)]
        track_packages_content: bool,
    },
    /// Engine pull: local commit, fetch, ff-only merge, then LFS fetch and checkout.
    #[command(allow_negative_numbers = true)]
    Pull {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        /// Program used as `vrc-get`. A missing program is a warning, not a search of PATH.
        #[arg(long)]
        vrc_get: Option<String>,
        #[command(flatten)]
        lock: LockOpts,
    },
    /// Engine push of `main` without force. LFS is sent first.
    ///
    /// `--with-lock` is the M0 one-shot acquire, push, and release.
    /// The engine lock is on unless `--no-engine-lock` is set. `--engine-lock`
    /// is accepted and does not turn it off. `--allow-locked-push` sends `main`
    /// while another PC holds the lock, and only together with `--no-engine-lock`.
    #[command(allow_negative_numbers = true)]
    Push {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        vrc_get: Option<String>,
        /// M0 initial push that acquires and releases `refs/vcc-git-sync/lock`.
        #[arg(long)]
        with_lock: bool,
        #[command(flatten)]
        lock: LockOpts,
    },
    /// Pull, push when this PC is ahead, then start Unity only when the project is synced.
    #[command(allow_negative_numbers = true)]
    Launch {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        vrc_get: Option<String>,
        /// Unity executable. It is started with `-projectPath` only when launch is allowed.
        #[arg(long)]
        unity_exe: Option<PathBuf>,
        #[command(flatten)]
        lock: LockOpts,
    },
    /// Replay the journal, or apply a confirmed conflict / open-unsynced choice.
    #[command(allow_negative_numbers = true)]
    Recover {
        /// preview, remote, local, later, retry, record, or per-file.
        #[arg(long, default_value = "preview")]
        choose: String,
        /// Required before remote, local, per-file, retry, or record changes the worktree.
        #[arg(long)]
        confirm: bool,
        /// JSON object `{"choices":[{"path","take":"local"|"remote"}]}` or a path to that file.
        /// A value that starts with `{` or `[` is JSON. Anything else is a file path.
        #[arg(long)]
        plan: Option<String>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        vrc_get: Option<String>,
        #[command(flatten)]
        lock: LockOpts,
    },
    /// Retry a pending lock release, then pull. A divergence is saved, not merged.
    #[command(allow_negative_numbers = true)]
    Resume {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        vrc_get: Option<String>,
        #[command(flatten)]
        lock: LockOpts,
    },
    /// Fetch main and report ahead/behind. Does not merge or reset.
    Diverge {
        #[arg(long)]
        remote: String,
    },
    /// Commit local edits if needed, branch them, and push that new branch only.
    ConflictSave {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// DESIGN §7.1. Exit code 1 when the restore is not complete.
    LfsStatus,
    /// Classify Packages/. The default tracks the manifest JSON files only.
    Packages {
        /// Report the mode that also tracks package directories.
        #[arg(long)]
        track_packages_content: bool,
    },
    /// `vrc-get resolve -p` on this sandbox only. Records whether the lock JSON files change.
    Resolve,
    /// `git worktree add --detach` into a new folder. The folder must not overlap the sandbox.
    Extract {
        #[arg(long)]
        dest: PathBuf,
        #[arg(long)]
        git_ref: String,
    },
    Lock {
        #[command(subcommand)]
        action: LockAction,
    },
    /// History of `main`, newest first: time, PC, files. Reads only (no fetch).
    History {
        /// Entries to show (1-200).
        #[arg(long, default_value_t = HISTORY_DEFAULT_LIMIT)]
        limit: u32,
        /// Entries to pass over. Use the `next_skip` the previous page printed.
        #[arg(long, default_value_t = 0)]
        skip: u32,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// What going back to <COMMIT> would add, remove, and change. Reads only.
    Show {
        /// Commit id from `history` (7 or more hex digits).
        commit: String,
        /// Only this file or folder (repeatable). Its `.meta` goes with it.
        #[arg(long = "path")]
        paths: Vec<String>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// Go back to <COMMIT> as a new commit (history is not rewritten).
    ///
    /// Prints what would change. Changes nothing without --confirm. With
    /// --confirm, uncommitted work is committed and sent first; when that
    /// cannot be done (offline, another PC's lock, Unity open) nothing is
    /// restored.
    #[command(allow_negative_numbers = true)]
    Restore {
        /// Commit id from `history` (7 or more hex digits).
        commit: String,
        /// Only this file or folder (repeatable). Its `.meta` goes with it.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Required before the worktree changes.
        #[arg(long)]
        confirm: bool,
        /// Restore only if HEAD is still this full id (the "比べたいまの状態"
        /// that the preview printed) and the server has nothing newer.
        /// Otherwise nothing is restored. Needs --confirm.
        #[arg(long, value_name = "OID", requires = "confirm")]
        expect_head: Option<String>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        vrc_get: Option<String>,
        #[command(flatten)]
        lock: LockOpts,
    },
}

#[derive(Subcommand, Debug)]
enum LockAction {
    Status {
        #[arg(long)]
        remote: String,
    },
    Acquire {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    Heartbeat {
        #[arg(long)]
        remote: String,
        /// OID returned by the last acquire or heartbeat. Defaults to the oid remembered in this sandbox.
        #[arg(long)]
        expect: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    Release {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        expect: Option<String>,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// Replace the lock only when `observed` is still the remote oid.
    Steal {
        #[arg(long)]
        remote: String,
        #[arg(long)]
        observed: String,
        #[arg(long)]
        install_id: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
}

fn main() -> ExitCode {
    enable_utf8_stdio();
    let cli = Cli::parse();
    let json = wants_json(&cli);
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "ok": false,
                        "error": err.to_string(),
                    }))
                    .unwrap_or_else(|_| "{\"ok\":false}".to_string())
                );
            }
            eprintln!("error: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}

fn wants_json(cli: &Cli) -> bool {
    match &cli.command {
        Command::ListProjects { json, .. }
        | Command::InspectDb { json, .. }
        | Command::SandboxCopy { json, .. }
        | Command::SandboxMark { json, .. }
        | Command::Sync { json, .. }
        | Command::App { json, .. } => *json,
    }
}

fn dispatch(cli: Cli) -> vcc_git_sync::Result<()> {
    match cli.command {
        Command::ListProjects { root, manual, json } => {
            let report = read_catalog(root, manual)?;
            if json {
                print_json(&report)?;
            } else {
                print_catalog(&report, false);
            }
            Ok(())
        }
        Command::InspectDb { root, json } => {
            let report = read_catalog(root, Vec::new())?;
            if json {
                print_json(&report)?;
            } else {
                print_catalog(&report, true);
            }
            Ok(())
        }
        Command::SandboxMark { dest, source, json } => {
            let mark = mark_existing_sandbox(&dest, &source)?;
            if json {
                print_json(&json!({
                    "source": mark.source,
                    "dest": mark.dest,
                }))?;
            } else {
                println!("source: {}", mark.source);
                println!("sandbox: {}", mark.dest);
                println!("files were not copied or modified");
            }
            Ok(())
        }
        Command::SandboxCopy {
            source,
            destination,
            json,
        } => {
            let copy = sandbox_copy(&source, destination.as_deref())?;
            if json {
                print_json(&sandbox_json(&copy))?;
            } else {
                print_sandbox(&copy);
            }
            Ok(())
        }
        Command::Sync {
            repo,
            sandbox_copy,
            destination,
            json,
            token_env,
            allow_plain_http,
            action,
        } => {
            let repo_path = resolve_repo(repo, sandbox_copy, destination, json)?;
            if matches!(action.as_ref(), SyncAction::Init) {
                require_sandbox(&repo_path)?;
                if repo_path.join(".git").exists() {
                    return Err(Error::message(
                        "sandbox is already a git repository; refusing to re-initialize",
                    ));
                }
                vcc_git_sync::git_ops::init_repository(&repo_path)?;
                if json {
                    print_json(&json!({
                        "initialized": repo_path.display().to_string(),
                    }))?;
                } else {
                    println!("initialized {}", repo_path.display());
                }
                return Ok(());
            }
            let mut opened = Repo::open(&repo_path)?;
            if matches!(action.as_ref(), SyncAction::Commit { .. }) {
                // Same detection as the engine: a Unity process without a
                // lockfile also refuses the commit.
                if let Ok(monitor) =
                    UnityMonitor::new(Arc::new(UnityDetector::system()), opened.path())
                {
                    opened = opened.with_unity_gate(Some(monitor.probe()));
                }
            }
            let remote = action_remote(action.as_ref()).map(str::to_string);
            opened = apply_token(opened, token_env, remote.as_deref(), allow_plain_http)?;
            dispatch_sync(&opened, *action, json)
        }
        Command::App {
            config,
            root,
            json,
            action,
        } => app_command(config, root, json, action),
    }
}

fn app_command(
    config: Option<PathBuf>,
    root: Option<PathBuf>,
    json: bool,
    action: AppAction,
) -> vcc_git_sync::Result<()> {
    let options = registry_options(config.as_deref(), root.as_deref());
    match action {
        AppAction::Connect {
            from_env,
            allow_plain_http,
        } => {
            let text = match &from_env {
                Some(name) => secret_from_env(name, "接続の文字列")?,
                None => secret_from_stdin(
                    "接続の文字列",
                    "接続の文字列を貼り付けて Enter を押してください:",
                )?,
            };
            let allow = match allow_plain_http.as_deref() {
                Some(flag) => {
                    // The allowance must name the server in the string.
                    let parsed = ConnectionString::parse(&text)?;
                    let server = server_base(parsed.url())?;
                    plain_http_list(&AutoSettings::default(), Some(flag), Some(&server))?;
                    true
                }
                None => false,
            };
            let state = app_service(&options).connect_with(&text, allow)?;
            drop(text);
            if let Some(note) = &state.unencrypted_note {
                eprintln!("注意: {note}（{}）", state.server_url);
            }
            emit(json, &state, || print_token_state(&state));
            Ok(())
        }
        AppAction::Pair {
            server,
            user,
            from_env,
            allow_plain_http,
        } => {
            // Refuse a public plain-http server before the passphrase is read.
            let base = server_base(&server)?;
            let allowed = plain_http_list(
                &AutoSettings::default(),
                allow_plain_http.as_deref(),
                Some(&base),
            )?;
            let service = app_service(&options);
            let mut saved = service.settings().plain_http_allowed;
            saved.extend(allowed);
            token_transport(&base, &saved)?;
            let passphrase = match &from_env {
                Some(name) => secret_from_env(name, "合言葉")?,
                None => secret_from_stdin(
                    "合言葉",
                    "サーバーに表示された合言葉を入れて Enter を押してください:",
                )?,
            };
            let outcome = service.pair(
                &base,
                user.as_deref(),
                &passphrase,
                allow_plain_http.is_some(),
            )?;
            drop(passphrase);
            if let Some(note) = &outcome.state.unencrypted_note {
                eprintln!("注意: {note}（{}）", outcome.state.server_url);
            }
            emit(json, &outcome, || {
                println!(
                    "この PC のトークン「{}」を作りました。合言葉はもう要りません。",
                    outcome.token_name
                );
                print_token_state(&outcome.state);
            });
            Ok(())
        }
        AppAction::ConnectionString { server, user } => {
            let text =
                app_service(&options).connection_string(server.as_deref(), user.as_deref())?;
            eprintln!(
                "注意: 接続の文字列はパスワードと同じ秘密です。信頼できる PC にだけ渡し、チャットや公開の場所に貼らないでください。"
            );
            if json {
                print_json(&json!({ "connection_string": text }))?;
            } else {
                println!("{text}");
            }
            Ok(())
        }
        AppAction::List => {
            let report = list_registry(&options)?;
            emit(json, &report, || print_registry(&report));
            Ok(())
        }
        AppAction::Enable { path } => {
            let report = set_enabled(&options, &path, true)?;
            emit(json, &report, || print_mutation(&report));
            Ok(())
        }
        AppAction::Disable { path } => {
            let report = set_enabled(&options, &path, false)?;
            emit(json, &report, || print_mutation(&report));
            Ok(())
        }
        AppAction::Add { path } => {
            let report = add_manual(&options, &path)?;
            emit(json, &report, || print_mutation(&report));
            Ok(())
        }
        AppAction::Remove { path } => {
            let report = remove_config(&options, &path)?;
            emit(json, &report, || print_mutation(&report));
            Ok(())
        }
        AppAction::Plan {
            path,
            name,
            in_place,
            server,
        } => {
            let row = listed_row(&options, &path)?;
            let in_place = start_mode(&row, in_place)?;
            let conn = open_server(&options, &server)?;
            let url = conn.url.clone();
            let plan = prepare_for(
                &path,
                name.as_deref(),
                conn.api.as_ref(),
                unity_probe(&path).as_ref(),
                in_place,
            )?;
            emit(json, &plan, || print_plan(&plan, &url));
            Ok(())
        }
        AppAction::Start {
            path,
            name,
            in_place,
            server,
        } => {
            let row = listed_row(&options, &path)?;
            let in_place = start_mode(&row, in_place)?;
            let conn = open_server(&options, &server)?;
            if in_place {
                // The in-folder record counts only with this PC's own note.
                vcc_git_sync::registry::record_started_here(&options, &path)?;
            }
            let report = onboard(
                &OnboardRequest {
                    path: path.clone(),
                    repo_name: name,
                    host: None,
                    unity: unity_probe(&path),
                    in_place,
                    token_server: conn.token.is_some().then(|| conn.url.clone()),
                    http_token: conn.token,
                    plain_http: conn.plain_http,
                    choices: Default::default(),
                    fail_at: None,
                },
                conn.api.as_ref(),
            )?;
            let switch = if report.status == "done" {
                Some(
                    set_enabled(&options, &path, true)
                        .map(|mutation| mutation.message)
                        .unwrap_or_else(|err| format!("同期オンを記録できませんでした: {err}")),
                )
            } else {
                None
            };
            if json {
                print_json(&json!({ "report": report, "switch": switch }))?;
            } else {
                print_start(&report, switch.as_deref());
            }
            if report.status == "done" {
                Ok(())
            } else {
                Err(Error::message(format!(
                    "start did not finish ({}); see the message above",
                    report.status
                )))
            }
        }
        AppAction::Abandon { path } => {
            let row = listed_row(&options, &path)?;
            if row.onboard != "retry" {
                return Err(Error::message("途中の取り込みはありません"));
            }
            // The journal's remote is contacted only on the saved server
            // (or a local folder, for `--local-server`).
            let settings = AutoSettings::load(&options.config_path);
            let server = Some(settings.server_url.trim())
                .filter(|url| !url.is_empty())
                .map(str::to_string);
            let report = abandon_with_server(&path, server.as_deref())?;
            emit(json, &report, || print_start(&report, None));
            Ok(())
        }
        AppAction::ServerList { server } => {
            let rows = listed_rows(&options)?;
            let conn = open_server(&options, &server)?;
            let listing = server_listing(conn.api.as_ref(), &rows)?;
            emit(json, &listing, || print_server_list(&listing, &conn.url));
            Ok(())
        }
        AppAction::Clone { repo, dest, server } => {
            // A relative folder is taken from where the command runs.
            let dest = if dest.is_absolute() {
                dest
            } else {
                std::env::current_dir()
                    .map_err(|err| Error::io(Path::new("."), err))?
                    .join(dest)
            };
            let rows = listed_rows(&options)?;
            let conn = open_server(&options, &server)?;
            let name = match repo.split_once('/') {
                Some((owner, name)) => {
                    let login = conn.api.login()?;
                    if !owner.eq_ignore_ascii_case(&login) {
                        return Err(Error::message(format!(
                            "受け取れるのは、トークンの利用者（{login}）のリポジトリだけです: {repo}"
                        )));
                    }
                    name.to_string()
                }
                None => repo.clone(),
            };
            let token = conn.token.clone().map(|token| CloneToken {
                token,
                server: conn.url.clone(),
                plain_http: conn.plain_http.clone(),
            });
            let unity = Arc::new(UnityDetector::system());
            let make = move |path: &Path, remote: &str| engine_options(path, remote, &unity, None);
            let report = clone_listed(
                conn.api.as_ref(),
                &rows,
                &name,
                &dest,
                token.as_ref(),
                &make,
            )?;
            let outcome = record_clone(&options, &dest, report);
            emit(json, &outcome, || print_clone(&outcome));
            if outcome.report.status == "done" {
                Ok(())
            } else {
                Err(Error::message(format!(
                    "clone finished but the restore did not ({}); see the message above",
                    outcome.report.status
                )))
            }
        }
    }
}

/// The rows of the list, for matching list ② and checking a clone's folder.
fn listed_rows(options: &RegistryOptions) -> vcc_git_sync::Result<Vec<ProjectRow>> {
    let report = list_registry(options)?;
    if !report.config_readable {
        return Err(Error::message(
            "設定ファイルを読めないので、取り込みも clone も行いません。",
        ));
    }
    Ok(report.projects)
}

fn print_server_list(listing: &ServerListing, server: &str) {
    println!("サーバー: {server}（{}）", listing.owner);
    if listing.projects.is_empty() {
        println!("このPCにまだ無いプロジェクトはありません。");
    } else {
        println!("このPCにまだ無いプロジェクト:");
    }
    for entry in &listing.projects {
        println!(
            "  {}/{}  作成: {}・{}  更新: {}  約 {} KB",
            entry.repo.owner,
            entry.repo.name,
            entry.created_by,
            entry.created_at,
            entry.repo.updated_at,
            entry.repo.size_kb
        );
    }
    if !listing.here.is_empty() {
        println!("このPCにあるもの:");
        for entry in &listing.here {
            println!(
                "  {}/{}  {}",
                entry.repo.owner,
                entry.repo.name,
                entry.local_path.as_deref().unwrap_or("")
            );
        }
    }
    for warning in &listing.warnings {
        println!("注意: {warning}");
    }
    if !listing.projects.is_empty() {
        println!("受け取るには: app clone --repo <owner/name> --dest <新しいフォルダ>");
    }
}

fn print_clone(outcome: &CloneOutcome) {
    let report = &outcome.report;
    println!("{}", report.message);
    println!("状態: {}", report.status);
    println!("フォルダ: {}", report.path);
    println!("リモート: {}", report.remote);
    println!("main の保護: {}", report.protection);
    if let Some(restore) = &report.restore {
        println!(
            "復元: phase {}・LFS {}・resolve {}",
            restore.phase, restore.lfs_state, restore.resolve_state
        );
        for message in &restore.messages {
            println!("  {message}");
        }
    }
    if let Some(err) = &report.restore_error {
        println!("復元のエラー: {err}");
    }
    for warning in &report.warnings {
        println!("注意: {warning}");
    }
    println!(
        "{}",
        if outcome.enabled {
            "同期をオンにしました。"
        } else {
            "スイッチはオフのままです。"
        }
    );
    if let Some(note) = &outcome.registry_note {
        println!("{note}");
    }
    if report.status != "done" {
        println!(
            "次に: `app enable --path {}` で同期をオンにすると、同期が復元をやり直します（VPM の復元には vrc-get が PATH に要ります）。VPM だけ先に戻すときは `sync --repo {} resolve`。",
            report.path, report.path
        );
    }
    println!("{}", report.alcom_hint);
}

/// The row of a folder in the list (ALCOM or manual). `start` only works on
/// what the list shows, like the app.
fn listed_row(options: &RegistryOptions, path: &Path) -> vcc_git_sync::Result<ProjectRow> {
    let report = list_registry(options)?;
    if !report.config_readable {
        return Err(Error::message(
            "設定ファイルを読めないので、取り込みは行いません。",
        ));
    }
    report
        .projects
        .into_iter()
        .find(|row| same_path(path, Path::new(&row.path)).unwrap_or(false))
        .ok_or_else(|| {
            Error::message(
                "一覧にないフォルダです。ALCOM の一覧にあるプロジェクトか、手動追加したサンドボックスを指定してください。",
            )
        })
}

/// Whether `start` (or `plan`) runs in place. A real folder needs
/// `--in-place`: without it nothing is written there (the CLI has no copy;
/// the app's 「コピーを作って取り込む」 does that).
fn start_mode(row: &ProjectRow, in_place: bool) -> vcc_git_sync::Result<bool> {
    match row.onboard.as_str() {
        "onboard" | "retry" => Ok(false),
        "copy" if in_place && row.in_place => Ok(true),
        "copy" if in_place => Err(Error::message(
            "このフォルダは、この場所では同期を始められません（すでに Git リポジトリです）。アプリの「コピーを作って取り込む」は使えます。",
        )),
        "copy" => Err(Error::safety(
            "this is a real project folder; sync is started here only with --in-place, which writes .git/, .gitignore, .gitattributes and .vcc-git-sync/project.json into it (`app plan --in-place` shows this first and writes nothing)",
        )),
        _ => Err(Error::message(row.switch_reason.clone())),
    }
}

fn unity_probe(path: &Path) -> Option<vcc_git_sync::git_ops::UnityProbe> {
    UnityMonitor::new(Arc::new(UnityDetector::system()), path)
        .ok()
        .map(|monitor| monitor.probe())
}

/// The server for `plan` and `start`.
struct ServerConn {
    /// The server URL (`server_base`), or the folder of `--local-server`.
    url: String,
    api: Box<dyn ServerApi>,
    /// The token for Git when `--token-env` gave one.
    token: Option<String>,
    /// Servers allowed for plain http outside the LAN rule.
    plain_http: Vec<String>,
}

/// The servers allowed for plain http: the app's settings, plus
/// `--allow-plain-http` when it names `server` (it may not name another).
fn plain_http_list(
    settings: &AutoSettings,
    flag: Option<&str>,
    server: Option<&str>,
) -> vcc_git_sync::Result<Vec<String>> {
    let mut allowed = settings.plain_http_allowed.clone();
    if let Some(flag) = flag {
        let key = site_key(flag).filter(|key| key.starts_with("http://"));
        let Some(key) = key else {
            return Err(Error::message(
                "--allow-plain-http には http://ホスト:ポート/ の形で、サーバーの URL を書いてください",
            ));
        };
        if let Some(server) = server {
            if site_key(server).as_deref() != Some(key.as_str()) {
                return Err(Error::message(format!(
                    "--allow-plain-http の URL（{key}）が、つなぐサーバー（{server}）と違います。許可は、つなぐサーバーに限って与えてください",
                )));
            }
        }
        allowed.push(flag.to_string());
    }
    Ok(allowed)
}

/// Said once on stderr when a token goes over plain http.
fn warn_unencrypted(url: &str, allowed: &[String]) {
    if token_transport(url, allowed).is_ok_and(|transport| !transport.encrypted()) {
        eprintln!("注意: {UNENCRYPTED_NOTICE}（{url}）");
    }
}

/// The server API, and the token for Git when `--token-env` gave one.
fn open_server(options: &RegistryOptions, opts: &ServerOpts) -> vcc_git_sync::Result<ServerConn> {
    if let Some(dir) = &opts.local_server {
        let server = LocalServer::new(dir)?;
        return Ok(ServerConn {
            url: dir.display().to_string(),
            api: Box::new(server),
            token: None,
            plain_http: Vec::new(),
        });
    }
    let settings = AutoSettings::load(&options.config_path);
    let url = opts
        .server
        .clone()
        .filter(|url| !url.trim().is_empty())
        .or_else(|| Some(settings.server_url.clone()).filter(|url| !url.trim().is_empty()))
        .ok_or_else(|| {
            Error::message(
                "サーバーの URL がありません。--server で指定するか、アプリの設定で保存してください。",
            )
        })?;
    let base = server_base(&url)?;
    let plain_http = plain_http_list(&settings, opts.allow_plain_http.as_deref(), Some(&base))?;
    // Refuses a public plain-http server before the token is read.
    token_transport(&base, &plain_http)?;
    warn_unencrypted(&base, &plain_http);
    let user = opts
        .user
        .clone()
        .filter(|user| !user.trim().is_empty())
        .or_else(|| Some(settings.username.clone()).filter(|user| !user.trim().is_empty()));
    match &opts.token_env {
        Some(name) => {
            let token = token_from_env(name)?;
            let user = user.ok_or_else(|| {
                Error::message("--token-env を使うときは --user でユーザー名も指定してください")
            })?;
            let client =
                ForgejoClient::new_allowing(&base, Secret::new(user, token.clone()), &plain_http)?;
            Ok(ServerConn {
                url: base,
                api: Box::new(client),
                token: Some(token),
                plain_http,
            })
        }
        None => {
            let client = ForgejoClient::from_credentials(
                &CredentialStore::default(),
                &base,
                user.as_deref(),
                &plain_http,
            )?;
            Ok(ServerConn {
                url: base,
                api: Box::new(client),
                token: None,
                plain_http,
            })
        }
    }
}

fn print_plan(plan: &OnboardPlan, server: &str) {
    println!("フォルダ: {}", plan.path);
    println!(
        "サーバー: {server}（{}）",
        if plan.owner.is_empty() {
            "未確認"
        } else {
            &plan.owner
        }
    );
    println!("リポジトリ名: {}", plan.repo_name);
    println!(
        "この場所で始める: {}",
        if plan.in_place { "はい" } else { "いいえ" }
    );
    println!(
        "送るファイル: {} 件・{} バイト（うち LFS {} 件・{} バイト）",
        plan.files, plan.bytes, plan.lfs_files, plan.lfs_bytes
    );
    println!("フォルダに書くもの:");
    for item in &plan.writes {
        println!("  - {item}");
    }
    let mut stops = plan.stop_reasons.clone();
    stops.extend(
        plan.integrity
            .findings
            .iter()
            .filter(|item| item.severity == "block")
            .map(|item| format!("{}: {}（{}）", item.code, item.path, item.detail)),
    );
    if let Some(repo) = &plan.name_taken {
        stops.push(format!(
            "サーバーに同じ名前のリポジトリ「{}」があります{}",
            repo.name,
            plan.alternative_name
                .as_deref()
                .map(|name| format!("（空いている名前の例: {name}）"))
                .unwrap_or_default()
        ));
    }
    if !stops.is_empty() {
        println!("止める理由:");
        for item in &stops {
            println!("  - {item}");
        }
    }
    if !plan.warnings.is_empty() {
        println!("確認してください（送信は止めません）:");
        for item in &plan.warnings {
            println!("  - {item}");
        }
    }
    if !plan.ignored.is_empty() {
        println!("送らないもの:");
        for item in &plan.ignored {
            println!("  - {} ({})", item.path, item.kind);
        }
    }
    if !plan.leftovers.is_empty() {
        println!("前回の取り込みで残っているもの:");
        for item in &plan.leftovers {
            println!("  - {item}");
        }
    }
    println!(
        "{}",
        if plan.can_run {
            "始められます（app start で実行）。"
        } else {
            "このままでは始められません。"
        }
    );
}

fn print_start(report: &OnboardReport, switch: Option<&str>) {
    println!("{}", report.message);
    println!("状態: {}", report.status);
    if !report.steps.is_empty() {
        println!("手順: {}", report.steps.join(", "));
    }
    if let Some(remote) = &report.remote {
        println!("リモート: {remote}");
    }
    if let Some(plan) = &report.plan {
        if report.status == "done" || report.status == "partial" {
            println!("フォルダに書いたもの:");
            for item in &plan.writes {
                println!("  - {item}");
            }
        }
    }
    for warning in &report.warnings {
        println!("注意: {warning}");
    }
    if !report.leftovers.is_empty() {
        println!("残っているもの（消していません）:");
        for item in &report.leftovers {
            println!("  - {item}");
        }
    }
    if let Some(switch) = switch {
        println!("{switch}");
    }
}

fn print_registry(report: &RegistryReport) {
    println!("{}", report.message);
    println!("設定: {}", report.config_path);
    println!("一覧: {}", report.vcc_root);
    println!("トレイ: {}", report.tray.label);
    println!("{}", report.tray.detail);
    for warning in &report.warnings {
        println!("注意: {warning}");
    }
    if report.projects.is_empty() {
        println!("プロジェクトはありません。");
        return;
    }
    for project in &report.projects {
        let switch = if project.enabled {
            "オン"
        } else if project.switch_enabled {
            "オフ（オンにできます）"
        } else if project.can_disable {
            "記録あり（オフに戻せます）"
        } else {
            "切替不可"
        };
        println!();
        println!("{}  {}", project.name, project.list_label);
        println!("  パス: {}", project.path);
        println!("  出どころ: {}", project.source_label);
        println!("  スイッチ: {switch}");
        println!("  理由: {}", project.switch_reason);
    }
}

fn print_mutation(report: &MutationReport) {
    println!("{}", report.message);
    print_registry(&report.registry);
}

fn read_catalog(root: Option<PathBuf>, manual: Vec<PathBuf>) -> vcc_git_sync::Result<ListReport> {
    let root = root.unwrap_or_else(default_vcc_root);
    list_projects(&ListOptions { root, manual })
}

fn resolve_repo(
    repo: Option<PathBuf>,
    source: Option<PathBuf>,
    destination: Option<PathBuf>,
    json: bool,
) -> vcc_git_sync::Result<PathBuf> {
    match (repo, source) {
        (Some(_), Some(_)) => Err(Error::message(
            "pass either --repo or --sandbox-copy, not both",
        )),
        (None, None) => Err(Error::safety(
            "refusing to run: pass --sandbox-copy <original> or --repo <marked sandbox>",
        )),
        (Some(repo), None) => {
            if destination.is_some() {
                return Err(Error::message(
                    "--destination is only valid together with --sandbox-copy",
                ));
            }
            require_sync_target(&repo)?;
            Ok(repo)
        }
        (None, Some(source)) => {
            let copy = sandbox_copy(&source, destination.as_deref())?;
            if !json {
                println!("sandbox: {}", copy.dest.display());
            }
            Ok(copy.dest)
        }
    }
}

/// The `--remote` URL of a sync subcommand, when it has one.
fn action_remote(action: &SyncAction) -> Option<&str> {
    match action {
        SyncAction::Status { remote, .. }
        | SyncAction::Recover { remote, .. }
        | SyncAction::History { remote, .. }
        | SyncAction::Show { remote, .. }
        | SyncAction::Restore { remote, .. } => remote.as_deref(),
        SyncAction::Pull { remote, .. }
        | SyncAction::Push { remote, .. }
        | SyncAction::Launch { remote, .. }
        | SyncAction::Resume { remote, .. }
        | SyncAction::Diverge { remote }
        | SyncAction::ConflictSave { remote, .. } => Some(remote),
        SyncAction::Lock { action } => match action {
            LockAction::Status { remote }
            | LockAction::Acquire { remote, .. }
            | LockAction::Heartbeat { remote, .. }
            | LockAction::Release { remote, .. }
            | LockAction::Steal { remote, .. } => Some(remote),
        },
        SyncAction::Init
        | SyncAction::Commit { .. }
        | SyncAction::LfsStatus
        | SyncAction::Packages { .. }
        | SyncAction::Resolve
        | SyncAction::Extract { .. } => None,
    }
}

/// The token is answered only for the site (scheme, host, port) of origin
/// and of `--remote`: https, or plain http on the LAN or a VPN, or the one
/// server named by `--allow-plain-http`. A redirect to any other host gets
/// nothing (DESIGN §22). A public plain-http remote is refused here, with
/// the reason, instead of failing later at git's password prompt.
fn apply_token(
    repo: Repo,
    token_env: Option<String>,
    remote: Option<&str>,
    allow_plain_http: Option<String>,
) -> vcc_git_sync::Result<Repo> {
    let Some(name) = token_env else {
        if allow_plain_http.is_some() {
            return Err(Error::message(
                "--allow-plain-http は --token-env と一緒に使ってください",
            ));
        }
        return Ok(repo);
    };
    let plain_http = plain_http_list(
        &AutoSettings::default(),
        allow_plain_http.as_deref(),
        remote,
    )?;
    if let Some(url) = remote {
        if url.starts_with("http://") || url.starts_with("https://") {
            token_transport(url, &plain_http)?;
            warn_unencrypted(url, &plain_http);
        }
    }
    let token = token_from_env(&name)?;
    let repo = repo.with_http_token_allowing(token, &plain_http)?;
    Ok(match remote {
        Some(url) => repo.allow_http_token_for(url),
        None => repo,
    })
}

/// The service the app uses, on this config, for token registration.
fn app_service(options: &RegistryOptions) -> AppService {
    let exe = std::env::current_exe().unwrap_or_default();
    AppService::new(options.clone(), exe)
}

/// A secret (`what`: the connection string or the passphrase) in the
/// environment variable `name`.
fn secret_from_env(name: &str, what: &str) -> vcc_git_sync::Result<String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(Error::safety(
            "--from-env には環境変数の名前（英数字と _）を書いてください",
        ));
    }
    std::env::var(name).map_err(|_| {
        Error::message(format!(
            "{name} が設定されていません。{what}は環境変数か標準入力で渡します（引数では受け取りません）"
        ))
    })
}

/// A secret (`what`) on stdin: one line from a terminal (after `prompt`),
/// otherwise all of it (the parsers ignore the line breaks around it).
fn secret_from_stdin(what: &str, prompt: &str) -> vcc_git_sync::Result<String> {
    use std::io::{IsTerminal, Read};
    let stdin = std::io::stdin();
    let mut text = String::new();
    let read = if stdin.is_terminal() {
        eprintln!("{prompt}");
        stdin.read_line(&mut text).map(|_| ())
    } else {
        stdin.lock().read_to_string(&mut text).map(|_| ())
    };
    read.map_err(|err| Error::message(format!("標準入力を読めません: {err}")))?;
    if text.trim().is_empty() {
        return Err(Error::message(format!(
            "{what}がありません。標準入力に渡すか、--from-env で環境変数の名前を指定してください（引数では受け取りません）",
        )));
    }
    Ok(text)
}

fn print_token_state(state: &TokenState) {
    println!("サーバー: {}", state.server_url);
    println!("ユーザー: {}", state.username);
    println!(
        "トークン: {}",
        if state.registered {
            "この PC の資格情報ストアに登録済み"
        } else {
            "未登録"
        }
    );
    if let Some(problem) = &state.helper_problem {
        println!("資格情報ストア: {problem}");
    }
    let Some(check) = &state.check else {
        return;
    };
    let yes_no = |value: Option<bool>| match value {
        Some(true) => "はい",
        Some(false) => "いいえ",
        None => "不明",
    };
    println!(
        "サーバーに届く: {}",
        if check.reachable {
            "はい"
        } else {
            "いいえ"
        }
    );
    println!("トークンが有効: {}", yes_no(check.token_valid));
    if let Some(login) = &check.login {
        println!("トークンの利用者: {login}");
    }
    println!("リポジトリを読める: {}", yes_no(check.can_read_repository));
    println!("リポジトリに書ける: {}", yes_no(check.can_write_repository));
    println!(
        "リポジトリを作れる: {}",
        yes_no(check.can_create_repository)
    );
    let root = match check.root_url_status {
        RootUrlStatus::Ok => "ok（サーバーの ROOT_URL と一致）".to_string(),
        RootUrlStatus::Mismatch => format!(
            "不一致（サーバーの ROOT_URL: {}）",
            check.server_root_url.as_deref().unwrap_or("?")
        ),
        RootUrlStatus::Unknown => "不明".to_string(),
    };
    println!("ROOT_URL: {root}");
    for problem in &check.problems {
        println!("問題: {problem}");
    }
    for note in &check.notes {
        println!("メモ: {note}");
    }
}

/// The token in the environment variable `name`. It is never an argument.
fn token_from_env(name: &str) -> vcc_git_sync::Result<String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(Error::safety(
            "--token-env must name an environment variable (letters, digits, underscore)",
        ));
    }
    std::env::var(name).map_err(|_| {
        Error::message(format!(
            "{name} is not set; the token is read from the environment, not from an argument"
        ))
    })
}

fn dispatch_sync(repo: &Repo, action: SyncAction, json: bool) -> vcc_git_sync::Result<()> {
    match action {
        SyncAction::Status {
            remote,
            install_id,
            host,
            lock,
        } => {
            let git = repo.status()?;
            emit(json, &git, || print_status(&git, unity_process_line(repo)));
            let engine = open_engine(repo, remote, install_id, host, extras(None, None, lock))?;
            let report = engine.status()?;
            finish_engine(report, json, EngineExit::Status)?;
        }
        SyncAction::Init => {
            return Err(Error::message(
                "init is handled before the repository is opened",
            ));
        }
        SyncAction::Commit {
            message,
            track_packages_content,
        } => {
            let report = repo.commit_all_with(&message, track_packages_content)?;
            if json {
                print_json(&report)?;
            } else if report.created {
                println!(
                    "committed {}",
                    report.head.as_deref().unwrap_or("(unknown)")
                );
            } else {
                println!("nothing to commit");
            }
            for warning in &report.warnings {
                println!("warning: {warning}");
            }
        }
        SyncAction::Pull {
            remote,
            install_id,
            host,
            vrc_get,
            lock,
        } => {
            let engine = open_engine(
                repo,
                Some(remote),
                install_id,
                host,
                extras(vrc_get, None, lock),
            )?;
            let report = engine.pull()?;
            finish_engine(report, json, EngineExit::Sync)?;
        }
        SyncAction::Push {
            remote,
            install_id,
            host,
            vrc_get,
            with_lock,
            lock,
        } => {
            if with_lock {
                let id = identity(repo, install_id, host)?;
                let report = repo.initial_push(&remote, &id)?;
                emit(json, &report, || print_push(&report));
            } else {
                let engine = open_engine(
                    repo,
                    Some(remote),
                    install_id,
                    host,
                    extras(vrc_get, None, lock),
                )?;
                let report = engine.push()?;
                finish_engine(report, json, EngineExit::Sync)?;
            }
        }
        SyncAction::Launch {
            remote,
            install_id,
            host,
            vrc_get,
            unity_exe,
            lock,
        } => {
            let engine = open_engine(
                repo,
                Some(remote),
                install_id,
                host,
                extras(vrc_get, unity_exe, lock),
            )?;
            let report = engine.launch()?;
            finish_engine(report, json, EngineExit::Launch)?;
        }
        SyncAction::Recover {
            choose,
            confirm,
            plan,
            remote,
            install_id,
            host,
            vrc_get,
            lock,
        } => {
            let choice = parse_choice(&choose)?;
            let plan_text = match plan {
                Some(value) => Some(load_plan_text(&value)?),
                None => None,
            };
            let engine = open_engine(repo, remote, install_id, host, extras(vrc_get, None, lock))?;
            let report = engine.recover_with(choice, confirm, plan_text.as_deref())?;
            finish_engine(report, json, EngineExit::Recover)?;
        }
        SyncAction::Resume {
            remote,
            install_id,
            host,
            vrc_get,
            lock,
        } => {
            let engine = open_engine(
                repo,
                Some(remote),
                install_id,
                host,
                extras(vrc_get, None, lock),
            )?;
            let report = engine.resume()?;
            finish_engine(report, json, EngineExit::Sync)?;
        }
        SyncAction::Diverge { remote } => {
            let report = repo.detect_divergence(&remote)?;
            emit(json, &report, || print_diverge(&report));
            if report.ahead > 0 && report.behind > 0 {
                return Err(Error::Diverged {
                    ahead: report.ahead,
                    behind: report.behind,
                });
            }
        }
        SyncAction::LfsStatus => {
            let report = repo.lfs_restore_status()?;
            emit(json, &report, || print_lfs(&report));
            if !report.complete {
                return Err(Error::LfsIncomplete {
                    detail: format!(
                        "checked {}, pointers {}, missing {}, unreadable {}, size {}, oid {}, dirty {}",
                        report.checked,
                        report.pointer_files.len(),
                        report.missing_files.len(),
                        report.unreadable_pointers.len(),
                        report.size_mismatches.len(),
                        report.oid_mismatches.len(),
                        report.dirty_paths.len()
                    ),
                });
            }
        }
        SyncAction::Packages {
            track_packages_content,
        } => {
            let report = classify_packages_with(repo.path(), track_packages_content)?;
            emit(json, &report, || print_packages(&report));
        }
        SyncAction::Resolve => {
            let report = observe_resolve(repo.path())?;
            // The saved "needs restoring" is cleared once every package
            // folder is there, so `sync status` and the app stop asking.
            // A sync running right now holds the lock; its own status will
            // look again, so this is only noted.
            if let Err(err) = vcc_git_sync::engine::record_standalone_resolve(repo.path(), &report)
            {
                eprintln!(
                    "復元の結果を保存できませんでした（次の status で確かめ直します）: {err}"
                );
            }
            emit(json, &report, || print_resolve(&report));
        }
        SyncAction::ConflictSave {
            remote,
            install_id,
            host,
        } => {
            let id = identity(repo, install_id, None)?;
            let host = host.unwrap_or_else(|| id.host.clone());
            let report = repo.save_conflict(&remote, &id.owner, &host)?;
            emit(json, &report, || print_conflict(&report));
        }
        SyncAction::Extract { dest, git_ref } => {
            repo.extract_detached(&dest, &git_ref)?;
            if json {
                print_json(&json!({
                    "dest": dest.display().to_string(),
                    "git_ref": git_ref,
                }))?;
            } else {
                println!("extracted {} at {}", git_ref, dest.display());
            }
        }
        SyncAction::Lock { action } => dispatch_lock(repo, action, json)?,
        SyncAction::History {
            limit,
            skip,
            remote,
            install_id,
            host,
        } => {
            let engine = open_engine(repo, remote, install_id, host, read_only_extras())?;
            let report = engine.history(skip, limit)?;
            emit(json, &report, || print_history(&report));
        }
        SyncAction::Show {
            commit,
            paths,
            remote,
            install_id,
            host,
        } => {
            let engine = open_engine(repo, remote, install_id, host, read_only_extras())?;
            let plan = engine.restore_plan(&commit, &paths)?;
            emit(json, &plan, || print_restore_plan(&plan));
        }
        SyncAction::Restore {
            commit,
            paths,
            confirm,
            expect_head,
            remote,
            install_id,
            host,
            vrc_get,
            lock,
        } => {
            let engine = open_engine(repo, remote, install_id, host, extras(vrc_get, None, lock))?;
            let report = match &expect_head {
                Some(head) => engine.restore_expecting(&commit, &paths, head)?,
                None => engine.restore(&commit, &paths, confirm)?,
            };
            emit(json, &report, || print_restore(&report));
            return restore_exit(&report);
        }
    }
    Ok(())
}

fn dispatch_lock(repo: &Repo, action: LockAction, json: bool) -> vcc_git_sync::Result<()> {
    match action {
        LockAction::Status { remote } => {
            repo_ensure_view(repo, &remote, json)?;
        }
        LockAction::Acquire {
            remote,
            install_id,
            host,
        } => {
            let id = identity(repo, install_id, host)?;
            let handle = repo.acquire_lock(&remote, &id)?;
            emit(json, &handle, || print_handle("acquired", &handle));
        }
        LockAction::Heartbeat {
            remote,
            expect,
            install_id,
            host,
        } => {
            let id = identity(repo, install_id, host)?;
            let expect = expect_oid(repo, &remote, expect)?;
            let handle = repo.heartbeat_lock(&remote, &id, &expect)?;
            emit(json, &handle, || print_handle("heartbeat", &handle));
        }
        LockAction::Release {
            remote,
            expect,
            install_id,
            host,
        } => {
            let id = identity(repo, install_id, host)?;
            let expect = expect_oid(repo, &remote, expect)?;
            repo.release_lock(&remote, &id, &expect)?;
            if json {
                print_json(&json!({"released": true, "oid": expect}))?;
            } else {
                println!("released {expect}");
            }
        }
        LockAction::Steal {
            remote,
            observed,
            install_id,
            host,
        } => {
            let id = identity(repo, install_id, host)?;
            let handle = repo.steal_lock(&remote, &id, &observed)?;
            emit(json, &handle, || print_handle("stole", &handle));
        }
    }
    Ok(())
}

fn repo_ensure_view(repo: &Repo, remote: &str, json: bool) -> vcc_git_sync::Result<()> {
    let view = repo.lock_status(remote)?;
    emit(json, &view, || match &view {
        None => println!("lock: absent"),
        Some(view) => print_view(view),
    });
    Ok(())
}

fn identity(
    repo: &Repo,
    install_id: Option<String>,
    host: Option<String>,
) -> vcc_git_sync::Result<LockIdentity> {
    let owner = remember_install_id(repo, install_id)?;
    let host = host.unwrap_or_else(default_host);
    Ok(LockIdentity::new(owner, host))
}

fn remember_install_id(repo: &Repo, given: Option<String>) -> vcc_git_sync::Result<String> {
    vcc_git_sync::identity::remember_install_id(repo.path(), given)
}

fn expect_oid(repo: &Repo, remote: &str, expect: Option<String>) -> vcc_git_sync::Result<String> {
    if let Some(expect) = expect {
        return Ok(expect);
    }
    repo.remembered_lock_oid(remote)?.ok_or_else(|| {
        Error::message(
            "pass --expect <oid>, or acquire the lock from this sandbox so the oid is remembered",
        )
    })
}

fn default_host() -> String {
    vcc_git_sync::identity::default_host()
}

fn emit<T: Serialize>(json_mode: bool, value: &T, text: impl FnOnce()) {
    if json_mode {
        if let Ok(text) = serde_json::to_string_pretty(value) {
            println!("{text}");
        }
    } else {
        text();
    }
}

fn print_json<T: Serialize>(value: &T) -> vcc_git_sync::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_catalog(report: &ListReport, inspect: bool) {
    println!("{}", report.message);
    println!("root: {}", report.root);
    for attempt in &report.attempts {
        println!(
            "[{}] {} — {}",
            attempt.status, attempt.source, attempt.detail
        );
        if inspect {
            println!("  path: {}", attempt.path);
            if let Some(before) = &attempt.sha256_before {
                println!("  sha256 before: {before}");
            }
            if let Some(after) = &attempt.sha256_after {
                println!("  sha256 after:  {after}");
            }
            if let Some(unchanged) = attempt.unchanged {
                println!("  unchanged: {unchanged}");
            }
            if let Some(mode) = &attempt.journal_mode {
                println!("  journal_mode: {mode}");
            }
            if let Some(warning) = &attempt.log_warning {
                println!("  log: {warning}");
            }
            if !attempt.collections.is_empty() {
                println!("  collections: {}", attempt.collections.join(", "));
            }
        }
    }
    if report.projects.is_empty() {
        println!("projects: (none)");
    }
    for project in &report.projects {
        println!(
            "- {}  normalized={}  type={}  unity={}  origin={}  exists={}  valid={} ({})",
            project.path,
            project.normalized_path,
            project.project_type,
            project.unity_version.as_deref().unwrap_or("-"),
            project.origin,
            project.folder_exists,
            project
                .is_valid
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            project.is_valid_from.as_deref().unwrap_or("-")
        );
    }
    for project in &report.unselected_projects {
        println!(
            "  (not selected) {}  origin={}",
            project.path, project.origin
        );
    }
    for warning in &report.warnings {
        println!("warning: {warning}");
    }
    for rejected in &report.manual_rejected {
        println!("manual rejected: {} ({})", rejected.path, rejected.reason);
    }
}

fn print_sandbox(copy: &SandboxCopy) {
    println!("source: {}", copy.source.display());
    println!("sandbox: {}", copy.dest.display());
    println!("mark: {}", copy.mark_path.display());
    println!("files copied: {}", copy.mark.files_copied);
    println!("excluded root dirs: {}", copy.mark.excluded.join(", "));
    if copy.mark.skipped_symlinks.is_empty() {
        println!("symlinks skipped: 0");
    } else {
        println!("symlinks skipped:");
        for link in &copy.mark.skipped_symlinks {
            println!("  {link}");
        }
    }
    println!("sync commands against the source are refused; use --repo on the sandbox");
}

fn sandbox_json(copy: &SandboxCopy) -> serde_json::Value {
    json!({
        "source": copy.source.display().to_string(),
        "sandbox": copy.dest.display().to_string(),
        "mark": copy.mark_path.display().to_string(),
        "files_copied": copy.mark.files_copied,
        "excluded": copy.mark.excluded,
        "skipped_symlinks": copy.mark.skipped_symlinks,
    })
}

enum EngineExit {
    Status,
    Sync,
    Launch,
    Recover,
}

struct EngineExtras {
    vrc_get: Option<String>,
    unity_exe: Option<PathBuf>,
    engine_lock: bool,
    allow_locked_push: bool,
    stale_after_ms: Option<i64>,
}

/// Lock flags shared by the engine commands.
///
/// The lock is on unless `--no-engine-lock` is passed. `--engine-lock` stays
/// accepted so older commands keep parsing, and it does not turn the lock off.
/// `--allow-locked-push` is ignored while the engine lock is on.
#[derive(clap::Args, Debug, Clone)]
struct LockOpts {
    /// Accepted for compatibility. The lock is already on.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    engine_lock: bool,
    /// Do not acquire, heartbeat, or release the lock. A foreign or unreadable
    /// lock still blocks `main` unless `--allow-locked-push` is set.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    no_engine_lock: bool,
    /// With `--no-engine-lock`, push `main` even if another PC holds the lock.
    /// Prints a warning. Does not delete the lock and does not use `--force`.
    /// Ignored when the engine lock is on.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    allow_locked_push: bool,
    /// Heartbeat age, in milliseconds, after which another owner's lock is only displayed as stale.
    /// `-1` marks every recorded heartbeat stale. It never steals the lock.
    #[arg(long, allow_hyphen_values = true)]
    stale_after_ms: Option<i64>,
}

impl LockOpts {
    fn enabled(&self) -> bool {
        // `--engine-lock` is parsed so older commands still run. Only
        // `--no-engine-lock` turns the lock off, including when both are set.
        let _compat = self.engine_lock;
        !self.no_engine_lock
    }
}

fn extras(vrc_get: Option<String>, unity_exe: Option<PathBuf>, lock: LockOpts) -> EngineExtras {
    EngineExtras {
        vrc_get,
        unity_exe,
        engine_lock: lock.enabled(),
        allow_locked_push: lock.allow_locked_push,
        stale_after_ms: lock.stale_after_ms,
    }
}

fn open_engine(
    repo: &Repo,
    remote: Option<String>,
    install_id: Option<String>,
    host: Option<String>,
    extra: EngineExtras,
) -> vcc_git_sync::Result<Engine> {
    let remote = match remote {
        Some(remote) => remote,
        None => existing_origin(repo).unwrap_or_else(|| "local".to_string()),
    };
    let id = identity(repo, install_id, host)?;
    let mut options = EngineOptions::new(remote, id.owner, id.host)
        .engine_lock(extra.engine_lock)
        .allow_locked_push(extra.allow_locked_push);
    if let Some(ms) = extra.stale_after_ms {
        options = options.stale_after_ms(ms);
    }
    if let Some(program) = extra.vrc_get {
        options = options.vrc_get(program);
    }
    if let Some(exe) = extra.unity_exe {
        options = options.unity_exe(exe);
    }
    if let Ok(monitor) = UnityMonitor::new(Arc::new(UnityDetector::system()), repo.path()) {
        options = options.unity_monitor(Arc::new(monitor));
    }
    // The clone keeps a --token-env token; reopening by path would drop it.
    Engine::open_repo(repo.clone(), options)
}

fn existing_origin(repo: &Repo) -> Option<String> {
    let output = OsCommand::new("git")
        .current_dir(repo.path())
        .args(["remote", "get-url", "origin"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn parse_choice(text: &str) -> vcc_git_sync::Result<RecoverChoice> {
    match text {
        "preview" => Ok(RecoverChoice::Preview),
        "remote" => Ok(RecoverChoice::Remote),
        "local" => Ok(RecoverChoice::Local),
        "later" => Ok(RecoverChoice::Later),
        "retry" => Ok(RecoverChoice::Retry),
        "record" => Ok(RecoverChoice::Record),
        "per-file" => Ok(RecoverChoice::PerFile),
        _ => Err(Error::message(
            "--choose must be preview, remote, local, later, retry, record, or per-file",
        )),
    }
}

fn load_plan_text(value: &str) -> vcc_git_sync::Result<String> {
    let trimmed = value.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(value.to_string());
    }
    let path = Path::new(value);
    if path.is_file() {
        return fs::read_to_string(path).map_err(|err| Error::io(path, err));
    }
    Err(Error::message(format!(
        "プランが見つからない。JSON か、その JSON ファイルのパスを渡す: {value}"
    )))
}

fn finish_engine(report: EngineReport, json: bool, mode: EngineExit) -> vcc_git_sync::Result<()> {
    emit(json, &report, || print_engine(&report));
    match engine_exit_code(&report, mode) {
        0 => Ok(()),
        2 => Err(Error::Incomplete(
            "送信は成功した。復元(resolve)は未完了。".to_string(),
        )),
        _ => Err(Error::message(format!("phase {}", report.phase))),
    }
}

fn engine_exit_code(report: &EngineReport, mode: EngineExit) -> u8 {
    if report.phase == "sent-resolve-incomplete"
        && matches!(mode, EngineExit::Sync | EngineExit::Recover)
    {
        return 2;
    }
    let failed = match mode {
        EngineExit::Status => false,
        EngineExit::Launch => !report.ready_to_launch,
        EngineExit::Recover => matches!(
            report.phase.as_str(),
            "pending-push"
                | "offline"
                | "resolve-failed"
                | "lfs-incomplete"
                | "lock-unknown"
                | "lock-lost"
                | "lock-ref-unsupported"
                | "stale-suspected"
                | "locked"
                | "release-pending"
        ),
        EngineExit::Sync => matches!(
            report.phase.as_str(),
            "pending-push"
                | "offline"
                | "resolve-failed"
                | "lfs-incomplete"
                | "open-unsynced"
                | "lock-unknown"
                | "lock-lost"
                | "lock-ref-unsupported"
                | "stale-suspected"
                | "locked"
                | "release-pending"
        ),
    };
    if failed {
        1
    } else {
        0
    }
}

fn print_engine(report: &EngineReport) {
    println!("operation: {}", report.operation);
    println!(
        "phase: {}  synced: {}  ready_to_launch: {}  unpushed: {}",
        report.phase, report.synced, report.ready_to_launch, report.unpushed
    );
    println!("head: {}", report.head.as_deref().unwrap_or("(none)"));
    println!("origin: {}", report.origin.as_deref().unwrap_or("(none)"));
    println!("ahead: {}  behind: {}", report.ahead, report.behind);
    println!(
        "committed: {}  pushed: {}  git_push_attempted: {}  lfs_pushed: {}",
        report.committed, report.pushed, report.git_push_attempted, report.lfs_pushed
    );
    println!(
        "merged: {}  lfs_fetched: {}  lfs_checked_out: {}",
        report.merged, report.lfs_fetched, report.lfs_checked_out
    );
    println!(
        "resolve: {}  lfs: {}  integrity_blocking: {}",
        report.resolve_state, report.lfs_state, report.integrity_blocking
    );
    if let Some(branch) = &report.conflict_branch {
        println!("conflict: {branch}  pushed: {}", report.conflict_pushed);
    }
    if !report.lock_state.is_empty() {
        println!(
            "lock_state: {}  lock_oid: {}",
            report.lock_state,
            if report.lock_oid.is_empty() {
                "(none)"
            } else {
                report.lock_oid.as_str()
            }
        );
    }
    if report.release_pending {
        println!("release_pending: true");
    }
    if report.steps.is_empty() {
        println!("steps: (none)");
    } else {
        println!("steps: {}", report.steps.join(", "));
    }
    for message in &report.messages {
        println!("message: {message}");
    }
    if !report.preview.is_empty() {
        println!("preview:");
        println!("{}", report.preview);
    }
    for file in &report.files {
        println!(
            "file: {}  conflict: {}  local: {}  remote: {}",
            file.path,
            file.conflict,
            brief_change(&file.local),
            brief_change(&file.remote)
        );
    }
}

fn brief_change(change: &Option<vcc_git_sync::engine::PathChange>) -> String {
    match change {
        None => "(none)".to_string(),
        Some(change) => {
            let host = if change.host.is_empty() {
                "(host)"
            } else {
                change.host.as_str()
            };
            let size = change
                .size
                .map(|value| value.to_string())
                .unwrap_or_else(|| "(none)".to_string());
            format!(
                "{host} {} {} {} lfs:{} size:{size}",
                change.kind, change.commit, change.committed_at, change.lfs
            )
        }
    }
}

/// Engine options for the commands that only read (`history`, `show`).
fn read_only_extras() -> EngineExtras {
    EngineExtras {
        vrc_get: None,
        unity_exe: None,
        engine_lock: true,
        allow_locked_push: false,
        stale_after_ms: None,
    }
}

fn print_history(report: &HistoryReport) {
    if report.entries.is_empty() {
        println!("履歴はありません。");
    }
    for entry in &report.entries {
        let host = if entry.host.is_empty() {
            "(不明)"
        } else {
            entry.host.as_str()
        };
        let mut marks = Vec::new();
        if entry.current {
            marks.push("いまの状態".to_string());
        }
        if !entry.sent {
            marks.push("未送信".to_string());
        }
        if let Some(from) = &entry.restored_from {
            marks.push(format!("{} に戻した", &from[..from.len().min(7)]));
        } else if entry.kind == "recover" {
            marks.push("競合の解決".to_string());
        }
        let marks = if marks.is_empty() {
            String::new()
        } else {
            format!("  [{}]", marks.join("・"))
        };
        println!(
            "{}  {}  {}  追加 {} / 変更 {} / 削除 {}{marks}",
            entry.short_id, entry.time, host, entry.added, entry.modified, entry.deleted
        );
        let mut files: Vec<String> = entry
            .files
            .iter()
            .map(|file| format!("{} {}", file.kind, file.path))
            .collect();
        if entry.more_files > 0 {
            files.push(format!("ほか {} 件", entry.more_files));
        }
        if !files.is_empty() {
            println!("    {}", files.join(", "));
        }
    }
    if let Some(next) = report.next_skip {
        println!("続き: --skip {next}");
    }
    for message in &report.messages {
        println!("message: {message}");
    }
}

fn print_restore_plan(plan: &RestorePlan) {
    let target = &plan.target;
    let host = if target.host.is_empty() {
        "(不明)"
    } else {
        target.host.as_str()
    };
    println!(
        "戻す先: {}  {}  {}  {}",
        target.short_id, target.time, host, target.message
    );
    if plan.whole {
        println!("範囲: プロジェクト全体");
    } else {
        println!("範囲: {}", plan.paths.join(", "));
        println!(
            "（.meta とフォルダの中身を含めて {} 件）",
            plan.selected.len()
        );
    }
    println!(
        "いまと比べて: 増える {} 件、減る {} 件、変わる {} 件",
        plan.appear, plan.disappear, plan.change
    );
    if let Some(head) = &plan.head {
        println!("比べたいまの状態: {head}（--expect-head に渡せます）");
    }
    const SHOWN: usize = 40;
    for item in plan.changes.iter().take(SHOWN) {
        println!("  {}: {}", item.change, item.path);
    }
    if plan.changes.len() > SHOWN {
        println!("  ほか {} 件（--json で全件）", plan.changes.len() - SHOWN);
    }
    for note in &plan.notes {
        println!("note: {note}");
    }
    for reason in &plan.blocking {
        println!("戻せません: {reason}");
    }
}

fn print_restore(report: &RestoreReport) {
    print_restore_plan(&report.plan);
    match report.outcome.as_str() {
        "preview" => {
            if report.plan.blocking.is_empty() {
                println!(
                    "確認するまで何も変えません。戻すには --confirm を付けて、もう一度実行します。"
                );
            }
        }
        "nothing" => println!("結果: 選んだ時点と同じなので、何も変えませんでした。"),
        "refused" => println!("結果: 戻していません。"),
        _ => {
            println!(
                "結果: 戻しました。新しい記録 {}",
                report.commit.as_deref().unwrap_or("(none)")
            );
            if let Some(before) = &report.before {
                println!("元に戻すには: sync restore {before} --confirm");
            }
        }
    }
    if report.outcome != "preview" {
        print_engine(&report.report);
    }
}

/// 0 when it went as asked (or only previewed a possible restore), 1 when
/// nothing was restored or the restore is not sent yet, 2 when it was sent
/// and only the VPM restore is incomplete.
fn restore_exit(report: &RestoreReport) -> vcc_git_sync::Result<()> {
    match report.outcome.as_str() {
        "preview" if !report.plan.blocking.is_empty() => Err(Error::message(format!(
            "戻せません: {}",
            report.plan.blocking.join(" / ")
        ))),
        "preview" | "nothing" => Ok(()),
        "refused" => Err(Error::message(format!(
            "戻していません（phase {}）",
            report.report.phase
        ))),
        _ => match engine_exit_code(&report.report, EngineExit::Sync) {
            0 => Ok(()),
            2 => Err(Error::Incomplete(
                "戻して送信した。復元(resolve)は未完了。".to_string(),
            )),
            _ => Err(Error::message(format!(
                "戻したが、まだ終わっていない（phase {}）",
                report.report.phase
            ))),
        },
    }
}

/// What the process listing says right now, for `status` (text output only).
fn unity_process_line(repo: &Repo) -> &'static str {
    match UnityMonitor::new(Arc::new(UnityDetector::system()), repo.path()) {
        Ok(monitor) => match monitor.view(Freshness::Fresh) {
            ProcessView::Running => "running",
            ProcessView::NotRunning { .. } => "not found",
            ProcessView::Unavailable => "unknown",
        },
        Err(_) => "unknown",
    }
}

fn print_status(report: &StatusReport, process: &str) {
    println!(
        "branch: {}",
        report.branch.as_deref().unwrap_or("(detached or unborn)")
    );
    println!("head: {}", report.head.as_deref().unwrap_or("(none)"));
    println!("worktree: {}", if report.dirty { "dirty" } else { "clean" });
    println!(
        "unity: {}",
        if report.unity_open {
            "open (Temp/UnityLockfile)"
        } else {
            "closed"
        }
    );
    println!("unity process: {process}");
    if let Some(op) = &report.operation_in_progress {
        println!("git operation in progress: {op}");
    }
    match (report.ahead, report.behind) {
        (Some(ahead), Some(behind)) => println!("ahead: {ahead}  behind: {behind}"),
        _ => println!("ahead/behind: origin/main is not fetched yet"),
    }
}

fn print_push(report: &InitialPushReport) {
    println!("{}", report.detail);
    println!("head: {}", report.head);
    println!("released: {}", report.released);
    match &report.lock_oid {
        Some(oid) if report.released => println!("released lock oid: {oid}"),
        Some(oid) => println!("lock oid: {oid}"),
        None => println!("lock oid: (none)"),
    }
}

fn print_lfs(report: &LfsRestoreReport) {
    println!(
        "lfs complete: {}  applicable: {}  fsck: {}  checked: {}",
        report.complete, report.applicable, report.fsck_ok, report.checked
    );
    println!("{}", report.detail);
    for path in &report.pointer_files {
        println!("pointer: {path}");
    }
    for path in &report.missing_files {
        println!("missing: {path}");
    }
    for item in &report.size_mismatches {
        println!(
            "size mismatch: {} expected {} actual {}",
            item.path, item.expected, item.actual
        );
    }
    for path in &report.unreadable_pointers {
        println!("unreadable pointer: {path}");
    }
    for item in &report.oid_mismatches {
        println!(
            "oid mismatch: {} expected {} actual {}",
            item.path, item.expected, item.actual
        );
    }
    for path in &report.dirty_paths {
        println!("dirty: {path}");
    }
    if report.size_check_only {
        println!("note: there was no LFS file to hash");
    } else {
        println!("note: worktree bytes were hashed and compared with the LFS oid");
    }
}

fn print_packages(report: &PackageReport) {
    println!(
        "packages: {}  fetchability_verified: {}  track_contents: {}  vrc-get: {}",
        report.packages.len(),
        report.fetchability_verified,
        report.track_contents,
        if report.vrc_get_available {
            "found"
        } else {
            "not on PATH"
        }
    );
    println!("{}", report.detail);
    if !report.ignored_dirs.is_empty() {
        println!("ignored: {}", report.ignored_dirs.join(", "));
    }
    if !report.tracked_dirs.is_empty() {
        println!("tracked: {}", report.tracked_dirs.join(", "));
    }
    for entry in &report.packages {
        println!(
            "- {}  class={}  version={}",
            entry.name,
            entry.class,
            entry.version.as_deref().unwrap_or("-")
        );
        if let Some(warning) = &entry.warning {
            println!("  warning: {warning}");
        }
    }
    for dep in &report.file_dependencies {
        println!("file dependency: {dep}");
    }
}

fn print_resolve(report: &ResolveObservation) {
    println!(
        "resolve exit: {}  project: {}",
        report.exit_code.unwrap_or(-1),
        report.project
    );
    println!(
        "vpm-manifest.json changed: {}  packages-lock.json changed: {}",
        report.vpm_manifest_changed, report.packages_lock_changed
    );
    if !report.output.is_empty() {
        println!("{}", report.output);
    }
}

fn print_diverge(report: &Divergence) {
    if report.remote_missing {
        println!("remote main is absent");
    }
    println!(
        "ahead: {}  behind: {}  head: {}",
        report.ahead, report.behind, report.head
    );
    if report.ahead > 0 && report.behind > 0 {
        println!("diverged: main was not merged or reset. use conflict-save to keep this side");
    }
}

fn print_conflict(report: &ConflictSave) {
    println!("branch: {}", report.branch);
    println!("head: {}", report.head);
    println!("committed before branching: {}", report.committed);
    if report.pushed {
        println!("pushed: yes");
    } else {
        println!(
            "pushed: no ({})",
            report.push_error.as_deref().unwrap_or("not attempted")
        );
    }
}

#[cfg(windows)]
fn enable_utf8_stdio() {
    const CP_UTF8: u32 = 65001;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleOutputCP(code_page: u32) -> i32;
        fn SetConsoleCP(code_page: u32) -> i32;
    }
    // PowerShell 5.1 decodes a console program with the active output code page.
    // 65001 is UTF-8. Success text is written to stdout, not stderr.
    unsafe {
        SetConsoleOutputCP(CP_UTF8);
        SetConsoleCP(CP_UTF8);
    }
}

#[cfg(not(windows))]
fn enable_utf8_stdio() {}

fn print_handle(verb: &str, handle: &LockHandle) {
    println!("{verb}: {}", handle.oid);
    println!(
        "owner: {}  host: {}  heartbeat: {}",
        handle.body.owner, handle.body.host, handle.body.heartbeat_at
    );
}

fn print_view(view: &LockView) {
    println!("lock: {}", view.oid);
    println!("stale_suspected: {}", view.stale_suspected);
    match &view.body {
        Some(body) => println!(
            "owner: {}  host: {}  heartbeat: {}",
            body.owner, body.host, body.heartbeat_at
        ),
        None => println!("message: {}", view.raw_message),
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    fn stale(args: &[&str]) -> i64 {
        let cli = Cli::try_parse_from(args).unwrap_or_else(|err| panic!("{err}"));
        match cli.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Status { lock, .. } => lock.stale_after_ms.expect("stale"),
                other => panic!("unexpected action {other:?}"),
            },
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn negative_stale_after_parses_with_a_space_and_with_equals() {
        let base = ["vcc-git-sync", "sync", "--repo", "sandbox", "status"];
        assert_eq!(
            stale(&[
                base[0],
                base[1],
                base[2],
                base[3],
                base[4],
                "--stale-after-ms",
                "-1"
            ]),
            -1
        );
        assert_eq!(
            stale(&[
                base[0],
                base[1],
                base[2],
                base[3],
                base[4],
                "--stale-after-ms=-1"
            ]),
            -1
        );
    }

    #[test]
    fn engine_lock_is_on_unless_no_engine_lock_is_set() {
        let on = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "push",
            "--remote",
            "file:///tmp/remote.git",
        ])
        .unwrap();
        let off = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "push",
            "--remote",
            "file:///tmp/remote.git",
            "--no-engine-lock",
            "--engine-lock",
        ])
        .unwrap();
        match on.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Push { lock, .. } => assert!(lock.enabled()),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        match off.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Push { lock, .. } => assert!(!lock.enabled()),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn per_file_recover_accepts_inline_json_and_the_equals_form() {
        let inline = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "recover",
            "--choose",
            "per-file",
            "--plan",
            "{\"choices\":[{\"path\":\"shared.txt\",\"take\":\"local\"}]}",
            "--confirm",
        ])
        .unwrap();
        let equals = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "recover",
            "--choose=per-file",
            "--plan={\"choices\":[]}",
        ])
        .unwrap();
        match inline.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Recover {
                    choose,
                    confirm,
                    plan,
                    ..
                } => {
                    assert_eq!(choose, "per-file");
                    assert!(confirm);
                    assert!(plan.as_deref().unwrap().contains("shared.txt"));
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        match equals.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Recover {
                    choose,
                    confirm,
                    plan,
                    ..
                } => {
                    assert_eq!(choose, "per-file");
                    assert!(!confirm);
                    assert!(plan.as_deref().unwrap().starts_with('{'));
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn json_is_accepted_before_or_after_the_subcommand() {
        let before = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "--json",
            "recover",
            "--choose",
            "preview",
        ])
        .unwrap();
        let after = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "recover",
            "--json",
            "--choose",
            "preview",
        ])
        .unwrap();
        for parsed in [before, after] {
            match parsed.command {
                Command::Sync { json, action, .. } => {
                    assert!(json);
                    assert!(matches!(action.as_ref(), SyncAction::Recover { .. }));
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn restore_takes_a_commit_paths_and_an_explicit_confirm() {
        let parsed = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "restore",
            "0123abc",
            "--path",
            "Assets/A.prefab",
            "--path",
            "Assets/B",
            "--json",
        ])
        .unwrap();
        match parsed.command {
            Command::Sync { json, action, .. } => {
                assert!(json);
                match *action {
                    SyncAction::Restore {
                        commit,
                        paths,
                        confirm,
                        lock,
                        ..
                    } => {
                        assert_eq!(commit, "0123abc");
                        assert_eq!(paths, vec!["Assets/A.prefab", "Assets/B"]);
                        assert!(!confirm, "a restore without --confirm only previews");
                        assert!(lock.enabled());
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        let head = "0123456789abcdef0123456789abcdef01234567";
        let expecting = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "restore",
            "0123abc",
            "--confirm",
            "--expect-head",
            head,
        ])
        .unwrap();
        match expecting.command {
            Command::Sync { action, .. } => match *action {
                SyncAction::Restore {
                    confirm,
                    expect_head,
                    ..
                } => {
                    assert!(confirm);
                    assert_eq!(expect_head.as_deref(), Some(head));
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        // --expect-head is for a confirmed restore only.
        assert!(Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "restore",
            "0123abc",
            "--expect-head",
            head,
        ])
        .is_err());
        let history = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "history",
            "--skip",
            "20",
        ])
        .unwrap();
        match history.command {
            Command::Sync { action, .. } => match *action {
                SyncAction::History { limit, skip, .. } => {
                    assert_eq!((limit, skip), (HISTORY_DEFAULT_LIMIT, 20));
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["vcc-git-sync", "sync", "--repo", "x", "show"]).is_err());
    }

    #[test]
    fn allow_locked_push_is_explicit_and_does_not_turn_the_lock_off_by_itself() {
        let parsed = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "push",
            "--remote",
            "file:///tmp/remote.git",
            "--no-engine-lock",
            "--allow-locked-push",
        ])
        .unwrap();
        let locked = Cli::try_parse_from([
            "vcc-git-sync",
            "sync",
            "--repo",
            "sandbox",
            "push",
            "--remote",
            "file:///tmp/remote.git",
            "--allow-locked-push",
        ])
        .unwrap();
        match parsed.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Push { lock, .. } => {
                    assert!(!lock.enabled());
                    assert!(lock.allow_locked_push);
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        match locked.command {
            Command::Sync { action, .. } => match action.as_ref() {
                SyncAction::Push { lock, .. } => {
                    assert!(lock.enabled());
                    assert!(lock.allow_locked_push);
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn app_json_is_accepted_before_or_after_list() {
        let before = Cli::try_parse_from(["vcc-git-sync", "app", "--json", "list"]).unwrap();
        let before_flags = Cli::try_parse_from([
            "vcc-git-sync",
            "app",
            "--config",
            "cfg.toml",
            "--root",
            "vcc",
            "enable",
            "--path",
            "sandbox",
            "--json",
        ])
        .unwrap();
        let after_flags = Cli::try_parse_from([
            "vcc-git-sync",
            "app",
            "add",
            "--path",
            "sandbox",
            "--config",
            "cfg.toml",
            "--root",
            "vcc",
            "--json",
        ])
        .unwrap();
        match before.command {
            Command::App { json, action, .. } => {
                assert!(json);
                assert!(matches!(action, AppAction::List));
            }
            other => panic!("{other:?}"),
        }
        match before_flags.command {
            Command::App {
                json,
                config,
                root,
                action,
            } => {
                assert!(json);
                assert_eq!(config.unwrap(), PathBuf::from("cfg.toml"));
                assert_eq!(root.unwrap(), PathBuf::from("vcc"));
                assert!(matches!(action, AppAction::Enable { .. }));
            }
            other => panic!("{other:?}"),
        }
        match after_flags.command {
            Command::App {
                json,
                config,
                root,
                action,
            } => {
                assert!(json);
                assert_eq!(config.unwrap(), PathBuf::from("cfg.toml"));
                assert_eq!(root.unwrap(), PathBuf::from("vcc"));
                assert!(matches!(action, AppAction::Add { .. }));
            }
            other => panic!("{other:?}"),
        }
    }
}
