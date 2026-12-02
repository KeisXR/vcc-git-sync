// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A Forgejo stand-in for the M4 tests: each repository is a bare
//! repository `<root>/<name>.git` and its clone URL is a `file://` URL.

// Each test binary uses a different part of the stand-in.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;

use vcc_git_sync::forgejo::{CreateOutcome, Protection, RootUrlCheck, ServerApi, ServerRepo};
use vcc_git_sync::pathsafe::file_url;
use vcc_git_sync::{Error, Result};

pub const OWNER: &str = "alice";

pub fn bare_ref(bare: &Path, name: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["rev-parse", "--verify", "--quiet", name])
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn bare_rev(bare: &Path) -> Option<String> {
    bare_ref(bare, "refs/heads/main")
}

/// Forgejo stand-in. Each repository is `<root>/<name>.git`.
pub struct FakeServer {
    root: PathBuf,
    pub repos: Mutex<Vec<ServerRepo>>,
    next: AtomicI64,
    pub offline: AtomicBool,
    pub fail_create: AtomicBool,
    pub creates: AtomicU64,
    /// What `login` answers (Forgejo user names ignore case).
    pub login_name: Mutex<String>,
    /// Repositories whose `main` is protected.
    pub protected: Mutex<Vec<String>>,
    /// `protect_main` fails (no permission, old server).
    pub fail_protect: AtomicBool,
    /// `create:<name>`, `protect:<name>:<main oid or empty>` in call order.
    pub events: Mutex<Vec<String>>,
    /// Simulated `ROOT_URL` check result.
    pub root_url: Mutex<RootUrlCheck>,
}

impl FakeServer {
    pub fn new(root: &Path) -> Self {
        fs::create_dir_all(root).unwrap();
        Self {
            root: root.to_path_buf(),
            repos: Mutex::new(Vec::new()),
            next: AtomicI64::new(100),
            offline: AtomicBool::new(false),
            fail_create: AtomicBool::new(false),
            creates: AtomicU64::new(0),
            login_name: Mutex::new(OWNER.to_string()),
            protected: Mutex::new(Vec::new()),
            fail_protect: AtomicBool::new(false),
            events: Mutex::new(Vec::new()),
            root_url: Mutex::new(RootUrlCheck::unknown()),
        }
    }

    pub fn bare(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.git"))
    }

    pub fn url(&self, name: &str) -> String {
        file_url(&self.bare(name)).unwrap()
    }

    pub fn make(&self, name: &str) -> ServerRepo {
        let bare = self.bare(name);
        let status = Command::new("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&bare)
            .status()
            .unwrap();
        assert!(status.success());
        let repo = ServerRepo {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            owner: OWNER.to_string(),
            name: name.to_string(),
            clone_url: self.url(name),
            default_branch: "main".to_string(),
            empty: true,
            private: true,
            updated_at: "2026-12-01T00:00:00Z".to_string(),
            size_kb: 0,
        };
        self.repos.lock().unwrap().push(repo.clone());
        repo
    }

    pub fn set_default_branch(&self, name: &str, branch: &str) {
        for repo in self.repos.lock().unwrap().iter_mut() {
            if repo.name == name {
                repo.default_branch = branch.to_string();
            }
        }
    }

    fn fresh(&self, mut repo: ServerRepo) -> ServerRepo {
        repo.empty = bare_rev(&self.bare(&repo.name)).is_none();
        repo
    }

    fn online(&self) -> Result<()> {
        if self.offline.load(Ordering::Relaxed) {
            Err(Error::Offline("fake server is offline".to_string()))
        } else {
            Ok(())
        }
    }
}

impl ServerApi for FakeServer {
    fn login(&self) -> Result<String> {
        self.online()?;
        Ok(self.login_name.lock().unwrap().clone())
    }

    fn list_repos(&self) -> Result<Vec<ServerRepo>> {
        self.online()?;
        let repos = self.repos.lock().unwrap().clone();
        Ok(repos.into_iter().map(|repo| self.fresh(repo)).collect())
    }

    fn get_repo(&self, owner: &str, name: &str) -> Result<Option<ServerRepo>> {
        self.online()?;
        if !owner.eq_ignore_ascii_case(OWNER) {
            return Ok(None);
        }
        let found = self
            .repos
            .lock()
            .unwrap()
            .iter()
            .find(|repo| repo.name.eq_ignore_ascii_case(name))
            .cloned();
        Ok(found.map(|repo| self.fresh(repo)))
    }

    fn project_file(&self, repo: &ServerRepo) -> Result<Option<Vec<u8>>> {
        self.online()?;
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(self.bare(&repo.name))
            .args(["show", "main:.vcc-git-sync/project.json"])
            .output()
            .unwrap();
        Ok(output.status.success().then_some(output.stdout))
    }

    fn create_repo(&self, name: &str) -> Result<CreateOutcome> {
        self.online()?;
        if self.fail_create.load(Ordering::Relaxed) {
            return Err(Error::Offline("fake create failed".to_string()));
        }
        if self.get_repo(OWNER, name)?.is_some() {
            return Ok(CreateOutcome::Exists);
        }
        self.creates.fetch_add(1, Ordering::Relaxed);
        self.events.lock().unwrap().push(format!("create:{name}"));
        Ok(CreateOutcome::Created(self.make(name)))
    }

    fn protect_main(&self, repo: &ServerRepo) -> Result<Protection> {
        self.online()?;
        let main = bare_rev(&self.bare(&repo.name)).unwrap_or_default();
        self.events
            .lock()
            .unwrap()
            .push(format!("protect:{}:{main}", repo.name));
        if self.fail_protect.load(Ordering::Relaxed) {
            return Err(Error::message("権限がありません（403）"));
        }
        let mut protected = self.protected.lock().unwrap();
        if protected.iter().any(|name| name == &repo.name) {
            return Ok(Protection::AlreadyProtected);
        }
        protected.push(repo.name.clone());
        Ok(Protection::Applied)
    }

    fn main_protected(&self, repo: &ServerRepo) -> Result<bool> {
        self.online()?;
        Ok(self
            .protected
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == &repo.name))
    }

    fn root_url_check(&self) -> RootUrlCheck {
        self.root_url.lock().unwrap().clone()
    }
}
