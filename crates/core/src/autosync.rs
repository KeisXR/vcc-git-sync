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
//! - Notices are raised once per state change, not once per tick.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::engine::{Engine, EngineOptions, EngineReport, PACKAGES_UNREADABLE};
use crate::error::{Error, Result};
use crate::failure_text::{self, FailureCause};
use crate::git_ops::unity_lockfile_present;
use crate::missing_tool::MissingTool;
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

impl AutoSettings {
    pub fn debounce(&self) -> Duration {
        Duration::from_secs(self.debounce_seconds.max(1))
    }

    pub fn pull_interval(&self) -> Duration {
        Duration::from_secs(self.pull_interval_seconds.max(1))
    }

    pub fn retry(&self) -> Duration {
        Duration::from_secs(self.retry_seconds.max(1))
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
    /// `unity-crash-suspected`, `offline`, `locked`, or `error`.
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
}

/// What one tick did. Tests read `ran`; the app reads `notices`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tick {
    pub ran: Vec<String>,
    pub notices: Vec<SyncNotice>,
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
    announced: Option<(NoticeKind, String)>,
    status: ProjectStatus,
    /// [`Self::wake`] was called and has not acted yet (Unity still open).
    woken: bool,
    /// The next Unity check reads the process list afresh (set by a wake).
    fresh_probe: bool,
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
        let engine = Engine::open(path, options)?;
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
            announced: None,
            status,
            woken: false,
            fresh_probe: false,
        })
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
        self.announced = None;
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
                .as_ref()
                .is_some_and(|(_, key)| key == "unity-crash-suspected")
            {
                self.announced = None;
            }
        }
        match verdict {
            UnityVerdict::Closed => {}
            UnityVerdict::Open(evidence) => {
                self.was_unity = true;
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
                }
                return tick;
            }
        }
        if self.was_unity {
            // Unity just closed. Whatever it wrote goes out now.
            self.was_unity = false;
            self.mark_dirty(now);
        }
        let woken = std::mem::take(&mut self.woken);
        if self.paused.is_some() {
            if woken || now >= self.next_pull {
                self.next_pull = now + self.settings.pull_interval();
                self.recheck_pause(now, &mut tick);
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
                return tick;
            }
            tick.ran.push("push".to_string());
            let outcome = self.engine.push();
            self.handle(outcome, now, true, &mut tick);
            return tick;
        }
        if woken || now >= self.next_pull {
            tick.ran.push("pull".to_string());
            let outcome = self.engine.pull();
            self.handle(outcome, now, false, &mut tick);
        }
        tick
    }

    fn handle(
        &mut self,
        outcome: Result<EngineReport>,
        now: Instant,
        was_push: bool,
        tick: &mut Tick,
    ) {
        self.status.last_run = Some(now_rfc3339());
        let mut report = match outcome {
            Ok(report) => report,
            Err(err) => return self.handle_error(err, now, tick),
        };
        if was_push && report.phase == "behind" {
            // The remote moved. Take it, then send what is still ahead.
            tick.ran.push("pull".to_string());
            match self.engine.pull() {
                Ok(pulled) => {
                    report = pulled;
                    if report.ahead > 0 && report.phase == "synced" {
                        tick.ran.push("push".to_string());
                        match self.engine.push() {
                            Ok(sent) => report = sent,
                            Err(err) => return self.handle_error(err, now, tick),
                        }
                    }
                }
                Err(err) => return self.handle_error(err, now, tick),
            }
        } else if !was_push && (report.ahead > 0 || report.phase == "pending-push") {
            // Unsent commits from an earlier failure. Reconnected, so send them.
            if matches!(report.phase.as_str(), "synced" | "pending-push" | "idle") {
                tick.ran.push("push".to_string());
                match self.engine.push() {
                    Ok(sent) => report = sent,
                    Err(err) => return self.handle_error(err, now, tick),
                }
            }
        }
        self.apply_report(&report, now, tick);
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
                self.announced = None;
                self.next_pull = now + self.settings.pull_interval();
                self.status.state = "idle".to_string();
                self.status.message = "同期済み".to_string();
                self.status.last_ok = Some(now_rfc3339());
            }
            "paused-conflict" => {
                let text = "このPCと相手のPCの両方が変更しました。ファイルごとにどちらを採用するか選んでください。両方の内容は退避してあります。";
                self.paused = Some("paused-conflict".to_string());
                self.dirty = false;
                self.last_change = None;
                self.status.dirty = false;
                self.status.state = "paused-conflict".to_string();
                self.status.message = text.to_string();
                self.next_pull = now + self.settings.pull_interval();
                self.announce(
                    NoticeKind::Conflict,
                    "paused-conflict",
                    "競合しました",
                    text,
                    tick,
                );
            }
            "open-unsynced" => {
                let text = "Unity を閉じてから、復帰の操作（やり直す／この状態を記録）を選んでください。自動では commit しません。";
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
                    self.status.state = "error".to_string();
                    self.status.message = display.clone();
                    self.announce(
                        NoticeKind::Error,
                        &display,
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

    fn recheck_pause(&mut self, now: Instant, tick: &mut Tick) {
        match self.engine.status() {
            Ok(report) if !matches!(report.phase.as_str(), "paused-conflict" | "open-unsynced") => {
                self.paused = None;
                self.announced = None;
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
        if self.announced.as_ref() == Some(&marker) {
            return;
        }
        self.announced = Some(marker);
        tick.notices.push(SyncNotice {
            project: self.name.clone(),
            path: self.status.path.clone(),
            kind,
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
    }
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
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else {
                return;
            };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            if event.paths.iter().any(|path| !ignored(&handler_root, path)) {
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

/// Most commands the worker applies between two ticks.
const COMMAND_BATCH: usize = 64;

enum Command {
    Enable(Vec<PathBuf>),
    Resolved(PathBuf),
    Wake(PathBuf),
    Hold(PathBuf, Sender<()>),
    Unhold(PathBuf),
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
            let started = (self.factory)(path)
                .and_then(|options| ProjectSyncer::new(path, options, self.settings.clone(), now));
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
        for syncer in self.syncers.values_mut() {
            for notice in syncer.tick(now).notices {
                sink(notice);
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
}
