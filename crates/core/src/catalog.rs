// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::error::{Error, Result};
use crate::litedb::{parse_litedb, LiteProject};
use crate::pathsafe::path_key;
use crate::snapshot::{self, sha256_file};
use crate::timefmt::format_unix_seconds;

const SOURCE_SQLITE: &str = "vrc-get.db";
const SOURCE_LITEDB: &str = "vcc.liteDb";
const SOURCE_SETTINGS: &str = "settings.json";
const SOURCE_SETTINGS_V2: &str = "settings_v2.json";
const SOURCE_MANUAL: &str = "manual";

#[derive(Debug, Clone)]
pub struct ListOptions {
    pub root: PathBuf,
    pub manual: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListReport {
    pub root: String,
    pub used_source: Option<String>,
    pub message: String,
    pub attempts: Vec<SourceAttempt>,
    pub projects: Vec<ListedProject>,
    pub unselected_projects: Vec<ListedProject>,
    pub warnings: Vec<String>,
    pub manual_rejected: Vec<RejectedManual>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceAttempt {
    pub source: String,
    pub path: String,
    pub status: String,
    pub detail: String,
    pub project_count: usize,
    pub sha256_before: Option<String>,
    pub sha256_after: Option<String>,
    pub unchanged: Option<bool>,
    pub journal_mode: Option<String>,
    pub log_warning: Option<String>,
    pub collections: Vec<String>,
    pub read_via_copy: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListedProject {
    pub path: String,
    pub normalized_path: String,
    pub display_name: Option<String>,
    pub unity_version: Option<String>,
    pub unity_version_from: Option<String>,
    pub project_file_unity_version: Option<String>,
    pub project_type_code: Option<i64>,
    pub project_type: String,
    pub last_modified: Option<String>,
    pub favorite: Option<bool>,
    pub is_valid: Option<bool>,
    /// `catalog` when the source had a flag, `folder` when it was derived.
    pub is_valid_from: Option<String>,
    pub record_only: bool,
    pub folder_exists: bool,
    pub has_project_version: bool,
    pub origin: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RejectedManual {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct RawProject {
    path: String,
    display_name: Option<String>,
    unity_version: Option<String>,
    type_code: Option<i64>,
    last_modified: Option<String>,
    favorite: Option<bool>,
    is_valid: Option<bool>,
    origin: String,
}

pub fn default_vcc_root() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        if cfg!(windows) {
            return PathBuf::from(local).join("VRChatCreatorCompanion");
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("VRChatCreatorCompanion");
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("VRChatCreatorCompanion")
}

pub fn list_projects(options: &ListOptions) -> Result<ListReport> {
    let root = &options.root;
    let mut attempts = Vec::new();
    let mut loaded: Vec<(String, Vec<RawProject>)> = Vec::new();

    let sqlite_path = root.join("vrc-get").join("vrc-get.db");
    attempts.push(read_sqlite_source(&sqlite_path, &mut loaded));

    let litedb_path = root.join("vcc.liteDb");
    attempts.push(read_litedb_source(&litedb_path, &mut loaded));

    let settings_path = root.join(SOURCE_SETTINGS);
    attempts.push(read_settings_source(
        &settings_path,
        SOURCE_SETTINGS,
        &mut loaded,
    ));
    let settings_v2 = root.join(SOURCE_SETTINGS_V2);
    attempts.push(read_settings_source(
        &settings_v2,
        SOURCE_SETTINGS_V2,
        &mut loaded,
    ));

    // The first source that actually parsed wins, including a successful read of zero projects.
    let used_source = attempts
        .iter()
        .find(|a| a.status == "ok")
        .map(|a| a.source.clone());
    let selected = used_source
        .as_ref()
        .and_then(|name| loaded.iter().find(|(n, _)| n == name));

    let mut warnings = Vec::new();
    let mut projects = Vec::new();
    let mut unselected = Vec::new();
    let mut manual_rejected = Vec::new();

    if let Some((name, raw)) = selected {
        for item in raw {
            projects.push(finish_project(item));
        }
        let _ = name;
    }
    for (name, raw) in &loaded {
        if used_source.as_ref() == Some(name) {
            continue;
        }
        for item in raw {
            unselected.push(finish_project(item));
        }
    }

    if let Some(used_name) = &used_source {
        if projects.is_empty() {
            let other = unselected.len();
            if other > 0 {
                warnings.push(format!(
                    "{used_name} は読めましたが 0 件です。ほかの取得元には {other} 件あります（採用は優先順の最初の成功です）"
                ));
            }
        }
    }

    let mut seen: Vec<String> = projects.iter().map(|p| p.normalized_path.clone()).collect();
    for manual in &options.manual {
        match validate_manual_project(manual) {
            Ok(raw) => {
                let key = path_key(Path::new(&raw.path)).unwrap_or_else(|_| raw.path.clone());
                if seen.iter().any(|existing| existing == &key) {
                    manual_rejected.push(RejectedManual {
                        path: manual.display().to_string(),
                        reason: "すでに一覧にあるパスです".to_string(),
                    });
                    continue;
                }
                seen.push(key);
                projects.push(finish_project(&raw));
            }
            Err(reason) => manual_rejected.push(RejectedManual {
                path: manual.display().to_string(),
                reason,
            }),
        }
    }

    projects.sort_by(project_order);
    unselected.sort_by(project_order);

    let message = if let Some(name) = &used_source {
        format!("取得元: {name}（{} 件）", projects_from(&projects, name))
    } else {
        "ALCOMの一覧を読めませんでした（手動追加は使えます）".to_string()
    };

    Ok(ListReport {
        root: root.display().to_string(),
        used_source,
        message,
        attempts,
        projects,
        unselected_projects: unselected,
        warnings,
        manual_rejected,
    })
}

fn project_order(a: &ListedProject, b: &ListedProject) -> std::cmp::Ordering {
    a.normalized_path
        .cmp(&b.normalized_path)
        .then(a.path.cmp(&b.path))
        .then(a.origin.cmp(&b.origin))
}

fn projects_from(projects: &[ListedProject], origin: &str) -> usize {
    projects.iter().filter(|p| p.origin == origin).count()
}

fn validate_manual_project(path: &Path) -> std::result::Result<RawProject, String> {
    let meta = fs::symlink_metadata(path).map_err(|_| "フォルダを開けません".to_string())?;
    if meta.file_type().is_symlink() {
        return Err("シンボリックリンクは手動追加できません".to_string());
    }
    if !meta.is_dir() {
        return Err("フォルダではありません".to_string());
    }
    if component_is_assets(path) {
        return Err("Assets フォルダそのもの、またはその内側は追加できません".to_string());
    }
    if !path.join("Assets").is_dir() {
        return Err("Assets/ がありません".to_string());
    }
    let version = path.join("ProjectSettings").join("ProjectVersion.txt");
    if !version.is_file() {
        return Err("ProjectSettings/ProjectVersion.txt がありません".to_string());
    }
    let display = path.file_name().map(|n| n.to_string_lossy().into_owned());
    Ok(RawProject {
        path: path.display().to_string(),
        display_name: display,
        unity_version: read_project_version(&version),
        type_code: None,
        last_modified: None,
        favorite: None,
        is_valid: Some(true),
        origin: SOURCE_MANUAL.to_string(),
    })
}

fn component_is_assets(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("assets")
    })
}

fn finish_project(raw: &RawProject) -> ListedProject {
    let path = PathBuf::from(&raw.path);
    let folder_exists = path.is_dir();
    let version_file = path.join("ProjectSettings").join("ProjectVersion.txt");
    let project_file_unity_version = if version_file.is_file() {
        read_project_version(&version_file)
    } else {
        None
    };
    let (unity_version, unity_version_from) =
        match (&raw.unity_version, &project_file_unity_version) {
            (Some(v), _) => (Some(v.clone()), Some("catalog".to_string())),
            (None, Some(v)) => (Some(v.clone()), Some("project_file".to_string())),
            (None, None) => (None, None),
        };
    let normalized_path = path_key(&path).unwrap_or_else(|_| raw.path.clone());
    let has_project_version = version_file.is_file();
    let (is_valid, is_valid_from) = match raw.is_valid {
        Some(value) => (Some(value), Some("catalog".to_string())),
        None => (
            Some(folder_exists && has_project_version),
            Some("folder".to_string()),
        ),
    };
    ListedProject {
        path: raw.path.clone(),
        normalized_path,
        display_name: raw.display_name.clone(),
        unity_version,
        unity_version_from,
        project_file_unity_version,
        project_type_code: raw.type_code,
        project_type: raw
            .type_code
            .map(project_type_label)
            .unwrap_or_else(|| "Unknown".to_string()),
        last_modified: raw.last_modified.clone(),
        favorite: raw.favorite,
        is_valid,
        is_valid_from,
        record_only: raw.is_valid == Some(false),
        folder_exists,
        has_project_version,
        origin: raw.origin.clone(),
    }
}

pub fn project_type_label(code: i64) -> String {
    match code {
        0 => "Unknown",
        1 => "LegacySdk2",
        2 => "LegacyWorlds",
        3 => "LegacyAvatars",
        4 => "UpmWorlds",
        5 => "UpmAvatars",
        6 => "UpmStarter",
        7 => "Worlds",
        8 => "Avatars",
        9 => "VpmStarter",
        _ => "Unknown",
    }
    .to_string()
}

fn read_project_version(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    for line in crate::strip_bom(&buf).lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("m_EditorVersion:") {
            let value = rest.trim();
            if !value.is_empty() && !value.starts_with("m_") {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn read_sqlite_source(path: &Path, loaded: &mut Vec<(String, Vec<RawProject>)>) -> SourceAttempt {
    if !path.is_file() {
        return missing(SOURCE_SQLITE, path);
    }
    let before = directory_listing(path.parent());
    let result = (|| {
        let snap = snapshot::snapshot_family(path, &["-wal", "-shm", "-journal"], "vrc-get-db")?;
        let journal = read_sqlite_copy(&snap.copied_to, snap.temp_dir.path())?;
        let after_hash = sha256_file(path)?;
        Ok::<_, Error>((snap.sha256_before, after_hash, journal))
    })();
    let after = directory_listing(path.parent());
    match result {
        Ok((sha_before, sha_after, parsed)) => {
            let unchanged = sha_before == sha_after && before == after;
            let count = parsed.projects.len();
            loaded.push((SOURCE_SQLITE.to_string(), parsed.projects));
            SourceAttempt {
                source: SOURCE_SQLITE.to_string(),
                path: path.display().to_string(),
                status: "ok".to_string(),
                detail: "読み取り専用のコピーを開きました。元のファイルは開いていません"
                    .to_string(),
                project_count: count,
                sha256_before: Some(sha_before),
                sha256_after: Some(sha_after),
                unchanged: Some(unchanged),
                journal_mode: parsed.journal_mode,
                log_warning: None,
                collections: vec!["projects".to_string()],
                read_via_copy: true,
            }
        }
        Err(err) => failed(SOURCE_SQLITE, path, &err.to_string()),
    }
}

struct SqliteRead {
    projects: Vec<RawProject>,
    journal_mode: Option<String>,
}

fn read_sqlite_copy(copy_path: &Path, temp_root: &Path) -> Result<SqliteRead> {
    if !copy_path.starts_with(temp_root) {
        return Err(Error::safety(
            "refusing to open SQLite outside the read-copy directory",
        ));
    }
    let uri = sqlite_readonly_uri(copy_path);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(&uri, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA query_only=ON;")?;
    let journal_mode = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
        .ok();
    let mut info = conn.prepare("PRAGMA table_info(projects)")?;
    let mut columns: Vec<String> = Vec::new();
    let mut rows = info.query([])?;
    while let Some(row) = rows.next()? {
        columns.push(row.get(1)?);
    }
    drop(rows);
    drop(info);
    if !columns.iter().any(|c| c.eq_ignore_ascii_case("path")) {
        return Err(Error::message(
            "projects table has no path column; refusing to guess",
        ));
    }
    let wanted = [
        "path",
        "display_name",
        "type",
        "is_valid",
        "unity_version_with_revision",
        "last_modified",
        "favorite",
    ];
    let mut selected: Vec<String> = Vec::new();
    for want in wanted {
        if let Some(actual) = columns.iter().find(|c| c.eq_ignore_ascii_case(want)) {
            if !is_safe_ident(actual) {
                continue;
            }
            selected.push(actual.clone());
        }
    }
    let sql = format!("SELECT {} FROM projects", selected.join(", "));
    conn.execute_batch("BEGIN DEFERRED")?;
    let mut stmt = conn.prepare(&sql)?;
    let mut projects = Vec::new();
    let mut query = stmt.query([])?;
    while let Some(row) = query.next()? {
        let mut raw = RawProject {
            path: String::new(),
            display_name: None,
            unity_version: None,
            type_code: None,
            last_modified: None,
            favorite: None,
            is_valid: None,
            origin: SOURCE_SQLITE.to_string(),
        };
        for (idx, name) in selected.iter().enumerate() {
            let value: rusqlite::types::Value = row.get(idx)?;
            assign_sqlite_field(&mut raw, name, value);
        }
        if !raw.path.is_empty() {
            projects.push(raw);
        }
    }
    drop(query);
    drop(stmt);
    conn.execute_batch("ROLLBACK")?;
    Ok(SqliteRead {
        projects,
        journal_mode,
    })
}

fn assign_sqlite_field(raw: &mut RawProject, name: &str, value: rusqlite::types::Value) {
    let text = value_to_string(&value);
    let int = value_to_i64(&value);
    if name.eq_ignore_ascii_case("path") {
        if let Some(text) = text {
            raw.path = text;
        }
    } else if name.eq_ignore_ascii_case("display_name") {
        raw.display_name = text.filter(|s| !s.is_empty());
    } else if name.eq_ignore_ascii_case("unity_version_with_revision") {
        raw.unity_version = text.filter(|s| !s.is_empty());
    } else if name.eq_ignore_ascii_case("type") {
        raw.type_code = int;
    } else if name.eq_ignore_ascii_case("is_valid") {
        raw.is_valid = int.map(|n| n != 0);
    } else if name.eq_ignore_ascii_case("favorite") {
        raw.favorite = int.map(|n| n != 0);
    } else if name.eq_ignore_ascii_case("last_modified") {
        raw.last_modified = int.map(format_unix_seconds).or(text);
    }
}

fn value_to_string(value: &rusqlite::types::Value) -> Option<String> {
    match value {
        rusqlite::types::Value::Text(s) => Some(s.clone()),
        rusqlite::types::Value::Integer(n) => Some(n.to_string()),
        rusqlite::types::Value::Real(n) => Some(n.to_string()),
        _ => None,
    }
}

fn value_to_i64(value: &rusqlite::types::Value) -> Option<i64> {
    match value {
        rusqlite::types::Value::Integer(n) => Some(*n),
        rusqlite::types::Value::Text(s) => s.parse().ok(),
        _ => None,
    }
}

fn sqlite_readonly_uri(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) && text.len() >= 2 && text.as_bytes()[1] == b':' {
        text = format!("/{text}");
    }
    let mut encoded = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b':' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(b as char);
            }
            _ => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    format!("file:{encoded}?mode=ro")
}

fn read_litedb_source(path: &Path, loaded: &mut Vec<(String, Vec<RawProject>)>) -> SourceAttempt {
    if !path.is_file() {
        return missing(SOURCE_LITEDB, path);
    }
    let log_warning = litedb_log_warning(path);
    let before = directory_listing(path.parent());
    let result = (|| {
        let snap = snapshot::snapshot_file(path, "vcc-litedb")?;
        let bytes = snapshot::read_copy(&snap)?;
        let parsed = parse_litedb(&bytes)?;
        let after_hash = sha256_file(path)?;
        Ok::<_, Error>((snap.sha256_before, after_hash, parsed))
    })();
    let after = directory_listing(path.parent());
    match result {
        Ok((sha_before, sha_after, parsed)) => {
            let projects = parsed
                .projects
                .into_iter()
                .map(lite_to_raw)
                .collect::<Vec<_>>();
            let count = projects.len();
            let collections = parsed
                .collections
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            loaded.push((SOURCE_LITEDB.to_string(), projects));
            let unchanged = sha_before == sha_after && before == after;
            SourceAttempt {
                source: SOURCE_LITEDB.to_string(),
                path: path.display().to_string(),
                status: "ok".to_string(),
                detail: format!(
                    "LiteDB 5 (file version {}) のコピーから projects を読みました",
                    parsed.file_version
                ),
                project_count: count,
                sha256_before: Some(sha_before),
                sha256_after: Some(sha_after),
                unchanged: Some(unchanged),
                journal_mode: None,
                log_warning,
                collections,
                read_via_copy: true,
            }
        }
        Err(err) => {
            let mut attempt = failed(SOURCE_LITEDB, path, &err.to_string());
            attempt.log_warning = log_warning;
            attempt.unchanged = Some(before == after);
            attempt
        }
    }
}

fn lite_to_raw(project: LiteProject) -> RawProject {
    RawProject {
        path: project.path,
        display_name: None,
        unity_version: project.unity_version,
        type_code: project.type_code,
        last_modified: project.last_modified,
        favorite: project.favorite,
        is_valid: None,
        origin: SOURCE_LITEDB.to_string(),
    }
}

fn litedb_log_warning(db_path: &Path) -> Option<String> {
    for suffix in ["-log", "-wal"] {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        let path = PathBuf::from(name);
        if let Ok(meta) = fs::metadata(&path) {
            if meta.is_file() && meta.len() > 0 {
                return Some(format!(
                    "{} が空ではありません（{} バイト）。コピーは本体だけなので最新でない可能性があります",
                    path.display(),
                    meta.len()
                ));
            }
        }
    }
    None
}

fn read_settings_source(
    path: &Path,
    source: &str,
    loaded: &mut Vec<(String, Vec<RawProject>)>,
) -> SourceAttempt {
    if !path.is_file() {
        return missing(source, path);
    }
    let before = directory_listing(path.parent());
    let result = (|| {
        let snap = snapshot::snapshot_file(path, "vcc-settings")?;
        let bytes = snapshot::read_copy(&snap)?;
        let parsed = parse_settings(&bytes, source)?;
        let after_hash = sha256_file(path)?;
        Ok::<_, Error>((snap.sha256_before, after_hash, parsed))
    })();
    let after = directory_listing(path.parent());
    match result {
        Ok((sha_before, sha_after, parsed)) => {
            let unchanged = sha_before == sha_after && before == after;
            if !parsed.present {
                return SourceAttempt {
                    source: source.to_string(),
                    path: path.display().to_string(),
                    status: "absent_key".to_string(),
                    detail:
                        "userProjects が無いので、このファイルはプロジェクト一覧の取得元にしません"
                            .to_string(),
                    project_count: 0,
                    sha256_before: Some(sha_before),
                    sha256_after: Some(sha_after),
                    unchanged: Some(unchanged),
                    journal_mode: None,
                    log_warning: None,
                    collections: Vec::new(),
                    read_via_copy: true,
                };
            }
            let count = parsed.projects.len();
            let mut detail = "userProjects をコピーから読みました".to_string();
            if !parsed.skipped.is_empty() {
                detail.push_str(&format!(
                    "（相対パスなど {} 件はスキップ）",
                    parsed.skipped.len()
                ));
            }
            loaded.push((source.to_string(), parsed.projects));
            SourceAttempt {
                source: source.to_string(),
                path: path.display().to_string(),
                status: "ok".to_string(),
                detail,
                project_count: count,
                sha256_before: Some(sha_before),
                sha256_after: Some(sha_after),
                unchanged: Some(unchanged),
                journal_mode: None,
                log_warning: None,
                collections: Vec::new(),
                read_via_copy: true,
            }
        }
        Err(err) => failed(source, path, &err.to_string()),
    }
}

struct SettingsParse {
    present: bool,
    projects: Vec<RawProject>,
    skipped: Vec<String>,
}

fn parse_settings(bytes: &[u8], origin: &str) -> Result<SettingsParse> {
    let value: serde_json::Value = serde_json::from_slice(crate::strip_bom_bytes(bytes))?;
    let Some(obj) = value.as_object() else {
        return Err(Error::message("settings file is not a JSON object"));
    };
    let Some(entry) = obj.get("userProjects") else {
        return Ok(SettingsParse {
            present: false,
            projects: Vec::new(),
            skipped: Vec::new(),
        });
    };
    if entry.is_null() {
        return Ok(SettingsParse {
            present: false,
            projects: Vec::new(),
            skipped: Vec::new(),
        });
    }
    let Some(array) = entry.as_array() else {
        return Err(Error::message("userProjects is not an array"));
    };
    let mut projects = Vec::new();
    let mut skipped = Vec::new();
    for item in array {
        let path = match item {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Object(map) => map
                .get("path")
                .or_else(|| map.get("Path"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        if path.is_empty() {
            skipped.push("(empty)".to_string());
            continue;
        }
        if !is_absolute_project_path(&path) {
            skipped.push(path);
            continue;
        }
        projects.push(RawProject {
            path,
            display_name: None,
            unity_version: None,
            type_code: None,
            last_modified: None,
            favorite: None,
            is_valid: None,
            origin: origin.to_string(),
        });
    }
    Ok(SettingsParse {
        present: true,
        projects,
        skipped,
    })
}

fn is_absolute_project_path(path: &str) -> bool {
    Path::new(path).is_absolute() || {
        let b = path.as_bytes();
        b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/')
    }
}

fn missing(source: &str, path: &Path) -> SourceAttempt {
    SourceAttempt {
        source: source.to_string(),
        path: path.display().to_string(),
        status: "missing".to_string(),
        detail: "ファイルがありません".to_string(),
        project_count: 0,
        sha256_before: None,
        sha256_after: None,
        unchanged: None,
        journal_mode: None,
        log_warning: None,
        collections: Vec::new(),
        read_via_copy: false,
    }
}

fn failed(source: &str, path: &Path, detail: &str) -> SourceAttempt {
    let (before, after) = if path.is_file() {
        let hash = sha256_file(path).ok();
        (hash.clone(), hash)
    } else {
        (None, None)
    };
    SourceAttempt {
        source: source.to_string(),
        path: path.display().to_string(),
        status: "failed".to_string(),
        detail: detail.to_string(),
        project_count: 0,
        sha256_before: before.clone(),
        sha256_after: after,
        unchanged: before.as_ref().map(|_| true),
        journal_mode: None,
        log_warning: None,
        collections: Vec::new(),
        read_via_copy: true,
    }
}

fn directory_listing(dir: Option<&Path>) -> Vec<(String, u64)> {
    let Some(dir) = dir else {
        return Vec::new();
    };
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            names.push((entry.file_name().to_string_lossy().into_owned(), len));
        }
    }
    names.sort();
    names
}

fn is_safe_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
