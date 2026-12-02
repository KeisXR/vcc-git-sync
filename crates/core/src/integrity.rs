// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! DESIGN §8 project checks.
//!
//! §8.2 blocks a commit when an `Assets/` file that is not yet in HEAD has
//! no `.meta`, when two tracked paths differ only by case, when a path uses
//! a Windows reserved name, or when a symlink would be committed. A file
//! that is already in HEAD keeps the warning and does not block the commit.
//! Visible Meta Files and Force Text are reported from the settings files
//! when those files exist. Their on-disk location was not confirmed in M0,
//! so a missing settings file is a warning rather than a hard stop.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use unicode_normalization::UnicodeNormalization;

use crate::error::{Error, Result};
use crate::git_ops::Repo;

const LARGE_FILE_BYTES: u64 = 50 * 1024 * 1024;
const LONG_PATH: usize = 180;
const PROJECT_VERSION: &str = "ProjectSettings/ProjectVersion.txt";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Finding {
    pub severity: String,
    pub code: String,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IntegrityReport {
    pub blocking: bool,
    pub findings: Vec<Finding>,
}

impl Finding {
    pub fn user_message(&self) -> String {
        crate::failure_text::integrity_message(&self.code, &self.severity, &self.path, &self.detail)
    }
}

impl IntegrityReport {
    pub fn blocking_detail(&self) -> String {
        self.findings
            .iter()
            .filter(|item| item.severity == "block")
            .map(|item| format!("{}: {}", item.code, item.path))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Plain Japanese explanation for blocking findings, with the internal
    /// `code: path` list preserved after [`crate::failure_text::DETAIL_MARK`].
    pub fn blocking_message(&self) -> String {
        const MAX_SHOWN: usize = 5;
        let blocks: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|item| item.severity == "block")
            .collect();
        let mut lines: Vec<String> = blocks
            .iter()
            .take(MAX_SHOWN)
            .map(|item| item.user_message())
            .collect();
        if blocks.len() > MAX_SHOWN {
            lines.push(format!(
                "他 {} 件の問題があります。",
                blocks.len() - MAX_SHOWN
            ));
        }
        let summary = lines.join("\n");
        crate::failure_text::with_detail(&summary, &self.blocking_detail())
    }
}

/// §8.1 intake view plus the §8.2 checks for paths about to be committed.
pub fn inspect_project(repo: &Repo, large_file_bytes: u64) -> Result<IntegrityReport> {
    let porcelain = repo.status_porcelain_all()?;
    inspect_project_with_porcelain(repo, large_file_bytes, &porcelain)
}

pub(crate) fn inspect_project_with_porcelain(
    repo: &Repo,
    large_file_bytes: u64,
    porcelain: &str,
) -> Result<IntegrityReport> {
    let mut findings = Vec::new();
    inspect_unity_settings(&repo.path().join("ProjectSettings"), &mut findings);
    inspect_attributes(repo.path(), &mut findings);
    let pending = parse_pending_paths(porcelain);
    inspect_pending(repo, &pending, large_file_bytes, &mut findings)?;
    inspect_case_and_names(repo.path(), &mut findings)?;
    Ok(finish(findings))
}

/// §8.2 only. A missing `.meta` blocks the commit only when the `Assets/`
/// path is not in HEAD. Editing a path that is already committed warns.
///
/// It also refuses deletions that Unity never makes, because they mean the
/// working tree cannot be trusted (an interrupted checkout, a missing
/// git-lfs, or the wrong folder). Committing them would remove the files
/// from the other PC on the next push.
pub fn inspect_commit(repo: &Repo, large_file_bytes: u64) -> Result<IntegrityReport> {
    let porcelain = repo.status_porcelain_all()?;
    inspect_commit_with_porcelain(repo, large_file_bytes, &porcelain)
}

pub(crate) fn inspect_commit_with_porcelain(
    repo: &Repo,
    large_file_bytes: u64,
    porcelain: &str,
) -> Result<IntegrityReport> {
    let mut findings = Vec::new();
    if repo.lfs_needed_but_missing()? {
        findings.push(block(
            "lfs-missing",
            ".gitattributes",
            "git-lfs が見つからない。LFS のファイルを取り出せていない可能性があるので commit しない。git-lfs を入れてから取り出し直す",
        ));
    }
    let pending = parse_pending_paths(porcelain);
    inspect_pending(repo, &pending, large_file_bytes, &mut findings)?;
    inspect_case_and_names(repo.path(), &mut findings)?;
    Ok(finish(findings))
}

/// §8.1 before the first import. Nothing is written: `files` is the list the
/// first commit would contain (worked out by the caller without touching the
/// project), and `is_lfs` says which of them go to LFS.
///
/// Stops on: Visible Meta Files or Force Text off, a new `Assets/` file
/// without `.meta`, a symlink, a Windows reserved name or character, and two
/// paths that differ only by case or Unicode normalization. Warns on an
/// orphan `.meta`, an NFD name, a long path, and a large file outside LFS.
pub fn inspect_intake(
    root: &Path,
    files: &[String],
    is_lfs: &dyn Fn(&str) -> bool,
    large_file_bytes: u64,
) -> IntegrityReport {
    let mut findings = Vec::new();
    inspect_unity_settings(&root.join("ProjectSettings"), &mut findings);
    if !root.join(PROJECT_VERSION).is_file() {
        findings.push(block(
            "not-unity",
            PROJECT_VERSION,
            "Unity のプロジェクトではない（ProjectVersion.txt が無い）",
        ));
    }
    let listed: std::collections::HashSet<&str> = files.iter().map(String::as_str).collect();
    for rel in files {
        let path = root.join(rel);
        if is_symlink(&path) {
            findings.push(block("symlink", rel, "シンボリックリンクは同期しない"));
            continue;
        }
        if rel.starts_with("Assets/") && !unity_ignores_asset(rel) {
            if let Some(base) = rel.strip_suffix(".meta") {
                if !root.join(base).exists() {
                    findings.push(warn("orphan-meta", rel, "対応するファイルが無い"));
                }
            } else if !listed.contains(format!("{rel}.meta").as_str()) {
                findings.push(block(
                    "missing-meta",
                    rel,
                    "Assets 配下のファイルに .meta が無い（GUID の参照が壊れる）",
                ));
            }
        }
        for part in Path::new(rel).components() {
            let name = part.as_os_str().to_string_lossy();
            if reserved_component(&name) {
                findings.push(block(
                    "reserved-name",
                    rel,
                    "Windows で使えない名前か文字（CON、AUX、<>:\"|?*、末尾のピリオドや空白など）",
                ));
            }
            if name.nfc().collect::<String>() != name {
                findings.push(warn(
                    "nfd-name",
                    rel,
                    "NFC ではない名前。macOS では core.precomposeunicode=true",
                ));
            }
        }
        if rel.len() > LONG_PATH {
            findings.push(warn(
                "long-path",
                rel,
                format!("相対パスが {LONG_PATH} 文字を超えている"),
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() && meta.len() > large_file_bytes && !is_lfs(rel) {
                findings.push(warn(
                    "large-file",
                    rel,
                    format!(
                        "{} MB で LFS の対象外。.gitattributes への追加を検討してください",
                        meta.len() / (1024 * 1024)
                    ),
                ));
            }
        }
    }
    let mut folders = std::collections::BTreeSet::new();
    for rel in files {
        let mut parts: Vec<&str> = rel.split('/').collect();
        parts.pop();
        for end in 2..=parts.len() {
            folders.insert(parts[..end].join("/"));
        }
    }
    for folder in folders {
        if folder.starts_with("Assets/")
            && !unity_ignores_asset(&folder)
            && !listed.contains(format!("{folder}.meta").as_str())
        {
            findings.push(block(
                "missing-meta",
                folder,
                "Assets 配下のフォルダに .meta が無い（GUID の参照が壊れる）",
            ));
        }
    }
    collisions(files, &mut findings);
    finish(findings)
}

/// Case and Unicode collisions among the files and the folders above them.
fn collisions(files: &[String], findings: &mut Vec<Finding>) {
    let mut names = std::collections::BTreeSet::new();
    for rel in files {
        let mut prefix = String::new();
        for part in rel.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            names.insert(prefix.clone());
        }
    }
    for (fold, code, detail) in [
        (
            (|s: &str| s.to_lowercase()) as fn(&str) -> String,
            "case-collision",
            "大文字小文字だけが違う",
        ),
        (
            (|s: &str| s.nfc().collect::<String>()) as fn(&str) -> String,
            "unicode-collision",
            "正規化すると同じ名前になる",
        ),
    ] {
        let mut seen: std::collections::BTreeMap<String, &String> = Default::default();
        for name in &names {
            if let Some(first) = seen.insert(fold(name), name) {
                if first != name {
                    findings.push(block(code, format!("{first} | {name}"), detail));
                }
            }
        }
    }
}

fn finish(mut findings: Vec<Finding>) -> IntegrityReport {
    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.code.cmp(&b.code))
            .then(a.path.cmp(&b.path))
    });
    findings.dedup();
    let blocking = findings.iter().any(|item| item.severity == "block");
    IntegrityReport { blocking, findings }
}

fn inspect_unity_settings(project_settings: &Path, findings: &mut Vec<Finding>) {
    let version_control = project_settings.join("VersionControlSettings.asset");
    let editor = project_settings.join("EditorSettings.asset");
    let force_text = read_mode(&editor, "m_SerializationMode");
    match force_text {
        Some(2) => {}
        Some(other) => findings.push(block(
            "force-text",
            "ProjectSettings/EditorSettings.asset",
            format!("m_SerializationMode is {other}; Force Text is 2"),
        )),
        None if editor.is_file() => findings.push(warn(
            "force-text",
            "ProjectSettings/EditorSettings.asset",
            "m_SerializationMode was not found",
        )),
        None => findings.push(warn(
            "force-text",
            "ProjectSettings/EditorSettings.asset",
            "設定ファイルが無い。Visible Meta Files の保存場所は M0 では未確定なので、ファイルが無いことだけでは止めない",
        )),
    }
    let mode = read_mode(&version_control, "m_Mode")
        .or_else(|| read_mode(&editor, "m_ExternalVersionControlSupport"));
    match mode {
        Some(1) => {}
        Some(other) => findings.push(block(
            "visible-meta",
            "ProjectSettings/VersionControlSettings.asset",
            format!("version-control mode is {other}; Visible Meta Files is 1"),
        )),
        None => {
            let hidden = file_contains(&version_control, "Hidden Meta Files")
                || file_contains(&editor, "Hidden Meta Files");
            if hidden {
                findings.push(block(
                    "visible-meta",
                    "ProjectSettings",
                    "Hidden Meta Files is set",
                ));
            } else if !version_control.is_file() && !editor.is_file() {
                findings.push(warn(
                    "visible-meta",
                    "ProjectSettings",
                    "VersionControlSettings.asset も EditorSettings.asset も無い",
                ));
            }
        }
    }
}

fn inspect_attributes(root: &Path, findings: &mut Vec<Finding>) {
    if !root.join(".gitattributes").is_file() {
        findings.push(warn(
            "gitattributes",
            ".gitattributes",
            "改行と LFS の属性ファイルが無い",
        ));
    }
}

fn inspect_pending(
    repo: &Repo,
    pending: &[String],
    large_file_bytes: u64,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let root = repo.path();
    for rel in pending {
        let path = root.join(rel);
        if rel == PROJECT_VERSION && !path.exists() && repo.path_in_head(rel)? {
            findings.push(block(
                "project-version-missing",
                rel,
                "Unity はこのファイルを消さない。取り出しの失敗かフォルダの取り違えと判断して commit しない",
            ));
            continue;
        }
        if is_symlink(&path) {
            findings.push(block("symlink", rel, "シンボリックリンクは同期しない"));
            continue;
        }
        if (rel.starts_with("Assets/") || rel == "Assets") && !unity_ignores_asset(rel) {
            // Unity does not import a path when any component is hidden, ends
            // with '~', is named cvs, or has a .tmp extension, and it does not
            // create a .meta for those paths.
            if rel.ends_with(".meta") {
                let base = rel.trim_end_matches(".meta");
                // A .meta deleted together with its file is an ordinary
                // Unity deletion; only a .meta that is still here is odd.
                if path.exists() && !root.join(base).exists() {
                    findings.push(warn("orphan-meta", rel, "対応するファイルが無い"));
                }
            } else if !path.exists() {
                if root.join(format!("{rel}.meta")).is_file() && repo.path_in_head(rel)? {
                    findings.push(block(
                        "asset-deleted-meta-kept",
                        rel,
                        "本体だけが消えて .meta が残っている。Unity は両方を一緒に消すので、Unity の外で消えたか取り出しに失敗している",
                    ));
                }
            } else if !root.join(format!("{rel}.meta")).is_file() && path.is_file() {
                if repo.path_in_head(rel)? {
                    findings.push(warn(
                        "missing-meta",
                        rel,
                        "HEAD にあるファイルに .meta が無い。編集だけでは止めない",
                    ));
                } else {
                    findings.push(block(
                        "missing-meta",
                        rel,
                        "Assets 配下の新規ファイルに .meta が無い",
                    ));
                }
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() && meta.len() > large_file_bytes && !lfs_pattern(rel) {
                findings.push(warn(
                    "large-file",
                    rel,
                    format!("{} bytes and not an LFS pattern", meta.len()),
                ));
            }
        }
        for part in Path::new(rel).components() {
            let name = part.as_os_str().to_string_lossy();
            if reserved_component(&name) {
                findings.push(block("reserved-name", rel, "Windows で使えない名前"));
            }
            if name.nfc().collect::<String>() != name {
                findings.push(warn(
                    "nfd-name",
                    rel,
                    "NFC ではない名前。macOS では core.precomposeunicode=true",
                ));
            }
        }
        if rel.len() > LONG_PATH {
            findings.push(warn(
                "long-path",
                rel,
                format!("相対パスが {LONG_PATH} 文字を超えている"),
            ));
        }
    }
    Ok(())
}

fn inspect_case_and_names(root: &Path, findings: &mut Vec<Finding>) -> Result<()> {
    let mut paths = Vec::new();
    collect_rel(root, root, &mut paths, 0)?;
    let mut folded: Vec<(String, String)> = paths
        .iter()
        .map(|path| (path.to_lowercase(), path.clone()))
        .collect();
    folded.sort();
    let mut index = 0;
    while index + 1 < folded.len() {
        if folded[index].0 == folded[index + 1].0 && folded[index].1 != folded[index + 1].1 {
            findings.push(block(
                "case-collision",
                format!("{} | {}", folded[index].1, folded[index + 1].1),
                "大文字小文字だけが違う",
            ));
        }
        index += 1;
    }
    let mut nfc_names: Vec<(String, String)> = paths
        .iter()
        .map(|path| (path.nfc().collect::<String>(), path.clone()))
        .collect();
    nfc_names.sort();
    let mut index = 0;
    while index + 1 < nfc_names.len() {
        if nfc_names[index].0 == nfc_names[index + 1].0
            && nfc_names[index].1 != nfc_names[index + 1].1
        {
            findings.push(block(
                "unicode-collision",
                format!("{} | {}", nfc_names[index].1, nfc_names[index + 1].1),
                "正規化すると同じ名前になる",
            ));
        }
        index += 1;
    }
    Ok(())
}

fn collect_rel(root: &Path, dir: &Path, out: &mut Vec<String>, depth: u32) -> Result<()> {
    if depth > 8 {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == "Library" || name == "Temp" || name == "Logs" || name == "obj"
        {
            continue;
        }
        let path = entry.path();
        let rel = match path.strip_prefix(root) {
            Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        out.push(rel);
        if path.is_dir() && !is_symlink(&path) {
            collect_rel(root, &path, out, depth + 1)?;
        }
    }
    Ok(())
}

fn parse_pending_paths(stdout: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let path = line[3..].trim();
        let path = path.strip_prefix('"').unwrap_or(path).trim_end_matches('"');
        if let Some((left, right)) = path.split_once(" -> ") {
            paths.push(right.to_string());
            paths.push(left.to_string());
        } else if !path.is_empty() {
            paths.push(path.to_string());
        }
    }
    paths
}

pub fn ignored_paths(repo: &Repo) -> Result<Vec<String>> {
    let out = repo.run(&[
        "status",
        "--porcelain=v1",
        "--ignored",
        "--untracked-files=normal",
    ])?;
    if out.status != 0 {
        return Err(Error::Git {
            status: out.status,
            output: out.stdout + &out.stderr,
        });
    }
    let mut paths = Vec::new();
    for line in out.stdout.lines() {
        if let Some(rest) = line.strip_prefix("!! ") {
            paths.push(rest.trim().trim_matches('"').to_string());
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

pub fn reserved_component(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if (upper.starts_with("COM") || upper.starts_with("LPT")) && upper.len() == 4 {
        let digit = upper.as_bytes()[3];
        if (b'1'..=b'9').contains(&digit) {
            return true;
        }
    }
    name.ends_with(' ')
        || name.ends_with('.')
        || name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
}

fn lfs_pattern(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    [
        ".png",
        ".psd",
        ".tga",
        ".tif",
        ".tiff",
        ".jpg",
        ".jpeg",
        ".exr",
        ".fbx",
        ".blend",
        ".wav",
        ".mp3",
        ".ogg",
        ".aiff",
        ".aif",
        ".mp4",
        ".mov",
        ".unitypackage",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Unity's asset ignore rules, applied to every path component.
///
/// A component that starts with `.` or ends with `~`, a component named `cvs`
/// (any case), or a `.tmp` extension means Unity will not import the asset and
/// will not require a `.meta`.
pub(crate) fn unity_ignores_asset(rel: &str) -> bool {
    let rel = rel.strip_suffix(".meta").unwrap_or(rel);
    Path::new(rel).components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        unity_ignored_component(&name)
    })
}

fn unity_ignored_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.starts_with('.') || name.ends_with('~') {
        return true;
    }
    if name.eq_ignore_ascii_case("cvs") {
        return true;
    }
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn read_mode(path: &Path, key: &str) -> Option<i64> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim().trim_start_matches(':').trim();
        if let Ok(value) = rest.parse::<i64>() {
            return Some(value);
        }
        if rest == "Visible Meta Files" {
            return Some(1);
        }
        if rest == "Hidden Meta Files" {
            return Some(0);
        }
    }
    None
}

fn file_contains(path: &Path, needle: &str) -> bool {
    fs::read_to_string(path)
        .map(|text| text.contains(needle))
        .unwrap_or(false)
}

fn block(code: &str, path: impl Into<String>, detail: impl Into<String>) -> Finding {
    Finding {
        severity: "block".to_string(),
        code: code.to_string(),
        path: path.into(),
        detail: detail.into(),
    }
}

fn warn(code: &str, path: impl Into<String>, detail: impl Into<String>) -> Finding {
    Finding {
        severity: "warn".to_string(),
        code: code.to_string(),
        path: path.into(),
        detail: detail.into(),
    }
}

pub fn default_large_file_bytes() -> u64 {
    LARGE_FILE_BYTES
}

#[allow(dead_code)]
pub fn project_settings_dir(root: &Path) -> PathBuf {
    root.join("ProjectSettings")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names_cover_windows_devices() {
        assert!(reserved_component("CON"));
        assert!(reserved_component("con.txt"));
        assert!(reserved_component("COM1"));
        assert!(reserved_component("LPT9.log"));
        assert!(reserved_component("file."));
        assert!(reserved_component("a?b"));
        assert!(!reserved_component("Assets"));
        assert!(!reserved_component("COM10"));
        assert!(!reserved_component("note.txt"));
    }

    #[test]
    fn unity_skip_rules_follow_any_path_component() {
        assert!(unity_ignores_asset("Assets/.gitkeep"));
        assert!(unity_ignores_asset("Assets/.hidden/note.txt"));
        assert!(unity_ignores_asset("Assets/Folder~/note.txt"));
        assert!(unity_ignores_asset("Assets/backup~/nested/file.txt"));
        assert!(unity_ignores_asset("Assets/CVS/keep.txt"));
        assert!(unity_ignores_asset("Assets/cvs/keep.txt"));
        assert!(unity_ignores_asset("Assets/scratch.tmp"));
        assert!(unity_ignores_asset("Assets/dir/scratch.TMP"));
        assert!(unity_ignores_asset("Assets/.gitkeep.meta"));
        assert!(!unity_ignores_asset("Assets/note.txt"));
        assert!(!unity_ignores_asset("Assets/Fresh/note.txt"));
        assert!(!unity_ignores_asset("Assets/note.tmp.txt"));
        assert!(!unity_ignores_asset("ProjectSettings/ProjectVersion.txt"));
    }
}
