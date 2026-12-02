// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A Mac app started from Finder or a LaunchAgent cannot see Homebrew's
//! git-lfs. When it really is missing, the automatic sync says so in Japanese
//! instead of passing on Git's `git-lfs: command not found`.
//!
//! This binary changes its own `PATH`, so it holds exactly one test. Unix only:
//! Git for Windows puts its bundled git-lfs on the path by itself.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vcc_git_sync::autosync::{AutoSettings, NoticeKind, ProjectSyncer};
use vcc_git_sync::engine::{Engine, EngineOptions};
use vcc_git_sync::git_ops::init_repository;
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn options(tmp: &Path, url: &str, id: &str, host: &str) -> EngineOptions {
    EngineOptions::new(url, id, host)
        .disk_margin_bytes(0)
        .vrc_get(tmp.join("missing-vrc-get").display().to_string())
}

fn write_project(dir: &Path) {
    for sub in ["Assets", "ProjectSettings", "Packages"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let settings = dir.join("ProjectSettings");
    fs::write(
        settings.join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(
        settings.join("EditorSettings.asset"),
        "m_SerializationMode: 2\n",
    )
    .unwrap();
    fs::write(settings.join("VersionControlSettings.asset"), "m_Mode: 1\n").unwrap();
    // An LFS file, so the clone needs git-lfs to check it out.
    fs::write(
        dir.join("Assets").join("tex.png"),
        [0x89u8, b'P', b'N', b'G', 1, 2, 3],
    )
    .unwrap();
    fs::write(dir.join("Assets").join("tex.png.meta"), "guid: tex\n").unwrap();
    fs::write(
        dir.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{}}\n",
    )
    .unwrap();
}

/// `PATH` entries that hold `name`.
fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

#[test]
fn autosync_names_a_missing_git_lfs_in_japanese() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = Temp(std::env::temp_dir().join(format!(
        "vcc-git-sync-missing-lfs-{}-{nanos}",
        std::process::id()
    )));
    let root = tmp.0.clone();
    fs::create_dir_all(&root).unwrap();

    // PC-A pushes a project with an LFS file, with the normal PATH.
    let bare = root.join("remote.git");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&bare)
        .status()
        .unwrap()
        .success());
    let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
    let source = root.join("source");
    write_project(&source);
    let a = root.join("pc-a");
    sandbox_copy(&source, Some(&a)).unwrap();
    init_repository(&a).unwrap();
    let first = Engine::open(
        &a,
        options(&root, &url, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "pc-a"),
    )
    .unwrap()
    .push()
    .unwrap();
    assert_eq!(first.phase, "synced", "{first:?}");

    // PC-B clones without LFS content, like the onboarding clone.
    let b = root.join("pc-b");
    assert!(Command::new("git")
        .current_dir(&root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["clone", "-q", &url, "pc-b"])
        .status()
        .unwrap()
        .success());
    mark_existing_sandbox(&b, &bare).unwrap();

    // From here PATH holds only Git, as in a Finder launch without Homebrew.
    let git = which("git").expect("git on PATH");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&git, bin.join("git")).unwrap();
    std::env::set_var("PATH", &bin);
    let lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .unwrap();
    if lfs.status.success() {
        eprintln!("skipped: git finds git-lfs without PATH (in its exec-path)");
        return;
    }

    let settings = AutoSettings {
        debounce_seconds: 10,
        pull_interval_seconds: 60,
        retry_seconds: 30,
        ..AutoSettings::default()
    };
    let now = Instant::now();
    let mut syncer = ProjectSyncer::new(
        &b,
        options(&root, &url, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "pc-b"),
        settings,
        now,
    )
    .unwrap();
    let tick = syncer.tick(now + Duration::from_secs(11));
    assert!(!tick.ran.is_empty(), "{tick:?}");
    let status = syncer.status().clone();
    assert_eq!(status.state, "error", "{status:?}");
    assert!(
        status.message.starts_with("git-lfs が見つかりません"),
        "{status:?}"
    );
    assert_eq!(tick.notices.len(), 1, "{tick:?}");
    assert_eq!(tick.notices[0].kind, NoticeKind::Error);
    assert_eq!(tick.notices[0].message, status.message);

    // The retry fails the same way and is not announced again.
    let again = syncer.tick(now + Duration::from_secs(60));
    assert!(again.notices.is_empty(), "{again:?}");
    assert!(syncer
        .status()
        .message
        .starts_with("git-lfs が見つかりません"));
}
