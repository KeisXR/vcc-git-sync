// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The switch off / on of the resident app (DESIGN §10A.5, T13 and T19) and
//! a project whose folder moved (§10A.6, T18), through the same service calls
//! the Tauri commands make. PC-A and PC-B are sandbox clones of one temporary
//! bare repository, both switched on through the real registry.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vcc_git_sync::autosync::{AutoSettings, NoticeKind};
use vcc_git_sync::engine::{Engine, EngineOptions};
use vcc_git_sync::git_ops::{init_repository, LockIdentity, Repo};
use vcc_git_sync::identity::identity_for;
use vcc_git_sync::registry::{
    add_manual, list_registry, registry_options, remove_config, set_enabled, ProjectRow,
    RegistryOptions,
};
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};
use vcc_git_sync::service::{AppService, Tuner};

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
            "vcc-git-sync-m3c-{}-{nanos}-{n}",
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

fn put(dir: &Path, name: &str, body: &str) {
    fs::write(dir.join("Assets").join(name), body).unwrap();
    fs::write(
        dir.join("Assets").join(format!("{name}.meta")),
        format!("guid: {name}\n"),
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

fn git_text(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn has(dir: &Path, spec: &str) -> bool {
    git(dir, &["cat-file", "-e", spec]).status.success()
}

fn tuner(tmp: &Path) -> Tuner {
    let vrc = tmp.join("missing-vrc-get").display().to_string();
    Arc::new(move |options: EngineOptions| options.disk_margin_bytes(0).vrc_get(vrc.clone()))
}

struct World {
    tmp: Temp,
    bare: PathBuf,
    url: String,
    a: PathBuf,
    b: PathBuf,
    config: PathBuf,
    vcc: PathBuf,
}

impl World {
    fn new() -> Self {
        static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
        let template =
            TEMPLATE.get_or_init(|| common::build_template("m3c-switch", Self::build_peers));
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
        let cfg_dir = tmp.path.join("cfg");
        fs::create_dir_all(&cfg_dir).unwrap();
        let config = cfg_dir.join("config.toml");
        let vcc = tmp.path.join("vcc");
        fs::create_dir_all(&vcc).unwrap();
        let world = Self {
            tmp,
            bare,
            url,
            a,
            b,
            config,
            vcc,
        };
        AutoSettings {
            debounce_seconds: 1,
            pull_interval_seconds: 2,
            retry_seconds: 2,
            ..AutoSettings::default()
        }
        .save(&world.config)
        .unwrap();
        let opts = world.registry();
        for path in [&world.a, &world.b] {
            add_manual(&opts, path).unwrap();
            set_enabled(&opts, path, true).unwrap();
        }
        world
    }

    fn build_peers(root: &Path) {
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
            EngineOptions::new(&url, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "pc-a")
                .disk_margin_bytes(0)
                .vrc_get(root.join("missing-vrc-get").display().to_string()),
        )
        .unwrap()
        .push()
        .unwrap();
        assert_eq!(first.phase, "synced", "{first:?}");
        let b = root.join("pc-b");
        assert!(Command::new("git")
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["clone", &url, "pc-b"])
            .output()
            .unwrap()
            .status
            .success());
        git(&b, &["remote", "set-url", "origin", &url]);
        mark_existing_sandbox(&b, &bare).unwrap();
    }

    fn registry(&self) -> RegistryOptions {
        registry_options(Some(&self.config), Some(&self.vcc))
    }

    fn service(&self) -> AppService {
        AppService::new(self.registry(), self.tmp.path.join("vcc-git-sync-desktop"))
            .with_tuner(tuner(&self.tmp.path))
    }

    fn row(&self, path: &Path) -> ProjectRow {
        let wanted = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        list_registry(&self.registry())
            .unwrap()
            .projects
            .into_iter()
            .find(|row| {
                let p = Path::new(&row.path);
                p == path || fs::canonicalize(p).map(|c| c == wanted).unwrap_or(false)
            })
            .unwrap_or_else(|| panic!("no row for {}", path.display()))
    }

    /// The lock identity the service uses for this clone.
    fn id(&self, path: &Path) -> LockIdentity {
        identity_for(path, None, None).unwrap()
    }

    fn take_lock(&self, path: &Path) -> String {
        Repo::open(path)
            .unwrap()
            .acquire_lock(&self.url, &self.id(path))
            .unwrap()
            .oid
    }

    fn engine(&self, path: &Path) -> Engine {
        let id = self.id(path);
        Engine::open(
            path,
            EngineOptions::new(&self.url, id.owner, id.host)
                .disk_margin_bytes(0)
                .vrc_get(self.tmp.path.join("missing-vrc-get").display().to_string()),
        )
        .unwrap()
    }

    /// Every ref of the server, including the lock ref.
    fn server_refs(&self) -> String {
        git_text(
            &self.bare,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    }

    fn lock(&self) -> Option<(String, String)> {
        let out = git(
            &self.bare,
            &["rev-parse", "--verify", "-q", "refs/vcc-git-sync/lock"],
        );
        if !out.status.success() {
            return None;
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let body = git_text(&self.bare, &["log", "-1", "--format=%B", &oid]);
        let owner = serde_json::from_str::<serde_json::Value>(&body).unwrap()["owner"]
            .as_str()
            .unwrap()
            .to_string();
        Some((oid, owner))
    }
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

/// Every file under `root`, `.git` included: size, modification time, bytes.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, SystemTime, Vec<u8>)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                let rel = entry.path().strip_prefix(root).unwrap().to_path_buf();
                out.insert(
                    rel,
                    (
                        meta.len(),
                        meta.modified().unwrap(),
                        fs::read(entry.path()).unwrap(),
                    ),
                );
            }
        }
    }
    out
}

fn assert_same_tree(
    before: &BTreeMap<PathBuf, (u64, SystemTime, Vec<u8>)>,
    after: &BTreeMap<PathBuf, (u64, SystemTime, Vec<u8>)>,
) {
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .collect();
    assert!(changed.is_empty(), "changed while off: {changed:?}");
}

#[test]
fn t13_switch_off_keeps_everything_and_releases_only_this_pcs_lock() {
    let w = World::new();
    let service = w.service();
    let held = w.take_lock(&w.a);
    git_text(&w.a, &["branch", "vcc-git-sync/conflict/kept-before-off"]);
    put(&w.a, "unsent.txt", "only on A\n");

    // Uncommitted work becomes a local commit; unsent commits are asked about.
    let asked = service.switch_off(&w.a, "ask").unwrap();
    assert_eq!(asked.state, "choose", "{asked:?}");
    assert!(asked.committed, "{asked:?}");
    assert_eq!(asked.unpushed, 1, "{asked:?}");
    assert!(asked.last_commit_at.is_some(), "{asked:?}");
    assert!(asked.message.contains("未送信の変更が 1 件"), "{asked:?}");
    assert!(w.row(&w.a).enabled, "asking keeps the switch on");
    assert_eq!(w.lock().unwrap().0, held, "asking does not touch the lock");
    assert!(git(&w.a, &["status", "--porcelain"]).stdout.is_empty());
    let head = git_text(&w.a, &["rev-parse", "HEAD"]);
    let server_main = git_text(&w.bare, &["rev-parse", "refs/heads/main"]);

    // 「未送信のまま止める」: nothing is sent, the lock is released by CAS.
    let off = service.switch_off(&w.a, "keep").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    assert_eq!(off.lock, "released", "{off:?}");
    assert_eq!(off.unpushed, 1, "{off:?}");
    assert!(w.lock().is_none(), "this PC's lock is released");
    assert_eq!(
        git_text(&w.bare, &["rev-parse", "refs/heads/main"]),
        server_main
    );
    assert!(!has(&w.bare, "refs/heads/main:Assets/unsent.txt"));
    assert_eq!(git_text(&w.a, &["rev-parse", "HEAD"]), head, "no reset");
    assert!(has(&w.a, "HEAD:Assets/unsent.txt"));
    assert!(has(
        &w.a,
        "refs/heads/vcc-git-sync/conflict/kept-before-off"
    ));
    let row = w.row(&w.a);
    assert!(!row.enabled && row.stored && !row.stored_enabled, "{row:?}");
    assert_eq!(row.registration, "disabled");
    assert_eq!(row.unpushed, 1);
    assert_eq!(row.list_label, "同期オフ・未送信 1 件（このPCに保持）");
    assert!(!row.release_pending);

    // While off, the resident app runs nothing for A: no Git, no network.
    let before_a = snapshot(&w.a);
    let before_server = w.server_refs();
    service.start().unwrap();
    assert!(service.retry_off_releases().is_empty());
    wait_for("PC-B to sync", 60, || {
        service
            .statuses()
            .iter()
            .any(|s| s.path.ends_with("pc-b") && s.last_ok.is_some())
    });
    std::thread::sleep(Duration::from_secs(4));
    assert!(service.statuses().iter().all(|s| !s.path.ends_with("pc-a")));
    assert!(service.retry_off_releases().is_empty());
    service.stop();
    assert_same_tree(&before_a, &snapshot(&w.a));
    assert_eq!(w.server_refs(), before_server);
}

#[test]
fn t13_an_unreachable_server_leaves_a_pending_release_that_is_the_only_retry() {
    let w = World::new();
    let service = w.service();
    let held = w.take_lock(&w.a);
    let away = w.tmp.path.join("remote.away");
    fs::rename(&w.bare, &away).unwrap();

    // Nothing unsent: no question, the switch goes off, the release waits.
    let off = service.switch_off(&w.a, "ask").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    assert_eq!(off.lock, "pending", "{off:?}");
    let row = w.row(&w.a);
    assert!(row.release_pending, "{row:?}");
    assert!(row.list_label.contains("ロック解放待ち"), "{row:?}");
    let retried = service.retry_off_releases();
    assert_eq!(retried.len(), 1, "{retried:?}");
    assert_eq!(retried[0].phase, "release-pending", "{retried:?}");

    // Connected again: the retry releases it, and then nothing is retried.
    fs::rename(&away, &w.bare).unwrap();
    assert_eq!(w.lock().unwrap().0, held);
    let retried = service.retry_off_releases();
    assert_eq!(retried.len(), 1, "{retried:?}");
    assert_eq!(retried[0].phase, "idle", "{retried:?}");
    assert!(w.lock().is_none());
    assert!(!w.row(&w.a).release_pending);
    assert!(service.retry_off_releases().is_empty());
}

#[test]
fn t13_a_late_retry_does_not_delete_a_lock_another_pc_took_over() {
    let w = World::new();
    let service = w.service();
    let held = w.take_lock(&w.a);
    let away = w.tmp.path.join("remote.away");
    fs::rename(&w.bare, &away).unwrap();
    assert_eq!(service.switch_off(&w.a, "keep").unwrap().lock, "pending");
    fs::rename(&away, &w.bare).unwrap();

    // PC-B takes the stale lock over explicitly (the only way to take it).
    let taken = Repo::open(&w.b)
        .unwrap()
        .steal_lock(&w.url, &w.id(&w.b), &held)
        .unwrap();
    let retried = service.retry_off_releases();
    assert_eq!(retried.len(), 1, "{retried:?}");
    assert_eq!(retried[0].phase, "idle", "{retried:?}");
    let (oid, owner) = w.lock().unwrap();
    assert_eq!(oid, taken.oid, "PC-B's lock stays");
    assert_eq!(owner, w.id(&w.b).owner);
    assert!(
        service.retry_off_releases().is_empty(),
        "nothing left to retry"
    );
}

#[test]
fn t13_send_first_pushes_then_stops_and_a_refused_send_keeps_it_on() {
    let w = World::new();
    let service = w.service();
    put(&w.a, "sent-first.txt", "A\n");
    let asked = service.switch_off(&w.a, "ask").unwrap();
    assert_eq!(asked.state, "choose", "{asked:?}");

    // PC-B holds the lock: sending is refused, A stays on, nothing is lost.
    let b_lock = w.take_lock(&w.b);
    let refused = service.switch_off(&w.a, "push").unwrap();
    assert_eq!(refused.state, "failed", "{refused:?}");
    assert!(refused.message.contains("オンのまま"), "{refused:?}");
    assert!(w.row(&w.a).enabled);
    assert!(!has(&w.bare, "refs/heads/main:Assets/sent-first.txt"));
    assert_eq!(w.lock().unwrap().0, b_lock, "the other lock is untouched");
    Repo::open(&w.b)
        .unwrap()
        .release_lock(&w.url, &w.id(&w.b), &b_lock)
        .unwrap();

    // 「送信してから止める」: sent, the temporary lock released, then off.
    let off = service.switch_off(&w.a, "push").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    assert_eq!(off.unpushed, 0, "{off:?}");
    assert!(has(&w.bare, "refs/heads/main:Assets/sent-first.txt"));
    assert!(w.lock().is_none());
    let row = w.row(&w.a);
    assert_eq!(row.registration, "disabled");
    assert_eq!(row.list_label, "同期オフ");
}

#[test]
fn switch_off_waits_for_the_running_sync_and_nothing_runs_afterwards() {
    let w = World::new();
    let service = w.service();
    service.start().unwrap();
    wait_for("both projects idle", 60, || {
        let st = service.statuses();
        st.len() == 2 && st.iter().all(|s| s.state == "idle" && s.last_ok.is_some())
    });
    let off = service.switch_off(&w.b, "ask").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    assert_eq!(off.lock, "none", "{off:?}");
    assert_eq!(
        service.statuses().len(),
        1,
        "the syncer stopped before returning"
    );
    let head = git_text(&w.b, &["rev-parse", "HEAD"]);
    put(&w.b, "after-off.txt", "stays local\n");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        git_text(&w.b, &["rev-parse", "HEAD"]),
        head,
        "no commit while off"
    );
    assert!(!has(&w.bare, "refs/heads/main:Assets/after-off.txt"));
    assert!(w.b.join("Assets").join("after-off.txt").exists());
    service.stop();
}

#[test]
fn t19_unsent_off_other_pc_pushes_then_on_saves_both_sides_as_a_conflict() {
    let w = World::new();
    let service = w.service();
    w.take_lock(&w.a);
    put(&w.a, "from-a.txt", "kept on A while off\n");
    let off = service.switch_off(&w.a, "keep").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    assert_eq!(off.lock, "released", "{off:?}");
    let a_head = git_text(&w.a, &["rev-parse", "HEAD"]);

    // PC-B acquires the free lock (no takeover needed), edits, and pushes.
    let b_lock = w.take_lock(&w.b);
    put(&w.b, "from-b.txt", "B edited while A was off\n");
    let sent = w.engine(&w.b).push().unwrap();
    assert!(sent.pushed, "{sent:?}");
    let (oid, owner) = w.lock().unwrap();
    assert_eq!(owner, w.id(&w.b).owner, "PC-B keeps its lock");
    assert_ne!(oid, b_lock, "the push heartbeats B's own lock");

    // On again: fetch, the divergence is saved as a conflict, both kept.
    let on = service.switch_on(&w.a).unwrap();
    let resume = on.resume.clone().unwrap();
    assert_eq!(resume.phase, "paused-conflict", "{resume:?}");
    assert!(on.message.contains("競合"), "{on:?}");
    let branch = resume.conflict_branch.clone().unwrap();
    assert!(has(
        &w.bare,
        &format!("refs/heads/{branch}:Assets/from-a.txt")
    ));
    assert!(has(&w.bare, "refs/heads/main:Assets/from-b.txt"));
    assert!(!has(&w.bare, "refs/heads/main:Assets/from-a.txt"));
    assert!(has(&w.a, &format!("{a_head}:Assets/from-a.txt")));
    assert_eq!(
        fs::read_to_string(w.a.join("Assets").join("from-a.txt")).unwrap(),
        "kept on A while off\n"
    );
    assert_eq!(w.lock().unwrap(), (oid, owner), "the other PC's lock stays");
    assert!(w.row(&w.a).enabled);
}

#[test]
fn turning_on_with_unsent_commits_says_they_are_sent_next_and_the_syncer_sends_them() {
    let w = World::new();
    let service = w.service();
    put(&w.a, "unsent-on.txt", "kept on A while off\n");
    let off = service.switch_off(&w.a, "keep").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    assert_eq!(off.unpushed, 1, "{off:?}");
    service.start().unwrap();

    let on = service.switch_on(&w.a).unwrap();
    let resume = on.resume.clone().unwrap();
    assert_eq!(resume.phase, "pending-push", "{resume:?}");
    assert_eq!(
        on.message,
        "同期をオンにしました。このPCに未送信の変更が 1 件あります。自動同期が続けて送ります。"
    );
    // The text says the syncer sends them: it does, without another click.
    wait_for("the unsent commit on the server", 60, || {
        has(&w.bare, "refs/heads/main:Assets/unsent-on.txt")
    });
    service.stop();
}

#[test]
fn turning_on_while_another_pc_holds_the_lock_says_the_unsent_commits_wait() {
    let w = World::new();
    let service = w.service();
    put(&w.a, "waits.txt", "kept on A while off\n");
    assert_eq!(service.switch_off(&w.a, "keep").unwrap().state, "off");
    w.take_lock(&w.b);

    let on = service.switch_on(&w.a).unwrap();
    let resume = on.resume.clone().unwrap();
    assert_eq!(resume.phase, "pending-push", "{resume:?}");
    assert_eq!(resume.lock_state, "other", "{resume:?}");
    assert!(on.message.starts_with("同期をオンにしました。"), "{on:?}");
    assert!(on.message.contains("未送信の変更が 1 件"), "{on:?}");
    assert!(on.message.contains("ほかのPCが編集中"), "{on:?}");
    assert!(!on.message.contains("続けて送ります"), "{on:?}");
    assert!(!on.message.contains("pending-push"), "{on:?}");
    assert!(!has(&w.bare, "refs/heads/main:Assets/waits.txt"));
}

/// Move a project while its sync is on, as Explorer or ALCOM would.
///
/// The resident app must not keep a handle that blocks this. On Windows a
/// git command that is running at that moment (the test pulls every 2 s)
/// has files open inside the folder, which refuses the move for a moment,
/// so a user would try again; this retries like that. A handle that is
/// held all the time (the old per-folder watches) never lets it through.
fn move_while_syncing(from: &Path, to: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut refused = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return,
            Err(err)
                // 5: Access is denied. 32: the file is used by another process.
                if (err.kind() == std::io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(32))
                    && Instant::now() < deadline =>
            {
                refused += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => panic!(
                "the folder could not be moved while sync was on ({refused} refusals): {err:?}"
            ),
        }
    }
}

fn write_marker(dir: &Path, id: &str) {
    fs::create_dir_all(dir.join(".vcc-git-sync")).unwrap();
    fs::write(
        dir.join(".vcc-git-sync").join("project.json"),
        format!(
            "{{\"v\":1,\"project_id\":\"{id}\",\"created_by\":\"pc\",\"created_at\":\"2026-12-01T00:00:00Z\"}}"
        ),
    )
    .unwrap();
}

#[test]
fn t18_a_moved_folder_pauses_and_a_checked_new_location_resumes_sync() {
    let w = World::new();
    let id = "6f1c2a3e-1b2c-4d5e-8f90-1234567890ab";
    // The config remembers which project this row is.
    let text = fs::read_to_string(&w.config).unwrap();
    let a_line = format!("path = {:?}", w.a.display().to_string());
    assert!(text.contains(&a_line), "{text}");
    fs::write(
        &w.config,
        text.replacen(&a_line, &format!("{a_line}\nproject_id = \"{id}\""), 1),
    )
    .unwrap();
    let service = w.service();
    service.start().unwrap();
    wait_for("both projects idle", 60, || {
        let st = service.statuses();
        st.len() == 2 && st.iter().all(|s| s.state == "idle" && s.last_ok.is_some())
    });
    let server_main = git_text(&w.bare, &["rev-parse", "refs/heads/main"]);

    // ALCOM (or the user) moves the folder away.
    let moved = w.tmp.path.join("moved").join("pc-a");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    move_while_syncing(&w.a, &moved);
    wait_for("Paused(フォルダなし)", 30, || {
        service
            .statuses()
            .iter()
            .any(|s| s.path.ends_with("pc-a") && s.state == "paused-missing")
    });
    assert!(service
        .notices()
        .iter()
        .any(|n| n.notice.kind == NoticeKind::Error
            && n.notice.title.contains("フォルダが見つかりません")));
    assert!(service.tray(2).label.starts_with("要対応"));
    let row = w.row(&w.a);
    assert_eq!(row.registration, "missing");
    assert_eq!(row.list_label, "一時停止（フォルダなし）");
    assert!(
        row.can_relocate && row.can_remove && !row.enabled,
        "{row:?}"
    );
    service.refresh().unwrap();
    wait_for("A's syncer to stop", 20, || service.statuses().len() == 1);
    assert_eq!(
        git_text(&w.bare, &["rev-parse", "refs/heads/main"]),
        server_main
    );
    assert!(
        moved.join("Assets").join("note.txt").is_file(),
        "nothing deleted"
    );

    // The new place must be a marked sandbox (or a real project started in
    // place at that very path) of the same project. A moved folder is neither.
    let refused = service.relocate_project(&w.a, &moved).unwrap_err();
    assert!(
        refused.to_string().contains("マーク済みサンドボックス")
            && refused.to_string().contains("この場所で同期を始める"),
        "{refused}"
    );
    mark_existing_sandbox(&moved, &w.tmp.path.join("source")).unwrap();
    let refused = service.relocate_project(&w.a, &moved).unwrap_err();
    assert!(refused.to_string().contains("project_id"), "{refused}");
    write_marker(&moved, "00000000-1b2c-4d5e-8f90-1234567890ab");
    let refused = service.relocate_project(&w.a, &moved).unwrap_err();
    assert!(refused.to_string().contains("project_id"), "{refused}");
    // Another project's folder (another origin) is refused too.
    let other = w.tmp.path.join("other");
    write_project(&other);
    git(
        &w.tmp.path,
        &["init", "-q", "-b", "main", other.to_str().unwrap()],
    );
    git(
        &other,
        &["remote", "add", "origin", "file:///elsewhere.git"],
    );
    write_marker(&other, id);
    mark_existing_sandbox(&other, &w.tmp.path.join("source")).unwrap();
    let refused = service.relocate_project(&w.a, &other).unwrap_err();
    assert!(refused.to_string().contains("origin"), "{refused}");
    // A row that is already in the config is not a new place.
    let refused = service.relocate_project(&w.a, &w.b).unwrap_err();
    assert!(refused.to_string().contains("すでに設定"), "{refused}");

    write_marker(&moved, id);
    let report = service.relocate_project(&w.a, &moved).unwrap();
    assert!(report.message.contains("同期を再開"), "{report:?}");
    let row = w.row(&moved);
    assert!(row.enabled && row.folder_exists, "{row:?}");
    assert_eq!(row.project_id.as_deref(), Some(id));
    assert!(list_registry(&w.registry())
        .unwrap()
        .projects
        .iter()
        .all(|r| !r.path.ends_with("pc-a") || r.path.contains("moved")));

    // Syncing resumes from the new place.
    put(&moved, "after-move.txt", "moved\n");
    wait_for("PC-B to receive the file from the new place", 60, || {
        w.b.join("Assets").join("after-move.txt").exists()
    });
    service.stop();
}

#[test]
fn t18_taking_a_missing_row_off_the_list_keeps_files_and_server_data() {
    let w = World::new();
    let server = w.server_refs();
    let moved = w.tmp.path.join("elsewhere");
    fs::rename(&w.a, &moved).unwrap();
    let row = w.row(&w.a);
    assert!(row.can_remove && row.can_relocate, "{row:?}");
    remove_config(&w.registry(), &w.a).unwrap();
    assert!(list_registry(&w.registry())
        .unwrap()
        .projects
        .iter()
        .all(|r| !r.path.ends_with("pc-a")));
    assert!(moved.join(".git").is_dir());
    assert!(moved.join("Assets").join("note.txt").is_file());
    assert_eq!(w.server_refs(), server);
}

#[test]
fn enabled_project_stays_eligible_while_busy_and_switch_off_rechecks_after_hold() {
    let w = World::new();
    let service = w.service();
    service.start().unwrap();
    wait_for("both projects idle", 60, || {
        let st = service.statuses();
        st.len() == 2 && st.iter().all(|s| s.state == "idle" && s.last_ok.is_some())
    });

    // A transient `.git/index.lock` makes `can_disable` false in the registry
    // snapshot, yet must not clear `repo_ready` or drop the running syncer on
    // `service.refresh()`.
    let lock = w.a.join(".git").join("index.lock");
    fs::write(&lock, b"busy").unwrap();
    let row = w.row(&w.a);
    assert!(row.repo_ready, "{row:?}");
    assert!(!row.can_disable, "{row:?}");
    service.refresh().unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        service.statuses().len(),
        2,
        "refresh must not drop a busy enabled syncer"
    );

    // An external lock that remains after holding the syncer is still refused.
    let err = service.switch_off(&w.a, "ask").unwrap_err();
    assert!(err.to_string().contains("途中"), "{err}");

    // Once the lock is gone, switching off succeeds.
    fs::remove_file(&lock).unwrap();
    let off = service.switch_off(&w.a, "ask").unwrap();
    assert_eq!(off.state, "off", "{off:?}");
    service.stop();
}
