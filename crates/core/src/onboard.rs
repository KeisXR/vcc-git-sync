// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Onboarding from the switch (M4, DESIGN §10A.4).
//!
//! - [`prepare`] is the confirmation screen. It does not write to the
//!   project: the file list, LFS split, and ignored paths come from a
//!   throw-away Git directory in the temp folder, and §8.1 runs on that list.
//!   It also asks the server whether the name is free (§10A.4 B).
//! - [`onboard`] is case A after one confirmation: `git init` and templates,
//!   `.vcc-git-sync/project.json`, a private repository through the API, the
//!   first commit, then the locked first push (lock, LFS, `main`, release).
//!   Every step is recorded in `.git/vcc-git-sync/onboard.json`, and a retry
//!   skips what is already done. Nothing is rolled back or deleted.
//! - [`clone_project`] is case C: clone into a folder that does not exist or
//!   is empty, mark it as this app's clone, and restore LFS and VPM through
//!   the engine before it can say "synced".
//! - [`list_server_projects`] is list ② (§10A.3): repositories that carry
//!   `.vcc-git-sync/project.json` and are not on this PC by origin or id.
//!
//! The caller writes the switch (`registry`) after a success. Marked
//! sandboxes and this app's clones are onboarded as before. A real ALCOM
//! folder is onboarded only when the request says so explicitly
//! ([`OnboardRequest::in_place`], "この場所で同期を始める"): then the start
//! adds `.git/`, `.gitignore`, `.gitattributes` and `.vcc-git-sync/project.json`
//! (an existing `.gitignore` / `.gitattributes` keeps its lines and gets a
//! block or lines appended), records the start in
//! `.git/vcc-git-sync/real-project.json`, and changes no other file. Without
//! that, a real folder is only read, to be copied first
//! ([`copy_for_onboarding`]). DESIGN §22, 2026-12-02.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};

use crate::engine::{Engine, EngineOptions, EngineReport};
use crate::error::{Error, Result};
use crate::forgejo::{
    repo_name_ok, same_remote, suggest_repo_name, CreateOutcome, Protection, RootUrlCheck,
    RootUrlStatus, ServerApi, ServerRepo, PROJECT_FILE,
};
use crate::git_ops::{init_repository, install_lfs_local, InitialPushReport, Repo, UnityProbe};
use crate::identity::{default_host, identity_for};
use crate::integrity::{self, IntegrityReport};
use crate::packages::{classify_packages, package_warnings};
use crate::pathsafe::paths_overlap;
use crate::redact::redact;
use crate::sandbox::{
    mark_clone, real_project_record, real_project_record_path, sandbox_mark_path, sync_target,
    write_real_project_record, SandboxCopy, SyncTarget,
};
use crate::templates::{
    add_onboard_ignore, add_onboard_lfs, append_gitattributes_template, append_gitignore_template,
    apply_gitattributes_choices, apply_gitignore_choices, ensure_manifest_eol,
    gitattributes_template, gitignore_preview, install_templates, manifest_eol_missing,
    normalize_choice_path, sync_managed_block, PackageSyncPlan, MANAGED_START,
};
use crate::timefmt::now_rfc3339;
use crate::transport::site_key;

const JOURNAL: &str = "onboard.json";

pub const STATE_STARTED: &str = "started";
pub const STATE_INITIALIZED: &str = "initialized";
pub const STATE_MARKED: &str = "marked";
pub const STATE_REPO: &str = "repo-created";
pub const STATE_COMMITTED: &str = "committed";
pub const STATE_DONE: &str = "done";
pub const STATE_ABANDONED: &str = "abandoned";

/// Folders Unity rebuilds. They are ignored on purpose and listed apart.
const UNITY_REBUILT: &[&str] = &[
    "Library/",
    "Temp/",
    "Logs/",
    "obj/",
    "UserSettings/",
    "MemoryCaptures/",
    "Recordings/",
];

/// `.vcc-git-sync/project.json` (DESIGN §3.3).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectMarker {
    pub v: u32,
    pub project_id: String,
    pub created_by: String,
    pub created_at: String,
}

/// Parse a marker. Only version 1 with a UUID id is accepted. A leading
/// UTF-8 BOM (a hand edit on Windows) is skipped.
pub fn parse_marker(bytes: &[u8]) -> Option<ProjectMarker> {
    let marker: ProjectMarker = serde_json::from_slice(crate::strip_bom_bytes(bytes)).ok()?;
    (marker.v == 1 && uuid::Uuid::parse_str(&marker.project_id).is_ok()).then_some(marker)
}

/// The marker in a folder, if it has a valid one.
pub fn read_marker(project: &Path) -> Option<ProjectMarker> {
    let path = project.join(PROJECT_FILE);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    parse_marker(&fs::read(&path).ok()?)
}

/// The onboarding record in `.git/vcc-git-sync/onboard.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Journal {
    pub v: u32,
    pub state: String,
    pub repo_name: String,
    pub owner: String,
    pub repo_id: Option<i64>,
    pub remote: Option<String>,
    pub project_id: Option<String>,
    /// What this onboarding created, so a failure can show it.
    pub created: Vec<String>,
    /// True while the first push may still hold the lock.
    pub lock_held: bool,
    pub started_at: String,
    pub updated_at: String,
    pub last_error: Option<String>,
    /// Sync was started in place in a real project (not a sandbox copy).
    #[serde(default)]
    pub in_place: bool,
    /// Files that existed before and got lines appended (`.gitignore`,
    /// `.gitattributes`). Their own lines were not changed.
    #[serde(default)]
    pub modified: Vec<String>,
}

impl Journal {
    /// Not finished: a retry or an explicit stop is still possible.
    pub fn pending(&self) -> bool {
        self.state != STATE_DONE
    }

    /// What is left in the folder and on the server, in plain words.
    pub fn leftovers(&self) -> Vec<String> {
        let mut out: Vec<String> =
            self.created
                .iter()
                .map(|item| match item.as_str() {
                    ".git" => ".git（git init で作成。同期の作業記録 .git/vcc-git-sync/ を含む）"
                        .to_string(),
                    other => other.to_string(),
                })
                .collect();
        for item in &self.modified {
            out.push(match item.as_str() {
                ".gitignore" => format!(
                    ".gitignore（前からあったファイル。末尾に足した「{MANAGED_START}」から「# <<< vcc-git-sync managed <<<」までと、「# >>> vcc-git-sync onboard: …」で始まるブロックを消せば元の内容です）"
                ),
                ".gitattributes" => ".gitattributes（前からあったファイル。末尾に足した /Packages/…json text eol=lf の行と、「# >>> vcc-git-sync onboard: …」で始まるブロックを消せば元の内容です）".to_string(),
                other => other.to_string(),
            });
        }
        if let Some(remote) = &self.remote {
            out.push(format!(
                "サーバーのリポジトリ {remote}（空、または初回送信の途中）"
            ));
        }
        out
    }
}

fn journal_path(project: &Path) -> PathBuf {
    project.join(".git").join("vcc-git-sync").join(JOURNAL)
}

/// The onboarding record, if this folder has one.
pub fn read_journal(project: &Path) -> Option<Journal> {
    let text = fs::read(journal_path(project)).ok()?;
    serde_json::from_slice(&text).ok()
}

fn write_journal(project: &Path, journal: &mut Journal) -> Result<()> {
    journal.v = 1;
    journal
        .created
        .retain(|item| fs::symlink_metadata(project.join(item)).is_ok());
    journal.updated_at = now_rfc3339();
    let path = journal_path(project);
    if let Some(dir) = path.parent() {
        crate::pathsafe::create_real_dir(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(journal)?;
    crate::pathsafe::replace_file(&path, &bytes)
}

/// One ignored path for the confirmation screen.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IgnoredEntry {
    pub path: String,
    /// `unity` (rebuilt by Unity), `packages` (restored by vrc-get), or `other`.
    pub kind: String,
}

/// What the user chose on the confirmation screen to fix a stop before the
/// import: extra paths for LFS or to leave out, and whether to append the
/// standard template rules to an existing `.gitignore` / `.gitattributes`.
///
/// The plan only previews them (nothing is written to the project); the
/// import writes them into the project's `.gitignore` / `.gitattributes`
/// (appended in marked blocks, existing lines kept) before the first commit.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OnboardChoices {
    pub extra_lfs: Vec<String>,
    pub extra_ignore: Vec<String>,
    pub append_gitignore_template: bool,
    pub append_gitattributes_template: bool,
}

impl OnboardChoices {
    /// Checked and normalized paths (see
    /// [`crate::templates::normalize_choice_path`]), duplicates dropped.
    /// An invalid path fails the whole request with a plain message.
    pub fn normalized(&self) -> Result<OnboardChoices> {
        let clean = |paths: &[String]| -> Result<Vec<String>> {
            let mut out: Vec<String> = Vec::new();
            for raw in paths {
                let path = normalize_choice_path(raw)?;
                if !out.contains(&path) {
                    out.push(path);
                }
            }
            Ok(out)
        };
        Ok(OnboardChoices {
            extra_lfs: clean(&self.extra_lfs)?,
            extra_ignore: clean(&self.extra_ignore)?,
            append_gitignore_template: self.append_gitignore_template,
            append_gitattributes_template: self.append_gitattributes_template,
        })
    }

    fn touches_ignore(&self) -> bool {
        self.append_gitignore_template || !self.extra_ignore.is_empty()
    }

    fn touches_attributes(&self) -> bool {
        self.append_gitattributes_template || !self.extra_lfs.is_empty()
    }
}

/// One button on an [`OnboardIssue`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OnboardAction {
    /// One of:
    /// "add-lfs", "add-ignore", "append-gitignore-template",
    /// "append-gitattributes-template", "open-in-folder", "switch-to-copy",
    /// "use-alternative-name", "clone-instead", "recheck", "open-registration"
    pub kind: String,
    pub label: String,
    pub target: Option<String>,
    pub note: Option<String>,
}

/// One stop or warning on the confirmation screen, with how to fix it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OnboardIssue {
    pub id: String,
    /// "block" or "warn"
    pub severity: String,
    pub code: String,
    pub title: String,
    pub detail: String,
    pub guidance: String,
    pub path: Option<String>,
    pub size_bytes: Option<u64>,
    pub actions: Vec<OnboardAction>,
}

fn action(
    kind: &str,
    label: impl Into<String>,
    target: Option<String>,
    note: Option<&str>,
) -> OnboardAction {
    OnboardAction {
        kind: kind.to_string(),
        label: label.into(),
        target,
        note: note.map(str::to_string),
    }
}

fn recheck_action() -> OnboardAction {
    action("recheck", "もう一度確認", None, None)
}

fn open_action(target: &str) -> OnboardAction {
    action(
        "open-in-folder",
        "フォルダで表示",
        Some(target.to_string()),
        None,
    )
}

fn registration_action() -> OnboardAction {
    action("open-registration", "サーバー登録の設定へ", None, None)
}

const IGNORE_NOTE: &str =
    "このPCには残りますが、サーバーとほかの PC には届きません（Assets の中なら .meta も一緒に除外します）";
const LFS_NOTE: &str = "保存のたびにサーバー容量がファイルサイズ分増えます";

/// "送らない" for `rel`, when the path may be ignored at all.
fn ignore_action(rel: &str, label: impl Into<String>) -> Option<OnboardAction> {
    let path = normalize_choice_path(rel).ok()?;
    Some(action("add-ignore", label, Some(path), Some(IGNORE_NOTE)))
}

/// The folder offered for "「folder」ごと送らない" for a file: the top
/// folder outside `Assets/`, or the file's own folder deeper in `Assets/`.
/// `Assets/`, `Packages/` and `ProjectSettings/` as a whole are never offered.
fn ignore_folder_for(rel: &str) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() < 2 {
        return None;
    }
    let folder = if parts[0].eq_ignore_ascii_case("Assets") {
        if parts.len() < 3 {
            return None;
        }
        format!("{}/", parts[..parts.len() - 1].join("/"))
    } else {
        format!("{}/", parts[0])
    };
    normalize_choice_path(&folder).ok()
}

#[derive(Default)]
struct Issues(Vec<OnboardIssue>);

impl Issues {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        severity: &str,
        code: &str,
        title: impl Into<String>,
        detail: impl Into<String>,
        guidance: impl Into<String>,
        path: Option<String>,
        size_bytes: Option<u64>,
        actions: Vec<OnboardAction>,
    ) {
        let base = match &path {
            Some(path) => format!("{code}:{path}"),
            None => code.to_string(),
        };
        let mut id = base.clone();
        let mut n = 2;
        while self.0.iter().any(|item| item.id == id) {
            id = format!("{base}#{n}");
            n += 1;
        }
        self.0.push(OnboardIssue {
            id,
            severity: severity.to_string(),
            code: code.to_string(),
            title: title.into(),
            detail: detail.into(),
            guidance: guidance.into(),
            path,
            size_bytes,
            actions,
        });
    }
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// The issue for one §8.1 finding. `real` makes a large file a stop.
fn finding_issue(issues: &mut Issues, project: &Path, item: &integrity::Finding, real: bool) {
    let rel = item.path.as_str();
    let path = Some(item.path.clone());
    let detail = item.detail.clone();
    let severity = item.severity.as_str();
    match item.code.as_str() {
        "large-file" => {
            let size = fs::symlink_metadata(project.join(rel))
                .ok()
                .map(|meta| meta.len());
            let mut actions = Vec::new();
            if let Ok(target) = normalize_choice_path(rel) {
                actions.push(action(
                    "add-lfs",
                    "このファイルを LFS に入れる",
                    Some(target),
                    Some(LFS_NOTE),
                ));
            }
            actions.extend(ignore_action(rel, "このファイルを送らない（除外）"));
            if let Some(folder) = ignore_folder_for(rel) {
                actions.extend(ignore_action(
                    &folder,
                    format!("「{folder}」ごと送らない"),
                ));
            }
            actions.push(open_action(rel));
            let (severity, guidance) = if real {
                ("block", "LFS に入らない大きなファイルは、一度送るとサーバーの履歴から消せません。「LFS に入れる」か「送らない（除外）」を選んでから、もう一度確認してください。選んだ指定は、取り込みのときに .gitattributes / .gitignore の末尾に足します（いまの行はそのまま残します）。")
            } else {
                ("warn", "このままでも取り込めますが、LFS に入れるか、送らない（除外）ことをおすすめします。選んだ指定は、取り込みのときに .gitattributes / .gitignore の末尾に足します。")
            };
            issues.push(
                severity,
                "large-file",
                format!(
                    "大きなファイルが LFS の対象外です（{}）",
                    size.map(mib).unwrap_or_else(|| "サイズ不明".to_string())
                ),
                format!("{rel}: {detail}"),
                guidance,
                path,
                size,
                actions,
            );
        }
        "symlink" => {
            let mut actions = Vec::new();
            actions.extend(ignore_action(rel, "このリンクを送らない（除外）"));
            actions.push(open_action(rel));
            actions.push(recheck_action());
            issues.push(
                severity,
                "symlink",
                "シンボリックリンクがあります",
                format!("{rel}: {detail}"),
                "シンボリックリンクは同期できません。リンクを消して中身を実際のファイルとして置くか、「送らない（除外）」を選んでください。",
                path,
                None,
                actions,
            );
        }
        "missing-meta" => issues.push(
            severity,
            "missing-meta",
            ".meta ファイルがありません",
            format!("{rel}: {detail}"),
            "Unity でこのプロジェクトを開いて閉じると .meta が自動で作られます。そのあと「もう一度確認」を押してください。",
            path,
            None,
            vec![open_action(rel), recheck_action()],
        ),
        "orphan-meta" => issues.push(
            severity,
            "orphan-meta",
            "対応するファイルの無い .meta があります",
            format!("{rel}: {detail}"),
            "このままでも取り込めます。いらない .meta なら、Unity でプロジェクトを開くと整理されます。",
            path,
            None,
            vec![open_action(rel)],
        ),
        "force-text" => issues.push(
            severity,
            "force-text",
            "アセットの保存形式が Force Text ではありません",
            detail,
            "Unity で Edit → Project Settings → Editor を開き、Asset Serialization の Mode を「Force Text」にして保存してから、もう一度確認してください（このアプリは ProjectSettings のファイルを書き換えません）。",
            path,
            None,
            vec![recheck_action()],
        ),
        "visible-meta" => issues.push(
            severity,
            "visible-meta",
            ".meta ファイルが表示（Visible Meta Files）になっていません",
            detail,
            "Unity で Edit → Project Settings → Version Control を開き、Mode を「Visible Meta Files」にして保存してから、もう一度確認してください（このアプリは ProjectSettings のファイルを書き換えません）。",
            path,
            None,
            vec![recheck_action()],
        ),
        "not-unity" => issues.push(
            severity,
            "not-unity",
            "Unity のプロジェクトではありません",
            detail,
            "Assets・ProjectSettings フォルダと ProjectSettings/ProjectVersion.txt のある、Unity のプロジェクトのフォルダを選んでください。Unity で一度開くと作られます。",
            path,
            None,
            vec![recheck_action()],
        ),
        "reserved-name" => {
            let mut actions = vec![open_action(rel)];
            actions.extend(ignore_action(rel, "このファイルを送らない（除外）"));
            actions.push(recheck_action());
            issues.push(
                severity,
                "reserved-name",
                "Windows で使えない名前があります",
                format!("{rel}: {detail}"),
                "ほかの PC（Windows）で取り出せなくなるので、名前を変えてください（CON・AUX などの名前、<>:\"|?* の文字、末尾のピリオドや空白は使えません）。Unity の中で変えると .meta も一緒に変わります。",
                path,
                None,
                actions,
            );
        }
        code @ ("case-collision" | "unicode-collision") => {
            let first = rel.split(" | ").next().unwrap_or(rel).to_string();
            issues.push(
                severity,
                code,
                if code == "case-collision" {
                    "大文字・小文字だけが違う名前があります"
                } else {
                    "見た目が同じ（正規化すると同じ）名前があります"
                },
                format!("{rel}: {detail}"),
                "Windows や macOS では同じ名前として扱われ、片方が消えたように見えます。どちらかの名前を変えるか、片方にまとめてから、もう一度確認してください。",
                path,
                None,
                vec![open_action(&first), recheck_action()],
            );
        }
        "nfd-name" => issues.push(
            severity,
            "nfd-name",
            "macOS 形式（NFD）の名前があります",
            format!("{rel}: {detail}"),
            "このままでも取り込めます。ほかの PC で別の名前に見えることがあるので、気になる場合は名前を付け直してください。",
            path,
            None,
            vec![open_action(rel)],
        ),
        "long-path" => issues.push(
            severity,
            "long-path",
            "パスがとても長いファイルがあります",
            format!("{rel}: {detail}"),
            "このままでも取り込めますが、Windows ではパスが長すぎて取り出せないことがあります。フォルダや名前を短くすると安全です。",
            path,
            None,
            vec![open_action(rel)],
        ),
        other => issues.push(
            severity,
            other,
            "取り込み前の検査で見つかった点",
            format!("{rel}: {detail}"),
            item.user_message(),
            path,
            None,
            vec![recheck_action()],
        ),
    }
}

/// Package notes as warnings with plain guidance.
fn package_issues(issues: &mut Issues, report: &crate::packages::PackageReport) {
    let warnings = package_warnings(report);
    let mut rest: Vec<&String> = warnings.iter().collect();
    for entry in &report.packages {
        let Some(warning) = &entry.warning else {
            continue;
        };
        let text = format!("{}: {warning}", entry.name);
        rest.retain(|item| **item != text);
        let (code, title, guidance) = if entry.class == "local" {
            (
                "handmade-package",
                format!("手作りのパッケージ「{}」は中身ごと送ります", entry.name),
                "vpm-manifest.json に無いパッケージなので、vrc-get では戻せません。中身ごと同期します。このままで取り込めます。",
            )
        } else {
            (
                "package-note",
                format!("パッケージ「{}」は中身ごと送ります", entry.name),
                "vpm-manifest.json の版と中身が一致しないので、中身ごと同期します。このままで取り込めます。",
            )
        };
        issues.push(
            "warn",
            code,
            title,
            text.clone(),
            guidance,
            Some(format!("Packages/{}/", entry.name)),
            None,
            Vec::new(),
        );
    }
    for dep in &report.file_dependencies {
        let text =
            format!("{dep}: manifest.json の file: 参照はプロジェクトの外を指すため同期できません");
        rest.retain(|item| **item != text);
        issues.push(
            "warn",
            "external-package-ref",
            format!("プロジェクトの外を指すパッケージ「{dep}」があります"),
            text.clone(),
            "file: で参照しているパッケージは送りません。ほかの PC では同じ場所に同じパッケージを置くか、Packages フォルダの中に入れてから取り込んでください。",
            Some("Packages/manifest.json".to_string()),
            None,
            vec![open_action("Packages/manifest.json")],
        );
    }
    for note in rest {
        issues.push(
            "warn",
            "package-note",
            "パッケージについてのお知らせ",
            note.clone(),
            "このままで取り込めます。",
            None,
            None,
            Vec::new(),
        );
    }
}

/// The confirmation screen for case A. Computed without writing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OnboardPlan {
    pub path: String,
    pub folder_name: String,
    pub repo_name: String,
    pub repo_name_ok: bool,
    pub owner: String,
    pub server_ok: bool,
    /// A previous attempt left a record; this run continues it.
    pub retry: bool,
    pub existing_git: bool,
    /// A repository with this name exists and is not this project's.
    pub name_taken: Option<ServerRepo>,
    pub alternative_name: Option<String>,
    pub integrity: IntegrityReport,
    /// Reasons the import cannot run now, in plain words.
    pub stop_reasons: Vec<String>,
    pub can_run: bool,
    pub files: u64,
    pub bytes: u64,
    pub lfs_files: u64,
    pub lfs_bytes: u64,
    pub ignored: Vec<IgnoredEntry>,
    pub warnings: Vec<String>,
    pub unity_version: Option<String>,
    pub leftovers: Vec<String>,
    /// The folder is a real project (not a sandbox copy) and the import runs
    /// in it: asked for now, or started there before.
    pub in_place: bool,
    /// What the import writes into the folder, in plain words. Nothing else
    /// in the folder is deleted, moved, or rewritten.
    pub writes: Vec<String>,
    /// Whether the server's configured `ROOT_URL` matches the URL this PC uses.
    pub root_url_status: RootUrlStatus,
    /// The server's configured `ROOT_URL`, when the server reported it.
    pub server_root_url: Option<String>,
    /// Every stop and warning above, structured, with how to fix it and the
    /// actions the screen can offer. `stop_reasons`, `warnings` and
    /// `integrity` stay for older callers.
    pub issues: Vec<OnboardIssue>,
}

/// Work out the confirmation screen. Writes nothing to `project`.
pub fn prepare(
    project: &Path,
    repo_name: Option<&str>,
    api: &dyn ServerApi,
) -> Result<OnboardPlan> {
    prepare_with(project, repo_name, api, None)
}

/// [`prepare`] that also asks a Unity process probe (V11, I-3), so a Unity
/// that has not written `Temp/UnityLockfile` yet still stops the import.
pub fn prepare_with(
    project: &Path,
    repo_name: Option<&str>,
    api: &dyn ServerApi,
    unity: Option<&UnityProbe>,
) -> Result<OnboardPlan> {
    prepare_for(project, repo_name, api, unity, false)
}

/// Folders that Unity rebuilds and that must never be in the first commit.
const NEVER_SENT: &[&str] = &["library", "temp", "logs", "obj", "usersettings"];

/// [`prepare_with`] for "この場所で同期を始める" when `in_place` is true: the
/// folder is a real project with no sandbox mark. On top of the usual
/// checks, it must not be a Git repository yet (the start creates `.git`
/// itself and never adopts a repository it did not make), must have
/// `Assets/`, and a file over the large-file limit that would not go to LFS
/// stops it (it could never be removed from the server's history). A folder
/// where sync was already started in place gets the same checks on a retry.
pub fn prepare_for(
    project: &Path,
    repo_name: Option<&str>,
    api: &dyn ServerApi,
    unity: Option<&UnityProbe>,
    in_place: bool,
) -> Result<OnboardPlan> {
    prepare_with_choices(
        project,
        repo_name,
        api,
        unity,
        in_place,
        &OnboardChoices::default(),
    )
}

/// [`prepare_for`] with the fixes the user picked on the screen
/// ([`OnboardChoices`]). The choices are only previewed: the file list, the
/// LFS split and the checks are worked out as if they were already in the
/// project's `.gitignore` / `.gitattributes`, and nothing is written to
/// `project`. An invalid path in `choices` fails with a plain message.
pub fn prepare_with_choices(
    project: &Path,
    repo_name: Option<&str>,
    api: &dyn ServerApi,
    unity: Option<&UnityProbe>,
    in_place: bool,
    choices: &OnboardChoices,
) -> Result<OnboardPlan> {
    let choices = choices.normalized()?;
    let mut issues = Issues::default();
    let meta = fs::symlink_metadata(project).map_err(|e| Error::io(project, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::message("フォルダではないので取り込めません"));
    }
    let folder_name = project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let journal = read_journal(project).filter(Journal::pending);
    let mut stop_reasons = Vec::new();
    // Read only: a sandbox mark wins, and only an unmarked folder's record
    // is read (no hook healing here, the plan writes nothing).
    let marked = sandbox_mark_path(project).is_ok_and(|mark| fs::symlink_metadata(mark).is_ok());
    let record = if marked {
        Ok(None)
    } else {
        real_project_record(project)
    };
    let started_here = matches!(record, Ok(Some(_)));
    let fresh_in_place = in_place && !marked && matches!(record, Ok(None));
    let real = fresh_in_place || started_here;
    if in_place {
        if let Err(err) = &record {
            let reason = format!("同期の対象として確かめられません: {err}");
            issues.push(
                "block",
                "target-check",
                "同期の対象か確かめられません",
                reason.clone(),
                "フォルダが読めるか（ほかのアプリが使っていないか、権限があるか）を確かめてから、もう一度確認してください。",
                None,
                None,
                vec![recheck_action()],
            );
            stop_reasons.push(reason);
        }
    }
    if busy(project, unity) {
        let reason =
            "Unity が開いているか、Git の操作が途中です。閉じてからもう一度試してください。"
                .to_string();
        issues.push(
            "block",
            "busy",
            "Unity が開いているか、Git の操作が途中です",
            reason.clone(),
            "このプロジェクトを開いている Unity を閉じてください。Git の操作が途中なら、終わらせてから「もう一度確認」を押してください。",
            None,
            None,
            vec![recheck_action()],
        );
        stop_reasons.push(reason);
    }
    let existing_git = fs::symlink_metadata(project.join(".git")).is_ok();
    if fresh_in_place {
        if existing_git {
            let reason = match git_origin(project) {
                Some(origin) => format!(
                    "このフォルダはすでに別のリモート（origin: {}）を向いた Git リポジトリです。この場所では同期を始めません（何も書いていません）。",
                    redact(&origin)
                ),
                None => "このフォルダはすでに Git リポジトリ（.git）です。このアプリが作っていない Git リポジトリは引き継がないので、この場所では同期を始めません（何も書いていません）。「コピーを作って取り込む」は使えます。".to_string(),
            };
            issues.push(
                "block",
                "existing-git",
                "すでに Git リポジトリです",
                reason.clone(),
                "このアプリが作っていない .git は引き継ぎません。元のフォルダには手を付けずに、コピーを作ってそちらで同期を始められます。",
                Some(".git".to_string()),
                None,
                vec![action(
                    "switch-to-copy",
                    "「コピーを作って取り込む」に切り替える",
                    None,
                    None,
                )],
            );
            stop_reasons.push(reason);
        }
        if !project.join("Assets").is_dir() {
            let reason =
                "Assets フォルダがありません。Unity のプロジェクトの形ではないので始めません。"
                    .to_string();
            issues.push(
                "block",
                "not-unity",
                "Assets フォルダがありません",
                reason.clone(),
                "Unity のプロジェクトのフォルダ（Assets と ProjectSettings があるフォルダ）を選んでください。",
                Some("Assets".to_string()),
                None,
                vec![recheck_action()],
            );
            stop_reasons.push(reason);
        }
    } else if existing_git {
        if let Some(reason) = git_shape_problem(project, journal.as_ref()) {
            issues.push(
                "block",
                "git-shape",
                "いまの Git リポジトリの形では取り込めません",
                reason.clone(),
                "ブランチを main にする、または origin を外すなど、上の説明どおりに直してから「もう一度確認」を押してください。",
                Some(".git".to_string()),
                None,
                vec![recheck_action()],
            );
            stop_reasons.push(reason);
        }
    }
    let requested = repo_name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    // Once the server repository exists, `origin` points at it: the name is
    // fixed, or a retry would create a second repository and then fail on
    // the origin it cannot change.
    let fixed = journal
        .as_ref()
        .filter(|j| j.repo_id.is_some() || j.remote.is_some())
        .map(|j| j.repo_name.clone())
        .filter(|name| !name.is_empty());
    if let (Some(fixed), Some(asked)) = (&fixed, &requested) {
        if asked != fixed {
            let reason = format!(
                "前回の取り込みでサーバーにリポジトリ「{fixed}」を作ってあるので、名前は変えられません。この名前のまま続けてください。"
            );
            issues.push(
                "block",
                "repo-name-fixed",
                "リポジトリ名は変えられません",
                reason.clone(),
                format!("名前を「{fixed}」に戻して続けてください。"),
                None,
                None,
                vec![recheck_action()],
            );
            stop_reasons.push(reason);
        }
    }
    let repo_name = fixed
        .or(requested)
        .or_else(|| journal.as_ref().map(|j| j.repo_name.clone()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| suggest_repo_name(&folder_name));
    let name_valid = repo_name_ok(&repo_name);
    if !name_valid {
        let reason = format!(
            "リポジトリ名「{repo_name}」は使えません。英数字と - _ . だけにしてください（先頭の . と末尾の .git は不可）。"
        );
        issues.push(
            "block",
            "repo-name-invalid",
            "このリポジトリ名は使えません",
            reason.clone(),
            "英数字と - _ . だけの名前にしてください（先頭の . と末尾の .git は使えません）。",
            None,
            None,
            vec![recheck_action()],
        );
        stop_reasons.push(reason);
    }

    let mut owner = String::new();
    let mut server_ok = false;
    let mut name_taken = None;
    let mut alternative_name = None;
    let mut root_url = RootUrlCheck::unknown();
    match api.login() {
        Ok(login) => {
            owner = login;
            server_ok = true;
            root_url = api.root_url_check();
            let created = journal.as_ref().and_then(|j| j.repo_id).is_some();
            if api.cannot_create() && !created {
                let reason = "トークンにリポジトリを作る権限がありません。「repository: 読み書き（write:repository）」に加えて「user: 読み書き（write:user）」を付けたトークンを登録し直してください。"
                    .to_string();
                issues.push(
                    "block",
                    "token-scope",
                    "トークンにリポジトリを作る権限がありません",
                    reason.clone(),
                    "サーバーの画面でトークンを作り直し、「repository: 読み書き」と「user: 読み書き」の両方を付けてから、サーバー登録の設定で登録し直してください。",
                    None,
                    None,
                    vec![registration_action(), recheck_action()],
                );
                stop_reasons.push(reason);
            }
            if name_valid {
                match api.get_repo(&owner, &repo_name) {
                    Ok(Some(repo)) if journal.as_ref().and_then(|j| j.repo_id) == Some(repo.id) => {
                    }
                    Ok(Some(repo)) => {
                        alternative_name = free_name(api, &owner, &repo_name);
                        let mut actions = Vec::new();
                        if let Some(alt) = &alternative_name {
                            actions.push(action(
                                "use-alternative-name",
                                format!("「{alt}」という名前で登録する"),
                                Some(alt.clone()),
                                None,
                            ));
                        }
                        actions.push(action(
                            "clone-instead",
                            "サーバー側を別のフォルダに clone する",
                            None,
                            None,
                        ));
                        issues.push(
                            "block",
                            "name-taken",
                            format!("サーバーに同じ名前のリポジトリ「{}」があります", repo.name),
                            format!(
                                "サーバーのリポジトリ「{}」はこのプロジェクトのものではありません。どちらも変更していません。",
                                repo.name
                            ),
                            "別の名前で登録するか、サーバーにあるほうを別のフォルダに clone してください。",
                            None,
                            None,
                            actions,
                        );
                        name_taken = Some(repo);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        server_ok = false;
                        let reason = format!("サーバーに確認できません: {err}");
                        server_issue(&mut issues, &reason);
                        stop_reasons.push(reason);
                    }
                }
            }
        }
        Err(err) => {
            let reason = format!("サーバーに確認できません: {err}");
            server_issue(&mut issues, &reason);
            stop_reasons.push(reason);
        }
    }

    let scan = scan(project, &choices)?;
    let lfs_set: HashSet<&str> = scan.lfs.iter().map(String::as_str).collect();
    let is_lfs = |rel: &str| lfs_set.contains(rel);
    let names: Vec<String> = scan.files.iter().map(|(rel, _)| rel.clone()).collect();
    let integrity = integrity::inspect_intake(
        project,
        &names,
        &is_lfs,
        integrity::default_large_file_bytes(),
    );
    let mut warnings: Vec<String> = integrity
        .findings
        .iter()
        .filter(|item| item.severity != "block")
        .filter(|item| !(item.code == "gitattributes"))
        .filter(|item| !(real && item.code == "large-file"))
        .map(|item| format!("{}: {}（{}）", item.code, item.path, item.detail))
        .collect();
    for item in integrity
        .findings
        .iter()
        .filter(|item| item.code != "gitattributes")
    {
        finding_issue(&mut issues, project, item, real);
    }
    if real {
        for item in integrity
            .findings
            .iter()
            .filter(|item| item.code == "large-file")
        {
            stop_reasons.push(format!(
                "{}: LFS に入らない大きなファイルです（{}）。本物のプロジェクトでは、サーバーの履歴から消せないので送りません。.gitattributes に LFS の指定を足してから、もう一度確認してください。",
                item.path, item.detail
            ));
        }
    }
    if let Ok(report) = classify_packages(project) {
        warnings.extend(package_warnings(&report));
        package_issues(&mut issues, &report);
    }
    for nested in &scan.nested {
        let reason =
            format!("{nested} は別の Git リポジトリです。入れ子のリポジトリは同期できません。");
        let mut actions = Vec::new();
        actions.extend(ignore_action(nested, format!("「{nested}」ごと送らない")));
        actions.push(open_action(nested.trim_end_matches('/')));
        actions.push(recheck_action());
        issues.push(
            "block",
            "nested-git",
            "フォルダの中に別の Git リポジトリがあります",
            reason.clone(),
            "入れ子の Git リポジトリは同期できません。そのフォルダを「送らない（除外）」にするか、プロジェクトの外に移すか、中の .git を片付けてから、もう一度確認してください。",
            Some(nested.clone()),
            None,
            actions,
        );
        stop_reasons.push(reason);
    }
    let leaked: std::collections::BTreeSet<String> = scan
        .files
        .iter()
        .filter_map(|(rel, _)| rel.split('/').next().map(str::to_string))
        .filter(|top| NEVER_SENT.contains(&top.to_ascii_lowercase().as_str()))
        .collect();
    for top in leaked {
        let reason = format!(
            "{top}/ が送るファイルに入っています（Unity が作り直すフォルダなので同期しません）。前からある .gitignore に /{top}/ を足してから、もう一度確認してください。"
        );
        issues.push(
            "block",
            "never-sent-leaked",
            format!("Unity が作り直すフォルダ {top}/ が送る対象に入っています"),
            reason.clone(),
            "前からある .gitignore に、Library・Temp・Logs などを送らない標準の行がありません。標準の除外設定を末尾に足すと直ります（いまの行はそのまま残します）。",
            Some(format!("{top}/")),
            None,
            vec![
                action(
                    "append-gitignore-template",
                    "標準の除外設定（.gitignore 雛形）を末尾に足す",
                    None,
                    Some("いまの .gitignore の行は消さずに、足りない行だけを末尾に足します"),
                ),
                open_action(".gitignore"),
            ],
        );
        stop_reasons.push(reason);
    }
    if real
        && !choices.touches_attributes()
        && fs::read_to_string(project.join(".gitattributes"))
            .is_ok_and(|text| !text.contains("filter=lfs"))
    {
        let reason = "前からある .gitattributes に LFS の指定（filter=lfs）が1つもありません。このままでは画像や音声が LFS に入らず、サーバーの履歴から消せなくなるので始めません。.gitattributes に LFS の行を足すか、ファイルを別の場所に移してから、もう一度確認してください。"
            .to_string();
        issues.push(
            "block",
            "no-lfs-rules",
            "前からある .gitattributes に LFS の指定がありません",
            reason.clone(),
            "標準の LFS 設定（画像・音声・FBX などを LFS に送る行）を末尾に足すと直ります。いまの行はそのまま残します。",
            Some(".gitattributes".to_string()),
            None,
            vec![
                action(
                    "append-gitattributes-template",
                    "標準の LFS 設定（.gitattributes 雛形）を末尾に足す",
                    None,
                    Some("いまの .gitattributes の行は消さずに、足りない LFS の行だけを末尾に足します"),
                ),
                open_action(".gitattributes"),
            ],
        );
        stop_reasons.push(reason);
    }
    let mut files = 0;
    let mut bytes = 0;
    let mut lfs_files = 0;
    let mut lfs_bytes = 0;
    for (rel, size) in &scan.files {
        files += 1;
        bytes += size;
        if lfs_set.contains(rel.as_str()) {
            lfs_files += 1;
            lfs_bytes += size;
        }
    }
    if let Some(msg) = root_url.mismatch_message() {
        let severity = if lfs_files > 0 { "block" } else { "warn" };
        issues.push(
            severity,
            "root-url-mismatch",
            "サーバーのアドレスの設定（ROOT_URL）がこの PC の接続先と違います",
            msg.clone(),
            "サーバーの server/.env の FORGEJO_ROOT_URL を、この PC がつないでいるアドレスにして docker compose up -d し直してから、もう一度確認してください。",
            None,
            None,
            vec![registration_action(), recheck_action()],
        );
        if lfs_files > 0 {
            stop_reasons.push(msg);
        } else {
            warnings.push(msg);
        }
    }
    let blocking = integrity.blocking;
    let can_run = !blocking && stop_reasons.is_empty() && name_taken.is_none() && server_ok;
    Ok(OnboardPlan {
        path: project.display().to_string(),
        folder_name,
        repo_name,
        repo_name_ok: name_valid,
        owner,
        server_ok,
        retry: journal.is_some(),
        existing_git,
        name_taken,
        alternative_name,
        integrity,
        stop_reasons,
        can_run,
        files,
        bytes,
        lfs_files,
        lfs_bytes,
        ignored: scan.ignored,
        warnings,
        unity_version: unity_version(project),
        leftovers: journal.map(|j| j.leftovers()).unwrap_or_default(),
        in_place: real,
        writes: planned_writes(project, real, &choices),
        root_url_status: root_url.status,
        server_root_url: root_url.server_root_url,
        issues: issues.0,
    })
}

fn server_issue(issues: &mut Issues, reason: &str) {
    issues.push(
        "block",
        "server-error",
        "サーバーに確認できません",
        reason.to_string(),
        "サーバーが動いているか、アドレスとトークンが正しいかを確かめてください。サーバー登録の設定で登録し直すと直ることがあります。",
        None,
        None,
        vec![registration_action(), recheck_action()],
    );
}

/// Whether the choices add lines to the project's `.gitignore` (the
/// template counts as its text when the file is absent).
fn choices_change_ignore(project: &Path, choices: &OnboardChoices) -> bool {
    if !choices.touches_ignore() {
        return false;
    }
    let text = fs::read_to_string(project.join(".gitignore"))
        .unwrap_or_else(|_| gitignore_preview(&empty_package_plan()));
    apply_gitignore_choices(
        &text,
        choices.append_gitignore_template,
        &choices.extra_ignore,
    )
    .is_some()
}

/// [`choices_change_ignore`] for `.gitattributes`.
fn choices_change_attributes(project: &Path, choices: &OnboardChoices) -> bool {
    if !choices.touches_attributes() {
        return false;
    }
    let text = fs::read_to_string(project.join(".gitattributes"))
        .unwrap_or_else(|_| gitattributes_template().to_string());
    apply_gitattributes_choices(
        &text,
        choices.append_gitattributes_template,
        &choices.extra_lfs,
    )
    .is_some()
}

fn empty_package_plan() -> PackageSyncPlan {
    PackageSyncPlan {
        track_contents: false,
        track_dirs: Vec::new(),
    }
}

/// Plain words for what the choices add, for [`planned_writes`].
fn choice_words(template: bool, template_words: &str, extra: usize, extra_words: &str) -> String {
    let mut parts = Vec::new();
    if template {
        parts.push(template_words.to_string());
    }
    if extra > 0 {
        parts.push(format!("{extra_words} {extra} 件"));
    }
    parts.join("と")
}

/// What an import writes into `project`, for the confirmation screen and
/// the CLI. It follows [`run_steps`]: nothing else is written there.
fn planned_writes(project: &Path, real: bool, choices: &OnboardChoices) -> Vec<String> {
    let mut out = Vec::new();
    if fs::symlink_metadata(project.join(".git")).is_ok() {
        out.push(".git/（すでにあります。そのまま使います）".to_string());
    } else if real {
        out.push(
            ".git/（新しく作ります。Git の履歴、同期の作業記録 .git/vcc-git-sync/、この場所で同期を始めた記録 .git/vcc-git-sync/real-project.json）"
                .to_string(),
        );
    } else {
        out.push(
            ".git/（新しく作ります。Git の履歴と、同期の作業記録 .git/vcc-git-sync/）".to_string(),
        );
    }
    let ignore = project.join(".gitignore");
    let ignore_extra = if choices_change_ignore(project, choices) {
        format!(
            "。さらに、選んだ{}を末尾の専用ブロック（# >>> vcc-git-sync onboard: … >>>）に足します",
            choice_words(
                choices.append_gitignore_template,
                "標準の除外設定（雛形の足りない行）",
                choices.extra_ignore.len(),
                "送らない指定",
            )
        )
    } else {
        String::new()
    };
    if !ignore.is_file() {
        out.push(format!(
            ".gitignore（新しく作ります。Library・Temp・Logs・obj・UserSettings と、vrc-get で戻せる Packages を送らない雛形{ignore_extra}）"
        ));
    } else if fs::read_to_string(&ignore).is_ok_and(|text| text.contains(MANAGED_START)) {
        out.push(format!(
            ".gitignore（すでにあります。末尾の vcc-git-sync の管理ブロックだけを書き直します{ignore_extra}。ほかの行は変えません）"
        ));
    } else {
        out.push(format!(
            ".gitignore（すでにあります。いまの行はそのまま残し、末尾に vcc-git-sync の管理ブロック（Packages の除外）を足します{ignore_extra}）"
        ));
    }
    let attributes = project.join(".gitattributes");
    let attributes_extra = if choices_change_attributes(project, choices) {
        Some(format!(
            "選んだ{}を末尾の専用ブロック（# >>> vcc-git-sync onboard: … >>>）に足します",
            choice_words(
                choices.append_gitattributes_template,
                "標準の LFS 設定（雛形の足りない LFS の行）",
                choices.extra_lfs.len(),
                "LFS に入れる指定",
            )
        ))
    } else {
        None
    };
    if !attributes.is_file() {
        out.push(match &attributes_extra {
            Some(extra) => format!(
                ".gitattributes（新しく作ります。画像・音声・FBX などを LFS に送る雛形。{extra}）"
            ),
            None => ".gitattributes（新しく作ります。画像・音声・FBX などを LFS に送る雛形）"
                .to_string(),
        });
    } else {
        match (manifest_eol_missing(project), &attributes_extra) {
            (0, None) => out.push(".gitattributes（すでにあります。変えません）".to_string()),
            (0, Some(extra)) => out.push(format!(
                ".gitattributes（すでにあります。いまの行はそのまま残し、{extra}）"
            )),
            (n, None) => out.push(format!(
                ".gitattributes（すでにあります。いまの行はそのまま残し、末尾に Packages の manifest の改行指定を {n} 行足します）"
            )),
            (n, Some(extra)) => out.push(format!(
                ".gitattributes（すでにあります。いまの行はそのまま残し、末尾に Packages の manifest の改行指定を {n} 行足します。また、{extra}）"
            )),
        }
    }
    if read_marker(project).is_some() {
        out.push(format!(
            "{PROJECT_FILE}（すでにあります。そのまま使います）"
        ));
    } else {
        out.push(format!(
            "{PROJECT_FILE}（新しく作ります。このプロジェクトの ID。サーバーに送ります）"
        ));
    }
    if real {
        out.push(
            "ほかのファイルは消さず、移動せず、中身も変えません（Packages の manifest の改行も変えません）。"
                .to_string(),
        );
    }
    out
}

fn free_name(api: &dyn ServerApi, owner: &str, base: &str) -> Option<String> {
    for n in 2..=9 {
        let candidate = format!("{base}-{n}");
        if !repo_name_ok(&candidate) {
            return None;
        }
        match api.get_repo(owner, &candidate) {
            Ok(None) => return Some(candidate),
            Ok(Some(_)) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn unity_version(project: &Path) -> Option<String> {
    let text = fs::read_to_string(project.join("ProjectSettings/ProjectVersion.txt")).ok()?;
    crate::strip_bom(&text)
        .lines()
        .find_map(|line| line.strip_prefix("m_EditorVersion:"))
        .map(|value| value.trim().to_string())
}

/// An existing `.git` is accepted only as `main` with no foreign `origin`.
fn git_shape_problem(project: &Path, journal: Option<&Journal>) -> Option<String> {
    let git = project.join(".git");
    let meta = fs::symlink_metadata(&git).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Some(
            ".git がフォルダではありません（別の場所を指す .git は扱いません）。".to_string(),
        );
    }
    let head = fs::read_to_string(git.join("HEAD")).unwrap_or_default();
    if head.lines().next().unwrap_or("").trim() != "ref: refs/heads/main" {
        return Some(
            "既存の Git リポジトリのブランチが main ではありません。main にしてから取り込んでください。"
                .to_string(),
        );
    }
    if let Some(origin) = git_origin(project) {
        let ours = journal
            .and_then(|j| j.remote.as_deref())
            .is_some_and(|remote| same_remote(remote, &origin));
        if !ours {
            return Some(
                "既存の Git リポジトリに origin があります。取り込みではなく、そのまま同期オンにできるか一覧で確認してください。"
                    .to_string(),
            );
        }
    }
    None
}

fn git_origin(project: &Path) -> Option<String> {
    let output = plain_git(project, &["config", "--get", "remote.origin.url"], None).ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

fn busy(project: &Path, unity: Option<&UnityProbe>) -> bool {
    const MARKS: &[&str] = &[
        "Temp/UnityLockfile",
        ".git/index.lock",
        ".git/MERGE_HEAD",
        ".git/CHERRY_PICK_HEAD",
        ".git/REVERT_HEAD",
        ".git/BISECT_LOG",
        ".git/rebase-merge",
        ".git/rebase-apply",
    ];
    MARKS
        .iter()
        .any(|rel| fs::symlink_metadata(project.join(rel)).is_ok())
        || unity.is_some_and(|probe| probe("onboard"))
}

struct Scan {
    files: Vec<(String, u64)>,
    lfs: Vec<String>,
    ignored: Vec<IgnoredEntry>,
    nested: Vec<String>,
}

/// List what the first commit would contain, using a Git directory in the
/// temp folder. Outside `Packages/` the project's own `.gitignore` (or the
/// template when there is none) decides, as it will at the commit. Inside
/// `Packages/` the commit rewrites the managed block from the package
/// classification, and a `.gitignore` in the work tree always wins over one
/// given to Git from outside, so those paths are decided here from the same
/// classification: the three manifests and the tracked (handmade or changed)
/// package folders are sent, every other package folder is not.
///
/// The user's [`OnboardChoices`] are previewed the same way, without
/// writing to the project: with no `.gitignore` / `.gitattributes` the
/// template plus the choices is given to Git from the temp folder; with one,
/// only the lines the import would append are given (ignore rules through
/// `core.excludesFile`, attributes through the temp `info/attributes`, which
/// like an appended line overrides the project's own earlier lines).
fn scan(project: &Path, choices: &OnboardChoices) -> Result<Scan> {
    let temp = std::env::temp_dir().join(format!(
        "vcc-git-sync-plan-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&temp).map_err(|e| Error::io(&temp, e))?;
    let result = scan_with(project, &temp, choices);
    let _ = fs::remove_dir_all(&temp);
    result
}

/// Only the lines `after` adds to `before` (both line lists, compared
/// trimmed), for a preview layered on the project's own file.
fn added_lines(before: &str, after: &str) -> String {
    let have: HashSet<&str> = crate::strip_bom(before).lines().map(str::trim).collect();
    let mut out = String::new();
    for line in after.lines() {
        if !have.contains(line.trim()) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn scan_with(project: &Path, temp: &Path, choices: &OnboardChoices) -> Result<Scan> {
    let git_dir = temp.join("git");
    let init = plain_git(temp, &["init", "-q", "--bare", "git"], None)?;
    if !init.status.success() {
        return Err(Error::message("一時的な Git の準備に失敗しました"));
    }
    let package_plan = classify_packages(project)
        .map(|report| report.sync_plan)
        .unwrap_or_else(|_| empty_package_plan());
    let ignore = temp.join("ignore");
    let attributes = temp.join("attributes");
    let ignore_text = match fs::read_to_string(project.join(".gitignore")) {
        Ok(current) if project.join(".gitignore").is_file() => apply_gitignore_choices(
            &current,
            choices.append_gitignore_template,
            &choices.extra_ignore,
        )
        .map(|after| added_lines(&current, &after))
        .unwrap_or_default(),
        _ => {
            let base = gitignore_preview(&package_plan);
            apply_gitignore_choices(
                &base,
                choices.append_gitignore_template,
                &choices.extra_ignore,
            )
            .unwrap_or(base)
        }
    };
    fs::write(&ignore, ignore_text).map_err(|e| Error::io(&ignore, e))?;
    let (attributes_text, info_attributes) =
        match fs::read_to_string(project.join(".gitattributes")) {
            Ok(current) if project.join(".gitattributes").is_file() => (
                String::new(),
                apply_gitattributes_choices(
                    &current,
                    choices.append_gitattributes_template,
                    &choices.extra_lfs,
                )
                .map(|after| added_lines(&current, &after))
                .unwrap_or_default(),
            ),
            _ => {
                let base = gitattributes_template();
                (
                    apply_gitattributes_choices(
                        base,
                        choices.append_gitattributes_template,
                        &choices.extra_lfs,
                    )
                    .unwrap_or_else(|| base.to_string()),
                    String::new(),
                )
            }
        };
    fs::write(&attributes, attributes_text).map_err(|e| Error::io(&attributes, e))?;
    if !info_attributes.is_empty() {
        let info = git_dir.join("info");
        fs::create_dir_all(&info).map_err(|e| Error::io(&info, e))?;
        let path = info.join("attributes");
        fs::write(&path, info_attributes).map_err(|e| Error::io(&path, e))?;
    }
    let git_dir_arg = format!("--git-dir={}", git_dir.display());
    let work_tree_arg = format!("--work-tree={}", project.display());
    let excludes = format!("core.excludesFile={}", ignore.display());
    let attrs = format!("core.attributesFile={}", attributes.display());
    let base: Vec<&str> = vec![
        "-c",
        "core.bare=false",
        "-c",
        &excludes,
        "-c",
        &attrs,
        &git_dir_arg,
        &work_tree_arg,
    ];
    let run = |extra: &[&str], stdin: Option<&[u8]>| -> Result<Vec<u8>> {
        let mut args = base.clone();
        args.extend_from_slice(extra);
        let output = plain_git(project, &args, stdin)?;
        if !output.status.success() {
            return Err(Error::message(format!(
                "ファイルの一覧を作れませんでした: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(output.stdout)
    };
    let listed = run(&["ls-files", "-z", "--others", "--exclude-standard"], None)?;
    // Packages/ files the current rules ignore; the classification decides.
    let ignored_packages = run(
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--",
            "Packages",
        ],
        None,
    )?;
    let mut candidates = Vec::new();
    let mut nested = Vec::new();
    for rel in split_z(&listed) {
        if rel.ends_with('/') {
            nested.push(rel);
        } else {
            candidates.push(rel);
        }
    }
    candidates.extend(split_z(&ignored_packages));
    candidates.sort();
    candidates.dedup();
    let mut files = Vec::new();
    let mut skipped_packages = std::collections::BTreeSet::new();
    for rel in candidates {
        if let Some(rest) = rel.strip_prefix("Packages/") {
            if !package_plan.track_contents {
                let keep = match rest.split_once('/') {
                    None => matches!(
                        rest,
                        "manifest.json" | "packages-lock.json" | "vpm-manifest.json"
                    ),
                    Some((dir, _)) => package_plan.track_dirs.iter().any(|name| name == dir),
                };
                if !keep {
                    skipped_packages.insert(match rest.split_once('/') {
                        Some((dir, _)) => format!("Packages/{dir}/"),
                        None => rel.clone(),
                    });
                    continue;
                }
            }
        }
        let size = fs::symlink_metadata(project.join(&rel))
            .map(|meta| if meta.is_file() { meta.len() } else { 0 })
            .unwrap_or(0);
        files.push((rel, size));
    }
    let mut lfs = Vec::new();
    if !files.is_empty() {
        let mut input = Vec::new();
        for (rel, _) in &files {
            input.extend_from_slice(rel.as_bytes());
            input.push(0);
        }
        let out = run(&["check-attr", "-z", "--stdin", "filter"], Some(&input))?;
        let fields = split_z(&out);
        for triple in fields.chunks(3) {
            if let [path, _, value] = triple {
                if value == "lfs" {
                    lfs.push(path.clone());
                }
            }
        }
    }
    let ignored_out = run(
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
        None,
    )?;
    let mut ignored: Vec<IgnoredEntry> = split_z(&ignored_out)
        .into_iter()
        .filter(|path| !path.starts_with("Packages/") || package_plan.track_contents)
        .map(|path| {
            let kind = if UNITY_REBUILT
                .iter()
                .any(|dir| path.eq_ignore_ascii_case(dir))
            {
                "unity"
            } else {
                "other"
            };
            IgnoredEntry {
                path,
                kind: kind.to_string(),
            }
        })
        .collect();
    ignored.extend(skipped_packages.into_iter().map(|path| IgnoredEntry {
        path,
        kind: "packages".to_string(),
    }));
    Ok(Scan {
        files,
        lfs,
        ignored,
        nested,
    })
}

fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Git without the caller's `GIT_*` environment and without prompts.
fn plain_git(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<std::process::Output> {
    let mut cmd = crate::process::command("git");
    crate::git_ops::harden_git(&mut cmd, true);
    cmd.current_dir(cwd)
        .args([
            "-c",
            "core.quotepath=false",
            "-c",
            "core.precomposeunicode=true",
        ])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().map_err(|e| Error::io(cwd, e))?;
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        });
    }
    // Local, read-only commands; a generous bound for very large projects.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30 * 60);
    crate::process::wait_with_stop(child, std::time::Duration::from_millis(50), &mut || {
        std::time::Instant::now() >= deadline
    })
    .map_err(|e| Error::io(cwd, e))?
    .ok_or_else(|| {
        Error::message(format!(
            "git {} が 30 分たっても終わらないので止めました",
            args.first().copied().unwrap_or("")
        ))
    })
}

/// Test hook: stop after a step as if the app had been killed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailPoint {
    AfterInit,
    AfterMarker,
    AfterCreate,
    AfterCommit,
}

/// Case A: what to import and as what.
#[derive(Clone)]
pub struct OnboardRequest {
    pub path: PathBuf,
    pub repo_name: String,
    /// Shown in `project.json` and the first commit. Defaults to this PC.
    pub host: Option<String>,
    /// Unity process probe for this folder (V11). The lockfile is always
    /// checked; the probe also sees a Unity that has just started.
    pub unity: Option<UnityProbe>,
    /// The user explicitly chose "この場所で同期を始める" for a real project
    /// that has no sandbox mark. Without it such a folder is refused.
    pub in_place: bool,
    /// A token for Git and Git LFS (the CLI's `--token-env`). It is handed to
    /// Git through the credential helper for the repository's site only,
    /// never in a URL or an argument. `None` uses the OS store.
    pub http_token: Option<String>,
    /// The server the user configured. With [`Self::http_token`], the token
    /// goes to the repository only when its clone URL has the same scheme,
    /// host, and port; otherwise the import stops before sending anything.
    /// `None` trusts the clone URL's site (older callers and tests).
    pub token_server: Option<String>,
    /// Server URLs the user allowed for plain http outside the LAN rule
    /// (see [`crate::transport`]).
    pub plain_http: Vec<String>,
    /// Fixes the user picked on the confirmation screen. They are written
    /// into the project's `.gitignore` / `.gitattributes` (appended in marked
    /// blocks) before the first commit.
    pub choices: OnboardChoices,
    #[doc(hidden)]
    pub fail_at: Option<FailPoint>,
}

impl std::fmt::Debug for OnboardRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnboardRequest")
            .field("path", &self.path)
            .field("repo_name", &self.repo_name)
            .field("host", &self.host)
            .field("unity", &self.unity.is_some())
            .field("in_place", &self.in_place)
            .field("http_token", &self.http_token.is_some())
            .field("token_server", &self.token_server)
            .field("plain_http", &self.plain_http)
            .field("choices", &self.choices)
            .field("fail_at", &self.fail_at)
            .finish()
    }
}

/// Result of case A. `status` is `done`, `partial`, `blocked`, or `name-taken`.
#[derive(Debug, Clone, Serialize)]
pub struct OnboardReport {
    pub status: String,
    pub message: String,
    pub path: String,
    pub plan: Option<OnboardPlan>,
    pub repo: Option<ServerRepo>,
    pub remote: Option<String>,
    pub project_id: Option<String>,
    pub steps: Vec<String>,
    pub leftovers: Vec<String>,
    pub push: Option<InitialPushReport>,
    /// Things that did not stop the import but need the user, such as
    /// `main` left without server-side protection (DESIGN §6.6).
    pub warnings: Vec<String>,
}

impl OnboardReport {
    fn new(status: &str, path: &Path, message: impl Into<String>) -> Self {
        Self {
            status: status.to_string(),
            message: message.into(),
            path: path.display().to_string(),
            plan: None,
            repo: None,
            remote: None,
            project_id: None,
            steps: Vec::new(),
            leftovers: Vec::new(),
            push: None,
            warnings: Vec::new(),
        }
    }
}

/// Run case A after the user confirmed `request.repo_name`.
///
/// A marked sandbox, a real project where sync was started in place, or a
/// real project with [`OnboardRequest::in_place`] set is accepted. Checks are
/// repeated first, and a stop there changes nothing. Once a step has written
/// something, a failure returns `partial` with the record kept for a retry;
/// nothing is undone.
pub fn onboard(request: &OnboardRequest, api: &dyn ServerApi) -> Result<OnboardReport> {
    onboard_with_progress(request, api, None)
}

/// [`onboard`] with optional real-time progress reporting.
pub fn onboard_with_progress(
    request: &OnboardRequest,
    api: &dyn ServerApi,
    progress: Option<&crate::progress::ProgressContext>,
) -> Result<OnboardReport> {
    let mut guard = crate::progress::OperationGuard::start(progress, "取り込みを準備中");
    let run = (|| -> Result<OnboardReport> {
        let project = request.path.as_path();
        let target = sync_target(project)?;
        if target.is_none() && !request.in_place {
            return Err(Error::safety(format!(
                "refusing to import {}: it is not a marked sandbox copy and sync was not started here. Use the explicit in-place start (「この場所で同期を始める」) or copy it first",
                project.display()
            )));
        }
        let real = target.is_none() || matches!(target, Some(SyncTarget::RealProject(_)));
        let choices = request.choices.normalized()?;
        let plan = prepare_with_choices(
            project,
            Some(&request.repo_name),
            api,
            request.unity.as_ref(),
            request.in_place,
            &choices,
        )?;
        if let Some(repo) = plan.name_taken.clone() {
            let mut report = OnboardReport::new(
                "name-taken",
                project,
                format!(
                    "サーバーに同じ名前のリポジトリ「{}」があります。どちらも変更していません。別の名前で登録するか、サーバー側を別のフォルダに clone するか、やめるかを選んでください。",
                    repo.name
                ),
            );
            report.repo = Some(repo);
            report.plan = Some(plan);
            return Ok(report);
        }
        if !plan.can_run {
            let mut reasons = plan.stop_reasons.clone();
            if plan.integrity.blocking {
                reasons.push(format!(
                    "取り込み前の検査で止めました。{}",
                    plan.integrity.blocking_message()
                ));
            }
            let mut report = OnboardReport::new("blocked", project, reasons.join(" "));
            report.plan = Some(plan);
            return Ok(report);
        }
        let mut journal = read_journal(project)
            .filter(Journal::pending)
            .unwrap_or_else(|| Journal {
                state: STATE_STARTED.to_string(),
                started_at: now_rfc3339(),
                ..Journal::default()
            });
        journal.repo_name = plan.repo_name.clone();
        journal.owner = plan.owner.clone();
        journal.in_place = journal.in_place || real;
        let mut report = OnboardReport::new("partial", project, "");
        report.plan = Some(plan.clone());
        let result = run_steps(
            request,
            &choices,
            api,
            &plan,
            real,
            &mut journal,
            &mut report,
            progress,
        );
        match result {
            Ok(()) => {
                journal.state = STATE_DONE.to_string();
                journal.last_error = None;
                journal.lock_held = false;
                write_journal(project, &mut journal)?;
                report.status = "done".to_string();
                report.message = if real {
                    "この場所で同期を始めました。サーバーに登録し、初回送信も完了しました。足したのは .git・.gitignore・.gitattributes・.vcc-git-sync/project.json だけで、ほかのファイルは変えていません。".to_string()
                } else {
                    "取り込みが終わりました。サーバーに登録し、初回送信も完了しました。".to_string()
                };
                if let Some(msg) = api.root_url_check().mismatch_message() {
                    report.warnings.push(msg);
                }
            }
            Err(err) => {
                let text = err.to_string();
                journal.last_error = Some(text.clone());
                if project.join(".git").is_dir() {
                    let _ = write_journal(project, &mut journal);
                }
                journal
                    .created
                    .retain(|item| fs::symlink_metadata(project.join(item)).is_ok());
                // A written record makes the row "取り込み途中", so say the same.
                let recorded = journal_path(project).is_file();
                report.status =
                    if !recorded && journal.created.is_empty() && journal.remote.is_none() {
                        "blocked".to_string()
                    } else {
                        "partial".to_string()
                    };
                report.message = if report.status == "partial" {
                    format!(
                        "取り込みが途中で止まりました: {text}。作ったものは消していません。もう一度スイッチをオンにすると、終わった手順を飛ばして続きから再開します。"
                    )
                } else {
                    format!("取り込みを始められませんでした: {text}")
                };
            }
        }
        report.leftovers = if report.status == "done" {
            Vec::new()
        } else {
            journal.leftovers()
        };
        report.remote = journal.remote.clone();
        report.project_id = journal.project_id.clone();
        Ok(report)
    })();
    match &run {
        Ok(report) if report.status == "done" => {
            guard.finish_ok("取り込みが完了しました");
        }
        Ok(report) => {
            guard.finish_err("取り込みを完了できませんでした", report.message.clone());
        }
        Err(err) => {
            guard.finish_err("取り込みに失敗しました", err.to_string());
        }
    }
    run
}

fn fail(request: &OnboardRequest, point: FailPoint) -> Result<()> {
    if request.fail_at == Some(point) {
        Err(Error::message(format!("test stop after {point:?}")))
    } else {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_steps(
    request: &OnboardRequest,
    choices: &OnboardChoices,
    api: &dyn ServerApi,
    plan: &OnboardPlan,
    real: bool,
    journal: &mut Journal,
    report: &mut OnboardReport,
    progress: Option<&crate::progress::ProgressContext>,
) -> Result<()> {
    let project = request.path.as_path();
    let host = request.host.clone().unwrap_or_else(default_host);
    if let Some(ctx) = progress {
        ctx.emit_stage("prepare", "初期設定を準備中", 0, None, None, None, Some(5));
    }

    let unity_open = |step: &str| -> Result<()> {
        if busy(project, request.unity.as_ref()) {
            return Err(Error::UnityOpen {
                operation: format!("onboard {step}"),
            });
        }
        Ok(())
    };
    unity_open("init")?;

    // 1. git init and templates. Existing files are kept as they are.
    let had_ignore = project.join(".gitignore").exists();
    let had_attributes = project.join(".gitattributes").exists();
    let eol_missing = manifest_eol_missing(project);
    let attributes_by_choice = had_attributes && choices_change_attributes(project, choices);
    if !project.join(".git").exists() {
        // Recorded first, so a failure inside init still names `.git`.
        journal.created.push(".git".to_string());
        init_repository(project)?;
        if real {
            // Right after `.git` exists: from here on the folder is a sync
            // target, and a retry or the engine may open it.
            write_real_project_record(project, &host)?;
            report.steps.push("record-in-place".to_string());
        }
        report.steps.push("init".to_string());
    } else {
        if real && !real_project_record_path(project).is_file() {
            return Err(Error::safety(
                "refusing to start sync in a folder that already has a .git this app did not create",
            ));
        }
        install_templates(project)?;
        install_lfs_local(project)?;
        report.steps.push("init-skipped".to_string());
    }
    for (had, name) in [
        (had_ignore, ".gitignore"),
        (had_attributes, ".gitattributes"),
    ] {
        let ours = journal.created.iter().any(|item| item == name);
        if !had && !ours {
            journal.created.push(name.to_string());
        }
        let appended = match name {
            ".gitignore" => true,
            _ => eol_missing > 0 || attributes_by_choice,
        };
        if had && !ours && appended && !journal.modified.iter().any(|item| item == name) {
            journal.modified.push(name.to_string());
        }
    }
    if journal.state == STATE_STARTED {
        journal.state = STATE_INITIALIZED.to_string();
    }
    write_journal(project, journal)?;
    fail(request, FailPoint::AfterInit)?;

    // 2. .vcc-git-sync/project.json. An existing valid marker keeps its id.
    let marker = match read_marker(project) {
        Some(marker) => {
            report.steps.push("marker-skipped".to_string());
            marker
        }
        None => {
            let marker = ProjectMarker {
                v: 1,
                project_id: journal
                    .project_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                created_by: host.clone(),
                created_at: now_rfc3339(),
            };
            let path = project.join(PROJECT_FILE);
            if fs::symlink_metadata(&path).is_ok() {
                return Err(Error::message(
                    ".vcc-git-sync/project.json が読めません。中身を確認してください（上書きしません）。",
                ));
            }
            if let Some(dir) = path.parent() {
                // `.vcc-git-sync` may come with the folder: never write
                // through a symlink there.
                crate::pathsafe::create_real_dir(dir)?;
            }
            let mut text = serde_json::to_string(&marker)?;
            text.push('\n');
            // `create_new`: fails on anything already there, links included.
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .map_err(|e| Error::io(&path, e))?;
            if !journal.created.iter().any(|item| item == PROJECT_FILE) {
                journal.created.push(PROJECT_FILE.to_string());
            }
            report.steps.push("marker".to_string());
            marker
        }
    };
    journal.project_id = Some(marker.project_id.clone());
    if journal.state == STATE_INITIALIZED {
        journal.state = STATE_MARKED.to_string();
    }
    write_journal(project, journal)?;
    fail(request, FailPoint::AfterMarker)?;

    // 3. The server repository. A retry reuses the one it created.
    let repo = server_repo(api, plan, journal, report)?;
    journal.repo_id = Some(repo.id);
    journal.remote = Some(repo.clone_url.clone());
    if journal.state == STATE_MARKED {
        journal.state = STATE_REPO.to_string();
    }
    write_journal(project, journal)?;
    // Right after the repository exists and before the first push (an empty
    // repository can be protected). A retry asks again; an existing rule is
    // success. A failure does not stop the import (§6.6 is optional).
    protect_main(api, &repo, &mut report.steps, &mut report.warnings);
    let mut git = Repo::open(project)?.with_unity_gate(request.unity.clone());
    if let Some(token) = &request.http_token {
        if let Some(server) = &request.token_server {
            if site_key(server).is_none() || site_key(server) != site_key(&repo.clone_url) {
                return Err(Error::safety(format!(
                    "サーバーが返した clone の URL（{}）が、設定したサーバー（{}）と scheme・ホスト・ポートのどれかで違うので、トークンを渡さずに止めました。サーバーの FORGEJO_ROOT_URL（ROOT_URL）が、アプリに入れた URL と同じか確かめてください",
                    repo.clone_url, server
                )));
            }
        }
        git = git
            .with_http_token_allowing(token.clone(), &request.plain_http)?
            .allow_http_token_for(&repo.clone_url);
    }
    git.ensure_origin(&repo.clone_url)?;
    report.repo = Some(repo.clone());
    fail(request, FailPoint::AfterCreate)?;

    // 4. The first commit, after the §8.1/§8.2 check on the real index. The
    // package block is written first, as the commit would, so the check sees
    // exactly what the commit will contain.
    unity_open("commit")?;
    if let Ok(packages) = classify_packages(project) {
        sync_managed_block(project, &packages.sync_plan)?;
    }
    ensure_manifest_eol(project)?;
    if apply_choices(project, choices)? {
        report.steps.push("choices".to_string());
    }
    if let Some(ctx) = progress {
        ctx.emit_stage("prepare", "送信の準備中", 0, None, None, None, Some(10));
    }
    let integrity = integrity::inspect_project(&git, integrity::default_large_file_bytes())?;
    if integrity.blocking {
        return Err(Error::Integrity(integrity.blocking_message()));
    }
    let commit_git = git
        .clone()
        .with_progress(progress.map(|ctx| ctx.step(10, 25)));
    let message = format!("import: {host} (vcc-git-sync)");
    let commit = if real {
        // The start must not change the content of the user's files, not
        // even the newline style of a manifest JSON.
        commit_git.commit_all_keep_worktree(&message)?
    } else {
        commit_git.commit_all(&message)?
    };
    report.steps.push(if commit.created {
        "commit".to_string()
    } else {
        "commit-skipped".to_string()
    });
    if commit.head.is_none() {
        return Err(Error::message("送るファイルがありません"));
    }
    journal.state = STATE_COMMITTED.to_string();
    write_journal(project, journal)?;
    fail(request, FailPoint::AfterCommit)?;

    // 5. Lock, LFS, main, release (§10A.4 A 5-2..5-6).
    unity_open("push")?;
    let id = identity_for(project, None, Some(host.clone()))?;
    journal.lock_held = true;
    write_journal(project, journal)?;
    let push_git = git
        .clone()
        .with_progress(progress.map(|ctx| ctx.step(25, 100)));
    let pushed = match push_git.initial_push(&repo.clone_url, &id) {
        Ok(pushed) => pushed,
        Err(Error::RemoteHistory { remote_oid }) => {
            release_if_ours(&git, &repo.clone_url, &id);
            // Keep the flag when the release did not happen, so "やめる" retries it.
            journal.lock_held = git.lock_owned_by(&id.owner).unwrap_or(true);
            return Err(Error::message(format!(
                "サーバーのリポジトリに別の内容（main {remote_oid}）があります。上書きしないので送信していません"
            )));
        }
        Err(err) => return Err(err),
    };
    report.steps.push(if pushed.pushed {
        "push".to_string()
    } else {
        "push-skipped".to_string()
    });
    if !pushed.released {
        // initial_push keeps a lock it already held; this one was ours.
        release_if_ours(&git, &repo.clone_url, &id);
        if git.lock_owned_by(&id.owner)? {
            report.push = Some(pushed);
            return Err(Error::message(
                "送信は終わりましたが、ロックを解放できませんでした",
            ));
        }
    }
    journal.lock_held = false;
    report.steps.push("release".to_string());
    report.push = Some(pushed);
    Ok(())
}

/// Write the user's choices into `.gitignore` / `.gitattributes` (appended
/// in marked blocks; a retry adds nothing twice). Returns whether a file
/// changed.
fn apply_choices(project: &Path, choices: &OnboardChoices) -> Result<bool> {
    let mut changed = false;
    if choices.append_gitignore_template {
        changed |= append_gitignore_template(project)?;
    }
    if !choices.extra_ignore.is_empty() {
        changed |= add_onboard_ignore(project, &choices.extra_ignore)?;
    }
    if choices.append_gitattributes_template {
        changed |= append_gitattributes_template(project)?;
    }
    if !choices.extra_lfs.is_empty() {
        changed |= add_onboard_lfs(project, &choices.extra_lfs)?;
    }
    Ok(changed)
}

fn server_repo(
    api: &dyn ServerApi,
    plan: &OnboardPlan,
    journal: &Journal,
    report: &mut OnboardReport,
) -> Result<ServerRepo> {
    if let Some(id) = journal.repo_id {
        match api.get_repo(&plan.owner, &plan.repo_name)? {
            Some(repo) if repo.id == id => {
                report.steps.push("create-skipped".to_string());
                return Ok(repo);
            }
            Some(_) => return Err(Error::message(
                "サーバーの同名リポジトリが、前回作ったものと違います。上書きしないので止めました",
            )),
            None => {
                return Err(Error::message(format!(
                    "前回作ったリポジトリ「{}」がサーバーに見つかりません。別のリポジトリを作り直すことはしないので止めました（消された場合は、このフォルダの取り込みをやめて、手で片付けてから始め直してください）",
                    plan.repo_name
                )))
            }
        }
    }
    match api.create_repo(&plan.repo_name)? {
        CreateOutcome::Created(repo) => {
            report.steps.push("create".to_string());
            Ok(repo)
        }
        CreateOutcome::Exists => Err(Error::message(format!(
            "サーバーに同じ名前のリポジトリ「{}」が先にできていました。別の名前で再試行してください",
            plan.repo_name
        ))),
    }
}

/// What [`ServerApi::protect_main`] was asked and how it went, as a step
/// and, when it failed, a warning for the report and the screen.
fn protect_main(
    api: &dyn ServerApi,
    repo: &ServerRepo,
    steps: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    match api.protect_main(repo) {
        Ok(Protection::Applied) => steps.push("protect".to_string()),
        Ok(Protection::AlreadyProtected) => steps.push("protect-exists".to_string()),
        Err(err) => {
            steps.push("protect-failed".to_string());
            warnings.push(unprotected_warning(&err.to_string()));
        }
    }
}

fn unprotected_warning(reason: &str) -> String {
    format!(
        "main の保護をかけられませんでした（{reason}）。同期は続けますが、サーバーの画面（リポジトリの 設定 → ブランチ）で、main への強制 push を禁じる設定（ブランチ保護）をしてください。"
    )
}

fn release_if_ours(git: &Repo, remote: &str, id: &crate::git_ops::LockIdentity) {
    if let Ok(oid) = git.owned_lock_oid(&id.owner) {
        let _ = git.release_lock(remote, id, &oid);
    }
}

/// [`abandon_with_server`] without a configured server.
pub fn abandon(project: &Path) -> Result<OnboardReport> {
    abandon_with_server(project, None)
}

/// "取り込みをやめる": keep every file and the server repository, release a
/// lock only if this PC still owns it, and remember the stop.
///
/// The journal's remote is read from the folder, so it is contacted (to
/// release the lock) only when it is on `server`, the configured server
/// (same `scheme://host[:port]`), or, without a configured server, when it
/// is a local folder (the CLI's `--local-server`). Otherwise the lock is
/// left for the server to expire.
pub fn abandon_with_server(project: &Path, server: Option<&str>) -> Result<OnboardReport> {
    let mut journal = read_journal(project)
        .filter(Journal::pending)
        .ok_or_else(|| Error::message("途中の取り込みはありません"))?;
    let trusted_remote = journal
        .remote
        .clone()
        .filter(|remote| journal_remote_ok(remote, server));
    if journal.lock_held {
        if let (Some(remote), Ok(git)) = (trusted_remote, Repo::open(project)) {
            if let Ok(id) = identity_for(project, None, None) {
                release_if_ours(&git, &remote, &id);
                if !git.lock_owned_by(&id.owner).unwrap_or(true) {
                    journal.lock_held = false;
                }
            }
        }
    }
    journal.state = STATE_ABANDONED.to_string();
    write_journal(project, &mut journal)?;
    let mut report = OnboardReport::new(
        "abandoned",
        project,
        "取り込みをやめました。ファイルもサーバーのリポジトリも消していません。手で消す場合の対象は下のとおりです。",
    );
    report.leftovers = journal.leftovers();
    report.remote = journal.remote.clone();
    report.project_id = journal.project_id.clone();
    Ok(report)
}

/// See [`abandon_with_server`].
fn journal_remote_ok(remote: &str, server: Option<&str>) -> bool {
    match server {
        Some(server) => crate::forgejo::clone_url_on_site(remote, server).is_ok(),
        None => {
            let lower = remote.to_ascii_lowercase();
            let local_path =
                !lower.contains("://") && !lower.contains("::") && Path::new(remote).is_absolute();
            !remote.starts_with('-') && (local_path || lower.starts_with("file://"))
        }
    }
}

/// Copy a real ALCOM project into `dest` for onboarding (the original is only
/// read). The copy is a marked sandbox; Library/Temp/Logs/obj stay behind.
pub fn copy_for_onboarding(source: &Path, dest: &Path, others: &[PathBuf]) -> Result<SandboxCopy> {
    copy_for_onboarding_with_progress(source, dest, others, None)
}

/// [`copy_for_onboarding`] with optional real-time copy progress updates.
pub fn copy_for_onboarding_with_progress(
    source: &Path,
    dest: &Path,
    others: &[PathBuf],
    progress: Option<&crate::progress::ProgressContext>,
) -> Result<SandboxCopy> {
    check_new_folder(dest, others)?;
    if paths_overlap(source, dest)? {
        return Err(Error::safety("コピー先が元のプロジェクトと重なっています"));
    }
    crate::sandbox::sandbox_copy_with_progress(source, Some(dest), progress)
}

/// A new project folder must be absolute, absent or empty, and not inside or
/// around another project or Git checkout.
pub fn check_new_folder(dest: &Path, others: &[PathBuf]) -> Result<()> {
    if !dest.is_absolute() {
        return Err(Error::message("フォルダは絶対パスで指定してください"));
    }
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::message("指定先がフォルダではありません"));
            }
            if fs::read_dir(dest)
                .map_err(|e| Error::io(dest, e))?
                .next()
                .is_some()
            {
                return Err(Error::message(
                    "フォルダが空ではありません。存在しないか空のフォルダだけを使います",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(Error::io(dest, err)),
    }
    for other in others {
        if paths_overlap(dest, other)? {
            return Err(Error::message(format!(
                "一覧のプロジェクト {} と重なる場所は使えません",
                other.display()
            )));
        }
    }
    for ancestor in dest.ancestors().skip(1) {
        if ancestor.join("Assets").is_dir() && ancestor.join("ProjectSettings").is_dir() {
            return Err(Error::message(format!(
                "{} は Unity プロジェクトです。その中には作りません",
                ancestor.display()
            )));
        }
    }
    Ok(())
}

/// Case C request.
#[derive(Debug, Clone)]
pub struct CloneRequest {
    pub repo: ServerRepo,
    pub dest: PathBuf,
}

/// Result of case C. `status` is `done` or `restore-incomplete`.
#[derive(Debug, Clone, Serialize)]
pub struct CloneReport {
    pub status: String,
    pub message: String,
    pub path: String,
    pub remote: String,
    pub project_id: String,
    pub restore: Option<EngineReport>,
    pub restore_error: Option<String>,
    /// Shown after a success: register the folder in ALCOM once (§10A.4 C 3).
    pub alcom_hint: String,
    /// `protected`, `protect` (the rule was added now), or `unknown`.
    pub protection: String,
    /// Things to fix that did not stop the clone (an unprotected `main`).
    pub warnings: Vec<String>,
}

/// A token for Git that the CLI was given (`--token-env`), for a clone.
/// The app's clone uses the OS credential store instead.
#[derive(Clone)]
pub struct CloneToken {
    pub token: String,
    /// The server the user configured. The token is not sent when the
    /// server's clone URL is on another site.
    pub server: String,
    /// Servers the user allowed for plain http (outside the LAN rule).
    pub plain_http: Vec<String>,
}

impl std::fmt::Debug for CloneToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloneToken")
            .field("server", &self.server)
            .field("plain_http", &self.plain_http)
            .finish_non_exhaustive()
    }
}

/// Case C. Clone, mark, restore. The switch is written by the caller.
pub fn clone_project(
    request: &CloneRequest,
    api: &dyn ServerApi,
    others: &[PathBuf],
    make_options: &dyn Fn(&Path, &str) -> Result<EngineOptions>,
) -> Result<CloneReport> {
    clone_project_with(request, None, api, others, make_options)
}

/// [`clone_project`] with a CLI token for the clone and the restore.
pub fn clone_project_with(
    request: &CloneRequest,
    token: Option<&CloneToken>,
    api: &dyn ServerApi,
    others: &[PathBuf],
    make_options: &dyn Fn(&Path, &str) -> Result<EngineOptions>,
) -> Result<CloneReport> {
    clone_project_with_progress(request, token, api, others, make_options, None)
}

/// [`clone_project_with`] with optional real-time progress reporting.
pub fn clone_project_with_progress(
    request: &CloneRequest,
    token: Option<&CloneToken>,
    api: &dyn ServerApi,
    others: &[PathBuf],
    make_options: &dyn Fn(&Path, &str) -> Result<EngineOptions>,
    progress: Option<&crate::progress::ProgressContext>,
) -> Result<CloneReport> {
    let mut guard = crate::progress::OperationGuard::start(progress, "クローンを準備中");
    let run = (|| -> Result<CloneReport> {
        let dest = request.dest.as_path();
        if let Some(token) = token {
            if site_key(&token.server).is_none()
                || site_key(&token.server) != site_key(&request.repo.clone_url)
            {
                return Err(Error::safety(format!(
                    "サーバーが返した clone の URL（{}）が、設定したサーバー（{}）と scheme・ホスト・ポートのどれかで違うので、トークンを渡さずに止めました。サーバーの FORGEJO_ROOT_URL（ROOT_URL）が、アプリに入れた URL と同じか確かめてください",
                    request.repo.clone_url, token.server
                )));
            }
        }
        if request.repo.default_branch != "main" {
            return Err(Error::message(format!(
                "このリポジトリの既定ブランチは main ではありません（{}）。同期は main だけを扱うので clone しません",
                request.repo.default_branch
            )));
        }
        check_new_folder(dest, others)?;
        let marker = api
            .project_file(&request.repo)?
            .and_then(|bytes| parse_marker(&bytes))
            .ok_or_else(|| {
                Error::message(
                    "このリポジトリには .vcc-git-sync/project.json が無いので、同期用として clone しません",
                )
            })?;
        let url = request.repo.clone_url.clone();
        let cloned = crate::git_ops::clone_repository_with_progress(
            &url,
            dest,
            token.map(|token| (token.token.as_str(), token.plain_http.as_slice())),
            progress.map(|ctx| ctx.step(5, 55)),
        )?;
        // A repository made before protection was automatic, or whose import
        // could not add it, gets it now (DESIGN §6.6).
        let mut warnings = Vec::new();
        let protection = match api.main_protected(&request.repo) {
            Ok(true) => "protected".to_string(),
            Ok(false) => {
                let mut steps = Vec::new();
                protect_main(api, &request.repo, &mut steps, &mut warnings);
                if warnings.is_empty() {
                    "protect".to_string()
                } else {
                    "unknown".to_string()
                }
            }
            Err(err) => {
                warnings.push(format!(
                    "main の保護を確かめられませんでした（{err}）。サーバーの画面（リポジトリの 設定 → ブランチ）で、main への強制 push が禁じられているか確かめてください。"
                ));
                "unknown".to_string()
            }
        };
        let local = read_marker(dest);
        if local.as_ref().map(|m| m.project_id.as_str()) != Some(marker.project_id.as_str()) {
            return Err(Error::message(
                "clone した中身の project.json がサーバーの一覧と一致しません。同期は始めません（フォルダは残しています）",
            ));
        }
        mark_clone(dest, &url)?;
        let options = make_options(dest, &url)?.progress(progress.map(|ctx| ctx.step(55, 98)));
        // The clone's repository keeps a CLI token for the restore's fetch.
        let (restore, restore_error) = match Engine::open_repo(cloned, options.engine_lock(true))
            .and_then(|engine| engine.pull())
        {
            Ok(report) => (Some(report), None),
            Err(err) => (None, Some(err.to_string())),
        };
        let synced = restore.as_ref().is_some_and(|report| report.synced);
        let alcom_hint = format!(
            "ALCOM を開いて「既存のプロジェクトを追加」でこのフォルダを選んでください（このPCで1回だけ）: {}",
            dest.display()
        );
        let message = if synced {
            "clone して、LFS と VPM の復元まで終わりました。".to_string()
        } else {
            "clone しましたが、LFS または VPM の復元が終わっていません。同期を続けると再試行します（「同期完了」はまだ出しません）。"
                .to_string()
        };
        Ok(CloneReport {
            status: if synced { "done" } else { "restore-incomplete" }.to_string(),
            message,
            path: dest.display().to_string(),
            remote: url,
            project_id: marker.project_id,
            restore,
            restore_error,
            alcom_hint,
            protection,
            warnings,
        })
    })();
    match &run {
        Ok(report) if report.status == "done" => {
            guard.finish_ok("クローンが完了しました");
        }
        Ok(report) => {
            guard.finish_err(
                "クローンを完了できませんでした",
                report.restore_error.as_deref().unwrap_or(&report.message),
            );
        }
        Err(err) => {
            guard.finish_err("クローンに失敗しました", err.to_string());
        }
    }
    run
}

/// What this PC already has, for matching list ②.
#[derive(Debug, Clone)]
pub struct LocalProject {
    pub path: String,
    pub remote: Option<String>,
    pub project_id: Option<String>,
}

/// One synced repository on the server.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServerProject {
    pub repo: ServerRepo,
    pub project_id: String,
    pub created_by: String,
    pub created_at: String,
    /// The local folder it matches, by origin or project id.
    pub local_path: Option<String>,
}

/// List ② (§10A.3). `projects` are the ones not on this PC.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServerListing {
    pub owner: String,
    pub projects: Vec<ServerProject>,
    pub here: Vec<ServerProject>,
    /// Repositories without a readable `project.json` (not for sync).
    pub skipped: usize,
    pub warnings: Vec<String>,
}

/// Repositories that carry `.vcc-git-sync/project.json` on the default branch.
/// A name alone never links a repository to a folder.
pub fn list_server_projects(api: &dyn ServerApi, local: &[LocalProject]) -> Result<ServerListing> {
    let owner = api.login()?;
    let mut projects = Vec::new();
    let mut here = Vec::new();
    let mut skipped = 0;
    let mut warnings = Vec::new();
    if let Some(msg) = api.root_url_check().mismatch_message() {
        warnings.push(msg);
    }
    for repo in api.list_repos()? {
        if !repo.owner.eq_ignore_ascii_case(&owner) {
            skipped += 1;
            continue;
        }
        if repo.default_branch != "main" {
            // Sync works on `main` only; a clone of it would fail.
            if matches!(api.project_file(&repo), Ok(Some(_))) {
                warnings.push(format!(
                    "{}: 既定ブランチが main ではない（{}）ので一覧に出しません",
                    repo.name, repo.default_branch
                ));
            }
            skipped += 1;
            continue;
        }
        let marker = match api.project_file(&repo) {
            Ok(Some(bytes)) => match parse_marker(&bytes) {
                Some(marker) => marker,
                None => {
                    warnings.push(format!(
                        "{}: project.json を読めないので一覧に出しません",
                        repo.name
                    ));
                    skipped += 1;
                    continue;
                }
            },
            Ok(None) => {
                skipped += 1;
                continue;
            }
            Err(err) => {
                warnings.push(format!("{}: {err}", repo.name));
                skipped += 1;
                continue;
            }
        };
        let local_path = local
            .iter()
            .find(|item| {
                item.remote
                    .as_deref()
                    .is_some_and(|remote| same_remote(remote, &repo.clone_url))
                    || item.project_id.as_deref() == Some(marker.project_id.as_str())
            })
            .map(|item| item.path.clone());
        let entry = ServerProject {
            repo,
            project_id: marker.project_id,
            created_by: marker.created_by,
            created_at: marker.created_at,
            local_path: local_path.clone(),
        };
        if local_path.is_some() {
            here.push(entry);
        } else {
            projects.push(entry);
        }
    }
    projects.sort_by(|a, b| a.repo.name.cmp(&b.repo.name));
    here.sort_by(|a, b| a.repo.name.cmp(&b.repo.name));
    Ok(ServerListing {
        owner,
        projects,
        here,
        skipped,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_remote_is_contacted_only_on_the_configured_server() {
        let server = Some("https://forgejo.example.test/");
        assert!(journal_remote_ok(
            "https://forgejo.example.test/alice/MyWorld.git",
            server
        ));
        for bad in [
            "https://evil.example.test/alice/MyWorld.git",
            "http://forgejo.example.test/alice/MyWorld.git",
            "ssh://git@forgejo.example.test/alice/MyWorld.git",
            "file:///tmp/remote.git",
            "/tmp/remote.git",
        ] {
            assert!(!journal_remote_ok(bad, server), "{bad}");
        }
        // Without a configured server only a local folder (`--local-server`).
        assert!(journal_remote_ok("file:///tmp/remote.git", None));
        assert!(!journal_remote_ok(
            "https://evil.example.test/alice/MyWorld.git",
            None
        ));
        assert!(!journal_remote_ok("ext::sh -c x", None));
        assert!(!journal_remote_ok("relative/remote.git", None));
    }

    #[test]
    fn marker_needs_v1_and_a_uuid() {
        let good = br#"{"v":1,"project_id":"6f1c2a3e-1b2c-4d5e-8f90-1234567890ab","created_by":"pc","created_at":"2026-12-01T00:00:00Z"}"#;
        assert!(parse_marker(good).is_some());
        let bad_v = br#"{"v":2,"project_id":"6f1c2a3e-1b2c-4d5e-8f90-1234567890ab","created_by":"pc","created_at":"x"}"#;
        assert!(parse_marker(bad_v).is_none());
        let bad_id = br#"{"v":1,"project_id":"not-a-uuid","created_by":"pc","created_at":"x"}"#;
        assert!(parse_marker(bad_id).is_none());
        assert!(parse_marker(b"{").is_none());
    }

    #[test]
    fn a_marker_saved_with_a_utf8_bom_is_read() {
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend_from_slice(br#"{"v":1,"project_id":"6f1c2a3e-1b2c-4d5e-8f90-1234567890ab","created_by":"pc","created_at":"2026-12-01T00:00:00Z"}"#);
        let marker = parse_marker(&bytes).unwrap();
        assert_eq!(marker.project_id, "6f1c2a3e-1b2c-4d5e-8f90-1234567890ab");
    }

    #[test]
    fn leftovers_name_the_server_repository() {
        let journal = Journal {
            created: vec![".git".to_string(), ".gitignore".to_string()],
            remote: Some("https://example/alice/x.git".to_string()),
            ..Journal::default()
        };
        let items = journal.leftovers();
        assert_eq!(items.len(), 3);
        assert!(items[0].starts_with(".git（"));
        assert!(items[2].contains("https://example/alice/x.git"));
    }

    #[test]
    fn new_folders_must_be_absent_or_empty_and_outside_projects() {
        let root = std::env::temp_dir().join(format!(
            "vcc-git-sync-newfolder-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(root.join("full")).unwrap();
        fs::write(root.join("full").join("x"), b"x").unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("proj").join("Assets")).unwrap();
        fs::create_dir_all(root.join("proj").join("ProjectSettings")).unwrap();
        assert!(check_new_folder(&root.join("absent"), &[]).is_ok());
        assert!(check_new_folder(&root.join("empty"), &[]).is_ok());
        assert!(check_new_folder(&root.join("full"), &[]).is_err());
        assert!(check_new_folder(&root.join("proj").join("inner"), &[]).is_err());
        assert!(check_new_folder(&root.join("absent"), &[root.join("absent")]).is_err());
        assert!(check_new_folder(Path::new("relative"), &[]).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
