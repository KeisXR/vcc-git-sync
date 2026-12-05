// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! M4 against a real Forgejo, only when one is configured.
//!
//! `VCC_GIT_SYNC_M4_FORGEJO_URL` (a disposable server, such as the Docker
//! container in docs/M4-RESULTS.md) and `VCC_GIT_SYNC_M4_FORGEJO_TOKEN` (scopes
//! `write:repository` and `write:user`) turn it on. With
//! `VCC_GIT_SYNC_M4_FORGEJO_REPO_TOKEN` (only `write:repository`) it also checks
//! that such a token stops the plan before anything changes. Otherwise it
//! prints `skip:` and passes. It creates repositories named `m4-e2e-<hex>`
//! and does not delete them.
//!
//! Git gets the token from a credential helper that reads the environment,
//! in a throw-away global config, so it is never on a command line.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use vcc_git_sync::engine::EngineOptions;
use vcc_git_sync::forgejo::{ForgejoClient, RootUrlStatus, Secret, ServerApi};
use vcc_git_sync::onboard::{
    clone_project, list_server_projects, onboard, prepare, CloneRequest, OnboardRequest,
};
use vcc_git_sync::sandbox::sandbox_copy;

const PNG: &[u8] = b"png-bytes-for-the-m4-forgejo-check-01";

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
    fs::write(dir.join("Assets").join("pic.png"), PNG).unwrap();
}

fn client(url: &str, user: &str, token: &str) -> ForgejoClient {
    ForgejoClient::new(url, Secret::new(user, token)).unwrap()
}

#[test]
fn forgejo_import_list_and_clone_when_configured() {
    let (Ok(url), Ok(token)) = (
        std::env::var("VCC_GIT_SYNC_M4_FORGEJO_URL"),
        std::env::var("VCC_GIT_SYNC_M4_FORGEJO_TOKEN"),
    ) else {
        eprintln!("skip: VCC_GIT_SYNC_M4_FORGEJO_URL / VCC_GIT_SYNC_M4_FORGEJO_TOKEN are not set");
        return;
    };
    let user =
        std::env::var("VCC_GIT_SYNC_M4_FORGEJO_USER").unwrap_or_else(|_| "alice".to_string());
    let tmp = std::env::temp_dir().join(format!(
        "vcc-git-sync-m4-forgejo-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&tmp).unwrap();
    let global = tmp.join("gitconfig");
    fs::write(
        &global,
        format!(
            "[credential]\n\thelper =\n\thelper = \"!f() {{ test \\\"$1\\\" = get && echo username={user} && echo \\\"password=$VCC_GIT_SYNC_M4_FORGEJO_TOKEN\\\"; }}; f\"\n"
        ),
    )
    .unwrap();
    // This binary has one test, so changing the environment is contained.
    std::env::set_var("GIT_CONFIG_GLOBAL", &global);
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");

    let api = client(&url, &user, &token);
    assert_eq!(api.login().unwrap(), user);
    // The registration check: the full token has every scope it needs.
    let access = api.check_access(&user);
    assert!(access.ok(), "{access:?}");
    assert_eq!(access.can_create_repository, Some(true), "{access:?}");
    assert_eq!(access.can_write_repository, Some(true), "{access:?}");
    assert_eq!(access.root_url_status, RootUrlStatus::Ok, "{access:?}");
    let name = format!("m4-e2e-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);

    // A repository-only token is stopped by the plan, before any change.
    if let Ok(repo_token) = std::env::var("VCC_GIT_SYNC_M4_FORGEJO_REPO_TOKEN") {
        let limited = client(&url, &user, &repo_token);
        let access = limited.check_access(&user);
        assert_eq!(access.token_valid, Some(true), "{access:?}");
        assert_eq!(access.can_create_repository, Some(false), "{access:?}");
        assert_eq!(access.can_write_repository, Some(true), "{access:?}");
        assert_eq!(access.root_url_status, RootUrlStatus::Ok, "{access:?}");
        assert!(
            access
                .problems
                .iter()
                .any(|p| p.contains("user の読み書き")),
            "{access:?}"
        );
        let source = tmp.join("limited-source");
        write_project(&source);
        let project = tmp.join("limited");
        sandbox_copy(&source, Some(&project)).unwrap();
        let plan = prepare(&project, Some(&name), &limited).unwrap();
        assert!(!plan.can_run, "{plan:?}");
        assert!(
            plan.stop_reasons.iter().any(|r| r.contains("write:user")),
            "{plan:?}"
        );
        let report = onboard(
            &OnboardRequest {
                path: project.clone(),
                repo_name: name.clone(),
                host: Some("pc-a".to_string()),
                unity: None,
                in_place: false,
                http_token: None,
                token_server: None,
                plain_http: Vec::new(),
                choices: Default::default(),
                fail_at: None,
            },
            &limited,
        )
        .unwrap();
        assert_eq!(report.status, "blocked", "{report:?}");
        assert!(!project.join(".git").exists());
        assert!(api.get_repo(&user, &name).unwrap().is_none());
        // Listing still works with the repository scope alone.
        list_server_projects(&limited, &[]).unwrap();
    }

    let source = tmp.join("source");
    write_project(&source);
    let project = tmp.join("pc-a");
    sandbox_copy(&source, Some(&project)).unwrap();
    let report = onboard(
        &OnboardRequest {
            path: project.clone(),
            repo_name: name.clone(),
            host: Some("pc-a".to_string()),
            unity: None,
            in_place: false,
            http_token: None,
            token_server: None,
            plain_http: Vec::new(),
            choices: Default::default(),
            fail_at: None,
        },
        &api,
    )
    .unwrap();
    assert_eq!(report.status, "done", "{report:?}");
    assert!(report.steps.contains(&"protect".to_string()), "{report:?}");
    assert!(report.warnings.is_empty(), "{report:?}");
    let repo = api.get_repo(&user, &name).unwrap().unwrap();
    assert!(repo.private);
    assert!(api.main_protected(&repo).unwrap(), "main is protected");
    // `empty` lags behind a push on Forgejo, so it is not checked here.
    assert_eq!(repo.default_branch, "main");
    let lock = Command::new("git")
        .current_dir(&project)
        .args(["ls-remote", "origin", "refs/vcc-git-sync/lock"])
        .output()
        .unwrap();
    assert!(lock.status.success());
    assert!(String::from_utf8_lossy(&lock.stdout).trim().is_empty());

    // The same name again is "taken", case-insensitively.
    let other = tmp.join("pc-a-other");
    sandbox_copy(&source, Some(&other)).unwrap();
    let plan = prepare(&other, Some(&name.to_uppercase()), &api).unwrap();
    assert!(plan.name_taken.is_some(), "{plan:?}");

    // Forgejo finishes a push in the background; until then the raw file
    // answers 404 and the repository is not listed yet.
    let mut entry = None;
    for _ in 0..40 {
        let listing = list_server_projects(&api, &[]).unwrap();
        entry = listing.projects.into_iter().find(|p| p.repo.name == name);
        if entry.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let entry = entry.expect("the imported repository is listed within 10 s");
    assert_eq!(Some(entry.project_id.clone()), report.project_id);

    let dest: PathBuf = tmp.join("mac").join(&name);
    let missing = tmp.join("missing-vrc-get").display().to_string();
    let make = move |path: &Path, remote: &str| {
        let id = vcc_git_sync::identity::identity_for(path, None, Some("pc-b".to_string()))?;
        Ok(EngineOptions::new(remote, id.owner, id.host)
            .disk_margin_bytes(0)
            .vrc_get(missing.clone()))
    };
    let cloned = clone_project(
        &CloneRequest {
            repo: entry.repo,
            dest: dest.clone(),
        },
        &api,
        std::slice::from_ref(&project),
        &make,
    )
    .unwrap();
    assert_eq!(cloned.status, "done", "{cloned:?}");
    assert_eq!(fs::read(dest.join("Assets").join("pic.png")).unwrap(), PNG);
    let _ = fs::remove_dir_all(&tmp);
}
