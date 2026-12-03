// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Going back to an earlier state (DESIGN §22, 2026-12-02), against a local
//! bare remote with two PCs.
//!
//! A restore must never lose a state: `main` on the server only moves
//! forward, the state just before the restore is committed and sent first,
//! and a refused or failed restore leaves the worktree as it was (or says
//! how to continue). Network loss is a remote URL that does not exist, a
//! server that refuses `main` is a bare-repo `update` hook, and Unity is the
//! engine probe. Nothing here writes outside the temp directory.

mod common;

use std::fs;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use vcc_git_sync::engine::{
    Engine, EngineOptions, EngineReport, UnityProbe, RESTORE_HEAD_MOVED_TEXT,
    RESTORE_SERVER_MOVED_TEXT,
};
use vcc_git_sync::git_ops::{init_repository, LockIdentity, Repo};
use vcc_git_sync::sandbox::{mark_existing_sandbox, sandbox_copy};
use vcc_git_sync::Error;

const ID_A: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const PNG_1: &[u8] = b"png-bytes-for-restore-version-001";
const PNG_2: &[u8] = b"png-bytes-for-restore-version-002-longer";
const PIC: &str = "Assets/Textures/pic.png";
const CUBE: &str = "Assets/Prefabs/cube.prefab";

const HOOK: &str = r#"#!/bin/sh
ref="$1"
if [ "$ref" = "refs/heads/main" ] && { [ -f "$GIT_DIR/fail-main" ] || [ -f "./fail-main" ]; }; then
  echo "could not read from remote repository" >&2
  exit 1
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
            "vcc-git-sync-m5r-{}-{nanos}-{n}",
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
    /// PC-A has pushed the first state (`v1`), and PC-B is a clone of it.
    fn pushed() -> Self {
        static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
        let template = TEMPLATE.get_or_init(|| {
            common::build_template("m5r", |root| {
                let world = ManuallyDrop::new(Self::create(Temp {
                    path: root.to_path_buf(),
                }));
                let first = world.engine(&world.a, "pc-a", ID_A).push().unwrap();
                assert_eq!(first.phase, "synced", "{first:?}");
                assert!(remote_lock(&world.url).is_none());
                world.clone_b();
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
        let b = tmp.path.join("pc-b");
        Self {
            tmp,
            url,
            bare,
            a,
            b,
        }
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
            "clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        mark_existing_sandbox(&self.b, &self.bare).unwrap();
    }

    fn missing_vrc(&self) -> PathBuf {
        self.tmp.path.join("missing-vrc-get")
    }

    fn options(&self, url: &str, host: &str, id: &str) -> EngineOptions {
        EngineOptions::new(url, id, host)
            .disk_margin_bytes(0)
            .vrc_get(self.missing_vrc().display().to_string())
            .engine_lock(true)
    }

    fn engine(&self, path: &Path, host: &str, id: &str) -> Engine {
        Engine::open(path, self.options(&self.url, host, id)).unwrap()
    }

    fn a(&self) -> Engine {
        self.engine(&self.a, "pc-a", ID_A)
    }

    fn b(&self) -> Engine {
        self.engine(&self.b, "pc-b", ID_B)
    }

    /// On PC-A: edit the note, delete the prefab and its `.meta`, replace
    /// the LFS picture, and send it. Returns `(v1, v2)`.
    fn second_state(&self) -> (String, String) {
        let v1 = rev(&self.a, "HEAD");
        fs::write(self.a.join("Assets/note.txt"), "note v2\n").unwrap();
        fs::remove_file(self.a.join(CUBE)).unwrap();
        fs::remove_file(self.a.join(format!("{CUBE}.meta"))).unwrap();
        fs::write(self.a.join(PIC), PNG_2).unwrap();
        let pushed = self.a().push().unwrap();
        assert_eq!(pushed.phase, "synced", "{pushed:?}");
        let v2 = rev(&self.a, "HEAD");
        assert_ne!(v1, v2);
        (v1, v2)
    }

    /// On PC-B: take in what the server has, add `Assets/<name>` with its
    /// `.meta`, and send it. Returns the server's new `main`.
    fn b_sends(&self, name: &str) -> String {
        let pulled = self.b().pull().unwrap();
        assert_eq!(pulled.phase, "synced", "{pulled:?}");
        let assets = self.b.join("Assets");
        fs::write(assets.join(name), "from pc-b\n").unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!("guid: {name}\n"),
        )
        .unwrap();
        let pushed = self.b().push().unwrap();
        assert_eq!(pushed.phase, "synced", "{pushed:?}");
        let head = rev(&self.b, "HEAD");
        assert_eq!(bare_main(&self.bare), head);
        head
    }
}

fn write_project(dir: &Path) {
    for sub in [
        "Assets/Textures",
        "Assets/Prefabs",
        "ProjectSettings",
        "Packages",
    ] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let files: [(&str, &[u8]); 12] = [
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
        ("Assets/note.txt.meta", b"guid: note\n"),
        ("Assets/Textures.meta", b"guid: textures\n"),
        (PIC, PNG_1),
        ("Assets/Textures/pic.png.meta", b"guid: pic\n"),
        ("Assets/Prefabs.meta", b"guid: prefabs\n"),
        (CUBE, b"cube v1\n"),
        ("Assets/Prefabs/cube.prefab.meta", b"guid: cube\n"),
        ("Packages/vpm-manifest.json", b"{\"locked\":{}}\n"),
    ];
    for (path, bytes) in files {
        fs::write(dir.join(path), bytes).unwrap();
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

fn bare_main(bare: &Path) -> String {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["rev-parse", "refs/heads/main"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn is_ancestor(dir: &Path, older: &str, newer: &str) -> bool {
    git(dir, &["merge-base", "--is-ancestor", older, newer])
        .status
        .success()
}

fn remote_lock(url: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["ls-remote", url, "refs/vcc-git-sync/lock"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then(|| text.split_whitespace().next().unwrap().to_string())
}

fn journal(dir: &Path) -> PathBuf {
    dir.join(".git").join("vcc-git-sync").join("journal.json")
}

fn read(dir: &Path, path: &str) -> Vec<u8> {
    fs::read(dir.join(path)).unwrap()
}

fn has_message(report: &EngineReport, needle: &str) -> bool {
    report
        .messages
        .iter()
        .any(|message| message.contains(needle))
}

fn lfs_oid(dir: &Path, spec: &str) -> String {
    let pointer = git_ok(dir, &["cat-file", "blob", spec]);
    pointer
        .lines()
        .find_map(|line| line.trim().strip_prefix("oid sha256:"))
        .unwrap_or_else(|| panic!("no oid in {pointer}"))
        .trim()
        .to_string()
}

fn lfs_object(root: &Path, oid: &str) -> PathBuf {
    root.join("lfs")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid)
}

fn paths(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn history_lists_time_pc_and_files_page_by_page() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let history = world.a().history(0, 20).unwrap();
    assert_eq!(history.entries.len(), 2, "{history:?}");
    assert_eq!(history.next_skip, None);
    assert_eq!(history.unsent, 0);
    let top = &history.entries[0];
    assert_eq!(top.id, v2);
    assert_eq!(top.short_id, &v2[..7]);
    assert_eq!(top.host, "pc-a");
    assert_eq!(top.kind, "auto");
    assert!(top.current && top.sent, "{top:?}");
    assert_eq!((top.added, top.modified, top.deleted), (0, 2, 2), "{top:?}");
    // Files before their .meta, so the prefab is shown, not only its .meta.
    let shown: Vec<&str> = top.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        shown[..3],
        ["Assets/Prefabs/cube.prefab", PIC, "Assets/note.txt"][..]
    );
    assert_eq!(top.files[0].kind, "削除");
    // Local time with its offset, and the short form for a list.
    let at = &top.committed_at;
    assert_eq!(at.len(), 25, "{at}");
    assert!(matches!(&at[19..20], "+" | "-"), "{at}");
    assert_eq!(top.time, format!("{} {}", &at[..10], &at[11..16]));
    assert!(top.committed_utc.ends_with('Z'));
    assert_eq!(history.entries[1].id, v1);
    assert!(!history.entries[1].current);

    let page = world.a().history(0, 1).unwrap();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.next_skip, Some(1));
    let rest = world.a().history(1, 1).unwrap();
    assert_eq!(rest.entries[0].id, v1);
    assert_eq!(rest.next_skip, None);

    // A commit made on this PC and not sent yet is marked.
    fs::write(world.a.join("Assets/note.txt"), "local only\n").unwrap();
    Repo::open(&world.a)
        .unwrap()
        .commit_all("hand-made")
        .unwrap();
    let local = world.a().history(0, 20).unwrap();
    assert_eq!(local.unsent, 1);
    assert!(!local.entries[0].sent);
    assert_eq!(local.entries[0].kind, "other");
    assert_eq!(local.entries[0].host, "");
    assert!(local.entries[1].sent);
}

#[test]
fn show_lists_what_comes_back_and_writes_nothing() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let plan = world.a().restore_plan(&v1[..8], &[]).unwrap();
    assert!(plan.whole);
    assert_eq!(plan.target.id, v1);
    assert!(plan.blocking.is_empty(), "{plan:?}");
    let listed: Vec<(&str, &str)> = plan
        .changes
        .iter()
        .map(|c| (c.path.as_str(), c.change.as_str()))
        .collect();
    assert_eq!(
        listed,
        vec![
            ("Assets/Prefabs/cube.prefab", "増える"),
            ("Assets/Prefabs/cube.prefab.meta", "増える"),
            (PIC, "変わる"),
            ("Assets/note.txt", "変わる"),
        ]
    );
    assert_eq!((plan.appear, plan.disappear, plan.change), (2, 0, 2));
    assert_eq!(plan.uncommitted, vec!["Assets/note.txt".to_string()]);
    assert!(plan
        .notes
        .iter()
        .any(|n| n.contains("戻す前に commit して送ります")));

    // A preview through restore() is the same plan and changes nothing either.
    let preview = world.a().restore(&v1, &[], false).unwrap();
    assert_eq!(preview.outcome, "preview");
    assert_eq!(preview.plan.changes, plan.changes);
    assert_eq!(rev(&world.a, "HEAD"), v2);
    assert_eq!(read(&world.a, "Assets/note.txt"), b"unsaved\n");
    assert!(!world.a.join(CUBE).exists());
    assert!(!journal(&world.a).exists());
    assert_eq!(bare_main(&world.bare), v2);

    // One file: its .meta comes along.
    let one = world.a().restore_plan(&v1, &paths(&[CUBE])).unwrap();
    assert!(!one.whole);
    assert_eq!(
        one.selected,
        paths(&[CUBE, "Assets/Prefabs/cube.prefab.meta"])
    );
    assert_eq!(one.changes.len(), 2);

    // Something that is not in the history of main.
    let err = world.a().restore_plan("0123456789abcdef", &[]).unwrap_err();
    assert!(err.to_string().contains("見つかりません"), "{err}");
}

#[test]
fn whole_restore_reaches_the_other_pc_and_can_itself_be_undone() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let restored = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    let report = &restored.report;
    assert_eq!(report.phase, "synced", "{report:?}");
    assert!(report.pushed && report.lfs_checked_out, "{report:?}");
    assert_eq!(restored.before.as_deref(), Some(v2.as_str()));
    let commit = restored.commit.clone().unwrap();
    assert_eq!(rev(&world.a, "HEAD"), commit);
    assert_eq!(bare_main(&world.bare), commit);
    // History is not rewritten: the new commit sits on top of v2.
    assert_eq!(rev(&world.a, "HEAD^"), v2);
    assert_eq!(git_ok(&world.a, &["rev-list", "--count", "HEAD"]), "3");
    assert_eq!(
        rev(&world.a, "HEAD^{tree}"),
        rev(&world.a, &format!("{v1}^{{tree}}"))
    );
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note\n");
    assert_eq!(read(&world.a, CUBE), b"cube v1\n");
    assert_eq!(read(&world.a, PIC), PNG_1);
    assert!(remote_lock(&world.url).is_none(), "temporary lock was kept");
    assert!(!journal(&world.a).exists());

    // PC-B gets it with an ordinary pull, LFS contents included.
    let pulled = world.b().pull().unwrap();
    assert_eq!(pulled.phase, "synced", "{pulled:?}");
    assert_eq!(rev(&world.b, "HEAD"), commit);
    assert_eq!(read(&world.b, PIC), PNG_1);
    assert_eq!(read(&world.b, CUBE), b"cube v1\n");
    let history = world.b().history(0, 5).unwrap();
    let top = &history.entries[0];
    assert_eq!(top.kind, "restore");
    assert_eq!(top.host, "pc-a");
    assert_eq!(top.restored_from.as_deref(), Some(v1.as_str()));

    // The restore can be undone the same way, from the other PC.
    let undone = world.b().restore(&v2, &[], true).unwrap();
    assert_eq!(undone.outcome, "restored", "{undone:?}");
    assert_eq!(undone.report.phase, "synced", "{:?}", undone.report);
    assert_eq!(read(&world.b, PIC), PNG_2);
    assert_eq!(read(&world.b, "Assets/note.txt"), b"note v2\n");
    assert!(!world.b.join(CUBE).exists());
    let back = world.a().pull().unwrap();
    assert_eq!(back.phase, "synced", "{back:?}");
    assert_eq!(read(&world.a, PIC), PNG_2);
    assert!(!world.a.join(CUBE).exists());
    let main = bare_main(&world.bare);
    for state in [&v1, &v2, &commit] {
        assert!(is_ancestor(&world.a, state, &main), "{state} lost");
    }
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn restoring_one_prefab_brings_its_meta_and_its_folder_meta() {
    let world = World::pushed();
    let v1 = rev(&world.a, "HEAD");
    fs::remove_dir_all(world.a.join("Assets/Prefabs")).unwrap();
    fs::remove_file(world.a.join("Assets/Prefabs.meta")).unwrap();
    fs::write(world.a.join("Assets/note.txt"), "note v2\n").unwrap();
    assert_eq!(world.a().push().unwrap().phase, "synced");
    let v2 = rev(&world.a, "HEAD");

    // A Windows-style path is accepted.
    let restored = world
        .a()
        .restore(&v1, &paths(&["Assets\\Prefabs\\cube.prefab"]), true)
        .unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert_eq!(
        restored.plan.selected,
        paths(&[
            "Assets/Prefabs.meta",
            CUBE,
            "Assets/Prefabs/cube.prefab.meta"
        ])
    );
    assert_eq!(read(&world.a, CUBE), b"cube v1\n");
    assert_eq!(read(&world.a, "Assets/Prefabs.meta"), b"guid: prefabs\n");
    assert_eq!(
        read(&world.a, "Assets/Prefabs/cube.prefab.meta"),
        b"guid: cube\n"
    );
    // Everything else keeps the newer state.
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note v2\n");
    assert_eq!(rev(&world.a, "HEAD^"), v2);
    assert_eq!(bare_main(&world.bare), rev(&world.a, "HEAD"));
    let changed = git_ok(&world.a, &["diff", "--name-only", &v2, "HEAD"]);
    assert_eq!(
        changed.lines().collect::<Vec<_>>(),
        vec![
            "Assets/Prefabs.meta",
            "Assets/Prefabs/cube.prefab",
            "Assets/Prefabs/cube.prefab.meta"
        ]
    );
}

#[test]
fn a_restore_that_would_leave_a_file_without_meta_is_refused() {
    let world = World::pushed();
    // A commit made by hand (not by the app) has a prefab without .meta.
    fs::write(world.a.join("Assets/raw.prefab"), "raw\n").unwrap();
    git_ok(&world.a, &["add", "Assets/raw.prefab"]);
    git_ok(
        &world.a,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-m",
            "hand-made",
        ],
    );
    let with_raw = rev(&world.a, "HEAD");
    git_ok(&world.a, &["rm", "-q", "Assets/raw.prefab"]);
    git_ok(
        &world.a,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-m",
            "hand-made removal",
        ],
    );
    assert_eq!(world.a().push().unwrap().phase, "synced");
    let head = rev(&world.a, "HEAD");

    let plan = world
        .a()
        .restore_plan(&with_raw, &paths(&["Assets/raw.prefab"]))
        .unwrap();
    assert!(
        plan.blocking
            .iter()
            .any(|b| b.contains(".meta が無くなります")),
        "{plan:?}"
    );
    let err = world
        .a()
        .restore(&with_raw, &paths(&["Assets/raw.prefab"]), true)
        .unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert!(err.to_string().contains("Assets/raw.prefab"), "{err}");
    assert_eq!(rev(&world.a, "HEAD"), head);
    assert!(!world.a.join("Assets/raw.prefab").exists());
    assert_eq!(bare_main(&world.bare), head);
}

#[test]
fn uncommitted_work_is_committed_and_sent_before_going_back() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let restored = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert!(restored.report.committed);
    let before = restored.before.clone().unwrap();
    assert_ne!(before, v2, "the unsaved edit must be a commit of its own");
    assert_eq!(rev(&world.a, "HEAD^"), before);
    assert_eq!(rev(&world.a, &format!("{before}^")), v2);
    assert_eq!(
        git_ok(&world.a, &["show", &format!("{before}:Assets/note.txt")]),
        "unsaved"
    );
    assert!(is_ancestor(&world.a, &before, &bare_main(&world.bare)));
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note\n");
}

#[test]
fn unity_open_changes_nothing() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let probe: UnityProbe = Arc::new(|_step: &str| true);
    let engine = Engine::open(
        &world.a,
        world.options(&world.url, "pc-a", ID_A).unity_probe(probe),
    )
    .unwrap();
    let err = engine.restore(&v1, &[], true).unwrap_err();
    assert!(matches!(err, Error::UnityOpen { .. }), "{err}");
    assert_eq!(rev(&world.a, "HEAD"), v2);
    assert_eq!(read(&world.a, "Assets/note.txt"), b"unsaved\n");
    assert_eq!(bare_main(&world.bare), v2);
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn another_pcs_lock_refuses_after_keeping_the_edit_as_a_local_commit() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let held = Repo::open(&world.b)
        .unwrap()
        .acquire_lock(&world.url, &LockIdentity::new(ID_B, "pc-b"))
        .unwrap();
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let refused = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert_eq!(refused.report.phase, "locked", "{:?}", refused.report);
    assert!(
        has_message(&refused.report, "ほかの PC が使用中"),
        "{refused:?}"
    );
    assert!(refused.commit.is_none());
    // The edit is a local commit now, still on disk, and not sent.
    assert_eq!(read(&world.a, "Assets/note.txt"), b"unsaved\n");
    assert_eq!(rev(&world.a, "HEAD^"), v2);
    assert_eq!(bare_main(&world.bare), v2);
    assert!(!world.a.join(CUBE).exists());
    assert_eq!(remote_lock(&world.url), Some(held.oid));
}

#[test]
fn offline_refuses_and_keeps_the_edit() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let missing = vcc_git_sync::pathsafe::file_url(&world.tmp.path.join("missing.git")).unwrap();
    git_ok(&world.a, &["remote", "set-url", "origin", &missing]);
    let engine = Engine::open(&world.a, world.options(&missing, "pc-a", ID_A)).unwrap();
    let refused = engine.restore(&v1, &[], true).unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert_eq!(refused.report.phase, "offline", "{:?}", refused.report);
    assert!(
        has_message(&refused.report, "サーバーに届かない"),
        "{refused:?}"
    );
    assert_eq!(read(&world.a, "Assets/note.txt"), b"unsaved\n");
    assert_eq!(rev(&world.a, "HEAD^"), v2, "the edit is kept as a commit");
    assert_eq!(bare_main(&world.bare), v2);

    // Back online, the same restore goes through and sends the edit first.
    git_ok(&world.a, &["remote", "set-url", "origin", &world.url]);
    let restored = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert_eq!(rev(&world.a, "HEAD^^"), v2);
}

#[test]
fn an_lfs_object_that_cannot_be_fetched_changes_nothing() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let old = lfs_oid(&world.a, &format!("{v1}:{PIC}"));
    for store in [world.bare.clone(), world.a.join(".git")] {
        let object = lfs_object(&store, &old);
        assert!(object.is_file(), "{}", object.display());
        fs::remove_file(&object).unwrap();
    }
    let refused = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert!(
        has_message(&refused.report, "LFS のファイルを取れなかった"),
        "{refused:?}"
    );
    assert_eq!(rev(&world.a, "HEAD"), v2);
    assert_eq!(read(&world.a, PIC), PNG_2);
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note v2\n");
    assert!(!world.a.join(CUBE).exists());
    assert_eq!(bare_main(&world.bare), v2);
    assert!(remote_lock(&world.url).is_none(), "temporary lock was kept");
    assert!(!journal(&world.a).exists());
}

#[test]
fn a_send_that_fails_after_the_restore_says_how_to_continue() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let hooks = world.bare.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("update");
    fs::write(&hook, HOOK).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&hook).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook, perms).unwrap();
    }
    let status = Command::new("git")
        .arg("--git-dir")
        .arg(&world.bare)
        .args(["config", "core.hooksPath"])
        .arg(&hooks)
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(world.bare.join("fail-main"), "").unwrap();

    let restored = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(
        restored.report.phase, "pending-push",
        "{:?}",
        restored.report
    );
    assert!(!restored.report.pushed);
    let commit = restored.commit.clone().unwrap();
    assert_eq!(rev(&world.a, "HEAD"), commit);
    assert_eq!(read(&world.a, PIC), PNG_1);
    assert_eq!(bare_main(&world.bare), v2);
    // The status says what is left: the restore is waiting to be sent.
    let status = world.a().status().unwrap();
    assert_eq!(status.phase, "pending-push", "{status:?}");

    fs::remove_file(world.bare.join("fail-main")).unwrap();
    let sent = world.a().push().unwrap();
    assert_eq!(sent.phase, "synced", "{sent:?}");
    assert_eq!(bare_main(&world.bare), commit);
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn an_untracked_file_in_the_way_is_not_overwritten() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    // An ignored, untracked file now sits where the old prefab was. Git would
    // overwrite it silently, so the restore must stop first.
    let exclude = world.a.join(".git").join("info").join("exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    fs::write(&exclude, format!("{CUBE}\n")).unwrap();
    fs::write(world.a.join(CUBE), "local, not tracked\n").unwrap();
    let plan = world.a().restore_plan(&v1, &[]).unwrap();
    assert!(
        plan.blocking
            .iter()
            .any(|b| b.contains("追跡していないファイル")),
        "{plan:?}"
    );
    let err = world.a().restore(&v1, &[], true).unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "{err}");
    assert_eq!(read(&world.a, CUBE), b"local, not tracked\n");
    assert_eq!(rev(&world.a, "HEAD"), v2);
    assert_eq!(bare_main(&world.bare), v2);

    // Only the note can still be restored.
    let note = world
        .a()
        .restore(&v1, &paths(&["Assets/note.txt"]), true)
        .unwrap();
    assert_eq!(note.outcome, "restored", "{note:?}");
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note\n");
    assert_eq!(read(&world.a, CUBE), b"local, not tracked\n");
}

// A screen shows a plan, the user confirms, and the restore runs with the
// plan's `head` (DESIGN §22, 2026-12-03). Another PC can send commits in
// between; the restore must not go back over them without showing them.

#[test]
fn a_restore_expecting_the_viewed_head_refuses_what_another_pc_sent_since() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let viewed = world.a().restore_plan(&v1, &[]).unwrap();
    assert_eq!(viewed.head.as_deref(), Some(v2.as_str()));
    assert_eq!(
        (viewed.appear, viewed.disappear, viewed.change),
        (2, 0, 2),
        "{viewed:?}"
    );
    // PC-B sends a new file after PC-A looked.
    let from_b = world.b_sends("fromb.txt");

    let refused = world.a().restore_expecting(&v1, &[], &v2).unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert!(
        has_message(&refused.report, RESTORE_SERVER_MOVED_TEXT),
        "{refused:?}"
    );
    assert!(refused.commit.is_none());
    assert_eq!(refused.before.as_deref(), Some(from_b.as_str()));
    // PC-B's commit was taken in as by any pull, and nothing was undone.
    assert_eq!(rev(&world.a, "HEAD"), from_b);
    assert_eq!(bare_main(&world.bare), from_b, "no restore commit was sent");
    assert_eq!(read(&world.a, "Assets/fromb.txt"), b"from pc-b\n");
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note v2\n");
    assert_eq!(read(&world.a, PIC), PNG_2);
    assert!(!world.a.join(CUBE).exists());
    assert!(remote_lock(&world.url).is_none());
    assert!(!journal(&world.a).exists());
    // The same confirmation again: HEAD has moved, so nothing is done.
    let again = world.a().restore_expecting(&v1, &[], &v2).unwrap();
    assert_eq!(again.outcome, "refused", "{again:?}");
    assert!(
        has_message(&again.report, RESTORE_HEAD_MOVED_TEXT),
        "{again:?}"
    );
    assert_eq!(rev(&world.a, "HEAD"), from_b);

    // Looked at again, the plan shows PC-B's file going away too, and the
    // restore does exactly that plan.
    let fresh = world.a().restore_plan(&v1, &[]).unwrap();
    assert_eq!(fresh.head.as_deref(), Some(from_b.as_str()));
    assert_eq!(
        (fresh.appear, fresh.disappear, fresh.change),
        (2, 2, 2),
        "{fresh:?}"
    );
    let restored = world.a().restore_expecting(&v1, &[], &from_b).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert_eq!(restored.plan.changes, fresh.changes);
    assert_eq!(
        (
            restored.plan.appear,
            restored.plan.disappear,
            restored.plan.change
        ),
        (fresh.appear, fresh.disappear, fresh.change)
    );
    assert_eq!(restored.before.as_deref(), Some(from_b.as_str()));
    let commit = restored.commit.clone().unwrap();
    assert_eq!(bare_main(&world.bare), commit);
    assert_eq!(rev(&world.a, "HEAD^"), from_b);
    assert!(!world.a.join("Assets/fromb.txt").exists());
    assert_eq!(read(&world.a, CUBE), b"cube v1\n");
    assert_eq!(read(&world.a, PIC), PNG_1);
    assert!(remote_lock(&world.url).is_none());
}

#[test]
fn a_restore_expecting_sends_this_pcs_own_work_without_refusing() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    // A commit not sent yet, and an edit not committed yet. The plan lists
    // the edit; both are this PC's own and go out before the restore.
    fs::write(world.a.join("Assets/extra.txt"), "extra\n").unwrap();
    fs::write(world.a.join("Assets/extra.txt.meta"), "guid: extra\n").unwrap();
    Repo::open(&world.a)
        .unwrap()
        .commit_all("hand-made")
        .unwrap();
    let unsent = rev(&world.a, "HEAD");
    assert_eq!(rev(&world.a, "HEAD^"), v2);
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let viewed = world.a().restore_plan(&v1, &[]).unwrap();
    assert_eq!(viewed.head.as_deref(), Some(unsent.as_str()));
    assert_eq!(viewed.uncommitted, paths(&["Assets/note.txt"]));

    let restored = world.a().restore_expecting(&v1, &[], &unsent).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert!(restored.report.committed);
    // The edit became a commit of its own on top of the unsent one, and
    // both reached the server before the restore commit.
    let before = restored.before.clone().unwrap();
    assert_eq!(rev(&world.a, &format!("{before}^")), unsent);
    assert_eq!(
        git_ok(&world.a, &["show", &format!("{before}:Assets/note.txt")]),
        "unsaved"
    );
    let commit = restored.commit.clone().unwrap();
    assert_eq!(rev(&world.a, "HEAD^"), before);
    assert_eq!(bare_main(&world.bare), commit);
    assert_eq!(read(&world.a, "Assets/note.txt"), b"note\n");
    assert!(!world.a.join("Assets/extra.txt").exists());
    assert_eq!(read(&world.a, CUBE), b"cube v1\n");
}

#[test]
fn a_restore_expecting_a_head_that_moved_since_does_nothing() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let viewed = world.a().restore_plan(&v1, &[]).unwrap();
    assert_eq!(viewed.head.as_deref(), Some(v2.as_str()));
    // After the view: a commit on PC-A, an edit not committed yet, and a
    // commit from PC-B on the server.
    fs::write(
        world.a.join("Assets/note.txt"),
        "committed after the view\n",
    )
    .unwrap();
    Repo::open(&world.a)
        .unwrap()
        .commit_all("hand-made")
        .unwrap();
    let moved = rev(&world.a, "HEAD");
    fs::write(world.a.join("Assets/note.txt"), "unsaved\n").unwrap();
    let from_b = world.b_sends("fromb.txt");

    let refused = world.a().restore_expecting(&v1, &[], &v2).unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert!(
        has_message(&refused.report, RESTORE_HEAD_MOVED_TEXT),
        "{refused:?}"
    );
    assert!(refused.commit.is_none());
    assert!(refused.report.steps.is_empty(), "{:?}", refused.report);
    assert!(!refused.report.committed);
    assert_eq!(refused.before.as_deref(), Some(moved.as_str()));
    // Nothing was committed, fetched or sent.
    assert_eq!(rev(&world.a, "HEAD"), moved);
    assert_eq!(
        rev(&world.a, "refs/remotes/origin/main"),
        v2,
        "the server was not asked"
    );
    assert_eq!(read(&world.a, "Assets/note.txt"), b"unsaved\n");
    assert_eq!(
        git_ok(&world.a, &["status", "--porcelain"]),
        "M Assets/note.txt"
    );
    assert!(!world.a.join("Assets/fromb.txt").exists());
    assert_eq!(bare_main(&world.bare), from_b);
    assert!(remote_lock(&world.url).is_none());
    assert!(!journal(&world.a).exists());

    // An id that is not a full commit id is an error, also before anything.
    let err = world.a().restore_expecting(&v1, &[], &v2[..7]).unwrap_err();
    assert!(err.to_string().contains("戻していません"), "{err}");
    assert_eq!(rev(&world.a, "HEAD"), moved);
    assert_eq!(rev(&world.a, "refs/remotes/origin/main"), v2);
}

#[test]
fn a_partial_restore_expecting_is_refused_by_any_commit_sent_since() {
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let only = paths(&[CUBE]);
    let viewed = world.a().restore_plan(&v1, &only).unwrap();
    assert_eq!(viewed.head.as_deref(), Some(v2.as_str()));
    // PC-B's file is outside the chosen paths. The rule is the same as for
    // the whole project: the server had something the plan was not made on.
    let from_b = world.b_sends("fromb.txt");
    let refused = world.a().restore_expecting(&v1, &only, &v2).unwrap();
    assert_eq!(refused.outcome, "refused", "{refused:?}");
    assert!(
        has_message(&refused.report, RESTORE_SERVER_MOVED_TEXT),
        "{refused:?}"
    );
    assert!(!world.a.join(CUBE).exists());
    assert_eq!(rev(&world.a, "HEAD"), from_b);
    assert_eq!(bare_main(&world.bare), from_b);

    let fresh = world.a().restore_plan(&v1, &only).unwrap();
    assert_eq!(fresh.changes, viewed.changes);
    let restored = world.a().restore_expecting(&v1, &only, &from_b).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert_eq!(read(&world.a, CUBE), b"cube v1\n");
    assert_eq!(read(&world.a, "Assets/fromb.txt"), b"from pc-b\n");
    assert_eq!(bare_main(&world.bare), restored.commit.unwrap());
}

#[test]
fn a_plain_restore_still_goes_back_over_what_its_own_sync_took_in() {
    // The behaviour of restore() (and AppService::restore_apply), unchanged:
    // it plans again after the sync, so commits the sync took in are undone
    // too although the plan shown before did not list them. Nothing is lost:
    // they stay in the history, and `before` names the state to go back to.
    let world = World::pushed();
    let (v1, v2) = world.second_state();
    let viewed = world.a().restore_plan(&v1, &[]).unwrap();
    assert_eq!(viewed.head.as_deref(), Some(v2.as_str()));
    assert_eq!(viewed.disappear, 0, "{viewed:?}");
    let from_b = world.b_sends("fromb.txt");

    let restored = world.a().restore(&v1, &[], true).unwrap();
    assert_eq!(restored.outcome, "restored", "{restored:?}");
    assert_eq!(restored.report.phase, "synced", "{:?}", restored.report);
    assert_eq!(restored.plan.head.as_deref(), Some(from_b.as_str()));
    assert_eq!(restored.plan.disappear, 2, "{:?}", restored.plan);
    assert_eq!(restored.before.as_deref(), Some(from_b.as_str()));
    assert!(!world.a.join("Assets/fromb.txt").exists());
    let main = bare_main(&world.bare);
    assert_eq!(Some(main.clone()), restored.commit);
    assert!(
        is_ancestor(&world.a, &from_b, &main),
        "PC-B's commit is kept"
    );
}
