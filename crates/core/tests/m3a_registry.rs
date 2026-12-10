// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use vcc_git_sync::pathsafe::git_posix_path;
use vcc_git_sync::registry::{
    add_manual, default_config_path, list_registry, registry_options, remove_config, set_enabled,
    RegistryOptions,
};
use vcc_git_sync::sandbox::{sandbox_mark_path, SandboxMark};
use vcc_git_sync::snapshot::sha256_file;

const ORIGIN: &str = "file:///sandbox-origin/avatar.git";
const SECRET: &str = "secret-token";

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
            "vcc-git-sync-m3a-{}-{nanos}-{n}",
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

fn options(tmp: &Path) -> RegistryOptions {
    RegistryOptions {
        config_path: tmp.join("config.toml"),
        vcc_root: tmp.join("vcc"),
    }
}

fn write_unity(dir: &Path) {
    fs::create_dir_all(dir.join("Assets")).unwrap();
    fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
    fs::write(
        dir.join("ProjectSettings").join("ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    fs::write(dir.join("Assets").join("note.txt"), "keep\n").unwrap();
}

fn write_git(dir: &Path, head: &str, origin: Option<&str>) {
    let git = dir.join(".git");
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("HEAD"), format!("{head}\n")).unwrap();
    let mut config = String::from("[core]\n\trepositoryformatversion = 0\n");
    if let Some(url) = origin {
        config.push_str("[remote \"origin\"]\n");
        config.push_str(&format!("\turl = {url}\n"));
    }
    fs::write(git.join("config"), config).unwrap();
}

fn mark_sandbox(dest: &Path, source: &Path) {
    fs::create_dir_all(source).unwrap();
    let mark = SandboxMark {
        source: git_posix_path(source).unwrap(),
        dest: git_posix_path(dest).unwrap(),
        created_at: "2026-11-04T00:00:00Z".to_string(),
        excluded: Vec::new(),
        files_copied: 0,
        skipped_symlinks: Vec::new(),
        kind: None,
    };
    fs::write(
        sandbox_mark_path(dest).unwrap(),
        serde_json::to_string_pretty(&mark).unwrap(),
    )
    .unwrap();
}

fn ready_repo(tmp: &Path, name: &str) -> PathBuf {
    let project = tmp.join(name);
    write_unity(&project);
    write_git(&project, "ref: refs/heads/main", Some(ORIGIN));
    mark_sandbox(&project, &tmp.join(format!("{name}-source")));
    project
}

fn write_db(vcc: &Path, rows: &[(&Path, i64)]) {
    let dir = vcc.join("vrc-get");
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("vrc-get.db");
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
        );",
    )
    .unwrap();
    for (path, valid) in rows {
        conn.execute(
            "INSERT INTO projects VALUES (?1, 'Avatar', 8, ?2, '2022.3.22f1', 1730678523, 0)",
            rusqlite::params![path.display().to_string(), valid],
        )
        .unwrap();
    }
}

fn db_path(vcc: &Path) -> PathBuf {
    vcc.join("vrc-get").join("vrc-get.db")
}

fn sidecars(vcc: &Path) -> bool {
    let dir = vcc.join("vrc-get");
    ["vrc-get.db-wal", "vrc-get.db-shm", "vrc-get.db-journal"]
        .iter()
        .any(|name| dir.join(name).exists())
}

fn fingerprint(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            out.push((rel, b"symlink".to_vec()));
        } else if meta.is_dir() {
            walk(base, &path, out);
        } else {
            out.push((rel, fs::read(&path).unwrap()));
        }
    }
}

fn row<'a>(
    report: &'a vcc_git_sync::registry::RegistryReport,
    project: &Path,
) -> &'a vcc_git_sync::registry::ProjectRow {
    report
        .projects
        .iter()
        .find(|item| {
            item.path == project.display().to_string()
                || vcc_git_sync::pathsafe::same_path(project, Path::new(&item.path))
                    .unwrap_or(false)
        })
        .unwrap_or_else(|| panic!("missing {}", project.display()))
}

#[test]
fn default_config_path_is_outside_the_alcom_database() {
    let explicit = registry_options(Some(Path::new("cfg.toml")), Some(Path::new("vcc")));
    assert_eq!(explicit.config_path, PathBuf::from("cfg.toml"));
    assert_eq!(explicit.vcc_root, PathBuf::from("vcc"));
    let path = default_config_path();
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("config.toml")
    );
    assert_eq!(
        path.parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str()),
        Some("vcc-git-sync")
    );
    let text = path.to_string_lossy().to_ascii_lowercase();
    assert!(!text.contains("vrchatcreatorcompanion"));
    assert!(!text.contains("vrc-get.db"));
}

#[test]
fn listing_an_alcom_project_does_not_write_config_or_the_database() {
    let tmp = Temp::new();
    let project = tmp.path().join("avatar");
    write_unity(&project);
    let opts = options(tmp.path());
    let gone = tmp.path().join("gone");
    write_db(&opts.vcc_root, &[(&project, 1_i64), (&gone, 0_i64)]);
    let before = sha256_file(&db_path(&opts.vcc_root)).unwrap();
    let report = list_registry(&opts).unwrap();
    assert_eq!(sha256_file(&db_path(&opts.vcc_root)).unwrap(), before);
    assert!(!sidecars(&opts.vcc_root));
    assert!(!opts.config_path.exists());
    assert!(report.message.contains("vrc-get.db"));
    assert_eq!(report.tray.label, "停止中");
    assert!(!report.tray.label.contains("同期済み"));
    assert!(!report.tray.detail.contains("同期済み"));
    let listed = row(&report, &project);
    assert_eq!(listed.registration, "unmanaged");
    assert!(!listed.stored);
    assert!(!listed.enabled);
    assert!(!listed.switch_enabled);
    assert!(!listed.can_disable);
    // A real ALCOM folder is offered "start sync here" (an explicit
    // operation, 2026-12-02) and "copy, then import the copy". Listing it
    // starts nothing: the switch cannot just turn on, and nothing is written.
    assert_eq!(
        listed.list_label,
        "未同期（この場所で同期を始めるか、コピーを作って取り込めます）"
    );
    assert!(!listed.list_label.contains("スイッチで開始"));
    assert_eq!(listed.onboard, "copy");
    assert!(listed.in_place);
    assert!(!listed.real_project);
    assert!(listed.switch_reason.contains("この場所で同期を始める"));
    assert!(listed.switch_reason.contains("コピーを作って取り込む"));
    assert!(!project.join(".git").exists());
    let err = set_enabled(&opts, &project, true).unwrap_err();
    assert!(err.to_string().contains("この場所で同期を始める"), "{err}");
    assert!(!opts.config_path.exists());
    assert!(!project.join(".git").exists());
    let record = report
        .projects
        .iter()
        .find(|item| item.record_only)
        .unwrap();
    assert!(!record.switch_enabled);
    assert!(record.list_label.contains("記録のみ"));
    assert!(!record.stored);
}

#[test]
fn unreadable_database_keeps_manual_projects_and_creates_no_sidecars() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    let dir = opts.vcc_root.join("vrc-get");
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("vrc-get.db");
    fs::write(&db, b"this is not sqlite").unwrap();
    let before = sha256_file(&db).unwrap();
    let project = ready_repo(tmp.path(), "manual-avatar");
    let added = add_manual(&opts, &project).unwrap();
    assert!(added.changed);
    assert!(added.message.contains("オフ"));
    assert_eq!(sha256_file(&db).unwrap(), before);
    assert!(!sidecars(&opts.vcc_root));
    let report = list_registry(&opts).unwrap();
    assert!(report.message.contains("手動追加は使えます"));
    let listed = row(&report, &project);
    assert_eq!(listed.source, "manual");
    assert_eq!(listed.source_label, "手動");
    assert!(!listed.enabled);
    assert_eq!(
        fs::read(project.join("Assets").join("note.txt")).unwrap(),
        b"keep\n"
    );
    assert!(!project.join(".git").join("index").exists());
}

#[test]
fn unsafe_targets_cannot_be_enabled_and_nothing_is_created() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();

    let plain = tmp.path().join("plain");
    write_unity(&plain);
    mark_sandbox(&plain, &tmp.path().join("plain-source"));
    let master = tmp.path().join("master");
    write_unity(&master);
    write_git(&master, "ref: refs/heads/master", Some(ORIGIN));
    mark_sandbox(&master, &tmp.path().join("master-source"));
    let no_origin = tmp.path().join("no-origin");
    write_unity(&no_origin);
    write_git(&no_origin, "ref: refs/heads/main", None);
    mark_sandbox(&no_origin, &tmp.path().join("no-origin-source"));
    let secret = tmp.path().join("secret");
    write_unity(&secret);
    let url = format!("https://user:{SECRET}@example.invalid/avatar.git");
    write_git(&secret, "ref: refs/heads/main", Some(&url));
    mark_sandbox(&secret, &tmp.path().join("secret-source"));
    let real = tmp.path().join("real");
    write_unity(&real);
    write_git(&real, "ref: refs/heads/main", Some(ORIGIN));
    let locked = ready_repo(tmp.path(), "locked");
    fs::write(locked.join(".git").join("index.lock"), b"busy").unwrap();
    let unity = ready_repo(tmp.path(), "unity");
    fs::create_dir_all(unity.join("Temp")).unwrap();
    fs::write(unity.join("Temp").join("UnityLockfile"), b"open").unwrap();
    write_db(
        &opts.vcc_root,
        &[
            (&plain, 1_i64),
            (&master, 1_i64),
            (&no_origin, 1_i64),
            (&secret, 1_i64),
            (&real, 1_i64),
            (&locked, 1_i64),
            (&unity, 1_i64),
        ],
    );

    // The flag alone never imports: set_enabled refuses and points at the
    // import, and nothing is created (M4 runs only through onboard::onboard).
    let before = fingerprint(&plain);
    let err = set_enabled(&opts, &plain, true).unwrap_err();
    assert!(err.to_string().contains("取り込み"), "{err}");
    assert!(!plain.join(".git").exists());
    assert_eq!(fingerprint(&plain), before);
    assert!(!opts.config_path.exists());
    let listed = list_registry(&opts).unwrap();
    assert_eq!(row(&listed, &plain).onboard, "onboard");
    assert_eq!(row(&listed, &no_origin).onboard, "onboard");
    assert_eq!(row(&listed, &master).onboard, "");

    let head = fs::read(master.join(".git").join("HEAD")).unwrap();
    let err = set_enabled(&opts, &master, true).unwrap_err();
    assert!(err.to_string().contains("main"), "{err}");
    assert_eq!(fs::read(master.join(".git").join("HEAD")).unwrap(), head);

    let err = set_enabled(&opts, &no_origin, true).unwrap_err();
    assert!(err.to_string().contains("取り込み"), "{err}");
    assert!(!opts.config_path.exists());

    let err = set_enabled(&opts, &secret, true).unwrap_err();
    assert!(err.to_string().contains("認証情報"), "{err}");
    assert!(!err.to_string().contains(SECRET));
    assert!(!opts.config_path.exists());
    assert!(fs::read_to_string(secret.join(".git").join("config"))
        .unwrap()
        .contains(SECRET));

    // A real folder that is already a Git repository with an origin, where
    // sync was never started in place, stays off.
    let err = set_enabled(&opts, &real, true).unwrap_err();
    assert!(err.to_string().contains("この場所で同期を始める"), "{err}");
    assert!(!opts.config_path.exists());
    let listed = list_registry(&opts).unwrap();
    assert!(
        !row(&listed, &real).in_place,
        "an existing .git is not adopted"
    );
    assert!(!row(&listed, &real).real_project);

    let err = set_enabled(&opts, &locked, true).unwrap_err();
    assert!(err.to_string().contains("途中"), "{err}");
    assert_eq!(
        fs::read(locked.join(".git").join("index.lock")).unwrap(),
        b"busy"
    );
    assert!(!opts.config_path.exists());

    let err = set_enabled(&opts, &unity, true).unwrap_err();
    assert!(err.to_string().contains("Unity"), "{err}");
    assert!(unity.join("Temp").join("UnityLockfile").is_file());

    let off = set_enabled(&opts, &plain, false).unwrap();
    assert!(!off.changed);
    assert!(!opts.config_path.exists());

    let report = list_registry(&opts).unwrap();
    for project in [&plain, &master, &no_origin, &secret, &real, &locked, &unity] {
        let listed = row(&report, project);
        assert!(
            !listed.list_label.contains("スイッチで開始"),
            "{} {}",
            project.display(),
            listed.list_label
        );
        assert!(!listed.switch_enabled, "{}", project.display());
    }
}

#[test]
fn git_config_backslashes_are_stored_once() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let project = tmp.path().join("avatar");
    write_unity(&project);
    write_git(&project, "ref: refs/heads/main", None);
    // Git writes one backslash as two characters. The TOML value must keep one.
    fs::write(
        project.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = C:\\\\vcc-git-sync-sandbox\\\\m3a\\\\origin.git\n",
    )
    .unwrap();
    mark_sandbox(&project, &tmp.path().join("avatar-source"));
    write_db(&opts.vcc_root, &[(&project, 1_i64)]);
    set_enabled(&opts, &project, true).unwrap();
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    let once = "remote = \"C:\\\\vcc-git-sync-sandbox\\\\m3a\\\\origin.git\"";
    assert!(saved.contains(once), "{saved}");
    assert!(!saved.contains("C:\\\\\\\\alcom"), "{saved}");
    let report = list_registry(&opts).unwrap();
    let listed = row(&report, &project);
    assert_eq!(
        listed.remote.as_deref(),
        Some(r"C:\vcc-git-sync-sandbox\m3a\origin.git")
    );

    let quoted = tmp.path().join("quoted");
    write_unity(&quoted);
    write_git(&quoted, "ref: refs/heads/main", None);
    fs::write(
        quoted.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = \"C:\\\\alcom\\\\quoted.git\"\n",
    )
    .unwrap();
    mark_sandbox(&quoted, &tmp.path().join("quoted-source"));
    fs::remove_file(db_path(&opts.vcc_root)).unwrap();
    write_db(&opts.vcc_root, &[(&project, 1_i64), (&quoted, 1_i64)]);
    set_enabled(&opts, &quoted, true).unwrap();
    let report = list_registry(&opts).unwrap();
    let listed = row(&report, &quoted);
    assert_eq!(listed.remote.as_deref(), Some(r"C:\alcom\quoted.git"));
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(
        saved.contains("remote = \"C:\\\\alcom\\\\quoted.git\""),
        "{saved}"
    );
    assert!(!saved.contains("C:\\\\\\\\alcom"), "{saved}");
}

fn write_origin(project: &Path, raw_value: &str) {
    fs::write(
        project.join(".git").join("config"),
        format!("[remote \"origin\"]\n\turl = {raw_value}\n"),
    )
    .unwrap();
}

fn git_reads_origin(project: &Path) -> String {
    let out = Command::new("git")
        .arg("config")
        .arg("--file")
        .arg(project.join(".git").join("config"))
        .args(["--get", "remote.origin.url"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{project:?} {out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_string()
}

#[test]
fn origin_values_match_what_git_reads_after_a_toml_round_trip() {
    const VALUES: &[&str] = &[
        "'backup.git'",
        "it's/a'b.git",
        "'a'b'.git",
        "'x # y'",
        r"C:\\alcom\\origin.git",
        r#""C:\\alcom\\quoted.git""#,
        r#""x#y.git""#,
        r#""x;y.git""#,
        "plain.git # note",
        "plain.git ; it's a note",
        r#""quoted.git" # note"#,
        "a b.git",
        r#"pre"fix  sp"ace.git"#,
        r#"q\"uo\"te.git"#,
        r#""tail.git ""#,
    ];
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let mut projects = Vec::new();
    for (index, value) in VALUES.iter().enumerate() {
        let project = tmp.path().join(format!("project-{index}"));
        write_unity(&project);
        write_git(&project, "ref: refs/heads/main", None);
        write_origin(&project, value);
        mark_sandbox(&project, &tmp.path().join(format!("source-{index}")));
        projects.push(project);
    }
    let rows: Vec<(&Path, i64)> = projects.iter().map(|p| (p.as_path(), 1_i64)).collect();
    write_db(&opts.vcc_root, &rows);

    for (project, value) in projects.iter().zip(VALUES) {
        let expected = git_reads_origin(project);
        let report = list_registry(&opts).unwrap();
        let listed = row(&report, project);
        assert_eq!(listed.remote.as_deref(), Some(expected.as_str()), "{value}");
        assert!(listed.switch_enabled, "{value}");

        set_enabled(&opts, project, true).unwrap();
        set_enabled(&opts, project, false).unwrap();
        let report = list_registry(&opts).unwrap();
        let listed = row(&report, project);
        assert_eq!(listed.remote.as_deref(), Some(expected.as_str()), "{value}");
    }
}

#[test]
fn origin_values_git_rejects_or_that_hold_a_token_stay_off() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let values = [
        r#""open.git"#.to_string(),
        r"bad\q.git".to_string(),
        r"continues\".to_string(),
        r#""tab\there.git""#.to_string(),
        format!("\"https://user:{SECRET}@example.invalid/a.git\""),
        format!("'https://user:{SECRET}@example.invalid/a.git'"),
    ];
    let mut projects = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let project = tmp.path().join(format!("project-{index}"));
        write_unity(&project);
        write_git(&project, "ref: refs/heads/main", None);
        write_origin(&project, value);
        mark_sandbox(&project, &tmp.path().join(format!("source-{index}")));
        projects.push(project);
    }
    let rows: Vec<(&Path, i64)> = projects.iter().map(|p| (p.as_path(), 1_i64)).collect();
    write_db(&opts.vcc_root, &rows);

    let report = list_registry(&opts).unwrap();
    for (project, value) in projects.iter().zip(&values) {
        let listed = row(&report, project);
        assert!(!listed.repo_ready, "{value}");
        assert!(!listed.switch_enabled, "{value}");
        assert_eq!(listed.remote, None, "{value}");
        assert!(set_enabled(&opts, project, true).is_err(), "{value}");
    }
    assert!(!opts.config_path.exists());
}

#[test]
fn enabling_replaces_a_remote_that_was_stored_twice_escaped() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let project = tmp.path().join("avatar");
    write_unity(&project);
    write_git(&project, "ref: refs/heads/main", None);
    write_origin(&project, r"C:\\alcom\\origin.git");
    mark_sandbox(&project, &tmp.path().join("avatar-source"));
    write_db(&opts.vcc_root, &[(&project, 1_i64)]);
    fs::write(
        &opts.config_path,
        format!(
            "[[project]]\npath = \"{}\"\nenabled = false\nsource = \"alcom\"\nremote = \"C:\\\\\\\\alcom\\\\\\\\origin.git\"\nbranch = \"main\"\n",
            git_posix_path(&project).unwrap()
        ),
    )
    .unwrap();

    let before = fs::read_to_string(&opts.config_path).unwrap();
    let report = list_registry(&opts).unwrap();
    assert_eq!(
        row(&report, &project).remote.as_deref(),
        Some(r"C:\\alcom\\origin.git")
    );
    assert_eq!(fs::read_to_string(&opts.config_path).unwrap(), before);

    set_enabled(&opts, &project, true).unwrap();
    let report = list_registry(&opts).unwrap();
    assert_eq!(
        row(&report, &project).remote.as_deref(),
        Some(r"C:\alcom\origin.git")
    );
}

#[test]
fn enable_and_disable_keep_the_project_and_only_change_the_flag() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    let project = ready_repo(tmp.path(), "avatar");
    write_db(&opts.vcc_root, &[(&project, 1_i64)]);
    fs::write(
        &opts.config_path,
        "[server]\nurl = \"https://example.invalid/vcc-git-sync\"\n",
    )
    .unwrap();
    let db_before = sha256_file(&db_path(&opts.vcc_root)).unwrap();
    let files = fingerprint(&project);
    let before = list_registry(&opts).unwrap();
    let listed = row(&before, &project);
    assert!(listed.switch_enabled);
    assert!(!listed.can_disable);
    assert_eq!(listed.list_label, "未同期（スイッチで開始）");

    let turned_on = set_enabled(&opts, &project, true).unwrap();
    assert!(turned_on.changed, "{turned_on:?}");
    assert!(turned_on.message.contains("自動で同期します"));
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(
        saved.contains("https://example.invalid/vcc-git-sync"),
        "{saved}"
    );
    assert!(saved.contains("enabled = true"), "{saved}");
    assert!(saved.contains(ORIGIN), "{saved}");
    assert!(saved.contains("source = \"alcom\""), "{saved}");
    assert!(!saved.contains("clone_root"), "{saved}");
    assert_eq!(sha256_file(&db_path(&opts.vcc_root)).unwrap(), db_before);
    assert!(!sidecars(&opts.vcc_root));
    assert_eq!(fingerprint(&project), files);
    assert_eq!(turned_on.registry.tray.label, "同期オン 1 件");
    assert!(!turned_on.registry.tray.label.contains("同期済み"));
    assert!(turned_on.registry.tray.detail.contains("定期的に取得"));
    let listed = row(&turned_on.registry, &project);
    assert_eq!(listed.registration, "enabled");
    assert_eq!(listed.list_label, "同期オン（自動同期）");
    assert!(!listed.switch_reason.contains("M3a"));
    assert!(listed.can_disable);
    assert!(!listed.can_remove);

    let again = set_enabled(&opts, &project, true).unwrap();
    assert!(!again.changed);

    let turned_off = set_enabled(&opts, &project, false).unwrap();
    assert!(turned_off.changed);
    assert!(turned_off.message.contains("消していません"));
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(saved.contains("enabled = false"), "{saved}");
    assert!(saved.contains(ORIGIN), "{saved}");
    assert!(
        saved.contains("https://example.invalid/vcc-git-sync"),
        "{saved}"
    );
    assert_eq!(fingerprint(&project), files);
    assert_eq!(
        fs::read(project.join("Assets").join("note.txt")).unwrap(),
        b"keep\n"
    );
    assert_eq!(turned_off.registry.tray.label, "停止中");
    let listed = row(&turned_off.registry, &project);
    assert_eq!(listed.registration, "disabled");
    assert!(listed.can_remove);

    set_enabled(&opts, &project, true).unwrap();
    let blocked = remove_config(&opts, &project).unwrap_err();
    assert!(blocked.to_string().contains("先にオフ"), "{blocked}");
    assert!(project.join(".git").is_dir());
    set_enabled(&opts, &project, false).unwrap();
    let removed = remove_config(&opts, &project).unwrap();
    assert!(removed.changed);
    assert!(removed.message.contains("残しています"));
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(
        saved.contains("https://example.invalid/vcc-git-sync"),
        "{saved}"
    );
    assert!(!saved.contains(&project.display().to_string()), "{saved}");
    assert_eq!(fingerprint(&project), files);
    assert!(removed.registry.projects.iter().any(|item| {
        vcc_git_sync::pathsafe::same_path(&project, Path::new(&item.path)).unwrap_or(false)
            && item.registration == "unmanaged"
            && !item.stored
    }));
}

#[test]
fn corrupt_or_misplaced_config_is_not_rewritten() {
    let tmp = Temp::new();
    let project = ready_repo(tmp.path(), "avatar");
    let opts = options(tmp.path());
    fs::write(&opts.config_path, "{\n").unwrap();
    let bytes = fs::read(&opts.config_path).unwrap();
    let err = set_enabled(&opts, &project, true).unwrap_err();
    assert!(err.to_string().contains("書き換えません"), "{err}");
    assert_eq!(fs::read(&opts.config_path).unwrap(), bytes);
    let report = list_registry(&opts).unwrap();
    assert!(!report.config_readable);
    assert!(!report.config_writable);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("書き換えません")));

    let inside = opts.vcc_root.join("config.toml");
    let opts = RegistryOptions {
        config_path: inside.clone(),
        vcc_root: opts.vcc_root.clone(),
    };
    write_db(&opts.vcc_root, &[(&project, 1_i64)]);
    let before = sha256_file(&db_path(&opts.vcc_root)).unwrap();
    let err = set_enabled(&opts, &project, true).unwrap_err();
    assert!(err.to_string().contains("データベース"), "{err}");
    assert!(!inside.exists());
    assert_eq!(sha256_file(&db_path(&opts.vcc_root)).unwrap(), before);

    let nested = RegistryOptions {
        config_path: project.join("config.toml"),
        vcc_root: tmp.path().join("other-vcc"),
    };
    fs::create_dir_all(&nested.vcc_root).unwrap();
    let err = set_enabled(&nested, &project, true).unwrap_err();
    assert!(err.to_string().contains("プロジェクトの中"), "{err}");
    assert!(!project.join("config.toml").exists());
}

#[test]
fn manual_add_rejects_bad_folders_and_alcom_can_take_over_the_label() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let project = tmp.path().join("avatar");
    write_unity(&project);
    mark_sandbox(&project, &tmp.path().join("avatar-source"));
    let assets = project.join("Assets");
    let err = add_manual(&opts, &assets).unwrap_err();
    assert!(err.to_string().contains("Assets"), "{err}");
    assert!(!opts.config_path.exists());

    add_manual(&opts, &project).unwrap();
    let err = add_manual(&opts, &project).unwrap_err();
    assert!(err.to_string().contains("すでに"), "{err}");
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(saved.contains("source = \"manual\""), "{saved}");
    assert!(saved.contains("enabled = false"), "{saved}");

    write_db(&opts.vcc_root, &[(&project, 1_i64)]);
    let report = list_registry(&opts).unwrap();
    let listed = row(&report, &project);
    assert_eq!(listed.source_label, "ALCOM");
    assert_eq!(listed.source, "alcom");
    let saved_after_list = fs::read_to_string(&opts.config_path).unwrap();
    assert_eq!(saved_after_list, saved);
    assert!(
        saved_after_list.contains("source = \"manual\""),
        "{saved_after_list}"
    );

    write_git(&project, "ref: refs/heads/main", Some(ORIGIN));
    let turned_on = set_enabled(&opts, &project, true).unwrap();
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(saved.contains("source = \"alcom\""), "{saved}");
    assert_eq!(
        turned_on.project.as_ref().unwrap().remote.as_deref(),
        Some(ORIGIN)
    );
}

#[test]
fn disabling_a_hand_written_real_folder_does_not_touch_it() {
    let tmp = Temp::new();
    let project = tmp.path().join("real");
    write_unity(&project);
    write_git(&project, "ref: refs/heads/main", Some(ORIGIN));
    let files = fingerprint(&project);
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let path = project.display().to_string();
    fs::write(
        &opts.config_path,
        format!(
            "[[project]]\npath = {path:?}\nenabled = true\nsource = \"manual\"\nremote = {ORIGIN:?}\n"
        ),
    )
    .unwrap();
    let turned_off = set_enabled(&opts, &project, false).unwrap();
    assert!(turned_off.changed);
    assert_eq!(fingerprint(&project), files);
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(saved.contains("enabled = false"), "{saved}");
    assert!(saved.contains(ORIGIN), "{saved}");
    assert!(project.join(".git").is_dir());
}

#[test]
fn removing_a_missing_folder_deletes_only_the_config_row() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let missing = tmp.path().join("missing-project");
    let path = missing.display().to_string();
    fs::write(
        &opts.config_path,
        format!("[[project]]\npath = {path:?}\nenabled = true\nsource = \"manual\"\n"),
    )
    .unwrap();
    let removed = remove_config(&opts, &missing).unwrap();
    assert!(removed.changed);
    assert!(!missing.exists());
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(!saved.contains(&path), "{saved}");
}

/// A sandbox mark re-saved with a UTF-8 BOM (Windows PowerShell 5.1,
/// `Set-Content -Encoding utf8`) still lets the copy be added. The mark is
/// left as it was.
#[test]
fn a_sandbox_mark_with_a_utf8_bom_can_still_be_added() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    fs::create_dir_all(&opts.vcc_root).unwrap();
    let project = tmp.path().join("avatar");
    write_unity(&project);
    mark_sandbox(&project, &tmp.path().join("avatar-source"));
    let mark = sandbox_mark_path(&project).unwrap();
    let with_bom = format!("\u{feff}{}", fs::read_to_string(&mark).unwrap());
    fs::write(&mark, &with_bom).unwrap();

    add_manual(&opts, &project).unwrap();
    let saved = fs::read_to_string(&opts.config_path).unwrap();
    assert!(saved.contains("source = \"manual\""), "{saved}");
    assert_eq!(fs::read(&mark).unwrap(), with_bom.as_bytes());
}

#[test]
fn a_real_folder_turns_on_only_with_its_own_in_place_record() {
    let tmp = Temp::new();
    let opts = options(tmp.path());
    let project = tmp.path().join("alcom").join("MyWorld");
    write_unity(&project);
    let copy = tmp.path().join("elsewhere").join("MyWorld");
    write_db(&opts.vcc_root, &[(&project, 1_i64), (&copy, 1_i64)]);
    let db = sha256_file(&db_path(&opts.vcc_root)).unwrap();

    // What the in-place start leaves: `.git` on main with an origin, and the
    // record naming this folder. (The start itself is tested in m4_onboard.)
    write_git(&project, "ref: refs/heads/main", Some(ORIGIN));
    let listed = list_registry(&opts).unwrap();
    assert!(!row(&listed, &project).real_project);
    assert!(
        !row(&listed, &project).switch_enabled,
        "no record, no switch"
    );
    vcc_git_sync::sandbox::write_real_project_record(&project, "pc-a").unwrap();
    // The record alone (a folder received with it) does not count: this
    // PC's own config must say that sync was started here.
    let received = row(&list_registry(&opts).unwrap(), &project).clone();
    assert!(
        !received.real_project && !received.switch_enabled,
        "{received:?}"
    );
    assert!(set_enabled(&opts, &project, true).is_err());
    vcc_git_sync::registry::record_started_here(&opts, &project).unwrap();
    let listed = list_registry(&opts).unwrap();
    let started = row(&listed, &project);
    assert!(started.real_project && !started.sandbox, "{started:?}");
    assert!(started.switch_enabled, "{started:?}");
    assert_eq!(started.onboard, "");
    set_enabled(&opts, &project, true).unwrap();
    assert!(row(&list_registry(&opts).unwrap(), &project).enabled);

    // A copy of the started folder carries the record but not its path.
    write_unity(&copy);
    write_git(&copy, "ref: refs/heads/main", Some(ORIGIN));
    let record = vcc_git_sync::sandbox::real_project_record_path(&project);
    fs::create_dir_all(copy.join(".git").join("vcc-git-sync")).unwrap();
    fs::copy(
        &record,
        vcc_git_sync::sandbox::real_project_record_path(&copy),
    )
    .unwrap();
    let moved = row(&list_registry(&opts).unwrap(), &copy).clone();
    assert!(!moved.real_project && !moved.switch_enabled, "{moved:?}");
    assert!(moved.switch_reason.contains("別の場所"), "{moved:?}");
    let err = set_enabled(&opts, &copy, true).unwrap_err();
    assert!(err.to_string().contains("別の場所"), "{err}");
    assert!(vcc_git_sync::sandbox::require_sync_target(&copy).is_err());
    assert_eq!(sha256_file(&db_path(&opts.vcc_root)).unwrap(), db);
    assert!(!sidecars(&opts.vcc_root));
}
