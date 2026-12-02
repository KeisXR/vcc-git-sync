// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Prebuilt worlds for the integration tests.
//!
//! Most tests start from "PC-A has already pushed". Building that state takes
//! about 60 `git` processes, which is seconds each on Windows. Each test binary
//! builds it once through the real engine, and every test gets its own copy.
//! The tests that check the first push itself still build their world by hand.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use vcc_git_sync::sandbox::sandbox_mark_path;

const MARK_SUFFIX: &str = ".vcc-git-sync-sandbox.json";
const READY_MARKER: &str = ".ready";
const STALE_TEMPLATE: Duration = Duration::from_secs(60 * 60);

/// Where a template keeps a spare clone. [`copy_peer`] hands out copies of it.
#[allow(dead_code)]
pub const TEMPLATE_PEER: &str = "template-peer";

/// Build or reuse a template directory keyed by `(name, current_exe stamp)`.
///
/// Sharing the read-only template across processes lets runners that spawn one
/// process per test (such as `cargo-nextest`) build each world once per build
/// instead of once per test, while still rebuilding whenever the test binary is
/// recompiled. Each test copies the template into its own fresh temp directory
/// via [`instantiate`] and never mutates the template itself.
pub fn build_template(name: &str, build: impl FnOnce(&Path)) -> PathBuf {
    let parent = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(parent).unwrap();
    let prefix = format!("template-{name}-");
    let stamp = exe_stamp();
    let dir_name = format!("{prefix}{stamp}");
    let lock_name = format!("{dir_name}.lock");
    let root = parent.join(&dir_name);
    let ready = root.join(READY_MARKER);
    if ready.is_file() {
        return root;
    }

    let lock_path = parent.join(&lock_name);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    let mut lock = fd_lock::RwLock::new(lock_file);
    let _guard = lock.write().unwrap();

    if ready.is_file() {
        return root;
    }
    remove_stale_templates(parent, &prefix, &dir_name, &lock_name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    build(&root);
    fs::write(&ready, b"ready\n").unwrap();
    root
}

fn exe_stamp() -> String {
    let meta = std::env::current_exe()
        .ok()
        .and_then(|path| fs::metadata(path).ok());
    if let Some(meta) = meta {
        let len = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|dur| dur.as_nanos())
            .unwrap_or(0);
        return format!("{len}-{mtime}");
    }
    format!("pid-{}", std::process::id())
}

fn remove_stale_templates(parent: &Path, prefix: &str, keep_dir: &str, keep_lock: &str) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if !name.starts_with(prefix) || name == keep_dir || name == keep_lock {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE_TEMPLATE);
        if stale {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Copy a template into `dest` and point it at the copy of its bare remote.
///
/// `checkouts` lists each checkout with the `source` of its sandbox mark. The
/// marks hold absolute paths, so they are written again instead of copied.
pub fn instantiate(template: &Path, dest: &Path, bare: &str, checkouts: &[(&str, &str)]) {
    copy_tree(template, dest);
    let from = vcc_git_sync::pathsafe::file_url(&template.join(bare)).unwrap();
    let to = vcc_git_sync::pathsafe::file_url(&dest.join(bare)).unwrap();
    for (checkout, source) in checkouts {
        adopt(&dest.join(checkout), &from, &to, &dest.join(source));
    }
}

/// Copy the template's spare clone to `dest/name`.
///
/// This stands in for a clone only while the remote is still at the template's
/// commit, so the caller must check that.
#[allow(dead_code)]
pub fn copy_peer(template: &Path, dest: &Path, bare: &str, name: &str) -> PathBuf {
    let path = dest.join(name);
    copy_tree(&template.join(TEMPLATE_PEER), &path);
    let from = vcc_git_sync::pathsafe::file_url(&template.join(bare)).unwrap();
    let to = vcc_git_sync::pathsafe::file_url(&dest.join(bare)).unwrap();
    adopt(&path, &from, &to, &dest.join(bare));
    path
}

fn adopt(checkout: &Path, from: &str, to: &str, source: &Path) {
    let git = checkout.join(".git");
    for file in [git.join("config"), git.join("FETCH_HEAD")] {
        if let Ok(text) = fs::read_to_string(&file) {
            fs::write(&file, text.replace(from, to)).unwrap();
        }
    }
    vcc_git_sync::sandbox::mark_existing_sandbox(checkout, source).unwrap();
    assert!(sandbox_mark_path(checkout).unwrap().is_file());
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == TEMPLATE_PEER
            || name == READY_MARKER
            || name.to_string_lossy().ends_with(MARK_SUFFIX)
        {
            continue;
        }
        let target = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}
