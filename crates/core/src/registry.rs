// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! User choices for per-project sync switches.
//!
//! This module records the switch; AppService starts/stops automatic sync.
//! Registry operations do not run Git, talk to the network,
//! create a repository, or release a lock. Projects that have never been
//! turned on are not written. Turning a project on requires a marked sandbox,
//! or a real project where the user started sync in place
//! (`.git/vcc-git-sync/real-project.json` for that path), whose `HEAD` is
//! `refs/heads/main` and whose `origin` URL is already set.
//! The ALCOM database is only read through [`crate::catalog::list_projects`].

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::{self, list_projects, ListOptions, ListedProject};
use crate::error::{Error, Result};
use crate::forgejo::same_remote;
use crate::pathsafe::{path_key, paths_overlap, same_path};
use crate::redact::remote_has_userinfo;
use crate::sandbox::{sandbox_mark_path, SandboxMark};

const SOURCE_ALCOM: &str = "alcom";
const SOURCE_MANUAL: &str = "manual";

const SANDBOX_ONLY: &str = "手動追加できるのはマーク済みサンドボックスだけです。ALCOM の一覧にある本物のプロジェクトは、一覧から「この場所で同期を始める」を使ってください。";
const NOT_STARTED: &str = "本物のフォルダは、「この場所で同期を始める」を済ませたものだけオンにできます（ほかはマーク済みサンドボックスだけ）。すでに Git リポジトリのフォルダは、この場所では始めません。フォルダと ALCOM のデータベースは変更しません。";
const ONBOARD_IN_PLACE: &str = "「この場所で同期を始める」で、このフォルダに .git・.gitignore・.gitattributes・.vcc-git-sync/project.json だけを足して同期を始められます（ほかのファイルは変えません）。元のフォルダに書かない「コピーを作って取り込む」も使えます。";
const NOT_REPO: &str = "main ブランチと origin がある Git リポジトリだけ、そのままオンにできます。スイッチはオフのままです。";
const ONBOARD: &str =
    "スイッチをオンにすると取り込みます（検査 → 確認 → サーバーに登録 → 初回送信）。";
const ONBOARD_COPY: &str =
    "元のフォルダには書き込みません。「コピーを作って取り込む」で、コピーを同期の対象にできます。";
const ONBOARD_RETRY: &str = "取り込みが途中です。スイッチをオンにすると続きから再開します。作ったファイルとサーバーのリポジトリは消していません。";
const ONBOARD_ABANDONED: &str = "取り込みを中止しました。スイッチをオンにすると続きから再開できます。作ったファイルとサーバーのリポジトリは消していません。";
const MOVED_RECORD: &str = "この場所で同期を始めた記録（.git/vcc-git-sync/real-project.json）が、別の場所のフォルダを指しているか読めません。移動かコピーされたフォルダとみなし、オンにしません。";
const USERINFO: &str = "origin の URL に認証情報が含まれています。トークンは URL に入れず、資格情報マネージャを使ってください。オンにしません。";
const BUSY: &str = "Unity が開いているか、Git の操作が途中です。切り替えません。";
const SYMLINK: &str = "シンボリックリンクのプロジェクトは切り替えません。";
const RECORD_ONLY: &str = "このPCにフォルダがありません（ALCOMの記録のみ）。スイッチは出せません。";
const MISSING: &str = "フォルダが見つかりません。";
const MISSING_PAUSED: &str = "フォルダが見つかりません（移動・削除された可能性があります）。同期を一時停止しています。「新しい場所を指定」でパスを付け替えるか、一覧から外してください。ファイルとサーバーのデータは消していません。";
const RELOCATE_ONLY_MISSING: &str =
    "フォルダが見つからない設定の行だけ、新しい場所を指定できます。";
const RELOCATE_ABSOLUTE: &str = "新しい場所は絶対パスで指定してください。";
const RELOCATE_NO_DIR: &str = "新しい場所にフォルダがありません。";
const RELOCATE_TAKEN: &str = "新しい場所は、すでに設定にある別の行です。付け替えません。";
const RELOCATE_UNKNOWN: &str =
    "設定に remote も project_id も無いため、同じプロジェクトか確かめられません。付け替えません。";
const RELOCATE_OTHER_REMOTE: &str =
    "新しい場所の origin が設定の remote と違います。別のプロジェクトなので付け替えません。";
const RELOCATE_OTHER_ID: &str = "新しい場所の .vcc-git-sync/project.json の project_id が設定と違います（または読めません）。別のプロジェクトなので付け替えません。";
const RELOCATED: &str = "新しい場所を記録しました。元の場所の行を付け替えただけで、ファイルとサーバーのデータは消していません。";
const OFF_ONLY: &str = "オフにすると自動同期を止めます。ファイル、.git、リモートは消しません。";
const ON_ONLY: &str = "オンにすると、変更の自動送信と定期的な取得を始めます。";
const ALREADY_ON: &str = "すでに同期オンです。アプリが動いている間、自動で同期します。";
const ALREADY_OFF: &str = "すでにオフです。設定は書きません。";
const TURNED_ON: &str = "同期オンを記録しました。アプリが動いている間、自動で同期します。";
const TURNED_OFF: &str = "同期オフを記録しました。ファイルも .git も消していません。";
const ADDED: &str = "手動追加を記録しました。スイッチはオフです。";
const ALREADY_ADDED: &str = "すでに手動追加されています。";
const ALREADY_LISTED: &str = "ALCOMの一覧に既にあります。設定には書きません。";
const REMOVED: &str = "設定の項目だけ外しました。フォルダと .git は残しています。ALCOM の一覧にある場合は、未同期として残ります。";
const REMOVE_WHILE_ON: &str = "先にオフにしてください。フォルダは消しません。";
const NOT_STORED: &str = "設定に無いので外せません。";
const NOT_LISTED: &str =
    "一覧にありません。先に手動追加するか、ALCOM の一覧に出してからオンにしてください。";
const CONFIG_UNREADABLE: &str = "設定ファイルを読めませんでした。書き換えません。";
const CONFIG_IN_VCC: &str = "設定ファイルを ALCOM のデータベースと同じ場所には書けません。";
const CONFIG_IN_PROJECT: &str = "設定ファイルをプロジェクトの中には書けません。";
const SECRET_REMOTE: &str = "設定の remote に認証情報が含まれているため表示しません。";

/// Where the registry reads the ALCOM list and where it writes user choices.
#[derive(Debug, Clone)]
pub struct RegistryOptions {
    pub config_path: PathBuf,
    pub vcc_root: PathBuf,
}

/// One row in the project list.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProjectRow {
    pub path: String,
    pub normalized_path: String,
    pub name: String,
    /// `alcom` or `manual`. This is the live label, not necessarily the bytes on disk.
    pub source: String,
    pub source_label: String,
    /// `unmanaged`, `enabled`, `disabled`, `missing`, or `record_only`.
    pub registration: String,
    pub list_label: String,
    /// Switch position. Missing folders and record-only rows stay off.
    pub enabled: bool,
    pub stored: bool,
    pub stored_enabled: bool,
    /// `true` only when this row may be turned on.
    ///
    /// Do not treat this as the inverse of [`Self::enabled`]. A real project
    /// where sync was not started in place, a busy Unity or Git folder, and a
    /// sandbox that is not `main` with
    /// `origin` all stay `false` here. The badge uses 「スイッチで開始」 only
    /// while this is `true`.
    pub switch_enabled: bool,
    /// Why the switch looks this way. The list shows this next to the badge.
    pub switch_reason: String,
    /// `true` when the stored flag is on and may be cleared.
    ///
    /// Independent of [`Self::switch_enabled`]. An enabled row usually has
    /// `switch_enabled == false` and `can_disable == true`. Busy Unity or Git
    /// makes both false. Clearing the flag does not delete files, `.git`, or
    /// the remote.
    pub can_disable: bool,
    pub can_remove: bool,
    pub sandbox: bool,
    /// A real project where the user started sync in place (it has a valid
    /// `.git/vcc-git-sync/real-project.json` for this path). Like
    /// [`Self::sandbox`], it lets the app write to the folder.
    pub real_project: bool,
    /// The row may be started in place now ("この場所で同期を始める"): a
    /// real Unity project with no `.git`, no sandbox mark, and no record.
    /// Only set together with `onboard == "copy"`.
    pub in_place: bool,
    pub repo_ready: bool,
    pub folder_exists: bool,
    pub record_only: bool,
    /// Stored or on-disk origin, omitted when the URL contains userinfo.
    pub remote: Option<String>,
    /// `.vcc-git-sync/project.json` id when the folder has a valid one.
    pub project_id: Option<String>,
    /// What turning the switch on starts instead of a plain flag (M4):
    /// `onboard` (import this sandbox), `copy` (a real folder: copy it, then
    /// import the copy; or start in place when [`Self::in_place`]), `retry`
    /// (continue a stopped import), or empty.
    pub onboard: String,
    /// Unsent commits kept on this PC, as counted when the switch was turned
    /// off (DESIGN §10A.5). Only for switched-off rows; read from a file, no Git.
    pub unpushed: u32,
    /// A lock release from the switch-off is still waiting for the server.
    pub release_pending: bool,
    /// The stored folder is gone and a new location may be given (§10A.6).
    pub can_relocate: bool,
}

/// What the switch-off left on this PC, kept in `.git/vcc-git-sync/switch-off.json`.
///
/// The list shows it while the switch is off without running Git (T13).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct OffRecord {
    pub unpushed: u32,
    pub last_commit_at: Option<String>,
    pub at: String,
}

fn off_record_path(project: &Path) -> PathBuf {
    project
        .join(".git")
        .join("vcc-git-sync")
        .join("switch-off.json")
}

/// Save what the switch-off left. Only inside `.git/vcc-git-sync/`.
pub fn write_off_record(project: &Path, record: &OffRecord) -> Result<()> {
    let path = off_record_path(project);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
    }
    let text = serde_json::to_string_pretty(record)?;
    fs::write(&path, format!("{text}\n")).map_err(|err| Error::io(&path, err))
}

pub fn read_off_record(project: &Path) -> Option<OffRecord> {
    let text = fs::read_to_string(off_record_path(project)).ok()?;
    serde_json::from_str(&text).ok()
}

/// One config row, without reading the ALCOM list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredProject {
    pub path: PathBuf,
    pub enabled: bool,
}

/// The rows of `config.toml` only. Does not read the ALCOM database or run Git.
pub fn stored_projects(options: &RegistryOptions) -> Result<Vec<StoredProject>> {
    let loaded = load_config(&options.config_path)?;
    Ok(loaded
        .rows
        .iter()
        .map(|row| StoredProject {
            path: PathBuf::from(stored_path(row)),
            enabled: row.table.get_flag("enabled").unwrap_or(false),
        })
        .collect())
}

/// Registry switch summary. Actual sync status comes from AppService.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TraySummary {
    pub label: String,
    pub detail: String,
    pub enabled_count: usize,
}

/// Merged ALCOM list and user choices.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RegistryReport {
    pub config_path: String,
    pub vcc_root: String,
    pub message: String,
    pub used_source: Option<String>,
    pub warnings: Vec<String>,
    pub projects: Vec<ProjectRow>,
    pub tray: TraySummary,
    pub config_readable: bool,
    pub config_writable: bool,
}

/// Result of add, remove, enable, or disable.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MutationReport {
    pub message: String,
    pub changed: bool,
    pub project: Option<ProjectRow>,
    pub registry: RegistryReport,
}

#[derive(Clone)]
struct Stored {
    key: String,
    table: ProjectTable,
}

struct Loaded {
    document: Document,
    rows: Vec<Stored>,
    readable: bool,
    detail: Option<String>,
}

#[derive(Clone)]
struct Document {
    pieces: Vec<Piece>,
}

#[derive(Clone)]
enum Piece {
    Text(String),
    Project(ProjectTable),
}

#[derive(Clone)]
struct ProjectTable {
    items: Vec<Item>,
}

#[derive(Clone)]
enum Item {
    Raw(String),
    Text { key: String, value: String },
    Flag { key: String, value: bool },
}

struct FolderFacts {
    symlink: bool,
    directory: bool,
    busy: bool,
    sandbox: bool,
    real_project: bool,
    in_place: bool,
    repo_ready: bool,
    origin: Option<String>,
    repo_reason: Option<String>,
    mark_reason: Option<String>,
    project_id: Option<String>,
    onboard: Option<&'static str>,
    journal_state: Option<String>,
}

impl FolderFacts {
    /// The app may write here: a marked sandbox or a real project started
    /// in place.
    fn sync_target(&self) -> bool {
        self.sandbox || self.real_project
    }

    fn absent(reason: &str, symlink: bool) -> Self {
        Self {
            symlink,
            directory: false,
            busy: false,
            sandbox: false,
            real_project: false,
            in_place: false,
            repo_ready: false,
            origin: None,
            repo_reason: Some(reason.to_string()),
            mark_reason: None,
            project_id: None,
            onboard: None,
            journal_state: None,
        }
    }
}

/// Platform config path. The directory is not created.
pub fn default_config_path() -> PathBuf {
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local)
                    .join("vcc-git-sync")
                    .join("config.toml");
            }
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("vcc-git-sync").join("config.toml");
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("vcc-git-sync")
        .join("config.toml")
}

/// Explicit paths win. Empty environment variables are ignored.
pub fn registry_options(config: Option<&Path>, vcc_root: Option<&Path>) -> RegistryOptions {
    RegistryOptions {
        config_path: config
            .map(Path::to_path_buf)
            .or_else(|| env_path("VCC_GIT_SYNC_CONFIG"))
            .unwrap_or_else(default_config_path),
        vcc_root: vcc_root
            .map(Path::to_path_buf)
            .or_else(|| env_path("VCC_GIT_SYNC_VCC_ROOT"))
            .unwrap_or_else(catalog::default_vcc_root),
    }
}

/// `started-here.json` next to `config.toml`: the folders where this PC
/// started sync in place. The record inside a folder
/// (`.git/vcc-git-sync/real-project.json`) counts only for a folder listed
/// here or kept as a row of `config.toml`; a folder received from someone
/// else can carry the record, but not this PC's config.
pub fn started_here_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("started-here.json")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StartedHere {
    v: u32,
    paths: Vec<String>,
}

fn started_here_trusted(config_path: &Path) -> HashSet<String> {
    fs::read(started_here_path(config_path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<StartedHere>(&bytes).ok())
        .filter(|record| record.v == 1)
        .map(|record| record.paths.into_iter().collect())
        .unwrap_or_default()
}

/// Remember that the user starts sync in place at `project` on this PC.
/// Called by the "start sync here" operation before it writes the record
/// inside the folder (and so before a stopped start needs a retry).
pub fn record_started_here(options: &RegistryOptions, project: &Path) -> Result<()> {
    reject_config_location(&options.config_path, &options.vcc_root)?;
    reject_config_inside_project(&options.config_path, project)?;
    let key = path_key(project).map_err(|_| Error::message(NOT_LISTED))?;
    let path = started_here_path(&options.config_path);
    let mut record = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<StartedHere>(&bytes).ok())
        .filter(|record| record.v == 1)
        .unwrap_or_default();
    if record.paths.contains(&key) {
        return Ok(());
    }
    record.v = 1;
    record.paths.push(key);
    if let Some(dir) = path.parent() {
        crate::pathsafe::create_real_dir(dir)?;
    }
    let mut text = serde_json::to_string_pretty(&record)?;
    text.push('\n');
    crate::pathsafe::replace_file(&path, text.as_bytes())
}

/// Read the ALCOM list and merge it with user choices. Does not write.
pub fn list_registry(options: &RegistryOptions) -> Result<RegistryReport> {
    let loaded = load_config(&options.config_path)?;
    compose(options, &loaded)
}

/// Record the switch. On does not start sync. Off does not delete anything.
pub fn set_enabled(
    options: &RegistryOptions,
    project: &Path,
    enabled: bool,
) -> Result<MutationReport> {
    let loaded = require_writable(options)?;
    reject_config_inside_project(&options.config_path, project)?;
    let report = compose(options, &loaded)?;
    let Some(row) = find_row(&report, project) else {
        return Err(Error::message(NOT_LISTED));
    };
    if row.stored_enabled == enabled {
        let message = if enabled { ALREADY_ON } else { ALREADY_OFF };
        return Ok(MutationReport {
            message: message.to_string(),
            changed: false,
            project: Some(row),
            registry: report,
        });
    }
    if enabled {
        if !row.switch_enabled {
            return Err(Error::message(row.switch_reason));
        }
    } else if !row.can_disable {
        return Err(Error::message(row.switch_reason));
    }
    let in_catalog = report_source_is_catalog(&row);
    let mut document = loaded.document;
    if enabled {
        let facts = inspect_folder(project, true)?;
        let origin = facts.origin.ok_or_else(|| Error::message(NOT_REPO))?;
        if let Some(table) = document.project_mut(&row.normalized_path) {
            fill_enabled(table, &row, &origin, in_catalog);
        } else {
            document
                .pieces
                .push(Piece::Project(new_enabled_table(&row, &origin, in_catalog)));
        }
    } else if let Some(table) = document.project_mut(&row.normalized_path) {
        table.set_flag("enabled", false);
        if in_catalog {
            table.set_text("source", SOURCE_ALCOM);
        }
    } else {
        return Ok(MutationReport {
            message: ALREADY_OFF.to_string(),
            changed: false,
            project: Some(row),
            registry: report,
        });
    }
    let loaded = finish_save(&options.config_path, document)?;
    let registry = compose(options, &loaded)?;
    let project_row = find_row(&registry, project);
    Ok(MutationReport {
        message: if enabled { TURNED_ON } else { TURNED_OFF }.to_string(),
        changed: true,
        project: project_row,
        registry,
    })
}

/// Remember a sandbox folder as a manual project. The switch stays off.
pub fn add_manual(options: &RegistryOptions, project: &Path) -> Result<MutationReport> {
    let loaded = require_writable(options)?;
    reject_config_inside_project(&options.config_path, project)?;
    let probe = list_projects(&ListOptions {
        root: options.vcc_root.clone(),
        manual: vec![project.to_path_buf()],
    })?;
    if let Some(rejected) = probe
        .manual_rejected
        .iter()
        .find(|item| same_target(project, &item.path, &item.path))
    {
        let message = if rejected.reason.contains("すでに一覧") {
            ALREADY_LISTED
        } else {
            rejected.reason.as_str()
        };
        return Err(Error::message(message));
    }
    let Some(listed) = probe.projects.iter().find(|item| {
        item.origin == SOURCE_MANUAL && same_target(project, &item.path, &item.normalized_path)
    }) else {
        return Err(Error::message("フォルダを手動追加できません。"));
    };
    if !sandbox_is_marked(project)? {
        return Err(Error::message(SANDBOX_ONLY));
    }
    if loaded.rows.iter().any(|row| {
        let path = stored_path(row);
        row.key == listed.normalized_path || same_target(project, &path, &row.key)
    }) {
        return Err(Error::message(ALREADY_ADDED));
    }
    let mut document = loaded.document;
    document
        .pieces
        .push(Piece::Project(new_manual_table(listed)));
    let loaded = finish_save(&options.config_path, document)?;
    let registry = compose(options, &loaded)?;
    Ok(MutationReport {
        message: ADDED.to_string(),
        changed: true,
        project: find_row(&registry, project),
        registry,
    })
}

/// Delete one config row. The project directory, Git data, and remote stay.
pub fn remove_config(options: &RegistryOptions, project: &Path) -> Result<MutationReport> {
    let loaded = require_writable(options)?;
    reject_config_inside_project(&options.config_path, project)?;
    let key = path_key(project).map_err(|_| Error::message(NOT_STORED))?;
    let Some(index) = loaded.rows.iter().position(|row| {
        let path = stored_path(row);
        row.key == key || same_target(project, &path, &row.key)
    }) else {
        return Err(Error::message(NOT_STORED));
    };
    let stored_key = loaded.rows[index].key.clone();
    let stored_enabled = loaded.rows[index]
        .table
        .get_flag("enabled")
        .unwrap_or(false);
    let folder_exists = project_dir_exists(project);
    if stored_enabled && folder_exists {
        return Err(Error::message(REMOVE_WHILE_ON));
    }
    let mut document = loaded.document;
    document.remove_project(&stored_key);
    let loaded = finish_save(&options.config_path, document)?;
    let registry = compose(options, &loaded)?;
    Ok(MutationReport {
        message: REMOVED.to_string(),
        changed: true,
        project: find_row(&registry, project),
        registry,
    })
}

/// Point a stored row whose folder is gone at a new folder (DESIGN §10A.6).
///
/// The new folder must be the same project: a marked sandbox (or a real
/// project started in place at that very path) on `main` whose
/// `origin` matches the stored `remote`, and whose `.vcc-git-sync/project.json`
/// matches the stored `project_id` when one is stored. Only the `path` of the
/// row changes (and a missing `project_id` is filled in). The switch keeps
/// its position, so an enabled row resumes syncing at the new place. Nothing
/// is deleted, and the ALCOM database is not written.
pub fn relocate(
    options: &RegistryOptions,
    project: &Path,
    new_path: &Path,
) -> Result<MutationReport> {
    let loaded = require_writable(options)?;
    if !new_path.is_absolute() {
        return Err(Error::message(RELOCATE_ABSOLUTE));
    }
    reject_config_inside_project(&options.config_path, new_path)?;
    let report = compose(options, &loaded)?;
    let Some(row) = find_row(&report, project) else {
        return Err(Error::message(NOT_LISTED));
    };
    if !row.can_relocate {
        return Err(Error::message(RELOCATE_ONLY_MISSING));
    }
    let Some(stored) = loaded.rows.iter().find(|r| r.key == row.normalized_path) else {
        return Err(Error::message(NOT_STORED));
    };
    let facts = inspect_folder(new_path, true)?;
    if facts.symlink {
        return Err(Error::message(SYMLINK));
    }
    if !facts.directory {
        return Err(Error::message(RELOCATE_NO_DIR));
    }
    let new_key = path_key(new_path).map_err(|_| Error::message(RELOCATE_NO_DIR))?;
    if loaded
        .rows
        .iter()
        .any(|other| other.key == new_key || same_target(new_path, &stored_path(other), &other.key))
    {
        return Err(Error::message(RELOCATE_TAKEN));
    }
    if facts.busy {
        return Err(Error::message(BUSY));
    }
    if let Some(reason) = facts.mark_reason.as_deref() {
        return Err(Error::message(reason));
    }
    if !facts.sync_target() {
        return Err(Error::message(NOT_STARTED));
    }
    if !facts.repo_ready {
        return Err(Error::message(
            facts.repo_reason.as_deref().unwrap_or(NOT_REPO),
        ));
    }
    let origin = facts
        .origin
        .clone()
        .ok_or_else(|| Error::message(NOT_REPO))?;
    let stored_id = stored.table.get_text("project_id");
    let remote = stored_remote(stored);
    if remote.is_none() && stored_id.is_none() {
        return Err(Error::message(RELOCATE_UNKNOWN));
    }
    if let Some(remote) = &remote {
        if !same_remote(remote, &origin) {
            return Err(Error::message(RELOCATE_OTHER_REMOTE));
        }
    }
    if let Some(id) = &stored_id {
        if facts.project_id.as_deref() != Some(id.as_str()) {
            return Err(Error::message(RELOCATE_OTHER_ID));
        }
    }
    let stored_key = stored.key.clone();
    let mut document = loaded.document;
    let Some(table) = document.project_mut(&stored_key) else {
        return Err(Error::message(NOT_STORED));
    };
    table.set_text("path", &new_path.display().to_string());
    if stored_id.is_none() {
        if let Some(id) = &facts.project_id {
            table.set_text("project_id", id);
        }
    }
    let loaded = finish_save(&options.config_path, document)?;
    let registry = compose(options, &loaded)?;
    let project_row = find_row(&registry, new_path);
    let message = if project_row.as_ref().is_some_and(|row| row.enabled) {
        format!("{RELOCATED}同期を再開します。")
    } else {
        RELOCATED.to_string()
    };
    Ok(MutationReport {
        message,
        changed: true,
        project: project_row,
        registry,
    })
}

/// Tray text derived from a report. Zero enabled projects stay 「停止中」.
pub fn tray_summary(projects: &[ProjectRow]) -> TraySummary {
    let enabled_count = projects
        .iter()
        .filter(|row| row.registration == "enabled")
        .count();
    if enabled_count == 0 {
        TraySummary {
            label: "停止中".to_string(),
            detail: "同期オンのプロジェクトはありません。自動の取得・送信は行いません。"
                .to_string(),
            enabled_count: 0,
        }
    } else {
        TraySummary {
            label: format!("同期オン {enabled_count} 件"),
            detail: "変更を自動で送り、定期的に取得します。".to_string(),
            enabled_count,
        }
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn require_writable(options: &RegistryOptions) -> Result<Loaded> {
    reject_config_location(&options.config_path, &options.vcc_root)?;
    let loaded = load_config(&options.config_path)?;
    if !loaded.readable {
        return Err(Error::message(CONFIG_UNREADABLE));
    }
    Ok(loaded)
}

fn reject_config_location(config: &Path, vcc_root: &Path) -> Result<()> {
    if paths_overlap(config, vcc_root)? {
        return Err(Error::message(CONFIG_IN_VCC));
    }
    let name = config
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name.eq_ignore_ascii_case("vrc-get.db")
        || name.eq_ignore_ascii_case("vcc.litedb")
        || name.eq_ignore_ascii_case("settings.json")
    {
        return Err(Error::message(
            "ALCOM のデータベース自体は設定ファイルにしません。",
        ));
    }
    Ok(())
}

fn reject_config_inside_project(config: &Path, project: &Path) -> Result<()> {
    if paths_overlap(config, project)? {
        return Err(Error::message(CONFIG_IN_PROJECT));
    }
    Ok(())
}

fn load_config(path: &Path) -> Result<Loaded> {
    if !path.exists() {
        return Ok(empty_loaded());
    }
    let text = fs::read_to_string(path).map_err(|err| Error::io(path, err))?;
    if text.trim().is_empty() {
        return Ok(empty_loaded());
    }
    match parse_document(&text) {
        Ok(document) => match rows_of(&document) {
            Ok(rows) => Ok(Loaded {
                document,
                rows,
                readable: true,
                detail: None,
            }),
            Err(detail) => Ok(unreadable(&detail)),
        },
        Err(detail) => Ok(unreadable(&detail)),
    }
}

fn empty_loaded() -> Loaded {
    Loaded {
        document: Document { pieces: Vec::new() },
        rows: Vec::new(),
        readable: true,
        detail: None,
    }
}

fn unreadable(detail: &str) -> Loaded {
    Loaded {
        document: Document { pieces: Vec::new() },
        rows: Vec::new(),
        readable: false,
        detail: Some(detail.to_string()),
    }
}

fn finish_save(path: &Path, document: Document) -> Result<Loaded> {
    let rows = rows_of(&document).map_err(Error::message)?;
    atomic_write(path, document.render().as_bytes())?;
    Ok(Loaded {
        document,
        rows,
        readable: true,
        detail: None,
    })
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
        }
    }
    let tmp = sibling(path, ".writing");
    let bak = sibling(path, ".bak");
    fs::write(&tmp, bytes).map_err(|err| Error::io(&tmp, err))?;
    if !path.exists() {
        return fs::rename(&tmp, path).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            Error::io(path, err)
        });
    }
    let _ = fs::remove_file(&bak);
    if let Err(err) = fs::rename(path, &bak) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::io(path, err));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::rename(&bak, path);
        return Err(Error::io(path, err));
    }
    let _ = fs::remove_file(&bak);
    Ok(())
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    path.with_file_name(format!("{name}{suffix}"))
}

fn compose(options: &RegistryOptions, loaded: &Loaded) -> Result<RegistryReport> {
    let mut warnings = Vec::new();
    let mut config_writable = loaded.readable;
    if let Some(detail) = &loaded.detail {
        warnings.push(detail.clone());
    }
    if paths_overlap(&options.config_path, &options.vcc_root)? {
        config_writable = false;
        warnings.push(CONFIG_IN_VCC.to_string());
    }
    let catalog = list_projects(&ListOptions {
        root: options.vcc_root.clone(),
        manual: Vec::new(),
    })?;
    warnings.extend(catalog.warnings.iter().cloned());
    for row in &loaded.rows {
        if stored_remote(row).is_some_and(|remote| remote_has_userinfo(&remote)) {
            warnings.push(SECRET_REMOTE.to_string());
        }
    }

    let started = started_here_trusted(&options.config_path);
    let mut projects = Vec::new();
    let mut used = vec![false; loaded.rows.len()];
    for listed in &catalog.projects {
        let stored_index = loaded
            .rows
            .iter()
            .position(|row| row.key == listed.normalized_path);
        if let Some(index) = stored_index {
            used[index] = true;
        }
        let stored = stored_index.map(|index| &loaded.rows[index]);
        projects.push(build_row(listed, stored, &started)?);
    }
    for (index, stored) in loaded.rows.iter().enumerate() {
        if used[index] {
            continue;
        }
        projects.push(build_stored_only(stored)?);
    }
    projects.sort_by(|left, right| {
        left.normalized_path
            .cmp(&right.normalized_path)
            .then(left.path.cmp(&right.path))
    });
    let tray = tray_summary(&projects);
    Ok(RegistryReport {
        config_path: options.config_path.display().to_string(),
        vcc_root: options.vcc_root.display().to_string(),
        message: catalog.message,
        used_source: catalog.used_source,
        warnings,
        projects,
        tray,
        config_readable: loaded.readable,
        config_writable,
    })
}

fn build_row(
    listed: &ListedProject,
    stored: Option<&Stored>,
    started: &HashSet<String>,
) -> Result<ProjectRow> {
    let path = PathBuf::from(&listed.path);
    let trusted = stored.is_some() || started.contains(&listed.normalized_path);
    let facts = if listed.record_only {
        missing_facts()
    } else {
        inspect_folder(&path, trusted)?
    };
    let stored_enabled = stored
        .and_then(|row| row.table.get_flag("enabled"))
        .unwrap_or(false);
    Ok(finish_row(RowDraft {
        path: &listed.path,
        normalized_path: &listed.normalized_path,
        name: listed
            .display_name
            .clone()
            .or_else(|| stored.and_then(|row| row.table.get_text("name")))
            .unwrap_or_else(|| folder_name(&listed.path)),
        source: SOURCE_ALCOM,
        source_label: "ALCOM",
        stored: stored.is_some(),
        stored_enabled,
        record_only: listed.record_only,
        facts,
        stored_row: stored,
    }))
}

fn build_stored_only(stored: &Stored) -> Result<ProjectRow> {
    let path = stored_path(stored);
    // A row in this PC's config is this PC's own record of the folder.
    let facts = inspect_folder(Path::new(&path), true)?;
    let stored_source = stored
        .table
        .get_text("source")
        .unwrap_or_else(|| SOURCE_MANUAL.to_string());
    let (source, label) = if stored_source == SOURCE_ALCOM {
        (SOURCE_ALCOM, "ALCOMの一覧にありません")
    } else {
        (SOURCE_MANUAL, "手動")
    };
    let stored_enabled = stored.table.get_flag("enabled").unwrap_or(false);
    Ok(finish_row(RowDraft {
        path: &path,
        normalized_path: &stored.key,
        name: stored
            .table
            .get_text("name")
            .unwrap_or_else(|| folder_name(&path)),
        source,
        source_label: label,
        stored: true,
        stored_enabled,
        record_only: false,
        facts,
        stored_row: Some(stored),
    }))
}

struct RowDraft<'a> {
    path: &'a str,
    normalized_path: &'a str,
    name: String,
    source: &'a str,
    source_label: &'a str,
    stored: bool,
    stored_enabled: bool,
    record_only: bool,
    facts: FolderFacts,
    stored_row: Option<&'a Stored>,
}

fn finish_row(draft: RowDraft<'_>) -> ProjectRow {
    let RowDraft {
        path,
        normalized_path,
        name,
        source,
        source_label,
        stored,
        stored_enabled,
        record_only,
        facts,
        stored_row,
    } = draft;
    let folder_exists = facts.directory && !facts.symlink && !record_only;
    let enabled = stored_enabled && folder_exists;
    // `switch_enabled` means "may turn on". Turning off uses `can_disable`.
    let switch_enabled = folder_exists
        && !stored_enabled
        && !facts.busy
        && facts.mark_reason.is_none()
        && facts.sync_target()
        && facts.repo_ready;
    let can_disable = stored_enabled && !facts.busy;
    let can_remove = stored && (!stored_enabled || !folder_exists);
    let (registration, list_label) = if record_only {
        (
            "record_only",
            "このPCにフォルダがありません（ALCOMの記録のみ）",
        )
    } else if facts.symlink {
        (if stored { "disabled" } else { "unmanaged" }, SYMLINK)
    } else if !folder_exists && stored_enabled {
        ("missing", "一時停止（フォルダなし）")
    } else if !folder_exists {
        ("missing", "フォルダが見つかりません")
    } else if enabled {
        ("enabled", "同期オン（自動同期）")
    } else if facts.onboard == Some("retry") {
        if facts.journal_state.as_deref() == Some(crate::onboard::STATE_ABANDONED) {
            ("onboarding", "取り込みを中止（スイッチで再開できます）")
        } else {
            ("onboarding", "取り込み途中（スイッチで再開）")
        }
    } else if stored {
        ("disabled", "同期オフ")
    } else if facts.onboard == Some("onboard") && !facts.busy {
        ("unmanaged", "未同期（スイッチで取り込み）")
    } else if facts.onboard == Some("copy") && facts.in_place && !facts.busy {
        (
            "unmanaged",
            "未同期（この場所で同期を始めるか、コピーを作って取り込めます）",
        )
    } else if facts.onboard == Some("copy") && !facts.busy {
        ("unmanaged", "未同期（コピーを作って取り込めます）")
    } else if switch_enabled {
        ("unmanaged", "未同期（スイッチで開始）")
    } else {
        ("unmanaged", "未同期（このままではオンにできません）")
    };
    let switch_reason = if record_only {
        RECORD_ONLY
    } else if facts.symlink {
        SYMLINK
    } else if !folder_exists && stored {
        MISSING_PAUSED
    } else if !folder_exists {
        MISSING
    } else if facts.busy {
        BUSY
    } else if let Some(reason) = facts.mark_reason.as_deref() {
        reason
    } else if enabled {
        OFF_ONLY
    } else if facts.onboard == Some("retry") {
        if facts.journal_state.as_deref() == Some(crate::onboard::STATE_ABANDONED) {
            ONBOARD_ABANDONED
        } else {
            ONBOARD_RETRY
        }
    } else if facts.onboard == Some("onboard") {
        ONBOARD
    } else if facts.onboard == Some("copy") && facts.in_place {
        ONBOARD_IN_PLACE
    } else if facts.onboard == Some("copy") {
        ONBOARD_COPY
    } else if !facts.sync_target() {
        NOT_STARTED
    } else if !facts.repo_ready {
        facts.repo_reason.as_deref().unwrap_or(NOT_REPO)
    } else {
        ON_ONLY
    };
    let remote = safe_remote(stored_row, &facts);
    let switched_off = stored && !stored_enabled && folder_exists && registration == "disabled";
    let (unpushed, release_pending) = if switched_off {
        (
            read_off_record(Path::new(path)).map_or(0, |record| record.unpushed),
            crate::engine::release_pending_on_disk(Path::new(path)),
        )
    } else {
        (0, false)
    };
    let mut list_label = list_label.to_string();
    if switched_off && unpushed > 0 {
        list_label = format!("同期オフ・未送信 {unpushed} 件（このPCに保持）");
    }
    if release_pending {
        list_label.push_str("・ロック解放待ち");
    }
    let onboard = if folder_exists && !facts.busy && !enabled {
        facts.onboard.unwrap_or("")
    } else {
        ""
    };
    let in_place = onboard == "copy" && facts.in_place;
    ProjectRow {
        path: path.to_string(),
        normalized_path: normalized_path.to_string(),
        name,
        source: source.to_string(),
        source_label: source_label.to_string(),
        registration: registration.to_string(),
        list_label,
        enabled,
        stored,
        stored_enabled,
        switch_enabled,
        switch_reason: switch_reason.to_string(),
        can_disable,
        can_remove,
        sandbox: facts.sandbox,
        real_project: facts.real_project,
        in_place,
        repo_ready: facts.repo_ready,
        folder_exists,
        record_only,
        remote,
        project_id: facts.project_id.clone(),
        onboard: onboard.to_string(),
        unpushed,
        release_pending,
        can_relocate: stored && !folder_exists && !record_only && !facts.symlink,
    }
}

fn safe_remote(stored: Option<&Stored>, facts: &FolderFacts) -> Option<String> {
    if let Some(remote) = stored.and_then(stored_remote) {
        if !remote_has_userinfo(&remote) {
            return Some(remote);
        }
        return None;
    }
    facts.origin.clone()
}

fn missing_facts() -> FolderFacts {
    FolderFacts::absent(RECORD_ONLY, false)
}

/// `trust_record`: whether an in-place start record inside the folder may
/// make it a sync target. Only this PC's own config can say so
/// ([`started_here_trusted`]): a received folder can carry the record.
fn inspect_folder(path: &Path, trust_record: bool) -> Result<FolderFacts> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FolderFacts::absent(MISSING, false));
        }
        Err(err) => return Err(Error::io(path, err)),
    };
    if meta.file_type().is_symlink() {
        return Ok(FolderFacts::absent(SYMLINK, true));
    }
    if !meta.is_dir() {
        return Ok(FolderFacts::absent("フォルダではありません。", false));
    }
    let busy = is_busy(path);
    let (sandbox, mut mark_reason) = match sandbox_is_marked(path) {
        Ok(marked) => (marked, None),
        Err(err) => (false, Some(err.to_string())),
    };
    // Only read when there is no sandbox mark: a mark always wins.
    let real_project = if sandbox || mark_reason.is_some() {
        false
    } else {
        match crate::sandbox::real_project_record(path) {
            Ok(record) => record.is_some() && trust_record,
            Err(_) => {
                mark_reason = Some(MOVED_RECORD.to_string());
                false
            }
        }
    };
    let target = sandbox || real_project;
    let (repo_ready, origin, mut repo_reason) = inspect_repo(path);
    let journal = crate::onboard::read_journal(path).filter(crate::onboard::Journal::pending);
    let unity = path.join("Assets").is_dir()
        && path
            .join("ProjectSettings")
            .join("ProjectVersion.txt")
            .is_file();
    let onboard = if journal.is_some() && target {
        Some("retry")
    } else if !unity || repo_ready || mark_reason.is_some() || !onboardable_repo(path) {
        None
    } else if target {
        Some("onboard")
    } else {
        Some("copy")
    };
    // In place only where the start would create `.git` itself.
    let in_place = onboard == Some("copy") && fs::symlink_metadata(path.join(".git")).is_err();
    if journal.is_some() {
        // A half-made import has an origin but no main to sync yet.
        repo_reason = Some(ONBOARD_RETRY.to_string());
    }
    Ok(FolderFacts {
        symlink: false,
        directory: true,
        busy,
        sandbox,
        real_project,
        in_place,
        repo_ready: repo_ready && mark_reason.is_none() && journal.is_none(),
        origin,
        repo_reason,
        mark_reason,
        project_id: crate::onboard::read_marker(path).map(|marker| marker.project_id),
        onboard,
        journal_state: journal.map(|j| j.state),
    })
}

fn inspect_repo(path: &Path) -> (bool, Option<String>, Option<String>) {
    let git = path.join(".git");
    let meta = match fs::symlink_metadata(&git) {
        Ok(meta) => meta,
        Err(_) => return (false, None, Some(NOT_REPO.to_string())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return (false, None, Some(NOT_REPO.to_string()));
    }
    let head = fs::read_to_string(git.join("HEAD")).unwrap_or_default();
    let head = head.lines().next().unwrap_or("").trim();
    if head != "ref: refs/heads/main" {
        return (false, None, Some(NOT_REPO.to_string()));
    }
    let config = fs::read_to_string(git.join("config")).unwrap_or_default();
    let Some(origin) = origin_url(&config) else {
        return (false, None, Some(NOT_REPO.to_string()));
    };
    // Apostrophes stay in the value, so look inside them before copying it.
    if remote_has_userinfo(&origin) || remote_has_userinfo(origin.trim_matches('\'')) {
        return (false, None, Some(USERINFO.to_string()));
    }
    (true, Some(origin), None)
}

/// No `.git`, or a `.git` folder on `main` with no `origin` (§10A.4 A 3).
fn onboardable_repo(path: &Path) -> bool {
    let git = path.join(".git");
    let meta = match fs::symlink_metadata(&git) {
        Ok(meta) => meta,
        Err(_) => return true,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let head = fs::read_to_string(git.join("HEAD")).unwrap_or_default();
    if head.lines().next().unwrap_or("").trim() != "ref: refs/heads/main" {
        return false;
    }
    let config = fs::read_to_string(git.join("config")).unwrap_or_default();
    origin_url(&config).is_none() && !config.contains("[remote \"origin\"]")
}

fn origin_url(text: &str) -> Option<String> {
    let mut in_origin = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(header) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            let header = header.trim();
            in_origin = header.eq_ignore_ascii_case("remote \"origin\"")
                || header.eq_ignore_ascii_case("remote 'origin'");
            continue;
        }
        if !in_origin {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != "url" {
            continue;
        }
        let value = unescape_git_config_value(value.trim())?;
        if value.is_empty() || value.chars().any(|ch| ch.is_control()) {
            return None;
        }
        return Some(value);
    }
    None
}

/// Decode one Git config value the way `git config --get` returns it.
///
/// `"` toggles quoting anywhere in the value, and `#` or `;` outside quotes
/// starts a comment. Only `"` quotes: `'` is an ordinary character. Git writes
/// one backslash as `\\`, so copying the file text into TOML would escape it
/// twice. A continuation line, an open quote, or an unknown escape returns
/// `None`, and the folder stays off.
fn unescape_git_config_value(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut kept = 0;
    let mut quoted = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if !quoted {
            if matches!(ch, ' ' | '\t' | '\r') {
                if !out.is_empty() {
                    out.push(ch);
                }
                continue;
            }
            if matches!(ch, '#' | ';') {
                break;
            }
        }
        match ch {
            '"' => quoted = !quoted,
            '\\' => match chars.next()? {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'b' => out.push('\u{0008}'),
                _ => return None,
            },
            other => out.push(other),
        }
        kept = out.len();
    }
    if quoted {
        return None;
    }
    out.truncate(kept);
    Some(out)
}

fn is_busy(path: &Path) -> bool {
    const FILES: &[&str] = &[
        ".git/index.lock",
        ".git/MERGE_HEAD",
        ".git/CHERRY_PICK_HEAD",
        ".git/REVERT_HEAD",
        ".git/BISECT_LOG",
    ];
    const DIRS: &[&str] = &[".git/rebase-merge", ".git/rebase-apply"];
    FILES.iter().any(|rel| exists_any(&path.join(rel)))
        || DIRS.iter().any(|rel| exists_any(&path.join(rel)))
        || exists_any(&path.join("Temp").join("UnityLockfile"))
}

fn exists_any(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn sandbox_is_marked(dest: &Path) -> Result<bool> {
    let mark_path = match sandbox_mark_path(dest) {
        Ok(path) => path,
        Err(_) => return Ok(false),
    };
    let text = match fs::read_to_string(&mark_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(Error::io(&mark_path, err)),
    };
    let mark: SandboxMark = serde_json::from_str(crate::strip_bom(&text)).map_err(|_| {
        Error::message("サンドボックスの印が読めません。このフォルダはオンにしません。")
    })?;
    if !same_path(dest, Path::new(&mark.dest))? {
        return Err(Error::message(
            "サンドボックスの印が別のフォルダを指しています。オンにしません。",
        ));
    }
    if mark.source_is_folder() && paths_overlap(Path::new(&mark.source), dest)? {
        return Err(Error::safety(
            "sandbox mark overlaps the project; refusing to use it",
        ));
    }
    Ok(true)
}

fn project_dir_exists(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn find_row(report: &RegistryReport, project: &Path) -> Option<ProjectRow> {
    report
        .projects
        .iter()
        .find(|row| same_target(project, &row.path, &row.normalized_path))
        .cloned()
}

fn same_target(user: &Path, row_path: &str, row_key: &str) -> bool {
    if let Ok(key) = path_key(user) {
        if key == row_key {
            return true;
        }
    }
    same_path(user, Path::new(row_path)).unwrap_or(false)
}

fn report_source_is_catalog(row: &ProjectRow) -> bool {
    row.source == SOURCE_ALCOM && row.source_label == "ALCOM"
}

fn new_manual_table(listed: &ListedProject) -> ProjectTable {
    let mut table = ProjectTable { items: Vec::new() };
    table.set_text("path", &listed.path);
    table.set_flag("enabled", false);
    table.set_text("source", SOURCE_MANUAL);
    if let Some(name) = &listed.display_name {
        table.set_text("name", name);
    }
    table
}

fn new_enabled_table(row: &ProjectRow, origin: &str, in_catalog: bool) -> ProjectTable {
    let mut table = ProjectTable { items: Vec::new() };
    fill_enabled(&mut table, row, origin, in_catalog);
    table
}

fn fill_enabled(table: &mut ProjectTable, row: &ProjectRow, origin: &str, in_catalog: bool) {
    table.set_text("path", &row.path);
    table.set_flag("enabled", true);
    table.set_text(
        "source",
        if in_catalog {
            SOURCE_ALCOM
        } else {
            SOURCE_MANUAL
        },
    );
    table.set_text("remote", origin);
    table.set_text("branch", "main");
    if let Some(id) = &row.project_id {
        table.set_text("project_id", id);
    }
    if !row.name.is_empty() {
        table.set_text("name", &row.name);
    }
}

fn stored_path(row: &Stored) -> String {
    row.table.get_text("path").unwrap_or_default()
}

fn stored_remote(row: &Stored) -> Option<String> {
    row.table.get_text("remote")
}

impl Document {
    fn render(&self) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Project(table) => {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&table.render());
                }
            }
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    fn project_mut(&mut self, key: &str) -> Option<&mut ProjectTable> {
        for piece in &mut self.pieces {
            if let Piece::Project(table) = piece {
                if table.path_key().as_deref() == Some(key) {
                    return Some(table);
                }
            }
        }
        None
    }

    fn remove_project(&mut self, key: &str) {
        self.pieces.retain(|piece| match piece {
            Piece::Project(table) => table.path_key().as_deref() != Some(key),
            Piece::Text(_) => true,
        });
    }
}

impl ProjectTable {
    fn render(&self) -> String {
        let mut out = String::from("[[project]]\n");
        for item in &self.items {
            match item {
                Item::Raw(line) => {
                    out.push_str(line);
                    out.push('\n');
                }
                Item::Text { key, value } => {
                    out.push_str(key);
                    out.push_str(" = ");
                    out.push_str(&render_string(value));
                    out.push('\n');
                }
                Item::Flag { key, value } => {
                    out.push_str(key);
                    out.push_str(" = ");
                    out.push_str(if *value { "true" } else { "false" });
                    out.push('\n');
                }
            }
        }
        out
    }

    fn path_key(&self) -> Option<String> {
        self.get_text("path")
            .and_then(|path| path_key(Path::new(&path)).ok())
    }

    fn get_text(&self, key: &str) -> Option<String> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Text { key: found, value } if found == key && !value.is_empty() => {
                Some(value.clone())
            }
            _ => None,
        })
    }

    fn get_flag(&self, key: &str) -> Option<bool> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Flag { key: found, value } if found == key => Some(*value),
            _ => None,
        })
    }

    fn set_text(&mut self, key: &str, value: &str) {
        let next = Item::Text {
            key: key.to_string(),
            value: value.to_string(),
        };
        if let Some(item) = self.items.iter_mut().find(|item| item.key() == Some(key)) {
            *item = next;
        } else {
            self.items.push(next);
        }
    }

    fn set_flag(&mut self, key: &str, value: bool) {
        let next = Item::Flag {
            key: key.to_string(),
            value,
        };
        if let Some(item) = self.items.iter_mut().find(|item| item.key() == Some(key)) {
            *item = next;
        } else {
            self.items.push(next);
        }
    }

    fn push_line(&mut self, body: &str) -> std::result::Result<(), String> {
        let trimmed = body.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            self.items.push(Item::Raw(body.to_string()));
            return Ok(());
        }
        let Some((key, value)) = split_assign(trimmed) else {
            return Err(CONFIG_UNREADABLE.to_string());
        };
        if is_known_key(&key) {
            self.push_known(key, value)
        } else {
            self.items.push(Item::Raw(body.to_string()));
            Ok(())
        }
    }

    fn push_known(&mut self, key: String, value: String) -> std::result::Result<(), String> {
        if self
            .items
            .iter()
            .any(|item| item.key() == Some(key.as_str()))
        {
            return Err(CONFIG_UNREADABLE.to_string());
        }
        if key == "enabled" {
            let flag = match value.as_str() {
                "true" => true,
                "false" => false,
                _ => return Err(CONFIG_UNREADABLE.to_string()),
            };
            self.items.push(Item::Flag { key, value: flag });
            return Ok(());
        }
        let text = parse_toml_string(&value).ok_or_else(|| CONFIG_UNREADABLE.to_string())?;
        if key == "path" && text.trim().is_empty() {
            return Err(CONFIG_UNREADABLE.to_string());
        }
        if key == "source" && text != SOURCE_ALCOM && text != SOURCE_MANUAL {
            return Err(CONFIG_UNREADABLE.to_string());
        }
        self.items.push(Item::Text { key, value: text });
        Ok(())
    }
}

impl Item {
    fn key(&self) -> Option<&str> {
        match self {
            Item::Text { key, .. } | Item::Flag { key, .. } => Some(key),
            Item::Raw(_) => None,
        }
    }
}

fn parse_document(text: &str) -> std::result::Result<Document, String> {
    let mut pieces = Vec::new();
    let mut raw = String::new();
    let mut current: Option<ProjectTable> = None;
    for line in split_keep(text) {
        let body = line.trim_end_matches(['\r', '\n']);
        match section_kind(body) {
            SectionKind::Project => {
                push_text(&mut pieces, &mut raw);
                if let Some(table) = current.take() {
                    pieces.push(Piece::Project(table));
                }
                current = Some(ProjectTable { items: Vec::new() });
            }
            SectionKind::Other => {
                if !preserves_line(body) {
                    return Err(CONFIG_UNREADABLE.to_string());
                }
                if let Some(table) = current.take() {
                    push_text(&mut pieces, &mut raw);
                    pieces.push(Piece::Project(table));
                }
                raw.push_str(&line);
            }
            SectionKind::Inside => {
                if let Some(table) = current.as_mut() {
                    table.push_line(body)?;
                } else if preserves_line(body) {
                    raw.push_str(&line);
                } else {
                    return Err(CONFIG_UNREADABLE.to_string());
                }
            }
        }
    }
    if let Some(table) = current.take() {
        push_text(&mut pieces, &mut raw);
        pieces.push(Piece::Project(table));
    } else {
        push_text(&mut pieces, &mut raw);
    }
    rows_of_check(&pieces)?;
    Ok(Document { pieces })
}

fn rows_of(document: &Document) -> std::result::Result<Vec<Stored>, String> {
    rows_of_check(&document.pieces)
}

fn rows_of_check(pieces: &[Piece]) -> std::result::Result<Vec<Stored>, String> {
    let mut rows = Vec::new();
    for piece in pieces {
        let Piece::Project(table) = piece else {
            continue;
        };
        let path = table
            .get_text("path")
            .ok_or_else(|| CONFIG_UNREADABLE.to_string())?;
        let key = path_key(Path::new(&path)).map_err(|_| CONFIG_UNREADABLE.to_string())?;
        if rows.iter().any(|row: &Stored| row.key == key) {
            return Err(CONFIG_UNREADABLE.to_string());
        }
        rows.push(Stored {
            key,
            table: table.clone(),
        });
    }
    Ok(rows)
}

fn push_text(pieces: &mut Vec<Piece>, raw: &mut String) {
    if !raw.is_empty() {
        pieces.push(Piece::Text(std::mem::take(raw)));
    }
}

enum SectionKind {
    Project,
    Other,
    Inside,
}

fn section_kind(body: &str) -> SectionKind {
    let trimmed = body.trim();
    if let Some(rest) = trimmed.strip_prefix("[[project]]") {
        let rest = rest.trim();
        if rest.is_empty() || rest.starts_with('#') {
            return SectionKind::Project;
        }
    }
    if trimmed.starts_with('[') {
        SectionKind::Other
    } else {
        SectionKind::Inside
    }
}

fn preserves_line(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return true;
    }
    if trimmed.starts_with('[') && trimmed.contains(']') {
        return true;
    }
    split_assign(trimmed).is_some()
}

fn split_assign(trimmed: &str) -> Option<(String, String)> {
    let (key, value) = trimmed.split_once('=')?;
    let key = key.trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return None;
    }
    Some((key.to_string(), value.trim().to_string()))
}

fn is_known_key(key: &str) -> bool {
    matches!(
        key,
        "path" | "enabled" | "source" | "remote" | "branch" | "name" | "project_id"
    )
}

fn parse_toml_string(value: &str) -> Option<String> {
    let mut chars = value.chars();
    match chars.next() {
        Some('"') => {
            let mut out = String::new();
            while let Some(ch) = chars.next() {
                match ch {
                    '"' => return chars.next().is_none().then_some(out),
                    '\\' => match chars.next()? {
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        _ => return None,
                    },
                    other => out.push(other),
                }
            }
            None
        }
        Some('\'') => {
            let inner = value.strip_prefix('\'')?.strip_suffix('\'')?;
            if inner.contains('\'') {
                None
            } else {
                Some(inner.to_string())
            }
        }
        _ => None,
    }
}

fn render_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn split_keep(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find('\n') {
        lines.push(rest[..=index].to_string());
        rest = &rest[index + 1..];
    }
    if !rest.is_empty() {
        lines.push(rest.to_string());
    }
    lines
}

fn folder_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string())
}
