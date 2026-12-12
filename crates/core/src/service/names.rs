// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Putting together names that Windows or macOS see as one file, for a
//! screen (DESIGN §22, 2026-12-13). The plan reads only. The repair runs
//! only when the user confirms that plan, never while Unity is open, and
//! under the same engine lock as the sync worker. Its commit is sent by the
//! usual sync, which is asked to run at once.

use std::path::Path;

use super::{plain, row_busy, unity_open, AppService};
use crate::autosync::ProjectStatus;
use crate::engine::{NameChoice, NameRepairPlan, NameRepairReport};
use crate::error::Result;

/// `ProjectStatus::repair` when the sync stopped on names that are one
/// file on Windows or macOS.
pub const REPAIR_NAMES: &str = "names";

impl AppService {
    /// What [`Self::name_repair_apply`] would do. Reads only.
    pub fn name_repair_view(&self, project: &Path) -> Result<NameRepairPlan> {
        self.engine_for(project)?.name_repair_plan()
    }

    /// Put the names together as the plan with `fingerprint` showed.
    /// `outcome: refused` (nothing done) when the folder changed since.
    pub fn name_repair_apply(
        &self,
        project: &Path,
        fingerprint: &str,
        choices: &[NameChoice],
    ) -> Result<NameRepairReport> {
        let _busy = self.row_action.try_lock().map_err(|_| row_busy())?;
        self.require_started(project)?;
        if self.unity_open(project) {
            return Err(unity_open());
        }
        let engine = self.engine_for(project)?;
        let report = self
            .wait_engine(|| engine.name_repair(fingerprint, choices))
            .map_err(plain)?;
        if report.outcome == "repaired" {
            self.resume(project);
        }
        Ok(report)
    }
}

/// [`REPAIR_NAMES`] for a row stopped by `unicode-collision` or
/// `case-collision` (the codes stay after `詳細:` in the message).
pub(crate) fn repair_for(status: &ProjectStatus) -> Option<String> {
    let names =
        status.message.contains("unicode-collision:") || status.message.contains("case-collision:");
    names.then(|| REPAIR_NAMES.to_string())
}
