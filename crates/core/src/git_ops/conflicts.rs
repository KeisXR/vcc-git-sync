// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The conflict branches other PCs left on the server (DESIGN §6.4 step 6)
//! and the blob reads the safe auto-merge needs (§6.4, 2026-12-04).
//!
//! A peer's branch is never checked out and never becomes a local branch.
//! When its commit has to be read (the PC name in its subject, and whether
//! `main` contains it), it is fetched into `refs/vcc-git-sync-remote/conflict/…`,
//! a private namespace that is deleted again once the branch is gone from
//! the server. The commands are allowed by [`allowed`], which
//! [`super::validate_git_args`] consults after its own list.

use std::collections::HashMap;

use super::{
    conflict_name_ok, conflict_ref_ok, git_failure, is_oid, normalize_oid,
    parse_cat_file_batch_raw, GitOutput, Repo,
};
use crate::error::{Error, Result};

/// `git ls-remote` pattern for every conflict branch on the server.
const CONFLICT_PATTERN: &str = "refs/heads/vcc-git-sync/conflict/*";

/// Where a fetched peer conflict branch is kept. Not under `refs/heads/`.
const PEER_PREFIX: &str = "refs/vcc-git-sync-remote/conflict/";

impl Repo {
    /// Every conflict branch on the server, as `(branch, oid)` where the
    /// branch has no `refs/heads/` prefix. Names that this program would not
    /// have made are skipped.
    pub(crate) fn remote_conflict_branches(&self) -> Result<Vec<(String, String)>> {
        let out = self.run(&["ls-remote", "origin", CONFLICT_PATTERN])?;
        if out.status != 0 {
            return Err(git_failure(out));
        }
        let mut found = Vec::new();
        for line in out.stdout.lines() {
            let mut parts = line.split_whitespace();
            let oid = normalize_oid(parts.next().unwrap_or(""));
            let refname = parts.next().unwrap_or("");
            if !is_oid(&oid) || !conflict_ref_ok(refname) {
                continue;
            }
            found.push((refname["refs/heads/".len()..].to_string(), oid));
        }
        found.sort();
        Ok(found)
    }

    /// Fetch one conflict branch into the private namespace. No local branch
    /// is made and the worktree is not touched.
    pub(crate) fn fetch_conflict_branch(&self, branch: &str) -> Result<()> {
        let spec = peer_fetch_spec(branch)?;
        self.run_ok(&["fetch", "--no-tags", "origin", &spec])?;
        Ok(())
    }

    /// Drop the private copy of a peer conflict branch (the server no
    /// longer has it). A missing ref is not an error.
    pub(crate) fn forget_conflict_branch(&self, branch: &str) -> Result<()> {
        let local = peer_ref(branch)?;
        if self.try_rev_parse(&local)?.is_none() {
            return Ok(());
        }
        self.run_ok(&["update-ref", "-d", &local])?;
        Ok(())
    }

    /// The subject of a commit this repository has, or `None` when the
    /// object is not here.
    pub(crate) fn commit_subject(&self, oid: &str) -> Result<Option<String>> {
        if !is_oid(oid) {
            return Err(Error::safety("commit_subject requires a full oid"));
        }
        let out = self.run(&["log", "-1", "--format=%s", oid])?;
        if out.status != 0 {
            return Ok(None);
        }
        Ok(Some(out.stdout.trim().to_string()))
    }

    /// The bytes of each blob, by oid, from one `git cat-file --batch`.
    /// Missing blobs are left out.
    pub(crate) fn blob_contents(&self, oids: &[String]) -> Result<HashMap<String, Vec<u8>>> {
        let mut out = HashMap::new();
        if oids.is_empty() {
            return Ok(out);
        }
        let mut stdin = String::new();
        for oid in oids {
            if !is_oid(oid) {
                return Err(Error::safety("blob_contents requires full oids"));
            }
            stdin.push_str(oid);
            stdin.push('\n');
        }
        let raw = self.execute_raw(&["cat-file", "--batch"], Some(stdin.as_bytes()), &[], None)?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        for (oid, bytes) in oids.iter().zip(parse_cat_file_batch_raw(&raw.stdout)) {
            if let Some(bytes) = bytes {
                out.insert(oid.clone(), bytes);
            }
        }
        Ok(out)
    }
}

fn peer_ref(branch: &str) -> Result<String> {
    let rest = branch
        .strip_prefix("vcc-git-sync/conflict/")
        .filter(|_| conflict_name_ok(branch))
        .ok_or_else(|| Error::safety(format!("not a conflict branch: {branch}")))?;
    Ok(format!("{PEER_PREFIX}{rest}"))
}

fn peer_fetch_spec(branch: &str) -> Result<String> {
    Ok(format!("+refs/heads/{branch}:{}", peer_ref(branch)?))
}

fn peer_ref_ok(name: &str) -> bool {
    name.strip_prefix(PEER_PREFIX)
        .is_some_and(|rest| conflict_name_ok(&format!("vcc-git-sync/conflict/{rest}")))
}

fn peer_fetch_spec_ok(spec: &str) -> bool {
    let Some(rest) = spec.strip_prefix("+refs/heads/") else {
        return false;
    };
    let Some((branch, local)) = rest.split_once(':') else {
        return false;
    };
    conflict_name_ok(branch) && peer_ref(branch).is_ok_and(|expected| expected == local)
}

/// Commands used only by the peer conflict scan and the auto-merge.
pub(super) fn allowed(args: &[&str]) -> bool {
    match args {
        ["ls-remote", "origin", pattern] => *pattern == CONFLICT_PATTERN,
        ["fetch", "--no-tags", "origin", spec] => peer_fetch_spec_ok(spec),
        ["update-ref", "-d", name] => peer_ref_ok(name),
        ["log", "-1", "--format=%s", oid] => is_oid(oid),
        ["rev-parse", "--verify", "--quiet", name] => peer_ref_ok(name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_peer_conflict_shapes_are_allowed() {
        let branch = "vcc-git-sync/conflict/bbbbbbbb/20261204T010203Z-0123456789ab";
        let local = format!("{PEER_PREFIX}bbbbbbbb/20261204T010203Z-0123456789ab");
        let spec = format!("+refs/heads/{branch}:{local}");
        assert_eq!(peer_fetch_spec(branch).unwrap(), spec);
        assert!(allowed(&["ls-remote", "origin", CONFLICT_PATTERN]));
        assert!(!allowed(&["ls-remote", "origin", "refs/heads/*"]));
        assert!(allowed(&["fetch", "--no-tags", "origin", &spec]));
        // The fetched branch must land in its own private ref, never in a branch.
        assert!(!allowed(&[
            "fetch",
            "--no-tags",
            "origin",
            &format!("+refs/heads/{branch}:refs/heads/{branch}")
        ]));
        assert!(!allowed(&[
            "fetch",
            "--no-tags",
            "origin",
            "+refs/heads/main:refs/vcc-git-sync-remote/conflict/x"
        ]));
        assert!(allowed(&["update-ref", "-d", &local]));
        assert!(!allowed(&["update-ref", "-d", "refs/heads/main"]));
        assert!(!allowed(&["update-ref", "-d", "refs/vcc-git-sync/lock"]));
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert!(allowed(&["log", "-1", "--format=%s", oid]));
        assert!(!allowed(&["log", "-1", "--format=%s", "HEAD"]));
        assert!(peer_fetch_spec("main").is_err());
        assert!(peer_fetch_spec("vcc-git-sync/conflict/../x").is_err());
    }
}
