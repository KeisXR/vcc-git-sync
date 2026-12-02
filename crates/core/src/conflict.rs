// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Conflict screen model (M3b).
//!
//! The screen shows one row per path with the PC, time, commit, kind, and size
//! of each side, then asks which side to keep per file. This is a thin layer
//! over `sync recover --choose per-file`: [`view`] is the preview, and
//! [`apply`] builds the plan JSON and runs the same confirmed recover. Nothing
//! here edits the worktree before the user confirms, and lines inside a file
//! are never mixed.

use serde::{Deserialize, Serialize};

use crate::engine::{ConflictPath, Engine, EngineReport, RecoverChoice};
use crate::error::{Error, Result};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConflictView {
    /// `paused-conflict` when there is something to choose. Anything else means no conflict.
    pub phase: String,
    pub branch: Option<String>,
    /// Both sides are kept on this branch (and in history) whatever is chosen.
    pub files: Vec<ConflictFileView>,
    pub conflict_count: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConflictFileView {
    #[serde(flatten)]
    pub file: ConflictPath,
    /// `local` or `remote` for a one-sided change, which the plan fills in by itself.
    /// `None` when the user has to choose.
    pub default_take: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Take {
    Local,
    Remote,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Choice {
    pub path: String,
    pub take: Take,
}

/// Read the paused conflict. Does not touch the worktree.
pub fn view(engine: &Engine) -> Result<ConflictView> {
    let report = engine.recover(RecoverChoice::Preview, false)?;
    Ok(view_of(&report))
}

pub fn view_of(report: &EngineReport) -> ConflictView {
    let files: Vec<ConflictFileView> = report
        .files
        .iter()
        .map(|file| ConflictFileView {
            default_take: if file.conflict {
                None
            } else if file.local.is_some() {
                Some("local".to_string())
            } else {
                Some("remote".to_string())
            },
            file: file.clone(),
        })
        .collect();
    let conflict_count = files.iter().filter(|file| file.file.conflict).count();
    ConflictView {
        phase: report.phase.clone(),
        branch: report.conflict_branch.clone(),
        files,
        conflict_count,
        message: report.messages.last().cloned().unwrap_or_default(),
    }
}

/// The plan JSON the engine reads. Only the user's choices; one-sided
/// changes use the engine's default.
pub fn plan_json(choices: &[Choice]) -> Result<String> {
    Ok(serde_json::to_string(
        &serde_json::json!({ "choices": choices }),
    )?)
}

/// Checks that every conflicting path has a choice, then runs the confirmed recover.
pub fn apply(engine: &Engine, choices: &[Choice]) -> Result<EngineReport> {
    let current = view(engine)?;
    if current.phase != "paused-conflict" {
        return Err(Error::message("いま解決できる競合はありません"));
    }
    for file in &current.files {
        if file.file.conflict && !choices.iter().any(|c| c.path == file.file.path) {
            return Err(Error::message(format!(
                "まだ選んでいないファイルがあります: {}",
                file.file.path
            )));
        }
    }
    let plan = plan_json(choices)?;
    engine.recover_with(RecoverChoice::PerFile, true, Some(&plan))
}

/// Pick the same side for every path. The "全部この PC を採用" button.
pub fn choose_all(view: &ConflictView, take: Take) -> Vec<Choice> {
    view.files
        .iter()
        .filter(|file| file.file.conflict)
        .map(|file| Choice {
            path: file.file.path.clone(),
            take,
        })
        .collect()
}
