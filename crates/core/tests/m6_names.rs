// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Names that Windows or macOS see as one file (DESIGN §22, 2026-12-13),
//! against a local bare remote with two PCs.
//!
//! The case that started it: a project unpacked from a Mac zip had NFD
//! names, a Mac (`core.precomposeunicode`) added NFC copies next to them, and
//! Windows, which keeps both apart, got two files of each and stopped every
//! commit with `unicode-collision`. Unity then gave each copy's `.meta` a new
//! GUID. The repair must keep the recorded GUID and one copy, under NFC.
//!
//! NTFS keeps NFD and NFC apart but folds case, so the "one file under two
//! names" side is played with case on Windows. Nothing here writes outside
//! the temp directory.

// The repair tests run on Windows and Linux; the pull tests on Windows only.
// Elsewhere some helpers are left unused.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use unicode_normalization::UnicodeNormalization;
use vcc_git_sync::engine::{Engine, EngineOptions, NameChoice, NAME_REPAIR_MOVED_TEXT};
use vcc_git_sync::git_ops::init_repository;
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};

const ID_A: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const GUID_1: &str = "13c6c2c1bb4f6e54b8f1baa0f9549d19";
const GUID_2: &str = "33384cdb375a675488b5ff284eadecf4";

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
            "vcc-git-sync-m6n-{}-{nanos}-{n}",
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
    b: PathBuf,
}

impl World {
    /// PC-A sent `extra` (path, bytes) with the base project; PC-B is a clone.
    fn new(extra: &[(&str, &[u8])]) -> Self {
        let tmp = Temp::new();
        let bare = tmp.path.join("remote.git");
        assert!(Command::new("git")
            .args(["init", "--bare", "-b", "main"])
            .arg(&bare)
            .status()
            .unwrap()
            .success());
        let url = vcc_git_sync::pathsafe::file_url(&bare).unwrap();
        let source = tmp.path.join("source");
        write_project(&source);
        for (path, bytes) in extra {
            put(&source, path, bytes);
        }
        let a = tmp.path.join("pc-a");
        sandbox_copy(&source, Some(&a)).unwrap();
        init_repository(&a).unwrap();
        let world = Self {
            b: tmp.path.join("pc-b"),
            tmp,
            url,
            bare,
            a,
        };
        let first = world.a().push().unwrap();
        assert_eq!(first.phase, "synced", "{first:?}");
        world.clone_b();
        world
    }

    fn clone_b(&self) {
        let output = Command::new("git")
            .current_dir(&self.tmp.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["clone", &self.url, "pc-b"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        mark_existing_sandbox(&self.b, &self.bare).unwrap();
    }

    fn engine(&self, path: &Path, host: &str, id: &str) -> Engine {
        let options = EngineOptions::new(&self.url, id, host)
            .disk_margin_bytes(0)
            .vrc_get(self.tmp.path.join("missing-vrc-get").display().to_string())
            .engine_lock(true);
        Engine::open(path, options).unwrap()
    }

    fn a(&self) -> Engine {
        self.engine(&self.a, "pc-a", ID_A)
    }

    fn b(&self) -> Engine {
        self.engine(&self.b, "pc-b", ID_B)
    }

    /// What a Mac with `core.precomposeunicode` did: put `copy` in the index
    /// next to `of`, with the same blob, and send it (plain git, like the
    /// old engine's commit, which saw nothing wrong).
    fn a_sends_index_copy(&self, pairs: &[(&str, &str)]) {
        for (of, copy) in pairs {
            let blob = git_ok(&self.a, &["rev-parse", &format!("HEAD:{of}")]);
            git_ok(
                &self.a,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{blob},{copy}"),
                ],
            );
        }
        git_ok(&self.a, &["commit", "-q", "-m", "auto: mac copy"]);
        git_ok(&self.a, &["push", "-q", "origin", "main"]);
        // PC-A now has the copies on disk too (a missing one is left alone).
        git_ok(&self.a, &["checkout-index", "-a"]);
    }
}

fn write_project(dir: &Path) {
    let files: [(&str, &[u8]); 6] = [
        (
            "ProjectSettings/ProjectVersion.txt",
            b"m_EditorVersion: 2022.3.22f1\n",
        ),
        (
            "ProjectSettings/EditorSettings.asset",
            b"m_SerializationMode: 2\n",
        ),
        (
            "ProjectSettings/VersionControlSettings.asset",
            b"m_Mode: 1\n",
        ),
        ("Assets/note.txt", b"note\n"),
        (
            "Assets/note.txt.meta",
            b"guid: 00000000000000000000000000000001\n",
        ),
        ("Packages/vpm-manifest.json", b"{\"locked\":{}}\n"),
    ];
    for (path, bytes) in files {
        put(dir, path, bytes);
    }
}

fn put(dir: &Path, path: &str, bytes: &[u8]) {
    let full = dir.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, bytes).unwrap();
}

fn meta(guid: &str) -> Vec<u8> {
    format!("fileFormatVersion: 2\nguid: {guid}\nTextScriptImporter:\n").into_bytes()
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.quotepath=false"])
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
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

fn tracked(dir: &Path) -> Vec<String> {
    git_ok(dir, &["ls-files", "-z"])
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

fn guid_in(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap();
    text.lines()
        .find_map(|l| l.trim().strip_prefix("guid:"))
        .unwrap()
        .trim()
        .to_string()
}

/// `プリセット機能の使い方.png` as NFC and as NFD.
fn preset_names() -> (String, String) {
    let nfc = "Assets/Prefab/プリセット機能の使い方.png".to_string();
    let nfd: String = nfc.nfd().collect();
    assert_ne!(nfc, nfd);
    (nfc, nfd)
}

/// The case from the field: NFD file and `.meta` sent first, a Mac sent the
/// NFC spelling as a copy, Windows took in both, Unity gave the copy's
/// `.meta` a new GUID. The repair keeps one NFC file with the recorded GUID.
#[cfg(not(target_os = "macos"))]
#[test]
fn nfd_and_nfc_copies_become_one_nfc_file_with_the_recorded_guid() {
    let (nfc, nfd) = preset_names();
    let png: &[u8] = b"png-bytes";
    let nfd_meta = format!("{nfd}.meta");
    let nfc_meta = format!("{nfc}.meta");
    let world = World::new(&[
        (
            "Assets/Prefab.meta",
            &meta("0000000000000000000000000000000f"),
        ),
        (&nfd, png),
        (&nfd_meta, &meta(GUID_1)),
    ]);
    world.a_sends_index_copy(&[(&nfd, &nfc), (&nfd_meta, &nfc_meta)]);
    let pulled = world.b().pull().unwrap();
    assert!(pulled.integrity_blocking, "{pulled:?}");
    assert!(world.b.join(&nfc).is_file() && world.b.join(&nfd).is_file());
    // Unity: the copy's .meta gets a new GUID.
    fs::write(world.b.join(&nfc_meta), meta(GUID_2)).unwrap();
    let blocked = world.b().push();
    assert!(
        format!("{blocked:?}").contains("unicode-collision"),
        "{blocked:?}"
    );

    let plan = world.b().name_repair_plan().unwrap();
    assert!(plan.blocking.is_empty(), "{plan:?}");
    assert_eq!(plan.groups.len(), 1, "{plan:?}");
    let group = &plan.groups[0];
    assert_eq!(group.path, nfc);
    assert_eq!(group.kind, "unicode");
    assert!(group.same_content && !group.needs_choice, "{group:?}");
    let meta_plan = group.meta.as_ref().unwrap();
    assert_eq!(meta_plan.guid.as_deref(), Some(GUID_1));
    assert_eq!(meta_plan.guid_source, "head");

    let report = world.b().name_repair(&plan.fingerprint, &[]).unwrap();
    assert_eq!(report.outcome, "repaired", "{report:?}");
    assert!(report.commit.is_some());
    let backup = PathBuf::from(report.backup.clone().unwrap());
    assert!(backup.join(&nfd).is_file() || backup.join(&nfc).is_file());
    assert!(backup.join(&nfc_meta).is_file() && backup.join(&nfd_meta).is_file());

    let names = names_in(&world.b.join("Assets/Prefab"));
    assert_eq!(
        names,
        vec![
            "プリセット機能の使い方.png".to_string(),
            "プリセット機能の使い方.png.meta".to_string()
        ]
    );
    assert_eq!(fs::read(world.b.join(&nfc)).unwrap(), png);
    assert_eq!(guid_in(&world.b.join(&nfc_meta)), GUID_1);
    let files = tracked(&world.b);
    assert!(files.contains(&nfc) && files.contains(&nfc_meta));
    assert!(!files.contains(&nfd) && !files.contains(&nfd_meta));

    let pushed = world.b().push().unwrap();
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
    // PC-A, which keeps both names apart too, ends with the same one file.
    let pulled = world.a().pull().unwrap();
    assert_eq!(pulled.phase, "synced", "{pulled:?}");
    assert!(!world.a.join(&nfd).exists());
    assert_eq!(guid_in(&world.a.join(&nfc_meta)), GUID_1);
}

/// Different contents under the two spellings: nothing happens until the
/// user says which one stays, and the other one is copied aside.
#[cfg(not(target_os = "macos"))]
#[test]
fn different_contents_need_a_choice() {
    let (nfc, nfd) = preset_names();
    let world = World::new(&[
        (
            "Assets/Prefab.meta",
            &meta("0000000000000000000000000000000f"),
        ),
        (&nfd, b"from the zip"),
        (&format!("{nfd}.meta"), &meta(GUID_1)),
    ]);
    world.a_sends_index_copy(&[
        (&nfd, &nfc),
        (&format!("{nfd}.meta"), &format!("{nfc}.meta")),
    ]);
    world.b().pull().unwrap();
    fs::write(world.b.join(&nfc), b"edited on this PC").unwrap();

    let plan = world.b().name_repair_plan().unwrap();
    let group = &plan.groups[0];
    assert!(group.needs_choice && !group.same_content, "{group:?}");
    assert!(group.take.is_none());
    let err = world.b().name_repair(&plan.fingerprint, &[]).unwrap_err();
    assert!(err.to_string().contains("残す方を選んで"), "{err}");
    assert!(world.b.join(&nfd).is_file(), "nothing changed");

    let report = world
        .b()
        .name_repair(
            &plan.fingerprint,
            &[NameChoice {
                id: group.id.clone(),
                take: nfd.clone(),
            }],
        )
        .unwrap();
    assert_eq!(report.outcome, "repaired", "{report:?}");
    assert_eq!(fs::read(world.b.join(&nfc)).unwrap(), b"from the zip");
    let backup = PathBuf::from(report.backup.unwrap());
    assert_eq!(fs::read(backup.join(&nfc)).unwrap(), b"edited on this PC");
}

/// The plan is only good for the folder it was made on.
#[cfg(not(target_os = "macos"))]
#[test]
fn a_changed_folder_refuses_the_old_plan() {
    let (nfc, nfd) = preset_names();
    let world = World::new(&[
        (
            "Assets/Prefab.meta",
            &meta("0000000000000000000000000000000f"),
        ),
        (&nfd, b"same"),
        (&format!("{nfd}.meta"), &meta(GUID_1)),
    ]);
    world.a_sends_index_copy(&[
        (&nfd, &nfc),
        (&format!("{nfd}.meta"), &format!("{nfc}.meta")),
    ]);
    world.b().pull().unwrap();
    let plan = world.b().name_repair_plan().unwrap();
    fs::write(world.b.join(&nfc), b"changed after the plan").unwrap();
    let report = world.b().name_repair(&plan.fingerprint, &[]).unwrap();
    assert_eq!(report.outcome, "refused");
    assert_eq!(report.reason.as_deref(), Some(NAME_REPAIR_MOVED_TEXT));
    assert!(world.b.join(&nfd).is_file() && world.b.join(&nfc).is_file());
}

/// A PC where both names open one file (here: case on Windows) takes in a
/// commit that removes one spelling. Git unlinks the kept file with it; the
/// engine writes it back, so the next commit does not delete it.
#[cfg(windows)]
#[test]
fn pull_keeps_the_file_when_its_other_spelling_is_removed() {
    let world = World::new(&[
        ("Assets/Box.txt", b"box\n"),
        ("Assets/Box.txt.meta", &meta(GUID_1)),
    ]);
    world.a_sends_index_copy(&[
        ("Assets/Box.txt", "Assets/box.txt"),
        ("Assets/Box.txt.meta", "Assets/box.txt.meta"),
    ]);
    let pulled = world.b().pull().unwrap();
    assert_eq!(pulled.phase, "synced", "{pulled:?}");
    // PC-A drops the copy again (as the repair does).
    git_ok(
        &world.a,
        &[
            "rm",
            "-q",
            "--cached",
            "Assets/box.txt",
            "Assets/box.txt.meta",
        ],
    );
    git_ok(&world.a, &["commit", "-q", "-m", "auto: drop copy"]);
    git_ok(&world.a, &["push", "-q", "origin", "main"]);

    let pulled = world.b().pull().unwrap();
    assert!(world.b.join("Assets/Box.txt").is_file(), "{pulled:?}");
    assert!(world.b.join("Assets/Box.txt.meta").is_file());
    let status = git_ok(&world.b, &["status", "--porcelain"]);
    assert!(status.is_empty(), "nothing to commit: {status}");
    let pushed = world.b().push().unwrap();
    assert_eq!(pushed.phase, "synced", "{pushed:?}");
    assert!(tracked(&world.b).contains(&"Assets/Box.txt".to_string()));
}

/// A tracked file seen under another spelling of its name (macOS shows an
/// NFD file as NFC; here: case with `core.ignorecase=false`) is not added
/// as a new file.
#[cfg(windows)]
#[test]
fn a_file_seen_under_another_spelling_is_not_added() {
    let world = World::new(&[
        ("Assets/Box.txt", b"box\n"),
        ("Assets/Box.txt.meta", &meta(GUID_1)),
    ]);
    // Like macOS: `lstat("Box.txt")` finds `BOX.txt` (Git for Windows' own
    // directory cache would report it deleted instead).
    git_ok(&world.a, &["config", "core.ignorecase", "false"]);
    git_ok(&world.a, &["config", "core.fscache", "false"]);
    // Rename on disk only, by case: the index keeps `Box.txt`.
    fs::rename(world.a.join("Assets/Box.txt"), world.a.join("Assets/tmp")).unwrap();
    fs::rename(world.a.join("Assets/tmp"), world.a.join("Assets/BOX.txt")).unwrap();
    fs::write(world.a.join("Assets/note.txt"), "note 2\n").unwrap();
    let pushed = world.a().push().unwrap();
    let status = git_ok(
        &world.a,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    );
    let exclude = fs::read_to_string(world.a.join(".git/info/exclude")).unwrap_or_default();
    assert_eq!(
        pushed.phase, "synced",
        "{pushed:?}\nstatus: {status}\nexclude: {exclude}"
    );
    let files = tracked(&world.a);
    assert!(files.contains(&"Assets/Box.txt".to_string()), "{files:?}");
    assert!(!files.contains(&"Assets/BOX.txt".to_string()), "{files:?}");
}

/// A spelling that cannot be removed (another program holds it open) stops
/// the repair in its second unit. The folder goes back to how it was,
/// the first unit included, and nothing is committed.
#[cfg(windows)]
#[test]
fn a_failure_partway_puts_the_folder_back() {
    use std::os::windows::fs::OpenOptionsExt;

    let first: String = "Assets/A/グラデーション.png".to_string();
    let second: String = "Assets/B/プリセット.png".to_string();
    let first_nfd: String = first.nfd().collect();
    let second_nfd: String = second.nfd().collect();
    let (first_meta, second_meta) = (format!("{first}.meta"), format!("{second}.meta"));
    let (first_nfd_meta, second_nfd_meta) =
        (format!("{first_nfd}.meta"), format!("{second_nfd}.meta"));
    let world = World::new(&[
        ("Assets/A.meta", &meta("0000000000000000000000000000000a")),
        ("Assets/B.meta", &meta("0000000000000000000000000000000b")),
        (&first_nfd, b"first"),
        (&first_nfd_meta, &meta(GUID_1)),
        (&second_nfd, b"second"),
        (&second_nfd_meta, &meta(GUID_2)),
    ]);
    world.a_sends_index_copy(&[
        (&first_nfd, &first),
        (&first_nfd_meta, &first_meta),
        (&second_nfd, &second),
        (&second_nfd_meta, &second_meta),
    ]);
    // Both spellings on disk, as Windows keeps them after taking in the copy.
    put(&world.a, &first, b"first");
    put(&world.a, &first_meta, &meta(GUID_1));
    put(&world.a, &second, b"second");
    put(&world.a, &second_meta, &meta(GUID_2));
    let head = git_ok(&world.a, &["rev-parse", "HEAD"]);
    let before_a = names_in(&world.a.join("Assets/A"));
    let before_b = names_in(&world.a.join("Assets/B"));
    assert_eq!(before_a.len(), 4, "{before_a:?}");

    let plan = world.a().name_repair_plan().unwrap();
    assert_eq!(plan.groups.len(), 2, "{plan:?}");
    // Readable (so it can be copied aside), but not deletable.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ
        .open(world.a.join(&second_nfd))
        .unwrap();
    let err = world.a().name_repair(&plan.fingerprint, &[]).unwrap_err();
    assert!(err.to_string().contains("元に戻しました"), "{err}");
    drop(held);
    // It stopped at the removal (the copy aside was made), inside the unit.
    let copied = fs::read_dir(world.a.join(".git/vcc-git-sync/name-repair"))
        .unwrap()
        .any(|stamp| stamp.unwrap().path().join(&second_nfd).is_file());
    assert!(copied, "{err}");

    assert_eq!(git_ok(&world.a, &["rev-parse", "HEAD"]), head);
    assert_eq!(names_in(&world.a.join("Assets/A")), before_a);
    assert_eq!(names_in(&world.a.join("Assets/B")), before_b);
    for (path, bytes) in [
        (&first, &b"first"[..]),
        (&first_nfd, b"first"),
        (&second, b"second"),
        (&second_nfd, b"second"),
    ] {
        assert_eq!(fs::read(world.a.join(path)).unwrap(), bytes, "{path}");
    }
    let status = git_ok(&world.a, &["status", "--porcelain"]);
    assert!(status.is_empty(), "{status}");

    // Once the file is free, a new plan goes through.
    let plan = world.a().name_repair_plan().unwrap();
    let report = world.a().name_repair(&plan.fingerprint, &[]).unwrap();
    assert_eq!(report.outcome, "repaired", "{report:?}");
    assert_eq!(
        names_in(&world.a.join("Assets/B")),
        vec!["プリセット.png", "プリセット.png.meta"]
    );
    assert_eq!(guid_in(&world.a.join(&second_meta)), GUID_2);
}

/// Windows opens `A.png` and `a.png` as one file, but the record holds
/// different contents under each. The one that leaves the record is copied
/// aside from the record, and the plan says so.
#[cfg(windows)]
#[test]
fn a_twin_with_other_recorded_contents_is_kept_as_a_copy() {
    let world = World::new(&[
        ("Assets/Tex.meta", &meta("0000000000000000000000000000000c")),
        ("Assets/Tex/A.png", b"upper"),
        ("Assets/Tex/A.png.meta", &meta(GUID_1)),
    ]);
    let output = Command::new("git")
        .current_dir(&world.a)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(b"lower")?;
            child.wait_with_output()
        })
        .unwrap();
    let blob = String::from_utf8_lossy(&output.stdout).trim().to_string();
    git_ok(
        &world.a,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},Assets/Tex/a.png"),
        ],
    );
    git_ok(&world.a, &["commit", "-q", "-m", "auto: case copy"]);

    let plan = world.a().name_repair_plan().unwrap();
    assert_eq!(plan.groups.len(), 1, "{plan:?}");
    let group = &plan.groups[0];
    assert_eq!(group.path, "Assets/Tex/A.png");
    assert!(!group.needs_choice, "{group:?}");
    assert!(
        plan.notes
            .iter()
            .any(|n| n.contains("Assets/Tex/a.png") && n.contains("中身が違います")),
        "{plan:?}"
    );

    let report = world.a().name_repair(&plan.fingerprint, &[]).unwrap();
    assert_eq!(report.outcome, "repaired", "{report:?}");
    let backup = PathBuf::from(report.backup.expect("a copy of the recorded contents"));
    let short: String = blob.chars().take(12).collect();
    let copy = backup.join(format!("Assets/Tex/a.png.recorded-{short}"));
    assert_eq!(fs::read(&copy).unwrap(), b"lower");
    let files = tracked(&world.a);
    assert!(files.contains(&"Assets/Tex/A.png".to_string()), "{files:?}");
    assert!(
        !files.contains(&"Assets/Tex/a.png".to_string()),
        "{files:?}"
    );
    assert_eq!(
        fs::read(world.a.join("Assets/Tex/A.png")).unwrap(),
        b"upper"
    );
}

/// By hand, on a real project (reads only): `VGS_REAL_PROJECT=<folder>`
/// prints what the repair would do. With `VGS_REAL_COPY=<empty folder>` it
/// clones the project there (LFS left as pointers), copies the files the
/// plan names from the real folder over the clone, and runs the repair on
/// the clone only. Nothing is sent; the real folder is only read.
#[test]
#[ignore]
fn real_project_by_hand() {
    let Some(real) = std::env::var_os("VGS_REAL_PROJECT").map(PathBuf::from) else {
        return;
    };
    let options = |url: &str| {
        EngineOptions::new(url, ID_A, "pc-check")
            .disk_margin_bytes(0)
            .engine_lock(true)
    };
    let url = git_ok(&real, &["remote", "get-url", "origin"]);
    let plan = Engine::open(&real, options(&url))
        .unwrap()
        .name_repair_plan()
        .unwrap();
    println!("{}", serde_json::to_string_pretty(&plan).unwrap());
    let Some(copy) = std::env::var_os("VGS_REAL_COPY").map(PathBuf::from) else {
        return;
    };
    let output = Command::new("git")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["-c", "core.longpaths=true", "clone", "-q"])
        .arg(&real)
        .arg(&copy)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    git_ok(&copy, &["config", "core.longpaths", "true"]);
    let bare_like = real.join(".git");
    mark_existing_sandbox(&copy, &bare_like).unwrap();
    let mut touched: Vec<String> = Vec::new();
    for group in &plan.groups {
        touched.extend(group.candidates.iter().map(|c| c.path.clone()));
        if let Some(meta) = &group.meta {
            touched.extend(meta.candidates.iter().map(|c| c.path.clone()));
        }
    }
    for rename in &plan.renames {
        touched.push(rename.from.clone());
    }
    for path in &touched {
        let from = real.join(path);
        let to = copy.join(path);
        if from.is_file() {
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(&from, &to).unwrap();
        } else if to.exists() {
            fs::remove_file(&to).unwrap();
        }
    }
    let engine = Engine::open(&copy, options(&url)).unwrap();
    let copy_plan = engine.name_repair_plan().unwrap();
    println!("copy plan groups: {}", copy_plan.groups.len());
    let report = engine.name_repair(&copy_plan.fingerprint, &[]).unwrap();
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    println!(
        "{}",
        git_ok(&copy, &["show", "--stat", "--format=%s", "HEAD"])
    );
    println!("{}", git_ok(&copy, &["status", "--porcelain"]));
}
