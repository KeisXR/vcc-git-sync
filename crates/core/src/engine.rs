// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sync engine.
//!
//! One project runs one operation at a time. `.git/vcc-git-sync/engine.lock`
//! is an OS file lock shared with a future resident app. `main` is pushed
//! only as `git push origin main:refs/heads/main`.
//!
//! The ref `refs/vcc-git-sync/lock` is used unless [`EngineOptions::engine_lock`]
//! is turned off. The CLI default is on. `--no-engine-lock` does not acquire,
//! heartbeat, or release the lock. It still refuses to push `main` when another
//! PC holds the lock, or when the lock cannot be read. `--allow-locked-push`
//! is the only bypass, and only while the engine lock is off. It warns and
//! still uses a non-force push. When the engine lock is on, a push acquires or
//! heartbeats the lock, checks the oid with `ls-remote` immediately before
//! sending `main`, and does not send `main` if the lock is someone else's,
//! stale, lost, unreadable, or rejected by the server. The displayed lock is
//! read again after a release. A missing ref is `free`, not the previous owner.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Barrier};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::git_ops::{
    heartbeat_is_stale, host_ok, unity_lockfile_present, IndexEdit, LockIdentity, LockView, Repo,
    LOST_LOCK_RACE,
};
use crate::integrity;
use crate::packages::{classify_packages, observe_resolve_with, ResolveObservation};
use crate::sandbox::require_sync_target;
use crate::snapshot::sha256_file;
use crate::timefmt::{format_unix_seconds, now_rfc3339, stamp_for_path};
use crate::unity::UnityMonitor;

const DISK_MARGIN: u64 = 2 * 1024 * 1024 * 1024;

/// How long a detached Unity launch watches for an immediate failure.
const UNITY_EARLY_EXIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Said once per report when this PC's lock could not be released yet.
const RELEASE_PENDING_TEXT: &str =
    "ロックの解放は未完了です。サーバーにつながったときにやり直します。";

/// The lock held for a Unity session was taken by another PC (or removed)
/// before this PC's work went out.
const SESSION_LOST_TEXT: &str =
    "Unity を開いている間に、ロックがほかのPCに移りました（または外されました）。このPCの変更は送らずに残してあります。相手のPCの変更を確かめてから、再開を選んでください。";

/// A launch refused while a lost session lock waits for the user.
const LAUNCH_LOCK_LOST_TEXT: &str =
    "前回 Unity を開いている間にロックを失ったままです。このPCの変更は送らずに残してあります。相手のPCの変更を確かめて「再開」を選んでから、起動してください。";

pub use crate::git_ops::UnityProbe;

mod automerge;
mod session;
pub use automerge::{PeerConflict, PeerConflictScan};
pub use session::SessionLock;

mod names;
pub use names::{
    NameCandidate, NameChoice, NameGroup, NameMetaCandidate, NameMetaPlan, NameRename,
    NameRepairPlan, NameRepairReport, NAME_REPAIR_MOVED_TEXT,
};

mod restore;
pub use restore::{
    HistoryEntry, HistoryFile, HistoryReport, RestoreChange, RestorePlan, RestoreReport,
    HISTORY_DEFAULT_LIMIT, HISTORY_MAX_LIMIT, RESTORE_HEAD_MOVED_TEXT, RESTORE_SERVER_MOVED_TEXT,
};

#[derive(Clone)]
pub struct EngineOptions {
    pub remote: String,
    pub install_id: String,
    pub host: String,
    pub vrc_get: Option<String>,
    pub unity_exe: Option<PathBuf>,
    pub unity_probe: Option<UnityProbe>,
    pub unity_monitor: Option<Arc<UnityMonitor>>,
    pub disk_margin_bytes: u64,
    pub large_file_bytes: u64,
    /// When set, push/pull use `refs/vcc-git-sync/lock`. Default is on.
    pub engine_lock: bool,
    /// Heartbeat age after which another owner's lock is `StaleSuspected`.
    /// The engine still does not steal. A negative value treats every
    /// recorded heartbeat as stale.
    pub stale_after_ms: i64,
    /// Push `main` even though another PC holds the lock, or the lock cannot
    /// be read. Ignored while [`Self::engine_lock`] is on. The push stays
    /// non-force and does not delete the lock.
    pub allow_locked_push: bool,
    /// Return once the editor is running instead of waiting for it to exit.
    /// The resident app sets this: a real editor runs until it is closed,
    /// and the engine lock must not be held for that long. The CLI keeps
    /// waiting for the launcher, as before.
    pub detach_unity: bool,
    /// After a divergence has been saved to a conflict branch on the server,
    /// merge the two sides when they changed different files and every
    /// safety rule of DESIGN §6.4 holds (2026-12-04). Default is on. Only
    /// while the engine lock is on and Unity is closed.
    pub auto_merge: bool,
    /// Optional real-time progress sink/context for sync operations.
    pub progress: Option<crate::progress::ProgressContext>,
}

impl EngineOptions {
    pub fn new(
        remote: impl Into<String>,
        install_id: impl Into<String>,
        host: impl Into<String>,
    ) -> Self {
        Self {
            remote: remote.into(),
            install_id: install_id.into(),
            host: host.into(),
            vrc_get: None,
            unity_exe: None,
            unity_probe: None,
            unity_monitor: None,
            disk_margin_bytes: DISK_MARGIN,
            large_file_bytes: integrity::default_large_file_bytes(),
            engine_lock: true,
            stale_after_ms: 30 * 60 * 1000,
            allow_locked_push: false,
            detach_unity: false,
            auto_merge: true,
            progress: None,
        }
    }

    pub fn vrc_get(mut self, program: impl Into<String>) -> Self {
        self.vrc_get = Some(program.into());
        self
    }

    pub fn unity_exe(mut self, path: impl Into<PathBuf>) -> Self {
        self.unity_exe = Some(path.into());
        self
    }

    pub fn unity_probe(mut self, probe: UnityProbe) -> Self {
        self.unity_probe = Some(probe);
        self
    }

    /// Process detection for this project. Also installs the probe the
    /// engine and the repo gate call, so lockfile-or-process is one rule.
    pub fn unity_monitor(mut self, monitor: Arc<UnityMonitor>) -> Self {
        self.unity_probe = Some(monitor.probe());
        self.unity_monitor = Some(monitor);
        self
    }

    pub fn disk_margin_bytes(mut self, bytes: u64) -> Self {
        self.disk_margin_bytes = bytes;
        self
    }

    pub fn large_file_bytes(mut self, bytes: u64) -> Self {
        self.large_file_bytes = bytes;
        self
    }

    pub fn engine_lock(mut self, on: bool) -> Self {
        self.engine_lock = on;
        self
    }

    pub fn stale_after_ms(mut self, ms: i64) -> Self {
        self.stale_after_ms = ms;
        self
    }

    pub fn allow_locked_push(mut self, on: bool) -> Self {
        self.allow_locked_push = on;
        self
    }

    pub fn detach_unity(mut self, on: bool) -> Self {
        self.detach_unity = on;
        self
    }

    pub fn auto_merge(mut self, on: bool) -> Self {
        self.auto_merge = on;
        self
    }

    pub fn progress(mut self, progress: Option<crate::progress::ProgressContext>) -> Self {
        self.progress = progress;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverChoice {
    Preview,
    Remote,
    Local,
    Later,
    Retry,
    Record,
    /// Pick `local` or `remote` per path. The plan is a separate argument.
    PerFile,
}

/// One path in a paused conflict. `conflict` is true only when both sides
/// differ. A one-sided add, edit, or delete is `conflict: false`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConflictPath {
    pub path: String,
    pub conflict: bool,
    pub local: Option<PathChange>,
    pub remote: Option<PathChange>,
}

/// A change on one PC. `kind` is `追加`, `変更`, or `削除`.
/// `mtime` is the worktree mtime when this side is local and the file is still
/// on disk. A delete, and every remote side, leaves it null.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PathChange {
    pub host: String,
    pub kind: String,
    pub commit: String,
    pub message: String,
    pub committed_at: String,
    pub mtime: Option<String>,
    pub size: Option<u64>,
    pub lfs: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EngineReport {
    pub operation: String,
    pub phase: String,
    pub synced: bool,
    pub ready_to_launch: bool,
    pub head: Option<String>,
    pub origin: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub committed: bool,
    pub pushed: bool,
    pub git_push_attempted: bool,
    pub lfs_pushed: bool,
    pub merged: bool,
    pub lfs_fetched: bool,
    pub lfs_checked_out: bool,
    pub resolve_state: String,
    pub lfs_state: String,
    pub conflict_branch: Option<String>,
    pub conflict_pushed: bool,
    pub steps: Vec<String>,
    pub messages: Vec<String>,
    pub preview: String,
    pub integrity_blocking: bool,
    /// `free`, `mine`, `other`, `stale-suspected`, `lost`, `unknown`, or `unsupported`.
    pub lock_state: String,
    pub lock_oid: String,
    pub release_pending: bool,
    pub release_oid: String,
    /// Set when this engine created the lock only to send, and still owes a release.
    pub lock_temporary: bool,
    /// Commits on this PC that are not on `origin/main`. All local commits when
    /// the remote has no `main` yet.
    pub unpushed: u32,
    /// Per-path view of a paused conflict. Empty for every other phase.
    pub files: Vec<ConflictPath>,
    /// The two sides changed different files and were merged without the
    /// user (DESIGN §6.4, 2026-12-04). The conflict branch was sent first.
    pub auto_merged: bool,
    /// The PC name in another PC's lock (`other` or `stale-suspected`).
    pub lock_owner: Option<String>,
    /// The `heartbeat_at` (UTC, RFC 3339) of another PC's lock.
    pub lock_heartbeat_at: Option<String>,
}

impl EngineReport {
    pub(crate) fn new(operation: &str) -> Self {
        Self {
            operation: operation.to_string(),
            phase: String::new(),
            synced: false,
            ready_to_launch: false,
            head: None,
            origin: None,
            ahead: 0,
            behind: 0,
            committed: false,
            pushed: false,
            git_push_attempted: false,
            lfs_pushed: false,
            merged: false,
            lfs_fetched: false,
            lfs_checked_out: false,
            resolve_state: String::new(),
            lfs_state: String::new(),
            conflict_branch: None,
            conflict_pushed: false,
            steps: Vec::new(),
            messages: Vec::new(),
            preview: String::new(),
            integrity_blocking: false,
            lock_state: String::new(),
            lock_oid: String::new(),
            release_pending: false,
            release_oid: String::new(),
            lock_temporary: false,
            unpushed: 0,
            files: Vec::new(),
            auto_merged: false,
            lock_owner: None,
            lock_heartbeat_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Journal {
    v: u32,
    operation: String,
    step: String,
    started_at: String,
    head: Option<String>,
    origin_main: Option<String>,
    remote: String,
    host: String,
    install_id: String,
    unity_interrupted: bool,
    conflict_branch: Option<String>,
    detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Persisted {
    phase: String,
    conflict_branch: Option<String>,
    conflict_pushed: bool,
    open_unsynced: bool,
    pending_push: bool,
    message: String,
    resolve_state: String,
    lfs_state: String,
    #[serde(default)]
    release_pending: bool,
    #[serde(default)]
    release_oid: String,
    #[serde(default)]
    lock_temporary: bool,
    #[serde(default)]
    lock_state: String,
    #[serde(default)]
    lock_oid: String,
    /// The lock is held for a Unity session (§6.3): pushes keep it, and
    /// only the end of the session releases it.
    #[serde(default)]
    session_lock: bool,
    /// A heartbeat found another PC's lock. Automatic sending stays off
    /// until the user acts (§6.3).
    #[serde(default)]
    session_lock_lost: bool,
    /// The conflict was not auto-merged for a passing reason (Unity open,
    /// the conflict branch not sent yet, the lock busy). Try again later.
    #[serde(default)]
    auto_merge_retry: bool,
    /// Unity closed while the session lock was held, and the lock was handed
    /// to the next push ([`Engine::end_session_lock`]). If that push finds
    /// the lock taken, the session lock was lost (§6.3): recorded as
    /// `session_lock_lost`, not retried like a temporary lock.
    #[serde(default)]
    session_handoff: bool,
}

impl Default for Persisted {
    fn default() -> Self {
        Self {
            phase: "idle".to_string(),
            conflict_branch: None,
            conflict_pushed: false,
            open_unsynced: false,
            pending_push: false,
            message: String::new(),
            resolve_state: String::new(),
            lfs_state: String::new(),
            release_pending: false,
            release_oid: String::new(),
            lock_temporary: false,
            lock_state: String::new(),
            lock_oid: String::new(),
            session_lock: false,
            session_lock_lost: false,
            auto_merge_retry: false,
            session_handoff: false,
        }
    }
}

/// What [`Engine::switch_off_commit`] found. `report.unpushed` is the count.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SwitchOffCheck {
    pub report: EngineReport,
    /// Committer time of `HEAD` when there are unsent commits.
    pub last_commit_at: Option<String>,
    /// Uncommitted changes remain (a paused conflict or `open-unsynced`).
    pub dirty_left: bool,
}

/// A release recorded as pending in `.git/vcc-git-sync/state.json`.
///
/// Reads the file only. Runs no Git command, so the resident app can check a
/// switched-off project without touching it (DESIGN §4.1, T13).
pub fn release_pending_on_disk(project: &Path) -> bool {
    let path = project.join(".git").join("vcc-git-sync").join("state.json");
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<Persisted>(&text)
        .map(|state| state.release_pending && !state.release_oid.is_empty())
        .unwrap_or(false)
}

/// A saved restore result that means "not restored yet".
fn resolve_shortage(state: &str) -> bool {
    matches!(
        state,
        "needed" | "failed" | "missing-vrc-get" | PACKAGES_UNREADABLE
    )
}

/// Record a `sync resolve` run on its own. When vrc-get succeeded and every
/// locked folder is there, a saved "needs restoring" result (and the
/// `resolve-failed` / `sent-resolve-incomplete` phase it left) becomes `ok`,
/// so the next status and the resident app do not keep asking for it.
/// Other saved states (a conflict, a lock, a pending push) stay as they are.
/// Returns whether the saved state changed. `Error::Busy` when a sync holds
/// the engine lock.
pub fn record_standalone_resolve(project: &Path, observed: &ResolveObservation) -> Result<bool> {
    if observed.exit_code != Some(0) {
        return Ok(false);
    }
    let repo = Repo::open(project)?;
    let dir = repo.git_dir().join("vcc-git-sync");
    let path = dir.join("state.json");
    if !path.is_file() {
        return Ok(false);
    }
    let lock_path = dir.join("engine.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| Error::io(&lock_path, err))?;
    let mut lock = fd_lock::RwLock::new(file);
    let guard = lock.try_write().map_err(|_| Error::Busy)?;
    let result = (|| {
        if !missing_locked(repo.path())?.is_empty() {
            return Ok(false);
        }
        let text = fs::read_to_string(&path).map_err(|err| Error::io(&path, err))?;
        let Ok(mut state) = serde_json::from_str::<Persisted>(&text) else {
            return Ok(false);
        };
        if !resolve_shortage(&state.resolve_state) {
            return Ok(false);
        }
        state.resolve_state = "ok".to_string();
        if matches!(
            state.phase.as_str(),
            "resolve-failed" | "sent-resolve-incomplete"
        ) {
            state.phase.clear();
            state.message.clear();
        }
        write_json(&path, &state)?;
        Ok(true)
    })();
    drop(guard);
    result
}

/// In-process queue. A second request of a kind that is already running or
/// waiting is dropped. Cross-process exclusion is `engine.lock`.
#[derive(Debug, Default)]
pub struct OperationQueue {
    running: Option<String>,
    pending: Vec<String>,
}

impl OperationQueue {
    pub fn push(&mut self, op: &str) {
        if self.running.as_deref() == Some(op) || self.pending.iter().any(|item| item == op) {
            return;
        }
        self.pending.push(op.to_string());
    }

    pub fn start_next(&mut self) -> Option<String> {
        let next = if self.pending.is_empty() {
            None
        } else {
            Some(self.pending.remove(0))
        };
        self.running = next.clone();
        next
    }

    pub fn finish(&mut self) {
        self.running = None;
    }

    pub fn pending(&self) -> &[String] {
        &self.pending
    }
}

pub struct Engine {
    repo: Repo,
    options: EngineOptions,
}

impl Engine {
    pub fn open(path: &Path, options: EngineOptions) -> Result<Self> {
        Self::open_repo(Repo::open(path)?, options)
    }

    /// Keeps the repository's settings, such as a CLI token from
    /// [`Repo::with_http_token`], which [`Self::open`] would not have.
    pub fn open_repo(repo: Repo, options: EngineOptions) -> Result<Self> {
        require_sync_target(repo.path())?;
        if !host_ok(&options.host) {
            return Err(Error::message(
                "host name is empty or contains whitespace or a slash",
            ));
        }
        if options.remote.is_empty() || options.remote.starts_with('-') {
            return Err(Error::safety("refusing an empty remote"));
        }
        Ok(Self {
            repo: repo
                .with_unity_gate(options.unity_probe.clone())
                .with_progress(options.progress.clone()),
            options,
        })
    }

    pub fn with_progress(&self, progress: Option<crate::progress::ProgressContext>) -> Self {
        Self {
            repo: self.repo.clone().with_progress(progress.clone()),
            options: self.options.clone().progress(progress),
        }
    }

    pub(crate) fn progress_ctx(&self) -> Option<&crate::progress::ProgressContext> {
        self.options.progress.as_ref()
    }

    pub(super) fn with_progress_step(&self, lo: u8, hi: u8) -> Self {
        let next = self.options.progress.as_ref().map(|ctx| ctx.step(lo, hi));
        self.with_progress(next)
    }

    pub(super) fn repo_for_step(&self, lo: u8, hi: u8) -> Repo {
        match &self.options.progress {
            Some(ctx) => self.repo.clone().with_progress(Some(ctx.step(lo, hi))),
            None => self.repo.clone(),
        }
    }

    pub(super) fn emit_step(&self, stage: &str, message: &str, pct: u8) {
        if let Some(ctx) = &self.options.progress {
            ctx.emit_stage(stage, message, 0, None, None, None, Some(pct));
        }
    }

    pub(crate) fn is_error_phase(phase: &str) -> bool {
        matches!(
            phase,
            "offline"
                | "resolve-failed"
                | "lfs-incomplete"
                | "pending-push"
                | "open-unsynced"
                | "paused-conflict"
                | "locked"
                | "stale-suspected"
                | "lock-lost"
                | "lock-unknown"
                | "lock-ref-unsupported"
        )
    }

    pub(crate) fn finish_engine_guard(
        guard: &mut crate::progress::OperationGuard,
        res: Result<EngineReport>,
        ok_msg: &str,
    ) -> Result<EngineReport> {
        match &res {
            Ok(report) if Self::is_error_phase(&report.phase) => {
                let detail = report
                    .messages
                    .last()
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| report.phase.clone());
                guard.finish_err("同期を完了できませんでした", detail);
            }
            Ok(_) => {
                guard.finish_ok(ok_msg);
            }
            Err(err) => {
                guard.finish_err("同期処理に失敗しました", err.to_string());
            }
        }
        res
    }

    pub fn path(&self) -> &Path {
        self.repo.path()
    }

    pub fn status(&self) -> Result<EngineReport> {
        self.with_lock(|engine| engine.status_inner())
    }

    pub fn pull(&self) -> Result<EngineReport> {
        let mut guard =
            crate::progress::OperationGuard::start(self.progress_ctx(), "変更の確認を準備中");
        let res = self.with_lock(|engine| engine.pull_inner(false));
        Self::finish_engine_guard(&mut guard, res, "同期が完了しました")
    }

    pub fn push(&self) -> Result<EngineReport> {
        let mut guard =
            crate::progress::OperationGuard::start(self.progress_ctx(), "変更の送信を準備中");
        let res = self.with_lock(|engine| engine.push_inner());
        Self::finish_engine_guard(&mut guard, res, "送信が完了しました")
    }

    pub fn launch(&self) -> Result<EngineReport> {
        let mut guard = crate::progress::OperationGuard::start(
            self.progress_ctx(),
            "Unity 起動前の同期を準備中",
        );
        let res = self.with_lock(|engine| engine.launch_inner());
        match &res {
            Ok(report) if report.ready_to_launch => {
                guard.finish_ok("Unity を起動しました");
                res
            }
            _ => Self::finish_engine_guard(&mut guard, res, "同期が完了しました"),
        }
    }

    pub fn recover(&self, choice: RecoverChoice, confirm: bool) -> Result<EngineReport> {
        self.recover_with(choice, confirm, None)
    }

    /// `plan` is the per-file JSON, or the contents of the file the CLI already read.
    /// Without `confirm`, a present plan is checked and the worktree is left alone.
    pub fn recover_with(
        &self,
        choice: RecoverChoice,
        confirm: bool,
        plan: Option<&str>,
    ) -> Result<EngineReport> {
        if !confirm {
            return self.with_lock(|engine| engine.recover_inner(choice, confirm, plan));
        }
        let mut guard =
            crate::progress::OperationGuard::start(self.progress_ctx(), "復帰処理を準備中");
        let res = self.with_lock(|engine| engine.recover_inner(choice, confirm, plan));
        Self::finish_engine_guard(&mut guard, res, "復帰処理が完了しました")
    }

    /// Reconnect path: retry a pending lock release, then pull.
    /// Divergence still becomes a conflict save. This does not steal a lock.
    pub fn resume(&self) -> Result<EngineReport> {
        let mut guard =
            crate::progress::OperationGuard::start(self.progress_ctx(), "同期の再開を準備中");
        let res = self.with_lock(|engine| {
            let mut report = engine.pull_inner(false)?;
            report.operation = "resume".to_string();
            engine.observe_lock(&mut report)?;
            engine.note_unpushed(&mut report)?;
            Ok(report)
        });
        Self::finish_engine_guard(&mut guard, res, "同期の再開が完了しました")
    }

    /// Explicit compare-and-swap takeover. Does not push `main`.
    pub fn steal(&self, observed_oid: &str) -> Result<EngineReport> {
        self.with_lock(|engine| engine.steal_inner(observed_oid))
    }

    /// Switch-off, first step (DESIGN §10A.5): commit uncommitted work as a
    /// local commit, then count the commits that are not on `origin/main` as
    /// of the last fetch. No fetch, no push, no lock traffic. A paused
    /// conflict or an interrupted sync (`open-unsynced`) is left as it is and
    /// nothing is committed, because those wait for the user's choice.
    pub fn switch_off_commit(&self) -> Result<SwitchOffCheck> {
        self.with_lock(|engine| engine.switch_off_commit_inner())
    }

    /// Switch-off, last step: release the lock this install holds, if any.
    /// The expected oid is the one this install wrote last, so another PC's
    /// lock is never deleted (compare-and-swap). The release is recorded as
    /// pending before the attempt; when the server cannot be reached it stays
    /// pending for [`Self::retry_off_release`]. Unsent commits stay on `main`.
    pub fn switch_off_release(&self) -> Result<EngineReport> {
        self.with_lock(|engine| engine.off_release_inner(false))
    }

    /// While the switch is off: retry a pending release and nothing else.
    /// Without a recorded pending release this runs no Git command at all.
    pub fn retry_off_release(&self) -> Result<EngineReport> {
        self.with_lock(|engine| engine.off_release_inner(true))
    }

    fn with_lock<T>(&self, body: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let dir = self.repo.git_dir().join("vcc-git-sync");
        fs::create_dir_all(&dir).map_err(|err| Error::io(&dir, err))?;
        let path = dir.join("engine.lock");
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|err| Error::io(&path, err))?;
        let mut lock = fd_lock::RwLock::new(file);
        let guard = lock.try_write().map_err(|_| Error::Busy)?;
        let result = body(self);
        drop(guard);
        result
    }

    /// Local-only check for watcher events, including events caused by our
    /// own checkout/EOL refresh. Does not fetch or inspect remote locks.
    pub(crate) fn has_worktree_changes(&self) -> Result<bool> {
        self.repo.dirty()
    }

    pub(crate) fn has_unsent_changes(&self) -> Result<bool> {
        Ok(self.unpushed_commits()? > 0 || self.repo.dirty()?)
    }

    fn status_inner(&self) -> Result<EngineReport> {
        let mut report = EngineReport::new("status");
        self.hydrate(&mut report);
        self.apply_persisted(&mut report);
        self.forget_resolved_shortage(&mut report);
        self.replay_journal(&mut report)?;
        let lock = self.finish_status_returning_lock(&mut report)?;
        self.reapply_terminal(&mut report);
        if self.options.engine_lock {
            self.apply_observed_lock(&mut report, lock)?;
        }
        if !report.preview.is_empty() {
            return Ok(report);
        }
        if report.conflict_branch.is_some() {
            let _ = self.fill_conflict_preview(&mut report);
        }
        Ok(report)
    }

    fn switch_off_commit_inner(&self) -> Result<SwitchOffCheck> {
        let mut report = EngineReport::new("switch-off");
        self.hydrate(&mut report);
        if let Some(op) = self.repo.operation_in_progress() {
            return Err(Error::message(format!(
                "git {op} が途中です。そのままにして、オフにしません。"
            )));
        }
        if self.unity("start") {
            return Err(Error::UnityOpen {
                operation: report.operation.clone(),
            });
        }
        match self.repo.head_branch()? {
            Some(branch) if branch == "refs/heads/main" => {}
            _ if self.repo.try_rev_parse("HEAD")?.is_none() => {}
            _ => {
                return Err(Error::message(
                    "HEAD が main ではありません。commit せず、オフにしません。",
                ))
            }
        }
        let state = self.load_persisted();
        if state.open_unsynced {
            report.phase = "open-unsynced".to_string();
            report.messages.push(
                "同期の途中で Unity が開かれた状態です。自動では commit しません。".to_string(),
            );
        } else if state.conflict_branch.is_some() {
            report.phase = "paused-conflict".to_string();
            report.conflict_branch = state.conflict_branch.clone();
            report.conflict_pushed = state.conflict_pushed;
            report
                .messages
                .push("競合で一時停止中です。退避ブランチと競合の情報は残します。".to_string());
        } else {
            self.local_commit(&mut report)?;
            report.phase = "idle".to_string();
        }
        self.note_unpushed(&mut report)?;
        self.fill_refs(&mut report)?;
        let last_commit_at = if report.unpushed > 0 {
            self.repo.head_commit_time()?
        } else {
            None
        };
        Ok(SwitchOffCheck {
            dirty_left: self.repo.dirty()?,
            last_commit_at,
            report,
        })
    }

    fn off_release_inner(&self, only_pending: bool) -> Result<EngineReport> {
        let mut report = EngineReport::new("switch-off-release");
        let state = self.load_persisted();
        let pending = state.release_pending && !state.release_oid.is_empty();
        let expect = if pending {
            Some(state.release_oid.clone())
        } else if only_pending {
            None
        } else {
            self.repo.remembered_lock_oid(&self.options.remote)?
        };
        let Some(expect) = expect else {
            report.phase = "idle".to_string();
            report.lock_state = "free".to_string();
            report
                .messages
                .push("このPCが持っているロックはありません。".to_string());
            return Ok(report);
        };
        // Recorded before the attempt, so a cut or a crash leaves a retry.
        self.write_release_state(true, &expect)?;
        let id = self.lock_identity();
        match self.repo.release_lock(&self.options.remote, &id, &expect) {
            Ok(()) => {
                self.write_release_state(false, "")?;
                report.phase = "idle".to_string();
                report.lock_state = "free".to_string();
                report
                    .messages
                    .push("このPCのロックを解放しました。".to_string());
            }
            Err(err @ (Error::LockHeld { .. } | Error::Safety(_))) => {
                // Someone else owns it now, or it is not readable: delete nothing.
                self.write_release_state(false, "")?;
                self.repo.forget_remembered_lock()?;
                report.phase = "idle".to_string();
                report.lock_state = "other".to_string();
                report.messages.push(format!(
                    "ロックはすでにこのPCのものではないため、何も消しませんでした（{err}）。"
                ));
            }
            Err(err) => {
                report.phase = "release-pending".to_string();
                report.release_pending = true;
                report.release_oid = expect;
                report.lock_state = "mine".to_string();
                report.messages.push(format!(
                    "ロックを解放できませんでした（{err}）。解放待ちとして記録し、つながったときにやり直します。"
                ));
            }
        }
        Ok(report)
    }

    /// Only the release fields of `state.json`; the phase and a conflict stay.
    fn write_release_state(&self, pending: bool, oid: &str) -> Result<()> {
        let mut state = self.load_persisted();
        state.release_pending = pending;
        state.release_oid = oid.to_string();
        if !pending {
            state.lock_temporary = false;
            state.lock_state = "free".to_string();
            state.lock_oid.clear();
            state.session_lock = false;
            state.session_handoff = false;
        }
        write_json(&self.state_path(), &state)
    }

    /// DESIGN §10.1: the session lock first (another PC's lock stops here,
    /// before anything is pulled), then pull, push, the integrity check and
    /// the editor. A lock this call took is released again on every way out
    /// except a started, detached editor: the resident app keeps it for the
    /// session and releases it after Unity has closed and the last push.
    fn launch_inner(&self) -> Result<EngineReport> {
        if self.load_persisted().session_lock_lost {
            // The lock was taken while this PC worked on the project; what
            // was saved here is not sent and nothing is pulled over it until
            // the user has looked (§6.3).
            let mut report = EngineReport::new("launch");
            self.hydrate(&mut report);
            report.phase = "lock-lost".to_string();
            report.lock_state = "lost".to_string();
            report.synced = false;
            report.ready_to_launch = false;
            report.messages.push(LAUNCH_LOCK_LOST_TEXT.to_string());
            report.messages.push("unity: not started".to_string());
            return Ok(report);
        }
        let mut made_here = false;
        if self.options.engine_lock {
            let state = self.load_persisted();
            // A paused project does not need the lock to say why it stops.
            if !state.open_unsynced && state.conflict_branch.is_none() && !self.unity("start") {
                let mut report = EngineReport::new("launch");
                self.hydrate(&mut report);
                let lock = self.session_acquire_inner(&mut report)?;
                match lock.state.as_str() {
                    "mine" => made_here = lock.acquired,
                    // The pull says offline in its own words.
                    "offline" => {}
                    _ => return Ok(self.launch_blocked(report, &lock)),
                }
            }
        }
        match self.launch_synced() {
            Ok((mut report, spawned)) => {
                let keep = spawned && self.options.detach_unity;
                if made_here && !keep {
                    self.release_session_into(&mut report)?;
                }
                Ok(report)
            }
            Err(err) => {
                if made_here {
                    let mut scratch = EngineReport::new("launch");
                    self.hydrate(&mut scratch);
                    let _ = self.release_session_into(&mut scratch);
                }
                Err(err)
            }
        }
    }

    /// The old launch: pull, push when ahead, integrity check, editor.
    /// Returns the report and whether an editor was started.
    fn launch_synced(&self) -> Result<(EngineReport, bool)> {
        let mut report = self.with_progress_step(5, 55).pull_inner(false)?;
        report.operation = "launch".to_string();
        if matches!(
            report.phase.as_str(),
            "open-unsynced"
                | "paused-conflict"
                | "offline"
                | "resolve-failed"
                | "lock-unknown"
                | "lock-lost"
                | "lock-ref-unsupported"
                | "stale-suspected"
                | "locked"
                | "release-pending"
        ) {
            report.ready_to_launch = false;
            report
                .messages
                .push("起動しない。同期が完了していない。".to_string());
            report.messages.push("unity: not started".to_string());
            return Ok((report, false));
        }
        if report.ahead > 0 || report.phase == "pending-push" || self.load_persisted().pending_push
        {
            let pulled_steps = report.steps.clone();
            let mut pushed = self.with_progress_step(55, 95).push_inner()?;
            pushed.operation = "launch".to_string();
            let mut steps = pulled_steps;
            steps.extend(pushed.steps);
            pushed.steps = steps;
            report = pushed;
        }
        if matches!(
            report.phase.as_str(),
            "open-unsynced"
                | "paused-conflict"
                | "offline"
                | "pending-push"
                | "resolve-failed"
                | "lfs-incomplete"
                | "lock-unknown"
                | "lock-lost"
                | "lock-ref-unsupported"
                | "stale-suspected"
                | "locked"
                | "release-pending"
        ) {
            report.ready_to_launch = false;
            report
                .messages
                .push("起動しない。同期が完了していない。".to_string());
            report.messages.push("unity: not started".to_string());
            return Ok((report, false));
        }
        let integrity = integrity::inspect_project(&self.repo, self.options.large_file_bytes)?;
        report.integrity_blocking = integrity.blocking;
        for finding in &integrity.findings {
            if finding.severity == "block" {
                report.messages.push(format!(
                    "block {}: {} ({})",
                    finding.code, finding.path, finding.detail
                ));
            }
        }
        report.ready_to_launch = report.synced && !integrity.blocking && !self.unity("start");
        let mut spawned = false;
        if report.ready_to_launch {
            if let Some(exe) = &self.options.unity_exe {
                self.spawn_unity(exe)?;
                spawned = true;
                report
                    .messages
                    .push(format!("unity started: {}", exe.display()));
            } else {
                report.messages.push("unity: not started".to_string());
            }
        } else {
            report.messages.push("unity: not started".to_string());
        }
        Ok((report, spawned))
    }

    fn pull_inner(&self, retry: bool) -> Result<EngineReport> {
        let mut report = EngineReport::new("pull");
        self.hydrate(&mut report);
        if retry {
            self.set_open(false)?;
        } else if let Some(done) = self.pre_check(&mut report)? {
            return Ok(done);
        }
        if self.options.engine_lock {
            self.retry_release_if_pending(&mut report)?;
        }
        let (stopped, known_main) = self.stop_if_remote_has_no_main(&mut report)?;
        if let Some(done) = stopped {
            return Ok(done);
        }
        self.ensure_disk()?;
        let before = manifest_hashes(self.repo.path())?;
        if !retry {
            self.note_journal("pull", "commit", false)?;
            self.local_commit(&mut report)?;
            if let Some(done) = self.fetch_and_maybe_merge(&mut report, known_main)? {
                return Ok(done);
            }
        } else {
            report.steps.push("retry".to_string());
        }
        self.transfer_lfs(&mut report)?;
        if report.phase == "open-unsynced" {
            return Ok(report);
        }
        let after = manifest_hashes(self.repo.path())?;
        self.resolve_if_needed(&mut report, before != after)?;
        if report.phase == "open-unsynced" {
            return Ok(report);
        }
        self.clear_journal()?;
        self.finish_status(&mut report)?;
        self.note_release_phase(&mut report)?;
        Ok(report)
    }

    fn push_inner(&self) -> Result<EngineReport> {
        let mut report = EngineReport::new("push");
        self.hydrate(&mut report);
        if let Some(done) = self.pre_check(&mut report)? {
            return Ok(done);
        }
        self.ensure_disk()?;
        self.note_journal("push", "commit", false)?;
        self.local_commit(&mut report)?;
        self.repo.ensure_origin(&self.options.remote)?;
        self.note_journal("push", "fetch", false)?;
        let has_main = match self.repo_for_step(15, 25).fetch_main() {
            Ok(has_main) => has_main,
            Err(err) => return self.offline_or_err(err, &mut report, true),
        };
        let div = self.divergence_known(has_main)?;
        report.ahead = div.ahead;
        report.behind = div.behind;
        if div.remote_missing {
            let n = self.unpushed_commits()?;
            report.ahead = n;
            report.unpushed = n;
            if n == 0 {
                report.phase = "no-remote-main".to_string();
                report
                    .messages
                    .push("リモートに main がまだ無い。送る commit も無い。".to_string());
                self.clear_journal()?;
                return Ok(report);
            }
            report
                .messages
                .push("リモートに main がまだ無い。初回の push として送る。".to_string());
        }
        if div.ahead > 0 && div.behind > 0 {
            return self.enter_conflict(&mut report);
        }
        if div.behind > 0 {
            report.phase = "behind".to_string();
            report
                .messages
                .push("リモートが進んでいる。main は push しない。".to_string());
            self.persist_from(&report, false, false)?;
            return Ok(report);
        }
        if div.ahead == 0 && !div.remote_missing {
            if self.options.engine_lock {
                self.release_if_idle(&mut report)?;
            }
            report.git_push_attempted = false;
            self.clear_journal()?;
            self.finish_status(&mut report)?;
            self.note_release_phase(&mut report)?;
            return Ok(report);
        }
        if let Some(stopped) = self.block_unlocked_main_push(&mut report, false)? {
            return Ok(stopped);
        }
        if let Some(stopped) = self.ensure_lock_for_send(&mut report)? {
            return Ok(stopped);
        }
        if !self.confirm_lock(&mut report)? {
            return Ok(report);
        }
        // Re-fetch after taking the lock so a peer push that finished before
        // lock acquisition takes the normal behind / auto-merge / conflict path.
        if self.options.engine_lock {
            self.note_journal("push", "fetch", false)?;
            let has_main = match self.repo_for_step(25, 35).fetch_main() {
                Ok(has_main) => has_main,
                Err(err) => return self.offline_or_err(err, &mut report, true),
            };
            let div = self.divergence_known(has_main)?;
            if div.remote_missing {
                let n = self.unpushed_commits()?;
                report.ahead = n;
                report.unpushed = n;
                report.behind = 0;
            } else {
                report.ahead = div.ahead;
                report.behind = div.behind;
            }
            if div.ahead > 0 && div.behind > 0 {
                return self.enter_conflict(&mut report);
            }
            if div.behind > 0 {
                let persisted = self.load_persisted();
                if report.lock_temporary
                    && !persisted.session_lock
                    && !persisted.session_handoff
                    && !self.unity("lock-release")
                {
                    self.release_after_send(&mut report)?;
                }
                report.phase = "behind".to_string();
                report
                    .messages
                    .push("リモートが進んでいる。main は push しない。".to_string());
                self.clear_journal()?;
                self.persist_from(&report, false, false)?;
                return Ok(report);
            }
            if div.ahead == 0 && !div.remote_missing {
                // `confirm_lock` just proved the lock is ours, so a handed-off
                // session lock is released here like the pre-lock idle path.
                let persisted = self.load_persisted();
                if report.lock_temporary && !persisted.session_lock && !self.unity("lock-release") {
                    self.release_if_idle(&mut report)?;
                }
                report.git_push_attempted = false;
                self.clear_journal()?;
                self.finish_status(&mut report)?;
                self.note_release_phase(&mut report)?;
                return Ok(report);
            }
        }
        self.note_journal("push", "lfs-push", false)?;
        let _lfs_sent = match self.repo_for_step(35, 75).lfs_push_ref("main") {
            Ok(sent) => sent,
            Err(err) => {
                report.git_push_attempted = false;
                report.lfs_pushed = false;
                report.phase = "pending-push".to_string();
                report.messages.push(format!("LFS送信失敗: {err}"));
                self.persist_from(&report, false, true)?;
                return Ok(report);
            }
        };
        report.lfs_pushed = true;
        report.steps.push("lfs-push".to_string());
        // Always, right before `main` goes out (DESIGN §6.3).
        if !self.confirm_lock(&mut report)? {
            return Ok(report);
        }
        report.git_push_attempted = true;
        self.note_journal("push", "git-push", false)?;
        let push_args: &[&str] = if self.progress_ctx().is_some() {
            &["push", "--progress", "origin", "main:refs/heads/main"]
        } else {
            &["push", "origin", "main:refs/heads/main"]
        };
        if let Err(err) = self.repo_for_step(75, 98).run_ok(push_args) {
            report.pushed = false;
            if is_non_fast_forward_push(&err) {
                if let Ok(true) = self.repo.fetch_main() {
                    if let Ok((behind, ahead)) = self.repo.counts() {
                        report.behind = behind;
                        report.ahead = ahead;
                    }
                }
                let persisted = self.load_persisted();
                if self.options.engine_lock
                    && report.lock_temporary
                    && !persisted.session_lock
                    && !persisted.session_handoff
                    && !self.unity("lock-release")
                {
                    self.release_after_send(&mut report)?;
                }
                report.phase = "behind".to_string();
                report
                    .messages
                    .push("リモートが進んでいる。main は push しない。".to_string());
                self.clear_journal()?;
                self.persist_from(&report, false, false)?;
                return Ok(report);
            }
            return self.offline_or_err(err, &mut report, true);
        }
        report.pushed = true;
        report.steps.push("git-push".to_string());
        let _ = self.repo.fetch_main_known();
        if self.options.engine_lock {
            self.release_after_send(&mut report)?;
        }
        self.clear_journal()?;
        self.finish_status(&mut report)?;
        self.note_release_phase(&mut report)?;
        Ok(report)
    }

    fn recover_inner(
        &self,
        choice: RecoverChoice,
        confirm: bool,
        plan: Option<&str>,
    ) -> Result<EngineReport> {
        let mut report = EngineReport::new("recover");
        self.hydrate(&mut report);
        if self.options.engine_lock {
            self.retry_release_if_pending(&mut report)?;
        }
        if let Some(op) = self.repo.operation_in_progress() {
            return Err(Error::message(format!(
                "git {op} is in progress; it was left untouched"
            )));
        }
        self.apply_persisted(&mut report);
        self.replay_journal(&mut report)?;
        if self.load_persisted().open_unsynced || report.phase == "open-unsynced" {
            report.phase = "open-unsynced".to_string();
            report.preview = "同期の途中で Unity が開かれました。Unity を閉じてから、retry（LFS の取得と resolve をやり直す）または record（この状態を commit する）を選んでください。自動では commit しません。Library の再インポートが必要になることがあります。\n".to_string();
            if !confirm {
                report
                    .messages
                    .push("確認するまで作業ツリーは変えません。".to_string());
                return Ok(report);
            }
            if self.unity("start") {
                return Err(Error::UnityOpen {
                    operation: "recover".to_string(),
                });
            }
            return match choice {
                RecoverChoice::Retry => self.pull_inner(true),
                RecoverChoice::Record => self.record_inner(),
                _ => Ok(report),
            };
        }
        if report.conflict_branch.is_some() {
            self.fill_conflict_preview(&mut report)?;
            let _ = self.resend_conflict(&mut report);
            if matches!(choice, RecoverChoice::PerFile) {
                if let Some(text) = plan {
                    // Check the plan before confirm. This does not read or write the index.
                    let _ = self.per_file_edits(&report.files, text)?;
                    if !confirm {
                        report.messages.push(
                            "プランは確認した。確認するまで作業ツリーは変えません。".to_string(),
                        );
                    }
                } else if confirm {
                    return Err(Error::message("--choose per-file は --plan が必要"));
                }
            }
            if !confirm || matches!(choice, RecoverChoice::Preview | RecoverChoice::Later) {
                report.phase = "paused-conflict".to_string();
                report
                    .messages
                    .push("確認するまで作業ツリーは変えません。".to_string());
                return Ok(report);
            }
            if self.unity("start") {
                return Err(Error::UnityOpen {
                    operation: "recover".to_string(),
                });
            }
            if self.repo.dirty()? {
                return Err(Error::message("recover refused: worktree is not clean"));
            }
            return match choice {
                RecoverChoice::Remote => self.adopt_remote(&mut report),
                RecoverChoice::Local => self.adopt_local(&mut report),
                RecoverChoice::PerFile => {
                    let text =
                        plan.ok_or_else(|| Error::message("--choose per-file は --plan が必要"))?;
                    self.adopt_per_file(&mut report, text)
                }
                _ => Ok(report),
            };
        }
        if matches!(report.phase.as_str(), "pending-push" | "offline") {
            report
                .messages
                .push("recover は push しない。ローカルの commit は残す。".to_string());
            return Ok(report);
        }
        report
            .messages
            .push("ジャーナルと競合状態は残っていない。".to_string());
        self.finish_status(&mut report)?;
        self.reapply_terminal(&mut report);
        Ok(report)
    }

    fn record_inner(&self) -> Result<EngineReport> {
        let mut report = EngineReport::new("recover");
        self.note_journal("recover", "record", false)?;
        self.local_commit(&mut report)?;
        if !report.committed {
            report
                .messages
                .push("作業ツリーはクリーンなので commit は作らなかった。".to_string());
        }
        self.set_open(false)?;
        self.clear_journal()?;
        report.phase = "recorded".to_string();
        report.messages.push("この状態を記録した。".to_string());
        self.finish_status(&mut report)?;
        if report.phase == "synced" {
            report.phase = "recorded".to_string();
        }
        Ok(report)
    }

    fn fetch_and_maybe_merge(
        &self,
        report: &mut EngineReport,
        known_main: bool,
    ) -> Result<Option<EngineReport>> {
        if self.unity("fetch") {
            return Ok(Some(self.mark_open(report, "fetch")?));
        }
        self.note_journal("pull", "fetch", false)?;
        let mut abort = self.abort_during("fetch");
        let fetch_repo = self.repo_for_step(15, 40);
        let fetched = if known_main {
            fetch_repo
                .fetch_main_known_interruptible(&mut abort)
                .map(|()| true)
        } else {
            fetch_repo.fetch_main_interruptible(&mut abort)
        };
        let has_main = match fetched {
            Ok(has_main) => {
                report.steps.push("fetch".to_string());
                has_main
            }
            Err(Error::UnityInterrupted { .. }) => {
                self.clear_our_index_lock();
                return Ok(Some(self.mark_open(report, "fetch")?));
            }
            Err(err) => return self.offline_or_err(err, report, false).map(Some),
        };
        if self.unity("after:fetch") {
            return Ok(Some(self.mark_open(report, "fetch")?));
        }
        let div = self.divergence_known(has_main)?;
        report.ahead = div.ahead;
        report.behind = div.behind;
        if div.ahead > 0 && div.behind > 0 {
            return Ok(Some(self.enter_conflict(report)?));
        }
        if div.behind == 0 {
            return Ok(None);
        }
        if self.unity("merge") {
            return Ok(Some(self.mark_open(report, "merge")?));
        }
        self.note_journal("pull", "merge", false)?;
        self.emit_step("merge", "変更を反映中", 42);
        self.repo.merge_ff_skip_smudge()?;
        report.merged = true;
        report.steps.push("merge".to_string());
        if self.unity("after:merge") {
            return Ok(Some(self.mark_open(report, "merge")?));
        }
        Ok(None)
    }

    fn transfer_lfs(&self, report: &mut EngineReport) -> Result<()> {
        if self.unity("lfs-fetch") {
            *report = self.mark_open(report, "lfs-fetch")?;
            return Ok(());
        }
        self.note_journal("pull", "lfs-fetch", false)?;
        let has_lfs = self.repo.lfs_objects_present()?;
        let mut abort = self.abort_during("lfs-fetch");
        match self
            .repo_for_step(45, 75)
            .lfs_fetch_interruptible_if(has_lfs, &mut abort)
        {
            Ok(()) => {
                report.lfs_fetched = true;
                report.steps.push("lfs-fetch".to_string());
            }
            Err(Error::UnityInterrupted { .. }) => {
                self.clear_our_index_lock();
                *report = self.mark_open(report, "lfs-fetch")?;
                return Ok(());
            }
            Err(err) => {
                *report = self.offline_or_err(err, report, false)?;
                return Ok(());
            }
        }
        if self.unity("after:lfs-fetch") || self.unity("lfs-checkout") {
            *report = self.mark_open(report, "lfs-checkout")?;
            return Ok(());
        }
        self.note_journal("pull", "lfs-checkout", false)?;
        self.repo_for_step(75, 90).lfs_checkout_if(has_lfs)?;
        report.lfs_checked_out = true;
        report.steps.push("lfs-checkout".to_string());
        if self.unity("after:lfs-checkout") {
            *report = self.mark_open(report, "lfs-checkout")?;
        }
        Ok(())
    }

    fn resolve_if_needed(&self, report: &mut EngineReport, manifests_changed: bool) -> Result<()> {
        if report.phase == "open-unsynced" {
            return Ok(());
        }
        let missing = match missing_locked(self.repo.path()) {
            Ok(missing) => missing,
            Err(err) => {
                // The pull itself is done. Say what stops the restore
                // instead of failing the whole pull.
                report.resolve_state = PACKAGES_UNREADABLE.to_string();
                report.phase = "resolve-failed".to_string();
                note_unreadable_packages(report, &err, false);
                self.persist_from(report, false, false)?;
                return Ok(());
            }
        };
        let vrc_ok = self.vrc_available();
        if missing.is_empty() && !manifests_changed {
            report.resolve_state = if vrc_ok {
                "not-needed".to_string()
            } else {
                "missing-vrc-get".to_string()
            };
            if !vrc_ok {
                report
                    .messages
                    .push("vrc-get が PATH にありません。今回復元が必要な欠落は無い。".to_string());
            }
            return Ok(());
        }
        if self.unity("resolve") {
            *report = self.mark_open(report, "resolve")?;
            return Ok(());
        }
        if !vrc_ok {
            report.resolve_state = "missing-vrc-get".to_string();
            report.phase = "resolve-failed".to_string();
            report.messages.push(
                "vrc-get が PATH にありません。VPM パッケージの中身は復元できません。".to_string(),
            );
            if !missing.is_empty() {
                report
                    .messages
                    .push(format!("locked のフォルダが無い: {}", missing.join(", ")));
            }
            self.persist_from(report, false, false)?;
            return Ok(());
        }
        self.ensure_disk()?;
        let program = self
            .options
            .vrc_get
            .clone()
            .unwrap_or_else(|| "vrc-get".to_string());
        self.note_journal("pull", "resolve", false)?;
        self.emit_step("vpm_resolve", "VPM パッケージを復元中", 92);
        match observe_resolve_with(self.repo.path(), &program) {
            Ok(obs) => {
                report.steps.push("resolve".to_string());
                if obs.exit_code == Some(0) {
                    report.resolve_state = "ok".to_string();
                    self.emit_step("vpm_resolve", "VPM パッケージを復元しました", 98);
                } else {
                    report.resolve_state = "failed".to_string();
                    report.phase = "resolve-failed".to_string();
                    report
                        .messages
                        .push(format!("vrc-get resolve が失敗した: {}", obs.output));
                }
                if obs.vpm_manifest_changed || obs.packages_lock_changed {
                    report
                        .messages
                        .push("resolve が追跡 JSON を変えた。次回の commit 対象。".to_string());
                }
            }
            Err(err) => {
                let text = err.to_string();
                report.resolve_state = if text.contains("was not found") {
                    "missing-vrc-get".to_string()
                } else {
                    "failed".to_string()
                };
                report.phase = "resolve-failed".to_string();
                report.messages.push(text);
            }
        }
        if self.unity("after:resolve") {
            *report = self.mark_open(report, "resolve")?;
        }
        Ok(())
    }

    fn enter_conflict(&self, report: &mut EngineReport) -> Result<EngineReport> {
        // Independent setup commits can have different parents/metadata but
        // exactly the same tree (including modes and LFS pointer blobs).
        // There is no content to choose or merge in that case. --keep also
        // refuses to overwrite edits made since our local commit.
        if !self.repo.dirty()?
            && self.repo.rev_parse("HEAD^{tree}")? == self.repo.rev_parse("origin/main^{tree}")?
        {
            if self.unity("identical-tree") {
                return self.mark_open(report, "identical-tree");
            }
            self.repo.reset_keep("origin/main")?;
            report.steps.push("identical-tree".to_string());
            report.messages.push(
                "両側の内容が同一のため、リモートの履歴に追従しました。以前の HEAD は reflog に残ります。".to_string(),
            );
            if self.options.engine_lock {
                self.release_if_idle(report)?;
            }
            self.clear_journal()?;
            self.finish_status(report)?;
            self.note_release_phase(report)?;
            return Ok(report.clone());
        }
        self.note_journal("conflict", "save", false)?;
        let saved = self.repo.save_conflict(
            &self.options.remote,
            &self.options.install_id,
            &self.options.host,
        )?;
        report.conflict_branch = Some(saved.branch.clone());
        report.conflict_pushed = saved.pushed;
        report.committed = report.committed || saved.committed;
        report.git_push_attempted = false;
        report.phase = "paused-conflict".to_string();
        report.messages.push(format!(
            "このPCの変更は {} に退避しました（{}）。",
            saved.branch,
            if saved.pushed {
                "送信済み"
            } else {
                "未送信"
            }
        ));
        if let Some(err) = saved.push_error {
            report.messages.push(err);
        }
        // Saved and recorded first (I-5, I-8). Only then may the two sides
        // be merged, and only when they touched different files.
        self.persist_from(report, false, false)?;
        self.clear_journal()?;
        let release_pending_before = report.release_pending;
        if let Some(done) = self.try_auto_merge(report)? {
            return Ok(done);
        }
        let went_pending_in_merge = !release_pending_before && report.release_pending;
        let persisted = self.load_persisted();
        if self.options.engine_lock
            && report.lock_temporary
            && !went_pending_in_merge
            && !persisted.session_lock
            && !persisted.session_handoff
            && !self.unity("lock-release")
        {
            self.release_after_send(report)?;
        }
        report
            .messages
            .push("両方の変更は自動では統合されません。main は reset していません。".to_string());
        self.persist_from(report, false, false)?;
        if let Err(err) = self.fill_refs(report) {
            report
                .messages
                .push(format!("HEAD か origin/main を読めなかった: {err}"));
        }
        self.refresh_displayed_lock(report);
        if let Err(err) = self.fill_conflict_preview(report) {
            report
                .messages
                .push(format!("ファイル一覧を作れなかった: {err}"));
        }
        Ok(report.clone())
    }

    fn adopt_remote(&self, report: &mut EngineReport) -> Result<EngineReport> {
        if !report.conflict_pushed {
            return Err(Error::message(
                "退避ブランチがリモートに無いので、main は動かさない",
            ));
        }
        self.emit_step("restore", "相手の状態を反映中", 50);
        let previous = self.repo.try_rev_parse("HEAD")?;
        self.repo.reset_keep("origin/main")?;
        report.messages.push(format!(
            "相手の状態を採用した。以前の HEAD {} は {} に残る。",
            previous.unwrap_or_else(|| "(none)".to_string()),
            report.conflict_branch.as_deref().unwrap_or("(branch)")
        ));
        report
            .messages
            .push("両方の変更は自動では統合されません。".to_string());
        self.disarm_conflict(report);
        self.clear_conflict()?;
        self.finish_status(report)?;
        Ok(report.clone())
    }

    fn adopt_local(&self, report: &mut EngineReport) -> Result<EngineReport> {
        if !report.conflict_pushed {
            return Err(Error::message(
                "退避ブランチがリモートに無いので、main は動かさない",
            ));
        }
        // This path still does not acquire the lock. A foreign or unreadable
        // lock blocks the push before the worktree moves.
        if let Some(stopped) = self.block_unlocked_main_push(report, true)? {
            return Ok(stopped);
        }
        let origin = self
            .repo
            .try_rev_parse("refs/remotes/origin/main")?
            .unwrap_or_else(|| "(none)".to_string());
        let message = format!(
            "auto: recover local {} {} parent {origin}",
            self.options.host,
            stamp_for_path()
        );
        let oid = self.repo.ff_to_local_merge_commit(&message)?;
        report.messages.push(format!(
            "このPCの状態を採用した。復帰コミット {oid}。相手の先端 {origin} は第1親に残る。"
        ));
        report
            .messages
            .push("両方の変更は自動では統合されません。".to_string());
        report.steps.push("commit-tree".to_string());
        if let Err(err) = self.repo_for_step(25, 65).lfs_push_ref("main") {
            report.git_push_attempted = false;
            self.disarm_conflict(report);
            report.phase = "pending-push".to_string();
            report.messages.push(format!("LFS送信失敗: {err}"));
            self.persist_from(report, false, true)?;
            return Ok(report.clone());
        }
        report.git_push_attempted = true;
        let push_args: &[&str] = if self.progress_ctx().is_some() {
            &["push", "--progress", "origin", "main:refs/heads/main"]
        } else {
            &["push", "origin", "main:refs/heads/main"]
        };
        if let Err(err) = self.repo_for_step(65, 95).run_ok(push_args) {
            report.pushed = false;
            self.disarm_conflict(report);
            return self.offline_or_err(err, report, true);
        }
        report.pushed = true;
        report.steps.push("git-push".to_string());
        let _ = self.repo.fetch_main_known();
        self.disarm_conflict(report);
        self.clear_conflict()?;
        self.finish_status(report)?;
        Ok(report.clone())
    }

    fn adopt_per_file(&self, report: &mut EngineReport, plan: &str) -> Result<EngineReport> {
        if !report.conflict_pushed {
            return Err(Error::message(
                "退避ブランチがリモートに無いので、main は動かさない",
            ));
        }
        let files = self.conflict_files()?;
        report.files = files.clone();
        let edits = self.per_file_edits(&files, plan)?;
        let base = self.repo.merge_base_main()?;
        self.send_merged_tree(report, &base, &edits, &MergeKind::PerFile)
    }

    /// Build `base` + `edits` as a commit whose parents are `origin/main`
    /// and `HEAD`, fast-forward `main` to it, and send it without force
    /// under the engine lock (DESIGN §6.5 ④ and the auto-merge of §6.4).
    /// Returns a stopped report without moving `main` when the lock is not
    /// ours; errors before `main` moved leave it where it was.
    fn send_merged_tree(
        &self,
        report: &mut EngineReport,
        base: &str,
        edits: &[IndexEdit],
        kind: &MergeKind,
    ) -> Result<EngineReport> {
        let head_before = self.repo.try_rev_parse("HEAD")?;
        if let Some(stopped) = self.block_unlocked_main_push(report, false)? {
            return Ok(stopped);
        }
        if let Some(stopped) = self.ensure_lock_for_send(report)? {
            return Ok(stopped);
        }
        if !self.confirm_lock(report)? {
            return Ok(report.clone());
        }
        if let Err(err) = self.repo_for_step(10, 35).lfs_fetch_main() {
            self.release_temporary_if_held(report);
            return Err(err);
        }
        let tree = match self.repo.write_mixed_tree(base, edits) {
            Ok(tree) => tree,
            Err(err) => {
                self.release_temporary_if_held(report);
                return Err(err);
            }
        };
        let origin = self
            .repo
            .try_rev_parse("refs/remotes/origin/main")?
            .unwrap_or_else(|| "(none)".to_string());
        let message = match kind {
            MergeKind::PerFile => format!(
                "auto: recover per-file {} {} parent {origin}",
                self.options.host,
                stamp_for_path()
            ),
            MergeKind::Auto {
                changed, deleted, ..
            } => format!(
                "auto: merge {} {} (+{changed}/-{deleted} files) parent {origin}",
                self.options.host,
                stamp_for_path()
            ),
        };
        // The lock and LFS steps above talk to the server and take time.
        // Unity may have opened meanwhile: nothing in the worktree has been
        // written yet, so stop here (I-3).
        if self.unity("merge") {
            self.release_temporary_if_held(report);
            return Err(Error::UnityOpen {
                operation: report.operation.clone(),
            });
        }
        self.emit_step("merge", "変更を統合中", 40);
        let oid = match self.repo.ff_to_tree_merge_commit(&tree, &message) {
            Ok(oid) => oid,
            Err(err) => {
                let head_now = self.repo.try_rev_parse("HEAD")?;
                if head_now == head_before {
                    self.release_temporary_if_held(report);
                }
                return Err(err);
            }
        };
        match kind {
            MergeKind::PerFile => {
                report.messages.push(format!(
                    "ファイルごとに採用した。復帰コミット {oid}。相手の先端 {origin} は第1親、このPCの先端は第2親に残る。"
                ));
                report.messages.push(
                    "両方の変更は自動では統合されません。採用しない側は退避ブランチと履歴、LFS に残る。"
                        .to_string(),
                );
            }
            MergeKind::Auto { .. } => {
                report.auto_merged = true;
                report.files.clear();
                report.messages.push(format!(
                    "両方の PC の変更は別々のファイルだったので、自動でまとめました。まとめたコミット {oid}。相手の先端 {origin} は第1親、このPCの先端は第2親に残り、このPCの変更は {} にも退避してあります。",
                    report.conflict_branch.as_deref().unwrap_or("退避ブランチ")
                ));
            }
        }
        report.steps.push("commit-tree".to_string());
        if self.unity("after:merge") {
            // `main` holds both sides, but Unity opened while the worktree
            // was written: no LFS checkout, resolve or push follows (I-3).
            self.disarm_conflict(report);
            self.clear_conflict()?;
            self.release_temporary_if_held(report);
            let done = self.mark_open(report, "merge")?;
            self.persist_from(&done, true, true)?;
            return Ok(done);
        }
        let has_lfs = self.repo.lfs_objects_present()?;
        if let Err(err) = self.repo_for_step(45, 65).lfs_checkout_if(has_lfs) {
            self.disarm_conflict(report);
            report.phase = "lfs-incomplete".to_string();
            report
                .messages
                .push(format!("LFSの書き出しに失敗した: {err}"));
            self.persist_from(report, false, true)?;
            return Ok(report.clone());
        }
        report.lfs_checked_out = true;
        if has_lfs {
            if let Err(err) = self
                .repo_for_step(65, 85)
                .run_ok(&["lfs", "push", "origin", "main"])
            {
                report.git_push_attempted = false;
                self.disarm_conflict(report);
                report.phase = "pending-push".to_string();
                report.messages.push(format!("LFS送信失敗: {err}"));
                self.persist_from(report, false, true)?;
                return Ok(report.clone());
            }
        }
        report.lfs_pushed = true;
        report.steps.push("lfs-push".to_string());
        // Always, right before `main` goes out (DESIGN §6.3).
        if !self.confirm_lock(report)? {
            return Ok(report.clone());
        }
        report.git_push_attempted = true;
        let push_args: &[&str] = if self.progress_ctx().is_some() {
            &["push", "--progress", "origin", "main:refs/heads/main"]
        } else {
            &["push", "origin", "main:refs/heads/main"]
        };
        if let Err(err) = self.repo_for_step(85, 96).run_ok(push_args) {
            report.pushed = false;
            self.disarm_conflict(report);
            return self.offline_or_err(err, report, true);
        }
        report.pushed = true;
        report.steps.push("git-push".to_string());
        let _ = self.repo.fetch_main_known();
        if self.options.engine_lock {
            self.release_after_send(report)?;
        }
        self.disarm_conflict(report);
        self.clear_conflict()?;
        if let MergeKind::Auto { manifests, .. } = kind {
            let after = manifest_hashes(self.repo.path())?;
            self.resolve_if_needed(report, *manifests != after)?;
        }
        self.finish_status(report)?;
        self.note_release_phase(report)?;
        Ok(report.clone())
    }

    fn release_temporary_if_held(&self, report: &mut EngineReport) {
        if self.options.engine_lock && report.lock_temporary {
            let _ = self.try_release(report);
        }
    }

    fn disarm_conflict(&self, report: &mut EngineReport) {
        report.phase = "recovering".to_string();
        report.conflict_branch = None;
        report.conflict_pushed = false;
    }

    fn fill_conflict_preview(&self, report: &mut EngineReport) -> Result<()> {
        let branch = report
            .conflict_branch
            .clone()
            .unwrap_or_else(|| "(none)".to_string());
        let remote_diff = self
            .repo
            .diff_name_status("HEAD", "origin/main")
            .unwrap_or_default();
        let local_diff = self
            .repo
            .diff_name_status("origin/main", &branch)
            .unwrap_or_default();
        report.preview = format!(
            "採用する側を選ぶまで作業ツリーは変えません。\n\
             両方の変更は自動では統合されません。採用しない側の変更は、最新のファイルには入りません。\n\
             \n\
             ① 相手（リモート）を採用\n\
             採用：リモート {origin}\n\
             採用しない：このPC（{host}、{head}）\n\
             このPCのファイルの変化:\n{remote_files}\
             採用しない側の取り出し先: {branch}\n\
             \n\
             ② このPCを採用\n\
             採用：このPC（{host}、{head}）\n\
             採用しない：リモート {origin}\n\
             このPCのファイルは変わりません。\n\
             相手PCで次回同期したときに変わるファイル:\n{local_files}\
             採用しない側の取り出し先: 復帰コミットの第1親（相手の main の先端 {origin}）\n\
             \n\
             ④ ファイルごとに選ぶ\n\
             sync recover --choose per-file --plan <JSON> --confirm\n\
             conflict が true のパスは local か remote を指定する。片側だけの変更は、プランに無ければその側を使う。\n\
             確認するまで作業ツリーは変えません。採用しない側は退避ブランチと履歴、LFS に残る。\n",
            origin = report.origin.as_deref().unwrap_or("origin/main"),
            host = self.options.host,
            head = report.head.as_deref().unwrap_or("HEAD"),
            remote_files = format_name_status(&remote_diff),
            local_files = format_name_status(&local_diff),
            branch = branch,
        );
        report.files = self.conflict_files()?;
        Ok(())
    }

    fn resend_conflict(&self, report: &mut EngineReport) -> Result<()> {
        if report.conflict_pushed {
            return Ok(());
        }
        let Some(branch) = report.conflict_branch.clone() else {
            return Ok(());
        };
        let head = self
            .repo
            .rev_parse(&format!("refs/heads/{branch}"))
            .or_else(|_| self.repo.rev_parse("HEAD"))?;
        match self.repo.push_conflict_branch(&branch, &head) {
            Ok(()) => {
                report.conflict_pushed = true;
                report.messages.push("退避ブランチを送信した。".to_string());
                self.persist_from(report, false, false)?;
            }
            Err(err) if offline_text(&err) => {
                report.messages.push(format!("退避ブランチは未送信: {err}"));
            }
            Err(err) => report.messages.push(err.to_string()),
        }
        Ok(())
    }

    fn pre_check(&self, report: &mut EngineReport) -> Result<Option<EngineReport>> {
        if let Some(op) = self.repo.operation_in_progress() {
            return Err(Error::message(format!(
                "{0} refused: git {op} is in progress; it was left untouched",
                report.operation
            )));
        }
        if self.unity("start") {
            return Err(Error::UnityOpen {
                operation: report.operation.clone(),
            });
        }
        if let Some(branch) = self.repo.head_branch()? {
            if branch != "refs/heads/main" {
                return Err(Error::message(format!(
                    "{} refused: HEAD is {branch}, not refs/heads/main. 同期できるブランチは main だけです。bare リポジトリは git init --bare -b main で作ります。-b main が無いと clone の既定が master になり、以降の操作はここで止まります。",
                    report.operation
                )));
            }
        } else if self.repo.try_rev_parse("HEAD")?.is_some() {
            return Err(Error::message(format!(
                "{} refused: HEAD is detached",
                report.operation
            )));
        }
        let state = self.load_persisted();
        if state.open_unsynced {
            report.phase = "open-unsynced".to_string();
            report.messages.push(
                "同期の途中で Unity が開かれました。自動では commit しません。recover --choose retry または record を使ってください。"
                    .to_string(),
            );
            return Ok(Some(report.clone()));
        }
        if state.conflict_branch.is_some() {
            report.phase = "paused-conflict".to_string();
            report.conflict_branch = state.conflict_branch.clone();
            report.conflict_pushed = state.conflict_pushed;
            report
                .messages
                .push("Paused(競合)。recover の確認まで main は動かしません。".to_string());
            let _ = self.resend_conflict(report);
            if let Err(err) = self.fill_refs(report) {
                report
                    .messages
                    .push(format!("HEAD か origin/main を読めなかった: {err}"));
            }
            self.refresh_displayed_lock(report);
            return Ok(Some(report.clone()));
        }
        Ok(None)
    }

    fn local_commit(&self, report: &mut EngineReport) -> Result<()> {
        let porcelain = self.repo.status_porcelain_all()?;
        if !self.repo.porcelain_has_real_change(&porcelain)? {
            return Ok(());
        }
        let integrity = integrity::inspect_commit_with_porcelain(
            &self.repo,
            self.options.large_file_bytes,
            &porcelain,
        )?;
        if integrity.blocking {
            return Err(Error::Integrity(integrity.blocking_message()));
        }
        for finding in &integrity.findings {
            if finding.severity == "warn" {
                report
                    .messages
                    .push(format!("warning {}: {}", finding.code, finding.path));
            }
        }
        let committed = self
            .repo_for_step(5, 15)
            .commit_auto(&self.options.host, &stamp_for_path())?;
        report.committed = committed.created;
        report.messages.extend(committed.warnings);
        if committed.created {
            report.steps.push("commit".to_string());
        }
        Ok(())
    }

    fn hydrate(&self, report: &mut EngineReport) {
        let state = self.load_persisted();
        report.release_pending = state.release_pending;
        report.release_oid = state.release_oid;
        report.lock_temporary = state.lock_temporary;
        report.lock_state = state.lock_state;
        report.lock_oid = state.lock_oid;
    }

    fn lock_identity(&self) -> LockIdentity {
        LockIdentity::new(&self.options.install_id, &self.options.host)
    }

    fn steal_inner(&self, observed_oid: &str) -> Result<EngineReport> {
        let mut report = EngineReport::new("steal");
        self.hydrate(&mut report);
        if !self.options.engine_lock {
            return Err(Error::message(
                "steal requires the engine lock; it is off only with --no-engine-lock",
            ));
        }
        let id = self.lock_identity();
        let handle = self
            .repo
            .steal_lock(&self.options.remote, &id, observed_oid)?;
        report.lock_temporary = false;
        report.release_pending = false;
        report.lock_oid = handle.oid.clone();
        report.release_oid = handle.oid;
        report.lock_state = "mine".to_string();
        report.phase = "idle".to_string();
        report
            .messages
            .push("明示操作でロックを奪取した。main は送っていない。".to_string());
        self.persist_from(&report, false, false)?;
        Ok(report)
    }

    /// Refuse `main` when the engine lock is off and someone else holds it,
    /// or the lock cannot be read. `always` also checks while the engine lock
    /// is on, for the adopt-local path that does not acquire a lock.
    /// `--allow-locked-push` bypasses only the off path, and only with a warning.
    fn block_unlocked_main_push(
        &self,
        report: &mut EngineReport,
        always: bool,
    ) -> Result<Option<EngineReport>> {
        if self.options.engine_lock && !always {
            return Ok(None);
        }
        let bypass = self.options.allow_locked_push && !self.options.engine_lock;
        let view = match self.repo.read_lock() {
            Ok(view) => view,
            Err(err) => {
                if bypass {
                    report.lock_state = "unknown".to_string();
                    report.lock_oid.clear();
                    report.messages.push(format!(
                        "警告: ロックを読めない（{err}）。--allow-locked-push が指定されたので main を送る。非forceなので、履歴が分岐していれば拒否される。ロックは消さない。"
                    ));
                    return Ok(None);
                }
                let hint = if self.options.engine_lock {
                    "既定のロック確認に失敗したので、main は送らない。"
                } else {
                    "--no-engine-lock でも、読めないロックがあるときは送らない。送るには --allow-locked-push が必要。"
                };
                self.stop_lock(
                    report,
                    "lock-unknown",
                    "unknown",
                    &format!("ロックを確認できないので、main は送らない: {err} {hint}"),
                )?;
                return Ok(Some(report.clone()));
            }
        };
        let Some(view) = view else {
            report.lock_state = "free".to_string();
            report.lock_oid.clear();
            return Ok(None);
        };
        let ours = view
            .body
            .as_ref()
            .is_some_and(|body| body.owner == self.options.install_id);
        if ours {
            report.lock_state = "mine".to_string();
            report.lock_oid = view.oid.clone();
            return Ok(None);
        }
        if bypass {
            let host = view
                .body
                .as_ref()
                .map(|body| body.host.as_str())
                .unwrap_or("不明なPC");
            report.lock_oid = view.oid.clone();
            report.lock_state = match &view.body {
                Some(body)
                    if heartbeat_is_stale(&body.heartbeat_at, self.options.stale_after_ms) =>
                {
                    "stale-suspected".to_string()
                }
                Some(_) => "other".to_string(),
                None => "unknown".to_string(),
            };
            report.messages.push(format!(
                "警告: {host} がロック中（{}）だが、--allow-locked-push が指定されたので main を送る。非forceなので、履歴が分岐していれば拒否される。ロックは消さない。",
                view.oid
            ));
            return Ok(None);
        }
        if view.body.is_none() {
            report.lock_oid = view.oid.clone();
            let hint = if self.options.engine_lock {
                "既定のロック確認では、中身が読めないロックを置き換えない。"
            } else {
                "--no-engine-lock でも送らない。送るには --allow-locked-push が必要。"
            };
            self.stop_lock(
                report,
                "lock-unknown",
                "unknown",
                &format!("ロックの中身が読めないので、置き換えず main は送らない。{hint}"),
            )?;
            return Ok(Some(report.clone()));
        }
        self.stop_other(report, &view)?;
        if !self.options.engine_lock {
            report.messages.push(
                "--no-engine-lock でも相手のロック中は main を送らない。送るには --allow-locked-push が必要。"
                    .to_string(),
            );
            self.persist_from(report, false, report.ahead > 0)?;
        }
        Ok(Some(report.clone()))
    }

    fn ensure_lock_for_send(&self, report: &mut EngineReport) -> Result<Option<EngineReport>> {
        if !self.options.engine_lock {
            return Ok(None);
        }
        let id = self.lock_identity();
        let remembered = self.repo.remembered_lock_oid(&self.options.remote)?;
        let view = match self.repo.read_lock() {
            Ok(view) => view,
            Err(err) => {
                self.stop_lock(
                    report,
                    "lock-unknown",
                    "unknown",
                    &format!("ロックを確認できないので、main は送らない: {err}"),
                )?;
                return Ok(Some(report.clone()));
            }
        };
        match view {
            None => {
                if remembered.is_some() {
                    self.stop_lost(report, "ロックが消えている。main は送らない。")?;
                    return Ok(Some(report.clone()));
                }
                self.acquire_temporary(report, &id)
            }
            Some(view) => {
                let ours = view
                    .body
                    .as_ref()
                    .is_some_and(|body| body.owner == id.owner);
                if ours {
                    self.heartbeat_owned(report, &id, &view.oid)
                } else if remembered.is_some() {
                    self.stop_lost(
                        report,
                        "ロックは Lost。別の所有者になったので、main は送らない。",
                    )?;
                    Ok(Some(report.clone()))
                } else {
                    self.stop_other(report, &view)?;
                    Ok(Some(report.clone()))
                }
            }
        }
    }

    fn acquire_temporary(
        &self,
        report: &mut EngineReport,
        id: &LockIdentity,
    ) -> Result<Option<EngineReport>> {
        match self.repo.acquire_lock_expect_free(&self.options.remote, id) {
            Ok(handle) => {
                self.remember_mine(report, &handle.oid, true);
                report.steps.push("lock-acquire".to_string());
                Ok(None)
            }
            Err(err) if offline_text(&err) => {
                self.stop_lock(
                    report,
                    "lock-unknown",
                    "unknown",
                    &format!("ロックを確認できないので、main は送らない: {err}"),
                )?;
                Ok(Some(report.clone()))
            }
            Err(Error::LockHeld { detail }) => match self.repo.read_lock() {
                Ok(Some(view))
                    if view
                        .body
                        .as_ref()
                        .is_some_and(|body| body.owner == id.owner) =>
                {
                    self.heartbeat_owned(report, id, &view.oid)
                }
                Ok(Some(view)) => {
                    if detail.starts_with(LOST_LOCK_RACE) {
                        // Both PCs saw no lock and pushed. The other one won.
                        report.messages.push(format!("{LOST_LOCK_RACE}。"));
                    }
                    self.stop_other(report, &view)?;
                    Ok(Some(report.clone()))
                }
                Ok(None) => {
                    self.stop_lock(
                        report,
                        "lock-unknown",
                        "unknown",
                        "ロックの取得結果を読めないので、main は送らない。",
                    )?;
                    Ok(Some(report.clone()))
                }
                Err(err) => {
                    self.stop_lock(
                        report,
                        "lock-unknown",
                        "unknown",
                        &format!("ロックを確認できないので、main は送らない: {err}"),
                    )?;
                    Ok(Some(report.clone()))
                }
            },
            Err(err) => {
                self.stop_lock(
                    report,
                    "lock-ref-unsupported",
                    "unsupported",
                    &format!("独自 ref を push できないサーバーなので、main は送らない: {err}"),
                )?;
                Ok(Some(report.clone()))
            }
        }
    }

    fn heartbeat_owned(
        &self,
        report: &mut EngineReport,
        id: &LockIdentity,
        oid: &str,
    ) -> Result<Option<EngineReport>> {
        match self.repo.heartbeat_lock(&self.options.remote, id, oid) {
            Ok(handle) => {
                self.remember_mine(report, &handle.oid, report.lock_temporary);
                report.steps.push("lock-heartbeat".to_string());
                Ok(None)
            }
            Err(err) if offline_text(&err) => {
                self.stop_lock(
                    report,
                    "lock-unknown",
                    "unknown",
                    &format!("心拍を送れないので、main は送らない: {err}"),
                )?;
                Ok(Some(report.clone()))
            }
            Err(Error::LockHeld { .. }) => {
                self.stop_lost(report, "心拍が拒否された。ロックは Lost。main は送らない。")?;
                Ok(Some(report.clone()))
            }
            Err(err) => {
                self.stop_lock(
                    report,
                    "lock-unknown",
                    "unknown",
                    &format!("心拍の結果が不明なので、main は送らない: {err}"),
                )?;
                Ok(Some(report.clone()))
            }
        }
    }

    /// The other PC's name and last heartbeat, or nothing when the lock is
    /// free, ours, or unreadable.
    fn note_lock_owner(&self, report: &mut EngineReport, view: Option<&LockView>) {
        match view.and_then(|view| view.body.as_ref()) {
            Some(body) if body.owner != self.options.install_id => {
                report.lock_owner = Some(body.host.clone());
                report.lock_heartbeat_at = Some(body.heartbeat_at.clone());
            }
            _ => {
                report.lock_owner = None;
                report.lock_heartbeat_at = None;
            }
        }
    }

    fn remember_mine(&self, report: &mut EngineReport, oid: &str, temporary: bool) {
        report.lock_temporary = temporary;
        report.lock_oid = oid.to_string();
        report.release_oid = oid.to_string();
        report.lock_state = "mine".to_string();
    }

    fn confirm_lock(&self, report: &mut EngineReport) -> Result<bool> {
        if !self.options.engine_lock {
            return Ok(true);
        }
        let expected = report.lock_oid.clone();
        if expected.is_empty() {
            self.stop_lock(
                report,
                "lock-unknown",
                "unknown",
                "自分のロック OID が無いので、main は送らない。",
            )?;
            return Ok(false);
        }
        match self.repo.ls_remote("refs/vcc-git-sync/lock") {
            Ok(Some(current)) if current == expected => Ok(true),
            Ok(found) => {
                self.stop_lost(
                    report,
                    &format!(
                        "push直前の所有権確認でロックが一致しない（remote {}、期待 {expected}）。main は送らない。",
                        found.as_deref().unwrap_or("absent")
                    ),
                )?;
                Ok(false)
            }
            Err(err) => {
                self.stop_lock(
                    report,
                    "lock-unknown",
                    "unknown",
                    &format!("push直前にロックを読めないので、main は送らない: {err}"),
                )?;
                Ok(false)
            }
        }
    }

    fn stop_other(&self, report: &mut EngineReport, view: &LockView) -> Result<()> {
        report.lock_oid = view.oid.clone();
        self.note_lock_owner(report, Some(view));
        report.git_push_attempted = false;
        if let Some(body) = &view.body {
            if heartbeat_is_stale(&body.heartbeat_at, self.options.stale_after_ms) {
                report.phase = "stale-suspected".to_string();
                report.lock_state = "stale-suspected".to_string();
                report.messages.push(format!(
                    "期限切れ疑い（StaleSuspected）。{} の応答が途絶えています。自動では奪取しない。",
                    body.host
                ));
            } else {
                report.phase = "locked".to_string();
                report.lock_state = "other".to_string();
                report
                    .messages
                    .push(format!("{} が使用中。main は送らない。", body.host));
            }
        } else {
            report.phase = "lock-unknown".to_string();
            report.lock_state = "unknown".to_string();
            report
                .messages
                .push("ロックの中身が読めないので、置き換えず main は送らない。".to_string());
        }
        self.persist_from(report, false, report.ahead > 0)
    }

    fn stop_lost(&self, report: &mut EngineReport, message: &str) -> Result<()> {
        // Read before `stop_lock` rewrites the session flags.
        let prev = self.load_persisted();
        let was_session = prev.session_lock || prev.session_handoff;
        self.repo.forget_remembered_lock()?;
        report.lock_temporary = false;
        report.release_pending = false;
        if was_session {
            report.messages.push(message.to_string());
            self.stop_lock(report, "lock-lost", "lost", SESSION_LOST_TEXT)?;
            // A session lock (held while Unity was open, or handed to the
            // push after it closed) was taken: the work stays here, and
            // nothing is sent until the user acts (§6.3).
            let mut state = self.load_persisted();
            state.session_lock = false;
            state.session_handoff = false;
            state.session_lock_lost = true;
            write_json(&self.state_path(), &state)
        } else {
            self.stop_lock(report, "lock-lost", "lost", message)
        }
    }

    fn stop_lock(
        &self,
        report: &mut EngineReport,
        phase: &str,
        state: &str,
        message: &str,
    ) -> Result<()> {
        report.phase = phase.to_string();
        report.lock_state = state.to_string();
        report.git_push_attempted = false;
        report.pushed = false;
        report.messages.push(message.to_string());
        self.persist_from(report, false, report.ahead > 0)
    }

    fn release_after_send(&self, report: &mut EngineReport) -> Result<()> {
        if report.lock_temporary || report.release_pending {
            self.try_release(report)?;
        }
        Ok(())
    }

    fn release_if_idle(&self, report: &mut EngineReport) -> Result<()> {
        if report.release_pending || report.lock_temporary {
            self.try_release(report)?;
        }
        Ok(())
    }

    fn retry_release_if_pending(&self, report: &mut EngineReport) -> Result<()> {
        if report.release_pending {
            self.try_release(report)?;
        }
        Ok(())
    }

    fn try_release(&self, report: &mut EngineReport) -> Result<()> {
        let id = self.lock_identity();
        let expect = if !report.release_oid.is_empty() {
            report.release_oid.clone()
        } else if !report.lock_oid.is_empty() {
            report.lock_oid.clone()
        } else if let Some(oid) = self.repo.remembered_lock_oid(&self.options.remote)? {
            oid
        } else {
            report.release_pending = false;
            report.lock_temporary = false;
            return Ok(());
        };
        match self.repo.release_lock(&self.options.remote, &id, &expect) {
            Ok(()) => {
                report.release_pending = false;
                report.lock_temporary = false;
                report.release_oid.clear();
                report.lock_oid.clear();
                report.lock_state = "free".to_string();
                report.messages.push("ロックを解放しました。".to_string());
            }
            Err(err) if offline_text(&err) => {
                report.release_pending = true;
                report.release_oid = expect;
                report.lock_state = "mine".to_string();
                report.messages.push(RELEASE_PENDING_TEXT.to_string());
            }
            Err(err) => {
                report.release_pending = false;
                report.lock_temporary = false;
                report.messages.push(format!(
                    "ロックは解放しませんでした。ほかのロックは消しません: {err}"
                ));
            }
        }
        Ok(())
    }

    fn note_release_phase(&self, report: &mut EngineReport) -> Result<()> {
        if !report.release_pending {
            return Ok(());
        }
        if matches!(report.phase.as_str(), "synced" | "idle" | "") {
            report.phase = "release-pending".to_string();
            report.synced = false;
            if !report
                .messages
                .iter()
                .any(|message| message == RELEASE_PENDING_TEXT)
            {
                report.messages.push(RELEASE_PENDING_TEXT.to_string());
            }
            self.persist_from(report, false, false)?;
        }
        Ok(())
    }

    fn fill_refs(&self, report: &mut EngineReport) -> Result<()> {
        report.head = self.repo.try_rev_parse("HEAD")?;
        report.origin = self.repo.try_rev_parse("refs/remotes/origin/main")?;
        Ok(())
    }

    /// Replace the persisted lock view with what the remote has now.
    /// A missing ref becomes `free` with an empty oid. This does not acquire,
    /// release, or change a sticky phase. A stale `locked` phase is cleared
    /// only when the ref is gone, so the caller can compute the real phase.
    fn refresh_displayed_lock(&self, report: &mut EngineReport) {
        let _ = self.refresh_displayed_lock_returning(report);
    }

    fn refresh_displayed_lock_returning(
        &self,
        report: &mut EngineReport,
    ) -> Result<Option<LockView>> {
        let read = self.repo.read_lock();
        if let Ok(view) = &read {
            self.note_lock_owner(report, view.as_ref());
        }
        match &read {
            Ok(None) => {
                report.lock_state = "free".to_string();
                report.lock_oid.clear();
                if matches!(
                    report.phase.as_str(),
                    "locked" | "stale-suspected" | "lock-unknown"
                ) {
                    report.phase.clear();
                }
            }
            Ok(Some(view)) => {
                report.lock_oid = view.oid.clone();
                let ours = view
                    .body
                    .as_ref()
                    .is_some_and(|body| body.owner == self.options.install_id);
                if ours {
                    report.lock_state = "mine".to_string();
                } else if let Some(body) = &view.body {
                    if heartbeat_is_stale(&body.heartbeat_at, self.options.stale_after_ms) {
                        report.lock_state = "stale-suspected".to_string();
                    } else {
                        report.lock_state = "other".to_string();
                    }
                } else {
                    report.lock_state = "unknown".to_string();
                }
            }
            Err(_) => {
                if matches!(
                    report.lock_state.as_str(),
                    "other" | "mine" | "stale-suspected"
                ) {
                    report.lock_state = "unknown".to_string();
                    report.lock_oid.clear();
                }
            }
        }
        read
    }

    fn observe_lock(&self, report: &mut EngineReport) -> Result<()> {
        if !self.options.engine_lock {
            self.refresh_displayed_lock(report);
            return Ok(());
        }
        let read = self.repo.read_lock();
        self.apply_observed_lock(report, read)
    }

    fn apply_observed_lock(
        &self,
        report: &mut EngineReport,
        read: Result<Option<LockView>>,
    ) -> Result<()> {
        let sticky = matches!(
            report.phase.as_str(),
            "paused-conflict"
                | "open-unsynced"
                | "pending-push"
                | "offline"
                | "resolve-failed"
                | "lfs-incomplete"
                | "sent-resolve-incomplete"
                | "lock-lost"
                | "lock-ref-unsupported"
                | "release-pending"
                | "no-remote-main"
        );
        if let Ok(view) = &read {
            self.note_lock_owner(report, view.as_ref());
        }
        match read {
            Ok(None) => {
                report.lock_state = "free".to_string();
                report.lock_oid.clear();
            }
            Ok(Some(view)) => {
                report.lock_oid = view.oid.clone();
                let ours = view
                    .body
                    .as_ref()
                    .is_some_and(|body| body.owner == self.options.install_id);
                if ours {
                    report.lock_state = "mine".to_string();
                } else if let Some(body) = &view.body {
                    if heartbeat_is_stale(&body.heartbeat_at, self.options.stale_after_ms) {
                        report.lock_state = "stale-suspected".to_string();
                        if !sticky {
                            report.phase = "stale-suspected".to_string();
                            report.synced = false;
                            if !report
                                .messages
                                .iter()
                                .any(|message| message.contains("自動では奪取しない"))
                            {
                                report.messages.push(format!(
                                    "期限切れ疑い（StaleSuspected）。{} の応答が途絶えています。自動では奪取しない。",
                                    body.host
                                ));
                            }
                        }
                    } else {
                        report.lock_state = "other".to_string();
                        if !sticky {
                            report.phase = "locked".to_string();
                            report.synced = false;
                            if !report
                                .messages
                                .iter()
                                .any(|message| message.contains("使用中"))
                            {
                                report.messages.push(format!(
                                    "{} が使用中。main は自動では送らない。",
                                    body.host
                                ));
                            }
                        }
                    }
                } else {
                    report.lock_state = "unknown".to_string();
                    if !sticky {
                        report.phase = "lock-unknown".to_string();
                        report.synced = false;
                        report.messages.push(
                            "ロックの中身が読めないので、置き換えず main は送らない。".to_string(),
                        );
                    }
                }
            }
            Err(err) => {
                report.lock_state = "unknown".to_string();
                report.lock_oid.clear();
                if !sticky {
                    report.phase = "lock-unknown".to_string();
                    report.synced = false;
                    report.messages.push(format!("ロックを読めない: {err}"));
                }
            }
        }
        Ok(())
    }

    fn stop_if_remote_has_no_main(
        &self,
        report: &mut EngineReport,
    ) -> Result<(Option<EngineReport>, bool)> {
        self.repo.ensure_origin(&self.options.remote)?;
        match self.repo.ls_remote("refs/heads/main") {
            Ok(None) => {
                report.phase = "no-remote-main".to_string();
                report.synced = false;
                report.messages.push(
                    "リモートに main がまだ無い。pull は何もしない。初回の送信は push。"
                        .to_string(),
                );
                let n = self.unpushed_commits()?;
                report.unpushed = n;
                report.ahead = n;
                if n > 0 {
                    report
                        .messages
                        .push(format!("未送信の commit が {n} 件ある。"));
                }
                if self.repo.dirty()? {
                    report
                        .messages
                        .push("未コミットの変更はそのまま残す。".to_string());
                }
                self.refresh_displayed_lock(report);
                Ok((Some(report.clone()), false))
            }
            Ok(Some(_)) => Ok((None, true)),
            Err(err) if offline_text(&err) => Ok((None, false)),
            Err(err) => Err(err),
        }
    }

    fn note_unpushed(&self, report: &mut EngineReport) -> Result<()> {
        let n = self.unpushed_commits()?;
        report.unpushed = n;
        report.ahead = n;
        if n > 0
            && !report
                .messages
                .iter()
                .any(|message| message.contains("未送信の commit"))
        {
            report
                .messages
                .push(format!("未送信の commit が {n} 件ある。"));
        }
        Ok(())
    }

    fn unpushed_commits(&self) -> Result<u32> {
        if self.repo.try_rev_parse("HEAD")?.is_none() {
            return Ok(0);
        }
        if self
            .repo
            .try_rev_parse("refs/remotes/origin/main")?
            .is_some()
        {
            let (_behind, ahead) = self.repo.counts()?;
            return Ok(ahead);
        }
        let out = self.repo.run_ok(&["rev-list", "--count", "HEAD"])?;
        Ok(out.stdout.trim().parse().unwrap_or(0))
    }

    fn offline_or_err(
        &self,
        err: Error,
        report: &mut EngineReport,
        pending: bool,
    ) -> Result<EngineReport> {
        if matches!(err, Error::UnityInterrupted { .. }) {
            return self.mark_open(report, "fetch");
        }
        if offline_text(&err) {
            if self.options.engine_lock {
                if report.lock_state != "mine" {
                    report.lock_state = "unknown".to_string();
                }
                if !report
                    .messages
                    .iter()
                    .any(|message| message.contains("ロック所有権を確認できない"))
                {
                    report
                        .messages
                        .push("ロック所有権を確認できない。自動では main を送らない。".to_string());
                }
            }
            report.phase = if pending {
                "pending-push".to_string()
            } else {
                "offline".to_string()
            };
            if let Ok((behind, ahead)) = self.repo.counts() {
                report.behind = behind;
                report.ahead = ahead;
            }
            if let Ok(n) = self.unpushed_commits() {
                report.unpushed = n;
            }
            report.messages.push(format!("offline: {err}"));
            report
                .messages
                .push("ローカルのファイルと commit は残す。".to_string());
            self.persist_from(report, false, pending)?;
            return Ok(report.clone());
        }
        Err(err)
    }

    fn finish_status(&self, report: &mut EngineReport) -> Result<()> {
        let _ = self.finish_status_returning_lock(report)?;
        Ok(())
    }

    fn finish_status_returning_lock(
        &self,
        report: &mut EngineReport,
    ) -> Result<Result<Option<LockView>>> {
        self.fill_refs(report)?;
        let lock = self.refresh_displayed_lock_returning(report);
        if report.origin.is_some() && report.head.is_some() {
            if let Ok((behind, ahead)) = self.repo.counts() {
                report.behind = behind;
                report.ahead = ahead;
                report.unpushed = ahead;
            }
        } else if let Ok(n) = self.unpushed_commits() {
            report.unpushed = n;
        }
        let mut porcelain_cache = None;
        let lfs = self.repo.lfs_restore_status_cached(&mut porcelain_cache)?;
        report.lfs_state = if !lfs.lfs_available {
            "unavailable".to_string()
        } else if lfs.complete {
            "complete".to_string()
        } else {
            "incomplete".to_string()
        };
        if !lfs.complete {
            report
                .messages
                .push(format!("LfsIncomplete: {}", lfs.detail));
        }
        // A broken `Packages/*.json` must not turn a finished push or pull
        // into an error: the report keeps `pushed`/`merged`, and the phase
        // says the restore could not be checked (like a missing folder).
        let (missing, unreadable) = match missing_locked(self.repo.path()) {
            Ok(missing) => (missing, None),
            Err(err) => (Vec::new(), Some(err)),
        };
        let vrc_ok = self.vrc_available();
        if report.resolve_state.is_empty() {
            if unreadable.is_some() {
                report.resolve_state = PACKAGES_UNREADABLE.to_string();
            } else if missing.is_empty() {
                report.resolve_state = if vrc_ok {
                    "not-needed".to_string()
                } else {
                    "missing-vrc-get".to_string()
                };
            } else if vrc_ok {
                report.resolve_state = "needed".to_string();
            } else {
                report.resolve_state = "missing-vrc-get".to_string();
            }
        }
        if !vrc_ok
            && !report
                .messages
                .iter()
                .any(|message| message.contains("vrc-get"))
        {
            report
                .messages
                .push("vrc-get が PATH にありません。".to_string());
        }
        if !missing.is_empty()
            && !report
                .messages
                .iter()
                .any(|message| message.contains("locked"))
        {
            report
                .messages
                .push(format!("locked のフォルダが無い: {}", missing.join(", ")));
        }
        let porcelain = match porcelain_cache {
            Some(text) => text,
            None => self.repo.status_porcelain_all()?,
        };
        let integrity = integrity::inspect_project_with_porcelain(
            &self.repo,
            self.options.large_file_bytes,
            &porcelain,
        )?;
        report.integrity_blocking = integrity.blocking;
        let terminal = matches!(
            report.phase.as_str(),
            "open-unsynced"
                | "paused-conflict"
                | "pending-push"
                | "offline"
                | "resolve-failed"
                | "lock-unknown"
                | "lock-lost"
                | "lock-ref-unsupported"
                | "stale-suspected"
                | "locked"
                | "release-pending"
        );
        report.synced = report.head.is_some()
            && report.ahead == 0
            && report.behind == 0
            && report.origin.is_some()
            && !self.repo.porcelain_has_real_change(&porcelain)?
            && lfs.complete
            && missing.is_empty()
            && unreadable.is_none()
            && !integrity.blocking
            && !terminal;
        if report.synced {
            report.phase = "synced".to_string();
            self.persist_from(report, false, false)?;
        } else if !terminal {
            report.phase = if !lfs.complete {
                "lfs-incomplete".to_string()
            } else if !missing.is_empty() || unreadable.is_some() {
                let sent =
                    report.pushed || self.load_persisted().phase == "sent-resolve-incomplete";
                if sent && report.operation != "pull" {
                    "sent-resolve-incomplete".to_string()
                } else {
                    "resolve-failed".to_string()
                }
            } else if report.ahead > 0 {
                "pending-push".to_string()
            } else {
                "idle".to_string()
            };
            if report.phase == "sent-resolve-incomplete"
                && !report
                    .messages
                    .iter()
                    .any(|message| message.contains("送信は成功した"))
            {
                report
                    .messages
                    .push("送信は成功した。復元(resolve)は未完了。".to_string());
            }
            if let Some(err) = &unreadable {
                note_unreadable_packages(report, err, report.phase == "sent-resolve-incomplete");
            }
            self.persist_from(report, false, report.phase == "pending-push")?;
        } else {
            if let Some(err) = &unreadable {
                note_unreadable_packages(report, err, false);
            }
            self.persist_lock_view(report)?;
        }
        Ok(lock)
    }

    fn reapply_terminal(&self, report: &mut EngineReport) {
        let state = self.load_persisted();
        if state.open_unsynced {
            report.phase = "open-unsynced".to_string();
            report.synced = false;
        } else if state.conflict_branch.is_some() {
            report.phase = "paused-conflict".to_string();
            report.conflict_branch = state.conflict_branch.clone();
            report.conflict_pushed = state.conflict_pushed;
            report.synced = false;
        } else if state.release_pending {
            report.phase = "release-pending".to_string();
            report.synced = false;
            report.release_pending = true;
            report.release_oid = state.release_oid.clone();
            report.lock_temporary = state.lock_temporary;
            report.lock_state = state.lock_state.clone();
            report.lock_oid = state.lock_oid.clone();
        } else if matches!(
            state.phase.as_str(),
            "lock-unknown" | "lock-lost" | "lock-ref-unsupported" | "stale-suspected" | "locked"
        ) {
            report.phase = state.phase.clone();
            report.synced = false;
            report.lock_state = state.lock_state.clone();
            report.lock_oid = state.lock_oid.clone();
            report.lock_temporary = state.lock_temporary;
            report.release_oid = state.release_oid.clone();
        } else if state.pending_push {
            report.phase = "pending-push".to_string();
            report.synced = false;
        }
    }

    fn apply_persisted(&self, report: &mut EngineReport) {
        let state = self.load_persisted();
        report.phase = state.phase;
        report.conflict_branch = state.conflict_branch;
        report.conflict_pushed = state.conflict_pushed;
        if !state.message.is_empty() {
            report.messages.push(state.message);
        }
        if !state.resolve_state.is_empty() && report.resolve_state.is_empty() {
            report.resolve_state = state.resolve_state;
        }
        if !state.lfs_state.is_empty() && report.lfs_state.is_empty() {
            report.lfs_state = state.lfs_state;
        }
    }

    /// The saved state says the packages still need restoring, but every
    /// locked folder is there now (a `sync resolve` on its own, or vrc-get
    /// run by hand, filled them). The status looks again instead of
    /// repeating the old result, and the old message goes with it. The
    /// restore inside a pull is not affected: it sets its own result.
    fn forget_resolved_shortage(&self, report: &mut EngineReport) {
        if !resolve_shortage(&report.resolve_state) {
            return;
        }
        if !matches!(missing_locked(self.repo.path()), Ok(missing) if missing.is_empty()) {
            return;
        }
        let state = self.load_persisted();
        if !state.message.is_empty() && report.messages.last() == Some(&state.message) {
            report.messages.pop();
        }
        report.resolve_state.clear();
        if matches!(
            report.phase.as_str(),
            "resolve-failed" | "sent-resolve-incomplete"
        ) {
            report.phase.clear();
        }
    }

    fn replay_journal(&self, report: &mut EngineReport) -> Result<()> {
        let Some(journal) = self.load_journal()? else {
            return Ok(());
        };
        report.messages.push(format!(
            "ジャーナルが残っている: {} step {}",
            journal.operation, journal.step
        ));
        if journal.unity_interrupted {
            self.set_open(true)?;
            report.phase = "open-unsynced".to_string();
            return Ok(());
        }
        if !matches!(
            journal.step.as_str(),
            "git-push" | "lfs-push" | "fetch" | "push"
        ) {
            return Ok(());
        }
        match self.repo.fetch_main() {
            Ok(_) => {
                let origin = self.repo.try_rev_parse("refs/remotes/origin/main")?;
                if journal.head.is_some() && journal.head == origin {
                    report.messages.push(
                        "リモートの main はジャーナルの HEAD と一致する。push 済みとみなす。二重には送らない。"
                            .to_string(),
                    );
                    self.clear_pending_flag()?;
                    self.clear_journal()?;
                } else {
                    report.phase = "pending-push".to_string();
                    report.messages.push(
                        "未送信。recover は push しない。push を再実行すると送る。".to_string(),
                    );
                    self.persist_from(report, false, true)?;
                }
            }
            Err(err) if offline_text(&err) => {
                report.phase = "offline".to_string();
                report
                    .messages
                    .push("再点検の fetch に失敗した。ローカルの commit は残す。".to_string());
            }
            Err(err) => return Err(err),
        }
        Ok(())
    }

    fn divergence_known(&self, remote_has_main: bool) -> Result<Divergence> {
        if !remote_has_main {
            Ok(Divergence {
                behind: 0,
                ahead: u32::from(self.repo.try_rev_parse("HEAD")?.is_some()),
                remote_missing: true,
            })
        } else {
            let (behind, ahead) = self.repo.counts()?;
            Ok(Divergence {
                behind,
                ahead,
                remote_missing: false,
            })
        }
    }

    fn ensure_disk(&self) -> Result<()> {
        let free = free_bytes(self.repo.path())?;
        if free < self.options.disk_margin_bytes {
            return Err(Error::message(format!(
                "disk free {free} is below the margin {}",
                self.options.disk_margin_bytes
            )));
        }
        Ok(())
    }

    fn unity(&self, step: &str) -> bool {
        unity_lockfile_present(self.repo.path())
            || self
                .options
                .unity_probe
                .as_ref()
                .is_some_and(|probe| probe(step))
    }

    fn abort_during(&self, step: &str) -> impl FnMut() -> bool {
        let path = self.repo.path().to_path_buf();
        let probe = self.options.unity_probe.clone();
        let during = format!("during:{step}");
        move || unity_lockfile_present(&path) || probe.as_ref().is_some_and(|probe| probe(&during))
    }

    fn mark_open(&self, report: &mut EngineReport, step: &str) -> Result<EngineReport> {
        report.phase = "open-unsynced".to_string();
        report.synced = false;
        report.ready_to_launch = false;
        report.messages.push(format!(
            "同期の途中で Unity が開かれました。手順 {step} で止め、後続は実行していません。"
        ));
        self.note_journal(&report.operation, step, true)?;
        self.set_open(true)?;
        Ok(report.clone())
    }

    fn spawn_unity(&self, exe: &Path) -> Result<()> {
        let mut command = crate::process::command(exe);
        command
            .arg("-projectPath")
            .arg(self.repo.path())
            .stdin(Stdio::null());
        let status = if self.options.detach_unity {
            command.stdout(Stdio::null()).stderr(Stdio::null());
            let mut child = command.spawn().map_err(|err| Error::io(exe, err))?;
            // A launcher that fails at once is still reported. An editor
            // that keeps running is left alone and reaped when it exits.
            let deadline = std::time::Instant::now() + UNITY_EARLY_EXIT;
            loop {
                if let Some(status) = child.try_wait().map_err(|err| Error::io(exe, err))? {
                    break status;
                }
                if std::time::Instant::now() >= deadline {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        } else {
            command.status().map_err(|err| Error::io(exe, err))?
        };
        if status.success() {
            Ok(())
        } else {
            Err(Error::message(format!(
                "unity launcher exited with {status}"
            )))
        }
    }

    fn vrc_available(&self) -> bool {
        if let Some(program) = &self.options.vrc_get {
            return Path::new(program).is_file()
                || crate::process::command(program)
                    .arg("--version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false);
        }
        crate::process::command("vrc-get")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn note_journal(&self, operation: &str, step: &str, unity_interrupted: bool) -> Result<()> {
        let journal = Journal {
            v: 1,
            operation: operation.to_string(),
            step: step.to_string(),
            started_at: now_rfc3339(),
            head: self.repo.try_rev_parse("HEAD")?,
            origin_main: self.repo.try_rev_parse("refs/remotes/origin/main")?,
            remote: self.options.remote.clone(),
            host: self.options.host.clone(),
            install_id: self.options.install_id.clone(),
            unity_interrupted,
            conflict_branch: None,
            detail: String::new(),
        };
        write_json(&self.journal_path(), &journal)
    }

    fn clear_journal(&self) -> Result<()> {
        let path = self.journal_path();
        if path.is_file() {
            fs::remove_file(&path).map_err(|err| Error::io(&path, err))?;
        }
        Ok(())
    }

    fn load_journal(&self) -> Result<Option<Journal>> {
        let path = self.journal_path();
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|err| Error::io(&path, err))?;
        Ok(Some(serde_json::from_str(&text)?))
    }

    fn load_persisted(&self) -> Persisted {
        let path = self.state_path();
        let Ok(text) = fs::read_to_string(&path) else {
            return Persisted::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    fn persist_from(&self, report: &EngineReport, open: bool, pending: bool) -> Result<()> {
        // The session and auto-merge flags are not in the report. They stay
        // as long as what they describe is still there.
        let prev = self.load_persisted();
        let let_go = matches!(
            report.lock_state.as_str(),
            "free" | "lost" | "other" | "stale-suspected"
        );
        let state = Persisted {
            session_lock: prev.session_lock && !let_go,
            session_handoff: prev.session_handoff && !let_go,
            session_lock_lost: prev.session_lock_lost,
            auto_merge_retry: prev.auto_merge_retry && report.conflict_branch.is_some(),
            phase: report.phase.clone(),
            conflict_branch: report.conflict_branch.clone(),
            conflict_pushed: report.conflict_pushed,
            open_unsynced: open || report.phase == "open-unsynced",
            pending_push: pending || report.phase == "pending-push",
            message: report.messages.last().cloned().unwrap_or_default(),
            resolve_state: report.resolve_state.clone(),
            lfs_state: report.lfs_state.clone(),
            release_pending: report.release_pending,
            release_oid: report.release_oid.clone(),
            lock_temporary: report.lock_temporary,
            lock_state: report.lock_state.clone(),
            lock_oid: report.lock_oid.clone(),
        };
        write_json(&self.state_path(), &state)
    }

    fn persist_lock_view(&self, report: &EngineReport) -> Result<()> {
        let path = self.state_path();
        if !path.is_file() {
            return Ok(());
        }
        let mut state = self.load_persisted();
        state.lock_state = report.lock_state.clone();
        state.lock_oid = report.lock_oid.clone();
        write_json(&path, &state)
    }

    fn set_open(&self, open: bool) -> Result<()> {
        let mut state = self.load_persisted();
        state.open_unsynced = open;
        if !open && state.phase == "open-unsynced" {
            state.phase = "idle".to_string();
        }
        if open {
            state.phase = "open-unsynced".to_string();
        }
        write_json(&self.state_path(), &state)
    }

    fn clear_conflict(&self) -> Result<()> {
        let mut state = self.load_persisted();
        state.conflict_branch = None;
        state.conflict_pushed = false;
        state.pending_push = false;
        state.auto_merge_retry = false;
        state.phase = "idle".to_string();
        write_json(&self.state_path(), &state)
    }

    fn clear_pending_flag(&self) -> Result<()> {
        let mut state = self.load_persisted();
        state.pending_push = false;
        if state.phase == "pending-push" {
            state.phase = "idle".to_string();
        }
        write_json(&self.state_path(), &state)
    }

    fn clear_our_index_lock(&self) {
        let path = self.repo.git_dir().join("index.lock");
        let _ = fs::remove_file(path);
    }

    fn journal_path(&self) -> PathBuf {
        self.repo
            .git_dir()
            .join("vcc-git-sync")
            .join("journal.json")
    }

    fn state_path(&self) -> PathBuf {
        self.repo.git_dir().join("vcc-git-sync").join("state.json")
    }

    fn conflict_files(&self) -> Result<Vec<ConflictPath>> {
        let base = self.repo.merge_base_main()?;
        let local_diff = self.repo.diff_name_status_no_renames(&base, "HEAD")?;
        let remote_diff = self
            .repo
            .diff_name_status_no_renames(&base, "refs/remotes/origin/main")?;
        let local_map = parse_name_status(&local_diff)?;
        let remote_map = parse_name_status(&remote_diff)?;
        let mut paths: Vec<String> = local_map.keys().chain(remote_map.keys()).cloned().collect();
        paths.sort();
        paths.dedup();
        let local_tree = if local_map.values().any(|code| code != "D") {
            self.repo.tree_entries("HEAD")?
        } else {
            BTreeMap::new()
        };
        let remote_tree = if remote_map.values().any(|code| code != "D") {
            self.repo.tree_entries("refs/remotes/origin/main")?
        } else {
            BTreeMap::new()
        };
        let mut blob_oids = Vec::new();
        for path in &paths {
            for (map, tree) in [(&local_map, &local_tree), (&remote_map, &remote_tree)] {
                if let Some(code) = map.get(path) {
                    if code != "D" {
                        if let Some(entry) = tree.get(path) {
                            if entry.is_regular_file() {
                                blob_oids.push(entry.oid.clone());
                            }
                        }
                    }
                }
            }
        }
        blob_oids.sort();
        blob_oids.dedup();
        let blob_meta = self.repo.blobs_size_and_lfs(&blob_oids)?;
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let local = match local_map.get(&path) {
                Some(code) => Some(self.path_change_cached(
                    "HEAD",
                    &path,
                    code,
                    true,
                    &local_tree,
                    &blob_meta,
                )?),
                None => None,
            };
            let remote = match remote_map.get(&path) {
                Some(code) => Some(self.path_change_cached(
                    "refs/remotes/origin/main",
                    &path,
                    code,
                    false,
                    &remote_tree,
                    &blob_meta,
                )?),
                None => None,
            };
            let conflict = match (&local, &remote) {
                (Some(left), Some(right)) => left.identity != right.identity,
                _ => false,
            };
            files.push(ConflictPath {
                path,
                conflict,
                local: local.map(SideChange::into_public),
                remote: remote.map(SideChange::into_public),
            });
        }
        Ok(files)
    }

    fn path_change_cached(
        &self,
        rev: &str,
        path: &str,
        code: &str,
        local_side: bool,
        tree: &BTreeMap<String, crate::git_ops::TreeEntry>,
        blob_meta: &std::collections::HashMap<String, (u64, bool)>,
    ) -> Result<SideChange> {
        let kind = kind_label(code)?;
        let touched = self
            .repo
            .last_commit_touching(rev, path)?
            .ok_or_else(|| Error::message(format!("コミットが見つからない: {path}")))?;
        let (identity, size, lfs) = if kind == "削除" {
            (None, None, false)
        } else {
            let entry = tree
                .get(path)
                .ok_or_else(|| Error::message(format!("ツリーに無い: {path}")))?;
            if entry.mode == "120000" || entry.mode == "160000" {
                return Err(Error::message(format!(
                    "symlink と gitlink はファイル選択の対象にしない: {path}"
                )));
            }
            if !entry.is_regular_file() {
                return Err(Error::message(format!(
                    "通常ファイルではないので選ばない: {path} mode {}",
                    entry.mode
                )));
            }
            let &(size, lfs) = blob_meta
                .get(&entry.oid)
                .ok_or_else(|| Error::message(format!("blob のサイズを読めない: {path}")))?;
            (
                Some((entry.mode.clone(), entry.oid.clone())),
                Some(size),
                lfs,
            )
        };
        let mtime = if local_side && kind != "削除" {
            worktree_mtime(&self.repo.path().join(path))
        } else {
            None
        };
        Ok(SideChange {
            change: PathChange {
                host: host_from_subject(&touched.subject),
                kind: kind.to_string(),
                commit: touched.oid,
                message: touched.subject,
                committed_at: touched.committed_at,
                mtime,
                size,
                lfs,
            },
            identity,
        })
    }

    fn per_file_edits(&self, files: &[ConflictPath], plan: &str) -> Result<Vec<IndexEdit>> {
        let mut chosen: BTreeMap<String, String> = BTreeMap::new();
        for item in parse_plan(plan)? {
            if item.path.is_empty() || !path_ok(&item.path) {
                return Err(Error::message(format!("プランのパスが不正: {}", item.path)));
            }
            if item.take != "local" && item.take != "remote" {
                return Err(Error::message(format!(
                    "take は local か remote: {}",
                    item.path
                )));
            }
            if chosen.insert(item.path.clone(), item.take).is_some() {
                return Err(Error::message(format!("プランのパスが重複: {}", item.path)));
            }
        }
        let known: BTreeMap<&str, &ConflictPath> = files
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();
        for path in chosen.keys() {
            if !known.contains_key(path.as_str()) {
                return Err(Error::message(format!(
                    "プランのパスが競合一覧に無い: {path}"
                )));
            }
        }
        let mut edits = Vec::new();
        for file in files {
            let default = if file.conflict {
                None
            } else if file.local.is_some() {
                Some("local")
            } else {
                Some("remote")
            };
            let take = match chosen.get(&file.path) {
                Some(take) => take.as_str(),
                None => default.ok_or_else(|| {
                    Error::message(format!("プランに無い競合ファイル: {}", file.path))
                })?,
            };
            let rev = if take == "local" {
                "HEAD"
            } else {
                "refs/remotes/origin/main"
            };
            let change = if take == "local" {
                file.local.as_ref()
            } else {
                file.remote.as_ref()
            };
            let Some(change) = change else {
                continue;
            };
            match change.kind.as_str() {
                "削除" => edits.push(IndexEdit::Remove {
                    path: file.path.clone(),
                }),
                "追加" | "変更" => {
                    let blob = self
                        .repo
                        .ls_tree_file(rev, &file.path)?
                        .ok_or_else(|| Error::message(format!("ツリーに無い: {}", file.path)))?;
                    edits.push(IndexEdit::Put {
                        mode: blob.mode,
                        oid: blob.oid,
                        path: file.path.clone(),
                    });
                }
                other => {
                    return Err(Error::message(format!(
                        "未対応の差分: {other} {}",
                        file.path
                    )));
                }
            }
        }
        Ok(edits)
    }
}

/// What [`Engine::send_merged_tree`] is finishing.
enum MergeKind {
    /// The user's per-file choice (§6.5 ④).
    PerFile,
    /// The safe auto-merge (§6.4). Counts of the other PC's paths taken in,
    /// and the manifest hashes before, to know whether resolve must run.
    Auto {
        changed: u32,
        deleted: u32,
        manifests: (Option<String>, Option<String>),
    },
}

struct Divergence {
    behind: u32,
    ahead: u32,
    remote_missing: bool,
}

pub fn occupy_engine_lock(repo: &Path, entered: Arc<Barrier>, release: Arc<Barrier>) -> Result<()> {
    require_sync_target(repo)?;
    let opened = Repo::open(repo)?;
    let dir = opened.git_dir().join("vcc-git-sync");
    fs::create_dir_all(&dir).map_err(|err| Error::io(&dir, err))?;
    let path = dir.join("engine.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| Error::io(&path, err))?;
    let mut lock = fd_lock::RwLock::new(file);
    let guard = lock.try_write().map_err(|_| Error::Busy)?;
    entered.wait();
    release.wait();
    drop(guard);
    Ok(())
}

/// `resolve_state` when `Packages/manifest.json` or `vpm-manifest.json`
/// cannot be parsed, so nobody can tell which VPM folders are missing.
pub const PACKAGES_UNREADABLE: &str = "packages-unreadable";

/// Says, once and last, that the package files are broken. The last message
/// is what the app's notice shows, so it also says whether `main` was sent.
fn note_unreadable_packages(report: &mut EngineReport, err: &Error, sent: bool) {
    const MARK: &str = "Packages のファイルを読めません";
    report.messages.retain(|message| !message.contains(MARK));
    let done = if sent {
        "送信は済んでいます。"
    } else {
        ""
    };
    report.messages.push(format!(
        "{done}{MARK}（JSON が壊れています）。ファイルを直すまで、VPM パッケージがそろっているかを確かめられません。詳細: {err}"
    ));
}

fn missing_locked(project: &Path) -> Result<Vec<String>> {
    let report = classify_packages(project)?;
    let mut missing = Vec::new();
    for entry in &report.packages {
        if entry.class != "vpm" {
            continue;
        }
        if !project.join("Packages").join(&entry.name).is_dir() {
            missing.push(entry.name.clone());
        }
    }
    missing.sort();
    missing.dedup();
    Ok(missing)
}

fn manifest_hashes(project: &Path) -> Result<(Option<String>, Option<String>)> {
    Ok((
        hash_opt(&project.join("Packages").join("vpm-manifest.json"))?,
        hash_opt(&project.join("Packages").join("packages-lock.json"))?,
    ))
}

fn hash_opt(path: &Path) -> Result<Option<String>> {
    if path.is_file() {
        Ok(Some(sha256_file(path)?))
    } else {
        Ok(None)
    }
}

struct SideChange {
    change: PathChange,
    /// `None` is a deletion. Otherwise the mode and blob oid on that side.
    identity: Option<(String, String)>,
}

impl SideChange {
    fn into_public(self) -> PathChange {
        self.change
    }
}

#[derive(Debug, Deserialize)]
struct PlanFile {
    path: String,
    take: String,
}

#[derive(Debug, Deserialize)]
struct PlanDoc {
    choices: Vec<PlanFile>,
}

fn parse_plan(text: &str) -> Result<Vec<PlanFile>> {
    let trimmed = crate::strip_bom(text).trim();
    if trimmed.is_empty() {
        return Err(Error::message("プランが空"));
    }
    if trimmed.starts_with('[') {
        Ok(serde_json::from_str(trimmed)?)
    } else {
        let doc: PlanDoc = serde_json::from_str(trimmed)?;
        Ok(doc.choices)
    }
}

fn parse_name_status(text: &str) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Some((code, path)) = line.split_once('\t') else {
            return Err(Error::message(format!("差分の行を読めない: {line}")));
        };
        if !path_ok(path) {
            return Err(Error::message(format!("差分のパスが不正: {path}")));
        }
        kind_label(code)?;
        map.insert(path.to_string(), code.to_string());
    }
    Ok(map)
}

fn kind_label(code: &str) -> Result<&'static str> {
    match code {
        "A" => Ok("追加"),
        "M" => Ok("変更"),
        "D" => Ok("削除"),
        other => Err(Error::message(format!("未対応の差分: {other}"))),
    }
}

fn path_ok(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['-', '/'])
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn host_from_subject(subject: &str) -> String {
    restore::describe(subject).1
}

fn worktree_mtime(path: &Path) -> Option<String> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(format_unix_seconds(secs as i64))
}

fn format_name_status(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    let total = lines.len();
    let truncated = total > 40;
    if truncated {
        lines.truncate(40);
    }
    let mut out = String::new();
    if lines.is_empty() {
        out.push_str("（なし）\n");
    }
    for line in lines {
        let (kind, path) = line.split_once('\t').unwrap_or(("?", line));
        let label = match kind {
            "A" => "追加（復元）",
            "D" => "削除",
            "M" => "変更",
            other => other,
        };
        out.push_str(label);
        out.push_str(": ");
        out.push_str(path);
        out.push('\n');
    }
    if truncated {
        out.push_str(&format!("他 {} 件。全件はログに残す。\n", total - 40));
    }
    out
}

fn is_non_fast_forward_push(err: &Error) -> bool {
    let Error::Git { output, .. } = err else {
        return false;
    };
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        let rejected = lower.contains("! [rejected]") || lower.contains("! [remote rejected]");
        if rejected
            && (lower.contains("(fetch first)")
                || lower.contains("(non-fast-forward)")
                || lower.contains("(incorrect old value provided)")
                || lower.contains("(先にフェッチ")
                || lower.contains("(早送りできません)"))
        {
            return true;
        }
        (lower.contains("cannot lock ref 'refs/heads/main': is at ")
            && lower.contains(" but expected "))
            || lower.contains("cannot lock ref 'refs/heads/main': reference already exists")
    })
}

fn offline_text(err: &Error) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    [
        "could not read from remote",
        "unable to access",
        "failed to connect",
        "connection refused",
        "does not appear to be a git repository",
        "not a git repository",
        "repository not found",
        "could not resolve host",
        "no such file or directory",
        "the requested url returned error",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
    }
    let text = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = fs::File::create(&tmp).map_err(|err| Error::io(&tmp, err))?;
        file.write_all(text.as_bytes())
            .map_err(|err| Error::io(&tmp, err))?;
    }
    fs::rename(&tmp, path).map_err(|err| Error::io(path, err))?;
    Ok(())
}

fn free_bytes(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        let bytes = path.as_os_str().as_encoded_bytes();
        let c_path = std::ffi::CString::new(bytes)
            .map_err(|_| Error::message("disk check path contains a nul"))?;
        let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(Error::io(path, std::io::Error::last_os_error()));
        }
        // statvfs field widths differ by platform: both are u64 on Linux,
        // but f_bavail is u32 on macOS. Widen both before multiplying.
        #[allow(clippy::unnecessary_cast)]
        let unit = stat.f_frsize as u64;
        #[allow(clippy::unnecessary_cast)]
        let blocks = stat.f_bavail as u64;
        Ok(blocks.saturating_mul(unit))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut avail = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(Error::io(path, std::io::Error::last_os_error()))
        } else {
            Ok(avail)
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetDiskFreeSpaceExW(
        lpDirectoryName: *const u16,
        lpFreeBytesAvailableToCaller: *mut u64,
        lpTotalNumberOfBytes: *mut u64,
        lpTotalNumberOfFreeBytes: *mut u64,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::OperationQueue;

    #[test]
    fn queue_keeps_one_request_of_each_kind() {
        let mut queue = OperationQueue::default();
        queue.push("pull");
        queue.push("pull");
        queue.push("push");
        queue.push("pull");
        assert_eq!(queue.pending(), &["pull".to_string(), "push".to_string()]);
        let running = queue.start_next().unwrap();
        assert_eq!(running, "pull");
        queue.push("pull");
        queue.push("push");
        assert_eq!(queue.pending(), &["push".to_string()]);
        queue.finish();
        assert_eq!(queue.start_next().as_deref(), Some("push"));
    }

    #[test]
    fn per_file_plan_accepts_an_object_or_an_array() {
        let object = super::parse_plan(
            r#"{"choices":[{"path":"shared.txt","take":"local"},{"path":"only-a.txt","take":"remote"}]}"#,
        )
        .unwrap();
        let array = super::parse_plan(
            r#"[{"path":"shared.txt","take":"local"},{"path":"only-a.txt","take":"remote"}]"#,
        )
        .unwrap();
        assert_eq!(object.len(), 2);
        assert_eq!(object[0].take, array[0].take);
        assert_eq!(
            super::host_from_subject("auto: pc-b 20261104T000000Z (+1/-0 files)"),
            "pc-b"
        );
        assert!(super::host_from_subject("manual commit").is_empty());
        assert_eq!(
            super::host_from_subject("auto: conflict-save pc-a 20261104T000000Z"),
            "pc-a"
        );
        assert_eq!(
            super::host_from_subject("auto: recover local pc-a 20261104T000000Z parent x"),
            "pc-a"
        );
        assert_eq!(
            super::host_from_subject("import: pc-a (vcc-git-sync)"),
            "pc-a"
        );
        assert!(super::parse_plan("").is_err());
        assert!(super::parse_plan("not-json").is_err());
    }

    #[test]
    fn a_plan_file_saved_with_a_utf8_bom_is_read() {
        let array = super::parse_plan("\u{feff}[{\"path\":\"shared.txt\",\"take\":\"local\"}]\r\n")
            .unwrap();
        assert_eq!(array.len(), 1);
        assert_eq!(array[0].path, "shared.txt");
        let object = super::parse_plan(
            "\u{feff}{\"choices\":[{\"path\":\"shared.txt\",\"take\":\"remote\"}]}\r\n",
        )
        .unwrap();
        assert_eq!(object[0].take, "remote");
    }

    #[test]
    fn non_fast_forward_push_matches_rejections_only() {
        let git_err = |text: &str| crate::Error::Git {
            status: 1,
            output: text.to_string(),
        };
        for raw in [
            "stderr: ! [rejected]        main -> main (fetch first)",
            "stderr: ! [rejected]        main -> main (non-fast-forward)",
            "stderr: ! [remote rejected] main -> main (non-fast-forward)",
            "stderr: ! [remote rejected] main -> main (incorrect old value provided)",
            "stderr: remote: error: cannot lock ref 'refs/heads/main': is at 0123456789abcdef0123456789abcdef01234567 but expected 89abcdef0123456789abcdef0123456789abcdef",
            "stderr: remote: error: cannot lock ref 'refs/heads/main': reference already exists",
            "stderr: ! [rejected]        main -> main (先にフェッチしてください)",
            "stderr: ! [rejected]        main -> main (早送りできません)",
        ] {
            assert!(super::is_non_fast_forward_push(&git_err(raw)), "{raw}");
        }
        for raw in [
            "stderr: fatal: Authentication failed for 'https://forgejo.example.test/alice/p.git/'",
            "stderr: fatal: could not read from remote repository",
            "stderr: ! [remote rejected] main -> main (pre-receive hook declined)",
            "stderr: ! [remote rejected] main -> main (protected branch hook declined)",
            "stderr: remote: server policy rejected\n ! [remote rejected] main -> main (hook declined)",
            "stderr: remote: please fetch first before retrying",
            "stderr: error: cannot lock ref 'refs/heads/main': Unable to create '/tmp/remote.git/refs/heads/main.lock': File exists.",
        ] {
            assert!(!super::is_non_fast_forward_push(&git_err(raw)), "{raw}");
        }
        assert!(!super::is_non_fast_forward_push(&crate::Error::Message(
            "! [rejected] main -> main (fetch first)".to_string(),
        )));
    }
}
