// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Turning a project's switch off and on, and moving it (DESIGN §10A.5, §10A.6).
//!
//! Off: the project's syncer is held (a running operation finishes first, it
//! is not interrupted), uncommitted work becomes a local commit, and unsent
//! commits are shown so the user can send them first, keep them, or cancel.
//! Then the flag is written and this install's lock is released by
//! compare-and-swap on the oid it wrote last. When the server cannot be
//! reached the release is recorded as pending; while the switch is off, that
//! retry is the only Git or network work done for the project.
//!
//! On: the flag is written, then the journal and the pre-checks are looked at
//! again and the engine's `resume` fetches and compares histories. A
//! divergence is saved as a conflict (§6.4), so both sides are kept.
//!
//! Move: a stored row whose folder is gone is pointed at its new folder after
//! checking that it is the same project ([`crate::registry::relocate`]).
//!
//! Nothing here deletes files, `.git`, unsent commits, conflict branches, or
//! server data.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Serialize;

use super::AppService;
use crate::engine::{release_pending_on_disk, Engine, EngineReport, PACKAGES_UNREADABLE};
use crate::error::{Error, Result};
use crate::registry::{
    relocate, set_enabled, stored_projects, write_off_record, MutationReport, OffRecord,
};
use crate::timefmt::now_rfc3339;

/// How long the off and on steps wait for a running sync to finish.
const HOLD_WAIT: Duration = Duration::from_secs(15 * 60);

const OFF_DONE: &str =
    "同期をオフにしました。ファイル、.git、未送信の commit、退避ブランチ、サーバーのデータは残しています。";

/// What one switch-off call did.
#[derive(Debug, Clone, Serialize)]
pub struct SwitchOffReport {
    pub path: String,
    /// `off` (done), `choose` (unsent commits: ask, the switch is still on),
    /// or `failed` (sending first did not work, the switch is still on).
    pub state: String,
    pub unpushed: u32,
    pub last_commit_at: Option<String>,
    /// A local commit was made before turning off.
    pub committed: bool,
    /// The project is paused on a conflict; sending first is not possible.
    pub conflict: bool,
    /// `released`, `none`, `pending`, `other`, `error`, or empty when the
    /// release was not reached.
    pub lock: String,
    pub message: String,
    pub details: Vec<String>,
    pub registry: Option<MutationReport>,
}

impl SwitchOffReport {
    fn new(path: &Path) -> Self {
        Self {
            path: path.display().to_string(),
            state: String::new(),
            unpushed: 0,
            last_commit_at: None,
            committed: false,
            conflict: false,
            lock: String::new(),
            message: String::new(),
            details: Vec::new(),
            registry: None,
        }
    }
}

/// What one switch-on call did.
#[derive(Debug, Clone, Serialize)]
pub struct SwitchOnReport {
    pub message: String,
    pub registry: MutationReport,
    /// The engine's `resume` (fetch and divergence check), when it ran.
    pub resume: Option<EngineReport>,
}

/// A released-while-off retry, for the log and the tests.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OffRetry {
    pub path: String,
    pub phase: String,
    pub message: String,
}

/// Keeps one project's syncer stopped until dropped; then the switches are read again.
struct Hold<'a> {
    service: &'a AppService,
    path: PathBuf,
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        if let Ok(slot) = self.service.hub.lock() {
            if let Some(handle) = slot.as_ref() {
                handle.unhold(self.path.clone());
            }
        }
        let _ = self.service.refresh();
    }
}

impl AppService {
    /// Stop the project's syncer once its running operation has finished.
    fn hold_project(&self, path: &Path) -> Result<Hold<'_>> {
        let ack = match self.hub.lock() {
            Ok(slot) => slot.as_ref().map(|handle| handle.hold(path.to_path_buf())),
            Err(_) => None,
        };
        let hold = Hold {
            service: self,
            path: path.to_path_buf(),
        };
        if let Some(ack) = ack {
            match ack.recv_timeout(HOLD_WAIT) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
                Err(RecvTimeoutError::Timeout) => {
                    return Err(Error::message(
                        "実行中の同期が終わらないため、切り替えていません。終わってからもう一度試してください。",
                    ));
                }
            }
        }
        Ok(hold)
    }

    fn write_switch(&self, path: &Path, on: bool) -> Result<MutationReport> {
        let _registry = self.registry_lock.lock().map_err(|_| Error::Busy)?;
        set_enabled(&self.registry, path, on)
    }

    /// Turn the switch off (DESIGN §10A.5). `mode` is `ask`, `push` (send
    /// first, the recommended choice), or `keep` (stop with unsent commits).
    /// 「やめる」 is not a call: after `choose`, the switch is still on.
    pub fn switch_off(&self, project: &Path, mode: &str) -> Result<SwitchOffReport> {
        if !matches!(mode, "ask" | "push" | "keep") {
            return Err(Error::message("オフの方法が分かりません"));
        }
        let _busy = self.switching.try_lock().map_err(|_| Error::Busy)?;
        let row = self.row_for(project)?;
        let path = PathBuf::from(&row.path);
        let mut out = SwitchOffReport::new(&path);
        if !row.stored_enabled {
            let registry = self.write_switch(&path, false)?;
            out.state = "off".to_string();
            out.message = registry.message.clone();
            out.registry = Some(registry);
            return Ok(out);
        }
        if !row.folder_exists {
            if !row.can_disable {
                return Err(Error::message(row.switch_reason));
            }
            let registry = self.write_switch(&path, false)?;
            out.state = "off".to_string();
            out.message = registry.message.clone();
            out.registry = Some(registry);
            return Ok(out);
        }
        // DESIGN §10A.5: wait for an in-flight sync of this app to finish
        // before checking `can_disable`, so our own transient `.git/index.lock`
        // does not reject the switch. External locks (Unity or another Git
        // process) remain after holding and are still refused below.
        let hold = self.hold_project(&path)?;
        let row = self.row_for(&path)?;
        if !row.can_disable {
            return Err(Error::message(row.switch_reason));
        }
        if !((row.sandbox || row.real_project) && row.repo_ready) {
            // No repository to commit in or lock to release here (for example
            // a row that was turned on by hand for a real project). Flag only.
            let registry = self.write_switch(&path, false)?;
            out.state = "off".to_string();
            out.message = registry.message.clone();
            out.registry = Some(registry);
            return Ok(out);
        }
        let ctx = if mode == "ask" {
            None
        } else {
            self.progress_context("switch_off", Some(&path))
        };
        let mut guard = crate::progress::OperationGuard::start(
            ctx.as_ref(),
            if mode == "push" {
                "未送信の変更を送信中"
            } else {
                "同期をオフにしています"
            },
        );
        let engine = self.engine_with(&path, {
            let sub = ctx.as_ref().map(|c| c.subtask());
            move |o| o.progress(sub)
        })?;
        let check = match engine.switch_off_commit() {
            Ok(check) => check,
            Err(err) => {
                guard.finish_err("同期をオフにできませんでした", err.to_string());
                return Err(err);
            }
        };
        out.unpushed = check.report.unpushed;
        out.last_commit_at = check.last_commit_at.clone();
        out.committed = check.report.committed;
        out.conflict = check.report.phase == "paused-conflict";
        out.details.extend(check.report.messages.iter().cloned());
        if out.unpushed > 0 {
            match mode {
                "ask" => {
                    out.state = "choose".to_string();
                    out.message = unsent_text(out.unpushed);
                    return Ok(out);
                }
                "push" if out.conflict => {
                    out.state = "failed".to_string();
                    out.message = "競合で一時停止中のため送れません。オンのままです。先に競合を解決するか、「未送信のまま止める」を選んでください。".to_string();
                    guard.finish_err("同期をオフにできませんでした", out.message.clone());
                    return Ok(out);
                }
                "push" => match send_first(&engine) {
                    Ok(report) if sent_all(&report) => {
                        out.details.extend(report.messages.iter().cloned());
                        out.unpushed = 0;
                        out.last_commit_at = None;
                    }
                    Ok(report) => {
                        out.details.extend(report.messages.iter().cloned());
                        out.state = "failed".to_string();
                        out.message = format!(
                            "送信できなかったので、オンのままです（{}）。{}「未送信のまま止める」も選べます。",
                            report.phase,
                            report
                                .messages
                                .last()
                                .map(|text| format!("{text} "))
                                .unwrap_or_default()
                        );
                        guard.finish_err("同期をオフにできませんでした", out.message.clone());
                        return Ok(out);
                    }
                    Err(err) => {
                        out.state = "failed".to_string();
                        out.message = format!(
                            "送信できなかったので、オンのままです（{err}）。「未送信のまま止める」も選べます。"
                        );
                        guard.finish_err("同期をオフにできませんでした", out.message.clone());
                        return Ok(out);
                    }
                },
                _ => {}
            }
        }
        if ctx.is_none() {
            // `mode == "ask"` with no unsent changes only emits once we actually release & switch off.
            let release_ctx = self.progress_context("switch_off", Some(&path));
            guard = crate::progress::OperationGuard::start(
                release_ctx.as_ref(),
                "同期をオフにしています",
            );
        }
        let registry = match self.write_switch(&path, false) {
            Ok(reg) => reg,
            Err(err) => {
                guard.finish_err("同期をオフにできませんでした", err.to_string());
                return Err(err);
            }
        };
        let record = OffRecord {
            unpushed: out.unpushed,
            last_commit_at: out.last_commit_at.clone(),
            at: now_rfc3339(),
        };
        if let Err(err) = write_off_record(&path, &record) {
            out.details
                .push(format!("未送信件数の記録を書けませんでした: {err}"));
        }
        let mut message = OFF_DONE.to_string();
        if out.unpushed > 0 {
            message.push_str(&format!(
                "未送信 {} 件はこのPCの main に残しています（送っていません）。",
                out.unpushed
            ));
        }
        match engine.switch_off_release() {
            Ok(report) => {
                out.lock = match (report.phase.as_str(), report.lock_state.as_str()) {
                    ("release-pending", _) => "pending",
                    (_, "other") => "other",
                    _ if report.messages.iter().any(|m| m.contains("解放しました")) => {
                        "released"
                    }
                    _ => "none",
                }
                .to_string();
                if let Some(text) = report.messages.last() {
                    message.push_str(text);
                }
            }
            Err(err) => {
                out.lock = "error".to_string();
                message.push_str(&format!("ロックの解放を確かめられませんでした: {err}"));
            }
        }
        out.state = "off".to_string();
        out.message = message;
        out.registry = Some(registry);
        guard.finish_ok("同期をオフにしました");
        drop(hold);
        Ok(out)
    }

    /// Turn the switch on again (DESIGN §10A.5, the last bullet). The syncer
    /// starts only after the resume has finished.
    pub fn switch_on(&self, project: &Path) -> Result<SwitchOnReport> {
        let _busy = self.switching.try_lock().map_err(|_| Error::Busy)?;
        let row = self.row_for(project)?;
        let path = PathBuf::from(&row.path);
        if row.stored_enabled {
            let registry = self.write_switch(&path, true)?;
            return Ok(SwitchOnReport {
                message: registry.message.clone(),
                registry,
                resume: None,
            });
        }
        if !row.switch_enabled {
            return Err(Error::message(row.switch_reason));
        }
        let hold = self.hold_project(&path)?;
        let registry = self.write_switch(&path, true)?;
        let ctx = self.progress_context("switch_on", Some(&path));
        let mut guard = crate::progress::OperationGuard::start(ctx.as_ref(), "同期を再開中");
        let sub = ctx.as_ref().map(|c| c.subtask());
        let resumed = self
            .engine_with(&path, move |o| o.progress(sub))
            .and_then(|engine| {
                // Journal and pre-checks first (a hand-made Git change while off),
                // then fetch and compare. A divergence is saved, not merged.
                let _ = engine.status();
                engine.resume()
            });
        let (message, resume) = match resumed {
            Ok(report) => {
                let text = resume_text(&report);
                if Engine::is_error_phase(&report.phase) {
                    guard.finish_err("同期の再開を確認できませんでした", text.clone());
                } else {
                    guard.finish_ok("同期をオンにしました");
                }
                (text, Some(report))
            }
            Err(err) => {
                let text = format!(
                    "同期オンを記録しました。再開前の確認は完了していません（{err}）。自動同期が続けて試します。"
                );
                guard.finish_err("同期の再開を確認できませんでした", text.clone());
                (text, None)
            }
        };
        drop(hold);
        Ok(SwitchOnReport {
            message,
            registry,
            resume,
        })
    }

    /// Give a project whose folder is gone its new folder (DESIGN §10A.6).
    pub fn relocate_project(&self, project: &Path, new_path: &Path) -> Result<MutationReport> {
        let report = {
            let _registry = self.registry_lock.lock().map_err(|_| Error::Busy)?;
            relocate(&self.registry, project, new_path)?
        };
        let _ = self.refresh();
        Ok(report)
    }

    /// While a switch is off, retry only a lock release that was recorded as
    /// pending. Rows without one are not touched: no Git, no network.
    pub fn retry_off_releases(&self) -> Vec<OffRetry> {
        let Ok(rows) = stored_projects(&self.registry) else {
            return Vec::new();
        };
        let mut done = Vec::new();
        for row in rows {
            if row.enabled || !release_pending_on_disk(&row.path) {
                continue;
            }
            let result = self
                .engine_for(&row.path)
                .and_then(|engine: Engine| engine.retry_off_release());
            let (phase, message) = match result {
                Ok(report) => (
                    report.phase.clone(),
                    report.messages.last().cloned().unwrap_or_default(),
                ),
                Err(err) => ("error".to_string(), err.to_string()),
            };
            done.push(OffRetry {
                path: row.path.display().to_string(),
                phase,
                message,
            });
        }
        done
    }
}

/// The retry loop for releases left pending by a switch-off, for a host that
/// keeps one service for the life of the process. It never ends and keeps
/// `service` alive; use [`spawn_off_retry_loop_until`] when the host can
/// turn sync off.
pub fn spawn_off_retry_loop(service: Arc<AppService>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(service.settings().retry());
        let _ = service.retry_off_releases();
    });
}

/// [`AppService::retry_off_releases`] every `retry_seconds`, until `stop`
/// receives a message or its sender is dropped, or the service is gone.
/// Holds only a weak reference between rounds, so dropping the host's
/// `Arc` ends the loop at its next wake-up; a wait is cut short by `stop`.
pub fn spawn_off_retry_loop_until(service: Weak<AppService>, stop: Receiver<()>) -> JoinHandle<()> {
    std::thread::spawn(move || loop {
        let Some(wait) = service.upgrade().map(|service| service.settings().retry()) else {
            return;
        };
        match stop.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(service) = service.upgrade() else {
            return;
        };
        let _ = service.retry_off_releases();
    })
}

/// One push, and when the remote moved first, one pull then one push, like the syncer.
fn send_first(engine: &Engine) -> Result<EngineReport> {
    let mut report = engine.push()?;
    if report.phase == "behind" {
        report = engine.pull()?;
        if report.phase == "synced" && report.ahead > 0 {
            report = engine.push()?;
        }
    }
    Ok(report)
}

/// `main` reached the server and nothing is left to send. A release that is
/// still pending is finished by the switch-off's own release.
fn sent_all(report: &EngineReport) -> bool {
    matches!(
        report.phase.as_str(),
        "synced" | "idle" | "no-remote-main" | "release-pending"
    ) && report.ahead == 0
}

/// The switch-off question. The time of the last unsent commit is not in the
/// text: it is ISO 8601 in `last_commit_at`, and the window shows it in local
/// time like the conflict screen and the notices.
fn unsent_text(count: u32) -> String {
    format!("このPCに未送信の変更が {count} 件あります。")
}

/// What turning the switch on did, by the phase `resume` ended in. The
/// syncer starts right after this and pushes what is unsent (it starts
/// dirty), so unsent commits are not a stop by themselves.
fn resume_text(report: &EngineReport) -> String {
    const ON: &str = "同期をオンにしました。";
    let unsent = if report.unpushed > 0 {
        unsent_text(report.unpushed)
    } else {
        String::new()
    };
    let rest = match report.phase.as_str() {
        "paused-conflict" => "オフの間に相手のPCでも変更されていて履歴が分かれていたため、競合として退避しました（両方の内容が残っています）。競合の画面でファイルごとに選んでください。".to_string(),
        "open-unsynced" => "ただし、同期の途中で Unity が開かれた状態のため止まっています。Unity を閉じてから、復帰の操作（やり直す／この状態を記録）を選んでください。自動では commit しません。".to_string(),
        "offline" => format!(
            "ただし、サーバーに届かないため、オフの間の変更の確認（取得と比較）はまだ済んでいません。{unsent}ファイルと commit はこのPCに残してあります。つながったら自動同期が続けます。"
        ),
        "locked" => "ほかのPCが編集中です（ロック中）。このPCの変更は、そのPCの作業が終わってから自動同期が送ります。".to_string(),
        "stale-suspected" => STALE_LOCK.to_string(),
        "lock-unknown" | "lock-lost" | "lock-ref-unsupported" => format!("{unsent}{UNKNOWN_LOCK}"),
        "release-pending" => format!(
            "{unsent}前回のロックの解放がまだ済んでいません。サーバーにつながったら自動同期がやり直します。"
        ),
        "lfs-incomplete" => format!(
            "ただし、大きなファイル（Git LFS）の取得が完了していないため止まっています。{unsent}Git LFS が使えるか、サーバーにつながるかを確かめてください。自動同期がやり直します。"
        ),
        "resolve-failed" | "sent-resolve-incomplete"
            if report.resolve_state == PACKAGES_UNREADABLE =>
        {
            format!(
                "ただし、Packages のファイル（manifest.json か vpm-manifest.json）を読めないため止まっています。{unsent}ファイルの中身を直してください。"
            )
        }
        "resolve-failed" | "sent-resolve-incomplete" => format!(
            "ただし、VPM パッケージの復元（vrc-get resolve）が完了していないため止まっています。{unsent}vrc-get が使えるかを確かめてください。"
        ),
        "synced" | "idle" | "no-remote-main" | "pending-push" if report.unpushed > 0 => {
            match report.lock_state.as_str() {
                "other" => format!(
                    "{unsent}ほかのPCが編集中（ロック中）のため、まだ送っていません。そのPCの作業が終わってから自動同期が送ります。"
                ),
                "stale-suspected" => format!("{unsent}{STALE_LOCK}"),
                "unknown" => format!("{unsent}{UNKNOWN_LOCK}"),
                _ => format!("{unsent}自動同期が続けて送ります。"),
            }
        }
        "synced" | "idle" | "no-remote-main" | "pending-push" => String::new(),
        other => format!(
            "ただし、再開時の確認が完了していません（{other}）。{}",
            report.messages.last().cloned().unwrap_or_default()
        ),
    };
    format!("{ON}{rest}")
}

const STALE_LOCK: &str = "ほかのPCのロックが古くなっている疑いがあるため、送っていません。自動では奪いません。そのPCを確認してください。";

const UNKNOWN_LOCK: &str =
    "ロックの状態を読めないため、まだ送っていません。変更はこのPCに残してあります。自動同期がやり直します。";

#[cfg(test)]
mod tests {
    use super::*;

    fn resumed(phase: &str, unpushed: u32, lock_state: &str) -> String {
        let mut report = EngineReport::new("resume");
        report.phase = phase.to_string();
        report.unpushed = unpushed;
        report.lock_state = lock_state.to_string();
        report
            .messages
            .push("未送信の commit が 1 件ある。".to_string());
        resume_text(&report)
    }

    const PHASES: &[&str] = &[
        "synced",
        "idle",
        "no-remote-main",
        "pending-push",
        "paused-conflict",
        "open-unsynced",
        "offline",
        "locked",
        "stale-suspected",
        "lock-unknown",
        "lock-lost",
        "lock-ref-unsupported",
        "release-pending",
        "lfs-incomplete",
        "resolve-failed",
        "sent-resolve-incomplete",
    ];

    #[test]
    fn unsent_commits_after_turning_on_read_as_sent_next_not_as_a_stop() {
        for phase in ["pending-push", "no-remote-main", "synced"] {
            let text = resumed(phase, 1, "free");
            assert_eq!(
                text,
                "同期をオンにしました。このPCに未送信の変更が 1 件あります。自動同期が続けて送ります。",
                "{phase}"
            );
        }
        assert_eq!(resumed("synced", 0, "free"), "同期をオンにしました。");
    }

    #[test]
    fn another_pcs_lock_says_the_unsent_commits_wait() {
        let text = resumed("pending-push", 2, "other");
        assert!(text.contains("未送信の変更が 2 件"), "{text}");
        assert!(text.contains("ほかのPCが編集中"), "{text}");
        assert!(!text.contains("続けて送ります"), "{text}");
        let stale = resumed("pending-push", 1, "stale-suspected");
        assert!(stale.contains("そのPCを確認してください"), "{stale}");
        let unknown = resumed("pending-push", 1, "unknown");
        assert!(unknown.contains("ロックの状態を読めない"), "{unknown}");
    }

    #[test]
    fn every_resume_phase_reads_politely_without_internal_names() {
        for phase in PHASES {
            for (unpushed, lock) in [(0, "free"), (1, "free"), (1, "other")] {
                let text = resumed(phase, unpushed, lock);
                assert!(
                    text.starts_with("同期をオンにしました。"),
                    "{phase}: {text}"
                );
                assert!(!text.contains(phase), "{phase}: {text}");
                assert!(!text.contains("止まりました"), "{phase}: {text}");
                assert!(!text.contains("ある。"), "{phase}: {text}");
                assert!(text.ends_with('。'), "{phase}: {text}");
            }
        }
        // A phase this text does not know keeps its name, in parentheses only.
        let unknown = resumed("something-new", 0, "free");
        assert!(unknown.contains("（something-new）"), "{unknown}");
    }

    #[test]
    fn stops_say_what_to_do_next() {
        assert!(resumed("paused-conflict", 1, "free").contains("競合の画面"));
        assert!(resumed("open-unsynced", 0, "free").contains("Unity を閉じてから"));
        assert!(resumed("offline", 1, "free").contains("つながったら"));
        assert!(resumed("lfs-incomplete", 0, "free").contains("Git LFS が使えるか"));
        assert!(resumed("resolve-failed", 0, "free").contains("vrc-get が使えるか"));
        assert!(resumed("stale-suspected", 0, "free").contains("そのPCを確認してください"));
    }

    #[test]
    fn broken_package_files_are_named_instead_of_vrc_get() {
        for phase in ["resolve-failed", "sent-resolve-incomplete"] {
            let mut report = EngineReport::new("resume");
            report.phase = phase.to_string();
            report.resolve_state = PACKAGES_UNREADABLE.to_string();
            let text = resume_text(&report);
            assert!(text.contains("Packages のファイル"), "{phase}: {text}");
            assert!(text.contains("直してください"), "{phase}: {text}");
            assert!(!text.contains("vrc-get"), "{phase}: {text}");
        }
    }

    /// A service whose config lives in a fresh temp folder with the given
    /// `retry_seconds` (no projects, so a retry round touches nothing).
    fn quick_service(tag: &str, retry_seconds: u64) -> (Arc<AppService>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "vcc-git-sync-off-retry-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        crate::autosync::AutoSettings {
            retry_seconds,
            ..Default::default()
        }
        .save(&config)
        .unwrap();
        let service = AppService::new(
            crate::registry::RegistryOptions {
                config_path: config,
                vcc_root: dir.join("vcc"),
            },
            PathBuf::new(),
        );
        (Arc::new(service), dir)
    }

    fn joins_within(join: JoinHandle<()>, limit: Duration) -> bool {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = join.join();
            let _ = done.send(());
        });
        finished.recv_timeout(limit).is_ok()
    }

    #[test]
    fn the_stoppable_off_retry_loop_ends_when_its_sender_is_dropped() {
        let (service, dir) = quick_service("sender", 1);
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let join = spawn_off_retry_loop_until(Arc::downgrade(&service), stopped);
        // Let it run a couple of rounds. Between rounds it holds no strong
        // reference (it upgrades only for a moment during one).
        std::thread::sleep(Duration::from_millis(2500));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&service) != 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(Arc::strong_count(&service), 1);
        assert!(!join.is_finished());
        drop(stop);
        assert!(joins_within(join, Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(dir);

        // The stop cuts a long wait short: with a minute between rounds, a
        // loop that slept the whole wait before looking at `stop` would
        // still be waiting when the join limit runs out.
        let (service, dir) = quick_service("sender-long", 60);
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let join = spawn_off_retry_loop_until(Arc::downgrade(&service), stopped);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!join.is_finished());
        drop(stop);
        assert!(joins_within(join, Duration::from_secs(5)));
        // A message stops it too, in the middle of the wait.
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let join = spawn_off_retry_loop_until(Arc::downgrade(&service), stopped);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!join.is_finished());
        stop.send(()).unwrap();
        assert!(joins_within(join, Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_stoppable_off_retry_loop_ends_when_the_service_is_gone() {
        let (service, dir) = quick_service("service", 1);
        let (_stop, stopped) = std::sync::mpsc::channel::<()>();
        let join = spawn_off_retry_loop_until(Arc::downgrade(&service), stopped);
        drop(service);
        // Ends at its next wake-up (retry_seconds = 1), sender still alive.
        assert!(joins_within(join, Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sync_now_refuses_a_project_held_by_a_switch_while_its_row_is_still_listed() {
        use crate::autosync::{AutoSettings, OptionsFactory, SyncHub, SyncNotice};
        use std::sync::mpsc::channel;
        let (service, dir) = quick_service("held", 60);
        let project = dir.join("MyWorld");
        // Starting the project blocks until released, so the worker stays
        // busy: the hold below is not acknowledged yet and the row the
        // handle seeded for the project is still listed.
        let (entered_tx, entered) = channel::<()>();
        let (release, release_rx) = channel::<()>();
        let gate = std::sync::Mutex::new((entered_tx, release_rx));
        let factory: OptionsFactory = Arc::new(move |_: &Path| {
            if let Ok(gate) = gate.lock() {
                let _ = gate.0.send(());
                let _ = gate.1.recv();
            }
            Err(Error::message("not a project"))
        });
        let hub = SyncHub::new(
            AutoSettings::default(),
            factory,
            Arc::new(|_: SyncNotice| {}),
        );
        let handle = hub.spawn(Duration::from_secs(3600));
        handle.enable(vec![project.clone()]);
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        *service.hub.lock().unwrap() = Some(handle);
        let listed = |service: &AppService| {
            service
                .statuses()
                .iter()
                .any(|status| Path::new(&status.path) == project)
        };
        assert!(listed(&service));
        assert!(service.sync_now(&project).is_ok());

        let ack = service
            .hub
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .hold(project.clone());
        assert!(listed(&service));
        let refused = service.sync_now(&project).unwrap_err().to_string();
        assert!(refused.contains("オンになっていません"), "{refused}");

        drop(release);
        ack.recv_timeout(Duration::from_secs(10)).unwrap();
        service.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_switch_off_question_leaves_the_time_to_the_window() {
        assert_eq!(unsent_text(1), "このPCに未送信の変更が 1 件あります。");
    }
}
