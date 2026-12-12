// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Going back to an earlier state (DESIGN §22, 2026-12-02 "過去の状態に戻す操作").
//!
//! [`Engine::history`] lists `main`, newest first. [`Engine::restore_plan`]
//! says what going back to one of those commits would change, and writes
//! nothing. [`Engine::restore`] does it, only when the user confirms:
//!
//! 1. The usual sync first: uncommitted work is committed, the server's
//!    `main` is taken in, and this PC's commits are sent. When that cannot
//!    finish (offline, another PC's lock, a paused conflict, Unity open),
//!    nothing is restored and the reason is reported. So the state just
//!    before the restore is always on the server.
//! 2. The lock is taken as for a push. The LFS objects of the chosen commit
//!    are downloaded before the worktree changes; when that fails nothing
//!    changes.
//! 3. A new commit is made whose tree is the chosen state (all of it, or
//!    only the chosen paths with their `.meta`), and whose only parent is
//!    the current `HEAD`. `main` is fast-forwarded to it and sent without
//!    force. History is never rewritten, so the restore can itself be undone
//!    by restoring the commit before it, and the other PCs get it with their
//!    usual pull.
//! 4. `vrc-get resolve` runs when `Packages/*.json` changed, as after a pull.
//!
//! Step 1 can take in commits another PC sent after the plan was shown, and
//! [`Engine::restore`] then plans again and goes back over them too. A screen
//! that showed a plan calls [`Engine::restore_expecting`] with that plan's
//! `head` instead (DESIGN §22, 2026-12-03): nothing is done when `HEAD` has
//! moved since, and nothing is restored when the server had commits the plan
//! did not include.
//!
//! Untracked folders (`Library`, VPM packages under `Packages/`) are not
//! touched: Git only writes tracked paths, and a path that would land on an
//! untracked file is refused before anything changes.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{manifest_hashes, path_ok, write_json, Engine, EngineReport, Journal};
use crate::error::{Error, Result};
use crate::git_ops::{host_ok, IndexEdit, LoggedCommit, TreeEntry};
use crate::timefmt::{format_unix_seconds, now_rfc3339, stamp_for_path};

/// Default number of commits [`Engine::history`] returns.
pub const HISTORY_DEFAULT_LIMIT: u32 = 20;
/// Largest number of commits one [`Engine::history`] call returns.
pub const HISTORY_MAX_LIMIT: u32 = 200;
/// Paths shown per history entry.
const MAIN_FILES: usize = 5;

/// Why [`Engine::restore_expecting`] did nothing: `HEAD` is not the one the
/// confirmed plan was made for.
pub const RESTORE_HEAD_MOVED_TEXT: &str = "確認したあとに履歴が進んだため、戻していません。もう一度、何が変わるかを確かめてから戻してください。";

/// Why [`Engine::restore_expecting`] did not restore after the sync: the
/// server's `main` had commits the confirmed plan did not include. They were
/// taken in like in any pull.
pub const RESTORE_SERVER_MOVED_TEXT: &str = "確認したあとに、ほかの PC の変更を受け取りました。戻していません。もう一度、何が変わるかを確かめてから戻してください。";

/// One page of `main`'s history, newest first.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HistoryReport {
    pub entries: Vec<HistoryEntry>,
    pub skip: u32,
    pub limit: u32,
    /// Pass this as `skip` for the next page. `None` when this is the last page.
    pub next_skip: Option<u32>,
    pub head: Option<String>,
    /// Commits on this PC that the server does not have (as of the last fetch).
    pub unsent: u32,
    /// Commits on the server this PC has not taken in yet (as of the last fetch).
    pub behind: u32,
    pub messages: Vec<String>,
}

/// One commit, as the history screen shows it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: String,
    pub short_id: String,
    /// Committer time in this PC's time zone, `2026-12-02T10:15:00+09:00`.
    pub committed_at: String,
    /// The same time as `YYYY-MM-DD HH:MM`, for a list.
    pub time: String,
    /// Committer time in UTC, `2026-12-02T01:15:00Z`.
    pub committed_utc: String,
    /// The PC that made it, from the automatic commit message. Empty when unknown.
    pub host: String,
    /// `import`, `auto`, `auto-merge` (the two PCs' changes merged by
    /// themselves, DESIGN §6.4), `restore`, `recover`, `conflict-save`,
    /// `name-repair` (names put together, DESIGN §22, 2026-12-13), or `other`.
    pub kind: String,
    /// The safe auto-merge made this commit (`kind` is `auto-merge`).
    /// Shown as 自動でまとめた. Added 2026-12-04.
    pub auto_merged: bool,
    /// For `restore`: the commit that was put back.
    pub restored_from: Option<String>,
    pub message: String,
    pub added: u32,
    pub modified: u32,
    pub deleted: u32,
    /// Up to five changed paths, files before their `.meta`.
    pub files: Vec<HistoryFile>,
    /// Changed paths left out of `files`.
    pub more_files: u32,
    /// The server has it (as of the last fetch).
    pub sent: bool,
    /// This is the state the folder is in now (`HEAD`).
    pub current: bool,
}

/// A changed path in a history entry. `kind` is `追加`, `変更`, or `削除`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HistoryFile {
    pub path: String,
    pub kind: String,
}

/// What going back would change. Writes nothing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RestorePlan {
    pub target: HistoryEntry,
    /// `HEAD` the plan compares with.
    pub head: Option<String>,
    /// The whole project goes back (no `paths`).
    pub whole: bool,
    /// The paths asked for, as repository-relative paths.
    pub paths: Vec<String>,
    /// Every path the partial restore covers, with the `.meta` that go with them.
    pub selected: Vec<String>,
    /// Compared with the current state. `change` is `増える`, `減る`, or `変わる`.
    pub changes: Vec<RestoreChange>,
    pub appear: u32,
    pub disappear: u32,
    pub change: u32,
    /// Uncommitted paths. They are committed and sent before the restore.
    pub uncommitted: Vec<String>,
    /// Why the restore would be refused. Empty when it can run.
    pub blocking: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RestoreChange {
    pub path: String,
    pub change: String,
}

/// The result of [`Engine::restore`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RestoreReport {
    /// `preview` (not confirmed), `restored`, `nothing` (already that state),
    /// or `refused` (nothing was changed; `report.messages` says why).
    pub outcome: String,
    pub plan: RestorePlan,
    /// `HEAD` just before the restore commit: restore this to undo.
    pub before: Option<String>,
    /// The new commit.
    pub commit: Option<String>,
    pub report: EngineReport,
}

/// Phases after the first sync that stop the restore.
fn stops_restore(phase: &str) -> bool {
    matches!(
        phase,
        "open-unsynced"
            | "paused-conflict"
            | "offline"
            | "pending-push"
            | "lfs-incomplete"
            | "lock-unknown"
            | "lock-lost"
            | "lock-ref-unsupported"
            | "stale-suspected"
            | "locked"
            | "release-pending"
            | "no-remote-main"
            | "behind"
    )
}

/// Why the restore did not run, for a person.
fn stop_reason(phase: &str) -> &'static str {
    match phase {
        "offline" | "pending-push" | "release-pending" => "サーバーに届かないため、いまの状態を先に送れませんでした。戻す直前の状態が履歴に残らないので、戻していません。未 commit の変更は、この PC に commit してあります。つながってから、もう一度実行してください。",
        "locked" => "ほかの PC が使用中（ロック）のため、戻していません。そのPCで Unity を閉じて同期が終わってから、もう一度実行してください。",
        "stale-suspected" => "ほかの PC のロックが古くなっている疑いがあります。自動では奪いません。そのPCを確認してください。戻していません。",
        "lock-unknown" | "lock-lost" | "lock-ref-unsupported" => "ロックの状態を確かめられないため、戻していません。",
        "paused-conflict" => "競合で止まっているため、戻していません。先に競合を解決してください。",
        "open-unsynced" => "前回の同期の途中で Unity が開かれた状態のため、戻していません。先に「同期をやり直す」か「この状態を記録する」を選んでください。",
        "lfs-incomplete" => "LFS のファイルの取得が終わっていないため、戻していません。先に同期を終わらせてください。",
        "no-remote-main" => "サーバーにまだ main が無いため、戻していません。",
        "behind" => "送る途中でサーバーの main が進んだため、戻していません。もう一度実行してください。",
        _ => "同期が終わらなかったため、戻していません。",
    }
}

impl Engine {
    /// `main`'s history, newest first. Reads the local repository only (no
    /// fetch), so it shows what this PC has taken in. `limit` is clamped to
    /// 1..=[`HISTORY_MAX_LIMIT`].
    pub fn history(&self, skip: u32, limit: u32) -> Result<HistoryReport> {
        let limit = limit.clamp(1, HISTORY_MAX_LIMIT);
        let head = self.repo.try_rev_parse("HEAD")?;
        let mut commits = self.repo.log_from("HEAD", skip, limit + 1)?;
        let next_skip = if commits.len() as u32 > limit {
            commits.truncate(limit as usize);
            Some(skip.saturating_add(limit))
        } else {
            None
        };
        let unsent: BTreeSet<String> = self.repo.unsent_oids()?.into_iter().collect();
        let behind = if head.is_some()
            && self
                .repo
                .try_rev_parse("refs/remotes/origin/main")?
                .is_some()
        {
            self.repo.counts().map(|(behind, _)| behind).unwrap_or(0)
        } else {
            0
        };
        let mut messages = Vec::new();
        if behind > 0 {
            messages.push(format!(
                "サーバーには、この PC がまだ取り込んでいない変更が {behind} 件あります（最後に確かめた時点）。一覧には入っていません。"
            ));
        }
        Ok(HistoryReport {
            entries: commits
                .iter()
                .map(|commit| entry_from(commit, &unsent, head.as_deref()))
                .collect(),
            skip,
            limit,
            next_skip,
            head,
            unsent: unsent.len() as u32,
            behind,
            messages,
        })
    }

    /// What going back to `target` would change. `paths` empty means the
    /// whole project. Writes nothing and takes no lock.
    pub fn restore_plan(&self, target: &str, paths: &[String]) -> Result<RestorePlan> {
        let target = self.target_commit(target)?;
        Ok(self.plan_for(&target, paths)?.0)
    }

    /// Go back to `target` (or only `paths` of it) as a new commit. Without
    /// `confirm` this is [`Self::restore_plan`] with `outcome: preview`.
    pub fn restore(&self, target: &str, paths: &[String], confirm: bool) -> Result<RestoreReport> {
        if !confirm {
            return self.with_lock(|engine| engine.restore_inner(target, paths, confirm, None));
        }
        let mut guard = crate::progress::OperationGuard::start(self.progress_ctx(), "復元を準備中");
        let res = self.with_lock(|engine| engine.restore_inner(target, paths, confirm, None));
        Self::finish_restore_guard(&mut guard, res)
    }

    /// [`Self::restore`] with `confirm`, but only on the state the confirmed
    /// plan was made for. `expected_head` is that plan's
    /// [`RestorePlan::head`] (a full commit id).
    ///
    /// `refused` with [`RESTORE_HEAD_MOVED_TEXT`], before anything is
    /// committed or fetched, when `HEAD` is not `expected_head`. After the
    /// usual sync has fetched, and before this PC sends anything, `refused`
    /// with [`RESTORE_SERVER_MOVED_TEXT`] when the server's `main` is not
    /// `expected_head` or one of its ancestors: the server had commits the
    /// plan did not show, and they were taken in as by any pull. This PC's
    /// own commits (uncommitted work recorded by the sync, earlier unsent
    /// commits) are not on the server and do not refuse it. Otherwise it is
    /// [`Self::restore`]. An `expected_head` that is not a full id is an error.
    pub fn restore_expecting(
        &self,
        target: &str,
        paths: &[String],
        expected_head: &str,
    ) -> Result<RestoreReport> {
        let mut guard = crate::progress::OperationGuard::start(self.progress_ctx(), "復元を準備中");
        let expected = match expected_oid(expected_head) {
            Ok(oid) => oid,
            Err(err) => {
                guard.finish_err("復元に失敗しました", err.to_string());
                return Err(err);
            }
        };
        let res =
            self.with_lock(|engine| engine.restore_inner(target, paths, true, Some(&expected)));
        Self::finish_restore_guard(&mut guard, res)
    }

    fn finish_restore_guard(
        guard: &mut crate::progress::OperationGuard,
        res: Result<RestoreReport>,
    ) -> Result<RestoreReport> {
        match &res {
            Ok(report)
                if (report.outcome == "restored" || report.outcome == "nothing")
                    && !Self::is_error_phase(&report.report.phase) =>
            {
                guard.finish_ok("復元が完了しました");
            }
            Ok(report) => {
                let detail = report
                    .report
                    .messages
                    .last()
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| report.outcome.clone());
                guard.finish_err("復元を完了できませんでした", detail);
            }
            Err(err) => {
                guard.finish_err("復元に失敗しました", err.to_string());
            }
        }
        res
    }

    fn target_commit(&self, spec: &str) -> Result<String> {
        if self.repo.try_rev_parse("HEAD")?.is_none() {
            return Err(Error::message(
                "まだ commit がありません。戻せる時点がありません。",
            ));
        }
        let oid = self.repo.resolve_commit(spec)?.ok_or_else(|| {
            Error::message(format!(
                "時点が見つかりません（{spec}）。履歴の id（先頭 7 文字以上）を指定してください。"
            ))
        })?;
        if !self.repo.is_ancestor_of_head(&oid)? {
            return Err(Error::message(format!(
                "この時点（{oid}）は、このプロジェクトの main の履歴にありません。"
            )));
        }
        Ok(oid)
    }

    fn plan_for(&self, target: &str, asked: &[String]) -> Result<(RestorePlan, Vec<IndexEdit>)> {
        let logged = self
            .repo
            .log_from(target, 0, 1)?
            .into_iter()
            .next()
            .ok_or_else(|| Error::message(format!("時点を読めません: {target}")))?;
        let head = self.repo.try_rev_parse("HEAD")?;
        let unsent: BTreeSet<String> = self.repo.unsent_oids()?.into_iter().collect();
        let entry = entry_from(&logged, &unsent, head.as_deref());
        let now = self.repo.tree_entries("HEAD")?;
        let then = self.repo.tree_entries(target)?;
        let uncommitted = self.repo.changed_paths()?;
        let mut blocking = Vec::new();
        let mut notes = Vec::new();

        let mut paths = Vec::new();
        for raw in asked {
            match normalize_path(raw) {
                Some(path) => paths.push(path),
                None => blocking.push(format!("パスが不正です: {raw}")),
            }
        }
        paths.sort();
        paths.dedup();
        let whole = paths.is_empty() && asked.is_empty();

        let (after, selected) = if whole {
            (then.clone(), Vec::new())
        } else {
            let mut selected = BTreeSet::new();
            for path in &paths {
                if !select(path, &now, &then, &mut selected) {
                    blocking.push(format!("この時点にも、いまにも無いパスです: {path}"));
                }
            }
            let mut after = now.clone();
            for path in &selected {
                match then.get(path) {
                    Some(entry) => {
                        after.insert(path.clone(), entry.clone());
                    }
                    None => {
                        after.remove(path);
                    }
                }
            }
            // A folder that comes back needs its own .meta (Unity makes a new
            // GUID otherwise). Take it from the same point in time.
            let mut extra = Vec::new();
            for path in &selected {
                if !after.contains_key(path) {
                    continue;
                }
                for dir in asset_dirs(path) {
                    let meta = format!("{dir}.meta");
                    if !after.contains_key(&meta) && then.contains_key(&meta) {
                        extra.push(meta);
                    }
                }
            }
            for meta in extra {
                if let Some(entry) = then.get(&meta) {
                    after.insert(meta.clone(), entry.clone());
                    selected.insert(meta);
                }
            }
            check_meta(&selected, &after, &mut blocking);
            (after, selected.into_iter().collect())
        };

        let mut changes = Vec::new();
        let (mut appear, mut disappear, mut change) = (0, 0, 0);
        let mut edits = Vec::new();
        for (path, entry) in &after {
            match now.get(path) {
                None => {
                    appear += 1;
                    changes.push(RestoreChange {
                        path: path.clone(),
                        change: "増える".to_string(),
                    });
                }
                Some(old) if old != entry => {
                    change += 1;
                    changes.push(RestoreChange {
                        path: path.clone(),
                        change: "変わる".to_string(),
                    });
                }
                Some(_) => continue,
            }
            if !entry.is_regular_file() {
                blocking.push(format!(
                    "通常のファイルではない（シンボリックリンクかサブモジュール）ので戻せません: {path}"
                ));
            }
            edits.push(IndexEdit::Put {
                mode: entry.mode.clone(),
                oid: entry.oid.clone(),
                path: path.clone(),
            });
        }
        for path in now.keys() {
            if !after.contains_key(path) {
                disappear += 1;
                changes.push(RestoreChange {
                    path: path.clone(),
                    change: "減る".to_string(),
                });
                edits.push(IndexEdit::Remove { path: path.clone() });
            }
        }
        changes.sort_by(|left, right| left.path.cmp(&right.path));
        check_case(&changes, &after, &mut blocking);

        // Git overwrites an ignored file that lands on a path it now tracks.
        // Library, VPM packages and the like must not be touched, so a path
        // that comes back on top of an untracked file is refused.
        let lower_now: BTreeSet<String> = now.keys().map(|p| p.to_lowercase()).collect();
        let pending: BTreeSet<&str> = uncommitted.iter().map(String::as_str).collect();
        for item in &changes {
            if item.change != "増える" || pending.contains(item.path.as_str()) {
                continue;
            }
            let on_disk = std::fs::symlink_metadata(self.repo.path().join(&item.path)).is_ok();
            if on_disk && !lower_now.contains(&item.path.to_lowercase()) {
                blocking.push(format!(
                    "同じ場所に追跡していないファイルがあるので、上書きせずに止めます: {}",
                    item.path
                ));
            }
        }

        if !uncommitted.is_empty() {
            notes.push(format!(
                "未 commit の変更が {} 件あります。戻す前に commit して送ります（戻す直前の状態も履歴に残ります）。",
                uncommitted.len()
            ));
        }
        if changes
            .iter()
            .any(|item| item.path.starts_with("Packages/"))
        {
            notes.push(
                "Packages の設定が変わります。戻したあと、必要なら vrc-get resolve でパッケージを入れ直します。"
                    .to_string(),
            );
        }
        notes.push(
            "Library などの追跡していないフォルダは変えません。戻した結果は新しい記録として残り、戻す前の時点にもあとで戻せます。"
                .to_string(),
        );
        if changes.is_empty() && blocking.is_empty() {
            notes.push("選んだ時点と同じです。変わるファイルはありません。".to_string());
        }
        blocking.sort();
        blocking.dedup();
        Ok((
            RestorePlan {
                target: entry,
                head,
                whole,
                paths,
                selected,
                changes,
                appear,
                disappear,
                change,
                uncommitted,
                blocking,
                notes,
            },
            edits,
        ))
    }

    /// The server's `main` as last fetched has a commit `expected` does not
    /// have. False when there is no `origin/main`.
    fn server_beyond(&self, expected: &str) -> Result<bool> {
        match self.repo.try_rev_parse("refs/remotes/origin/main")? {
            Some(origin) => Ok(!self.repo.is_ancestor(&origin, expected)?),
            None => Ok(false),
        }
    }

    fn restore_inner(
        &self,
        spec: &str,
        paths: &[String],
        confirm: bool,
        expected_head: Option<&str>,
    ) -> Result<RestoreReport> {
        let mut report = EngineReport::new("restore");
        self.hydrate(&mut report);
        let target = self.target_commit(spec)?;
        let (plan, _) = self.plan_for(&target, paths)?;
        if !confirm {
            report.phase = "restore-preview".to_string();
            report
                .messages
                .push("確認するまで作業ツリーは変えません。".to_string());
            self.fill_refs(&mut report)?;
            return Ok(RestoreReport {
                outcome: "preview".to_string(),
                before: report.head.clone(),
                plan,
                commit: None,
                report,
            });
        }
        if !plan.blocking.is_empty() {
            return Err(Error::Integrity(format!(
                "戻せません: {}",
                plan.blocking.join(" / ")
            )));
        }
        if let Some(stopped) = self.pre_check(&mut report)? {
            return Ok(refused(stopped, plan, None));
        }
        // The confirmed plan was made on `expected_head`. When HEAD moved
        // since, stop before anything is committed or fetched.
        if let Some(expected) = expected_head {
            if self.repo.try_rev_parse("HEAD")?.as_deref() != Some(expected) {
                self.fill_refs(&mut report)?;
                report.phase = self.load_persisted().phase;
                return Ok(refused(report, plan, Some(RESTORE_HEAD_MOVED_TEXT)));
            }
        }
        self.ensure_disk()?;

        // 1. The usual sync, so the state just before the restore is on the server.
        let mut synced = self.with_progress_step(5, 25).pull_inner(false)?;
        // What the server had must already be in the confirmed plan. Checked
        // before this PC sends anything (its own commits are not on
        // origin/main yet, so they do not count) and before the lock. When
        // the sync stopped, its own reason is given below.
        if let Some(expected) = expected_head {
            let goes_on = synced.phase == "pending-push" || !stops_restore(&synced.phase);
            if goes_on && self.server_beyond(expected)? {
                return Ok(refused(synced, plan, Some(RESTORE_SERVER_MOVED_TEXT)));
            }
        }
        // pull leaves this PC's own commits as `pending-push`; push sends them.
        let unsent = synced.ahead > 0 || synced.unpushed > 0 || synced.phase == "pending-push";
        if unsent && (synced.phase == "pending-push" || !stops_restore(&synced.phase)) {
            let mut steps = std::mem::take(&mut synced.steps);
            let mut pushed = self.with_progress_step(25, 45).push_inner()?;
            steps.append(&mut pushed.steps);
            pushed.steps = steps;
            pushed.committed = pushed.committed || synced.committed;
            synced = pushed;
        }
        synced.operation = "restore".to_string();
        if stops_restore(&synced.phase) {
            let reason = stop_reason(&synced.phase);
            return Ok(refused(synced, plan, Some(reason)));
        }
        if self.repo.dirty()? {
            return Ok(refused(
                synced,
                plan,
                Some("未 commit の変更が残っているため、戻していません。"),
            ));
        }
        let head = self.repo.rev_parse("HEAD")?;
        if self
            .repo
            .try_rev_parse("refs/remotes/origin/main")?
            .as_deref()
            != Some(head.as_str())
        {
            return Ok(refused(
                synced,
                plan,
                Some("この PC の main がサーバーとそろっていないため、戻していません。"),
            ));
        }
        if !self.repo.is_ancestor_of_head(&target)? {
            return Ok(refused(
                synced,
                plan,
                Some("同期のあと、この時点が main の履歴に無くなりました。戻していません。"),
            ));
        }

        // 2. Plan again on what HEAD is now (the pull may have moved it).
        let (plan, edits) = self.plan_for(&target, paths)?;
        if !plan.blocking.is_empty() {
            return Err(Error::Integrity(format!(
                "戻せません: {}",
                plan.blocking.join(" / ")
            )));
        }
        let mut report = synced;
        if plan.changes.is_empty() {
            report
                .messages
                .push("選んだ時点と同じなので、何も変えませんでした。".to_string());
            return Ok(RestoreReport {
                outcome: "nothing".to_string(),
                before: Some(head),
                plan,
                commit: None,
                report,
            });
        }

        // 3. The lock, as for any push of main. Nothing has changed yet.
        if let Some(stopped) = self.block_unlocked_main_push(&mut report, false)? {
            let reason = stop_reason(&stopped.phase);
            return Ok(refused(stopped, plan, Some(reason)));
        }
        if let Some(stopped) = self.ensure_lock_for_send(&mut report)? {
            let reason = stop_reason(&stopped.phase);
            return Ok(refused(stopped, plan, Some(reason)));
        }
        if !self.confirm_lock(&mut report)? {
            let reason = stop_reason(&report.phase);
            return Ok(refused(report, plan, Some(reason)));
        }

        // 4. The LFS objects of that point in time, before the worktree moves.
        if self.unity("restore") {
            self.release_temporary_if_held(&mut report);
            return Err(Error::UnityOpen {
                operation: "restore".to_string(),
            });
        }
        let manifests_before = manifest_hashes(self.repo.path())?;
        self.note_restore("lfs-fetch", &target, &head)?;
        if let Err(err) = self.repo_for_step(45, 65).lfs_fetch_commit(&target) {
            self.release_temporary_if_held(&mut report);
            self.clear_journal()?;
            report
                .messages
                .push(format!("LFS のファイルを取得できませんでした: {err}"));
            return Ok(refused(
                report,
                plan,
                Some("その時点の LFS のファイルを取れなかったため、何も変えずに止めました。つながってから、もう一度実行してください。"),
            ));
        }
        report.lfs_fetched = true;
        report.steps.push("lfs-fetch".to_string());

        // 5. The new commit: the chosen tree on top of HEAD.
        let tree = if plan.whole {
            self.repo.rev_parse(&format!("{target}^{{tree}}"))
        } else {
            self.repo
                .rev_parse("HEAD^{tree}")
                .and_then(|base| self.repo.write_tree_with(&base, &edits))
        };
        let message = format!(
            "auto: {} {} restore {} (+{}/-{} files)",
            self.options.host,
            stamp_for_path(),
            target,
            plan.appear + plan.change,
            plan.disappear
        );
        let commit = match tree.and_then(|tree| self.repo.commit_tree_on(&tree, &head, &message)) {
            Ok(oid) => oid,
            Err(err) => {
                self.release_temporary_if_held(&mut report);
                self.clear_journal()?;
                return Err(err);
            }
        };
        if self.unity("restore") {
            self.release_temporary_if_held(&mut report);
            self.clear_journal()?;
            return Err(Error::UnityOpen {
                operation: "restore".to_string(),
            });
        }
        self.note_restore("merge", &target, &head)?;
        self.emit_step("restore", "過去の時点を復元中", 68);
        if let Err(err) = self.repo.fast_forward_to(&commit) {
            // Git refused before writing anything (an untracked file in the way).
            self.release_temporary_if_held(&mut report);
            self.clear_journal()?;
            return Err(err);
        }
        report.committed = true;
        report.steps.push("restore-commit".to_string());
        report.messages.push(format!(
            "{} の状態に戻しました（新しい記録 {commit}）。戻す前の状態は {head} です。",
            plan.target.time
        ));
        let done = |report: EngineReport, plan: RestorePlan| RestoreReport {
            outcome: "restored".to_string(),
            plan,
            before: Some(head.clone()),
            commit: Some(commit.clone()),
            report,
        };
        if self.unity("after:restore") {
            let report = self.mark_open(&mut report, "restore")?;
            return Ok(done(report, plan));
        }

        // 6. Write the LFS contents.
        self.note_restore("lfs-checkout", &target, &head)?;
        if let Err(err) = self.repo_for_step(70, 82).lfs_checkout() {
            report.phase = "lfs-incomplete".to_string();
            report.messages.push(format!(
                "LFS のファイルの書き出しに失敗しました: {err}。戻した記録はこの PC にあり、まだ送っていません。Unity を閉じたまま sync pull でファイルをそろえてから、sync push で送ってください。"
            ));
            self.persist_from(&report, false, true)?;
            return Ok(done(report, plan));
        }
        report.lfs_checked_out = true;
        report.steps.push("lfs-checkout".to_string());

        // 7. Send it like any other commit (no force).
        self.note_restore("lfs-push", &target, &head)?;
        if let Err(err) = self.repo_for_step(82, 92).lfs_push_ref("main") {
            report.git_push_attempted = false;
            report.phase = "pending-push".to_string();
            report.messages.push(format!(
                "LFS送信失敗: {err}。戻した記録はこの PC にあります。つながったら送ります。"
            ));
            self.persist_from(&report, false, true)?;
            return Ok(done(report, plan));
        }
        report.lfs_pushed = true;
        report.steps.push("lfs-push".to_string());
        if !self.confirm_lock(&mut report)? {
            return Ok(done(report, plan));
        }
        report.git_push_attempted = true;
        self.note_restore("git-push", &target, &head)?;
        let push_args: &[&str] = if self.progress_ctx().is_some() {
            &["push", "--progress", "origin", "main:refs/heads/main"]
        } else {
            &["push", "origin", "main:refs/heads/main"]
        };
        if let Err(err) = self.repo_for_step(92, 97).run_ok(push_args) {
            report.pushed = false;
            let report = self.offline_or_err(err, &mut report, true)?;
            return Ok(done(report, plan));
        }
        report.pushed = true;
        report.steps.push("git-push".to_string());
        let _ = self.repo.fetch_main_known();
        if self.options.engine_lock {
            self.release_after_send(&mut report)?;
        }

        // 8. VPM packages, as after a pull.
        let manifests_after = manifest_hashes(self.repo.path())?;
        self.resolve_if_needed(&mut report, manifests_before != manifests_after)?;
        if report.phase == "open-unsynced" {
            return Ok(done(report, plan));
        }
        self.clear_journal()?;
        self.finish_status(&mut report)?;
        self.note_release_phase(&mut report)?;
        Ok(done(report, plan))
    }

    /// The journal of a restore step. `detail` keeps the chosen commit and
    /// the commit before, so an interrupted restore can be understood.
    fn note_restore(&self, step: &str, target: &str, before: &str) -> Result<()> {
        let journal = Journal {
            v: 1,
            operation: "restore".to_string(),
            step: step.to_string(),
            started_at: now_rfc3339(),
            head: self.repo.try_rev_parse("HEAD")?,
            origin_main: self.repo.try_rev_parse("refs/remotes/origin/main")?,
            remote: self.options.remote.clone(),
            host: self.options.host.clone(),
            install_id: self.options.install_id.clone(),
            unity_interrupted: false,
            conflict_branch: None,
            detail: format!("target {target} before {before}"),
        };
        write_json(&self.journal_path(), &journal)
    }
}

/// The `head` of a confirmed plan: a full commit id (40 or 64 hex digits).
fn expected_oid(text: &str) -> Result<String> {
    let oid = text.trim().to_ascii_lowercase();
    if (oid.len() == 40 || oid.len() == 64) && oid.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(oid)
    } else {
        Err(Error::message(
            "確認したときの状態の id が正しくありません（40 桁か 64 桁の16進）。戻していません。",
        ))
    }
}

fn refused(mut report: EngineReport, plan: RestorePlan, reason: Option<&str>) -> RestoreReport {
    report.operation = "restore".to_string();
    if let Some(reason) = reason {
        report.messages.push(reason.to_string());
    }
    RestoreReport {
        outcome: "refused".to_string(),
        before: report.head.clone(),
        plan,
        commit: None,
        report,
    }
}

fn entry_from(
    commit: &LoggedCommit,
    unsent: &BTreeSet<String>,
    head: Option<&str>,
) -> HistoryEntry {
    let (kind, host, restored_from) = describe(&commit.subject);
    let (mut added, mut modified, mut deleted) = (0, 0, 0);
    let mut listed: Vec<HistoryFile> = Vec::new();
    let mut ordered: Vec<&(String, String)> = commit.changes.iter().collect();
    // Files first, their .meta after: the screen shows what was edited.
    ordered.sort_by_key(|(_, path)| path.ends_with(".meta"));
    for (status, _) in &commit.changes {
        match status.as_str() {
            "A" => added += 1,
            "D" => deleted += 1,
            _ => modified += 1,
        }
    }
    for (status, path) in ordered.iter().take(MAIN_FILES) {
        listed.push(HistoryFile {
            path: path.clone(),
            kind: match status.as_str() {
                "A" => "追加",
                "D" => "削除",
                _ => "変更",
            }
            .to_string(),
        });
    }
    let more_files = commit.changes.len().saturating_sub(listed.len()) as u32;
    HistoryEntry {
        short_id: commit.oid.chars().take(7).collect(),
        id: commit.oid.clone(),
        time: display_time(&commit.local_time),
        committed_at: commit.local_time.clone(),
        committed_utc: format_unix_seconds(commit.unix),
        host,
        auto_merged: kind == "auto-merge",
        kind,
        restored_from,
        message: commit.subject.clone(),
        added,
        modified,
        deleted,
        files: listed,
        more_files,
        sent: !unsent.contains(&commit.oid),
        current: head == Some(commit.oid.as_str()),
    }
}

/// Kind, PC name and restored commit from an automatic commit message:
/// `auto: <host> <time> (+N/-M files)`, `auto: <host> <time> restore <id> …`,
/// `auto: recover local|per-file <host> …`, `auto: conflict-save <host> …`,
/// and the first commit of a start, `import: <host> (vcc-git-sync)`.
pub(super) fn describe(subject: &str) -> (String, String, Option<String>) {
    if let Some(rest) = subject.strip_prefix("import: ") {
        let host = rest
            .strip_suffix(" (vcc-git-sync)")
            .filter(|host| host_ok(host))
            .map(|host| host.to_string())
            .unwrap_or_default();
        return ("import".to_string(), host, None);
    }
    let Some(rest) = subject.strip_prefix("auto: ") else {
        return ("other".to_string(), String::new(), None);
    };
    let words: Vec<&str> = rest.split_whitespace().collect();
    let host_at = |i: usize| {
        words
            .get(i)
            .filter(|word| host_ok(word))
            .map(|word| word.to_string())
            .unwrap_or_default()
    };
    match words.first().copied() {
        // `auto: merge <host> <stamp> (+N/-M files) parent <oid>`. An
        // ordinary commit of a PC called "merge" has `(+` one word earlier.
        Some("merge") if words.get(3).is_some_and(|word| word.starts_with("(+")) => {
            ("auto-merge".to_string(), host_at(1), None)
        }
        Some("recover") => ("recover".to_string(), host_at(2), None),
        Some("conflict-save") => ("conflict-save".to_string(), host_at(1), None),
        // `auto: <host> <stamp> names (+N/-M files)` (DESIGN §22, 2026-12-13).
        Some(_) if words.get(2) == Some(&"names") => ("name-repair".to_string(), host_at(0), None),
        Some(_) if words.get(2) == Some(&"restore") => {
            let from = words
                .get(3)
                .filter(|oid| oid.len() >= 7 && oid.chars().all(|c| c.is_ascii_hexdigit()))
                .map(|oid| oid.to_string());
            ("restore".to_string(), host_at(0), from)
        }
        Some(_) => ("auto".to_string(), host_at(0), None),
        None => ("other".to_string(), String::new(), None),
    }
}

/// `2026-12-02T10:15:00+09:00` → `2026-12-02 10:15`.
fn display_time(local: &str) -> String {
    match (local.get(..10), local.get(11..16)) {
        (Some(day), Some(clock)) => format!("{day} {clock}"),
        _ => local.to_string(),
    }
}

/// A repository-relative path with `/`, from what a person typed.
fn normalize_path(raw: &str) -> Option<String> {
    let mut path = raw.trim().replace('\\', "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_string();
    }
    while path.ends_with('/') {
        path.pop();
    }
    path_ok(&path).then_some(path)
}

/// Add `path` and what belongs with it to `selected`: a file with its
/// `.meta`, a `.meta` with its file or folder, a folder with everything
/// in it and its `.meta`. Both points in time are looked at, so a file that
/// was deleted since, or added since, is covered. False when the path is in
/// neither.
fn select(
    path: &str,
    now: &BTreeMap<String, TreeEntry>,
    then: &BTreeMap<String, TreeEntry>,
    selected: &mut BTreeSet<String>,
) -> bool {
    let base = path.strip_suffix(".meta").unwrap_or(path);
    let mut found = false;
    for candidate in [base.to_string(), format!("{base}.meta")] {
        if now.contains_key(&candidate) || then.contains_key(&candidate) {
            selected.insert(candidate);
            found = true;
        }
    }
    let prefix = format!("{base}/");
    for key in now.keys().chain(then.keys()) {
        if key.starts_with(&prefix) {
            selected.insert(key.clone());
            found = true;
        }
    }
    found
}

/// Folders above `path` inside `Assets/` (not `Assets` itself).
fn asset_dirs(path: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    let parts: Vec<&str> = path.split('/').collect();
    if parts.first() != Some(&"Assets") {
        return dirs;
    }
    for end in 2..parts.len() {
        dirs.push(parts[..end].join("/"));
    }
    dirs
}

/// §8.2 for the restored paths: under `Assets/`, every file and folder that
/// ends up present has its `.meta`.
fn check_meta(
    selected: &BTreeSet<String>,
    after: &BTreeMap<String, TreeEntry>,
    blocking: &mut Vec<String>,
) {
    for path in selected {
        if !after.contains_key(path) || !path.starts_with("Assets/") || path.ends_with(".meta") {
            continue;
        }
        if crate::integrity::unity_ignores_asset(path) {
            continue;
        }
        let meta = format!("{path}.meta");
        if !after.contains_key(&meta) {
            blocking.push(format!(".meta が無くなります: {path}"));
        }
        for dir in asset_dirs(path) {
            let meta = format!("{dir}.meta");
            if !after.contains_key(&meta) {
                blocking.push(format!("フォルダの .meta がありません: {dir}"));
            }
        }
    }
}

/// §8.2: two paths that differ only by case.
fn check_case(
    changes: &[RestoreChange],
    after: &BTreeMap<String, TreeEntry>,
    blocking: &mut Vec<String>,
) {
    let mut lower: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in after.keys() {
        lower.entry(path.to_lowercase()).or_default().push(path);
    }
    for item in changes {
        if item.change == "減る" {
            continue;
        }
        if let Some(same) = lower.get(&item.path.to_lowercase()) {
            if same.len() > 1 {
                blocking.push(format!(
                    "大文字と小文字だけが違う名前が重なります: {}",
                    same.join(", ")
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_messages_name_the_pc() {
        assert_eq!(
            describe("auto: pc-a 20261202T010000Z (+2/-1 files)"),
            ("auto".to_string(), "pc-a".to_string(), None)
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            describe(&format!(
                "auto: pc-b 20261202T010000Z restore {oid} (+1/-0 files)"
            )),
            (
                "restore".to_string(),
                "pc-b".to_string(),
                Some(oid.to_string())
            )
        );
        assert_eq!(
            describe("auto: recover per-file pc-b 20261202T010000Z parent x").1,
            "pc-b"
        );
        assert_eq!(describe("auto: conflict-save pc-a 2026").1, "pc-a");
        assert_eq!(
            describe("auto: merge pc-b 20261204T010203Z (+2/-1 files) parent abc"),
            ("auto-merge".to_string(), "pc-b".to_string(), None)
        );
        // A PC named "merge" making an ordinary commit is not an auto-merge.
        assert_eq!(
            describe("auto: merge 20261204T010203Z (+2/-1 files)"),
            ("auto".to_string(), "merge".to_string(), None)
        );
        assert_eq!(describe("initial import").0, "other");
    }

    #[test]
    fn every_message_this_tool_writes_names_its_kind_and_pc() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let restore = format!("auto: pc-b 20261202T010000Z restore {oid} (+1/-0 files)");
        let cases = [
            ("import: pc-a (vcc-git-sync)", "import", "pc-a"),
            ("auto: pc-a 20261202T010000Z (+2/-1 files)", "auto", "pc-a"),
            (restore.as_str(), "restore", "pc-b"),
            (
                "auto: pc-b 20261213T010000Z names (+0/-4 files)",
                "name-repair",
                "pc-b",
            ),
            (
                "auto: recover local pc-a 20261202T010000Z parent abc",
                "recover",
                "pc-a",
            ),
            (
                "auto: recover per-file pc-b 20261202T010000Z parent abc",
                "recover",
                "pc-b",
            ),
            (
                "auto: conflict-save pc-a 20261202T010000Z",
                "conflict-save",
                "pc-a",
            ),
        ];
        for (subject, kind, host) in cases {
            let (got_kind, got_host, _) = describe(subject);
            assert_eq!(
                (got_kind.as_str(), got_host.as_str()),
                (kind, host),
                "{subject}"
            );
        }
        // A start's message with a name that is not a PC name: kind kept, no name.
        assert_eq!(
            describe("import: a/b (vcc-git-sync)"),
            ("import".to_string(), String::new(), None)
        );
        assert_eq!(describe("import: pc-a").1, "");
    }

    #[test]
    fn a_folder_brings_its_contents_and_meta() {
        let entry = TreeEntry {
            mode: "100644".to_string(),
            kind: "blob".to_string(),
            oid: "1".repeat(40),
        };
        let mut now = BTreeMap::new();
        now.insert("Assets/A.meta".to_string(), entry.clone());
        now.insert("Assets/A/x.prefab".to_string(), entry.clone());
        let mut then = now.clone();
        then.insert("Assets/A/y.prefab".to_string(), entry.clone());
        then.insert("Assets/AB.prefab".to_string(), entry);
        let mut selected = BTreeSet::new();
        assert!(select("Assets/A", &now, &then, &mut selected));
        assert_eq!(
            selected.into_iter().collect::<Vec<_>>(),
            vec!["Assets/A.meta", "Assets/A/x.prefab", "Assets/A/y.prefab"]
        );
        let mut selected = BTreeSet::new();
        assert!(select("Assets/A.meta", &now, &then, &mut selected));
        assert!(selected.contains("Assets/A/x.prefab"));
        let mut selected = BTreeSet::new();
        assert!(!select("Assets/None", &now, &then, &mut selected));
    }

    #[test]
    fn the_expected_head_is_a_full_commit_id() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(expected_oid(sha1).unwrap(), sha1);
        assert_eq!(
            expected_oid(&format!(" {} \n", sha1.to_uppercase())).unwrap(),
            sha1
        );
        let sha256 = "a".repeat(64);
        assert_eq!(expected_oid(&sha256).unwrap(), sha256);
        // Short ids, names and empty text are not a confirmed plan's head.
        for bad in ["", "0123abc", &sha1[..39], "HEAD", "main", &"g".repeat(40)] {
            let err = expected_oid(bad).unwrap_err();
            assert!(err.to_string().contains("戻していません"), "{bad}: {err}");
        }
        assert!(expected_oid(&format!("{sha1}0")).is_err());
    }

    #[test]
    fn paths_are_normalized_or_refused() {
        assert_eq!(
            normalize_path(".\\Assets\\A\\x.prefab").as_deref(),
            Some("Assets/A/x.prefab")
        );
        assert_eq!(normalize_path("Assets/A/").as_deref(), Some("Assets/A"));
        assert_eq!(normalize_path("../x"), None);
        assert_eq!(normalize_path("/abs"), None);
        assert_eq!(
            display_time("2026-12-02T10:15:00+09:00"),
            "2026-12-02 10:15"
        );
        assert_eq!(
            asset_dirs("Assets/A/B/x.prefab"),
            vec!["Assets/A".to_string(), "Assets/A/B".to_string()]
        );
        assert!(asset_dirs("Packages/x.json").is_empty());
    }
}
