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
use std::time::Duration;

use vcc_git_sync::sandbox::sandbox_mark_path;

const MARK_SUFFIX: &str = ".vcc-git-sync-sandbox.json";
const STALE_TEMPLATE: Duration = Duration::from_secs(60 * 60);

/// Where a template keeps a spare clone. [`copy_peer`] hands out copies of it.
#[allow(dead_code)]
pub const TEMPLATE_PEER: &str = "template-peer";

/// Build a template directory for this process.
///
/// Statics are never dropped, so a template outlives the test binary. It lives
/// under the target directory, and the next run clears what an older run left.
pub fn build_template(name: &str, build: impl FnOnce(&Path)) -> PathBuf {
    let parent = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let prefix = format!("template-{name}-");
    remove_stale_templates(parent, &prefix);
    let root = parent.join(format!("{prefix}{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    build(&root);
    root
}

fn remove_stale_templates(parent: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE_TEMPLATE);
        if stale && entry.file_name().to_string_lossy().starts_with(prefix) {
            let _ = fs::remove_dir_all(entry.path());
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
        if name == TEMPLATE_PEER || name.to_string_lossy().ends_with(MARK_SUFFIX) {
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
