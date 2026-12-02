// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Plain Japanese reasons for a sync that stopped because `git-lfs` or
//! `vrc-get` is not installed (or not on PATH). The raw output is English Git
//! text such as `git-lfs: command not found`, which does not say what to do.
//! DESIGN §22 追記（2026-12-01）.

use crate::engine::{EngineReport, PACKAGES_UNREADABLE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingTool {
    GitLfs,
    VrcGet,
}

impl MissingTool {
    /// Stable notice key, so one missing tool is announced once.
    pub fn key(self) -> &'static str {
        match self {
            MissingTool::GitLfs => "missing-git-lfs",
            MissingTool::VrcGet => "missing-vrc-get",
        }
    }

    pub fn message(self) -> &'static str {
        let mac = cfg!(target_os = "macos");
        match self {
            MissingTool::GitLfs if mac => {
                "git-lfs が見つかりません（Homebrew で入れてください: brew install git-lfs）。大きなファイル（LFS）を取得・送信できないため、同期を止めています。入れたあと、自動で再試行します。"
            }
            MissingTool::GitLfs => {
                "git-lfs が見つかりません（Git LFS をインストールしてください）。大きなファイル（LFS）を取得・送信できないため、同期を止めています。入れたあと、自動で再試行します。"
            }
            MissingTool::VrcGet if mac => {
                "vrc-get が見つかりません（Homebrew で入れてください: brew install vrc-get）。VPM パッケージの中身を復元できません。"
            }
            MissingTool::VrcGet => {
                "vrc-get が見つかりません（vrc-get をインストールしてください）。VPM パッケージの中身を復元できません。"
            }
        }
    }

    /// Recognize Git, shell, and engine text that says a tool is missing.
    /// Only specific phrases count: LFS server errors such as `404 not found`
    /// are not a missing binary.
    pub fn from_text(text: &str) -> Option<Self> {
        let lower = text.to_lowercase();
        const GIT_LFS: [&str; 8] = [
            // bash and zsh, from the filter or the hook
            "git-lfs: command not found",
            // dash (`sh`)
            "git-lfs: not found",
            "git-lfs: no such file or directory",
            // the pre-push hook that `git lfs install` writes
            "'git-lfs' was not found on your path",
            // `git lfs ...` without the binary
            "'lfs' is not a git command",
            // Windows cmd
            "'git-lfs' is not recognized",
            // `git_ops::lfs_without_binary`
            "git-lfs is not available",
            "git-lfs was not found",
        ];
        if GIT_LFS.iter().any(|needle| lower.contains(needle)) {
            return Some(MissingTool::GitLfs);
        }
        const VRC_GET: [&str; 3] = [
            // engine messages
            "vrc-get が path にありません",
            // `packages::observe_resolve_with`
            "vrc-get was not found",
            "vrc-get: command not found",
        ];
        if VRC_GET.iter().any(|needle| lower.contains(needle)) {
            return Some(MissingTool::VrcGet);
        }
        None
    }

    /// A report that did not finish because of a missing tool. A synced
    /// report is never blamed on one (vrc-get may be absent when nothing
    /// needs restoring).
    pub fn from_report(report: &EngineReport) -> Option<Self> {
        Self::from_parts(
            &report.phase,
            &report.lfs_state,
            &report.resolve_state,
            &report.messages,
        )
    }

    fn from_parts(
        phase: &str,
        lfs_state: &str,
        resolve_state: &str,
        messages: &[String],
    ) -> Option<Self> {
        if matches!(phase, "synced" | "idle" | "no-remote-main") {
            return None;
        }
        if lfs_state == "unavailable" && phase == "lfs-incomplete" {
            return Some(MissingTool::GitLfs);
        }
        if phase == "resolve-failed" && resolve_state == "missing-vrc-get" {
            return Some(MissingTool::VrcGet);
        }
        // Broken package files, not a missing vrc-get, stop the restore
        // check: the report's own message says so.
        let unreadable = resolve_state == PACKAGES_UNREADABLE;
        messages
            .iter()
            .filter_map(|message| Self::from_text(message))
            .find(|tool| !(unreadable && *tool == MissingTool::VrcGet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_lfs_phrases() {
        for text in [
            "git exited 128: stderr: git-lfs filter-process: git-lfs: command not found\nfatal: the remote end hung up unexpectedly",
            "git exited 1: git: 'lfs' is not a git command. See 'git --help'.",
            "This repository is configured for Git LFS but 'git-lfs' was not found on your path. If you no longer wish to use Git LFS, remove this hook",
            "sh: 1: git-lfs: not found",
            "LfsIncomplete: git-lfs is not available",
        ] {
            assert_eq!(MissingTool::from_text(text), Some(MissingTool::GitLfs), "{text}");
        }
    }

    #[test]
    fn vrc_get_phrases() {
        for text in [
            "vrc-get was not found; resolve was not run and no project file was changed by this tool",
            "vrc-get が PATH にありません。VPM パッケージの中身は復元できません。",
        ] {
            assert_eq!(MissingTool::from_text(text), Some(MissingTool::VrcGet), "{text}");
        }
    }

    #[test]
    fn other_errors_are_not_missing_tools() {
        for text in [
            "fatal: unable to access 'https://example.invalid/': Could not resolve host",
            "Smudge error: Error downloading Assets/a.png: [404] Object does not exist on the server",
            "batch response: Repository or object not found",
            "lock is held by someone else (pc-b)",
        ] {
            assert_eq!(MissingTool::from_text(text), None, "{text}");
        }
    }

    #[test]
    fn messages_are_japanese_and_name_the_tool() {
        assert!(MissingTool::GitLfs
            .message()
            .starts_with("git-lfs が見つかりません"));
        assert!(MissingTool::VrcGet
            .message()
            .starts_with("vrc-get が見つかりません"));
        if cfg!(target_os = "macos") {
            assert!(MissingTool::GitLfs.message().contains("Homebrew"));
            assert!(MissingTool::VrcGet.message().contains("Homebrew"));
        } else {
            assert!(!MissingTool::GitLfs.message().contains("Homebrew"));
        }
    }

    #[test]
    fn reports() {
        let none: Vec<String> = Vec::new();
        assert_eq!(
            MissingTool::from_parts("lfs-incomplete", "unavailable", "", &none),
            Some(MissingTool::GitLfs)
        );
        // The last message is about the missing folders, not the tool.
        let folders = vec!["locked のフォルダが無い: com.example".to_string()];
        assert_eq!(
            MissingTool::from_parts("resolve-failed", "complete", "missing-vrc-get", &folders),
            Some(MissingTool::VrcGet)
        );
        // Synced without vrc-get: nothing to restore, nothing to report.
        let note = vec!["vrc-get が PATH にありません。".to_string()];
        assert_eq!(
            MissingTool::from_parts("synced", "complete", "missing-vrc-get", &note),
            None
        );
        // Broken package files are the cause, even without vrc-get.
        let broken = vec![
            "vrc-get が PATH にありません。".to_string(),
            "Packages のファイルを読めません（JSON が壊れています）。".to_string(),
        ];
        for phase in ["resolve-failed", "sent-resolve-incomplete"] {
            assert_eq!(
                MissingTool::from_parts(phase, "complete", PACKAGES_UNREADABLE, &broken),
                None,
                "{phase}"
            );
        }
        let git = vec!["git: 'lfs' is not a git command.".to_string()];
        assert_eq!(
            MissingTool::from_parts("lfs-incomplete", "", "", &git),
            Some(MissingTool::GitLfs)
        );
    }
}
