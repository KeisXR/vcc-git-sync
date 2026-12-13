// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M3b service layer end to end, without a window: the same calls the Tauri
//! commands make. PC-A and PC-B are two sandbox clones of one temporary bare
//! repository, both switched on through the real registry.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vcc_git_sync::autosync::AutoSettings;
use vcc_git_sync::conflict::{Choice, Take};
use vcc_git_sync::engine::{Engine, EngineOptions};
use vcc_git_sync::git_ops::init_repository;
use vcc_git_sync::registry::{add_manual, list_registry, registry_options, set_enabled};
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};
use vcc_git_sync::service::{tray_for, tray_menu_line, AppService, Tuner};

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
            "vcc-git-sync-m3b-svc-{}-{nanos}-{n}",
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

struct World {
    tmp: Temp,
    bare: PathBuf,
    a: PathBuf,
    b: PathBuf,
    config: PathBuf,
    vcc: PathBuf,
}

fn put(dir: &Path, name: &str, body: &str) {
    let file = dir.join("Assets").join(name);
    fs::write(&file, body).unwrap();
    fs::write(
        dir.join("Assets").join(format!("{name}.meta")),
        format!("guid: {name}\n"),
    )
    .unwrap();
}

fn tuner(tmp: &Path) -> Tuner {
    let vrc = tmp.join("missing-vrc-get").display().to_string();
    Arc::new(move |options: EngineOptions| options.disk_margin_bytes(0).vrc_get(vrc.clone()))
}

impl World {
    fn new() -> Self {
        static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
        let template =
            TEMPLATE.get_or_init(|| common::build_template("m3b-service", Self::build_peers));
        let tmp = Temp::new();
        common::instantiate(
            template,
            &tmp.path,
            "remote.git",
            &[("pc-a", "source"), ("pc-b", "remote.git")],
        );
        let bare = tmp.path.join("remote.git");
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

    /// PC-A pushes the first commit, then PC-B clones it.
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

    fn registry(&self) -> vcc_git_sync::registry::RegistryOptions {
        registry_options(Some(&self.config), Some(&self.vcc))
    }

    fn service(&self) -> AppService {
        AppService::new(self.registry(), self.tmp.path.join("vcc-git-sync-desktop"))
            .with_tuner(tuner(&self.tmp.path))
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

fn bare_has(bare: &Path, spec: &str) -> bool {
    Command::new("git")
        .current_dir(bare)
        .args(["cat-file", "-e", spec])
        .output()
        .unwrap()
        .status
        .success()
}

fn both_idle(service: &AppService) -> bool {
    let st = service.statuses();
    st.len() == 2 && st.iter().all(|s| s.state == "idle" && s.last_ok.is_some())
}

#[test]
fn the_service_starts_only_the_switched_on_projects_and_syncs_them() {
    let w = World::new();
    let service = w.service();
    assert!(service.statuses().is_empty());
    service.start().unwrap();
    // Nothing was saved: starting never shows "waiting for saves to settle".
    wait_for("both projects idle", 60, || {
        let st = service.statuses();
        assert!(st.iter().all(|s| s.state != "waiting"), "{st:?}");
        both_idle(&service)
    });
    // Saving the settings restarts the worker. Still no save to wait for.
    service.save_settings(&service.settings()).unwrap();
    wait_for("both projects idle after the restart", 60, || {
        let st = service.statuses();
        assert!(st.iter().all(|s| s.state != "waiting"), "{st:?}");
        both_idle(&service)
    });
    let enabled = list_registry(&w.registry())
        .unwrap()
        .projects
        .iter()
        .filter(|p| p.enabled)
        .count();
    assert_eq!(tray_label(&service, enabled), "同期済み 2 件");

    put(&w.a, "svc.txt", "hello\n");
    wait_for("PC-B to receive the file", 60, || {
        w.b.join("Assets").join("svc.txt").exists()
    });
    assert!(bare_has(&w.bare, "refs/heads/main:Assets/svc.txt"));
    assert!(service.notices().is_empty(), "{:?}", service.notices());

    // Switching PC-B off stops its syncer. The files stay. The switch
    // is refused while a Git operation is in progress, and the pull that
    // brought svc.txt may still hold `.git/index.lock` (seen on Windows),
    // so ask again until that pull is out of the way.
    wait_for("PC-B to accept the switch", 30, || {
        set_enabled(&w.registry(), &w.b, false).is_ok()
    });
    service.refresh().unwrap();
    wait_for("PC-B to stop", 20, || service.statuses().len() == 1);
    assert!(w.b.join("Assets").join("svc.txt").exists());
    service.stop();
}

fn tray_label(service: &AppService, enabled: usize) -> String {
    service.tray(enabled).label
}

#[test]
fn a_conflict_reaches_the_log_and_is_resolved_through_the_service() {
    use vcc_git_sync::autosync::NoticeKind;
    let w = World::new();
    let service = w.service();
    service.start().unwrap();
    wait_for("both projects idle", 60, || both_idle(&service));

    // Unity opens on PC-B: PC-B takes the session lock (DESIGN §6.3), so
    // PC-A keeps its edit as a local commit until PC-B has sent its own.
    fs::create_dir_all(w.b.join("Temp")).unwrap();
    fs::write(w.b.join("Temp").join("UnityLockfile"), "").unwrap();
    wait_for("PC-B to hold the session lock", 60, || {
        bare_has(&w.bare, "refs/vcc-git-sync/lock")
    });
    let note = |dir: &Path| dir.join("Assets").join("note.txt");
    fs::write(note(&w.a), "from A\n").unwrap();
    fs::write(note(&w.b), "from B, longer\n").unwrap();
    wait_for("PC-A to wait for the lock", 60, || {
        service.statuses().iter().any(|s| {
            Path::new(&s.path) == w.a.as_path()
                && s.state == "locked"
                && s.lock_owner.is_some()
                && s.lock_heartbeat_at.is_some()
        })
    });
    fs::remove_file(w.b.join("Temp").join("UnityLockfile")).unwrap();
    wait_for("the conflict notice", 60, || {
        service
            .notices()
            .iter()
            .any(|n| n.notice.kind == NoticeKind::Conflict)
    });
    let conflicts: Vec<_> = service
        .notices()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::Conflict)
        .collect();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].notice.project, "pc-a");
    // The notice carries the folder spelled like the status row, so a screen
    // can find the row even when two projects share a folder name.
    assert!(
        service
            .statuses()
            .iter()
            .any(|s| s.path == conflicts[0].notice.path),
        "{conflicts:?}"
    );
    assert!(vcc_git_sync::pathsafe::same_path(Path::new(&conflicts[0].notice.path), &w.a).unwrap());
    // The statuses are published after the worker's tick ends.
    wait_for("the tray to say a conflict waits", 30, || {
        service.tray(2).label.starts_with("要対応")
    });
    // PC-B is told once that PC-A saved a conflict branch; it is not paused.
    wait_for("PC-B's peer-conflict notice", 60, || {
        service
            .notices()
            .iter()
            .any(|n| n.notice.kind == NoticeKind::PeerConflict)
    });
    let peer: Vec<_> = service
        .notices()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::PeerConflict)
        .collect();
    assert_eq!(peer.len(), 1, "{peer:?}");
    assert_eq!(peer[0].notice.project, "pc-b");
    assert!(
        peer[0].notice.key.starts_with("vcc-git-sync/conflict/"),
        "{peer:?}"
    );
    assert!(peer[0].notice.message.contains("相手の PC（"), "{peer:?}");
    assert!(
        peer[0].notice.message.contains("何もしなくて大丈夫"),
        "{peer:?}"
    );
    assert_eq!(
        vcc_git_sync::service::notice_title(&peer[0].notice),
        "[相手の競合] pc-b"
    );

    let view = service.conflict_view(&w.a).unwrap();
    assert_eq!(view.conflict_count, 1, "{view:?}");
    let file = &view.files[0];
    assert_eq!(file.file.path, "Assets/note.txt");
    assert!(!file.file.local.as_ref().unwrap().host.is_empty());
    // Not started project paths are refused.
    assert!(service.conflict_view(&w.tmp.path.join("source")).is_err());
    // Missing choice is refused; the worktree is untouched.
    assert!(service.conflict_apply(&w.a, &[]).is_err());
    assert_eq!(fs::read_to_string(note(&w.a)).unwrap(), "from A\n");

    let report = service
        .conflict_apply(
            &w.a,
            &[Choice {
                path: "Assets/note.txt".to_string(),
                take: Take::Local,
            }],
        )
        .unwrap();
    assert!(report.pushed, "{report:?}");
    // The screen and the tray read the statuses right after the apply. They
    // must not keep showing the conflict until the worker's next cycle ends.
    let after = service.statuses();
    let a_status = after
        .iter()
        .find(|s| Path::new(&s.path) == w.a.as_path())
        .unwrap_or_else(|| panic!("{after:?}"));
    assert_ne!(a_status.state, "paused-conflict", "{after:?}");
    assert!(
        !service.tray(2).label.starts_with("要対応"),
        "{:?}",
        service.tray(2)
    );
    wait_for("PC-B to take PC-A's choice", 60, || {
        fs::read_to_string(note(&w.b)).unwrap_or_default() == "from A\n"
    });
    wait_for("both projects idle again", 60, || both_idle(&service));
    // PC-A's branch is in `main` now: PC-B's notice is withdrawn by itself.
    wait_for("the peer-conflict notice to be withdrawn", 60, || {
        service
            .notices()
            .iter()
            .all(|n| n.notice.kind != NoticeKind::PeerConflict)
    });
    // What is left: PC-A's lock wait while PC-B had Unity open, and its conflict.
    let kinds: Vec<NoticeKind> = service.notices().iter().map(|n| n.notice.kind).collect();
    assert_eq!(kinds, vec![NoticeKind::Lock, NoticeKind::Conflict]);
    service.dismiss(Some(service.notices()[1].id));
    assert_eq!(service.notices().len(), 1);
    service.dismiss(None);
    assert!(service.notices().is_empty());
    service.stop();
}

#[test]
fn a_real_project_in_the_config_never_gets_a_syncer() {
    let w = World::new();
    // A config row that says enabled, for a folder that is not a marked
    // sandbox and where sync was never started in place (no record).
    let real = w.tmp.path.join("real-project");
    write_project(&real);
    git(
        &w.tmp.path,
        &["init", "-q", "-b", "main", real.to_str().unwrap()],
    );
    git(&real, &["remote", "add", "origin", "file:///nowhere.git"]);
    let mut text = fs::read_to_string(&w.config).unwrap();
    text.push_str(&format!(
        "\n[[project]]\nname = \"real-project\"\npath = {:?}\nremote = \"file:///nowhere.git\"\nbranch = \"main\"\nenabled = true\nsource = \"manual\"\n",
        real.display().to_string()
    ));
    fs::write(&w.config, text).unwrap();
    let service = w.service();
    service.start().unwrap();
    wait_for("the two sandboxes", 60, || both_idle(&service));
    assert!(service
        .statuses()
        .iter()
        .all(|s| !s.path.contains("real-project")));
    assert!(service.notices().is_empty(), "{:?}", service.notices());
    service.stop();
}

#[cfg(unix)]
#[test]
fn token_registration_through_the_service_keeps_no_copy() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let vault = w.tmp.path.join("vault.txt");
    let script = w.tmp.path.join("helper.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nvault='{}'\ncase \"$1\" in\n  store) cat > \"$vault\" ;;\n  get) cat >/dev/null; [ -f \"$vault\" ] && cat \"$vault\" ;;\n  erase) cat >/dev/null; rm -f \"$vault\" ;;\nesac\n",
            vault.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let gitconfig = w.tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        format!("[credential]\n\thelper = {}\n", script.display()),
    )
    .unwrap();
    let service = w
        .service()
        .with_credentials(vcc_git_sync::credentials::CredentialStore {
            config_file: Some(gitconfig),
        });
    assert!(!service.token_state().registered);
    let token = "tok-SECRET-0123456789abcdef";
    let state = service
        .token_register("https://forgejo.example.test/", "alice", token)
        .unwrap();
    assert!(state.registered, "{state:?}");
    assert_eq!(state.username, "alice");
    assert!(fs::read_to_string(&vault).unwrap().contains(token));
    let settings = fs::read_to_string(w.config.with_file_name("settings.json")).unwrap();
    assert!(!settings.contains(token), "{settings}");
    assert!(settings.contains("forgejo.example.test"));
    let json = serde_json::to_string(&service.token_state()).unwrap();
    assert!(!json.contains(token));
    assert!(!service.token_forget().unwrap().registered);
}

#[test]
fn the_tray_text_follows_the_worst_state_and_claims_sync_only_when_every_project_succeeded() {
    use vcc_git_sync::autosync::ProjectStatus;
    let status = |state: &str, ok: bool| ProjectStatus {
        path: "p".to_string(),
        name: "p".to_string(),
        state: state.to_string(),
        phase: String::new(),
        message: String::new(),
        dirty: false,
        unity_running: false,
        unity_source: String::new(),
        unity_process_check: "off".to_string(),
        last_run: None,
        last_ok: ok.then(|| "t".to_string()),
        lock_owner: None,
        lock_heartbeat_at: None,
        lock_stale: false,
        lock_oid: None,
        waiting_launch: false,
        repair: None,
    };
    assert_eq!(tray_for(&[], 0).label, "停止中");
    assert_eq!(tray_for(&[status("idle", true)], 1).label, "同期済み 1 件");
    assert_eq!(
        tray_for(&[status("starting", false)], 1).label,
        "同期オン 1 件"
    );
    assert_eq!(
        tray_for(&[status("idle", true), status("offline", false)], 2).label,
        "オフライン"
    );
    assert_eq!(
        tray_for(&[status("idle", true), status("locked", false)], 2).label,
        "ロック待ち"
    );
    assert_eq!(
        tray_for(
            &[status("paused-conflict", false), status("error", false)],
            2
        )
        .label,
        "要対応 1 件"
    );
    assert_eq!(
        tray_for(&[status("unity-running", false)], 1).label,
        "Unity 起動中"
    );
}

#[test]
fn the_tray_says_what_stopped_and_the_menu_line_follows_the_live_state() {
    use vcc_git_sync::autosync::ProjectStatus;
    let status = |state: &str| ProjectStatus {
        path: "p".to_string(),
        name: "p".to_string(),
        state: state.to_string(),
        phase: String::new(),
        message: String::new(),
        dirty: false,
        unity_running: false,
        unity_source: String::new(),
        unity_process_check: "off".to_string(),
        last_run: None,
        last_ok: Some("t".to_string()),
        lock_owner: None,
        lock_heartbeat_at: None,
        lock_stale: false,
        lock_oid: None,
        waiting_launch: false,
        repair: None,
    };
    // One kind of stop: say which, and what to do. Not "競合など" for a
    // missing folder or a suspected Unity crash.
    for (state, needle) in [
        ("paused-conflict", "競合しています"),
        ("paused-open-unsynced", "復帰の操作"),
        ("unity-crash-suspected", "Unity の異常終了"),
        ("paused-missing", "フォルダが見つかりません"),
    ] {
        let tray = tray_for(&[status("idle"), status(state)], 2);
        assert_eq!(tray.label, "要対応 1 件", "{state}");
        assert!(tray.detail.contains(needle), "{state}: {tray:?}");
        assert!(tray.detail.contains("一覧を開いて"), "{state}: {tray:?}");
    }
    assert!(!tray_for(&[status("paused-missing")], 1)
        .detail
        .contains("競合"));
    let mixed = tray_for(&[status("paused-conflict"), status("paused-missing")], 2);
    assert_eq!(mixed.label, "要対応 2 件");
    assert!(mixed.detail.contains("それぞれ"), "{mixed:?}");

    // Offline: not only "sending" (a failed pull has nothing to send).
    let offline = tray_for(&[status("offline")], 1);
    assert!(
        offline.detail.contains("サーバーに届きません"),
        "{offline:?}"
    );

    // The menu's first line: the usual sentence while syncing, the live
    // state otherwise.
    let usual = "変更を自動で送り、定期的に取得します。";
    assert_eq!(tray_menu_line(&[status("idle")], usual), usual);
    assert_eq!(tray_menu_line(&[], usual), usual);
    let line = tray_menu_line(&[status("idle"), status("offline")], usual);
    assert!(line.starts_with("オフライン："), "{line}");
    assert!(!line.contains("変更を自動で送り"), "{line}");
    let line = tray_menu_line(&[status("paused-missing")], usual);
    assert!(line.starts_with("要対応 1 件："), "{line}");
}

// ---- 同期して Unity を起動 (§10.1) and the open-unsynced recovery (§4.4) ----

/// A fake editor: records its arguments next to itself and exits at once.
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

fn set_unity_path(config: &Path, value: &Path) {
    let mut settings = AutoSettings::load(config);
    settings.unity_path = value.display().to_string();
    settings.save(config).unwrap();
}

#[test]
fn launch_syncs_first_and_starts_the_editor_only_when_synced() {
    use std::sync::Barrier;
    let w = World::new();
    // The worker never pulls during this test: its first cycle runs at
    // start (nothing to take yet), and the next pull is an hour later.
    let mut settings = AutoSettings::load(&w.config);
    settings.debounce_seconds = 3600;
    settings.pull_interval_seconds = 3600;
    settings.save(&w.config).unwrap();
    let service = w.service().with_engine_wait(Duration::from_secs(1));
    // Not switched on (not started yet): refused.
    assert!(service.launch_unity(&w.b).is_err());
    service.start().unwrap();
    wait_for("both first cycles", 60, || both_idle(&service));
    // PC-A sends a file PC-B does not have yet.
    put(&w.a, "launch.txt", "from A\n");
    let url = vcc_git_sync::pathsafe::file_url(&w.bare).unwrap();
    let sent = Engine::open(
        &w.a,
        EngineOptions::new(&url, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "pc-a")
            .disk_margin_bytes(0)
            .vrc_get(w.tmp.path.join("missing-vrc-get").display().to_string()),
    )
    .unwrap()
    .push()
    .unwrap();
    assert!(sent.pushed, "{sent:?}");
    let received = || w.b.join("Assets").join("launch.txt").exists();
    let launched = w.tmp.path.join("launched.txt");

    // No editor at the configured place: refused before anything runs.
    set_unity_path(&w.config, &w.tmp.path.join("no-such-unity"));
    let err = service.launch_unity(&w.b).unwrap_err().to_string();
    assert!(err.contains("見つかりません"), "{err}");
    assert!(!received());

    let stub = unity_stub(&w.tmp.path);
    set_unity_path(&w.config, &stub);

    // Unity is open (the lockfile): refused, nothing pulled or started.
    fs::create_dir_all(w.b.join("Temp")).unwrap();
    fs::write(w.b.join("Temp").join("UnityLockfile"), "").unwrap();
    let err = service.launch_unity(&w.b).unwrap_err().to_string();
    assert!(err.contains("Unity が開いています"), "{err}");
    fs::remove_file(w.b.join("Temp").join("UnityLockfile")).unwrap();
    assert!(!received());
    assert!(!launched.exists());

    // Another sync holds the engine lock past the wait: refused, nothing ran.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let holder = {
        let (b, entered, release) = (w.b.clone(), entered.clone(), release.clone());
        std::thread::spawn(move || {
            vcc_git_sync::engine::occupy_engine_lock(&b, entered, release).unwrap()
        })
    };
    entered.wait();
    let err = service.launch_unity(&w.b).unwrap_err().to_string();
    assert!(err.contains("もう一度押してください"), "{err}");
    assert!(!received());
    assert!(!launched.exists());
    release.wait();
    holder.join().unwrap();

    // A lock that is let go within the wait: the launch waits, pulls, starts.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let holder = {
        let (b, entered, release) = (w.b.clone(), entered.clone(), release.clone());
        std::thread::spawn(move || {
            vcc_git_sync::engine::occupy_engine_lock(&b, entered, release).unwrap()
        })
    };
    entered.wait();
    let letter = {
        let release = release.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            release.wait();
        })
    };
    let outcome = service.launch_unity(&w.b).unwrap();
    letter.join().unwrap();
    holder.join().unwrap();
    assert!(outcome.launched, "{outcome:?}");
    assert!(outcome.reason.is_empty(), "{outcome:?}");
    assert_eq!(outcome.editor, stub.display().to_string());
    assert!(received(), "the launch pulls before it starts Unity");
    let args = fs::read_to_string(&launched).unwrap();
    assert!(args.contains("-projectPath"), "{args}");
    assert!(args.contains("pc-b"), "{args}");
    service.stop();
}

#[test]
fn open_unsynced_is_recovered_from_the_screen_and_the_worker_resumes() {
    use std::sync::atomic::AtomicBool;
    let w = World::new();
    // Unity "opens" on PC-B just before its fetch, while `trip` is set.
    let b_id = vcc_git_sync::identity::identity_for(&w.b, None, None)
        .unwrap()
        .owner;
    let trip = Arc::new(AtomicBool::new(false));
    let flag = trip.clone();
    let base = tuner(&w.tmp.path);
    let tuned: Tuner = Arc::new(move |options: EngineOptions| {
        let mine = options.install_id == b_id;
        let options = base(options);
        if !mine {
            return options;
        }
        let flag = flag.clone();
        options.unity_probe(Arc::new(move |step: &str| {
            step == "fetch" && flag.load(Ordering::SeqCst)
        }))
    });
    let service =
        AppService::new(w.registry(), w.tmp.path.join("vcc-git-sync-desktop")).with_tuner(tuned);
    service.start().unwrap();
    wait_for("both projects idle", 60, || both_idle(&service));
    let state_of_b = |service: &AppService| {
        service
            .statuses()
            .into_iter()
            .find(|s| s.name == "pc-b")
            .map(|s| s.state)
            .unwrap_or_default()
    };
    let interrupt = |service: &AppService| {
        trip.store(true, Ordering::SeqCst);
        wait_for("PC-B paused as open-unsynced", 60, || {
            state_of_b(service) == "paused-open-unsynced"
        });
        trip.store(false, Ordering::SeqCst);
    };

    interrupt(&service);
    assert!(service
        .notices()
        .iter()
        .any(|n| n.notice.title.contains("同期の途中で Unity が開かれました")));
    assert!(service.tray(2).label.starts_with("要対応"));

    // The launch does not start Unity from here, and says what to do.
    let stub = unity_stub(&w.tmp.path);
    set_unity_path(&w.config, &stub);
    let outcome = service.launch_unity(&w.b).unwrap();
    assert!(!outcome.launched, "{outcome:?}");
    assert!(outcome.reason.contains("同期をやり直す"), "{outcome:?}");
    assert!(!w.tmp.path.join("launched.txt").exists());

    // While Unity is open, neither choice runs.
    fs::create_dir_all(w.b.join("Temp")).unwrap();
    fs::write(w.b.join("Temp").join("UnityLockfile"), "").unwrap();
    let view = service.recover_view(&w.b).unwrap();
    assert!(view.open_unsynced && view.unity_open, "{view:?}");
    let err = service.recover_open(&w.b, "retry").unwrap_err().to_string();
    assert!(err.contains("Unity が開いています"), "{err}");
    fs::remove_file(w.b.join("Temp").join("UnityLockfile")).unwrap();
    assert_eq!(state_of_b(&service), "paused-open-unsynced");

    // 同期をやり直す: the pause is lifted and PC-B syncs again.
    let view = service.recover_view(&w.b).unwrap();
    assert!(view.open_unsynced && !view.unity_open, "{view:?}");
    assert!(view.preview.contains("retry"), "{view:?}");
    let report = service.recover_open(&w.b, "retry").unwrap();
    assert_ne!(report.phase, "open-unsynced", "{report:?}");
    wait_for("both projects idle after retry", 60, || both_idle(&service));

    // この状態を記録する: what was written meanwhile is committed and sent.
    interrupt(&service);
    put(&w.b, "recorded.txt", "kept\n");
    let view = service.recover_view(&w.b).unwrap();
    assert!(
        view.changes.iter().any(|line| line.contains("Assets/")),
        "{view:?}"
    );
    let report = service.recover_open(&w.b, "record").unwrap();
    // Committed here only; the resumed worker sends it.
    assert!(report.committed, "{report:?}");
    assert!(!report.pushed, "{report:?}");
    assert_ne!(report.phase, "open-unsynced", "{report:?}");
    wait_for("the recorded file on the server", 60, || {
        bare_has(&w.bare, "refs/heads/main:Assets/recorded.txt")
    });
    wait_for("PC-A to receive it", 60, || {
        w.a.join("Assets").join("recorded.txt").exists()
    });
    wait_for("both projects idle after record", 60, || {
        both_idle(&service)
    });

    // Nothing left to recover.
    let err = service
        .recover_open(&w.b, "record")
        .unwrap_err()
        .to_string();
    assert!(err.contains("必要な状態ではありません"), "{err}");
    service.stop();
}

#[test]
fn start_and_save_settings_never_drop_statuses_to_stopped() {
    let w = World::new();
    let service = Arc::new(w.service());
    service.start().unwrap();
    // Immediately after start(), enabled projects are already seeded as
    // "starting" (never empty / "停止中").
    let immediate = service.statuses();
    assert_eq!(immediate.len(), 2, "{immediate:?}");
    assert_ne!(service.tray(immediate.len()).label, "停止中");

    wait_for("both projects idle", 60, || both_idle(&service));

    // Poll statuses continuously from another thread while save_settings
    // restarts the hub; it must never observe an empty status list.
    let stop_poll = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_empty = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let svc_poll = Arc::clone(&service);
    let stop_flag = Arc::clone(&stop_poll);
    let empty_flag = Arc::clone(&saw_empty);
    let observer = std::thread::spawn(move || {
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            if svc_poll.statuses().is_empty() {
                empty_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let mut next = service.settings();
    next.debounce_seconds = 15;
    service.save_settings(&next).unwrap();
    stop_poll.store(true, std::sync::atomic::Ordering::Relaxed);
    observer.join().unwrap();

    assert!(
        !saw_empty.load(std::sync::atomic::Ordering::Relaxed),
        "statuses() must stay populated while save_settings restarts the hub"
    );
    assert_eq!(service.statuses().len(), 2);
    service.stop();
}

#[test]
fn sync_now_wakes_only_a_started_project_and_runs_on_the_worker() {
    let w = World::new();
    // Long waits, so only the wake can explain a prompt push or pull.
    AutoSettings {
        debounce_seconds: 600,
        pull_interval_seconds: 600,
        retry_seconds: 600,
        ..AutoSettings::default()
    }
    .save(&w.config)
    .unwrap();
    let service = w.service();
    let refused = service.sync_now(&w.a).unwrap_err().to_string();
    assert!(refused.contains("オンになっていません"), "{refused}");
    service.start().unwrap();
    wait_for("both projects idle", 60, || both_idle(&service));
    let state = |path: &Path| {
        service
            .statuses()
            .into_iter()
            .find(|s| Path::new(&s.path) == path)
            .map(|s| s.state)
            .unwrap_or_default()
    };

    // A save waits for its quiet time; sync_now sends it.
    put(
        &w.a, "now.txt", "now
",
    );
    wait_for("PC-A to wait for the quiet time", 60, || {
        state(&w.a) == "waiting"
    });
    service.sync_now(&w.a).unwrap();
    wait_for("PC-A to push", 60, || {
        bare_has(&w.bare, "refs/heads/main:Assets/now.txt")
    });
    // Nothing to send on PC-B and its pull is ten minutes away.
    service.sync_now(&w.b).unwrap();
    wait_for("PC-B to pull", 60, || {
        w.b.join("Assets").join("now.txt").exists()
    });

    // Unity is open on PC-A: the wake does not send. Once Unity closed, a
    // wake sends without the quiet time that closing starts.
    fs::create_dir_all(w.a.join("Temp")).unwrap();
    fs::write(w.a.join("Temp").join("UnityLockfile"), "").unwrap();
    wait_for("PC-A to see Unity", 60, || state(&w.a) == "unity-running");
    put(
        &w.a,
        "from-unity.txt",
        "u
",
    );
    service.sync_now(&w.a).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(state(&w.a), "unity-running");
    assert!(!bare_has(&w.bare, "refs/heads/main:Assets/from-unity.txt"));
    fs::remove_file(w.a.join("Temp").join("UnityLockfile")).unwrap();
    service.sync_now(&w.a).unwrap();
    wait_for("PC-A to push after Unity closed", 60, || {
        bare_has(&w.bare, "refs/heads/main:Assets/from-unity.txt")
    });

    // A folder that is not on, or a switched-off project: refused, nothing starts.
    let other = service
        .sync_now(&w.tmp.path.join("source"))
        .unwrap_err()
        .to_string();
    assert!(other.contains("オンになっていません"), "{other}");
    wait_for("PC-B to accept the switch", 30, || {
        set_enabled(&w.registry(), &w.b, false).is_ok()
    });
    service.refresh().unwrap();
    wait_for("PC-B to stop", 20, || service.statuses().len() == 1);
    assert!(service.sync_now(&w.b).is_err());
    assert_eq!(service.statuses().len(), 1);
    service.stop();
    assert!(service.sync_now(&w.a).is_err());
}

#[test]
fn restore_apply_expecting_refuses_what_the_view_did_not_show() {
    let w = World::new();
    // Long waits: the workers move only when woken, so PC-A does not pull
    // PC-B's commit on its own between the view and the click.
    AutoSettings {
        debounce_seconds: 600,
        pull_interval_seconds: 600,
        retry_seconds: 600,
        ..AutoSettings::default()
    }
    .save(&w.config)
    .unwrap();
    let service = w.service();
    let head = |dir: &Path| {
        let out = git(dir, &["rev-parse", "HEAD"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let v1 = head(&w.a);
    let off = service
        .restore_apply_expecting(&w.a, &v1, &[], &v1)
        .unwrap_err()
        .to_string();
    assert!(off.contains("オンになっていません"), "{off}");
    service.start().unwrap();
    wait_for("both projects idle", 60, || both_idle(&service));
    put(&w.a, "mine.txt", "mine\n");
    service.sync_now(&w.a).unwrap();
    wait_for("PC-A to push", 60, || {
        bare_has(&w.bare, "refs/heads/main:Assets/mine.txt")
    });
    service.sync_now(&w.b).unwrap();
    wait_for("PC-B to pull", 60, || {
        w.b.join("Assets").join("mine.txt").exists()
    });
    wait_for("both projects idle again", 60, || both_idle(&service));

    let viewed = service.restore_view(&w.a, &v1, &[]).unwrap();
    let viewed_head = viewed.head.clone().unwrap();
    assert_eq!(viewed_head, head(&w.a));
    put(&w.b, "fromb.txt", "from pc-b\n");
    service.sync_now(&w.b).unwrap();
    wait_for("PC-B to push", 60, || {
        bare_has(&w.bare, "refs/heads/main:Assets/fromb.txt")
    });

    let refused = service
        .restore_apply_expecting(&w.a, &v1, &[], &viewed_head)
        .unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert!(
        refused
            .report
            .messages
            .iter()
            .any(|m| m == vcc_git_sync::engine::RESTORE_SERVER_MOVED_TEXT),
        "{refused:?}"
    );
    assert!(refused.commit.is_none());
    // Taken in, not undone.
    assert!(w.a.join("Assets").join("fromb.txt").exists());
    assert!(w.a.join("Assets").join("mine.txt").exists());

    // Looked at again and confirmed: restored, and PC-B gets it.
    wait_for("PC-A idle after the refusal", 60, || both_idle(&service));
    let fresh = service.restore_view(&w.a, &v1, &[]).unwrap();
    assert_eq!(fresh.disappear, 4, "{fresh:?}");
    let restored = service
        .restore_apply_expecting(&w.a, &v1, &[], fresh.head.as_deref().unwrap())
        .unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert_eq!(restored.plan.changes, fresh.changes);
    assert!(!w.a.join("Assets").join("fromb.txt").exists());
    service.sync_now(&w.b).unwrap();
    wait_for("PC-B to get the restore", 60, || {
        !w.b.join("Assets").join("fromb.txt").exists()
            && !w.b.join("Assets").join("mine.txt").exists()
    });
    service.stop();
}

// ---------------------------------------------------------------------------
// 2026-12-04: notices across hub restarts, "終わったら起動", lock owner on launch

fn direct_engine(w: &World, path: &Path, id: &str, host: &str) -> Engine {
    let url = vcc_git_sync::pathsafe::file_url(&w.bare).unwrap();
    Engine::open(
        path,
        EngineOptions::new(&url, id, host)
            .disk_margin_bytes(0)
            .vrc_get(w.tmp.path.join("missing-vrc-get").display().to_string()),
    )
    .unwrap()
}

/// Retries while the service's worker holds the engine lock.
fn when_free<T>(mut op: impl FnMut() -> vcc_git_sync::error::Result<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match op() {
            Err(vcc_git_sync::error::Error::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return other.unwrap(),
        }
    }
}

fn state_of(service: &AppService, path: &Path) -> Option<vcc_git_sync::autosync::ProjectStatus> {
    service
        .statuses()
        .into_iter()
        .find(|s| Path::new(&s.path) == path)
}

#[test]
fn a_conflict_is_told_once_across_hub_restarts_and_again_by_a_new_app() {
    use std::sync::atomic::AtomicUsize;
    use vcc_git_sync::autosync::{NoticeKind, SyncNotice};
    let w = World::new();
    // PC-B is already paused on a conflict when the app starts.
    fs::write(w.a.join("Assets/note.txt"), "A\n").unwrap();
    let a = direct_engine(&w, &w.a, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "pc-a");
    assert_eq!(a.push().unwrap().phase, "synced");
    fs::write(w.b.join("Assets/note.txt"), "B, longer\n").unwrap();
    let b = direct_engine(&w, &w.b, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "pc-b");
    assert_eq!(b.push().unwrap().phase, "paused-conflict");
    let told = Arc::new(AtomicUsize::new(0));
    let counter = told.clone();
    let service = w
        .service()
        .with_notice_hook(Arc::new(move |notice: SyncNotice| {
            if notice.kind == NoticeKind::Conflict {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }));
    let conflicts = |service: &AppService| {
        service
            .notices()
            .iter()
            .filter(|n| n.notice.kind == NoticeKind::Conflict)
            .count()
    };
    let paused = |service: &AppService| {
        state_of(service, &w.b).is_some_and(|s| s.state == "paused-conflict")
    };
    service.start().unwrap();
    wait_for("the conflict notice", 60, || conflicts(&service) == 1);
    wait_for("PC-B paused", 60, || paused(&service));
    // Saving the settings and starting again make new syncers. Once each
    // has shown the pause, the notice has been decided: not again.
    service.save_settings(&service.settings()).unwrap();
    wait_for("PC-B paused after the restart", 60, || paused(&service));
    service.start().unwrap();
    wait_for("PC-B paused after the second start", 60, || {
        paused(&service)
    });
    assert_eq!(told.load(Ordering::SeqCst), 1);
    assert_eq!(conflicts(&service), 1, "{:?}", service.notices());
    service.stop();
    // A new app process (a new service) says it once again.
    let fresh = w.service();
    fresh.start().unwrap();
    wait_for("the new app's conflict notice", 60, || {
        conflicts(&fresh) == 1
    });
    wait_for("PC-B paused in the new app", 60, || paused(&fresh));
    assert_eq!(conflicts(&fresh), 1);
    fresh.stop();
}

#[test]
fn a_launch_names_the_other_pc_and_can_wait_for_it_through_the_service() {
    use vcc_git_sync::autosync::SessionTiming;
    let w = World::new();
    let mut settings = AutoSettings::load(&w.config);
    settings.debounce_seconds = 3600;
    settings.pull_interval_seconds = 3600;
    settings.save(&w.config).unwrap();
    let service = w
        .service()
        .with_engine_wait(Duration::from_secs(5))
        .with_session_timing(SessionTiming {
            heartbeat: Duration::from_secs(300),
            wait_launch_poll: Duration::from_millis(200),
            launch_grace: Duration::from_secs(3600),
        });
    // Not started: refused.
    assert!(service.start_wait_launch(&w.b).is_err());
    service.start().unwrap();
    wait_for("both first cycles", 60, || both_idle(&service));
    // No editor: refused, nothing waits.
    set_unity_path(&w.config, &w.tmp.path.join("no-such-unity"));
    let err = service.start_wait_launch(&w.b).unwrap_err().to_string();
    assert!(err.contains("見つかりません"), "{err}");
    let stub = unity_stub(&w.tmp.path);
    set_unity_path(&w.config, &stub);
    // Unity open here: refused.
    fs::create_dir_all(w.b.join("Temp")).unwrap();
    fs::write(w.b.join("Temp").join("UnityLockfile"), "").unwrap();
    let err = service.start_wait_launch(&w.b).unwrap_err().to_string();
    assert!(err.contains("Unity が開いています"), "{err}");
    fs::remove_file(w.b.join("Temp").join("UnityLockfile")).unwrap();
    assert!(state_of(&service, &w.b).is_some_and(|s| !s.waiting_launch));

    // Another PC holds the session lock.
    let other = direct_engine(&w, &w.a, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "pc-a");
    let held = when_free(|| other.acquire_session_lock());
    assert_eq!(held.state, "mine");
    let blocked = service.launch_unity(&w.b).unwrap();
    assert!(!blocked.launched, "{blocked:?}");
    assert_eq!(blocked.lock_owner.as_deref(), Some("pc-a"));
    assert!(blocked.lock_heartbeat_at.is_some());
    assert!(!blocked.lock_stale);
    assert_eq!(blocked.lock_oid.as_deref(), Some(held.oid.as_str()));
    assert!(
        blocked.reason.contains("pc-a が編集中"),
        "{}",
        blocked.reason
    );
    // A live lock is not taken over.
    let err = service
        .takeover_lock(&w.b, &held.oid)
        .unwrap_err()
        .to_string();
    assert!(err.contains("まだ応答があります"), "{err}");
    let launched = w.tmp.path.join("launched.txt");
    assert!(!launched.exists());

    // Wait, then cancel: nothing starts even after the lock is free.
    service.start_wait_launch(&w.b).unwrap();
    let waiting = state_of(&service, &w.b).unwrap();
    assert_eq!(waiting.state, "waiting-launch", "{waiting:?}");
    assert!(waiting.waiting_launch);
    assert!(
        waiting.message.contains("の終了を待っています"),
        "{waiting:?}"
    );
    wait_for("the owner on the waiting row", 30, || {
        state_of(&service, &w.b).is_some_and(|s| {
            s.message == "pc-a の終了を待っています。終わり次第、自動で同期して Unity を開きます。"
        })
    });
    // The row carries the oid to take over, as the launch outcome did.
    wait_for("the lock oid on the waiting row", 30, || {
        state_of(&service, &w.b).and_then(|s| s.lock_oid) == Some(held.oid.clone())
    });
    assert_eq!(service.tray(2).label, "起動待ち");
    service.cancel_wait_launch(&w.b).unwrap();
    wait_for("the wait to end", 30, || {
        state_of(&service, &w.b).is_some_and(|s| !s.waiting_launch && s.state != "waiting-launch")
    });

    // Wait again; when the other PC lets go, the launch runs by itself.
    service.start_wait_launch(&w.b).unwrap();
    when_free(|| other.release_session_lock());
    wait_for("the launch after the other PC let go", 60, || {
        launched.exists()
    });
    wait_for("the row to stop waiting", 30, || {
        state_of(&service, &w.b).is_some_and(|s| !s.waiting_launch)
    });
    let args = fs::read_to_string(&launched).unwrap();
    assert!(args.contains("-projectPath"), "{args}");
    service.stop();
}
