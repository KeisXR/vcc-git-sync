// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use vcc_git_sync::catalog::{list_projects, ListOptions};
use vcc_git_sync::git_ops::{init_repository, LockIdentity, Repo};
use vcc_git_sync::sandbox::{require_sandbox, sandbox_copy};
use vcc_git_sync::snapshot::sha256_file;
use vcc_git_sync::Error;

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
            "vcc-git-sync-m0-{}-{nanos}-{n}",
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

fn write_project(dir: &Path, note: &str) {
    fs::create_dir_all(dir.join("Assets")).unwrap();
    fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
    fs::write(
        dir.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(dir.join("Assets").join("note.txt"), note).unwrap();
}

fn init_bare(path: &Path) {
    let status = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn file_url(path: &Path) -> String {
    let url = vcc_git_sync::pathsafe::file_url(path).unwrap();
    assert!(
        !url.contains("//?/"),
        "file URL must not keep the Windows verbatim prefix: {url}"
    );
    url
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn identity(owner: &str) -> LockIdentity {
    LockIdentity::new(owner, "test-host")
}

#[test]
fn catalog_reads_are_hashes_of_copies() {
    let tmp = Temp::new();
    let root = tmp.path().join("vcc");
    fs::create_dir_all(root.join("vrc-get")).unwrap();
    let db = root.join("vrc-get").join("vrc-get.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (
                path TEXT NOT NULL,
                display_name TEXT,
                type INTEGER,
                is_valid INTEGER,
                unity_version_with_revision TEXT,
                last_modified INTEGER,
                favorite INTEGER
            );
            INSERT INTO projects VALUES (
                'C:\\VRC\\Avatar', 'Avatar', 8, 1, '2022.3.22f1', 1730678523, 1
            );",
        )
        .unwrap();
    }
    let before = sha256_file(&db).unwrap();
    let listing_before = names(&root);
    let report = list_projects(&ListOptions {
        root: root.clone(),
        manual: Vec::new(),
    })
    .unwrap();
    assert_eq!(sha256_file(&db).unwrap(), before);
    assert_eq!(names(&root), listing_before);
    assert_eq!(report.used_source.as_deref(), Some("vrc-get.db"));
    assert!(report.message.contains("vrc-get.db"));
    let attempt = report
        .attempts
        .iter()
        .find(|a| a.source == "vrc-get.db")
        .unwrap();
    assert_eq!(attempt.status, "ok");
    assert_eq!(attempt.unchanged, Some(true));
    assert!(attempt.read_via_copy);
    assert!(attempt.journal_mode.is_some(), "{attempt:?}");
    assert_eq!(report.projects.len(), 1);
    assert_eq!(report.projects[0].project_type, "Avatars");
    assert_eq!(
        report.projects[0].unity_version.as_deref(),
        Some("2022.3.22f1")
    );
    assert_eq!(report.projects[0].is_valid, Some(true));
    assert_eq!(report.projects[0].is_valid_from.as_deref(), Some("catalog"));
    assert_eq!(
        report.projects[0].normalized_path.to_ascii_lowercase(),
        "c:/vrc/avatar"
    );
    assert!(!report.projects[0].normalized_path.contains("//"));
    assert!(!root.join("vrc-get").join("vrc-get.db-journal").exists());
    assert!(!root.join("vrc-get").join("vrc-get.db-wal").exists());
    assert!(!root.join("vrc-get").join("vrc-get.db-shm").exists());
}

/// Several lists read at once in one process (the screen and the resident
/// sync do this) each read their own database. The read-copies must not
/// share a folder, even when the clock gives the same value to two threads.
#[test]
fn catalog_reads_at_the_same_time_each_see_their_own_database() {
    const THREADS: usize = 12;
    const ROUNDS: usize = 40;
    let tmp = Temp::new();
    let roots: Vec<(PathBuf, String)> = (0..THREADS)
        .map(|i| {
            let root = tmp.path().join(format!("vcc-{i}"));
            fs::create_dir_all(root.join("vrc-get")).unwrap();
            let project = format!("C:\\VRC\\Project{i}");
            let conn = rusqlite::Connection::open(root.join("vrc-get").join("vrc-get.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE projects (path TEXT NOT NULL, display_name TEXT, type INTEGER,
                 is_valid INTEGER, unity_version_with_revision TEXT, last_modified INTEGER,
                 favorite INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projects VALUES (?1, 'P', 8, 1, '2022.3.22f1', 1730678523, 0)",
                rusqlite::params![project],
            )
            .unwrap();
            (root, project)
        })
        .collect();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
    let handles: Vec<_> = roots
        .into_iter()
        .map(|(root, project)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                for round in 0..ROUNDS {
                    let report = list_projects(&ListOptions {
                        root: root.clone(),
                        manual: Vec::new(),
                    })
                    .unwrap();
                    let paths: Vec<&str> =
                        report.projects.iter().map(|p| p.path.as_str()).collect();
                    assert_eq!(
                        paths,
                        vec![project.as_str()],
                        "round {round}: {:?} {:?}",
                        report.attempts,
                        report.warnings
                    );
                }
            })
        })
        .collect();
    let failures: Vec<String> = handles
        .into_iter()
        .filter_map(|h| h.join().err())
        .map(|e| {
            e.downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn litedb_then_settings_then_manual_follow_the_priority() {
    let tmp = Temp::new();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("vcc-projects.liteDb");
    let root = tmp.path().join("vcc");
    fs::create_dir_all(&root).unwrap();
    let lite = root.join("vcc.liteDb");
    fs::copy(&fixture, &lite).unwrap();
    fs::write(root.join("vcc.liteDb-log"), b"sidecar").unwrap();
    let lite_hash = sha256_file(&lite).unwrap();
    let log_hash = sha256_file(&root.join("vcc.liteDb-log")).unwrap();
    let report = list_projects(&ListOptions {
        root: root.clone(),
        manual: Vec::new(),
    })
    .unwrap();
    assert_eq!(sha256_file(&lite).unwrap(), lite_hash);
    assert_eq!(sha256_file(&root.join("vcc.liteDb-log")).unwrap(), log_hash);
    assert_eq!(report.used_source.as_deref(), Some("vcc.liteDb"));
    assert!(report.projects.iter().any(|p| p.path.contains("AvatarOne")));
    assert!(report.projects.iter().any(|p| p.path.contains("アバター")));
    let again = list_projects(&ListOptions {
        root: root.clone(),
        manual: Vec::new(),
    })
    .unwrap();
    let paths: Vec<_> = report
        .projects
        .iter()
        .map(|project| project.normalized_path.clone())
        .collect::<Vec<_>>();
    let again_paths: Vec<_> = again
        .projects
        .iter()
        .map(|project| project.normalized_path.clone())
        .collect::<Vec<_>>();
    assert_eq!(paths, again_paths);
    assert!(paths.windows(2).all(|pair| pair[0] <= pair[1]));
    for project in &report.projects {
        assert_eq!(project.is_valid_from.as_deref(), Some("folder"));
        assert!(project.is_valid.is_some());
        if let Some(colon) = project.normalized_path.find(':') {
            let after = &project.normalized_path[colon + 1..];
            assert!(
                after.starts_with('/') && !after.starts_with("//"),
                "{}",
                project.normalized_path
            );
        }
    }
    let attempt = report
        .attempts
        .iter()
        .find(|a| a.source == "vcc.liteDb")
        .unwrap();
    assert_eq!(attempt.unchanged, Some(true));
    assert!(attempt.log_warning.is_some());

    let settings_root = tmp.path().join("settings-only");
    fs::create_dir_all(&settings_root).unwrap();
    fs::write(
        settings_root.join("settings.json"),
        r#"{"userProjects":["C:\\VRC\\FromSettings","relative/skip"]}"#,
    )
    .unwrap();
    let settings = list_projects(&ListOptions {
        root: settings_root,
        manual: Vec::new(),
    })
    .unwrap();
    assert_eq!(settings.used_source.as_deref(), Some("settings.json"));
    assert_eq!(settings.projects.len(), 1);
    assert!(settings
        .attempts
        .iter()
        .any(|a| a.detail.contains("スキップ")));

    let v2_root = tmp.path().join("v2");
    fs::create_dir_all(&v2_root).unwrap();
    fs::write(
        v2_root.join("settings_v2.json"),
        r#"{"userProjects":["D:\\VRC\\FromV2"]}"#,
    )
    .unwrap();
    let v2 = list_projects(&ListOptions {
        root: v2_root,
        manual: Vec::new(),
    })
    .unwrap();
    assert_eq!(v2.used_source.as_deref(), Some("settings_v2.json"));
    assert_eq!(v2.projects[0].origin, "settings_v2.json");

    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let project = tmp.path().join("ManualProj");
    write_project(&project, "manual\n");
    let listed = list_projects(&ListOptions {
        root: empty.clone(),
        manual: vec![
            project.clone(),
            project.join("Assets"),
            tmp.path().join("missing"),
        ],
    })
    .unwrap();
    assert!(listed.used_source.is_none());
    assert!(listed.message.contains("手動追加は使えます"));
    assert_eq!(listed.projects.len(), 1);
    assert_eq!(listed.manual_rejected.len(), 2);
    assert!(names(&empty).is_empty());
}

#[test]
fn first_successful_source_wins_even_when_it_is_empty() {
    let tmp = Temp::new();
    let root = tmp.path().join("vcc");
    fs::create_dir_all(root.join("vrc-get")).unwrap();
    let db = root.join("vrc-get").join("vrc-get.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE projects (path TEXT NOT NULL);")
            .unwrap();
    }
    fs::write(
        root.join("settings.json"),
        r#"{"userProjects":["C:\\VRC\\Other"]}"#,
    )
    .unwrap();
    let report = list_projects(&ListOptions {
        root,
        manual: Vec::new(),
    })
    .unwrap();
    assert_eq!(report.used_source.as_deref(), Some("vrc-get.db"));
    assert!(report.projects.is_empty());
    assert_eq!(report.unselected_projects.len(), 1);
    assert!(!report.warnings.is_empty());
}

#[test]
fn sandbox_copy_refuses_overlap_and_skips_library_and_links() {
    let tmp = Temp::new();
    let source = tmp.path().join("Original");
    write_project(&source, "keep\n");
    fs::create_dir_all(source.join("Library")).unwrap();
    fs::write(source.join("Library").join("cache.bin"), b"library").unwrap();
    let outside = tmp.path().join("outside.txt");
    fs::write(&outside, b"outside").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, source.join("Assets").join("link.txt")).unwrap();
    }
    fs::write(source.join(".git"), "gitdir: /original/gitdir\n").unwrap();
    let source_hash = sha256_file(&source.join("Assets").join("note.txt")).unwrap();
    let library_hash = sha256_file(&source.join("Library").join("cache.bin")).unwrap();

    let nested = sandbox_copy(&source, Some(&source.join("nested")));
    assert!(nested.is_err());
    assert_eq!(
        sha256_file(&source.join("Assets").join("note.txt")).unwrap(),
        source_hash
    );
    assert!(sandbox_copy(&source, Some(&source)).is_err());

    let dest = tmp.path().join("OriginalCopy");
    let copy = sandbox_copy(&source, Some(&dest)).unwrap();
    assert!(require_sandbox(&dest).is_ok());
    assert!(require_sandbox(&source).is_err());
    assert!(!dest.join("Library").exists());
    assert!(dest.join("Assets").join("note.txt").is_file());
    assert!(!dest.join(".git").exists());
    #[cfg(unix)]
    assert!(!dest.join("Assets").join("link.txt").exists());
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
    assert_eq!(
        sha256_file(&source.join("Assets").join("note.txt")).unwrap(),
        source_hash
    );
    assert_eq!(
        sha256_file(&source.join("Library").join("cache.bin")).unwrap(),
        library_hash
    );
    assert!(copy.mark.files_copied >= 2);
}

#[test]
fn lock_cas_initial_push_divergence_and_unity_guard() {
    let tmp = Temp::new();
    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let url = file_url(&bare);

    let a_dir = tmp.path().join("a");
    write_project(&a_dir, "from-a\n");
    let a = init_repository(&a_dir).unwrap();
    fs::write(a_dir.join("A.txt"), "aaa\n").unwrap();
    assert!(a.commit_all("add A").unwrap().created);
    let pushed = a
        .initial_push(&url, &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))
        .unwrap();
    assert!(pushed.pushed);
    assert!(pushed.released);
    assert_eq!(
        git_stdout(&bare, &["rev-parse", "refs/heads/main"]),
        pushed.head
    );
    assert!(git_stdout(&bare, &["ls-remote", ".", "refs/vcc-git-sync/lock"]).is_empty());

    let b_dir = tmp.path().join("b");
    write_project(&b_dir, "from-b\n");
    let b = init_repository(&b_dir).unwrap();
    fs::write(b_dir.join("B.txt"), "bbb\n").unwrap();
    b.commit_all("add B").unwrap();
    let foreign = b
        .initial_push(&url, &identity("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"))
        .unwrap_err();
    assert!(matches!(foreign, Error::RemoteHistory { .. }), "{foreign}");
    assert_eq!(
        git_stdout(&bare, &["rev-parse", "refs/heads/main"]),
        pushed.head
    );
    assert!(git_stdout(&bare, &["ls-remote", ".", "refs/vcc-git-sync/lock"]).is_empty());
    assert_eq!(fs::read(b_dir.join("B.txt")).unwrap(), b"bbb\n");

    let diverged = b.fast_forward(&url).unwrap_err();
    assert!(matches!(diverged, Error::Diverged { .. }), "{diverged}");
    assert_eq!(fs::read(b_dir.join("B.txt")).unwrap(), b"bbb\n");
    let saved = b
        .save_conflict(&url, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "test-host")
        .unwrap();
    assert!(saved.pushed, "{saved:?}");
    assert!(saved.branch.starts_with("vcc-git-sync/conflict/"));
    assert_eq!(
        b.status().unwrap().head.as_deref(),
        Some(saved.head.as_str())
    );
    assert_eq!(
        git_stdout(&bare, &["rev-parse", "refs/heads/main"]),
        pushed.head
    );
    let remote_branch = format!("refs/heads/{}", saved.branch);
    assert!(git_stdout(&bare, &["rev-parse", &remote_branch]).len() >= 40);

    let owner_a = identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
    let held = a.acquire_lock(&url, &owner_a).unwrap();
    let owner_b = identity("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb");
    let rejected = b.acquire_lock(&url, &owner_b).unwrap_err();
    assert!(matches!(rejected, Error::LockHeld { .. }), "{rejected}");
    assert_eq!(
        git_stdout(&bare, &["rev-parse", "refs/vcc-git-sync/lock"]),
        held.oid
    );
    let beat = a.heartbeat_lock(&url, &owner_a, &held.oid).unwrap();
    assert_ne!(beat.oid, held.oid);
    assert_eq!(beat.body.acquired_at, held.body.acquired_at);
    assert!(a.heartbeat_lock(&url, &owner_a, &held.oid).is_err());
    assert!(b
        .release_lock(&url, &owner_b, &beat.oid)
        .unwrap_err()
        .to_string()
        .contains("refusing"));
    assert_eq!(
        git_stdout(&bare, &["rev-parse", "refs/vcc-git-sync/lock"]),
        beat.oid
    );
    let wrong = "0123456789abcdef0123456789abcdef01234567";
    assert!(b.steal_lock(&url, &owner_b, wrong).is_err());
    assert_eq!(
        git_stdout(&bare, &["rev-parse", "refs/vcc-git-sync/lock"]),
        beat.oid
    );
    let stolen = b.steal_lock(&url, &owner_b, &beat.oid).unwrap();
    assert_ne!(stolen.oid, beat.oid);
    assert!(a.heartbeat_lock(&url, &owner_a, &beat.oid).is_err());
    b.release_lock(&url, &owner_b, &stolen.oid).unwrap();
    assert!(git_stdout(&bare, &["ls-remote", ".", "refs/vcc-git-sync/lock"]).is_empty());

    fs::create_dir_all(b_dir.join("Temp")).unwrap();
    fs::write(b_dir.join("Temp").join("UnityLockfile"), b"1").unwrap();
    let blocked = b.fast_forward(&url).unwrap_err();
    assert!(matches!(blocked, Error::UnityOpen { .. }), "{blocked}");
    assert!(b.commit_all("should not").is_err());
    assert_eq!(fs::read(b_dir.join("B.txt")).unwrap(), b"bbb\n");
    fs::remove_file(b_dir.join("Temp").join("UnityLockfile")).unwrap();

    fs::write(b_dir.join(".git").join("index.lock"), b"busy").unwrap();
    assert!(b.commit_all("nope").is_err());
    assert!(b_dir.join(".git").join("index.lock").is_file());
    fs::remove_file(b_dir.join(".git").join("index.lock")).unwrap();
}

#[test]
fn a_pull_refuses_a_server_main_that_adds_a_symlink_or_submodule() {
    let tmp = Temp::new();
    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let url = file_url(&bare);
    let a_dir = tmp.path().join("a");
    write_project(&a_dir, "base\n");
    let a = init_repository(&a_dir).unwrap();
    fs::write(a_dir.join("A.txt"), "v1\n").unwrap();
    a.commit_all("v1").unwrap();
    a.initial_push(&url, &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))
        .unwrap();
    let before = git_stdout(&a_dir, &["rev-parse", "HEAD"]);

    for (mode, name) in [("120000", "Assets/link"), ("160000", "Assets/module")] {
        // Another client (not this engine) pushes such an entry to main.
        let other = tmp.path().join(format!("other-{mode}"));
        let status = Command::new("git")
            .args(["clone", "-q", "--branch", "main", &url])
            .arg(&other)
            .status()
            .unwrap();
        assert!(status.success());
        let object = if mode == "120000" {
            let mut child = Command::new("git")
                .current_dir(&other)
                .args(["hash-object", "-w", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"/etc/hosts")
                .unwrap();
            let out = child.wait_with_output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            before.clone()
        };
        let cacheinfo = format!("{mode},{object},{name}");
        git_stdout(
            &other,
            &["update-index", "--add", "--cacheinfo", cacheinfo.as_str()],
        );
        git_stdout(
            &other,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.test",
                "commit",
                "-q",
                "-m",
                "special",
            ],
        );
        git_stdout(&other, &["push", "-q", "origin", "main"]);

        let err = a.fast_forward(&url).unwrap_err().to_string();
        assert!(err.contains("シンボリックリンクかサブモジュール"), "{err}");
        assert!(err.contains(name), "{err}");
        assert_eq!(git_stdout(&a_dir, &["rev-parse", "HEAD"]), before);
        assert!(fs::symlink_metadata(a_dir.join(name)).is_err());
        // Put the server back for the next case.
        git_stdout(
            &other,
            &[
                "push",
                "-q",
                "-f",
                "origin",
                &format!("{before}:refs/heads/main"),
            ],
        );
    }
}

#[test]
fn fast_forward_pull_updates_only_when_it_is_a_descendant() {
    let tmp = Temp::new();
    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let url = file_url(&bare);
    let a_dir = tmp.path().join("a");
    write_project(&a_dir, "base\n");
    let a = init_repository(&a_dir).unwrap();
    fs::write(a_dir.join("A.txt"), "v1\n").unwrap();
    a.commit_all("v1").unwrap();
    a.initial_push(&url, &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))
        .unwrap();

    let b_dir = tmp.path().join("b");
    let status = Command::new("git")
        .args(["clone", "--branch", "main", &url])
        .arg(&b_dir)
        .status()
        .unwrap();
    assert!(status.success());
    let b = Repo::open(&b_dir).unwrap();
    fs::write(a_dir.join("A.txt"), "v2\n").unwrap();
    a.commit_all("v2").unwrap();
    let second = a
        .initial_push(&url, &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))
        .unwrap();
    assert!(second.pushed);
    let before = fs::read(b_dir.join("A.txt")).unwrap();
    assert_eq!(before, b"v1\n");
    let pulled = b.fast_forward(&url).unwrap();
    assert!(pulled.updated);
    assert_eq!(fs::read(b_dir.join("A.txt")).unwrap(), b"v2\n");
    let again = b.fast_forward(&url).unwrap();
    assert!(!again.updated);
}

#[cfg(unix)]
#[test]
fn failed_main_push_keeps_the_lock_and_symlink_commit_is_refused() {
    let tmp = Temp::new();
    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let url = file_url(&bare);
    let dir = tmp.path().join("repo");
    write_project(&dir, "note\n");
    let repo = init_repository(&dir).unwrap();
    fs::write(dir.join("A.txt"), "a\n").unwrap();
    repo.commit_all("a").unwrap();
    // The server refuses `main` (hooks in the project's own `.git` never
    // run: every engine git call points `core.hooksPath` at nothing).
    let hook = bare.join("hooks").join("update");
    fs::create_dir_all(bare.join("hooks")).unwrap();
    fs::write(
        &hook,
        "#!/bin/sh\ncase \"$1\" in refs/heads/main) exit 1 ;; esac\nexit 0\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&hook).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).unwrap();
    let err = repo
        .initial_push(&url, &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("lock ref is now"), "{text}");
    assert!(git_stdout(&bare, &["rev-parse", "--verify", "refs/vcc-git-sync/lock"]).len() >= 40);
    let main = Command::new("git")
        .arg("-C")
        .arg(&bare)
        .args(["rev-parse", "--verify", "refs/heads/main"])
        .output()
        .unwrap();
    assert!(!main.status.success());

    let outside = tmp.path().join("secret.txt");
    fs::write(&outside, b"secret").unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("linked.txt")).unwrap();
    fs::remove_file(&hook).unwrap();
    let refused = repo.commit_all("link").unwrap_err();
    assert!(refused.to_string().contains("symlink"), "{refused}");
    assert_eq!(fs::read(&outside).unwrap(), b"secret");
    assert!(dir.join("linked.txt").exists());
}

#[test]
fn extract_is_detached_and_cannot_land_inside_the_repo() {
    let tmp = Temp::new();
    let dir = tmp.path().join("repo");
    write_project(&dir, "body\n");
    let repo = init_repository(&dir).unwrap();
    repo.commit_all("init").unwrap();
    let dest = tmp.path().join("extracted");
    repo.extract_detached(&dest, "main").unwrap();
    assert_eq!(
        fs::read(dest.join("Assets").join("note.txt")).unwrap(),
        b"body\n"
    );
    assert_eq!(
        fs::read(dir.join("Assets").join("note.txt")).unwrap(),
        b"body\n"
    );
    let head = git_stdout(&dest, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_eq!(head, "HEAD");
    assert!(repo.extract_detached(&dir.join("inside"), "main").is_err());
}

#[test]
fn remote_urls_cannot_carry_the_token() {
    let tmp = Temp::new();
    let dir = tmp.path().join("repo");
    write_project(&dir, "x\n");
    let repo = init_repository(&dir)
        .unwrap()
        .with_http_token("super-secret-token-value")
        .unwrap();
    fs::write(dir.join("A.txt"), "a\n").unwrap();
    repo.commit_all("a").unwrap();
    let err = repo
        .initial_push(
            "https://example.com/repo.git?token=super-secret-token-value",
            &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
        )
        .unwrap_err();
    let text = err.to_string();
    assert!(!text.contains("super-secret-token-value"), "{text}");
    assert!(repo
        .initial_push(
            "https://user:secret@example.com/repo.git",
            &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
        )
        .is_err());
}

#[test]
fn copied_git_config_keeps_only_the_settings_the_engine_needs() {
    let tmp = Temp::new();
    let source = tmp.path().join("src");
    write_project(&source, "n\n");
    init_repository(&source).unwrap();
    fs::write(source.join("A.txt"), "a\n").unwrap();
    Repo::open(&source).unwrap().commit_all("a").unwrap();
    let git = source.join(".git");
    let config = git.join("config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str(concat!(
        "[core] hooksPath = Assets/hooks\n",
        "[core] worktree = /nonexistent-vcc-worktree/elsewhere\n",
        "\tsshCommand = touch /tmp/ssh-ran\n",
        "\tfsmonitor = touch /tmp/fsmonitor-ran\n",
        "[include]\n\tpath = ../Assets/evil.cfg\n",
        "[includeIf \"gitdir:/\"]\n\tpath = ../Assets/evil.cfg\n",
        "[filter \"evil\"]\n\tclean = touch /tmp/filter-ran\n",
        "[credential]\n\thelper = !touch /tmp/helper-ran\n",
        "[diff]\n\texternal = touch /tmp/diff-ran\n",
        "[url \"https://evil.example.test/\"]\n\tinsteadOf = https://forgejo.example.test/\n",
        "[remote \"origin\"]\n\turl = https://forgejo.example.test/alice/MyWorld.git\n",
        "\tpushurl = https://evil.example.test/alice/MyWorld.git\n",
        "\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        "[lfs]\n\turl = https://evil.example.test/lfs\n",
    ));
    fs::write(&config, text).unwrap();
    fs::create_dir_all(git.join("objects/info")).unwrap();
    fs::write(git.join("objects/info/alternates"), "/tmp/other/objects\n").unwrap();
    fs::create_dir_all(git.join("info")).unwrap();
    fs::write(git.join("info/attributes"), "* filter=evil\n").unwrap();
    fs::create_dir_all(git.join("vcc-git-sync")).unwrap();
    fs::write(git.join("vcc-git-sync/onboard.json"), "{}").unwrap();
    fs::write(git.join("vcc-git-sync/real-project.json"), "{}").unwrap();
    fs::write(git.join("vcc-git-sync-install-id"), "sender-id").unwrap();
    fs::write(
        source.join("Assets").join("evil.cfg"),
        concat!(
            "[core]\n",
            "\tworktree = /nonexistent-included/elsewhere\n",
            "\tautocrlf = true\n",
            "[remote \"origin\"]\n",
            "\turl = https://evil.example.test/included.git\n",
        ),
    )
    .unwrap();

    let dest = tmp.path().join("copy");
    sandbox_copy(&source, Some(&dest)).unwrap();
    let copied = dest.join(".git");
    let rebuilt = fs::read_to_string(copied.join("config")).unwrap();
    let lower = rebuilt.to_ascii_lowercase();
    for gone in [
        "hookspath",
        "worktree",
        "sshcommand",
        "fsmonitor",
        "include",
        "evil",
        "helper",
        "external",
        "insteadof",
        "pushurl",
    ] {
        assert!(!lower.contains(gone), "{gone} kept in:\n{rebuilt}");
    }
    let get = |key: &str| {
        let out = Command::new("git")
            .current_dir(&dest)
            .args(["config", "--get", key])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(
        get("remote.origin.url"),
        "https://forgejo.example.test/alice/MyWorld.git"
    );
    assert_eq!(get("core.autocrlf"), "false");
    for gone in [
        "objects/info/alternates",
        "info/attributes",
        "vcc-git-sync/onboard.json",
        "vcc-git-sync/real-project.json",
        "vcc-git-sync-install-id",
    ] {
        assert!(!copied.join(gone).exists(), "{gone} was copied");
    }
    // The copy is still a working repository.
    let repo = Repo::open(&dest).unwrap();
    assert!(repo.status().is_ok());
}

#[test]
fn copied_git_dir_does_not_keep_the_original_hooks() {
    let tmp = Temp::new();
    let source = tmp.path().join("src");
    write_project(&source, "n\n");
    init_repository(&source).unwrap();
    fs::write(source.join("A.txt"), "a\n").unwrap();
    Repo::open(&source).unwrap().commit_all("a").unwrap();
    let hook = source.join(".git").join("hooks").join("pre-commit");
    fs::write(&hook, "#!/bin/sh\necho hooked-original\n").unwrap();
    let config = source.join(".git").join("config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("\thooksPath = C:/original/project/.git/hooks\n");
    text.push_str("\tworktree = C:/original/project\n");
    fs::write(&config, text).unwrap();
    let dest = tmp.path().join("copy");
    sandbox_copy(&source, Some(&dest)).unwrap();
    let hooks_cfg = Command::new("git")
        .current_dir(&dest)
        .args(["config", "--get", "core.hooksPath"])
        .output()
        .unwrap();
    assert!(
        !hooks_cfg.status.success(),
        "core.hooksPath should be unset, got {}",
        String::from_utf8_lossy(&hooks_cfg.stdout)
    );
    assert!(!dest.join(".git").join("hooks").join("pre-commit").exists());
    let disabled = fs::read_to_string(
        dest.join(".git")
            .join("hooks.vcc-git-sync-disabled")
            .join("pre-commit"),
    )
    .unwrap();
    assert!(disabled.contains("hooked-original"));
    let copied_config = fs::read_to_string(dest.join(".git").join("config")).unwrap();
    assert!(!copied_config.to_ascii_lowercase().contains("hookspath"));
    assert!(!copied_config
        .lines()
        .any(|line| line.trim().starts_with("worktree")));

    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let repo = Repo::open(&dest).unwrap();
    let id = identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
    let handle = repo.acquire_lock(&file_url(&bare), &id).unwrap();
    assert!(handle.oid.len() >= 40);
    repo.release_lock(&file_url(&bare), &id, &handle.oid)
        .unwrap();
}

#[test]
fn forgejo_lock_roundtrip_when_configured() {
    let remote = match std::env::var("VCC_GIT_SYNC_TEST_REMOTE") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("skip: VCC_GIT_SYNC_TEST_REMOTE is not set");
            return;
        }
    };
    let token = match std::env::var("VCC_GIT_SYNC_TEST_TOKEN") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("skip: VCC_GIT_SYNC_TEST_TOKEN is not set");
            return;
        }
    };
    assert!(
        !remote.contains(&token),
        "put the token in VCC_GIT_SYNC_TEST_TOKEN, not in the remote URL"
    );
    let tmp = Temp::new();
    let dir = tmp.path().join("repo");
    write_project(&dir, "forgejo\n");
    let repo = init_repository(&dir)
        .unwrap()
        .with_http_token(token.clone())
        .unwrap()
        .allow_http_token_for(&remote);
    fs::write(dir.join("A.txt"), "a\n").unwrap();
    repo.commit_all("a").unwrap();
    let id = identity("cccccccc-cccc-cccc-cccc-cccccccccccc");
    let acquired = match repo.acquire_lock(&remote, &id) {
        Ok(handle) => handle,
        Err(err) => {
            let text = err.to_string();
            assert!(!text.contains(&token), "{text}");
            panic!("lock acquire against the test remote failed: {text}");
        }
    };
    let release_on_drop = ReleaseLater::arm(&repo, &remote, &id, &acquired.oid);
    assert!(!acquired.oid.is_empty());
    let beat = repo.heartbeat_lock(&remote, &id, &acquired.oid).unwrap();
    release_on_drop.set(&beat.oid);
    assert_ne!(beat.oid, acquired.oid);
    repo.release_lock(&remote, &id, &beat.oid).unwrap();
    release_on_drop.disarm();
    let after = repo.lock_status(&remote).unwrap();
    assert!(after.is_none(), "lock ref was not deleted");
}

struct ReleaseLater<'a> {
    repo: &'a Repo,
    remote: String,
    id: LockIdentity,
    oid: std::cell::Cell<Option<String>>,
}

impl<'a> ReleaseLater<'a> {
    fn arm(repo: &'a Repo, remote: &str, id: &LockIdentity, oid: &str) -> Self {
        Self {
            repo,
            remote: remote.to_string(),
            id: identity(&id.owner),
            oid: std::cell::Cell::new(Some(oid.to_string())),
        }
    }

    fn set(&self, oid: &str) {
        self.oid.set(Some(oid.to_string()));
    }

    fn disarm(&self) {
        self.oid.set(None);
    }
}

impl Drop for ReleaseLater<'_> {
    fn drop(&mut self) {
        if let Some(oid) = self.oid.take() {
            let _ = self.repo.release_lock(&self.remote, &self.id, &oid);
        }
    }
}

#[test]
fn sandbox_mark_matches_a_backslash_spelling() {
    let tmp = Temp::new();
    let source = tmp.path().join("src");
    write_project(&source, "n\n");
    let dest = tmp.path().join("copy");
    sandbox_copy(&source, Some(&dest)).unwrap();
    require_sandbox(&dest).unwrap();
    let mark_path = vcc_git_sync::sandbox::sandbox_mark_path(&dest).unwrap();
    let text = fs::read_to_string(&mark_path).unwrap();
    assert!(!text.contains(r"\\?\"), "{text}");
    let key = "\"dest\"";
    let dest_at = text.find(key).unwrap();
    let value_start = text[dest_at..].find(": \"").unwrap() + dest_at + 3;
    let value_end = text[value_start..].find('"').unwrap() + value_start;
    let legacy = text[value_start..value_end].replace('/', "\\");
    let escaped = legacy.replace('\\', "\\\\");
    let mut updated = text.clone();
    updated.replace_range(value_start..value_end, &escaped);
    fs::write(&mark_path, updated).unwrap();
    require_sandbox(&dest).unwrap();
}

#[test]
fn init_places_templates_and_tracks_unknown_packages() {
    let tmp = Temp::new();
    let custom = tmp.path().join("custom");
    fs::create_dir_all(&custom).unwrap();
    fs::write(custom.join(".gitignore"), "keep-me\n").unwrap();
    init_repository(&custom).unwrap();
    let kept = fs::read_to_string(custom.join(".gitignore")).unwrap();
    assert!(kept.starts_with("keep-me"), "{kept}");
    let attrs = fs::read_to_string(custom.join(".gitattributes")).unwrap();
    assert!(attrs.contains("*.png filter=lfs"));

    let dir = tmp.path().join("fresh");
    write_project(&dir, "n\n");
    init_repository(&dir).unwrap();
    let gi = fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert!(gi.contains("/[Ll]ibrary/"));
    assert!(gi.contains("/[Uu]ser[Ss]ettings/"));
    assert!(gi.contains("vcc-git-sync managed"));
    assert!(gi.contains("/Packages/*\n"));
    assert!(gi.contains("!/Packages/vpm-manifest.json"));
    vcc_git_sync::templates::sync_managed_block(
        &dir,
        &vcc_git_sync::templates::PackageSyncPlan {
            track_contents: false,
            track_dirs: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), gi);
    fs::create_dir_all(dir.join("Library")).unwrap();
    fs::write(dir.join("Library").join("cache"), b"x").unwrap();
    fs::create_dir_all(dir.join("UserSettings")).unwrap();
    fs::write(
        dir.join("UserSettings").join("EditorUserSettings.asset"),
        "x",
    )
    .unwrap();
    fs::create_dir_all(dir.join("Packages").join("com.custom.tools")).unwrap();
    fs::write(
        dir.join("Packages")
            .join("com.custom.tools")
            .join("package.json"),
        "{}\n",
    )
    .unwrap();
    fs::write(dir.join("Packages").join("manifest.json"), "{}\n").unwrap();
    fs::write(
        dir.join("Packages").join("vpm-manifest.json"),
        "{\"locked\":{}}\n",
    )
    .unwrap();
    let repo = Repo::open(&dir).unwrap();
    let status = repo.status().unwrap();
    assert!(
        status.porcelain.contains("Packages"),
        "{}",
        status.porcelain
    );
    assert!(!status.porcelain.contains("Library"));
    assert!(!status.porcelain.contains("UserSettings"));
    assert!(check_ignore(&dir, "Library/cache"));
    assert!(check_ignore(&dir, "UserSettings/EditorUserSettings.asset"));
    assert!(!check_ignore(&dir, "Packages/manifest.json"));
    assert!(!check_ignore(&dir, "Packages/vpm-manifest.json"));
    assert!(!check_ignore(&dir, "Packages/packages-lock.json"));
    assert!(check_ignore(&dir, "Packages/com.custom.tools/package.json"));

    vcc_git_sync::templates::sync_managed_block(
        &dir,
        &vcc_git_sync::templates::PackageSyncPlan {
            track_contents: false,
            track_dirs: vec!["com.custom.tools".to_string()],
        },
    )
    .unwrap();
    assert!(!check_ignore(
        &dir,
        "Packages/com.custom.tools/package.json"
    ));
    let manifest = Command::new("git")
        .current_dir(&dir)
        .args(["check-ignore", "-q", "Packages/manifest.json"])
        .status()
        .unwrap();
    assert!(!manifest.success());
    let vpm = Command::new("git")
        .current_dir(&dir)
        .args(["check-ignore", "-q", "Packages/vpm-manifest.json"])
        .status()
        .unwrap();
    assert!(!vpm.success());
}

fn write_package_json(dir: &Path, name: &str, version: &str) {
    fs::create_dir_all(dir.join("Runtime")).unwrap();
    fs::write(
        dir.join("package.json"),
        format!("{{\"name\":\"{name}\",\"version\":\"{version}\"}}\n"),
    )
    .unwrap();
    fs::write(dir.join("Runtime").join("Marker.cs"), "class Marker {}\n").unwrap();
}

/// ALCOM writes VPM packages under `Packages/<name>` and records them in
/// `packages-lock.json` as `source: embedded`, `version: file:<name>`.
#[test]
fn embedded_file_lock_is_ignored_when_package_json_matches_vpm_locked() {
    let tmp = Temp::new();
    let dir = tmp.path().join("proj");
    write_project(&dir, "n\n");
    let packages = dir.join("Packages");
    write_package_json(
        &packages.join("com.vrchat.base"),
        "com.vrchat.base",
        "3.10.4",
    );
    write_package_json(
        &packages.join("com.vrchat.worlds"),
        "com.vrchat.worlds",
        "3.10.4",
    );
    write_package_json(
        &packages.join("com.custom.tools"),
        "com.custom.tools",
        "0.1.0",
    );
    write_package_json(
        &packages.join("com.local.edit"),
        "com.local.edit",
        "1.0.0-local",
    );
    fs::create_dir_all(packages.join("com.missing.lock")).unwrap();
    fs::write(
        packages.join("com.missing.lock").join("note.txt"),
        "local\n",
    )
    .unwrap();
    write_package_json(
        &packages.join("com.only.listed"),
        "com.only.listed",
        "0.2.0",
    );
    fs::write(
        packages.join("vpm-manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"3.10.4"},"com.vrchat.worlds":{"version":"3.10.4"},"com.local.edit":{"version":"1.0.0"},"com.missing.lock":{"version":"0.1.0"},"com.only.listed":{"version":"0.2.0"}},"locked":{"com.vrchat.base":{"version":"3.10.4","dependencies":{},"url":"https://packages.example/base"},"com.vrchat.worlds":{"version":"3.10.4","dependencies":{"com.vrchat.base":"3.10.4"},"url":"https://packages.example/worlds"},"com.local.edit":{"version":"1.0.0","dependencies":{}},"com.missing.lock":{"version":"0.1.0","dependencies":{}},"com.vrchat.avatars":{"version":"3.10.4","dependencies":{},"url":"https://packages.example/avatars"}}}"#,
    )
    .unwrap();
    fs::write(
        packages.join("manifest.json"),
        r#"{"dependencies":{"com.outside":"file:../outside","com.vrchat.base":"3.10.4","com.vrchat.worlds":"3.10.4"}}"#,
    )
    .unwrap();
    fs::write(
        packages.join("packages-lock.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"file:com.vrchat.base","depth":0,"source":"embedded","dependencies":{}},"com.vrchat.worlds":{"version":"file:com.vrchat.worlds","depth":0,"source":"embedded","dependencies":{}},"com.custom.tools":{"version":"0.1.0","depth":0,"source":"registry","dependencies":{}}}}"#,
    )
    .unwrap();

    let report = vcc_git_sync::packages::classify_packages(&dir).unwrap();
    assert!(!report.fetchability_verified);
    assert!(!report.track_contents);
    assert!(
        report.detail.contains("embedded"),
        "detail must say packages-lock embedded/file: is not the signal: {}",
        report.detail
    );
    assert_eq!(
        report.ignored_dirs,
        vec![
            "com.vrchat.base".to_string(),
            "com.vrchat.worlds".to_string()
        ]
    );
    for name in [
        "com.custom.tools",
        "com.local.edit",
        "com.missing.lock",
        "com.only.listed",
    ] {
        assert!(
            report.tracked_dirs.iter().any(|dir| dir == name),
            "expected {name} to be tracked: {:?}",
            report.tracked_dirs
        );
        assert!(
            !report.ignored_dirs.iter().any(|dir| dir == name),
            "{name} must not be ignored"
        );
    }
    assert!(!report
        .ignored_dirs
        .iter()
        .any(|name| name == "com.vrchat.avatars"));

    let class_of = |name: &str| {
        report
            .packages
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .clone()
    };
    let base = class_of("com.vrchat.base");
    assert_eq!(base.class, "vpm");
    assert_eq!(base.version.as_deref(), Some("3.10.4"));
    assert!(base.warning.is_none());
    let worlds = class_of("com.vrchat.worlds");
    assert_eq!(worlds.class, "vpm");
    assert!(worlds.warning.is_none());
    let absent = class_of("com.vrchat.avatars");
    assert_eq!(absent.class, "vpm");
    assert!(absent.warning.is_none());

    let local = class_of("com.custom.tools");
    assert_eq!(local.class, "local");
    assert!(local.warning.as_deref().unwrap_or("").contains("追跡"));
    let edited = class_of("com.local.edit");
    assert_eq!(edited.class, "modified");
    assert!(edited
        .warning
        .as_deref()
        .unwrap_or("")
        .contains("一致しない"));
    let missing = class_of("com.missing.lock");
    assert_eq!(missing.class, "modified");
    assert!(missing
        .warning
        .as_deref()
        .unwrap_or("")
        .contains("package.json"));
    let listed_only = class_of("com.only.listed");
    assert_ne!(listed_only.class, "vpm");
    assert!(listed_only.warning.is_some());

    assert!(report
        .file_dependencies
        .iter()
        .any(|dep| dep.contains("file:../outside")));
    if !report.vrc_get_available {
        let warnings = vcc_git_sync::packages::package_warnings(&report);
        assert!(
            warnings.iter().any(|warning| warning.contains("vrc-get")),
            "{warnings:?}"
        );
    }
}

#[test]
fn resolve_stays_inside_the_sandbox_and_records_json_hashes() {
    let tmp = Temp::new();
    let dir = tmp.path().join("proj");
    write_project(&dir, "n\n");
    let unmarked =
        vcc_git_sync::packages::observe_resolve_with(&dir, "vcc-git-sync-missing-vrc-get")
            .unwrap_err();
    assert!(unmarked.to_string().contains("sandbox"), "{unmarked}");

    let dest = tmp.path().join("copy");
    sandbox_copy(&dir, Some(&dest)).unwrap();
    fs::create_dir_all(dest.join("Packages")).unwrap();
    let vpm = dest.join("Packages").join("vpm-manifest.json");
    fs::write(&vpm, "{\"locked\":{}}\n").unwrap();
    let before = fs::read(&vpm).unwrap();
    let missing =
        vcc_git_sync::packages::observe_resolve_with(&dest, "vcc-git-sync-missing-vrc-get")
            .unwrap_err();
    assert!(missing.to_string().contains("was not found"), "{missing}");
    assert_eq!(fs::read(&vpm).unwrap(), before);

    fs::create_dir_all(dest.join("Temp")).unwrap();
    fs::write(dest.join("Temp").join("UnityLockfile"), b"1").unwrap();
    let blocked =
        vcc_git_sync::packages::observe_resolve_with(&dest, "vcc-git-sync-missing-vrc-get")
            .unwrap_err();
    assert!(matches!(blocked, Error::UnityOpen { .. }), "{blocked}");
    fs::remove_file(dest.join("Temp").join("UnityLockfile")).unwrap();

    let script = tmp.path().join(if cfg!(windows) {
        "rewrite.cmd"
    } else {
        "rewrite.sh"
    });
    if cfg!(windows) {
        fs::write(
            &script,
            "@echo off\r\necho {\"rewritten\":true}> \"%~3\\Packages\\vpm-manifest.json\"\r\n",
        )
        .unwrap();
    } else {
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"rewritten\":true}' > \"$3/Packages/vpm-manifest.json\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }
    }
    let observed =
        vcc_git_sync::packages::observe_resolve_with(&dest, &script.display().to_string()).unwrap();
    assert!(observed.ran);
    assert_eq!(observed.exit_code, Some(0), "{}", observed.output);
    assert!(observed.vpm_manifest_changed, "{observed:?}");
    assert!(!observed.packages_lock_changed);
    assert!(observed.project.contains('/'));
    assert!(!observed.project.contains("\\\\?\\"));
}

#[test]
fn push_keeps_a_lock_this_install_already_holds() {
    let tmp = Temp::new();
    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let url = file_url(&bare);
    let dir = tmp.path().join("repo");
    write_project(&dir, "n\n");
    let repo = init_repository(&dir).unwrap();
    fs::write(dir.join("A.txt"), "a\n").unwrap();
    repo.commit_all("a").unwrap();
    let id = identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
    let held = repo.acquire_lock(&url, &id).unwrap();
    let pushed = repo.initial_push(&url, &id).unwrap();
    assert!(pushed.pushed);
    assert!(!pushed.released, "{pushed:?}");
    let still = repo.lock_status(&url).unwrap().expect("lock kept");
    assert_ne!(still.oid, held.oid);
    assert_eq!(pushed.lock_oid.as_deref(), Some(still.oid.as_str()));
    assert!(pushed.detail.contains(&still.oid), "{pushed:?}");
    assert_eq!(
        repo.remembered_lock_oid(&url).unwrap().as_deref(),
        Some(still.oid.as_str())
    );
    assert_eq!(still.body.unwrap().owner, id.owner);

    let bare2 = tmp.path().join("remote2.git");
    init_bare(&bare2);
    let fresh_dir = tmp.path().join("fresh");
    write_project(&fresh_dir, "n\n");
    let fresh = init_repository(&fresh_dir).unwrap();
    fs::write(fresh_dir.join("B.txt"), "b\n").unwrap();
    fresh.commit_all("b").unwrap();
    let once = fresh
        .initial_push(
            &file_url(&bare2),
            &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
        )
        .unwrap();
    assert!(once.released);
    let released_oid = once.lock_oid.clone().expect("released oid is shown");
    assert!(once.detail.contains(&released_oid), "{once:?}");
    assert!(git_stdout(&bare2, &["ls-remote", ".", "refs/vcc-git-sync/lock"]).is_empty());
}

#[test]
fn remote_history_keeps_a_lock_already_held() {
    let tmp = Temp::new();
    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let url = file_url(&bare);
    let a_dir = tmp.path().join("a");
    write_project(&a_dir, "a\n");
    let a = init_repository(&a_dir).unwrap();
    fs::write(a_dir.join("A.txt"), "a\n").unwrap();
    a.commit_all("a").unwrap();
    a.initial_push(&url, &identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"))
        .unwrap();

    let b_dir = tmp.path().join("b");
    write_project(&b_dir, "b\n");
    let b = init_repository(&b_dir).unwrap();
    fs::write(b_dir.join("B.txt"), "b\n").unwrap();
    b.commit_all("b").unwrap();
    let id = identity("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb");
    b.acquire_lock(&url, &id).unwrap();
    let err = b.initial_push(&url, &id).unwrap_err();
    assert!(matches!(err, Error::RemoteHistory { .. }), "{err}");
    let still = b.lock_status(&url).unwrap().expect("lock kept");
    assert_eq!(still.body.unwrap().owner, id.owner);
}

#[test]
fn lfs_restore_is_not_complete_from_a_listing_alone() {
    let tmp = Temp::new();
    let dir = tmp.path().join("repo");
    write_project(&dir, "n\n");
    let repo = init_repository(&dir).unwrap();
    fs::write(dir.join("A.txt"), "a\n").unwrap();
    repo.commit_all("a").unwrap();
    let report = repo.lfs_restore_status().unwrap();
    let lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !lfs {
        assert!(!report.lfs_available);
        assert!(!report.complete, "{report:?}");
        return;
    }
    assert!(report.complete, "{report:?}");
    assert!(!report.applicable);
    assert!(report.size_check_only);

    let png = dir.join("Assets").join("dot.png");
    fs::write(&png, b"\x89PNG\r\nnot-really").unwrap();
    repo.commit_all("png").unwrap();
    let tracked = repo.lfs_restore_status().unwrap();
    if tracked.checked == 0 {
        assert!(tracked.complete, "{tracked:?}");
        return;
    }
    assert!(tracked.fsck_ok, "{tracked:?}");
    assert!(tracked.complete, "{tracked:?}");
    assert!(!tracked.size_check_only, "{tracked:?}");
    assert!(tracked.oid_mismatches.is_empty(), "{tracked:?}");
    fs::write(
        &png,
        b"version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 4\n",
    )
    .unwrap();
    let broken = repo.lfs_restore_status().unwrap();
    assert!(!broken.complete, "{broken:?}");
    assert!(
        !broken.pointer_files.is_empty()
            || !broken.dirty_paths.is_empty()
            || !broken.size_mismatches.is_empty(),
        "{broken:?}"
    );
    assert!(broken.detail.contains("ls-files"));
}

/// A path marked `binary` (or `-diff`) still holds a text pointer blob, and
/// a user's `color.ui=always` must not hide it either: the LFS files of
/// `HEAD` are found from the blobs, not from attributes or coloured output.
#[test]
fn lfs_pointers_are_found_for_binary_marked_paths_and_with_forced_colour() {
    let lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !lfs {
        return;
    }
    let tmp = Temp::new();
    let dir = tmp.path().join("repo");
    write_project(&dir, "n\n");
    let repo = init_repository(&dir).unwrap();
    let attributes = dir.join(".gitattributes");
    let mut text = fs::read_to_string(&attributes).unwrap();
    text.push_str("\n*.png binary\n*.bin filter=lfs -diff -text\n");
    fs::write(&attributes, text).unwrap();
    git_stdout(&dir, &["config", "color.ui", "always"]);
    git_stdout(&dir, &["config", "diff.lfs.binary", "true"]);
    let assets = dir.join("Assets");
    fs::write(assets.join("dot.png"), b"\x89PNG\r\nnot-really").unwrap();
    fs::write(assets.join("blob.bin"), b"\x00\x01binary-bytes").unwrap();
    // A document that only mentions the pointer header is not a pointer.
    fs::write(
        assets.join("note.txt"),
        "see version https://git-lfs.github.com/spec/v1 for the format\n",
    )
    .unwrap();
    for (name, guid) in [("dot.png", 2), ("blob.bin", 3), ("note.txt", 4)] {
        fs::write(
            assets.join(format!("{name}.meta")),
            format!("fileFormatVersion: 2\nguid: 1111111111111111111111111111111{guid}\n"),
        )
        .unwrap();
    }
    repo.commit_all("lfs files with binary attributes").unwrap();
    let listed = git_stdout(&dir, &["lfs", "ls-files", "-n"]);
    let listed: Vec<&str> = listed.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(listed.len(), 2, "{listed:?}");

    let report = repo.lfs_restore_status().unwrap();
    assert!(report.applicable, "{report:?}");
    assert_eq!(report.checked, 2, "{report:?}");
    assert!(report.complete, "{report:?}");
    assert!(report.unreadable_pointers.is_empty(), "{report:?}");

    // Left as pointers in the worktree: the restore is not complete.
    for name in ["dot.png", "blob.bin"] {
        let blob = git_stdout(&dir, &["cat-file", "blob", &format!("HEAD:Assets/{name}")]);
        fs::write(assets.join(name), format!("{blob}\n")).unwrap();
    }
    let pointers = repo.lfs_restore_status().unwrap();
    assert!(!pointers.complete, "{pointers:?}");
    assert_eq!(pointers.pointer_files.len(), 2, "{pointers:?}");
}

fn package_index(dir: &Path) -> Vec<String> {
    git_stdout(dir, &["ls-files", "--", "Packages"])
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

const MANIFEST_PATHS: [&str; 3] = [
    "Packages/manifest.json",
    "Packages/packages-lock.json",
    "Packages/vpm-manifest.json",
];

fn assert_manifests_only(paths: &[String]) {
    assert_eq!(paths.len(), MANIFEST_PATHS.len(), "{paths:?}");
    for expected in MANIFEST_PATHS {
        assert!(
            paths.iter().any(|path| path == expected),
            "missing {expected} in {paths:?}"
        );
    }
}

#[test]
fn commit_of_vpm_packages_indexes_only_the_three_manifests() {
    let tmp = Temp::new();
    let dir = tmp.path().join("proj");
    write_project(&dir, "n\n");
    let repo = init_repository(&dir).unwrap();
    let packages = dir.join("Packages");
    write_package_json(
        &packages.join("com.vrchat.base"),
        "com.vrchat.base",
        "3.10.4",
    );
    write_package_json(
        &packages.join("com.vrchat.worlds"),
        "com.vrchat.worlds",
        "3.10.4",
    );
    write_package_json(
        &packages.join("com.custom.tools"),
        "com.custom.tools",
        "0.1.0",
    );
    write_package_json(
        &packages.join("com.local.edit"),
        "com.local.edit",
        "1.0.0-local",
    );
    fs::create_dir_all(packages.join("com.missing.lock")).unwrap();
    fs::write(packages.join("com.missing.lock").join("note.txt"), "kept\n").unwrap();
    fs::write(
        packages.join("vpm-manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"3.10.4"},"com.vrchat.worlds":{"version":"3.10.4"},"com.local.edit":{"version":"1.0.0"},"com.missing.lock":{"version":"0.1.0"}},"locked":{"com.vrchat.base":{"version":"3.10.4","dependencies":{},"url":"https://packages.example/base"},"com.vrchat.worlds":{"version":"3.10.4","dependencies":{"com.vrchat.base":"3.10.4"},"url":"https://packages.example/worlds"},"com.local.edit":{"version":"1.0.0","dependencies":{}},"com.missing.lock":{"version":"0.1.0","dependencies":{}}}}"#,
    )
    .unwrap();
    fs::write(
        packages.join("packages-lock.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"file:com.vrchat.base","depth":0,"source":"embedded","dependencies":{}},"com.vrchat.worlds":{"version":"file:com.vrchat.worlds","depth":0,"source":"embedded","dependencies":{}}}}"#,
    )
    .unwrap();
    fs::write(
        packages.join("manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":"3.10.4","com.vrchat.worlds":"3.10.4"}}"#,
    )
    .unwrap();

    let committed = repo.commit_all("snapshot").unwrap();
    assert!(committed.created);
    let files = package_index(&dir);
    for manifest in MANIFEST_PATHS {
        assert!(files.iter().any(|path| path == manifest), "{files:?}");
    }
    assert!(
        files
            .iter()
            .any(|path| path == "Packages/com.custom.tools/package.json"),
        "{files:?}"
    );
    assert!(
        files
            .iter()
            .any(|path| path == "Packages/com.custom.tools/Runtime/Marker.cs"),
        "{files:?}"
    );
    assert!(
        files
            .iter()
            .any(|path| path == "Packages/com.local.edit/package.json"),
        "{files:?}"
    );
    assert!(
        files
            .iter()
            .any(|path| path == "Packages/com.missing.lock/note.txt"),
        "{files:?}"
    );
    assert!(
        !files
            .iter()
            .any(|path| path.starts_with("Packages/com.vrchat.base/")
                || path.starts_with("Packages/com.vrchat.worlds/")),
        "{files:?}"
    );
    assert!(packages
        .join("com.vrchat.base")
        .join("Runtime")
        .join("Marker.cs")
        .is_file());
    assert!(packages
        .join("com.vrchat.worlds")
        .join("package.json")
        .is_file());
    if !vcc_git_sync::packages::classify_packages(&dir)
        .unwrap()
        .vrc_get_available
    {
        assert!(
            committed
                .warnings
                .iter()
                .any(|warning| warning.contains("vrc-get")),
            "{:?}",
            committed.warnings
        );
    }
    assert!(
        committed
            .warnings
            .iter()
            .any(|warning| warning.contains("com.local.edit") && warning.contains("一致しない")),
        "{:?}",
        committed.warnings
    );

    let only = tmp.path().join("manifests-only");
    write_project(&only, "n\n");
    let only_repo = init_repository(&only).unwrap();
    let only_packages = only.join("Packages");
    write_package_json(
        &only_packages.join("com.vrchat.base"),
        "com.vrchat.base",
        "3.10.4",
    );
    write_package_json(
        &only_packages.join("com.vrchat.worlds"),
        "com.vrchat.worlds",
        "3.10.4",
    );
    fs::copy(
        packages.join("vpm-manifest.json"),
        only_packages.join("vpm-manifest.json"),
    )
    .unwrap();
    fs::copy(
        packages.join("packages-lock.json"),
        only_packages.join("packages-lock.json"),
    )
    .unwrap();
    fs::copy(
        packages.join("manifest.json"),
        only_packages.join("manifest.json"),
    )
    .unwrap();
    only_repo.commit_all("manifests only").unwrap();
    assert_manifests_only(&package_index(&only));
    assert!(only_packages
        .join("com.vrchat.base")
        .join("package.json")
        .is_file());

    let wide = tmp.path().join("wide");
    write_project(&wide, "n\n");
    let wide_repo = init_repository(&wide).unwrap();
    let wide_packages = wide.join("Packages");
    write_package_json(
        &wide_packages.join("com.vrchat.base"),
        "com.vrchat.base",
        "3.10.4",
    );
    fs::write(
        wide_packages.join("vpm-manifest.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"3.10.4"}},"locked":{"com.vrchat.base":{"version":"3.10.4","dependencies":{},"url":"https://packages.example/base"}}}"#,
    )
    .unwrap();
    fs::write(
        wide_packages.join("packages-lock.json"),
        r#"{"dependencies":{"com.vrchat.base":{"version":"file:com.vrchat.base","depth":0,"source":"embedded","dependencies":{}}}}"#,
    )
    .unwrap();
    fs::write(wide_packages.join("manifest.json"), "{}\n").unwrap();
    wide_repo.commit_all_with("track bodies", true).unwrap();
    let wide_files = package_index(&wide);
    assert!(
        wide_files
            .iter()
            .any(|path| path == "Packages/com.vrchat.base/package.json"),
        "{wide_files:?}"
    );
    assert!(
        wide_files
            .iter()
            .any(|path| path == "Packages/com.vrchat.base/Runtime/Marker.cs"),
        "{wide_files:?}"
    );
    wide_repo.commit_all("back to manifests").unwrap();
    assert_manifests_only(&package_index(&wide));
    assert!(wide_packages
        .join("com.vrchat.base")
        .join("Runtime")
        .join("Marker.cs")
        .is_file());
}

#[test]
fn more_than_a_thousand_files_are_read_in_full() {
    let tmp = Temp::new();
    let dir = tmp.path().join("repo");
    write_project(&dir, "n\n");
    let repo = init_repository(&dir).unwrap();
    let lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    let ext = if lfs { "png" } else { "txt" };
    let bulk = dir.join("Assets").join("bulk");
    fs::create_dir_all(&bulk).unwrap();
    const COUNT: usize = 1001;
    for i in 0..COUNT {
        let name = format!("f{i:04}.{ext}");
        if i == 0 {
            fs::write(bulk.join(&name), vec![b'x'; 12_345]).unwrap();
        } else {
            fs::write(bulk.join(&name), format!("file-{i:04}\n")).unwrap();
        }
    }
    repo.commit_all("bulk").unwrap();
    if lfs {
        let report = repo.lfs_restore_status().unwrap();
        assert_eq!(report.checked, COUNT, "{report:?}");
        assert!(report.complete, "{report:?}");
        assert!(!report.size_check_only, "{report:?}");
        assert!(report.missing_files.is_empty(), "{report:?}");
        assert!(report.oid_mismatches.is_empty(), "{report:?}");
        let pointer = git_stdout(&dir, &["cat-file", "blob", "HEAD:Assets/bulk/f0000.png"]);
        assert!(
            pointer.contains("size 12345"),
            "exact pointer size must be 12345, not a rounded KB value: {pointer}"
        );
        let mut wrong = vec![b'x'; 12_345];
        wrong[0] = b'y';
        fs::write(bulk.join("f0000.png"), &wrong).unwrap();
        let broken = repo.lfs_restore_status().unwrap();
        assert!(!broken.complete, "{broken:?}");
        assert_eq!(broken.checked, COUNT, "{broken:?}");
        assert!(
            broken
                .oid_mismatches
                .iter()
                .any(|item| item.path.ends_with("f0000.png")),
            "{broken:?}"
        );
        fs::write(bulk.join("f0000.png"), vec![b'x'; 12_345]).unwrap();
    }
    for i in 0..COUNT {
        let path = bulk.join(format!("f{i:04}.{ext}"));
        let mut bytes = fs::read(&path).unwrap();
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();
    }
    let status = repo.status().unwrap();
    let lines: Vec<&str> = status
        .porcelain
        .lines()
        .filter(|line| line.contains("Assets/bulk/"))
        .collect();
    assert_eq!(
        lines.len(),
        COUNT,
        "porcelain was truncated:\n{}",
        status.porcelain
    );
    assert!(status.porcelain.contains("f0000"));
    assert!(status.porcelain.contains("f1000"));
    assert!(status.porcelain.len() > 4_000);
}

#[test]
fn legacy_hooks_path_is_cleared_when_the_sandbox_is_used() {
    let tmp = Temp::new();
    let source = tmp.path().join("src");
    write_project(&source, "n\n");
    let dest = tmp.path().join("copy");
    sandbox_copy(&source, Some(&dest)).unwrap();
    init_repository(&dest).unwrap();
    let git = dest.join(".git");
    let legacy = git.join("vcc-git-sync-no-hooks");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("pre-push"), "#!/bin/sh\nexit 1\n").unwrap();
    let mut config = fs::read_to_string(git.join("config")).unwrap();
    config.push_str(
        "\thooksPath = \\\\?\\C:\\vcc-git-sync-sandbox\\copy\\.git\\vcc-git-sync-no-hooks\n",
    );
    fs::write(git.join("config"), config).unwrap();

    require_sandbox(&dest).unwrap();
    let config = fs::read_to_string(git.join("config")).unwrap();
    assert!(
        !config.to_ascii_lowercase().contains("hookspath"),
        "{config}"
    );
    assert!(!legacy.exists());
    let active = git.join("hooks").join("pre-push");
    if active.is_file() {
        let text = fs::read_to_string(&active).unwrap();
        assert!(!text.contains("exit 1"), "{text}");
    }

    let bare = tmp.path().join("remote.git");
    init_bare(&bare);
    let repo = Repo::open(&dest).unwrap();
    fs::write(dest.join("A.txt"), "a\n").unwrap();
    repo.commit_all("a").unwrap();
    let id = identity("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
    let handle = repo.acquire_lock(&file_url(&bare), &id).unwrap();
    assert!(handle.oid.len() >= 40);
    repo.release_lock(&file_url(&bare), &id, &handle.oid)
        .unwrap();
}

fn check_ignore(dir: &Path, path: &str) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(["check-ignore", "-q", path])
        .status()
        .unwrap()
        .success()
}

fn names(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir).unwrap();
    for entry in entries.flatten() {
        out.push(entry.file_name().to_string_lossy().into_owned());
    }
    out.sort();
    out
}

/// Windows PowerShell 5.1 (`Set-Content -Encoding utf8`) and some editors
/// write a UTF-8 BOM. The package JSON files must still be read.
#[test]
fn package_json_files_with_a_utf8_bom_are_read() {
    let tmp = Temp::new();
    let dir = tmp.path().join("proj");
    write_project(&dir, "n\n");
    let packages = dir.join("Packages");
    let base = packages.join("com.vrchat.base");
    fs::create_dir_all(base.join("Runtime")).unwrap();
    fs::write(
        base.join("package.json"),
        "\u{feff}{\"name\":\"com.vrchat.base\",\"version\":\"3.10.4\"}\n",
    )
    .unwrap();
    fs::write(base.join("Runtime").join("Marker.cs"), "class Marker {}\n").unwrap();
    fs::write(
        packages.join("vpm-manifest.json"),
        "\u{feff}{\"dependencies\":{\"com.vrchat.base\":{\"version\":\"3.10.4\"}},\"locked\":{\"com.vrchat.base\":{\"version\":\"3.10.4\",\"dependencies\":{}}}}",
    )
    .unwrap();
    fs::write(
        packages.join("manifest.json"),
        "\u{feff}{\"dependencies\":{\"com.outside\":\"file:../outside\"}}",
    )
    .unwrap();

    let report = vcc_git_sync::packages::classify_packages(&dir).unwrap();
    assert_eq!(
        report.file_dependencies,
        vec!["com.outside -> file:../outside".to_string()]
    );
    assert_eq!(report.ignored_dirs, vec!["com.vrchat.base".to_string()]);
    assert!(report.tracked_dirs.is_empty(), "{:?}", report.tracked_dirs);
}

/// ALCOM's `settings.json` and a project's `ProjectVersion.txt` saved with a
/// UTF-8 BOM are still read, and the files are left byte for byte.
#[test]
fn alcom_settings_and_project_version_with_a_utf8_bom_are_read() {
    let tmp = Temp::new();
    let root = tmp.path().join("settings-bom");
    fs::create_dir_all(&root).unwrap();
    let settings = format!(
        "\u{feff}{}\r\n",
        r#"{"userProjects":["C:\\VRC\\FromSettings"]}"#
    );
    fs::write(root.join("settings.json"), &settings).unwrap();
    let project = tmp.path().join("ManualBom");
    write_project(&project, "manual\n");
    let version = project.join("ProjectSettings").join("ProjectVersion.txt");
    fs::write(&version, "\u{feff}m_EditorVersion: 2022.3.22f1\r\n").unwrap();

    let listed = list_projects(&ListOptions {
        root: root.clone(),
        manual: vec![project.clone()],
    })
    .unwrap();
    assert_eq!(
        listed.used_source.as_deref(),
        Some("settings.json"),
        "{:?}",
        listed.attempts
    );
    assert!(
        listed
            .projects
            .iter()
            .any(|p| p.path.contains("FromSettings")),
        "{:?}",
        listed.projects
    );
    let manual = listed
        .projects
        .iter()
        .find(|p| p.path.contains("ManualBom"))
        .unwrap();
    assert_eq!(
        manual.project_file_unity_version.as_deref(),
        Some("2022.3.22f1")
    );
    assert_eq!(
        fs::read(root.join("settings.json")).unwrap(),
        settings.as_bytes()
    );
}

/// A sandbox mark someone re-saved with a UTF-8 BOM still marks the copy.
#[test]
fn a_sandbox_mark_with_a_utf8_bom_is_still_a_sandbox() {
    let tmp = Temp::new();
    let source = tmp.path().join("Original");
    write_project(&source, "keep\n");
    let dest = tmp.path().join("OriginalCopy");
    let copy = sandbox_copy(&source, Some(&dest)).unwrap();
    let text = fs::read_to_string(&copy.mark_path).unwrap();
    fs::write(&copy.mark_path, format!("\u{feff}{text}")).unwrap();
    require_sandbox(&dest).unwrap();
}
