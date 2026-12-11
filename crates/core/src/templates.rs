// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Unity repo templates embedded from `templates/`.
//!
//! Existing `.gitignore` and `.gitattributes` files are left in place.
//! The managed VPM block is the only region this module rewrites. The
//! onboard helpers (rules the user picked on the confirmation screen) only
//! append inside their own marked blocks.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::error::{Error, Result};

const GITIGNORE: &str = include_str!("../../../templates/.gitignore");
const GITATTRIBUTES: &str = include_str!("../../../templates/.gitattributes");

pub const MANAGED_START: &str =
    "# >>> vcc-git-sync managed: VPM packages (自動生成。手で編集しない) >>>";
pub const MANAGED_END: &str = "# <<< vcc-git-sync managed <<<";

const MANIFEST_EOL_LINES: &[&str] = &[
    "/Packages/manifest.json text eol=lf",
    "/Packages/packages-lock.json text eol=lf",
    "/Packages/vpm-manifest.json text eol=lf",
];

/// Write the embedded templates when the destination files are absent.
pub fn install_templates(project: &Path) -> Result<()> {
    write_if_absent(&project.join(".gitignore"), GITIGNORE)?;
    write_if_absent(&project.join(".gitattributes"), GITATTRIBUTES)?;
    Ok(())
}

/// Append the manifest `eol=lf` lines when an existing attributes file lacks them.
///
/// This does not renormalize other paths. Callers must not rewrite blobs that
/// are already in HEAD when the only difference is the newline style.
pub fn ensure_manifest_eol(project: &Path) -> Result<()> {
    let path = project.join(".gitattributes");
    if !regular_file(&path)? {
        return Ok(());
    }
    // Bytes: a file that is not UTF-8 (written by another PC or tool) is
    // kept as it is, and only ASCII lines are appended.
    let mut bytes = fs::read(&path).map_err(|e| Error::io(&path, e))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut changed = false;
    for line in MANIFEST_EOL_LINES {
        // Compare without a leading BOM (git skips it too), but keep it in
        // the text that is written back.
        if crate::strip_bom(&text)
            .lines()
            .any(|existing| existing.trim() == *line)
        {
            continue;
        }
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        changed = true;
    }
    if changed {
        crate::pathsafe::replace_file(&path, &bytes)?;
    }
    Ok(())
}

/// `true` for a regular file, `false` when nothing is there. A symlink (or
/// anything else) is refused before it is read or written: following it
/// would read or rewrite a file outside the project.
fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::safety(format!(
            "{} is a symlink; refusing to read or rewrite it (シンボリックリンクは同期しない)",
            path.display()
        ))),
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(Error::safety(format!(
            "{} is not a regular file; refusing to rewrite it",
            path.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(Error::io(path, err)),
    }
}

/// How many manifest `eol=lf` lines [`ensure_manifest_eol`] would append to
/// an existing `.gitattributes` (0 when it has them all or there is none).
pub fn manifest_eol_missing(project: &Path) -> usize {
    let path = project.join(".gitattributes");
    if !matches!(regular_file(&path), Ok(true)) {
        return 0;
    }
    let Ok(bytes) = fs::read(&path) else {
        return 0;
    };
    let text = String::from_utf8_lossy(&bytes);
    MANIFEST_EOL_LINES
        .iter()
        .filter(|line| {
            !crate::strip_bom(&text)
                .lines()
                .any(|existing| existing.trim() == **line)
        })
        .count()
}

pub(crate) fn manifest_json_rel(path: &str) -> bool {
    matches!(
        path,
        "Packages/manifest.json" | "Packages/packages-lock.json" | "Packages/vpm-manifest.json"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PackageSyncPlan {
    /// `--track-packages-content`: keep package directories in Git.
    pub track_contents: bool,
    /// Handmade or locally modified package directories to un-ignore.
    pub track_dirs: Vec<String>,
}

/// Replace the managed block. The default ignores package directories.
pub fn sync_managed_block(project: &Path, plan: &PackageSyncPlan) -> Result<()> {
    let path = project.join(".gitignore");
    let block = render_managed_block(plan);
    // Bytes: the block is replaced or appended without touching the rest,
    // even when the file is not UTF-8.
    let (mut bytes, existed) = if regular_file(&path)? {
        (fs::read(&path).map_err(|e| Error::io(&path, e))?, true)
    } else {
        (GITIGNORE.as_bytes().to_vec(), false)
    };
    if let Some(rewritten) = replace_managed_block_bytes(&bytes, &block) {
        if existed && rewritten == bytes {
            return Ok(());
        }
        bytes = rewritten;
    } else {
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(block.as_bytes());
    }
    crate::pathsafe::replace_file(&path, &bytes)
}

/// The `.gitignore` the first commit would get, for a read-only preview.
pub fn gitignore_preview(plan: &PackageSyncPlan) -> String {
    let block = render_managed_block(plan);
    replace_managed_block(GITIGNORE, &block).unwrap_or_else(|| format!("{GITIGNORE}\n{block}"))
}

/// The embedded `.gitattributes`, for a read-only preview.
pub fn gitattributes_template() -> &'static str {
    GITATTRIBUTES
}

pub fn render_managed_block(plan: &PackageSyncPlan) -> String {
    let mut body = String::from(MANAGED_START);
    body.push('\n');
    if plan.track_contents {
        body.push_str("# --track-packages-content: Packages 配下の中身も追跡する\n");
    } else {
        body.push_str(
            "# package.json の name/version が vpm-manifest.json の locked と一致するフォルダは同期しない。\n",
        );
        body.push_str("/Packages/*\n");
        body.push_str("!/Packages/manifest.json\n");
        body.push_str("!/Packages/packages-lock.json\n");
        body.push_str("!/Packages/vpm-manifest.json\n");
        let mut names: Vec<&str> = plan
            .track_dirs
            .iter()
            .map(String::as_str)
            .filter(|name| package_dir_ok(name))
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            body.push_str("!/Packages/");
            body.push_str(name);
            body.push_str("/\n");
            body.push_str("!/Packages/");
            body.push_str(name);
            body.push_str("/**\n");
        }
    }
    body.push_str(MANAGED_END);
    body.push('\n');
    body
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len())
        .position(|window| window == needle)
}

/// [`replace_managed_block`] on bytes.
fn replace_managed_block_bytes(bytes: &[u8], block: &str) -> Option<Vec<u8>> {
    let start = find_bytes(bytes, MANAGED_START.as_bytes())?;
    let end_rel = find_bytes(&bytes[start..], MANAGED_END.as_bytes())?;
    let end = start + end_rel + MANAGED_END.len();
    let mut out = Vec::with_capacity(bytes.len() + block.len());
    out.extend_from_slice(&bytes[..start]);
    out.extend_from_slice(block.trim_end_matches('\n').as_bytes());
    out.extend_from_slice(&bytes[end..]);
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    Some(out)
}

fn replace_managed_block(text: &str, block: &str) -> Option<String> {
    let start = text.find(MANAGED_START)?;
    let end_rel = text[start..].find(MANAGED_END)?;
    let end = start + end_rel + MANAGED_END.len();
    let mut out = String::new();
    out.push_str(&text[..start]);
    out.push_str(block.trim_end_matches('\n'));
    out.push_str(&text[end..]);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

pub(crate) fn package_dir_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\'])
        && !name.contains("..")
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

// ---------------------------------------------------------------------------
// Onboard remediation: rules the user chose on the confirmation screen.
// Every helper below only appends to the end of `.gitignore` /
// `.gitattributes`. Existing lines are never removed or rewritten.
// ---------------------------------------------------------------------------

pub const ONBOARD_LFS_START: &str = "# >>> vcc-git-sync onboard: lfs >>>";
pub const ONBOARD_LFS_END: &str = "# <<< vcc-git-sync onboard: lfs <<<";
pub const ONBOARD_IGNORE_START: &str = "# >>> vcc-git-sync onboard: ignore >>>";
pub const ONBOARD_IGNORE_END: &str = "# <<< vcc-git-sync onboard: ignore <<<";
pub const TEMPLATE_IGNORE_START: &str = "# >>> vcc-git-sync onboard: gitignore template >>>";
pub const TEMPLATE_IGNORE_END: &str = "# <<< vcc-git-sync onboard: gitignore template <<<";
pub const TEMPLATE_LFS_START: &str = "# >>> vcc-git-sync onboard: gitattributes template >>>";
pub const TEMPLATE_LFS_END: &str = "# <<< vcc-git-sync onboard: gitattributes template <<<";

const LFS_SUFFIX: &str = " filter=lfs diff=lfs merge=lfs -text";

/// Top-level folders that must never be ignored or sent to LFS as a whole
/// or in part (Git, this app, Unity settings, package manifests).
const PROTECTED_TREES: &[&str] = &[".git", ".vcc-git-sync", "ProjectSettings", "Packages"];

/// Check and normalize a path the user picked for "LFS に入れる" or "送らない".
///
/// `\` becomes `/`, a leading `./` is dropped, and a trailing `/` (a folder)
/// is kept. Absolute paths, drive letters, control characters, `.` / `..`
/// segments, and paths that would hide or redirect Git, this app's files,
/// `ProjectSettings/`, `Packages/`, `.gitignore`, `.gitattributes`, or all of
/// `Assets/` are refused. Paths below `Assets/` are allowed.
pub fn normalize_choice_path(raw: &str) -> Result<String> {
    let invalid = |why: &str| {
        Error::message(format!(
            "「{}」は指定できません（{why}）。",
            raw.chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect::<String>()
        ))
    };
    let mut path = raw.replace('\\', "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_string();
    }
    if path.is_empty() || path == "/" {
        return Err(invalid("空のパス"));
    }
    if path.chars().any(char::is_control) {
        return Err(invalid("制御文字や改行を含む"));
    }
    if path.starts_with('/') {
        return Err(invalid("プロジェクトの中の相対パスにしてください"));
    }
    if path.contains(':') {
        return Err(invalid("ドライブ名や : は使えません"));
    }
    let dir = path.ends_with('/');
    let body = path.trim_end_matches('/');
    if body.len() + 1 < path.len() {
        return Err(invalid("末尾の / が重なっている"));
    }
    let segments: Vec<&str> = body.split('/').collect();
    if segments
        .iter()
        .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
    {
        return Err(invalid(". や .. や空の区切りは使えません"));
    }
    let first = segments[0];
    if PROTECTED_TREES
        .iter()
        .any(|name| first.eq_ignore_ascii_case(name))
    {
        return Err(invalid(
            "Git・同期・Unity の設定やパッケージの管理に使う場所",
        ));
    }
    let last = segments[segments.len() - 1];
    if last.eq_ignore_ascii_case(".gitignore") || last.eq_ignore_ascii_case(".gitattributes") {
        return Err(invalid("同期の設定ファイル"));
    }
    if segments.len() == 1 && first.eq_ignore_ascii_case("Assets") {
        return Err(invalid("Assets フォルダ全体は指定できません"));
    }
    Ok(if dir {
        format!("{body}/")
    } else {
        body.to_string()
    })
}

/// Escape `\ * ? [ ]` so Git reads them as plain characters.
fn escape_glob(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The `.gitattributes` line that sends `path` (normalized) to LFS. A folder
/// (`dir/`) covers everything below it.
pub fn lfs_rule(path: &str) -> String {
    let (body, dir) = match path.strip_suffix('/') {
        Some(body) => (body, true),
        None => (path, false),
    };
    let mut pattern = format!("/{}", escape_glob(body).replace(' ', "[[:space:]]"));
    if dir {
        pattern.push_str("/**");
    }
    format!("{pattern}{LFS_SUFFIX}")
}

fn ignore_pattern(body: &str, dir: bool) -> String {
    let escaped = escape_glob(body);
    let mut out = String::from("/");
    if dir {
        out.push_str(&escaped);
        out.push('/');
    } else {
        let trimmed = escaped.trim_end_matches(' ');
        out.push_str(trimmed);
        for _ in 0..escaped.len() - trimmed.len() {
            out.push_str("\\ ");
        }
    }
    out
}

/// The `.gitignore` lines that keep `path` (normalized) out of Git. A path
/// under `Assets/` also gets its `.meta` (a folder `Assets/A/B/` has its
/// `.meta` at `Assets/A/B.meta`), so Unity's GUID pair leaves together.
pub fn ignore_rules(path: &str) -> Vec<String> {
    let (body, dir) = match path.strip_suffix('/') {
        Some(body) => (body, true),
        None => (path, false),
    };
    let mut out = vec![ignore_pattern(body, dir)];
    let in_assets = body
        .split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("Assets"))
        && body.contains('/');
    if in_assets && !body.to_ascii_lowercase().ends_with(".meta") {
        out.push(ignore_pattern(&format!("{body}.meta"), false));
    }
    out
}

fn existing_lines(text: &str) -> HashSet<String> {
    crate::strip_bom(text)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// Non-comment rules of the embedded `.gitignore` that `existing` lacks.
/// The managed VPM block is left to [`sync_managed_block`].
pub fn gitignore_template_missing(existing: &str) -> Vec<String> {
    let have = existing_lines(existing);
    let mut out: Vec<String> = Vec::new();
    let mut in_managed = false;
    for line in GITIGNORE.lines() {
        let line = line.trim();
        if line == MANAGED_START {
            in_managed = true;
            continue;
        }
        if line == MANAGED_END {
            in_managed = false;
            continue;
        }
        if in_managed || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !have.contains(line) && !out.iter().any(|item| item == line) {
            out.push(line.to_string());
        }
    }
    out
}

/// LFS rules of the embedded `.gitattributes` whose pattern `existing` does
/// not mention yet. A pattern the user already set (even to something else)
/// is left to the user's line. `* text=auto` is never added to an existing
/// file, so no other file's line endings change.
pub fn gitattributes_template_missing(existing: &str) -> Vec<String> {
    let patterns: HashSet<String> = crate::strip_bom(existing)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect();
    GITATTRIBUTES
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("filter=lfs") && !line.starts_with('#'))
        .filter(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|pattern| !patterns.contains(pattern))
        })
        .map(str::to_string)
        .collect()
}

/// Add `lines` inside the marked block of `text` (created at the end when
/// absent). `None` when every line is already in the file.
fn merge_block(text: &str, start: &str, end: &str, lines: &[String]) -> Option<String> {
    let have = existing_lines(text);
    let mut new_lines: Vec<&String> = Vec::new();
    for line in lines {
        if !have.contains(line.trim()) && !new_lines.contains(&line) {
            new_lines.push(line);
        }
    }
    if new_lines.is_empty() {
        return None;
    }
    if let Some(begin) = text.find(start) {
        if let Some(end_rel) = text[begin..].find(end) {
            let insert_at = begin + end_rel;
            let mut out = String::with_capacity(text.len() + 64);
            out.push_str(&text[..insert_at]);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            for line in new_lines {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str(&text[insert_at..]);
            return Some(out);
        }
    }
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(start);
    out.push('\n');
    for line in new_lines {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(end);
    out.push('\n');
    Some(out)
}

/// The user's choices applied to `.gitignore` text: the missing template
/// rules (when asked) and the ignore rules for normalized `extra_ignore`.
/// `None` when nothing would change.
pub fn apply_gitignore_choices(
    text: &str,
    append_template: bool,
    extra_ignore: &[String],
) -> Option<String> {
    let mut current = text.to_string();
    let mut changed = false;
    if append_template {
        let missing = gitignore_template_missing(&current);
        if let Some(next) = merge_block(
            &current,
            TEMPLATE_IGNORE_START,
            TEMPLATE_IGNORE_END,
            &missing,
        ) {
            current = next;
            changed = true;
        }
    }
    let rules: Vec<String> = extra_ignore
        .iter()
        .flat_map(|path| ignore_rules(path))
        .collect();
    if let Some(next) = merge_block(&current, ONBOARD_IGNORE_START, ONBOARD_IGNORE_END, &rules) {
        current = next;
        changed = true;
    }
    changed.then_some(current)
}

/// [`apply_gitignore_choices`] for `.gitattributes`.
pub fn apply_gitattributes_choices(
    text: &str,
    append_template: bool,
    extra_lfs: &[String],
) -> Option<String> {
    let mut current = text.to_string();
    let mut changed = false;
    if append_template {
        let missing = gitattributes_template_missing(&current);
        if let Some(next) = merge_block(&current, TEMPLATE_LFS_START, TEMPLATE_LFS_END, &missing) {
            current = next;
            changed = true;
        }
    }
    let rules: Vec<String> = extra_lfs.iter().map(|path| lfs_rule(path)).collect();
    if let Some(next) = merge_block(&current, ONBOARD_LFS_START, ONBOARD_LFS_END, &rules) {
        current = next;
        changed = true;
    }
    changed.then_some(current)
}

fn rewrite_with(path: &Path, base: &str, apply: impl Fn(&str) -> Option<String>) -> Result<bool> {
    let text = if regular_file(path)? {
        let bytes = fs::read(path).map_err(|e| Error::io(path, e))?;
        String::from_utf8(bytes).map_err(|_| {
            Error::message(format!(
                "{} が UTF-8 ではないので、選んだ規則を書き足せません。UTF-8 で保存し直してください",
                path.display()
            ))
        })?
    } else {
        base.to_string()
    };
    match apply(&text) {
        Some(next) => {
            crate::pathsafe::replace_file(path, next.as_bytes())?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Append the missing standard rules of the embedded `.gitignore` to the
/// project's `.gitignore` (created from the template when absent). Existing
/// lines stay. Returns whether the file changed.
pub fn append_gitignore_template(project: &Path) -> Result<bool> {
    rewrite_with(&project.join(".gitignore"), GITIGNORE, |text| {
        apply_gitignore_choices(text, true, &[])
    })
}

/// Append the missing LFS rules of the embedded `.gitattributes` to the
/// project's `.gitattributes` (created from the template when absent).
pub fn append_gitattributes_template(project: &Path) -> Result<bool> {
    rewrite_with(&project.join(".gitattributes"), GITATTRIBUTES, |text| {
        apply_gitattributes_choices(text, true, &[])
    })
}

/// Add LFS rules for normalized `paths` in the onboard block.
pub fn add_onboard_lfs(project: &Path, paths: &[String]) -> Result<bool> {
    rewrite_with(&project.join(".gitattributes"), GITATTRIBUTES, |text| {
        apply_gitattributes_choices(text, false, paths)
    })
}

/// Add ignore rules for normalized `paths` in the onboard block.
pub fn add_onboard_ignore(project: &Path, paths: &[String]) -> Result<bool> {
    rewrite_with(&project.join(".gitignore"), GITIGNORE, |text| {
        apply_gitignore_choices(text, false, paths)
    })
}

fn write_if_absent(path: &Path, contents: &str) -> Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
    }
    fs::write(path, contents).map_err(|e| Error::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vcc-git-sync-templates-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan() -> PackageSyncPlan {
        PackageSyncPlan {
            track_contents: false,
            track_dirs: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ignore_and_attribute_files_are_not_written_through_symlinks() {
        let dir = temp_project("symlink");
        let outside = dir.join("outside.txt");
        fs::write(&outside, "keep\n").unwrap();
        let project = dir.join("project");
        fs::create_dir_all(&project).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".gitignore")).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".gitattributes")).unwrap();
        let err = sync_managed_block(&project, &plan()).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        let err = ensure_manifest_eol(&project).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(add_onboard_ignore(&project, &["Assets/x/".to_string()]).is_err());
        assert!(append_gitattributes_template(&project).is_err());
        install_templates(&project).unwrap();
        assert_eq!(manifest_eol_missing(&project), 0);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep\n");
        // A dangling link is not followed to create its target either.
        let dangling = dir.join("dangling");
        fs::create_dir_all(&dangling).unwrap();
        let target = dir.join("created-through-link");
        std::os::unix::fs::symlink(&target, dangling.join(".gitignore")).unwrap();
        install_templates(&dangling).unwrap();
        assert!(sync_managed_block(&dangling, &plan()).is_err());
        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_that_are_not_utf8_are_kept_and_still_get_the_managed_lines() {
        let dir = temp_project("latin1");
        let mut ignore = b"caf\xe9.txt\n".to_vec();
        ignore.extend_from_slice(render_managed_block(&plan()).as_bytes());
        ignore.extend_from_slice(b"tail\xff\n");
        fs::write(dir.join(".gitignore"), &ignore).unwrap();
        fs::write(dir.join(".gitattributes"), b"caf\xe9 -text\n").unwrap();
        let tracked = PackageSyncPlan {
            track_contents: false,
            track_dirs: vec!["com.local.tools".to_string()],
        };
        sync_managed_block(&dir, &tracked).unwrap();
        ensure_manifest_eol(&dir).unwrap();
        let ignore = fs::read(dir.join(".gitignore")).unwrap();
        assert!(ignore.starts_with(b"caf\xe9.txt\n"));
        assert!(ignore.ends_with(b"tail\xff\n"));
        assert!(find_bytes(&ignore, b"!/Packages/com.local.tools/").is_some());
        let attrs = fs::read(dir.join(".gitattributes")).unwrap();
        assert!(attrs.starts_with(b"caf\xe9 -text\n"));
        assert!(find_bytes(&attrs, b"/Packages/manifest.json text eol=lf\n").is_some());
        assert_eq!(manifest_eol_missing(&dir), 0);
        let err = add_onboard_ignore(&dir, &["Assets/x/".to_string()]).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_block_matches_the_embedded_template() {
        let block = render_managed_block(&PackageSyncPlan {
            track_contents: false,
            track_dirs: Vec::new(),
        });
        assert!(GITIGNORE.contains(block.trim_end()));
        assert!(GITIGNORE.contains("/Packages/*\n"));
        assert!(GITIGNORE.contains("!/Packages/manifest.json\n"));
        assert!(GITIGNORE.contains("!/Packages/packages-lock.json\n"));
        assert!(GITIGNORE.contains("!/Packages/vpm-manifest.json\n"));
        assert!(GITIGNORE.contains("/[Ll]ibrary/"));
        assert!(GITIGNORE.contains("/[Uu]ser[Ss]ettings/"));
        assert!(GITATTRIBUTES.contains("*.png filter=lfs"));
        assert!(GITATTRIBUTES.contains("*.unitypackage filter=lfs"));
        assert!(GITATTRIBUTES.contains("/Packages/manifest.json text eol=lf\n"));
        assert!(GITATTRIBUTES.contains("/Packages/packages-lock.json text eol=lf\n"));
        assert!(GITATTRIBUTES.contains("/Packages/vpm-manifest.json text eol=lf\n"));
        assert!(!GITATTRIBUTES.lines().any(|line| {
            let line = line.trim();
            line.starts_with("*.unity ")
                || line.starts_with("*.prefab ")
                || line.starts_with("*.asset ")
                || line.starts_with("*.mat ")
                || line.starts_with("*.anim ")
                || line.starts_with("*.controller ")
        }));
    }

    #[test]
    fn managed_block_lists_only_safe_package_names() {
        let block = render_managed_block(&PackageSyncPlan {
            track_contents: false,
            track_dirs: vec![
                "com.local.tools".to_string(),
                "../escape".to_string(),
                "com.local.tools".to_string(),
            ],
        });
        assert!(block.contains("!/Packages/com.local.tools/\n"));
        assert!(block.contains("!/Packages/com.local.tools/**\n"));
        assert!(!block.contains("escape"));
        let all = render_managed_block(&PackageSyncPlan {
            track_contents: true,
            track_dirs: vec!["com.vrchat.base".to_string()],
        });
        assert!(!all.contains("/Packages/*"));
        assert!(all.contains("--track-packages-content"));
    }

    #[test]
    fn attributes_with_a_utf8_bom_are_left_as_they_are() {
        let dir = std::env::temp_dir().join(format!(
            "vcc-git-sync-templates-bom-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut text = String::from("\u{feff}");
        for line in MANIFEST_EOL_LINES {
            text.push_str(line);
            text.push('\n');
        }
        let path = dir.join(".gitattributes");
        fs::write(&path, &text).unwrap();
        let result = ensure_manifest_eol(&dir);
        let after = fs::read(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        result.unwrap();
        assert_eq!(after, text.as_bytes(), "the BOM and the lines stay once");
    }

    #[test]
    fn choice_paths_are_normalized_or_refused() {
        assert_eq!(normalize_choice_path(r".\Assets\A\").unwrap(), "Assets/A/");
        assert_eq!(
            normalize_choice_path("./Tools/x.bin").unwrap(),
            "Tools/x.bin"
        );
        for bad in [
            "",
            "/",
            "/a",
            "C:/a",
            "a//b",
            "a/./b",
            "../a",
            "a//",
            "Assets",
            "assets/",
            "Packages",
            "packages/x",
            "ProjectSettings/x",
            ".git",
            ".GIT/x",
            ".vcc-git-sync/project.json",
            ".gitignore",
            "x/.gitattributes",
            "a\rb",
            "a\tb",
        ] {
            assert!(normalize_choice_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rules_are_root_anchored_and_escaped() {
        assert_eq!(
            lfs_rule("Assets/My Big [1]*.bin"),
            r"/Assets/My[[:space:]]Big[[:space:]]\[1\]\*.bin filter=lfs diff=lfs merge=lfs -text"
        );
        assert_eq!(
            lfs_rule("Tools/"),
            "/Tools/** filter=lfs diff=lfs merge=lfs -text"
        );
        assert_eq!(ignore_rules("Tools/"), ["/Tools/"]);
        assert_eq!(ignore_rules("a?b "), [r"/a\?b\ "]);
        assert_eq!(
            ignore_rules("Assets/Foo/bar.bin"),
            ["/Assets/Foo/bar.bin", "/Assets/Foo/bar.bin.meta"]
        );
        assert_eq!(
            ignore_rules("Assets/Foo/Sub/"),
            ["/Assets/Foo/Sub/", "/Assets/Foo/Sub.meta"]
        );
        assert_eq!(ignore_rules("Assets/x.meta"), ["/Assets/x.meta"]);
    }

    #[test]
    fn choices_append_in_marked_blocks_once() {
        let mine = "# mine\n*.bak\n/[Ll]ibrary/";
        let once = apply_gitignore_choices(mine, true, &["Tools/".to_string()]).unwrap();
        assert!(once.starts_with("# mine\n*.bak\n/[Ll]ibrary/\n"), "{once}");
        assert_eq!(once.matches("/[Ll]ibrary/").count(), 1, "{once}");
        assert!(once.contains("/[Tt]emp/\n"));
        assert!(
            !once.contains("/Packages/*"),
            "the managed block is separate"
        );
        assert!(once.contains(ONBOARD_IGNORE_START) && once.contains(ONBOARD_IGNORE_END));
        assert!(apply_gitignore_choices(&once, true, &["Tools/".to_string()]).is_none());
        let twice = apply_gitignore_choices(&once, false, &["More/".to_string()]).unwrap();
        assert_eq!(twice.matches(ONBOARD_IGNORE_START).count(), 1, "{twice}");
        assert!(twice.contains("/Tools/\n/More/\n"), "{twice}");

        let attrs = "*.png -filter\n";
        let added = apply_gitattributes_choices(attrs, true, &["a.bin".to_string()]).unwrap();
        assert!(added.starts_with(attrs));
        assert!(
            !added.contains("*.png filter=lfs"),
            "the user's own pattern wins"
        );
        assert!(added.contains("*.fbx filter=lfs"));
        assert!(!added.contains("* text=auto"));
        assert!(added.contains("/a.bin filter=lfs"));
        assert!(apply_gitattributes_choices(&added, true, &["a.bin".to_string()]).is_none());
    }
}
