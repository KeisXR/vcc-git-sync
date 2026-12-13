// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Putting together files whose names Windows or macOS see as one (DESIGN
//! §22, 2026-12-13 "同じ名前に見えるファイルをまとめる").
//!
//! `unicode-collision` and `case-collision` stop every commit (§8.2), and
//! renaming one of the files by hand is hard: the two names look the same.
//! [`Engine::name_repair_plan`] says what would be done and writes nothing.
//! [`Engine::name_repair`] does it, only for the plan the user confirmed
//! (its `fingerprint`):
//!
//! - Every path under a colliding name gets one spelling: NFC, and for a
//!   case difference the spelling that has the most files in `HEAD`. A file
//!   under a colliding folder moves with the folder.
//! - Where two files become one, their contents are compared as Git would
//!   store them. The same contents keep one copy; different contents need the
//!   user to choose which one stays.
//! - A `.meta` keeps the GUID recorded in `HEAD` (Unity gives a copy a new
//!   GUID, and other assets refer to the recorded one). With no single
//!   recorded GUID, the chosen file's `.meta` stays.
//! - What is taken away is copied to `.git/vcc-git-sync/name-repair/<time>/`
//!   first. On a PC where both names open one file, nothing is copied or
//!   deleted for it: only its extra index entry goes.
//! - The result is one local commit. The usual sync sends it. Other PCs take
//!   it in with [`crate::git_ops::Repo::restore_collided_twins`] guarding the
//!   kept files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::Engine;
use crate::error::{Error, Result};
use crate::git_ops::{fold_name, same_file, TreeEntry};
use crate::snapshot::sha256_bytes;
use crate::timefmt::{format_unix_seconds, stamp_for_path};

/// Why [`Engine::name_repair`] did nothing: the folder is not what the
/// confirmed plan showed.
pub const NAME_REPAIR_MOVED_TEXT: &str = "確認したあとに、フォルダの中身か履歴が変わりました。何も変えていません。もう一度、確認からやり直してください。";

/// What [`Engine::name_repair`] would do. Reads only.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameRepairPlan {
    pub head: Option<String>,
    /// Pass this to [`Engine::name_repair`]. It changes when the folder or
    /// `HEAD` changes.
    pub fingerprint: String,
    /// Names where two or more files become one.
    pub groups: Vec<NameGroup>,
    /// Files that only change their spelling (they sit under a colliding
    /// folder, or are the only file of their name).
    pub renames: Vec<NameRename>,
    /// Reasons it cannot be done. Nothing is done while this is not empty.
    pub blocking: Vec<String>,
    pub notes: Vec<String>,
}

/// Two or more spellings that become `path`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameGroup {
    /// Pass back in [`NameChoice::id`].
    pub id: String,
    /// The spelling that stays (no `.meta`).
    pub path: String,
    /// `unicode` (濁点などの文字コード), `case` (大文字・小文字), or `both`.
    pub kind: String,
    /// The file spellings, `path` first when it is one of them. Empty for a
    /// folder's `.meta` alone (then see `meta`).
    pub candidates: Vec<NameCandidate>,
    /// Every file on disk has the same contents (as Git stores them). A
    /// recorded spelling this PC cannot show (it opens as another spelling's
    /// file, or is missing) is not compared here: when its recorded contents
    /// differ, `notes` says so and the repair copies them aside.
    pub same_content: bool,
    /// The contents differ: [`NameChoice::take`] is required.
    pub needs_choice: bool,
    /// The spelling whose contents stay, when that is decided without the user.
    pub take: Option<String>,
    pub meta: Option<NameMetaPlan>,
}

/// One spelling of a file.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameCandidate {
    pub path: String,
    /// `NFC`, `NFD`, or `混在`.
    pub form: String,
    pub on_disk: bool,
    pub tracked: bool,
    pub in_head: bool,
    pub size: Option<u64>,
    /// Last change, UTC (`2026-12-07T02:33:25Z`).
    pub modified: Option<String>,
    /// The first 12 digits of the blob id Git would store. Equal ids, equal contents.
    pub content: Option<String>,
    /// Another spelling that opens the same file on this PC.
    pub alias_of: Option<String>,
}

/// The `.meta` that stays for a [`NameGroup`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameMetaPlan {
    pub path: String,
    /// The GUID that stays. `None` when it depends on the user's choice.
    pub guid: Option<String>,
    /// `head` (recorded in the history) or `chosen` (the chosen file's).
    pub guid_source: String,
    pub candidates: Vec<NameMetaCandidate>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameMetaCandidate {
    pub path: String,
    pub on_disk: bool,
    /// The GUID in the file on disk.
    pub guid: Option<String>,
    /// The GUID recorded in `HEAD`.
    pub head_guid: Option<String>,
    pub alias_of: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameRename {
    pub from: String,
    pub to: String,
}

/// The user's choice for a [`NameGroup`] whose contents differ.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NameChoice {
    pub id: String,
    /// One of the group's candidate paths.
    pub take: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NameRepairReport {
    /// `repaired`, `nothing`, or `refused`.
    pub outcome: String,
    pub reason: Option<String>,
    pub commit: Option<String>,
    /// Where the files taken away were copied (absolute). `None` when nothing was.
    pub backup: Option<String>,
    pub merged: u32,
    pub renamed: u32,
    pub messages: Vec<String>,
    pub plan: NameRepairPlan,
}

/// One kept name with every spelling that becomes it.
#[derive(Debug, Clone)]
struct Unit {
    canon: String,
    assets: Vec<String>,
    metas: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct MemberInfo {
    on_disk: bool,
    symlink: bool,
    size: Option<u64>,
    modified: Option<i64>,
}

/// The decided operation for one unit, from a plan and the user's choices.
#[derive(Debug, Clone)]
struct UnitOps {
    canon: String,
    assets: Vec<String>,
    metas: Vec<String>,
    take: Option<String>,
    meta_guid: Option<String>,
    mode: String,
}

impl Engine {
    /// What [`Self::name_repair`] would do now. Reads only.
    pub fn name_repair_plan(&self) -> Result<NameRepairPlan> {
        Ok(self.names_scan()?.0)
    }

    /// Put the colliding names together as [`Self::name_repair_plan`]
    /// described, when `fingerprint` is that plan's. `choices` gives the
    /// file to keep for each group with `needs_choice`. One local commit; the
    /// usual sync sends it. Refused (nothing done) while Unity is open, a
    /// conflict or a recovery waits, or the folder changed since the plan.
    pub fn name_repair(
        &self,
        fingerprint: &str,
        choices: &[NameChoice],
    ) -> Result<NameRepairReport> {
        self.with_lock(|engine| engine.name_repair_inner(fingerprint, choices))
    }

    fn name_repair_inner(
        &self,
        fingerprint: &str,
        choices: &[NameChoice],
    ) -> Result<NameRepairReport> {
        if let Some(op) = self.repo.operation_in_progress() {
            return Err(Error::message(format!(
                "Git の {op} が途中のため、まとめられません。何も変えていません。"
            )));
        }
        if self.unity("name-repair") {
            return Err(Error::UnityOpen {
                operation: "name-repair".to_string(),
            });
        }
        match self.repo.head_branch()? {
            Some(branch) if branch == "refs/heads/main" => {}
            _ => {
                return Err(Error::message(
                    "main ブランチではないため、まとめられません。何も変えていません。",
                ))
            }
        }
        let (plan, units) = self.names_scan()?;
        let refused = |plan: NameRepairPlan, reason: &str| NameRepairReport {
            outcome: "refused".to_string(),
            reason: Some(reason.to_string()),
            commit: None,
            backup: None,
            merged: 0,
            renamed: 0,
            messages: vec![reason.to_string()],
            plan,
        };
        let state = self.load_persisted();
        if state.conflict_branch.is_some() {
            return Ok(refused(
                plan,
                "競合の解決を待っています。先に競合を解決してから、まとめてください。",
            ));
        }
        if state.open_unsynced {
            return Ok(refused(
                plan,
                "復帰の操作を待っています。先に復帰の操作を選んでから、まとめてください。",
            ));
        }
        if plan.fingerprint != fingerprint {
            return Ok(refused(plan, NAME_REPAIR_MOVED_TEXT));
        }
        if !plan.blocking.is_empty() {
            return Ok(refused(
                plan.clone(),
                &format!("まとめられません: {}", plan.blocking.join(" / ")),
            ));
        }
        if plan.groups.is_empty() && plan.renames.is_empty() {
            return Ok(NameRepairReport {
                outcome: "nothing".to_string(),
                reason: None,
                commit: None,
                backup: None,
                merged: 0,
                renamed: 0,
                messages: vec!["同じ名前に見えるファイルはありません。".to_string()],
                plan,
            });
        }
        let head_entries: BTreeMap<String, TreeEntry> = if plan.head.is_some() {
            self.repo.tree_entries("HEAD")?
        } else {
            BTreeMap::new()
        };
        let ops = self.decide(&plan, &units, choices, &head_entries)?;
        self.ensure_disk()?;
        let stamp = stamp_for_path();
        let backup_dir = self
            .repo
            .git_dir()
            .join("vcc-git-sync")
            .join("name-repair")
            .join(&stamp);
        let root = self.repo.path().to_path_buf();
        let mut backed_up = false;
        // Every change to the folder, so that a failure before the commit puts
        // the folder back as it was (DESIGN §22: never a half-repaired folder).
        let mut journal: Vec<Undo> = Vec::new();
        let applied = (|| -> Result<(bool, String)> {
            let mut emptied: BTreeSet<PathBuf> = BTreeSet::new();
            let mut index_remove: BTreeSet<String> = BTreeSet::new();
            let mut index_add: Vec<(String, String)> = Vec::new();
            for (n, op) in ops.iter().enumerate() {
                if self.unity("name-repair") {
                    return Err(Error::UnityOpen {
                        operation: "name-repair".to_string(),
                    });
                }
                let meta_bytes = self.meta_bytes_for(op)?;
                backed_up |= self.apply_unit(
                    &root,
                    &backup_dir,
                    n,
                    op,
                    meta_bytes,
                    &head_entries,
                    &mut emptied,
                    &mut journal,
                )?;
                for path in op.assets.iter().chain(op.metas.iter()) {
                    if path != &op.canon && path != &format!("{}.meta", op.canon) {
                        index_remove.insert(path.clone());
                    }
                }
                if root.join(&op.canon).is_file() {
                    index_add.push((op.canon.clone(), op.mode.clone()));
                }
                let meta = format!("{}.meta", op.canon);
                if root.join(&meta).is_file() {
                    index_add.push((meta, "100644".to_string()));
                }
            }
            remove_empty_dirs(&root, emptied);

            // The index: HEAD, plus exactly these edits. Other changes in the
            // folder stay uncommitted for the usual sync.
            self.repo.run_ok(&["reset", "-q"])?;
            let tracked: BTreeSet<String> = self.repo.index_paths()?.into_iter().collect();
            let remove: Vec<String> = index_remove
                .into_iter()
                .filter(|path| tracked.contains(path))
                .collect();
            self.repo.remove_index_entries(&remove)?;
            self.repo.add_worktree_files(&index_add)?;
            let staged =
                self.repo
                    .run_ok(&["diff", "--cached", "--name-status", "--no-renames", "-z"])?;
            if staged.stdout.trim_matches('\0').trim().is_empty() {
                return Ok((false, String::new()));
            }
            let (changed, deleted) = staged_counts(&staged.stdout);
            let message = format!(
                "auto: {} {} names (+{changed}/-{deleted} files)",
                self.options.host, stamp
            );
            self.repo.run_ok(&["commit", "-m", &message])?;
            Ok((true, message))
        })();
        let committed = match applied {
            Ok((committed, _)) => committed,
            Err(err) => {
                let left = undo_all(journal);
                let _ = self.repo.run_ok(&["reset", "-q"]);
                if left.is_empty() {
                    return Err(Error::message(format!(
                        "まとめる途中で止まったため、フォルダを元に戻しました。何も記録していません: {err}"
                    )));
                }
                return Err(Error::message(format!(
                    "まとめる途中で止まりました（{err}）。元に戻せなかったものがあります: {}。外したファイルの写しは {} にあります。",
                    left.join(" / "),
                    backup_dir.display()
                )));
            }
        };
        let merged = plan.groups.len() as u32;
        let renamed = plan.renames.len() as u32;
        let backup = backed_up.then(|| backup_dir.display().to_string());
        let mut messages = Vec::new();
        if let Some(dir) = &backup {
            messages.push(format!("外したファイルは {dir} に写してあります。"));
        }
        let commit = if committed {
            self.repo.try_rev_parse("HEAD")?
        } else {
            messages.push(
                "記録の上では変わりませんでした（フォルダの中だけを整えました）。".to_string(),
            );
            None
        };
        if commit.is_some() {
            messages.push(format!(
                "{merged} 件をまとめ、{renamed} 件の名前をそろえました。次の同期で送ります。"
            ));
        }
        // The commit is made; a failure to look again only leaves the line out.
        if let Ok(left) =
            crate::integrity::inspect_project(&self.repo, self.options.large_file_bytes)
        {
            for finding in left.findings.iter().filter(|finding| {
                finding.severity == "block"
                    && matches!(
                        finding.code.as_str(),
                        "unicode-collision" | "case-collision"
                    )
            }) {
                messages.push(format!(
                    "まだ同じ名前に見えるものがあります: {}",
                    finding.path
                ));
            }
        }
        Ok(NameRepairReport {
            outcome: "repaired".to_string(),
            reason: None,
            commit,
            backup,
            merged,
            renamed,
            messages,
            plan,
        })
    }

    /// The plan, and the units it was made from.
    fn names_scan(&self) -> Result<(NameRepairPlan, Vec<Unit>)> {
        let root = self.repo.path().to_path_buf();
        let head = self.repo.try_rev_parse("HEAD")?;
        let head_entries: BTreeMap<String, TreeEntry> = if head.is_some() {
            self.repo.tree_entries("HEAD")?
        } else {
            BTreeMap::new()
        };
        let tracked: BTreeSet<String> = self.repo.index_paths()?.into_iter().collect();
        let mut all: BTreeSet<String> = tracked.clone();
        all.extend(self.repo.untracked_paths()?);

        // Every prefix (folders too), by the name the file systems compare.
        let mut spellings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for path in &all {
            for prefix in prefixes(path) {
                spellings
                    .entry(fold_name(&prefix))
                    .or_default()
                    .insert(prefix);
            }
        }
        let colliding: BTreeMap<String, BTreeSet<String>> = spellings
            .into_iter()
            .filter(|(_, names)| names.len() > 1)
            .collect();
        let mut plan = NameRepairPlan {
            head: head.clone(),
            fingerprint: String::new(),
            groups: Vec::new(),
            renames: Vec::new(),
            blocking: Vec::new(),
            notes: Vec::new(),
        };
        if colliding.is_empty() {
            plan.fingerprint = fingerprint_of(&plan);
            return Ok((plan, Vec::new()));
        }

        // The spelling each colliding name keeps (its last component).
        let mut keep: BTreeMap<String, String> = BTreeMap::new();
        for (fold, names) in &colliding {
            let nfc: BTreeSet<String> = names.iter().map(|n| n.nfc().collect()).collect();
            let chosen = if nfc.len() == 1 {
                nfc.into_iter().next().unwrap_or_default()
            } else {
                // A case difference: the spelling with the most files in HEAD.
                let mut best: Option<(usize, String)> = None;
                for name in names {
                    let count = head_entries
                        .keys()
                        .filter(|path| *path == name || path.starts_with(&format!("{name}/")))
                        .count();
                    let candidate: String = name.nfc().collect();
                    let better = match &best {
                        None => true,
                        Some((n, s)) => count > *n || (count == *n && candidate < *s),
                    };
                    if better {
                        best = Some((count, candidate));
                    }
                }
                best.map(|(_, s)| s).unwrap_or_default()
            };
            let last = chosen.rsplit('/').next().unwrap_or("").to_string();
            keep.insert(fold.clone(), last);
        }
        let canonical = |path: &str| -> String {
            let mut out: Vec<String> = Vec::new();
            let mut prefix = String::new();
            for part in path.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                match keep.get(&fold_name(&prefix)) {
                    Some(kept) => out.push(kept.clone()),
                    None => out.push(part.to_string()),
                }
            }
            out.join("/")
        };

        // Paths under a colliding name, by the path they become.
        let mut by_canon: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for path in &all {
            if prefixes(path)
                .iter()
                .any(|p| colliding.contains_key(&fold_name(p)))
            {
                by_canon
                    .entry(canonical(path))
                    .or_default()
                    .push(path.clone());
            }
        }
        let canon_dirs: BTreeSet<String> = by_canon
            .keys()
            .flat_map(|path| {
                let parts: Vec<&str> = path.split('/').collect();
                (1..parts.len())
                    .map(|end| parts[..end].join("/"))
                    .collect::<Vec<_>>()
            })
            .collect();
        for canon in by_canon.keys() {
            if canon_dirs.contains(canon) {
                plan.blocking.push(format!(
                    "ファイルとフォルダが同じ名前になります（{canon}）。どちらかの名前を手で変えてください。"
                ));
            }
        }

        // Units: a file with its .meta, or a .meta alone (a folder's).
        let mut units: Vec<Unit> = Vec::new();
        let mut used_meta: BTreeSet<String> = BTreeSet::new();
        for (canon, members) in &by_canon {
            if canon.ends_with(".meta") {
                continue;
            }
            let meta = format!("{canon}.meta");
            let metas = by_canon.get(&meta).cloned().unwrap_or_default();
            if !metas.is_empty() {
                used_meta.insert(meta);
            }
            units.push(Unit {
                canon: canon.clone(),
                assets: members.clone(),
                metas,
            });
        }
        for (canon, members) in &by_canon {
            if canon.ends_with(".meta") && !used_meta.contains(canon) {
                units.push(Unit {
                    canon: canon.trim_end_matches(".meta").to_string(),
                    assets: Vec::new(),
                    metas: members.clone(),
                });
            }
        }
        units.sort_by(|a, b| a.canon.cmp(&b.canon));

        let mut info: BTreeMap<String, MemberInfo> = BTreeMap::new();
        for unit in &units {
            for path in unit.assets.iter().chain(unit.metas.iter()) {
                let item = member_info(&root.join(path));
                if item.symlink {
                    plan.blocking
                        .push(format!("シンボリックリンクはまとめられません: {path}"));
                }
                info.insert(path.clone(), item);
            }
        }
        // Contents, only where two files become one.
        let mut to_hash: Vec<String> = Vec::new();
        for unit in &units {
            if unit.assets.len() > 1 {
                to_hash.extend(
                    unit.assets
                        .iter()
                        .filter(|p| info.get(*p).is_some_and(|i| i.on_disk && !i.symlink))
                        .cloned(),
                );
            }
        }
        let hashes: BTreeMap<String, String> = to_hash
            .iter()
            .cloned()
            .zip(self.repo.hash_worktree_paths(&to_hash, false)?)
            .collect();
        let head_metas: Vec<String> = units
            .iter()
            .flat_map(|u| u.metas.iter())
            .filter(|p| head_entries.contains_key(*p))
            .cloned()
            .collect();
        let head_guids = self.head_guids(&head_metas)?;

        for unit in &units {
            let assets_by_spelling = |path: &String| path != &unit.canon;
            let meta_canon = format!("{}.meta", unit.canon);
            let is_merge = unit.assets.len() > 1 || unit.metas.len() > 1;
            if !is_merge {
                for path in unit.assets.iter().filter(|p| assets_by_spelling(p)) {
                    plan.renames.push(NameRename {
                        from: path.clone(),
                        to: unit.canon.clone(),
                    });
                }
                for path in unit.metas.iter().filter(|p| **p != meta_canon) {
                    plan.renames.push(NameRename {
                        from: path.clone(),
                        to: meta_canon.clone(),
                    });
                }
                continue;
            }
            let mut candidates: Vec<NameCandidate> = unit
                .assets
                .iter()
                .map(|path| {
                    let item = info.get(path).cloned().unwrap_or_default();
                    NameCandidate {
                        path: path.clone(),
                        form: form_of(path),
                        on_disk: item.on_disk,
                        tracked: tracked.contains(path),
                        in_head: head_entries.contains_key(path),
                        size: item.size,
                        modified: item.modified.map(format_unix_seconds),
                        content: hashes.get(path).map(|h| h.chars().take(12).collect()),
                        alias_of: alias_among(&root, path, &unit.assets, &info),
                    }
                })
                .collect();
            candidates.sort_by_key(|c| (c.path != unit.canon, c.path.clone()));
            let distinct: BTreeSet<&str> = candidates
                .iter()
                .filter(|c| c.on_disk && c.alias_of.is_none())
                .filter_map(|c| c.content.as_deref())
                .collect();
            let on_disk: Vec<&NameCandidate> = candidates
                .iter()
                .filter(|c| c.on_disk && c.alias_of.is_none())
                .collect();
            let same_content = distinct.len() <= 1;
            let needs_choice = !same_content;
            let take = if unit.assets.is_empty() {
                None
            } else if same_content {
                on_disk
                    .iter()
                    .find(|c| c.path == unit.canon)
                    .or_else(|| on_disk.first())
                    .map(|c| c.path.clone())
            } else {
                None
            };
            // A spelling that cannot be chosen here (this PC opens it as another
            // spelling's file, or does not have it) but whose recorded contents
            // are none of the files on disk: apply keeps a copy from the record.
            let disk_hashes: BTreeSet<&String> =
                on_disk.iter().filter_map(|c| hashes.get(&c.path)).collect();
            for candidate in &candidates {
                if !candidate.in_head || (candidate.on_disk && candidate.alias_of.is_none()) {
                    continue;
                }
                let differs = head_entries
                    .get(&candidate.path)
                    .is_some_and(|e| e.is_regular_file() && !disk_hashes.contains(&e.oid));
                if differs {
                    let why = if candidate.on_disk {
                        "このPCではほかの名前と同じファイルとして開くため選べません"
                    } else {
                        "このPCのフォルダには無いため選べません"
                    };
                    plan.notes.push(format!(
                        "{} は{why}が、記録の上では中身が違います。記録にある中身は、まとめる前に .git/vcc-git-sync/name-repair に写します。",
                        candidate.path
                    ));
                }
            }
            if !unit.assets.is_empty() && on_disk.is_empty() {
                plan.notes.push(format!(
                    "{} はフォルダにありません。記録の上の重複だけを外します。",
                    unit.canon
                ));
            }
            let meta = if unit.metas.is_empty() {
                None
            } else {
                Some(self.meta_plan(unit, &root, &info, &head_guids, take.as_deref())?)
            };
            plan.groups.push(NameGroup {
                id: unit.canon.clone(),
                path: unit.canon.clone(),
                kind: kind_of(unit),
                candidates,
                same_content,
                needs_choice,
                take,
                meta,
            });
        }
        if plan.groups.iter().any(|g| g.needs_choice) {
            plan.notes.push(
                "中身が違うものは、残す方を選んでください。選ばなかった方も、まとめる前に写しを残します。"
                    .to_string(),
            );
        }
        plan.notes.push(
            "外すファイルは、まとめる前に .git/vcc-git-sync/name-repair に写します。結果は新しい記録になり、まとめる前の時点にも戻せます。"
                .to_string(),
        );
        plan.notes.push(
            "ほかの PC にこの変更が届く前に、ほかの PC の VRCLibMan も新しい版にしてください（古い版は、届いたときにファイルを消したと記録することがあります）。"
                .to_string(),
        );
        plan.blocking.sort();
        plan.blocking.dedup();
        plan.fingerprint = fingerprint_of(&plan);
        Ok((plan, units))
    }

    fn meta_plan(
        &self,
        unit: &Unit,
        root: &Path,
        info: &BTreeMap<String, MemberInfo>,
        head_guids: &BTreeMap<String, String>,
        take: Option<&str>,
    ) -> Result<NameMetaPlan> {
        let mut candidates = Vec::new();
        for path in &unit.metas {
            let on_disk = info.get(path).is_some_and(|i| i.on_disk);
            let guid = if on_disk {
                fs::read(root.join(path)).ok().and_then(|b| guid_of(&b))
            } else {
                None
            };
            candidates.push(NameMetaCandidate {
                path: path.clone(),
                on_disk,
                guid,
                head_guid: head_guids.get(path).cloned(),
                alias_of: alias_among(root, path, &unit.metas, info),
            });
        }
        let meta_canon = format!("{}.meta", unit.canon);
        candidates.sort_by_key(|c| (c.path != meta_canon, c.path.clone()));
        let recorded: BTreeSet<&str> = candidates
            .iter()
            .filter_map(|c| c.head_guid.as_deref())
            .collect();
        let (guid, source, note) = if recorded.len() == 1 {
            (recorded.iter().next().map(|g| g.to_string()), "head", None)
        } else {
            let take_meta = take.map(|t| format!("{t}.meta"));
            let from_take = take_meta.as_ref().and_then(|m| {
                candidates
                    .iter()
                    .find(|c| &c.path == m)
                    .and_then(|c| c.head_guid.clone().or(c.guid.clone()))
            });
            let fallback = || {
                candidates
                    .iter()
                    .find(|c| c.on_disk && c.guid.is_some())
                    .and_then(|c| c.guid.clone())
            };
            let guid = if unit.assets.is_empty() {
                from_take.or_else(fallback)
            } else {
                from_take
            };
            let note = (recorded.len() > 1).then(|| {
                format!(
                    "記録に GUID が {} つあります（{}）。選んだ方の GUID を残します。もう一方を参照しているものは、つなぎ直しが要ることがあります。",
                    recorded.len(),
                    recorded.iter().copied().collect::<Vec<_>>().join("・")
                )
            });
            (guid, "chosen", note)
        };
        Ok(NameMetaPlan {
            path: meta_canon,
            guid,
            guid_source: source.to_string(),
            candidates,
            note,
        })
    }

    fn head_guids(&self, metas: &[String]) -> Result<BTreeMap<String, String>> {
        let rels: Vec<&str> = metas.iter().map(String::as_str).collect();
        let blobs = self.repo.head_files_bytes(&rels)?;
        Ok(metas
            .iter()
            .zip(blobs)
            .filter_map(|(path, blob)| blob.and_then(|b| guid_of(&b)).map(|g| (path.clone(), g)))
            .collect())
    }

    /// The units to change, with the user's choices filled in.
    fn decide(
        &self,
        plan: &NameRepairPlan,
        units: &[Unit],
        choices: &[NameChoice],
        head_entries: &BTreeMap<String, TreeEntry>,
    ) -> Result<Vec<UnitOps>> {
        let mut ops = Vec::new();
        for unit in units {
            let group = plan.groups.iter().find(|g| g.id == unit.canon);
            let meta_canon = format!("{}.meta", unit.canon);
            if group.is_none()
                && unit.assets.iter().all(|p| *p == unit.canon)
                && unit.metas.iter().all(|p| *p == meta_canon)
            {
                continue;
            }
            let take = match group {
                Some(group) if group.needs_choice => {
                    let chosen = choices
                        .iter()
                        .find(|c| c.id == group.id)
                        .map(|c| c.take.clone())
                        .ok_or_else(|| {
                            Error::message(format!(
                                "{} は中身が違うので、残す方を選んでください。",
                                group.path
                            ))
                        })?;
                    if !group
                        .candidates
                        .iter()
                        .any(|c| c.path == chosen && c.on_disk)
                    {
                        return Err(Error::message(format!(
                            "{} の選択が候補にありません: {chosen}",
                            group.path
                        )));
                    }
                    Some(chosen)
                }
                Some(group) => group.take.clone(),
                None => unit.assets.first().cloned(),
            };
            let meta_guid = match group.and_then(|g| g.meta.as_ref()) {
                Some(meta) if meta.guid_source == "head" => meta.guid.clone(),
                Some(meta) => {
                    let take_meta = take.as_ref().map(|t| format!("{t}.meta"));
                    take_meta
                        .and_then(|m| meta.candidates.iter().find(|c| c.path == m).cloned())
                        .and_then(|c| c.head_guid.or(c.guid))
                        .or_else(|| meta.guid.clone())
                }
                None => None,
            };
            let mode = take
                .as_ref()
                .and_then(|t| head_entries.get(t))
                .or_else(|| head_entries.get(&unit.canon))
                .filter(|e| e.is_regular_file())
                .map(|e| e.mode.clone())
                .unwrap_or_else(|| "100644".to_string());
            ops.push(UnitOps {
                canon: unit.canon.clone(),
                assets: unit.assets.clone(),
                metas: unit.metas.clone(),
                take,
                meta_guid,
                mode,
            });
        }
        Ok(ops)
    }

    /// The bytes of the `.meta` that stays: a file on disk with the GUID
    /// (the chosen spelling's first), else the recorded one.
    fn meta_bytes_for(&self, op: &UnitOps) -> Result<Option<Vec<u8>>> {
        if op.metas.is_empty() {
            return Ok(None);
        }
        let root = self.repo.path();
        let mut order: Vec<&String> = Vec::new();
        if let Some(take) = &op.take {
            let m = format!("{take}.meta");
            order.extend(op.metas.iter().filter(|p| **p == m));
        }
        let canon_meta = format!("{}.meta", op.canon);
        order.extend(op.metas.iter().filter(|p| **p == canon_meta));
        order.extend(op.metas.iter());
        let Some(guid) = &op.meta_guid else {
            // No GUID decided: the first .meta on disk in that order.
            for path in order {
                if let Ok(bytes) = fs::read(root.join(path)) {
                    return Ok(Some(bytes));
                }
            }
            return Ok(None);
        };
        for path in &order {
            if let Ok(bytes) = fs::read(root.join(path)) {
                if guid_of(&bytes).as_deref() == Some(guid.as_str()) {
                    return Ok(Some(bytes));
                }
            }
        }
        let rels: Vec<&str> = op.metas.iter().map(String::as_str).collect();
        for blob in self.repo.head_files_bytes(&rels)?.into_iter().flatten() {
            if guid_of(&blob).as_deref() == Some(guid.as_str()) {
                return Ok(Some(blob));
            }
        }
        Err(Error::message(format!(
            "{} の GUID（{guid}）を持つ .meta が見つかりません。何も変えていません。",
            op.canon
        )))
    }

    /// Change the folder for one unit. True when something was copied to
    /// `backup`. Every change goes in `journal`.
    #[allow(clippy::too_many_arguments)]
    fn apply_unit(
        &self,
        root: &Path,
        backup: &Path,
        n: usize,
        op: &UnitOps,
        meta_bytes: Option<Vec<u8>>,
        head_entries: &BTreeMap<String, TreeEntry>,
        emptied: &mut BTreeSet<PathBuf>,
        journal: &mut Vec<Undo>,
    ) -> Result<bool> {
        let mut copied = false;
        let canon_path = root.join(&op.canon);
        let canon_meta = format!("{}.meta", op.canon);
        // 1. Copies of what goes away (not of a spelling that is the kept
        //    file). Two spellings that open one file get one copy.
        let take_path = op.take.as_ref().map(|t| root.join(t));
        let mut copies: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut own: BTreeSet<&String> = BTreeSet::new();
        for path in op.assets.iter().chain(op.metas.iter()) {
            if Some(path) == op.take.as_ref() {
                continue;
            }
            let full = root.join(path);
            if !full.is_file()
                || take_path.as_ref().is_some_and(|t| same_file(&full, t))
                || copies.iter().any(|(kept, _)| same_file(&full, kept))
            {
                continue;
            }
            let to = backup.join(path);
            copy_to_backup(&full, &to)?;
            copies.push((full, to));
            own.insert(path);
            copied = true;
        }
        // 1b. Contents only the record holds: a spelling that leaves the index
        //     while this PC shows it as another spelling's file, or not at all,
        //     and whose recorded blob is not what that name opens now.
        let mut recorded: Vec<(&String, &TreeEntry)> = Vec::new();
        for path in op.assets.iter().chain(op.metas.iter()) {
            if *path == op.canon || *path == canon_meta || own.contains(path) {
                continue;
            }
            let Some(entry) = head_entries.get(path).filter(|e| e.is_regular_file()) else {
                continue;
            };
            let now = if root.join(path).is_file() {
                self.repo
                    .hash_worktree_paths(std::slice::from_ref(path), false)?
                    .into_iter()
                    .next()
            } else {
                None
            };
            if now.as_deref() != Some(entry.oid.as_str()) {
                recorded.push((path, entry));
            }
        }
        if !recorded.is_empty() {
            let rels: Vec<&str> = recorded.iter().map(|(p, _)| p.as_str()).collect();
            let blobs = self.repo.head_files_bytes(&rels)?;
            for ((path, entry), blob) in recorded.iter().zip(blobs) {
                let Some(blob) = blob else {
                    return Err(Error::message(format!(
                        "記録にある {path} を読めないため、まとめていません。"
                    )));
                };
                let short: String = entry.oid.chars().take(12).collect();
                let to = backup.join(format!("{path}.recorded-{short}"));
                if fs::symlink_metadata(&to).is_ok() {
                    continue; // The same recorded contents, under another spelling.
                }
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
                }
                fs::write(&to, &blob).map_err(|err| Error::io(&to, err))?;
                copied = true;
            }
        }
        // 2. The kept file: out of the way under a temporary name, the other
        //    spellings removed, then in under the kept name. Each step goes in
        //    the journal so that a failure can put the folder back.
        if let Some(take) = &op.take {
            let from = root.join(take);
            if from.is_file() {
                let tmp = temp_beside(&from, n, "file");
                fs::rename(&from, &tmp).map_err(|err| Error::io(&from, err))?;
                journal.push(Undo::Renamed {
                    from: from.clone(),
                    to: tmp.clone(),
                });
                for path in &op.assets {
                    remove_copied(&root.join(path), &copies, emptied, journal)?;
                }
                put_in_place(&tmp, &canon_path)?;
                journal.push(Undo::Renamed {
                    from: tmp,
                    to: canon_path.clone(),
                });
            }
        } else {
            for path in op.assets.iter().filter(|p| **p != op.canon) {
                remove_copied(&root.join(path), &copies, emptied, journal)?;
            }
        }
        // 3. The kept .meta.
        if let Some(bytes) = meta_bytes {
            let target = root.join(&canon_meta);
            let parent = target.parent().unwrap_or(root).to_path_buf();
            fs::create_dir_all(&parent).map_err(|err| Error::io(&parent, err))?;
            let tmp = temp_beside(&target, n, "meta");
            journal.push(Undo::Created(tmp.clone()));
            fs::write(&tmp, &bytes).map_err(|err| Error::io(&tmp, err))?;
            for path in &op.metas {
                remove_copied(&root.join(path), &copies, emptied, journal)?;
            }
            put_in_place(&tmp, &target)?;
            journal.push(Undo::Renamed {
                from: tmp,
                to: target,
            });
        }
        Ok(copied)
    }
}

/// One change to the folder during a repair, as it can be undone.
#[derive(Debug)]
enum Undo {
    /// `from` was renamed to `to`.
    Renamed { from: PathBuf, to: PathBuf },
    /// `path` was removed; `copy` holds its bytes.
    Removed { path: PathBuf, copy: PathBuf },
    /// `path` was written new.
    Created(PathBuf),
}

/// Put the folder back, newest change first. Returns what could not be put
/// back (empty when everything was).
fn undo_all(journal: Vec<Undo>) -> Vec<String> {
    let mut left = Vec::new();
    for step in journal.into_iter().rev() {
        let done = match &step {
            Undo::Renamed { from, to } => {
                if fs::symlink_metadata(from).is_ok() || fs::symlink_metadata(to).is_err() {
                    Ok(())
                } else {
                    from.parent()
                        .map_or(Ok(()), fs::create_dir_all)
                        .and_then(|()| fs::rename(to, from))
                }
            }
            Undo::Removed { path, copy } => {
                if fs::symlink_metadata(path).is_ok() {
                    Ok(())
                } else {
                    path.parent()
                        .map_or(Ok(()), fs::create_dir_all)
                        .and_then(|()| fs::copy(copy, path).map(|_| ()))
                }
            }
            Undo::Created(path) => match fs::remove_file(path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            },
        };
        if let Err(err) = done {
            let path = match &step {
                Undo::Renamed { from, .. } => from,
                Undo::Removed { path, .. } => path,
                Undo::Created(path) => path,
            };
            left.push(format!("{}（{err}）", path.display()));
        }
    }
    left
}

/// Remove `path` when it is still there, only when a copy of it (or of the
/// file it opens) was made first.
fn remove_copied(
    path: &Path,
    copies: &[(PathBuf, PathBuf)],
    emptied: &mut BTreeSet<PathBuf>,
    journal: &mut Vec<Undo>,
) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            let copy = copies
                .iter()
                .find(|(kept, _)| kept == path || same_file(path, kept))
                .map(|(_, copy)| copy.clone())
                .ok_or_else(|| {
                    Error::message(format!(
                        "写しを残していないので消しません: {}",
                        path.display()
                    ))
                })?;
            fs::remove_file(path).map_err(|err| Error::io(path, err))?;
            journal.push(Undo::Removed {
                path: path.to_path_buf(),
                copy,
            });
            if let Some(parent) = path.parent() {
                emptied.insert(parent.to_path_buf());
            }
            Ok(())
        }
        Ok(_) => Err(Error::message(format!(
            "ファイルではないので消しません: {}",
            path.display()
        ))),
        Err(_) => Ok(()),
    }
}

/// `(added or changed, deleted)` in `git diff --cached --name-status -z`.
fn staged_counts(text: &str) -> (usize, usize) {
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let (mut changed, mut deleted) = (0, 0);
    while let Some(status) = fields.next() {
        fields.next();
        if status.starts_with('D') {
            deleted += 1;
        } else {
            changed += 1;
        }
    }
    (changed, deleted)
}

fn prefixes(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    (1..=parts.len())
        .map(|end| parts[..end].join("/"))
        .collect()
}

fn member_info(path: &Path) -> MemberInfo {
    match fs::symlink_metadata(path) {
        Ok(meta) => MemberInfo {
            on_disk: meta.is_file(),
            symlink: meta.file_type().is_symlink(),
            size: meta.is_file().then_some(meta.len()),
            modified: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64),
        },
        Err(_) => MemberInfo::default(),
    }
}

/// An earlier spelling (in `members` order) that opens the same file.
fn alias_among(
    root: &Path,
    path: &String,
    members: &[String],
    info: &BTreeMap<String, MemberInfo>,
) -> Option<String> {
    if !info.get(path).is_some_and(|i| i.on_disk) {
        return None;
    }
    let mut sorted: Vec<&String> = members.iter().collect();
    sorted.sort();
    sorted
        .into_iter()
        .take_while(|other| *other != path)
        .find(|other| {
            info.get(*other).is_some_and(|i| i.on_disk)
                && same_file(&root.join(path), &root.join(other.as_str()))
        })
        .cloned()
}

fn form_of(path: &str) -> String {
    let nfc: String = path.nfc().collect();
    let nfd: String = path.nfd().collect();
    if path == nfc {
        "NFC".to_string()
    } else if path == nfd {
        "NFD".to_string()
    } else {
        "混在".to_string()
    }
}

fn kind_of(unit: &Unit) -> String {
    let names: Vec<&String> = unit.assets.iter().chain(unit.metas.iter()).collect();
    let nfc: BTreeSet<String> = names
        .iter()
        .map(|n| {
            n.nfc()
                .collect::<String>()
                .trim_end_matches(".meta")
                .to_string()
        })
        .collect();
    if nfc.len() <= 1 {
        "unicode"
    } else if names.iter().any(|n| form_of(n) != "NFC") {
        "both"
    } else {
        "case"
    }
    .to_string()
}

/// The GUID line of a Unity `.meta`.
fn guid_of(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("guid:")?.trim();
        (value.len() == 32 && value.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| value.to_ascii_lowercase())
    })
}

fn fingerprint_of(plan: &NameRepairPlan) -> String {
    let body = serde_json::json!({
        "head": plan.head,
        "groups": plan.groups,
        "renames": plan.renames,
        "blocking": plan.blocking,
    });
    sha256_bytes(body.to_string().as_bytes())
}

fn copy_to_backup(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
    }
    if to.exists() {
        return Err(Error::message(format!(
            "写しの置き場所に同じ名前があります: {}",
            to.display()
        )));
    }
    fs::copy(from, to).map_err(|err| Error::io(from, err))?;
    Ok(())
}

fn temp_beside(path: &Path, n: usize, what: &str) -> PathBuf {
    let parent = path.parent().unwrap_or(Path::new("."));
    let pid = std::process::id();
    parent.join(format!(".vcc-git-sync-name-repair-{pid}-{n}-{what}.tmp"))
}

/// Rename `tmp` to `target`, never over an existing file.
fn put_in_place(tmp: &Path, target: &Path) -> Result<()> {
    if fs::symlink_metadata(target).is_ok() {
        return Err(Error::message(format!(
            "残す名前の場所にまだファイルがあります（{}）。途中のファイルは {} にあります。",
            target.display(),
            tmp.display()
        )));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
    }
    fs::rename(tmp, target).map_err(|err| Error::io(target, err))
}

/// Remove folders left empty, upwards, never the project root.
fn remove_empty_dirs(root: &Path, dirs: BTreeSet<PathBuf>) {
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    // Deepest first.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        let mut current = dir;
        while current != root && current.starts_with(root) {
            let empty = fs::read_dir(&current)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if !empty || fs::remove_dir(&current).is_err() {
                break;
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_is_read_from_meta() {
        let meta = b"fileFormatVersion: 2\r\nguid: 13c6c2c1bb4f6e54b8f1baa0f9549d19\r\nTextScriptImporter:\n";
        assert_eq!(
            guid_of(meta).as_deref(),
            Some("13c6c2c1bb4f6e54b8f1baa0f9549d19")
        );
        assert_eq!(guid_of(b"guid: nothex"), None);
    }

    #[test]
    fn forms() {
        let nfc = "プ";
        let nfd: String = nfc.nfd().collect();
        assert_eq!(form_of(nfc), "NFC");
        assert_eq!(form_of(&nfd), "NFD");
        assert_eq!(form_of("abc"), "NFC");
    }
}
