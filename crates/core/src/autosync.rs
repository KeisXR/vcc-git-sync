// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Automatic sync for projects whose switch is on (M3b).
//!
//! [`ProjectSyncer`] is a small state machine around one [`Engine`]. It does
//! not own a clock or a thread: callers pass `now`, so tests drive debounce
//! and the pull interval without sleeping. [`SyncHub`] owns the syncers, the
//! file watchers, and a worker thread for the resident app.
//!
//! Rules, all of which come from DESIGN §0, §4.4 and §22:
//!
//! - A change starts a debounce timer. When the tree has been quiet for
//!   `debounce`, one `push` runs. The engine commits, fetches, checks the
//!   lock, and sends `main` without force. If the remote moved first, the
//!   syncer pulls and then sends.
//! - A pull runs every `pull_interval`. A pull never runs while changes wait
//!   for their push, so the engine's local commit stays in the push path.
//! - While Unity is open (the `Temp/UnityLockfile` or the probe), nothing
//!   runs: no pull, no commit, no push. The dirty mark is kept. When Unity
//!   closes, the next tick treats it as a change, so the push goes out then.
//! - The engine lock is always on. There is no bypass here. A foreign or
//!   unreadable lock leaves the change local and raises a lock notice.
//! - A conflict pauses the project until the user picks files (or the CLI
//!   resolves it). Offline and lock states retry after `retry`.
//! - Notices are raised once per state change, not once per tick. What was
//!   said is kept in [`AnnouncedNotices`], which the app keeps across hub
//!   restarts (settings saved, start again), so a restart does not say it
//!   again (2026-12-04).
//! - While Unity is open this PC holds the session lock and sends its
//!   heartbeat (DESIGN §6.3, 2026-12-04). When another PC held the lock as
//!   Unity opened, or the lock was lost meanwhile, closing Unity records the
//!   work locally and sends nothing on its own.
//! - A conflict found while Unity is open is announced only after it
//!   closes, and only when the safe auto-merge (§6.4) could not take both
//!   sides. Another PC's conflict branch is announced once, without pausing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::engine::{Engine, EngineOptions, EngineReport, SessionLock, PACKAGES_UNREADABLE};
use crate::error::{Error, Result};
use crate::failure_text::{self, FailureCause};
use crate::git_ops::unity_lockfile_present;
use crate::missing_tool::MissingTool;
use crate::pathsafe::path_key;
use crate::redact::redact;
use crate::timefmt::now_rfc3339;
use crate::unity::{
    classify, Freshness, ProcessView, UnityEvidence, UnityMonitor, UnityVerdict, CRASH_GRACE,
    IDLE_TTL, WATCH_TTL,
};

const MISSING_TEXT: &str = "プロジェクトのフォルダが見つかりません（移動・削除された可能性があります）。同期を一時停止しました。一覧で新しい場所を指定するか、一覧から外してください。ファイルとサーバーのデータは消していません。";

const OFFLINE_PUSH_TEXT: &str = "変更はこのPCに残してあります。つながったら自動で送ります。";

/// Only the periodic pull failed; this PC has nothing to send.
const OFFLINE_PULL_TEXT: &str =
    "最新の内容を取得できませんでした。このPCに送る変更はありません。つながったら自動で取得します。";

const CRASH_TEXT: &str = "Unity は動いていませんが、Temp/UnityLockfile が残っているため同期を止めています。プロジェクトを一度開いて閉じると再開します。";

/// Top-level folders that never carry user work. Changes there do not start a push.
const IGNORED_DIRS: &[&str] = &[
    ".git",
    "Library",
    "Temp",
    "Logs",
    "obj",
    "Build",
    "Builds",
    "MemoryCaptures",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AutoSettings {
    pub debounce_seconds: u64,
    pub pull_interval_seconds: u64,
    pub retry_seconds: u64,
    /// Forgejo base URL and user name for the token screen. Not secret.
    /// The token itself lives only in the OS credential store.
    pub server_url: String,
    pub username: String,
    /// Where a project from the server is cloned by default (M4). Empty
    /// means `~/vcc-git-sync-projects` (`%USERPROFILE%` on Windows).
    pub clone_root: String,
    /// "同期して Unity を起動" で使う Unity: an editor executable, a macOS
    /// `.app`, or a Unity Hub editors folder. Empty means the Hub default
    /// folder, searched by the project's version (`editor::find_editor`).
    pub unity_path: String,
    /// Server URLs the user allowed for plain `http://` although they are
    /// not on the LAN by their address or name (`transport::token_transport`).
    /// Written only by the token screen.
    pub plain_http_allowed: Vec<String>,
}

impl Default for AutoSettings {
    fn default() -> Self {
        Self {
            debounce_seconds: 20,
            pull_interval_seconds: 600,
            retry_seconds: 60,
            server_url: String::new(),
            username: String::new(),
            clone_root: String::new(),
            unity_path: String::new(),
            plain_http_allowed: Vec::new(),
        }
    }
}

/// The longest wait any of the timing settings may ask for (one week).
/// `settings.json` can be edited by hand or come from the host unchecked; a
/// huge value would overflow `Instant + Duration`, which panics.
pub const MAX_TIMING_SECONDS: u64 = 7 * 24 * 60 * 60;

impl AutoSettings {
    pub fn debounce(&self) -> Duration {
        Duration::from_secs(self.debounce_seconds.clamp(1, MAX_TIMING_SECONDS))
    }

    pub fn pull_interval(&self) -> Duration {
        Duration::from_secs(self.pull_interval_seconds.clamp(1, MAX_TIMING_SECONDS))
    }

    pub fn retry(&self) -> Duration {
        Duration::from_secs(self.retry_seconds.clamp(1, MAX_TIMING_SECONDS))
    }

    /// `settings.json` next to `config.toml`. A missing or unreadable file gives the defaults.
    pub fn load(config_path: &Path) -> Self {
        fs::read_to_string(settings_path(config_path))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_path: &Path) -> Result<()> {
        let path = settings_path(config_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
        }
        let text = serde_json::to_string_pretty(self)?;
        fs::write(&path, format!("{text}\n")).map_err(|err| Error::io(&path, err))
    }
}

pub fn settings_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("settings.json")
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NoticeKind {
    Conflict,
    Lock,
    Offline,
    Error,
    /// Another PC saved its side of a conflict to a branch on the server
    /// (DESIGN §6.4 step 6). This PC is not paused and has nothing to do.
    /// `key` is the branch. Added 2026-12-04.
    #[serde(rename = "peer-conflict")]
    PeerConflict,
}

/// Put before the pause text when a pending "終わったら起動" ends because
/// the project paused for a reason the user must handle (DESIGN §10.1).
pub const WAIT_LAUNCH_CANCELLED_TEXT: &str = "Unity の自動起動は中止しました。";

const PEER_CONFLICT_TITLE: &str = "相手の PC で競合が起きました";

/// How long the session lock and "終わったら起動" wait between steps
/// (DESIGN §6.3, §10.1). Tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTiming {
    /// Between two heartbeats of the session lock while Unity is open.
    pub heartbeat: Duration,
    /// Between two looks at the lock while a launch waits for another PC.
    pub wait_launch_poll: Duration,
    /// How long a session lock may be held while Unity stays closed (a
    /// launch whose Unity never opened, an app that stopped meanwhile)
    /// before it goes back to the next push.
    pub launch_grace: Duration,
}

impl Default for SessionTiming {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(5 * 60),
            wait_launch_poll: Duration::from_secs(10),
            launch_grace: Duration::from_secs(120),
        }
    }
}

/// The last notice said for each project, by the project's path key. The
/// app keeps one and hands it to every hub it starts, so a restart of the
/// hub does not repeat a notice (DESIGN §22, 2026-12-04). A new store (a
/// new app process) says an unresolved state once again.
#[derive(Clone, Default)]
pub struct AnnouncedNotices(Arc<Mutex<BTreeMap<String, (NoticeKind, String)>>>);

impl AnnouncedNotices {
    pub fn new() -> Self {
        Self::default()
    }

    /// The key a project's notices are kept under.
    pub fn key_for(path: &Path) -> String {
        path_key(path).unwrap_or_else(|_| path.display().to_string())
    }

    /// Forget what was said about a project (it was resolved).
    pub fn clear(&self, path: &Path) {
        self.clear_key(&Self::key_for(path));
    }

    /// What was said last about a project, as `(kind, key)`.
    pub fn last(&self, path: &Path) -> Option<(NoticeKind, String)> {
        self.get(&Self::key_for(path))
    }

    fn get(&self, key: &str) -> Option<(NoticeKind, String)> {
        self.0.lock().ok().and_then(|map| map.get(key).cloned())
    }

    fn set(&self, key: &str, marker: (NoticeKind, String)) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(key.to_string(), marker);
        }
    }

    fn clear_key(&self, key: &str) {
        if let Ok(mut map) = self.0.lock() {
            map.remove(key);
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SyncNotice {
    /// The folder name, for display. When the project could not be started
    /// it is the whole path, as before.
    pub project: String,
    /// The project folder, spelled like the registry row's `path` and
    /// [`ProjectStatus::path`], so an embedder can find the row even when
    /// two projects share a folder name. Added 2026-12-03.
    pub path: String,
    pub kind: NoticeKind,
    /// What the notice is about within its kind: the state (`paused-conflict`,
    /// `offline-push`, ...), or the branch for `peer-conflict`. Added 2026-12-04.
    pub key: String,
    pub title: String,
    pub message: String,
    pub at: String,
}

/// What the UI shows for one project.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProjectStatus {
    pub path: String,
    pub name: String,
    /// `starting`, `idle`, `waiting`, `unity-running`, `paused-conflict`,
    /// `paused-open-unsynced`, `paused-missing` (the folder is gone),
    /// `unity-crash-suspected`, `offline`, `locked`, `waiting-launch` (a
    /// launch waits for another PC's lock), or `error`.
    pub state: String,
    pub phase: String,
    pub message: String,
    pub dirty: bool,
    pub unity_running: bool,
    /// What says Unity is open: `""`, `lockfile`, `process`, or `both`.
    pub unity_source: String,
    /// `ok`, `unavailable` (the process listing failed), or `off` (not in use).
    pub unity_process_check: String,
    pub last_run: Option<String>,
    pub last_ok: Option<String>,
    /// The PC that holds the lock, when it is another PC (DESIGN §6.3).
    /// Added 2026-12-04, like the three fields after it.
    pub lock_owner: Option<String>,
    /// That PC's last heartbeat (UTC, RFC 3339).
    pub lock_heartbeat_at: Option<String>,
    /// That heartbeat is older than the stale limit (stale-suspected).
    pub lock_stale: bool,
    /// The other PC's lock commit, set with `lock_owner` (`locked` or
    /// `stale-suspected`) and cleared when the lock is free or this PC's.
    /// The `observed_oid` for `AppService::takeover_lock`. Added 2026-12-04.
    pub lock_oid: Option<String>,
    /// A launch waits for the other PC to let go (`state` is `waiting-launch`).
    pub waiting_launch: bool,
    /// An operation that can fix what stopped the sync. `names`: names that
    /// are one file on Windows or macOS (`AppService::name_repair_view`).
    /// Set by `AppService::statuses`. Added 2026-12-13.
    #[serde(default)]
    pub repair: Option<String>,
}

/// What one tick did. Tests read `ran`; the app reads `notices`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tick {
    pub ran: Vec<String>,
    pub notices: Vec<SyncNotice>,
    /// `(path, key)` of earlier `peer-conflict` notices that are over (the
    /// other PC's branch reached `main` or was deleted).
    pub retract: Vec<(String, String)>,
}

/// The session lock while Unity is open (one Unity session).
#[derive(Debug, Default)]
struct UnitySession {
    /// The opening was handled (the lock was asked for).
    open: bool,
    /// This PC holds the session lock.
    held: bool,
    /// Another PC held the lock when Unity opened.
    foreign: bool,
    /// A heartbeat found the lock taken or gone.
    lost: bool,
    /// The lock was not taken yet (the engine was busy, the server could
    /// not be reached, or the lock could not be read): ask again while
    /// Unity stays open.
    acquire_pending: bool,
    /// Not before this time (after a failure that was not "busy").
    next_acquire: Option<Instant>,
    next_heartbeat: Option<Instant>,
}

/// "終わったら起動": a launch waiting for another PC's lock (DESIGN §10.1).
#[derive(Debug, Clone)]
struct WaitLaunch {
    editor: PathBuf,
    host: String,
    known: Option<String>,
    next_poll: Instant,
}

/// Why automatic sending waits after Unity closed (the work is committed locally).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockHold {
    /// The session lock was lost while Unity was open. Waits for the user.
    Lost,
    /// Another PC held the lock while Unity was open here. Waits until it is free.
    Foreign,
}

pub struct ProjectSyncer {
    engine: Engine,
    path: PathBuf,
    name: String,
    settings: AutoSettings,
    unity_probe: Option<crate::engine::UnityProbe>,
    unity_monitor: Option<Arc<UnityMonitor>>,
    last_lockfile: bool,
    stale_since: Option<Instant>,
    dirty: bool,
    last_change: Option<Instant>,
    next_pull: Instant,
    retry_at: Option<Instant>,
    paused: Option<String>,
    was_unity: bool,
    announced: AnnouncedNotices,
    notice_key: String,
    status: ProjectStatus,
    options: EngineOptions,
    timing: SessionTiming,
    session: UnitySession,
    hold: Option<LockHold>,
    next_hold_check: Instant,
    /// A conflict was found while Unity was open; say it after Unity closed.
    conflict_notice_pending: bool,
    wait: Option<WaitLaunch>,
    next_peer_scan: Instant,
    /// Since when a session lock is held while Unity is closed.
    orphan_since: Option<Instant>,
    /// [`Self::wake`] was called and has not acted yet (Unity still open).
    woken: bool,
    /// The next Unity check reads the process list afresh (set by a wake).
    fresh_probe: bool,
    /// Optional real-time progress sink attached to background sync cycles.
    progress: Option<crate::progress::ProgressSink>,
}

impl ProjectSyncer {
    /// The engine lock stays on. This type has no way to turn it off.
    pub fn new(
        path: &Path,
        options: EngineOptions,
        settings: AutoSettings,
        now: Instant,
    ) -> Result<Self> {
        let options = options.engine_lock(true).allow_locked_push(false);
        let unity_probe = options.unity_probe.clone();
        let unity_monitor = options.unity_monitor.clone();
        let engine = Engine::open(path, options.clone())?;
        let hold = engine.session_lock_lost().then_some(LockHold::Lost);
        // The first cycle always runs (it sends unsent commits and checks
        // the remote), but nobody saved anything just because the syncer
        // started (switch on, settings saved, app start). Only real
        // uncommitted changes wait for the quiet time and show "waiting".
        let saved = engine.has_worktree_changes().unwrap_or(true);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let status = ProjectStatus {
            path: path.display().to_string(),
            name: name.clone(),
            state: "starting".to_string(),
            phase: String::new(),
            message: String::new(),
            dirty: false,
            unity_running: false,
            unity_source: String::new(),
            unity_process_check: if unity_monitor.is_some() { "ok" } else { "off" }.to_string(),
            last_run: None,
            last_ok: None,
            lock_owner: None,
            lock_heartbeat_at: None,
            lock_stale: false,
            lock_oid: None,
            waiting_launch: false,
            repair: None,
        };
        Ok(Self {
            engine,
            path: path.to_path_buf(),
            name,
            settings,
            unity_probe,
            unity_monitor,
            last_lockfile: false,
            stale_since: None,
            dirty: true,
            last_change: saved.then_some(now),
            next_pull: now,
            retry_at: None,
            paused: None,
            was_unity: false,
            announced: AnnouncedNotices::new(),
            notice_key: AnnouncedNotices::key_for(path),
            status,
            options,
            timing: SessionTiming::default(),
            session: UnitySession::default(),
            hold,
            next_hold_check: now,
            conflict_notice_pending: false,
            wait: None,
            next_peer_scan: now,
            orphan_since: None,
            woken: false,
            fresh_probe: false,
            progress: None,
        })
    }

    /// Installs a real-time progress callback for background sync cycles.
    pub fn with_progress_hook(mut self, hook: crate::progress::ProgressSink) -> Self {
        self.progress = Some(hook);
        self
    }

    fn start_sync_progress(
        &self,
        initial_message: &str,
    ) -> (
        Option<crate::progress::ProgressContext>,
        crate::progress::OperationGuard,
    ) {
        let ctx = self.progress.as_ref().map(|sink| {
            crate::progress::ProgressContext::new("sync", Arc::clone(sink))
                .with_project(self.path.display().to_string())
                .with_background(true)
        });
        let guard = crate::progress::OperationGuard::start(ctx.as_ref(), initial_message);
        (ctx, guard)
    }

    /// Replace the session lock and wait-launch intervals.
    pub fn with_timing(mut self, timing: SessionTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Share what was announced with earlier syncers of the same app.
    pub fn with_announced(mut self, announced: AnnouncedNotices) -> Self {
        self.announced = announced;
        self
    }

    /// "終わったら起動" (DESIGN §10.1): look at the lock every
    /// `wait_launch_poll`, and when the other PC let go, run the normal
    /// launch (pull, then `editor`). `host` is the PC waited for, when known.
    /// Cancelled by [`Self::cancel_wait_launch`], by Unity opening here, or
    /// when the syncer goes away (stop, switch-off).
    ///
    /// Refused (`false`, nothing waits) while the project is paused for a
    /// real conflict or interrupted sync: the launch would refuse it too,
    /// and the row keeps showing the pause. A deferred safe auto-merge is
    /// allowed to wait.
    pub fn start_wait_launch(
        &mut self,
        editor: PathBuf,
        host: Option<String>,
        now: Instant,
    ) -> bool {
        if let Some(paused) = self.paused.clone() {
            if !self.waiting_for_auto_merge() {
                self.wait = None;
                self.status.waiting_launch = false;
                self.show_paused(&paused);
                return false;
            }
        }
        self.wait = Some(WaitLaunch {
            editor,
            host: host.unwrap_or_default(),
            known: None,
            next_poll: now,
        });
        self.show_waiting();
        true
    }

    pub fn cancel_wait_launch(&mut self) {
        if self.wait.take().is_some() {
            self.status.waiting_launch = false;
            if self.status.state == "waiting-launch" {
                self.status.state = "idle".to_string();
                self.status.message = "起動の待機をやめました。".to_string();
            }
        }
    }

    pub fn waiting_launch(&self) -> bool {
        self.wait.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn status(&self) -> &ProjectStatus {
        &self.status
    }

    pub fn is_paused(&self) -> bool {
        self.paused.is_some()
    }

    /// A file changed. Resets the quiet timer.
    pub fn mark_dirty(&mut self, now: Instant) {
        self.dirty = true;
        self.last_change = Some(now);
        self.status.dirty = true;
    }

    /// Watcher events are hints: checkout and EOL refresh also write files.
    /// Keep pending changes/retries, but ignore writes while paused (such as
    /// conflict apply or recovery) and do not start a new debounce for a
    /// clean worktree immediately after a successful push, pull, or resolve.
    pub fn on_watch_event(&mut self, now: Instant) {
        if self.paused.is_some() {
            return;
        }
        if self.dirty || self.engine.has_worktree_changes().unwrap_or(true) {
            self.mark_dirty(now);
        }
    }

    /// The conflict (or pause / restore) was resolved outside `tick`.
    pub fn resolved(&mut self, now: Instant) {
        self.paused = None;
        self.announced.clear_key(&self.notice_key);
        self.conflict_notice_pending = false;
        if self.hold.take().is_some() {
            let _ = self.engine.clear_session_lock_lost();
        }
        self.retry_at = None;
        self.dirty = false;
        self.last_change = None;
        self.status.dirty = false;
        self.next_pull = now;
        show_resolved(&mut self.status);
    }

    /// Look at the project now instead of waiting (an editor plugin said
    /// Unity just closed or opened, or the user asked). The next tick reads
    /// the process list afresh and, once Unity is closed, runs the normal
    /// cycle at once: the remaining quiet time, the pull interval and the
    /// retry wait are skipped, nothing else. Unity detection, the engine
    /// lock and a pause still decide; a paused project only has its pause
    /// re-checked (read-only). While Unity is open the wake stays pending
    /// and acts on the first tick after it closed; once the lockfile is
    /// gone, the process list is read again every [`WATCH_TTL`] instead of
    /// every [`IDLE_TTL`] until then.
    pub fn wake(&mut self) {
        self.woken = true;
        self.fresh_probe = true;
    }

    /// Lockfile first; the process listing only adds evidence. Without a
    /// monitor this is the old rule: lockfile or the injected probe.
    fn observe_unity(&mut self) -> UnityVerdict {
        let lockfile = unity_lockfile_present(&self.path);
        let fresh = std::mem::take(&mut self.fresh_probe);
        let changed = lockfile != self.last_lockfile;
        self.last_lockfile = lockfile;
        let Some(monitor) = self.unity_monitor.clone() else {
            let probed = self.unity_probe.as_ref().is_some_and(|probe| probe("auto"));
            return match (lockfile, probed) {
                (true, true) => UnityVerdict::Open(UnityEvidence::Both),
                (true, false) => UnityVerdict::Open(UnityEvidence::Lockfile),
                (false, true) => UnityVerdict::Open(UnityEvidence::Process),
                (false, false) => UnityVerdict::Closed,
            };
        };
        let freshness = if changed || fresh {
            Freshness::Fresh
        } else if self.woken && !lockfile {
            // A wake waits only for the process to exit (an editor plugin
            // calls it while Unity is quitting): look as often as during a
            // sync step, not every idle TTL. Not while the lockfile is there.
            Freshness::Within(WATCH_TTL)
        } else {
            Freshness::Within(IDLE_TTL)
        };
        let view = monitor.view(freshness);
        self.status.unity_process_check = if view == ProcessView::Unavailable {
            "unavailable"
        } else {
            "ok"
        }
        .to_string();
        classify(lockfile, view)
    }

    pub fn tick(&mut self, now: Instant) -> Tick {
        let mut tick = Tick::default();
        if !self.path.is_dir() {
            // Paused(フォルダなし), DESIGN §10A.6. No Git runs on a missing tree.
            self.status.state = "paused-missing".to_string();
            self.status.message = MISSING_TEXT.to_string();
            self.announce(
                NoticeKind::Error,
                "paused-missing",
                "フォルダが見つかりません",
                MISSING_TEXT,
                &mut tick,
            );
            return tick;
        }
        let verdict = self.observe_unity();
        self.status.unity_running = verdict != UnityVerdict::Closed;
        self.status.unity_source = match verdict {
            UnityVerdict::Open(UnityEvidence::Process) => "process",
            UnityVerdict::Open(UnityEvidence::Both) => "both",
            UnityVerdict::Open(UnityEvidence::Lockfile) | UnityVerdict::LockfileOnly => "lockfile",
            UnityVerdict::Closed => "",
        }
        .to_string();
        if verdict != UnityVerdict::LockfileOnly {
            self.stale_since = None;
            if self
                .announced
                .get(&self.notice_key)
                .is_some_and(|(_, key)| key == "unity-crash-suspected")
            {
                self.announced.clear_key(&self.notice_key);
            }
        }
        match verdict {
            UnityVerdict::Closed => {}
            UnityVerdict::Open(evidence) => {
                self.was_unity = true;
                self.orphan_since = None;
                if self.wait.is_some() {
                    // Opened here by hand: nothing to wait for any more.
                    self.cancel_wait_launch();
                }
                self.status.state = "unity-running".to_string();
                self.status.message = match evidence {
                    UnityEvidence::Process => {
                        "Unity のプロセスを検出しました。閉じるまで同期しません。"
                    }
                    UnityEvidence::Lockfile if self.status.unity_process_check == "unavailable" => {
                        "Unity が開いている可能性があります（プロセス一覧を取得できず、Temp/UnityLockfile だけで判定しています）。Unity が動いていなければ、プロジェクトを一度開いて閉じてください。"
                    }
                    _ => "Unity が開いています。閉じるまで同期しません。",
                }
                .to_string();
                self.unity_session(now, &mut tick);
                return tick;
            }
            UnityVerdict::LockfileOnly => {
                self.was_unity = true;
                let since = *self.stale_since.get_or_insert(now);
                if now.duration_since(since) >= CRASH_GRACE {
                    self.status.state = "unity-crash-suspected".to_string();
                    self.status.message = CRASH_TEXT.to_string();
                    self.announce(
                        NoticeKind::Error,
                        "unity-crash-suspected",
                        "Unity の異常終了が疑われます",
                        CRASH_TEXT,
                        &mut tick,
                    );
                } else {
                    self.status.state = "unity-running".to_string();
                    self.status.message =
                        "Unity が開いています。閉じるまで同期しません。".to_string();
                    // Treated as open until the grace ends: the session lock
                    // is held. A suspected crash sends no heartbeat, so other
                    // PCs see the lock grow stale.
                    self.orphan_since = None;
                    if self.wait.is_some() {
                        self.cancel_wait_launch();
                    }
                    self.unity_session(now, &mut tick);
                }
                return tick;
            }
        }
        if self.was_unity {
            // Unity just closed. Whatever it wrote goes out now.
            self.was_unity = false;
            self.mark_dirty(now);
            if !self.close_session(now) {
                return tick;
            }
            if self.paused.as_deref() == Some("paused-conflict") {
                // A merge or a notice put off while Unity was open.
                self.next_pull = now;
            }
        }
        self.check_orphan_session(now);
        if self.wait.is_some() {
            let acted = self.poll_wait(now, &mut tick);
            if self.wait.is_some() {
                self.show_waiting();
            }
            if acted || !tick.ran.is_empty() {
                return tick;
            }
        }
        if self.hold.is_some() && !self.check_hold(now) {
            return tick;
        }
        let woken = std::mem::take(&mut self.woken);
        if let Some(paused) = self.paused.clone() {
            if self.status.state == "unity-running" {
                // Unity closed; the row shows the pause again.
                self.show_paused(&paused);
            }
            if woken || now >= self.next_pull {
                self.next_pull = now + self.settings.pull_interval();
                self.recheck_pause(now, &mut tick);
            }
            if self.paused.is_some() {
                if !self.cancel_wait_if_paused(&mut tick) && self.wait.is_some() {
                    self.show_waiting();
                }
            } else if let Some(wait) = self.wait.as_mut() {
                // The deferred auto-merge (or external recovery) cleared the
                // pause: check the lock and launch now instead of waiting
                // for the next poll.
                wait.next_poll = now;
                let _ = self.poll_wait(now, &mut tick);
                if self.wait.is_some() {
                    self.show_waiting();
                }
            }
            return tick;
        }
        if !woken && self.retry_at.is_some_and(|at| now < at) {
            return tick;
        }
        if woken && !self.dirty {
            // Changes the watcher may not have seen go out with this cycle.
            self.on_watch_event(now);
        }
        let quiet = woken
            || self
                .last_change
                .is_none_or(|at| now.duration_since(at) >= self.settings.debounce());
        if self.dirty {
            if !quiet {
                self.status.state = "waiting".to_string();
                self.status.message =
                    "保存が落ち着くまで待っています（まとめて送ります）。".to_string();
                self.show_waiting();
                return tick;
            }
            tick.ran.push("push".to_string());
            let (ctx, mut guard) = self.start_sync_progress("変更を送信中");
            let outcome = match ctx.as_ref() {
                Some(c) => self.engine.with_progress(Some(c.subtask())).push(),
                None => self.engine.push(),
            };
            self.handle(outcome, now, true, &mut tick, ctx.as_ref(), &mut guard);
            self.cancel_wait_if_paused(&mut tick);
            self.show_waiting();
            return tick;
        }
        if woken || now >= self.next_pull {
            tick.ran.push("pull".to_string());
            let (ctx, mut guard) = self.start_sync_progress("更新を確認中");
            let outcome = match ctx.as_ref() {
                Some(c) => self.engine.with_progress(Some(c.subtask())).pull(),
                None => self.engine.pull(),
            };
            self.handle(outcome, now, false, &mut tick, ctx.as_ref(), &mut guard);
            self.cancel_wait_if_paused(&mut tick);
        }
        self.show_waiting();
        tick
    }

    // -- Session lock while Unity is open (DESIGN §6.3) ---------------------

    /// Unity is open: ask for the session lock once, then send heartbeats.
    fn unity_session(&mut self, now: Instant, tick: &mut Tick) {
        let acquire_due =
            self.session.acquire_pending && self.session.next_acquire.is_none_or(|at| now >= at);
        if !self.session.open || acquire_due {
            self.session.open = true;
            self.session.acquire_pending = false;
            self.session.next_acquire = None;
            if self.paused.is_some() {
                // A paused project sends nothing; its lock is not asked for.
                return;
            }
            match self.engine.acquire_session_lock() {
                Ok(lock) => self.on_session_lock(&lock, now, tick),
                Err(Error::Busy) => self.session.acquire_pending = true,
                Err(err) => {
                    self.clear_lock_owner();
                    self.retry_acquire_later(now);
                    self.status.phase = "lock-unknown".to_string();
                    self.status.message = format!(
                        "Unity が開いています。ロックを確認できませんでした（{}）。閉じるまで同期しません。",
                        redact(&err.to_string())
                    );
                }
            }
            return;
        }
        if self.session.acquire_pending && self.session.next_acquire.is_some() {
            // Waiting to ask for the lock again (offline or unreadable).
            self.status.phase = "lock-unknown".to_string();
            self.status.message = ACQUIRE_RETRY_TEXT.to_string();
            return;
        }
        if self.session.held && self.session.next_heartbeat.is_some_and(|at| now >= at) {
            match self.engine.heartbeat_session_lock() {
                Ok(lock) if lock.state == "lost" => {
                    self.session.held = false;
                    self.session.lost = true;
                    self.session.next_heartbeat = None;
                    self.show_lost();
                    self.announce(
                        NoticeKind::Lock,
                        "lock-lost",
                        "ロックを失いました",
                        LOST_TEXT,
                        tick,
                    );
                }
                Ok(_) => self.session.next_heartbeat = Some(now + self.timing.heartbeat),
                Err(Error::Busy) => {}
                Err(_) => {
                    self.session.next_heartbeat =
                        Some(now + self.timing.heartbeat.min(self.settings.retry()))
                }
            }
        } else if self.session.lost {
            self.show_lost();
        } else if self.session.foreign {
            self.status.message = foreign_open_text(self.status.lock_owner.as_deref());
        }
    }

    fn on_session_lock(&mut self, lock: &SessionLock, now: Instant, tick: &mut Tick) {
        match lock.state.as_str() {
            "mine" => {
                self.session.held = true;
                self.session.next_heartbeat = Some(now + self.timing.heartbeat);
                self.clear_lock_owner();
            }
            "locked" | "stale-suspected" => {
                self.session.foreign = true;
                self.show_lock_owner(lock);
                let text = foreign_open_text(lock.owner_host.as_deref());
                self.status.message = text.clone();
                self.announce(
                    NoticeKind::Lock,
                    "session-locked",
                    "ほかのPCが編集中です",
                    &text,
                    tick,
                );
            }
            "off" => {}
            "offline" | "unknown" => {
                // Offline or unreadable: the lock is unknown, Unity is not
                // blocked. Asked for again while Unity stays open.
                self.clear_lock_owner();
                self.retry_acquire_later(now);
                self.status.phase = "lock-unknown".to_string();
                self.status.message = ACQUIRE_RETRY_TEXT.to_string();
            }
            _ => {
                // The server refuses the lock ref: asking again does not help.
                self.clear_lock_owner();
                self.status.phase = "lock-unknown".to_string();
                self.status.message =
                    "Unity が開いています。ロックを確認できませんでした（サーバーに届かないか、読めません）。閉じるまで同期しません。"
                        .to_string();
            }
        }
    }

    fn retry_acquire_later(&mut self, now: Instant) {
        self.session.acquire_pending = true;
        self.session.next_acquire = Some(now + self.timing.heartbeat.min(self.settings.retry()));
    }

    /// Unity closed. `false` when nothing may be sent automatically now.
    fn close_session(&mut self, now: Instant) -> bool {
        let session = std::mem::take(&mut self.session);
        if session.lost || session.foreign {
            // Recorded on this PC only; nothing is sent until the lock is ours.
            let committed = self.engine.switch_off_commit();
            self.dirty = false;
            self.last_change = None;
            self.status.dirty = false;
            self.retry_at = None;
            self.hold = Some(if session.lost {
                LockHold::Lost
            } else {
                LockHold::Foreign
            });
            self.next_hold_check = now + self.settings.retry();
            self.show_hold();
            if let Err(err) = committed {
                self.status.message = format!(
                    "{}（このPCへの記録に失敗しました: {}）",
                    self.status.message,
                    redact(&err.to_string())
                );
            }
            return false;
        }
        if session.held {
            let nothing_to_send = !self.engine.has_unsent_changes().unwrap_or(true);
            if self.paused.is_some() || nothing_to_send {
                let _ = self.engine.release_session_lock();
            } else {
                // The push after this sends, then lets go.
                let _ = self.engine.end_session_lock();
            }
        }
        true
    }

    /// A session lock held while Unity stayed closed for `launch_grace`
    /// (Unity never opened after a launch, or the app was restarted) goes
    /// back to the next push, which lets go of it.
    fn check_orphan_session(&mut self, now: Instant) {
        if !self.engine.session_lock_held() {
            self.orphan_since = None;
            return;
        }
        let since = *self.orphan_since.get_or_insert(now);
        if now.duration_since(since) >= self.timing.launch_grace {
            self.orphan_since = None;
            if self.engine.end_session_lock().unwrap_or(false) {
                self.mark_dirty(now);
                self.last_change = now.checked_sub(self.settings.debounce());
            }
        }
    }

    /// `true` when the hold is over and the normal cycle may run.
    fn check_hold(&mut self, now: Instant) -> bool {
        match self.hold {
            None => true,
            Some(LockHold::Lost) => {
                if self.engine.session_lock_lost() {
                    self.show_hold();
                    return false;
                }
                self.end_hold(now);
                true
            }
            Some(LockHold::Foreign) => {
                if !self.woken && now < self.next_hold_check {
                    self.show_hold();
                    return false;
                }
                self.next_hold_check = now + self.settings.retry();
                match self.engine.peek_remote_lock(None) {
                    Ok(lock) if matches!(lock.state.as_str(), "free" | "mine" | "off") => {
                        self.end_hold(now);
                        true
                    }
                    Ok(lock) if matches!(lock.state.as_str(), "locked" | "stale-suspected") => {
                        self.show_lock_owner(&lock);
                        self.show_hold();
                        false
                    }
                    _ => {
                        self.show_hold();
                        false
                    }
                }
            }
        }
    }

    fn end_hold(&mut self, now: Instant) {
        self.hold = None;
        self.clear_lock_owner();
        self.announced.clear_key(&self.notice_key);
        self.mark_dirty(now);
        self.last_change = now.checked_sub(self.settings.debounce());
    }

    fn show_hold(&mut self) {
        self.status.state = "locked".to_string();
        match self.hold {
            Some(LockHold::Lost) => {
                self.status.phase = "lock-lost".to_string();
                self.status.message = LOST_CLOSED_TEXT.to_string();
            }
            Some(LockHold::Foreign) => {
                self.status.phase = "locked".to_string();
                self.status.message = foreign_closed_text(self.status.lock_owner.as_deref());
            }
            None => {}
        }
    }

    fn show_lost(&mut self) {
        self.status.phase = "lock-lost".to_string();
        self.status.message = LOST_TEXT.to_string();
    }

    fn show_lock_owner(&mut self, lock: &SessionLock) {
        self.status.lock_owner = lock.owner_host.clone();
        self.status.lock_heartbeat_at = lock.heartbeat_at.clone();
        self.status.lock_stale = lock.state == "stale-suspected";
        self.status.lock_oid = lock.owner_host.as_ref().map(|_| lock.oid.clone());
    }

    fn clear_lock_owner(&mut self) {
        self.status.lock_owner = None;
        self.status.lock_heartbeat_at = None;
        self.status.lock_stale = false;
        self.status.lock_oid = None;
    }

    /// The other PC's lock as a report saw it (`lock_owner` set only then).
    fn show_report_lock(&mut self, report: &EngineReport) {
        self.status.lock_owner = report.lock_owner.clone();
        self.status.lock_heartbeat_at = report.lock_heartbeat_at.clone();
        self.status.lock_stale = report.phase == "stale-suspected";
        self.status.lock_oid = report
            .lock_owner
            .as_ref()
            .filter(|_| !report.lock_oid.is_empty())
            .map(|_| report.lock_oid.clone());
    }

    // -- "終わったら起動" (DESIGN §10.1) -------------------------------------

    /// The pause is only a safe auto-merge put off for a passing reason
    /// (another PC's lock, offline backup branch, ...), not a real conflict
    /// that waits for the user.
    fn waiting_for_auto_merge(&self) -> bool {
        self.paused.as_deref() == Some("paused-conflict") && self.engine.auto_merge_waiting()
    }

    /// End a pending wait-launch if the project is paused for a real reason
    /// (not a deferred safe auto-merge), and say why through the notice log.
    fn cancel_wait_if_paused(&mut self, tick: &mut Tick) -> bool {
        let Some(paused) = self.paused.clone() else {
            return false;
        };
        if self.waiting_for_auto_merge() {
            return false;
        }
        self.cancel_wait_for_pause(&paused, tick);
        true
    }

    fn cancel_wait_for_pause(&mut self, paused: &str, _tick: &mut Tick) {
        if self.wait.take().is_none() {
            return;
        }
        self.status.waiting_launch = false;
        self.show_paused(paused);
        // No notice of its own: the pause already raises its notice (conflict,
        // lock lost, open-unsynced), and a second OS notification for the same
        // moment would only interrupt. The row says the auto-open was dropped.
        self.status.message = format!("{WAIT_LAUNCH_CANCELLED_TEXT}{}", self.status.message);
    }

    /// Check the remote lock for a pending "終わったら起動". Returns `true`
    /// when this tick already handled the sync work (launched, or re-checked
    /// a deferred auto-merge pause) and `tick` should return.
    fn poll_wait(&mut self, now: Instant, tick: &mut Tick) -> bool {
        if self.cancel_wait_if_paused(tick) {
            return false;
        }
        let Some(mut wait) = self.wait.take() else {
            return false;
        };
        if now < wait.next_poll {
            self.wait = Some(wait);
            return false;
        }
        wait.next_poll = now + self.timing.wait_launch_poll;
        let lock = match self.engine.peek_remote_lock(wait.known.as_deref()) {
            Ok(lock) => lock,
            Err(_) => {
                self.wait = Some(wait);
                return false;
            }
        };
        match lock.state.as_str() {
            "locked" | "stale-suspected" => {
                if let Some(host) = &lock.owner_host {
                    wait.host = host.clone();
                }
                wait.known = Some(lock.oid.clone());
                self.show_lock_owner(&lock);
                self.wait = Some(wait);
                false
            }
            "free" | "mine" | "off" => {
                if self.paused.is_some() {
                    // The pause is a deferred safe auto-merge and the lock is
                    // free now: finish the merge before launching.
                    self.next_pull = now + self.settings.pull_interval();
                    self.recheck_pause(now, tick);
                    if self.paused.is_some() {
                        self.wait = Some(wait);
                        if !self.cancel_wait_if_paused(tick) {
                            if let Some(wait) = self.wait.as_mut() {
                                wait.known = None;
                            }
                        }
                        return true;
                    }
                    if matches!(self.status.phase.as_str(), "locked" | "stale-suspected") {
                        wait.known = None;
                        self.wait = Some(wait);
                        return true;
                    }
                }
                self.launch_now(wait, now, tick);
                true
            }
            // `unchanged`, offline, unreadable: look again later.
            _ => {
                self.wait = Some(wait);
                false
            }
        }
    }

    fn launch_now(&mut self, wait: WaitLaunch, now: Instant, tick: &mut Tick) {
        tick.ran.push("launch".to_string());
        self.status.last_run = Some(now_rfc3339());
        let options = self
            .options
            .clone()
            .unity_exe(wait.editor.clone())
            .detach_unity(true);
        let outcome = Engine::open(&self.path, options).and_then(|engine| engine.launch());
        match outcome {
            Ok(report) if report.ready_to_launch => {
                self.status.waiting_launch = false;
                self.clear_lock_owner();
                self.status.phase = report.phase.clone();
                self.status.state = "idle".to_string();
                self.status.message =
                    "ほかのPCの終了を確かめ、同期して Unity を起動しました。".to_string();
                self.status.last_ok = Some(now_rfc3339());
                self.dirty = false;
                self.status.dirty = false;
                self.last_change = None;
                self.next_pull = now + self.settings.pull_interval();
                self.orphan_since = Some(now);
            }
            Ok(report) if matches!(report.phase.as_str(), "locked" | "stale-suspected") => {
                // Another PC took it first: keep waiting.
                let mut wait = wait;
                wait.known = None;
                if let Some(host) = &report.lock_owner {
                    wait.host = host.clone();
                }
                self.show_report_lock(&report);
                self.wait = Some(wait);
            }
            Ok(report) => {
                self.status.waiting_launch = false;
                let reason = crate::service::launch_reason(&report);
                self.apply_report(&report, now, tick);
                if self.paused.is_some() {
                    if self.waiting_for_auto_merge() {
                        // Only a safe auto-merge put off: keep waiting, as
                        // `poll_wait` does (DESIGN §10.1).
                        let mut wait = wait;
                        wait.known = None;
                        self.wait = Some(wait);
                        self.status.waiting_launch = true;
                        self.show_waiting();
                    } else {
                        // The pause raises its own notice (conflict,
                        // open-unsynced); one OS notification is enough.
                        self.status.message =
                            format!("{WAIT_LAUNCH_CANCELLED_TEXT}{}", self.status.message);
                    }
                    return;
                }
                if self.status.state == "idle" {
                    self.status.state = "error".to_string();
                }
                self.status.message = format!("Unity を起動しませんでした。{reason}");
                let message = self.status.message.clone();
                self.announce(
                    NoticeKind::Error,
                    "wait-launch",
                    "Unity を起動できませんでした",
                    &message,
                    tick,
                );
            }
            Err(Error::Busy) => {
                let mut wait = wait;
                wait.next_poll = now;
                self.wait = Some(wait);
            }
            Err(err) => {
                self.status.waiting_launch = false;
                let text = format!(
                    "Unity を起動しませんでした（{}）。",
                    redact(&err.to_string())
                );
                self.status.state = "error".to_string();
                self.status.message = text.clone();
                self.announce(
                    NoticeKind::Error,
                    "wait-launch",
                    "Unity を起動できませんでした",
                    &text,
                    tick,
                );
            }
        }
    }

    fn show_waiting(&mut self) {
        let Some(wait) = &self.wait else {
            self.status.waiting_launch = false;
            return;
        };
        self.status.waiting_launch = true;
        self.status.state = "waiting-launch".to_string();
        self.status.message = waiting_text(&wait.host);
    }

    // -- Conflicts --------------------------------------------------------------

    /// Unity is open right now (lockfile, or a fresh look at the processes).
    fn unity_open_now(&self) -> bool {
        if unity_lockfile_present(&self.path) {
            return true;
        }
        match &self.unity_monitor {
            Some(monitor) => {
                classify(false, monitor.view(Freshness::Fresh)) != UnityVerdict::Closed
            }
            None => self.unity_probe.as_ref().is_some_and(|probe| probe("auto")),
        }
    }

    /// Other PCs' conflict branches, once per pull interval after a cycle
    /// that ended synced. The first look on a PC only records what is there.
    fn scan_peers(&mut self, now: Instant, tick: &mut Tick) {
        if now < self.next_peer_scan {
            return;
        }
        self.next_peer_scan = now + self.settings.pull_interval();
        let Ok(scan) = self.engine.peer_conflicts() else {
            return;
        };
        for peer in scan.new {
            let message = if peer.host.is_empty() {
                "相手の PC で競合が起き、変更は退避されています。相手の PC で解決すると、ここにも届きます。この PC では何もしなくて大丈夫です。".to_string()
            } else {
                format!(
                    "相手の PC（{}）で競合が起き、変更は退避されています。相手の PC で解決すると、ここにも届きます。この PC では何もしなくて大丈夫です。",
                    peer.host
                )
            };
            tick.notices.push(SyncNotice {
                project: self.name.clone(),
                path: self.status.path.clone(),
                kind: NoticeKind::PeerConflict,
                key: peer.branch,
                title: PEER_CONFLICT_TITLE.to_string(),
                message,
                at: now_rfc3339(),
            });
        }
        for branch in scan.resolved {
            tick.retract.push((self.status.path.clone(), branch));
        }
    }

    fn handle(
        &mut self,
        outcome: Result<EngineReport>,
        now: Instant,
        was_push: bool,
        tick: &mut Tick,
        ctx: Option<&crate::progress::ProgressContext>,
        guard: &mut crate::progress::OperationGuard,
    ) {
        self.status.last_run = Some(now_rfc3339());
        let mut report = match outcome {
            Ok(report) => report,
            Err(err) => {
                let err_text = err.to_string();
                self.handle_error(err, now, tick);
                guard.finish_err("同期に失敗しました", err_text);
                return;
            }
        };
        if was_push && report.phase == "behind" {
            // The remote moved. Take it, then send what is still ahead.
            tick.ran.push("pull".to_string());
            let pulled = match ctx {
                Some(c) => self.engine.with_progress(Some(c.subtask())).pull(),
                None => self.engine.pull(),
            };
            match pulled {
                Ok(pulled) => {
                    report = pulled;
                    if report.ahead > 0 && report.phase == "synced" {
                        tick.ran.push("push".to_string());
                        let pushed = match ctx {
                            Some(c) => self.engine.with_progress(Some(c.subtask())).push(),
                            None => self.engine.push(),
                        };
                        match pushed {
                            Ok(sent) => report = sent,
                            Err(err) => {
                                let err_text = err.to_string();
                                self.handle_error(err, now, tick);
                                guard.finish_err("同期に失敗しました", err_text);
                                return;
                            }
                        }
                    }
                }
                Err(err) => {
                    let err_text = err.to_string();
                    self.handle_error(err, now, tick);
                    guard.finish_err("同期に失敗しました", err_text);
                    return;
                }
            }
        } else if !was_push && (report.ahead > 0 || report.phase == "pending-push") {
            // Unsent commits from an earlier failure. Reconnected, so send them.
            if matches!(report.phase.as_str(), "synced" | "pending-push" | "idle") {
                tick.ran.push("push".to_string());
                let pushed = match ctx {
                    Some(c) => self.engine.with_progress(Some(c.subtask())).push(),
                    None => self.engine.push(),
                };
                match pushed {
                    Ok(sent) => report = sent,
                    Err(err) => {
                        let err_text = err.to_string();
                        self.handle_error(err, now, tick);
                        guard.finish_err("同期に失敗しました", err_text);
                        return;
                    }
                }
            }
        }
        self.apply_report(&report, now, tick);
        if matches!(report.phase.as_str(), "synced" | "idle" | "no-remote-main") {
            let msg = if report.auto_merged {
                "自動統合して同期しました"
            } else {
                "同期が完了しました"
            };
            guard.finish_ok(msg);
        } else {
            guard.finish_err("同期を完了できませんでした", self.status.message.clone());
        }
    }

    fn apply_report(&mut self, report: &EngineReport, now: Instant, tick: &mut Tick) {
        self.status.phase = report.phase.clone();
        let first_message = report.messages.last().cloned().unwrap_or_default();
        self.status.message = first_message.clone();
        let retry = now + self.settings.retry();
        if let Some((cause, raw)) = report_failure(report) {
            // The engine kept the commit and stopped (offline, lock unknown,
            // ...), but Git's text says sign-in or the repository is wrong.
            self.retry_at = Some(retry);
            self.announce_failure(cause, &raw, tick);
            return;
        }
        match report.phase.as_str() {
            "synced" | "idle" | "no-remote-main" => {
                self.dirty = false;
                self.status.dirty = false;
                self.retry_at = None;
                self.announced.clear_key(&self.notice_key);
                self.next_pull = now + self.settings.pull_interval();
                self.status.state = "idle".to_string();
                self.status.message = if report.auto_merged {
                    "両方の PC の変更を自動でまとめて送りました。".to_string()
                } else {
                    "同期済み".to_string()
                };
                self.status.last_ok = Some(now_rfc3339());
                self.clear_lock_owner();
                self.scan_peers(now, tick);
            }
            "paused-conflict" => {
                let text = CONFLICT_TEXT;
                self.paused = Some("paused-conflict".to_string());
                self.dirty = false;
                self.last_change = None;
                self.status.dirty = false;
                self.status.state = "paused-conflict".to_string();
                self.status.message = text.to_string();
                self.next_pull = now + self.settings.pull_interval();
                if self.unity_open_now() || self.engine.auto_merge_waiting() {
                    // Said after Unity closed, or once the merge put off for
                    // a passing reason (offline, a busy lock) has been tried
                    // again and cannot take both sides.
                    self.conflict_notice_pending = true;
                } else {
                    self.announce_conflict(tick);
                }
            }
            "open-unsynced" => {
                let text = OPEN_UNSYNCED_TEXT;
                self.paused = Some("open-unsynced".to_string());
                self.dirty = false;
                self.last_change = None;
                self.status.dirty = false;
                self.status.state = "paused-open-unsynced".to_string();
                self.status.message = text.to_string();
                self.next_pull = now + self.settings.pull_interval();
                self.announce(
                    NoticeKind::Error,
                    "open-unsynced",
                    "同期の途中で Unity が開かれました",
                    text,
                    tick,
                );
            }
            "locked"
            | "stale-suspected"
            | "lock-unknown"
            | "lock-lost"
            | "lock-ref-unsupported" => {
                self.retry_at = Some(retry);
                self.status.state = "locked".to_string();
                self.show_report_lock(report);
                if report.phase == "lock-lost" && self.engine.session_lock_lost() {
                    // The session lock was taken before this PC's work went
                    // out: kept here and paused until the user acts (§6.3).
                    self.hold = Some(LockHold::Lost);
                    self.retry_at = None;
                    self.dirty = false;
                    self.last_change = None;
                    self.status.dirty = false;
                    self.show_hold();
                    self.announce(
                        NoticeKind::Lock,
                        "lock-lost",
                        "ロックを失いました",
                        LOST_CLOSED_TEXT,
                        tick,
                    );
                    return;
                }
                let text = lock_text(&report.phase);
                self.status.message = text.to_string();
                self.announce(
                    NoticeKind::Lock,
                    &report.phase,
                    "ロックで送れません",
                    text,
                    tick,
                );
            }
            "offline" | "pending-push" | "release-pending" => {
                self.retry_at = Some(retry);
                self.status.state = "offline".to_string();
                // Only a pull failed and nothing waits to be sent: do not
                // say that changes are kept for sending.
                let has_unsent = report.phase != "offline"
                    || self.dirty
                    || report.committed
                    || report.ahead > 0
                    || report.unpushed > 0;
                let (key, text) = if !has_unsent {
                    ("offline-pull", OFFLINE_PULL_TEXT)
                } else {
                    let key = if report.phase == "release-pending" {
                        "release-pending"
                    } else {
                        "offline-push"
                    };
                    (key, OFFLINE_PUSH_TEXT)
                };
                self.status.message = text.to_string();
                self.announce(NoticeKind::Offline, key, "サーバーに届きません", text, tick);
            }
            "behind" => {
                // The follow-up pull in `handle` did not run. Try again soon.
                self.retry_at = Some(retry);
            }
            other => {
                self.retry_at = Some(retry);
                if let Some(tool) = MissingTool::from_report(report) {
                    return self.announce_missing_tool(tool, tick);
                }
                self.status.state = "error".to_string();
                let received_unreadable = other == "resolve-failed"
                    && report.resolve_state == PACKAGES_UNREADABLE
                    && report.merged;
                let mut detail = format_other_phase_message(other, &first_message);
                if received_unreadable && !detail.starts_with("取得は済んでいます。") {
                    detail = format!("取得は済んでいます。{detail}");
                }
                self.status.message = detail.clone();
                // `main` went out or was fetched; only the check after it is
                // left. Do not let the title say that nothing synced.
                let title = if other == "sent-resolve-incomplete" {
                    "送信しました（確認が必要です）"
                } else if received_unreadable {
                    "取得しました（確認が必要です）"
                } else {
                    "同期できませんでした"
                };
                self.announce(NoticeKind::Error, other, title, &detail, tick);
            }
        }
    }

    fn handle_error(&mut self, err: Error, now: Instant, tick: &mut Tick) {
        match &err {
            // Unity opened between the probe and the engine's own check.
            Error::UnityOpen { .. } => {
                self.status.state = "unity-running".to_string();
            }
            // Another process (the CLI) holds the engine lock. Try again soon.
            Error::Busy => {
                self.retry_at = Some(now + Duration::from_secs(5));
            }
            other => {
                self.retry_at = Some(now + self.settings.retry());
                let text = redact(&other.to_string());
                if let Some(tool) = MissingTool::from_text(&text) {
                    return self.announce_missing_tool(tool, tick);
                }
                let cause = failure_text::classify(&text);
                if let Some(cause) = cause.filter(|cause| cause.needs_user()) {
                    self.announce_failure(cause, &text, tick);
                } else if cause.is_some() {
                    self.status.state = "offline".to_string();
                    // Even when `dirty` is false, a pull may have made a local
                    // commit (or an earlier commit may remain unpushed) before
                    // the network failed.
                    let has_unsent =
                        self.dirty || self.engine.has_unsent_changes().unwrap_or(false);
                    let (key, summary, notice) = if has_unsent {
                        (
                            "offline-push",
                            "サーバーに届きません。変更はこのPCに残してあります。",
                            OFFLINE_PUSH_TEXT,
                        )
                    } else {
                        (
                            "offline-pull",
                            "サーバーに届きません。最新の内容を取得できませんでした。",
                            OFFLINE_PULL_TEXT,
                        )
                    };
                    self.status.message = failure_text::with_detail(summary, &text);
                    self.announce(
                        NoticeKind::Offline,
                        key,
                        "サーバーに届きません",
                        notice,
                        tick,
                    );
                } else {
                    let display = format_error_for_user(other, &text);
                    let key = error_notice_key(other, &display);
                    self.status.state = "error".to_string();
                    self.status.message = display.clone();
                    self.announce(
                        NoticeKind::Error,
                        &key,
                        "同期できませんでした",
                        &display,
                        tick,
                    );
                }
            }
        }
    }

    /// git-lfs or vrc-get is not installed: say so in Japanese instead of
    /// Git's English output. Retried like any other error.
    fn announce_missing_tool(&mut self, tool: MissingTool, tick: &mut Tick) {
        self.status.state = "error".to_string();
        self.status.message = tool.message().to_string();
        self.announce(
            NoticeKind::Error,
            tool.key(),
            "同期できませんでした",
            tool.message(),
            tick,
        );
    }

    /// Sign-in or repository problems: say what to do, keep Git's text as
    /// the detail. Retries continue; the notice is shown once per cause.
    fn announce_failure(&mut self, cause: FailureCause, raw: &str, tick: &mut Tick) {
        let message = failure_text::with_detail(cause.summary(), raw);
        self.status.state = "error".to_string();
        self.status.message = message.clone();
        self.announce(
            NoticeKind::Error,
            cause.key(),
            cause.title(),
            &message,
            tick,
        );
    }

    fn show_paused(&mut self, paused: &str) {
        if paused == "open-unsynced" {
            self.status.state = "paused-open-unsynced".to_string();
            self.status.message = OPEN_UNSYNCED_TEXT.to_string();
        } else {
            self.status.state = paused.to_string();
            self.status.message = CONFLICT_TEXT.to_string();
        }
    }

    fn announce_conflict(&mut self, tick: &mut Tick) {
        self.conflict_notice_pending = false;
        self.announce(
            NoticeKind::Conflict,
            "paused-conflict",
            "競合しました",
            CONFLICT_TEXT,
            tick,
        );
    }

    fn recheck_pause(&mut self, now: Instant, tick: &mut Tick) {
        if self.paused.as_deref() == Some("paused-conflict") {
            // A temporary send lock whose release could not reach the server
            // when the conflict paused: retry it here, since nothing else
            // runs a release while the project stays paused (DESIGN §6.3).
            if !self.unity_open_now() && crate::engine::release_pending_on_disk(&self.path) {
                let _ = self.engine.retry_off_release();
            }
            // A merge put off while Unity was open (or the lock was busy).
            match self.engine.retry_auto_merge() {
                Ok(Some(done)) => {
                    self.paused = None;
                    self.conflict_notice_pending = false;
                    self.announced.clear_key(&self.notice_key);
                    tick.ran.push("auto-merge".to_string());
                    self.apply_report(&done, now, tick);
                    return;
                }
                Ok(None) => {}
                Err(Error::Busy) => return,
                Err(_) => {}
            }
            if self.conflict_notice_pending
                && !self.unity_open_now()
                && !self.engine.auto_merge_waiting()
            {
                self.show_paused("paused-conflict");
                self.announce_conflict(tick);
            }
        }
        match self.engine.status() {
            Ok(report) if !matches!(report.phase.as_str(), "paused-conflict" | "open-unsynced") => {
                self.paused = None;
                self.announced.clear_key(&self.notice_key);
                self.conflict_notice_pending = false;
                self.dirty = false;
                self.last_change = None;
                self.status.dirty = false;
                self.next_pull = now;
                self.status.state = "idle".to_string();
            }
            Ok(_) => {}
            Err(err) => self.handle_error(err, now, tick),
        }
    }

    fn announce(
        &mut self,
        kind: NoticeKind,
        key: &str,
        title: &str,
        message: &str,
        tick: &mut Tick,
    ) {
        let marker = (kind, key.to_string());
        if self.announced.get(&self.notice_key).as_ref() == Some(&marker) {
            return;
        }
        self.announced.set(&self.notice_key, marker);
        tick.notices.push(SyncNotice {
            project: self.name.clone(),
            path: self.status.path.clone(),
            kind,
            key: key.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            at: now_rfc3339(),
        });
    }
}

/// What a project shows once its conflict (or open-unsynced pause) has been
/// resolved outside `tick`: the pause is over, and the next cycle runs.
fn show_resolved(status: &mut ProjectStatus) {
    status.state = "idle".to_string();
    status.message.clear();
}

fn starting_status(path: &Path, process_check: &str) -> ProjectStatus {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    ProjectStatus {
        path: path.display().to_string(),
        name,
        state: "starting".to_string(),
        phase: String::new(),
        message: String::new(),
        dirty: false,
        unity_running: false,
        unity_source: String::new(),
        unity_process_check: process_check.to_string(),
        last_run: None,
        last_ok: None,
        lock_owner: None,
        lock_heartbeat_at: None,
        lock_stale: false,
        lock_oid: None,
        waiting_launch: false,
        repair: None,
    }
}

const CONFLICT_TEXT: &str = "このPCと相手のPCの両方が変更しました。ファイルごとにどちらを採用するか選んでください。両方の内容は退避してあります。";

const OPEN_UNSYNCED_TEXT: &str = "Unity を閉じてから、復帰の操作（やり直す／この状態を記録）を選んでください。自動では commit しません。";

const LOST_TEXT: &str = "Unity を開いている間に、ロックがほかのPCに移りました（または外されました）。Unity を閉じても自動では送らず、このPCに記録だけします。";

const ACQUIRE_RETRY_TEXT: &str = "Unity が開いています。ロックを確認できませんでした（サーバーに届かないか、読めません）。開いている間、もう一度取りにいきます。閉じるまで同期しません。";

const LOST_CLOSED_TEXT: &str = "Unity を開いている間にロックを失ったため、変更はこのPCに記録だけしました（送っていません）。相手のPCの変更を確かめてから、送るかどうか選んでください。";

fn foreign_open_text(host: Option<&str>) -> String {
    format!(
        "Unity が開いていますが、{} がロックを持っています。閉じたあとも自動では送らず、このPCに記録だけします。",
        host.unwrap_or("ほかのPC")
    )
}

fn foreign_closed_text(host: Option<&str>) -> String {
    format!(
        "{} がロックを持っていたため、変更はこのPCに記録だけしました（送っていません）。ロックが外れたら、いつもの同期で送ります。",
        host.unwrap_or("ほかのPC")
    )
}

/// What the row says while a launch waits for another PC.
pub fn waiting_text(host: &str) -> String {
    let host = if host.is_empty() { "ほかのPC" } else { host };
    format!("{host} の終了を待っています。終わり次第、自動で同期して Unity を開きます。")
}

fn format_other_phase_message(phase: &str, raw: &str) -> String {
    if raw.is_empty() {
        return match phase {
            "lfs-incomplete" => {
                "大きなファイル（Git LFS）の取り出しが完了していません。つながった状態でもう一度同期してください。"
                    .to_string()
            }
            _ => format!("同期が完了しませんでした（{phase}）。"),
        };
    }
    if let Some(rest) = raw.strip_prefix("vrc-get resolve が失敗した: ") {
        return failure_text::with_detail(
            "VPM パッケージの復元に失敗しました。設定やネットワークを確認してください。",
            rest,
        );
    }
    if let Some(rest) = raw.strip_prefix("LFSの書き出しに失敗した: ") {
        return failure_text::with_detail(
            "大きなファイル（Git LFS）の書き出しに失敗しました。",
            rest,
        );
    }
    raw.to_string()
}

fn format_error_for_user(err: &Error, redacted_text: &str) -> String {
    match err {
        Error::LfsIncomplete { detail } => failure_text::with_detail(
            "大きなファイル（Git LFS）の取り出しが完了していません。つながった状態でもう一度同期してください。",
            detail,
        ),
        Error::LfsSend(detail) => failure_text::with_detail(
            "大きなファイル（Git LFS）を送信できませんでした。変更はこのPCに残してあります。",
            detail,
        ),
        Error::Diverged { .. } => failure_text::with_detail(
            "このPCとサーバーの履歴が分かれています。自動で上書きせず止めました。",
            redacted_text,
        ),
        Error::RemoteHistory { .. } => failure_text::with_detail(
            "サーバー側に新しい変更があるため、送信を止めました。",
            redacted_text,
        ),
        Error::LockHeld { detail } => failure_text::with_detail(
            "ほかのPCがロックを持っているため送信できません。",
            detail,
        ),
        _ => redacted_text.to_string(),
    }
}

/// Stable notice key for an error that reached [`ProjectSyncer::handle_error`].
///
/// Specific variants map to one key per error class. Umbrella variants
/// (`Message`, `Safety`, `Integrity`, `Git`, `Io`, `IoBare`) distinguish
/// different failure reasons by their redacted display text with runs of ASCII
/// digits normalised to `#`, so retries whose counts move (such as free disk
/// bytes) share one key while a different error class gets its own.
fn error_notice_key(err: &Error, display: &str) -> String {
    match err {
        Error::UnityOpen { .. } => "unity-open".to_string(),
        Error::UnityInterrupted { .. } => "unity-interrupted".to_string(),
        Error::Busy => "busy".to_string(),
        Error::Offline(_) => "offline".to_string(),
        Error::LfsSend(_) => "lfs-send".to_string(),
        Error::Incomplete(_) => "incomplete".to_string(),
        Error::Diverged { .. } => "diverged".to_string(),
        Error::LfsIncomplete { .. } => "lfs-incomplete".to_string(),
        Error::RemoteHistory { .. } => "remote-history".to_string(),
        Error::LockHeld { .. } => "lock-held".to_string(),
        Error::Json(_) => "json".to_string(),
        Error::Sqlite(_) => "sqlite".to_string(),
        Error::Message(_) => format!("message:{}", normalize_numbers(display)),
        Error::Safety(_) => format!("safety:{}", normalize_numbers(display)),
        Error::Integrity(_) => format!("integrity:{}", normalize_numbers(display)),
        Error::Git { .. } => format!("git:{}", normalize_numbers(display)),
        Error::Io { source, .. } | Error::IoBare(source) => {
            format!("io:{:?}:{}", source.kind(), normalize_numbers(display))
        }
    }
}

fn normalize_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                out.push('#');
                in_digits = true;
            }
        } else {
            in_digits = false;
            out.push(ch);
        }
    }
    out
}

/// A sign-in or repository cause in a stopped report's messages, with the
/// message it came from. Phases that finished or paused on purpose are skipped.
fn report_failure(report: &EngineReport) -> Option<(FailureCause, String)> {
    if matches!(
        report.phase.as_str(),
        "synced"
            | "idle"
            | "no-remote-main"
            | "paused-conflict"
            | "open-unsynced"
            | "behind"
            | "locked"
            | "stale-suspected"
    ) {
        return None;
    }
    report.messages.iter().rev().find_map(|message| {
        failure_text::classify(message)
            .filter(|cause| cause.needs_user())
            .map(|cause| (cause, redact(message)))
    })
}

fn lock_text(phase: &str) -> &'static str {
    match phase {
        "stale-suspected" => {
            "ほかのPCのロックが古くなっている疑いがあります。自動では奪いません。そのPCを確認してください。"
        }
        "lock-lost" => "ロックを失いました。変更はこのPCに残してあります。",
        "lock-unknown" | "lock-ref-unsupported" => {
            "ロックの状態を読めないため、送りませんでした。変更はこのPCに残してあります。"
        }
        _ => "ほかのPCが編集中のため、送りませんでした。変更はこのPCに残してあります。",
    }
}

// ---------------------------------------------------------------------------
// File watching

fn ignored(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return true;
    };
    match rel.components().next() {
        Some(first) => IGNORED_DIRS.contains(&first.as_os_str().to_string_lossy().as_ref()),
        None => true,
    }
}

/// The roots an event path may start with: the registered root and, outside
/// Windows, its real path. FSEvents on macOS reports real paths
/// (`/private/var/...` for a project registered as `/var/...`), so events under
/// a project registered through a symlink were all dropped and the change
/// waited for the periodic pull. Windows reports paths under the folder it
/// watches (and its canonical form would carry the `\\?\` prefix), so it keeps
/// the registered root only.
fn event_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf()];
    if !cfg!(windows) {
        if let Ok(real) = fs::canonicalize(root) {
            if real != root {
                roots.push(real);
            }
        }
    }
    roots
}

/// [`ignored`] against every form of the root: kept only when one of them
/// contains the path outside the ignored folders.
fn ignored_under(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().all(|root| ignored(root, path))
}

/// Watches one project. The tree under `Library` and friends is not watched
/// at all, so a large Unity project does not exhaust inotify watches.
///
/// On Windows the project folder itself is watched recursively with one
/// handle instead. `notify` opens it with `FILE_SHARE_DELETE`, so the folder
/// can still be moved or renamed (DESIGN §10A.6), whereas an open handle on
/// any folder inside it (one per top-level folder) makes Windows refuse to
/// move the project ("Access is denied"). `ReadDirectoryChangesW` needs no
/// per-folder watch, and events under the ignored folders are dropped here.
pub struct ProjectWatcher {
    root: PathBuf,
    watcher: RecommendedWatcher,
    watched: Vec<PathBuf>,
}

impl ProjectWatcher {
    pub fn start(root: &Path, dirty: Sender<PathBuf>) -> Result<Self> {
        let owned = root.to_path_buf();
        let handler_root = owned.clone();
        let roots = event_roots(&owned);
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else {
                return;
            };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            if event.paths.iter().any(|path| !ignored_under(&roots, path)) {
                let _ = dirty.send(handler_root.clone());
            }
        })
        .map_err(|err| Error::message(format!("file watcher: {err}")))?;
        let mut this = Self {
            root: owned,
            watcher,
            watched: Vec::new(),
        };
        this.rescan();
        Ok(this)
    }

    /// Adds watches for top-level folders created since the last scan.
    pub fn rescan(&mut self) {
        if !self.watched.iter().any(|path| path == &self.root) {
            let mode = if cfg!(windows) {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            let _ = self
                .watcher
                .watch(&self.root, mode)
                .map(|()| self.watched.push(self.root.clone()));
        }
        if cfg!(windows) {
            // One recursive handle on the root covers new folders too.
            return;
        }
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() || kind.is_symlink() || ignored(&self.root, &path) {
                continue;
            }
            if self.watched.contains(&path) {
                continue;
            }
            if self.watcher.watch(&path, RecursiveMode::Recursive).is_ok() {
                self.watched.push(path);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Hub

pub type OptionsFactory = Arc<dyn Fn(&Path) -> Result<EngineOptions> + Send + Sync>;
pub type NoticeSink = Arc<dyn Fn(SyncNotice) + Send + Sync>;
/// Withdraws an earlier notice: `(path, key)` of a `peer-conflict` that is over.
pub type RetractSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Most commands the worker applies between two ticks.
const COMMAND_BATCH: usize = 64;

enum Command {
    Enable(Vec<PathBuf>),
    Resolved(PathBuf),
    Wake(PathBuf),
    Hold(PathBuf, Sender<()>),
    Unhold(PathBuf),
    WaitLaunch(PathBuf, PathBuf, Option<String>),
    CancelWaitLaunch(PathBuf),
    Stop,
}

/// Owns the syncers and watchers. Not `Send`-shared: use [`SyncHub::spawn`].
pub struct SyncHub {
    settings: AutoSettings,
    factory: OptionsFactory,
    sink: NoticeSink,
    syncers: BTreeMap<PathBuf, ProjectSyncer>,
    watchers: BTreeMap<PathBuf, ProjectWatcher>,
    dirty_tx: Sender<PathBuf>,
    dirty_rx: Receiver<PathBuf>,
    last_rescan: Instant,
    held: BTreeSet<PathBuf>,
    timing: SessionTiming,
    announced: AnnouncedNotices,
    retract: Option<RetractSink>,
    progress: Option<crate::progress::ProgressSink>,
}

impl SyncHub {
    pub fn new(settings: AutoSettings, factory: OptionsFactory, sink: NoticeSink) -> Self {
        let (dirty_tx, dirty_rx) = mpsc::channel();
        Self {
            settings,
            factory,
            sink,
            syncers: BTreeMap::new(),
            watchers: BTreeMap::new(),
            dirty_tx,
            dirty_rx,
            last_rescan: Instant::now(),
            held: BTreeSet::new(),
            timing: SessionTiming::default(),
            announced: AnnouncedNotices::new(),
            retract: None,
            progress: None,
        }
    }

    /// The session lock and wait-launch intervals for every syncer.
    pub fn with_timing(mut self, timing: SessionTiming) -> Self {
        self.timing = timing;
        self
    }

    /// What was announced, kept by the app across hubs.
    pub fn with_announced(mut self, announced: AnnouncedNotices) -> Self {
        self.announced = announced;
        self
    }

    /// Called when a `peer-conflict` notice is over.
    pub fn with_retract(mut self, retract: RetractSink) -> Self {
        self.retract = Some(retract);
        self
    }

    /// Installs a real-time progress hook for background auto-sync ticks.
    pub fn with_progress_hook(mut self, hook: crate::progress::ProgressSink) -> Self {
        self.progress = Some(hook);
        self
    }

    /// [`ProjectSyncer::start_wait_launch`] for one started project.
    /// `false` when the project is not started here.
    pub fn start_wait_launch(
        &mut self,
        path: &Path,
        editor: PathBuf,
        host: Option<String>,
        now: Instant,
    ) -> bool {
        match self.syncers.get_mut(path) {
            Some(syncer) => syncer.start_wait_launch(editor, host, now),
            None => false,
        }
    }

    pub fn cancel_wait_launch(&mut self, path: &Path) {
        if let Some(syncer) = self.syncers.get_mut(path) {
            syncer.cancel_wait_launch();
        }
    }

    /// Starts syncers for new paths and drops the ones that are no longer on.
    /// A project that cannot start raises an error notice; the rest keep going.
    pub fn enable(&mut self, paths: &[PathBuf], now: Instant) {
        let keep: Vec<PathBuf> = paths
            .iter()
            .filter(|path| !self.held.contains(*path))
            .cloned()
            .collect();
        let paths = &keep;
        self.syncers.retain(|path, _| keep.contains(path));
        self.watchers.retain(|path, _| keep.contains(path));
        for path in paths {
            if self.syncers.contains_key(path) {
                continue;
            }
            let progress = self.progress.clone();
            let started = (self.factory)(path).and_then(|options| {
                ProjectSyncer::new(path, options, self.settings.clone(), now).map(|mut syncer| {
                    syncer = syncer
                        .with_timing(self.timing)
                        .with_announced(self.announced.clone());
                    if let Some(hook) = progress {
                        syncer = syncer.with_progress_hook(hook);
                    }
                    syncer
                })
            });
            match started {
                Ok(syncer) => {
                    if let Ok(watcher) = ProjectWatcher::start(path, self.dirty_tx.clone()) {
                        self.watchers.insert(path.clone(), watcher);
                    }
                    self.syncers.insert(path.clone(), syncer);
                }
                Err(err) => (self.sink)(SyncNotice {
                    project: path.display().to_string(),
                    path: path.display().to_string(),
                    kind: NoticeKind::Error,
                    key: "start-failed".to_string(),
                    title: "同期を開始できませんでした".to_string(),
                    message: err.to_string(),
                    at: now_rfc3339(),
                }),
            }
        }
    }

    pub fn resolved(&mut self, path: &Path, now: Instant) {
        if let Some(syncer) = self.syncers.get_mut(path) {
            syncer.resolved(now);
        }
    }

    /// [`ProjectSyncer::wake`] for one started project. Unknown or held
    /// paths are ignored: nothing is started by a wake.
    pub fn wake(&mut self, path: &Path) {
        if let Some(syncer) = self.syncers.get_mut(path) {
            syncer.wake();
        }
    }

    /// Stop one project's syncer and keep it stopped until [`Self::unhold`],
    /// whatever [`Self::enable`] is told. Called between ticks, so an
    /// operation that was running has finished (DESIGN §10A.5: not interrupted).
    pub fn hold(&mut self, path: &Path) {
        self.held.insert(path.to_path_buf());
        self.syncers.remove(path);
        self.watchers.remove(path);
    }

    /// Allow the project again. The next [`Self::enable`] starts it if it is on.
    pub fn unhold(&mut self, path: &Path) {
        self.held.remove(path);
    }

    pub fn statuses(&self) -> Vec<ProjectStatus> {
        self.syncers
            .values()
            .map(|syncer| syncer.status().clone())
            .collect()
    }

    /// Drain watcher events, then give every syncer one tick.
    pub fn run_once(&mut self, now: Instant) {
        let mut changed = BTreeSet::new();
        while let Ok(path) = self.dirty_rx.try_recv() {
            changed.insert(path);
        }
        for path in changed {
            if let Some(syncer) = self.syncers.get_mut(&path) {
                syncer.on_watch_event(now);
            }
        }
        if now.duration_since(self.last_rescan) >= Duration::from_secs(20) {
            self.last_rescan = now;
            for watcher in self.watchers.values_mut() {
                watcher.rescan();
            }
        }
        let sink = self.sink.clone();
        let retract = self.retract.clone();
        for syncer in self.syncers.values_mut() {
            let tick = syncer.tick(now);
            for notice in tick.notices {
                sink(notice);
            }
            if let Some(retract) = &retract {
                for (path, key) in &tick.retract {
                    retract(path, key);
                }
            }
        }
    }

    /// Runs on its own thread. Statuses are readable through the handle.
    pub fn spawn(mut self, poll: Duration) -> HubHandle {
        let (tx, rx) = mpsc::channel::<Command>();
        let shared: Arc<Mutex<Vec<ProjectStatus>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = shared.clone();
        let resolving: Arc<Mutex<BTreeSet<PathBuf>>> = Arc::default();
        let settled = resolving.clone();
        let held: Arc<Mutex<BTreeSet<PathBuf>>> = Arc::default();
        let join = std::thread::spawn(move || loop {
            // Every command that queued up during the last tick is applied,
            // in order, before the next tick: N wakes sent while a cycle ran
            // give one woken cycle, not N back to back. Each command's own
            // effect (and a hold's ack) is unchanged; a Stop still ends the
            // loop before anything queued after it. At most
            // `COMMAND_BATCH` per tick, so a sender that never stops cannot
            // keep the ticks from running.
            let mut taken = 0;
            let mut next = match rx.recv_timeout(poll) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            while let Some(command) = next.take() {
                match command {
                    Command::Stop => return,
                    Command::Enable(paths) => {
                        self.enable(&paths, Instant::now());
                        if let Ok(mut guard) = writer.lock() {
                            *guard = self.statuses();
                        }
                    }
                    Command::Resolved(path) => {
                        self.resolved(&path, Instant::now());
                        // Publish before the next tick (which may push for a
                        // while), then stop overriding: the status says it now.
                        if let Ok(mut guard) = writer.lock() {
                            *guard = self.statuses();
                        }
                        if let Ok(mut set) = settled.lock() {
                            set.remove(&path);
                        }
                    }
                    Command::Hold(path, done) => {
                        self.hold(&path);
                        if let Ok(mut guard) = writer.lock() {
                            *guard = self.statuses();
                        }
                        let _ = done.send(());
                    }
                    Command::Unhold(path) => self.unhold(&path),
                    Command::Wake(path) => self.wake(&path),
                    Command::WaitLaunch(path, editor, host) => {
                        self.start_wait_launch(&path, editor, host, Instant::now());
                        if let Ok(mut guard) = writer.lock() {
                            *guard = self.statuses();
                        }
                    }
                    Command::CancelWaitLaunch(path) => {
                        self.cancel_wait_launch(&path);
                        if let Ok(mut guard) = writer.lock() {
                            *guard = self.statuses();
                        }
                    }
                }
                taken += 1;
                if taken >= COMMAND_BATCH {
                    break;
                }
                next = match rx.try_recv() {
                    Ok(command) => Some(command),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                };
            }
            self.run_once(Instant::now());
            if let Ok(mut guard) = writer.lock() {
                *guard = self.statuses();
            }
        });
        HubHandle {
            tx,
            shared,
            resolving,
            held,
            join: Some(join),
        }
    }
}

pub struct HubHandle {
    tx: Sender<Command>,
    shared: Arc<Mutex<Vec<ProjectStatus>>>,
    /// Projects whose pause was resolved but whose syncer has not been told
    /// yet (the worker may be in the middle of another project's push).
    /// [`Self::statuses`] shows them as resolved already, so the window and
    /// the tray do not keep saying "conflict" after the user's choice went out.
    resolving: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// Projects currently held by a switch-off; kept out of the immediate
    /// status seed in [`Self::enable`].
    held: Arc<Mutex<BTreeSet<PathBuf>>>,
    join: Option<JoinHandle<()>>,
}

impl HubHandle {
    pub fn enable(&self, paths: Vec<PathBuf>) {
        // Seed `shared` immediately with "starting" for newly enabled paths so
        // the UI and tray never flash "停止中 / オンのプロジェクトはありません"
        // while the worker thread finishes its current tick.
        if let Ok(mut guard) = self.shared.lock() {
            let held_set = self.held.lock().map(|set| set.clone()).unwrap_or_default();
            let existing: BTreeMap<PathBuf, ProjectStatus> = guard
                .drain(..)
                .map(|status| (PathBuf::from(&status.path), status))
                .collect();
            let mut next = Vec::new();
            let mut seen = BTreeSet::new();
            for path in &paths {
                if held_set.contains(path) || !seen.insert(path.clone()) {
                    continue;
                }
                if let Some(prev) = existing.get(path) {
                    next.push(prev.clone());
                } else {
                    next.push(starting_status(path, "ok"));
                }
            }
            *guard = next;
        }
        let _ = self.tx.send(Command::Enable(paths));
    }

    pub fn resolved(&self, path: PathBuf) {
        if let Ok(mut set) = self.resolving.lock() {
            set.insert(path.clone());
        }
        let _ = self.tx.send(Command::Resolved(path));
    }

    /// Ask the worker to look at one started project now
    /// ([`ProjectSyncer::wake`]). Returns at once; the cycle runs on the
    /// worker thread after its running tick. Unknown paths are ignored by
    /// the worker. Returns `false`, and sends nothing, for a path held by a
    /// switch ([`Self::hold`]): its row can still be listed until the worker
    /// has stopped it, but it must not be woken.
    pub fn wake(&self, path: PathBuf) -> bool {
        if self.held.lock().map_or(true, |set| set.contains(&path)) {
            return false;
        }
        self.tx.send(Command::Wake(path)).is_ok()
    }

    /// Ask the worker to stop the project's syncer after the running tick.
    /// The receiver gets `()` once that happened; it disconnects when the
    /// worker is gone (then nothing runs either). Waiting happens outside the
    /// handle, so callers need not keep a lock on it. Undo with [`Self::unhold`].
    pub fn hold(&self, path: PathBuf) -> Receiver<()> {
        if let Ok(mut set) = self.held.lock() {
            set.insert(path.clone());
        }
        let (done, ack) = mpsc::channel();
        let _ = self.tx.send(Command::Hold(path, done));
        ack
    }

    pub fn unhold(&self, path: PathBuf) {
        if let Ok(mut set) = self.held.lock() {
            set.remove(&path);
        }
        let _ = self.tx.send(Command::Unhold(path));
    }

    /// Ask the worker to wait for the other PC's lock and then launch
    /// ([`ProjectSyncer::start_wait_launch`]). The row shows the wait at
    /// once. `false`, and nothing sent, for a held or unlisted project.
    pub fn start_wait_launch(&self, path: PathBuf, editor: PathBuf, host: Option<String>) -> bool {
        if self.held.lock().map_or(true, |set| set.contains(&path)) {
            return false;
        }
        let listed = match self.shared.lock() {
            Ok(mut guard) => match guard
                .iter_mut()
                .find(|status| Path::new(&status.path) == path)
            {
                Some(status) if status.state.starts_with("paused-") => false,
                Some(status) => {
                    status.state = "waiting-launch".to_string();
                    status.waiting_launch = true;
                    status.message = waiting_text(host.as_deref().unwrap_or(""));
                    true
                }
                None => false,
            },
            Err(_) => false,
        };
        listed
            && self
                .tx
                .send(Command::WaitLaunch(path, editor, host))
                .is_ok()
    }

    pub fn cancel_wait_launch(&self, path: PathBuf) {
        if let Ok(mut guard) = self.shared.lock() {
            if let Some(status) = guard
                .iter_mut()
                .find(|status| Path::new(&status.path) == path)
            {
                if status.waiting_launch {
                    status.waiting_launch = false;
                    status.state = "idle".to_string();
                    status.message = "起動の待機をやめました。".to_string();
                }
            }
        }
        let _ = self.tx.send(Command::CancelWaitLaunch(path));
    }

    pub fn statuses(&self) -> Vec<ProjectStatus> {
        let mut list = self
            .shared
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        if let Ok(set) = self.resolving.lock() {
            for status in &mut list {
                if set.contains(Path::new(&status.path)) {
                    show_resolved(status);
                }
            }
        }
        list
    }

    pub fn stop(mut self) {
        let _ = self.tx.send(Command::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for HubHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_messages_convert_internal_phase_and_error_text_to_polite_japanese() {
        let lfs_empty = format_other_phase_message("lfs-incomplete", "");
        assert!(
            lfs_empty.contains("取り出しが完了していません"),
            "{lfs_empty}"
        );

        let resolve_fail =
            format_other_phase_message("resolve-failed", "vrc-get resolve が失敗した: exit 1");
        assert!(
            resolve_fail.starts_with("VPM パッケージの復元に失敗しました。"),
            "{resolve_fail}"
        );
        assert!(resolve_fail.contains("詳細: exit 1"), "{resolve_fail}");

        let lfs_err = format_error_for_user(
            &Error::LfsIncomplete {
                detail: "pointer left".to_string(),
            },
            "LFS restore is incomplete (pointer left)",
        );
        assert!(
            lfs_err.starts_with("大きなファイル（Git LFS）の取り出しが完了していません。"),
            "{lfs_err}"
        );
        assert!(lfs_err.contains("詳細: pointer left"), "{lfs_err}");
    }

    #[test]
    fn error_notice_keys_are_stable_across_changing_numbers_and_distinct_by_class() {
        let low_disk_a = Error::message("disk free 1900000000 is below the margin 2147483648");
        let low_disk_b = Error::message("disk free 1899123456 is below the margin 2147483648");
        let low_disk_text_a = format_error_for_user(&low_disk_a, &low_disk_a.to_string());
        let low_disk_text_b = format_error_for_user(&low_disk_b, &low_disk_b.to_string());
        let low_disk_key_a = error_notice_key(&low_disk_a, &low_disk_text_a);
        let low_disk_key_b = error_notice_key(&low_disk_b, &low_disk_text_b);
        assert_eq!(low_disk_key_a, "message:disk free # is below the margin #");
        assert_eq!(low_disk_key_a, low_disk_key_b);

        let detached = Error::message("push refused: HEAD is detached");
        let detached_text = format_error_for_user(&detached, &detached.to_string());
        assert_ne!(error_notice_key(&detached, &detached_text), low_disk_key_a);

        let diverged_a = Error::Diverged {
            ahead: 1,
            behind: 2,
        };
        let diverged_b = Error::Diverged {
            ahead: 5,
            behind: 9,
        };
        assert_eq!(
            error_notice_key(
                &diverged_a,
                &format_error_for_user(&diverged_a, &diverged_a.to_string())
            ),
            "diverged"
        );
        assert_eq!(
            error_notice_key(
                &diverged_b,
                &format_error_for_user(&diverged_b, &diverged_b.to_string())
            ),
            "diverged"
        );

        let remote_a = Error::RemoteHistory {
            remote_oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        };
        let remote_b = Error::RemoteHistory {
            remote_oid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        };
        assert_eq!(
            error_notice_key(
                &remote_a,
                &format_error_for_user(&remote_a, &remote_a.to_string())
            ),
            "remote-history"
        );
        assert_eq!(
            error_notice_key(
                &remote_b,
                &format_error_for_user(&remote_b, &remote_b.to_string())
            ),
            "remote-history"
        );

        let lfs_inc_a = Error::LfsIncomplete {
            detail: "missing 10 bytes".to_string(),
        };
        let lfs_inc_b = Error::LfsIncomplete {
            detail: "missing 999 bytes".to_string(),
        };
        assert_eq!(
            error_notice_key(
                &lfs_inc_a,
                &format_error_for_user(&lfs_inc_a, &lfs_inc_a.to_string())
            ),
            "lfs-incomplete"
        );
        assert_eq!(
            error_notice_key(
                &lfs_inc_b,
                &format_error_for_user(&lfs_inc_b, &lfs_inc_b.to_string())
            ),
            "lfs-incomplete"
        );

        let lfs_send_a = Error::LfsSend("attempt 1".to_string());
        let lfs_send_b = Error::LfsSend("attempt 2".to_string());
        assert_eq!(
            error_notice_key(
                &lfs_send_a,
                &format_error_for_user(&lfs_send_a, &lfs_send_a.to_string())
            ),
            "lfs-send"
        );
        assert_eq!(
            error_notice_key(
                &lfs_send_b,
                &format_error_for_user(&lfs_send_b, &lfs_send_b.to_string())
            ),
            "lfs-send"
        );

        let lock_a = Error::LockHeld {
            detail: "pc-a 123".to_string(),
        };
        let lock_b = Error::LockHeld {
            detail: "pc-b 456".to_string(),
        };
        assert_eq!(
            error_notice_key(
                &lock_a,
                &format_error_for_user(&lock_a, &lock_a.to_string())
            ),
            "lock-held"
        );
        assert_eq!(
            error_notice_key(
                &lock_b,
                &format_error_for_user(&lock_b, &lock_b.to_string())
            ),
            "lock-held"
        );

        let git_a = Error::Git {
            status: 1,
            output: "remote: quota free 1000 is below the margin 2147483648".to_string(),
        };
        let git_b = Error::Git {
            status: 1,
            output: "remote: quota free 2500 is below the margin 2147483648".to_string(),
        };
        let git_other = Error::Git {
            status: 1,
            output: "remote: branch protected".to_string(),
        };
        let git_key_a = error_notice_key(&git_a, &git_a.to_string());
        let git_key_b = error_notice_key(&git_b, &git_b.to_string());
        let git_key_other = error_notice_key(&git_other, &git_other.to_string());
        assert_eq!(git_key_a, git_key_b);
        assert_ne!(git_key_a, git_key_other);
        assert_ne!(git_key_a, low_disk_key_a);

        let io_perm_a = Error::io(
            "MyWorld/Assets/a.asset",
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied 1"),
        );
        let io_perm_b = Error::io(
            "MyWorld/Assets/a.asset",
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied 2"),
        );
        let io_other = Error::io(
            "MyWorld/Assets/a.asset",
            std::io::Error::new(std::io::ErrorKind::NotFound, "missing 1"),
        );
        assert_eq!(
            error_notice_key(&io_perm_a, &io_perm_a.to_string()),
            error_notice_key(&io_perm_b, &io_perm_b.to_string())
        );
        assert_ne!(
            error_notice_key(&io_perm_a, &io_perm_a.to_string()),
            error_notice_key(&io_other, &io_other.to_string())
        );
    }

    /// A fresh folder under the temp dir, removed when dropped.
    #[cfg(unix)]
    struct Scratch(PathBuf);

    #[cfg(unix)]
    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "vcc-git-sync-autosync-{name}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        /// `real/Assets` and a symlink `link` to `real`; None when symlinks
        /// cannot be made here.
        fn symlinked_project(&self) -> Option<(PathBuf, PathBuf)> {
            let real = self.0.join("real");
            fs::create_dir_all(real.join("Assets")).unwrap();
            let link = self.0.join("link");
            std::os::unix::fs::symlink(&real, &link).ok()?;
            Some((fs::canonicalize(&real).unwrap(), link))
        }
    }

    #[cfg(unix)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn events_under_the_real_path_of_a_symlinked_root_are_kept() {
        let scratch = Scratch::new("roots");
        let Some((real, link)) = scratch.symlinked_project() else {
            return;
        };
        let roots = event_roots(&link);
        // macOS FSEvents reports the real path; inotify reports the watched one.
        assert!(!ignored_under(&roots, &real.join("Assets/a.txt")));
        assert!(!ignored_under(&roots, &link.join("Assets/a.txt")));
        assert!(ignored_under(&roots, &real.join("Library/a.txt")));
        assert!(ignored_under(&roots, &link.join("Temp/a.txt")));
        assert!(ignored_under(&roots, &real));
        assert!(ignored_under(&roots, Path::new("/elsewhere/Assets/a.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn a_watcher_started_through_a_symlink_reports_a_saved_file() {
        let scratch = Scratch::new("watch");
        let Some((real, link)) = scratch.symlinked_project() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let _watcher = ProjectWatcher::start(&link, tx).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        fs::write(real.join("Assets/saved.txt"), "saved\n").unwrap();
        let dirty = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the save under a symlinked root reached the syncer");
        assert_eq!(dirty, link);
    }

    #[cfg(windows)]
    #[test]
    fn windows_keeps_only_the_registered_root() {
        let root = std::env::temp_dir();
        assert_eq!(event_roots(&root), vec![root]);
    }
}
