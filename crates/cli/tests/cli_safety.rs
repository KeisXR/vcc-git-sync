// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use vcc_git_sync::pathsafe::git_posix_path;
use vcc_git_sync::sandbox::{sandbox_mark_path, SandboxMark};
use vcc_git_sync::snapshot::sha256_file;

fn bin() -> PathBuf {
    if let Some(path) = option_env!("CARGO_BIN_EXE_vcc_git_sync") {
        return PathBuf::from(path);
    }
    if let Some(path) = option_env!("CARGO_BIN_EXE_vcc-git-sync") {
        return PathBuf::from(path);
    }
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop();
    path.pop();
    path.push("target");
    path.push("debug");
    path.push(if cfg!(windows) {
        "vcc-git-sync.exe"
    } else {
        "vcc-git-sync"
    });
    path
}

struct Temp {
    path: PathBuf,
}

impl Temp {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("vcc-git-sync-cli-{nanos}-{n}"));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("vcc-git-sync binary")
}

fn sha(path: &std::path::Path) -> String {
    sha256_file(path).unwrap()
}

#[test]
fn sync_refuses_an_unmarked_directory_and_operates_on_the_copy() {
    let tmp = Temp::new();
    let source = tmp.path.join("Original");
    fs::create_dir_all(source.join("Assets")).unwrap();
    fs::create_dir_all(source.join("ProjectSettings")).unwrap();
    fs::create_dir_all(source.join("Library")).unwrap();
    fs::write(
        source.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(source.join("Assets").join("note.txt"), "original\n").unwrap();
    fs::write(source.join("Library").join("cache.bin"), b"lib").unwrap();
    let before = sha(&source.join("Assets").join("note.txt"));
    let library = sha(&source.join("Library").join("cache.bin"));

    let direct = run(&["sync", "--repo", &source.display().to_string(), "status"]);
    assert!(
        !direct.status.success(),
        "{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let stderr = String::from_utf8_lossy(&direct.stderr);
    // Neither a marked sandbox nor a real project started in place.
    assert!(
        stderr.contains("not a marked sandbox") && stderr.contains("sync was not started here"),
        "{stderr}"
    );
    assert!(!source.join(".git").exists());
    assert_eq!(sha(&source.join("Assets").join("note.txt")), before);

    let nested = tmp.path.join("Original").join("copy");
    let overlap = run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &nested.display().to_string(),
    ]);
    assert!(!overlap.status.success());
    assert_eq!(sha(&source.join("Assets").join("note.txt")), before);
    assert!(!nested.exists());

    let dest = tmp.path.join("Sandbox");
    let copied = run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &dest.display().to_string(),
        "--json",
    ]);
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    assert!(!dest.join("Library").exists());
    assert!(dest.join("Assets").join("note.txt").is_file());
    assert_eq!(sha(&source.join("Assets").join("note.txt")), before);

    let init = run(&["sync", "--repo", &dest.display().to_string(), "init"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::write(dest.join("Assets").join("note.txt"), "copy-edit\n").unwrap();
    let commit = run(&[
        "sync",
        "--repo",
        &dest.display().to_string(),
        "commit",
        "--message",
        "edit the copy",
    ]);
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    assert_eq!(
        fs::read(source.join("Assets").join("note.txt")).unwrap(),
        b"original\n"
    );
    assert_eq!(sha(&source.join("Library").join("cache.bin")), library);
}

#[test]
fn list_projects_json_on_an_empty_root_does_not_create_files() {
    let tmp = Temp::new();
    let root = tmp.path.join("vcc");
    fs::create_dir_all(&root).unwrap();
    let output = run(&[
        "list-projects",
        "--root",
        &root.display().to_string(),
        "--json",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("手動追加は使えます"), "{text}");
    assert!(fs::read_dir(&root).unwrap().next().is_none());
}

#[test]
fn init_message_is_stdout_and_diverge_exits_nonzero() {
    let tmp = Temp::new();
    let source = tmp.path.join("Original");
    fs::create_dir_all(source.join("Assets")).unwrap();
    fs::create_dir_all(source.join("ProjectSettings")).unwrap();
    fs::write(
        source.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(source.join("Assets").join("note.txt"), "n\n").unwrap();
    let dest = tmp.path.join("Sandbox");
    let copied = run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &dest.display().to_string(),
    ]);
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    assert!(String::from_utf8_lossy(&copied.stdout).contains("sandbox:"));
    assert!(!String::from_utf8_lossy(&copied.stderr).contains("sandbox:"));

    let init = run(&["sync", "--repo", &dest.display().to_string(), "init"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(String::from_utf8_lossy(&init.stdout).contains("initialized"));
    assert!(!String::from_utf8_lossy(&init.stderr).contains("initialized"));
    let gi = fs::read_to_string(dest.join(".gitignore")).unwrap();
    assert!(gi.contains("vcc-git-sync managed"));
    assert!(dest.join(".gitattributes").is_file());

    let bare = tmp.path.join("remote.git");
    let status = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&bare)
        .status()
        .unwrap();
    assert!(status.success());
    let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
    fs::write(dest.join("A.txt"), "a\n").unwrap();
    let commit = run(&[
        "sync",
        "--repo",
        &dest.display().to_string(),
        "commit",
        "--message",
        "a",
    ]);
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let push = run(&[
        "sync",
        "--repo",
        &dest.display().to_string(),
        "push",
        "--with-lock",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "test-host",
    ]);
    assert!(
        push.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&push.stdout),
        String::from_utf8_lossy(&push.stderr)
    );
    let push_out = String::from_utf8_lossy(&push.stdout);
    assert!(
        push_out.contains("lock oid:"),
        "push should show the lock oid it released\n{push_out}"
    );

    let lfs_ok = run(&["sync", "--repo", &dest.display().to_string(), "lfs-status"]);
    assert!(
        lfs_ok.status.success(),
        "a tree with no LFS objects is complete\n{}\n{}",
        String::from_utf8_lossy(&lfs_ok.stdout),
        String::from_utf8_lossy(&lfs_ok.stderr)
    );
    fs::write(dest.join("Assets").join("dot.png"), vec![b'x'; 12_345]).unwrap();
    let png_commit = run(&[
        "sync",
        "--repo",
        &dest.display().to_string(),
        "commit",
        "--message",
        "png",
    ]);
    assert!(
        png_commit.status.success(),
        "{}",
        String::from_utf8_lossy(&png_commit.stderr)
    );
    let lfs_real = run(&["sync", "--repo", &dest.display().to_string(), "lfs-status"]);
    let lfs_real_out = String::from_utf8_lossy(&lfs_real.stdout);
    if lfs_real_out.contains("checked: 0") {
        assert!(lfs_real.status.success(), "{lfs_real_out}");
    } else {
        assert!(
            lfs_real.status.success(),
            "real LFS bytes should be complete\n{lfs_real_out}\n{}",
            String::from_utf8_lossy(&lfs_real.stderr)
        );
        assert!(lfs_real_out.contains("complete: true"), "{lfs_real_out}");
        fs::write(
            dest.join("Assets").join("dot.png"),
            b"version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 4\n",
        )
        .unwrap();
        let lfs_bad = run(&["sync", "--repo", &dest.display().to_string(), "lfs-status"]);
        assert!(
            !lfs_bad.status.success(),
            "an incomplete restore should exit non-zero\n{}",
            String::from_utf8_lossy(&lfs_bad.stdout)
        );
        let bad_out = String::from_utf8_lossy(&lfs_bad.stdout);
        assert!(bad_out.contains("complete: false"), "{bad_out}");
        assert!(String::from_utf8_lossy(&lfs_bad.stderr).contains("incomplete"));
    }

    let other_src = tmp.path.join("Other");
    fs::create_dir_all(other_src.join("Assets")).unwrap();
    fs::create_dir_all(other_src.join("ProjectSettings")).unwrap();
    fs::write(
        other_src.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(other_src.join("Assets").join("note.txt"), "other\n").unwrap();
    let other = tmp.path.join("SandboxB");
    let copied_b = run(&[
        "sandbox-copy",
        "--source",
        &other_src.display().to_string(),
        "--destination",
        &other.display().to_string(),
    ]);
    assert!(
        copied_b.status.success(),
        "{}",
        String::from_utf8_lossy(&copied_b.stderr)
    );
    assert!(
        run(&["sync", "--repo", &other.display().to_string(), "init"])
            .status
            .success()
    );
    fs::write(other.join("B.txt"), "b\n").unwrap();
    assert!(run(&[
        "sync",
        "--repo",
        &other.display().to_string(),
        "commit",
        "--message",
        "b",
    ])
    .status
    .success());
    let diverge = run(&[
        "sync",
        "--repo",
        &other.display().to_string(),
        "diverge",
        "--remote",
        &url,
    ]);
    assert!(
        !diverge.status.success(),
        "diverged histories should exit non-zero\n{}",
        String::from_utf8_lossy(&diverge.stdout)
    );
    let out = String::from_utf8_lossy(&diverge.stdout);
    assert!(out.contains("ahead:") && out.contains("behind:"), "{out}");
    assert!(String::from_utf8_lossy(&diverge.stderr).contains("diverged"));
}

#[test]
fn engine_push_has_no_lock_and_recover_prints_the_conflict_text() {
    let tmp = Temp::new();
    let source = tmp.path.join("Original");
    fs::create_dir_all(source.join("Assets")).unwrap();
    fs::create_dir_all(source.join("ProjectSettings")).unwrap();
    fs::write(
        source.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(
        source.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 2\n",
    )
    .unwrap();
    fs::write(
        source
            .join("ProjectSettings")
            .join("VersionControlSettings.asset"),
        "m_Mode: 1\n",
    )
    .unwrap();
    fs::write(source.join("Assets").join("note.txt"), "n\n").unwrap();
    fs::write(source.join("Assets").join("note.txt.meta"), "guid: n\n").unwrap();
    let dest = tmp.path.join("Sandbox");
    assert!(run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &dest.display().to_string(),
    ])
    .status
    .success());
    assert!(
        run(&["sync", "--repo", &dest.display().to_string(), "init"])
            .status
            .success()
    );
    let bare = tmp.path.join("remote.git");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&bare)
        .status()
        .unwrap()
        .success());
    let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
    let pushed = run(&[
        "sync",
        "--repo",
        &dest.display().to_string(),
        "push",
        "--no-engine-lock",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
    ]);
    let pushed_out = String::from_utf8_lossy(&pushed.stdout);
    assert!(
        pushed.status.success(),
        "{pushed_out}\n{}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    assert!(pushed_out.contains("phase: synced"), "{pushed_out}");
    assert!(!pushed_out.contains("lock oid:"), "{pushed_out}");
    let listed = Command::new("git")
        .args(["ls-remote", &url, "refs/vcc-git-sync/lock"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).trim().is_empty());

    let other = tmp.path.join("SandboxB");
    let cloned = Command::new("git")
        .current_dir(&tmp.path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["clone", &url, "SandboxB"])
        .output()
        .unwrap();
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let marked = run(&[
        "sandbox-mark",
        "--dest",
        &other.display().to_string(),
        "--source",
        &bare.display().to_string(),
    ]);
    assert!(
        marked.status.success(),
        "{}",
        String::from_utf8_lossy(&marked.stderr)
    );
    assert!(Command::new("git")
        .current_dir(&other)
        .args(["remote", "set-url", "origin", &url])
        .status()
        .unwrap()
        .success());
    // Both PCs add the same file: the safe auto-merge (DESIGN §6.4) must refuse.
    fs::write(dest.join("shared.txt"), "left\n").unwrap();
    assert!(run(&[
        "sync",
        "--repo",
        &dest.display().to_string(),
        "push",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
    ])
    .status
    .success());
    fs::write(other.join("shared.txt"), "right\n").unwrap();
    let conflict = run(&[
        "sync",
        "--repo",
        &other.display().to_string(),
        "push",
        "--remote",
        &url,
        "--install-id",
        "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "--host",
        "pc-b",
    ]);
    let conflict_out = String::from_utf8_lossy(&conflict.stdout);
    assert!(
        conflict.status.success(),
        "{conflict_out}\n{}",
        String::from_utf8_lossy(&conflict.stderr)
    );
    assert!(
        conflict_out.contains("phase: paused-conflict"),
        "{conflict_out}"
    );
    assert!(
        conflict_out.contains("両方の変更は自動では統合されません"),
        "{conflict_out}"
    );
    assert!(conflict_out.contains("shared.txt"), "{conflict_out}");
    assert!(
        conflict_out.contains("自動ではまとめませんでした"),
        "{conflict_out}"
    );
    let head = Command::new("git")
        .current_dir(&other)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let preview = run(&[
        "sync",
        "--repo",
        &other.display().to_string(),
        "recover",
        "--choose",
        "preview",
        "--remote",
        &url,
        "--install-id",
        "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "--host",
        "pc-b",
    ]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(String::from_utf8_lossy(&preview.stdout).contains("作業ツリーは変えません"));
    assert_eq!(fs::read(other.join("shared.txt")).unwrap(), b"right\n");
    let head_after = Command::new("git")
        .current_dir(&other)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&head_after.stdout).trim(), head);
}

#[test]
fn push_that_sends_with_unresolved_packages_exits_2() {
    let tmp = Temp::new();
    let source = tmp.path.join("Original");
    fs::create_dir_all(source.join("Assets")).unwrap();
    fs::create_dir_all(source.join("ProjectSettings")).unwrap();
    fs::create_dir_all(source.join("Packages")).unwrap();
    fs::write(
        source.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(
        source.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 2\n",
    )
    .unwrap();
    fs::write(
        source
            .join("ProjectSettings")
            .join("VersionControlSettings.asset"),
        "m_Mode: 1\n",
    )
    .unwrap();
    fs::write(source.join("Assets").join("note.txt"), "n\n").unwrap();
    fs::write(source.join("Assets").join("note.txt.meta"), "guid: n\n").unwrap();
    fs::write(
        source.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{}}\n",
    )
    .unwrap();
    let dest = tmp.path.join("Sandbox");
    assert!(run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &dest.display().to_string(),
    ])
    .status
    .success());
    assert!(
        run(&["sync", "--repo", &dest.display().to_string(), "init"])
            .status
            .success()
    );
    let bare = tmp.path.join("remote.git");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&bare)
        .status()
        .unwrap()
        .success());
    let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
    let repo = dest.display().to_string();
    let first = run(&[
        "sync",
        "--repo",
        &repo,
        "push",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
        "--vrc-get",
        &tmp.path.join("missing-vrc-get").display().to_string(),
    ]);
    assert!(
        first.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    fs::write(
        dest.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{\"com.example.needed\":{\"version\":\"1.0.0\",\"dependencies\":{}}}}\n",
    )
    .unwrap();
    let second = run(&[
        "sync",
        "--repo",
        &repo,
        "push",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
        "--vrc-get",
        &tmp.path.join("missing-vrc-get").display().to_string(),
    ]);
    let stdout = String::from_utf8_lossy(&second.stdout);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("phase: sent-resolve-incomplete"),
        "{stdout}"
    );
    assert!(
        stdout.contains("送信は成功した。復元(resolve)は未完了。")
            || stderr.contains("送信は成功した。復元(resolve)は未完了。"),
        "{stdout}\n{stderr}"
    );
    assert!(stdout.contains("pushed: true"), "{stdout}");
}

#[test]
fn t19_resume_keeps_both_sides_and_does_not_delete_the_other_lock() {
    let tmp = Temp::new();
    let source = tmp.path.join("source");
    fs::create_dir_all(source.join("Assets")).unwrap();
    fs::create_dir_all(source.join("ProjectSettings")).unwrap();
    fs::create_dir_all(source.join("Packages")).unwrap();
    fs::write(
        source.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(
        source.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 2\n",
    )
    .unwrap();
    fs::write(
        source
            .join("ProjectSettings")
            .join("VersionControlSettings.asset"),
        "m_Mode: 1\n",
    )
    .unwrap();
    fs::write(source.join("Assets").join("note.txt"), "note\n").unwrap();
    fs::write(source.join("Assets").join("note.txt.meta"), "guid: note\n").unwrap();
    fs::write(
        source.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{}}\n",
    )
    .unwrap();
    let a = tmp.path.join("pc-a");
    let copied = run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &a.display().to_string(),
    ]);
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    assert!(run(&["sync", "--repo", &a.display().to_string(), "init"])
        .status
        .success());
    let bare = tmp.path.join("remote.git");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&bare)
        .status()
        .unwrap()
        .success());
    let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
    let missing = vcc_git_sync::pathsafe::file_url(&tmp.path.join("missing.git")).unwrap();
    let vrc = tmp.path.join("missing-vrc-get").display().to_string();
    let repo = a.display().to_string();
    let pushed = run(&[
        "sync",
        "--repo",
        &repo,
        "push",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
        "--vrc-get",
        &vrc,
        "--engine-lock",
    ]);
    let pushed_out = String::from_utf8_lossy(&pushed.stdout);
    assert!(
        pushed.status.success(),
        "{pushed_out}\n{}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    assert!(pushed_out.contains("phase: synced"), "{pushed_out}");
    assert!(Command::new("git")
        .args(["ls-remote", &url, "refs/vcc-git-sync/lock"])
        .output()
        .unwrap()
        .stdout
        .iter()
        .all(|byte| byte.is_ascii_whitespace()));

    let acquired = run(&[
        "sync",
        "--repo",
        &repo,
        "lock",
        "acquire",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
    ]);
    let acquired_out = String::from_utf8_lossy(&acquired.stdout);
    assert!(
        acquired.status.success(),
        "{acquired_out}\n{}",
        String::from_utf8_lossy(&acquired.stderr)
    );
    let old_oid = acquired_out
        .lines()
        .find_map(|line| line.strip_prefix("acquired: "))
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(old_oid.len(), 40, "{acquired_out}");

    fs::write(a.join("offline-keep.txt"), "keep\n").unwrap();
    assert!(Command::new("git")
        .args(["-C"])
        .arg(&a)
        .args(["remote", "set-url", "origin", &missing])
        .status()
        .unwrap()
        .success());
    let parked = run(&[
        "sync",
        "--repo",
        &repo,
        "push",
        "--remote",
        &missing,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
        "--vrc-get",
        &vrc,
        "--engine-lock",
    ]);
    let parked_out = String::from_utf8_lossy(&parked.stdout);
    assert_eq!(
        parked.status.code(),
        Some(1),
        "{parked_out}\n{}",
        String::from_utf8_lossy(&parked.stderr)
    );
    assert!(parked_out.contains("phase: pending-push"), "{parked_out}");
    assert!(parked_out.contains("lock_state: unknown"), "{parked_out}");
    assert_eq!(fs::read(a.join("offline-keep.txt")).unwrap(), b"keep\n");

    assert!(Command::new("git")
        .args(["-C"])
        .arg(&a)
        .args(["remote", "set-url", "origin", &url])
        .status()
        .unwrap()
        .success());
    let released = run(&[
        "sync",
        "--repo",
        &repo,
        "lock",
        "release",
        "--remote",
        &url,
        "--expect",
        &old_oid,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
    ]);
    assert!(
        released.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&released.stdout),
        String::from_utf8_lossy(&released.stderr)
    );

    let b = tmp.path.join("pc-b");
    let cloned = Command::new("git")
        .current_dir(&tmp.path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["clone", &url, "pc-b"])
        .output()
        .unwrap();
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let marked = run(&[
        "sandbox-mark",
        "--dest",
        &b.display().to_string(),
        "--source",
        &bare.display().to_string(),
    ]);
    assert!(
        marked.status.success(),
        "{}",
        String::from_utf8_lossy(&marked.stderr)
    );
    assert!(Command::new("git")
        .args(["-C"])
        .arg(&b)
        .args(["remote", "set-url", "origin", &url])
        .status()
        .unwrap()
        .success());
    let b_repo = b.display().to_string();
    assert!(run(&[
        "sync",
        "--repo",
        &b_repo,
        "lock",
        "acquire",
        "--remote",
        &url,
        "--install-id",
        "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "--host",
        "pc-b",
    ])
    .status
    .success());
    fs::write(b.join("from-b.txt"), "beta\n").unwrap();
    let sent = run(&[
        "sync",
        "--repo",
        &b_repo,
        "push",
        "--remote",
        &url,
        "--install-id",
        "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "--host",
        "pc-b",
        "--vrc-get",
        &vrc,
        "--engine-lock",
    ]);
    let sent_out = String::from_utf8_lossy(&sent.stdout);
    assert!(
        sent.status.success(),
        "{sent_out}\n{}",
        String::from_utf8_lossy(&sent.stderr)
    );
    assert!(sent_out.contains("phase: synced"), "{sent_out}");
    let listed = run(&[
        "sync", "--repo", &b_repo, "lock", "status", "--remote", &url,
    ]);
    let listed_out = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.status.success(), "{listed_out}");
    let b_oid = listed_out
        .lines()
        .find_map(|line| line.strip_prefix("lock: "))
        .unwrap()
        .trim()
        .to_string();
    assert_ne!(b_oid, old_oid);

    let resumed = run(&[
        "sync",
        "--repo",
        &repo,
        "resume",
        "--remote",
        &url,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
        "--vrc-get",
        &vrc,
    ]);
    let resumed_out = String::from_utf8_lossy(&resumed.stdout);
    assert!(
        resumed.status.success(),
        "{resumed_out}\n{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(
        resumed_out.contains("phase: paused-conflict"),
        "{resumed_out}"
    );
    assert!(resumed_out.contains("operation: resume"), "{resumed_out}");
    let branch = resumed_out
        .lines()
        .find_map(|line| line.strip_prefix("conflict: "))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    assert!(Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args([
            "cat-file",
            "-e",
            &format!("refs/heads/{branch}:offline-keep.txt")
        ])
        .status()
        .unwrap()
        .success());
    assert!(!Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["cat-file", "-e", "refs/heads/main:offline-keep.txt"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["cat-file", "-e", "refs/heads/main:from-b.txt"])
        .status()
        .unwrap()
        .success());

    let denied = run(&[
        "sync",
        "--repo",
        &repo,
        "lock",
        "release",
        "--remote",
        &url,
        "--expect",
        &old_oid,
        "--install-id",
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "--host",
        "pc-a",
    ]);
    assert!(!denied.status.success());
    let denied_err = String::from_utf8_lossy(&denied.stderr);
    assert!(
        denied_err.contains("not the expected") || denied_err.contains("refusing to delete"),
        "{denied_err}"
    );
    let still = run(&[
        "sync", "--repo", &b_repo, "lock", "status", "--remote", &url,
    ]);
    let still_out = String::from_utf8_lossy(&still.stdout);
    assert!(still_out.contains(&format!("lock: {b_oid}")), "{still_out}");
    assert!(
        still_out.contains("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
        "{still_out}"
    );
}

#[test]
fn stale_after_ms_accepts_a_leading_hyphen_and_the_equals_form() {
    let spells: &[&[&str]] = &[&["--stale-after-ms=-1"], &["--stale-after-ms", "-1"]];
    for extra in spells {
        let mut args = vec![
            "sync",
            "--repo",
            "missing-sandbox",
            "status",
            "--no-engine-lock",
        ];
        args.extend_from_slice(extra);
        let output = run(&args);
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !text.contains("unexpected argument")
                && !text.to_ascii_lowercase().contains("invalid value"),
            "{text}"
        );
    }
}

fn write_unity(dir: &std::path::Path) {
    fs::create_dir_all(dir.join("Assets")).unwrap();
    fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
    fs::write(
        dir.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(dir.join("Assets").join("note.txt"), "keep\n").unwrap();
}

fn mark_ready(dest: &std::path::Path, source: &std::path::Path) {
    fs::create_dir_all(source).unwrap();
    let git = dest.join(".git");
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        git.join("config"),
        "[remote \"origin\"]\n\turl = file:///sandbox-origin/avatar.git\n",
    )
    .unwrap();
    let mark = SandboxMark {
        source: git_posix_path(source).unwrap(),
        dest: git_posix_path(dest).unwrap(),
        created_at: "2026-11-04T00:00:00Z".to_string(),
        excluded: Vec::new(),
        files_copied: 0,
        skipped_symlinks: Vec::new(),
        kind: None,
    };
    fs::write(
        sandbox_mark_path(dest).unwrap(),
        serde_json::to_string_pretty(&mark).unwrap(),
    )
    .unwrap();
}

#[test]
fn app_toggle_records_only_a_marked_sandbox() {
    let tmp = Temp::new();
    let project = tmp.path.join("avatar");
    write_unity(&project);
    mark_ready(&project, &tmp.path.join("avatar-source"));
    let config = tmp.path.join("config.toml");
    let root = tmp.path.join("vcc");
    fs::create_dir_all(&root).unwrap();
    let config_s = config.display().to_string();
    let root_s = root.display().to_string();
    let path_s = project.display().to_string();

    let listed = run(&["app", "--config", &config_s, "--root", &root_s, "list"]);
    assert!(listed.status.success(), "{:?}", listed.stderr);
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(text.contains("停止中"), "{text}");
    assert!(!text.contains("同期済み"), "{text}");
    assert!(!config.exists());

    let added = run(&[
        "app", "--config", &config_s, "--root", &root_s, "add", "--path", &path_s,
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_eq!(
        fs::read(project.join("Assets").join("note.txt")).unwrap(),
        b"keep\n"
    );

    let enabled = run(&[
        "app", "--config", &config_s, "--root", &root_s, "--json", "enable", "--path", &path_s,
    ]);
    let enabled_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&enabled.stdout),
        String::from_utf8_lossy(&enabled.stderr)
    );
    assert!(enabled.status.success(), "{enabled_text}");
    assert!(enabled_text.contains("同期オン 1 件"), "{enabled_text}");
    assert!(!enabled_text.contains("同期済み"), "{enabled_text}");
    let saved = fs::read_to_string(&config).unwrap();
    assert!(saved.contains("enabled = true"), "{saved}");
    assert!(!saved.contains("clone_root"), "{saved}");
    assert_eq!(
        fs::read(project.join(".git").join("HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );

    let real = tmp.path.join("real");
    write_unity(&real);
    let real_s = real.display().to_string();
    let denied = run(&[
        "app", "--config", &config_s, "--root", &root_s, "enable", "--path", &real_s,
    ]);
    assert!(!denied.status.success());
    let denied_text = String::from_utf8_lossy(&denied.stderr);
    assert!(
        denied_text.contains("一覧にありません") || denied_text.contains("サンドボックス"),
        "{denied_text}"
    );
    assert!(!fs::read_to_string(&config).unwrap().contains(&real_s));
    assert!(!real.join(".git").exists());

    let disabled = run(&[
        "app", "--config", &config_s, "--root", &root_s, "disable", "--path", &path_s,
    ]);
    assert!(
        disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    let saved = fs::read_to_string(&config).unwrap();
    assert!(saved.contains("enabled = false"), "{saved}");
    assert!(
        saved.contains("file:///sandbox-origin/avatar.git"),
        "{saved}"
    );
    assert_eq!(
        fs::read(project.join("Assets").join("note.txt")).unwrap(),
        b"keep\n"
    );
}

/// A process that looks like `Unity -projectPath <path>` to the OS listing.
struct FakeEditor {
    child: std::process::Child,
    _dir: Temp,
}

impl FakeEditor {
    fn start(project: &std::path::Path) -> Self {
        let dir = Temp::new();
        #[cfg(unix)]
        let child = {
            // A link, not a copy: macOS kills a copied /bin/bash at start
            // (exit 137). The listing shows the link's path as argv[0].
            let exe = dir.path.join("Unity");
            let bash = ["/bin/bash", "/usr/bin/bash"]
                .into_iter()
                .find(|path| std::path::Path::new(path).exists())
                .expect("bash");
            std::os::unix::fs::symlink(bash, &exe).unwrap();
            Command::new(&exe)
                .args(["-c", "read x", "-projectPath"])
                .arg(project)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("cannot start the stand-in editor")
        };
        #[cfg(windows)]
        let child = {
            let exe = dir.path.join("Unity.exe");
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            fs::copy(
                std::path::Path::new(&system)
                    .join("System32")
                    .join("cmd.exe"),
                &exe,
            )
            .unwrap();
            Command::new(&exe)
                .args(["/d", "/k", "rem", "-projectPath"])
                .arg(project)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        Self { child, _dir: dir }
    }
}

impl Drop for FakeEditor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn sync_commit_refuses_when_only_a_unity_process_has_the_project_open() {
    let tmp = Temp::new();
    let source = tmp.path.join("Original");
    fs::create_dir_all(source.join("Assets")).unwrap();
    fs::create_dir_all(source.join("ProjectSettings")).unwrap();
    fs::write(
        source.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(source.join("Assets").join("note.txt"), "n\n").unwrap();
    let dest = tmp.path.join("Sandbox");
    let dest_arg = dest.display().to_string();
    let copied = run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &dest_arg,
    ]);
    assert!(copied.status.success());
    assert!(run(&["sync", "--repo", &dest_arg, "init"]).status.success());
    fs::write(dest.join("Assets").join("edit.txt"), "e\n").unwrap();
    assert!(!dest.join("Temp").join("UnityLockfile").exists());

    let editor = FakeEditor::start(&dest);
    let refused = run(&["sync", "--repo", &dest_arg, "commit", "--message", "x"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("refusing to start commit"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    drop(editor);

    let done = run(&["sync", "--repo", &dest_arg, "commit", "--message", "x"]);
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
}

/// Every file under `dir` with its bytes, keyed by a `/` path.
fn tree(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn sync_path(rel: &str) -> bool {
    let top = rel.split('/').next().unwrap_or("");
    matches!(
        top,
        ".git" | ".gitignore" | ".gitattributes" | ".vcc-git-sync"
    )
}

#[test]
fn app_start_in_place_needs_the_flag_and_writes_only_sync_files() {
    let tmp = Temp::new();
    let project = tmp.path.join("alcom").join("MyWorld");
    write_unity(&project);
    for (rel, text) in [
        ("Assets/note.txt.meta", "guid: note\n"),
        (
            "ProjectSettings/EditorSettings.asset",
            "m_SerializationMode: 2\n",
        ),
        (
            "ProjectSettings/VersionControlSettings.asset",
            "m_Mode: 1\n",
        ),
        ("Packages/vpm-manifest.json", "{\"locked\":{}}\n"),
        ("Library/cache.bin", "rebuilt by unity\n"),
    ] {
        let path = project.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let root = tmp.path.join("vcc");
    let db_dir = root.join("vrc-get");
    fs::create_dir_all(&db_dir).unwrap();
    let conn = rusqlite::Connection::open(db_dir.join("vrc-get.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (path TEXT NOT NULL, display_name TEXT, type INTEGER,
         is_valid INTEGER, unity_version_with_revision TEXT, last_modified INTEGER,
         favorite INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects VALUES (?1, 'MyWorld', 7, 1, '2022.3.22f1', 1730678523, 0)",
        rusqlite::params![project.display().to_string()],
    )
    .unwrap();
    drop(conn);
    let db = sha(&db_dir.join("vrc-get.db"));
    let config = tmp.path.join("config").join("config.toml");
    let server = tmp.path.join("server");
    let (config_s, root_s, path_s, server_s) = (
        config.display().to_string(),
        root.display().to_string(),
        project.display().to_string(),
        server.display().to_string(),
    );
    let app = |args: &[&str]| {
        let mut all = vec!["app", "--config", &config_s, "--root", &root_s];
        all.extend_from_slice(args);
        run(&all)
    };
    let before = tree(&project);

    // Before the start, sync commands refuse the real folder.
    let refused = run(&["sync", "--repo", &path_s, "commit", "--message", "x"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("sync was not started here"));

    // The plan shows what would be written and writes nothing.
    let plan = app(&[
        "plan",
        "--path",
        &path_s,
        "--in-place",
        "--local-server",
        &server_s,
    ]);
    let plan_out = String::from_utf8_lossy(&plan.stdout);
    assert!(
        plan.status.success(),
        "{plan_out}\n{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    assert!(plan_out.contains("フォルダに書くもの"), "{plan_out}");
    assert!(plan_out.contains(".git/（新しく作ります"), "{plan_out}");
    assert!(plan_out.contains("始められます"), "{plan_out}");
    assert_eq!(tree(&project), before);

    // Without --in-place, start writes nothing into the real folder.
    let denied = app(&[
        "start",
        "--path",
        &path_s,
        "--name",
        "MyWorld",
        "--local-server",
        &server_s,
    ]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--in-place"));
    assert_eq!(tree(&project), before);
    assert!(!config.exists());
    assert!(!server.join("MyWorld.git").exists());

    let started = app(&[
        "start",
        "--path",
        &path_s,
        "--name",
        "MyWorld",
        "--local-server",
        &server_s,
        "--in-place",
    ]);
    let started_out = String::from_utf8_lossy(&started.stdout);
    assert!(
        started.status.success(),
        "{started_out}\n{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(
        started_out.contains("この場所で同期を始めました"),
        "{started_out}"
    );
    assert!(started_out.contains("同期オン"), "{started_out}");
    let after = tree(&project);
    for (rel, bytes) in &before {
        assert_eq!(after.get(rel), Some(bytes), "{rel} changed");
    }
    assert!(after
        .keys()
        .filter(|rel| !before.contains_key(*rel))
        .all(|rel| sync_path(rel)));
    let saved = fs::read_to_string(&config).unwrap();
    assert!(saved.contains("enabled = true"), "{saved}");
    assert_eq!(
        sha(&db_dir.join("vrc-get.db")),
        db,
        "the ALCOM database is only read"
    );

    // Now the sync commands accept the folder.
    fs::write(project.join("Assets").join("note.txt"), "edited\n").unwrap();
    let commit = run(&["sync", "--repo", &path_s, "commit", "--message", "edit"]);
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let url = vcc_git_sync::pathsafe::file_url(&server.join("MyWorld.git")).unwrap();
    let push = run(&["sync", "--repo", &path_s, "push", "--remote", &url]);
    assert!(
        push.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&push.stdout),
        String::from_utf8_lossy(&push.stderr)
    );
}

/// A second PC receives a project that the first started: `app server-list`
/// shows it, `app clone` clones it with the marker, LFS bodies, list row and
/// switch, and `sync status` agrees. A folder with contents is refused.
#[test]
fn app_clone_receives_a_started_project_on_a_second_pc() {
    let tmp = Temp::new();
    let project = tmp.path.join("pc-a").join("MyWorld");
    write_unity(&project);
    let png: Vec<u8> = (0..4096u32).map(|i| (i * 7 % 251) as u8).collect();
    for (rel, bytes) in [
        ("Assets/pic.png", png.as_slice()),
        ("Assets/pic.png.meta", b"guid: pic\n".as_slice()),
        ("Assets/note.txt.meta", b"guid: note\n".as_slice()),
        (
            "Packages/vpm-manifest.json",
            b"{\"locked\":{}}\n".as_slice(),
        ),
    ] {
        let path = project.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let db_dir = tmp.path.join("vcc-a").join("vrc-get");
    fs::create_dir_all(&db_dir).unwrap();
    let conn = rusqlite::Connection::open(db_dir.join("vrc-get.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (path TEXT NOT NULL, display_name TEXT, type INTEGER,
         is_valid INTEGER, unity_version_with_revision TEXT, last_modified INTEGER,
         favorite INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects VALUES (?1, 'MyWorld', 7, 1, '2022.3.22f1', 1730678523, 0)",
        rusqlite::params![project.display().to_string()],
    )
    .unwrap();
    drop(conn);
    let server_s = tmp.path.join("server").display().to_string();
    // Each PC has its own config and its own (ALCOM) list.
    let app = |pc: &str, args: &[&str]| {
        let config = tmp.path.join(pc).join("config").join("config.toml");
        let root = tmp.path.join(format!("vcc-{pc}"));
        fs::create_dir_all(&root).unwrap();
        let (config_s, root_s) = (config.display().to_string(), root.display().to_string());
        let mut all = vec!["app", "--config", &config_s, "--root", &root_s];
        all.extend_from_slice(args);
        run(&all)
    };
    let started = app(
        "a",
        &[
            "start",
            "--path",
            &project.display().to_string(),
            "--name",
            "MyWorld",
            "--local-server",
            &server_s,
            "--in-place",
        ],
    );
    assert!(
        started.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );

    // The second PC sees it in list ②.
    let listed = app("b", &["--json", "server-list", "--local-server", &server_s]);
    let listed_out = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.status.success(),
        "{listed_out}\n{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let listing: serde_json::Value = serde_json::from_str(&listed_out).unwrap();
    let names: Vec<&str> = listing["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["repo"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["MyWorld"], "{listed_out}");
    let owner = listing["owner"].as_str().unwrap().to_string();
    let text = app("b", &["server-list", "--local-server", &server_s]);
    let text_out = String::from_utf8_lossy(&text.stdout);
    assert!(text_out.contains(&format!("{owner}/MyWorld")), "{text_out}");

    // A folder with contents is not cloned into, and is left as it was.
    let full = tmp.path.join("pc-b").join("Full");
    fs::create_dir_all(&full).unwrap();
    fs::write(full.join("keep.txt"), "mine\n").unwrap();
    let refused = app(
        "b",
        &[
            "clone",
            "--repo",
            "MyWorld",
            "--dest",
            &full.display().to_string(),
            "--local-server",
            &server_s,
        ],
    );
    assert!(!refused.status.success());
    assert_eq!(fs::read(full.join("keep.txt")).unwrap(), b"mine\n");
    assert_eq!(fs::read_dir(&full).unwrap().count(), 1);

    let dest = tmp.path.join("pc-b").join("MyWorld");
    let dest_s = dest.display().to_string();
    let repo_arg = format!("{owner}/MyWorld");
    let cloned = app(
        "b",
        &[
            "clone",
            "--repo",
            &repo_arg,
            "--dest",
            &dest_s,
            "--local-server",
            &server_s,
        ],
    );
    let cloned_out = String::from_utf8_lossy(&cloned.stdout);
    assert!(
        cloned.status.success(),
        "{cloned_out}\n{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    assert!(cloned_out.contains("状態: done"), "{cloned_out}");
    assert!(cloned_out.contains("同期をオンにしました"), "{cloned_out}");
    assert!(cloned_out.contains("ALCOM"), "{cloned_out}");
    // The LFS body, not a pointer, and the sandbox mark.
    assert_eq!(fs::read(dest.join("Assets").join("pic.png")).unwrap(), png);
    assert!(sandbox_mark_path(&dest).unwrap().is_file());
    let config_b =
        fs::read_to_string(tmp.path.join("b").join("config").join("config.toml")).unwrap();
    assert!(config_b.contains("enabled = true"), "{config_b}");

    let status = run(&["sync", "--repo", &dest_s, "status"]);
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.status.success(),
        "{status_out}\n{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(status_out.contains("synced"), "{status_out}");

    // Now it is here: list ② no longer offers it, and a second clone stops.
    let relisted = app("b", &["--json", "server-list", "--local-server", &server_s]);
    let relisted: serde_json::Value = serde_json::from_slice(&relisted.stdout).unwrap();
    assert!(
        relisted["projects"].as_array().unwrap().is_empty(),
        "{relisted}"
    );
    let again = tmp.path.join("pc-b").join("Again");
    let second = app(
        "b",
        &[
            "clone",
            "--repo",
            "MyWorld",
            "--dest",
            &again.display().to_string(),
            "--local-server",
            &server_s,
        ],
    );
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("すでにこのPCにあります"));
    assert!(!again.exists());
}

/// `--token-env` to a public plain-http server stops with the reason before
/// anything is read or sent; `--allow-plain-http` must name that server.
#[test]
fn app_plan_refuses_a_public_http_server_without_an_explicit_allowance() {
    let tmp = Temp::new();
    let source = tmp.path.join("avatar-source");
    write_unity(&source);
    let project = tmp.path.join("avatar");
    let copied = run(&[
        "sandbox-copy",
        "--source",
        &source.display().to_string(),
        "--destination",
        &project.display().to_string(),
    ]);
    assert!(copied.status.success());
    let config = tmp.path.join("config.toml");
    let root = tmp.path.join("vcc");
    fs::create_dir_all(&root).unwrap();
    let config_s = config.display().to_string();
    let root_s = root.display().to_string();
    let path_s = project.display().to_string();
    let added = run(&[
        "app", "--config", &config_s, "--root", &root_s, "add", "--path", &path_s,
    ]);
    assert!(added.status.success());
    let plan = |extra: &[&str]| {
        let mut args = vec![
            "app",
            "--config",
            &config_s,
            "--root",
            &root_s,
            "plan",
            "--path",
            &path_s,
            "--user",
            "alice",
            "--token-env",
            "VCC_GIT_SYNC_TEST_UNSET_TOKEN_9F",
        ];
        args.extend_from_slice(extra);
        let out = run(&args);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let (ok, err) = plan(&["--server", "http://forgejo.example.test:3000/"]);
    assert!(!ok);
    assert!(err.contains("https://"), "{err}");
    assert!(err.contains("--allow-plain-http"), "{err}");
    // Refused before the token is looked up (the variable is not set).
    assert!(!err.contains("is not set"), "{err}");

    let (ok, err) = plan(&[
        "--server",
        "http://forgejo.example.test:3000/",
        "--allow-plain-http",
        "http://other.example.test:3000/",
    ]);
    assert!(!ok);
    assert!(err.contains("違います"), "{err}");

    // Allowed: now it gets as far as the token, which is not set.
    let (ok, err) = plan(&[
        "--server",
        "http://forgejo.example.test:3000/",
        "--allow-plain-http",
        "http://forgejo.example.test:3000",
    ]);
    assert!(!ok);
    assert!(err.contains("is not set"), "{err}");
    assert!(err.contains("暗号化されていません"), "{err}");

    // A LAN server needs no flag.
    let (ok, err) = plan(&["--server", "http://192.168.1.20:3000/"]);
    assert!(!ok);
    assert!(err.contains("is not set"), "{err}");
}

/// `app connect` reads the connection string from stdin or an environment
/// variable (never an argument), registers it through the app's token path
/// into the credential helper, and `app connection-string` makes the same
/// string again. The helper is a file in the test folder (no OS store), and
/// the server address is a closed local port, so nothing is contacted.
#[test]
fn app_connect_reads_the_string_from_stdin_or_env_and_connection_string_makes_it_again() {
    use std::io::Write;
    use std::process::Stdio;
    use vcc_git_sync::connection::ConnectionString;

    let tmp = Temp::new();
    let config = tmp.path.join("cfg").join("config.toml");
    let root = tmp.path.join("vcc");
    fs::create_dir_all(&root).unwrap();
    let vault = tmp
        .path
        .join("vault.txt")
        .display()
        .to_string()
        .replace('\\', "/");
    let gitconfig = tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        format!(
            "[credential]\n\thelper = \"!f() {{ case $1 in store) cat > '{vault}' ;; get) cat >/dev/null; test -f '{vault}' && cat '{vault}' ;; erase) cat >/dev/null; rm -f '{vault}' ;; esac; }}; f\"\n"
        ),
    )
    .unwrap();
    // A local port with nothing listening: the check reports "unreachable",
    // which still stores the token (only a token the server rejects is not).
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/");
    let token = "tok-cli-SECRET-4567";
    let text = ConnectionString::new(&url, "alice", token).encode();

    let config_s = config.display().to_string();
    let root_s = root.display().to_string();
    let app = |args: &[&str], stdin: Option<&str>, env: &[(&str, &str)]| {
        let mut cmd = Command::new(bin());
        cmd.args(["app", "--config", &config_s, "--root", &root_s])
            .args(args)
            .env("VCC_GIT_SYNC_CONFIG", &config_s)
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().expect("vcc-git-sync binary");
        let mut input = child.stdin.take().unwrap();
        if let Some(stdin) = stdin {
            input.write_all(stdin.as_bytes()).unwrap();
        }
        drop(input);
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // Not accepted as an argument.
    let (ok, _, err) = app(&["connect", &text], None, &[]);
    assert!(!ok);
    assert!(!err.contains(token), "{err}");
    // Empty stdin, an unset variable, a broken string: clear refusals.
    let (ok, _, err) = app(&["connect"], Some(""), &[]);
    assert!(!ok);
    assert!(err.contains("--from-env"), "{err}");
    let (ok, _, err) = app(
        &["connect", "--from-env", "VCC_GIT_SYNC_TEST_UNSET_CONN_7Q"],
        None,
        &[],
    );
    assert!(!ok);
    assert!(err.contains("設定されていません"), "{err}");
    let (ok, out, err) = app(&["connect"], Some(&format!("{text}x!")), &[]);
    assert!(!ok);
    assert!(err.contains("壊れています"), "{err}");
    assert!(!err.contains(token) && !out.contains(token), "{err}");
    assert!(!fs::metadata(&vault).is_ok_and(|m| m.len() > 0));

    // From stdin, pasted with line breaks.
    let (ok, out, err) = app(&["connect"], Some(&format!("\r\n{text}\r\n")), &[]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains(&url), "{out}");
    assert!(out.contains("登録済み"), "{out}");
    assert!(out.contains("サーバーに届く: いいえ"), "{out}");
    assert!(!out.contains(token) && !err.contains(token), "{out}\n{err}");
    assert!(fs::read_to_string(&vault).unwrap().contains(token));
    let settings = fs::read_to_string(config.with_file_name("settings.json")).unwrap();
    assert!(settings.contains(&url), "{settings}");
    assert!(!settings.contains(token), "{settings}");

    // From an environment variable, with --json.
    let (ok, out, err) = app(
        &["connect", "--from-env", "VCC_GIT_SYNC_TEST_CONN", "--json"],
        None,
        &[("VCC_GIT_SYNC_TEST_CONN", &text)],
    );
    assert!(ok, "{out}\n{err}");
    let state: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(state["server_url"], url.as_str());
    assert_eq!(state["registered"], true);
    assert_eq!(state["check"]["reachable"], false);
    assert!(!out.contains(token));

    // `--allow-plain-http` must name the server in the string.
    let (ok, _, err) = app(
        &[
            "connect",
            "--allow-plain-http",
            "http://other.example.test:3000/",
        ],
        Some(&text),
        &[],
    );
    assert!(!ok);
    assert!(err.contains("違います"), "{err}");

    // The string made again: same values, with the warning on stderr.
    let (ok, out, err) = app(&["connection-string"], None, &[]);
    assert!(ok, "{out}\n{err}");
    assert!(err.contains("秘密"), "{err}");
    let again = ConnectionString::parse(out.trim()).unwrap();
    assert_eq!(again.url(), url);
    assert_eq!(again.username(), "alice");
    assert_eq!(again.token(), token);
    let (ok, out, _) = app(
        &["connection-string", "--server", &url, "--json"],
        None,
        &[],
    );
    assert!(ok);
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    let made = value["connection_string"].as_str().unwrap();
    assert_eq!(ConnectionString::parse(made).unwrap(), again);
}

/// `app pair` takes the server address as an argument and the passphrase
/// only from stdin or an environment variable. A public plain-http server
/// is refused before the passphrase is read, an unreachable server is named
/// without repeating the passphrase, and nothing is stored. The server is a
/// closed local port, so nothing is contacted.
#[test]
fn app_pair_reads_the_passphrase_from_stdin_or_env_and_stores_nothing_on_failure() {
    use std::io::Write;
    use std::process::Stdio;

    let tmp = Temp::new();
    let config = tmp.path.join("cfg").join("config.toml");
    let root = tmp.path.join("vcc");
    fs::create_dir_all(&root).unwrap();
    let vault = tmp
        .path
        .join("vault.txt")
        .display()
        .to_string()
        .replace('\\', "/");
    let gitconfig = tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        format!(
            "[credential]\n\thelper = \"!f() {{ case $1 in store) cat > '{vault}' ;; get) cat >/dev/null; test -f '{vault}' && cat '{vault}' ;; erase) cat >/dev/null; rm -f '{vault}' ;; esac; }}; f\"\n"
        ),
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/");
    let passphrase = "PQRST-UVWXY";

    let config_s = config.display().to_string();
    let root_s = root.display().to_string();
    let app = |args: &[&str], stdin: Option<&str>, env: &[(&str, &str)]| {
        let mut cmd = Command::new(bin());
        cmd.args(["app", "--config", &config_s, "--root", &root_s])
            .args(args)
            .env("VCC_GIT_SYNC_CONFIG", &config_s)
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().expect("vcc-git-sync binary");
        let mut input = child.stdin.take().unwrap();
        if let Some(stdin) = stdin {
            input.write_all(stdin.as_bytes()).unwrap();
        }
        drop(input);
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let clean = |text: &str| !text.contains("PQRST") && !text.contains("UVWXY");

    // Not accepted as an argument (clap names the stray argument; it was
    // already on the command line, so the shell history has it anyway).
    let (ok, _, err) = app(&["pair", "--server", &url, passphrase], None, &[]);
    assert!(!ok);
    assert!(err.contains("unexpected argument"), "{err}");
    assert!(!fs::metadata(&vault).is_ok_and(|m| m.len() > 0));
    // Empty stdin and an unset variable: clear refusals.
    let (ok, _, err) = app(&["pair", "--server", &url], Some(""), &[]);
    assert!(!ok);
    assert!(err.contains("合言葉がありません"), "{err}");
    let (ok, _, err) = app(
        &[
            "pair",
            "--server",
            &url,
            "--from-env",
            "VCC_GIT_SYNC_TEST_UNSET_PAIR_7Q",
        ],
        None,
        &[],
    );
    assert!(!ok);
    assert!(err.contains("設定されていません"), "{err}");
    // A public plain-http server: refused before the passphrase is read
    // (the variable is not even set).
    let (ok, _, err) = app(
        &[
            "pair",
            "--server",
            "http://forgejo.example.test:3000/",
            "--from-env",
            "VCC_GIT_SYNC_TEST_UNSET_PAIR_7Q",
        ],
        None,
        &[],
    );
    assert!(!ok);
    assert!(err.contains("https://"), "{err}");
    assert!(!err.contains("設定されていません"), "{err}");
    // `--allow-plain-http` must name the same server.
    let (ok, _, err) = app(
        &[
            "pair",
            "--server",
            &url,
            "--allow-plain-http",
            "http://other.example.test:3000/",
        ],
        Some(passphrase),
        &[],
    );
    assert!(!ok);
    assert!(err.contains("違います"), "{err}");
    // An unreachable server, from stdin and from the environment.
    let (ok, out, err) = app(&["pair", "--server", &url], Some(passphrase), &[]);
    assert!(!ok);
    assert!(err.contains("サーバーに届きません"), "{err}");
    assert!(clean(&out) && clean(&err), "{out}\n{err}");
    let (ok, out, err) = app(
        &[
            "pair",
            "--server",
            &url,
            "--from-env",
            "VCC_GIT_SYNC_TEST_PAIR",
            "--json",
        ],
        None,
        &[("VCC_GIT_SYNC_TEST_PAIR", passphrase)],
    );
    assert!(!ok);
    assert!(err.contains("サーバーに届きません"), "{err}");
    assert!(clean(&out) && clean(&err), "{out}\n{err}");
    // Nothing stored anywhere.
    assert!(!fs::metadata(&vault).is_ok_and(|m| m.len() > 0));
    assert!(!config.with_file_name("settings.json").exists());
}
