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

use vcc_git_sync::autosync::{AutoSettings, NoticeKind, ProjectSyncer, SyncHub, SyncNotice, Tick};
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
        format!("guid: {name}\n"),
    )
    .unwrap();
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
fn edits_on_both_pcs_never_merge_by_themselves() {
    // Different files on each side are still a divergence. The engine does not
    // merge on its own (DESIGN §0 I-5); the conflict screen takes both with
    // one click. Nothing is lost and nothing is sent in the meantime.
    let w = World::new();
    let t0 = Instant::now();
    let mut a = w.syncer(&w.a, ID_A, "pc-a", t0);
    let mut b = w.syncer(&w.b, ID_B, "pc-b", t0);
    settle(&mut a, t0, 11);
    settle(&mut b, t0, 11);
    put(&w.a, "one.txt", "1\n");
    a.mark_dirty(at(t0, 12));
    assert_eq!(a.tick(at(t0, 23)).ran, vec!["push"]);
    put(&w.b, "two.txt", "2\n");
    b.mark_dirty(at(t0, 24));
    let hit = b.tick(at(t0, 35));
    assert_eq!(kinds(&hit), vec![NoticeKind::Conflict], "{hit:?}");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
    assert!(w.b.join("Assets").join("two.txt").exists());
    let view = conflict::view(&w.engine(&w.b, ID_B, "pc-b")).unwrap();
    assert_eq!(view.conflict_count, 0, "{view:?}");
    let applied = conflict::apply(&w.engine(&w.b, ID_B, "pc-b"), &[]).unwrap();
    assert!(applied.pushed, "{applied:?}");
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/one.txt"));
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/two.txt"));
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
