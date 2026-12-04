// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The safe auto-merge of a divergence (DESIGN §0 I-5, §6.4, 2026-12-04)
//! and the notice of another PC's conflict branch (§6.4 step 6).
//!
//! The auto-merge runs only after this PC's side has been committed and
//! sent to a conflict branch on the server. It merges only when the two
//! PCs changed different files and none of the rules in [`check_disjoint`]
//! (and the GUID rule) is broken; then the merge is the per-file recovery
//! (§6.5 ④) with every path taken from the side that changed it, sent
//! without force under the engine lock. Anything else stays a paused
//! conflict for the user. Nothing here rebases, resets, or force-pushes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::{
    host_from_subject, manifest_hashes, offline_text, parse_name_status, write_json, Engine,
    EngineReport, MergeKind,
};
use crate::error::{Error, Result};
use crate::git_ops::{IndexEdit, TreeEntry};

/// Paths listed in a refusal before "ほか N 件".
const REASON_PATHS: usize = 3;

/// Another PC's conflict branch on the server.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeerConflict {
    /// `vcc-git-sync/conflict/<id>/<time>-<oid>`.
    pub branch: String,
    pub oid: String,
    /// The PC name from the saved commit's subject. Empty when unknown.
    pub host: String,
}

/// What [`Engine::peer_conflicts`] found since the last scan.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct PeerConflictScan {
    /// First seen now and not in `main`: say so once.
    pub new: Vec<PeerConflict>,
    /// Said earlier, and now in `main` or gone from the server: the notice
    /// can be withdrawn.
    pub resolved: Vec<String>,
    /// The first scan on this PC: what was already there was recorded
    /// without a notice.
    pub baseline: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SeenFile {
    v: u32,
    branches: BTreeMap<String, SeenBranch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SeenBranch {
    oid: String,
    /// A notice was raised and has not been withdrawn.
    notified: bool,
}

/// The merge of a divergence that passed every rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AutoPlan {
    /// The other PC's changes, on top of `HEAD`.
    pub edits: Vec<IndexEdit>,
    pub changed: u32,
    pub deleted: u32,
    /// `.meta` files each side added or changed, with their blob, for the
    /// GUID rule.
    pub local_meta: Vec<(String, String)>,
    pub remote_meta: Vec<(String, String)>,
}

impl Engine {
    /// Retry an auto-merge that was put off for a passing reason (Unity
    /// was open, the conflict branch was not sent yet, the lock was busy).
    /// `None` without any Git command when nothing waits for it, or when
    /// it still cannot run. New work since the conflict branch is saved to a
    /// new conflict branch first. `Some` is the report of a finished merge.
    pub fn retry_auto_merge(&self) -> Result<Option<EngineReport>> {
        self.with_lock(|engine| engine.retry_auto_merge_inner())
    }

    /// Conflict branches of other PCs on the server (DESIGN §6.4 step 6),
    /// compared with `.git/vcc-git-sync/seen_peer_conflicts.json`. The
    /// first scan records what is there without a notice. A new branch that
    /// `main` does not contain is reported once in `new`; one reported
    /// earlier that `main` now contains, or that is gone, is in `resolved`.
    /// Sync is not paused by any of this.
    pub fn peer_conflicts(&self) -> Result<PeerConflictScan> {
        self.with_lock(|engine| engine.peer_conflicts_inner())
    }

    /// A paused conflict waits for an auto-merge that was put off for a
    /// passing reason ([`Self::retry_auto_merge`] may still take both
    /// sides by itself). `false` while a lost session lock or an
    /// interrupted sync waits for the user. Reads `state.json` only.
    pub fn auto_merge_waiting(&self) -> bool {
        let state = self.load_persisted();
        state.auto_merge_retry
            && state.conflict_branch.is_some()
            && !state.session_lock_lost
            && !state.open_unsynced
    }

    /// Called right after the conflict branch was saved. `Some` when the
    /// two sides were merged and `main` moved; `None` leaves the paused
    /// conflict as it was saved, with the reason in `report.messages`.
    pub(super) fn try_auto_merge(&self, report: &mut EngineReport) -> Result<Option<EngineReport>> {
        if !self.options.auto_merge {
            return Ok(None);
        }
        if !self.options.engine_lock {
            report
                .messages
                .push("ロックを使わない設定なので、自動ではまとめません。".to_string());
            return Ok(None);
        }
        if !report.conflict_pushed {
            return self.defer_auto_merge(
                report,
                "退避ブランチをまだサーバーに送れていないため、自動ではまとめていません。送れたら、もう一度試します。",
            );
        }
        if self.unity("auto-merge") {
            return self.defer_auto_merge(
                report,
                "Unity が開いているため、自動ではまとめていません。Unity を閉じたら、もう一度試します。",
            );
        }
        if self.repo.dirty()? {
            return self.defer_auto_merge(
                report,
                "退避のあとにファイルが変わったため、自動ではまとめていません。もう一度試します。",
            );
        }
        let plan = match self.auto_merge_plan() {
            Ok(Ok(plan)) => plan,
            Ok(Err(reason)) => {
                self.set_auto_merge_retry(false)?;
                report
                    .messages
                    .push(format!("自動ではまとめませんでした: {reason}。"));
                return Ok(None);
            }
            Err(err) => {
                self.set_auto_merge_retry(false)?;
                report
                    .messages
                    .push(format!("自動ではまとめませんでした（{err}）。"));
                return Ok(None);
            }
        };
        let head_before = self.repo.try_rev_parse("HEAD")?;
        let Some(head) = head_before.clone() else {
            return Ok(None);
        };
        let kind = MergeKind::Auto {
            changed: plan.changed,
            deleted: plan.deleted,
            manifests: manifest_hashes(self.repo.path())?,
        };
        let mut trial = report.clone();
        let result = self.send_merged_tree(&mut trial, &head, &plan.edits, &kind);
        let moved = self.repo.try_rev_parse("HEAD")? != head_before;
        match result {
            Ok(mut done) if moved => {
                if done.conflict_branch.is_some() {
                    // Stopped after `main` moved (the lock changed hands
                    // right before the push): both sides are in `main`, so
                    // the conflict is over and the merge waits to be sent.
                    let phase = done.phase.clone();
                    self.disarm_conflict(&mut done);
                    done.phase = phase;
                    self.clear_conflict()?;
                    self.persist_from(&done, false, true)?;
                }
                self.set_auto_merge_retry(false)?;
                Ok(Some(done))
            }
            Ok(stopped) => {
                self.release_temporary_if_held(&mut trial);
                let why = stopped.messages.last().cloned().unwrap_or_default();
                // Back to the conflict as it was saved, with the lock as
                // the attempt left it (lost, another PC's, released).
                take_lock_fields(report, &trial);
                self.persist_from(report, false, false)?;
                self.defer_auto_merge(
                    report,
                    &format!(
                        "ロックを確かめられないため、自動ではまとめていません（{why}）。あとでもう一度試します。"
                    ),
                )
            }
            Err(Error::UnityOpen { .. }) if !moved => {
                // Unity opened before the worktree was written (I-3).
                self.release_temporary_if_held(&mut trial);
                take_lock_fields(report, &trial);
                self.persist_from(report, false, false)?;
                self.defer_auto_merge(
                    report,
                    "Unity が開いたため、自動ではまとめていません。Unity を閉じたら、もう一度試します。",
                )
            }
            Err(err) if !moved => {
                self.release_temporary_if_held(&mut trial);
                take_lock_fields(report, &trial);
                self.persist_from(report, false, false)?;
                self.defer_auto_merge(
                    report,
                    &format!("自動ではまとめられませんでした（{err}）。あとでもう一度試します。"),
                )
            }
            Err(err) => {
                // `main` already holds both sides; only sending is left.
                self.clear_conflict()?;
                let mut state = self.load_persisted();
                state.pending_push = true;
                state.phase = "pending-push".to_string();
                write_json(&self.state_path(), &state)?;
                Err(err)
            }
        }
    }

    fn defer_auto_merge(
        &self,
        report: &mut EngineReport,
        reason: &str,
    ) -> Result<Option<EngineReport>> {
        report.messages.push(reason.to_string());
        self.set_auto_merge_retry(true)?;
        Ok(None)
    }

    fn set_auto_merge_retry(&self, on: bool) -> Result<()> {
        let mut state = self.load_persisted();
        if state.auto_merge_retry == on {
            return Ok(());
        }
        state.auto_merge_retry = on;
        write_json(&self.state_path(), &state)
    }

    fn retry_auto_merge_inner(&self) -> Result<Option<EngineReport>> {
        let state = self.load_persisted();
        if !state.auto_merge_retry
            || state.conflict_branch.is_none()
            || state.open_unsynced
            || state.session_lock_lost
        {
            // A lost session lock waits for the user before anything is sent.
            return Ok(None);
        }
        if !self.options.auto_merge
            || !self.options.engine_lock
            || self.unity("auto-merge")
            || self.repo.operation_in_progress().is_some()
        {
            return Ok(None);
        }
        let mut report = EngineReport::new("auto-merge");
        self.hydrate(&mut report);
        report.phase = "paused-conflict".to_string();
        report.conflict_branch = state.conflict_branch.clone();
        report.conflict_pushed = state.conflict_pushed;
        self.repo.ensure_origin(&self.options.remote)?;
        match self.repo.fetch_main() {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(err) if offline_text(&err) => return Ok(None),
            Err(err) => return Err(err),
        }
        let _ = self.resend_conflict(&mut report);
        let (behind, ahead) = self.repo.counts()?;
        if behind == 0 || ahead == 0 {
            // Not diverged any more; the usual recovery decides.
            return Ok(None);
        }
        let branch = report.conflict_branch.clone().unwrap_or_default();
        let tip = self.repo.try_rev_parse(&format!("refs/heads/{branch}"))?;
        let head = self.repo.try_rev_parse("HEAD")?;
        if self.repo.dirty()? || tip != head {
            // Work since the last backup is saved before anything merges.
            self.note_journal("conflict", "save", false)?;
            let saved = self.repo.save_conflict(
                &self.options.remote,
                &self.options.install_id,
                &self.options.host,
            )?;
            report.conflict_branch = Some(saved.branch.clone());
            report.conflict_pushed = saved.pushed;
            report.committed = report.committed || saved.committed;
            report.messages.push(format!(
                "このPCの変更は {} に退避しました（{}）。",
                saved.branch,
                if saved.pushed {
                    "送信済み"
                } else {
                    "未送信"
                }
            ));
            self.persist_from(&report, false, false)?;
            self.clear_journal()?;
        }
        match self.try_auto_merge(&mut report)? {
            Some(done) => Ok(Some(done)),
            None => {
                report.messages.push(
                    "両方の変更は自動では統合されません。main は reset していません。".to_string(),
                );
                self.persist_from(&report, false, false)?;
                Ok(None)
            }
        }
    }

    /// The merge plan, or why the two sides must not be merged.
    fn auto_merge_plan(&self) -> Result<std::result::Result<AutoPlan, String>> {
        let base = self.repo.merge_base_main()?;
        let local = parse_name_status(&self.repo.diff_name_status_no_renames(&base, "HEAD")?)?;
        let remote = parse_name_status(
            &self
                .repo
                .diff_name_status_no_renames(&base, "refs/remotes/origin/main")?,
        )?;
        let base_tree = self.repo.tree_entries(&base)?;
        let ours = self.repo.tree_entries("HEAD")?;
        let theirs = self.repo.tree_entries("refs/remotes/origin/main")?;
        let plan = match check_disjoint(&local, &remote, &base_tree, &ours, &theirs) {
            Ok(plan) => plan,
            Err(reason) => return Ok(Err(reason)),
        };
        if plan.local_meta.is_empty() && plan.remote_meta.is_empty() {
            return Ok(Ok(plan));
        }
        let mut oids: Vec<String> = plan
            .local_meta
            .iter()
            .chain(&plan.remote_meta)
            .map(|(_, oid)| oid.clone())
            .collect();
        oids.sort();
        oids.dedup();
        let blobs = self.repo.blob_contents(&oids)?;
        if let Err(reason) = check_guids(&plan.local_meta, &plan.remote_meta, &blobs) {
            return Ok(Err(reason));
        }
        Ok(Ok(plan))
    }

    fn peer_conflicts_inner(&self) -> Result<PeerConflictScan> {
        self.repo.ensure_origin(&self.options.remote)?;
        let listed = self.repo.remote_conflict_branches()?;
        let own = own_conflict_prefix(&self.options.install_id);
        let peers: BTreeMap<String, String> = listed
            .into_iter()
            .filter(|(branch, _)| !branch.starts_with(&own))
            .collect();
        let path = self.seen_path();
        let previous: Option<SeenFile> = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        let mut scan = PeerConflictScan::default();
        let Some(mut seen) = previous else {
            // First look on this PC (a new clone, or an update of the app):
            // what is there now is known, and nobody is told about it.
            let seen = SeenFile {
                v: 1,
                branches: peers
                    .into_iter()
                    .map(|(branch, oid)| {
                        (
                            branch,
                            SeenBranch {
                                oid,
                                notified: false,
                            },
                        )
                    })
                    .collect(),
            };
            write_json(&path, &seen)?;
            scan.baseline = true;
            return Ok(scan);
        };
        let origin = self.repo.try_rev_parse("refs/remotes/origin/main")?;
        let merged = |oid: &str| {
            origin
                .as_deref()
                .is_some_and(|main| self.repo.is_ancestor(oid, main).unwrap_or(false))
        };
        let known: Vec<(String, SeenBranch)> = seen
            .branches
            .iter()
            .map(|(branch, entry)| (branch.clone(), entry.clone()))
            .collect();
        for (branch, entry) in known {
            match peers.get(&branch) {
                None => {
                    seen.branches.remove(&branch);
                    let _ = self.repo.forget_conflict_branch(&branch);
                    if entry.notified {
                        scan.resolved.push(branch);
                    }
                }
                Some(oid) if entry.notified && merged(oid) => {
                    if let Some(entry) = seen.branches.get_mut(&branch) {
                        entry.notified = false;
                    }
                    let _ = self.repo.forget_conflict_branch(&branch);
                    scan.resolved.push(branch);
                }
                Some(_) => {}
            }
        }
        for (branch, oid) in &peers {
            if seen.branches.contains_key(branch) {
                continue;
            }
            self.repo.fetch_conflict_branch(branch)?;
            let in_main = merged(oid);
            if !in_main {
                let host = self
                    .repo
                    .commit_subject(oid)?
                    .map(|subject| host_from_subject(&subject))
                    .unwrap_or_default();
                scan.new.push(PeerConflict {
                    branch: branch.clone(),
                    oid: oid.clone(),
                    host,
                });
            } else {
                let _ = self.repo.forget_conflict_branch(branch);
            }
            seen.branches.insert(
                branch.clone(),
                SeenBranch {
                    oid: oid.clone(),
                    notified: !in_main,
                },
            );
            // Kept after each branch, so a cut connection does not repeat a notice.
            write_json(&path, &seen)?;
        }
        seen.v = 1;
        write_json(&path, &seen)?;
        Ok(scan)
    }

    fn seen_path(&self) -> PathBuf {
        self.repo
            .git_dir()
            .join("vcc-git-sync")
            .join("seen_peer_conflicts.json")
    }
}

/// The start of this install's own conflict branches (the same 8 hex
/// digits `save_conflict` uses).
fn own_conflict_prefix(install_id: &str) -> String {
    let prefix: String = install_id
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(8)
        .collect();
    let prefix = if prefix.len() == 8 {
        prefix
    } else {
        "unknown0".to_string()
    };
    format!("vcc-git-sync/conflict/{prefix}/")
}

/// The lock as an attempt left it, copied over the report of the saved
/// conflict, so `state.json` does not get the lock from before the attempt.
fn take_lock_fields(report: &mut EngineReport, after: &EngineReport) {
    report.lock_state = after.lock_state.clone();
    report.lock_oid = after.lock_oid.clone();
    report.lock_owner = after.lock_owner.clone();
    report.lock_heartbeat_at = after.lock_heartbeat_at.clone();
    report.lock_temporary = after.lock_temporary;
    report.release_pending = after.release_pending;
    report.release_oid = after.release_oid.clone();
}

/// The `guid:` of a Unity `.meta` (32 hex digits), lowercased, or `None`
/// when the line is missing, quoted, or not a GUID.
fn meta_guid(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("guid:") {
            let guid = rest.trim();
            return (guid.len() == 32 && guid.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| guid.to_ascii_lowercase());
        }
    }
    None
}

/// The GUID rule: every `.meta` a side added or changed has a readable
/// GUID, and no GUID is new on both sides. A `.meta` whose GUID cannot be
/// read refuses the merge (Unity could not tell the assets apart).
fn check_guids(
    local: &[(String, String)],
    remote: &[(String, String)],
    blobs: &HashMap<String, Vec<u8>>,
) -> std::result::Result<(), String> {
    let guids =
        |list: &[(String, String)]| -> std::result::Result<BTreeMap<String, String>, String> {
            let mut out = BTreeMap::new();
            for (path, oid) in list {
                let guid = blobs
                    .get(oid)
                    .and_then(|bytes| meta_guid(bytes))
                    .ok_or_else(|| format!(".meta の GUID を読めません（{path}）"))?;
                out.insert(guid, path.clone());
            }
            Ok(out)
        };
    let mine = guids(local)?;
    let other = guids(remote)?;
    for (guid, path) in &mine {
        if let Some(theirs) = other.get(guid) {
            return Err(format!(
                "両方の PC が同じ GUID の .meta を追加しています（{path} と {theirs}）"
            ));
        }
    }
    Ok(())
}

/// The name as Windows and macOS compare it: Unicode NFC, then lowercase.
fn fold_name(name: &str) -> String {
    name.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

fn listed(paths: &[&str]) -> String {
    let mut text = paths
        .iter()
        .take(REASON_PATHS)
        .copied()
        .collect::<Vec<_>>()
        .join("、");
    if paths.len() > REASON_PATHS {
        text.push_str(&format!(" ほか {} 件", paths.len() - REASON_PATHS));
    }
    text
}

/// Every folder that holds a path of `paths` (`a/b/c` gives `a` and `a/b`).
fn folders<'a>(paths: impl IntoIterator<Item = &'a str>) -> HashSet<&'a str> {
    let mut out = HashSet::new();
    for path in paths {
        for (index, byte) in path.bytes().enumerate() {
            if byte == b'/' {
                out.insert(&path[..index]);
            }
        }
    }
    out
}

/// Some path of `changes` is `stem` or inside the folder `stem`.
fn touches(changes: &BTreeMap<String, String>, stem: &str) -> bool {
    if changes.contains_key(stem) {
        return true;
    }
    let under = format!("{stem}/");
    changes
        .range(under.clone()..)
        .next()
        .is_some_and(|(path, _)| path.starts_with(&under))
}

/// The safety rules of the auto-merge (DESIGN §6.4, 2026-12-04), on the
/// name-status of each side against the merge base and the three trees.
/// The GUID rule needs blob contents and is checked by the caller with
/// `local_meta` / `remote_meta`.
pub(super) fn check_disjoint(
    local: &BTreeMap<String, String>,
    remote: &BTreeMap<String, String>,
    base: &BTreeMap<String, TreeEntry>,
    ours: &BTreeMap<String, TreeEntry>,
    theirs: &BTreeMap<String, TreeEntry>,
) -> std::result::Result<AutoPlan, String> {
    // 1. The same path changed on both PCs (even to the same content).
    let both: Vec<&str> = local
        .keys()
        .filter(|path| remote.contains_key(*path))
        .map(String::as_str)
        .collect();
    if !both.is_empty() {
        return Err(format!(
            "両方の PC が同じファイルを変更しています（{}）",
            listed(&both)
        ));
    }
    // 6. Only regular files, on both sides, before and after.
    for (changes, tree) in [(local, ours), (remote, theirs)] {
        for (path, code) in changes {
            let entry = if code == "D" {
                base.get(path)
            } else {
                tree.get(path)
            };
            if !entry.is_some_and(TreeEntry::is_regular_file) {
                return Err(format!(
                    "通常のファイルではないもの（シンボリックリンクかサブモジュール）が変わっています（{path}）"
                ));
            }
        }
    }
    // 2. An asset and its `.meta` (a folder and its `.meta`) split between PCs.
    for (one, other) in [(local, remote), (remote, local)] {
        for path in one.keys() {
            if let Some(stem) = path.strip_suffix(".meta") {
                if touches(other, stem) {
                    return Err(format!(
                        "ファイル（フォルダ）とその .meta を別々の PC が変更しています（{stem}）"
                    ));
                }
            }
        }
    }
    // 3. A folder that one PC removed, while the other added or changed
    //    something inside it.
    let base_dirs = folders(base.keys().map(String::as_str));
    let our_dirs = folders(ours.keys().map(String::as_str));
    let their_dirs = folders(theirs.keys().map(String::as_str));
    for (side_dirs, other) in [(&our_dirs, remote), (&their_dirs, local)] {
        for (path, code) in other {
            if code == "D" {
                continue;
            }
            let gone = folders([path.as_str()])
                .into_iter()
                .find(|dir| base_dirs.contains(dir) && !side_dirs.contains(dir));
            if let Some(dir) = gone {
                return Err(format!(
                    "片方の PC が消したフォルダの中を、もう片方の PC が変更しています（{dir}）"
                ));
            }
        }
    }
    // The tree after the merge: ours, with their changes.
    let mut merged: BTreeSet<&str> = ours.keys().map(String::as_str).collect();
    for (path, code) in remote {
        if code == "D" {
            merged.remove(path.as_str());
        } else {
            merged.insert(path.as_str());
        }
    }
    let merged_dirs = folders(merged.iter().copied());
    // 3. A file and a folder with the same name.
    let clash: Vec<&str> = merged
        .iter()
        .copied()
        .filter(|path| merged_dirs.contains(path))
        .collect();
    if !clash.is_empty() {
        return Err(format!(
            "同じ名前のファイルとフォルダができてしまいます（{}）",
            listed(&clash)
        ));
    }
    // 4. Names that differ only in upper and lower case, or in Unicode
    //    normalization (one name on Windows and macOS).
    let mut folded: HashMap<String, &str> = HashMap::new();
    for name in merged.iter().copied().chain(merged_dirs.iter().copied()) {
        if let Some(previous) = folded.insert(fold_name(name), name) {
            if previous != name {
                return Err(format!(
                    "大文字と小文字（または Unicode の正規化）だけが違う名前がぶつかります（{previous} と {name}）"
                ));
            }
        }
    }
    let mut edits = Vec::new();
    let (mut changed, mut deleted) = (0, 0);
    for (path, code) in remote {
        if code == "D" {
            deleted += 1;
            edits.push(IndexEdit::Remove { path: path.clone() });
        } else {
            changed += 1;
            let entry = theirs
                .get(path)
                .ok_or_else(|| format!("相手のツリーにありません（{path}）"))?;
            edits.push(IndexEdit::Put {
                mode: entry.mode.clone(),
                oid: entry.oid.clone(),
                path: path.clone(),
            });
        }
    }
    let added_meta = |changes: &BTreeMap<String, String>, tree: &BTreeMap<String, TreeEntry>| {
        changes
            .iter()
            .filter(|(path, code)| matches!(code.as_str(), "A" | "M") && path.ends_with(".meta"))
            .filter_map(|(path, _)| {
                tree.get(path)
                    .map(|entry| (path.clone(), entry.oid.clone()))
            })
            .collect::<Vec<_>>()
    };
    Ok(AutoPlan {
        edits,
        changed,
        deleted,
        local_meta: added_meta(local, ours),
        remote_meta: added_meta(remote, theirs),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(oid: char) -> TreeEntry {
        TreeEntry {
            mode: "100644".to_string(),
            kind: "blob".to_string(),
            oid: oid.to_string().repeat(40),
        }
    }

    fn tree(paths: &[&str]) -> BTreeMap<String, TreeEntry> {
        paths
            .iter()
            .map(|path| (path.to_string(), entry('a')))
            .collect()
    }

    fn changes(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        list.iter()
            .map(|(code, path)| (path.to_string(), code.to_string()))
            .collect()
    }

    fn base() -> BTreeMap<String, TreeEntry> {
        tree(&[
            "Assets/a.txt",
            "Assets/a.txt.meta",
            "Assets/Folder.meta",
            "Assets/Folder/x.txt",
            "Assets/Folder/x.txt.meta",
        ])
    }

    fn with(
        mut tree: BTreeMap<String, TreeEntry>,
        add: &[&str],
        drop: &[&str],
    ) -> BTreeMap<String, TreeEntry> {
        for path in add {
            tree.insert(path.to_string(), entry('b'));
        }
        for path in drop {
            tree.remove(*path);
        }
        tree
    }

    #[test]
    fn different_files_on_each_side_merge_with_the_other_sides_changes() {
        let local = changes(&[("A", "Assets/l.txt"), ("A", "Assets/l.txt.meta")]);
        let remote = changes(&[
            ("A", "Assets/r.txt"),
            ("A", "Assets/r.txt.meta"),
            ("D", "Assets/a.txt"),
            ("D", "Assets/a.txt.meta"),
        ]);
        let ours = with(base(), &["Assets/l.txt", "Assets/l.txt.meta"], &[]);
        let theirs = with(
            base(),
            &["Assets/r.txt", "Assets/r.txt.meta"],
            &["Assets/a.txt", "Assets/a.txt.meta"],
        );
        let plan = check_disjoint(&local, &remote, &base(), &ours, &theirs).unwrap();
        assert_eq!((plan.changed, plan.deleted), (2, 2));
        assert_eq!(plan.edits.len(), 4);
        assert_eq!(plan.local_meta.len(), 1);
        assert_eq!(plan.remote_meta.len(), 1);
    }

    #[test]
    fn every_rule_refuses() {
        // Same file.
        let both = changes(&[("M", "Assets/a.txt")]);
        let ours = with(base(), &["Assets/a.txt"], &[]);
        let err = check_disjoint(&both, &both, &base(), &ours, &ours).unwrap_err();
        assert!(err.contains("同じファイル"), "{err}");
        // A file and its .meta.
        let local = changes(&[("M", "Assets/a.txt")]);
        let remote = changes(&[("M", "Assets/a.txt.meta")]);
        let err = check_disjoint(&local, &remote, &base(), &ours, &ours).unwrap_err();
        assert!(err.contains(".meta"), "{err}");
        // A folder's .meta and a file inside it.
        let local = changes(&[("M", "Assets/Folder/x.txt")]);
        let remote = changes(&[("M", "Assets/Folder.meta")]);
        let err = check_disjoint(&local, &remote, &base(), &ours, &ours).unwrap_err();
        assert!(err.contains("Assets/Folder"), "{err}");
        // A removed folder, and an addition inside it (no .meta involved).
        let local = changes(&[
            ("D", "Assets/Folder/x.txt"),
            ("D", "Assets/Folder/x.txt.meta"),
        ]);
        let remote = changes(&[("A", "Assets/Folder/y.txt")]);
        let ours = with(
            base(),
            &[],
            &["Assets/Folder/x.txt", "Assets/Folder/x.txt.meta"],
        );
        let theirs = with(base(), &["Assets/Folder/y.txt"], &[]);
        let err = check_disjoint(&local, &remote, &base(), &ours, &theirs).unwrap_err();
        assert!(err.contains("消したフォルダ"), "{err}");
        // A file where the other PC made a folder.
        let local = changes(&[("A", "Assets/New")]);
        let remote = changes(&[("A", "Assets/New/inner.txt")]);
        let ours = with(base(), &["Assets/New"], &[]);
        let theirs = with(base(), &["Assets/New/inner.txt"], &[]);
        let err = check_disjoint(&local, &remote, &base(), &ours, &theirs).unwrap_err();
        assert!(err.contains("ファイルとフォルダ"), "{err}");
        // Upper and lower case.
        let local = changes(&[("A", "Assets/Foo.txt")]);
        let remote = changes(&[("A", "Assets/foo.txt")]);
        let ours = with(base(), &["Assets/Foo.txt"], &[]);
        let theirs = with(base(), &["Assets/foo.txt"], &[]);
        let err = check_disjoint(&local, &remote, &base(), &ours, &theirs).unwrap_err();
        assert!(err.contains("大文字と小文字"), "{err}");
        // A symlink.
        let local = changes(&[("A", "Assets/link")]);
        let remote = changes(&[("A", "Assets/r.txt")]);
        let mut ours = with(base(), &["Assets/link"], &[]);
        ours.get_mut("Assets/link").unwrap().mode = "120000".to_string();
        let theirs = with(base(), &["Assets/r.txt"], &[]);
        let err = check_disjoint(&local, &remote, &base(), &ours, &theirs).unwrap_err();
        assert!(err.contains("シンボリックリンク"), "{err}");
    }

    #[test]
    fn a_meta_guid_is_read_from_its_line() {
        assert_eq!(
            meta_guid(b"fileFormatVersion: 2\nguid: 0123456789ABCDEF0123456789abcdef\n").as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(meta_guid(b"guid: note\n"), None);
        assert_eq!(meta_guid(b"nothing\n"), None);
        assert_eq!(
            own_conflict_prefix("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
            "vcc-git-sync/conflict/bbbbbbbb/"
        );
        // Quoted, short, or missing GUIDs are not GUIDs.
        assert_eq!(
            meta_guid(b"guid: \"0123456789abcdef0123456789abcdef\"\n"),
            None
        );
        assert_eq!(meta_guid(b"guid: 0123456789abcdef\n"), None);
        assert_eq!(meta_guid(b"guid:\n"), None);
        assert_eq!(
            meta_guid(b"\xef\xbb\xbfguid: 0123456789abcdef0123456789abcdef\r\n").as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn names_that_fold_together_on_windows_or_macos_are_refused() {
        for (one, other) in [
            // Full-width Latin: only the case differs.
            ("Assets/\u{ff21}.txt", "Assets/\u{ff41}.txt"),
            // NFC and NFD spellings of the same name.
            ("Assets/\u{30ac}.txt", "Assets/\u{30ab}\u{3099}.txt"),
            // Non-ASCII case (Greek, and a Cyrillic folder).
            ("Assets/\u{0394}.txt", "Assets/\u{03b4}.txt"),
            ("Assets/\u{0416}/x.txt", "Assets/\u{0436}/y.txt"),
        ] {
            let local = changes(&[("A", one)]);
            let remote = changes(&[("A", other)]);
            let ours = with(base(), &[one], &[]);
            let theirs = with(base(), &[other], &[]);
            let err = check_disjoint(&local, &remote, &base(), &ours, &theirs)
                .expect_err(&format!("{one} / {other}"));
            assert!(err.contains("大文字と小文字"), "{err}");
        }
    }

    #[test]
    fn every_added_or_changed_meta_needs_a_readable_guid_and_no_guid_is_new_twice() {
        let good = |n: u8| {
            format!(
                "fileFormatVersion: 2\nguid: {}\n",
                format!("{n:x}").repeat(32)
            )
        };
        let blobs: HashMap<String, Vec<u8>> = [
            ("o1", good(1)),
            ("o2", good(2)),
            ("dup", good(1)),
            (
                "quoted",
                "guid: \"11111111111111111111111111111111\"\n".to_string(),
            ),
            ("none", "fileFormatVersion: 2\n".to_string()),
        ]
        .into_iter()
        .map(|(oid, text)| (oid.to_string(), text.into_bytes()))
        .collect();
        let pair = |path: &str, oid: &str| (path.to_string(), oid.to_string());
        assert!(check_guids(&[pair("a.meta", "o1")], &[pair("b.meta", "o2")], &blobs).is_ok());
        assert!(check_guids(&[], &[pair("b.meta", "o2")], &blobs).is_ok());
        let err =
            check_guids(&[pair("a.meta", "o1")], &[pair("b.meta", "dup")], &blobs).unwrap_err();
        assert!(err.contains("同じ GUID"), "{err}");
        for bad in ["quoted", "none", "missing-blob"] {
            let err = check_guids(&[], &[pair("b.meta", bad)], &blobs).unwrap_err();
            assert!(err.contains("GUID を読めません"), "{bad}: {err}");
            let err = check_guids(&[pair("a.meta", bad)], &[], &blobs).unwrap_err();
            assert!(err.contains("GUID を読めません"), "{bad}: {err}");
        }
        // Changed `.meta` files are checked as well as added ones.
        let local = changes(&[("M", "Assets/a.txt.meta")]);
        let remote = changes(&[("A", "Assets/r.txt"), ("A", "Assets/r.txt.meta")]);
        let ours = with(base(), &["Assets/a.txt.meta"], &[]);
        let theirs = with(base(), &["Assets/r.txt", "Assets/r.txt.meta"], &[]);
        let plan = check_disjoint(&local, &remote, &base(), &ours, &theirs).unwrap();
        assert_eq!(
            plan.local_meta,
            vec![pair("Assets/a.txt.meta", &"b".repeat(40))]
        );
        assert_eq!(plan.remote_meta.len(), 1);
    }
}
