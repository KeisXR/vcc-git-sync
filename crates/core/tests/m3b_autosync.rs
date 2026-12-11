// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M3b end to end: two PCs (PC-A, PC-B) as two clones of one temporary bare
//! repository. [`ProjectSyncer`] is driven with a simulated clock, so debounce,
//! the pull interval, and retry never sleep. One test runs the real file
//! watcher and worker thread. Nothing here writes outside the temp directory
//! and no real Forgejo server is contacted.

mod common;

use std::fs;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vcc_git_sync::autosync::{
    AnnouncedNotices, AutoSettings, NoticeKind, ProjectSyncer, SessionTiming, SyncHub, SyncNotice,
    Tick, WAIT_LAUNCH_CANCELLED_TEXT,
};
use vcc_git_sync::conflict::{self, Choice, Take};
use vcc_git_sync::engine::{Engine, EngineOptions};
use vcc_git_sync::git_ops::{init_repository, LockIdentity, Repo};
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};

const ID_A: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";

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
            "vcc-git-sync-m3b-{}-{nanos}-{n}",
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

struct World {
    tmp: Temp,
    url: String,
    bare: PathBuf,
    a: PathBuf,
    b: PathBuf,
}

impl World {
    /// A copy of the template, see `create`.
    fn new() -> Self {
        static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
        let template = TEMPLATE.get_or_init(|| {
            common::build_template("m3b-autosync", |root| {
                let _world = ManuallyDrop::new(Self::create(Temp {
                    path: root.to_path_buf(),
                }));
            })
        });
        let tmp = Temp::new();
        common::instantiate(
            template,
            &tmp.path,
            "remote.git",
            &[("pc-a", "source"), ("pc-b", "remote.git")],
        );
        let bare = tmp.path.join("remote.git");
        let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
        let a = tmp.path.join("pc-a");
        let b = tmp.path.join("pc-b");
        Self {
            tmp,
            url,
            bare,
            a,
            b,
        }
    }

    /// PC-A pushes the first commit, then PC-B clones it.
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
        let first = Engine::open(&a, options(&tmp, &url, ID_A, "pc-a"))
            .unwrap()
            .push()
            .unwrap();
        assert_eq!(first.phase, "synced", "{first:?}");
        let b = tmp.path.join("pc-b");
        let output = Command::new("git")
            .current_dir(&tmp.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["clone", &url, "pc-b"])
            .output()
            .unwrap();
        assert!(output.status.success());
        git(&b, &["remote", "set-url", "origin", &url]);
        mark_existing_sandbox(&b, &bare).unwrap();
        Self {
            tmp,
            url,
            bare,
            a,
            b,
        }
    }

    fn options(&self, id: &str, host: &str) -> EngineOptions {
        options(&self.tmp, &self.url, id, host)
    }

    fn syncer(&self, path: &Path, id: &str, host: &str, now: Instant) -> ProjectSyncer {
        ProjectSyncer::new(path, self.options(id, host), settings(), now).unwrap()
    }

    fn engine(&self, path: &Path, id: &str, host: &str) -> Engine {
        Engine::open(path, self.options(id, host)).unwrap()
    }
}

fn options(tmp: &Temp, url: &str, id: &str, host: &str) -> EngineOptions {
    EngineOptions::new(url, id, host)
        .disk_margin_bytes(0)
        .vrc_get(tmp.path.join("missing-vrc-get").display().to_string())
}

/// debounce 10 s, pull every 60 s, retry after 30 s.
fn settings() -> AutoSettings {
    AutoSettings {
        debounce_seconds: 10,
        pull_interval_seconds: 60,
        retry_seconds: 30,
        ..AutoSettings::default()
    }
}

/// Unity needs a `.meta` beside every asset, and the engine refuses to commit without one.
fn put(dir: &Path, name: &str, body: &str) {
    let file = dir.join("Assets").join(name);
    fs::write(&file, body).unwrap();
    fs::write(
        dir.join("Assets").join(format!("{name}.meta")),
        format!("guid: {}\n", fake_guid(name)),
    )
    .unwrap();
}

/// A GUID made from `name` (32 hex digits, like Unity writes).
fn fake_guid(name: &str) -> String {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for byte in name.bytes() {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    format!("{hash:032x}")
}

fn at(base: Instant, secs: u64) -> Instant {
    base + Duration::from_secs(secs)
}

fn remote_lock(url: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["ls-remote", url, "refs/vcc-git-sync/lock"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace().next().map(str::to_string)
}

fn bare_has(bare: &Path, spec: &str) -> bool {
    Command::new("git")
        .current_dir(bare)
        .args(["cat-file", "-e", spec])
        .output()
        .unwrap()
        .status
        .success()
}

fn bare_show(bare: &Path, spec: &str) -> String {
    git_ok(bare, &["show", spec])
}

fn kinds(tick: &Tick) -> Vec<NoticeKind> {
    tick.notices.iter().map(|n| n.kind).collect()
}

/// Settle the first (initial) cycle of a syncer so later ticks start clean.
fn settle(syncer: &mut ProjectSyncer, base: Instant, secs: u64) {
    let tick = syncer.tick(at(base, secs));
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert_eq!(syncer.status().phase, "synced", "{:?}", syncer.status());
}

#[test]
fn independent_identical_setup_commits_converge_on_push_and_pull() {
    for via_pull in [false, true] {
        let w = World::new();
        // Two fresh peers independently make the same ignore/EOL correction.
        for path in [&w.a, &w.b] {
            let ignore = path.join(".gitignore");
            let mut text = fs::read_to_string(&ignore).unwrap();
            text.push_str("\n# identical first-run correction\n");
            fs::write(ignore, text).unwrap();
            put(path, "identical.txt", "same content\n");
            fs::write(
                path.join("Packages/vpm-manifest.json"),
                "{\"locked\":{}}\r\n",
            )
            .unwrap();
        }
        let a = w.engine(&w.a, ID_A, "pc-a").push().unwrap();
        assert_eq!(a.phase, "synced", "{a:?}");
        let expected = git_ok(&w.a, &["rev-parse", "HEAD"]);
        let b = w.engine(&w.b, ID_B, "pc-b");
        let report = if via_pull { b.pull() } else { b.push() }.unwrap();
        assert_eq!(report.phase, "synced", "{report:?}");
        assert!(
            report.steps.iter().any(|s| s == "identical-tree"),
            "{report:?}"
        );
        assert!(report.conflict_branch.is_none(), "{report:?}");
        assert!(!report.pushed, "no merge commit or main push is needed");
        assert_eq!(git_ok(&w.b, &["rev-parse", "HEAD"]), expected);
        assert_eq!(git_ok(&w.b, &["status", "--porcelain=v1"]), "");
        assert!(remote_lock(&w.url).is_none());
        assert_eq!(b.status().unwrap().phase, "synced");
    }
}

#[test]
fn auto_commit_counts_the_final_index_after_preparation() {
    let w = World::new();
    // Preparation recreates this file exactly as HEAD: it must not be counted
    // as a deletion. Added assets and deleted paths must each be counted once.
    fs::remove_file(w.a.join(".gitignore")).unwrap();
    put(&w.a, "new.txt", "new\n");
    fs::remove_file(w.a.join("Assets/note.txt")).unwrap();
    fs::remove_file(w.a.join("Assets/note.txt.meta")).unwrap();
    let report = w.engine(&w.a, ID_A, "pc-a").push().unwrap();
    assert_eq!(report.phase, "synced", "{report:?}");
    let subject = git_ok(&w.a, &["log", "-1", "--format=%s"]);
    assert!(subject.contains("(+2/-2 files)"), "{subject}");
    let diff = git_ok(
        &w.a,
        &["diff-tree", "--no-commit-id", "--name-status", "-r", "HEAD"],
    );
    assert_eq!(diff.lines().count(), 4, "{diff}");
}

#[test]
fn auto_commit_push_then_the_other_pc_pulls() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    put(&w.a, "auto.txt", "from A\n");
    a.mark_dirty(at(t0, 20));
    let early = a.tick(at(t0, 25));
    assert!(early.ran.is_empty(), "debounce must hold: {early:?}");
    assert_eq!(a.status().state, "waiting");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/auto.txt"));

    // A second save restarts the quiet timer.
    a.mark_dirty(at(t0, 28));
    assert!(a.tick(at(t0, 35)).ran.is_empty());
    let sent = a.tick(at(t0, 39));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(sent.notices.is_empty(), "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/auto.txt"));
    assert!(remote_lock(&w.url).is_none(), "lock must be released");

    // B's pull is not due until 60 s after its first cycle.
    assert!(b.tick(at(t0, 60)).ran.is_empty());
    let pulled = b.tick(at(t0, 72));
    assert_eq!(pulled.ran, vec!["pull"], "{pulled:?}");
    assert_eq!(
        fs::read_to_string(w.b.join("Assets").join("auto.txt")).unwrap(),
        "from A\n"
    );
    assert_eq!(b.status().state, "idle");
}

#[test]
fn a_new_syncer_runs_its_first_cycle_at_once_unless_something_was_saved() {
    let w = World::new();
    let t0 = Instant::now();
    // Switching on, saving the settings and starting the app all make a new
    // syncer. With nothing saved, it must not show "waiting" for a save.
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let first = a.tick(t0);
    assert_eq!(first.ran, vec!["push"], "{first:?}");
    assert_eq!(a.status().state, "idle", "{:?}", a.status());
    assert_eq!(a.status().phase, "synced", "{:?}", a.status());

    // Work left uncommitted while the app was off still waits for the
    // quiet time, in case the editor is still saving.
    put(
        &w.b,
        "before-start.txt",
        "saved earlier
",
    );
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    let early = b.tick(at(t0, 1));
    assert!(early.ran.is_empty(), "{early:?}");
    assert_eq!(b.status().state, "waiting");
    let sent = b.tick(at(t0, 11));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/before-start.txt"));
}

#[test]
fn a_pull_waits_while_changes_wait_for_their_push() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    put(&w.a, "one.txt", "1\n");
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);

    // B only touches a file (no content change) and its pull comes due
    // while the debounce runs.
    b.mark_dirty(at(t0, 70));
    let tick = b.tick(at(t0, 75));
    assert!(tick.ran.is_empty(), "no pull during the debounce: {tick:?}");
    assert!(!w.b.join("Assets").join("one.txt").exists());
    // After the quiet time, push finds the remote ahead and takes it.
    let tick = b.tick(at(t0, 81));
    assert_eq!(tick.ran, vec!["push", "pull"], "{tick:?}");
    assert!(tick.notices.is_empty(), "{tick:?}");
    assert_eq!(b.status().phase, "synced", "{:?}", b.status());
    assert!(w.b.join("Assets").join("one.txt").exists());
}

#[test]
fn unity_open_blocks_pull_commit_and_push_until_it_closes() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    put(&w.a, "from-a.txt", "a\n");
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);

    // Unity opens on B (the lockfile is how the engine itself detects it).
    fs::create_dir_all(w.b.join("Temp")).unwrap();
    fs::write(w.b.join("Temp").join("UnityLockfile"), "").unwrap();
    let head = git_ok(&w.b, &["rev-parse", "HEAD"]);
    let held = b.tick(at(t0, 100));
    assert!(held.ran.is_empty(), "no pull while Unity is open: {held:?}");
    assert!(held.notices.is_empty());
    assert_eq!(b.status().state, "unity-running");
    assert_eq!(git_ok(&w.b, &["rev-parse", "HEAD"]), head);
    assert!(!w.b.join("Assets").join("from-a.txt").exists());

    // Unity touches a file but nothing really changed. Still nothing runs.
    b.mark_dirty(at(t0, 110));
    assert!(b.tick(at(t0, 200)).ran.is_empty());
    assert_eq!(git_ok(&w.b, &["rev-parse", "HEAD"]), head);

    // Unity closes. The next tick counts as a change; after the quiet time
    // the pending pull happens through the push path.
    fs::remove_file(w.b.join("Temp").join("UnityLockfile")).unwrap();
    assert!(b.tick(at(t0, 210)).ran.is_empty());
    let sent = b.tick(at(t0, 221));
    assert_eq!(sent.ran, vec!["push", "pull"], "{sent:?}");
    assert!(w.b.join("Assets").join("from-a.txt").exists());

    // The next Unity session writes a file. It is held, then sent after close.
    fs::write(w.b.join("Temp").join("UnityLockfile"), "").unwrap();
    put(&w.b, "from-unity.txt", "u\n");
    b.mark_dirty(at(t0, 230));
    assert!(b.tick(at(t0, 400)).ran.is_empty());
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/from-unity.txt"));
    fs::remove_file(w.b.join("Temp").join("UnityLockfile")).unwrap();
    b.tick(at(t0, 401));
    let sent = b.tick(at(t0, 412));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/from-unity.txt"));
}

#[test]
fn a_probe_that_reports_unity_also_blocks() {
    let w = World::new();
    let t0 = Instant::now();
    let running = Arc::new(Mutex::new(true));
    let flag = running.clone();
    let opts = w
        .options(ID_B, "pc-b")
        .unity_probe(Arc::new(move |_| *flag.lock().unwrap()));
    let mut b = ProjectSyncer::new(&w.b, opts, settings(), t0).unwrap();
    assert!(b.tick(at(t0, 30)).ran.is_empty());
    assert_eq!(b.status().state, "unity-running");
    *running.lock().unwrap() = false;
    b.tick(at(t0, 31));
    assert_eq!(b.tick(at(t0, 45)).ran, vec!["push"]);
}

#[test]
fn a_conflict_pauses_notifies_once_and_resolves_per_file() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    let note = |dir: &Path| dir.join("Assets").join("note.txt");
    fs::write(note(&w.a), "note from A\n").unwrap();
    put(&w.a, "a-only.txt", "only a\n");
    fs::write(note(&w.b), "note from B\nplus a longer line\n").unwrap();
    put(&w.b, "b-only.txt", "only b\n");
    a.mark_dirty(at(t0, 20));
    assert_eq!(a.tick(at(t0, 31)).ran, vec!["push"]);
    b.mark_dirty(at(t0, 32));
    let hit = b.tick(at(t0, 43));
    assert_eq!(kinds(&hit), vec![NoticeKind::Conflict], "{hit:?}");
    assert!(b.is_paused());
    assert_eq!(b.status().state, "paused-conflict");
    assert!(hit.notices[0].message.contains("ファイルごと"));

    // Nothing more happens, and no second notice, while paused.
    for secs in [60, 120, 400] {
        let tick = b.tick(at(t0, secs));
        assert!(tick.notices.is_empty(), "{tick:?}");
    }
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/b-only.txt"));

    // The screen's view: who, when, which commit, what kind, how big.
    let engine = w.engine(&w.b, ID_B, "pc-b");
    let view = conflict::view(&engine).unwrap();
    assert_eq!(view.phase, "paused-conflict");
    assert_eq!(view.conflict_count, 1, "{view:?}");
    let by = |path: &str| {
        view.files
            .iter()
            .find(|f| f.file.path == path)
            .unwrap_or_else(|| panic!("{path} missing in {view:?}"))
    };
    let both = by("Assets/note.txt");
    assert!(both.file.conflict);
    assert_eq!(both.default_take, None);
    let (local, remote) = (
        both.file.local.as_ref().unwrap(),
        both.file.remote.as_ref().unwrap(),
    );
    assert_eq!(local.host, "pc-b");
    assert_eq!(remote.host, "pc-a");
    assert_eq!(local.kind, "変更");
    assert_eq!(remote.kind, "変更");
    assert_eq!(
        local.size,
        Some("note from B\nplus a longer line\n".len() as u64)
    );
    assert_eq!(remote.size, Some("note from A\n".len() as u64));
    assert!(local.mtime.is_some());
    assert!(!local.commit.is_empty() && !remote.commit.is_empty());
    assert!(!local.committed_at.is_empty() && !remote.committed_at.is_empty());
    assert_eq!(
        by("Assets/a-only.txt").default_take.as_deref(),
        Some("remote")
    );
    assert_eq!(
        by("Assets/b-only.txt").default_take.as_deref(),
        Some("local")
    );
    // Preview did not touch the worktree.
    assert_eq!(
        fs::read_to_string(note(&w.b)).unwrap(),
        "note from B\nplus a longer line\n"
    );

    // A choice is required for the file that both sides changed.
    let refused = conflict::apply(&engine, &[]);
    assert!(refused.is_err(), "{refused:?}");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/b-only.txt"));

    let applied = conflict::apply(
        &engine,
        &[Choice {
            path: "Assets/note.txt".to_string(),
            take: Take::Remote,
        }],
    )
    .unwrap();
    assert!(applied.pushed, "{applied:?}");
    assert_eq!(fs::read_to_string(note(&w.b)).unwrap(), "note from A\n");
    assert!(w.b.join("Assets").join("a-only.txt").exists());
    assert!(w.b.join("Assets").join("b-only.txt").exists());
    assert_eq!(
        bare_show(&w.bare, "refs/heads/main:Assets/note.txt"),
        "note from A"
    );
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/b-only.txt"));
    // The side that was not adopted is still reachable on the saved branch.
    let branch = view.branch.clone().expect("conflict branch");
    assert!(bare_show(&w.bare, &format!("{branch}:Assets/note.txt")).contains("note from"));

    b.resolved(at(t0, 500));
    assert!(!b.is_paused());
    let next = a.tick(at(t0, 120));
    assert_eq!(next.ran, vec!["pull"], "{next:?}");
    assert_eq!(fs::read_to_string(note(&w.a)).unwrap(), "note from A\n");
    assert!(w.a.join("Assets").join("b-only.txt").exists());
}

#[test]
fn a_foreign_lock_keeps_the_change_local_and_retries_after_it_frees() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    // PC-A holds the lock (it is editing).
    let holder = Repo::open(&w.a).unwrap();
    let handle = holder
        .acquire_lock(&w.url, &LockIdentity::new(ID_A, "pc-a"))
        .unwrap();
    let main_before = bare_show(&w.bare, "refs/heads/main:Assets/note.txt");

    put(&w.b, "b.txt", "b\n");
    b.mark_dirty(at(t0, 20));
    let blocked = b.tick(at(t0, 31));
    assert_eq!(kinds(&blocked), vec![NoticeKind::Lock], "{blocked:?}");
    assert_eq!(b.status().state, "locked");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/b.txt"));
    assert!(w.b.join("Assets").join("b.txt").exists());
    assert_eq!(
        bare_show(&w.bare, "refs/heads/main:Assets/note.txt"),
        main_before
    );

    // Still locked on the retry: no second notice.
    b.mark_dirty(at(t0, 40));
    let again = b.tick(at(t0, 75));
    assert!(again.notices.is_empty(), "{again:?}");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/b.txt"));

    holder
        .release_lock(&w.url, &LockIdentity::new(ID_A, "pc-a"), &handle.oid)
        .unwrap();
    b.mark_dirty(at(t0, 80));
    let sent = b.tick(at(t0, 150));
    assert!(sent.ran.contains(&"push".to_string()), "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/b.txt"));
    assert_eq!(b.status().state, "idle");
}

#[test]
fn offline_keeps_the_commit_notifies_once_and_sends_after_reconnect() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut b, t0, 11);

    let hidden = w.tmp.path.join("remote-hidden.git");
    fs::rename(&w.bare, &hidden).unwrap();
    put(&w.b, "offline.txt", "keep\n");
    b.mark_dirty(at(t0, 20));
    let down = b.tick(at(t0, 31));
    assert_eq!(kinds(&down), vec![NoticeKind::Offline], "{down:?}");
    assert_eq!(b.status().state, "offline");
    assert_eq!(
        fs::read_to_string(w.b.join("Assets").join("offline.txt")).unwrap(),
        "keep\n"
    );
    let again = b.tick(at(t0, 100));
    assert!(again.notices.is_empty(), "{again:?}");

    fs::rename(&hidden, &w.bare).unwrap();
    b.mark_dirty(at(t0, 110));
    let up = b.tick(at(t0, 130));
    assert!(up.ran.contains(&"push".to_string()), "{up:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/offline.txt"));
    assert_eq!(b.status().state, "idle");
}

#[test]
fn a_broken_packages_manifest_is_sent_and_told_as_sent() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    settle(&mut a, t0, 11);
    fs::write(
        w.a.join("Packages").join("manifest.json"),
        "{\"dependencies\": {\n",
    )
    .unwrap();
    put(&w.a, "with-broken-manifest.txt", "x\n");
    a.mark_dirty(at(t0, 20));
    let tick = a.tick(at(t0, 31));
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert!(bare_has(
        &w.bare,
        "refs/heads/main:Assets/with-broken-manifest.txt"
    ));
    assert_eq!(kinds(&tick), vec![NoticeKind::Error], "{tick:?}");
    let notice = &tick.notices[0];
    assert_eq!(
        notice.title,
        "送信しました（確認が必要です）",
        "{notice:?} {:?}",
        a.status()
    );
    assert!(
        notice.message.starts_with("送信は済んでいます。"),
        "{}",
        notice.message
    );
    assert!(notice.message.contains("Packages のファイルを読めません"));
    assert_eq!(a.status().phase, "sent-resolve-incomplete");
}

#[test]
fn a_failed_pull_with_nothing_to_send_does_not_promise_to_send() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut b, t0, 11);

    let hidden = w.tmp.path.join("remote-hidden.git");
    fs::rename(&w.bare, &hidden).unwrap();
    let down = b.tick(at(t0, 72));
    assert_eq!(down.ran, vec!["pull"], "{down:?}");
    assert_eq!(kinds(&down), vec![NoticeKind::Offline], "{down:?}");
    let text = &down.notices[0].message;
    assert!(text.contains("取得できませんでした"), "{text}");
    assert!(text.contains("送る変更はありません"), "{text}");
    assert!(!text.contains("自動で送ります"), "{text}");
    assert_eq!(b.status().state, "offline");

    // Now something is saved and cannot be sent: that is told separately.
    put(
        &w.b, "kept.txt", "keep
",
    );
    b.mark_dirty(at(t0, 105));
    let unsent = b.tick(at(t0, 116));
    assert_eq!(unsent.ran, vec!["push"], "{unsent:?}");
    assert_eq!(kinds(&unsent), vec![NoticeKind::Offline], "{unsent:?}");
    assert!(
        unsent.notices[0]
            .message
            .contains("つながったら自動で送ります"),
        "{unsent:?}"
    );
    fs::rename(&hidden, &w.bare).unwrap();
}

/// A bare-repo `pre-receive` hook that answers like a server refusing the
/// token, while `deny-auth` exists in the bare repository.
fn install_auth_hook(bare: &Path) {
    let hooks = bare.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join("pre-receive");
    fs::write(
        &path,
        "#!/bin/sh\nif [ -f \"$GIT_DIR/deny-auth\" ] || [ -f ./deny-auth ]; then\n  echo \"fatal: Authentication failed for 'https://alice:tok-secret-value@git.example.test/alice/p.git/'\" >&2\n  exit 1\nfi\nexit 0\n",
    )
    .unwrap();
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

#[test]
fn a_refused_token_is_told_in_plain_words_and_keeps_the_git_text() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut b, t0, 11);

    install_auth_hook(&w.bare);
    fs::write(w.bare.join("deny-auth"), "").unwrap();
    put(&w.b, "auth.txt", "keep\n");
    b.mark_dirty(at(t0, 20));
    let down = b.tick(at(t0, 31));
    assert_eq!(kinds(&down), vec![NoticeKind::Error], "{down:?}");
    let notice = &down.notices[0];
    assert_eq!(notice.title, "サーバーがトークンを受け付けません");
    assert!(
        notice.message.starts_with("トークンが無効か期限切れ"),
        "{}",
        notice.message
    );
    // Git's own text stays as the detail, without the credential.
    assert!(notice.message.contains("\n詳細: "), "{}", notice.message);
    assert!(
        notice.message.contains("Authentication failed"),
        "{}",
        notice.message
    );
    assert!(!notice.message.contains("tok-secret-value"));
    assert_eq!(
        vcc_git_sync::failure_text::without_detail(&notice.message),
        vcc_git_sync::failure_text::FailureCause::AuthRejected.summary()
    );
    assert_eq!(b.status().state, "error");
    assert_eq!(b.status().message, notice.message);
    assert!(w.b.join("Assets").join("auth.txt").exists());

    // Retries go on, but the same cause is not announced again.
    let again = b.tick(at(t0, 100));
    assert!(again.notices.is_empty(), "{again:?}");

    fs::remove_file(w.bare.join("deny-auth")).unwrap();
    b.mark_dirty(at(t0, 110));
    let up = b.tick(at(t0, 140));
    assert!(up.ran.contains(&"push".to_string()), "{up:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/auth.txt"));
    assert_eq!(b.status().state, "idle");
}

#[test]
fn the_syncer_never_bypasses_the_lock() {
    let w = World::new();
    let t0 = Instant::now();
    // Even if the caller asks for the bypass, the syncer turns it off.
    let opts = w
        .options(ID_B, "pc-b")
        .engine_lock(false)
        .allow_locked_push(true);
    let mut b = ProjectSyncer::new(&w.b, opts, settings(), t0).unwrap();
    let holder = Repo::open(&w.a).unwrap();
    holder
        .acquire_lock(&w.url, &LockIdentity::new(ID_A, "pc-a"))
        .unwrap();
    put(&w.b, "x.txt", "x\n");
    b.mark_dirty(at(t0, 1));
    let tick = b.tick(at(t0, 20));
    assert_eq!(kinds(&tick), vec![NoticeKind::Lock], "{tick:?}");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/x.txt"));
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn the_real_watcher_and_worker_thread_sync_two_pcs() {
    let w = World::new();
    let notices: Arc<Mutex<Vec<SyncNotice>>> = Arc::default();
    let sink = notices.clone();
    let tmp_path = w.tmp.path.clone();
    let url = w.url.clone();
    let a_path = w.a.clone();
    let factory: vcc_git_sync::autosync::OptionsFactory = Arc::new(move |path: &Path| {
        let (id, host) = if path == a_path.as_path() {
            (ID_A, "pc-a")
        } else {
            (ID_B, "pc-b")
        };
        Ok(EngineOptions::new(&url, id, host)
            .disk_margin_bytes(0)
            .vrc_get(tmp_path.join("missing-vrc-get").display().to_string()))
    });
    let hub = SyncHub::new(
        AutoSettings {
            debounce_seconds: 1,
            pull_interval_seconds: 2,
            retry_seconds: 2,
            ..AutoSettings::default()
        },
        factory,
        Arc::new(move |notice| sink.lock().unwrap().push(notice)),
    );
    let handle = hub.spawn(Duration::from_millis(200));
    handle.enable(vec![w.a.clone(), w.b.clone()]);

    // Let both initial cycles finish, then save a file on PC-A.
    wait_for("both projects idle", 60, || {
        let st = handle.statuses();
        st.len() == 2 && st.iter().all(|s| s.state == "idle")
    });
    put(&w.a, "watched.txt", "hello\n");
    wait_for("PC-A to push", 60, || {
        bare_has(&w.bare, "refs/heads/main:Assets/watched.txt")
    });
    wait_for("PC-B to pull", 60, || {
        w.b.join("Assets").join("watched.txt").exists()
    });
    assert_eq!(
        fs::read_to_string(w.b.join("Assets").join("watched.txt")).unwrap(),
        "hello\n"
    );
    wait_for("both projects idle after transfer", 60, || {
        let st = handle.statuses();
        st.len() == 2 && st.iter().all(|s| s.state == "idle")
    });
    // Reproduce a checkout/EOL refresh event with unchanged bytes. It must
    // not display a new pending save or reset the debounce after a push.
    fs::write(w.a.join("Assets/watched.txt"), "hello\n").unwrap();
    // Library and Temp changes do not start a push.
    let before = git_ok(&w.bare, &["rev-list", "--count", "refs/heads/main"]);
    fs::create_dir_all(w.a.join("Library")).unwrap();
    fs::write(w.a.join("Library").join("cache.bin"), "x").unwrap();
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(200));
        assert!(handle.statuses().iter().all(|s| s.state == "idle"));
    }
    assert_eq!(
        git_ok(&w.bare, &["rev-list", "--count", "refs/heads/main"]),
        before
    );
    handle.stop();
    assert!(
        notices.lock().unwrap().is_empty(),
        "{:?}",
        notices.lock().unwrap()
    );
    assert!(remote_lock(&w.url).is_none());
}

#[test]
fn settings_round_trip_and_defaults() {
    let tmp = Temp::new();
    let config = tmp.path.join("config.toml");
    assert_eq!(AutoSettings::load(&config), AutoSettings::default());
    let custom = AutoSettings {
        debounce_seconds: 5,
        pull_interval_seconds: 120,
        retry_seconds: 7,
        server_url: "https://forgejo.example.test/".to_string(),
        username: "alice".to_string(),
        clone_root: "/tmp/vcc-git-sync-projects".to_string(),
        unity_path: "/Applications/Unity/Hub/Editor".to_string(),
        plain_http_allowed: vec!["http://forgejo.example.test:3000/".to_string()],
    };
    custom.save(&config).unwrap();
    assert_eq!(AutoSettings::load(&config), custom);
    fs::write(tmp.path.join("settings.json"), "not json").unwrap();
    assert_eq!(AutoSettings::load(&config), AutoSettings::default());
}

#[test]
fn huge_timing_settings_are_clamped_and_do_not_overflow_instant() {
    let tmp = Temp::new();
    let config = tmp.path.join("config.toml");
    fs::write(
        tmp.path.join("settings.json"),
        r#"{"debounce_seconds":18446744073709551615,"pull_interval_seconds":18446744073709551615,"retry_seconds":18446744073709551615}"#,
    )
    .unwrap();
    let settings = AutoSettings::load(&config);
    let week = Duration::from_secs(7 * 24 * 60 * 60);
    assert_eq!(settings.pull_interval(), week);
    assert_eq!(settings.retry(), week);
    assert_eq!(settings.debounce(), week);
    let now = Instant::now();
    let _ = now + settings.pull_interval();
    let _ = now + settings.retry();
    let zero = AutoSettings {
        pull_interval_seconds: 0,
        ..AutoSettings::default()
    };
    assert_eq!(zero.pull_interval(), Duration::from_secs(1));
}

#[test]
fn offline_pull_that_commits_local_edit_reports_kept_for_sending() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut b, t0, 11);

    // Server unreachable with nothing to send: pull-only offline text.
    let hidden = w.tmp.path.join("remote-hidden.git");
    fs::rename(&w.bare, &hidden).unwrap();
    let down = b.tick(at(t0, 72));
    assert_eq!(down.ran, vec!["pull"], "{down:?}");
    assert_eq!(kinds(&down), vec![NoticeKind::Offline], "{down:?}");
    assert!(down.notices[0].message.contains("送る変更はありません"));
    assert!(b.status().message.contains("送る変更はありません"));

    // File saved without mark_dirty: the periodic pull commits it locally and
    // hits the offline fetch. Both the new notice and status.message must now
    // report that the change is kept locally for sending, not that nothing
    // waits to be sent.
    let head_before = git_ok(&w.b, &["rev-parse", "HEAD"]);
    put(&w.b, "offline-pull-commit.txt", "keep\n");
    let committed = b.tick(at(t0, 110));
    assert_eq!(committed.ran, vec!["pull"], "{committed:?}");
    assert_ne!(
        git_ok(&w.b, &["rev-parse", "HEAD"]),
        head_before,
        "local commit was created"
    );
    assert_eq!(b.status().state, "offline");
    assert!(
        b.status().message.contains("変更はこのPCに残してあります")
            && b.status().message.contains("つながったら自動で送ります"),
        "{}",
        b.status().message
    );
    assert_eq!(
        kinds(&committed),
        vec![NoticeKind::Offline],
        "{committed:?}"
    );
    assert!(
        committed.notices[0]
            .message
            .contains("変更はこのPCに残してあります")
            && committed.notices[0]
                .message
                .contains("つながったら自動で送ります"),
        "{committed:?}"
    );

    // A later retry while still offline keeps the kept-for-sending message
    // and does not repeat the notice or regress to pull-only text.
    let retry = b.tick(at(t0, 150));
    assert_eq!(retry.ran, vec!["pull"], "{retry:?}");
    assert!(retry.notices.is_empty(), "{retry:?}");
    assert!(
        b.status().message.contains("変更はこのPCに残してあります"),
        "{}",
        b.status().message
    );

    // Reconnect: the periodic pull sees the unpushed commit and pushes it.
    fs::rename(&hidden, &w.bare).unwrap();
    let up = b.tick(at(t0, 190));
    assert!(up.ran.contains(&"push".to_string()), "{up:?}");
    assert!(bare_has(
        &w.bare,
        "refs/heads/main:Assets/offline-pull-commit.txt"
    ));
    assert_eq!(b.status().state, "idle");
}

#[test]
fn missing_meta_blocks_push_with_plain_japanese_notice_and_detail() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    settle(&mut a, t0, 11);

    // Put a file under Assets/ without its .meta.
    let asset = w.a.join("Assets").join("NoMeta").join("pic.png");
    fs::create_dir_all(asset.parent().unwrap()).unwrap();
    fs::write(&asset, b"raw").unwrap();
    a.mark_dirty(at(t0, 20));
    let tick = a.tick(at(t0, 31));
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/NoMeta/pic.png"));
    assert_eq!(a.status().state, "error");
    assert_eq!(kinds(&tick), vec![NoticeKind::Error], "{tick:?}");
    let notice = &tick.notices[0];
    assert!(
        !notice.message.starts_with("integrity:"),
        "{}",
        notice.message
    );
    assert!(
        notice
            .message
            .contains("Assets/NoMeta/pic.png に .meta がありません"),
        "{}",
        notice.message
    );
    assert!(
        notice.message.contains("Unity でこのプロジェクトを開く"),
        "{}",
        notice.message
    );
    assert!(
        notice
            .message
            .contains("詳細: missing-meta: Assets/NoMeta/pic.png"),
        "{}",
        notice.message
    );
    let os_text = vcc_git_sync::failure_text::without_detail(&notice.message);
    assert!(!os_text.contains("missing-meta"), "{os_text}");
    assert_eq!(a.status().message, notice.message);
}

#[test]
fn resolving_a_conflict_does_not_wait_for_debounce_on_its_own_writes() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    let note = |dir: &Path| dir.join("Assets").join("note.txt");
    fs::write(note(&w.a), "from A\n").unwrap();
    a.mark_dirty(at(t0, 20));
    assert_eq!(a.tick(at(t0, 31)).ran, vec!["push"]);

    fs::write(note(&w.b), "from B\n").unwrap();
    b.mark_dirty(at(t0, 32));
    let hit = b.tick(at(t0, 43));
    assert_eq!(kinds(&hit), vec![NoticeKind::Conflict], "{hit:?}");
    assert_eq!(b.status().state, "paused-conflict");

    // Simulate watcher events fired while applying the conflict resolution.
    b.on_watch_event(at(t0, 50));
    let engine = w.engine(&w.b, ID_B, "pc-b");
    let applied = conflict::apply(
        &engine,
        &[Choice {
            path: "Assets/note.txt".to_string(),
            take: Take::Remote,
        }],
    )
    .unwrap();
    assert!(applied.pushed, "{applied:?}");

    b.resolved(at(t0, 51));
    // A delayed watcher event from the files written by `conflict::apply`
    // must not restart the 20s debounce when the worktree is clean.
    b.on_watch_event(at(t0, 51));
    let after = b.tick(at(t0, 52));
    assert_ne!(b.status().state, "waiting", "{:?}", b.status());
    assert_eq!(b.status().state, "idle", "{:?}", b.status());
    assert_eq!(after.ran, vec!["pull"], "{after:?}");

    // A genuine user edit afterwards still enters the normal debounce wait.
    put(&w.b, "after-resolve.txt", "user edit\n");
    b.on_watch_event(at(t0, 60));
    let waiting = b.tick(at(t0, 61));
    assert!(waiting.ran.is_empty(), "{waiting:?}");
    assert_eq!(b.status().state, "waiting");
}

#[test]
fn a_broken_packages_manifest_received_by_pull_is_told_as_received() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    // PC-A sends a broken manifest.json.
    fs::write(
        w.a.join("Packages").join("manifest.json"),
        "{\"dependencies\": {\n",
    )
    .unwrap();
    put(&w.a, "broken-manifest-recv.txt", "x\n");
    a.mark_dirty(at(t0, 20));
    let pushed = a.tick(at(t0, 31));
    assert_eq!(pushed.ran, vec!["push"], "{pushed:?}");
    assert!(bare_has(
        &w.bare,
        "refs/heads/main:Assets/broken-manifest-recv.txt"
    ));

    // PC-B pulls it: merge succeeded, only package inspection failed.
    let pulled = b.tick(at(t0, 72));
    assert_eq!(pulled.ran, vec!["pull"], "{pulled:?}");
    assert!(w.b.join("Assets").join("broken-manifest-recv.txt").exists());
    assert_eq!(b.status().phase, "resolve-failed");
    assert_eq!(kinds(&pulled), vec![NoticeKind::Error], "{pulled:?}");
    let notice = &pulled.notices[0];
    assert_eq!(
        notice.title,
        "取得しました（確認が必要です）",
        "{notice:?} {:?}",
        b.status()
    );
    assert!(
        notice.message.starts_with("取得は済んでいます。"),
        "{}",
        notice.message
    );
    assert!(
        notice.message.contains("Packages のファイルを読めません"),
        "{}",
        notice.message
    );
    assert_eq!(b.status().message, notice.message);

    // Next periodic pull while still broken does not emit a duplicate notice.
    let again = b.tick(at(t0, 140));
    assert!(again.notices.is_empty(), "{again:?}");
}

#[test]
fn a_wake_skips_the_quiet_time_and_the_pull_wait_but_not_unity() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    // A save is waiting for its quiet time; a wake sends it now.
    put(&w.a, "woken.txt", "a\n");
    a.mark_dirty(at(t0, 20));
    assert!(a.tick(at(t0, 21)).ran.is_empty());
    assert_eq!(a.status().state, "waiting");
    a.wake();
    let sent = a.tick(at(t0, 22));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/woken.txt"));
    // The wake is used up: the next tick is quiet again.
    assert!(a.tick(at(t0, 23)).ran.is_empty());

    // Nothing to send and the pull is not due for a minute; a wake pulls now.
    b.wake();
    let pulled = b.tick(at(t0, 24));
    assert_eq!(pulled.ran, vec!["pull"], "{pulled:?}");
    assert!(w.b.join("Assets").join("woken.txt").exists());

    // A change the watcher never reported goes out with the woken cycle.
    put(&w.b, "unseen.txt", "b\n");
    b.wake();
    let sent = b.tick(at(t0, 25));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/unseen.txt"));
    a.wake();
    assert_eq!(a.tick(at(t0, 26)).ran, vec!["pull"]);

    // While Unity is open a wake does nothing; it acts on the first tick
    // after Unity closed, without the quiet time that closing starts.
    fs::create_dir_all(w.a.join("Temp")).unwrap();
    fs::write(w.a.join("Temp").join("UnityLockfile"), "").unwrap();
    put(&w.a, "from-unity.txt", "u\n");
    a.mark_dirty(at(t0, 30));
    let head = git_ok(&w.a, &["rev-parse", "HEAD"]);
    a.wake();
    let held = a.tick(at(t0, 31));
    assert!(held.ran.is_empty(), "{held:?}");
    assert_eq!(a.status().state, "unity-running");
    assert!(a.tick(at(t0, 100)).ran.is_empty());
    assert_eq!(git_ok(&w.a, &["rev-parse", "HEAD"]), head);
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/from-unity.txt"));
    fs::remove_file(w.a.join("Temp").join("UnityLockfile")).unwrap();
    let sent = a.tick(at(t0, 101));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(sent.notices.is_empty(), "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/from-unity.txt"));
}

#[test]
fn a_wake_does_not_lift_a_conflict_pause_or_pass_a_foreign_lock() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);

    // PC-A holds the lock: a woken PC-B tries again at once, but does not send.
    let holder = Repo::open(&w.a).unwrap();
    let handle = holder
        .acquire_lock(&w.url, &LockIdentity::new(ID_A, "pc-a"))
        .unwrap();
    put(&w.b, "b.txt", "b\n");
    b.mark_dirty(at(t0, 20));
    let blocked = b.tick(at(t0, 31));
    assert_eq!(kinds(&blocked), vec![NoticeKind::Lock], "{blocked:?}");
    b.wake();
    let again = b.tick(at(t0, 32));
    assert!(again.ran.contains(&"push".to_string()), "{again:?}");
    assert!(again.notices.is_empty(), "{again:?}");
    assert_eq!(b.status().state, "locked");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/b.txt"));
    holder
        .release_lock(&w.url, &LockIdentity::new(ID_A, "pc-a"), &handle.oid)
        .unwrap();
    b.wake();
    let sent = b.tick(at(t0, 33));
    assert!(sent.ran.contains(&"push".to_string()), "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/b.txt"));

    // Both sides change the same file: B pauses on the conflict. A wake only
    // re-reads the pause; nothing is sent and no second notice comes.
    a.wake();
    assert_eq!(a.tick(at(t0, 34)).ran, vec!["pull"]);
    let note = |dir: &Path| dir.join("Assets").join("note.txt");
    fs::write(note(&w.a), "from A\n").unwrap();
    a.wake();
    assert_eq!(a.tick(at(t0, 35)).ran, vec!["push"]);
    fs::write(note(&w.b), "from B\n").unwrap();
    b.wake();
    let hit = b.tick(at(t0, 36));
    assert_eq!(kinds(&hit), vec![NoticeKind::Conflict], "{hit:?}");
    let remote_note = bare_show(&w.bare, "refs/heads/main:Assets/note.txt");
    for secs in [37, 38] {
        b.wake();
        let tick = b.tick(at(t0, secs));
        assert!(tick.ran.is_empty(), "{tick:?}");
        assert!(tick.notices.is_empty(), "{tick:?}");
        assert!(b.is_paused());
        assert_eq!(b.status().state, "paused-conflict");
    }
    assert_eq!(
        bare_show(&w.bare, "refs/heads/main:Assets/note.txt"),
        remote_note
    );
    assert_eq!(fs::read_to_string(note(&w.b)).unwrap(), "from B\n");
}

#[test]
fn every_notice_names_the_project_folder() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    fs::write(w.a.join("Assets").join("note.txt"), "from A\n").unwrap();
    a.mark_dirty(at(t0, 20));
    assert_eq!(a.tick(at(t0, 31)).ran, vec!["push"]);
    fs::write(w.b.join("Assets").join("note.txt"), "from B\n").unwrap();
    b.mark_dirty(at(t0, 32));
    let hit = b.tick(at(t0, 43));
    assert_eq!(hit.notices.len(), 1, "{hit:?}");
    assert_eq!(hit.notices[0].project, "pc-b");
    assert_eq!(hit.notices[0].path, w.b.display().to_string());
    assert_eq!(hit.notices[0].path, b.status().path);

    // A project that cannot start: its path, as before in `project` too.
    let seen: Arc<Mutex<Vec<SyncNotice>>> = Arc::default();
    let sink = seen.clone();
    let mut hub = SyncHub::new(
        settings(),
        Arc::new(|_: &Path| {
            Err(vcc_git_sync::error::Error::message(
                "origin が設定されていません",
            ))
        }),
        Arc::new(move |notice| sink.lock().unwrap().push(notice)),
    );
    let gone = w.tmp.path.join("not-a-project");
    hub.enable(std::slice::from_ref(&gone), t0);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].path, gone.display().to_string());
    assert_eq!(seen[0].project, gone.display().to_string());
    // The field is in the serialized notice next to the old ones.
    let json = serde_json::to_value(&seen[0]).unwrap();
    assert_eq!(json["path"], gone.display().to_string());
    assert_eq!(json["project"], gone.display().to_string());
}

#[test]
fn wakes_queued_during_a_cycle_give_one_cycle_not_one_each() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::mpsc::channel;
    let w = World::new();
    // Each tick of the syncer asks the probe once with "auto"; the engine's
    // own checks use other step names. Armed, the probe blocks the worker
    // in the middle of a tick until released.
    let ticks = Arc::new(AtomicUsize::new(0));
    let armed = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let gate = Arc::new(Mutex::new((entered_tx, release_rx)));
    let probe: vcc_git_sync::engine::UnityProbe = {
        let ticks = ticks.clone();
        let armed = armed.clone();
        Arc::new(move |step: &str| {
            if step == "auto" {
                ticks.fetch_add(1, Ordering::SeqCst);
                if armed.swap(false, Ordering::SeqCst) {
                    let gate = gate.lock().unwrap();
                    let _ = gate.0.send(());
                    let _ = gate.1.recv();
                }
            }
            false
        })
    };
    let tmp_path = w.tmp.path.clone();
    let url = w.url.clone();
    let factory: vcc_git_sync::autosync::OptionsFactory = Arc::new(move |_: &Path| {
        Ok(EngineOptions::new(&url, ID_B, "pc-b")
            .disk_margin_bytes(0)
            .vrc_get(tmp_path.join("missing-vrc-get").display().to_string())
            .unity_probe(probe.clone()))
    });
    let hub = SyncHub::new(settings(), factory, Arc::new(|_: SyncNotice| {}));
    // No tick from the poll timeout during the test: only commands tick.
    let handle = hub.spawn(Duration::from_secs(3600));
    handle.enable(vec![w.b.clone()]);
    wait_for("the first cycle", 60, || {
        handle
            .statuses()
            .first()
            .is_some_and(|s| s.state == "idle" && s.last_ok.is_some())
    });
    assert_eq!(ticks.load(Ordering::SeqCst), 1);

    // One wake starts a tick, which blocks; five more queue up meanwhile.
    armed.store(true, Ordering::SeqCst);
    assert!(handle.wake(w.b.clone()));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    for _ in 0..5 {
        assert!(handle.wake(w.b.clone()));
    }
    release.send(()).unwrap();
    // The blocked tick runs its woken cycle, then the five queued wakes
    // together give exactly one more.
    wait_for("the queued wakes to be handled", 60, || {
        ticks.load(Ordering::SeqCst) >= 3
    });
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(ticks.load(Ordering::SeqCst), 3);
    handle.stop();
}

// ---------------------------------------------------------------------------
// Session lock, safe auto-merge, peer conflicts, wait-launch (2026-12-04)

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
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/launched.txt\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    path
}

fn open_unity(dir: &Path) {
    fs::create_dir_all(dir.join("Temp")).unwrap();
    fs::write(dir.join("Temp").join("UnityLockfile"), "").unwrap();
}

fn close_unity(dir: &Path) {
    fs::remove_file(dir.join("Temp").join("UnityLockfile")).unwrap();
}

/// Heartbeat every 30 s, look at a waited-for lock every 5 s, and end an
/// orphaned session lock after 40 s.
fn timing() -> SessionTiming {
    SessionTiming {
        heartbeat: Duration::from_secs(30),
        wait_launch_poll: Duration::from_secs(5),
        launch_grace: Duration::from_secs(40),
    }
}

/// The host written in the lock body on the server.
fn lock_host(bare: &Path) -> Option<String> {
    // The lock body is the lock commit's message.
    let output = git(
        bare,
        &["log", "-1", "--format=%B", "refs/vcc-git-sync/lock"],
    );
    if !output.status.success() {
        return None;
    }
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    body.get("host")
        .and_then(|h| h.as_str())
        .map(str::to_string)
}

fn conflict_branches(bare: &Path) -> Vec<String> {
    git_ok(
        bare,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/vcc-git-sync/conflict/",
        ],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

#[test]
fn edits_on_different_files_merge_by_themselves_after_a_backup() {
    // DESIGN §0 I-5 (2026-12-04): different files on each side are merged
    // without asking, but only after this PC's side is on a conflict branch
    // on the server, and without force.
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    put(&w.a, "one.txt", "1\n");
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    let a_tip = git_ok(&w.bare, &["rev-parse", "refs/heads/main"]);
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 24));
    let hit = b.tick(at(t0, 35));
    assert!(hit.notices.is_empty(), "no notice for a merge: {hit:?}");
    assert_eq!(b.status().state, "idle", "{:?}", b.status());
    assert!(
        b.status().message.contains("自動でまとめ"),
        "{:?}",
        b.status()
    );
    assert!(!b.is_paused());
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    // The backup went first, and it is kept.
    let branches = conflict_branches(&w.bare);
    assert_eq!(branches.len(), 1, "{branches:?}");
    assert!(
        branches[0].starts_with("vcc-git-sync/conflict/bbbbbbbb/"),
        "{branches:?}"
    );
    let parents = git_ok(&w.bare, &["log", "-1", "--format=%P", "refs/heads/main"]);
    let parents: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parents.len(), 2, "{parents:?}");
    assert_eq!(parents[0], a_tip, "the other PC's tip is the first parent");
    assert_eq!(
        parents[1],
        git_ok(
            &w.bare,
            &["rev-parse", &format!("refs/heads/{}", branches[0])]
        ),
        "this PC's backed-up tip is the second parent"
    );
    assert!(remote_lock(&w.url).is_none(), "the lock is let go");
    let engine = w.engine(&w.b, ID_B, "pc-b");
    assert_eq!(engine.status().unwrap().phase, "synced");
    let history = engine.history(0, 3).unwrap();
    assert_eq!(history.entries[0].kind, "auto-merge", "{history:?}");
    assert!(history.entries[0].auto_merged);
    assert_eq!(history.entries[0].host, "pc-b");
    // PC-A takes it. B's branch is already in `main`: nothing to say.
    let pulled = a.tick(at(t0, 90));
    assert_eq!(pulled.ran, vec!["pull"], "{pulled:?}");
    assert!(pulled.notices.is_empty(), "{pulled:?}");
    assert!(w.a.join("Assets").join("two.txt").exists());
}

#[test]
fn edits_that_break_a_merge_rule_still_pause_with_both_sides_kept() {
    // Each case: PC-A sends first, PC-B's push must stop as a conflict.
    let guid = "0123456789abcdef0123456789abcdef";
    type Edit = fn(&Path, &str);
    let cases: Vec<(&str, Edit, Edit)> = vec![
        (
            "同じファイル",
            |dir, _| fs::write(dir.join("Assets/note.txt"), "A\n").unwrap(),
            |dir, _| fs::write(dir.join("Assets/note.txt"), "B, longer\n").unwrap(),
        ),
        (
            ".meta",
            |dir, _| fs::write(dir.join("Assets/note.txt"), "A\n").unwrap(),
            |dir, _| fs::write(dir.join("Assets/note.txt.meta"), "guid: other\n").unwrap(),
        ),
        (
            "GUID",
            |dir, guid| {
                fs::write(dir.join("Assets/a.txt"), "a\n").unwrap();
                fs::write(dir.join("Assets/a.txt.meta"), format!("guid: {guid}\n")).unwrap();
            },
            |dir, guid| {
                fs::write(dir.join("Assets/b.txt"), "b\n").unwrap();
                fs::write(dir.join("Assets/b.txt.meta"), format!("guid: {guid}\n")).unwrap();
            },
        ),
        (
            "大文字と小文字",
            |dir, _| put(dir, "Foo.txt", "a\n"),
            |dir, _| put(dir, "foo.txt", "b\n"),
        ),
        (
            // Outside Assets, where no .meta is involved.
            "ファイルとフォルダ",
            |dir, _| fs::write(dir.join("Thing"), "a file\n").unwrap(),
            |dir, _| {
                fs::create_dir_all(dir.join("Thing")).unwrap();
                fs::write(dir.join("Thing/inner.txt"), "b\n").unwrap();
            },
        ),
    ];
    for (needle, edit_a, edit_b) in cases {
        let w = World::new();
        edit_a(&w.a, guid);
        let sent = w.engine(&w.a, ID_A, "pc-a").push().unwrap();
        assert_eq!(sent.phase, "synced", "{needle}: {sent:?}");
        let a_tip = git_ok(&w.bare, &["rev-parse", "refs/heads/main"]);
        edit_b(&w.b, guid);
        let report = w.engine(&w.b, ID_B, "pc-b").push().unwrap();
        assert_eq!(report.phase, "paused-conflict", "{needle}: {report:?}");
        assert!(!report.auto_merged, "{needle}");
        let text = report.messages.join("\n");
        assert!(
            text.contains("自動ではまとめませんでした"),
            "{needle}: {text}"
        );
        assert!(text.contains(needle), "{needle}: {text}");
        assert_eq!(
            git_ok(&w.bare, &["rev-parse", "refs/heads/main"]),
            a_tip,
            "{needle}: main is untouched"
        );
        assert_eq!(conflict_branches(&w.bare).len(), 1, "{needle}");
        assert!(remote_lock(&w.url).is_none(), "{needle}");
    }
}

#[test]
fn a_folder_removed_on_one_pc_and_filled_on_the_other_is_not_merged() {
    let w = World::new();
    fs::create_dir_all(w.a.join("Assets/Sub")).unwrap();
    fs::write(w.a.join("Assets/Sub.meta"), "guid: sub\n").unwrap();
    fs::write(w.a.join("Assets/Sub/x.txt"), "x\n").unwrap();
    fs::write(w.a.join("Assets/Sub/x.txt.meta"), "guid: x\n").unwrap();
    assert_eq!(w.engine(&w.a, ID_A, "pc-a").push().unwrap().phase, "synced");
    assert_eq!(w.engine(&w.b, ID_B, "pc-b").pull().unwrap().phase, "synced");
    // A removes the folder's contents (the folder .meta stays); B adds a file in it.
    fs::remove_file(w.a.join("Assets/Sub/x.txt")).unwrap();
    fs::remove_file(w.a.join("Assets/Sub/x.txt.meta")).unwrap();
    assert_eq!(w.engine(&w.a, ID_A, "pc-a").push().unwrap().phase, "synced");
    fs::write(w.b.join("Assets/Sub/y.txt"), "y\n").unwrap();
    fs::write(w.b.join("Assets/Sub/y.txt.meta"), "guid: y\n").unwrap();
    let report = w.engine(&w.b, ID_B, "pc-b").push().unwrap();
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert!(
        report.messages.join("\n").contains("消したフォルダ"),
        "{report:?}"
    );
}

#[test]
fn no_merge_happens_until_the_backup_is_on_the_server() {
    let w = World::new();
    // The server refuses conflict branches for a while.
    let hook = w.bare.join("hooks").join("pre-receive");
    fs::write(
        &hook,
        "#!/bin/sh\nwhile read old new ref; do\n  case \"$ref\" in\n    refs/heads/vcc-git-sync/conflict/*) echo refused >&2; exit 1;;\n  esac\ndone\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    put(&w.a, "one.txt", "1\n");
    assert_eq!(w.engine(&w.a, ID_A, "pc-a").push().unwrap().phase, "synced");
    let a_tip = git_ok(&w.bare, &["rev-parse", "refs/heads/main"]);
    put(&w.b, "two.txt", "2\n");
    let b = w.engine(&w.b, ID_B, "pc-b");
    let report = b.push().unwrap();
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert!(!report.conflict_pushed, "{report:?}");
    assert!(
        report
            .messages
            .join("\n")
            .contains("退避ブランチをまだサーバーに送れていない"),
        "{report:?}"
    );
    assert_eq!(git_ok(&w.bare, &["rev-parse", "refs/heads/main"]), a_tip);
    assert!(conflict_branches(&w.bare).is_empty());
    // Still refused: the retry changes nothing.
    assert!(b.retry_auto_merge().unwrap().is_none());
    assert_eq!(git_ok(&w.bare, &["rev-parse", "refs/heads/main"]), a_tip);
    // The server takes it again: the backup goes first, then the merge.
    fs::remove_file(&hook).unwrap();
    let done = b.retry_auto_merge().unwrap().expect("merged");
    assert_eq!(done.phase, "synced", "{done:?}");
    assert!(done.auto_merged, "{done:?}");
    assert_eq!(conflict_branches(&w.bare).len(), 1);
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    // Nothing waits any more.
    assert!(b.retry_auto_merge().unwrap().is_none());
}

/// A probe that says "Unity is open" from the moment the engine asks
/// before an auto-merge, until `close` is called.
struct OpensAtMerge {
    armed: Arc<std::sync::atomic::AtomicBool>,
    open: Arc<std::sync::atomic::AtomicBool>,
}

impl OpensAtMerge {
    fn new() -> Self {
        Self {
            armed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            open: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn probe(&self) -> vcc_git_sync::git_ops::UnityProbe {
        let (armed, open) = (self.armed.clone(), self.open.clone());
        Arc::new(move |step: &str| match step {
            "auto-merge" if armed.load(Ordering::SeqCst) => {
                open.store(true, Ordering::SeqCst);
                true
            }
            "auto" | "auto-merge" => open.load(Ordering::SeqCst),
            _ => false,
        })
    }

    fn close(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.open.store(false, Ordering::SeqCst);
    }
}

#[test]
fn a_conflict_found_while_unity_is_open_merges_quietly_after_it_closes() {
    let w = World::new();
    let t0 = Instant::now();
    let unity = OpensAtMerge::new();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = ProjectSyncer::new(
        &w.b,
        w.options(ID_B, "pc-b").unity_probe(unity.probe()),
        settings(),
        t0,
    )
    .unwrap();
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    put(&w.a, "one.txt", "1\n");
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 24));
    // Unity opens just as the merge would run: no merge, and no notice yet.
    let held = b.tick(at(t0, 35));
    assert_eq!(held.ran, vec!["push"], "{held:?}");
    assert!(held.notices.is_empty(), "{held:?}");
    assert_eq!(b.status().state, "paused-conflict");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    let quiet = b.tick(at(t0, 200));
    assert!(quiet.notices.is_empty(), "{quiet:?}");
    assert!(quiet.ran.is_empty(), "{quiet:?}");
    // Unity closes: the merge runs, still without a notice.
    unity.close();
    let merged = b.tick(at(t0, 210));
    assert!(merged.notices.is_empty(), "{merged:?}");
    assert!(merged.ran.contains(&"auto-merge".to_string()), "{merged:?}");
    assert_eq!(b.status().state, "idle", "{:?}", b.status());
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
}

#[test]
fn a_conflict_found_while_unity_is_open_is_announced_once_after_it_closes() {
    let w = World::new();
    let t0 = Instant::now();
    let unity = OpensAtMerge::new();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = ProjectSyncer::new(
        &w.b,
        w.options(ID_B, "pc-b").unity_probe(unity.probe()),
        settings(),
        t0,
    )
    .unwrap();
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    fs::write(w.a.join("Assets/note.txt"), "A\n").unwrap();
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    fs::write(w.b.join("Assets/note.txt"), "B, longer\n").unwrap();
    b.mark_dirty(at(t0, 24));
    let held = b.tick(at(t0, 35));
    assert!(held.notices.is_empty(), "{held:?}");
    assert!(b.tick(at(t0, 300)).notices.is_empty());
    unity.close();
    let told = b.tick(at(t0, 310));
    assert_eq!(kinds(&told), vec![NoticeKind::Conflict], "{told:?}");
    assert_eq!(b.status().state, "paused-conflict");
    // Once.
    for secs in [400, 500, 600] {
        assert!(b.tick(at(t0, secs)).notices.is_empty());
    }
}

#[test]
fn another_pcs_conflict_branch_is_announced_once_and_withdrawn_when_it_is_resolved() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    // B makes a conflict that cannot be merged (both changed note.txt).
    fs::write(w.a.join("Assets/note.txt"), "A\n").unwrap();
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    fs::write(w.b.join("Assets/note.txt"), "B, longer\n").unwrap();
    b.mark_dirty(at(t0, 24));
    assert_eq!(kinds(&b.tick(at(t0, 35))), vec![NoticeKind::Conflict]);
    let branch = conflict_branches(&w.bare).pop().unwrap();
    // A's next pull sees B's branch: told once, not paused.
    let seen = a.tick(at(t0, 90));
    assert_eq!(kinds(&seen), vec![NoticeKind::PeerConflict], "{seen:?}");
    let notice = &seen.notices[0];
    assert_eq!(notice.key, branch);
    assert_eq!(notice.title, "相手の PC で競合が起きました");
    assert!(
        notice.message.contains("相手の PC（pc-b）で競合が起き"),
        "{notice:?}"
    );
    assert!(notice.message.contains("何もしなくて大丈夫"), "{notice:?}");
    assert!(!a.is_paused());
    assert_eq!(a.status().state, "idle");
    let json = serde_json::to_value(notice).unwrap();
    assert_eq!(json["kind"], "peer-conflict");
    assert_eq!(json["key"], branch.as_str());
    // Not again.
    let again = a.tick(at(t0, 160));
    assert!(again.notices.is_empty(), "{again:?}");
    assert!(again.retract.is_empty(), "{again:?}");
    // B resolves it: A's notice is withdrawn on its next look.
    let applied = conflict::apply(
        &w.engine(&w.b, ID_B, "pc-b"),
        &[Choice {
            path: "Assets/note.txt".to_string(),
            take: Take::Local,
        }],
    )
    .unwrap();
    assert!(applied.pushed, "{applied:?}");
    b.resolved(at(t0, 170));
    let over = a.tick(at(t0, 230));
    assert!(over.notices.is_empty(), "{over:?}");
    assert_eq!(
        over.retract,
        vec![(a.status().path.clone(), branch.clone())]
    );
    // B never announces its own branch.
    let own = b.tick(at(t0, 171));
    assert!(
        own.notices
            .iter()
            .all(|n| n.kind != NoticeKind::PeerConflict),
        "{own:?}"
    );
}

#[test]
fn the_first_look_at_peer_conflicts_only_records_what_is_there() {
    let w = World::new();
    fs::write(w.a.join("Assets/note.txt"), "A\n").unwrap();
    assert_eq!(w.engine(&w.a, ID_A, "pc-a").push().unwrap().phase, "synced");
    fs::write(w.b.join("Assets/note.txt"), "B, longer\n").unwrap();
    assert_eq!(
        w.engine(&w.b, ID_B, "pc-b").push().unwrap().phase,
        "paused-conflict"
    );
    // A has never looked: B's branch is recorded quietly.
    let engine = w.engine(&w.a, ID_A, "pc-a");
    let first = engine.peer_conflicts().unwrap();
    assert!(first.baseline, "{first:?}");
    assert!(first.new.is_empty(), "{first:?}");
    let second = engine.peer_conflicts().unwrap();
    assert!(!second.baseline && second.new.is_empty(), "{second:?}");
    assert!(w
        .a
        .join(".git")
        .join("vcc-git-sync")
        .join("seen_peer_conflicts.json")
        .exists());
    // B's own scan never lists its own branch.
    let own = w.engine(&w.b, ID_B, "pc-b");
    own.peer_conflicts().unwrap();
    put(&w.a, "later.txt", "l\n");
    let _ = w.engine(&w.a, ID_A, "pc-a").push().unwrap();
    assert!(own.peer_conflicts().unwrap().new.is_empty());
}

#[test]
fn notices_are_not_repeated_by_a_new_syncer_that_shares_the_store() {
    let w = World::new();
    let t0 = Instant::now();
    let store = AnnouncedNotices::new();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    settle(&mut a, t0, 11);
    fs::write(w.a.join("Assets/note.txt"), "A\n").unwrap();
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    fs::write(w.b.join("Assets/note.txt"), "B, longer\n").unwrap();
    let mut b1 = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_announced(store.clone());
    let first = b1.tick(at(t0, 30));
    assert_eq!(kinds(&first), vec![NoticeKind::Conflict], "{first:?}");
    drop(b1);
    // The hub restarted (settings saved): same store, no second notice.
    let mut b2 = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_announced(store.clone());
    let restarted = b2.tick(at(t0, 31));
    assert_eq!(b2.status().state, "paused-conflict", "{:?}", b2.status());
    assert!(restarted.notices.is_empty(), "{restarted:?}");
    assert_eq!(
        store.last(&w.b),
        Some((NoticeKind::Conflict, "paused-conflict".to_string()))
    );
    // A new app (a new store) says it once again.
    let mut b3 = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_announced(AnnouncedNotices::new());
    assert_eq!(kinds(&b3.tick(at(t0, 32))), vec![NoticeKind::Conflict]);
    // Resolving forgets it, so the next conflict is told again.
    b2.resolved(at(t0, 40));
    assert_eq!(store.last(&w.b), None);
}

#[test]
fn unity_holds_the_session_lock_with_heartbeats_and_lets_go_when_it_closes() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    assert!(remote_lock(&w.url).is_none());
    open_unity(&w.b);
    let opened = b.tick(at(t0, 20));
    assert!(
        opened.ran.is_empty() && opened.notices.is_empty(),
        "{opened:?}"
    );
    let first = remote_lock(&w.url).expect("session lock");
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-b"));
    assert!(w.engine(&w.b, ID_B, "pc-b").session_lock_held());
    // Before the interval nothing is sent; after it, a heartbeat.
    b.tick(at(t0, 40));
    assert_eq!(remote_lock(&w.url).as_deref(), Some(first.as_str()));
    b.tick(at(t0, 51));
    let second = remote_lock(&w.url).expect("still held");
    assert_ne!(second, first, "the heartbeat writes a new lock commit");
    // Closed without any change: the lock is let go at once.
    close_unity(&w.b);
    b.tick(at(t0, 60));
    assert!(remote_lock(&w.url).is_none(), "released on close");
    assert!(!w.engine(&w.b, ID_B, "pc-b").session_lock_held());
}

#[test]
fn work_done_in_unity_is_sent_after_it_closes_and_then_the_lock_is_let_go() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    open_unity(&w.b);
    b.tick(at(t0, 20));
    put(&w.b, "made-in-unity.txt", "u\n");
    b.mark_dirty(at(t0, 25));
    b.tick(at(t0, 30));
    close_unity(&w.b);
    b.tick(at(t0, 40));
    // Kept until the push after the quiet time.
    assert!(remote_lock(&w.url).is_some());
    let sent = b.tick(at(t0, 51));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(bare_has(
        &w.bare,
        "refs/heads/main:Assets/made-in-unity.txt"
    ));
    assert!(remote_lock(&w.url).is_none(), "released after the push");
}

#[test]
fn unity_opened_while_another_pc_holds_the_lock_records_locally_and_waits() {
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0).with_timing(timing());
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    open_unity(&w.a);
    a.tick(at(t0, 12));
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-a"));
    open_unity(&w.b);
    let opened = b.tick(at(t0, 13));
    assert_eq!(kinds(&opened), vec![NoticeKind::Lock], "{opened:?}");
    assert_eq!(b.status().lock_owner.as_deref(), Some("pc-a"));
    assert!(b.status().lock_heartbeat_at.is_some());
    assert!(!b.status().lock_stale);
    assert!(
        b.status().message.contains("pc-a がロックを持っています"),
        "{:?}",
        b.status()
    );
    put(&w.b, "b-work.txt", "b\n");
    let main_before = git_ok(&w.bare, &["rev-parse", "refs/heads/main"]);
    let head_before = git_ok(&w.b, &["rev-parse", "HEAD"]);
    close_unity(&w.b);
    let closed = b.tick(at(t0, 20));
    assert!(closed.ran.is_empty(), "nothing is sent: {closed:?}");
    assert_eq!(b.status().state, "locked");
    assert!(
        b.status().message.contains("記録だけしました"),
        "{:?}",
        b.status()
    );
    assert_ne!(
        git_ok(&w.b, &["rev-parse", "HEAD"]),
        head_before,
        "committed here"
    );
    assert_eq!(git_ok(&w.b, &["status", "--porcelain=v1"]), "");
    // Still held by A: later ticks send nothing.
    for secs in [40, 60, 90] {
        assert!(b.tick(at(t0, secs)).ran.is_empty());
    }
    assert_eq!(
        git_ok(&w.bare, &["rev-parse", "refs/heads/main"]),
        main_before
    );
    // A closes and lets go; B sends on its own afterwards.
    close_unity(&w.a);
    a.tick(at(t0, 95));
    assert!(remote_lock(&w.url).is_none());
    let resumed = b.tick(at(t0, 121));
    assert_eq!(resumed.ran, vec!["push"], "{resumed:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/b-work.txt"));
}

#[test]
fn a_lost_session_lock_keeps_the_work_local_until_the_user_says_so() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    open_unity(&w.b);
    b.tick(at(t0, 12));
    let held = remote_lock(&w.url).unwrap();
    // A live lock cannot be taken over.
    let a = w.engine(&w.a, ID_A, "pc-a");
    let err = a.takeover_stale_lock(&held).unwrap_err().to_string();
    assert!(err.contains("まだ応答があります"), "{err}");
    // PC-A takes it over as stale (every lock is stale for it), by its oid.
    let eager = Engine::open(&w.a, w.options(ID_A, "pc-a").stale_after_ms(-1)).unwrap();
    assert!(eager
        .takeover_stale_lock("0123456789abcdef0123456789abcdef01234567")
        .is_err());
    let taken = eager.takeover_stale_lock(&held).unwrap();
    assert_eq!(taken.state, "mine");
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-a"));
    // B's next heartbeat finds out.
    let lost = b.tick(at(t0, 43));
    assert_eq!(kinds(&lost), vec![NoticeKind::Lock], "{lost:?}");
    assert_eq!(lost.notices[0].key, "lock-lost");
    put(&w.b, "while-lost.txt", "l\n");
    close_unity(&w.b);
    let closed = b.tick(at(t0, 50));
    assert!(closed.ran.is_empty(), "{closed:?}");
    assert_eq!(b.status().phase, "lock-lost");
    assert_eq!(
        git_ok(&w.b, &["status", "--porcelain=v1"]),
        "",
        "committed locally"
    );
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/while-lost.txt"));
    for secs in [120, 300] {
        assert!(b.tick(at(t0, secs)).ran.is_empty());
    }
    // A new syncer (app restart) still waits.
    let mut again = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    assert!(again.tick(at(t0, 400)).ran.is_empty());
    assert_eq!(again.status().phase, "lock-lost");
    // The user acknowledges; A lets go; B sends.
    eager.release_session_lock().unwrap();
    w.engine(&w.b, ID_B, "pc-b")
        .clear_session_lock_lost()
        .unwrap();
    again.resolved(at(t0, 410));
    let sent = again.tick(at(t0, 411));
    assert!(sent.ran.contains(&"push".to_string()), "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/while-lost.txt"));
}

#[test]
fn unity_opened_offline_is_not_blocked_and_syncs_after_it_closes() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    let away = w.tmp.path.join("remote-away.git");
    fs::rename(&w.bare, &away).unwrap();
    open_unity(&w.b);
    let opened = b.tick(at(t0, 12));
    assert!(opened.notices.is_empty(), "{opened:?}");
    assert_eq!(b.status().state, "unity-running");
    assert_eq!(b.status().phase, "lock-unknown");
    assert!(b.status().lock_owner.is_none());
    put(&w.b, "offline.txt", "o\n");
    fs::rename(&away, &w.bare).unwrap();
    close_unity(&w.b);
    b.tick(at(t0, 20));
    let sent = b.tick(at(t0, 31));
    assert_eq!(sent.ran, vec!["push"], "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/offline.txt"));
    assert!(remote_lock(&w.url).is_none());
}

#[test]
fn launch_takes_the_lock_before_the_pull_and_keeps_it_only_for_a_started_editor() {
    let w = World::new();
    let stub = unity_stub(&w.tmp.path);
    // Another PC holds the session lock: nothing is pulled, the owner is said.
    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    put(&w.a, "behind.txt", "x\n");
    assert!(a.push().unwrap().pushed);
    assert!(remote_lock(&w.url).is_some(), "a push keeps a session lock");
    let launcher = |w: &World, exe: &Path| {
        Engine::open(
            &w.b,
            w.options(ID_B, "pc-b").unity_exe(exe).detach_unity(true),
        )
        .unwrap()
    };
    let blocked = launcher(&w, &stub).launch().unwrap();
    assert!(!blocked.ready_to_launch, "{blocked:?}");
    assert_eq!(blocked.phase, "locked", "{blocked:?}");
    assert_eq!(blocked.lock_owner.as_deref(), Some("pc-a"));
    assert!(blocked.lock_heartbeat_at.is_some());
    assert!(
        !w.b.join("Assets/behind.txt").exists(),
        "no pull under another PC's lock"
    );
    assert!(!w.tmp.path.join("launched.txt").exists());
    a.release_session_lock().unwrap();
    assert!(remote_lock(&w.url).is_none());
    // A launch whose editor cannot start lets go of the lock it took.
    let missing = w.tmp.path.join("no-such-unity.exe");
    let failed = launcher(&w, &missing).launch();
    assert!(
        failed.as_ref().map(|r| !r.ready_to_launch).unwrap_or(true),
        "{failed:?}"
    );
    assert!(
        remote_lock(&w.url).is_none(),
        "released after a failed launch"
    );
    assert!(!w.engine(&w.b, ID_B, "pc-b").session_lock_held());
    // A started, detached editor keeps it for the session.
    let started = launcher(&w, &stub).launch().unwrap();
    assert!(started.ready_to_launch, "{started:?}");
    assert!(w.b.join("Assets/behind.txt").exists());
    assert!(w.tmp.path.join("launched.txt").exists());
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-b"));
    assert!(w.engine(&w.b, ID_B, "pc-b").session_lock_held());
}

#[test]
fn a_session_lock_whose_unity_never_opened_goes_back_after_the_grace() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    let engine = w.engine(&w.b, ID_B, "pc-b");
    assert_eq!(engine.acquire_session_lock().unwrap().state, "mine");
    assert!(b.tick(at(t0, 20)).ran.is_empty());
    assert!(remote_lock(&w.url).is_some());
    b.tick(at(t0, 50));
    assert!(remote_lock(&w.url).is_some(), "within the grace");
    // After the grace the session ends and the next push lets go.
    let tick = b.tick(at(t0, 61));
    assert!(tick.ran.contains(&"push".to_string()), "{tick:?}");
    assert!(remote_lock(&w.url).is_none());
    assert!(!engine.session_lock_held());
}

#[test]
fn a_launch_can_wait_for_the_other_pc_and_starts_when_it_lets_go() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    b.start_wait_launch(stub.clone(), None, at(t0, 20));
    assert!(b.waiting_launch());
    let first = b.tick(at(t0, 20));
    assert!(first.ran.is_empty(), "{first:?}");
    let status = b.status().clone();
    assert_eq!(status.state, "waiting-launch");
    assert!(status.waiting_launch);
    assert_eq!(
        status.message,
        "pc-a の終了を待っています。終わり次第、自動で同期して Unity を開きます。"
    );
    assert_eq!(status.lock_owner.as_deref(), Some("pc-a"));
    // Not looked at again before the interval; still waiting after it.
    assert!(b.tick(at(t0, 22)).ran.is_empty());
    assert!(b.tick(at(t0, 26)).ran.is_empty());
    assert_eq!(b.status().state, "waiting-launch");
    assert!(!w.tmp.path.join("launched.txt").exists());
    // A lets go; the next look launches.
    put(&w.a, "from-a.txt", "a\n");
    assert!(a.push().unwrap().pushed);
    a.release_session_lock().unwrap();
    let launched = b.tick(at(t0, 31));
    assert_eq!(launched.ran, vec!["launch"], "{launched:?}");
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert!(w.tmp.path.join("launched.txt").exists());
    assert!(
        w.b.join("Assets/from-a.txt").exists(),
        "synced before the editor"
    );
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-b"));
}

#[test]
fn waiting_for_a_launch_ends_on_cancel_or_when_unity_opens_here() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    b.start_wait_launch(stub.clone(), Some("pc-a".to_string()), at(t0, 20));
    b.tick(at(t0, 20));
    b.cancel_wait_launch();
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert_ne!(b.status().state, "waiting-launch");
    // Unity opened by hand ends the wait too.
    b.start_wait_launch(stub, None, at(t0, 30));
    open_unity(&w.b);
    b.tick(at(t0, 31));
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    close_unity(&w.b);
    a.release_session_lock().unwrap();
    for secs in [40, 50, 60] {
        assert!(!b.tick(at(t0, secs)).ran.contains(&"launch".to_string()));
    }
    assert!(!w.tmp.path.join("launched.txt").exists());
}

// -- Review follow-ups (PR #9) ---------------------------------------------

/// A probe that says "Unity is open" only at `step`, while `on` is set.
fn opens_at(
    step: &'static str,
    on: Arc<std::sync::atomic::AtomicBool>,
) -> vcc_git_sync::git_ops::UnityProbe {
    Arc::new(move |asked: &str| asked == step && on.load(Ordering::SeqCst))
}

fn state_json(dir: &Path) -> serde_json::Value {
    let text = fs::read_to_string(dir.join(".git/vcc-git-sync/state.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn unity_opening_right_before_the_auto_merge_checkout_leaves_the_worktree_alone() {
    let w = World::new();
    put(&w.a, "one.txt", "1\n");
    assert_eq!(w.engine(&w.a, ID_A, "pc-a").push().unwrap().phase, "synced");
    let a_tip = git_ok(&w.bare, &["rev-parse", "refs/heads/main"]);
    put(&w.b, "two.txt", "2\n");
    let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let b = Engine::open(
        &w.b,
        w.options(ID_B, "pc-b")
            .unity_probe(opens_at("merge", on.clone())),
    )
    .unwrap();
    let report = b.push().unwrap();
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert!(!report.auto_merged, "{report:?}");
    assert!(
        report.messages.join("\n").contains("Unity が開いたため"),
        "{report:?}"
    );
    // Nothing was written: HEAD is this PC's own commit, A's file is not here.
    let head = git_ok(&w.b, &["rev-parse", "HEAD"]);
    assert_eq!(
        git_ok(&w.b, &["rev-list", "--count", &format!("{a_tip}..{head}")]),
        "1"
    );
    assert!(!w.b.join("Assets/one.txt").exists());
    assert_eq!(git_ok(&w.bare, &["rev-parse", "refs/heads/main"]), a_tip);
    assert!(
        remote_lock(&w.url).is_none(),
        "the temporary lock was let go"
    );
    assert!(b.auto_merge_waiting(), "tried again once Unity is closed");
    assert_eq!(state_json(&w.b)["open_unsynced"], false);
    // Unity closed: the retry merges.
    on.store(false, Ordering::SeqCst);
    let done = b.retry_auto_merge().unwrap().expect("merged");
    assert_eq!(done.phase, "synced", "{done:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
}

#[test]
fn unity_opening_during_the_auto_merge_checkout_stops_before_lfs_resolve_and_push() {
    let w = World::new();
    put(&w.a, "one.txt", "1\n");
    assert_eq!(w.engine(&w.a, ID_A, "pc-a").push().unwrap().phase, "synced");
    let a_tip = git_ok(&w.bare, &["rev-parse", "refs/heads/main"]);
    put(&w.b, "two.txt", "2\n");
    let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let b = Engine::open(
        &w.b,
        w.options(ID_B, "pc-b")
            .unity_probe(opens_at("after:merge", on.clone())),
    )
    .unwrap();
    let report = b.push().unwrap();
    assert_eq!(report.phase, "open-unsynced", "{report:?}");
    assert!(!report.pushed, "{report:?}");
    assert!(
        !report.steps.contains(&"git-push".to_string()),
        "{report:?}"
    );
    assert_eq!(
        git_ok(&w.bare, &["rev-parse", "refs/heads/main"]),
        a_tip,
        "nothing sent"
    );
    assert!(
        remote_lock(&w.url).is_none(),
        "the temporary lock was let go"
    );
    let state = state_json(&w.b);
    assert_eq!(state["open_unsynced"], true, "{state}");
    assert_eq!(state["conflict_branch"], serde_json::Value::Null, "{state}");
    // Both sides are in `main` here; the next push stops at the pause.
    assert_eq!(b.push().unwrap().phase, "open-unsynced");
    on.store(false, Ordering::SeqCst);
    let retried = b
        .recover(vcc_git_sync::engine::RecoverChoice::Retry, true)
        .unwrap();
    assert_ne!(retried.phase, "open-unsynced", "{retried:?}");
    let sent = b.push().unwrap();
    assert_eq!(sent.phase, "synced", "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
}

/// B holds a session lock; A takes it over as stale and keeps it.
fn steal_from_b(w: &World) -> Engine {
    let held = remote_lock(&w.url).expect("B's lock");
    let eager = Engine::open(&w.a, w.options(ID_A, "pc-a").stale_after_ms(-1)).unwrap();
    assert_eq!(eager.takeover_stale_lock(&held).unwrap().state, "mine");
    eager
}

#[test]
fn a_launch_is_refused_while_a_lost_session_lock_waits_for_the_user() {
    let w = World::new();
    let stub = unity_stub(&w.tmp.path);
    let b = w.engine(&w.b, ID_B, "pc-b");
    assert_eq!(b.acquire_session_lock().unwrap().state, "mine");
    let eager = steal_from_b(&w);
    assert_eq!(b.heartbeat_session_lock().unwrap().state, "lost");
    assert!(b.session_lock_lost());
    eager.release_session_lock().unwrap();
    let launcher = Engine::open(
        &w.b,
        w.options(ID_B, "pc-b").unity_exe(&stub).detach_unity(true),
    )
    .unwrap();
    let refused = launcher.launch().unwrap();
    assert!(!refused.ready_to_launch, "{refused:?}");
    assert_eq!(refused.phase, "lock-lost", "{refused:?}");
    assert!(
        refused.messages.join("\n").contains("ロックを失ったまま"),
        "{refused:?}"
    );
    assert!(!w.tmp.path.join("launched.txt").exists());
    assert!(remote_lock(&w.url).is_none(), "no lock taken");
    assert!(b.session_lock_lost(), "still waits for the user");
    let reason = vcc_git_sync::service::launch_reason(&refused);
    assert!(reason.contains("再開"), "{reason}");
    // The user acknowledged: the launch runs.
    b.clear_session_lock_lost().unwrap();
    let started = launcher.launch().unwrap();
    assert!(started.ready_to_launch, "{started:?}");
    assert!(w.tmp.path.join("launched.txt").exists());
}

#[test]
fn a_session_lock_taken_before_the_next_heartbeat_is_found_by_the_push_after_close() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    open_unity(&w.b);
    b.tick(at(t0, 12));
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-b"));
    // A takes it before B's next heartbeat (due at 42 s).
    let eager = steal_from_b(&w);
    put(&w.b, "in-unity.txt", "u\n");
    close_unity(&w.b);
    b.tick(at(t0, 15));
    let pushed = b.tick(at(t0, 26));
    assert_eq!(pushed.ran, vec!["push"], "{pushed:?}");
    assert_eq!(kinds(&pushed), vec![NoticeKind::Lock], "{pushed:?}");
    assert_eq!(pushed.notices[0].key, "lock-lost");
    let engine = w.engine(&w.b, ID_B, "pc-b");
    assert!(
        engine.session_lock_lost(),
        "recorded as a lost session lock"
    );
    assert!(!engine.session_lock_held());
    assert_eq!(b.status().state, "locked");
    assert_eq!(b.status().phase, "lock-lost");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/in-unity.txt"));
    assert_eq!(git_ok(&w.b, &["status", "--porcelain=v1"]), "", "kept here");
    // Not retried on its own, even after A lets go.
    eager.release_session_lock().unwrap();
    for secs in [60, 120, 300] {
        assert!(b.tick(at(t0, secs)).ran.is_empty());
    }
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/in-unity.txt"));
    // The user acknowledges; B sends.
    engine.clear_session_lock_lost().unwrap();
    b.resolved(at(t0, 310));
    let sent = b.tick(at(t0, 311));
    assert!(sent.ran.contains(&"push".to_string()), "{sent:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/in-unity.txt"));
}

#[test]
fn the_session_lock_is_asked_for_again_while_unity_stays_open_after_offline() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    let away = w.tmp.path.join("remote-away.git");
    fs::rename(&w.bare, &away).unwrap();
    open_unity(&w.b);
    b.tick(at(t0, 12));
    assert_eq!(b.status().phase, "lock-unknown");
    fs::rename(&away, &w.bare).unwrap();
    // Not before the retry wait (30 s).
    b.tick(at(t0, 20));
    assert!(remote_lock(&w.url).is_none());
    assert_eq!(b.status().phase, "lock-unknown");
    b.tick(at(t0, 43));
    assert_eq!(
        lock_host(&w.bare).as_deref(),
        Some("pc-b"),
        "{:?}",
        b.status()
    );
    assert!(w.engine(&w.b, ID_B, "pc-b").session_lock_held());
    // Held like any session lock: let go when Unity closes with nothing to send.
    close_unity(&w.b);
    b.tick(at(t0, 50));
    assert!(remote_lock(&w.url).is_none());
}

#[test]
fn a_backup_that_could_not_be_sent_yet_is_not_told_as_a_conflict_before_the_retry() {
    let w = World::new();
    let t0 = Instant::now();
    let hook = w.bare.join("hooks").join("pre-receive");
    fs::write(
        &hook,
        "#!/bin/sh\nwhile read old new ref; do\n  case \"$ref\" in\n    refs/heads/vcc-git-sync/conflict/*) echo refused >&2; exit 1;;\n  esac\ndone\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    put(&w.a, "one.txt", "1\n");
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 24));
    let held = b.tick(at(t0, 35));
    assert_eq!(b.status().state, "paused-conflict");
    assert!(held.notices.is_empty(), "not yet a conflict: {held:?}");
    // The server takes the backup again: merged, still without a notice.
    fs::remove_file(&hook).unwrap();
    let merged = b.tick(at(t0, 100));
    assert!(merged.ran.contains(&"auto-merge".to_string()), "{merged:?}");
    assert!(merged.notices.is_empty(), "{merged:?}");
    assert_eq!(b.status().state, "idle", "{:?}", b.status());
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
}

#[test]
fn a_wait_for_launch_ends_and_shows_the_pause_when_the_project_pauses() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    // A holds the lock and changed the same file B changes: B pauses.
    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    fs::write(w.a.join("Assets/note.txt"), "A\n").unwrap();
    assert!(a.push().unwrap().pushed);
    fs::write(w.b.join("Assets/note.txt"), "B, longer\n").unwrap();
    b.mark_dirty(at(t0, 12));
    assert!(b.start_wait_launch(stub.clone(), None, at(t0, 25)));
    let first = b.tick(at(t0, 25));
    assert!(first.ran.contains(&"push".to_string()), "{first:?}");
    assert!(b.is_paused());
    b.tick(at(t0, 31));
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert_eq!(b.status().state, "paused-conflict", "{:?}", b.status());
    // A new wait on a paused project is refused and the row keeps the pause.
    assert!(!b.start_wait_launch(stub, None, at(t0, 40)));
    assert!(!b.waiting_launch());
    assert_eq!(b.status().state, "paused-conflict");
    assert!(!w.tmp.path.join("launched.txt").exists());
}

#[test]
fn a_lock_lost_during_an_auto_merge_stays_recorded_as_lost() {
    let w = World::new();
    let b = w.engine(&w.b, ID_B, "pc-b");
    assert_eq!(b.acquire_session_lock().unwrap().state, "mine");
    let eager = steal_from_b(&w);
    put(&w.a, "one.txt", "1\n");
    assert!(eager.push().unwrap().pushed);
    put(&w.b, "two.txt", "2\n");
    let report = b.push().unwrap();
    assert_eq!(report.phase, "paused-conflict", "{report:?}");
    assert!(!report.auto_merged);
    let state = state_json(&w.b);
    assert_eq!(state["lock_state"], "lost", "{state}");
    assert_eq!(state["session_lock"], false, "{state}");
    assert_eq!(state["session_lock_lost"], true, "{state}");
    // Not retried behind the user's back, and the conflict is not "waiting".
    assert!(!b.auto_merge_waiting());
    assert!(b.retry_auto_merge().unwrap().is_none());
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
}

#[test]
fn the_row_carries_the_other_pcs_lock_oid_and_drops_it_when_free() {
    let w = World::new();
    let t0 = Instant::now();
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);
    let a = w.engine(&w.a, ID_A, "pc-a");
    let held = a.acquire_session_lock().unwrap();
    open_unity(&w.b);
    b.tick(at(t0, 12));
    assert_eq!(b.status().lock_owner.as_deref(), Some("pc-a"));
    assert_eq!(b.status().lock_oid.as_deref(), Some(held.oid.as_str()));
    close_unity(&w.b);
    a.release_session_lock().unwrap();
    b.tick(at(t0, 20));
    b.tick(at(t0, 60));
    assert!(b.status().lock_owner.is_none(), "{:?}", b.status());
    assert!(b.status().lock_oid.is_none(), "{:?}", b.status());
}

#[test]
fn a_wait_for_launch_survives_a_deferred_auto_merge_and_launches_once_merged() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);

    // PC-A holds the session lock while PC-B also has an unsent local edit.
    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 12));
    let locked = b.tick(at(t0, 23));
    assert_eq!(locked.ran, vec!["push"], "{locked:?}");
    assert_eq!(b.status().state, "locked", "{:?}", b.status());

    // User starts "終わったら起動" on PC-B.
    assert!(b.start_wait_launch(stub.clone(), Some("pc-a".to_string()), at(t0, 30)));
    assert_eq!(b.status().state, "waiting-launch");

    // PC-A edits a different file and pushes while still holding the lock.
    put(&w.a, "one.txt", "1\n");
    assert!(a.push().unwrap().pushed);
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-a"));

    // PC-B's push retry diverges and defers the safe auto-merge because the lock is busy.
    // The wait must remain active.
    let deferred = b.tick(at(t0, 54));
    assert_eq!(deferred.ran, vec!["push"], "{deferred:?}");
    assert!(deferred.notices.is_empty(), "{deferred:?}");
    assert!(b.is_paused());
    assert!(w.engine(&w.b, ID_B, "pc-b").auto_merge_waiting());
    assert!(b.waiting_launch());
    assert!(b.status().waiting_launch);
    assert_eq!(b.status().state, "waiting-launch", "{:?}", b.status());

    // Subsequent ticks while PC-A still holds the lock keep the wait alive.
    for secs in [56, 60] {
        let waiting = b.tick(at(t0, secs));
        assert!(waiting.notices.is_empty(), "{waiting:?}");
        assert!(b.waiting_launch());
        assert!(b.status().waiting_launch);
        assert_eq!(b.status().state, "waiting-launch", "{:?}", b.status());
        assert!(!w.tmp.path.join("launched.txt").exists());
    }

    // PC-A closes and releases the lock; the next wait poll lands the auto-merge
    // and launches Unity (well before next_pull at t0 + 114).
    a.release_session_lock().unwrap();
    let launched = b.tick(at(t0, 66));
    assert_eq!(launched.ran, vec!["auto-merge", "launch"], "{launched:?}");
    assert!(launched.notices.is_empty(), "{launched:?}");
    assert!(!b.is_paused());
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert_eq!(b.status().state, "idle", "{:?}", b.status());
    assert!(w.tmp.path.join("launched.txt").exists());
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    assert!(w.b.join("Assets/one.txt").exists());
    assert!(w.b.join("Assets/two.txt").exists());
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-b"));
}

#[test]
fn a_wait_for_launch_cancels_on_the_row_when_deferred_auto_merge_becomes_a_real_conflict() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let store = AnnouncedNotices::new();
    let mut b = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_timing(timing())
        .with_announced(store.clone());
    settle(&mut b, t0, 11);

    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 12));
    assert_eq!(b.tick(at(t0, 23)).ran, vec!["push"]);
    assert!(b.start_wait_launch(stub, Some("pc-a".to_string()), at(t0, 30)));

    put(&w.a, "one.txt", "1\n");
    assert!(a.push().unwrap().pushed);

    // Deferred auto-merge while PC-A holds the lock keeps the wait.
    let deferred = b.tick(at(t0, 54));
    assert!(deferred.notices.is_empty(), "{deferred:?}");
    assert!(b.waiting_launch());
    assert_eq!(b.status().state, "waiting-launch");
    let intermediate = b.tick(at(t0, 56));
    assert!(intermediate.notices.is_empty(), "{intermediate:?}");
    assert!(b.waiting_launch());

    // Before releasing, PC-A also modifies the same file as PC-B.
    put(&w.a, "two.txt", "from a\n");
    assert!(a.push().unwrap().pushed);
    a.release_session_lock().unwrap();

    // Wait poll sees the lock free, retries the auto-merge, hits a real conflict,
    // cancels the wait, says so on the row, and raises only the Conflict notice.
    let paused = b.tick(at(t0, 60));
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert!(b.is_paused());
    assert!(!w.engine(&w.b, ID_B, "pc-b").auto_merge_waiting());
    assert_eq!(b.status().state, "paused-conflict", "{:?}", b.status());
    assert!(!w.tmp.path.join("launched.txt").exists());
    assert!(
        paused
            .notices
            .iter()
            .any(|n| n.kind == NoticeKind::Conflict && n.key == "paused-conflict"),
        "{paused:?}"
    );
    assert!(
        !paused.notices.iter().any(|n| n.kind == NoticeKind::Error),
        "the pause's own notice is enough; no second OS notification: {paused:?}"
    );
    assert!(
        b.status().message.starts_with(WAIT_LAUNCH_CANCELLED_TEXT),
        "{:?}",
        b.status()
    );
    assert_eq!(
        store.last(&w.b),
        Some((NoticeKind::Conflict, "paused-conflict".to_string()))
    );

    for secs in [70, 120, 180] {
        assert!(b.tick(at(t0, secs)).notices.is_empty());
    }
}

#[test]
fn a_wait_for_launch_that_finds_a_conflict_only_at_launch_says_so_on_the_row() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let store = AnnouncedNotices::new();
    let mut b = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_timing(timing())
        .with_announced(store.clone());
    settle(&mut b, t0, 11);

    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    put(
        &w.b, "two.txt", "2
",
    );
    b.mark_dirty(at(t0, 12));
    assert_eq!(b.tick(at(t0, 23)).ran, vec!["push"]);
    assert!(b.start_wait_launch(stub, Some("pc-a".to_string()), at(t0, 30)));

    // PC-A changes the same file, sends it and lets go before PC-B looks
    // again: PC-B finds the conflict only in the launch's own fetch.
    put(
        &w.a, "two.txt", "from a
",
    );
    assert!(a.push().unwrap().pushed);
    a.release_session_lock().unwrap();

    let paused = b.tick(at(t0, 54));
    assert!(paused.ran.contains(&"launch".to_string()), "{paused:?}");
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert_eq!(b.status().state, "paused-conflict", "{:?}", b.status());
    assert!(!w.tmp.path.join("launched.txt").exists());
    assert!(
        !paused.notices.iter().any(|n| n.kind == NoticeKind::Error),
        "the pause's own notice is enough; no second OS notification: {paused:?}"
    );
    assert!(
        b.status().message.starts_with(WAIT_LAUNCH_CANCELLED_TEXT),
        "{:?}",
        b.status()
    );
    for secs in [70, 120, 180] {
        assert!(b
            .tick(at(t0, secs))
            .notices
            .iter()
            .all(|n| n.kind != NoticeKind::Error));
    }
}

#[test]
fn a_wait_for_launch_survives_deferred_auto_merge_resolved_by_periodic_recheck() {
    let w = World::new();
    let t0 = Instant::now();
    let stub = unity_stub(&w.tmp.path);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0).with_timing(timing());
    settle(&mut b, t0, 11);

    let a = w.engine(&w.a, ID_A, "pc-a");
    assert_eq!(a.acquire_session_lock().unwrap().state, "mine");
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 12));
    assert_eq!(b.tick(at(t0, 23)).ran, vec!["push"]);
    assert!(b.start_wait_launch(stub, Some("pc-a".to_string()), at(t0, 30)));

    put(&w.a, "one.txt", "1\n");
    assert!(a.push().unwrap().pushed);
    assert_eq!(b.tick(at(t0, 54)).ran, vec!["push"]);
    assert!(b.waiting_launch());
    assert!(w.engine(&w.b, ID_B, "pc-b").auto_merge_waiting());

    // PC-A releases the lock, and a wake forces recheck_pause before wait.next_poll (t0 + 59).
    a.release_session_lock().unwrap();
    b.wake();
    let launched = b.tick(at(t0, 56));
    assert_eq!(launched.ran, vec!["auto-merge", "launch"], "{launched:?}");
    assert!(launched.notices.is_empty(), "{launched:?}");
    assert!(!b.waiting_launch());
    assert!(!b.status().waiting_launch);
    assert!(w.tmp.path.join("launched.txt").exists());
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    assert_eq!(lock_host(&w.bare).as_deref(), Some("pc-b"));
}

/// A bare-repo `pre-receive` hook that rejects `refs/heads/main` with a
/// changing number on each attempt while `fail-quota` exists, leaving lock ref
/// pushes untouched.
fn install_counting_main_hook(bare: &Path) {
    let hooks = bare.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join("pre-receive");
    fs::write(
        &path,
        "#!/bin/sh\n\
         dir=\"${GIT_DIR:-.}\"\n\
         while read old new ref; do\n\
           case \"$ref\" in\n\
             refs/heads/main)\n\
               if [ -f \"$dir/fail-quota\" ]; then\n\
                 n=0\n\
                 if [ -f \"$dir/fail-count\" ]; then\n\
                   n=$(cat \"$dir/fail-count\")\n\
                 fi\n\
                 n=$((n + 1))\n\
                 printf '%s\\n' \"$n\" > \"$dir/fail-count\"\n\
                 echo \"quota free ${n}000 is below the margin 2147483648\" >&2\n\
                 exit 1\n\
               fi\n\
               ;;\n\
           esac\n\
         done\n\
         exit 0\n",
    )
    .unwrap();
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

#[test]
fn repeated_errors_with_changing_numbers_notify_once_and_different_error_classes_notify_separately()
{
    let w = World::new();
    let t0 = Instant::now();
    let store = AnnouncedNotices::new();
    let mut b = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_announced(store.clone());
    settle(&mut b, t0, 11);

    install_counting_main_hook(&w.bare);
    fs::write(w.bare.join("fail-quota"), "").unwrap();
    put(&w.b, "quota.txt", "q\n");
    b.mark_dirty(at(t0, 20));

    // First failure: raises one error notice and updates the row message.
    let first = b.tick(at(t0, 31));
    assert_eq!(kinds(&first), vec![NoticeKind::Error], "{first:?}");
    assert_eq!(b.status().state, "error");
    assert!(
        first.notices[0].message.contains("quota free 1000"),
        "{first:?}"
    );
    assert!(
        b.status().message.contains("quota free 1000"),
        "{:?}",
        b.status()
    );
    let first_key = first.notices[0].key.clone();

    // Retries with changing numbers keep the row message current without a new notice.
    let second = b.tick(at(t0, 70));
    assert_eq!(second.ran, vec!["push"], "{second:?}");
    assert!(second.notices.is_empty(), "{second:?}");
    assert!(
        b.status().message.contains("quota free 2000"),
        "{:?}",
        b.status()
    );

    let third = b.tick(at(t0, 110));
    assert_eq!(third.ran, vec!["push"], "{third:?}");
    assert!(third.notices.is_empty(), "{third:?}");
    assert!(
        b.status().message.contains("quota free 3000"),
        "{:?}",
        b.status()
    );

    // A restarted syncer sharing the store suppresses the repeated error too.
    let mut b_restarted = w
        .syncer(&w.b, ID_B, "pc-b", t0)
        .with_announced(store.clone());
    let restarted = b_restarted.tick(at(t0, 115));
    assert_eq!(restarted.ran, vec!["push"], "{restarted:?}");
    assert!(restarted.notices.is_empty(), "{restarted:?}");
    assert!(
        b_restarted.status().message.contains("quota free 4000"),
        "{:?}",
        b_restarted.status()
    );

    // A different error class on the same project gets its own notice.
    let merge_head = w.b.join(".git").join("MERGE_HEAD");
    let head_oid = git_ok(&w.b, &["rev-parse", "HEAD"]);
    fs::write(&merge_head, format!("{head_oid}\n")).unwrap();
    let different = b.tick(at(t0, 150));
    assert_eq!(kinds(&different), vec![NoticeKind::Error], "{different:?}");
    assert_ne!(different.notices[0].key, first_key);
    assert!(
        different.notices[0].message.contains("merge"),
        "{different:?}"
    );
    let still_different = b.tick(at(t0, 190));
    assert!(still_different.notices.is_empty(), "{still_different:?}");

    // Clearing the condition clears the marker so a later failure notifies again.
    fs::remove_file(&merge_head).unwrap();
    fs::remove_file(w.bare.join("fail-quota")).unwrap();
    let cleared = b.tick(at(t0, 230));
    assert!(cleared.notices.is_empty(), "{cleared:?}");
    assert_eq!(b.status().state, "idle", "{:?}", b.status());
    assert_eq!(b.status().phase, "synced", "{:?}", b.status());
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/quota.txt"));
    assert_eq!(store.last(&w.b), None);

    fs::write(w.bare.join("fail-quota"), "").unwrap();
    put(&w.b, "quota2.txt", "q2\n");
    b.mark_dirty(at(t0, 240));
    let rearmed = b.tick(at(t0, 251));
    assert_eq!(kinds(&rearmed), vec![NoticeKind::Error], "{rearmed:?}");
    assert_eq!(rearmed.notices[0].key, first_key);
    let rearmed_retry = b.tick(at(t0, 290));
    assert!(rearmed_retry.notices.is_empty(), "{rearmed_retry:?}");
}

#[test]
fn low_disk_error_uses_a_stable_key_and_distinguishes_other_message_errors() {
    use std::io::Write;
    let w = World::new();
    let t0 = Instant::now();
    let mut b = ProjectSyncer::new(
        &w.b,
        w.options(ID_B, "pc-b").disk_margin_bytes(u64::MAX),
        settings(),
        t0,
    )
    .unwrap();

    let first = b.tick(at(t0, 11));
    assert_eq!(kinds(&first), vec![NoticeKind::Error], "{first:?}");
    assert!(
        first.notices[0].message.contains("disk free ")
            && first.notices[0].message.contains("is below the margin"),
        "{first:?}"
    );
    assert_eq!(
        first.notices[0].key,
        "message:disk free # is below the margin #"
    );

    // Nudge disk free bytes and retry: no duplicate notice.
    let mut scratch = fs::File::create(w.tmp.path.join("nudge.bin")).unwrap();
    scratch.write_all(&vec![0x55u8; 64 * 1024]).unwrap();
    scratch.sync_all().unwrap();
    let retry = b.tick(at(t0, 50));
    assert_eq!(retry.ran, vec!["push"], "{retry:?}");
    assert!(retry.notices.is_empty(), "{retry:?}");

    // Another Error::Message class on the same project gets its own notice.
    let head_oid = git_ok(&w.b, &["rev-parse", "HEAD"]);
    fs::write(w.b.join(".git").join("MERGE_HEAD"), format!("{head_oid}\n")).unwrap();
    let different = b.tick(at(t0, 90));
    assert_eq!(kinds(&different), vec![NoticeKind::Error], "{different:?}");
    assert_ne!(different.notices[0].key, first.notices[0].key);
}
