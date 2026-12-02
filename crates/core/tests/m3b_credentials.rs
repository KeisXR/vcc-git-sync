// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Token registration goes to the git credential helper and nowhere else.
//! A fake helper (a shell script) stands in for the OS store. The real
//! Windows Credential Manager is checked on a Windows PC (docs/M3B-RESULTS.md).
//! Unix only: the fake helper is a shell script.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use vcc_git_sync::credentials::CredentialStore;

const TOKEN: &str = "tok-SECRET-0123456789abcdef";
const URL: &str = "https://forgejo.example.test/";

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "vcc-git-sync-m3b-cred-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A helper that keeps `password=` lines in `vault` and returns them on `get`.
fn fake_helper(dir: &Path) -> (CredentialStore, PathBuf) {
    let vault = dir.join("vault.txt");
    let script = dir.join("helper.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nvault='{}'\ncase \"$1\" in\n  store) cat > \"$vault\" ;;\n  get) cat >/dev/null; [ -f \"$vault\" ] && cat \"$vault\" ;;\n  erase) cat >/dev/null; rm -f \"$vault\" ;;\nesac\n",
            vault.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let config = dir.join("gitconfig");
    fs::write(
        &config,
        format!("[credential]\n\thelper = {}\n", script.display()),
    )
    .unwrap();
    (
        CredentialStore {
            config_file: Some(config),
        },
        vault,
    )
}

#[test]
fn the_token_goes_to_the_helper_and_is_found_again_without_being_returned() {
    let dir = temp("ok");
    let (store, vault) = fake_helper(&dir);
    assert!(!store.is_registered(URL, "alice").unwrap());
    store.register(URL, "alice", TOKEN).unwrap();
    assert!(fs::read_to_string(&vault).unwrap().contains(TOKEN));
    assert!(store.is_registered(URL, "alice").unwrap());
    store.forget(URL, "alice").unwrap();
    assert!(!vault.exists());
    // The app's own directory holds no copy.
    for entry in fs::read_dir(&dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "vault.txt" {
            continue;
        }
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        assert!(!text.contains(TOKEN), "{name} holds the token");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_plaintext_store_helper_is_refused_and_nothing_is_saved() {
    let dir = temp("store");
    let config = dir.join("gitconfig");
    let file = dir.join("creds");
    fs::write(
        &config,
        format!("[credential]\n\thelper = store --file {}\n", file.display()),
    )
    .unwrap();
    let store = CredentialStore {
        config_file: Some(config),
    };
    let err = store.register(URL, "alice", TOKEN).unwrap_err().to_string();
    assert!(err.contains("平文"), "{err}");
    assert!(!err.contains(TOKEN));
    assert!(!file.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn no_helper_means_nothing_is_saved() {
    let dir = temp("none");
    let config = dir.join("gitconfig");
    fs::write(&config, "[user]\n\tname = x\n").unwrap();
    let store = CredentialStore {
        config_file: Some(config),
    };
    let err = store.register(URL, "alice", TOKEN).unwrap_err().to_string();
    assert!(err.contains("ヘルパー"), "{err}");
    assert!(!err.contains(TOKEN));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bad_inputs_are_refused_before_git_runs() {
    let dir = temp("bad");
    let (store, vault) = fake_helper(&dir);
    for (url, user, token) in [
        ("https://alice:tok@forgejo.example.test/", "alice", TOKEN),
        ("ftp://forgejo.example.test/", "alice", TOKEN),
        (URL, "", TOKEN),
        (URL, "alice", "short"),
        (URL, "alice", "has space in token"),
        (URL, "alice", "line\nbreak-token-123"),
    ] {
        let err = store.register(url, user, token).unwrap_err().to_string();
        assert!(!err.contains("SECRET"), "{err}");
    }
    assert!(!vault.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fill_returns_the_stored_secret_for_the_api_without_printing_it() {
    let dir = temp("fill");
    let (store, _vault) = fake_helper(&dir);
    assert!(store.fill(URL, Some("alice")).unwrap().is_none());
    store.register(URL, "alice", TOKEN).unwrap();
    let secret = store.fill(URL, Some("alice")).unwrap().unwrap();
    assert_eq!(secret.username(), "alice");
    assert!(!format!("{secret:?}").contains(TOKEN));
    // Without a user name (a browser sign-in answers only this way).
    assert!(store.fill(URL, None).unwrap().is_some());
    assert!(store.fill("https://user:pw@host/", None).is_err());
    let _ = fs::remove_dir_all(&dir);
}
