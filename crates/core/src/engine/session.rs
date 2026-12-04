// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The lock this PC holds while Unity is open (DESIGN §6.3, §10.1,
//! 2026-12-04).
//!
//! The ref and its compare-and-swap writes are the ones every push already
//! uses (`refs/vcc-git-sync/lock`, §6.2). A *session* lock differs from the
//! temporary lock of a push only in who releases it: a push keeps it, and
//! the end of the Unity session releases it ([`Engine::end_session_lock`]
//! hands it back to the next push, [`Engine::release_session_lock`] lets go
//! at once). Another PC's lock is never replaced here; the only takeover is
//! [`Engine::takeover_stale_lock`], an explicit user action against the oid
//! the user saw, and only while that lock is stale-suspected.

use serde::Serialize;

use super::{offline_text, write_json, Engine, EngineReport, RELEASE_PENDING_TEXT};
use crate::error::{Error, Result};
use crate::git_ops::{heartbeat_is_stale, LockView};

/// What a session lock call found or did.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionLock {
    /// `mine` (held for the session), `locked` (another PC holds it),
    /// `stale-suspected` (another PC's heartbeat is older than
    /// `stale_after_ms`), `lost` (our lock was taken or removed), `free`,
    /// `offline` (the server could not be reached), `unknown` (the lock's
    /// contents cannot be read), `unsupported` (the server refuses the lock
    /// ref), `release-pending` (the release waits for the server), or `off`
    /// (the engine lock is turned off).
    pub state: String,
    /// This call made it a session lock (it was free, or only a push's
    /// temporary lock). A launch releases such a lock when it fails.
    pub acquired: bool,
    /// The lock commit, or the other PC's when it is theirs.
    pub oid: String,
    /// The other PC's name when another PC holds it.
    pub owner_host: Option<String>,
    /// That PC's last heartbeat (UTC, RFC 3339).
    pub heartbeat_at: Option<String>,
    /// What happened, for the screen.
    pub message: String,
}

impl SessionLock {
    fn new(state: &str, message: impl Into<String>) -> Self {
        Self {
            state: state.to_string(),
            acquired: false,
            oid: String::new(),
            owner_host: None,
            heartbeat_at: None,
            message: message.into(),
        }
    }

    fn mine(oid: &str, acquired: bool) -> Self {
        let mut lock = Self::new(
            "mine",
            if acquired {
                "ロックを取得しました。Unity を閉じて送信が終わるまで保持します。"
            } else {
                "このPCのロックを更新しました。"
            },
        );
        lock.oid = oid.to_string();
        lock.acquired = acquired;
        lock
    }

    fn unreachable(err: &Error) -> Self {
        Self::new(
            "offline",
            format!("サーバーに届かないため、ロックを確認できませんでした: {err}"),
        )
    }
}

impl Engine {
    /// Take the lock for a Unity session, or keep it when it is already
    /// this install's (the heartbeat is sent then). Another PC's lock is
    /// reported as `locked` or `stale-suspected` with its PC name and last
    /// heartbeat, and is left alone.
    pub fn acquire_session_lock(&self) -> Result<SessionLock> {
        self.with_lock(|engine| {
            let mut report = EngineReport::new("session-lock");
            engine.hydrate(&mut report);
            engine.session_acquire_inner(&mut report)
        })
    }

    /// Send the session heartbeat (compare-and-swap on the oid this install
    /// wrote last). When another PC took the lock, or it is gone, the
    /// session is `lost`: that is recorded, so automatic sending stays off
    /// until [`Self::clear_session_lock_lost`]. Offline is `offline` and
    /// changes nothing.
    pub fn heartbeat_session_lock(&self) -> Result<SessionLock> {
        self.with_lock(|engine| engine.session_heartbeat_inner())
    }

    /// Let go of this install's lock now (compare-and-swap; another PC's
    /// lock is never deleted). The release is recorded as pending first, so
    /// a cut connection retries it like every pending release.
    pub fn release_session_lock(&self) -> Result<SessionLock> {
        self.with_lock(|engine| {
            let mut report = EngineReport::new("session-release");
            engine.hydrate(&mut report);
            engine.release_session_into(&mut report)?;
            Ok(session_from_release(&report))
        })
    }

    /// The Unity session is over: the lock goes back to being a push's
    /// temporary lock, so the next push (or a push with nothing to send)
    /// releases it after sending. No Git command runs. Returns whether a
    /// session lock was held.
    pub fn end_session_lock(&self) -> Result<bool> {
        self.with_lock(|engine| {
            let mut state = engine.load_persisted();
            if !state.session_lock {
                return Ok(false);
            }
            state.session_lock = false;
            if state.lock_state == "mine" && !state.lock_oid.is_empty() {
                state.lock_temporary = true;
                state.session_handoff = true;
            }
            write_json(&engine.state_path(), &state)?;
            Ok(true)
        })
    }

    /// Take over another PC's lock that is stale-suspected (its heartbeat
    /// is older than `stale_after_ms`), only by compare-and-swap against
    /// `observed_oid`, the oid the user was shown. A live lock, a changed
    /// lock, or an unreadable one is refused and nothing is written. The
    /// taken lock is held for a session.
    pub fn takeover_stale_lock(&self, observed_oid: &str) -> Result<SessionLock> {
        self.with_lock(|engine| {
            if !engine.options.engine_lock {
                return Err(Error::message(
                    "ロックを使わない設定のため、引き継ぎはできません。",
                ));
            }
            engine.repo.ensure_origin(&engine.options.remote)?;
            let view = engine.repo.read_lock()?.ok_or_else(|| {
                Error::message("ロックはもう外れています。引き継ぐ必要はありません。")
            })?;
            let body = view
                .body
                .as_ref()
                .ok_or_else(|| Error::message("ロックの中身が読めないため、引き継ぎません。"))?;
            if body.owner == engine.options.install_id {
                return Err(Error::message(
                    "このPCのロックです。引き継ぐ必要はありません。",
                ));
            }
            if !heartbeat_is_stale(&body.heartbeat_at, engine.options.stale_after_ms) {
                return Err(Error::message(format!(
                    "{} のロックはまだ応答があります（最後の応答 {}）。引き継ぎません。",
                    body.host, body.heartbeat_at
                )));
            }
            let id = engine.lock_identity();
            let handle = engine
                .repo
                .steal_lock(&engine.options.remote, &id, observed_oid)?;
            let mut report = EngineReport::new("takeover");
            engine.hydrate(&mut report);
            engine.remember_session(&mut report, &handle.oid)?;
            let mut lock = SessionLock::mine(&handle.oid, true);
            lock.message = format!(
                "{} の応答が途絶えたロックを引き継ぎました。main は送っていません。",
                body.host
            );
            Ok(lock)
        })
    }

    /// The lock ref on the server, read with `ls-remote` only. When its oid
    /// is `known`, the state is `unchanged` and nothing is fetched; a new oid
    /// is read (one fetch of the lock ref) to tell whose it is.
    pub fn peek_remote_lock(&self, known: Option<&str>) -> Result<SessionLock> {
        self.with_lock(|engine| {
            if !engine.options.engine_lock {
                return Ok(SessionLock::new("off", ""));
            }
            engine.repo.ensure_origin(&engine.options.remote)?;
            let oid = match engine.repo.ls_remote("refs/vcc-git-sync/lock") {
                Ok(oid) => oid,
                Err(err) if offline_text(&err) => return Ok(SessionLock::unreachable(&err)),
                Err(err) => return Err(err),
            };
            let Some(oid) = oid else {
                return Ok(SessionLock::new("free", "ロックは外れています。"));
            };
            if known == Some(oid.as_str()) {
                let mut lock = SessionLock::new("unchanged", "");
                lock.oid = oid;
                return Ok(lock);
            }
            match engine.repo.read_lock() {
                Ok(Some(view)) => Ok(engine.classify_view(&view)),
                Ok(None) => Ok(SessionLock::new("free", "ロックは外れています。")),
                Err(err) if offline_text(&err) => Ok(SessionLock::unreachable(&err)),
                Err(err) => Err(err),
            }
        })
    }

    /// A session lock is recorded as held. Reads `state.json` only.
    pub fn session_lock_held(&self) -> bool {
        self.load_persisted().session_lock
    }

    /// A heartbeat found the session lock lost and the user has not acted
    /// yet. Reads `state.json` only.
    pub fn session_lock_lost(&self) -> bool {
        self.load_persisted().session_lock_lost
    }

    /// The user acted on a lost session lock: automatic sending may resume.
    pub fn clear_session_lock_lost(&self) -> Result<()> {
        self.with_lock(|engine| {
            let mut state = engine.load_persisted();
            if !state.session_lock_lost {
                return Ok(());
            }
            state.session_lock_lost = false;
            if state.phase == "lock-lost" {
                state.phase = "idle".to_string();
            }
            write_json(&engine.state_path(), &state)
        })
    }

    pub(super) fn session_acquire_inner(&self, report: &mut EngineReport) -> Result<SessionLock> {
        if !self.options.engine_lock {
            return Ok(SessionLock::new("off", ""));
        }
        self.repo.ensure_origin(&self.options.remote)?;
        let id = self.lock_identity();
        let was_session = self.load_persisted().session_lock;
        let view = match self.repo.read_lock() {
            Ok(view) => view,
            Err(err) if offline_text(&err) => return Ok(SessionLock::unreachable(&err)),
            Err(err) => {
                return Ok(SessionLock::new(
                    "unknown",
                    format!("ロックを確認できませんでした: {err}"),
                ))
            }
        };
        let view = match view {
            None => match self
                .repo
                .acquire_lock_expect_free(&self.options.remote, &id)
            {
                Ok(handle) => {
                    self.remember_session(report, &handle.oid)?;
                    report.steps.push("lock-acquire".to_string());
                    return Ok(SessionLock::mine(&handle.oid, true));
                }
                Err(err) if offline_text(&err) => return Ok(SessionLock::unreachable(&err)),
                Err(Error::LockHeld { .. }) => match self.repo.read_lock() {
                    // Both PCs saw it free; the other one wrote first.
                    Ok(Some(view)) => view,
                    Ok(None) => {
                        return Ok(SessionLock::new(
                            "unknown",
                            "ロックの取得結果を読めませんでした。",
                        ))
                    }
                    Err(err) if offline_text(&err) => return Ok(SessionLock::unreachable(&err)),
                    Err(err) => {
                        return Ok(SessionLock::new(
                            "unknown",
                            format!("ロックを確認できませんでした: {err}"),
                        ))
                    }
                },
                Err(err) => {
                    return Ok(SessionLock::new(
                        "unsupported",
                        format!("サーバーがロック用の ref を受け付けません: {err}"),
                    ))
                }
            },
            Some(view) => view,
        };
        let ours = view
            .body
            .as_ref()
            .is_some_and(|body| body.owner == id.owner);
        if !ours {
            return Ok(self.classify_view(&view));
        }
        match self
            .repo
            .heartbeat_lock(&self.options.remote, &id, &view.oid)
        {
            Ok(handle) => {
                self.remember_session(report, &handle.oid)?;
                report.steps.push("lock-heartbeat".to_string());
                Ok(SessionLock::mine(&handle.oid, !was_session))
            }
            Err(err) if offline_text(&err) => Ok(SessionLock::unreachable(&err)),
            Err(_) => match self.repo.read_lock() {
                Ok(Some(view)) => Ok(self.classify_view(&view)),
                _ => Ok(SessionLock::new(
                    "unknown",
                    "ロックの更新結果を読めませんでした。",
                )),
            },
        }
    }

    fn session_heartbeat_inner(&self) -> Result<SessionLock> {
        if !self.options.engine_lock {
            return Ok(SessionLock::new("off", ""));
        }
        self.repo.ensure_origin(&self.options.remote)?;
        let state = self.load_persisted();
        let remembered = self.repo.remembered_lock_oid(&self.options.remote)?;
        if !state.session_lock && remembered.is_none() {
            return Ok(SessionLock::new("free", "このPCはロックを持っていません。"));
        }
        let id = self.lock_identity();
        let view = match self.repo.read_lock() {
            Ok(view) => view,
            Err(err) if offline_text(&err) => return Ok(SessionLock::unreachable(&err)),
            Err(err) => {
                return Ok(SessionLock::new(
                    "unknown",
                    format!("ロックを確認できませんでした: {err}"),
                ))
            }
        };
        let found = match view {
            Some(view)
                if view
                    .body
                    .as_ref()
                    .is_some_and(|body| body.owner == id.owner) =>
            {
                match self
                    .repo
                    .heartbeat_lock(&self.options.remote, &id, &view.oid)
                {
                    Ok(handle) => {
                        let mut report = EngineReport::new("session-heartbeat");
                        self.hydrate(&mut report);
                        self.remember_session(&mut report, &handle.oid)?;
                        return Ok(SessionLock::mine(&handle.oid, false));
                    }
                    Err(err) if offline_text(&err) => return Ok(SessionLock::unreachable(&err)),
                    // The oid moved between the read and the push: read again.
                    Err(_) => self.repo.read_lock().ok().flatten(),
                }
            }
            other => other,
        };
        let mut lost = match &found {
            Some(view) => self.classify_view(view),
            None => SessionLock::new("free", ""),
        };
        if lost.state == "mine" {
            // Still ours (another engine of this install wrote a heartbeat).
            let mut report = EngineReport::new("session-heartbeat");
            self.hydrate(&mut report);
            self.remember_session(&mut report, &lost.oid)?;
            return Ok(SessionLock::mine(&lost.oid, false));
        }
        lost.state = "lost".to_string();
        lost.message = match &lost.owner_host {
            Some(host) => format!(
                "ロックを {host} に取られました。このPCの変更は送信しません。Unity を閉じたら、対応を選んでください。"
            ),
            None => "ロックが外されていました。このPCの変更は送信しません。Unity を閉じたら、対応を選んでください。".to_string(),
        };
        self.repo.forget_remembered_lock()?;
        let mut state = self.load_persisted();
        state.session_lock = false;
        state.session_lock_lost = true;
        state.lock_temporary = false;
        state.release_pending = false;
        state.release_oid.clear();
        state.lock_state = "lost".to_string();
        state.lock_oid = lost.oid.clone();
        state.phase = "lock-lost".to_string();
        state.message = lost.message.clone();
        write_json(&self.state_path(), &state)?;
        Ok(lost)
    }

    /// Release the lock this install holds, if any, into `report`. Pending
    /// first, then the compare-and-swap delete; offline leaves it pending.
    pub(super) fn release_session_into(&self, report: &mut EngineReport) -> Result<()> {
        let state = self.load_persisted();
        let expect = if state.release_pending && !state.release_oid.is_empty() {
            Some(state.release_oid.clone())
        } else {
            self.repo.remembered_lock_oid(&self.options.remote)?
        };
        let Some(expect) = expect else {
            if state.session_lock {
                let mut state = state;
                state.session_lock = false;
                write_json(&self.state_path(), &state)?;
            }
            report.lock_state = "free".to_string();
            return Ok(());
        };
        self.write_release_state(true, &expect)?;
        let id = self.lock_identity();
        match self.repo.release_lock(&self.options.remote, &id, &expect) {
            Ok(()) => {
                self.write_release_state(false, "")?;
                report.release_pending = false;
                report.lock_temporary = false;
                report.release_oid.clear();
                report.lock_oid.clear();
                report.lock_state = "free".to_string();
                report.messages.push("ロックを解放しました。".to_string());
            }
            Err(err @ (Error::LockHeld { .. } | Error::Safety(_))) => {
                self.write_release_state(false, "")?;
                self.repo.forget_remembered_lock()?;
                report.release_pending = false;
                report.lock_temporary = false;
                report.lock_state = "other".to_string();
                report.messages.push(format!(
                    "ロックはすでにこのPCのものではないため、何も消しませんでした（{err}）。"
                ));
            }
            Err(_) => {
                let mut state = self.load_persisted();
                state.session_lock = false;
                write_json(&self.state_path(), &state)?;
                report.release_pending = true;
                report.release_oid = expect;
                report.lock_state = "mine".to_string();
                report.messages.push(RELEASE_PENDING_TEXT.to_string());
            }
        }
        Ok(())
    }

    /// Record `oid` as this install's lock, held for a session.
    fn remember_session(&self, report: &mut EngineReport, oid: &str) -> Result<()> {
        self.remember_mine(report, oid, false);
        report.release_pending = false;
        report.lock_owner = None;
        report.lock_heartbeat_at = None;
        let mut state = self.load_persisted();
        state.lock_state = "mine".to_string();
        state.lock_oid = oid.to_string();
        state.release_oid = oid.to_string();
        state.lock_temporary = false;
        state.release_pending = false;
        state.session_lock = true;
        state.session_handoff = false;
        state.session_lock_lost = false;
        if state.phase == "lock-lost" {
            state.phase = "idle".to_string();
        }
        write_json(&self.state_path(), &state)
    }

    /// Someone else's lock (or an unreadable one), as the screen shows it.
    fn classify_view(&self, view: &LockView) -> SessionLock {
        let mut lock = match &view.body {
            Some(body) if body.owner == self.options.install_id => {
                let mut lock = SessionLock::new("mine", "このPCのロックです。");
                lock.oid = view.oid.clone();
                return lock;
            }
            Some(body) => {
                let stale = heartbeat_is_stale(&body.heartbeat_at, self.options.stale_after_ms);
                let mut lock = if stale {
                    SessionLock::new(
                        "stale-suspected",
                        format!(
                            "{} のロックは応答が途絶えています（最後の応答 {}）。自動では引き継ぎません。{} で Unity を閉じたことを確かめられる場合だけ、引き継いでください。",
                            body.host, body.heartbeat_at, body.host
                        ),
                    )
                } else {
                    SessionLock::new(
                        "locked",
                        format!(
                            "{} が使用中です（最後の応答 {}）。",
                            body.host, body.heartbeat_at
                        ),
                    )
                };
                lock.owner_host = Some(body.host.clone());
                lock.heartbeat_at = Some(body.heartbeat_at.clone());
                lock
            }
            None => SessionLock::new("unknown", "ロックの中身が読めないため、置き換えません。"),
        };
        lock.oid = view.oid.clone();
        lock
    }

    /// The launch stops before the pull: another PC holds the lock, or it
    /// cannot be read. Nothing is written.
    pub(super) fn launch_blocked(
        &self,
        mut report: EngineReport,
        lock: &SessionLock,
    ) -> EngineReport {
        report.phase = match lock.state.as_str() {
            "locked" => "locked",
            "stale-suspected" => "stale-suspected",
            "unsupported" => "lock-ref-unsupported",
            _ => "lock-unknown",
        }
        .to_string();
        report.lock_state = match lock.state.as_str() {
            "locked" => "other",
            "stale-suspected" => "stale-suspected",
            "unsupported" => "unsupported",
            _ => "unknown",
        }
        .to_string();
        report.lock_oid = lock.oid.clone();
        report.lock_owner = lock.owner_host.clone();
        report.lock_heartbeat_at = lock.heartbeat_at.clone();
        report.synced = false;
        report.ready_to_launch = false;
        report.messages.push(lock.message.clone());
        report
            .messages
            .push("起動しない。ロックを取れなかったので、取得も送信もしていません。".to_string());
        report.messages.push("unity: not started".to_string());
        report
    }
}

fn session_from_release(report: &EngineReport) -> SessionLock {
    let state = if report.release_pending {
        "release-pending"
    } else if report.lock_state == "other" {
        "locked"
    } else {
        "free"
    };
    let mut lock = SessionLock::new(state, report.messages.last().cloned().unwrap_or_default());
    lock.oid = report.release_oid.clone();
    lock
}
