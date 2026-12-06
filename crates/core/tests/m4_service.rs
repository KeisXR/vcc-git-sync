// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M4 through the app service (what the Tauri commands call): import from a
//! list row, "copy, then import" for an ALCOM folder, list ②, and the clone
//! on the other PC. The server is the fake Forgejo on bare repositories.

mod fake_forgejo;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use fake_forgejo::{bare_rev, FakeServer};
use vcc_git_sync::autosync::AutoSettings;
use vcc_git_sync::engine::EngineOptions;
use vcc_git_sync::forgejo::{CreateOutcome, Protection, RootUrlStatus, ServerApi, ServerRepo};
use vcc_git_sync::registry::{add_manual, list_registry, registry_options, RegistryOptions};
use vcc_git_sync::sandbox::sandbox_copy;
use vcc_git_sync::service::{ApiFactory, AppService, Tuner};
use vcc_git_sync::Result;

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
            "vcc-git-sync-m4s-{}-{nanos}-{n}",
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

struct Shared(Arc<FakeServer>);

impl ServerApi for Shared {
    fn login(&self) -> Result<String> {
        self.0.login()
    }
    fn list_repos(&self) -> Result<Vec<ServerRepo>> {
        self.0.list_repos()
    }
    fn get_repo(&self, owner: &str, name: &str) -> Result<Option<ServerRepo>> {
        self.0.get_repo(owner, name)
    }
    fn project_file(&self, repo: &ServerRepo) -> Result<Option<Vec<u8>>> {
        self.0.project_file(repo)
    }
    fn create_repo(&self, name: &str) -> Result<CreateOutcome> {
        self.0.create_repo(name)
    }
    fn protect_main(&self, repo: &ServerRepo) -> Result<Protection> {
        self.0.protect_main(repo)
    }
    fn main_protected(&self, repo: &ServerRepo) -> Result<bool> {
        self.0.main_protected(repo)
    }
}

fn write_project(dir: &Path) {
    fs::create_dir_all(dir.join("Assets")).unwrap();
    fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
    fs::create_dir_all(dir.join("Packages")).unwrap();
    for (rel, text) in [
        (
            "ProjectSettings/ProjectVersion.txt",
            "m_EditorVersion: 2022.3.22f1\n",
        ),
        (
            "ProjectSettings/EditorSettings.asset",
            "m_SerializationMode: 2\n",
        ),
        (
            "ProjectSettings/VersionControlSettings.asset",
            "m_Mode: 1\n",
        ),
        ("Assets/note.txt", "note\n"),
        ("Assets/note.txt.meta", "guid: note\n"),
        ("Assets/pic.png.meta", "guid: pic\n"),
        ("Packages/vpm-manifest.json", "{\"locked\":{}}\n"),
    ] {
        fs::write(dir.join(rel), text).unwrap();
    }
    fs::write(dir.join("Assets").join("pic.png"), b"png-bytes-m4-service").unwrap();
}

fn write_db(vcc: &Path, rows: &[&Path]) {
    let dir = vcc.join("vrc-get");
    fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("vrc-get.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (path TEXT NOT NULL, display_name TEXT, type INTEGER,
         is_valid INTEGER, unity_version_with_revision TEXT, last_modified INTEGER,
         favorite INTEGER);",
    )
    .unwrap();
    for path in rows {
        conn.execute(
            "INSERT INTO projects VALUES (?1, 'Real Avatar', 8, 1, '2022.3.22f1', 1730678523, 0)",
            rusqlite::params![path.display().to_string()],
        )
        .unwrap();
    }
}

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
    walk(dir, dir, &mut out);
    out
}

/// One PC: its own config, ALCOM folder, and clone root.
fn pc(tmp: &Path, name: &str, server: &Arc<FakeServer>) -> (AppService, RegistryOptions) {
    let config = tmp.join(name).join("cfg").join("config.toml");
    let vcc = tmp.join(name).join("vcc");
    fs::create_dir_all(&vcc).unwrap();
    AutoSettings {
        server_url: "https://forgejo.example.test/".to_string(),
        username: "alice".to_string(),
        clone_root: tmp.join(name).join("projects").display().to_string(),
        ..AutoSettings::default()
    }
    .save(&config)
    .unwrap();
    let opts = registry_options(Some(&config), Some(&vcc));
    let shared = server.clone();
    let factory: ApiFactory = Arc::new(move |url: &str, user: Option<&str>| {
        assert_eq!(url, "https://forgejo.example.test/");
        assert_eq!(user, Some("alice"));
        Ok(Box::new(Shared(shared.clone())) as Box<dyn ServerApi>)
    });
    let vrc = tmp.join("missing-vrc-get").display().to_string();
    let tuner: Tuner =
        Arc::new(move |options: EngineOptions| options.disk_margin_bytes(0).vrc_get(vrc.clone()));
    let service = AppService::new(opts.clone(), PathBuf::from("vcc-git-sync"))
        .with_api_factory(factory)
        .with_tuner(tuner);
    (service, opts)
}

#[test]
fn import_from_a_row_then_clone_on_the_other_pc() {
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    let (windows, win_opts) = pc(&tmp.path, "windows", &server);
    let source = tmp.path.join("avatar-source");
    write_project(&source);
    let project = tmp.path.join("windows").join("sandbox").join("avatar");
    sandbox_copy(&source, Some(&project)).unwrap();
    add_manual(&win_opts, &project).unwrap();

    let view = windows.onboard_plan(&project, None).unwrap();
    assert_eq!(view.mode, "onboard");
    assert!(view.plan.can_run, "{view:?}");
    assert_eq!(view.server_url, "https://forgejo.example.test/");
    assert!(!project.join(".git").exists(), "the plan writes nothing");
    let report = windows.onboard_run(&project, "avatar").unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let row = list_registry(&win_opts)
        .unwrap()
        .projects
        .into_iter()
        .find(|row| row.path == project.display().to_string())
        .unwrap();
    assert!(row.enabled && row.repo_ready, "{row:?}");
    // A second import of the same row is refused (it is a synced row now).
    assert!(windows.onboard_run(&project, "avatar").is_err());

    // The MacBook sees it as "on the server" and clones it with the switch.
    let (mac, mac_opts) = pc(&tmp.path, "mac", &server);
    let listing = mac.server_projects().unwrap();
    assert_eq!(listing.listing.projects.len(), 1, "{listing:?}");
    assert_eq!(listing.listing.projects[0].repo.name, "avatar");
    assert!(listing.clone_root.ends_with("projects"));
    // Windows sees it as its own.
    let own = windows.server_projects().unwrap();
    assert!(own.listing.projects.is_empty(), "{own:?}");
    assert_eq!(own.listing.here.len(), 1);

    let cloned = mac.clone_server("avatar", None).unwrap();
    assert_eq!(cloned.report.status, "done", "{cloned:?}");
    assert!(cloned.enabled, "{cloned:?}");
    let dest = tmp.path.join("mac").join("projects").join("avatar");
    assert_eq!(cloned.report.path, dest.display().to_string());
    assert!(cloned
        .report
        .alcom_hint
        .contains("既存のプロジェクトを追加"));
    let row = list_registry(&mac_opts)
        .unwrap()
        .projects
        .into_iter()
        .find(|row| row.path == dest.display().to_string())
        .unwrap();
    assert!(row.enabled && row.sandbox && row.repo_ready, "{row:?}");
    assert_eq!(row.source, "manual");
    // Now it is here, so it is no longer offered, and cloning again fails.
    assert!(mac.server_projects().unwrap().listing.projects.is_empty());
    assert!(mac.clone_server("avatar", None).is_err());
}

#[test]
fn copy_then_import_from_an_alcom_row_keeps_the_original() {
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    let (windows, opts) = pc(&tmp.path, "windows", &server);
    let original = tmp.path.join("alcom").join("Real Avatar");
    write_project(&original);
    write_db(&opts.vcc_root, &[&original]);
    let before = fingerprint(&original);
    let db = fs::read(opts.vcc_root.join("vrc-get").join("vrc-get.db")).unwrap();

    let view = windows.onboard_plan(&original, None).unwrap();
    assert_eq!(view.mode, "copy");
    assert_eq!(view.plan.repo_name, "Real-Avatar");
    assert!(view.suggested_dest.ends_with("Real-Avatar"), "{view:?}");
    // The original is never imported by the usual import: only through the
    // explicit in-place start (onboard_in_place) or a copy.
    assert!(windows.onboard_run(&original, "Real-Avatar").is_err());

    let dest = PathBuf::from(&view.suggested_dest);
    let report = windows
        .onboard_copy(&original, &dest, "Real-Avatar")
        .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert_eq!(report.steps[0], "copy");
    assert!(report.message.contains("既存のプロジェクトを追加"));
    assert_eq!(fingerprint(&original), before);
    assert_eq!(
        fs::read(opts.vcc_root.join("vrc-get").join("vrc-get.db")).unwrap(),
        db,
        "the ALCOM database is only read"
    );
    assert!(bare_rev(&server.bare("Real-Avatar")).is_some());
    let rows = list_registry(&opts).unwrap().projects;
    let copy = rows
        .iter()
        .find(|row| row.path == dest.display().to_string())
        .unwrap();
    assert!(copy.enabled, "{copy:?}");
    let orig = rows
        .iter()
        .find(|row| row.path == original.display().to_string())
        .unwrap();
    assert!(!orig.enabled);
    assert_eq!(orig.onboard, "copy");
}

#[test]
fn a_stopped_copy_makes_no_copy_and_server_settings_are_checked() {
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    server.make("Real-Avatar");
    let (windows, opts) = pc(&tmp.path, "windows", &server);
    let original = tmp.path.join("alcom").join("Real Avatar");
    write_project(&original);
    write_db(&opts.vcc_root, &[&original]);
    let dest = tmp
        .path
        .join("windows")
        .join("projects")
        .join("Real-Avatar");
    let report = windows
        .onboard_copy(&original, &dest, "Real-Avatar")
        .unwrap();
    assert_eq!(report.status, "name-taken", "{report:?}");
    assert!(!dest.exists(), "nothing is copied when the plan stops");

    assert!(windows
        .set_server("https://user:pw@host/", "alice")
        .is_err());
    let state = windows
        .set_server("https://forgejo.example.test", "alice")
        .unwrap();
    assert_eq!(state.server_url, "https://forgejo.example.test/");
    assert!(!state.registered);
}

#[test]
fn clone_explains_why_a_repository_cannot_be_cloned() {
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    server.make("plain");
    let (mac, _) = pc(&tmp.path, "mac", &server);
    let missing = mac.clone_server("nothing", None).unwrap_err().to_string();
    assert!(missing.contains("ありません"), "{missing}");
    let plain = mac.clone_server("plain", None).unwrap_err().to_string();
    assert!(
        plain.contains("同期用のリポジトリではありません"),
        "{plain}"
    );
    assert!(!tmp.path.join("mac").join("projects").join("plain").exists());
}

#[test]
fn start_in_place_from_an_alcom_row_adds_only_sync_files_and_starts_syncing() {
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    let (windows, opts) = pc(&tmp.path, "windows", &server);
    let original = tmp.path.join("alcom").join("MyWorld");
    write_project(&original);
    fs::create_dir_all(original.join("Library")).unwrap();
    fs::write(original.join("Library").join("cache.bin"), b"rebuilt").unwrap();
    write_db(&opts.vcc_root, &[&original]);
    let db = fs::read(opts.vcc_root.join("vrc-get").join("vrc-get.db")).unwrap();
    let before = fingerprint(&original);
    let row = |opts: &RegistryOptions| {
        let report = list_registry(opts).unwrap();
        let wanted = original.display().to_string();
        match report.projects.iter().position(|row| row.path == wanted) {
            Some(at) => report.projects.into_iter().nth(at).unwrap(),
            None => panic!("no row for {wanted} in the list: {report:#?}"),
        }
    };
    assert!(row(&opts).in_place);

    // Listing and the confirmation write nothing; the plain import refuses.
    let view = windows.onboard_plan_for(&original, None, true).unwrap();
    assert_eq!(view.mode, "in-place");
    assert!(view.plan.in_place && view.plan.can_run, "{view:?}");
    assert!(windows.onboard_run(&original, "MyWorld").is_err());
    assert_eq!(fingerprint(&original), before);
    // Without asking for it, the same row's screen is the copy.
    assert_eq!(windows.onboard_plan(&original, None).unwrap().mode, "copy");

    let report = windows.onboard_in_place(&original, "MyWorld").unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    let after = fingerprint(&original);
    for (rel, bytes) in &before {
        assert_eq!(after.get(rel), Some(bytes), "{rel} changed");
    }
    for rel in after.keys().filter(|rel| !before.contains_key(*rel)) {
        let top = rel.split(['/', '\\']).next().unwrap_or("");
        assert!(
            matches!(
                top,
                ".git" | ".gitignore" | ".gitattributes" | ".vcc-git-sync"
            ),
            "unexpected new path {rel}"
        );
    }
    assert_eq!(
        fs::read(opts.vcc_root.join("vrc-get").join("vrc-get.db")).unwrap(),
        db,
        "the ALCOM database is only read"
    );
    let listed = row(&opts);
    assert!(
        listed.enabled && listed.real_project && listed.repo_ready,
        "{listed:?}"
    );
    assert_eq!(listed.source, "alcom");
    assert!(bare_rev(&server.bare("MyWorld")).is_some());
    // A second start is refused: it is a synced row now.
    assert!(windows.onboard_in_place(&original, "MyWorld").is_err());

    // The resident sync picks it up like a sandbox.
    windows.start().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !windows
        .statuses()
        .iter()
        .any(|s| s.path == original.display().to_string())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "no syncer for the started folder"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    windows.stop();
}

/// The server URL is saved trimmed and with a trailing slash; plain http
/// is accepted on the LAN, refused for a public name unless this one server
/// is allowed, and the screen gets the unencrypted note.
#[test]
fn plain_http_servers_follow_the_lan_rule_and_the_explicit_allowance() {
    use vcc_git_sync::credentials::CredentialStore;
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    // A helper that keeps nothing: avoids hitting the real OS credential
    // manager (which probes the fake LAN/example URLs and times out on Windows).
    let gitconfig = tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        "[credential]\n\thelper = \"!f() { cat >/dev/null; }; f\"\n",
    )
    .unwrap();
    let (pc, _) = pc(&tmp.path, "pc", &server);
    let pc = pc.with_credentials(CredentialStore {
        config_file: Some(gitconfig),
    });

    let state = pc
        .set_server("  http://192.168.1.20:3000  ", "alice")
        .unwrap();
    assert_eq!(state.server_url, "http://192.168.1.20:3000/");
    assert_eq!(state.transport, "lan-http");
    assert!(state
        .unencrypted_note
        .unwrap()
        .contains("暗号化されていません"));

    let missing = pc
        .set_server("192.168.1.20:3000", "alice")
        .unwrap_err()
        .to_string();
    assert!(missing.contains("http:// か https://"), "{missing}");

    let refused = pc
        .set_server("http://forgejo.example.test:3000/", "alice")
        .unwrap_err()
        .to_string();
    assert!(refused.contains("https://"), "{refused}");
    // Refused before anything is saved.
    assert_eq!(pc.settings().server_url, "http://192.168.1.20:3000/");

    let state = pc
        .set_server_with("http://forgejo.example.test:3000", "alice", true)
        .unwrap();
    assert_eq!(state.transport, "allowed-http");
    assert!(state.plain_http_allowed);
    assert!(state.unencrypted_note.is_some());
    assert_eq!(
        pc.settings().plain_http_allowed,
        vec!["http://forgejo.example.test:3000/".to_string()]
    );
    // The allowance is for that server only.
    assert!(pc
        .set_server("http://forgejo.example.test:3001/", "alice")
        .is_err());

    let state = pc
        .set_server("https://forgejo.example.test", "alice")
        .unwrap();
    assert_eq!(state.transport, "https");
    assert!(state.unencrypted_note.is_none());
    assert!(!state.plain_http_allowed);
}

/// Registering asks the server first: a rejected token is not stored, and
/// a token with missing scopes is stored with the problems to show.
#[test]
fn token_registration_checks_the_token_before_storing_it() {
    use vcc_git_sync::credentials::CredentialStore;
    use vcc_git_sync::forgejo::AccessReport;
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    // A helper that keeps nothing: the OS store is never touched.
    let gitconfig = tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        "[credential]\n\thelper = \"!f() { cat >/dev/null; }; f\"\n",
    )
    .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let (pc, _) = pc(&tmp.path, "pc", &server);
    let pc = pc
        .with_credentials(CredentialStore {
            config_file: Some(gitconfig),
        })
        .with_access_checker(Arc::new(move |base, user, token, _allowed| {
            log.lock().unwrap().push(format!("{base} {user}"));
            match token {
                "tok-rejected-000000" => AccessReport {
                    reachable: true,
                    token_valid: Some(false),
                    problems: vec!["トークンが無効です（401）。".to_string()],
                    ..AccessReport::default()
                },
                "tok-root-mismatch-00" => AccessReport {
                    reachable: true,
                    token_valid: Some(true),
                    can_create_repository: Some(true),
                    can_write_repository: Some(true),
                    root_url_status: RootUrlStatus::Mismatch,
                    server_root_url: Some("http://100.64.0.10:3000/".to_string()),
                    problems: vec![vcc_git_sync::forgejo::root_url_mismatch_message(
                        "http://100.64.0.10:3000/",
                        base,
                    )],
                    ..AccessReport::default()
                },
                _ => AccessReport {
                    reachable: true,
                    token_valid: Some(true),
                    can_create_repository: Some(false),
                    problems: vec!["トークンに user の読み書きの権限がありません。".to_string()],
                    ..AccessReport::default()
                },
            }
        }));
    let saved = pc.settings();
    let err = pc
        .token_register(
            " http://192.168.1.20:3000 ",
            " alice ",
            "tok-rejected-000000",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("保存しませんでした"), "{err}");
    assert!(!err.contains("tok-rejected"), "{err}");
    assert_eq!(pc.settings(), saved, "nothing saved");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["http://192.168.1.20:3000/ alice"],
        "checked with the trimmed URL and user"
    );

    let state = pc
        .token_register("http://192.168.1.20:3000", "alice", "tok-repo-only-0000")
        .unwrap();
    assert_eq!(state.server_url, "http://192.168.1.20:3000/");
    let check = state.check.unwrap();
    assert!(check.problems[0].contains("user の読み書き"));
    let json = serde_json::to_string(&pc.token_state()).unwrap();
    assert!(!json.contains("tok-repo-only"));

    // A ROOT_URL mismatch still saves the token and reports the mismatch cleanly.
    let state = pc
        .token_register("http://192.168.1.20:3000", "alice", "tok-root-mismatch-00")
        .unwrap();
    assert_eq!(state.server_url, "http://192.168.1.20:3000/");
    let check = state.check.unwrap();
    assert_eq!(check.root_url_status, RootUrlStatus::Mismatch);
    assert_eq!(
        check.server_root_url.as_deref(),
        Some("http://100.64.0.10:3000/")
    );
    assert!(check.problems[0].contains("FORGEJO_ROOT_URL"));

    // A public http server is refused before the checker is even asked.
    let before = seen.lock().unwrap().len();
    assert!(pc
        .token_register(
            "http://forgejo.example.test/",
            "alice",
            "tok-repo-only-0000"
        )
        .is_err());
    assert_eq!(seen.lock().unwrap().len(), before);
}

/// A pasted connection string registers through the same path as the three
/// fields (same check, same store, same plain-http rules), and a PC with
/// the token registered can make the string for another PC.
#[test]
fn a_connection_string_registers_like_the_three_fields_and_can_be_made_again() {
    use vcc_git_sync::connection::ConnectionString;
    use vcc_git_sync::credentials::CredentialStore;
    use vcc_git_sync::forgejo::AccessReport;
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    // A helper that keeps one credential in a file of the test folder, so
    // the OS store is never touched and the token can be read back.
    let vault = tmp.path.join("vault.txt").display().to_string();
    let vault = vault.replace('\\', "/");
    let gitconfig = tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        format!(
            "[credential]\n\thelper = \"!f() {{ case $1 in store) cat > '{vault}' ;; get) cat >/dev/null; test -f '{vault}' && cat '{vault}' ;; erase) cat >/dev/null; rm -f '{vault}' ;; esac; }}; f\"\n"
        ),
    )
    .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let (pc, _) = pc(&tmp.path, "pc", &server);
    let pc = pc
        .with_credentials(CredentialStore {
            config_file: Some(gitconfig),
        })
        .with_access_checker(Arc::new(move |base, user, token, allowed| {
            log.lock()
                .unwrap()
                .push(format!("{base} {user} {}", allowed.len()));
            if token == "tok-rejected-000000" {
                return AccessReport {
                    reachable: true,
                    token_valid: Some(false),
                    problems: vec!["トークンが無効です（401）。".to_string()],
                    ..AccessReport::default()
                };
            }
            AccessReport {
                reachable: true,
                token_valid: Some(true),
                can_read_repository: Some(true),
                can_write_repository: Some(true),
                can_create_repository: Some(true),
                root_url_status: RootUrlStatus::Ok,
                server_root_url: Some(base.to_string()),
                ..AccessReport::default()
            }
        }));
    let token = "tok-conn-SECRET-0123";

    // Not a connection string: refused before the server is asked.
    let saved = pc.settings();
    let err = pc.connect("tok-conn-SECRET-0123").unwrap_err().to_string();
    assert!(err.contains("vccsync1:"), "{err}");
    assert!(!err.contains(token), "{err}");
    assert!(seen.lock().unwrap().is_empty());

    // A rejected token is not stored, and the message does not repeat it.
    let rejected =
        ConnectionString::new("http://192.168.1.20:3000", "alice", "tok-rejected-000000");
    let err = pc.connect(&rejected.encode()).unwrap_err().to_string();
    assert!(err.contains("保存しませんでした"), "{err}");
    assert!(!err.contains("tok-rejected"), "{err}");
    assert!(!err.contains(&rejected.encode()), "{err}");
    assert_eq!(pc.settings(), saved, "nothing saved");

    // A good string, pasted with line breaks around it.
    let text = ConnectionString::new(" http://192.168.1.20:3000 ", " alice ", token).encode();
    let state = pc.connect(&format!("\r\n {text}\n")).unwrap();
    assert!(state.registered, "{state:?}");
    assert_eq!(state.server_url, "http://192.168.1.20:3000/");
    assert_eq!(state.username, "alice");
    assert_eq!(state.transport, "lan-http");
    let check = state.check.clone().unwrap();
    assert_eq!(check.root_url_status, RootUrlStatus::Ok);
    assert!(check.ok(), "{check:?}");
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        "http://192.168.1.20:3000/ alice 0",
        "checked with the trimmed URL and user"
    );
    let settings = fs::read_to_string(
        pc.registry_options()
            .config_path
            .with_file_name("settings.json"),
    )
    .unwrap();
    assert!(!settings.contains(token), "{settings}");
    assert!(!serde_json::to_string(&state).unwrap().contains(token));

    // The string made again on this PC carries the same three values.
    let again = pc.connection_string(None, None).unwrap();
    let parsed = ConnectionString::parse(&again).unwrap();
    assert_eq!(parsed.url(), "http://192.168.1.20:3000/");
    assert_eq!(parsed.username(), "alice");
    assert_eq!(parsed.token(), token);
    let named = pc
        .connection_string(Some("http://192.168.1.20:3000"), Some("alice"))
        .unwrap();
    assert_eq!(ConnectionString::parse(&named).unwrap(), parsed);
    // Another server, with no user name known for it: refused.
    let err = pc
        .connection_string(Some("https://other.example.test/"), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("ユーザー名"), "{err}");

    // A public plain-http server is refused before the checker is asked,
    // unless allowed for this one server.
    let public = ConnectionString::new("http://forgejo.example.test/", "alice", token).encode();
    let before = seen.lock().unwrap().len();
    assert!(pc.connect(&public).is_err());
    assert_eq!(seen.lock().unwrap().len(), before);
    let state = pc.connect_with(&public, true).unwrap();
    assert_eq!(state.transport, "allowed-http");
    assert!(state.plain_http_allowed);
}

/// One-request-per-connection HTTP stand-in for the token API: answers with
/// `reply(authorization, request line)`. Returns the base URL and the
/// requests it saw.
fn serve_tokens(
    reply: fn(&str, &str) -> (&'static str, String),
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut length = 0usize;
            let mut authorization = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("authorization:") {
                    authorization = line["authorization:".len()..].trim().to_string();
                }
                head.push_str(&line);
            }
            let mut body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
            head.push_str(&String::from_utf8_lossy(&body));
            let first = head.lines().next().unwrap_or("").to_string();
            seen.lock().unwrap().push(head);
            let (status, text) = reply(&authorization, &first);
            let mut out = stream;
            let _ = write!(
                out,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    (base, log)
}

/// The server address and the one-time passphrase from `setup.sh pair`
/// make this PC's own token, which then registers through the same path as
/// the three fields (same check, same store, same plain-http rules). The
/// passphrase is never kept, printed or put in an error.
#[test]
fn a_passphrase_makes_this_pcs_own_token_and_registers_it_like_the_fields() {
    use vcc_git_sync::credentials::CredentialStore;
    use vcc_git_sync::forgejo::AccessReport;
    const PASSPHRASE: &str = "PQRSTUVWXY";
    const TOKEN: &str = "tok-PAIRED-SECRET-0001";
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    let vault = tmp.path.join("vault.txt").display().to_string();
    let vault = vault.replace('\\', "/");
    let gitconfig = tmp.path.join("gitconfig");
    fs::write(
        &gitconfig,
        format!(
            "[credential]\n\thelper = \"!f() {{ case $1 in store) cat > '{vault}' ;; get) cat >/dev/null; test -f '{vault}' && cat '{vault}' ;; erase) cat >/dev/null; rm -f '{vault}' ;; esac; }}; f\"\n"
        ),
    )
    .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let (pc, _) = pc(&tmp.path, "pc", &server);
    let pc = pc
        .with_credentials(CredentialStore {
            config_file: Some(gitconfig),
        })
        .with_access_checker(Arc::new(move |base, user, token, allowed| {
            log.lock()
                .unwrap()
                .push(format!("{base} {user} {token} {}", allowed.len()));
            AccessReport {
                reachable: true,
                token_valid: Some(true),
                can_read_repository: Some(true),
                can_write_repository: Some(true),
                can_create_repository: Some(true),
                root_url_status: RootUrlStatus::Ok,
                server_root_url: Some(base.to_string()),
                ..AccessReport::default()
            }
        }));
    // "vcc-git-sync-pair:PQRSTUVWXY" in Base64.
    let (base, requests) = serve_tokens(|authorization, line| {
        if authorization != "Basic dmNjLWdpdC1zeW5jLXBhaXI6UFFSU1RVVldYWQ==" {
            (
                "401 Unauthorized",
                r#"{"message":"user's password is invalid","url":"http://127.0.0.1/api/swagger"}"#
                    .to_string(),
            )
        } else if line.starts_with("POST /api/v1/users/vcc/tokens ") {
            (
                "201 Created",
                format!(r#"{{"id":9,"name":"x","sha1":"{TOKEN}"}}"#),
            )
        } else {
            ("404 Not Found", "{}".to_string())
        }
    });
    let saved = pc.settings();
    let assert_clean = |text: &str| {
        assert!(!text.contains(PASSPHRASE), "{text}");
        assert!(!text.contains("PQRST-UVWXY"), "{text}");
        assert!(!text.contains(TOKEN), "{text}");
    };

    // A public plain-http server is refused before anything is sent.
    let err = pc
        .pair("http://forgejo.example.test/", None, PASSPHRASE, false)
        .unwrap_err();
    assert_clean(&err.to_string());
    assert_clean(&format!("{err:?}"));
    // Not a passphrase: refused before anything is sent.
    let err = pc
        .pair(&base, None, "pqrst!", false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("合言葉の形"), "{err}");
    assert!(requests.lock().unwrap().is_empty());

    // A wrong or expired passphrase: nothing stored.
    let err = pc.pair(&base, None, "ABCDE-FGHJK", false).unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("合言葉が違うか、期限が切れています"),
        "{text}"
    );
    assert!(!text.contains("ABCDEFGHJK"), "{text}");
    assert!(!format!("{err:?}").contains("ABCDEFGHJK"));
    assert_eq!(pc.settings(), saved, "nothing saved");
    assert!(seen.lock().unwrap().is_empty(), "no token to check");

    // Typed in lower case with the hyphen: the default owner `vcc` gets a
    // token named after this PC, registered like the three fields.
    let outcome = pc.pair(&base, None, " pqrst-uvwxy\n", false).unwrap();
    assert!(
        outcome.token_name.starts_with("vcc-git-sync-"),
        "{outcome:?}"
    );
    let state = &outcome.state;
    assert!(state.registered, "{state:?}");
    assert_eq!(state.server_url, base);
    assert_eq!(state.username, "vcc");
    assert_eq!(state.transport, "lan-http");
    assert!(state.check.as_ref().unwrap().ok());
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [format!("{base} vcc {TOKEN} 0")],
        "the minted token is checked as a token"
    );
    let posts = requests.lock().unwrap();
    let last = posts.last().unwrap();
    assert!(
        last.contains(r#""scopes":["write:repository","write:user"]"#),
        "{last}"
    );
    drop(posts);
    // The token is in the store, the passphrase nowhere.
    let stored = fs::read_to_string(tmp.path.join("vault.txt")).unwrap();
    assert!(stored.contains(TOKEN));
    assert!(!stored.contains(PASSPHRASE));
    let settings = fs::read_to_string(
        pc.registry_options()
            .config_path
            .with_file_name("settings.json"),
    )
    .unwrap();
    assert_clean(&settings);
    assert_clean(&serde_json::to_string(&outcome).unwrap());
    assert_clean(&format!("{outcome:?}"));

    // Another owner name is passed through.
    let err = pc
        .pair(&base, Some(" alice "), PASSPHRASE, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("Forgejo の API が見つかりません"), "{err}");
}

/// A credential helper that cannot keep the token (plain-text `store`, or
/// none at all) is refused before the passphrase is sent: the server gets
/// no request, so no unused token is left there and the passphrase can
/// still be used once the helper is fixed.
#[test]
fn a_refused_credential_helper_stops_pairing_before_the_server_is_asked() {
    use vcc_git_sync::credentials::CredentialStore;
    const PASSPHRASE: &str = "PQRSTUVWXY";
    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    let (base, requests) = serve_tokens(|_, line| {
        if line.starts_with("POST /api/v1/users/vcc/tokens ") {
            (
                "201 Created",
                r#"{"id":9,"name":"x","sha1":"tok-UNUSED-SECRET-0001"}"#.to_string(),
            )
        } else {
            ("404 Not Found", "{}".to_string())
        }
    });
    let store_file = tmp.path.join("plain.txt").display().to_string();
    let store_file = store_file.replace('\\', "/");
    for (name, config) in [
        (
            "store",
            format!("[credential]\n\thelper = store --file '{store_file}'\n"),
        ),
        ("none", String::new()),
    ] {
        let gitconfig = tmp.path.join(format!("gitconfig-{name}"));
        fs::write(&gitconfig, config).unwrap();
        let (pc, _) = pc(&tmp.path, &format!("pc-{name}"), &server);
        let pc = pc.with_credentials(CredentialStore {
            config_file: Some(gitconfig),
        });
        let saved = pc.settings();
        let err = pc
            .pair(&base, None, PASSPHRASE, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("トークンは保存しませんでした"),
            "{name}: {err}"
        );
        assert!(!err.contains("サーバーにはトークン"), "{name}: {err}");
        assert!(!err.contains(PASSPHRASE), "{name}: {err}");
        assert!(
            requests.lock().unwrap().is_empty(),
            "{name}: no request reaches the server"
        );
        assert_eq!(pc.settings(), saved, "{name}: nothing saved");
        assert!(!tmp.path.join("plain.txt").exists(), "{name}");
    }
}

#[test]
fn foreground_and_background_progress_hooks_report_project_and_terminal_states() {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use vcc_git_sync::autosync::{OptionsFactory, SyncHub};
    use vcc_git_sync::progress::{ProgressSink, SyncProgress};

    let tmp = Temp::new();
    let server = Arc::new(FakeServer::new(&tmp.path.join("server")));
    let events = Arc::new(Mutex::new(Vec::<SyncProgress>::new()));
    let recorded = Arc::clone(&events);
    let sink: ProgressSink = Arc::new(move |ev| {
        recorded.lock().unwrap().push(ev);
    });

    let (pc_a, _opts_a) = pc(&tmp.path, "pc-a", &server);
    let pc_a = pc_a.with_progress_hook(Arc::clone(&sink));
    let src = tmp.path.join("real-src");
    write_project(&src);
    let vcc_a = tmp.path.join("pc-a").join("vcc");
    write_db(&vcc_a, &[&src]);
    let copy_dest = tmp.path.join("pc-a").join("copied");

    let rep = pc_a.onboard_copy(&src, &copy_dest, "SvcProgress").unwrap();
    assert_eq!(rep.status, "done", "{rep:?}");
    {
        let list = events.lock().unwrap();
        assert!(!list.is_empty());
        assert!(list
            .iter()
            .all(|e| e.operation == "onboard" && !e.background));
        assert!(list
            .iter()
            .all(|e| e.project.as_deref() == Some(copy_dest.to_string_lossy().as_ref())));
        assert!(list
            .iter()
            .any(|e| e.stage == "copy" && e.bytes_total.unwrap_or(0) > 0));
        assert_eq!(list.iter().filter(|e| e.done).count(), 1);
        let last = list.last().unwrap();
        assert_eq!(last.stage, "done");
        assert_eq!(last.percent, Some(100));
        assert_eq!(last.error, None);
        let pcts: Vec<u8> = list.iter().filter_map(|e| e.percent).collect();
        assert!(pcts.windows(2).all(|w| w[0] <= w[1]), "{pcts:?}");
    }

    events.lock().unwrap().clear();
    let (pc_b, _opts_b) = pc(&tmp.path, "pc-b", &server);
    let pc_b = pc_b.with_progress_hook(Arc::clone(&sink));
    let clone_dest = tmp.path.join("pc-b").join("projects").join("SvcProgress");
    let cloned = pc_b.clone_server("SvcProgress", Some(&clone_dest)).unwrap();
    assert_eq!(cloned.report.status, "done", "{cloned:?}");
    {
        let list = events.lock().unwrap();
        assert!(list.iter().all(|e| e.operation == "clone" && !e.background));
        assert!(list
            .iter()
            .all(|e| e.project.as_deref() == Some(clone_dest.to_string_lossy().as_ref())));
        assert!(list.iter().any(|e| e.stage == "clone"));
        assert_eq!(list.iter().filter(|e| e.done).count(), 1);
        let last = list.last().unwrap();
        assert_eq!(last.stage, "done");
        assert_eq!(last.percent, Some(100));
    }

    events.lock().unwrap().clear();
    let fail_dest = tmp.path.join("pc-b").join("projects").join("MissingRepo");
    let err = pc_b
        .clone_server("MissingRepo", Some(&fail_dest))
        .unwrap_err();
    assert!(!err.to_string().is_empty());
    {
        let list = events.lock().unwrap();
        assert_eq!(list.iter().filter(|e| e.done).count(), 1);
        let last = list.last().unwrap();
        assert_eq!(last.operation, "clone");
        assert_eq!(last.stage, "failed");
        assert!(last.done);
        assert!(last.error.is_some());
        assert!(!last.background);
        assert_eq!(
            last.project.as_deref(),
            Some(fail_dest.to_string_lossy().as_ref())
        );
    }

    events.lock().unwrap().clear();
    fs::write(copy_dest.join("Assets").join("extra.txt"), "hello\n").unwrap();
    fs::write(
        copy_dest.join("Assets").join("extra.txt.meta"),
        "guid: extra\n",
    )
    .unwrap();
    let vrc = tmp.path.join("missing-vrc-get").display().to_string();
    let bare_remote = server.bare("SvcProgress").display().to_string();
    let factory: OptionsFactory = Arc::new(move |path: &Path| {
        let id = vcc_git_sync::identity::identity_for(path, None, Some("pc-a".to_string()))?;
        Ok(EngineOptions::new(bare_remote.clone(), id.owner, id.host)
            .disk_margin_bytes(0)
            .vrc_get(vrc.clone()))
    });
    let mut hub = SyncHub::new(AutoSettings::default(), factory, Arc::new(|_| {}))
        .with_progress_hook(Arc::clone(&sink));
    let t0 = Instant::now();
    hub.enable(std::slice::from_ref(&copy_dest), t0);
    hub.run_once(t0);
    assert!(
        events.lock().unwrap().is_empty(),
        "debounce waiting tick must not emit progress"
    );
    let t1 = t0 + AutoSettings::default().debounce() + Duration::from_secs(1);
    hub.run_once(t1);
    {
        let list = events.lock().unwrap();
        assert!(!list.is_empty());
        assert!(list.iter().all(|e| e.operation == "sync" && e.background));
        assert!(list
            .iter()
            .all(|e| e.project.as_deref() == Some(copy_dest.to_string_lossy().as_ref())));
        assert_eq!(list.iter().filter(|e| e.done).count(), 1);
        let last = list.last().unwrap();
        assert_eq!(last.stage, "done");
        assert_eq!(last.percent, Some(100));
        assert_eq!(last.error, None);
    }

    events.lock().unwrap().clear();
    hub.run_once(t1 + Duration::from_secs(1));
    assert!(
        events.lock().unwrap().is_empty(),
        "idle autosync tick must not emit progress"
    );
}
