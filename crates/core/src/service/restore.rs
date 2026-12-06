// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! History and "go back to an earlier state" for a screen (DESIGN §22,
//! 2026-12-02). The screen itself is not part of this app; these are the
//! calls a screen makes, and every result is serializable.
//!
//! Listing and the preview read only. The restore runs only when the user
//! asks for it, only for a project whose sync is on, never while Unity is
//! open, and under the same engine lock as the sync worker.

use std::path::Path;

use super::{plain, row_busy, unity_open, AppService};
use crate::engine::{Engine, HistoryReport, RestorePlan, RestoreReport};
use crate::error::Result;

impl AppService {
    /// `main`'s history, newest first. `skip` is the `next_skip` of the
    /// previous page (0 for the first). Reads only.
    pub fn history(&self, project: &Path, skip: u32, limit: u32) -> Result<HistoryReport> {
        self.engine_for(project)?.history(skip, limit)
    }

    /// What going back to `target` (a commit id from the history) would
    /// change. `paths` empty is the whole project. Reads only.
    pub fn restore_view(
        &self,
        project: &Path,
        target: &str,
        paths: &[String],
    ) -> Result<RestorePlan> {
        self.engine_for(project)?.restore_plan(target, paths)
    }

    /// Go back to `target` (or only `paths` of it), as `sync restore
    /// --confirm` does: what this PC has is committed and sent first, then
    /// the earlier state becomes a new commit that is sent like any other.
    /// Refused while Unity is open. Waits for a running sync to finish.
    pub fn restore_apply(
        &self,
        project: &Path,
        target: &str,
        paths: &[String],
    ) -> Result<RestoreReport> {
        self.restore_with(project, |engine| engine.restore(target, paths, true))
    }

    /// [`Self::restore_apply`], but only on the state the user confirmed:
    /// `expected_head` is the `head` of the [`RestorePlan`] that
    /// [`Self::restore_view`] returned. `outcome: refused` (nothing done)
    /// when this PC's history moved since, and `refused` before anything is
    /// sent or restored when the sync takes in another PC's commits the plan
    /// did not show (they stay taken in). See [`Engine::restore_expecting`].
    pub fn restore_apply_expecting(
        &self,
        project: &Path,
        target: &str,
        paths: &[String],
        expected_head: &str,
    ) -> Result<RestoreReport> {
        self.restore_with(project, |engine| {
            engine.restore_expecting(target, paths, expected_head)
        })
    }

    fn restore_with(
        &self,
        project: &Path,
        run: impl Fn(&Engine) -> Result<RestoreReport>,
    ) -> Result<RestoreReport> {
        let _busy = self.row_action.try_lock().map_err(|_| row_busy())?;
        self.require_started(project)?;
        if self.unity_open(project) {
            return Err(unity_open());
        }
        let ctx = self.progress_context("restore", Some(project));
        let mut guard = crate::progress::OperationGuard::start(ctx.as_ref(), "復元を準備中");
        let sub = ctx.as_ref().map(|c| c.subtask());
        let res = (|| -> Result<RestoreReport> {
            let engine = self.engine_with(project, move |o| o.progress(sub))?;
            self.wait_engine(|| run(&engine)).map_err(plain)
        })();
        match &res {
            Ok(report)
                if (report.outcome == "restored" || report.outcome == "nothing")
                    && !Engine::is_error_phase(&report.report.phase) =>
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
        let report = res?;
        if report.report.phase == "synced" || report.report.pushed {
            self.resume(project);
        }
        Ok(report)
    }
}
