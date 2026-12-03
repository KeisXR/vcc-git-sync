// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! V11: Unity process detection. A fake lister stands in for the OS in the
//! sync tests; the last section lists real processes (no Unity needed).

mod common;

use std::fs;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vcc_git_sync::autosync::{AutoSettings, ProjectSyncer};
use vcc_git_sync::engine::{Engine, EngineOptions};
use vcc_git_sync::error::Error;
use vcc_git_sync::git_ops::init_repository;
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};
use vcc_git_sync::unity::{
    Freshness, ListFailure, ManualClock, ProcessLister, ProcessView, ProjectArg, SystemLister,
    UnityDetector, UnityMonitor, UnityProcess, CRASH_GRACE,
};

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
            "vcc-git-sync-v11-{}-{nanos}-{n}",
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
            common::build_template("v11-unity", |root| {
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

fn bare_has(bare: &Path, spec: &str) -> bool {
    Command::new("git")
        .current_dir(bare)
        .args(["cat-file", "-e", spec])
        .output()
        .unwrap()
        .status
        .success()
}

type Listing = Result<Vec<UnityProcess>, ListFailure>;

struct Fake(Mutex<Listing>);

impl Fake {
    fn new(listing: Listing) -> Arc<Self> {
        Arc::new(Self(Mutex::new(listing)))
    }
    fn set(&self, listing: Listing) {
        *self.0.lock().unwrap() = listing;
    }
}

impl ProcessLister for Fake {
    fn list_unity(&self) -> Listing {
        self.0.lock().unwrap().clone()
    }
}

fn editor(path: &Path) -> Listing {
    Ok(vec![UnityProcess {
        pid: 42,
        project: ProjectArg::Candidates(vec![path.display().to_string()]),
    }])
}

fn nobody() -> Listing {
    Ok(vec![])
}

fn unknown_editor() -> Listing {
    Ok(vec![UnityProcess {
        pid: 43,
        project: ProjectArg::Unknown,
    }])
}

fn failed() -> Listing {
    Err(ListFailure("test".to_string()))
}

struct Rig {
    w: World,
    fake: Arc<Fake>,
    clock: Arc<ManualClock>,
    detector: Arc<UnityDetector>,
    t0: Instant,
    secs: u64,
}

impl Rig {
    fn new(initial: Listing) -> Self {
        let fake = Fake::new(initial);
        let clock = Arc::new(ManualClock::default());
        let detector = Arc::new(UnityDetector::new(fake.clone(), clock.clone()));
        Self {
            w: World::new(),
            fake,
            clock,
            detector,
            t0: Instant::now(),
            secs: 0,
        }
    }

    fn monitor(&self, path: &Path) -> Arc<UnityMonitor> {
        Arc::new(UnityMonitor::new(self.detector.clone(), path).unwrap())
    }

    fn syncer(&self, path: &Path, id: &str, host: &str) -> ProjectSyncer {
        let options = self.w.options(id, host).unity_monitor(self.monitor(path));
        ProjectSyncer::new(path, options, settings(), self.t0).unwrap()
    }

    /// Moves the simulated time and the detector's clock together.
    fn wait(&mut self, secs: u64) -> Instant {
        self.secs += secs;
        self.clock.advance(Duration::from_secs(secs));
        at(self.t0, self.secs)
    }
}

fn lockfile(project: &Path) -> PathBuf {
    project.join("Temp").join("UnityLockfile")
}

fn head(dir: &Path) -> String {
    git_ok(dir, &["rev-parse", "HEAD"])
}

#[test]
fn i1_a_running_editor_holds_every_operation_and_closing_sends_the_change() {
    let mut r = Rig::new(editor(Path::new("/nonexistent")));
    let b = r.w.b.clone();
    r.fake.set(editor(&b));
    let mut s = r.syncer(&b, ID_B, "pc-b");
    let before = head(&b);
    put(&b, "held.txt", "h\n");
    for _ in 0..5 {
        let now = r.wait(40);
        s.mark_dirty(now);
        let tick = s.tick(now);
        assert!(tick.ran.is_empty(), "{tick:?}");
        assert_eq!(s.status().state, "unity-running");
        assert_eq!(s.status().unity_source, "process");
    }
    assert_eq!(head(&b), before);
    assert!(!bare_has(&r.w.bare, "refs/heads/main:Assets/held.txt"));
    r.fake.set(nobody());
    let now = r.wait(40);
    assert!(
        s.tick(now).ran.is_empty(),
        "the quiet time starts at the close"
    );
    let now = r.wait(11);
    let tick = s.tick(now);
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert!(bare_has(&r.w.bare, "refs/heads/main:Assets/held.txt"));
}

#[test]
fn i2_an_unavailable_listing_without_a_lockfile_syncs_as_before() {
    let mut r = Rig::new(failed());
    let a = r.w.a.clone();
    let mut s = r.syncer(&a, ID_A, "pc-a");
    put(&a, "free.txt", "f\n");
    let now = r.wait(11);
    let tick = s.tick(now);
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert_eq!(s.status().unity_process_check, "unavailable");
    assert!(bare_has(&r.w.bare, "refs/heads/main:Assets/free.txt"));
}

#[test]
fn i3_an_unavailable_listing_with_a_lockfile_stops_until_it_is_gone() {
    let mut r = Rig::new(failed());
    let a = r.w.a.clone();
    let mut s = r.syncer(&a, ID_A, "pc-a");
    fs::create_dir_all(a.join("Temp")).unwrap();
    fs::write(lockfile(&a), "").unwrap();
    put(&a, "wait.txt", "w\n");
    for _ in 0..3 {
        let now = r.wait(20);
        s.mark_dirty(now);
        assert!(s.tick(now).ran.is_empty());
        assert_eq!(s.status().state, "unity-running");
        assert!(s.status().message.contains("Temp/UnityLockfile"));
    }
    fs::remove_file(lockfile(&a)).unwrap();
    let now = r.wait(1);
    s.tick(now);
    let now = r.wait(11);
    let tick = s.tick(now);
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
}

#[test]
fn i4_a_lonely_lockfile_becomes_a_suspected_crash_after_the_grace() {
    let mut r = Rig::new(nobody());
    let a = r.w.a.clone();
    let mut s = r.syncer(&a, ID_A, "pc-a");
    fs::create_dir_all(a.join("Temp")).unwrap();
    fs::write(lockfile(&a), "").unwrap();
    put(&a, "stale.txt", "s\n");
    let mut notices = 0;
    let first = r.wait(1);
    s.mark_dirty(first);
    assert!(s.tick(first).ran.is_empty());
    assert_eq!(s.status().state, "unity-running");
    let now = r.wait(CRASH_GRACE.as_secs() - 5);
    s.tick(now);
    assert_eq!(s.status().state, "unity-running");
    for _ in 0..6 {
        let now = r.wait(10);
        let tick = s.tick(now);
        assert!(tick.ran.is_empty(), "{tick:?}");
        notices += tick.notices.len();
    }
    assert_eq!(s.status().state, "unity-crash-suspected");
    assert_eq!(notices, 1, "announced once");
    assert!(lockfile(&a).exists(), "the tool never removes the lockfile");
    fs::remove_file(lockfile(&a)).unwrap();
    let now = r.wait(1);
    s.tick(now);
    let now = r.wait(11);
    let tick = s.tick(now);
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
}

#[test]
fn i5_an_unattributed_unity_never_becomes_a_crash_suspicion() {
    let mut r = Rig::new(unknown_editor());
    let a = r.w.a.clone();
    let mut s = r.syncer(&a, ID_A, "pc-a");
    fs::create_dir_all(a.join("Temp")).unwrap();
    fs::write(lockfile(&a), "").unwrap();
    for _ in 0..12 {
        let now = r.wait(10);
        assert!(s.tick(now).notices.is_empty());
        assert_eq!(s.status().state, "unity-running");
    }
}

#[test]
fn i6_another_projects_editor_does_not_stop_this_one() {
    let mut r = Rig::new(nobody());
    let (a, b) = (r.w.a.clone(), r.w.b.clone());
    r.fake.set(editor(&b));
    let mut s = r.syncer(&a, ID_A, "pc-a");
    put(&a, "mine.txt", "m\n");
    let now = r.wait(11);
    let tick = s.tick(now);
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert_eq!(s.status().unity_source, "");
}

#[test]
fn i7_the_last_gate_catches_a_unity_that_started_after_the_pre_check() {
    let w = World::new();
    let a = w.a.clone();
    let before = head(&a);
    put(&a, "late.txt", "l\n");
    let options = w
        .options(ID_A, "pc-a")
        .unity_probe(Arc::new(|step: &str| step.starts_with("gate:")));
    let err = Engine::open(&a, options).unwrap().push().unwrap_err();
    assert!(matches!(err, Error::UnityOpen { .. }), "{err:?}");
    assert_eq!(head(&a), before, "main did not move");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/late.txt"));
}

#[test]
fn i8_a_unity_running_before_the_start_leaves_no_persistent_flag() {
    let r = Rig::new(nobody());
    let a = r.w.a.clone();
    r.fake.set(editor(&a));
    put(&a, "early.txt", "e\n");
    let engine = Engine::open(&a, r.w.options(ID_A, "pc-a").unity_monitor(r.monitor(&a))).unwrap();
    let err = engine.push().unwrap_err();
    assert!(matches!(err, Error::UnityOpen { .. }), "{err:?}");
    assert_ne!(engine.status().unwrap().phase, "open-unsynced");
    r.fake.set(nobody());
    let report = engine.push().unwrap();
    assert_eq!(report.phase, "synced", "{report:?}");
}

#[test]
fn i9_repeated_unity_open_ticks_do_not_keep_starting_listings() {
    let mut r = Rig::new(nobody());
    let a = r.w.a.clone();
    r.fake.set(editor(&a));
    let mut s = r.syncer(&a, ID_A, "pc-a");
    for _ in 0..1200 {
        let now = r.wait(0);
        s.tick(now);
        r.clock.advance(Duration::from_millis(500));
    }
    assert!(r.detector.list_calls() <= 21, "{}", r.detector.list_calls());
}

#[test]
fn i10_a_wake_sent_while_unity_quits_acts_soon_after_the_process_exits() {
    let mut r = Rig::new(nobody());
    let a = r.w.a.clone();
    let mut s = r.syncer(&a, ID_A, "pc-a");
    let now = r.wait(11);
    assert_eq!(s.tick(now).ran, vec!["push"]);

    // Unity is open and saved a file.
    r.fake.set(editor(&a));
    fs::create_dir_all(a.join("Temp")).unwrap();
    fs::write(lockfile(&a), "").unwrap();
    put(&a, "quit.txt", "q\n");
    let now = r.wait(1);
    s.mark_dirty(now);
    assert!(s.tick(now).ran.is_empty());
    assert_eq!(s.status().state, "unity-running");

    // An editor plugin calls sync_now while Unity is quitting: the wake
    // reads the list afresh and still sees Unity. While the lockfile is
    // there, the pending wake does not list more often than idle polling.
    s.wake();
    let now = r.wait(1);
    assert!(s.tick(now).ran.is_empty());
    let calls = r.detector.list_calls();
    for _ in 0..5 {
        let now = r.wait(3);
        assert!(s.tick(now).ran.is_empty());
    }
    assert_eq!(r.detector.list_calls(), calls);

    // The lockfile goes first; the process takes a moment longer.
    fs::remove_file(lockfile(&a)).unwrap();
    let now = r.wait(1);
    assert!(s.tick(now).ran.is_empty());
    assert_eq!(s.status().unity_source, "process");
    assert!(!bare_has(&r.w.bare, "refs/heads/main:Assets/quit.txt"));

    // The process is gone. The wake acts within the watch TTL, not after
    // the idle TTL (30 s) the cached "running" listing would last.
    r.fake.set(nobody());
    let now = r.wait(3);
    let tick = s.tick(now);
    assert_eq!(tick.ran, vec!["push"], "{tick:?}");
    assert!(bare_has(&r.w.bare, "refs/heads/main:Assets/quit.txt"));
}

// ---- real processes -------------------------------------------------------

fn real_monitor(project: &Path) -> UnityMonitor {
    UnityMonitor::new(Arc::new(UnityDetector::system()), project).unwrap()
}

/// A process that looks like `Unity -projectPath <path>` to the OS listing.
struct FakeEditor {
    child: std::process::Child,
    _dir: Temp,
}

impl FakeEditor {
    fn start(project_arg: &Path) -> Self {
        let dir = Temp::new();
        #[cfg(unix)]
        let child = {
            // A link, not a copy: macOS kills a copied /bin/bash at start
            // (exit 137). The listing shows the link's path as argv[0].
            let exe = dir.path.join("Unity");
            let bash = ["/bin/bash", "/usr/bin/bash"]
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("bash");
            std::os::unix::fs::symlink(bash, &exe).unwrap();
            Command::new(&exe)
                .args(["-c", "read x", "-projectPath"])
                .arg(project_arg)
                .arg("-useHub")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("cannot start the stand-in editor")
        };
        #[cfg(windows)]
        let child = {
            let exe = dir.path.join("Unity.exe");
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            fs::copy(Path::new(&system).join("System32").join("cmd.exe"), &exe).unwrap();
            Command::new(&exe)
                .args(["/d", "/k", "rem", "-projectPath"])
                .arg(project_arg)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        Self { child, _dir: dir }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for FakeEditor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_for(monitor: &UnityMonitor, want: bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if (monitor.view(Freshness::Fresh) == ProcessView::Running) == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    false
}

#[test]
fn r1_r3_a_real_listing_sees_the_editor_by_its_project_path_and_loses_it_on_kill() {
    let holder = Temp::new();
    let project = holder.path.join("空白 の 日本語 proj");
    fs::create_dir_all(&project).unwrap();
    let monitor = real_monitor(&project);
    let mut editor = FakeEditor::start(&project);
    assert!(wait_for(&monitor, true), "the editor was not found");
    let other = holder.path.join("other");
    fs::create_dir_all(&other).unwrap();
    assert_ne!(
        real_monitor(&other).view(Freshness::Fresh),
        ProcessView::Running
    );
    editor.stop();
    assert!(wait_for(&monitor, false), "the editor is still listed");
}

#[test]
fn r2_a_real_listing_without_unity_is_ok_not_an_error() {
    if std::env::var("VCC_GIT_SYNC_TEST_LISTER_FAIL").is_ok() {
        return;
    }
    let found = SystemLister.list_unity();
    assert!(found.is_ok(), "{found:?}");
}

#[cfg(unix)]
#[test]
fn r5_a_symlinked_project_path_matches() {
    let holder = Temp::new();
    let real = holder.path.join("real proj");
    fs::create_dir_all(&real).unwrap();
    let link = holder.path.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let monitor = real_monitor(&real);
    let mut editor = FakeEditor::start(&link);
    assert!(wait_for(&monitor, true));
    editor.stop();
}

#[cfg(windows)]
fn cmd_out(args: &[&str]) -> String {
    let out = Command::new("cmd").args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[cfg(windows)]
#[test]
fn r4_an_8_3_short_name_matches_the_long_name() {
    let holder = Temp::new();
    let long = holder.path.join("a long project name");
    fs::create_dir_all(&long).unwrap();
    let short = cmd_out(&[
        "/c",
        "for",
        "%I",
        "in",
        &format!("(\"{}\")", long.display()),
        "do",
        "@echo",
        "%~sI",
    ]);
    if short.is_empty() || short.eq_ignore_ascii_case(&long.display().to_string()) {
        eprintln!("8.3 names are not generated on this volume; R4 skipped");
        return;
    }
    let monitor = real_monitor(&long);
    let mut editor = FakeEditor::start(Path::new(&short));
    assert!(wait_for(&monitor, true));
    editor.stop();
}

#[cfg(windows)]
#[test]
fn r5_a_junction_matches() {
    let holder = Temp::new();
    let real = holder.path.join("real proj");
    fs::create_dir_all(&real).unwrap();
    let link = holder.path.join("junction");
    let status = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let monitor = real_monitor(&real);
    let mut editor = FakeEditor::start(&link);
    assert!(wait_for(&monitor, true));
    editor.stop();
}

// ---- F-3: a running fetch is watched ---------------------------------------

/// Points `origin` of `repo` at an upload-pack that sleeps 30 s once `slow`
/// exists, unless it is killed. Returns the `slow` path. Before it exists the
/// script is a plain pass-through, so ls-remote and the pre-checks stay fast.
fn slow_fetch(repo: &Path, dir: &Path) -> PathBuf {
    let script = dir.join("slow-upload-pack.sh");
    let slow = dir.join("slow-upload-pack.flag");
    let posix = |p: &Path| p.display().to_string().replace('\\', "/");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ -e '{}' ]; then sleep 30; fi\nexec git-upload-pack \"$@\"\n",
            posix(&slow)
        ),
    )
    .unwrap();
    let command = format!("sh '{}' ", posix(&script));
    git_ok(repo, &["config", "remote.origin.uploadpack", &command]);
    slow
}

/// `during:*` turns true half a second after it is first asked, and the first
/// ask (right before the fetch starts) makes the upload-pack slow.
fn opens_during_fetch(slow: PathBuf) -> vcc_git_sync::git_ops::UnityProbe {
    let first = OnceLock::new();
    Arc::new(move |step: &str| {
        if !step.starts_with("during:") {
            return false;
        }
        let began = first.get_or_init(|| {
            fs::write(&slow, "slow").unwrap();
            Instant::now()
        });
        began.elapsed() > Duration::from_millis(500)
    })
}

#[test]
fn t12_a_unity_that_opens_during_fetch_stops_it_within_seconds() {
    let w = World::new();
    let (a, b) = (w.a.clone(), w.b.clone());
    put(&a, "far.txt", "f\n");
    let sent = Engine::open(&a, w.options(ID_A, "pc-a"))
        .unwrap()
        .push()
        .unwrap();
    assert_eq!(sent.phase, "synced", "{sent:?}");
    let slow = slow_fetch(&b, &w.tmp.path);
    let before = head(&b);
    let started = Instant::now();
    let report = Engine::open(
        &b,
        w.options(ID_B, "pc-b")
            .unity_probe(opens_during_fetch(slow)),
    )
    .unwrap()
    .pull()
    .unwrap();
    assert_eq!(report.phase, "open-unsynced", "{report:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the fetch was not stopped: {:?}",
        started.elapsed()
    );
    assert_eq!(head(&b), before, "the working tree did not move");
    assert!(!b.join("Assets").join("far.txt").exists());
}

#[test]
fn t12_a_quiet_probe_leaves_the_pull_alone() {
    // A probe that stays false must not cost the pull anything.
    let w = World::new();
    let (a, b) = (w.a.clone(), w.b.clone());
    put(&a, "near.txt", "n\n");
    Engine::open(&a, w.options(ID_A, "pc-a"))
        .unwrap()
        .push()
        .unwrap();
    let report = Engine::open(
        &b,
        w.options(ID_B, "pc-b")
            .unity_probe(Arc::new(|_: &str| false)),
    )
    .unwrap()
    .pull()
    .unwrap();
    assert_eq!(report.phase, "synced", "{report:?}");
    assert!(b.join("Assets").join("near.txt").exists());
}

#[test]
fn t13_steps_that_change_the_tree_are_not_interrupted_by_during() {
    // `during:*` is true for everything except the two download steps. The
    // merge, the commit and the rest never ask for it, so the pull completes.
    let w = World::new();
    let (a, b) = (w.a.clone(), w.b.clone());
    put(&a, "whole.txt", "w\n");
    Engine::open(&a, w.options(ID_A, "pc-a"))
        .unwrap()
        .push()
        .unwrap();
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = asked.clone();
    let probe: vcc_git_sync::git_ops::UnityProbe = Arc::new(move |step: &str| {
        log.lock().unwrap().push(step.to_string());
        step.starts_with("during:") && step != "during:fetch" && step != "during:lfs-fetch"
    });
    let report = Engine::open(&b, w.options(ID_B, "pc-b").unity_probe(probe))
        .unwrap()
        .pull()
        .unwrap();
    assert_eq!(report.phase, "synced", "{report:?}");
    assert!(b.join("Assets").join("whole.txt").exists());
    let asked = asked.lock().unwrap();
    for step in asked.iter().filter(|s| s.starts_with("during:")) {
        assert!(
            step == "during:fetch" || step == "during:lfs-fetch",
            "unexpected watch: {step}"
        );
    }
}

#[test]
fn t12_a_unity_that_opens_during_lfs_fetch_stops_it_within_seconds() {
    let w = World::new();
    let (a, b) = (w.a.clone(), w.b.clone());
    put(&a, "pic.txt", "p\n");
    fs::write(
        a.join("Assets").join("pic.png"),
        b"png-bytes-for-f3-lfs-0001",
    )
    .unwrap();
    fs::write(a.join("Assets").join("pic.png.meta"), "guid: pic\n").unwrap();
    let sent = Engine::open(&a, w.options(ID_A, "pc-a"))
        .unwrap()
        .push()
        .unwrap();
    assert_eq!(sent.phase, "synced", "{sent:?}");
    assert_eq!(sent.lfs_state, "complete", "{sent:?}");

    // An LFS server that accepts and never answers.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let held = Arc::new(Mutex::new(Vec::new()));
    let keep = held.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            keep.lock().unwrap().push(stream);
        }
    });
    git_ok(
        &b,
        &["config", "lfs.url", &format!("http://127.0.0.1:{port}/")],
    );

    let before = head(&b);
    let probe: vcc_git_sync::git_ops::UnityProbe = {
        let first = OnceLock::new();
        Arc::new(move |step: &str| {
            step == "during:lfs-fetch"
                && first.get_or_init(Instant::now).elapsed() > Duration::from_millis(500)
        })
    };
    let started = Instant::now();
    let report = Engine::open(&b, w.options(ID_B, "pc-b").unity_probe(probe))
        .unwrap()
        .pull()
        .unwrap();
    assert_eq!(report.phase, "open-unsynced", "{report:?}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "lfs fetch was not stopped: {:?}",
        started.elapsed()
    );
    assert!(!report.lfs_checked_out, "{report:?}");
    // The merge before it is complete and is not undone.
    assert_ne!(head(&b), before);
}
