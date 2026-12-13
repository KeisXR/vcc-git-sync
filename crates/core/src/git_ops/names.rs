// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Names that Windows or macOS treat as the same file (DESIGN §22,
//! 2026-12-13 "同じ名前に見えるファイル").
//!
//! NTFS keeps `プ` written as one character (NFC) and as `フ` + `゜` (NFD)
//! apart, while APFS and HFS+ open either spelling as the same file. Both
//! file systems also ignore case. So `main` can hold two entries that are
//! one file on some PCs and two files on others, and Git, which compares
//! bytes, does not see that:
//!
//! - On a Mac, `core.precomposeunicode` makes `git add -A` see an NFD file
//!   as its NFC spelling, and adds that as a new file next to the tracked
//!   NFD entry. [`Repo::drop_staged_aliases`] takes such an entry back out
//!   of the index before the commit.
//! - When a commit removes one spelling and keeps the other, Git on such a
//!   PC unlinks the removed spelling, which is the kept file too.
//!   [`Repo::restore_collided_twins`] writes the kept file back from the
//!   index right after `HEAD` moves, so the next commit does not record it
//!   as deleted.
//!
//! The commands are allowed by [`allowed`], which
//! [`super::validate_git_args`] consults after its own list.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

use super::{git_failure, index_path_ok, is_oid, lfs_command_missing, GitOutput, Repo};
use crate::error::{Error, Result};

/// The name both file systems compare: NFC, then lower case.
pub(crate) fn fold_name(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// Both paths open the same file on this PC: an NFD and an NFC spelling on
/// macOS, or two cases of one name on Windows and macOS. False when either
/// is missing.
pub(crate) fn same_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(left), fs::symlink_metadata(right)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        // GetFinalPathNameByHandle: the name as stored on disk.
        match (fs::canonicalize(left), fs::canonicalize(right)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

impl Repo {
    /// Every path in the index.
    pub(crate) fn index_paths(&self) -> Result<Vec<String>> {
        let out = self.run_ok(&["ls-files", "-z"])?;
        Ok(split_z(&out.stdout))
    }

    /// Files Git would add that are not in the index (ignored ones left out).
    pub(crate) fn untracked_paths(&self) -> Result<Vec<String>> {
        let out = self.run_ok(&["ls-files", "-z", "-o", "--exclude-standard"])?;
        Ok(split_z(&out.stdout))
    }

    /// After `HEAD` moved from `before`: a tracked file that is missing from
    /// the worktree because the move removed another spelling of its name
    /// (that spelling was the same file here) is written back from the
    /// index. Only such files: a file the user deleted stays deleted, and an
    /// existing file is never overwritten. Returns the paths written.
    pub(crate) fn restore_collided_twins(&self, before: Option<&str>) -> Result<Vec<String>> {
        let Some(before) = before.filter(|oid| is_oid(oid)) else {
            return Ok(Vec::new());
        };
        let Some(head) = self.try_rev_parse("HEAD")? else {
            return Ok(Vec::new());
        };
        if head == before {
            return Ok(Vec::new());
        }
        let out = self.run_ok(&[
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=D",
            "-z",
            before,
            "HEAD",
        ])?;
        let removed: BTreeSet<String> = split_z(&out.stdout)
            .iter()
            .map(|path| fold_name(path))
            .collect();
        if removed.is_empty() {
            return Ok(Vec::new());
        }
        let missing: Vec<String> = self
            .index_paths()?
            .into_iter()
            .filter(|path| removed.contains(&fold_name(path)))
            .filter(|path| fs::symlink_metadata(self.path.join(path)).is_err())
            .collect();
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        self.checkout_index_paths(&missing)?;
        Ok(missing)
    }

    /// Write `paths` from the index into the worktree. A path that exists is
    /// left alone (no `-f`). LFS contents are written by `git lfs checkout`.
    pub(crate) fn checkout_index_paths(&self, paths: &[String]) -> Result<()> {
        let input = z_input(paths)?;
        if input.is_empty() {
            return Ok(());
        }
        let raw = self.execute_raw(
            &["checkout-index", "-u", "-z", "--stdin"],
            Some(input.as_bytes()),
            &[("GIT_LFS_SKIP_SMUDGE", "1")],
            None,
        )?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        let out = self.run(&["lfs", "checkout"])?;
        if out.status != 0 && !lfs_command_missing(&out) {
            return Err(git_failure(out));
        }
        Ok(())
    }

    /// After `git add -A`: a newly added path that is another spelling of a
    /// tracked path, and opens the same file on this PC, is taken back out of
    /// the index. It is the tracked file seen under another name (macOS with
    /// `core.precomposeunicode`), not a new file. Changes to the file are
    /// still recorded through the tracked spelling. The other spelling is
    /// written to `.git/info/exclude` (this PC only), so it does not show as
    /// a new file again. Returns those paths.
    pub(crate) fn drop_staged_aliases(&self) -> Result<Vec<String>> {
        if self.try_rev_parse("HEAD")?.is_none() {
            return Ok(Vec::new());
        }
        let out = self.run_ok(&[
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            "-z",
            "HEAD",
        ])?;
        let added: BTreeSet<String> = split_z(&out.stdout).into_iter().collect();
        if added.is_empty() {
            return Ok(Vec::new());
        }
        let mut by_fold: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for path in self.index_paths()? {
            by_fold.entry(fold_name(&path)).or_default().push(path);
        }
        let mut aliases = Vec::new();
        for path in &added {
            let Some(spellings) = by_fold.get(&fold_name(path)) else {
                continue;
            };
            let twin = spellings.iter().any(|other| {
                other != path
                    && !added.contains(other)
                    && same_file(&self.path.join(path), &self.path.join(other))
            });
            if twin {
                aliases.push(path.clone());
            }
        }
        self.remove_index_entries(&aliases)?;
        self.exclude_aliases(&aliases, &by_fold)?;
        Ok(aliases)
    }

    /// Keep the managed block of `.git/info/exclude` to the spellings that
    /// are still another name of a tracked file here, plus `new` ones.
    fn exclude_aliases(
        &self,
        new: &[String],
        by_fold: &BTreeMap<String, Vec<String>>,
    ) -> Result<()> {
        let path = self.git_dir().join("info").join("exclude");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let (outside, old) = split_exclude_block(&text);
        // The new ones were just checked. An old one stays while it is not
        // tracked itself and still opens a tracked file.
        let mut keep: BTreeSet<String> = new.iter().cloned().collect();
        for alias in old {
            let still = by_fold.get(&fold_name(&alias)).is_some_and(|spellings| {
                !spellings.contains(&alias)
                    && spellings
                        .iter()
                        .any(|other| same_file(&self.path.join(&alias), &self.path.join(other)))
            });
            if still {
                keep.insert(alias);
            }
        }
        let mut out = outside;
        if !keep.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(EXCLUDE_BEGIN);
            out.push('\n');
            for alias in &keep {
                out.push_str(&exclude_pattern(alias));
                out.push('\n');
            }
            out.push_str(EXCLUDE_END);
            out.push('\n');
        }
        if out != text {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
            }
            fs::write(&path, out).map_err(|err| Error::io(&path, err))?;
        }
        Ok(())
    }

    /// Drop `paths` from the index. The worktree is not touched.
    pub(crate) fn remove_index_entries(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let zero = "0".repeat(self.oid_len()?);
        let mut input = String::new();
        for path in paths {
            if !index_path_ok(path) {
                return Err(Error::safety(format!("パスが不正: {path}")));
            }
            input.push_str(&format!("0 {zero}\t{path}\0"));
        }
        self.index_info(&input)
    }

    /// Put `path` in the index with the contents of the worktree file, as
    /// `git add` would (clean filters such as LFS run). `mode` is `100644`
    /// or `100755`.
    pub(crate) fn add_worktree_files(&self, files: &[(String, String)]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let paths: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();
        let oids = self.hash_worktree_paths(&paths, true)?;
        let mut input = String::new();
        for ((path, mode), oid) in files.iter().zip(oids) {
            if !matches!(mode.as_str(), "100644" | "100755") || !index_path_ok(path) {
                return Err(Error::safety(format!("通常のファイルではない: {path}")));
            }
            input.push_str(&format!("{mode} {oid}\t{path}\0"));
        }
        self.index_info(&input)
    }

    /// The blob id of each worktree file, as `git add` would store it (with
    /// the clean filters). `write` stores the blobs too.
    pub(crate) fn hash_worktree_paths(&self, paths: &[String], write: bool) -> Result<Vec<String>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = String::new();
        for path in paths {
            if !index_path_ok(path) || path.contains(['\n', '\r']) {
                return Err(Error::safety(format!("パスが不正: {path}")));
            }
            input.push_str(path);
            input.push('\n');
        }
        let args: &[&str] = if write {
            &["hash-object", "-w", "--stdin-paths"]
        } else {
            &["hash-object", "--stdin-paths"]
        };
        let raw = self.execute_raw(args, Some(input.as_bytes()), &[], None)?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        let text = String::from_utf8_lossy(&raw.stdout);
        let oids: Vec<String> = text
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        if oids.len() != paths.len() || !oids.iter().all(|oid| is_oid(oid)) {
            return Err(Error::message(
                "hash-object の結果を読めませんでした（数が合わない）",
            ));
        }
        Ok(oids)
    }

    fn index_info(&self, input: &str) -> Result<()> {
        let raw = self.execute_raw(
            &["update-index", "-z", "--index-info"],
            Some(input.as_bytes()),
            &[],
            None,
        )?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        Ok(())
    }

    fn oid_len(&self) -> Result<usize> {
        Ok(self
            .try_rev_parse("HEAD")?
            .map(|oid| oid.len())
            .unwrap_or(40))
    }
}

const EXCLUDE_BEGIN: &str =
    "# vcc-git-sync: other spellings of tracked files on this PC (do not edit)";
const EXCLUDE_END: &str = "# vcc-git-sync: end";

/// The text outside the managed block, and the paths inside it.
fn split_exclude_block(text: &str) -> (String, Vec<String>) {
    let mut outside = String::new();
    let mut inside = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        if line == EXCLUDE_BEGIN {
            in_block = true;
        } else if line == EXCLUDE_END {
            in_block = false;
        } else if in_block {
            if let Some(path) = unescape_pattern(line) {
                inside.push(path);
            }
        } else {
            outside.push_str(line);
            outside.push('\n');
        }
    }
    (outside, inside)
}

/// An anchored gitignore pattern that matches exactly `path`.
fn exclude_pattern(path: &str) -> String {
    let mut out = String::from("/");
    for ch in path.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\' | '!' | '#' | ' ') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn unescape_pattern(line: &str) -> Option<String> {
    let rest = line.strip_prefix('/')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            out.push(chars.next()?);
        } else {
            out.push(ch);
        }
    }
    index_path_ok(&out).then_some(out)
}

fn split_z(text: &str) -> Vec<String> {
    text.split('\0')
        .map(|item| item.trim_start_matches('\n'))
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn z_input(paths: &[String]) -> Result<String> {
    let mut input = String::new();
    for path in paths {
        if !index_path_ok(path) {
            return Err(Error::safety(format!("パスが不正: {path}")));
        }
        input.push_str(path);
        input.push('\0');
    }
    Ok(input)
}

pub(super) fn allowed(args: &[&str]) -> bool {
    match args {
        ["ls-files", "-z"] => true,
        ["ls-files", "-z", "-o", "--exclude-standard"] => true,
        ["diff", "--name-only", "--no-renames", "--diff-filter=D", "-z", before, "HEAD"] => {
            is_oid(before)
        }
        ["diff", "--cached", "--name-only", "--no-renames", "--diff-filter=A", "-z", "HEAD"] => {
            true
        }
        ["checkout-index", "-u", "-z", "--stdin"] => true,
        ["hash-object", "--stdin-paths"] => true,
        ["hash-object", "-w", "--stdin-paths"] => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_joins_nfd_nfc_and_case() {
        let nfc = "プリセット.png";
        let nfd: String = nfc.nfd().collect();
        assert_ne!(nfc, nfd);
        assert_eq!(fold_name(nfc), fold_name(&nfd));
        assert_eq!(fold_name("Assets/A.txt"), fold_name("assets/a.TXT"));
        assert_ne!(fold_name("a.txt"), fold_name("b.txt"));
    }

    #[test]
    fn exclude_patterns_round_trip() {
        for path in [
            "Assets/a b.txt",
            "Assets/[x]*?.png",
            "Assets/#!.txt",
            "Assets/プ.png",
        ] {
            let pattern = exclude_pattern(path);
            assert!(pattern.starts_with('/'));
            assert_eq!(unescape_pattern(&pattern).as_deref(), Some(path));
        }
        let text = format!("*.tmp\n{EXCLUDE_BEGIN}\n/Assets/A.txt\n{EXCLUDE_END}\n");
        let (outside, inside) = split_exclude_block(&text);
        assert_eq!(outside, "*.tmp\n");
        assert_eq!(inside, vec!["Assets/A.txt".to_string()]);
    }

    #[test]
    fn allowed_is_narrow() {
        assert!(allowed(&["ls-files", "-z"]));
        assert!(allowed(&["checkout-index", "-u", "-z", "--stdin"]));
        assert!(!allowed(&["checkout-index", "-f", "-a"]));
        assert!(!allowed(&[
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=D",
            "-z",
            "main",
            "HEAD"
        ]));
    }
}
