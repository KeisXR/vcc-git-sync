// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M2 lock and offline tests against a local bare remote.
//!
//! A missing `file://` remote stands in for a network failure. A bare-repo
//! `update` hook stands in for a server that rejects `refs/vcc-git-sync/lock`
//! or cuts the connection while `main` is being sent. Nothing here writes
//! outside the temp directory.

mod common;

use std::fs;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vcc_git_sync::autosync::{AutoSettings, NoticeKind, ProjectSyncer};
use vcc_git_sync::engine::{
    release_pending_on_disk, Engine, EngineOptions, EngineReport, RecoverChoice,
};
use vcc_git_sync::git_ops::{init_repository, LockIdentity, Repo};
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};

const ID_A: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const STALE: i64 = 30 * 60 * 1000;

const HOOK: &str = r#"#!/bin/sh
ref="$1"
newrev="$3"
present() {
  if [ -f "$GIT_DIR/$1" ] || [ -f "./$1" ]; then
    return 0
  fi
  return 1
}
flag_path() {
  if [ -n "$GIT_DIR" ] && [ -f "$GIT_DIR/$1" ]; then
    printf '%s\n' "$GIT_DIR/$1"
    return 0
  elif [ -f "./$1" ]; then
    printf '%s\n' "./$1"
    return 0
  fi
  return 1
}
if [ "$ref" = "refs/heads/main" ] && present fail-main; then
  echo "could not read from remote repository" >&2
  exit 1
fi
if [ "$ref" = "refs/heads/main" ] && present reject-main-policy; then
  echo "server policy rejected" >&2
  exit 1
fi
if [ "$ref" = "refs/vcc-git-sync/lock" ] && present reject-lock; then
  echo "custom ref rejected" >&2
  exit 1
fi
if [ "$ref" = "refs/vcc-git-sync/lock" ]; then
  if f=$(flag_path advance-main-on-lock); then
    target=$(tr -d '\r\n' < "$f")
    rm -f "$f"
    git update-ref refs/heads/main "$target"
  fi
fi
zeros40="0000000000000000000000000000000000000000"
zeros64="0000000000000000000000000000000000000000000000000000000000000000"
if [ "$ref" = "refs/vcc-git-sync/lock" ] && present fail-lock-delete; then
  if [ "$newrev" = "$zeros40" ] || [ "$newrev" = "$zeros64" ]; then
    echo "could not read from remote repository" >&2
    exit 1
  fi
fi
exit 0
"#;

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
        let path = std::env::temp_dir().join(format!(
            "vcc-git-sync-m2-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct World {
    tmp: Temp,
    url: String,
    bare: PathBuf,
    a: PathBuf,
}

impl World {
    fn new() -> Self {
        Self::create(Temp::new())
    }

    /// A world where PC-A has pushed its first commit and released the lock.
    fn pushed() -> Self {
        static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
        let template = TEMPLATE.get_or_init(|| {
            common::build_template("m2", |root| {
                let world = ManuallyDrop::new(Self::create(Temp {
                    path: root.to_path_buf(),
                }));
                let first = world.push_locked(&world.a, "pc-a", ID_A);
                assert_eq!(first.phase, "synced", "{first:?}");
                assert!(remote_lock(&world.url).is_none(), "temporary lock was kept");
            })
        });
        let tmp = Temp::new();
        common::instantiate(template, &tmp.path, "remote.git", &[("pc-a", "source")]);
        let bare = tmp.path.join("remote.git");
        let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
        let a = tmp.path.join("pc-a");
        Self { tmp, url, bare, a }
    }

    fn create(tmp: Temp) -> Self {
        let bare = tmp.path.join("remote.git");
        let status = Command::new("git")
            .args(["init", "--bare", "-b", "main"])
            .arg(&bare)
            .status()
            .unwrap();
        assert!(status.success());
        let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
        let source = tmp.path.join("source");
        write_project(&source);
        let a = tmp.path.join("pc-a");
        sandbox_copy(&source, Some(&a)).unwrap();
        init_repository(&a).unwrap();
        Self { tmp, url, bare, a }
    }

    fn missing_vrc(&self) -> PathBuf {
        self.tmp.path.join("missing-vrc-get")
    }

    fn missing_url(&self) -> String {
        vcc_git_sync::pathsafe::file_url(&self.tmp.path.join("missing.git")).unwrap()
    }

    fn engine(&self, path: &Path, host: &str, id: &str, lock: bool, stale_ms: i64) -> Engine {
        Engine::open(
            path,
            EngineOptions::new(&self.url, id, host)
                .disk_margin_bytes(0)
                .vrc_get(self.missing_vrc().display().to_string())
                .engine_lock(lock)
                .stale_after_ms(stale_ms),
        )
        .unwrap()
    }

    fn push_locked(&self, path: &Path, host: &str, id: &str) -> EngineReport {
        self.engine(path, host, id, true, STALE).push().unwrap()
    }

    fn clone_peer(&self, name: &str) -> PathBuf {
        let dest = self.tmp.path.join(name);
        let output = Command::new("git")
            .current_dir(&self.tmp.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["clone", &self.url, name])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        git(&dest, &["remote", "set-url", "origin", &self.url]);
        mark_existing_sandbox(&dest, &self.bare).unwrap();
        dest
    }
}

fn write_project(dir: &Path) {
    fs::create_dir_all(dir.join("Assets")).unwrap();
    fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
    fs::create_dir_all(dir.join("Packages")).unwrap();
    fs::write(
        dir.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(
        dir.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 2\n",
    )
    .unwrap();
    fs::write(
        dir.join("ProjectSettings")
            .join("VersionControlSettings.asset"),
        "m_Mode: 1\n",
    )
    .unwrap();
    fs::write(dir.join("Assets").join("note.txt"), "note\n").unwrap();
    fs::write(dir.join("Assets").join("note.txt.meta"), "guid: note\n").unwrap();
    fs::write(
        dir.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{}}\n",
    )
    .unwrap();
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .unwrap()
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = git(dir, args);
    assert!(
        output.status.success(),
        "{} {}\n{}",
        dir.display(),
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn rev(dir: &Path, spec: &str) -> String {
    git_ok(dir, &["rev-parse", spec])
}

fn bare_git(bare: &Path, args: &[&str]) -> std::process::Output {
    let mut full = vec!["--git-dir"];
    let bare_text = bare.display().to_string();
    full.push(bare_text.as_str());
    full.extend_from_slice(args);
    Command::new("git").args(&full).output().unwrap()
}

fn bare_ok(bare: &Path, args: &[&str]) -> String {
    let output = bare_git(bare, args);
    assert!(
        output.status.success(),
        "{}\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn bare_count(bare: &Path) -> u32 {
    bare_ok(bare, &["rev-list", "--count", "refs/heads/main"])
        .parse()
        .unwrap_or(0)
}

fn remote_lock(url: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["ls-remote", url, "refs/vcc-git-sync/lock"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.split_whitespace().next().unwrap().to_string())
    }
}

fn lock_owner(bare: &Path) -> String {
    let message = bare_ok(
        bare,
        &["log", "-1", "--format=%B", "refs/vcc-git-sync/lock"],
    );
    let value: serde_json::Value = serde_json::from_str(message.trim()).unwrap();
    value["owner"].as_str().unwrap().to_string()
}

fn bare_has(bare: &Path, spec: &str) -> bool {
    bare_git(bare, &["cat-file", "-e", spec]).status.success()
}

fn has_message(report: &EngineReport, needle: &str) -> bool {
    report
        .messages
        .iter()
        .any(|message| message.contains(needle))
}

fn install_hook(bare: &Path) {
    let hooks = bare.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join("update");
    fs::write(&path, HOOK).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }
    let status = Command::new("git")
        .args(["--git-dir"])
        .arg(bare)
        .args(["config", "core.hooksPath"])
        .arg(&hooks)
        .status()
        .unwrap();
    assert!(status.success());
}

fn identity(owner: &str, host: &str) -> LockIdentity {
    LockIdentity::new(owner, host)
}

#[test]
fn t4_a_cut_before_main_keeps_the_lock_and_retries_once() {
    let world = World::pushed();
    let before = bare_count(&world.bare);
    let local_before = git_ok(&world.a, &["rev-list", "--count", "HEAD"]);

    install_hook(&world.bare);
    fs::write(world.bare.join("fail-main"), "1").unwrap();
    fs::write(world.a.join("offline.txt"), "keep-me\n").unwrap();
    let failed = world.push_locked(&world.a, "pc-a", ID_A);
    assert_eq!(failed.phase, "pending-push", "{failed:?}");
    assert!(failed.committed, "{failed:?}");
    assert!(!failed.pushed, "{failed:?}");
    assert_eq!(fs::read(world.a.join("offline.txt")).unwrap(), b"keep-me\n");
    assert_eq!(bare_count(&world.bare), before);
    let held = remote_lock(&world.url).expect("lock must stay after the cut");
    assert_eq!(lock_owner(&world.bare), ID_A);
    assert_ne!(
        git_ok(&world.a, &["rev-list", "--count", "HEAD"]),
        local_before
    );

    fs::remove_file(world.bare.join("fail-main")).unwrap();
    let retried = world.push_locked(&world.a, "pc-a", ID_A);
    assert!(retried.pushed, "{retried:?}");
    assert_eq!(retried.phase, "synced", "{retried:?}");
    assert_eq!(bare_count(&world.bare), before + 1);
    assert_eq!(
        git_ok(&world.a, &["rev-list", "--count", "HEAD"]),
        (local_before.parse::<u32>().unwrap() + 1).to_string()
    );
    assert!(bare_has(&world.bare, "refs/heads/main:offline.txt"));
    assert!(
        remote_lock(&world.url).is_none(),
        "retry must release {held}"
    );
}

#[test]
fn unreadable_remote_is_unknown_and_does_not_push() {
    let world = World::pushed();
    let before = rev(&world.a, "HEAD");
    let bare_before = bare_ok(&world.bare, &["rev-parse", "refs/heads/main"]);
    fs::write(world.a.join("offline.txt"), "keep-me\n").unwrap();
    let missing = world.missing_url();
    git_ok(&world.a, &["remote", "set-url", "origin", &missing]);
    let engine = Engine::open(
        &world.a,
        EngineOptions::new(&missing, ID_A, "pc-a")
            .disk_margin_bytes(0)
            .vrc_get(world.missing_vrc().display().to_string())
            .engine_lock(true),
    )
    .unwrap();
    let failed = engine.push().unwrap();
    assert_eq!(failed.phase, "pending-push", "{failed:?}");
    assert_eq!(failed.lock_state, "unknown", "{failed:?}");
    assert!(!failed.git_push_attempted, "{failed:?}");
    assert!(
        has_message(&failed, "ロック所有権を確認できない"),
        "{failed:?}"
    );
    assert_eq!(fs::read(world.a.join("offline.txt")).unwrap(), b"keep-me\n");
    assert_ne!(rev(&world.a, "HEAD"), before);
    assert_eq!(
        bare_ok(&world.bare, &["rev-parse", "refs/heads/main"]),
        bare_before
    );
    assert!(remote_lock(&world.url).is_none());

    git_ok(&world.a, &["remote", "set-url", "origin", &world.url]);
    let retried = world.push_locked(&world.a, "pc-a", ID_A);
    assert!(retried.pushed, "{retried:?}");
    assert_eq!(retried.phase, "synced", "{retried:?}");
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn rejected_custom_ref_does_not_push_main() {
    let world = World::pushed();
    let bare_before = bare_ok(&world.bare, &["rev-parse", "refs/heads/main"]);

    install_hook(&world.bare);
    fs::write(world.bare.join("reject-lock"), "1").unwrap();
    fs::write(world.a.join("held-back.txt"), "local\n").unwrap();
    let refused = world.push_locked(&world.a, "pc-a", ID_A);
    assert_eq!(refused.phase, "lock-ref-unsupported", "{refused:?}");
    assert_eq!(refused.lock_state, "unsupported", "{refused:?}");
    assert!(!refused.pushed, "{refused:?}");
    assert!(!refused.git_push_attempted, "{refused:?}");
    assert!(
        has_message(&refused, "独自 ref を push できない"),
        "{refused:?}"
    );
    assert_eq!(fs::read(world.a.join("held-back.txt")).unwrap(), b"local\n");
    assert!(git(&world.a, &["cat-file", "-e", "HEAD:held-back.txt"])
        .status
        .success());
    assert!(!bare_has(&world.bare, "refs/heads/main:held-back.txt"));
    assert_eq!(
        bare_ok(&world.bare, &["rev-parse", "refs/heads/main"]),
        bare_before
    );
    assert!(remote_lock(&world.url).is_none());

    fs::remove_file(world.bare.join("reject-lock")).unwrap();
    let retried = world.push_locked(&world.a, "pc-a", ID_A);
    assert!(retried.pushed, "{retried:?}");
    assert_eq!(retried.phase, "synced", "{retried:?}");
    assert!(bare_has(&world.bare, "refs/heads/main:held-back.txt"));
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn release_failure_stays_pending_until_reconnect() {
    let world = World::pushed();
    install_hook(&world.bare);
    fs::write(world.bare.join("fail-lock-delete"), "1").unwrap();
    fs::write(world.a.join("sent.txt"), "sent\n").unwrap();
    let sent = world.push_locked(&world.a, "pc-a", ID_A);
    assert!(sent.pushed, "{sent:?}");
    assert_eq!(sent.phase, "release-pending", "{sent:?}");
    assert!(sent.release_pending, "{sent:?}");
    assert!(has_message(&sent, "ロックの解放は未完了"), "{sent:?}");
    assert!(bare_has(&world.bare, "refs/heads/main:sent.txt"));
    let held = remote_lock(&world.url).expect("delete did not land");
    assert_eq!(lock_owner(&world.bare), ID_A);

    fs::remove_file(world.bare.join("fail-lock-delete")).unwrap();
    let again = world.push_locked(&world.a, "pc-a", ID_A);
    assert_eq!(again.phase, "synced", "{again:?}");
    assert!(!again.release_pending, "{again:?}");
    assert!(has_message(&again, "ロックを解放しました"), "{again:?}");
    assert!(remote_lock(&world.url).is_none(), "still held {held}");
}

#[test]
fn t6_stale_lock_is_not_stolen_and_the_owner_commits() {
    let world = World::pushed();
    let repo = Repo::open(&world.a).unwrap();
    let held = repo
        .acquire_lock(&world.url, &identity(ID_A, "pc-a"))
        .unwrap();
    let oid = held.oid.clone();
    fs::write(world.a.join("owner-note.txt"), "still-here\n").unwrap();
    let journal = world
        .a
        .join(".git")
        .join("vcc-git-sync")
        .join("journal.json");
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let head = rev(&world.a, "HEAD");
    let origin = rev(&world.a, "refs/remotes/origin/main");
    fs::write(
        &journal,
        format!(
            r#"{{"v":1,"operation":"push","step":"commit","started_at":"2026-11-04T00:00:00Z","head":"{head}","origin_main":"{origin}","remote":"{}","host":"pc-a","install_id":"{ID_A}","unity_interrupted":false,"conflict_branch":null,"detail":""}}"#,
            world.url
        ),
    )
    .unwrap();

    let b = world.clone_peer("pc-b");
    let status = world.engine(&b, "pc-b", ID_B, true, -1).status().unwrap();
    assert_eq!(status.phase, "stale-suspected", "{status:?}");
    assert_eq!(status.lock_state, "stale-suspected", "{status:?}");
    assert!(has_message(&status, "自動では奪取しない"), "{status:?}");
    assert_eq!(remote_lock(&world.url).as_deref(), Some(oid.as_str()));

    fs::write(b.join("from-b.txt"), "nope\n").unwrap();
    let refused = world.engine(&b, "pc-b", ID_B, true, -1).push().unwrap();
    assert_eq!(refused.phase, "stale-suspected", "{refused:?}");
    assert!(!refused.pushed, "{refused:?}");
    assert!(!refused.git_push_attempted, "{refused:?}");
    assert!(has_message(&refused, "自動では奪取しない"), "{refused:?}");
    assert_eq!(remote_lock(&world.url).as_deref(), Some(oid.as_str()));
    assert_eq!(lock_owner(&world.bare), ID_A);
    assert!(!bare_has(&world.bare, "refs/heads/main:from-b.txt"));
    assert!(!bare_has(&world.bare, "refs/heads/main:owner-note.txt"));

    let owner = world
        .engine(&world.a, "pc-a", ID_A, true, STALE)
        .status()
        .unwrap();
    assert!(has_message(&owner, "ジャーナルが残っている"), "{owner:?}");
    assert_eq!(
        fs::read(world.a.join("owner-note.txt")).unwrap(),
        b"still-here\n"
    );
    assert!(!bare_has(&world.bare, "refs/heads/main:owner-note.txt"));

    let restarted = world.push_locked(&world.a, "pc-a", ID_A);
    assert!(restarted.pushed, "{restarted:?}");
    assert_eq!(restarted.phase, "synced", "{restarted:?}");
    assert!(bare_has(&world.bare, "refs/heads/main:owner-note.txt"));
    assert_eq!(
        lock_owner(&world.bare),
        ID_A,
        "owner push must not drop the lock"
    );
    assert!(remote_lock(&world.url).is_some());
}

#[test]
fn t7_steal_is_explicit_and_rejects_a_changed_oid() {
    let world = World::pushed();
    let a = Repo::open(&world.a).unwrap();
    let held = a.acquire_lock(&world.url, &identity(ID_A, "pc-a")).unwrap();
    let observed = held.oid.clone();
    a.heartbeat_lock(&world.url, &identity(ID_A, "pc-a"), &observed)
        .unwrap();
    let b = world.clone_peer("pc-b");
    let b_repo = Repo::open(&b).unwrap();
    let err = b_repo
        .steal_lock(&world.url, &identity(ID_B, "pc-b"), &observed)
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("changed") || text.contains("not the expected") || text.contains("held"),
        "{text}"
    );
    assert_ne!(remote_lock(&world.url).as_deref(), Some(observed.as_str()));
    assert_eq!(lock_owner(&world.bare), ID_A);

    let current = remote_lock(&world.url).unwrap();
    let stolen = world
        .engine(&b, "pc-b", ID_B, true, -1)
        .steal(&current)
        .unwrap();
    assert_eq!(stolen.lock_state, "mine", "{stolen:?}");
    assert!(
        has_message(&stolen, "明示操作でロックを奪取した"),
        "{stolen:?}"
    );
    assert!(!stolen.pushed, "{stolen:?}");
    assert_eq!(lock_owner(&world.bare), ID_B);
    let stolen_oid = remote_lock(&world.url).unwrap();

    fs::write(world.a.join("lost.txt"), "keep-local\n").unwrap();
    let lost = world.push_locked(&world.a, "pc-a", ID_A);
    assert_eq!(lost.phase, "lock-lost", "{lost:?}");
    assert_eq!(lost.lock_state, "lost", "{lost:?}");
    assert!(!lost.pushed, "{lost:?}");
    assert!(!lost.git_push_attempted, "{lost:?}");
    assert!(has_message(&lost, "main は送らない"), "{lost:?}");
    assert_eq!(fs::read(world.a.join("lost.txt")).unwrap(), b"keep-local\n");
    assert!(git(&world.a, &["cat-file", "-e", "HEAD:lost.txt"])
        .status
        .success());
    assert!(!bare_has(&world.bare, "refs/heads/main:lost.txt"));
    assert_eq!(
        remote_lock(&world.url).as_deref(),
        Some(stolen_oid.as_str())
    );
    assert_eq!(lock_owner(&world.bare), ID_B);
}

#[test]
fn t8_without_the_lock_check_a_divergence_is_saved() {
    let world = World::new();
    let first = world
        .engine(&world.a, "pc-a", ID_A, false, STALE)
        .push()
        .unwrap();
    assert_eq!(first.phase, "synced", "{first:?}");
    assert!(remote_lock(&world.url).is_none());
    let b = world.clone_peer("pc-b");
    fs::write(world.a.join("from-a.txt"), "alpha\n").unwrap();
    let sent = world
        .engine(&world.a, "pc-a", ID_A, false, STALE)
        .push()
        .unwrap();
    assert_eq!(sent.phase, "synced", "{sent:?}");
    fs::write(b.join("from-b.txt"), "beta\n").unwrap();
    let saved = world.engine(&b, "pc-b", ID_B, false, STALE).push().unwrap();
    assert_eq!(saved.phase, "paused-conflict", "{saved:?}");
    assert!(!saved.pushed, "{saved:?}");
    let branch = saved.conflict_branch.clone().unwrap();
    assert!(bare_has(&world.bare, "refs/heads/main:from-a.txt"));
    assert!(!bare_has(&world.bare, "refs/heads/main:from-b.txt"));
    assert!(bare_has(
        &world.bare,
        &format!("refs/heads/{branch}:from-b.txt")
    ));
    assert_eq!(fs::read(b.join("from-b.txt")).unwrap(), b"beta\n");
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn t19_offline_release_then_resume_detects_divergence() {
    let world = World::pushed();
    let a = Repo::open(&world.a).unwrap();
    let held = a.acquire_lock(&world.url, &identity(ID_A, "pc-a")).unwrap();
    let old_oid = held.oid.clone();
    fs::write(world.a.join("offline-keep.txt"), "keep\n").unwrap();
    let missing = world.missing_url();
    git_ok(&world.a, &["remote", "set-url", "origin", &missing]);
    let parked = Engine::open(
        &world.a,
        EngineOptions::new(&missing, ID_A, "pc-a")
            .disk_margin_bytes(0)
            .vrc_get(world.missing_vrc().display().to_string())
            .engine_lock(true),
    )
    .unwrap()
    .push()
    .unwrap();
    assert_eq!(parked.phase, "pending-push", "{parked:?}");
    assert!(parked.committed, "{parked:?}");
    assert!(!parked.pushed, "{parked:?}");
    assert_eq!(remote_lock(&world.url).as_deref(), Some(old_oid.as_str()));
    assert!(!bare_has(&world.bare, "refs/heads/main:offline-keep.txt"));

    git_ok(&world.a, &["remote", "set-url", "origin", &world.url]);
    a.release_lock(&world.url, &identity(ID_A, "pc-a"), &old_oid)
        .unwrap();
    assert!(remote_lock(&world.url).is_none());
    assert_eq!(
        fs::read(world.a.join("offline-keep.txt")).unwrap(),
        b"keep\n"
    );
    assert!(!bare_has(&world.bare, "refs/heads/main:offline-keep.txt"));

    let b = world.clone_peer("pc-b");
    let b_repo = Repo::open(&b).unwrap();
    b_repo
        .acquire_lock(&world.url, &identity(ID_B, "pc-b"))
        .unwrap();
    fs::write(b.join("from-b.txt"), "beta\n").unwrap();
    let sent = world.push_locked(&b, "pc-b", ID_B);
    assert!(sent.pushed, "{sent:?}");
    assert_eq!(sent.phase, "synced", "{sent:?}");
    let b_oid = remote_lock(&world.url).expect("B keeps the lock it acquired");
    assert_eq!(lock_owner(&world.bare), ID_B);
    assert!(bare_has(&world.bare, "refs/heads/main:from-b.txt"));

    let resumed = world
        .engine(&world.a, "pc-a", ID_A, true, STALE)
        .resume()
        .unwrap();
    assert_eq!(resumed.operation, "resume", "{resumed:?}");
    assert_eq!(resumed.phase, "paused-conflict", "{resumed:?}");
    let branch = resumed.conflict_branch.clone().unwrap();
    assert!(resumed.conflict_pushed, "{resumed:?}");
    assert!(bare_has(
        &world.bare,
        &format!("refs/heads/{branch}:offline-keep.txt")
    ));
    assert!(!bare_has(&world.bare, "refs/heads/main:offline-keep.txt"));
    assert!(bare_has(&world.bare, "refs/heads/main:from-b.txt"));
    assert_eq!(
        fs::read(world.a.join("offline-keep.txt")).unwrap(),
        b"keep\n"
    );

    let err = a
        .release_lock(&world.url, &identity(ID_A, "pc-a"), &old_oid)
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("not the expected") || text.contains("refusing to delete"),
        "{text}"
    );
    assert_eq!(remote_lock(&world.url).as_deref(), Some(b_oid.as_str()));
    assert_eq!(lock_owner(&world.bare), ID_B);
}

#[test]
fn resume_rereads_the_live_lock_and_shows_unpushed_commits() {
    let world = World::pushed();

    let repo = Repo::open(&world.a).unwrap();
    let held = repo
        .acquire_lock(&world.url, &identity(ID_A, "pc-a"))
        .unwrap();
    let live = held.oid.clone();
    poison_lock_state(
        &world.a,
        "other",
        "0123456789abcdef0123456789abcdef01234567",
    );
    fs::write(world.a.join("unsent.txt"), b"local\n").unwrap();
    fs::write(
        world.a.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{\"com.example.missing\":{\"version\":\"1.0.0\"}}}\n",
    )
    .unwrap();

    let resumed = world
        .engine(&world.a, "pc-a", ID_A, true, STALE)
        .resume()
        .unwrap();
    assert_eq!(resumed.operation, "resume", "{resumed:?}");
    assert_eq!(resumed.phase, "resolve-failed", "{resumed:?}");
    assert_eq!(resumed.lock_state, "mine", "{resumed:?}");
    assert_eq!(resumed.lock_oid, live, "{resumed:?}");
    assert!(resumed.unpushed >= 1, "{resumed:?}");
    assert!(has_message(&resumed, "未送信の commit が"), "{resumed:?}");
    assert!(!resumed.pushed, "{resumed:?}");
    assert!(!resumed.git_push_attempted, "{resumed:?}");
    assert!(!bare_has(&world.bare, "refs/heads/main:unsent.txt"));
    assert!(git(&world.a, &["cat-file", "-e", "HEAD:unsent.txt"])
        .status
        .success());

    repo.release_lock(&world.url, &identity(ID_A, "pc-a"), &live)
        .unwrap();
    assert!(remote_lock(&world.url).is_none());
    poison_lock_state(
        &world.a,
        "other",
        "0123456789abcdef0123456789abcdef01234567",
    );
    let again = world
        .engine(&world.a, "pc-a", ID_A, true, STALE)
        .resume()
        .unwrap();
    assert_eq!(again.phase, "resolve-failed", "{again:?}");
    assert_eq!(again.lock_state, "free", "{again:?}");
    assert!(again.lock_oid.is_empty(), "{again:?}");
    assert!(again.unpushed >= 1, "{again:?}");
    assert!(!again.pushed, "{again:?}");
    assert!(!bare_has(&world.bare, "refs/heads/main:unsent.txt"));
}

#[test]
fn no_engine_lock_refuses_a_foreign_lock_and_forgets_it_after_release() {
    let world = World::new();
    let first = world
        .engine(&world.a, "pc-a", ID_A, false, STALE)
        .push()
        .unwrap();
    assert_eq!(first.phase, "synced", "{first:?}");
    assert_eq!(first.unpushed, 0, "{first:?}");
    assert!(remote_lock(&world.url).is_none());
    let b = world.clone_peer("pc-b");
    world.engine(&b, "pc-b", ID_B, false, STALE).pull().unwrap();

    let held = Repo::open(&world.a)
        .unwrap()
        .acquire_lock(&world.url, &identity(ID_A, "pc-a"))
        .unwrap();
    fs::write(b.join("while-locked.txt"), "nope\n").unwrap();
    let refused = world.engine(&b, "pc-b", ID_B, false, STALE).push().unwrap();
    assert_eq!(refused.phase, "locked", "{refused:?}");
    assert_eq!(refused.lock_state, "other", "{refused:?}");
    assert!(!refused.pushed, "{refused:?}");
    assert!(!refused.git_push_attempted, "{refused:?}");
    assert!(has_message(&refused, "--allow-locked-push"), "{refused:?}");
    assert!(git(&b, &["cat-file", "-e", "HEAD:while-locked.txt"])
        .status
        .success());
    assert!(!bare_has(&world.bare, "refs/heads/main:while-locked.txt"));
    assert_eq!(remote_lock(&world.url).as_deref(), Some(held.oid.as_str()));

    fs::write(b.join("forced.txt"), "yes\n").unwrap();
    let bypassed = Engine::open(
        &b,
        EngineOptions::new(&world.url, ID_B, "pc-b")
            .disk_margin_bytes(0)
            .vrc_get(world.missing_vrc().display().to_string())
            .engine_lock(false)
            .allow_locked_push(true)
            .stale_after_ms(STALE),
    )
    .unwrap()
    .push()
    .unwrap();
    assert_eq!(bypassed.phase, "synced", "{bypassed:?}");
    assert!(bypassed.pushed, "{bypassed:?}");
    assert_eq!(bypassed.unpushed, 0, "{bypassed:?}");
    assert!(has_message(&bypassed, "警告"), "{bypassed:?}");
    assert!(bare_has(&world.bare, "refs/heads/main:forced.txt"));
    assert!(bare_has(&world.bare, "refs/heads/main:while-locked.txt"));
    assert_eq!(remote_lock(&world.url).as_deref(), Some(held.oid.as_str()));
    assert_eq!(lock_owner(&world.bare), ID_A);

    fs::write(b.join("still-locked.txt"), "x\n").unwrap();
    let still = Engine::open(
        &b,
        EngineOptions::new(&world.url, ID_B, "pc-b")
            .disk_margin_bytes(0)
            .vrc_get(world.missing_vrc().display().to_string())
            .engine_lock(true)
            .allow_locked_push(true)
            .stale_after_ms(STALE),
    )
    .unwrap()
    .push()
    .unwrap();
    assert_eq!(still.phase, "locked", "{still:?}");
    assert!(!still.pushed, "{still:?}");
    assert!(!still.git_push_attempted, "{still:?}");
    assert!(!bare_has(&world.bare, "refs/heads/main:still-locked.txt"));
    assert_eq!(lock_owner(&world.bare), ID_A);

    Repo::open(&world.a)
        .unwrap()
        .release_lock(&world.url, &identity(ID_A, "pc-a"), &held.oid)
        .unwrap();
    assert!(remote_lock(&world.url).is_none());
    poison_lock_state(&b, "other", &held.oid);
    fs::write(b.join("after-release.txt"), "now\n").unwrap();
    let sent = world.engine(&b, "pc-b", ID_B, false, STALE).push().unwrap();
    assert_eq!(sent.phase, "synced", "{sent:?}");
    assert_eq!(sent.lock_state, "free", "{sent:?}");
    assert!(sent.lock_oid.is_empty(), "{sent:?}");
    assert_eq!(sent.unpushed, 0, "{sent:?}");
    assert!(bare_has(&world.bare, "refs/heads/main:after-release.txt"));
    assert!(bare_has(&world.bare, "refs/heads/main:still-locked.txt"));
    assert!(remote_lock(&world.url).is_none());

    poison_lock_state(&b, "other", &held.oid);
    let idle = world.engine(&b, "pc-b", ID_B, true, STALE).push().unwrap();
    assert_eq!(idle.phase, "synced", "{idle:?}");
    assert_eq!(idle.lock_state, "free", "{idle:?}");
    assert!(idle.lock_oid.is_empty(), "{idle:?}");
    assert_eq!(idle.unpushed, 0, "{idle:?}");
    assert!(remote_lock(&world.url).is_none());
}

fn poison_lock_state(repo: &Path, state: &str, oid: &str) {
    let path = repo.join(".git").join("vcc-git-sync").join("state.json");
    let text = fs::read_to_string(&path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["lock_state"] = serde_json::Value::String(state.to_string());
    value["lock_oid"] = serde_json::Value::String(oid.to_string());
    fs::write(path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
}

fn read_state_json(repo: &Path) -> serde_json::Value {
    let path = repo.join(".git").join("vcc-git-sync").join("state.json");
    let text = fs::read_to_string(&path).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// When `flag` exists, the next push of `main` from any PC finds the
/// server's `main` moved to the commit named in `flag`, as if another PC
/// pushed in between (the push is refused with "incorrect old value").
/// A server-side hook: hooks in a project's own `.git` never run, because
/// every engine git call points `core.hooksPath` at nothing.
fn install_pre_push_advance(_clone: &Path, bare: &Path, flag: &Path) {
    let hooks_out = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["config", "--get", "core.hooksPath"])
        .output()
        .unwrap();
    let configured = String::from_utf8_lossy(&hooks_out.stdout)
        .trim()
        .to_string();
    let hooks = if configured.is_empty() {
        bare.join("hooks")
    } else {
        PathBuf::from(configured)
    };
    fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join("pre-receive");
    let flag_s = flag.display().to_string().replace('\\', "/");
    let script = format!(
        "#!/bin/sh\n\
         flag=\"{flag_s}\"\n\
         main=no\n\
         while read _old _new ref; do\n\
           [ \"$ref\" = refs/heads/main ] && main=yes\n\
         done\n\
         if [ \"$main\" = yes ] && [ -f \"$flag\" ]; then\n\
           target=$(tr -d '\\r\\n' < \"$flag\")\n\
           rm -f \"$flag\"\n\
           unset GIT_QUARANTINE_PATH\n\
           git update-ref refs/heads/main \"$target\"\n\
         fi\n\
         exit 0\n"
    );
    fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn fake_guid(name: &str) -> String {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for byte in name.bytes() {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    format!("{hash:032x}")
}

fn stage_peer_commit(dir: &Path, file: &str, body: &str) -> String {
    if file == "Assets/note.txt" {
        fs::write(dir.join(file), body).unwrap();
    } else {
        fs::write(dir.join("Assets").join(file), body).unwrap();
        fs::write(
            dir.join("Assets").join(format!("{file}.meta")),
            format!("guid: {}\n", fake_guid(file)),
        )
        .unwrap();
    }
    git_ok(dir, &["add", "-A"]);
    git_ok(
        dir,
        &[
            "-c",
            "user.name=pc-a",
            "-c",
            "user.email=pc-a@example.test",
            "commit",
            "-m",
            "auto: pc-a 20261205T000000Z (+1/-0 files)",
        ],
    );
    git_ok(dir, &["push", "origin", "main:refs/heads/peer-pending"]);
    rev(dir, "HEAD")
}

fn syncer_for(world: &World, path: &Path, host: &str, id: &str, now: Instant) -> ProjectSyncer {
    let options = EngineOptions::new(&world.url, id, host)
        .disk_margin_bytes(0)
        .vrc_get(world.missing_vrc().display().to_string())
        .engine_lock(true)
        .stale_after_ms(STALE);
    let settings = AutoSettings {
        debounce_seconds: 10,
        pull_interval_seconds: 60,
        retry_seconds: 30,
        ..AutoSettings::default()
    };
    ProjectSyncer::new(path, options, settings, now).unwrap()
}

fn at(base: Instant, secs: u64) -> Instant {
    base + Duration::from_secs(secs)
}

#[test]
fn push_race_between_fetch_and_lock_conflict_releases_temporary_lock() {
    let world = World::pushed();
    let b = world.clone_peer("pc-b");
    install_hook(&world.bare);

    let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
    fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();

    fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
    let report = world.push_locked(&b, "pc-b", ID_B);
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert!(!report.git_push_attempted, "{report:?}");
    assert!(report.conflict_pushed, "{report:?}");
    assert_eq!(report.lock_state, "free", "{report:?}");
    assert!(remote_lock(&world.url).is_none(), "temporary lock leaked");
    let joined = report.messages.join("\n").to_ascii_lowercase();
    assert!(!joined.contains("fetch first"), "{report:?}");
    assert!(!joined.contains("non-fast-forward"), "{report:?}");
    assert!(!joined.contains("failed to push"), "{report:?}");
}

#[test]
fn push_race_between_fetch_and_lock_disjoint_auto_merges_and_releases_lock() {
    let world = World::pushed();
    let b = world.clone_peer("pc-b");
    install_hook(&world.bare);

    let peer_oid = stage_peer_commit(&world.a, "from-a.txt", "alpha\n");
    fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();

    fs::write(b.join("Assets").join("from-b.txt"), "beta\n").unwrap();
    fs::write(
        b.join("Assets").join("from-b.txt.meta"),
        format!("guid: {}\n", fake_guid("from-b.txt")),
    )
    .unwrap();
    let report = world.push_locked(&b, "pc-b", ID_B);
    assert_eq!(report.phase, "synced", "{report:?}");
    assert!(report.auto_merged, "{report:?}");
    assert!(report.pushed, "{report:?}");
    assert!(bare_has(&world.bare, "refs/heads/main:Assets/from-a.txt"));
    assert!(bare_has(&world.bare, "refs/heads/main:Assets/from-b.txt"));
    assert!(remote_lock(&world.url).is_none(), "temporary lock leaked");
}

#[test]
fn push_race_between_fetch_and_lock_conflict_records_release_pending_when_offline() {
    let world = World::pushed();
    let b = world.clone_peer("pc-b");
    install_hook(&world.bare);

    let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
    fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();
    fs::write(world.bare.join("fail-lock-delete"), "1").unwrap();

    fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
    let report = world.push_locked(&b, "pc-b", ID_B);
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert!(report.release_pending, "{report:?}");
    assert!(!report.release_oid.is_empty(), "{report:?}");
    assert!(report.lock_temporary, "{report:?}");
    assert!(release_pending_on_disk(&b));

    let state = read_state_json(&b);
    assert_eq!(state["release_pending"], true, "{state}");
    assert_eq!(state["lock_temporary"], true, "{state}");
    assert_eq!(state["release_oid"], report.release_oid.as_str(), "{state}");
    assert_eq!(
        remote_lock(&world.url).as_deref(),
        Some(report.release_oid.as_str())
    );

    fs::remove_file(world.bare.join("fail-lock-delete")).unwrap();
    let retried = world
        .engine(&b, "pc-b", ID_B, true, STALE)
        .retry_off_release()
        .unwrap();
    assert_eq!(retried.lock_state, "free", "{retried:?}");
    assert!(remote_lock(&world.url).is_none());
    assert!(!release_pending_on_disk(&b));
}

#[test]
fn a_release_left_pending_by_a_conflict_is_retried_while_the_syncer_stays_paused() {
    let world = World::pushed();
    let b_dir = world.clone_peer("pc-b");
    install_hook(&world.bare);
    let t0 = Instant::now();
    let mut b = syncer_for(&world, &b_dir, "pc-b", ID_B, t0);
    let init = b.tick(at(t0, 11));
    assert_eq!(init.ran, vec!["push"], "{init:?}");

    let peer_oid = stage_peer_commit(
        &world.a,
        "Assets/note.txt",
        "from pc-a
",
    );
    fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();
    fs::write(world.bare.join("fail-lock-delete"), "1").unwrap();

    fs::write(
        b_dir.join("Assets").join("note.txt"),
        "from pc-b, longer
",
    )
    .unwrap();
    b.mark_dirty(at(t0, 20));
    let hit = b.tick(at(t0, 31));
    assert_eq!(b.status().state, "paused-conflict", "{hit:?}");
    assert!(release_pending_on_disk(&b_dir));
    assert!(remote_lock(&world.url).is_some());

    // The server accepts the delete again; the paused syncer retries it.
    fs::remove_file(world.bare.join("fail-lock-delete")).unwrap();
    let later = b.tick(at(t0, 31 + 3600));
    assert!(later.notices.is_empty(), "{later:?}");
    assert_eq!(b.status().state, "paused-conflict", "{:?}", b.status());
    assert!(
        remote_lock(&world.url).is_none(),
        "pending release not retried"
    );
    assert!(!release_pending_on_disk(&b_dir));
}

#[test]
fn push_race_at_git_push_returns_behind_and_releases_temporary_lock() {
    let world = World::pushed();
    let b = world.clone_peer("pc-b");
    let flag = world.bare.join("advance-main-on-push");

    let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
    fs::write(&flag, &peer_oid).unwrap();
    install_pre_push_advance(&b, &world.bare, &flag);

    fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
    let report = world.push_locked(&b, "pc-b", ID_B);
    assert_eq!(report.phase, "behind", "{report:?}");
    assert!(!report.pushed, "{report:?}");
    assert_eq!(report.lock_state, "free", "{report:?}");
    assert!(remote_lock(&world.url).is_none(), "temporary lock leaked");
    let joined = report.messages.join("\n").to_ascii_lowercase();
    assert!(!joined.contains("rejected"), "{report:?}");
    assert!(!joined.contains("cannot lock ref"), "{report:?}");
    assert!(!joined.contains("fetch first"), "{report:?}");
    assert!(!joined.contains("incorrect old value"), "{report:?}");

    let pulled = world.engine(&b, "pc-b", ID_B, true, STALE).pull().unwrap();
    assert_eq!(pulled.phase, "paused-conflict", "{pulled:?}");
    assert!(pulled.conflict_pushed, "{pulled:?}");
    assert!(remote_lock(&world.url).is_none());

    // Non-NFF push rejection keeps the existing Err behavior unchanged.
    let policy_world = World::pushed();
    let pb = policy_world.clone_peer("pc-b");
    install_hook(&policy_world.bare);
    fs::write(policy_world.bare.join("reject-main-policy"), "1").unwrap();
    fs::write(pb.join("Assets").join("note.txt"), "policy reject\n").unwrap();
    let err = policy_world.engine(&pb, "pc-b", ID_B, true, STALE).push();
    assert!(err.is_err(), "{err:?}");
}

#[test]
fn push_race_via_autosync_handles_conflict_and_auto_merge_without_error_notice() {
    // Subcase A: update hook race with conflicting edit -> Conflict notice, no Error, lock freed.
    {
        let world = World::pushed();
        let b_dir = world.clone_peer("pc-b");
        install_hook(&world.bare);
        let t0 = Instant::now();
        let mut b = syncer_for(&world, &b_dir, "pc-b", ID_B, t0);
        let init = b.tick(at(t0, 11));
        assert_eq!(init.ran, vec!["push"], "{init:?}");
        assert_eq!(b.status().phase, "synced", "{:?}", b.status());

        let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
        fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();

        fs::write(b_dir.join("Assets").join("note.txt"), "from pc-b, longer\n").unwrap();
        b.mark_dirty(at(t0, 20));
        let hit = b.tick(at(t0, 31));
        let kinds: Vec<NoticeKind> = hit.notices.iter().map(|n| n.kind).collect();
        assert_eq!(kinds, vec![NoticeKind::Conflict], "{hit:?}");
        assert_eq!(b.status().state, "paused-conflict", "{:?}", b.status());
        let msg = hit.notices[0].message.to_ascii_lowercase();
        assert!(!msg.contains("fetch first"), "{hit:?}");
        assert!(!msg.contains("non-fast-forward"), "{hit:?}");
        assert!(remote_lock(&world.url).is_none(), "temporary lock leaked");

        let again = b.tick(at(t0, 120));
        assert!(again.notices.is_empty(), "{again:?}");
        assert!(remote_lock(&world.url).is_none(), "lock must stay free");
    }

    // Subcase B: pre-push race with conflicting edit -> push then pull -> Conflict notice, no Error.
    {
        let world = World::pushed();
        let b_dir = world.clone_peer("pc-b");
        let t0 = Instant::now();
        let mut b = syncer_for(&world, &b_dir, "pc-b", ID_B, t0);
        let init = b.tick(at(t0, 11));
        assert_eq!(init.ran, vec!["push"], "{init:?}");
        assert_eq!(b.status().phase, "synced", "{:?}", b.status());

        let flag = world.bare.join("advance-main-on-push");
        let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
        fs::write(&flag, &peer_oid).unwrap();
        install_pre_push_advance(&b_dir, &world.bare, &flag);

        fs::write(b_dir.join("Assets").join("note.txt"), "from pc-b, longer\n").unwrap();
        b.mark_dirty(at(t0, 20));
        let hit = b.tick(at(t0, 31));
        assert_eq!(hit.ran, vec!["push", "pull"], "{hit:?}");
        let kinds: Vec<NoticeKind> = hit.notices.iter().map(|n| n.kind).collect();
        assert_eq!(kinds, vec![NoticeKind::Conflict], "{hit:?}");
        assert_eq!(b.status().state, "paused-conflict", "{:?}", b.status());
        let msg = hit.notices[0].message.to_ascii_lowercase();
        assert!(!msg.contains("rejected"), "{hit:?}");
        assert!(!msg.contains("cannot lock ref"), "{hit:?}");
        assert!(!msg.contains("fetch first"), "{hit:?}");
        assert!(remote_lock(&world.url).is_none(), "temporary lock leaked");
    }

    // Subcase C: pre-push race with disjoint edits -> quiet auto-merge, no Error notice, lock freed.
    {
        let world = World::pushed();
        let b_dir = world.clone_peer("pc-b");
        let t0 = Instant::now();
        let mut b = syncer_for(&world, &b_dir, "pc-b", ID_B, t0);
        let init = b.tick(at(t0, 11));
        assert_eq!(init.ran, vec!["push"], "{init:?}");
        assert_eq!(b.status().phase, "synced", "{:?}", b.status());

        let flag = world.bare.join("advance-main-on-push");
        let peer_oid = stage_peer_commit(&world.a, "from-a.txt", "alpha\n");
        fs::write(&flag, &peer_oid).unwrap();
        install_pre_push_advance(&b_dir, &world.bare, &flag);

        fs::write(b_dir.join("Assets").join("from-b.txt"), "beta\n").unwrap();
        fs::write(
            b_dir.join("Assets").join("from-b.txt.meta"),
            format!("guid: {}\n", fake_guid("from-b.txt")),
        )
        .unwrap();
        b.mark_dirty(at(t0, 20));
        let hit = b.tick(at(t0, 31));
        assert!(hit.notices.is_empty(), "{hit:?}");
        assert_eq!(b.status().state, "idle", "{:?}", b.status());
        assert!(bare_has(&world.bare, "refs/heads/main:Assets/from-a.txt"));
        assert!(bare_has(&world.bare, "refs/heads/main:Assets/from-b.txt"));
        assert!(remote_lock(&world.url).is_none(), "temporary lock leaked");
    }
}

#[test]
fn push_race_keeps_unity_session_lock_and_leaves_session_handoff_for_lock_lost() {
    // 1. Unity session lock (session_lock == true) stays held during post-lock re-fetch conflict race.
    {
        let world = World::pushed();
        let b = world.clone_peer("pc-b");
        install_hook(&world.bare);

        let b_engine = world.engine(&b, "pc-b", ID_B, true, STALE);
        assert_eq!(b_engine.acquire_session_lock().unwrap().state, "mine");

        let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
        fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();

        fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
        let conflict = b_engine.push().unwrap();
        assert_eq!(conflict.phase, "paused-conflict", "{conflict:?}");
        assert!(remote_lock(&world.url).is_some(), "session lock dropped");
        assert_eq!(lock_owner(&world.bare), ID_B);
        assert!(b_engine.session_lock_held());
    }

    // 2. Unity session lock (session_lock == true) stays held during pre-push race.
    {
        let world = World::pushed();
        let b = world.clone_peer("pc-b");
        let b_engine = world.engine(&b, "pc-b", ID_B, true, STALE);
        assert_eq!(b_engine.acquire_session_lock().unwrap().state, "mine");

        let flag = world.bare.join("advance-main-on-push");
        let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
        fs::write(&flag, &peer_oid).unwrap();
        install_pre_push_advance(&b, &world.bare, &flag);

        fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
        let behind = b_engine.push().unwrap();
        assert_eq!(behind.phase, "behind", "{behind:?}");
        assert!(remote_lock(&world.url).is_some(), "session lock dropped");
        assert_eq!(lock_owner(&world.bare), ID_B);
        assert!(b_engine.session_lock_held());
    }

    // 3. Unity opens right before release (unity_probe("lock-release")) -> lock is NOT released.
    {
        let world = World::pushed();
        let b = world.clone_peer("pc-b");
        install_hook(&world.bare);

        let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
        fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();

        fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
        let b_engine = Engine::open(
            &b,
            EngineOptions::new(&world.url, ID_B, "pc-b")
                .disk_margin_bytes(0)
                .vrc_get(world.missing_vrc().display().to_string())
                .engine_lock(true)
                .stale_after_ms(STALE)
                .unity_probe(Arc::new(|step: &str| step == "lock-release")),
        )
        .unwrap();
        let conflict = b_engine.push().unwrap();
        assert_eq!(conflict.phase, "paused-conflict", "{conflict:?}");
        assert!(
            remote_lock(&world.url).is_some(),
            "lock released while Unity open"
        );
        assert_eq!(lock_owner(&world.bare), ID_B);
    }

    // 4. session_handoff == true is preserved on post-lock re-fetch conflict race, keeping §6.3 lock-lost detection intact.
    {
        let world = World::pushed();
        let b = world.clone_peer("pc-b");
        install_hook(&world.bare);

        let b_engine = world.engine(&b, "pc-b", ID_B, true, STALE);
        assert_eq!(b_engine.acquire_session_lock().unwrap().state, "mine");
        assert!(b_engine.end_session_lock().unwrap());

        let peer_oid = stage_peer_commit(&world.a, "Assets/note.txt", "from pc-a\n");
        fs::write(world.bare.join("advance-main-on-lock"), &peer_oid).unwrap();

        fs::write(b.join("Assets").join("note.txt"), "from pc-b\n").unwrap();
        let conflict = b_engine.push().unwrap();
        assert_eq!(conflict.phase, "paused-conflict", "{conflict:?}");
        let held = remote_lock(&world.url).expect("handoff lock should stay held");
        assert_eq!(lock_owner(&world.bare), ID_B);
        let state = read_state_json(&b);
        assert_eq!(state["session_handoff"], true, "{state}");
        assert_eq!(state["session_lock_lost"], false, "{state}");

        let eager_a = world.engine(&world.a, "pc-a", ID_A, true, -1);
        assert_eq!(eager_a.takeover_stale_lock(&held).unwrap().state, "mine");

        let recovered = b_engine
            .recover_with(
                RecoverChoice::PerFile,
                true,
                Some(r#"{"choices":[{"path":"Assets/note.txt","take":"local"}]}"#),
            )
            .unwrap();
        assert_eq!(recovered.phase, "lock-lost", "{recovered:?}");
        assert!(b_engine.session_lock_lost());
    }

    // 5. session_handoff == true is preserved on pre-push race, keeping §6.3 lock-lost detection intact.
    {
        let world = World::pushed();
        let b = world.clone_peer("pc-b");
        let b_engine = world.engine(&b, "pc-b", ID_B, true, STALE);
        assert_eq!(b_engine.acquire_session_lock().unwrap().state, "mine");
        assert!(b_engine.end_session_lock().unwrap());

        let flag = world.bare.join("advance-main-on-push");
        let peer_oid = stage_peer_commit(&world.a, "from-a.txt", "alpha\n");
        fs::write(&flag, &peer_oid).unwrap();
        install_pre_push_advance(&b, &world.bare, &flag);

        fs::write(b.join("Assets").join("from-b.txt"), "beta\n").unwrap();
        fs::write(
            b.join("Assets").join("from-b.txt.meta"),
            format!("guid: {}\n", fake_guid("from-b.txt")),
        )
        .unwrap();
        let behind = b_engine.push().unwrap();
        assert_eq!(behind.phase, "behind", "{behind:?}");
        let held = remote_lock(&world.url).expect("handoff lock should stay held");
        let state = read_state_json(&b);
        assert_eq!(state["session_handoff"], true, "{state}");

        let eager_a = world.engine(&world.a, "pc-a", ID_A, true, -1);
        assert_eq!(eager_a.takeover_stale_lock(&held).unwrap().state, "mine");

        let _follow = b_engine.push().unwrap();
        assert!(b_engine.session_lock_lost());
    }
}
