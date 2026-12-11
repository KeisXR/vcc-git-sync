// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::pathsafe::{git_posix_path, paths_overlap, same_path};
use crate::timefmt::{now_rfc3339, stamp_for_path};

const EXCLUDED_ROOT_DIRS: &[&str] = &["library", "temp", "logs", "obj"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxMark {
    pub source: String,
    pub dest: String,
    pub created_at: String,
    pub excluded: Vec<String>,
    pub files_copied: u64,
    pub skipped_symlinks: Vec<String>,
    /// `clone` for a folder this app cloned from the server (M4). Its
    /// `source` is then the remote URL, not a folder. Absent for copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// [`SandboxMark::kind`] of a folder the app cloned into an empty place.
pub const KIND_CLONE: &str = "clone";

impl SandboxMark {
    /// A clone's `source` is a URL, so there is no folder to overlap.
    pub fn source_is_folder(&self) -> bool {
        self.kind.as_deref() != Some(KIND_CLONE)
    }
}

#[derive(Debug)]
pub struct SandboxCopy {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub mark_path: PathBuf,
    pub mark: SandboxMark,
}

pub fn sandbox_mark_path(dest: &Path) -> Result<PathBuf> {
    let name = dest
        .file_name()
        .ok_or_else(|| Error::message("sandbox destination has no file name"))?
        .to_string_lossy();
    Ok(dest.with_file_name(format!("{name}.vcc-git-sync-sandbox.json")))
}

/// Copy `source` to a new directory and mark that directory as a sandbox.
///
/// `Library`, `Temp`, `Logs`, and `obj` at the project root are left behind.
/// Symlinks are not recreated, so later writes cannot escape through them.
pub fn sandbox_copy(source: &Path, dest: Option<&Path>) -> Result<SandboxCopy> {
    sandbox_copy_with_progress(source, dest, None)
}

/// [`sandbox_copy`] with optional real-time file and byte copy progress updates.
pub fn sandbox_copy_with_progress(
    source: &Path,
    dest: Option<&Path>,
    progress: Option<&crate::progress::ProgressContext>,
) -> Result<SandboxCopy> {
    let source_meta = fs::symlink_metadata(source).map_err(|e| Error::io(source, e))?;
    if !source_meta.is_dir() {
        return Err(Error::message(format!(
            "sandbox source is not a directory: {}",
            source.display()
        )));
    }
    if source_meta.file_type().is_symlink() {
        return Err(Error::safety(
            "refusing to sandbox-copy a symlinked project root",
        ));
    }
    let dest = match dest {
        Some(path) => path.to_path_buf(),
        None => default_dest(source)?,
    };
    if paths_overlap(source, &dest)? {
        return Err(Error::safety(format!(
            "refusing sandbox copy: destination {} equals or contains source {}",
            dest.display(),
            source.display()
        )));
    }
    let mark_path = sandbox_mark_path(&dest)?;
    if paths_overlap(source, &mark_path)? {
        return Err(Error::safety(
            "refusing sandbox copy: the sandbox mark would fall inside the source tree",
        ));
    }
    if dest.exists() && !is_empty_dir(&dest)? {
        return Err(Error::message(format!(
            "sandbox destination already exists and is not empty: {}",
            dest.display()
        )));
    }
    if mark_path.exists() {
        return Err(Error::message(format!(
            "sandbox mark already exists: {}",
            mark_path.display()
        )));
    }
    let mut tracker = if let Some(ctx) = progress {
        let (files_total, bytes_total) = count_tree_totals(source, true)?;
        let mut t = CopyTracker {
            ctx,
            files_total,
            bytes_total,
            files_done: 0,
            bytes_done: 0,
            last_emit: std::time::Instant::now(),
        };
        t.emit(true);
        Some(t)
    } else {
        None
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    fs::create_dir_all(&dest).map_err(|e| Error::io(&dest, e))?;

    let mut files_copied = 0u64;
    let mut skipped_symlinks = Vec::new();
    let copy_result = copy_tree(
        source,
        &dest,
        true,
        &mut files_copied,
        &mut skipped_symlinks,
        tracker.as_mut(),
    );
    if let Err(err) = copy_result {
        let _ = fs::remove_dir_all(&dest);
        return Err(err);
    }
    if let Err(err) = neutralize_copied_git(&dest) {
        let _ = fs::remove_dir_all(&dest);
        return Err(err);
    }
    if let Some(t) = tracker.as_mut() {
        t.emit(true);
    }

    let mark = SandboxMark {
        source: git_posix_path(source).unwrap_or_else(|_| source.display().to_string()),
        dest: git_posix_path(&dest).unwrap_or_else(|_| dest.display().to_string()),
        created_at: now_rfc3339(),
        excluded: EXCLUDED_ROOT_DIRS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        files_copied,
        skipped_symlinks,
        kind: None,
    };
    write_mark(&mark_path, &mark)?;
    Ok(SandboxCopy {
        source: source.to_path_buf(),
        dest,
        mark_path,
        mark,
    })
}

/// The record that the user started sync on a real project in place
/// (DESIGN §22, 2026-12-02). It lives in `.git/vcc-git-sync/`, which the start
/// itself created, and names the folder it was written for: a copy or a move
/// of the folder carries the file but not the path, and is refused.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RealProjectRecord {
    pub v: u32,
    /// The project folder, as [`git_posix_path`] wrote it.
    pub path: String,
    pub started_at: String,
    pub host: String,
}

/// `.git/vcc-git-sync/real-project.json` of a project folder.
pub fn real_project_record_path(dest: &Path) -> PathBuf {
    dest.join(".git")
        .join("vcc-git-sync")
        .join("real-project.json")
}

/// Write the in-place record. Called only by the explicit "start sync here"
/// operation, right after it created `.git` (DESIGN §22, 2026-12-02).
pub fn write_real_project_record(dest: &Path, host: &str) -> Result<RealProjectRecord> {
    let git = dest.join(".git");
    let meta = fs::symlink_metadata(&git).map_err(|e| Error::io(&git, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::safety(
            "refusing to record an in-place start: .git is not a real directory",
        ));
    }
    let record = RealProjectRecord {
        v: 1,
        path: git_posix_path(dest)?,
        started_at: now_rfc3339(),
        host: host.to_string(),
    };
    let path = real_project_record_path(dest);
    if let Some(dir) = path.parent() {
        crate::pathsafe::create_real_dir(dir)?;
    }
    let mut text = serde_json::to_string_pretty(&record)?;
    text.push('\n');
    crate::pathsafe::replace_file(&path, text.as_bytes())?;
    Ok(record)
}

/// What allows the app to write to a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncTarget {
    /// A sandbox copy or this app's clone (sibling mark file).
    Sandbox(SandboxMark),
    /// A real project where the user started sync in place.
    RealProject(RealProjectRecord),
}

/// `Ok(None)` when the folder has neither a sandbox mark nor an in-place
/// record. A mark or record that exists but does not fit is an error.
pub fn sync_target(dest: &Path) -> Result<Option<SyncTarget>> {
    let mark_path = sandbox_mark_path(dest)?;
    if fs::symlink_metadata(&mark_path).is_ok() {
        return require_sandbox(dest).map(|mark| Some(SyncTarget::Sandbox(mark)));
    }
    Ok(real_project_record(dest)?.map(SyncTarget::RealProject))
}

/// The in-place record of `dest`, checked: `.git` is a real directory, the
/// file parses as version 1, and it names this folder.
pub fn real_project_record(dest: &Path) -> Result<Option<RealProjectRecord>> {
    let git = dest.join(".git");
    match fs::symlink_metadata(&git) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        _ => return Ok(None),
    }
    let path = real_project_record_path(dest);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::io(&path, err)),
    };
    let record: RealProjectRecord = serde_json::from_str(crate::strip_bom(&text))
        .ok()
        .filter(|record: &RealProjectRecord| record.v == 1)
        .ok_or_else(|| {
            Error::safety(format!(
                "refusing to use {}: the in-place start record cannot be read",
                path.display()
            ))
        })?;
    if !same_path(dest, Path::new(&record.path))? {
        return Err(Error::safety(format!(
            "refusing to modify {}: sync was started in place at {}, not here (a moved or copied folder)",
            dest.display(),
            record.path
        )));
    }
    Ok(Some(record))
}

/// A marked sandbox, or a real project where sync was started in place.
/// Everything that writes to a project folder goes through this.
pub fn require_sync_target(dest: &Path) -> Result<SyncTarget> {
    sync_target(dest)?.ok_or_else(|| {
        Error::safety(format!(
            "refusing to modify {}: it is not a marked sandbox copy (missing {}) and sync was not started here (missing {})",
            dest.display(),
            sandbox_mark_path(dest)
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            real_project_record_path(dest).display()
        ))
    })
}

pub fn require_sandbox(dest: &Path) -> Result<SandboxMark> {
    let mark_path = sandbox_mark_path(dest)?;
    let text = fs::read_to_string(&mark_path).map_err(|_| {
        Error::safety(format!(
            "refusing to modify {}: it is not a marked sandbox copy (missing {})",
            dest.display(),
            mark_path.display()
        ))
    })?;
    let mark: SandboxMark = serde_json::from_str(crate::strip_bom(&text))?;
    if !same_path(dest, Path::new(&mark.dest))? {
        return Err(Error::safety(format!(
            "sandbox mark does not belong to this directory (mark dest {}, asked {})",
            mark.dest,
            dest.display()
        )));
    }
    if mark.source_is_folder() && paths_overlap(Path::new(&mark.source), dest)? {
        return Err(Error::safety(
            "sandbox mark says the copy overlaps the source; refusing to use it",
        ));
    }
    // Copies made before hook paths were normalized still have
    // `core.hooksPath` set to a `\\?\` directory. Clear that once.
    heal_legacy_hooks(dest)?;
    Ok(mark)
}

fn heal_legacy_hooks(dest: &Path) -> Result<()> {
    let git = dest.join(".git");
    if !git.is_dir() {
        return Ok(());
    }
    let config = git.join("config");
    let legacy = git.join("vcc-git-sync-no-hooks");
    let has_hooks_path = config.is_file()
        && fs::read_to_string(&config)
            .map(|text| text.lines().any(config_line_points_outside))
            .unwrap_or(false);
    if !has_hooks_path && !legacy.exists() {
        return Ok(());
    }
    if config.is_file() {
        let text = fs::read_to_string(&config).map_err(|e| Error::io(&config, e))?;
        if text.lines().any(config_line_points_outside) {
            let mut filtered = text
                .lines()
                .filter(|line| !config_line_points_outside(line))
                .collect::<Vec<_>>()
                .join("\n");
            filtered.push('\n');
            fs::write(&config, filtered).map_err(|e| Error::io(&config, e))?;
        }
    }
    if git.join("hooks").is_dir() {
        relocate_copied_hooks(&git)?;
    }
    if legacy.exists() {
        let parked = git.join("hooks.vcc-git-sync-legacy-no-hooks");
        let parked = if parked.exists() {
            git.join(format!(
                "hooks.vcc-git-sync-legacy-no-hooks-{}",
                stamp_for_path()
            ))
        } else {
            parked
        };
        fs::rename(&legacy, &parked).map_err(|e| Error::io(&legacy, e))?;
    }
    Ok(())
}

fn default_dest(source: &Path) -> Result<PathBuf> {
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(std::env::temp_dir()
        .join("vcc-git-sync-sandbox")
        .join(format!("{safe}-{}", stamp_for_path())))
}

fn is_empty_dir(path: &Path) -> Result<bool> {
    if !path.is_dir() {
        return Ok(false);
    }
    let mut entries = fs::read_dir(path).map_err(|e| Error::io(path, e))?;
    Ok(entries.next().is_none())
}

struct CopyTracker<'a> {
    ctx: &'a crate::progress::ProgressContext,
    files_total: u64,
    bytes_total: u64,
    files_done: u64,
    bytes_done: u64,
    last_emit: std::time::Instant,
}

impl CopyTracker<'_> {
    fn emit(&mut self, force: bool) {
        if !force && self.last_emit.elapsed() < std::time::Duration::from_millis(120) {
            return;
        }
        let pct = if self.bytes_total > 0 {
            ((self.bytes_done.min(self.bytes_total) as u128 * 100) / self.bytes_total as u128)
                .min(100) as u8
        } else if self.files_total > 0 {
            ((self.files_done.min(self.files_total) as u128 * 100) / self.files_total as u128)
                .min(100) as u8
        } else {
            100
        };
        self.ctx.emit_stage(
            "copy",
            "プロジェクトファイルを複製中",
            self.files_done,
            Some(self.files_total),
            Some(self.bytes_done),
            Some(self.bytes_total),
            Some(pct),
        );
        self.last_emit = std::time::Instant::now();
    }
}

fn count_tree_totals(src: &Path, at_root: bool) -> Result<(u64, u64)> {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let entries = fs::read_dir(src).map_err(|e| Error::io(src, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(src, e))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if at_root
            && EXCLUDED_ROOT_DIRS
                .iter()
                .any(|ex| name_text.eq_ignore_ascii_case(ex))
        {
            continue;
        }
        let from = entry.path();
        let meta = fs::symlink_metadata(&from).map_err(|e| Error::io(&from, e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let (sub_files, sub_bytes) = count_tree_totals(&from, false)?;
            files = files.saturating_add(sub_files);
            bytes = bytes.saturating_add(sub_bytes);
        } else if meta.is_file() {
            files = files.saturating_add(1);
            bytes = bytes.saturating_add(meta.len());
        }
    }
    Ok((files, bytes))
}

fn copy_tree(
    src: &Path,
    dst: &Path,
    at_root: bool,
    files_copied: &mut u64,
    skipped_symlinks: &mut Vec<String>,
    mut tracker: Option<&mut CopyTracker<'_>>,
) -> Result<()> {
    let entries = fs::read_dir(src).map_err(|e| Error::io(src, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(src, e))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if at_root
            && EXCLUDED_ROOT_DIRS
                .iter()
                .any(|ex| name_text.eq_ignore_ascii_case(ex))
        {
            continue;
        }
        let from = entry.path();
        let meta = fs::symlink_metadata(&from).map_err(|e| Error::io(&from, e))?;
        let to = dst.join(&name);
        if meta.file_type().is_symlink() {
            skipped_symlinks.push(from.display().to_string());
            continue;
        }
        if meta.is_dir() {
            fs::create_dir(&to).map_err(|e| Error::io(&to, e))?;
            copy_tree(
                &from,
                &to,
                false,
                files_copied,
                skipped_symlinks,
                tracker.as_deref_mut(),
            )?;
        } else if meta.is_file() {
            copy_file(&from, &to, tracker.as_deref_mut())?;
            *files_copied += 1;
            if let Some(t) = tracker.as_deref_mut() {
                t.files_done = t.files_done.saturating_add(1);
                t.emit(false);
            }
        }
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path, mut tracker: Option<&mut CopyTracker<'_>>) -> Result<()> {
    let mut input = File::open(from).map_err(|e| Error::io(from, e))?;
    let mut output = File::create(to).map_err(|e| Error::io(to, e))?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| Error::io(from, e))?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n]).map_err(|e| Error::io(to, e))?;
        if let Some(t) = tracker.as_deref_mut() {
            t.bytes_done = t.bytes_done.saturating_add(n as u64);
            t.emit(false);
        }
    }
    Ok(())
}

fn neutralize_copied_git(dest: &Path) -> Result<()> {
    let git = dest.join(".git");
    if !git.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(&git).map_err(|e| Error::io(&git, e))?;
    if meta.file_type().is_symlink() || meta.is_file() {
        // A gitfile points at a gitdir that may be the original project.
        fs::remove_file(&git).map_err(|e| Error::io(&git, e))?;
        return Ok(());
    }
    // A `commondir` makes this a linked worktree of another repository
    // (possibly the original project); alternates borrow its objects.
    for rel in [
        "commondir",
        "config.worktree",
        "objects/info/alternates",
        "objects/info/http-alternates",
        "info/attributes",
    ] {
        remove_copied_file(&git.join(rel))?;
    }
    // Engine state that belongs to the source folder, not to the copy: the
    // onboarding journal (its remote would be contacted), the in-place
    // start record, and the install id (the copy is another clone).
    for rel in [
        "vcc-git-sync/onboard.json",
        "vcc-git-sync/real-project.json",
        "vcc-git-sync-install-id",
    ] {
        remove_copied_file(&git.join(rel))?;
    }
    // Copied hooks can contain absolute paths back to the original project.
    // Move them aside instead of pointing core.hooksPath at a `\\?\` directory:
    // Git for Windows cannot spawn that prefix, and git-lfs then writes its
    // own hooks into it. Lock pushes also pass --no-verify. A later
    // `git lfs install --local` (init) writes fresh hooks into `.git/hooks`.
    relocate_copied_hooks(&git)?;
    rebuild_copied_config(&git)?;
    Ok(())
}

fn remove_copied_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            fs::remove_dir_all(path).map_err(|e| Error::io(path, e))
        }
        Ok(_) => fs::remove_file(path).map_err(|e| Error::io(path, e)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::io(path, err)),
    }
}

/// Settings of a copied `.git/config` that are kept. Everything else is
/// dropped: a config from someone else's folder can name programs (hooks
/// path, filters, credential helpers, ssh command, fsmonitor, diff and merge
/// drivers), include other files, or send pushes elsewhere (`pushurl`,
/// `insteadOf`, `lfs.url`), and line-by-line filtering cannot tell all of
/// those apart. The engine's own LFS filter settings are written again by
/// `git lfs install --local`.
fn kept_config_key(key: &str) -> bool {
    matches!(
        key,
        "core.repositoryformatversion"
            | "core.filemode"
            | "core.bare"
            | "core.ignorecase"
            | "core.precomposeunicode"
            | "core.logallrefupdates"
            | "core.autocrlf"
            | "core.longpaths"
            | "core.symlinks"
            | "extensions.objectformat"
            | "extensions.compatobjectformat"
            | "extensions.refstorage"
            | "remote.origin.url"
            | "remote.origin.fetch"
            | "branch.main.remote"
            | "branch.main.merge"
            | "lfs.repositoryformatversion"
    )
}

/// Replace the copied `.git/config` with only the [`kept_config_key`]
/// settings. Git reads the file (`--list -z`, includes not followed), so
/// unusual spellings parse exactly as git would parse them.
fn rebuild_copied_config(git: &Path) -> Result<()> {
    let config = git.join("config");
    let meta = match fs::symlink_metadata(&config) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(Error::io(&config, err)),
    };
    if !meta.is_file() {
        remove_copied_file(&config)?;
        return Ok(());
    }
    let config_arg = git_posix_path(&config)?;
    let mut cmd = crate::process::command("git");
    crate::git_ops::harden_git(&mut cmd, true);
    // Run outside the copied `.git` directory: Git performs repository
    // discovery on `cwd` before `git config --no-includes --file` runs,
    // which would parse the untrusted `.git/config` early (failing on
    // nonexistent `core.worktree` paths and following `[include]`).
    let output = cmd
        .current_dir(std::env::temp_dir())
        .args([
            "config",
            "--no-includes",
            "--file",
            &config_arg,
            "--list",
            "-z",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Error::io(&config, e))?;
    if !output.status.success() {
        return Err(Error::safety(format!(
            "コピーした .git/config を読めないので、コピーを使いません: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut had_lfs = false;
    let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for entry in text.split_terminator('\0') {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        if key.starts_with("filter.lfs.") {
            had_lfs = true;
        }
        if !kept_config_key(key) || value.contains(['\n', '\r', '\0']) {
            continue;
        }
        if key == "core.bare" && value != "false" {
            continue;
        }
        let Some((section, name)) = key.rsplit_once('.') else {
            continue;
        };
        let header = match section.split_once('.') {
            Some((head, sub)) => format!("[{head} \"{sub}\"]"),
            None => format!("[{section}]"),
        };
        let line = (name.to_string(), value.to_string());
        match sections.iter_mut().find(|(h, _)| *h == header) {
            Some((_, lines)) => lines.push(line),
            None => sections.push((header, vec![line])),
        }
    }
    let mut out = String::new();
    for (header, lines) in &sections {
        out.push_str(header);
        out.push('\n');
        for (name, value) in lines {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            out.push_str(&format!("\t{name} = \"{escaped}\"\n"));
        }
    }
    let tmp = git.join("config.vcc-git-sync-rebuilt");
    remove_copied_file(&tmp)?;
    fs::write(&tmp, out).map_err(|e| Error::io(&tmp, e))?;
    fs::rename(&tmp, &config).map_err(|e| Error::io(&config, e))?;
    if had_lfs {
        if let Some(dest) = git.parent() {
            crate::git_ops::install_lfs_local(dest)?;
        }
    }
    Ok(())
}

fn config_line_points_outside(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
        return false;
    }
    let key = trimmed.split('=').next().unwrap_or("").trim();
    key.eq_ignore_ascii_case("worktree")
        || key.eq_ignore_ascii_case("gitdir")
        || key.eq_ignore_ascii_case("hookspath")
        || key.eq_ignore_ascii_case("core.hookspath")
}

fn relocate_copied_hooks(git: &Path) -> Result<()> {
    let hooks = git.join("hooks");
    if !hooks.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(&hooks).map_err(|e| Error::io(&hooks, e))?;
    if meta.file_type().is_symlink() {
        fs::remove_file(&hooks).map_err(|e| Error::io(&hooks, e))?;
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    let mut disabled = git.join("hooks.vcc-git-sync-disabled");
    if disabled.exists() {
        disabled = git.join(format!("hooks.vcc-git-sync-disabled-{}", stamp_for_path()));
    }
    fs::rename(&hooks, &disabled).map_err(|e| Error::io(&hooks, e))?;
    Ok(())
}

fn write_mark(path: &Path, mark: &SandboxMark) -> Result<()> {
    let json = serde_json::to_string_pretty(mark)?;
    fs::write(path, json).map_err(|e| Error::io(path, e))
}

/// Mark an existing Git checkout, such as a clone of a sandbox remote.
///
/// The project files are not copied or modified. `source` is recorded only so
/// the mark can prove it does not overlap the checkout.
pub fn mark_existing_sandbox(dest: &Path, source: &Path) -> Result<SandboxMark> {
    let source_meta = fs::symlink_metadata(source).map_err(|e| Error::io(source, e))?;
    if !source_meta.is_dir() || source_meta.file_type().is_symlink() {
        return Err(Error::message(
            "sandbox mark source must be a real directory",
        ));
    }
    let dest_meta = fs::symlink_metadata(dest).map_err(|e| Error::io(dest, e))?;
    if !dest_meta.is_dir() || dest_meta.file_type().is_symlink() {
        return Err(Error::message(
            "sandbox mark destination must be a real directory",
        ));
    }
    if !dest.join(".git").is_dir() {
        return Err(Error::message(
            "refusing to mark a directory that is not a git checkout",
        ));
    }
    if paths_overlap(source, dest)? {
        return Err(Error::safety(
            "refusing sandbox mark: destination equals or contains the source",
        ));
    }
    let mark_path = sandbox_mark_path(dest)?;
    if paths_overlap(source, &mark_path)? {
        return Err(Error::safety(
            "refusing sandbox mark: the mark would fall inside the source tree",
        ));
    }
    if mark_path.exists() {
        return Err(Error::message(format!(
            "sandbox mark already exists: {}",
            mark_path.display()
        )));
    }
    let mark = SandboxMark {
        source: git_posix_path(source)?,
        dest: git_posix_path(dest)?,
        created_at: now_rfc3339(),
        excluded: Vec::new(),
        files_copied: 0,
        skipped_symlinks: Vec::new(),
        kind: None,
    };
    write_mark(&mark_path, &mark)?;
    require_sandbox(dest)?;
    Ok(mark)
}

/// Mark a folder that this app just cloned from `remote` into a place that
/// did not exist or was empty (DESIGN §10A.4 C). Like any sandbox, the app
/// may then write to it. Nothing that existed before is under it.
pub fn mark_clone(dest: &Path, remote: &str) -> Result<SandboxMark> {
    let dest_meta = fs::symlink_metadata(dest).map_err(|e| Error::io(dest, e))?;
    if !dest_meta.is_dir() || dest_meta.file_type().is_symlink() {
        return Err(Error::message("clone destination must be a real directory"));
    }
    if !dest.join(".git").is_dir() {
        return Err(Error::message(
            "refusing to mark a directory that is not a git checkout",
        ));
    }
    let mark_path = sandbox_mark_path(dest)?;
    if mark_path.exists() {
        return Err(Error::message(format!(
            "sandbox mark already exists: {}",
            mark_path.display()
        )));
    }
    let mark = SandboxMark {
        source: remote.to_string(),
        dest: git_posix_path(dest)?,
        created_at: now_rfc3339(),
        excluded: Vec::new(),
        files_copied: 0,
        skipped_symlinks: Vec::new(),
        kind: Some(KIND_CLONE.to_string()),
    };
    write_mark(&mark_path, &mark)?;
    require_sandbox(dest)?;
    Ok(mark)
}
