// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Reading the history of `main`, and the pieces that put an earlier state
//! back as a new commit (DESIGN §22, 2026-12-02 "過去の状態に戻す操作").
//!
//! Nothing here moves a branch backwards. A restore builds a tree in a
//! temporary index, makes a commit whose only parent is the current `HEAD`,
//! and fast-forwards `main` to it. The commands are allowed by [`allowed`],
//! which [`super::validate_git_args`] consults after its own list.

use std::collections::BTreeMap;
use std::fs;

use super::{
    git_failure, index_path_ok, is_oid, lfs_command_missing, message_ok, normalize_oid,
    porcelain_path, GitOutput, IndexEdit, Repo,
};
use crate::error::{Error, Result};

/// One commit of `git log`, newest first. `local_time` is the committer
/// time in this PC's time zone (`2026-12-02T10:15:00+09:00`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoggedCommit {
    pub oid: String,
    pub parents: Vec<String>,
    pub unix: i64,
    pub local_time: String,
    pub subject: String,
    /// `A`, `M`, or `D` against the first parent (all `A` for the first commit).
    pub changes: Vec<(String, String)>,
}

/// One entry of a recursive tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeEntry {
    pub mode: String,
    pub kind: String,
    pub oid: String,
}

impl TreeEntry {
    /// A regular file (not a symlink, not a submodule).
    pub(crate) fn is_regular_file(&self) -> bool {
        self.kind == "blob" && (self.mode == "100644" || self.mode == "100755")
    }
}

const LOG_DATE: &str = "--date=format-local:%Y-%m-%dT%H:%M:%S%z";
const LOG_FORMAT: &str = "--format=%x1e%H%x1f%P%x1f%ct%x1f%cd%x1f%s";
const RESTORE_INDEX: &str = "restore.index";

impl Repo {
    /// History from `rev` (`HEAD` or a commit id), newest first. `skip`
    /// commits are passed over, then up to `count` are returned. Follows
    /// every parent (a recovery commit keeps both sides). Each commit's files
    /// are compared with its first parent.
    pub(crate) fn log_from(&self, rev: &str, skip: u32, count: u32) -> Result<Vec<LoggedCommit>> {
        if self.try_rev_parse("HEAD")?.is_none() || count == 0 {
            return Ok(Vec::new());
        }
        let skip = format!("--skip={skip}");
        let count = count.to_string();
        let out = self.run_ok(&[
            "log",
            "-z",
            "--diff-merges=first-parent",
            "--name-status",
            "--no-renames",
            LOG_DATE,
            LOG_FORMAT,
            &skip,
            "-n",
            &count,
            rev,
        ])?;
        parse_log(&out.stdout)
    }

    /// Commits on `HEAD` that `origin/main` does not have (as of the last
    /// fetch). Every commit when there is no `origin/main` yet.
    pub(crate) fn unsent_oids(&self) -> Result<Vec<String>> {
        if self.try_rev_parse("HEAD")?.is_none() {
            return Ok(Vec::new());
        }
        let out = if self.try_rev_parse("refs/remotes/origin/main")?.is_some() {
            self.run_ok(&["rev-list", "refs/remotes/origin/main..HEAD"])?
        } else {
            self.run_ok(&["rev-list", "HEAD"])?
        };
        Ok(out
            .stdout
            .lines()
            .map(normalize_oid)
            .filter(|oid| is_oid(oid))
            .collect())
    }

    /// The full id of a commit named by a full or abbreviated (4+ hex) id.
    pub(crate) fn resolve_commit(&self, spec: &str) -> Result<Option<String>> {
        let spec = spec.trim().to_ascii_lowercase();
        if !hex_prefix_ok(&spec) {
            return Ok(None);
        }
        self.try_rev_parse(&format!("{spec}^{{commit}}"))
    }

    /// True when `oid` is `HEAD` or one of its ancestors.
    pub(crate) fn is_ancestor_of_head(&self, oid: &str) -> Result<bool> {
        let out = self.run(&["merge-base", "--is-ancestor", oid, "HEAD"])?;
        match out.status {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(git_failure(out)),
        }
    }

    /// True when `older` is `newer` or one of its ancestors. Both are full ids.
    pub(crate) fn is_ancestor(&self, older: &str, newer: &str) -> Result<bool> {
        let out = self.run(&["merge-base", "--is-ancestor", older, newer])?;
        match out.status {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(git_failure(out)),
        }
    }

    /// Every entry of `rev`'s tree, recursively, by path.
    pub(crate) fn tree_entries(&self, rev: &str) -> Result<BTreeMap<String, TreeEntry>> {
        let out = self.run_ok(&["ls-tree", "-r", "-z", "--full-tree", rev])?;
        let mut map = BTreeMap::new();
        for record in out.stdout.split_terminator('\0') {
            let Some((meta, path)) = record.split_once('\t') else {
                return Err(Error::message(format!("ls-tree の行を読めない: {record}")));
            };
            let mut parts = meta.split_whitespace();
            let mode = parts.next().unwrap_or("").to_string();
            let kind = parts.next().unwrap_or("").to_string();
            let oid = normalize_oid(parts.next().unwrap_or(""));
            if !is_oid(&oid) || !index_path_ok(path) {
                return Err(Error::message(format!("ls-tree の行を読めない: {record}")));
            }
            map.insert(path.to_string(), TreeEntry { mode, kind, oid });
        }
        Ok(map)
    }

    /// A tree made from `base` plus `edits`, in a temporary index. The real
    /// index and the worktree are not touched.
    pub(crate) fn write_tree_with(&self, base: &str, edits: &[IndexEdit]) -> Result<String> {
        let dir = self.git_dir().join("vcc-git-sync");
        fs::create_dir_all(&dir).map_err(|err| Error::io(&dir, err))?;
        // Absolute: git runs in the project folder, so a relative path
        // (from a relative `--repo`) would be resolved twice.
        let index =
            std::path::absolute(dir.join(RESTORE_INDEX)).map_err(|err| Error::io(&dir, err))?;
        if index.exists() {
            fs::remove_file(&index).map_err(|err| Error::io(&index, err))?;
        }
        let index_text = index
            .to_str()
            .ok_or_else(|| Error::message("index path is not utf-8"))?
            .to_string();
        let env = [("GIT_INDEX_FILE", index_text.as_str())];
        let zero = "0".repeat(base.len());
        let mut input = String::new();
        for edit in edits {
            match edit {
                IndexEdit::Put { mode, oid, path } => {
                    if !matches!(mode.as_str(), "100644" | "100755")
                        || !is_oid(oid)
                        || !index_path_ok(path)
                    {
                        return Err(Error::safety(format!(
                            "通常のファイルではないので戻さない: {path}"
                        )));
                    }
                    input.push_str(&format!("{mode} {oid}\t{path}\0"));
                }
                IndexEdit::Remove { path } => {
                    if !index_path_ok(path) {
                        return Err(Error::safety(format!("パスが不正: {path}")));
                    }
                    input.push_str(&format!("0 {zero}\t{path}\0"));
                }
            }
        }
        let result = (|| {
            self.run_with_env(&["read-tree", base], &env)?;
            if !input.is_empty() {
                let raw = self.execute_raw(
                    &["update-index", "-z", "--index-info"],
                    Some(input.as_bytes()),
                    &env,
                    None,
                )?;
                if raw.status != 0 {
                    return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
                }
            }
            let out = self.run_with_env(&["write-tree"], &env)?;
            let oid = normalize_oid(&out.stdout);
            if !is_oid(&oid) {
                return Err(Error::message(format!(
                    "write-tree did not return an oid: {oid}"
                )));
            }
            Ok(oid)
        })();
        let _ = fs::remove_file(&index);
        result
    }

    /// A commit of `tree` whose only parent is `parent`. No ref moves.
    pub(crate) fn commit_tree_on(&self, tree: &str, parent: &str, message: &str) -> Result<String> {
        let out = self.run_ok(&["commit-tree", tree, "-p", parent, "-m", message])?;
        let oid = normalize_oid(&out.stdout);
        if !is_oid(&oid) {
            return Err(Error::message(format!(
                "commit-tree did not return an oid: {oid}"
            )));
        }
        Ok(oid)
    }

    /// Fast-forward `main` (and the worktree) to `oid`. LFS smudge is
    /// skipped; the contents are written by `git lfs checkout` afterwards.
    /// Git refuses, and changes nothing, when an untracked file is in the way.
    pub(crate) fn fast_forward_to(&self, oid: &str) -> Result<()> {
        let before = self.try_rev_parse("HEAD")?;
        self.run_with_env(
            &["merge", "--ff-only", oid],
            &[("GIT_LFS_SKIP_SMUDGE", "1")],
        )?;
        self.restore_collided_twins(before.as_deref())?;
        Ok(())
    }

    /// Download the LFS objects that `oid`'s tree refers to. Does not touch
    /// the worktree. Without git-lfs there is nothing to fetch.
    pub(crate) fn lfs_fetch_commit(&self, oid: &str) -> Result<()> {
        let out = self.run(&["lfs", "fetch", "origin", oid])?;
        if out.status != 0 {
            if lfs_command_missing(&out) {
                return Ok(());
            }
            return Err(git_failure(out));
        }
        Ok(())
    }

    /// Paths `git status` reports as changed, untracked files one by one. A
    /// manifest that differs only by line endings is not counted, as in
    /// [`Repo::dirty`].
    pub(crate) fn changed_paths(&self) -> Result<Vec<String>> {
        let out = self.run_ok(&["status", "--porcelain=v1", "--untracked-files=all"])?;
        let kept = self.without_newline_only_manifests(&out.stdout)?;
        Ok(kept.lines().filter_map(porcelain_path).collect())
    }
}

/// Commands used only by the history and restore operations.
pub(super) fn allowed(args: &[&str]) -> bool {
    match args {
        ["log", "-z", "--diff-merges=first-parent", "--name-status", "--no-renames", date, format, skip, "-n", count, rev] => {
            (*rev == "HEAD" || is_oid(rev))
                && *date == LOG_DATE
                && *format == LOG_FORMAT
                && skip
                    .strip_prefix("--skip=")
                    .is_some_and(|n| n.parse::<u32>().is_ok())
                && count.parse::<u32>().is_ok()
        }
        ["rev-list", "refs/remotes/origin/main..HEAD"] => true,
        ["rev-list", "HEAD"] => true,
        ["rev-parse", "--verify", "--quiet", spec] => {
            spec.strip_suffix("^{commit}").is_some_and(hex_prefix_ok)
        }
        ["merge-base", "--is-ancestor", oid, "HEAD"] => is_oid(oid),
        ["merge-base", "--is-ancestor", older, newer] => is_oid(older) && is_oid(newer),
        ["ls-tree", "-r", "-z", "--full-tree", rev] => {
            *rev == "HEAD" || *rev == "refs/remotes/origin/main" || is_oid(rev)
        }
        ["update-index", "-z", "--index-info"] => true,
        ["commit-tree", tree, "-p", parent, "-m", message] => {
            is_oid(tree) && is_oid(parent) && message_ok(message)
        }
        ["lfs", "fetch", "origin", oid] => is_oid(oid),
        _ => false,
    }
}

/// 4 to 64 hex digits: a full or abbreviated commit id.
fn hex_prefix_ok(text: &str) -> bool {
    (4..=64).contains(&text.len()) && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Reads `git log -z --name-status` output made with [`LOG_FORMAT`].
///
/// The commit subject and the file names are bytes from the commits (a
/// pusher's choice) and may contain U+001E / U+001F, so the output is not
/// split on those. It is read as a stream of NUL-terminated tokens instead:
/// git cuts a subject at its first NUL and a file name cannot hold one, so
/// a header is always exactly one token, and the subject, which comes last
/// in the header, keeps whatever separators it contains. After a header
/// come `status`, `path` token pairs (the first status carries a leading
/// newline) until the next header.
fn parse_log(stdout: &str) -> Result<Vec<LoggedCommit>> {
    let mut commits: Vec<LoggedCommit> = Vec::new();
    let mut tokens = stdout.split('\0');
    while let Some(token) = tokens.next() {
        let token = token.trim_start_matches('\n');
        if token.is_empty() {
            continue;
        }
        if let Some(header) = token.strip_prefix('\u{1e}') {
            commits.push(parse_log_header(header)?);
            continue;
        }
        let status_ok = token.len() == 1 && token.as_bytes()[0].is_ascii_uppercase();
        let (Some(commit), true) = (commits.last_mut(), status_ok) else {
            return Err(Error::message(format!("log の行を読めない: {token}")));
        };
        let Some(path) = tokens.next().filter(|path| !path.is_empty()) else {
            return Err(Error::message(format!("log の行を読めない: {token}")));
        };
        commit.changes.push((token.to_string(), path.to_string()));
    }
    Ok(commits)
}

/// `oid \x1f parents \x1f unix time \x1f local time \x1f subject`. Every
/// field but the subject is written by git and checked strictly.
fn parse_log_header(header: &str) -> Result<LoggedCommit> {
    let unreadable = || Error::message(format!("log の行を読めない: {header}"));
    let mut fields = header.splitn(5, '\u{1f}');
    let (Some(oid), Some(parents), Some(unix), Some(local_time), Some(subject)) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(unreadable());
    };
    let oid = normalize_oid(oid);
    let parents: Vec<String> = parents.split_whitespace().map(normalize_oid).collect();
    if !is_oid(&oid) || parents.iter().any(|p| !is_oid(p)) {
        return Err(unreadable());
    }
    let unix = unix.trim();
    if unix.is_empty() || unix.len() > 20 || !unix.bytes().all(|b| b.is_ascii_digit()) {
        return Err(unreadable());
    }
    let unix: i64 = unix.parse().map_err(|_| unreadable())?;
    let local_time = local_time.trim();
    if !local_time.is_ascii() {
        return Err(unreadable());
    }
    Ok(LoggedCommit {
        oid,
        parents,
        unix,
        local_time: rfc3339_offset(local_time),
        subject: subject.to_string(),
        changes: Vec::new(),
    })
}

/// `2026-12-02T10:15:00+0900` → `2026-12-02T10:15:00+09:00`.
fn rfc3339_offset(text: &str) -> String {
    let Some(split) = text.len().checked_sub(5) else {
        return text.to_string();
    };
    if let (Some(head), Some(zone)) = (text.get(..split), text.get(split..)) {
        let bytes = zone.as_bytes();
        if (bytes[0] == b'+' || bytes[0] == b'-') && bytes[1..].iter().all(u8::is_ascii_digit) {
            return format!("{head}{}:{}", &zone[..3], &zone[3..]);
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_output_with_nul_separators_is_parsed() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let text = format!(
            "\u{1e}{a}\u{1f}{b}\u{1f}1796167701\u{1f}2026-12-02T08:28:21+0900\u{1f}auto: pc-a x (+1/-1 files)\0\nM\0Assets/a b.txt\0D\0Assets/gone.txt\0\u{1e}{b}\u{1f}\u{1f}1796167000\u{1f}2026-12-02T08:16:40+0900\u{1f}first\0\nA\0Assets/a b.txt\0"
        );
        let parsed = parse_log(&text).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].oid, a);
        assert_eq!(parsed[0].parents, vec![b.clone()]);
        assert_eq!(parsed[0].local_time, "2026-12-02T08:28:21+09:00");
        assert_eq!(
            parsed[0].changes,
            vec![
                ("M".to_string(), "Assets/a b.txt".to_string()),
                ("D".to_string(), "Assets/gone.txt".to_string())
            ]
        );
        assert!(parsed[1].parents.is_empty());
        assert_eq!(parsed[1].changes.len(), 1);
    }

    #[test]
    fn only_the_restore_shapes_are_allowed() {
        assert!(allowed(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "abcd123^{commit}"
        ]));
        assert!(!allowed(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "HEAD~1^{commit}"
        ]));
        assert!(!allowed(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "abc^{commit}"
        ]));
        assert!(allowed(&[
            "log",
            "-z",
            "--diff-merges=first-parent",
            "--name-status",
            "--no-renames",
            LOG_DATE,
            LOG_FORMAT,
            "--skip=20",
            "-n",
            "21",
            "HEAD"
        ]));
        assert!(!allowed(&[
            "log",
            "-z",
            "--diff-merges=first-parent",
            "--name-status",
            "--no-renames",
            LOG_DATE,
            "--format=%H",
            "--skip=0",
            "-n",
            "1",
            "HEAD"
        ]));
        assert!(!allowed(&["lfs", "fetch", "origin", "--all"]));
        assert!(!allowed(&["merge-base", "--is-ancestor", "main", "HEAD"]));
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert!(allowed(&["merge-base", "--is-ancestor", oid, oid]));
        assert!(!allowed(&["merge-base", "--is-ancestor", oid, "main"]));
        assert!(!allowed(&[
            "merge-base",
            "--is-ancestor",
            "refs/remotes/origin/main",
            oid
        ]));
    }

    #[test]
    fn git_zone_gets_a_colon() {
        assert_eq!(
            rfc3339_offset("2026-12-02T08:28:21-0430"),
            "2026-12-02T08:28:21-04:30"
        );
        assert_eq!(rfc3339_offset("garbage"), "garbage");
        // Multi-byte text must not panic (byte len - 5 inside a character).
        assert_eq!(rfc3339_offset("ああ"), "ああ");
        assert_eq!(rfc3339_offset("x+090あ"), "x+090あ");
    }

    #[test]
    fn separators_in_subjects_and_paths_cannot_forge_commits() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        // The subject tries to start a new record with a multi-byte date.
        let subject = format!("x\u{1e}{c}\u{1f}\u{1f}1\u{1f}ああ\u{1f}forged");
        let path = format!("Assets/\u{1e}{c}\u{1f}\u{1f}1\u{1f}ああ\u{1f}p");
        let text = format!(
            "\u{1e}{a}\u{1f}{b}\u{1f}1796167701\u{1f}2026-12-02T08:28:21+0900\u{1f}{subject}\0\nM\0{path}\0\u{1e}{b}\u{1f}\u{1f}1796167000\u{1f}2026-12-02T08:16:40+0900\u{1f}first\0"
        );
        let parsed = parse_log(&text).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].oid, a);
        assert_eq!(parsed[0].subject, subject);
        assert_eq!(parsed[0].changes, vec![("M".to_string(), path)]);
        assert_eq!(parsed[1].oid, b);
        assert!(parsed[1].changes.is_empty());
    }

    #[test]
    fn malformed_log_fields_are_errors_not_panics() {
        let a = "a".repeat(40);
        for bad in [
            format!("\u{1e}{a}\u{1f}\u{1f}12x\u{1f}2026\u{1f}s\0"),
            format!("\u{1e}{a}\u{1f}\u{1f}1\u{1f}ああ\u{1f}s\0"),
            "\u{1e}nothex\u{1f}\u{1f}1\u{1f}2026\u{1f}s\0".to_string(),
            format!("\u{1e}{a}\u{1f}\u{1f}1\0"),
            format!("\u{1e}{a}\u{1f}\u{1f}1\u{1f}2026\u{1f}s\0\nM\0"),
            "M\0path\0".to_string(),
        ] {
            assert!(parse_log(&bad).is_err(), "{bad:?}");
        }
    }
}
