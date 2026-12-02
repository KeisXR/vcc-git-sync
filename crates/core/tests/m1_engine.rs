// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M1 engine tests against a local bare remote.
//!
//! Network loss is a remote URL that does not exist. Unity is either
//! `Temp/UnityLockfile` or the engine probe. A failed operation must leave
//! the bytes the user wrote, and the commits that already existed, reachable.

mod common;

use std::fs;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, OnceLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use vcc_git_sync::engine::{
    occupy_engine_lock, record_standalone_resolve, ConflictPath, Engine, EngineOptions,
    EngineReport, RecoverChoice, UnityProbe,
};
use vcc_git_sync::git_ops::{init_repository, Repo};
use vcc_git_sync::packages::{observe_resolve_with, ResolveObservation};
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};
use vcc_git_sync::Error;

const ID_A: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const PNG: &[u8] = b"png-bytes-for-lfs-round-trip-001";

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
            "vcc-git-sync-m1-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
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

    /// A world where PC-A has pushed its first commit.
    fn pushed() -> Self {
        let tmp = Temp::new();
        common::instantiate(
            pushed_template(),
            tmp.path(),
            "remote.git",
            &[("pc-a", "source")],
        );
        let bare = tmp.path().join("remote.git");
        let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
        let a = tmp.path().join("pc-a");
        Self { tmp, url, bare, a }
    }

    fn create(tmp: Temp) -> Self {
        let bare = tmp.path().join("remote.git");
        git_init_bare(&bare);
        let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
        let source = tmp.path().join("source");
        write_project(&source);
        let a = tmp.path().join("pc-a");
        sandbox_copy(&source, Some(&a)).unwrap();
        init_repository(&a).unwrap();
        fs::write(a.join("pic.png"), PNG).unwrap();
        Self { tmp, url, bare, a }
    }

    fn missing_vrc(&self) -> PathBuf {
        self.tmp.path().join("missing-vrc-get")
    }

    fn engine(&self, path: &Path, host: &str, id: &str) -> Engine {
        self.engine_probe(path, host, id, None)
    }

    fn engine_probe(&self, path: &Path, host: &str, id: &str, probe: Option<UnityProbe>) -> Engine {
        let mut options = EngineOptions::new(&self.url, id, host)
            .disk_margin_bytes(0)
            .vrc_get(self.missing_vrc().display().to_string())
            .engine_lock(false);
        if let Some(probe) = probe {
            options = options.unity_probe(probe);
        }
        Engine::open(path, options).unwrap()
    }

    fn push_a(&self) -> EngineReport {
        self.engine(&self.a, "pc-a", ID_A).push().unwrap()
    }
}

/// PC-A after its first push, plus a spare clone of that commit.
fn pushed_template() -> &'static Path {
    static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        common::build_template("m1", |root| {
            let world = ManuallyDrop::new(World::create(Temp {
                path: root.to_path_buf(),
            }));
            let first = world.push_a();
            assert_eq!(first.phase, "synced", "{first:?}");
            clone_peer(&world, common::TEMPLATE_PEER);
        })
    })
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

fn git_init_bare(path: &Path) {
    let status = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .args(args)
        .output()
        .unwrap()
}

fn hash_object(dir: &Path, bytes: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(bytes).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = git(dir, args);
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn rev(dir: &Path, spec: &str) -> String {
    git_ok(dir, &["rev-parse", spec])
}

fn bare_rev(bare: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["--git-dir"])
        .arg(bare)
        .args(["rev-parse", "refs/heads/main"])
        .output()
        .unwrap();
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

fn bare_count(bare: &Path) -> u32 {
    let output = Command::new("git")
        .args(["--git-dir"])
        .arg(bare)
        .args(["rev-list", "--count", "refs/heads/main"])
        .output()
        .unwrap();
    if output.status.success() {
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0)
    } else {
        0
    }
}

fn assert_no_lock(url: &str) {
    let output = Command::new("git")
        .args(["ls-remote", url, "refs/vcc-git-sync/lock"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "M1 must not write the lock ref\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn clone_peer(world: &World, name: &str) -> PathBuf {
    let dest = world.tmp.path().join(name);
    let output = Command::new("git")
        .current_dir(world.tmp.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["clone", &world.url, name])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git_ok(&dest, &["remote", "set-url", "origin", &world.url]);
    mark_existing_sandbox(&dest, &world.bare).unwrap();
    dest
}

/// A peer for a world that has not moved since [`World::pushed`].
fn fresh_peer(world: &World, name: &str) -> PathBuf {
    let peer = common::copy_peer(pushed_template(), world.tmp.path(), "remote.git", name);
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(rev(&peer, "HEAD").as_str()),
        "the remote moved; use clone_peer"
    );
    peer
}

fn messages_contain(report: &EngineReport, needle: &str) -> bool {
    report
        .messages
        .iter()
        .any(|message| message.contains(needle))
        || report.preview.contains(needle)
}

fn write_mkdir_vrc(world: &World, package: &str) -> PathBuf {
    let path = world.tmp.path().join(if cfg!(windows) {
        format!("mkdir-{package}.cmd")
    } else {
        format!("mkdir-{package}.sh")
    });
    if cfg!(windows) {
        fs::write(
            &path,
            format!("@echo off\r\nmkdir \"%~3\\Packages\\{package}\" 2>nul\r\n"),
        )
        .unwrap();
    } else {
        fs::write(
            &path,
            format!("#!/bin/sh\nmkdir -p \"$3/Packages/{package}\"\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
    }
    path
}

fn write_vrc(world: &World) -> PathBuf {
    let path = world.tmp.path().join(if cfg!(windows) {
        "vrc-get.cmd"
    } else {
        "vrc-get.sh"
    });
    if cfg!(windows) {
        // %~dp0 is the script directory. %~dp3 is unreliable when the project
        // path uses the forward slashes Git receives.
        fs::write(
            &path,
            "@echo off\r\nmkdir \"%~3\\Packages\\com.example.needed\" 2>nul\r\necho ran> \"%~dp0resolve-ran.txt\"\r\n",
        )
        .unwrap();
    } else {
        fs::write(
            &path,
            "#!/bin/sh\nmkdir -p \"$3/Packages/com.example.needed\"\nprintf ran > \"$(dirname \"$3\")/resolve-ran.txt\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
    }
    path
}

fn engine_with_vrc(world: &World, path: &Path, vrc: &Path, probe: Option<&str>) -> Engine {
    let mut options = EngineOptions::new(&world.url, ID_B, "pc-b")
        .disk_margin_bytes(0)
        .vrc_get(vrc.display().to_string())
        .engine_lock(false);
    if let Some(step) = probe {
        let step = step.to_string();
        options = options.unity_probe(Arc::new(move |name: &str| name == step));
    }
    Engine::open(path, options).unwrap()
}

#[test]
fn t1_push_then_clone_pull_restores_lfs_and_writes_no_lock() {
    let world = World::new();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert!(pushed.git_push_attempted, "{pushed:?}");
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
    assert!(pushed.synced, "{pushed:?}");
    assert!(messages_contain(&pushed, "vrc-get"), "{pushed:?}");
    assert_eq!(pushed.lfs_state, "complete", "{pushed:?}");
    assert_no_lock(&world.url);
    assert_eq!(bare_rev(&world.bare).as_deref(), pushed.head.as_deref());

    let b = clone_peer(&world, "pc-b");
    assert!(
        fs::read(b.join("pic.png"))
            .unwrap()
            .starts_with(b"version https://git-lfs"),
        "the clone is left as a pointer so the engine must check the bytes out"
    );
    let pulled = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert_eq!(pulled.phase, "synced", "{pulled:?}");
    assert!(pulled.synced, "{pulled:?}");
    assert_eq!(pulled.lfs_state, "complete", "{pulled:?}");
    assert!(pulled.lfs_fetched, "{pulled:?}");
    assert!(pulled.lfs_checked_out, "{pulled:?}");
    assert_eq!(fs::read(b.join("pic.png")).unwrap(), PNG);
    assert_eq!(
        fs::read(b.join("Assets").join("note.txt")).unwrap(),
        b"note\n"
    );

    fs::write(world.a.join("from-a.txt"), "from-a\n").unwrap();
    let again = world.push_a();
    assert!(again.pushed, "{again:?}");
    let pulled = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert_eq!(pulled.phase, "synced", "{pulled:?}");
    assert!(pulled.merged, "{pulled:?}");
    assert_eq!(fs::read(b.join("from-a.txt")).unwrap(), b"from-a\n");
    assert_eq!(rev(&b, "HEAD"), rev(&world.a, "HEAD"));
    assert_no_lock(&world.url);
}

#[test]
fn t2_the_other_direction_keeps_bytes() {
    let world = World::pushed();
    let b = fresh_peer(&world, "pc-b");
    world.engine(&b, "pc-b", ID_B).pull().unwrap();
    fs::write(b.join("from-b.txt"), "from-b\n").unwrap();
    let pushed = world.engine(&b, "pc-b", ID_B).push().unwrap();
    assert!(pushed.pushed, "{pushed:?}");
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
    let pulled = world.engine(&world.a, "pc-a", ID_A).pull().unwrap();
    assert_eq!(pulled.phase, "synced", "{pulled:?}");
    assert_eq!(fs::read(world.a.join("from-b.txt")).unwrap(), b"from-b\n");
    assert_eq!(fs::read(world.a.join("pic.png")).unwrap(), PNG);
    assert_no_lock(&world.url);
}

#[test]
fn t3_conflict_preview_keeps_both_sides_and_both_recoveries_work() {
    let world = World::pushed();
    let b = fresh_peer(&world, "pc-b");
    world.engine(&b, "pc-b", ID_B).pull().unwrap();

    fs::write(world.a.join("side-a.txt"), "alpha\n").unwrap();
    let a_push = world.push_a();
    assert!(a_push.pushed, "{a_push:?}");
    let a_commit = rev(&world.a, "HEAD");

    fs::write(b.join("side-b.txt"), "beta\n").unwrap();
    let conflict = world.engine(&b, "pc-b", ID_B).push().unwrap();
    assert_eq!(conflict.phase, "paused-conflict", "{conflict:?}");
    assert!(!conflict.git_push_attempted, "{conflict:?}");
    assert!(conflict.conflict_pushed, "{conflict:?}");
    let branch = conflict.conflict_branch.clone().unwrap();
    assert!(
        messages_contain(&conflict, "両方の変更は自動では統合されません"),
        "{conflict:?}"
    );
    assert!(
        messages_contain(&conflict, "採用しない側の取り出し先"),
        "{conflict:?}"
    );
    assert!(conflict.preview.contains("side-a.txt"), "{conflict:?}");
    assert!(conflict.preview.contains("side-b.txt"), "{conflict:?}");
    assert!(
        conflict.preview.contains("追加")
            || conflict.preview.contains("変更")
            || conflict.preview.contains("削除"),
        "{conflict:?}"
    );
    let head_before = rev(&b, "HEAD");
    assert_ne!(head_before, a_commit);
    assert_eq!(bare_rev(&world.bare).as_deref(), Some(a_commit.as_str()));
    let remote_branch = format!("refs/heads/{branch}");
    let listed = Command::new("git")
        .args(["ls-remote", &world.url, &remote_branch])
        .output()
        .unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains(&head_before),
        "both commits stay on the remote\n{listed}"
    );
    assert_eq!(fs::read(b.join("side-b.txt")).unwrap(), b"beta\n");

    let preview = world
        .engine(&b, "pc-b", ID_B)
        .recover(RecoverChoice::Preview, false)
        .unwrap();
    assert_eq!(preview.phase, "paused-conflict", "{preview:?}");
    assert!(
        messages_contain(&preview, "作業ツリーは変えません"),
        "{preview:?}"
    );
    assert_eq!(rev(&b, "HEAD"), head_before);
    assert_eq!(fs::read(b.join("side-b.txt")).unwrap(), b"beta\n");

    let adopted = world
        .engine(&b, "pc-b", ID_B)
        .recover(RecoverChoice::Remote, true)
        .unwrap();
    assert_ne!(adopted.phase, "paused-conflict", "{adopted:?}");
    assert_eq!(adopted.phase, "synced", "{adopted:?}");
    assert_eq!(rev(&b, "HEAD"), a_commit);
    assert_eq!(fs::read(b.join("side-a.txt")).unwrap(), b"alpha\n");
    assert!(!b.join("side-b.txt").exists());
    assert!(git(
        b.as_path(),
        &["cat-file", "-e", &format!("{branch}:side-b.txt")]
    )
    .status
    .success());
    assert_no_lock(&world.url);

    fs::write(world.a.join("side-a2.txt"), "alpha-2\n").unwrap();
    world.push_a();
    let remote_tip = rev(&world.a, "HEAD");
    fs::write(b.join("side-b2.txt"), "beta-2\n").unwrap();
    let again = world.engine(&b, "pc-b", ID_B).push().unwrap();
    assert_eq!(again.phase, "paused-conflict", "{again:?}");
    let local_tip = rev(&b, "HEAD");
    let branch = again.conflict_branch.clone().unwrap();
    let adopted = world
        .engine(&b, "pc-b", ID_B)
        .recover(RecoverChoice::Local, true)
        .unwrap();
    assert!(adopted.pushed, "{adopted:?}");
    assert_eq!(adopted.phase, "synced", "{adopted:?}");
    assert!(
        messages_contain(&adopted, "両方の変更は自動では統合されません"),
        "{adopted:?}"
    );
    assert_eq!(fs::read(b.join("side-b2.txt")).unwrap(), b"beta-2\n");
    assert!(!b.join("side-a2.txt").exists());
    assert_eq!(rev(&b, "HEAD^1"), remote_tip);
    assert_eq!(rev(&b, "HEAD^2"), local_tip);
    assert!(git(
        &b,
        &["cat-file", "-e", &format!("{remote_tip}:side-a2.txt")]
    )
    .status
    .success());
    assert!(
        git(&b, &["cat-file", "-e", &format!("{branch}:side-b2.txt")])
            .status
            .success()
    );
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(rev(&b, "HEAD").as_str())
    );
    assert_no_lock(&world.url);
}

#[test]
fn t3_per_file_choice_keeps_the_side_that_was_not_chosen() {
    let world = World::new();
    fs::write(world.a.join("shared.txt"), "base\n").unwrap();
    fs::write(world.a.join("gone.txt"), "keep-on-local\n").unwrap();
    world.push_a();
    let b = clone_peer(&world, "pc-b");
    world.engine(&b, "pc-b", ID_B).pull().unwrap();

    let remote_png = b"png-bytes-from-a-0001";
    fs::write(world.a.join("shared.txt"), "from-a\n").unwrap();
    fs::write(world.a.join("only-a.txt"), "only-a\n").unwrap();
    fs::remove_file(world.a.join("gone.txt")).unwrap();
    fs::write(world.a.join("pic.png"), remote_png).unwrap();
    let sent = world.push_a();
    assert!(sent.pushed, "{sent:?}");
    let remote_tip = rev(&world.a, "HEAD");

    let local_png = b"png-bytes-from-b-0002";
    fs::write(b.join("shared.txt"), "from-b\n").unwrap();
    fs::write(b.join("only-b.txt"), "only-b\n").unwrap();
    fs::write(b.join("pic.png"), local_png).unwrap();
    let conflict = world.engine(&b, "pc-b", ID_B).push().unwrap();
    assert_eq!(conflict.phase, "paused-conflict", "{conflict:?}");
    assert!(conflict.conflict_pushed, "{conflict:?}");
    let head_before = rev(&b, "HEAD");
    let branch = conflict.conflict_branch.clone().unwrap();
    let shared_bytes = fs::read(b.join("shared.txt")).unwrap();

    let shared = file_of(&conflict, "shared.txt");
    assert!(shared.conflict, "{shared:?}");
    assert_eq!(shared.local.as_ref().unwrap().kind, "変更");
    assert_eq!(shared.remote.as_ref().unwrap().kind, "変更");
    assert_eq!(shared.local.as_ref().unwrap().host, "pc-b");
    assert_eq!(shared.remote.as_ref().unwrap().host, "pc-a");
    assert_eq!(shared.local.as_ref().unwrap().commit, head_before);
    assert_eq!(shared.remote.as_ref().unwrap().commit, remote_tip);
    assert!(!shared.local.as_ref().unwrap().message.is_empty());
    assert!(shared.local.as_ref().unwrap().committed_at.contains('T'));
    assert!(shared.local.as_ref().unwrap().mtime.is_some());
    assert!(shared.remote.as_ref().unwrap().mtime.is_none());
    assert!(!shared.local.as_ref().unwrap().lfs);
    assert_eq!(shared.local.as_ref().unwrap().size, Some(7));

    let only_b = file_of(&conflict, "only-b.txt");
    assert!(!only_b.conflict, "{only_b:?}");
    assert!(only_b.remote.is_none());
    assert_eq!(only_b.local.as_ref().unwrap().kind, "追加");
    assert_eq!(only_b.local.as_ref().unwrap().host, "pc-b");

    let only_a = file_of(&conflict, "only-a.txt");
    assert!(!only_a.conflict, "{only_a:?}");
    assert!(only_a.local.is_none());
    assert_eq!(only_a.remote.as_ref().unwrap().kind, "追加");
    assert_eq!(only_a.remote.as_ref().unwrap().host, "pc-a");

    let gone = file_of(&conflict, "gone.txt");
    assert!(!gone.conflict, "{gone:?}");
    assert!(gone.local.is_none());
    assert_eq!(gone.remote.as_ref().unwrap().kind, "削除");
    assert!(gone.remote.as_ref().unwrap().size.is_none());
    assert!(!gone.remote.as_ref().unwrap().lfs);

    let pic = file_of(&conflict, "pic.png");
    assert!(pic.conflict, "{pic:?}");
    assert!(pic.local.as_ref().unwrap().lfs, "{pic:?}");
    assert!(pic.remote.as_ref().unwrap().lfs, "{pic:?}");
    assert_eq!(
        pic.local.as_ref().unwrap().size,
        Some(local_png.len() as u64)
    );
    assert_eq!(
        pic.remote.as_ref().unwrap().size,
        Some(remote_png.len() as u64)
    );
    assert!(pic.local.as_ref().unwrap().mtime.is_some());
    assert!(pic.remote.as_ref().unwrap().mtime.is_none());

    let plan = r#"{"choices":[{"path":"shared.txt","take":"local"},{"path":"pic.png","take":"local"},{"path":"only-a.txt","take":"local"}]}"#;
    let preview = world
        .engine(&b, "pc-b", ID_B)
        .recover_with(RecoverChoice::PerFile, false, Some(plan))
        .unwrap();
    assert_eq!(preview.phase, "paused-conflict", "{preview:?}");
    assert!(
        messages_contain(&preview, "作業ツリーは変えません"),
        "{preview:?}"
    );
    assert!(
        messages_contain(&preview, "プランは確認した"),
        "{preview:?}"
    );
    assert_eq!(rev(&b, "HEAD"), head_before);
    assert_eq!(fs::read(b.join("shared.txt")).unwrap(), shared_bytes);
    assert_eq!(fs::read(b.join("pic.png")).unwrap(), local_png);

    let missing = world.engine(&b, "pc-b", ID_B).recover_with(
        RecoverChoice::PerFile,
        true,
        Some(r#"{"choices":[{"path":"shared.txt","take":"local"}]}"#),
    );
    assert!(missing.is_err(), "{missing:?}");
    assert_eq!(rev(&b, "HEAD"), head_before);
    assert!(!b.join("only-a.txt").exists());

    let unknown = world.engine(&b, "pc-b", ID_B).recover_with(
        RecoverChoice::PerFile,
        true,
        Some(
            r#"[{"path":"shared.txt","take":"local"},{"path":"pic.png","take":"local"},{"path":"nope.txt","take":"remote"}]"#,
        ),
    );
    assert!(unknown.is_err(), "{unknown:?}");
    assert_eq!(rev(&b, "HEAD"), head_before);

    let adopted = world
        .engine(&b, "pc-b", ID_B)
        .recover_with(RecoverChoice::PerFile, true, Some(plan))
        .unwrap();
    assert!(adopted.pushed, "{adopted:?}");
    assert_eq!(adopted.phase, "synced", "{adopted:?}");
    assert!(
        messages_contain(&adopted, "採用しない側は退避ブランチ"),
        "{adopted:?}"
    );
    assert_eq!(rev(&b, "HEAD^1"), remote_tip);
    assert_eq!(rev(&b, "HEAD^2"), head_before);
    assert_eq!(fs::read(b.join("shared.txt")).unwrap(), b"from-b\n");
    assert_eq!(fs::read(b.join("pic.png")).unwrap(), local_png);
    assert_eq!(fs::read(b.join("only-b.txt")).unwrap(), b"only-b\n");
    assert!(!b.join("only-a.txt").exists());
    assert!(!b.join("gone.txt").exists());
    assert_eq!(git_ok(&b, &["show", "HEAD^1:shared.txt"]), "from-a");
    assert_eq!(git_ok(&b, &["show", "HEAD^1:only-a.txt"]), "only-a");
    assert_eq!(git_ok(&b, &["show", "HEAD^2:gone.txt"]), "keep-on-local");
    assert_eq!(
        git_ok(&b, &["show", &format!("{branch}:only-b.txt")]),
        "only-b"
    );
    let remote_pointer = git_ok(&b, &["cat-file", "blob", "HEAD^1:pic.png"]);
    assert!(remote_pointer.contains("git-lfs"), "{remote_pointer}");
    assert!(
        remote_pointer.contains(&format!("size {}", remote_png.len())),
        "{remote_pointer}"
    );
    let local_pointer = git_ok(&b, &["cat-file", "blob", &format!("{head_before}:pic.png")]);
    assert!(local_pointer.contains("git-lfs"), "{local_pointer}");
    let remote_oid = lfs_oid(&remote_pointer);
    let object = world
        .bare
        .join("lfs")
        .join("objects")
        .join(&remote_oid[..2])
        .join(&remote_oid[2..4])
        .join(&remote_oid);
    assert!(
        object.is_file(),
        "rejected LFS object stays on the remote: {}",
        object.display()
    );
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(rev(&b, "HEAD").as_str())
    );
    assert_no_lock(&world.url);
}

fn file_of<'a>(report: &'a EngineReport, path: &str) -> &'a ConflictPath {
    report
        .files
        .iter()
        .find(|file| file.path == path)
        .unwrap_or_else(|| panic!("missing {path} in {:?}", report.files))
}

fn lfs_oid(pointer: &str) -> String {
    pointer
        .lines()
        .find_map(|line| line.trim().strip_prefix("oid sha256:"))
        .unwrap_or_else(|| panic!("no oid in {pointer}"))
        .trim()
        .to_string()
}

#[test]
fn t4_a_missing_remote_keeps_the_commit_and_retries_once() {
    let world = World::pushed();
    let before = bare_count(&world.bare);
    let head_before = rev(&world.a, "HEAD");
    fs::write(world.a.join("offline.txt"), "keep-me\n").unwrap();
    let bad = vcc_git_sync::pathsafe::file_url(&world.tmp.path().join("missing.git")).unwrap();
    git_ok(&world.a, &["remote", "set-url", "origin", &bad]);
    let engine = Engine::open(
        &world.a,
        EngineOptions::new(&bad, ID_A, "pc-a")
            .disk_margin_bytes(0)
            .vrc_get(world.missing_vrc().display().to_string())
            .engine_lock(false),
    )
    .unwrap();
    let failed = engine.push().unwrap();
    assert_eq!(failed.phase, "pending-push", "{failed:?}");
    assert!(!failed.git_push_attempted, "{failed:?}");
    assert!(!failed.pushed, "{failed:?}");
    assert!(failed.committed, "{failed:?}");
    assert!(
        messages_contain(&failed, "ローカルのファイルと commit は残す"),
        "{failed:?}"
    );
    assert_eq!(fs::read(world.a.join("offline.txt")).unwrap(), b"keep-me\n");
    assert_ne!(rev(&world.a, "HEAD"), head_before);
    assert_eq!(bare_count(&world.bare), before);
    assert_eq!(bare_rev(&world.bare).as_deref(), Some(head_before.as_str()));

    git_ok(&world.a, &["remote", "set-url", "origin", &world.url]);
    let retried = world.push_a();
    assert!(retried.pushed, "{retried:?}");
    assert_eq!(retried.phase, "synced", "{retried:?}");
    assert_eq!(bare_count(&world.bare), before + 1);
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(rev(&world.a, "HEAD").as_str())
    );
    assert_no_lock(&world.url);
}

#[test]
fn t5_lfs_upload_failure_does_not_push_main() {
    let world = World::pushed();
    let bare_before = bare_rev(&world.bare).unwrap();
    let count_before = bare_count(&world.bare);
    fs::write(world.a.join("pic.png"), b"png-bytes-for-lfs-round-trip-002").unwrap();
    git_ok(&world.a, &["config", "lfs.url", "http://127.0.0.1:1"]);
    git_ok(&world.a, &["config", "lfs.dialtimeout", "2"]);
    git_ok(&world.a, &["config", "lfs.activitytimeout", "2"]);
    let failed = world.push_a();
    assert_eq!(failed.phase, "pending-push", "{failed:?}");
    assert!(!failed.git_push_attempted, "{failed:?}");
    assert!(!failed.pushed, "{failed:?}");
    assert!(messages_contain(&failed, "LFS送信失敗"), "{failed:?}");
    assert_eq!(
        fs::read(world.a.join("pic.png")).unwrap(),
        b"png-bytes-for-lfs-round-trip-002"
    );
    assert_eq!(bare_rev(&world.bare).as_deref(), Some(bare_before.as_str()));
    assert_eq!(bare_count(&world.bare), count_before);
    let local_head = rev(&world.a, "HEAD");
    assert_ne!(local_head, bare_before);

    git_ok(&world.a, &["config", "--unset", "lfs.url"]);
    let retried = world.push_a();
    assert!(retried.lfs_pushed, "{retried:?}");
    assert!(retried.git_push_attempted, "{retried:?}");
    assert!(retried.pushed, "{retried:?}");
    assert_eq!(retried.phase, "synced", "{retried:?}");
    assert_eq!(bare_count(&world.bare), count_before + 1);
    assert_eq!(bare_rev(&world.bare).as_deref(), Some(local_head.as_str()));
    assert_no_lock(&world.url);
}

#[test]
fn t9_dirty_pull_commits_locally_then_keeps_both_histories() {
    let world = World::pushed();
    let b = fresh_peer(&world, "pc-b");
    world.engine(&b, "pc-b", ID_B).pull().unwrap();
    fs::write(world.a.join("remote-side.txt"), "remote\n").unwrap();
    world.push_a();
    let remote_commit = rev(&world.a, "HEAD");
    fs::write(b.join("local-side.txt"), "local-keep\n").unwrap();
    let head_before = rev(&b, "HEAD");
    let report = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert!(report.committed, "{report:?}");
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert_eq!(report.head.as_deref(), Some(rev(&b, "HEAD").as_str()));
    assert_eq!(
        report.origin.as_deref(),
        Some(rev(&b, "refs/remotes/origin/main").as_str())
    );
    assert_eq!(fs::read(b.join("local-side.txt")).unwrap(), b"local-keep\n");
    assert_ne!(rev(&b, "HEAD"), head_before);
    let branch = report.conflict_branch.unwrap();
    assert!(
        git(&b, &["cat-file", "-e", &format!("{branch}:local-side.txt")])
            .status
            .success()
    );
    assert!(git(
        &b,
        &[
            "cat-file",
            "-e",
            &format!("{remote_commit}:remote-side.txt")
        ]
    )
    .status
    .success());
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(remote_commit.as_str())
    );
    assert_no_lock(&world.url);
}

#[test]
fn t10_handmade_packages_sync_and_matching_vpm_bodies_do_not() {
    let world = World::pushed();
    let packages = world.a.join("Packages");
    fs::write(
        packages.join("vpm-manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"1.0.0"},"com.vrchat.worlds":{"version":"1.0.0"}},"locked":{"com.vrchat.base":{"version":"1.0.0","dependencies":{}},"com.vrchat.worlds":{"version":"1.0.0","dependencies":{}}}}"#,
    )
    .unwrap();
    write_package(
        &packages.join("com.vrchat.base"),
        "com.vrchat.base",
        "1.0.0",
        "vpm-secret",
    );
    write_package(
        &packages.join("com.vrchat.worlds"),
        "com.vrchat.worlds",
        "9.9.9",
        "local-edit",
    );
    write_package(
        &packages.join("com.example.handmade"),
        "com.example.handmade",
        "0.1.0",
        "handmade",
    );
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert!(messages_contain(&pushed, "手制作・ローカル"), "{pushed:?}");
    assert!(messages_contain(&pushed, "一致しない"), "{pushed:?}");
    let files = git_ok(&world.a, &["ls-files", "--", "Packages"]);
    assert!(
        files.contains("Packages/com.example.handmade/Runtime/Marker.cs"),
        "{files}"
    );
    assert!(
        files.contains("Packages/com.vrchat.worlds/Runtime/Marker.cs"),
        "{files}"
    );
    assert!(!files.contains("Packages/com.vrchat.base/"), "{files}");
    assert!(
        files
            .lines()
            .filter(|line| line.starts_with("Packages/"))
            .count()
            >= 4
    );
    let ignored = git(
        &world.a,
        &["check-ignore", "-q", "Packages/com.vrchat.base"],
    );
    assert!(
        ignored.status.success(),
        "matching VPM body should be ignored"
    );
    let handmade_ignored = git(
        &world.a,
        &["check-ignore", "-q", "Packages/com.example.handmade"],
    );
    assert!(!handmade_ignored.status.success());

    let b = clone_peer(&world, "pc-b");
    let pulled = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert_eq!(pulled.phase, "resolve-failed", "{pulled:?}");
    assert_eq!(pulled.resolve_state, "missing-vrc-get", "{pulled:?}");
    assert!(!pulled.synced, "{pulled:?}");
    assert!(messages_contain(&pulled, "vrc-get"), "{pulled:?}");
    assert!(messages_contain(&pulled, "com.vrchat.base"), "{pulled:?}");
    assert_eq!(
        fs::read(
            b.join("Packages")
                .join("com.example.handmade")
                .join("Runtime")
                .join("Marker.cs")
        )
        .unwrap(),
        b"handmade\n"
    );
    assert_eq!(
        fs::read(
            b.join("Packages")
                .join("com.vrchat.worlds")
                .join("Runtime")
                .join("Marker.cs")
        )
        .unwrap(),
        b"local-edit\n"
    );
    assert!(!b
        .join("Packages")
        .join("com.vrchat.base")
        .join("Runtime")
        .join("Marker.cs")
        .exists());
    let b_files = git_ok(&b, &["ls-files", "--", "Packages"]);
    assert!(!b_files.contains("com.vrchat.base/"), "{b_files}");

    let program = write_mkdir_vrc(&world, "com.vrchat.base");
    let resolved = Engine::open(
        &b,
        EngineOptions::new(&world.url, ID_B, "pc-b")
            .disk_margin_bytes(0)
            .vrc_get(program.display().to_string())
            .engine_lock(false),
    )
    .unwrap()
    .pull()
    .unwrap();
    assert_eq!(resolved.phase, "synced", "{resolved:?}");
    assert_eq!(resolved.resolve_state, "ok", "{resolved:?}");
    assert!(
        resolved.steps.iter().any(|step| step == "resolve"),
        "{resolved:?}"
    );
    assert!(b.join("Packages").join("com.vrchat.base").is_dir());
    assert!(!b
        .join("Packages")
        .join("com.vrchat.base")
        .join("Runtime")
        .join("Marker.cs")
        .exists());
    let b_files = git_ok(&b, &["ls-files", "--", "Packages"]);
    assert!(!b_files.contains("com.vrchat.base/"), "{b_files}");
}

/// A second PC that pulled a project whose VPM package folder is missing,
/// with no vrc-get on the pull: the saved state says `resolve-failed`.
/// Then `sync resolve` on its own fills the folder. Returns the clone, the
/// fake vrc-get, and what that run observed.
fn pulled_without_packages(world: &World) -> (PathBuf, PathBuf, ResolveObservation) {
    let packages = world.a.join("Packages");
    fs::write(
        packages.join("vpm-manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"1.0.0"}},"locked":{"com.vrchat.base":{"version":"1.0.0","dependencies":{}}}}"#,
    )
    .unwrap();
    write_package(
        &packages.join("com.vrchat.base"),
        "com.vrchat.base",
        "1.0.0",
        "vpm-body",
    );
    assert!(world.push_a().pushed);
    let b = clone_peer(world, "pc-b");
    let pulled = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert_eq!(pulled.phase, "resolve-failed", "{pulled:?}");
    let program = write_mkdir_vrc(world, "com.vrchat.base");
    let observed = observe_resolve_with(&b, &program.display().to_string()).unwrap();
    assert_eq!(observed.exit_code, Some(0), "{observed:?}");
    assert!(b.join("Packages").join("com.vrchat.base").is_dir());
    (b, program, observed)
}

fn status_with_vrc(world: &World, path: &Path, program: &Path) -> EngineReport {
    Engine::open(
        path,
        EngineOptions::new(&world.url, ID_B, "pc-b")
            .disk_margin_bytes(0)
            .vrc_get(program.display().to_string())
            .engine_lock(false),
    )
    .unwrap()
    .status()
    .unwrap()
}

#[test]
fn status_after_a_resolve_on_its_own_sees_the_folders_are_back() {
    let world = World::pushed();
    let (b, program, _) = pulled_without_packages(&world);
    // The saved state still says resolve-failed; nothing recorded the run.
    let state = fs::read_to_string(b.join(".git/vcc-git-sync/state.json")).unwrap();
    assert!(state.contains("resolve-failed"), "{state}");
    let status = status_with_vrc(&world, &b, &program);
    assert_eq!(status.resolve_state, "not-needed", "{status:?}");
    assert_eq!(status.phase, "synced", "{status:?}");
    assert!(status.synced, "{status:?}");
    assert!(
        !status
            .messages
            .iter()
            .any(|m| m.contains("locked のフォルダが無い")),
        "{status:?}"
    );
    let again = status_with_vrc(&world, &b, &program);
    assert_eq!(again.phase, "synced", "{again:?}");
}

#[test]
fn a_resolve_on_its_own_updates_the_saved_restore_state() {
    let world = World::pushed();
    let (b, program, observed) = pulled_without_packages(&world);
    assert!(record_standalone_resolve(&b, &observed).unwrap());
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(b.join(".git/vcc-git-sync/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["resolve_state"], "ok", "{state}");
    assert_eq!(state["phase"], "", "{state}");
    // Recording twice changes nothing more.
    assert!(!record_standalone_resolve(&b, &observed).unwrap());
    let status = status_with_vrc(&world, &b, &program);
    assert_eq!(status.phase, "synced", "{status:?}");
    assert_eq!(status.resolve_state, "ok", "{status:?}");

    // A failed run records nothing.
    let mut failed = observed.clone();
    failed.exit_code = Some(1);
    assert!(!record_standalone_resolve(&b, &failed).unwrap());
}

#[test]
fn t11_journal_replay_does_not_push_and_index_lock_is_left_in_place() {
    let world = World::pushed();
    let bare_before = bare_rev(&world.bare).unwrap();
    let count_before = bare_count(&world.bare);
    fs::write(world.a.join("stranded.txt"), "still-here\n").unwrap();
    vcc_git_sync::git_ops::Repo::open(&world.a)
        .unwrap()
        .commit_all("local only")
        .unwrap();
    let local_head = rev(&world.a, "HEAD");
    assert_ne!(local_head, bare_before);
    let origin = rev(&world.a, "refs/remotes/origin/main");
    let journal = world
        .a
        .join(".git")
        .join("vcc-git-sync")
        .join("journal.json");
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    fs::write(
        &journal,
        format!(
            r#"{{
  "v": 1,
  "operation": "push",
  "step": "git-push",
  "started_at": "2026-11-04T00:00:00Z",
  "head": "{local_head}",
  "origin_main": "{origin}",
  "remote": "{}",
  "host": "pc-a",
  "install_id": "{ID_A}",
  "unity_interrupted": false,
  "conflict_branch": null,
  "detail": ""
}}"#,
            world.url
        ),
    )
    .unwrap();
    let recovered = world
        .engine(&world.a, "pc-a", ID_A)
        .recover(RecoverChoice::Preview, false)
        .unwrap();
    assert_eq!(recovered.phase, "pending-push", "{recovered:?}");
    assert!(messages_contain(&recovered, "push しない"), "{recovered:?}");
    assert!(!recovered.pushed, "{recovered:?}");
    assert_eq!(bare_rev(&world.bare).as_deref(), Some(bare_before.as_str()));
    assert_eq!(bare_count(&world.bare), count_before);
    assert_eq!(rev(&world.a, "HEAD"), local_head);
    assert_eq!(
        fs::read(world.a.join("stranded.txt")).unwrap(),
        b"still-here\n"
    );

    let lock = world.a.join(".git").join("index.lock");
    fs::write(&lock, b"keep-me").unwrap();
    let blocked = world
        .engine(&world.a, "pc-a", ID_A)
        .recover(RecoverChoice::Preview, true)
        .unwrap_err();
    assert!(blocked.to_string().contains("index.lock"), "{blocked}");
    assert_eq!(fs::read(&lock).unwrap(), b"keep-me");
    assert_eq!(bare_count(&world.bare), count_before);
    fs::remove_file(&lock).unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert_eq!(bare_count(&world.bare), count_before + 1);
    assert_eq!(bare_rev(&world.bare).as_deref(), Some(local_head.as_str()));
}

#[test]
fn t12_unity_interrupt_classes_do_not_commit_or_continue() {
    let world = World::pushed();
    let vrc = write_vrc(&world);
    let peers: Vec<PathBuf> = (0..9)
        .map(|index| fresh_peer(&world, &format!("peer-{index}")))
        .collect();
    advance(&world);
    let mut peers = peers.into_iter();

    let stop_before_fetch = pull_existing(peers.next().unwrap(), &world, &vrc, "fetch");
    assert_eq!(stop_before_fetch.report.phase, "open-unsynced");
    assert!(
        !stop_before_fetch.report.merged,
        "{:?}",
        stop_before_fetch.report
    );
    assert!(!stop_before_fetch.path.join("remote-change.txt").exists());
    assert!(!stop_before_fetch
        .report
        .steps
        .iter()
        .any(|step| step == "lfs-fetch"));

    let during_fetch = pull_existing(peers.next().unwrap(), &world, &vrc, "during:fetch");
    assert_eq!(during_fetch.report.phase, "open-unsynced");
    assert!(!during_fetch.report.merged, "{:?}", during_fetch.report);
    assert!(
        !during_fetch.report.lfs_fetched,
        "{:?}",
        during_fetch.report
    );

    let after_merge = pull_existing(peers.next().unwrap(), &world, &vrc, "after:merge");
    assert_eq!(after_merge.report.phase, "open-unsynced");
    assert!(after_merge.report.merged, "{:?}", after_merge.report);
    assert!(after_merge.report.steps.iter().any(|step| step == "merge"));
    assert!(!after_merge.report.lfs_fetched, "{:?}", after_merge.report);
    assert!(
        !after_merge.report.lfs_checked_out,
        "{:?}",
        after_merge.report
    );
    assert_eq!(
        fs::read(after_merge.path.join("remote-change.txt")).unwrap(),
        b"changed\n"
    );
    assert!(fs::read(after_merge.path.join("pic.png"))
        .unwrap()
        .starts_with(b"version https://git-lfs"));

    let during_lfs = pull_existing(peers.next().unwrap(), &world, &vrc, "during:lfs-fetch");
    assert_eq!(during_lfs.report.phase, "open-unsynced");
    assert!(during_lfs.report.merged, "{:?}", during_lfs.report);
    assert!(!during_lfs.report.lfs_fetched, "{:?}", during_lfs.report);
    assert!(
        !during_lfs.report.lfs_checked_out,
        "{:?}",
        during_lfs.report
    );
    assert!(!during_lfs.report.steps.iter().any(|step| step == "resolve"));

    let before_checkout = pull_existing(peers.next().unwrap(), &world, &vrc, "lfs-checkout");
    assert!(
        before_checkout.report.lfs_fetched,
        "{:?}",
        before_checkout.report
    );
    assert!(
        !before_checkout.report.lfs_checked_out,
        "{:?}",
        before_checkout.report
    );
    assert_eq!(before_checkout.report.phase, "open-unsynced");
    let head = rev(&before_checkout.path, "HEAD");
    fs::write(before_checkout.path.join("dirty.txt"), b"do-not-commit\n").unwrap();
    let refused = engine_with_vrc(&world, &before_checkout.path, &vrc, None)
        .pull()
        .unwrap();
    assert_eq!(refused.phase, "open-unsynced", "{refused:?}");
    assert!(!refused.committed, "{refused:?}");
    assert_eq!(rev(&before_checkout.path, "HEAD"), head);
    assert_eq!(
        fs::read(before_checkout.path.join("dirty.txt")).unwrap(),
        b"do-not-commit\n"
    );
    let unconfirmed = engine_with_vrc(&world, &before_checkout.path, &vrc, None)
        .recover(RecoverChoice::Record, false)
        .unwrap();
    assert!(!unconfirmed.committed, "{unconfirmed:?}");
    assert_eq!(rev(&before_checkout.path, "HEAD"), head);
    assert_eq!(
        fs::read(before_checkout.path.join("dirty.txt")).unwrap(),
        b"do-not-commit\n"
    );
    let recorded = engine_with_vrc(&world, &before_checkout.path, &vrc, None)
        .recover(RecoverChoice::Record, true)
        .unwrap();
    assert!(recorded.committed, "{recorded:?}");
    assert!(
        messages_contain(&recorded, "この状態を記録した"),
        "{recorded:?}"
    );
    assert_eq!(
        fs::read(before_checkout.path.join("dirty.txt")).unwrap(),
        b"do-not-commit\n"
    );
    assert!(git_ok(&before_checkout.path, &["ls-files", "--", "dirty.txt"]).contains("dirty.txt"));

    let before_resolve = pull_existing(peers.next().unwrap(), &world, &vrc, "resolve");
    assert!(
        before_resolve.report.lfs_checked_out,
        "{:?}",
        before_resolve.report
    );
    assert!(!before_resolve
        .report
        .steps
        .iter()
        .any(|step| step == "resolve"));
    assert_eq!(before_resolve.report.phase, "open-unsynced");
    assert!(!world.tmp.path().join("resolve-ran.txt").exists());
    assert_eq!(
        fs::read(before_resolve.path.join("pic.png")).unwrap(),
        b"png-bytes-changed"
    );
    let _ = fs::remove_file(world.tmp.path().join("resolve-ran.txt"));

    let after_resolve = pull_existing(peers.next().unwrap(), &world, &vrc, "after:resolve");
    assert!(
        after_resolve
            .report
            .steps
            .iter()
            .any(|step| step == "resolve"),
        "{:?}",
        after_resolve.report
    );
    assert_eq!(after_resolve.report.phase, "open-unsynced");
    assert!(fs::read(world.tmp.path().join("resolve-ran.txt"))
        .unwrap()
        .starts_with(b"ran"));
    fs::remove_file(world.tmp.path().join("resolve-ran.txt")).unwrap();

    let retry_from = pull_existing(peers.next().unwrap(), &world, &vrc, "lfs-checkout");
    let retried = engine_with_vrc(&world, &retry_from.path, &vrc, None)
        .recover(RecoverChoice::Retry, true)
        .unwrap();
    assert!(retried.lfs_checked_out, "{retried:?}");
    assert!(
        retried.steps.iter().any(|step| step == "resolve"),
        "{retried:?}"
    );
    assert_eq!(
        fs::read(retry_from.path.join("pic.png")).unwrap(),
        b"png-bytes-changed"
    );
    assert!(retried.phase != "open-unsynced", "{retried:?}");
    assert!(fs::read(world.tmp.path().join("resolve-ran.txt"))
        .unwrap()
        .starts_with(b"ran"));

    let early = pull_existing(peers.next().unwrap(), &world, &vrc, "merge");
    assert!(!early.report.merged, "{:?}", early.report);
    assert!(!early.path.join("remote-change.txt").exists());
    let retried_early = engine_with_vrc(&world, &early.path, &vrc, None)
        .recover(RecoverChoice::Retry, true)
        .unwrap();
    assert!(!retried_early.merged, "{retried_early:?}");
    assert!(!early.path.join("remote-change.txt").exists());
    let continued = engine_with_vrc(&world, &early.path, &vrc, None)
        .pull()
        .unwrap();
    assert_eq!(continued.phase, "synced", "{continued:?}");
    assert_eq!(
        fs::read(early.path.join("remote-change.txt")).unwrap(),
        b"changed\n"
    );
    assert_eq!(
        fs::read(early.path.join("pic.png")).unwrap(),
        b"png-bytes-changed"
    );
}

#[test]
fn t12_lockfile_at_start_does_not_commit() {
    let world = World::pushed();
    let b = fresh_peer(&world, "pc-b");
    fs::create_dir_all(b.join("Temp")).unwrap();
    fs::write(b.join("Temp").join("UnityLockfile"), b"open").unwrap();
    fs::write(b.join("while-open.txt"), b"untouched\n").unwrap();
    let head = rev(&b, "HEAD");
    let err = world.engine(&b, "pc-b", ID_B).pull().unwrap_err();
    assert!(matches!(err, Error::UnityOpen { .. }), "{err}");
    assert_eq!(fs::read(b.join("while-open.txt")).unwrap(), b"untouched\n");
    assert_eq!(rev(&b, "HEAD"), head);
    assert!(git_ok(&b, &["status", "--porcelain=v1"]).contains("while-open.txt"));
}

#[test]
fn t24_lfs_restore_is_incomplete_until_bytes_and_store_match() {
    let world = World::new();
    let pushed = world.push_a();
    assert_eq!(pushed.lfs_state, "complete", "{pushed:?}");
    assert!(pushed.synced, "{pushed:?}");
    let original = fs::read(world.a.join("pic.png")).unwrap();

    fs::write(
        world.a.join("pic.png"),
        b"version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 4\n",
    )
    .unwrap();
    let pointer = world.engine(&world.a, "pc-a", ID_A).status().unwrap();
    assert_eq!(pointer.lfs_state, "incomplete", "{pointer:?}");
    assert!(!pointer.synced, "{pointer:?}");
    assert_eq!(pointer.phase, "lfs-incomplete", "{pointer:?}");
    fs::write(world.a.join("pic.png"), &original).unwrap();

    let mut corrupt = original.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0x5a;
    fs::write(world.a.join("pic.png"), &corrupt).unwrap();
    let mismatch = world.engine(&world.a, "pc-a", ID_A).status().unwrap();
    assert_eq!(mismatch.lfs_state, "incomplete", "{mismatch:?}");
    assert!(!mismatch.synced, "{mismatch:?}");
    assert_eq!(fs::read(world.a.join("pic.png")).unwrap(), corrupt);
    fs::write(world.a.join("pic.png"), &original).unwrap();

    let oid = git_ok(&world.a, &["lfs", "ls-files", "-l"]);
    let oid = oid.split_whitespace().next().unwrap();
    let object = world
        .a
        .join(".git")
        .join("lfs")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid);
    let saved = fs::read(&object).unwrap();
    fs::write(&object, b"truncated").unwrap();
    let broken = world.engine(&world.a, "pc-a", ID_A).status().unwrap();
    assert_eq!(broken.lfs_state, "incomplete", "{broken:?}");
    assert!(!broken.synced, "{broken:?}");
    assert_eq!(fs::read(world.a.join("pic.png")).unwrap(), original);
    fs::write(&object, &saved).unwrap();
    let restored = world.engine(&world.a, "pc-a", ID_A).status().unwrap();
    assert_eq!(restored.lfs_state, "complete", "{restored:?}");
    assert!(restored.synced, "{restored:?}");
    assert_eq!(restored.phase, "synced", "{restored:?}");
}

#[test]
fn missing_meta_blocks_only_assets_paths_that_are_not_in_head() {
    let world = World::pushed();
    let head = rev(&world.a, "HEAD");

    fs::create_dir_all(world.a.join("Assets").join("Fresh")).unwrap();
    fs::write(
        world.a.join("Assets").join("Fresh").join("note.txt"),
        b"new-without-meta\n",
    )
    .unwrap();
    let err = world.push_a_err();
    assert!(err.to_string().contains("missing-meta"), "{err}");
    assert_eq!(rev(&world.a, "HEAD"), head);
    assert!(
        git_ok(&world.a, &["ls-files", "--", "Assets/Fresh/note.txt"]).is_empty(),
        "a new Assets file without .meta must not be committed"
    );
    fs::remove_dir_all(world.a.join("Assets").join("Fresh")).unwrap();

    fs::write(world.a.join("Assets").join("legacy.txt"), b"seed\n").unwrap();
    git_ok(&world.a, &["add", "--", "Assets/legacy.txt"]);
    git_ok(
        &world.a,
        &[
            "-c",
            "user.email=vcc-git-sync@example.com",
            "-c",
            "user.name=vcc-git-sync",
            "commit",
            "-m",
            "seed legacy without meta",
        ],
    );
    fs::write(world.a.join("Assets").join("legacy.txt"), b"edited\n").unwrap();
    let edited = world.push_a();
    assert!(edited.pushed, "{edited:?}");
    assert_eq!(edited.phase, "synced", "{edited:?}");
    assert!(
        messages_contain(&edited, "missing-meta"),
        "an edit of a HEAD file without .meta warns\n{edited:?}"
    );
    assert_eq!(
        git_ok(&world.a, &["show", "HEAD:Assets/legacy.txt"]),
        "edited"
    );
}

/// Found on the MacBook: a clone made while git-lfs was not on PATH stopped
/// checking out at the first LFS file, and the next sync committed every
/// file it had not written yet as a deletion.
#[test]
fn an_interrupted_checkout_is_not_committed_as_deletions() {
    let world = World::new();
    fs::write(world.a.join("Assets").join("tex.png"), PNG).unwrap();
    fs::write(world.a.join("Assets").join("tex.png.meta"), "guid: tex\n").unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    let remote = bare_rev(&world.bare);

    // A failing LFS filter stands in for the missing git-lfs. Git checks
    // files out in path order and stops at Assets/tex.png, so everything
    // after it, including ProjectSettings/, is never written.
    let dest = world.tmp.path().join("pc-b");
    let clone = Command::new("git")
        .current_dir(world.tmp.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "filter.lfs.process=",
            "-c",
            "filter.lfs.smudge=false",
            "-c",
            "filter.lfs.required=true",
            "clone",
            &world.url,
            "pc-b",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&clone.stderr);
    assert!(dest.join(".git").is_dir(), "{stderr}");
    assert!(
        !dest
            .join("ProjectSettings")
            .join("ProjectVersion.txt")
            .exists(),
        "the checkout was expected to stop early\n{stderr}"
    );
    assert!(!dest.join("Assets").join("tex.png").exists(), "{stderr}");
    git_ok(&dest, &["remote", "set-url", "origin", &world.url]);
    mark_existing_sandbox(&dest, &world.bare).unwrap();
    let head = rev(&dest, "HEAD");

    let engine = world.engine(&dest, "pc-b", ID_B);
    let err = engine.pull().unwrap_err();
    assert!(err.to_string().contains("project-version-missing"), "{err}");
    assert_eq!(rev(&dest, "HEAD"), head, "nothing may be committed");
    let err = engine.push().unwrap_err();
    assert!(err.to_string().contains("project-version-missing"), "{err}");
    assert_eq!(rev(&dest, "HEAD"), head);
    assert_eq!(bare_rev(&world.bare), remote, "the remote keeps every file");
}

#[test]
fn deleting_a_file_but_keeping_its_meta_is_refused_and_a_unity_delete_syncs() {
    let world = World::pushed();
    let head = rev(&world.a, "HEAD");
    fs::remove_file(world.a.join("Assets").join("note.txt")).unwrap();
    let err = world.push_a_err();
    assert!(err.to_string().contains("asset-deleted-meta-kept"), "{err}");
    assert_eq!(rev(&world.a, "HEAD"), head);

    // Unity removes the file and its .meta together.
    fs::remove_file(world.a.join("Assets").join("note.txt.meta")).unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
    assert!(!messages_contain(&pushed, "orphan-meta"), "{pushed:?}");
    assert!(git_ok(
        &world.a,
        &["ls-files", "--", "Assets/note.txt", "Assets/note.txt.meta"]
    )
    .is_empty());
}

#[test]
fn commit_message_counts_every_file_in_a_new_directory() {
    let world = World::pushed();
    fs::create_dir_all(world.a.join("Extras")).unwrap();
    fs::write(world.a.join("Extras").join("a.txt"), b"a\n").unwrap();
    fs::write(world.a.join("Extras").join("b.txt"), b"b\n").unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    let subject = git_ok(&world.a, &["log", "-1", "--format=%s"]);
    assert!(
        subject.contains("(+2/-0 files)"),
        "two new files were counted as one directory: {subject}"
    );
}

#[test]
fn push_with_a_missing_locked_folder_exits_as_sent_but_unresolved() {
    let world = World::pushed();
    fs::write(
        world.a.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{\"com.example.needed\":{\"version\":\"1.0.0\",\"dependencies\":{}}}}\n",
    )
    .unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert!(!pushed.synced, "{pushed:?}");
    assert_eq!(pushed.phase, "sent-resolve-incomplete", "{pushed:?}");
    assert!(
        messages_contain(&pushed, "送信は成功した。復元(resolve)は未完了。"),
        "{pushed:?}"
    );
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(rev(&world.a, "HEAD").as_str())
    );

    let b = clone_peer(&world, "pc-b");
    let pulled = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert!(!pulled.pushed, "{pulled:?}");
    assert_eq!(pulled.phase, "resolve-failed", "{pulled:?}");
    assert_eq!(pulled.resolve_state, "missing-vrc-get", "{pulled:?}");
}

#[test]
fn a_broken_packages_manifest_reports_the_push_and_pull_that_were_done() {
    let world = World::pushed();
    let b = fresh_peer(&world, "pc-b");
    let before = rev(&b, "HEAD");
    // Not a BOM (that is read): JSON that does not parse at all.
    fs::write(
        world.a.join("Packages").join("manifest.json"),
        "{\"dependencies\": {\n",
    )
    .unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert!(!pushed.synced, "{pushed:?}");
    assert_eq!(pushed.phase, "sent-resolve-incomplete", "{pushed:?}");
    assert_eq!(pushed.resolve_state, "packages-unreadable", "{pushed:?}");
    let last = pushed.messages.last().cloned().unwrap_or_default();
    assert!(last.starts_with("送信は済んでいます。"), "{pushed:?}");
    assert!(
        last.contains("Packages のファイルを読めません"),
        "{pushed:?}"
    );
    assert!(last.contains("manifest.json"), "{pushed:?}");
    assert_eq!(
        bare_rev(&world.bare).as_deref(),
        Some(rev(&world.a, "HEAD").as_str())
    );
    // The status reads the same state instead of failing.
    let status = world.engine(&world.a, "pc-a", ID_A).status().unwrap();
    assert_eq!(status.phase, "sent-resolve-incomplete", "{status:?}");

    let pulled = world.engine(&b, "pc-b", ID_B).pull().unwrap();
    assert_ne!(rev(&b, "HEAD"), before, "the pull was applied: {pulled:?}");
    assert_eq!(rev(&b, "HEAD"), rev(&world.a, "HEAD"), "{pulled:?}");
    assert_eq!(pulled.phase, "resolve-failed", "{pulled:?}");
    assert_eq!(pulled.resolve_state, "packages-unreadable", "{pulled:?}");
    let last = pulled.messages.last().cloned().unwrap_or_default();
    assert!(
        last.starts_with("Packages のファイルを読めません"),
        "{pulled:?}"
    );
    assert_eq!(
        pulled
            .messages
            .iter()
            .filter(|m| m.contains("Packages のファイルを読めません"))
            .count(),
        1,
        "{pulled:?}"
    );
}

#[test]
fn new_manifest_json_is_lf_and_a_tracked_crlf_blob_stays() {
    let world = World::new();
    let crlf = b"{\"locked\":{}}\r\n";
    fs::write(world.a.join("Packages").join("vpm-manifest.json"), crlf).unwrap();
    let oid = hash_object(&world.a, crlf);
    git_ok(
        &world.a,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{oid},Packages/vpm-manifest.json"),
        ],
    );
    git_ok(
        &world.a,
        &[
            "-c",
            "user.email=vcc-git-sync@example.com",
            "-c",
            "user.name=vcc-git-sync",
            "commit",
            "-m",
            "seed crlf manifest",
        ],
    );
    let seeded = git_ok(&world.a, &["rev-parse", "HEAD:Packages/vpm-manifest.json"]);

    fs::write(
        world.a.join("Packages").join("manifest.json"),
        b"{\r\n  \"dependencies\": {}\r\n}\r\n",
    )
    .unwrap();
    fs::write(world.a.join("other.txt"), b"other\n").unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
    assert_eq!(
        git_ok(&world.a, &["rev-parse", "HEAD:Packages/vpm-manifest.json"]),
        seeded,
        "an already tracked manifest blob must keep its newlines"
    );
    assert_eq!(
        fs::read(world.a.join("Packages").join("vpm-manifest.json")).unwrap(),
        crlf
    );
    let blob = git_ok(
        &world.a,
        &["cat-file", "blob", "HEAD:Packages/manifest.json"],
    );
    assert!(
        !blob.contains('\r'),
        "new manifest blob was not LF: {blob:?}"
    );
    let work = fs::read(world.a.join("Packages").join("manifest.json")).unwrap();
    assert!(
        !work.contains(&b'\r'),
        "new manifest worktree was not refreshed to LF: {work:?}"
    );
    let status = git(&world.a, &["status", "--porcelain=v1"]);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        !text.contains("Packages/manifest.json"),
        "new manifest stayed dirty after the LF refresh: {text}"
    );
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
}

#[test]
fn failed_operations_leave_the_worktree_and_head_unchanged() {
    let world = World::pushed();
    let head = rev(&world.a, "HEAD");
    fs::write(world.a.join("disk.txt"), b"disk-keep\n").unwrap();
    let engine = Engine::open(
        &world.a,
        EngineOptions::new(&world.url, ID_A, "pc-a")
            .disk_margin_bytes(u64::MAX)
            .engine_lock(false),
    )
    .unwrap();
    let err = engine.push().unwrap_err();
    assert!(err.to_string().contains("disk"), "{err}");
    assert_eq!(fs::read(world.a.join("disk.txt")).unwrap(), b"disk-keep\n");
    assert_eq!(rev(&world.a, "HEAD"), head);
    assert!(git_ok(&world.a, &["status", "--porcelain=v1"]).contains("disk.txt"));
    fs::remove_file(world.a.join("disk.txt")).unwrap();

    fs::write(world.a.join("Assets").join("nometa.txt"), b"meta-keep\n").unwrap();
    let err = world.push_a_err();
    assert!(
        err.to_string().contains("missing-meta") || err.to_string().contains("integrity"),
        "{err}"
    );
    assert_eq!(
        fs::read(world.a.join("Assets").join("nometa.txt")).unwrap(),
        b"meta-keep\n"
    );
    assert_eq!(rev(&world.a, "HEAD"), head);
    let listed = git_ok(&world.a, &["ls-files", "--", "Assets/nometa.txt"]);
    assert!(listed.is_empty(), "{listed}");
    fs::remove_file(world.a.join("Assets").join("nometa.txt")).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("note.txt", world.a.join("Assets").join("link.txt")).unwrap();
        let err = world.push_a_err();
        assert!(
            err.to_string().contains("symlink") || err.to_string().contains("integrity"),
            "{err}"
        );
        assert!(world.a.join("Assets").join("link.txt").exists());
        assert_eq!(rev(&world.a, "HEAD"), head);
        let _ = fs::remove_file(world.a.join("Assets").join("link.txt"));
    }
}

#[test]
fn engine_lock_rejects_a_second_caller_without_writing_state() {
    let world = World::pushed();
    let state = world.a.join(".git").join("vcc-git-sync").join("state.json");
    let journal = world
        .a
        .join(".git")
        .join("vcc-git-sync")
        .join("journal.json");
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&journal);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let path = world.a.clone();
    let entered_thread = Arc::clone(&entered);
    let release_thread = Arc::clone(&release);
    let worker = thread::spawn(move || {
        occupy_engine_lock(&path, entered_thread, release_thread).unwrap();
    });
    entered.wait();
    let err = world.engine(&world.a, "pc-a", ID_A).status().unwrap_err();
    assert!(matches!(err, Error::Busy), "{err}");
    assert!(err.to_string().contains("別の同期処理が実行中"));
    assert!(!journal.exists());
    release.wait();
    worker.join().unwrap();
    let report = world.engine(&world.a, "pc-a", ID_A).status().unwrap();
    assert_eq!(report.phase, "synced", "{report:?}");
}

#[test]
fn unmarked_checkout_is_refused() {
    let tmp = Temp::new();
    let dir = tmp.path().join("plain");
    write_project(&dir);
    init_repository(&dir).unwrap();
    let err = Engine::open(
        &dir,
        EngineOptions::new("file:///tmp/unused", ID_A, "pc-a").disk_margin_bytes(0),
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("sandbox"), "{err}");
}

#[test]
fn launch_starts_unity_only_when_the_project_is_ready() {
    let world = World::pushed();
    let stub = unity_stub(world.tmp.path());
    fs::write(
        world.a.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 0\n",
    )
    .unwrap();
    let blocked = launch(&world, &stub);
    assert!(!blocked.ready_to_launch, "{blocked:?}");
    assert!(
        messages_contain(&blocked, "unity: not started"),
        "{blocked:?}"
    );
    assert!(blocked.integrity_blocking, "{blocked:?}");
    assert!(!world.tmp.path().join("launched.txt").exists());
    assert!(
        fs::read_to_string(world.a.join("ProjectSettings").join("EditorSettings.asset"))
            .unwrap()
            .contains("m_SerializationMode: 0")
    );
    assert!(git_ok(
        &world.a,
        &["show", "HEAD:ProjectSettings/EditorSettings.asset"]
    )
    .contains("m_SerializationMode: 0"));

    fs::write(
        world.a.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 2\n",
    )
    .unwrap();
    let started = launch(&world, &stub);
    assert!(started.ready_to_launch, "{started:?}");
    assert!(messages_contain(&started, "unity started"), "{started:?}");
    let launched = fs::read_to_string(world.tmp.path().join("launched.txt")).unwrap();
    assert!(launched.contains("-projectPath"), "{launched}");
    assert!(
        launched.contains("pc-a") || launched.contains(&world.a.display().to_string()),
        "{launched}"
    );
}

/// The resident app does not wait for the editor to exit (it runs until it
/// is closed), but a launcher that fails at once is still an error.
#[test]
fn a_detached_launch_returns_while_the_editor_runs_and_reports_a_failed_start() {
    let world = World::pushed();
    let (editor, failing) = detached_editor_stubs(world.tmp.path());
    // Dropped before `world`, so a failed assertion still stops the editor.
    let _stop = StopEditors(world.tmp.path().to_path_buf());
    let detached = |exe: &Path| {
        Engine::open(
            &world.a,
            EngineOptions::new(&world.url, ID_A, "pc-a")
                .disk_margin_bytes(0)
                .vrc_get(world.missing_vrc().display().to_string())
                .unity_exe(exe)
                .detach_unity(true)
                .engine_lock(false),
        )
        .unwrap()
        .launch()
    };
    let report = detached(&editor).unwrap();
    // The editor writes `launched.txt` as soon as it starts. The sync before
    // it can take a while on a loaded machine, so only the time after the
    // editor started is bounded. A launch that waited would take 60 seconds
    // and find the editor gone.
    let launched_at = fs::metadata(world.tmp.path().join("launched.txt"))
        .and_then(|meta| meta.modified())
        .unwrap();
    let since_start = SystemTime::now()
        .duration_since(launched_at)
        .unwrap_or_default();
    assert!(report.ready_to_launch, "{report:?}");
    assert!(
        since_start < std::time::Duration::from_secs(30),
        "waited for the editor to exit ({since_start:?} after it started)"
    );
    assert!(
        !running_editors(world.tmp.path()).is_empty(),
        "the editor should still be running"
    );
    let launched = fs::read_to_string(world.tmp.path().join("launched.txt")).unwrap();
    assert!(launched.contains("-projectPath"), "{launched}");
    assert!(launched.contains("pc-a"), "{launched}");
    // The engine lock is released while the editor keeps running.
    let next = world.engine(&world.a, "pc-a", ID_A).status();
    assert!(next.is_ok(), "{:?}", next.err());
    let left = stop_editors(world.tmp.path());
    assert!(left.is_empty(), "editor processes left: {left:?}");

    let err = detached(&failing).unwrap_err().to_string();
    assert!(err.contains("unity launcher exited"), "{err}");
}

/// An editor that writes its arguments and keeps running for 60 seconds,
/// and a launcher that fails at once.
fn detached_editor_stubs(dir: &Path) -> (PathBuf, PathBuf) {
    let script = |name: &str, body: &str| {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    };
    if cfg!(windows) {
        // The PowerShell command line names this folder, so the cleanup
        // below finds both cmd.exe and the PowerShell it started.
        (
            script(
                "editor.cmd",
                "@echo off\r\necho %*> \"%~dp0launched.txt\"\r\n\
                 powershell -NoProfile -NonInteractive -Command \
                 \"Set-Content -LiteralPath '%~dp0editor.pid' -Value $PID; Start-Sleep 60\"\r\n",
            ),
            script("failing.cmd", "@echo off\r\nexit /b 3\r\n"),
        )
    } else {
        (
            script(
                "editor.sh",
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/launched.txt\"\n\
                 echo $$ > \"$(dirname \"$0\")/editor.pid\"\nexec sleep 60\n",
            ),
            script("failing.sh", "#!/bin/sh\nexit 3\n"),
        )
    }
}

/// Processes of the fake editor in `dir` that are still running.
#[cfg(windows)]
fn running_editors(dir: &Path) -> Vec<u32> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | Where-Object { $_.ProcessId -ne $PID -and \
             $_.CommandLine -and $_.CommandLine.IndexOf($env:VCC_GIT_SYNC_EDITOR_DIR, \
             [StringComparison]::OrdinalIgnoreCase) -ge 0 } | ForEach-Object { $_.ProcessId }",
        ])
        .env("VCC_GIT_SYNC_EDITOR_DIR", dir)
        .output()
        .unwrap();
    // Not asserted while a failed test is unwinding through `StopEditors`.
    if !output.status.success() && !thread::panicking() {
        panic!("process listing failed: {output:?}");
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

#[cfg(unix)]
fn running_editors(dir: &Path) -> Vec<u32> {
    let Ok(text) = fs::read_to_string(dir.join("editor.pid")) else {
        return Vec::new();
    };
    text.split_whitespace()
        .filter_map(|pid| pid.parse::<u32>().ok())
        .filter(|pid| {
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
        .collect()
}

fn kill_editor(pid: u32) {
    let pid = pid.to_string();
    let _ = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid])
            .output()
    } else {
        Command::new("kill").args(["-KILL", &pid]).output()
    };
}

/// Stops the fake editor and returns the processes that are still running
/// after ten seconds (empty when everything is gone).
fn stop_editors(dir: &Path) -> Vec<u32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let left = running_editors(dir);
        if left.is_empty() || std::time::Instant::now() >= deadline {
            return left;
        }
        for pid in &left {
            kill_editor(*pid);
        }
        thread::sleep(std::time::Duration::from_millis(200));
    }
}

struct StopEditors(PathBuf);

impl Drop for StopEditors {
    fn drop(&mut self) {
        let _ = stop_editors(&self.0);
    }
}

fn launch(world: &World, stub: &Path) -> EngineReport {
    Engine::open(
        &world.a,
        EngineOptions::new(&world.url, ID_A, "pc-a")
            .disk_margin_bytes(0)
            .vrc_get(world.missing_vrc().display().to_string())
            .unity_exe(stub)
            .engine_lock(false),
    )
    .unwrap()
    .launch()
    .unwrap()
}

fn unity_stub(dir: &Path) -> PathBuf {
    let path = dir.join(if cfg!(windows) {
        "unity.cmd"
    } else {
        "unity.sh"
    });
    if cfg!(windows) {
        fs::write(
            &path,
            "@echo off\r\necho %*> \"%~dp0launched.txt\"\r\nexit /b 0\r\n",
        )
        .unwrap();
    } else {
        fs::write(
            &path,
            "#!/bin/sh\nprintf '%s\n' \"$@\" > \"$(dirname \"$0\")/launched.txt\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
    }
    path
}

impl World {
    fn push_a_err(&self) -> Error {
        self.engine(&self.a, "pc-a", ID_A).push().unwrap_err()
    }
}

#[test]
fn unity_ignored_assets_do_not_need_meta_but_real_assets_still_do() {
    let world = World::new();
    fs::write(world.a.join("Assets").join("real.txt"), b"needs-meta\n").unwrap();
    let err = world.push_a_err();
    assert!(
        err.to_string().contains("missing-meta: Assets/real.txt"),
        "{err}"
    );
    fs::remove_file(world.a.join("Assets").join("real.txt")).unwrap();

    fs::write(world.a.join("Assets").join(".gitkeep"), b"").unwrap();
    fs::create_dir_all(world.a.join("Assets").join(".hidden")).unwrap();
    fs::write(
        world.a.join("Assets").join(".hidden").join("note.txt"),
        b"hidden\n",
    )
    .unwrap();
    fs::create_dir_all(world.a.join("Assets").join("backup~").join("nested")).unwrap();
    fs::write(
        world
            .a
            .join("Assets")
            .join("backup~")
            .join("nested")
            .join("file.txt"),
        b"tilde\n",
    )
    .unwrap();
    fs::create_dir_all(world.a.join("Assets").join("CVS")).unwrap();
    fs::write(
        world.a.join("Assets").join("CVS").join("keep.txt"),
        b"cvs\n",
    )
    .unwrap();
    fs::write(world.a.join("Assets").join("scratch.tmp"), b"tmp\n").unwrap();
    // The project gitignore skips *.tmp. Force it into the index so the
    // missing-meta rule is what decides, not the ignore rule.
    git_ok(&world.a, &["add", "-f", "--", "Assets/scratch.tmp"]);

    let pushed = world.push_a();
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
    assert!(pushed.pushed, "{pushed:?}");
    for spec in [
        "HEAD:Assets/.gitkeep",
        "HEAD:Assets/.hidden/note.txt",
        "HEAD:Assets/backup~/nested/file.txt",
        "HEAD:Assets/CVS/keep.txt",
        "HEAD:Assets/scratch.tmp",
    ] {
        assert!(
            git(&world.a, &["cat-file", "-e", spec]).status.success(),
            "{spec} was not committed"
        );
    }
}

#[test]
fn head_on_master_names_the_required_bare_init() {
    let tmp = Temp::new();
    let source = tmp.path().join("source");
    write_project(&source);
    let dest = tmp.path().join("pc");
    sandbox_copy(&source, Some(&dest)).unwrap();
    let init = Command::new("git")
        .current_dir(&dest)
        .args(["init", "-b", "master"])
        .status()
        .unwrap();
    assert!(init.success());
    let err = Engine::open(
        &dest,
        EngineOptions::new("file:///tmp/unused.git", ID_A, "pc-a")
            .disk_margin_bytes(0)
            .engine_lock(false),
    )
    .unwrap()
    .push()
    .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("refs/heads/master"), "{text}");
    assert!(text.contains("git init --bare -b main"), "{text}");
}

#[test]
fn empty_remote_pull_does_nothing_and_push_is_the_first_send() {
    let tmp = Temp::new();
    let bare = tmp.path().join("empty.git");
    git_init_bare(&bare);
    let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
    let dest = tmp.path().join("clone");
    let cloned = Command::new("git")
        .current_dir(tmp.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["clone", &url, "clone"])
        .output()
        .unwrap();
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    mark_existing_sandbox(&dest, &bare).unwrap();
    let engine = Engine::open(
        &dest,
        EngineOptions::new(&url, ID_A, "pc-a")
            .disk_margin_bytes(0)
            .engine_lock(true),
    )
    .unwrap();

    let pulled = engine.pull().unwrap();
    assert_eq!(pulled.phase, "no-remote-main", "{pulled:?}");
    assert!(
        messages_contain(
            &pulled,
            "リモートに main がまだ無い。pull は何もしない。初回の送信は push。"
        ),
        "{pulled:?}"
    );
    assert!(pulled.head.is_none(), "{pulled:?}");
    assert!(bare_rev(&bare).is_none());
    assert!(pulled.steps.is_empty(), "{pulled:?}");

    let idle = engine.push().unwrap();
    assert_eq!(idle.phase, "no-remote-main", "{idle:?}");
    assert!(
        messages_contain(&idle, "リモートに main がまだ無い。送る commit も無い。"),
        "{idle:?}"
    );
    assert!(bare_rev(&bare).is_none());

    fs::write(dest.join("keep.txt"), b"keep\n").unwrap();
    let still = engine.pull().unwrap();
    assert_eq!(still.phase, "no-remote-main", "{still:?}");
    assert!(
        messages_contain(&still, "未コミットの変更はそのまま残す。"),
        "{still:?}"
    );
    assert!(still.head.is_none(), "{still:?}");
    assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"keep\n");
    assert!(git_ok(&dest, &["status", "--porcelain=v1"]).contains("keep.txt"));

    Repo::open(&dest).unwrap().commit_all("local only").unwrap();
    let waiting = engine.pull().unwrap();
    assert_eq!(waiting.phase, "no-remote-main", "{waiting:?}");
    assert_eq!(waiting.unpushed, 1, "{waiting:?}");
    assert!(
        messages_contain(&waiting, "未送信の commit が 1 件ある。"),
        "{waiting:?}"
    );
    assert!(bare_rev(&bare).is_none());

    let sent = engine.push().unwrap();
    assert!(sent.pushed, "{sent:?}");
    assert_eq!(sent.phase, "synced", "{sent:?}");
    assert_eq!(sent.unpushed, 0, "{sent:?}");
    assert!(
        messages_contain(
            &sent,
            "リモートに main がまだ無い。初回の push として送る。"
        ),
        "{sent:?}"
    );
    assert_eq!(bare_rev(&bare).as_deref(), sent.head.as_deref());
    let listed = Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["cat-file", "-e", "refs/heads/main:keep.txt"])
        .status()
        .unwrap();
    assert!(listed.success());
    assert_no_lock(&url);
}

fn write_package(dir: &Path, name: &str, version: &str, body: &str) {
    fs::create_dir_all(dir.join("Runtime")).unwrap();
    fs::write(
        dir.join("package.json"),
        format!("{{\"name\":\"{name}\",\"version\":\"{version}\"}}\n"),
    )
    .unwrap();
    fs::write(dir.join("Runtime").join("Marker.cs"), format!("{body}\n")).unwrap();
}

fn advance(world: &World) {
    fs::write(world.a.join("pic.png"), b"png-bytes-changed").unwrap();
    fs::write(world.a.join("remote-change.txt"), b"changed\n").unwrap();
    fs::write(
        world.a.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{\"com.example.needed\":{\"version\":\"1.0.0\",\"dependencies\":{}}}}\n",
    )
    .unwrap();
    let pushed = world.push_a();
    assert!(pushed.pushed, "{pushed:?}");
}

struct Pulled {
    path: PathBuf,
    report: EngineReport,
}

fn pull_existing(path: PathBuf, world: &World, vrc: &Path, step: &str) -> Pulled {
    let report = engine_with_vrc(world, &path, vrc, Some(step))
        .pull()
        .unwrap();
    Pulled { path, report }
}
