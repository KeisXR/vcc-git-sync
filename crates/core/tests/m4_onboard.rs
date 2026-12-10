// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M4 onboarding (DESIGN §10A.4) against a fake Forgejo whose repositories
//! are bare repositories in a temp folder. No real project, ALCOM database,
//! or server is touched.
//!
//! T16 same name, T17 clone, T20 first push, T23 partial import, T10 through
//! the import, and the §8.1 stop.

mod fake_forgejo;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fake_forgejo::{bare_ref, bare_rev, FakeServer, OWNER};
use vcc_git_sync::engine::{Engine, EngineOptions};
use vcc_git_sync::forgejo::{RootUrlCheck, RootUrlStatus, ServerApi};
use vcc_git_sync::onboard::{
    abandon, clone_project, copy_for_onboarding, list_server_projects, onboard, prepare,
    read_journal, CloneRequest, FailPoint, LocalProject, OnboardRequest,
};
use vcc_git_sync::registry::{add_manual, list_registry, set_enabled, RegistryOptions};
use vcc_git_sync::sandbox::sandbox_copy;
use vcc_git_sync::templates::MANAGED_START;
use vcc_git_sync::Result;

const PNG: &[u8] = b"png-bytes-for-the-m4-first-push-0001";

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
            "vcc-git-sync-m4-{}-{nanos}-{n}",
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

fn write_project(dir: &Path) {
    fs::create_dir_all(dir.join("Assets").join("Art")).unwrap();
    fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
    fs::create_dir_all(dir.join("Packages")).unwrap();
    fs::create_dir_all(dir.join("Library")).unwrap();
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
    fs::write(dir.join("Assets").join("Art.meta"), "guid: art\n").unwrap();
    fs::write(dir.join("Assets").join("Art").join("pic.png"), PNG).unwrap();
    fs::write(
        dir.join("Assets").join("Art").join("pic.png.meta"),
        "guid: pic\n",
    )
    .unwrap();
    fs::write(dir.join("Library").join("cache.bin"), b"rebuilt by unity").unwrap();
    fs::write(
        dir.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{}}\n",
    )
    .unwrap();
}

/// A marked sandbox copy of a fresh project, like `sandbox-copy` makes.
fn sandbox(tmp: &Path, name: &str) -> PathBuf {
    let source = tmp.join(format!("{name}-source"));
    write_project(&source);
    let dest = tmp.join("sandboxes").join(name);
    sandbox_copy(&source, Some(&dest)).unwrap();
    // The copy leaves Library behind; Unity would rebuild it here.
    fs::create_dir_all(dest.join("Library")).unwrap();
    fs::write(dest.join("Library").join("cache.bin"), b"rebuilt by unity").unwrap();
    dest
}

fn request(path: &Path, name: &str) -> OnboardRequest {
    OnboardRequest {
        path: path.to_path_buf(),
        repo_name: name.to_string(),
        host: Some("pc-a".to_string()),
        unity: None,
        in_place: false,
        http_token: None,
        token_server: None,
        plain_http: Vec::new(),
        choices: Default::default(),
        fail_at: None,
    }
}

fn options_for(tmp: &Path) -> impl Fn(&Path, &str) -> Result<EngineOptions> {
    let missing = tmp.join("missing-vrc-get").display().to_string();
    move |path: &Path, remote: &str| {
        let id = vcc_git_sync::identity::identity_for(path, None, Some("pc-b".to_string()))?;
        Ok(EngineOptions::new(remote, id.owner, id.host)
            .disk_margin_bytes(0)
            .vrc_get(missing.clone()))
    }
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
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn bare_lock(bare: &Path) -> Option<String> {
    bare_ref(bare, "refs/vcc-git-sync/lock")
}

fn bare_count(bare: &Path) -> String {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["rev-list", "--count", "refs/heads/main"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn bare_files(bare: &Path) -> String {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["ls-tree", "-r", "--name-only", "main"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn lfs_object_count(bare: &Path) -> usize {
    fn walk(dir: &Path, n: &mut usize) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, n);
                } else {
                    *n += 1;
                }
            }
        }
    }
    let mut n = 0;
    walk(&bare.join("lfs").join("objects"), &mut n);
    n
}

/// Every file under `dir` (including `.git`) with its bytes.
fn fingerprint(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            if path.is_dir() {
                out.insert(format!("{rel}/"), Vec::new());
                walk(root, &path, out);
            } else {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if dir.exists() {
        walk(dir, dir, &mut out);
    }
    out
}

/// Server hook: reject `main` or the lock deletion while a flag file exists.
fn install_hook(bare: &Path) {
    let hook = bare.join("hooks").join("pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        "#!/bin/sh\n\
         while read old new ref; do\n\
           if [ \"$ref\" = refs/heads/main ] && [ -f reject-main ]; then echo 'test: main rejected' >&2; exit 1; fi\n\
           case \"$new\" in 0000000000000000000000000000000000000000)\n\
             if [ \"$ref\" = refs/vcc-git-sync/lock ] && [ -f reject-release ]; then echo 'test: release rejected' >&2; exit 1; fi;;\n\
           esac\n\
         done\n\
         exit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn registry(tmp: &Path) -> RegistryOptions {
    let vcc = tmp.join("vcc-root");
    fs::create_dir_all(&vcc).unwrap();
    RegistryOptions {
        config_path: tmp.join("config").join("config.toml"),
        vcc_root: vcc,
    }
}

#[test]
fn plan_is_read_only_and_counts_what_the_first_push_sends() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let before = fingerprint(&project);
    let plan = prepare(&project, None, &server).unwrap();
    assert_eq!(fingerprint(&project), before, "the plan must not write");
    assert!(plan.can_run, "{plan:?}");
    assert_eq!(plan.repo_name, "avatar");
    assert_eq!(plan.owner, OWNER);
    assert!(!plan.integrity.blocking, "{plan:?}");
    assert_eq!(plan.lfs_files, 1, "{plan:?}");
    assert_eq!(plan.lfs_bytes, PNG.len() as u64);
    // ProjectVersion, EditorSettings, VersionControlSettings, note + meta,
    // Art.meta, pic + meta, vpm-manifest. Library is ignored.
    assert_eq!(plan.files, 9, "{plan:?}");
    assert!(plan
        .ignored
        .iter()
        .any(|item| item.path == "Library/" && item.kind == "unity"));
    assert_eq!(plan.unity_version.as_deref(), Some("2022.3.22f1"));
    assert_eq!(server.creates.load(Ordering::Relaxed), 0);
}

#[test]
fn intake_stops_on_8_1_problems_and_changes_nothing() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "broken");
    fs::write(
        project.join("ProjectSettings").join("EditorSettings.asset"),
        "m_SerializationMode: 1\n",
    )
    .unwrap();
    fs::write(project.join("Assets").join("no-meta.txt"), "x\n").unwrap();
    fs::create_dir_all(project.join("Assets").join("NoMetaFolder")).unwrap();
    fs::write(
        project.join("Assets").join("NoMetaFolder").join("a.txt"),
        "a\n",
    )
    .unwrap();
    fs::write(
        project
            .join("Assets")
            .join("NoMetaFolder")
            .join("a.txt.meta"),
        "guid: a\n",
    )
    .unwrap();
    let before = fingerprint(&project);
    let plan = prepare(&project, None, &server).unwrap();
    assert!(plan.integrity.blocking);
    assert!(!plan.can_run);
    let codes: Vec<(&str, &str)> = plan
        .integrity
        .findings
        .iter()
        .filter(|item| item.severity == "block")
        .map(|item| (item.code.as_str(), item.path.as_str()))
        .collect();
    assert!(
        codes.contains(&("force-text", "ProjectSettings/EditorSettings.asset")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("missing-meta", "Assets/no-meta.txt")),
        "{codes:?}"
    );
    assert!(
        codes.contains(&("missing-meta", "Assets/NoMetaFolder")),
        "{codes:?}"
    );

    let report = onboard(&request(&project, "broken"), &server).unwrap();
    assert_eq!(report.status, "blocked", "{report:?}");
    assert!(report.message.contains("missing-meta"), "{report:?}");
    assert_eq!(fingerprint(&project), before);
    assert!(!project.join(".git").exists());
    assert_eq!(server.creates.load(Ordering::Relaxed), 0);
}

#[test]
fn offline_server_is_reported_without_changes() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    server.offline.store(true, Ordering::Relaxed);
    let project = sandbox(tmp.path(), "avatar");
    let before = fingerprint(&project);
    let plan = prepare(&project, None, &server).unwrap();
    assert!(!plan.server_ok);
    assert!(!plan.can_run);
    assert!(!plan.integrity.blocking, "the §8.1 result is still shown");
    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "blocked");
    assert_eq!(fingerprint(&project), before);
}

#[test]
fn import_then_clone_round_trip_and_registry() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(
        report.steps,
        ["init", "marker", "create", "protect", "commit", "push", "release"],
        "{report:?}"
    );
    let bare = server.bare("avatar");
    let head = git_ok(&project, &["rev-parse", "HEAD"]);
    assert_eq!(bare_rev(&bare).as_deref(), Some(head.as_str()));
    assert!(bare_lock(&bare).is_none(), "lock must be released");
    assert!(lfs_object_count(&bare) >= 1);
    let files = bare_files(&bare);
    assert!(files.contains(".vcc-git-sync/project.json"), "{files}");
    assert!(files.contains("Assets/Art/pic.png"), "{files}");
    assert!(!files.contains("Library/"), "{files}");
    assert!(git_ok(&project, &["status", "--porcelain"]).is_empty());

    // The switch is the caller's: after the import the row turns on as usual.
    let opts = registry(tmp.path());
    add_manual(&opts, &project).unwrap();
    let turned = set_enabled(&opts, &project, true).unwrap();
    assert!(turned.changed);
    let row = turned.project.unwrap();
    assert!(row.enabled);
    assert_eq!(row.onboard, "");
    assert_eq!(row.project_id, report.project_id);

    // Normal sync takes over: clean, nothing ahead, no lock.
    let options = options_for(tmp.path())(&project, &report.remote.clone().unwrap()).unwrap();
    let status = Engine::open(&project, options).unwrap().status().unwrap();
    assert_eq!(status.ahead, 0, "{status:?}");
    assert_eq!(status.behind, 0, "{status:?}");
    assert_eq!(status.lock_state, "free", "{status:?}");

    // List ②: the repository is "here" by origin on this PC.
    let local = vec![LocalProject {
        path: project.display().to_string(),
        remote: row.remote.clone(),
        project_id: None,
    }];
    let listing = list_server_projects(&server, &local).unwrap();
    assert!(listing.projects.is_empty(), "{listing:?}");
    assert_eq!(listing.here.len(), 1);
    // The other PC has nothing, so it is offered there.
    let other = list_server_projects(&server, &[]).unwrap();
    assert_eq!(other.projects.len(), 1);
    assert_eq!(other.projects[0].repo.name, "avatar");
    assert_eq!(
        Some(other.projects[0].project_id.clone()),
        report.project_id
    );

    // C on "the MacBook": clone, restore, register.
    let dest = tmp.path().join("mac").join("avatar");
    let make = options_for(tmp.path());
    let cloned = clone_project(
        &CloneRequest {
            repo: other.projects[0].repo.clone(),
            dest: dest.clone(),
        },
        &server,
        std::slice::from_ref(&project),
        &make,
    )
    .unwrap();
    assert_eq!(cloned.status, "done", "{cloned:?}");
    assert_eq!(
        fs::read(dest.join("Assets").join("Art").join("pic.png")).unwrap(),
        PNG
    );
    assert!(cloned.alcom_hint.contains("既存のプロジェクトを追加"));
    assert!(cloned.alcom_hint.contains(&dest.display().to_string()));
    let mac = RegistryOptions {
        config_path: tmp.path().join("mac-config").join("config.toml"),
        vcc_root: opts.vcc_root.clone(),
    };
    add_manual(&mac, &dest).unwrap();
    let on = set_enabled(&mac, &dest, true).unwrap().project.unwrap();
    assert!(on.enabled && on.sandbox && on.repo_ready, "{on:?}");
    assert_eq!(on.project_id, report.project_id);
    let by_id = list_server_projects(
        &server,
        &[LocalProject {
            path: dest.display().to_string(),
            remote: None,
            project_id: on.project_id.clone(),
        }],
    )
    .unwrap();
    assert!(by_id.projects.is_empty(), "matched by project id");
}

#[test]
fn t16_same_name_offers_choices_and_overwrites_nothing() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    // Another PC imported a different project named "avatar".
    let other = sandbox(tmp.path(), "other");
    let theirs = onboard(&request(&other, "avatar"), &server).unwrap();
    assert_eq!(theirs.status, "done", "{theirs:?}");
    let bare = server.bare("avatar");
    let their_main = bare_rev(&bare).unwrap();

    let mine_source = tmp.path().join("mine-source");
    write_project(&mine_source);
    fs::write(mine_source.join("Assets").join("mine.txt"), "mine\n").unwrap();
    fs::write(
        mine_source.join("Assets").join("mine.txt.meta"),
        "guid: m\n",
    )
    .unwrap();
    let mine = tmp.path().join("mine").join("avatar");
    sandbox_copy(&mine_source, Some(&mine)).unwrap();
    let before = fingerprint(&mine);

    let plan = prepare(&mine, None, &server).unwrap();
    assert_eq!(plan.repo_name, "avatar");
    assert_eq!(
        plan.name_taken.as_ref().map(|r| r.name.as_str()),
        Some("avatar")
    );
    assert_eq!(plan.alternative_name.as_deref(), Some("avatar-2"));
    assert!(!plan.can_run);

    // Turning on with the same name changes neither side.
    let refused = onboard(&request(&mine, "avatar"), &server).unwrap();
    assert_eq!(refused.status, "name-taken", "{refused:?}");
    assert_eq!(fingerprint(&mine), before);
    assert_eq!(bare_rev(&bare).as_deref(), Some(their_main.as_str()));
    assert!(bare_lock(&bare).is_none());
    // Case does not get around it.
    let upper = onboard(&request(&mine, "AVATAR"), &server).unwrap();
    assert_eq!(upper.status, "name-taken");
    assert_eq!(fingerprint(&mine), before);

    // Choice: clone the server side into another folder; this one stays.
    let elsewhere = tmp.path().join("clones").join("avatar");
    let listing = list_server_projects(&server, &[]).unwrap();
    let make = options_for(tmp.path());
    let cloned = clone_project(
        &CloneRequest {
            repo: listing.projects[0].repo.clone(),
            dest: elsewhere.clone(),
        },
        &server,
        &[mine.clone(), other.clone()],
        &make,
    )
    .unwrap();
    assert_eq!(cloned.status, "done", "{cloned:?}");
    assert_eq!(fingerprint(&mine), before);
    assert_eq!(bare_rev(&bare).as_deref(), Some(their_main.as_str()));

    // Choice: register under another name. "avatar" is untouched.
    let renamed = onboard(&request(&mine, "avatar-2"), &server).unwrap();
    assert_eq!(renamed.status, "done", "{renamed:?}");
    assert_eq!(bare_rev(&bare).as_deref(), Some(their_main.as_str()));
    assert!(bare_files(&server.bare("avatar-2")).contains("Assets/mine.txt"));
    assert_ne!(renamed.project_id, theirs.project_id);
}

#[test]
fn t17_clone_only_into_empty_folders_and_waits_for_lfs() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "world");
    assert_eq!(
        onboard(&request(&project, "world"), &server)
            .unwrap()
            .status,
        "done"
    );
    let repo = list_server_projects(&server, &[]).unwrap().projects[0]
        .repo
        .clone();
    let make = options_for(tmp.path());

    // A folder with something in it is refused and left alone.
    let full = tmp.path().join("full");
    fs::create_dir_all(&full).unwrap();
    fs::write(full.join("keep.txt"), "keep\n").unwrap();
    let before = fingerprint(&full);
    let err = clone_project(
        &CloneRequest {
            repo: repo.clone(),
            dest: full.clone(),
        },
        &server,
        &[],
        &make,
    )
    .unwrap_err();
    assert!(err.to_string().contains("空ではありません"), "{err}");
    assert_eq!(fingerprint(&full), before);
    // Inside a Unity project is refused too.
    let err = clone_project(
        &CloneRequest {
            repo: repo.clone(),
            dest: project.join("nested"),
        },
        &server,
        &[],
        &make,
    )
    .unwrap_err();
    assert!(err.to_string().contains("Unity プロジェクト"), "{err}");

    // An empty folder is accepted. With the LFS objects gone from the
    // server, the clone stays "not synced" (I-6).
    let lfs_store = server.bare("world").join("lfs");
    let aside = tmp.path().join("lfs-aside");
    fs::rename(&lfs_store, &aside).unwrap();
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let partial = clone_project(
        &CloneRequest {
            repo: repo.clone(),
            dest: empty.clone(),
        },
        &server,
        &[],
        &make,
    )
    .unwrap();
    assert_eq!(partial.status, "restore-incomplete", "{partial:?}");
    assert!(!partial.restore.as_ref().is_some_and(|r| r.synced));
    assert_ne!(
        fs::read(empty.join("Assets").join("Art").join("pic.png")).unwrap(),
        PNG,
        "still a pointer"
    );

    // With the objects back, a fresh clone restores fully and says so.
    let _ = fs::remove_dir_all(&lfs_store);
    fs::rename(&aside, &lfs_store).unwrap();
    let dest = tmp.path().join("absent").join("world");
    let done = clone_project(
        &CloneRequest {
            repo,
            dest: dest.clone(),
        },
        &server,
        &[],
        &make,
    )
    .unwrap();
    assert_eq!(done.status, "done", "{done:?}");
    assert!(done.restore.as_ref().unwrap().synced);
    assert_eq!(
        fs::read(dest.join("Assets").join("Art").join("pic.png")).unwrap(),
        PNG
    );
    assert!(done.alcom_hint.contains("ALCOM"));
    // The clone has LFS installed in itself, not relying on global config.
    let hooks = git_ok(&dest, &["config", "--local", "--get", "filter.lfs.process"]);
    assert!(hooks.contains("git-lfs"), "{hooks}");
}

#[test]
fn t20_first_push_fails_at_each_stage_and_retry_completes() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let mut stop = request(&project, "avatar");
    stop.fail_at = Some(FailPoint::AfterCommit);
    assert_eq!(onboard(&stop, &server).unwrap().status, "partial");
    let bare = server.bare("avatar");
    install_hook(&bare);
    let head = git_ok(&project, &["rev-parse", "HEAD"]);

    // LFS send fails: the lock is taken first, main is not sent.
    git_ok(&project, &["config", "lfs.url", "http://127.0.0.1:1"]);
    git_ok(&project, &["config", "lfs.dialtimeout", "2"]);
    git_ok(&project, &["config", "lfs.activitytimeout", "2"]);
    let lfs_failed = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(lfs_failed.status, "partial", "{lfs_failed:?}");
    assert!(bare_lock(&bare).is_some(), "lock is held while retrying");
    assert!(
        bare_rev(&bare).is_none(),
        "main must not be sent before LFS"
    );
    assert_eq!(git_ok(&project, &["rev-parse", "HEAD"]), head);
    assert!(read_journal(&project).unwrap().lock_held);
    git_ok(&project, &["config", "--unset", "lfs.url"]);

    // main is rejected: LFS objects are already there, main is not.
    fs::write(bare.join("reject-main"), b"").unwrap();
    let push_failed = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(push_failed.status, "partial", "{push_failed:?}");
    assert!(lfs_object_count(&bare) >= 1);
    assert!(bare_rev(&bare).is_none());
    assert!(bare_lock(&bare).is_some());
    fs::remove_file(bare.join("reject-main")).unwrap();

    // The release is rejected: main is in, the lock stays, it is partial.
    fs::write(bare.join("reject-release"), b"").unwrap();
    let release_failed = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(release_failed.status, "partial", "{release_failed:?}");
    assert_eq!(bare_rev(&bare).as_deref(), Some(head.as_str()));
    assert!(bare_lock(&bare).is_some());
    fs::remove_file(bare.join("reject-release")).unwrap();

    // Retry: no second commit, no second repository, lock gone.
    let done = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(done.status, "done", "{done:?}");
    assert!(done.steps.contains(&"push-skipped".to_string()), "{done:?}");
    assert!(
        done.steps.contains(&"create-skipped".to_string()),
        "{done:?}"
    );
    assert_eq!(bare_rev(&bare).as_deref(), Some(head.as_str()));
    assert_eq!(bare_count(&bare), "1");
    assert!(bare_lock(&bare).is_none());
    assert_eq!(server.creates.load(Ordering::Relaxed), 1);
    assert!(git_ok(&project, &["status", "--porcelain"]).is_empty());
}

#[test]
fn t20_a_different_main_on_the_server_is_not_overwritten() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let mut stop = request(&project, "avatar");
    stop.fail_at = Some(FailPoint::AfterCreate);
    assert_eq!(onboard(&stop, &server).unwrap().status, "partial");
    // Someone else pushes an unrelated main into the new repository.
    let intruder = tmp.path().join("intruder");
    fs::create_dir_all(&intruder).unwrap();
    git_ok(&intruder, &["init", "-q", "-b", "main"]);
    fs::write(intruder.join("other.txt"), "other\n").unwrap();
    git_ok(&intruder, &["add", "-A"]);
    git_ok(
        &intruder,
        &[
            "-c",
            "user.name=x",
            "-c",
            "user.email=x@x",
            "commit",
            "-q",
            "-m",
            "other",
        ],
    );
    let url = server.url("avatar");
    git_ok(&intruder, &["push", "-q", &url, "main:refs/heads/main"]);
    let bare = server.bare("avatar");
    let theirs = bare_rev(&bare).unwrap();

    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "partial", "{report:?}");
    assert!(report.message.contains("上書きしない"), "{report:?}");
    assert_eq!(bare_rev(&bare).as_deref(), Some(theirs.as_str()));
    assert!(
        bare_lock(&bare).is_none(),
        "the lock taken for this push is released"
    );
    assert!(git(&project, &["rev-parse", "HEAD"]).status.success());
}

#[test]
fn t23_partial_import_resumes_without_duplicates_and_stop_keeps_everything() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let opts = registry(tmp.path());
    let project = sandbox(tmp.path(), "avatar");
    add_manual(&opts, &project).unwrap();

    let mut stop = request(&project, "avatar");
    stop.fail_at = Some(FailPoint::AfterInit);
    let first = onboard(&stop, &server).unwrap();
    assert_eq!(first.status, "partial", "{first:?}");
    assert!(
        first.leftovers.iter().any(|item| item.starts_with(".git")),
        "{first:?}"
    );
    assert!(
        first.leftovers.iter().any(|item| item == ".gitignore"),
        "{first:?}"
    );
    let row = list_registry(&opts).unwrap().projects[0].clone();
    assert_eq!(row.onboard, "retry");
    assert_eq!(row.registration, "onboarding");
    assert!(!row.switch_enabled && !row.repo_ready, "{row:?}");

    stop.fail_at = Some(FailPoint::AfterMarker);
    let second = onboard(&stop, &server).unwrap();
    assert_eq!(second.status, "partial");
    assert!(
        second.steps.contains(&"init-skipped".to_string()),
        "{second:?}"
    );
    assert!(second
        .leftovers
        .iter()
        .any(|item| item == ".vcc-git-sync/project.json"));
    let id = second.project_id.clone().unwrap();

    stop.fail_at = Some(FailPoint::AfterCreate);
    let third = onboard(&stop, &server).unwrap();
    assert_eq!(third.status, "partial");
    assert!(
        third.steps.contains(&"marker-skipped".to_string()),
        "{third:?}"
    );
    assert!(third
        .leftovers
        .iter()
        .any(|item| item.contains("サーバーのリポジトリ")));
    assert_eq!(third.project_id.as_deref(), Some(id.as_str()));

    // "やめる": files and the server repository stay.
    let before = fingerprint(&project);
    let stopped = abandon(&project).unwrap();
    assert_eq!(stopped.status, "abandoned");
    assert!(!stopped.leftovers.is_empty());
    let mut after = fingerprint(&project);
    after.retain(|path, _| !path.contains("onboard.json"));
    let mut expected = before.clone();
    expected.retain(|path, _| !path.contains("onboard.json"));
    assert_eq!(after, expected);
    assert!(server.bare("avatar").is_dir());
    let row = list_registry(&opts).unwrap().projects[0].clone();
    assert_eq!(row.onboard, "retry");
    assert!(row.list_label.contains("中止"), "{row:?}");

    // Turning it on again continues; nothing is created twice.
    let done = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(done.status, "done", "{done:?}");
    for step in [
        "init-skipped",
        "marker-skipped",
        "create-skipped",
        "protect-exists",
        "commit",
        "push",
    ] {
        assert!(done.steps.contains(&step.to_string()), "{step}: {done:?}");
    }
    assert_eq!(server.creates.load(Ordering::Relaxed), 1);
    assert_eq!(done.project_id.as_deref(), Some(id.as_str()));
    let ignore = fs::read_to_string(project.join(".gitignore")).unwrap();
    assert_eq!(ignore.matches(MANAGED_START).count(), 1, "{ignore}");
    let attributes = fs::read_to_string(project.join(".gitattributes")).unwrap();
    assert_eq!(
        attributes
            .matches("/Packages/manifest.json text eol=lf")
            .count(),
        1
    );
    let row = list_registry(&opts).unwrap().projects[0].clone();
    assert_eq!(row.onboard, "");
    assert!(row.repo_ready, "{row:?}");
}

#[test]
fn t10_handmade_package_reaches_the_clone_through_the_import() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "packages");
    let packages = project.join("Packages");
    fs::write(
        packages.join("vpm-manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"1.0.0"}},"locked":{"com.vrchat.base":{"version":"1.0.0","dependencies":{}}}}"#,
    )
    .unwrap();
    for (name, version, body) in [
        ("com.vrchat.base", "1.0.0", "vpm"),
        ("com.example.handmade", "0.1.0", "handmade"),
    ] {
        let dir = packages.join(name);
        fs::create_dir_all(dir.join("Runtime")).unwrap();
        fs::write(
            dir.join("package.json"),
            format!("{{\"name\":\"{name}\",\"version\":\"{version}\"}}"),
        )
        .unwrap();
        fs::write(dir.join("Runtime").join("Marker.cs"), format!("{body}\n")).unwrap();
    }
    let plan = prepare(&project, None, &server).unwrap();
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("com.example.handmade")),
        "{plan:?}"
    );
    assert!(
        plan.ignored.iter().any(
            |item| item.path.starts_with("Packages/com.vrchat.base") && item.kind == "packages"
        ),
        "{plan:?}"
    );
    let report = onboard(&request(&project, "packages"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let files = bare_files(&server.bare("packages"));
    assert!(
        files.contains("Packages/com.example.handmade/Runtime/Marker.cs"),
        "{files}"
    );
    assert!(!files.contains("Packages/com.vrchat.base/"), "{files}");

    let repo = list_server_projects(&server, &[]).unwrap().projects[0]
        .repo
        .clone();
    let dest = tmp.path().join("mac").join("packages");
    let make = options_for(tmp.path());
    let cloned = clone_project(
        &CloneRequest {
            repo,
            dest: dest.clone(),
        },
        &server,
        &[],
        &make,
    )
    .unwrap();
    // vrc-get is missing here, so VPM is not restored and it is not "done".
    assert_eq!(cloned.status, "restore-incomplete", "{cloned:?}");
    assert_eq!(
        fs::read(
            dest.join("Packages")
                .join("com.example.handmade")
                .join("Runtime")
                .join("Marker.cs")
        )
        .unwrap(),
        b"handmade\n"
    );
    assert!(!dest.join("Packages").join("com.vrchat.base").exists());
}

#[test]
fn copy_then_import_leaves_the_original_untouched() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let original = tmp.path().join("alcom").join("Real Avatar");
    write_project(&original);
    let before = fingerprint(&original);
    let plan = prepare(&original, None, &server).unwrap();
    assert!(plan.can_run, "{plan:?}");
    assert_eq!(plan.repo_name, "Real-Avatar");
    assert_eq!(fingerprint(&original), before);
    // Importing the original itself is refused: it is not a sandbox, and sync
    // was not started in place (that needs the explicit in-place request).
    let err = onboard(&request(&original, "Real-Avatar"), &server).unwrap_err();
    assert!(err.is_safety(), "{err}");
    assert_eq!(fingerprint(&original), before);

    let dest = tmp.path().join("projects").join("Real-Avatar");
    let err = copy_for_onboarding(&original, &original.join("inside"), &[]).unwrap_err();
    assert!(!err.to_string().is_empty());
    copy_for_onboarding(&original, &dest, std::slice::from_ref(&original)).unwrap();
    let report = onboard(&request(&dest, "Real-Avatar"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(fingerprint(&original), before);
    assert!(!dest.join("Library").exists());
}

#[test]
fn server_list_skips_repositories_that_are_not_for_sync() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    server.make("empty-one");
    let plain = server.make("plain");
    let work = tmp.path().join("plain-work");
    fs::create_dir_all(&work).unwrap();
    git_ok(&work, &["init", "-q", "-b", "main"]);
    fs::write(work.join("readme.txt"), "hi\n").unwrap();
    git_ok(&work, &["add", "-A"]);
    git_ok(
        &work,
        &[
            "-c",
            "user.name=x",
            "-c",
            "user.email=x@x",
            "commit",
            "-q",
            "-m",
            "x",
        ],
    );
    git_ok(&work, &["push", "-q", &plain.clone_url, "main"]);
    let project = sandbox(tmp.path(), "synced");
    assert_eq!(
        onboard(&request(&project, "synced"), &server)
            .unwrap()
            .status,
        "done"
    );
    let listing = list_server_projects(&server, &[]).unwrap();
    let names: Vec<&str> = listing
        .projects
        .iter()
        .map(|p| p.repo.name.as_str())
        .collect();
    assert_eq!(names, ["synced"]);
    assert_eq!(listing.skipped, 2);

    // A folder with the same name but no matching origin or id is not "here".
    let lookalike = tmp.path().join("elsewhere").join("synced");
    fs::create_dir_all(&lookalike).unwrap();
    let listing = list_server_projects(
        &server,
        &[LocalProject {
            path: lookalike.display().to_string(),
            remote: Some("https://elsewhere.invalid/alice/synced.git".to_string()),
            project_id: None,
        }],
    )
    .unwrap();
    assert_eq!(listing.projects.len(), 1, "names alone never link");
}

#[test]
fn a_created_repository_fixes_the_name_for_the_retry() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let mut stop = request(&project, "avatar");
    stop.fail_at = Some(FailPoint::AfterCreate);
    assert_eq!(onboard(&stop, &server).unwrap().status, "partial");
    let origin = git_ok(&project, &["remote", "get-url", "origin"]);
    let before = fingerprint(&project);

    let plan = prepare(&project, Some("other"), &server).unwrap();
    assert_eq!(plan.repo_name, "avatar", "{plan:?}");
    assert!(!plan.can_run);
    assert!(plan
        .stop_reasons
        .iter()
        .any(|r| r.contains("名前は変えられません")));
    let refused = onboard(&request(&project, "other"), &server).unwrap();
    assert_eq!(refused.status, "blocked", "{refused:?}");
    assert_eq!(fingerprint(&project), before);
    assert_eq!(server.creates.load(Ordering::Relaxed), 1);
    assert!(!server.bare("other").exists());
    assert_eq!(git_ok(&project, &["remote", "get-url", "origin"]), origin);

    // Without a name the record's name is used, and it completes.
    let plan = prepare(&project, None, &server).unwrap();
    assert!(plan.can_run, "{plan:?}");
    let done = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(done.status, "done", "{done:?}");
    assert_eq!(server.creates.load(Ordering::Relaxed), 1);
}

#[test]
fn a_recorded_repository_that_vanished_is_not_recreated() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let mut stop = request(&project, "avatar");
    stop.fail_at = Some(FailPoint::AfterCreate);
    assert_eq!(onboard(&stop, &server).unwrap().status, "partial");
    server.repos.lock().unwrap().clear();
    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "partial", "{report:?}");
    assert!(report.message.contains("見つかりません"), "{report:?}");
    assert_eq!(server.creates.load(Ordering::Relaxed), 1);
}

#[test]
fn an_existing_gitignore_without_the_package_block_matches_the_commit() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "own-ignore");
    // The user's own ignore file, with no package block, and an old block
    // that hides a package which is handmade now.
    fs::write(
        project.join(".gitignore"),
        "/[Ll]ibrary/\n# >>> vcc-git-sync managed: VPM packages (自動生成。手で編集しない) >>>\n/Packages/*\n!/Packages/vpm-manifest.json\n# <<< vcc-git-sync managed <<<\n",
    )
    .unwrap();
    let packages = project.join("Packages");
    fs::write(
        packages.join("vpm-manifest.json"),
        r#"{"locked":{"com.vrchat.base":{"version":"1.0.0","dependencies":{}}}}"#,
    )
    .unwrap();
    for (name, version) in [
        ("com.vrchat.base", "1.0.0"),
        ("com.example.handmade", "0.1.0"),
    ] {
        let dir = packages.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.json"),
            format!("{{\"name\":\"{name}\",\"version\":\"{version}\"}}"),
        )
        .unwrap();
        fs::write(dir.join("Marker.cs"), "x\n").unwrap();
    }
    let plan = prepare(&project, None, &server).unwrap();
    assert!(plan.can_run, "{plan:?}");
    let report = onboard(&request(&project, "own-ignore"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let sent: Vec<String> = bare_files(&server.bare("own-ignore"))
        .lines()
        .map(str::to_string)
        .collect();
    // The plan has the user's .gitignore and every file that is sent; the
    // import adds .gitattributes and project.json.
    assert_eq!(
        plan.files as usize + 2,
        sent.len(),
        "plan {plan:?}\nsent {sent:?}"
    );
    assert!(sent
        .iter()
        .any(|p| p == "Packages/com.example.handmade/Marker.cs"));
    assert!(!sent
        .iter()
        .any(|p| p.starts_with("Packages/com.vrchat.base/")));
    assert!(plan
        .ignored
        .iter()
        .any(|item| item.path == "Packages/com.vrchat.base/" && item.kind == "packages"));
}

#[test]
fn a_unity_process_stops_the_import_before_the_lockfile_exists() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let before = fingerprint(&project);
    let probe: vcc_git_sync::git_ops::UnityProbe = std::sync::Arc::new(|_: &str| true);
    let plan = vcc_git_sync::onboard::prepare_with(&project, None, &server, Some(&probe)).unwrap();
    assert!(!plan.can_run);
    assert!(plan.stop_reasons.iter().any(|r| r.contains("Unity")));
    let mut req = request(&project, "avatar");
    req.unity = Some(probe);
    let report = onboard(&req, &server).unwrap();
    assert_eq!(report.status, "blocked", "{report:?}");
    assert_eq!(fingerprint(&project), before);
    assert_eq!(server.creates.load(Ordering::Relaxed), 0);
}

#[test]
fn a_failed_create_with_everything_already_present_is_partial() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    vcc_git_sync::git_ops::init_repository(&project).unwrap();
    fs::create_dir_all(project.join(".vcc-git-sync")).unwrap();
    fs::write(
        project.join(".vcc-git-sync").join("project.json"),
        r#"{"v":1,"project_id":"6f1c2a3e-1b2c-4d5e-8f90-1234567890ab","created_by":"pc","created_at":"2026-12-01T00:00:00Z"}"#,
    )
    .unwrap();
    server.fail_create.store(true, Ordering::Relaxed);
    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "partial", "{report:?}");
    assert!(read_journal(&project).unwrap().pending());
}

#[test]
fn owner_case_and_a_non_main_default_branch() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    assert_eq!(
        onboard(&request(&project, "avatar"), &server)
            .unwrap()
            .status,
        "done"
    );
    *server.login_name.lock().unwrap() = "ALICE".to_string();
    assert_eq!(
        list_server_projects(&server, &[]).unwrap().projects.len(),
        1
    );

    server.set_default_branch("avatar", "trunk");
    let listing = list_server_projects(&server, &[]).unwrap();
    assert!(listing.projects.is_empty(), "{listing:?}");
    assert!(
        listing.warnings.iter().any(|w| w.contains("main")),
        "{listing:?}"
    );
    let repo = server.get_repo(OWNER, "avatar").unwrap().unwrap();
    let make = options_for(tmp.path());
    let err = clone_project(
        &CloneRequest {
            repo,
            dest: tmp.path().join("clone"),
        },
        &server,
        &[],
        &make,
    )
    .unwrap_err();
    assert!(err.to_string().contains("main"), "{err}");
    assert!(!tmp.path().join("clone").exists());
}

// ---- Real projects started in place (DESIGN §22, 2026-12-02) --------------
//
// "A real project" is a folder without a sandbox mark, standing in for an
// ALCOM project. Nothing outside the temp folder is touched.

/// A real (unmarked) ALCOM-like project. `Library/` and a CRLF manifest are
/// there, as Unity and VCC would leave them.
fn real_project(tmp: &Path, name: &str) -> PathBuf {
    let dir = tmp.join("alcom").join(name);
    write_project(&dir);
    fs::write(
        dir.join("Packages").join("manifest.json"),
        b"{\r\n  \"dependencies\": {}\r\n}\r\n",
    )
    .unwrap();
    dir
}

fn in_place(path: &Path, name: &str) -> OnboardRequest {
    let mut req = request(path, name);
    req.in_place = true;
    req
}

/// The files that sync adds: `.git/`, `.gitignore`, `.gitattributes`, and
/// `.vcc-git-sync/`. Everything else must stay byte for byte.
fn is_sync_path(rel: &str) -> bool {
    let top = rel.split(['/', '\\']).next().unwrap_or("");
    matches!(
        top,
        ".git" | ".gitignore" | ".gitattributes" | ".vcc-git-sync"
    )
}

fn user_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fingerprint(dir)
        .into_iter()
        .filter(|(rel, _)| !is_sync_path(rel))
        .collect()
}

fn top_level(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn in_place_start_adds_only_the_sync_files_and_the_folder_then_syncs() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = real_project(tmp.path(), "MyWorld");
    let before = fingerprint(&project);
    let names_before = top_level(&project);

    // Not asked for: refused, nothing written (the folder is not a target).
    let err = onboard(&request(&project, "MyWorld"), &server).unwrap_err();
    assert!(err.is_safety(), "{err}");
    assert_eq!(fingerprint(&project), before);
    assert!(Engine::open(&project, options_for(tmp.path())(&project, "x").unwrap()).is_err());

    // The confirmation writes nothing and says exactly what will be written.
    let plan = vcc_git_sync::onboard::prepare_for(&project, None, &server, None, true).unwrap();
    assert!(plan.can_run, "{plan:?}");
    assert!(plan.in_place);
    assert_eq!(fingerprint(&project), before);
    let writes = plan.writes.join("\n");
    assert!(writes.contains(".git/（新しく作ります"), "{writes}");
    assert!(writes.contains("real-project.json"), "{writes}");
    assert!(writes.contains(".gitignore（新しく作ります"), "{writes}");
    assert!(
        writes.contains(".gitattributes（新しく作ります"),
        "{writes}"
    );
    assert!(
        writes.contains(".vcc-git-sync/project.json（新しく作ります"),
        "{writes}"
    );

    let report = onboard(&in_place(&project, "MyWorld"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert!(
        report.steps.iter().any(|s| s == "record-in-place"),
        "{report:?}"
    );
    assert!(report.message.contains("この場所で同期を始めました"));

    // Only .git, .gitignore, .gitattributes and .vcc-git-sync were added; every
    // other file (Library, the CRLF manifest, the assets) is unchanged.
    let mut expected = names_before.clone();
    expected.extend(
        [".vcc-git-sync", ".git", ".gitattributes", ".gitignore"]
            .iter()
            .map(|s| s.to_string()),
    );
    expected.sort();
    assert_eq!(top_level(&project), expected);
    let unchanged: BTreeMap<String, Vec<u8>> = before
        .into_iter()
        .filter(|(rel, _)| !is_sync_path(rel))
        .collect();
    assert_eq!(user_files(&project), unchanged);
    assert_eq!(
        fs::read(project.join("Packages").join("manifest.json")).unwrap(),
        b"{\r\n  \"dependencies\": {}\r\n}\r\n",
        "the start keeps the manifest's newlines"
    );
    assert!(
        git_ok(&project, &["status", "--porcelain"]).is_empty(),
        "the CRLF manifest reads as clean"
    );
    let journal = read_journal(&project).unwrap();
    assert!(journal.in_place && !journal.pending());
    assert!(journal.modified.is_empty(), "{journal:?}");

    // The server got the project, without Library.
    let bare = server.bare("MyWorld");
    let files = bare_files(&bare);
    assert!(files.contains("Assets/note.txt"), "{files}");
    assert!(files.contains(".vcc-git-sync/project.json"), "{files}");
    assert!(!files.contains("Library/"), "{files}");
    assert!(bare_lock(&bare).is_none());

    // The folder is now a sync target, and the engine syncs it.
    assert!(matches!(
        vcc_git_sync::sandbox::sync_target(&project).unwrap(),
        Some(vcc_git_sync::sandbox::SyncTarget::RealProject(_))
    ));
    fs::write(project.join("Assets").join("note.txt"), "edited here\n").unwrap();
    let engine = Engine::open(
        &project,
        options_for(tmp.path())(&project, &server.url("MyWorld"))
            .unwrap()
            .engine_lock(true),
    )
    .unwrap();
    let pushed = engine.push().unwrap();
    assert!(pushed.pushed, "{pushed:?}");
    assert_eq!(bare_count(&bare), "2");
    drop(engine);

    // A copy of the started folder (with its .git) is not a target.
    let copy = tmp.path().join("elsewhere").join("MyWorld");
    copy_dir(&project, &copy);
    let err = match Engine::open(&copy, options_for(tmp.path())(&copy, "x").unwrap()) {
        Ok(_) => panic!("a copied folder must not open"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("not here"), "{err}");
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn in_place_keeps_an_existing_gitignore_and_gitattributes_and_appends_only() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = real_project(tmp.path(), "OwnRules");
    let ignore =
        "/[Ll]ibrary/\n/[Tt]emp/\n/[Ll]ogs/\n/[Oo]bj/\n/[Uu]ser[Ss]ettings/\n# mine\n*.bak\n";
    let attributes = "*.png filter=lfs diff=lfs merge=lfs -text\n";
    fs::write(project.join(".gitignore"), ignore).unwrap();
    fs::write(project.join(".gitattributes"), attributes).unwrap();
    fs::write(project.join("Assets").join("old.bak"), "backup\n").unwrap();
    let before = user_files(&project);

    let plan = vcc_git_sync::onboard::prepare_for(&project, None, &server, None, true).unwrap();
    assert!(plan.can_run, "{plan:?}");
    let writes = plan.writes.join("\n");
    assert!(
        writes.contains(".gitignore（すでにあります。いまの行はそのまま残し"),
        "{writes}"
    );
    assert!(writes.contains("改行指定を 3 行足します"), "{writes}");
    assert!(
        plan.ignored.iter().any(|i| i.path == "Assets/old.bak"),
        "{plan:?}"
    );

    let report = onboard(&in_place(&project, "OwnRules"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let ignore_after = fs::read_to_string(project.join(".gitignore")).unwrap();
    assert!(ignore_after.starts_with(ignore), "{ignore_after}");
    assert!(ignore_after.contains(MANAGED_START), "{ignore_after}");
    let attributes_after = fs::read_to_string(project.join(".gitattributes")).unwrap();
    assert!(
        attributes_after.starts_with(attributes),
        "{attributes_after}"
    );
    assert!(attributes_after.contains("/Packages/manifest.json text eol=lf"));
    assert_eq!(user_files(&project), before);
    let journal = read_journal(&project).unwrap();
    assert_eq!(journal.modified, [".gitignore", ".gitattributes"]);
    assert!(!bare_files(&server.bare("OwnRules")).contains("old.bak"));
}

#[test]
fn in_place_refuses_repositories_open_unity_unignored_library_and_large_files() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let check = |project: &Path, unity: Option<vcc_git_sync::git_ops::UnityProbe>, expect: &str| {
        let before = fingerprint(project);
        let plan = vcc_git_sync::onboard::prepare_for(project, None, &server, unity.as_ref(), true)
            .unwrap();
        assert!(!plan.can_run, "{plan:?}");
        assert!(
            plan.stop_reasons.iter().any(|r| r.contains(expect)),
            "{expect}: {:?}",
            plan.stop_reasons
        );
        let mut req = in_place(project, "x");
        req.unity = unity;
        let report = onboard(&req, &server).unwrap();
        assert_eq!(report.status, "blocked", "{report:?}");
        assert_eq!(fingerprint(project), before, "{expect}: nothing is written");
    };

    // Already a Git repository pointing at another remote.
    let other = real_project(tmp.path(), "OtherRemote");
    git_ok(&other, &["init", "-q", "-b", "main"]);
    git_ok(
        &other,
        &[
            "remote",
            "add",
            "origin",
            "https://forgejo.example.test/someone/x.git",
        ],
    );
    check(&other, None, "別のリモート");
    // A Git repository without a remote is not adopted either.
    let plain = real_project(tmp.path(), "PlainGit");
    git_ok(&plain, &["init", "-q", "-b", "main"]);
    check(&plain, None, "すでに Git リポジトリ");
    // Unity has it open: the lockfile, or only the process.
    let locked = real_project(tmp.path(), "Locked");
    fs::create_dir_all(locked.join("Temp")).unwrap();
    fs::write(locked.join("Temp").join("UnityLockfile"), b"").unwrap();
    check(&locked, None, "Unity");
    let running = real_project(tmp.path(), "Running");
    check(&running, Some(std::sync::Arc::new(|_: &str| true)), "Unity");
    // An own .gitignore that does not keep Library out.
    let leaky = real_project(tmp.path(), "Leaky");
    fs::write(leaky.join(".gitignore"), "*.bak\n").unwrap();
    check(&leaky, None, "Library/ が送るファイル");
    // A large file that would not go to LFS.
    let large = real_project(tmp.path(), "Large");
    fs::write(
        large.join(".gitattributes"),
        "*.png filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let big = fs::File::create(large.join("Assets").join("big.bin")).unwrap();
    big.set_len(vcc_git_sync::integrity::default_large_file_bytes() + 1)
        .unwrap();
    drop(big);
    fs::write(large.join("Assets").join("big.bin.meta"), "guid: big\n").unwrap();
    check(&large, None, "LFS に入らない大きなファイル");
    // An own .gitattributes that sends nothing to LFS.
    let no_lfs = real_project(tmp.path(), "NoLfs");
    fs::write(no_lfs.join(".gitattributes"), "* text=auto\n").unwrap();
    check(&no_lfs, None, "LFS の指定（filter=lfs）が1つもありません");
    // Not a Unity project.
    let shapeless = tmp.path().join("alcom").join("Shapeless");
    fs::create_dir_all(&shapeless).unwrap();
    fs::write(shapeless.join("readme.txt"), "x\n").unwrap();
    check(&shapeless, None, "Assets");
    assert_eq!(server.creates.load(Ordering::Relaxed), 0);
}

#[test]
fn a_stopped_in_place_start_is_listed_and_continues_from_the_record() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = real_project(tmp.path(), "Halfway");
    let opts = registry(tmp.path());
    let dir = opts.vcc_root.join("vrc-get");
    fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("vrc-get.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (path TEXT NOT NULL, display_name TEXT, type INTEGER,
         is_valid INTEGER, unity_version_with_revision TEXT, last_modified INTEGER,
         favorite INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects VALUES (?1, 'Halfway', 7, 1, '2022.3.22f1', 1730678523, 0)",
        rusqlite::params![project.display().to_string()],
    )
    .unwrap();
    drop(conn);
    let db = fs::read(dir.join("vrc-get.db")).unwrap();
    let row = |opts: &RegistryOptions| {
        list_registry(opts)
            .unwrap()
            .projects
            .into_iter()
            .find(|row| row.path == project.display().to_string())
            .unwrap()
    };
    let listed = row(&opts);
    assert_eq!(listed.onboard, "copy");
    assert!(listed.in_place && !listed.real_project && !listed.switch_enabled);
    assert!(
        listed.list_label.contains("この場所で同期を始める"),
        "{listed:?}"
    );

    // What the service and the CLI do before an in-place start: this PC's
    // own note that sync starts here (the record inside the folder alone
    // does not count).
    vcc_git_sync::registry::record_started_here(&opts, &project).unwrap();
    let mut stop = in_place(&project, "Halfway");
    stop.fail_at = Some(FailPoint::AfterCreate);
    let report = onboard(&stop, &server).unwrap();
    assert_eq!(report.status, "partial", "{report:?}");
    assert!(
        report.leftovers.iter().any(|l| l.starts_with(".git（")),
        "{report:?}"
    );
    assert!(report
        .leftovers
        .iter()
        .any(|l| l.contains("サーバーのリポジトリ")));
    // Half made: listed as a stopped import of this folder, not syncable.
    let listed = row(&opts);
    assert!(listed.real_project, "{listed:?}");
    assert_eq!(listed.onboard, "retry");
    assert!(!listed.repo_ready && !listed.switch_enabled && !listed.in_place);
    assert!(listed.list_label.contains("取り込み途中"), "{listed:?}");
    assert!(set_enabled(&opts, &project, true).is_err());

    // The retry needs no second confirmation of "in place": the record says it.
    let done = onboard(&request(&project, "Halfway"), &server).unwrap();
    assert_eq!(done.status, "done", "{done:?}");
    assert!(done.steps.iter().any(|s| s == "init-skipped"), "{done:?}");
    assert_eq!(server.creates.load(Ordering::Relaxed), 1);
    let on = set_enabled(&opts, &project, true).unwrap();
    assert!(on.changed);
    let listed = row(&opts);
    assert!(
        listed.enabled && listed.repo_ready && listed.real_project,
        "{listed:?}"
    );
    assert_eq!(
        fs::read(dir.join("vrc-get.db")).unwrap(),
        db,
        "the ALCOM database is only read"
    );
}

/// A CLI token goes only to the server the user named. A clone URL from
/// the server on another site (here a `file://` bare) stops the import
/// before anything is sent.
#[test]
fn a_token_is_not_sent_to_a_clone_url_on_another_site() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let mut req = request(&project, "avatar");
    req.http_token = Some("tok-0123456789abcdef".to_string());
    req.token_server = Some("http://192.168.1.20:3000/".to_string());
    let report = onboard(&req, &server).unwrap();
    assert_ne!(report.status, "done", "{report:?}");
    assert!(report.message.contains("ROOT_URL"), "{}", report.message);
    assert!(!report.message.contains("tok-0123456789abcdef"));
    assert!(
        bare_rev(&server.bare("avatar")).is_none(),
        "nothing was pushed"
    );
    assert!(bare_lock(&server.bare("avatar")).is_none());
}

/// `main` is protected right after the repository is created, while it is
/// still empty, and before the first push (DESIGN §6.6).
#[test]
fn import_protects_main_right_after_creating_the_repository() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert!(report.warnings.is_empty(), "{report:?}");
    assert_eq!(
        *server.events.lock().unwrap(),
        ["create:avatar", "protect:avatar:"],
        "protected once, right after create, while main was empty"
    );
    let create = report.steps.iter().position(|s| s == "create").unwrap();
    assert_eq!(report.steps[create + 1], "protect", "{report:?}");
    assert!(server
        .main_protected(&report.repo.clone().unwrap())
        .unwrap());
}

/// A rule that is already there counts as protected; the retry after a
/// stop asks again and does not warn.
#[test]
fn an_existing_protection_counts_as_success_on_a_retry() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "avatar");
    let mut stop = request(&project, "avatar");
    stop.fail_at = Some(FailPoint::AfterCreate);
    let first = onboard(&stop, &server).unwrap();
    assert_eq!(first.status, "partial");
    assert!(first.steps.contains(&"protect".to_string()), "{first:?}");
    let done = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(done.status, "done", "{done:?}");
    assert!(
        done.steps.contains(&"protect-exists".to_string()),
        "{done:?}"
    );
    assert!(done.warnings.is_empty(), "{done:?}");
}

/// Protection that cannot be added (no permission, an old server) does not
/// stop the import, and says what to do instead of staying silent.
#[test]
fn a_failed_protection_warns_and_the_import_continues() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    server.fail_protect.store(true, Ordering::Relaxed);
    let project = sandbox(tmp.path(), "avatar");
    let report = onboard(&request(&project, "avatar"), &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert!(report.steps.contains(&"protect-failed".to_string()));
    assert!(report.steps.contains(&"push".to_string()));
    assert_eq!(report.warnings.len(), 1, "{report:?}");
    let warning = &report.warnings[0];
    assert!(
        warning.contains("main の保護をかけられませんでした"),
        "{warning}"
    );
    assert!(warning.contains("権限がありません"), "{warning}");
    assert!(warning.contains("強制 push"), "{warning}");
    assert!(bare_rev(&server.bare("avatar")).is_some());
}

/// The second PC finds `main` unprotected (a repository made before this
/// was automatic) and adds the rule; when it cannot, it warns.
#[test]
fn clone_protects_an_unprotected_main_or_warns() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = sandbox(tmp.path(), "world");
    assert_eq!(
        onboard(&request(&project, "world"), &server)
            .unwrap()
            .status,
        "done"
    );
    server.protected.lock().unwrap().clear();
    let repo = list_server_projects(&server, &[]).unwrap().projects[0]
        .repo
        .clone();
    let make = options_for(tmp.path());
    let first = clone_project(
        &CloneRequest {
            repo: repo.clone(),
            dest: tmp.path().join("pc-b").join("world"),
        },
        &server,
        &[],
        &make,
    )
    .unwrap();
    assert_eq!(first.protection, "protect", "{first:?}");
    assert!(first.warnings.is_empty(), "{first:?}");
    assert!(server.main_protected(&repo).unwrap());

    let again = clone_project(
        &CloneRequest {
            repo: repo.clone(),
            dest: tmp.path().join("pc-c").join("world"),
        },
        &server,
        &[],
        &make,
    )
    .unwrap();
    assert_eq!(again.protection, "protected");

    server.protected.lock().unwrap().clear();
    server.fail_protect.store(true, Ordering::Relaxed);
    let failed = clone_project(
        &CloneRequest {
            repo,
            dest: tmp.path().join("pc-d").join("world"),
        },
        &server,
        &[],
        &make,
    )
    .unwrap();
    assert_eq!(failed.protection, "unknown");
    assert!(
        failed.warnings[0].contains("main の保護をかけられませんでした"),
        "{failed:?}"
    );
}

/// A `ROOT_URL` mismatch stops onboarding before writing anything when the
/// project has LFS files (which would fail on upload), and warns without
/// blocking when there are no LFS files.
#[test]
fn root_url_mismatch_stops_lfs_imports_and_warns_without_lfs() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    *server.root_url.lock().unwrap() = RootUrlCheck {
        status: RootUrlStatus::Mismatch,
        server_root_url: Some("http://192.168.1.20:3000/".to_string()),
        client_url: Some("http://100.64.0.10:3000/".to_string()),
    };

    // With an LFS file (`Assets/Art/pic.png`): stopped in `prepare` and `onboard`.
    let with_lfs = sandbox(tmp.path(), "with-lfs");
    let plan = prepare(&with_lfs, Some("with-lfs"), &server).unwrap();
    assert!(plan.lfs_files > 0);
    assert!(!plan.can_run, "{plan:?}");
    assert_eq!(plan.root_url_status, RootUrlStatus::Mismatch);
    assert_eq!(
        plan.server_root_url.as_deref(),
        Some("http://192.168.1.20:3000/")
    );
    assert!(
        plan.stop_reasons
            .iter()
            .any(|r| r.contains("http://192.168.1.20:3000/")
                && r.contains("http://100.64.0.10:3000/")
                && r.contains("FORGEJO_ROOT_URL")),
        "{plan:?}"
    );
    assert!(
        !plan.warnings.iter().any(|w| w.contains("FORGEJO_ROOT_URL")),
        "mismatch must not appear in both stop_reasons and warnings: {plan:?}"
    );
    let report = onboard(&request(&with_lfs, "with-lfs"), &server).unwrap();
    assert_eq!(report.status, "blocked", "{report:?}");
    assert!(report.message.contains("FORGEJO_ROOT_URL"));
    assert!(!with_lfs.join(".git").exists(), "nothing was written");
    assert_eq!(server.creates.load(Ordering::Relaxed), 0);

    // Without LFS files: warned under `warnings`, not blocked.
    let no_lfs = sandbox(tmp.path(), "no-lfs");
    fs::remove_file(no_lfs.join("Assets").join("Art").join("pic.png")).unwrap();
    fs::remove_file(no_lfs.join("Assets").join("Art").join("pic.png.meta")).unwrap();
    let plan = prepare(&no_lfs, Some("no-lfs"), &server).unwrap();
    assert_eq!(plan.lfs_files, 0);
    assert!(plan.can_run, "{plan:?}");
    assert!(plan.stop_reasons.is_empty(), "{plan:?}");
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("FORGEJO_ROOT_URL") && w.contains("http://192.168.1.20:3000/")),
        "{plan:?}"
    );

    // Server listing also carries the mismatch warning.
    let listing = list_server_projects(&server, &[]).unwrap();
    assert!(
        listing
            .warnings
            .iter()
            .any(|w| w.contains("FORGEJO_ROOT_URL") && w.contains("http://192.168.1.20:3000/")),
        "{listing:?}"
    );
}

// --- Guided remediation (OnboardIssue / OnboardChoices) -------------------

use vcc_git_sync::onboard::{prepare_with_choices, OnboardChoices, OnboardIssue};

fn issue<'a>(issues: &'a [OnboardIssue], code: &str) -> &'a OnboardIssue {
    issues
        .iter()
        .find(|item| item.code == code)
        .unwrap_or_else(|| panic!("no {code} issue: {issues:#?}"))
}

fn has_action(item: &OnboardIssue, kind: &str, target: Option<&str>) -> bool {
    item.actions
        .iter()
        .any(|a| a.kind == kind && a.target.as_deref() == target)
}

fn sparse_large(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let big = fs::File::create(path).unwrap();
    big.set_len(vcc_git_sync::integrity::default_large_file_bytes() + 1)
        .unwrap();
}

#[test]
fn remediation_issues_offer_fixes_and_choices_are_previewed_then_applied() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = real_project(tmp.path(), "Guided");
    let ignore = "*.bak\n";
    let attributes = "*.png filter=lfs diff=lfs merge=lfs -text\n";
    fs::write(project.join(".gitignore"), ignore).unwrap();
    fs::write(project.join(".gitattributes"), attributes).unwrap();
    // A large file inside Assets (with its folder .meta), one in a top-level
    // tool folder, and a small binary the user wants in LFS.
    sparse_large(&project.join("Assets").join("Big").join("huge.bin"));
    fs::write(
        project.join("Assets").join("Big").join("huge.bin.meta"),
        "guid: h\n",
    )
    .unwrap();
    fs::write(project.join("Assets").join("Big.meta"), "guid: b\n").unwrap();
    sparse_large(&project.join("ClaudeHandoff").join("dump.bin"));
    fs::write(project.join("Assets").join("data.bin"), b"small-binary").unwrap();
    fs::write(project.join("Assets").join("data.bin.meta"), "guid: d\n").unwrap();
    let before = fingerprint(&project);

    let plan = vcc_git_sync::onboard::prepare_for(&project, None, &server, None, true).unwrap();
    assert!(!plan.can_run, "{plan:?}");
    assert_eq!(fingerprint(&project), before, "the plan writes nothing");
    let huge = plan
        .issues
        .iter()
        .find(|i| i.code == "large-file" && i.path.as_deref() == Some("Assets/Big/huge.bin"))
        .unwrap_or_else(|| panic!("{:#?}", plan.issues));
    assert_eq!(huge.severity, "block");
    assert_eq!(
        huge.size_bytes,
        Some(vcc_git_sync::integrity::default_large_file_bytes() + 1)
    );
    assert!(has_action(huge, "add-lfs", Some("Assets/Big/huge.bin")));
    assert!(has_action(huge, "add-ignore", Some("Assets/Big/huge.bin")));
    assert!(has_action(huge, "add-ignore", Some("Assets/Big/")));
    assert!(has_action(
        huge,
        "open-in-folder",
        Some("Assets/Big/huge.bin")
    ));
    assert!(!huge
        .actions
        .iter()
        .any(|a| a.target.as_deref() == Some("Assets/")));
    assert!(!huge.guidance.is_empty() && !huge.title.is_empty());
    let dump = plan
        .issues
        .iter()
        .find(|i| i.code == "large-file" && i.path.as_deref() == Some("ClaudeHandoff/dump.bin"))
        .unwrap();
    assert!(has_action(dump, "add-ignore", Some("ClaudeHandoff/")));
    let leaked = issue(&plan.issues, "never-sent-leaked");
    assert!(has_action(leaked, "append-gitignore-template", None));
    assert!(has_action(leaked, "open-in-folder", Some(".gitignore")));
    let ids: std::collections::HashSet<&str> = plan.issues.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), plan.issues.len(), "issue ids are unique");

    let choices = OnboardChoices {
        extra_lfs: vec!["Assets\\data.bin".to_string()],
        extra_ignore: vec!["./Assets/Big/".to_string(), "ClaudeHandoff/".to_string()],
        append_gitignore_template: true,
        append_gitattributes_template: false,
    };
    let fixed = prepare_with_choices(&project, None, &server, None, true, &choices).unwrap();
    assert!(fixed.can_run, "{:#?}", fixed.issues);
    assert_eq!(fingerprint(&project), before, "the preview writes nothing");
    assert!(!fixed.issues.iter().any(|i| i.severity == "block"));
    assert_eq!(fixed.lfs_files, plan.lfs_files + 1, "data.bin goes to LFS");
    for path in [
        "Library/",
        "ClaudeHandoff/",
        "Assets/Big/",
        "Assets/Big.meta",
    ] {
        assert!(
            fixed.ignored.iter().any(|i| i.path == path),
            "{path}: {:?}",
            fixed.ignored
        );
    }
    let writes = fixed.writes.join("\n");
    assert!(writes.contains("送らない指定 2 件"), "{writes}");
    assert!(writes.contains("LFS に入れる指定 1 件"), "{writes}");
    let user_before = user_files(&project);

    let mut req = in_place(&project, "Guided");
    req.choices = choices.clone();
    let report = onboard(&req, &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert!(report.steps.iter().any(|s| s == "choices"), "{report:?}");
    assert_eq!(user_files(&project), user_before, "only sync files change");
    let ignore_after = fs::read_to_string(project.join(".gitignore")).unwrap();
    assert!(ignore_after.starts_with(ignore), "{ignore_after}");
    for line in [
        "# >>> vcc-git-sync onboard: ignore >>>",
        "/Assets/Big/\n",
        "/Assets/Big.meta\n",
        "/ClaudeHandoff/\n",
        "/[Ll]ibrary/\n",
    ] {
        assert!(ignore_after.contains(line), "{line}: {ignore_after}");
    }
    let attributes_after = fs::read_to_string(project.join(".gitattributes")).unwrap();
    assert!(
        attributes_after.starts_with(attributes),
        "{attributes_after}"
    );
    assert!(
        attributes_after.contains("/Assets/data.bin filter=lfs diff=lfs merge=lfs -text\n"),
        "{attributes_after}"
    );
    let journal = read_journal(&project).unwrap();
    assert_eq!(journal.modified, [".gitignore", ".gitattributes"]);
    let sent = bare_files(&server.bare("Guided"));
    assert!(!sent.contains("ClaudeHandoff"), "{sent}");
    assert!(!sent.contains("huge.bin"), "{sent}");
    assert!(!sent.contains("Library/"), "{sent}");
    assert!(sent.contains("Assets/data.bin\n"), "{sent}");
    let attr = git_ok(&project, &["check-attr", "filter", "--", "Assets/data.bin"]);
    assert!(attr.ends_with("filter: lfs"), "{attr}");

    // Applying the same choices again adds nothing twice.
    let again = vcc_git_sync::templates::apply_gitignore_choices(
        &ignore_after,
        true,
        &["Assets/Big/".to_string(), "ClaudeHandoff/".to_string()],
    );
    assert!(again.is_none(), "{again:?}");
}

#[test]
fn an_existing_gitattributes_without_lfs_is_fixed_by_appending_the_template() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = real_project(tmp.path(), "NoLfsFix");
    let attributes = "* text=auto\n";
    fs::write(project.join(".gitattributes"), attributes).unwrap();
    let before = fingerprint(&project);

    let plan = vcc_git_sync::onboard::prepare_for(&project, None, &server, None, true).unwrap();
    assert!(!plan.can_run);
    let item = issue(&plan.issues, "no-lfs-rules");
    assert_eq!(item.severity, "block");
    assert!(has_action(item, "append-gitattributes-template", None));
    assert!(has_action(item, "open-in-folder", Some(".gitattributes")));
    assert_eq!(plan.lfs_files, 0);

    let choices = OnboardChoices {
        append_gitattributes_template: true,
        ..OnboardChoices::default()
    };
    let fixed = prepare_with_choices(&project, None, &server, None, true, &choices).unwrap();
    assert!(fixed.can_run, "{:#?}", fixed.issues);
    assert_eq!(fixed.lfs_files, 1, "pic.png goes to LFS in the preview");
    assert_eq!(fingerprint(&project), before);

    let mut req = in_place(&project, "NoLfsFix");
    req.choices = choices;
    let report = onboard(&req, &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let after = fs::read_to_string(project.join(".gitattributes")).unwrap();
    assert!(after.starts_with(attributes), "{after}");
    assert!(after.contains("*.png filter=lfs diff=lfs merge=lfs -text"));
    assert!(!after.contains("* text=auto eol=lf"), "{after}");
    assert_eq!(lfs_object_count(&server.bare("NoLfsFix")), 1);
}

#[test]
fn invalid_choices_are_refused_before_anything_is_read_or_written() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let project = real_project(tmp.path(), "Refuse");
    let before = fingerprint(&project);
    for bad in [
        "",
        "/abs",
        "C:/x",
        "a/../b",
        "./.",
        "Assets",
        "Assets/",
        "Packages/",
        "Packages/com.x/big.bin",
        "ProjectSettings/EditorSettings.asset",
        ".git/config",
        ".vcc-git-sync/project.json",
        ".gitignore",
        "Assets/.gitattributes",
        "a\nb",
        "a\0b",
    ] {
        let choices = OnboardChoices {
            extra_ignore: vec![bad.to_string()],
            ..OnboardChoices::default()
        };
        assert!(choices.normalized().is_err(), "{bad:?}");
        assert!(
            prepare_with_choices(&project, None, &server, None, true, &choices).is_err(),
            "{bad:?}"
        );
        let mut req = in_place(&project, "Refuse");
        req.choices = choices;
        assert!(onboard(&req, &server).is_err(), "{bad:?}");
    }
    assert_eq!(fingerprint(&project), before);
    let ok = OnboardChoices {
        extra_lfs: vec![
            ".\\Assets\\Sub Dir\\".to_string(),
            "Assets/a.bin".to_string(),
        ],
        ..OnboardChoices::default()
    }
    .normalized()
    .unwrap();
    assert_eq!(ok.extra_lfs, ["Assets/Sub Dir/", "Assets/a.bin"]);
}

#[test]
fn existing_git_and_a_taken_name_offer_their_way_out() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let plain = real_project(tmp.path(), "PlainGitIssue");
    git_ok(&plain, &["init", "-q", "-b", "main"]);
    let plan = vcc_git_sync::onboard::prepare_for(&plain, None, &server, None, true).unwrap();
    let item = issue(&plan.issues, "existing-git");
    assert!(has_action(item, "switch-to-copy", None));

    let other = sandbox(tmp.path(), "taken");
    let theirs = onboard(&request(&other, "taken"), &server).unwrap();
    assert_eq!(theirs.status, "done", "{theirs:?}");
    let mine = sandbox(tmp.path(), "mine");
    let plan = prepare(&mine, Some("taken"), &server).unwrap();
    let item = issue(&plan.issues, "name-taken");
    assert!(has_action(item, "use-alternative-name", Some("taken-2")));
    assert!(has_action(item, "clone-instead", None));
}

#[test]
fn copy_with_choices_writes_only_into_the_copy() {
    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let original = tmp.path().join("alcom").join("CopyFix");
    write_project(&original);
    sparse_large(&original.join("Handoff").join("dump.bin"));
    let before = fingerprint(&original);
    let choices = OnboardChoices {
        extra_ignore: vec!["Handoff/".to_string()],
        ..OnboardChoices::default()
    };
    let plan = prepare_with_choices(&original, None, &server, None, false, &choices).unwrap();
    assert!(plan.can_run, "{:#?}", plan.issues);
    assert!(!plan.issues.iter().any(|i| i.code == "large-file"));
    let dest = tmp.path().join("projects").join("CopyFix");
    copy_for_onboarding(&original, &dest, std::slice::from_ref(&original)).unwrap();
    let mut req = request(&dest, "CopyFix");
    req.choices = choices;
    let report = onboard(&req, &server).unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(fingerprint(&original), before, "the original is untouched");
    assert!(fs::read_to_string(dest.join(".gitignore"))
        .unwrap()
        .contains("/Handoff/\n"));
    assert!(!bare_files(&server.bare("CopyFix")).contains("Handoff"));
}

#[test]
fn onboard_and_clone_emit_real_monotonic_progress() {
    use std::sync::{Arc, Mutex};
    use vcc_git_sync::onboard::{
        clone_project_with_progress, copy_for_onboarding_with_progress, onboard_with_progress,
    };
    use vcc_git_sync::progress::{ProgressContext, ProgressSink, SyncProgress};

    let tmp = Temp::new();
    let server = FakeServer::new(&tmp.path().join("server"));
    let original = tmp.path().join("alcom").join("ProgressSrc");
    write_project(&original);
    let dest = tmp.path().join("projects").join("ProgressDest");

    let events = Arc::new(Mutex::new(Vec::<SyncProgress>::new()));
    let recorded = Arc::clone(&events);
    let sink: ProgressSink = Arc::new(move |ev| {
        recorded.lock().unwrap().push(ev);
    });

    let copy_ctx =
        ProgressContext::new("onboard", Arc::clone(&sink)).with_project(dest.display().to_string());
    copy_for_onboarding_with_progress(
        &original,
        &dest,
        std::slice::from_ref(&original),
        Some(&copy_ctx),
    )
    .unwrap();
    {
        let copy_events = events.lock().unwrap();
        assert!(!copy_events.is_empty());
        assert!(copy_events.iter().all(|e| e.stage == "copy" && !e.done));
        assert!(copy_events
            .iter()
            .all(|e| e.project.as_deref() == Some(dest.to_string_lossy().as_ref())));
        let last = copy_events.last().unwrap();
        assert!(last.bytes_total.unwrap_or(0) > 0);
        assert_eq!(last.bytes_done, last.bytes_total);
        assert_eq!(last.total, Some(last.current));
        assert_eq!(last.percent, Some(100));
    }

    events.lock().unwrap().clear();
    let onboard_ctx =
        ProgressContext::new("onboard", Arc::clone(&sink)).with_project(dest.display().to_string());
    let onboard_report =
        onboard_with_progress(&request(&dest, "ProgressRepo"), &server, Some(&onboard_ctx))
            .unwrap();
    assert_eq!(onboard_report.status, "done", "{onboard_report:?}");
    {
        let list = events.lock().unwrap();
        assert!(list.iter().any(|e| e.stage == "prepare"));
        assert!(list.iter().any(|e| e.stage == "commit"));
        assert!(list
            .iter()
            .any(|e| e.stage == "push" || e.stage == "lfs_upload"));
        assert_eq!(list.iter().filter(|e| e.done).count(), 1);
        let terminal = list.last().unwrap();
        assert_eq!(terminal.stage, "done");
        assert!(terminal.done);
        assert_eq!(terminal.percent, Some(100));
        assert_eq!(terminal.error, None);
        assert_eq!(
            terminal.project.as_deref(),
            Some(dest.to_string_lossy().as_ref())
        );
        let pcts: Vec<u8> = list.iter().filter_map(|e| e.percent).collect();
        assert!(pcts.windows(2).all(|w| w[0] <= w[1]), "{pcts:?}");
    }

    events.lock().unwrap().clear();
    let repo = server.get_repo(OWNER, "ProgressRepo").unwrap().unwrap();
    let clone_dest = tmp.path().join("pc-b").join("ProgressClone");
    let clone_ctx = ProgressContext::new("clone", Arc::clone(&sink))
        .with_project(clone_dest.display().to_string());
    let make_opts = options_for(tmp.path());
    let clone_report = clone_project_with_progress(
        &CloneRequest {
            repo,
            dest: clone_dest.clone(),
        },
        None,
        &server,
        &[dest],
        &make_opts,
        Some(&clone_ctx),
    )
    .unwrap();
    assert_eq!(clone_report.status, "done", "{clone_report:?}");
    {
        let list = events.lock().unwrap();
        assert!(list.iter().any(|e| e.stage == "clone"));
        assert_eq!(list.iter().filter(|e| e.done).count(), 1);
        let terminal = list.last().unwrap();
        assert_eq!(terminal.stage, "done");
        assert!(terminal.done);
        assert_eq!(terminal.percent, Some(100));
        assert_eq!(terminal.error, None);
        assert_eq!(
            terminal.project.as_deref(),
            Some(clone_dest.to_string_lossy().as_ref())
        );
        let pcts: Vec<u8> = list.iter().filter_map(|e| e.percent).collect();
        assert!(pcts.windows(2).all(|w| w[0] <= w[1]), "{pcts:?}");
    }
}
