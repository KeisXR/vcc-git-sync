// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Git operations for the M0 sync core.
//!
//! Every command goes through [`validate_git_args`] before `git` is spawned.
//! `main` is never force-pushed. Lock updates are compare-and-swap on
//! `refs/vcc-git-sync/lock` only.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::packages::{classify_packages_with, package_warnings};
use crate::pathsafe::{git_posix_path, paths_overlap};
use crate::redact::{redact, redact_with_secrets, remote_has_userinfo};
use crate::snapshot::sha256_file;
use crate::templates::{
    ensure_manifest_eol, install_templates, manifest_json_rel, package_dir_ok, sync_managed_block,
};
use crate::timefmt::{now_rfc3339, stamp_for_path};

mod conflicts;
mod history;
mod names;
pub(crate) use history::{LoggedCommit, TreeEntry};
pub(crate) use names::{fold_name, same_file};

const LOCK_REF: &str = "refs/vcc-git-sync/lock";
const LOCK_FETCH_SPEC: &str = "+refs/vcc-git-sync/lock:refs/vcc-git-sync-remote/lock";
const MAIN_FETCH_SPEC: &str = "+refs/heads/main:refs/remotes/origin/main";
const LFS_POINTER_HEADER: &str = "version https://git-lfs.github.com/spec/v1";
/// Candidate list for [`Repo::lfs_pointers_at_head`].
const LFS_POINTER_GREP: [&str; 8] = [
    "grep",
    "--no-color",
    "-l",
    "-z",
    "--text",
    "-F",
    LFS_POINTER_HEADER,
    "HEAD",
];

#[derive(Default)]
struct LfsPointers {
    pointers: Vec<(String, PointerMeta)>,
    unreadable: Vec<String>,
}

impl LfsPointers {
    /// No pointer and nothing that looks like one.
    fn none(&self) -> bool {
        self.pointers.is_empty() && self.unreadable.is_empty()
    }
}
const STALE_AFTER_MS: i64 = 30 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockBody {
    pub v: u32,
    pub owner: String,
    pub host: String,
    pub session: String,
    pub acquired_at: String,
    pub heartbeat_at: String,
    pub app: String,
}

#[derive(Debug, Clone)]
pub struct LockIdentity {
    pub owner: String,
    pub host: String,
    pub session: String,
    pub app: String,
}

impl LockIdentity {
    pub fn new(owner: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            host: host.into(),
            session: uuid::Uuid::new_v4().to_string(),
            app: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LockView {
    pub oid: String,
    pub body: Option<LockBody>,
    pub raw_message: String,
    pub stale_suspected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LockHandle {
    pub oid: String,
    pub body: LockBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty: bool,
    pub porcelain: String,
    pub operation_in_progress: Option<String>,
    pub unity_open: bool,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitReport {
    pub created: bool,
    pub head: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LfsSizeMismatch {
    pub path: String,
    pub expected: u64,
    pub actual: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LfsOidMismatch {
    pub path: String,
    pub expected: String,
    pub actual: String,
}

/// DESIGN §7.1. Listing `git lfs ls-files` is not enough for `complete`.
#[derive(Debug, Clone, Serialize)]
pub struct LfsRestoreReport {
    pub complete: bool,
    pub applicable: bool,
    pub lfs_available: bool,
    pub fsck_ok: bool,
    pub fsck_detail: String,
    pub pointer_files: Vec<String>,
    pub missing_files: Vec<String>,
    pub unreadable_pointers: Vec<String>,
    pub size_mismatches: Vec<LfsSizeMismatch>,
    pub oid_mismatches: Vec<LfsOidMismatch>,
    pub dirty_paths: Vec<String>,
    pub checked: usize,
    /// True only when there was nothing to hash. A real check compares sha256.
    pub size_check_only: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Divergence {
    pub ahead: u32,
    pub behind: u32,
    pub head: String,
    pub origin: Option<String>,
    pub remote_missing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FastForwardReport {
    pub updated: bool,
    pub ahead: u32,
    pub behind: u32,
    pub head: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConflictSave {
    pub branch: String,
    pub committed: bool,
    pub pushed: bool,
    pub push_error: Option<String>,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TouchedCommit {
    pub oid: String,
    pub subject: String,
    pub committed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeFile {
    pub mode: String,
    pub oid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexEdit {
    Put {
        mode: String,
        oid: String,
        path: String,
    },
    Remove {
        path: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct InitialPushReport {
    pub pushed: bool,
    pub released: bool,
    pub head: String,
    pub remote_main: Option<String>,
    /// Current oid when the lock is kept. Oid that was deleted when it was released.
    /// A heartbeat during push replaces the oid from `lock acquire`; this is the new one.
    pub lock_oid: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LockDisk {
    remote: String,
    oid: String,
    owner: String,
}

pub(crate) struct GitOutput {
    pub(crate) status: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl GitOutput {
    fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

/// Reports whether a Unity process is running, given the step name.
pub type UnityProbe = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Environment variable that carries a CLI token to git's credential helper.
/// The token is never a command-line argument; only this name is.
pub const TOKEN_ENV: &str = "VCC_GIT_SYNC_GIT_TOKEN";

/// Start of the [`Error::LockHeld`] detail when another PC created the lock
/// between this PC's read and its push.
pub const LOST_LOCK_RACE: &str = "他の PC が先にロックを取りました。このPCは何も書き換えていません";

/// Space-separated `scheme://host[:port]` values that may receive the token.
/// Only the sync remote's site is listed. Set together with [`TOKEN_ENV`].
pub const TOKEN_HOSTS_ENV: &str = "VCC_GIT_SYNC_GIT_TOKEN_HOSTS";

/// Answers `get` with the token from [`TOKEN_ENV`] and ignores `store` and
/// `erase`, so the token never reaches the OS store. Forgejo checks only the
/// password, so the user name is fixed. Basic auth also works for Git LFS,
/// which refuses a token sent in an `Authorization` header.
///
/// It answers only when `protocol://host` is listed in [`TOKEN_HOSTS_ENV`]:
/// the https site of the sync remote, or its http site when
/// [`crate::transport::token_transport`] allows plain http there. A redirect
/// to another host, port, or scheme gets no answer.
const TOKEN_HELPER: &str = concat!(
    "credential.helper=!f() { p=; h=; ",
    "while IFS= read -r l; do case \"$l\" in ",
    "protocol=*) p=\"${l#protocol=}\";; host=*) h=\"${l#host=}\";; esac; done; ",
    "test \"$1\" = get && test -n \"$p\" && test -n \"$h\" || return 0; ",
    "for a in $VCC_GIT_SYNC_GIT_TOKEN_HOSTS; do if test \"$a\" = \"$p://$h\"; then ",
    "printf 'username=vcc-git-sync\\npassword=%s\\n' \"$VCC_GIT_SYNC_GIT_TOKEN\"; return 0; fi; done; }; f"
);

#[derive(Clone)]
pub struct Repo {
    path: PathBuf,
    secrets: Vec<String>,
    http_token: Option<String>,
    /// `scheme://host[:port]` the token may be sent to. Empty means none.
    token_hosts: Vec<String>,
    /// Server URLs the user allowed for plain http (see [`crate::transport`]).
    plain_http_ok: Vec<String>,
    unity_gate: Option<UnityProbe>,
    progress: Option<crate::progress::ProgressContext>,
}

pub fn new_install_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn unity_lockfile_present(repo: &Path) -> bool {
    let lock = repo.join("Temp").join("UnityLockfile");
    match fs::symlink_metadata(&lock) {
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

pub fn init_repository(path: &Path) -> Result<Repo> {
    if path.join(".git").exists() {
        return Err(Error::message(
            "already a git repository; refusing to re-initialize",
        ));
    }
    fs::create_dir_all(path).map_err(|e| Error::io(path, e))?;
    let mut init = crate::process::command("git");
    harden_git(&mut init, true);
    let init = init
        .current_dir(path)
        .args(["init", "-b", "main"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io(path, e))?;
    if !init.status.success() {
        return Err(Error::Git {
            status: init.status.code().unwrap_or(-1),
            output: String::from_utf8_lossy(&init.stderr).into_owned(),
        });
    }
    local_config(path, "core.autocrlf", "false")?;
    local_config(path, "core.precomposeunicode", "true")?;
    if cfg!(windows) {
        local_config(path, "core.longpaths", "true")?;
    }
    install_templates(path)?;
    install_lfs_local(path)?;
    Repo::open(path)
}

/// Clone `url` into `dest`, which must not exist or be an empty directory
/// (DESIGN §10A.4 C). LFS files are left as pointers; the engine's pull
/// fetches and checks them out, so "synced" waits for them (I-6). The clone
/// gets the same local settings as [`init_repository`], and LFS is installed
/// in the clone itself so it does not depend on the PC's global config.
pub fn clone_repository(url: &str, dest: &Path) -> Result<Repo> {
    clone_repository_with_token(url, dest, None)
}

/// [`clone_repository`] with a CLI token (`--token-env`) for the clone's
/// own fetch: `(token, plain_http)`, where `plain_http` lists the servers
/// the user allowed for plain http. The token is answered only for the
/// site of `url` (as with [`Repo::with_http_token_allowing`]); other
/// configured helpers are not asked and do not store it. A `url` the token
/// may not go to (a file URL, a public plain-http host) gets no token.
/// The returned repository carries the token for the pull that follows.
pub fn clone_repository_with_token(
    url: &str,
    dest: &Path,
    token: Option<(&str, &[String])>,
) -> Result<Repo> {
    clone_repository_with_progress(url, dest, token, None)
}

/// [`clone_repository_with_token`] with optional real-time progress updates.
pub fn clone_repository_with_progress(
    url: &str,
    dest: &Path,
    token: Option<(&str, &[String])>,
    progress: Option<crate::progress::ProgressContext>,
) -> Result<Repo> {
    validate_remote_url(url)?;
    if let Some((token, _)) = token {
        if token.len() < 8
            || token.contains(['\n', '\r', '\0'])
            || token.chars().any(char::is_whitespace)
        {
            return Err(Error::safety(
                "refusing a token that is empty, short, or contains whitespace",
            ));
        }
    }
    let token_site =
        token.and_then(|(token, plain_http)| token_host(url, plain_http).map(|host| (token, host)));
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::message("clone 先がフォルダではありません"));
            }
            let mut entries = fs::read_dir(dest).map_err(|e| Error::io(dest, e))?;
            if entries.next().is_some() {
                return Err(Error::message(
                    "clone 先のフォルダが空ではありません。中身のあるフォルダには展開しません",
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(Error::io(dest, err)),
    }
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| Error::message("clone 先に親フォルダがありません"))?;
    fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    let dest_arg = dest
        .to_str()
        .ok_or_else(|| Error::message("clone 先のパスを文字列にできません"))?;
    let mut last = None;
    for _ in 0..2 {
        let mut cmd = crate::process::command("git");
        harden_git(&mut cmd, true);
        cmd.current_dir(parent)
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env_remove(TOKEN_ENV)
            .env_remove(TOKEN_HOSTS_ENV)
            .stdin(Stdio::null());
        for cfg in [
            "core.autocrlf=false",
            "core.precomposeunicode=true",
            "core.quotepath=false",
        ] {
            cmd.arg("-c").arg(cfg);
        }
        if cfg!(windows) {
            cmd.arg("-c").arg("core.longpaths=true");
        }
        if let Some((token, host)) = &token_site {
            // The empty value clears the configured helpers first.
            cmd.arg("-c")
                .arg("credential.helper=")
                .arg("-c")
                .arg(TOKEN_HELPER)
                .env(TOKEN_ENV, token)
                .env(TOKEN_HOSTS_ENV, host);
        }
        cmd.args([
            "clone",
            "--branch",
            "main",
            "--origin",
            "origin",
            "--no-recurse-submodules",
            "--config",
            "core.autocrlf=false",
            "--config",
            "core.precomposeunicode=true",
        ]);
        if cfg!(windows) {
            cmd.args(["--config", "core.longpaths=true"]);
        }
        if progress.is_some() {
            cmd.arg("--progress");
        }
        cmd.args(["--", url, dest_arg]);
        // The same wide bound as other transfers (see `command_time_limit`).
        let deadline = std::time::Instant::now() + CLONE_TIME_LIMIT;
        let clone_timeout = || {
            Error::message(format!(
                "git clone が {} 分たっても終わらないので止めました。サーバーが応答していない可能性があります（途中のフォルダは残しています）",
                CLONE_TIME_LIMIT.as_secs() / 60
            ))
        };
        let output = if let Some(ctx) = &progress {
            ctx.emit_stage("clone", "リポジトリを取得中", 0, None, None, None, Some(0));
            let mut on_stderr = |seg: &str| {
                if let Some(g) = crate::progress::parse_git_progress_segment(seg) {
                    let pct = crate::progress::map_git_command_percent(false, &g);
                    ctx.emit_stage(
                        "clone",
                        "リポジトリを取得中",
                        g.current.unwrap_or(0),
                        g.total,
                        None,
                        None,
                        Some(pct),
                    );
                }
            };
            crate::process::output_with_progress(
                &mut cmd,
                std::time::Duration::from_millis(80),
                &mut || std::time::Instant::now() >= deadline,
                crate::process::ProgressStream {
                    lfs_progress_path: None,
                    on_stderr_segment: Some(&mut on_stderr),
                    on_lfs_line: None,
                },
            )
            .map_err(|e| Error::io(parent, e))?
            .ok_or_else(clone_timeout)?
        } else {
            crate::process::output_with_stop(&mut cmd, ABORT_POLL, &mut || {
                std::time::Instant::now() >= deadline
            })
            .map_err(|e| Error::io(parent, e))?
            .ok_or_else(clone_timeout)?
        };
        if output.status.success() {
            last = None;
            break;
        }
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let retry = auth_expired(&stderr) && !dest.join(".git").exists();
        last = Some(Error::Git {
            status: output.status.code().unwrap_or(-1),
            output: crate::redact::redact(&stderr),
        });
        if !retry {
            break;
        }
    }
    if let Some(err) = last {
        return Err(err);
    }
    install_lfs_local(dest)?;
    if let Some(ctx) = &progress {
        ctx.emit_stage(
            "clone",
            "リポジトリを取得中",
            1,
            Some(1),
            None,
            None,
            Some(100),
        );
    }
    match token {
        Some((token, plain_http)) => {
            Repo::open(dest)?.with_http_token_allowing(token.to_string(), plain_http)
        }
        None => Repo::open(dest),
    }
}

pub(crate) fn install_lfs_local(path: &Path) -> Result<()> {
    let mut cmd = crate::process::command("git");
    // No `core.hooksPath` override: git-lfs writes its hooks wherever that
    // points. They never run (every other call sets it), and `--local`
    // is needed only for the `filter.lfs.*` settings.
    harden_git(&mut cmd, false);
    let output = cmd
        .current_dir(path)
        .args(["lfs", "install", "--local"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io(path, e))?;
    if output.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if lfs_text_missing(&text) {
        return Ok(());
    }
    Err(Error::Git {
        status: output.status.code().unwrap_or(-1),
        output: text,
    })
}

fn local_config(path: &Path, key: &str, value: &str) -> Result<()> {
    let mut cmd = crate::process::command("git");
    harden_git(&mut cmd, true);
    let output = cmd
        .current_dir(path)
        .args(["config", key, value])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io(path, e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Git {
            status: output.status.code().unwrap_or(-1),
            output: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// How often a running fetch asks whether Unity has opened. The probe caches
/// its listing for `WATCH_TTL`, so this does not start a listing each time.
const ABORT_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Upper bound for `git clone` (a first download of every LFS pointer and
/// the history can be large).
const CLONE_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

impl Repo {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let git = path.join(".git");
        if git.is_file() {
            return Err(Error::safety(
                "refusing a linked worktree; its gitdir may live outside this directory",
            ));
        }
        if matches!(fs::symlink_metadata(&git), Ok(meta) if meta.file_type().is_symlink()) {
            return Err(Error::safety("refusing a symlinked .git directory"));
        }
        let is_repo = git.is_dir() || path.join("HEAD").is_file();
        if !is_repo {
            return Err(Error::message(format!(
                "not a git repository: {}",
                path.display()
            )));
        }
        Ok(Self {
            path,
            secrets: Vec::new(),
            http_token: None,
            token_hosts: Vec::new(),
            plain_http_ok: Vec::new(),
            unity_gate: None,
            progress: None,
        })
    }

    pub fn with_progress(mut self, progress: Option<crate::progress::ProgressContext>) -> Self {
        self.progress = progress;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The last gate before a main-changing operation also asks the probe,
    /// so a Unity that started after the engine's pre-check is still seen.
    pub fn with_unity_gate(mut self, gate: Option<UnityProbe>) -> Self {
        self.unity_gate = gate;
        self
    }

    fn unity_blocked(&self, op: &str) -> bool {
        unity_lockfile_present(&self.path)
            || self
                .unity_gate
                .as_ref()
                .is_some_and(|gate| gate(&format!("gate:{op}")))
    }

    /// Git and Git LFS receive the token through a credential helper that
    /// reads [`TOKEN_ENV`]. Other configured helpers (Git Credential Manager,
    /// osxkeychain) are not asked and do not store it.
    ///
    /// The helper answers only for the site of `origin`, read here, and
    /// sites added with [`Self::allow_http_token_for`]. Any other host that
    /// asks, for example after a redirect, gets nothing. A plain http site
    /// counts only when [`crate::transport::token_transport`] allows it.
    pub fn with_http_token(self, token: impl Into<String>) -> Result<Self> {
        self.with_http_token_allowing(token, &[])
    }

    /// [`Self::with_http_token`] where `plain_http` lists server URLs the
    /// user explicitly allowed for plain http (outside the LAN rule).
    pub fn with_http_token_allowing(
        mut self,
        token: impl Into<String>,
        plain_http: &[String],
    ) -> Result<Self> {
        self.plain_http_ok = plain_http.to_vec();
        let token = token.into();
        if token.len() < 8
            || token.contains(['\n', '\r', '\0'])
            || token.chars().any(char::is_whitespace)
        {
            return Err(Error::safety(
                "refusing a token that is empty, short, or contains whitespace",
            ));
        }
        self.http_token = Some(token.clone());
        self.secrets.push(token);
        if let Ok(out) = self.run(&["remote", "get-url", "origin"]) {
            if out.status == 0 {
                let origin = out.stdout.trim().to_string();
                self = self.allow_http_token_for(&origin);
            }
        }
        Ok(self)
    }

    /// Lets the token go to the site of an https remote URL, or of an http
    /// one that [`crate::transport::token_transport`] allows. Other URLs
    /// (file, ssh, a public http host, userinfo, an unusual host) add nothing.
    pub fn allow_http_token_for(mut self, remote_url: &str) -> Self {
        if let Some(host) = token_host(remote_url, &self.plain_http_ok) {
            if !self.token_hosts.contains(&host) {
                self.token_hosts.push(host);
            }
        }
        self
    }

    pub fn status(&self) -> Result<StatusReport> {
        let branch = self.head_branch()?;
        let head = self.try_rev_parse("HEAD")?;
        let porcelain = self.run_ok(&["status", "--porcelain=v1"])?;
        let dirty = !porcelain.stdout.trim().is_empty();
        let (ahead, behind) = if self.try_rev_parse("refs/remotes/origin/main")?.is_some() {
            let (behind, ahead) = self.counts()?;
            (Some(ahead), Some(behind))
        } else {
            (None, None)
        };
        Ok(StatusReport {
            branch,
            head,
            dirty,
            porcelain: porcelain.stdout,
            operation_in_progress: self.operation_in_progress(),
            unity_open: unity_lockfile_present(&self.path),
            ahead,
            behind,
        })
    }

    pub fn commit_all(&self, message: &str) -> Result<CommitReport> {
        self.commit_all_with(message, false)
    }

    /// `track_packages_content` keeps VPM package directories in Git.
    pub fn commit_all_with(
        &self,
        message: &str,
        track_packages_content: bool,
    ) -> Result<CommitReport> {
        self.commit_prepared(message, track_packages_content, None, true)
    }

    /// [`Self::commit_all`] that never rewrites a worktree file. A new
    /// manifest JSON with CRLF stays CRLF on disk (its blob is still LF, and
    /// Git reports it clean). Used when sync is started in a real project,
    /// where the start must not change the content of the user's files.
    pub fn commit_all_keep_worktree(&self, message: &str) -> Result<CommitReport> {
        self.commit_prepared(message, false, None, false)
    }

    pub(crate) fn commit_auto(&self, host: &str, stamp: &str) -> Result<CommitReport> {
        self.commit_prepared("auto", false, Some((host, stamp)), true)
    }

    fn commit_prepared(
        &self,
        message: &str,
        track_packages_content: bool,
        auto: Option<(&str, &str)>,
        refresh_manifests: bool,
    ) -> Result<CommitReport> {
        self.require_idle_main("commit")?;
        if !message_ok(message) {
            return Err(Error::message("commit message is empty or starts with '-'"));
        }
        if let Some(ctx) = &self.progress {
            ctx.emit_stage("commit", "変更を集計・記録中", 0, None, None, None, Some(0));
        }
        let warnings = self.prepare_packages(track_packages_content)?;
        let fresh_manifests = self.stage_all_preserving_tracked_manifests()?;
        if self.staged_symlink()? {
            self.run_ok(&["reset", "-q"])?;
            return Err(Error::safety(
                "refusing to commit a symlink; the worktree was left unchanged and the index was returned to HEAD",
            ));
        }
        // Count the final index, after generated ignore/attribute files and
        // manifest EOL preservation. Worktree status before staging includes
        // files that are ignored or restored, and misses generated files.
        let staged = self.run_ok(&["diff", "--cached", "--name-status", "--no-renames", "-z"])?;
        if staged.stdout.is_empty() {
            if let Some(ctx) = &self.progress {
                ctx.emit_stage(
                    "commit",
                    "変更を集計・記録中",
                    0,
                    Some(0),
                    None,
                    None,
                    Some(100),
                );
            }
            return Ok(CommitReport {
                created: false,
                head: self.try_rev_parse("HEAD")?,
                warnings,
            });
        }
        let (changed, deleted) = staged_file_counts(&staged.stdout);
        let staged_count = u64::from(changed + deleted);
        let total_staged = Some(staged_count);
        if let Some(ctx) = &self.progress {
            ctx.emit_stage(
                "commit",
                "変更を記録中",
                0,
                total_staged,
                None,
                None,
                Some(50),
            );
        }
        let message = if let Some((host, stamp)) = auto {
            format!("auto: {host} {stamp} (+{changed}/-{deleted} files)")
        } else {
            message.to_string()
        };
        self.run_ok(&["commit", "-m", &message])?;
        let fresh_manifests = if refresh_manifests {
            fresh_manifests
        } else {
            Vec::new()
        };
        if !fresh_manifests.is_empty() {
            let blobs = self.head_files_bytes(&fresh_manifests)?;
            let mut refreshed = Vec::new();
            for (rel, bytes) in fresh_manifests.into_iter().zip(blobs) {
                if let Some(bytes) = bytes {
                    // Git leaves a just-added CRLF worktree in place when the
                    // clean filter already matches the index. Write the LF blob
                    // and refresh the index stat so status does not stay dirty.
                    let path = self.path.join(rel);
                    fs::write(&path, bytes).map_err(|err| Error::io(&path, err))?;
                    refreshed.push(rel);
                }
            }
            if !refreshed.is_empty() {
                let mut args = vec!["add", "--"];
                args.extend(refreshed);
                self.run_ok(&args)?;
            }
        }
        if let Some(ctx) = &self.progress {
            ctx.emit_stage(
                "commit",
                "変更を記録しました",
                staged_count,
                total_staged,
                None,
                None,
                Some(100),
            );
        }
        Ok(CommitReport {
            created: true,
            head: self.try_rev_parse("HEAD")?,
            warnings,
        })
    }

    /// Stage the tree. Manifest JSON already in HEAD is put back in the index
    /// when the worktree differs only by CR/LF, so an attributes change does
    /// not rewrite that blob. Newly added manifests are returned so the
    /// worktree can be refreshed to the LF blob after the commit.
    fn stage_all_preserving_tracked_manifests(&self) -> Result<Vec<&'static str>> {
        ensure_manifest_eol(&self.path)?;
        let manifests = [
            "Packages/manifest.json",
            "Packages/packages-lock.json",
            "Packages/vpm-manifest.json",
        ];
        let existing: Vec<&'static str> = manifests
            .into_iter()
            .filter(|rel| self.path.join(rel).is_file())
            .collect();
        let mut preserve = Vec::new();
        let mut fresh = Vec::new();
        if !existing.is_empty() {
            if self.try_rev_parse("HEAD")?.is_none() {
                fresh.extend(existing);
            } else {
                let blobs = self.head_files_bytes(&existing)?;
                for (rel, blob) in existing.into_iter().zip(blobs) {
                    match blob {
                        Some(blob) => {
                            let work = self.path.join(rel);
                            let current = fs::read(&work).map_err(|err| Error::io(&work, err))?;
                            if newline_equivalent(&current, &blob) {
                                preserve.push(rel);
                            }
                        }
                        None => fresh.push(rel),
                    }
                }
            }
        }
        if self.path.join(".gitattributes").is_file() {
            self.run_ok(&["add", "--", ".gitattributes"])?;
        }
        self.run_ok(&["add", "-A"])?;
        // macOS: an NFD file shows up as its NFC spelling and would be added
        // next to its own tracked entry (DESIGN §22, 2026-12-13).
        self.drop_staged_aliases()?;
        if !preserve.is_empty() {
            // Every path in `preserve` was just read from HEAD above.
            let mut args = vec!["reset", "HEAD", "--"];
            args.extend(preserve);
            self.run_ok(&args)?;
        }
        Ok(fresh)
    }

    pub(crate) fn path_in_head(&self, rel: &str) -> Result<bool> {
        if !index_path_ok(rel) {
            return Ok(false);
        }
        let spec = format!("HEAD:{rel}");
        let out = self.run(&["cat-file", "-e", &spec])?;
        Ok(out.status == 0)
    }

    fn head_file_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        if !index_path_ok(rel) {
            return Ok(None);
        }
        let spec = format!("HEAD:{rel}");
        let out = self.run(&["cat-file", "blob", &spec])?;
        if out.status != 0 {
            return Ok(None);
        }
        Ok(Some(out.stdout.into_bytes()))
    }

    pub(crate) fn head_files_bytes(&self, rels: &[&str]) -> Result<Vec<Option<Vec<u8>>>> {
        let mut stdin = String::new();
        let mut indices = Vec::new();
        for (idx, rel) in rels.iter().enumerate() {
            if index_path_ok(rel) {
                stdin.push_str("HEAD:");
                stdin.push_str(rel);
                stdin.push('\n');
                indices.push(idx);
            }
        }
        let mut out = vec![None; rels.len()];
        if indices.is_empty() {
            return Ok(out);
        }
        let raw = self.execute_raw(&["cat-file", "--batch"], Some(stdin.as_bytes()), &[], None)?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        let parsed = parse_cat_file_batch_raw(&raw.stdout);
        for (pos, idx) in indices.into_iter().enumerate() {
            out[idx] = parsed.get(pos).cloned().flatten();
        }
        Ok(out)
    }

    fn prepare_packages(&self, track_packages_content: bool) -> Result<Vec<String>> {
        let report = match classify_packages_with(&self.path, track_packages_content) {
            Ok(report) => report,
            Err(err) => {
                return Ok(vec![format!("package classification skipped: {err}")]);
            }
        };
        let warnings = package_warnings(&report);
        sync_managed_block(&self.path, &report.sync_plan)?;
        if !track_packages_content {
            self.untrack_ignored_packages(&report.ignored_dirs)?;
        }
        Ok(warnings)
    }

    /// Drop ignored package directories from the index and leave the worktree.
    fn untrack_ignored_packages(&self, names: &[String]) -> Result<()> {
        for name in names {
            if !package_dir_ok(name) {
                continue;
            }
            let path = format!("Packages/{name}");
            self.run_ok(&[
                "rm",
                "-r",
                "--cached",
                "-f",
                "--ignore-unmatch",
                "--",
                &path,
            ])?;
        }
        Ok(())
    }

    pub fn acquire_lock(&self, remote_url: &str, id: &LockIdentity) -> Result<LockHandle> {
        self.ensure_origin(remote_url)?;
        check_identity(id)?;
        let current = self.read_lock()?;
        self.acquire_lock_from_view(remote_url, id, current)
    }

    /// Acquire a lock when the caller has already verified `origin` and
    /// observed the lock ref as absent. Still uses `--force-with-lease` CAS on
    /// the empty expectation, so a concurrent race is rejected identically.
    pub(crate) fn acquire_lock_expect_free(
        &self,
        remote_url: &str,
        id: &LockIdentity,
    ) -> Result<LockHandle> {
        check_identity(id)?;
        self.write_new_lock(remote_url, id, "")
    }

    fn acquire_lock_from_view(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        current: Option<LockView>,
    ) -> Result<LockHandle> {
        match current {
            None => self.write_new_lock(remote_url, id, ""),
            Some(view) => match &view.body {
                Some(body) if body.owner == id.owner => {
                    self.write_heartbeat(remote_url, id, &view.oid, body)
                }
                Some(body) => Err(Error::LockHeld {
                    detail: lock_detail(&view.oid, body, view.stale_suspected),
                }),
                None => Err(Error::LockHeld {
                    detail: format!(
                        "oid {}: message is not the lock JSON; refusing to replace it",
                        view.oid
                    ),
                }),
            },
        }
    }

    pub fn heartbeat_lock(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        expected_oid: &str,
    ) -> Result<LockHandle> {
        self.ensure_origin(remote_url)?;
        check_identity(id)?;
        let expected = normalize_oid(expected_oid);
        let view = self
            .read_lock()?
            .ok_or_else(|| Error::message("lock ref is absent; heartbeat was not sent"))?;
        if view.oid != expected {
            return Err(Error::LockHeld {
                detail: format!("remote oid is {}, not the expected {expected}", view.oid),
            });
        }
        match &view.body {
            Some(body) if body.owner == id.owner => {
                self.write_heartbeat(remote_url, id, &view.oid, body)
            }
            Some(body) => Err(Error::LockHeld {
                detail: lock_detail(&view.oid, body, view.stale_suspected),
            }),
            None => Err(Error::LockHeld {
                detail: format!("oid {}: unreadable lock; heartbeat was not sent", view.oid),
            }),
        }
    }

    pub fn steal_lock(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        observed_oid: &str,
    ) -> Result<LockHandle> {
        self.ensure_origin(remote_url)?;
        check_identity(id)?;
        let observed = normalize_oid(observed_oid);
        if !is_oid(&observed) {
            return Err(Error::safety(
                "steal requires the full oid that was shown to the user",
            ));
        }
        let view = self
            .read_lock()?
            .ok_or_else(|| Error::message("lock ref is absent; nothing to take over"))?;
        if view.oid != observed {
            return Err(Error::LockHeld {
                detail: format!(
                    "lock changed from {observed} to {} before the takeover; nothing was written",
                    view.oid
                ),
            });
        }
        self.write_new_lock(remote_url, id, &observed)
    }

    pub fn release_lock(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        expected_oid: &str,
    ) -> Result<()> {
        self.ensure_origin(remote_url)?;
        check_identity(id)?;
        let expected = normalize_oid(expected_oid);
        let Some(view) = self.read_lock()? else {
            self.clear_lock_disk()?;
            return Ok(());
        };
        if view.oid != expected {
            return Err(Error::LockHeld {
                detail: format!(
                    "refusing to delete lock {}: it is not the expected oid {expected}",
                    view.oid
                ),
            });
        }
        match &view.body {
            Some(body) if body.owner == id.owner => {}
            Some(body) => {
                return Err(Error::safety(format!(
                    "refusing to delete a lock owned by {}",
                    lock_detail(&view.oid, body, view.stale_suspected)
                )));
            }
            None => {
                return Err(Error::safety(
                    "refusing to delete a lock whose message is not readable",
                ));
            }
        }
        self.push_lock(&expected, None)?;
        self.clear_lock_disk()?;
        Ok(())
    }

    pub fn lock_status(&self, remote_url: &str) -> Result<Option<LockView>> {
        self.ensure_origin(remote_url)?;
        self.read_lock()
    }

    pub fn read_lock(&self) -> Result<Option<LockView>> {
        let Some(oid) = self.ls_remote(LOCK_REF)? else {
            return Ok(None);
        };
        self.run_ok(&["fetch", "origin", LOCK_FETCH_SPEC])?;
        let fetched = self
            .try_rev_parse("refs/vcc-git-sync-remote/lock")?
            .unwrap_or_default();
        if fetched != oid {
            return Err(Error::message(format!(
                "fetched lock oid {fetched} does not match ls-remote {oid}"
            )));
        }
        let log = self.run_ok(&["log", "-1", "--format=%B", "refs/vcc-git-sync-remote/lock"])?;
        let raw = log.stdout.trim().to_string();
        let body = serde_json::from_str::<LockBody>(&raw).ok();
        let stale = body
            .as_ref()
            .map(|item| is_stale(&item.heartbeat_at))
            .unwrap_or(false);
        Ok(Some(LockView {
            oid,
            body,
            raw_message: raw,
            stale_suspected: stale,
        }))
    }

    pub fn remembered_lock_oid(&self, remote_url: &str) -> Result<Option<String>> {
        let path = self.lock_disk_path();
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let disk: LockDisk = serde_json::from_str(&text)?;
        if disk.remote == remote_url {
            Ok(Some(disk.oid))
        } else {
            Ok(None)
        }
    }

    /// Push `main` while `expected_lock` is still the remote lock oid.
    /// Does not acquire or release the lock. Returns whether a push happened.
    pub fn push_main_held(&self, remote_url: &str, expected_lock: &str) -> Result<bool> {
        self.require_idle_main("push")?;
        self.require_clean("push")?;
        self.require_commit("push")?;
        self.ensure_origin(remote_url)?;
        let expected = normalize_oid(expected_lock);
        self.push_main_non_force(&expected)
    }

    pub fn initial_push(&self, remote_url: &str, id: &LockIdentity) -> Result<InitialPushReport> {
        self.require_idle_main("initial-push")?;
        self.require_clean("initial-push")?;
        self.require_commit("initial-push")?;
        self.ensure_origin(remote_url)?;
        check_identity(id)?;
        // A push must not drop a lock this install already holds for editing.
        // A lock created only for this push is still released after success.
        let current = self.read_lock()?;
        let already_held = current
            .as_ref()
            .and_then(|view| view.body.as_ref())
            .is_some_and(|body| body.owner == id.owner);
        // acquire heartbeats a lock this install already holds, so the oid changes.
        let handle = self.acquire_lock_from_view(remote_url, id, current)?;
        match self.push_main_non_force(&handle.oid) {
            Ok(pushed) => {
                let lock_oid = self.owned_lock_oid(&id.owner)?;
                self.store_lock_disk(remote_url, &lock_oid, &id.owner)?;
                self.finish_push(remote_url, id, &lock_oid, pushed, already_held)
            }
            Err(Error::RemoteHistory { remote_oid }) => {
                if already_held {
                    if let Ok(oid) = self.owned_lock_oid(&id.owner) {
                        let _ = self.store_lock_disk(remote_url, &oid, &id.owner);
                    }
                    return Err(Error::RemoteHistory { remote_oid });
                }
                let lock_oid = self
                    .owned_lock_oid(&id.owner)
                    .unwrap_or_else(|_| handle.oid.clone());
                if let Err(err) = self.release_lock(remote_url, id, &lock_oid) {
                    return Err(Error::message(format!(
                        "remote main {remote_oid} is not a fast-forward of HEAD; push was not attempted. releasing lock {lock_oid} also failed: {err}"
                    )));
                }
                Err(Error::RemoteHistory { remote_oid })
            }
            Err(err) => {
                let now = self
                    .ls_remote(LOCK_REF)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| "absent".to_string());
                Err(Error::message(format!("{err}; lock ref is now {now}")))
            }
        }
    }

    pub fn fast_forward(&self, remote_url: &str) -> Result<FastForwardReport> {
        self.require_idle_main("pull")?;
        self.require_clean("pull")?;
        self.require_commit("pull")?;
        self.ensure_origin(remote_url)?;
        if !self.fetch_main()? {
            return Err(Error::message("remote has no main; refusing to merge"));
        }
        let (behind, ahead) = self.counts()?;
        if ahead > 0 && behind > 0 {
            return Err(Error::Diverged { ahead, behind });
        }
        let head = self.rev_parse("HEAD")?;
        if behind == 0 {
            return Ok(FastForwardReport {
                updated: false,
                ahead,
                behind,
                head,
            });
        }
        self.refuse_incoming_special_entries()?;
        self.run_ok(&["merge", "--ff-only", "origin/main"])?;
        self.restore_collided_twins(Some(&head))?;
        Ok(FastForwardReport {
            updated: true,
            ahead: 0,
            behind,
            head: self.rev_parse("HEAD")?,
        })
    }

    pub fn detect_divergence(&self, remote_url: &str) -> Result<Divergence> {
        self.require_idle_main("diverge")?;
        self.require_commit("diverge")?;
        self.ensure_origin(remote_url)?;
        if !self.fetch_main()? {
            return Ok(Divergence {
                ahead: 0,
                behind: 0,
                head: self.rev_parse("HEAD")?,
                origin: None,
                remote_missing: true,
            });
        }
        let (behind, ahead) = self.counts()?;
        Ok(Divergence {
            ahead,
            behind,
            head: self.rev_parse("HEAD")?,
            origin: self.try_rev_parse("refs/remotes/origin/main")?,
            remote_missing: false,
        })
    }

    pub fn save_conflict(
        &self,
        remote_url: &str,
        install_id: &str,
        host: &str,
    ) -> Result<ConflictSave> {
        self.require_idle_main("conflict-save")?;
        if !host_ok(host) {
            return Err(Error::message(
                "host name is empty or contains whitespace or a slash",
            ));
        }
        let mut committed = false;
        if self.dirty()? {
            let stamp = stamp_for_path();
            let report = self.commit_all(&format!("auto: conflict-save {host} {stamp}"))?;
            committed = report.created;
        }
        self.require_commit("conflict-save")?;
        self.ensure_origin(remote_url)?;
        let head = self.rev_parse("HEAD")?;
        let stamp = stamp_for_path();
        let mut last_error = None;
        for n in 0..20 {
            let branch = conflict_branch_name(install_id, &stamp, &head, n);
            if self
                .ls_remote(&format!("refs/heads/{branch}"))
                .unwrap_or(None)
                .is_some()
            {
                continue;
            }
            let created = self.run(&["branch", &branch, "main"])?;
            if created.status != 0 {
                let text = created.combined();
                if text.contains("already exists") {
                    continue;
                }
                return Err(git_failure(created));
            }
            match self.push_conflict_branch(&branch, &head) {
                Ok(()) => {
                    return Ok(ConflictSave {
                        branch,
                        committed,
                        pushed: true,
                        push_error: None,
                        head,
                    });
                }
                Err(err) if err.is_safety() => return Err(err),
                Err(err) if lease_rejection(&err) => {
                    last_error = Some(err.to_string());
                }
                Err(err) => {
                    return Ok(ConflictSave {
                        branch,
                        committed,
                        pushed: false,
                        push_error: Some(err.to_string()),
                        head,
                    });
                }
            }
        }
        Err(Error::message(last_error.unwrap_or_else(|| {
            "could not choose a free conflict branch name".to_string()
        })))
    }

    pub fn extract_detached(&self, dest: &Path, git_ref: &str) -> Result<()> {
        if self.unity_blocked("extract") {
            return Err(Error::UnityOpen {
                operation: "extract".to_string(),
            });
        }
        if let Some(op) = self.operation_in_progress() {
            return Err(Error::message(format!(
                "extract refused: git {op} is in progress; it was left untouched"
            )));
        }
        if git_ref.is_empty() || git_ref.starts_with('-') {
            return Err(Error::safety(
                "refusing a ref that is empty or starts with '-'",
            ));
        }
        if paths_overlap(&self.path, dest)? {
            return Err(Error::safety(
                "refusing to extract into the repository or a directory that contains it",
            ));
        }
        if dest.exists() {
            return Err(Error::message(format!(
                "extract destination already exists: {}",
                dest.display()
            )));
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
            }
        }
        let dest_text = git_posix_path(dest)?;
        self.run_ok(&["worktree", "add", "--detach", &dest_text, git_ref])?;
        Ok(())
    }

    /// DESIGN §7.1. `complete` requires fsck, a non-pointer worktree, the exact
    /// `size` line from the Git blob, a sha256 match with that blob's oid, and
    /// a clean status on those paths. Rounded `git lfs ls-files -s` text is not used.
    pub fn lfs_restore_status(&self) -> Result<LfsRestoreReport> {
        let mut porcelain = None;
        self.lfs_restore_status_cached(&mut porcelain)
    }

    /// Run LFS restore verification, populating `porcelain_cache` lazily after
    /// `git lfs fsck` so callers can reuse one `git status --porcelain=v1 --untracked-files=all`
    /// without invoking the LFS clean filter before `fsck` checks `.git/lfs/objects`.
    pub(crate) fn lfs_restore_status_cached(
        &self,
        porcelain_cache: &mut Option<String>,
    ) -> Result<LfsRestoreReport> {
        if self.try_rev_parse("HEAD")?.is_none() {
            return Ok(LfsRestoreReport {
                complete: true,
                applicable: false,
                lfs_available: true,
                fsck_ok: true,
                fsck_detail: String::new(),
                pointer_files: Vec::new(),
                missing_files: Vec::new(),
                unreadable_pointers: Vec::new(),
                size_mismatches: Vec::new(),
                oid_mismatches: Vec::new(),
                dirty_paths: Vec::new(),
                checked: 0,
                size_check_only: true,
                detail: "there is no commit yet, so there is nothing to restore".to_string(),
            });
        }
        let need_attr = self.attributes_need_lfs()?;
        if !self.git_lfs_available()? {
            return Ok(lfs_without_binary(need_attr));
        }
        let LfsPointers {
            pointers,
            unreadable: unreadable_at_head,
        } = self.lfs_pointers_at_head()?;
        if pointers.is_empty() && unreadable_at_head.is_empty() {
            return Ok(LfsRestoreReport {
                complete: true,
                applicable: false,
                lfs_available: true,
                fsck_ok: true,
                fsck_detail: String::new(),
                pointer_files: Vec::new(),
                missing_files: Vec::new(),
                unreadable_pointers: Vec::new(),
                size_mismatches: Vec::new(),
                oid_mismatches: Vec::new(),
                dirty_paths: Vec::new(),
                checked: 0,
                size_check_only: true,
                detail: "HEAD has no LFS files, so there is nothing to restore".to_string(),
            });
        }
        let fsck = self.run(&["lfs", "fsck"])?;
        if fsck.status != 0 && lfs_command_missing(&fsck) {
            return Ok(lfs_without_binary(need_attr));
        }
        let fsck_ok = fsck.status == 0;
        let fsck_detail = summarize_for_error(fsck.combined().trim());
        let mut pointer_files = Vec::new();
        let mut missing_files = Vec::new();
        let mut unreadable_pointers = unreadable_at_head;
        let mut size_mismatches = Vec::new();
        let mut oid_mismatches = Vec::new();
        for (rel, pointer) in &pointers {
            let path = self.path.join(rel);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => meta,
                _ => {
                    missing_files.push(rel.clone());
                    continue;
                }
            };
            if file_is_lfs_pointer(&path) {
                pointer_files.push(rel.clone());
            }
            let actual = meta.len();
            if actual != pointer.size {
                size_mismatches.push(LfsSizeMismatch {
                    path: rel.clone(),
                    expected: pointer.size,
                    actual,
                });
            }
            match sha256_file(&path) {
                Ok(hash) if hash.eq_ignore_ascii_case(&pointer.oid) => {}
                Ok(hash) => oid_mismatches.push(LfsOidMismatch {
                    path: rel.clone(),
                    expected: pointer.oid.clone(),
                    actual: hash,
                }),
                Err(_) => unreadable_pointers.push(rel.clone()),
            }
        }
        let porcelain = match porcelain_cache {
            Some(text) => text.as_str(),
            None => {
                *porcelain_cache = Some(self.status_porcelain_all()?);
                porcelain_cache.as_deref().unwrap_or("")
            }
        };
        let lfs_paths: Vec<&str> = pointers.iter().map(|(rel, _)| rel.as_str()).collect();
        let dirty_paths = porcelain_lfs_paths(porcelain, &lfs_paths);
        let complete = fsck_ok
            && pointer_files.is_empty()
            && missing_files.is_empty()
            && unreadable_pointers.is_empty()
            && size_mismatches.is_empty()
            && oid_mismatches.is_empty()
            && dirty_paths.is_empty();
        let detail = if complete {
            "LFS restore checks passed (fsck, exact pointer size, sha256 oid, clean worktree)."
                .to_string()
        } else {
            format!(
                "LFS restore is incomplete (pointers {}, missing {}, unreadable {}, size {}, oid {}, dirty {}). listing git lfs ls-files alone is not treated as a completed restore",
                pointer_files.len(),
                missing_files.len(),
                unreadable_pointers.len(),
                size_mismatches.len(),
                oid_mismatches.len(),
                dirty_paths.len()
            )
        };
        Ok(LfsRestoreReport {
            complete,
            applicable: true,
            lfs_available: true,
            fsck_ok,
            fsck_detail,
            pointer_files,
            missing_files,
            unreadable_pointers,
            size_mismatches,
            oid_mismatches,
            dirty_paths,
            checked: pointers.len(),
            size_check_only: false,
            detail,
        })
    }

    /// Find all Git LFS v1 pointer blobs in `HEAD` using native `git grep` +
    /// `git cat-file --batch`, avoiding the `git-lfs` Go process when scanning.
    /// LFS pointer blobs in `HEAD`, and paths that look like pointers but
    /// could not be read as one (they keep a restore from counting as done).
    ///
    /// `--text` and `--no-color` matter: `-I` follows the `binary` / `-diff`
    /// attributes and `diff.<driver>.binary`, so it skips pointers of paths
    /// marked that way, and a user's `color.ui=always` would wrap every
    /// record in escape codes. What `git grep` finds is only a candidate
    /// list; the blob itself decides.
    fn lfs_pointers_at_head(&self) -> Result<LfsPointers> {
        let grep = self.run(&LFS_POINTER_GREP)?;
        if grep.status == 1 {
            return Ok(LfsPointers::default());
        }
        if grep.status != 0 {
            return Err(git_failure(grep));
        }
        let mut found = LfsPointers::default();
        let mut specs = Vec::new();
        let mut requested = Vec::new();
        for record in grep.stdout.split_terminator('\0') {
            let Some(path) = record.strip_prefix("HEAD:") else {
                // Not the shape this command prints: do not guess.
                return Err(Error::message(
                    "git grep printed an unexpected record while listing LFS pointers",
                ));
            };
            let path = git_lfs_path(path);
            let spec = format!("HEAD:{path}");
            if !head_path_ok(&spec) || path.contains('\n') {
                found.unreadable.push(path);
                continue;
            }
            specs.push(spec);
            requested.push(path);
        }
        if specs.is_empty() {
            return Ok(found);
        }
        let mut stdin = String::new();
        for spec in &specs {
            stdin.push_str(spec);
            stdin.push('\n');
        }
        let raw = self.execute_raw(&["cat-file", "--batch"], Some(stdin.as_bytes()), &[], None)?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        let blobs = parse_cat_file_batch_raw(&raw.stdout);
        for (index, path) in requested.into_iter().enumerate() {
            match blobs.get(index) {
                Some(Some(content)) => {
                    // A file that only mentions the header (a document, this
                    // source file) is not a pointer.
                    if content.len() > 1024 || !content.starts_with(LFS_POINTER_HEADER.as_bytes()) {
                        continue;
                    }
                    match parse_pointer_meta(&String::from_utf8_lossy(content)) {
                        Some(meta) => found.pointers.push((path, meta)),
                        None => found.unreadable.push(path),
                    }
                }
                _ => found.unreadable.push(path),
            }
        }
        Ok(found)
    }

    fn git_lfs_available(&self) -> Result<bool> {
        if git_lfs_on_path() {
            return Ok(true);
        }
        let out = self.run(&["lfs", "version"])?;
        if out.status == 0 {
            return Ok(true);
        }
        if lfs_command_missing(&out) {
            return Ok(false);
        }
        Err(git_failure(out))
    }

    pub(crate) fn lock_owned_by(&self, owner: &str) -> Result<bool> {
        Ok(self
            .read_lock()?
            .and_then(|view| view.body)
            .is_some_and(|body| body.owner == owner))
    }

    pub(crate) fn owned_lock_oid(&self, owner: &str) -> Result<String> {
        let view = self.read_lock()?.ok_or_else(|| {
            Error::message("lock ref is absent while this push still expected to hold it")
        })?;
        match &view.body {
            Some(body) if body.owner == owner => Ok(view.oid),
            Some(body) => Err(Error::LockHeld {
                detail: format!(
                    "lock oid changed to one owned by {}; this push will not release it",
                    lock_detail(&view.oid, body, view.stale_suspected)
                ),
            }),
            None => Err(Error::message(format!(
                "lock oid {} is not readable; it was not released",
                view.oid
            ))),
        }
    }

    fn finish_push(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        lock_oid: &str,
        pushed: bool,
        already_held: bool,
    ) -> Result<InitialPushReport> {
        let head = self.rev_parse("HEAD")?;
        let remote_main = self.ls_remote("refs/heads/main")?;
        if already_held {
            return Ok(InitialPushReport {
                pushed,
                released: false,
                head,
                remote_main,
                lock_oid: Some(lock_oid.to_string()),
                detail: if pushed {
                    format!(
                        "pushed main and kept the lock this install already held (lock oid {lock_oid})"
                    )
                } else {
                    format!(
                        "remote main already matched HEAD; kept the lock this install already held (lock oid {lock_oid})"
                    )
                },
            });
        }
        if let Err(err) = self.release_lock(remote_url, id, lock_oid) {
            return Err(Error::message(format!(
                "push finished ({}) but the lock {lock_oid} could not be released: {err}",
                if pushed { "sent" } else { "already matched" },
            )));
        }
        Ok(InitialPushReport {
            pushed,
            released: true,
            head,
            remote_main,
            lock_oid: Some(lock_oid.to_string()),
            detail: if pushed {
                format!("pushed main and released the lock (lock oid {lock_oid})")
            } else {
                format!("remote main already matched HEAD; released the lock (lock oid {lock_oid})")
            },
        })
    }

    fn push_main_non_force(&self, lock_oid: &str) -> Result<bool> {
        self.require_lock_still(lock_oid)?;
        let push_args: &[&str] = if self.progress.is_some() {
            &["push", "--progress", "origin", "main:refs/heads/main"]
        } else {
            &["push", "origin", "main:refs/heads/main"]
        };
        match self.ls_remote("refs/heads/main")? {
            None => {
                self.clone()
                    .with_progress(self.progress.as_ref().map(|p| p.step(0, 65)))
                    .lfs_push_if_needed()?;
                self.require_lock_still(lock_oid)?;
                self.clone()
                    .with_progress(self.progress.as_ref().map(|p| p.step(65, 100)))
                    .run_ok(push_args)?;
                self.require_lock_still(lock_oid)?;
                Ok(true)
            }
            Some(remote_oid) => {
                self.clone()
                    .with_progress(self.progress.as_ref().map(|p| p.step(0, 15)))
                    .fetch_main()?;
                let (behind, ahead) = self.counts()?;
                if behind > 0 {
                    return Err(Error::RemoteHistory { remote_oid });
                }
                if ahead == 0 {
                    self.require_lock_still(lock_oid)?;
                    return Ok(false);
                }
                self.clone()
                    .with_progress(self.progress.as_ref().map(|p| p.step(15, 70)))
                    .lfs_push_if_needed()?;
                self.require_lock_still(lock_oid)?;
                let out = self
                    .clone()
                    .with_progress(self.progress.as_ref().map(|p| p.step(70, 100)))
                    .run(push_args)?;
                if out.status != 0 {
                    return Err(git_failure(out));
                }
                self.require_lock_still(lock_oid)?;
                Ok(true)
            }
        }
    }

    fn write_new_lock(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        lease: &str,
    ) -> Result<LockHandle> {
        let now = now_rfc3339();
        let body = LockBody {
            v: 1,
            owner: id.owner.clone(),
            host: id.host.clone(),
            session: id.session.clone(),
            acquired_at: now.clone(),
            heartbeat_at: now,
            app: id.app.clone(),
        };
        let oid = self.commit_lock(&body)?;
        if let Err(err) = self.push_lock(lease, Some(&oid)) {
            return Err(if lease_rejection(&err) {
                self.lost_lock_race(lease, &err)
            } else {
                err
            });
        }
        self.store_lock_disk(remote_url, &oid, &id.owner)?;
        Ok(LockHandle { oid, body })
    }

    /// Another PC wrote the lock ref between our read and our push, and the
    /// lease refused ours. Nothing was written. Say so in words, and keep
    /// Git's own line as the detail.
    fn lost_lock_race(&self, lease: &str, err: &Error) -> Error {
        let lead = if lease.is_empty() {
            LOST_LOCK_RACE
        } else {
            "引き継ぐ前に他の PC がロックを書き換えました。このPCは何も書き換えていません"
        };
        let winner = match self.read_lock() {
            Ok(Some(view)) => match &view.body {
                Some(body) => format!(
                    "相手: {}",
                    lock_detail(&view.oid, body, view.stale_suspected)
                ),
                None => format!("相手: oid {}（内容は読めません）", view.oid),
            },
            Ok(None) => "相手のロックはもう外れています。もう一度試してください".to_string(),
            Err(_) => "相手のロックは読めませんでした".to_string(),
        };
        Error::LockHeld {
            detail: format!("{lead}。{winner}。git: {}", race_git_line(err)),
        }
    }

    fn write_heartbeat(
        &self,
        remote_url: &str,
        id: &LockIdentity,
        expected_oid: &str,
        existing: &LockBody,
    ) -> Result<LockHandle> {
        let mut body = existing.clone();
        body.heartbeat_at = now_rfc3339();
        body.app = id.app.clone();
        let oid = self.commit_lock(&body)?;
        self.push_lock(expected_oid, Some(&oid))?;
        self.store_lock_disk(remote_url, &oid, &id.owner)?;
        Ok(LockHandle { oid, body })
    }

    fn commit_lock(&self, body: &LockBody) -> Result<String> {
        let message = serde_json::to_string(body)?;
        let tree = self.empty_tree()?;
        let out = self.run_ok(&["commit-tree", &tree, "-m", &message])?;
        let oid = normalize_oid(&out.stdout);
        if is_oid(&oid) {
            Ok(oid)
        } else {
            Err(Error::message(format!("commit-tree returned {oid}")))
        }
    }

    fn empty_tree(&self) -> Result<String> {
        const SHA1_EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let config_path = self.git_dir().join("config");
        if let Ok(config) = fs::read_to_string(&config_path) {
            if !config.to_ascii_lowercase().contains("sha256") {
                return Ok(SHA1_EMPTY_TREE.to_string());
            }
        }
        let out = self.run_ok(&["hash-object", "-t", "tree", "--stdin"])?;
        let oid = normalize_oid(&out.stdout);
        if is_oid(&oid) {
            Ok(oid)
        } else {
            Err(Error::message(format!("hash-object returned {oid}")))
        }
    }

    fn push_lock(&self, expect: &str, src: Option<&str>) -> Result<()> {
        if !expect.is_empty() && !is_oid(expect) {
            return Err(Error::safety("lock lease expect is not an oid"));
        }
        if let Some(oid) = src {
            if !is_oid(oid) {
                return Err(Error::safety("lock source is not an oid"));
            }
        }
        let lease = format!("--force-with-lease={LOCK_REF}:{expect}");
        let spec = match src {
            Some(oid) => format!("{oid}:{LOCK_REF}"),
            None => format!(":{LOCK_REF}"),
        };
        // --no-verify is allowed only for this lock ref. Copied hooks must not
        // run, and an LFS pre-push hook must not be able to block the CAS.
        self.run_ok(&["push", "--no-verify", &lease, "origin", &spec])?;
        let remote = self.ls_remote(LOCK_REF)?;
        match (src, remote.as_deref()) {
            (Some(oid), Some(found)) if found == oid => Ok(()),
            (None, None) => Ok(()),
            (_, found) => Err(Error::message(format!(
                "lock ref after push is {}, expected {}",
                found.unwrap_or("absent"),
                src.unwrap_or("absent")
            ))),
        }
    }

    pub(crate) fn push_conflict_branch(&self, branch: &str, expected_head: &str) -> Result<()> {
        let remote_ref = format!("refs/heads/{branch}");
        if self.ls_remote(&remote_ref)?.is_some() {
            return Err(Error::message(format!("{remote_ref} already exists")));
        }
        let lease = format!("--force-with-lease={remote_ref}:");
        let spec = format!("{branch}:{remote_ref}");
        self.run_ok(&["push", &lease, "origin", &spec])?;
        let landed = self.ls_remote(&remote_ref)?;
        if landed.as_deref() == Some(expected_head) {
            Ok(())
        } else {
            Err(Error::message(format!(
                "conflict branch landed on {}, expected {expected_head}",
                landed.unwrap_or_else(|| "absent".to_string())
            )))
        }
    }

    fn require_lock_still(&self, oid: &str) -> Result<()> {
        match self.ls_remote(LOCK_REF)? {
            Some(current) if current == oid => Ok(()),
            Some(current) => Err(Error::LockHeld {
                detail: format!("lock moved to {current} before push; push was not started"),
            }),
            None => Err(Error::message(
                "lock disappeared before push; push was not started",
            )),
        }
    }

    pub(crate) fn lfs_push_if_needed(&self) -> Result<()> {
        if !self.git_lfs_available()? {
            if self.attributes_need_lfs()? {
                return Err(Error::message(
                    "git-lfs is not available, and .gitattributes requests the lfs filter; main was not pushed",
                ));
            }
            return Ok(());
        }
        if self.try_rev_parse("HEAD")?.is_none() || self.lfs_pointers_at_head()?.none() {
            return Ok(());
        }
        self.run_ok(&["lfs", "push", "origin", "main"])?;
        Ok(())
    }

    fn attributes_need_lfs(&self) -> Result<bool> {
        let path = self.path.join(".gitattributes");
        if !path.is_file() {
            return Ok(false);
        }
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        Ok(attributes_text_needs_lfs(&text))
    }

    /// True when `.gitattributes` asks for the lfs filter and git-lfs cannot
    /// run. A checkout without git-lfs stops partway, so the working tree is
    /// missing files that were never deleted.
    pub(crate) fn lfs_needed_but_missing(&self) -> Result<bool> {
        if !self.attributes_need_lfs()? {
            return Ok(false);
        }
        Ok(!self.git_lfs_available()?)
    }

    pub(crate) fn fetch_main(&self) -> Result<bool> {
        if self.ls_remote("refs/heads/main")?.is_none() {
            return Ok(false);
        }
        self.fetch_main_known()?;
        Ok(true)
    }

    /// Fetch `origin/main` when the caller already knows `refs/heads/main`
    /// exists on `origin` (for example right after `ls-remote` or `push`).
    pub(crate) fn fetch_main_known(&self) -> Result<()> {
        if self.progress.is_some() {
            self.run_ok(&["fetch", "--progress", "--prune", "origin", MAIN_FETCH_SPEC])?;
        } else {
            self.run_ok(&["fetch", "--prune", "origin", MAIN_FETCH_SPEC])?;
        }
        Ok(())
    }

    /// Read `remote.origin.url` directly from `.git/config` when unambiguous
    /// (single `[remote "origin"]`, no `include`/`includeIf`/`url` rewrites,
    /// plain unquoted value). Returns `None` otherwise so callers fall back to
    /// `git remote get-url origin`.
    fn fast_origin_url(&self) -> Option<String> {
        let text = fs::read_to_string(self.git_dir().join("config")).ok()?;
        let mut in_origin = false;
        let mut saw_origin_section = false;
        let mut url: Option<String> = None;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') {
                // `[core] key = value` on the header line: leave it to git.
                if !line.ends_with(']') {
                    return None;
                }
                let inner = line[1..line.len() - 1].trim();
                let name = inner
                    .split(|c: char| c.is_whitespace() || c == '"')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                // Includes and URL rewrites change the effective URL; any
                // other spelling of an origin section (`[Remote "origin"]`,
                // `[remote.origin]`, extra spaces) is left to git as well.
                if matches!(name.as_str(), "include" | "includeif" | "url")
                    || name.starts_with("remote.")
                    || (name == "remote"
                        && inner != "remote \"origin\""
                        && inner.to_ascii_lowercase().contains("origin"))
                {
                    return None;
                }
                if inner == "remote \"origin\"" {
                    if saw_origin_section {
                        return None;
                    }
                    saw_origin_section = true;
                    in_origin = true;
                } else {
                    in_origin = false;
                }
                continue;
            }
            if !in_origin {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                // A separate push URL: checked by `ensure_origin` with git.
                if key.trim().eq_ignore_ascii_case("pushurl") {
                    return None;
                }
                if key.trim().eq_ignore_ascii_case("url") {
                    if url.is_some() {
                        return None;
                    }
                    let val = value.trim();
                    if val.is_empty() || val.contains(['"', '\\', '#', ';']) {
                        return None;
                    }
                    url = Some(val.to_string());
                }
            }
        }
        url
    }

    pub(crate) fn ensure_origin(&self, remote_url: &str) -> Result<()> {
        validate_remote_url(remote_url)?;
        for secret in &self.secrets {
            if secret.len() >= 4 && remote_url.contains(secret) {
                return Err(Error::safety(
                    "refusing a remote URL that contains the token",
                ));
            }
        }
        if let Some(got) = self.fast_origin_url() {
            if remotes_match(&got, remote_url) {
                return Ok(());
            }
        }
        let current = self.run(&["remote", "get-url", "origin"])?;
        if current.status == 0 {
            let got = current.stdout.trim();
            if remotes_match(got, remote_url) {
                // `get-url` applies `insteadOf`; the push URL can still differ
                // (`remote.origin.pushurl`, `pushInsteadOf`, or multiple
                // `pushurl` values). Pushes of `main` and LFS must go to the
                // same server as fetches.
                let push = self.run_ok(&["remote", "get-url", "--push", "--all", "origin"])?;
                let push_urls: Vec<&str> = push
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect();
                let bad = push_urls
                    .iter()
                    .copied()
                    .find(|u| !remotes_match(u, remote_url));
                if push_urls.is_empty() || bad.is_some() {
                    return Err(Error::safety(format!(
                        "origin の送信先（{}）が同期先（{remote_url}）と違うので止めました。.git/config の pushurl や insteadOf を確かめてください",
                        redact(bad.unwrap_or(""))
                    )));
                }
                return Ok(());
            }
            if got.contains('@') {
                return Err(Error::message(
                    "origin already points at a different URL; refusing to change it",
                ));
            }
            return Err(Error::message(format!(
                "origin already points at {got}; refusing to change it"
            )));
        }
        self.run_ok(&["remote", "add", "origin", remote_url])?;
        Ok(())
    }

    fn require_idle_main(&self, operation: &str) -> Result<()> {
        if self.unity_blocked(operation) {
            return Err(Error::UnityOpen {
                operation: operation.to_string(),
            });
        }
        if let Some(op) = self.operation_in_progress() {
            return Err(Error::message(format!(
                "{operation} refused: git {op} is in progress; it was left untouched"
            )));
        }
        match self.head_branch()? {
            Some(branch) if branch == "refs/heads/main" => Ok(()),
            Some(branch) => Err(Error::message(head_not_main(operation, &branch))),
            None => Err(Error::message(format!(
                "{operation} refused: HEAD is detached"
            ))),
        }
    }

    fn require_clean(&self, operation: &str) -> Result<()> {
        if self.dirty()? {
            Err(Error::message(format!(
                "{operation} refused: worktree is not clean"
            )))
        } else {
            Ok(())
        }
    }

    fn require_commit(&self, operation: &str) -> Result<()> {
        if self.try_rev_parse("HEAD")?.is_none() {
            Err(Error::message(format!(
                "{operation} refused: there is no commit yet"
            )))
        } else {
            Ok(())
        }
    }

    pub(crate) fn dirty(&self) -> Result<bool> {
        let out = self.run_ok(&["status", "--porcelain=v1"])?;
        self.porcelain_has_real_change(&out.stdout)
    }

    pub(crate) fn status_porcelain_all(&self) -> Result<String> {
        Ok(self
            .run_ok(&["status", "--porcelain=v1", "--untracked-files=all"])?
            .stdout)
    }

    pub(crate) fn porcelain_has_real_change(&self, text: &str) -> Result<bool> {
        Ok(!self.without_newline_only_manifests(text)?.trim().is_empty())
    }

    fn without_newline_only_manifests(&self, text: &str) -> Result<String> {
        let mut kept = String::new();
        for line in text.lines() {
            if let Some(path) = porcelain_path(line) {
                if self.newline_only_manifest(&path)? {
                    continue;
                }
            }
            kept.push_str(line);
            kept.push('\n');
        }
        Ok(kept)
    }

    fn newline_only_manifest(&self, rel: &str) -> Result<bool> {
        if !manifest_json_rel(rel) {
            return Ok(false);
        }
        let Some(blob) = self.head_file_bytes(rel)? else {
            return Ok(false);
        };
        let path = self.path.join(rel);
        if !path.is_file() {
            return Ok(false);
        }
        let current = fs::read(&path).map_err(|err| Error::io(&path, err))?;
        Ok(newline_equivalent(&current, &blob))
    }

    fn staged_symlink(&self) -> Result<bool> {
        let out = self.run_ok(&["ls-files", "--stage"])?;
        Ok(out.stdout.lines().any(|line| line.starts_with("120000 ")))
    }

    fn uses_files_ref_backend(&self) -> bool {
        let git = self.git_dir();
        git.join("HEAD").is_file() && !git.join("reftable").exists()
    }

    pub(crate) fn head_branch(&self) -> Result<Option<String>> {
        if self.uses_files_ref_backend() {
            if let Ok(text) = fs::read_to_string(self.git_dir().join("HEAD")) {
                let line = text.trim();
                if let Some(target) = line.strip_prefix("ref:") {
                    let name = target.trim();
                    if !name.is_empty() {
                        return Ok(Some(name.to_string()));
                    }
                } else if is_oid(line) {
                    return Ok(None);
                }
            }
        }
        let out = self.run(&["symbolic-ref", "--quiet", "HEAD"])?;
        if out.status != 0 {
            return Ok(None);
        }
        let name = out.stdout.trim();
        if name.is_empty() {
            Ok(None)
        } else {
            Ok(Some(name.to_string()))
        }
    }

    /// Committer time of `HEAD` (ISO 8601), or `None` without a commit.
    pub(crate) fn head_commit_time(&self) -> Result<Option<String>> {
        if self.try_rev_parse("HEAD")?.is_none() {
            return Ok(None);
        }
        let out = self.run_ok(&["log", "-1", "--format=%cI", "HEAD"])?;
        let text = out.stdout.trim();
        Ok((!text.is_empty()).then(|| text.to_string()))
    }

    pub(crate) fn counts(&self) -> Result<(u32, u32)> {
        if let (Some(origin), Some(head)) = (
            self.try_rev_parse("refs/remotes/origin/main")?,
            self.try_rev_parse("HEAD")?,
        ) {
            if origin == head {
                return Ok((0, 0));
            }
        }
        let out = self.run_ok(&["rev-list", "--left-right", "--count", "origin/main...HEAD"])?;
        let mut parts = out.stdout.split_whitespace();
        let behind = parts.next().unwrap_or("0").parse().unwrap_or(0);
        let ahead = parts.next().unwrap_or("0").parse().unwrap_or(0);
        Ok((behind, ahead))
    }

    pub(crate) fn rev_parse(&self, name: &str) -> Result<String> {
        self.try_rev_parse(name)?
            .ok_or_else(|| Error::message(format!("missing revision {name}")))
    }

    /// Resolve a plain local ref (`HEAD`, `origin/main`, or `refs/...`) from
    /// `.git/HEAD`, loose refs, and `.git/packed-refs` in the `files` backend.
    /// Returns `None` whenever anything unusual is encountered so the caller
    /// falls back to `git rev-parse --verify --quiet`.
    fn resolve_local_ref_fast(&self, name: &str) -> Option<Option<String>> {
        if !self.uses_files_ref_backend() {
            return None;
        }
        let git = self.git_dir();
        let target: String = if name == "HEAD" {
            let text = fs::read_to_string(git.join("HEAD")).ok()?;
            let line = text.trim();
            if is_oid(line) {
                return Some(Some(normalize_oid(line)));
            }
            let sym = line.strip_prefix("ref:")?.trim();
            if sym.is_empty() {
                return None;
            }
            sym.to_string()
        } else if name == "origin/main" {
            "refs/remotes/origin/main".to_string()
        } else if name.starts_with("refs/") {
            name.to_string()
        } else {
            return None;
        };
        if !target.starts_with("refs/")
            || target.contains("..")
            || target.contains(['\\', '\0', '^', '~', ':', '@'])
            || target.chars().any(char::is_whitespace)
        {
            return None;
        }
        let mut loose = git.clone();
        for part in target.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return None;
            }
            loose.push(part);
        }
        match fs::read_to_string(&loose) {
            Ok(text) => {
                let line = text.trim();
                if is_oid(line) {
                    return Some(Some(normalize_oid(line)));
                }
                // Symbolic loose ref or unexpected content: defer to git.
                return None;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let packed = git.join("packed-refs");
        match fs::read_to_string(&packed) {
            Ok(text) => {
                for line in text.lines() {
                    if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    let Some((oid, refname)) = line.split_once(' ') else {
                        continue;
                    };
                    if refname.trim() == target && is_oid(oid) {
                        return Some(Some(normalize_oid(oid)));
                    }
                }
                Some(None)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Some(None),
            Err(_) => None,
        }
    }

    pub(crate) fn try_rev_parse(&self, name: &str) -> Result<Option<String>> {
        if let Some(resolved) = self.resolve_local_ref_fast(name) {
            return Ok(resolved);
        }
        let out = self.run(&["rev-parse", "--verify", "--quiet", name])?;
        if out.status != 0 {
            return Ok(None);
        }
        let oid = normalize_oid(&out.stdout);
        if is_oid(&oid) {
            Ok(Some(oid))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn ls_remote(&self, refname: &str) -> Result<Option<String>> {
        let out = self.run(&["ls-remote", "origin", refname])?;
        if out.status != 0 {
            return Err(git_failure(out));
        }
        for line in out.stdout.lines() {
            let mut parts = line.split_whitespace();
            let oid = parts.next().unwrap_or("");
            let found = parts.next().unwrap_or("");
            if found == refname && is_oid(oid) {
                return Ok(Some(normalize_oid(oid)));
            }
        }
        Ok(None)
    }

    pub(crate) fn operation_in_progress(&self) -> Option<String> {
        let git = self.git_dir();
        for (name, label) in [
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("BISECT_LOG", "bisect"),
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("index.lock", "index.lock"),
        ] {
            if git.join(name).exists() {
                return Some(label.to_string());
            }
        }
        None
    }

    pub(crate) fn git_dir(&self) -> PathBuf {
        let git = self.path.join(".git");
        if git.is_dir() {
            git
        } else {
            self.path.clone()
        }
    }

    fn lock_disk_path(&self) -> PathBuf {
        self.git_dir().join("vcc-git-sync-lock.json")
    }

    fn store_lock_disk(&self, remote: &str, oid: &str, owner: &str) -> Result<()> {
        let path = self.lock_disk_path();
        let disk = LockDisk {
            remote: remote.to_string(),
            oid: oid.to_string(),
            owner: owner.to_string(),
        };
        let json = serde_json::to_string_pretty(&disk)?;
        fs::write(&path, json).map_err(|e| Error::io(&path, e))
    }

    fn clear_lock_disk(&self) -> Result<()> {
        let path = self.lock_disk_path();
        if path.is_file() {
            fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
        }
        Ok(())
    }

    /// Drop the oid this sandbox remembers. Does not update the remote ref.
    pub(crate) fn forget_remembered_lock(&self) -> Result<()> {
        self.clear_lock_disk()
    }

    pub(crate) fn run_ok(&self, args: &[&str]) -> Result<GitOutput> {
        let output = self.run(args)?;
        if output.status != 0 {
            return Err(git_failure(output));
        }
        Ok(output)
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<GitOutput> {
        let raw = self.execute(args, &[], None)?;
        Ok(GitOutput::from_raw(&self.secrets, raw))
    }

    pub(crate) fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Result<GitOutput> {
        let raw = self.execute(args, env, None)?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        Ok(GitOutput::from_raw(&self.secrets, raw))
    }

    /// Spawn `git`. If `abort` becomes true after the process starts, kill it.
    pub(crate) fn run_interruptible(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        abort: &mut dyn FnMut() -> bool,
    ) -> Result<GitOutput> {
        let raw = self.execute(args, env, Some(abort))?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        Ok(GitOutput::from_raw(&self.secrets, raw))
    }

    /// [`Self::execute_raw`], plus one immediate retry when a network
    /// command fails because the stored sign-in expired. Git Credential
    /// Manager hands out a cached Forgejo OAuth token that lasts about an
    /// hour; after Forgejo rejects it, git tells the helper to drop it and
    /// the next request refreshes it. Without the retry, the first sync
    /// after each expiry fails and shows an error notice. A rejected
    /// request changed nothing on the server, so repeating it is safe.
    fn execute(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        mut abort: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<RawGit> {
        let first = abort
            .as_mut()
            .map(|check| &mut **check as &mut dyn FnMut() -> bool);
        let raw = self.execute_raw(args, None, env, first)?;
        if raw.status == 0
            || !network_command(args)
            || !auth_expired(&String::from_utf8_lossy(&raw.stderr))
        {
            return Ok(raw);
        }
        self.execute_raw(args, None, env, abort)
    }

    /// Refuse to bring the server's `main` into the worktree when it adds or
    /// changes a symlink (mode 120000) or a submodule (160000): a pull would
    /// put the link into the project (Unity follows linked folders). Nothing
    /// is merged or deleted; the same rule as restore and auto-merge.
    /// `core.symlinks=false` would check a link out as a plain file anyway;
    /// this keeps such a tree out entirely.
    pub(crate) fn refuse_incoming_special_entries(&self) -> Result<()> {
        let mut special = Vec::new();
        if self.try_rev_parse("HEAD")?.is_some() {
            let out = self.run_ok(&[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "HEAD",
                "refs/remotes/origin/main",
            ])?;
            let mut fields = out.stdout.split('\0');
            while let Some(meta) = fields.next() {
                let meta = meta.trim_start_matches('\n');
                if meta.is_empty() {
                    continue;
                }
                let path = fields.next().unwrap_or("");
                let new_mode = meta
                    .strip_prefix(':')
                    .and_then(|rest| rest.split(' ').nth(1))
                    .unwrap_or("");
                if new_mode == "120000" || new_mode == "160000" {
                    special.push(path.to_string());
                }
            }
        } else {
            for (path, entry) in self.tree_entries("refs/remotes/origin/main")? {
                if !entry.is_regular_file() {
                    special.push(path);
                }
            }
        }
        if special.is_empty() {
            return Ok(());
        }
        special.sort();
        let shown: Vec<&str> = special.iter().take(10).map(String::as_str).collect();
        Err(Error::safety(format!(
            "サーバーの main に通常のファイルではないもの（シンボリックリンクかサブモジュール）が入っているので、取り込みません。このPCのファイルは変えていません: {}{}",
            shown.join(", "),
            if special.len() > shown.len() { " ほか" } else { "" }
        )))
    }

    pub(crate) fn merge_ff_skip_smudge(&self) -> Result<()> {
        self.refuse_incoming_special_entries()?;
        let before = self.try_rev_parse("HEAD")?;
        self.run_with_env(
            &["merge", "--ff-only", "origin/main"],
            &[("GIT_LFS_SKIP_SMUDGE", "1")],
        )?;
        self.restore_collided_twins(before.as_deref())?;
        Ok(())
    }

    pub(crate) fn fetch_main_interruptible(&self, abort: &mut dyn FnMut() -> bool) -> Result<bool> {
        if self.ls_remote("refs/heads/main")?.is_none() {
            return Ok(false);
        }
        self.fetch_main_known_interruptible(abort)?;
        Ok(true)
    }

    pub(crate) fn fetch_main_known_interruptible(
        &self,
        abort: &mut dyn FnMut() -> bool,
    ) -> Result<()> {
        if self.progress.is_some() {
            self.run_interruptible(
                &["fetch", "--progress", "--prune", "origin", MAIN_FETCH_SPEC],
                &[],
                abort,
            )?;
        } else {
            self.run_interruptible(&["fetch", "--prune", "origin", MAIN_FETCH_SPEC], &[], abort)?;
        }
        Ok(())
    }

    pub(crate) fn lfs_fetch_interruptible_if(
        &self,
        has_lfs: bool,
        abort: &mut dyn FnMut() -> bool,
    ) -> Result<()> {
        if !has_lfs {
            return Ok(());
        }
        self.run_interruptible(&["lfs", "fetch", "origin", "main"], &[], abort)?;
        Ok(())
    }

    pub(crate) fn lfs_checkout(&self) -> Result<()> {
        self.lfs_checkout_if(self.lfs_objects_present()?)
    }

    pub(crate) fn lfs_checkout_if(&self, has_lfs: bool) -> Result<()> {
        if !has_lfs {
            return Ok(());
        }
        self.run_ok(&["lfs", "checkout"])?;
        Ok(())
    }

    pub(crate) fn lfs_push_ref(&self, dest: &str) -> Result<bool> {
        if !self.lfs_objects_present()? {
            return Ok(false);
        }
        self.run_ok(&["lfs", "push", "origin", dest])?;
        Ok(true)
    }

    pub(crate) fn diff_name_status(&self, left: &str, right: &str) -> Result<String> {
        Ok(self.run_ok(&["diff", "--name-status", left, right])?.stdout)
    }

    pub(crate) fn diff_name_status_no_renames(&self, left: &str, right: &str) -> Result<String> {
        Ok(self
            .run_ok(&["diff", "--name-status", "--no-renames", left, right])?
            .stdout)
    }

    pub(crate) fn merge_base_main(&self) -> Result<String> {
        let out = self.run_ok(&["merge-base", "refs/remotes/origin/main", "HEAD"])?;
        let oid = normalize_oid(&out.stdout);
        if !is_oid(&oid) {
            return Err(Error::message(format!(
                "merge-base did not return an oid: {oid}"
            )));
        }
        Ok(oid)
    }

    pub(crate) fn last_commit_touching(
        &self,
        rev: &str,
        path: &str,
    ) -> Result<Option<TouchedCommit>> {
        let out = self.run_ok(&["log", "-1", "--format=%H%x1f%s%x1f%cI", rev, "--", path])?;
        let line = out.stdout.trim();
        if line.is_empty() {
            return Ok(None);
        }
        let mut parts = line.split('\u{1f}');
        let oid = parts.next().unwrap_or("").trim().to_string();
        let subject = parts.next().unwrap_or("").to_string();
        let committed_at = parts.next().unwrap_or("").trim().to_string();
        if !is_oid(&oid) {
            return Err(Error::message(format!("log の oid が不正: {path}")));
        }
        Ok(Some(TouchedCommit {
            oid,
            subject,
            committed_at,
        }))
    }

    pub(crate) fn ls_tree_file(&self, rev: &str, path: &str) -> Result<Option<TreeFile>> {
        let out = self.run_ok(&["ls-tree", "-z", rev, "--", path])?;
        let text = out.stdout.trim_end_matches('\0');
        if text.is_empty() {
            return Ok(None);
        }
        if text.contains('\0') {
            return Err(Error::message(format!(
                "ls-tree が複数件返したので、このパスは選ばない: {path}"
            )));
        }
        let Some((meta, found)) = text.split_once('\t') else {
            return Err(Error::message(format!("ls-tree の行を読めない: {path}")));
        };
        if found != path {
            return Err(Error::message(format!(
                "ls-tree のパスが一致しない: {found}"
            )));
        }
        let mut parts = meta.split_whitespace();
        let mode = parts.next().unwrap_or("");
        let kind = parts.next().unwrap_or("");
        let oid = parts.next().unwrap_or("");
        if mode == "120000" || mode == "160000" {
            return Err(Error::message(format!(
                "symlink と gitlink はファイル選択の対象にしない: {path}"
            )));
        }
        if kind != "blob" || (mode != "100644" && mode != "100755") || !is_oid(oid) {
            return Err(Error::message(format!(
                "通常ファイルではないので選ばない: {path} mode {mode}"
            )));
        }
        Ok(Some(TreeFile {
            mode: mode.to_string(),
            oid: oid.to_string(),
        }))
    }

    /// Batch version of [`Self::blob_size_and_lfs`]: returns `(size, is_lfs)`
    /// for each blob oid using one `git cat-file --batch` call.
    pub(crate) fn blobs_size_and_lfs(
        &self,
        oids: &[String],
    ) -> Result<std::collections::HashMap<String, (u64, bool)>> {
        let mut out = std::collections::HashMap::new();
        if oids.is_empty() {
            return Ok(out);
        }
        let mut stdin = String::new();
        for oid in oids {
            stdin.push_str(oid);
            stdin.push('\n');
        }
        let raw = self.execute_raw(&["cat-file", "--batch"], Some(stdin.as_bytes()), &[], None)?;
        if raw.status != 0 {
            return Err(git_failure(GitOutput::from_raw(&self.secrets, raw)));
        }
        let parsed = parse_cat_file_batch_raw(&raw.stdout);
        for (index, oid) in oids.iter().enumerate() {
            if let Some(Some(bytes)) = parsed.get(index) {
                let size = bytes.len() as u64;
                if size <= 1024 {
                    if let Some(meta) = parse_pointer_meta(&String::from_utf8_lossy(bytes)) {
                        out.insert(oid.clone(), (meta.size, true));
                        continue;
                    }
                }
                out.insert(oid.clone(), (size, false));
            }
        }
        Ok(out)
    }

    /// Build a tree from `base` plus index edits. The real index and worktree stay as they are.
    pub(crate) fn write_mixed_tree(&self, base: &str, edits: &[IndexEdit]) -> Result<String> {
        self.write_tree_with(base, edits)
    }

    /// Parents are `origin/main` then HEAD. Fast-forward local main to the new commit.
    /// LFS smudge is skipped so a missing object cannot rewrite the worktree halfway.
    pub(crate) fn ff_to_tree_merge_commit(&self, tree: &str, message: &str) -> Result<String> {
        let head = self.rev_parse("HEAD")?;
        let origin = self.rev_parse("refs/remotes/origin/main")?;
        let out = self.run_ok(&[
            "commit-tree",
            tree,
            "-p",
            &origin,
            "-p",
            &head,
            "-m",
            message,
        ])?;
        let oid = normalize_oid(&out.stdout);
        if !is_oid(&oid) {
            return Err(Error::message(format!(
                "commit-tree did not return an oid: {oid}"
            )));
        }
        self.run_with_env(
            &["merge", "--ff-only", &oid],
            &[("GIT_LFS_SKIP_SMUDGE", "1")],
        )?;
        self.restore_collided_twins(Some(&head))?;
        Ok(oid)
    }

    pub(crate) fn lfs_fetch_main(&self) -> Result<()> {
        let out = self.run(&["lfs", "fetch", "origin", "main"])?;
        if out.status != 0 {
            if lfs_command_missing(&out) {
                return Ok(());
            }
            return Err(git_failure(out));
        }
        Ok(())
    }

    pub(crate) fn reset_keep(&self, rev: &str) -> Result<()> {
        if rev == "origin/main" {
            self.refuse_incoming_special_entries()?;
        }
        let before = self.try_rev_parse("HEAD")?;
        self.run_ok(&["reset", "--keep", rev])?;
        self.restore_collided_twins(before.as_deref())?;
        Ok(())
    }

    /// Parents are `origin/main` then HEAD. The tree is HEAD. Fast-forward local main to it.
    pub(crate) fn ff_to_local_merge_commit(&self, message: &str) -> Result<String> {
        let tree = self.rev_parse("HEAD^{tree}")?;
        let head = self.rev_parse("HEAD")?;
        let origin = self.rev_parse("refs/remotes/origin/main")?;
        let out = self.run_ok(&[
            "commit-tree",
            &tree,
            "-p",
            &origin,
            "-p",
            &head,
            "-m",
            message,
        ])?;
        let oid = normalize_oid(&out.stdout);
        if !is_oid(&oid) {
            return Err(Error::message(format!(
                "commit-tree did not return an oid: {oid}"
            )));
        }
        self.run_ok(&["merge", "--ff-only", &oid])?;
        self.restore_collided_twins(Some(&head))?;
        Ok(oid)
    }

    pub(crate) fn lfs_objects_present(&self) -> Result<bool> {
        if self.try_rev_parse("HEAD")?.is_none() {
            return Ok(false);
        }
        if self.lfs_pointers_at_head()?.none() {
            return Ok(false);
        }
        self.git_lfs_available()
    }

    /// `git` with this repository's environment and `-c` settings, before
    /// the subcommand, for a command that may talk to the server. A CLI
    /// token goes into the environment only.
    #[cfg(test)]
    fn git_command(&self) -> std::process::Command {
        self.git_command_with(true)
    }

    /// `git` for `args`: the CLI token is given only to commands that may
    /// talk to the server ([`credential_command`]), so hooks, filters and
    /// other programs run by `status`, `add` or `commit` never see it.
    fn git_command_for(&self, args: &[&str]) -> std::process::Command {
        self.git_command_with(credential_command(args))
    }

    fn git_command_with(&self, with_token: bool) -> std::process::Command {
        let mut cmd = crate::process::command("git");
        cmd.current_dir(&self.path)
            .env_remove(TOKEN_ENV)
            .env_remove(TOKEN_HOSTS_ENV);
        harden_git(&mut cmd, true);
        for cfg in [
            "core.autocrlf=false",
            "core.quotepath=false",
            "core.precomposeunicode=true",
            "commit.gpgsign=false",
            "core.untrackedCache=false",
            "advice.detachedHead=false",
            "safe.directory=*",
        ] {
            cmd.arg("-c").arg(cfg);
        }
        if cfg!(windows) {
            cmd.arg("-c").arg("core.longpaths=true");
        }
        if let (Some(token), true) = (&self.http_token, with_token) {
            // The empty value clears the configured helpers first.
            cmd.arg("-c")
                .arg("credential.helper=")
                .arg("-c")
                .arg(TOKEN_HELPER)
                .env(TOKEN_ENV, token)
                .env(TOKEN_HOSTS_ENV, self.token_hosts.join(" "));
        }
        cmd
    }

    /// Full stdout and stderr. Callers that parse Git output must use this.
    /// [`summarize_for_error`] is only for text shown in an error.
    fn execute_raw(
        &self,
        args: &[&str],
        stdin_data: Option<&[u8]>,
        extra_env: &[(&str, &str)],
        mut abort: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<RawGit> {
        validate_git_args(args)?;
        if let Some(check) = abort.as_mut() {
            if check() {
                return Err(Error::UnityInterrupted {
                    operation: args.join(" "),
                });
            }
        }
        let progress_meta = self
            .progress
            .as_ref()
            .and_then(|ctx| progress_command_spec(args).map(|spec| (ctx, spec)));
        let lfs_temp = if progress_meta
            .as_ref()
            .is_some_and(|(_, spec)| spec.uses_lfs_log)
        {
            crate::progress::TempProgressFile::new().ok()
        } else {
            None
        };
        let mut cmd = self.git_command_for(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(tmp) = &lfs_temp {
            cmd.env("GIT_LFS_PROGRESS", tmp.path());
        }
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        if matches!(args.first(), Some(&"commit") | Some(&"commit-tree")) {
            cmd.env("GIT_AUTHOR_NAME", "vcc-git-sync")
                .env("GIT_AUTHOR_EMAIL", "vcc-git-sync@localhost")
                .env("GIT_COMMITTER_NAME", "vcc-git-sync")
                .env("GIT_COMMITTER_EMAIL", "vcc-git-sync@localhost");
        }
        cmd.args(args);
        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                Error::message("git was not found on PATH")
            } else {
                Error::io(&self.path, err)
            }
        })?;
        if let Some(check) = abort.as_mut() {
            if check() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::UnityInterrupted {
                    operation: args.join(" "),
                });
            }
        }
        // Commands that talk to the server get a generous upper bound, so a
        // server that stops answering cannot hold a sync forever. Local
        // commands run to completion (killing them could leave a lock).
        let deadline = command_time_limit(args).map(|limit| std::time::Instant::now() + limit);
        let timed_out = std::cell::Cell::new(false);
        let expired = || {
            let over = deadline.is_some_and(|at| std::time::Instant::now() >= at);
            if over {
                timed_out.set(true);
            }
            over
        };
        let timeout_error = || {
            Error::message(format!(
                "git {} が {} 分たっても終わらないので止めました。サーバーが応答していない可能性があります",
                args.first().copied().unwrap_or(""),
                command_time_limit(args).map_or(0, |limit| limit.as_secs() / 60)
            ))
        };
        // Write stdin on another thread. cat-file --batch prints as it reads,
        // and a full stdout pipe would deadlock a single-threaded write.
        let writer = if let Some(data) = stdin_data {
            let mut input = child
                .stdin
                .take()
                .ok_or_else(|| Error::message("git stdin was not piped"))?;
            let data = data.to_vec();
            Some(std::thread::spawn(move || {
                let _ = input.write_all(&data);
            }))
        } else {
            None
        };
        // With an abort callback, keep watching while the child runs. Only
        // callers that pass one (fetch, lfs fetch) can be stopped here; every
        // other step runs to completion. Grandchildren (git-lfs, transports)
        // are not killed and may outlive the child; they only touch .git.
        let output = if let Some((ctx, spec)) = progress_meta {
            ctx.emit_stage(spec.stage, spec.label, 0, None, None, None, Some(0));
            let last_cur = std::cell::Cell::new(0u64);
            let last_tot = std::cell::Cell::new(None::<u64>);
            let last_bytes_done = std::cell::Cell::new(None::<u64>);
            let last_bytes_tot = std::cell::Cell::new(None::<u64>);
            let mut on_stderr = |seg: &str| {
                if let Some(g) = crate::progress::parse_git_progress_segment(seg) {
                    let pct = crate::progress::map_git_command_percent(spec.is_push, &g);
                    if let Some(cur) = g.current {
                        last_cur.set(cur);
                    }
                    if let Some(tot) = g.total {
                        last_tot.set(Some(tot));
                    }
                    ctx.emit_stage(
                        spec.stage,
                        spec.label,
                        g.current.unwrap_or_else(|| last_cur.get()),
                        g.total.or_else(|| last_tot.get()),
                        last_bytes_done.get(),
                        last_bytes_tot.get(),
                        Some(pct),
                    );
                }
            };
            let mut on_lfs = |line: &str| {
                if let Some(lfs) = crate::progress::parse_lfs_progress_line(line) {
                    let msg = match lfs.direction {
                        crate::progress::LfsDirection::Download => "大容量ファイル (LFS) を取得中",
                        crate::progress::LfsDirection::Upload => "大容量ファイル (LFS) を送信中",
                        crate::progress::LfsDirection::Checkout => "大容量ファイル (LFS) を展開中",
                    };
                    last_cur.set(lfs.files_done);
                    last_tot.set(Some(lfs.files_total));
                    last_bytes_done.set(Some(lfs.bytes_done));
                    last_bytes_tot.set(Some(lfs.bytes_total));
                    ctx.emit_stage(
                        lfs.direction.stage(),
                        msg,
                        lfs.files_done,
                        Some(lfs.files_total),
                        Some(lfs.bytes_done),
                        Some(lfs.bytes_total),
                        lfs.percent,
                    );
                }
            };
            let has_abort = abort.is_some();
            let poll = if has_abort {
                ABORT_POLL
            } else {
                std::time::Duration::from_millis(80)
            };
            let mut stop_or_expired = || {
                expired()
                    || match abort.as_mut() {
                        Some(check) => check(),
                        None => false,
                    }
            };
            let stop_cb: &mut dyn FnMut() -> bool = &mut stop_or_expired;
            let wait_res = crate::process::wait_with_progress(
                child,
                poll,
                stop_cb,
                crate::process::ProgressStream {
                    lfs_progress_path: lfs_temp.as_ref().map(|t| t.path()),
                    on_stderr_segment: Some(&mut on_stderr),
                    on_lfs_line: lfs_temp
                        .as_ref()
                        .map(|_| &mut on_lfs as &mut dyn FnMut(&str)),
                },
            )
            .map_err(|err| Error::io(&self.path, err))?;
            match wait_res {
                Some(output) => {
                    if output.status.success() {
                        let tot = last_tot.get();
                        let b_tot = last_bytes_tot.get();
                        ctx.emit_stage(
                            spec.stage,
                            spec.label,
                            last_cur.get().max(tot.unwrap_or(1)),
                            tot.or(Some(1)),
                            b_tot.or_else(|| last_bytes_done.get()),
                            b_tot,
                            Some(100),
                        );
                    }
                    output
                }
                None if timed_out.get() => return Err(timeout_error()),
                None => {
                    return Err(Error::UnityInterrupted {
                        operation: args.join(" "),
                    });
                }
            }
        } else if let Some(check) = abort.as_mut() {
            match crate::process::wait_with_stop(child, ABORT_POLL, &mut || expired() || check())
                .map_err(|err| Error::io(&self.path, err))?
            {
                Some(output) => output,
                None if timed_out.get() => return Err(timeout_error()),
                None => {
                    return Err(Error::UnityInterrupted {
                        operation: args.join(" "),
                    })
                }
            }
        } else if deadline.is_some() {
            match crate::process::wait_with_stop(child, ABORT_POLL, &mut || expired())
                .map_err(|err| Error::io(&self.path, err))?
            {
                Some(output) => output,
                None => return Err(timeout_error()),
            }
        } else {
            child
                .wait_with_output()
                .map_err(|err| Error::io(&self.path, err))?
        };
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        Ok(RawGit {
            status: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

struct RawGit {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl GitOutput {
    fn from_raw(secrets: &[String], raw: RawGit) -> Self {
        let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
        GitOutput {
            status: raw.status,
            stdout: redact_with_secrets(&String::from_utf8_lossy(&raw.stdout), &secrets),
            stderr: redact_with_secrets(&String::from_utf8_lossy(&raw.stderr), &secrets),
        }
    }
}

pub fn validate_git_args(args: &[&str]) -> Result<()> {
    if args.is_empty() {
        return Err(Error::safety("refusing an empty git command"));
    }
    // `git rm --cached -f` drops the index entry and leaves the worktree.
    // It is not a force-push. Every other `-f` / `--force` stays refused.
    let cached_rm = matches!(
        args,
        ["rm", "-r", "--cached", "-f", "--ignore-unmatch", "--", _]
    );
    for arg in args {
        if arg.contains(['\0', '\n', '\r']) {
            return Err(Error::safety(
                "refusing a git argument that contains a newline",
            ));
        }
        if remote_has_userinfo(arg) {
            return Err(Error::safety(
                "refusing a remote URL that contains userinfo",
            ));
        }
        if !cached_rm && (*arg == "--force" || *arg == "-f" || arg.starts_with("--force=")) {
            return Err(Error::safety("refusing --force"));
        }
    }
    let allowed = match args {
        ["status", "--porcelain=v1"] => true,
        ["status", "--porcelain=v1", "--untracked-files=all"] => true,
        ["add", "--", ".gitattributes"] => true,
        ["add", "--", rest @ ..]
            if !rest.is_empty() && rest.iter().all(|path| manifest_json_rel(path)) =>
        {
            true
        }
        ["reset", "HEAD", "--", rest @ ..]
            if !rest.is_empty()
                && rest
                    .iter()
                    .all(|path| index_path_ok(path) && manifest_json_rel(path)) =>
        {
            true
        }
        ["cat-file", "-e", spec] if head_path_ok(spec) => true,
        ["symbolic-ref", "--quiet", "HEAD"] => true,
        ["rev-parse", "--verify", "--quiet", name] => revision_ok(name),
        ["rev-list", "--left-right", "--count", "origin/main...HEAD"] => true,
        ["rev-list", "--count", "HEAD"] => true,
        ["add", "-A"] => true,
        ["reset", "-q"] => true,
        ["ls-files", "--stage"] => true,
        ["commit", "-m", message] => message_ok(message),
        ["hash-object", "-t", "tree", "--stdin"] => true,
        ["commit-tree", tree, "-m", message] => is_oid(tree) && message_ok(message),
        ["remote", "get-url", "origin"] => true,
        ["remote", "get-url", "--push", "--all", "origin"] => true,
        ["remote", "add", "origin", url] => remote_url_ok(url),
        ["ls-remote", "origin", name] => remote_ref_ok(name),
        ["fetch", "origin", spec] => fetch_spec_ok(spec),
        ["fetch", "--progress", "origin", spec] => fetch_spec_ok(spec),
        ["fetch", "--prune", "origin", spec] => fetch_spec_ok(spec),
        ["fetch", "--progress", "--prune", "origin", spec] => fetch_spec_ok(spec),
        ["log", "-1", "--format=%B", "refs/vcc-git-sync-remote/lock"] => true,
        ["log", "-1", "--format=%cI", "HEAD"] => true,
        ["merge", "--ff-only", rev] if *rev == "origin/main" || is_oid(rev) => true,
        ["reset", "--keep", rev] if *rev == "origin/main" || is_oid(rev) => true,
        ["diff-tree", "-r", "-z", "--no-renames", "HEAD", "refs/remotes/origin/main"] => true,
        ["diff", "--name-status", left, right] => revision_ok(left) && revision_ok(right),
        ["diff", "--cached", "--name-status", "--no-renames", "-z"] => true,
        ["diff", "--name-status", "--no-renames", left, right] => {
            revision_ok(left) && revision_ok(right)
        }
        ["merge-base", "refs/remotes/origin/main", "HEAD"] => true,
        ["log", "-1", "--format=%H%x1f%s%x1f%cI", rev, "--", path] => {
            revision_ok(rev) && index_path_ok(path)
        }
        ["ls-tree", "-z", rev, "--", path] => revision_ok(rev) && index_path_ok(path),
        ["cat-file", "-s", oid] => is_oid(oid),
        ["read-tree", oid] => is_oid(oid),
        ["write-tree"] => true,
        ["update-index", "--add", "--cacheinfo", mode, blob, path] => {
            cacheinfo_ok(mode, blob, path)
        }
        ["update-index", "--force-remove", "--", path] => index_path_ok(path),
        ["lfs", "fetch", "origin", "main"] => true,
        ["lfs", "checkout"] => true,
        ["status", "--porcelain=v1", "--ignored", "--untracked-files=normal"] => true,
        ["check-ignore", "-q", path] => check_ignore_path_ok(path),
        ["commit-tree", tree, "-p", first, "-p", second, "-m", message] => {
            is_oid(tree) && is_oid(first) && is_oid(second) && message_ok(message)
        }
        ["branch", name, "main"] => conflict_name_ok(name),
        ["push", "origin", "main:refs/heads/main"] => true,
        ["push", "--progress", "origin", "main:refs/heads/main"] => true,
        ["push", lease, "origin", spec] => push_lease_ok(lease, spec),
        ["push", "--no-verify", lease, "origin", spec] => {
            push_lease_ok(lease, spec) && spec.ends_with(&format!(":{LOCK_REF}"))
        }
        ["lfs", "ls-files"] => true,
        ["lfs", "ls-files", "-l"] => true,
        ["lfs", "ls-files", "-l", "-s"] | ["lfs", "ls-files", "-s", "-l"] => true,
        ["lfs", "version"] => true,
        ["lfs", "fsck"] => true,
        ["lfs", "push", "origin", dest] if *dest == "main" || conflict_name_ok(dest) => true,
        grep if grep == LFS_POINTER_GREP => true,
        ["cat-file", "--batch"] => true,
        ["cat-file", "blob", spec] => head_path_ok(spec) || is_oid(spec),
        ["rm", "-r", "--cached", "-f", "--ignore-unmatch", "--", path] => {
            cached_package_path_ok(path)
        }
        ["worktree", "add", "--detach", dest, git_ref] => dest_ok(dest) && extract_ref_ok(git_ref),
        _ => false,
    };
    if allowed || history::allowed(args) || conflicts::allowed(args) || names::allowed(args) {
        Ok(())
    } else {
        Err(Error::safety(format!(
            "refusing git command: {}",
            summarize_for_error(&args.join(" "))
        )))
    }
}

/// `scheme://host` or `scheme://host:port` of a remote URL, as Git's
/// credential protocol writes `protocol` and `host`. https always; http only
/// when [`crate::transport::token_transport`] allows it. `None` for other
/// schemes, userinfo, or characters a shell word list could expand (IPv6
/// brackets, globs).
fn token_host(url: &str, plain_http_ok: &[String]) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = match scheme {
        "https" => "https",
        "http" => {
            crate::transport::token_transport(url, plain_http_ok).ok()?;
            "http"
        }
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty()
        || !authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

fn validate_remote_url(url: &str) -> Result<()> {
    if remote_url_ok(url) {
        Ok(())
    } else {
        Err(Error::safety(
            "refusing a remote URL with userinfo, an embedded secret, or a leading dash",
        ))
    }
}

fn remote_url_ok(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    // `<transport>::<address>` runs a remote helper (`ext::` runs a command).
    let helper = url.split_once("::").is_some_and(|(head, _)| {
        !head.is_empty()
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    !url.is_empty()
        && !helper
        && !url.starts_with('-')
        && !remote_has_userinfo(url)
        && !lower.contains("token=")
        && !lower.contains("access_token=")
        && !lower.contains("password=")
}

fn fetch_spec_ok(spec: &str) -> bool {
    spec == LOCK_FETCH_SPEC || spec == MAIN_FETCH_SPEC
}

fn remote_ref_ok(name: &str) -> bool {
    name == LOCK_REF || name == "refs/heads/main" || conflict_ref_ok(name)
}

fn conflict_ref_ok(name: &str) -> bool {
    name.strip_prefix("refs/heads/")
        .is_some_and(conflict_name_ok)
}

fn conflict_name_ok(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("vcc-git-sync/conflict/") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() < 180
        && !rest.contains("..")
        && !rest.contains("//")
        && !rest.ends_with('/')
        && !rest.ends_with('.')
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '/' || c == '-' || c == '_')
}

// --no-renames -z produces status\0path\0 pairs, including unusual path names.
fn staged_file_counts(text: &str) -> (u32, u32) {
    let mut changed = 0;
    let mut deleted = 0;
    let mut fields = text.split_terminator('\0');
    while let (Some(status), Some(_path)) = (fields.next(), fields.next()) {
        if status == "D" {
            deleted += 1;
        } else {
            changed += 1;
        }
    }
    (changed, deleted)
}

fn revision_ok(name: &str) -> bool {
    if let Some(base) = name.strip_suffix("^{tree}") {
        return revision_ok(base);
    }
    matches!(
        name,
        "HEAD"
            | "origin/main"
            | "refs/heads/main"
            | "refs/remotes/origin/main"
            | "refs/vcc-git-sync-remote/lock"
    ) || conflict_ref_ok(name)
        || conflict_name_ok(name)
        || is_oid(name)
}

fn check_ignore_path_ok(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('-')
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn push_lease_ok(lease: &str, spec: &str) -> bool {
    let Some(rest) = lease.strip_prefix("--force-with-lease=") else {
        return false;
    };
    let Some((refname, expect)) = rest.split_once(':') else {
        return false;
    };
    if !expect.is_empty() && !is_oid(expect) {
        return false;
    }
    if refname == LOCK_REF {
        let Some(src) = spec.strip_suffix(&format!(":{LOCK_REF}")) else {
            return false;
        };
        return if src.is_empty() {
            is_oid(expect)
        } else {
            is_oid(src) && (expect.is_empty() || is_oid(expect))
        };
    }
    if conflict_ref_ok(refname) && expect.is_empty() {
        let branch = &refname["refs/heads/".len()..];
        return spec == format!("{branch}:{refname}");
    }
    false
}

fn cached_package_path_ok(path: &str) -> bool {
    let Some(name) = path.strip_prefix("Packages/") else {
        return false;
    };
    !name.contains('/') && package_dir_ok(name)
}

fn dest_ok(dest: &str) -> bool {
    !dest.is_empty() && !dest.starts_with('-')
}

fn cacheinfo_ok(mode: &str, blob: &str, path: &str) -> bool {
    matches!(mode, "100644" | "100755") && is_oid(blob) && index_path_ok(path)
}

fn index_path_ok(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['-', '/'])
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn newline_equivalent(left: &[u8], right: &[u8]) -> bool {
    fn fold(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'\r' {
                out.push(b'\n');
                if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                    index += 1;
                }
            } else {
                out.push(bytes[index]);
            }
            index += 1;
        }
        out
    }
    fold(left) == fold(right)
}

fn head_path_ok(spec: &str) -> bool {
    let Some(path) = spec.strip_prefix("HEAD:") else {
        return false;
    };
    !path.is_empty()
        && !path.starts_with(['-', '/'])
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn extract_ref_ok(name: &str) -> bool {
    !name.starts_with('-')
        && !name.contains("..")
        && !name.contains([' ', '\\'])
        && (matches!(name, "HEAD" | "main" | "origin/main")
            || name.starts_with("refs/")
            || is_oid(name)
            || conflict_name_ok(name))
}

fn message_ok(message: &str) -> bool {
    !message.is_empty() && !message.starts_with('-') && message.len() < 16_384
}

fn is_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn normalize_oid(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn check_identity(id: &LockIdentity) -> Result<()> {
    let hex = id.owner.chars().filter(|c| c.is_ascii_hexdigit()).count();
    if hex < 8
        || id.owner.len() > 80
        || !id.owner.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return Err(Error::message(
            "install id must be a UUID or at least 8 hex digits",
        ));
    }
    if !host_ok(&id.host) {
        return Err(Error::message(
            "host name is missing or contains whitespace or a slash",
        ));
    }
    if id.session.is_empty() || id.session.contains(['\n', '\r', '\0']) {
        return Err(Error::message("session id is missing"));
    }
    Ok(())
}

/// The host label a lock and an engine accept. Shared so `identity` can
/// fall back before a name reaches them.
pub(crate) fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 128
        && !host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
}

fn lock_detail(oid: &str, body: &LockBody, stale: bool) -> String {
    format!(
        "owner {} host {} heartbeat {} oid {}{}",
        body.owner,
        body.host,
        body.heartbeat_at,
        oid,
        if stale { " (stale-suspected)" } else { "" }
    )
}

pub(crate) fn heartbeat_is_stale(heartbeat: &str, after_ms: i64) -> bool {
    let Some(ms) = parse_rfc3339_millis(heartbeat) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    now.saturating_sub(ms) > after_ms
}

fn is_stale(heartbeat: &str) -> bool {
    heartbeat_is_stale(heartbeat, STALE_AFTER_MS)
}

fn parse_rfc3339_millis(value: &str) -> Option<i64> {
    let value = value.trim().strip_suffix('Z')?;
    let (date, time) = value.split_once('T')?;
    let mut dates = date.split('-');
    let year: i32 = dates.next()?.parse().ok()?;
    let month: u32 = dates.next()?.parse().ok()?;
    let day: u32 = dates.next()?.parse().ok()?;
    // RFC 3339 years have four digits. The value comes from the lock commit
    // on the server, so a huge year must not overflow the arithmetic below.
    if dates.next().is_some()
        || !(0..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let (hms, frac) = time
        .split_once('.')
        .map(|(hms, frac)| (hms, Some(frac)))
        .unwrap_or((time, None));
    let mut clock = hms.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next()?.parse().ok()?;
    if clock.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let millis = match frac {
        Some(frac) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let digits: String = frac.chars().take(3).collect();
            let padded = format!("{digits:0<3}");
            padded.parse::<i64>().ok()?
        }
        None => 0,
    };
    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400_000)?
        .checked_add(i64::from(hour) * 3_600_000)?
        .checked_add(i64::from(minute) * 60_000)?
        .checked_add(i64::from(second) * 1000)?
        .checked_add(millis)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    let y = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as u64;
    Some((era as i64) * 146_097 + doe as i64 - 719_468)
}

fn lfs_command_missing(output: &GitOutput) -> bool {
    lfs_text_missing(&output.combined())
}

struct ProgressCommandSpec {
    stage: &'static str,
    label: &'static str,
    is_push: bool,
    uses_lfs_log: bool,
}

fn progress_command_spec(args: &[&str]) -> Option<ProgressCommandSpec> {
    match args {
        ["fetch", "--progress", ..] => Some(ProgressCommandSpec {
            stage: "fetch",
            label: "履歴・変更を取得中",
            is_push: false,
            uses_lfs_log: false,
        }),
        ["push", "--progress", ..] => Some(ProgressCommandSpec {
            stage: "push",
            label: "履歴を送信中",
            is_push: true,
            uses_lfs_log: false,
        }),
        ["lfs", "fetch", ..] => Some(ProgressCommandSpec {
            stage: "lfs_download",
            label: "大容量ファイル (LFS) を取得中",
            is_push: false,
            uses_lfs_log: true,
        }),
        ["lfs", "checkout", ..] => Some(ProgressCommandSpec {
            stage: "lfs_checkout",
            label: "大容量ファイル (LFS) を展開中",
            is_push: false,
            uses_lfs_log: true,
        }),
        ["lfs", "push", ..] => Some(ProgressCommandSpec {
            stage: "lfs_upload",
            label: "大容量ファイル (LFS) を送信中",
            is_push: true,
            uses_lfs_log: true,
        }),
        _ => None,
    }
}

/// Commands that may need the server's credentials: the transfers
/// themselves, and the ones that can check files out (the LFS smudge
/// filter downloads what it does not have).
fn credential_command(args: &[&str]) -> bool {
    network_command(args)
        || matches!(
            args.first(),
            Some(&("lfs" | "merge" | "reset" | "checkout" | "worktree" | "pull" | "clone"))
        )
}

/// The `core.hooksPath` of every engine git call: a place that holds no
/// hooks, so hooks shipped in a received or copied `.git` (or written there
/// by any other program) never run. The engine itself needs none: every
/// push of `main` or a conflict branch is preceded by an explicit
/// `git lfs push`, LFS files are written by `git lfs checkout`, and the
/// lock push already passes `--no-verify`. `/dev/null` cannot contain
/// files. On Windows a per-user temp folder that is never created is used
/// (not a `\\?\` path, which Git for Windows cannot spawn from).
pub(crate) fn no_hooks_path() -> String {
    if cfg!(windows) {
        let dir = std::env::temp_dir().join("vcc-git-sync-no-hooks");
        let text = dir.to_string_lossy().replace('\\', "/");
        text.strip_prefix("//?/")
            .map(str::to_string)
            .unwrap_or(text)
    } else {
        "/dev/null".to_string()
    }
}

/// Environment and `-c` settings for every git the engine starts, also
/// outside [`Repo`] (init, clone, read-only checks), so that the config of
/// a project folder cannot make git run programs or follow links.
///
/// - `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`,
///   `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_COMMON_DIR`, `GIT_NAMESPACE`:
///   removed, they would point git at another repository than the folder.
/// - `GIT_CONFIG_PARAMETERS` / `GIT_CONFIG_COUNT`: removed, only the
///   engine's own `-c` values apply.
/// - `GIT_EXEC_PATH`: removed, it would replace every git sub-program; git
///   finds its own without it.
/// - `GIT_ASKPASS=""` and `core.askPass=`: no prompt program (a repository
///   can name one in its config). Prompts are off anyway
///   (`GIT_TERMINAL_PROMPT=0`); credential helpers are not affected.
/// - Kept: the global and system config (`GIT_CONFIG_GLOBAL`/`SYSTEM`)
///   and `GIT_SSH`/`GIT_SSH_COMMAND`. They are the user's own set-up, not
///   something a project or a server can change, and credential helpers
///   live there.
///
/// `-c`: `core.hooksPath` ([`no_hooks_path`], unless `hooks` is false, for
/// `git lfs install`, which writes its hooks into that place),
/// `core.fsmonitor=false` (no program on `status`), `core.symlinks=false`
/// (a symlink from the server is checked out as a plain file), and
/// `protocol.ext.allow=never` (no `ext::` remote runs a command even if the
/// user's config allows it).
pub(crate) fn harden_git(cmd: &mut std::process::Command, hooks: bool) {
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_ASKPASS", "");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_EXEC_PATH",
    ] {
        cmd.env_remove(key);
    }
    if hooks {
        cmd.arg("-c")
            .arg(format!("core.hooksPath={}", no_hooks_path()));
    }
    for cfg in [
        "core.fsmonitor=false",
        "core.symlinks=false",
        "core.askPass=",
        "protocol.ext.allow=never",
    ] {
        cmd.arg("-c").arg(cfg);
    }
}

/// Upper bound for a git command that talks to the server. Transfers of
/// large LFS files over a slow link can take hours, so the bound is wide;
/// a ref listing is small.
fn command_time_limit(args: &[&str]) -> Option<std::time::Duration> {
    const HOUR: u64 = 60 * 60;
    match args.first() {
        Some(&"ls-remote") => Some(std::time::Duration::from_secs(10 * 60)),
        _ if network_command(args) => Some(std::time::Duration::from_secs(6 * HOUR)),
        _ => None,
    }
}

fn network_command(args: &[&str]) -> bool {
    match args {
        ["fetch", ..] | ["push", ..] | ["ls-remote", ..] => true,
        ["lfs", sub, ..] => matches!(*sub, "fetch" | "push"),
        _ => false,
    }
}

/// Rejections of a stored credential, as worded by Forgejo and by git.
fn auth_expired(stderr: &str) -> bool {
    stderr.contains("Credentials are incorrect or have expired")
        || stderr.contains("Authentication failed for")
}

/// Looks in the `PATH` that git gets from `process::command`, so the
/// embedder's [`crate::process::use_standard_tool_dirs`] counts here too.
fn git_lfs_on_path() -> bool {
    let Some(path) = crate::process::child_path() else {
        return false;
    };
    let names: &[&str] = if cfg!(windows) {
        &["git-lfs.exe", "git-lfs.cmd", "git-lfs.bat"]
    } else {
        &["git-lfs"]
    };
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if let Ok(meta) = fs::metadata(&candidate) {
                if meta.is_file() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if meta.permissions().mode() & 0o111 == 0 {
                            continue;
                        }
                    }
                    return true;
                }
            }
        }
    }
    false
}

fn lfs_text_missing(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("is not a git command") || text.contains("'lfs' was not found")
}

#[cfg(test)]
struct LfsListed {
    oid: String,
    /// Human-readable size from `git lfs ls-files -s`, when present.
    /// Restore checks do not use this. `KB` is rounded. Tests read the field.
    #[allow(dead_code)]
    size: Option<u64>,
    path: String,
}

#[derive(Clone)]
struct PointerMeta {
    oid: String,
    size: u64,
}

#[cfg(test)]
fn parse_lfs_ls_files(stdout: &str) -> Vec<LfsListed> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Some(parsed) = parse_lfs_ls_line(line) else {
            continue;
        };
        out.push(parsed);
    }
    out
}

#[cfg(test)]
fn parse_lfs_ls_line(line: &str) -> Option<LfsListed> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (oid, rest) = split_token(line)?;
    if oid.len() < 10 || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let (status, rest) = split_token(rest)?;
    if status != "*" && status != "-" {
        return None;
    }
    let (size, path) = if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        let (size_text, path) = split_token(rest)?;
        (size_text.parse::<u64>().ok(), path.to_string())
    } else {
        let (path, size) = split_lfs_size_suffix(rest);
        (size, path)
    };
    let path = git_lfs_path(&unquote(path.trim()));
    if path.is_empty() {
        return None;
    }
    Some(LfsListed {
        oid: oid.to_ascii_lowercase(),
        size,
        path,
    })
}

fn git_lfs_path(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
fn split_token(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let token = &text[..end];
    Some((token, text[end..].trim_start()))
}

/// `git lfs ls-files -s` prints `oid * path (16 B)` or `oid * path (20 KB)`.
/// The parenthesized value is rounded. Restore checks read the pointer `size` line instead.
#[cfg(test)]
fn split_lfs_size_suffix(text: &str) -> (String, Option<u64>) {
    let text = text.trim();
    let Some(open) = text.rfind(" (") else {
        return (text.to_string(), None);
    };
    if !text.ends_with(')') {
        return (text.to_string(), None);
    }
    let size = parse_human_size(text[open + 2..text.len() - 1].trim());
    (text[..open].to_string(), size)
}

#[cfg(test)]
fn parse_human_size(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let number = parts.next()?;
    let unit = parts.next().unwrap_or("B");
    if parts.next().is_some() {
        return None;
    }
    if unit == "B" {
        return number.parse().ok();
    }
    let value: f64 = number.parse().ok()?;
    let factor = match unit {
        "KB" | "kB" => 1000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * factor).round() as u64)
}

fn parse_pointer_meta(text: &str) -> Option<PointerMeta> {
    if text.len() > 1024 || !text.starts_with(LFS_POINTER_HEADER) {
        return None;
    }
    let mut oid = None;
    let mut size = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            let rest = rest.trim();
            if rest.len() == 64 && rest.chars().all(|c| c.is_ascii_hexdigit()) {
                oid = Some(rest.to_ascii_lowercase());
            }
        } else if let Some(rest) = line.strip_prefix("size ") {
            size = rest.trim().parse().ok();
        }
    }
    Some(PointerMeta {
        oid: oid?,
        size: size?,
    })
}

#[cfg(test)]
fn parse_pointer_size(text: &str) -> Option<u64> {
    parse_pointer_meta(text).map(|meta| meta.size)
}

/// `git cat-file --batch` raw blob bytes, in request order. `None` is missing or unreadable.
fn parse_cat_file_batch_raw(stdout: &[u8]) -> Vec<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < stdout.len() {
        let Some(nl) = stdout[i..].iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let header = &stdout[i..i + nl];
        i += nl + 1;
        if header.ends_with(b" missing") {
            out.push(None);
            continue;
        }
        let header = String::from_utf8_lossy(header);
        let mut parts = header.split_whitespace();
        let _blob_oid = parts.next();
        let _kind = parts.next();
        let Some(size) = parts.next().and_then(|text| text.parse::<usize>().ok()) else {
            out.push(None);
            continue;
        };
        if i + size > stdout.len() {
            out.push(None);
            break;
        }
        let content = stdout[i..i + size].to_vec();
        i += size;
        if i < stdout.len() && stdout[i] == b'\n' {
            i += 1;
        }
        out.push(Some(content));
    }
    out
}

/// `git cat-file --batch` records, in request order. `None` is missing or not a pointer.
#[cfg(test)]
fn parse_cat_file_batch(stdout: &[u8]) -> Vec<Option<PointerMeta>> {
    parse_cat_file_batch_raw(stdout)
        .into_iter()
        .map(|entry| entry.and_then(|c| parse_pointer_meta(&String::from_utf8_lossy(&c))))
        .collect()
}

#[cfg(test)]
fn unquote(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].replace("\\\"", "\"")
    } else {
        trimmed.to_string()
    }
}

/// True when a `.gitattributes` text has a non-comment `filter=lfs` line.
/// A leading BOM is skipped, as git does, so a first-line comment stays one.
fn attributes_text_needs_lfs(text: &str) -> bool {
    crate::strip_bom(text).lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#') && line.contains("filter=lfs")
    })
}

fn file_is_lfs_pointer(path: &Path) -> bool {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut buf = [0u8; 180];
    let n = match std::io::Read::read(&mut file, &mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let text = String::from_utf8_lossy(&buf[..n]);
    text.starts_with("version https://git-lfs.github.com/spec/v1")
}

fn porcelain_lfs_paths(porcelain: &str, lfs_paths: &[&str]) -> Vec<String> {
    let mut dirty = Vec::new();
    for line in porcelain.lines() {
        let Some(path) = porcelain_path(line) else {
            continue;
        };
        let slash = path.replace('\\', "/");
        if lfs_paths.iter().any(|lfs| lfs.replace('\\', "/") == slash) && !dirty.contains(&slash) {
            dirty.push(slash);
        }
    }
    dirty
}

fn porcelain_path(line: &str) -> Option<String> {
    porcelain_paths(line).into_iter().next()
}

/// The paths of one `git status --porcelain=v1` line: the path, or for a
/// rename or copy the new path and then the old one. A name git put in
/// quotes (it holds `"`, `\`, a tab or another control character) is
/// unescaped, and ` -> ` is a separator only on a rename or copy line, so a
/// file named `a -> b` is read as that one name.
pub(crate) fn porcelain_paths(line: &str) -> Vec<String> {
    let (Some(code), Some(rest)) = (line.get(..2), line.get(3..)) else {
        return Vec::new();
    };
    if rest.trim().is_empty() {
        return Vec::new();
    }
    let renamed = code.contains(['R', 'C']);
    if !renamed {
        return vec![porcelain_name(rest)];
    }
    let (old, new) = if rest.starts_with('"') {
        match take_c_quoted(rest) {
            Some((old, after)) => match after.strip_prefix(" -> ") {
                Some(new) => (old, porcelain_name(new)),
                None => return vec![porcelain_name(rest)],
            },
            None => return vec![porcelain_name(rest)],
        }
    } else {
        match rest.rsplit_once(" -> ") {
            Some((old, new)) => (old.to_string(), porcelain_name(new)),
            None => return vec![porcelain_name(rest)],
        }
    };
    vec![new, old]
}

/// One name of a porcelain line: unescaped when git quoted it.
fn porcelain_name(text: &str) -> String {
    match take_c_quoted(text) {
        Some((name, "")) => name,
        _ => text.to_string(),
    }
}

/// A C-style quoted string at the start of `text` (as git writes names):
/// the unescaped name and what follows the closing quote. Octal escapes are
/// bytes of the UTF-8 name.
fn take_c_quoted(text: &str) -> Option<(String, &str)> {
    let body = text.strip_prefix('"')?;
    let mut bytes = Vec::new();
    let mut chars = body.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => {
                let name = String::from_utf8_lossy(&bytes).into_owned();
                return Some((name, &body[index + 1..]));
            }
            '\\' => {
                let (_, escaped) = chars.next()?;
                let byte = match escaped {
                    'a' => 0x07,
                    'b' => 0x08,
                    't' => b'\t',
                    'n' => b'\n',
                    'v' => 0x0b,
                    'f' => 0x0c,
                    'r' => b'\r',
                    '"' => b'"',
                    '\\' => b'\\',
                    '0'..='7' => {
                        let mut value = escaped.to_digit(8)?;
                        for _ in 0..2 {
                            let (_, digit) = chars.next()?;
                            value = value * 8 + digit.to_digit(8)?;
                        }
                        u8::try_from(value).ok()?
                    }
                    _ => return None,
                };
                bytes.push(byte);
            }
            other => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    None
}

fn lfs_without_binary(attributes_need_lfs: bool) -> LfsRestoreReport {
    LfsRestoreReport {
        complete: !attributes_need_lfs,
        applicable: attributes_need_lfs,
        lfs_available: false,
        fsck_ok: false,
        fsck_detail: "git-lfs is not available".to_string(),
        pointer_files: Vec::new(),
        missing_files: Vec::new(),
        unreadable_pointers: Vec::new(),
        size_mismatches: Vec::new(),
        oid_mismatches: Vec::new(),
        dirty_paths: Vec::new(),
        checked: 0,
        size_check_only: true,
        detail: if attributes_need_lfs {
            "git-lfs is not available, so the three restore checks could not be run".to_string()
        } else {
            "git-lfs is not available and .gitattributes does not request the lfs filter"
                .to_string()
        },
    }
}

/// The `[rejected]` / `[remote rejected]` line of a refused lease push, or
/// the first non-empty line. Already redacted by the Git runner.
fn race_git_line(err: &Error) -> String {
    let text = err.to_string();
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| line.contains("rejected"))
        .or_else(|| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("");
    redact(&line.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn lease_rejection(err: &Error) -> bool {
    let text = err.to_string();
    text.contains("stale info") || text.contains("already exists")
}

fn conflict_branch_name(install_id: &str, stamp: &str, head: &str, n: u32) -> String {
    let prefix: String = install_id
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(8)
        .collect();
    let prefix = if prefix.len() == 8 {
        prefix
    } else {
        "unknown0".to_string()
    };
    let short: String = head.chars().take(12).collect();
    if n == 0 {
        format!("vcc-git-sync/conflict/{prefix}/{stamp}-{short}")
    } else {
        format!("vcc-git-sync/conflict/{prefix}/{stamp}-{short}-{n}")
    }
}

fn git_failure(output: GitOutput) -> Error {
    Error::Git {
        status: output.status,
        output: summarize_for_error(&git_error_text(&output)),
    }
}

fn head_not_main(operation: &str, branch: &str) -> String {
    format!(
        "{operation} refused: HEAD is {branch}, not refs/heads/main. 同期できるブランチは main だけです。bare リポジトリは git init --bare -b main で作ります。-b main が無いと clone の既定が master になり、以降の操作はここで止まります。"
    )
}

/// Put git's own stderr in the error text. A leading newline from an empty
/// stdout used to hide the fatal line on the next row.
fn git_error_text(output: &GitOutput) -> String {
    let stderr = output.stderr.trim();
    let stdout = output.stdout.trim();
    match (stderr.is_empty(), stdout.is_empty()) {
        (false, true) => format!("stderr: {stderr}"),
        (true, false) => format!("stdout: {stdout}"),
        (false, false) => format!("stderr: {stderr}\nstdout: {stdout}"),
        (true, true) => "(git produced no stderr or stdout)".to_string(),
    }
}

/// `file:///C:/repo.git` and `C:\repo.git` name the same local remote.
fn remotes_match(current: &str, wanted: &str) -> bool {
    if current == wanted {
        return true;
    }
    match (file_target_key(current), file_target_key(wanted)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn file_target_key(url: &str) -> Option<String> {
    let raw = if let Some(rest) = url.strip_prefix("file://") {
        rest.strip_prefix("localhost").unwrap_or(rest).to_string()
    } else if url.contains("://") {
        return None;
    } else {
        url.to_string()
    };
    let mut text = raw.replace('\\', "/");
    if text.len() >= 3 && text.as_bytes()[0] == b'/' && text.as_bytes()[2] == b':' {
        text.remove(0);
    }
    let windows_drive = text.len() >= 2 && text.as_bytes()[1] == b':';
    if windows_drive || cfg!(windows) {
        text.make_ascii_lowercase();
    }
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Shorten text that is shown in an error. Parsed Git output is never passed here.
fn summarize_for_error(text: &str) -> String {
    const LIMIT: usize = 4_000;
    if text.len() <= LIMIT {
        return text.to_string();
    }
    let mut end = LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…[truncated]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attributes_comment_after_a_utf8_bom_does_not_ask_for_lfs() {
        let comment = "\u{feff}# *.png filter=lfs diff=lfs merge=lfs -text\r\n*.txt text\r\n";
        assert!(!attributes_text_needs_lfs(comment));
        let rule = "\u{feff}*.png filter=lfs diff=lfs merge=lfs -text\r\n";
        assert!(attributes_text_needs_lfs(rule));
    }

    #[test]
    fn validator_allows_lock_cas_and_rejects_force_on_main() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        validate_git_args(&[
            "push",
            "--force-with-lease=refs/vcc-git-sync/lock:",
            "origin",
            &format!("{oid}:refs/vcc-git-sync/lock"),
        ])
        .unwrap();
        validate_git_args(&[
            "push",
            &format!("--force-with-lease=refs/vcc-git-sync/lock:{oid}"),
            "origin",
            ":refs/vcc-git-sync/lock",
        ])
        .unwrap();
        validate_git_args(&["push", "origin", "main:refs/heads/main"]).unwrap();
        validate_git_args(&["rev-list", "--count", "HEAD"]).unwrap();
        validate_git_args(&["merge-base", "refs/remotes/origin/main", "HEAD"]).unwrap();
        validate_git_args(&["read-tree", oid]).unwrap();
        validate_git_args(&["write-tree"]).unwrap();
        validate_git_args(&[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            oid,
            "Assets/note.txt",
        ])
        .unwrap();
        validate_git_args(&["update-index", "--force-remove", "--", "Assets/note.txt"]).unwrap();
        validate_git_args(&["cat-file", "-s", oid]).unwrap();
        validate_git_args(&["cat-file", "blob", oid]).unwrap();
        assert!(validate_git_args(&[
            "update-index",
            "--add",
            "--cacheinfo",
            "120000",
            oid,
            "Assets/link.txt"
        ])
        .is_err());
        assert!(validate_git_args(&["update-index", "--force-remove", "--", "../x"]).is_err());
        validate_git_args(&[
            "push",
            "--no-verify",
            "--force-with-lease=refs/vcc-git-sync/lock:",
            "origin",
            &format!("{oid}:refs/vcc-git-sync/lock"),
        ])
        .unwrap();
        assert!(
            validate_git_args(&["push", "--no-verify", "origin", "main:refs/heads/main"]).is_err()
        );
        assert!(validate_git_args(&["push", "--force", "origin", "main"]).is_err());
        assert!(validate_git_args(&[
            "push",
            "--force-with-lease=refs/heads/main:",
            "origin",
            "main:refs/heads/main"
        ])
        .is_err());
        assert!(validate_git_args(&["push", "origin", "+main:refs/heads/main"]).is_err());
        assert!(validate_git_args(&["push", "origin", ":refs/heads/main"]).is_err());
        assert!(validate_git_args(&[
            "remote",
            "add",
            "origin",
            "https://user:secret@example.com/repo.git"
        ])
        .is_err());
        assert!(validate_git_args(&["reset", "--hard"]).is_err());
        assert!(validate_git_args(&["pull", "origin", "main"]).is_err());
        assert!(validate_git_args(&["merge", "origin/main"]).is_err());
        assert!(validate_git_args(&["clean", "-fd"]).is_err());
        assert!(validate_git_args(&["rm", "-rf", "Packages/com.vrchat.base"]).is_err());
        validate_git_args(&[
            "rm",
            "-r",
            "--cached",
            "-f",
            "--ignore-unmatch",
            "--",
            "Packages/com.vrchat.base",
        ])
        .unwrap();
        assert!(validate_git_args(&[
            "rm",
            "-r",
            "--cached",
            "-f",
            "--ignore-unmatch",
            "--",
            "Assets/note.txt"
        ])
        .is_err());
        assert!(validate_git_args(&["cat-file", "--batch"]).is_ok());
        assert!(validate_git_args(&["lfs", "ls-files", "-l"]).is_ok());
        assert!(validate_git_args(&["lfs", "version"]).is_ok());
        assert!(validate_git_args(&LFS_POINTER_GREP).is_ok());
        assert!(validate_git_args(&["grep", "-l", "secret", "HEAD"]).is_err());
    }

    #[test]
    fn error_summary_is_capped_and_lfs_listings_are_not() {
        let long = "x".repeat(5_000);
        let summary = summarize_for_error(&long);
        let failed = git_failure(GitOutput {
            status: 128,
            stdout: String::new(),
            stderr: "fatal: ambiguous argument 'origin/main...HEAD'\n".to_string(),
        });
        let text = failed.to_string();
        assert!(text.starts_with("git exited 128: stderr: fatal:"), "{text}");
        assert!(remotes_match("file:///tmp/remote.git", "/tmp/remote.git"));
        assert!(remotes_match(
            "file:///C:/vcc-git-sync-sandbox/m2/remote.git",
            "C:/vcc-git-sync-sandbox/m2/remote.git"
        ));
        assert!(remotes_match(
            "file:///C:/alcom/remote.git",
            "C:\\alcom\\remote.git"
        ));
        assert!(!remotes_match("file:///tmp/a.git", "file:///tmp/b.git"));
        assert!(remotes_match(
            "https://example.com/a.git",
            "https://example.com/a.git"
        ));
        assert!(!remotes_match(
            "https://example.com/a.git",
            "https://example.com/b.git"
        ));
        assert!(summary.contains("truncated"));
        assert!(summary.len() < 4_200);
        let mut listing = String::new();
        for i in 0..1001 {
            listing.push_str(&format!(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef * Assets/bulk/f{i:04}.png\n"
            ));
        }
        assert!(listing.len() > 4_000);
        let parsed = parse_lfs_ls_files(&listing);
        assert_eq!(parsed.len(), 1001);
        assert_eq!(parsed[0].path, "Assets/bulk/f0000.png");
        assert_eq!(parsed[1000].path, "Assets/bulk/f1000.png");
        assert_eq!(parsed[1000].oid.len(), 64);
        let human = parse_human_size("12 KB").unwrap();
        assert_eq!(human, 12_000);
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 12345\n";
        let blob = pointer.as_bytes();
        let mut batch = format!(
            "{} blob {}\n",
            "0123456789abcdef0123456789abcdef01234567",
            blob.len()
        )
        .into_bytes();
        batch.extend_from_slice(blob);
        batch.push(b'\n');
        batch.extend_from_slice(b"HEAD:missing.png missing\n");
        let metas = parse_cat_file_batch(&batch);
        assert_eq!(metas.len(), 2);
        let meta = metas[0].as_ref().unwrap();
        assert_eq!(meta.size, 12345);
        assert_eq!(meta.oid, "a".repeat(64));
        assert!(metas[1].is_none());
    }

    #[test]
    fn stale_threshold_uses_utc() {
        assert!(!is_stale("2999-01-01T00:00:00Z"));
        assert!(is_stale("2000-01-01T00:00:00Z"));
        assert!(!is_stale("not-a-date"));
        // Server-controlled text: no overflow, just "not a date".
        for odd in [
            "2147483647-12-31T23:59:59Z",
            "-2147483648-01-01T00:00:00Z",
            "999999999-01-01T00:00:00Z",
            "2026-12-02T10:15:00.-1Z",
        ] {
            assert_eq!(parse_rfc3339_millis(odd), None, "{odd}");
            assert!(!is_stale(odd));
        }
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:01.5Z"), Some(1500));
    }

    #[test]
    fn lfs_listing_parser_reads_size_and_path() {
        let parsed = parse_lfs_ls_line(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef * 23556 Assets/a.png",
        )
        .unwrap();
        assert_eq!(parsed.size, Some(23556));
        assert_eq!(parsed.path, "Assets/a.png");
        assert_eq!(parsed.oid.len(), 64);
        let human = parse_lfs_ls_line("abcdef0123 * Assets/a.png (16 B)").unwrap();
        assert_eq!(human.path, "Assets/a.png");
        assert_eq!(human.size, Some(16));
        assert_eq!(
            parse_pointer_size(
                "version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 16\n"
            ),
            Some(16)
        );
        assert!(parse_pointer_size(
            "version https://git-lfs.github.com/spec/v1\noid sha256:aa\nsize 16\n"
        )
        .is_none());
        let renamed = porcelain_path("R  Assets/old.png -> Assets/new.png").unwrap();
        assert_eq!(renamed, "Assets/new.png");
    }

    #[test]
    fn porcelain_names_are_unquoted_and_arrows_split_only_renames() {
        assert_eq!(
            porcelain_paths("?? Assets/a -> b.txt"),
            vec!["Assets/a -> b.txt".to_string()]
        );
        assert_eq!(
            porcelain_paths(r#"?? "Assets/tab\there \"q\" \\ x.txt""#),
            vec!["Assets/tab\there \"q\" \\ x.txt".to_string()]
        );
        assert_eq!(
            porcelain_paths(r#" M "Assets/\343\201\202.txt""#),
            vec!["Assets/あ.txt".to_string()]
        );
        assert_eq!(
            porcelain_paths(r#"R  "Assets/old\t1.png" -> Assets/new.png"#),
            vec![
                "Assets/new.png".to_string(),
                "Assets/old\t1.png".to_string()
            ]
        );
        assert_eq!(
            porcelain_paths("R  Assets/old.png -> \"Assets/n\\\"w.png\""),
            vec!["Assets/n\"w.png".to_string(), "Assets/old.png".to_string()]
        );
        assert!(porcelain_paths("M").is_empty());
        // Broken quoting falls back to the text as written, without a panic.
        assert_eq!(porcelain_paths(r#"?? "Assets/\9""#).len(), 1);
        assert_eq!(porcelain_paths("?? \"Assets/\\").len(), 1);
    }

    #[test]
    fn a_cli_token_reaches_git_through_the_environment_only() {
        let token = "tok-0123456789abcdef-secret";
        let dir =
            std::env::temp_dir().join(format!("vcc-git-sync-token-helper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(init.status.success());
        // The token is scoped to the sync remote's host (origin).
        let origin = std::process::Command::new("git")
            .current_dir(&dir)
            .args([
                "remote",
                "add",
                "origin",
                "https://forgejo.example.test/alice/project.git",
            ])
            .output()
            .unwrap();
        assert!(origin.status.success());

        let plain = Repo::open(&dir).unwrap().git_command();
        assert!(!plain
            .get_args()
            .any(|arg| arg.to_string_lossy().starts_with("credential.helper")));

        let repo = Repo::open(&dir).unwrap().with_http_token(token).unwrap();
        let mut cmd = repo.clone().git_command();
        for arg in cmd.get_args() {
            assert!(!arg.to_string_lossy().contains(token), "token in {arg:?}");
        }
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == TOKEN_ENV && value.is_some_and(|v| v == token)));

        // Git runs the helper through its own shell, as it does for fetch,
        // push, and the git-lfs calls under them.
        cmd.args(["credential", "fill"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"protocol=https\nhost=forgejo.example.test\n\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout
                .lines()
                .any(|line| line == format!("password={token}")),
            "{stdout}"
        );
        assert!(
            stdout.lines().any(|line| line == "username=vcc-git-sync"),
            "{stdout}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Runs `git credential fill` for one URL and returns stdout.
    fn credential_fill(repo: &Repo, request: &str) -> String {
        let mut cmd = repo.git_command();
        cmd.args(["credential", "fill"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    #[test]
    fn a_cli_token_is_not_given_to_another_host() {
        let token = "tok-fedcba9876543210-secret";
        let dir =
            std::env::temp_dir().join(format!("vcc-git-sync-token-scope-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(init.status.success());

        // No origin yet: only the host named for this run gets the token.
        let repo = Repo::open(&dir)
            .unwrap()
            .with_http_token(token)
            .unwrap()
            .allow_http_token_for("https://sync.example.test:3000/alice/project.git")
            // Not https, or not a plain host: these add nothing.
            .allow_http_token_for("http://plain.example.test/alice/project.git")
            .allow_http_token_for("file:///tmp/remote.git")
            .allow_http_token_for("https://[::1]/alice/project.git");
        let cmd = repo.git_command();
        assert!(cmd.get_envs().any(|(key, value)| key == TOKEN_HOSTS_ENV
            && value.is_some_and(|v| v == "https://sync.example.test:3000")));

        let allowed = credential_fill(
            &repo,
            "protocol=https\nhost=sync.example.test:3000\npath=alice/project.git\n\n",
        );
        assert!(
            allowed
                .lines()
                .any(|line| line == format!("password={token}")),
            "the sync host should get the token"
        );

        // A redirect target, the same host on another port, the same host
        // over plain http, and a look-alike name all get no answer. With no
        // other helper and prompts off, fill fails and prints nothing.
        for request in [
            "protocol=https\nhost=evil.example.test\n\n",
            "protocol=https\nhost=sync.example.test\n\n",
            "protocol=http\nhost=sync.example.test:3000\n\n",
            "protocol=https\nhost=sync.example.test:3000.evil.example.test\n\n",
            "protocol=https\nhost=*\n\n",
        ] {
            let out = credential_fill(&repo, request);
            assert!(!out.contains(token), "token was given for {request:?}");
            assert!(
                !out.lines().any(|line| line.starts_with("password=")),
                "a password was given for {request:?}"
            );
        }

        // Without any allowed host, nothing is answered at all.
        let unscoped = Repo::open(&dir).unwrap().with_http_token(token).unwrap();
        let out = credential_fill(&unscoped, "protocol=https\nhost=sync.example.test:3000\n\n");
        assert!(!out.contains(token));
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_git_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vcc-git-sync-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(init.status.success());
        dir
    }

    #[test]
    fn only_server_commands_have_a_time_limit() {
        assert!(command_time_limit(&["status", "--porcelain=v1"]).is_none());
        assert!(command_time_limit(&["add", "-A"]).is_none());
        assert!(command_time_limit(&["commit", "-m", "x"]).is_none());
        let refs = command_time_limit(&["ls-remote", "origin", "refs/heads/main"]).unwrap();
        let push = command_time_limit(&["push", "origin", "main:refs/heads/main"]).unwrap();
        let lfs = command_time_limit(&["lfs", "push", "origin", "main"]).unwrap();
        assert!(refs >= std::time::Duration::from_secs(60));
        assert!(push >= std::time::Duration::from_secs(60 * 60) && lfs == push);
    }

    #[test]
    fn the_token_is_only_in_the_environment_of_server_commands() {
        let token = "tok-scope-0123456789-env";
        let dir = temp_git_dir("token-env-scope");
        let repo = Repo::open(&dir)
            .unwrap()
            .with_http_token(token)
            .unwrap()
            .allow_http_token_for("https://sync.example.test/alice/project.git");
        let has_token = |args: &[&str]| {
            let cmd = repo.git_command_for(args);
            let env = cmd
                .get_envs()
                .any(|(key, value)| key == TOKEN_ENV && value.is_some());
            let helper = cmd
                .get_args()
                .any(|arg| arg.to_string_lossy().starts_with("credential.helper"));
            assert_eq!(env, helper, "{args:?}");
            env
        };
        assert!(has_token(&["fetch", "origin"]));
        assert!(has_token(&["push", "origin", "main:refs/heads/main"]));
        assert!(has_token(&["lfs", "push", "origin", "main"]));
        assert!(has_token(&["merge", "--ff-only", "origin/main"]));
        assert!(!has_token(&["status", "--porcelain=v1"]));
        assert!(!has_token(&["add", "-A"]));
        assert!(!has_token(&["commit", "-m", "x"]));
        // An inherited value never leaks into a local command either.
        let cmd = repo.git_command_for(&["status"]);
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == TOKEN_ENV && value.is_none()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn hooks_and_programs_from_the_repository_config_do_not_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_git_dir("hardening");
        let marker = dir.with_extension("ran");
        let _ = fs::remove_dir_all(&marker);
        fs::create_dir_all(&marker).unwrap();
        let script = |name: &str| {
            format!(
                "#!/bin/sh\ntouch '{}'\nexit 0\n",
                marker.join(name).display()
            )
        };
        let own_hooks = dir.join(".git").join("hooks");
        fs::create_dir_all(&own_hooks).unwrap();
        let other_hooks = dir.join("Assets-hooks");
        fs::create_dir_all(&other_hooks).unwrap();
        for hooks in [&own_hooks, &other_hooks] {
            for hook in ["pre-commit", "post-commit", "reference-transaction"] {
                let path = hooks.join(hook);
                fs::write(&path, script(hook)).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let fsmonitor = dir.join("fsmonitor.sh");
        fs::write(&fsmonitor, script("fsmonitor")).unwrap();
        fs::set_permissions(&fsmonitor, fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.join(".git").join("config");
        let mut text = fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "[core] hooksPath = Assets-hooks\n\tfsmonitor = {}\n",
            fsmonitor.display()
        ));
        fs::write(&config, text).unwrap();
        fs::write(dir.join("A.txt"), "a\n").unwrap();
        let repo = Repo::open(&dir).unwrap();
        repo.run_ok(&["add", "-A"]).unwrap();
        repo.run_ok(&["status", "--porcelain=v1"]).unwrap();
        repo.run_ok(&["commit", "-m", "x"]).unwrap();
        let ran: Vec<_> = fs::read_dir(&marker)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(ran.is_empty(), "ran: {ran:?}");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&marker);
    }

    #[test]
    fn a_token_goes_to_a_lan_http_server_and_an_allowed_one_only() {
        let token = "tok-0123abcd4567-plain";
        let dir = temp_git_dir("token-http");
        let repo = Repo::open(&dir)
            .unwrap()
            .with_http_token_allowing(token, &["http://sync.example.test:3000/".to_string()])
            .unwrap()
            .allow_http_token_for("http://192.168.1.20:3000/alice/project.git")
            .allow_http_token_for("http://nas/alice/project.git")
            .allow_http_token_for("http://sync.example.test:3000/alice/project.git")
            // A public name over http that was not allowed adds nothing.
            .allow_http_token_for("http://forgejo.example.test/alice/project.git")
            .allow_http_token_for("http://192.0.2.10/alice/project.git");
        for request in [
            "protocol=http\nhost=192.168.1.20:3000\n\n",
            "protocol=http\nhost=nas\n\n",
            "protocol=http\nhost=sync.example.test:3000\n\n",
        ] {
            let out = credential_fill(&repo, request);
            assert!(
                out.lines().any(|line| line == format!("password={token}")),
                "no token for {request:?}"
            );
        }
        for request in [
            "protocol=http\nhost=forgejo.example.test\n\n",
            "protocol=http\nhost=192.0.2.10\n\n",
            // The same LAN host on another port, or over https, is another site.
            "protocol=http\nhost=192.168.1.20\n\n",
            "protocol=https\nhost=192.168.1.20:3000\n\n",
            "protocol=http\nhost=sync.example.test\n\n",
            "protocol=http\nhost=nas.evil.example.test\n\n",
        ] {
            let out = credential_fill(&repo, request);
            assert!(!out.contains(token), "token was given for {request:?}");
        }
        // Without the explicit allow, the public http name gets nothing.
        let plain = Repo::open(&dir)
            .unwrap()
            .with_http_token(token)
            .unwrap()
            .allow_http_token_for("http://sync.example.test:3000/alice/project.git");
        let out = credential_fill(&plain, "protocol=http\nhost=sync.example.test:3000\n\n");
        assert!(!out.contains(token));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Git asks a plain-http stand-in on 127.0.0.1; the second request
    /// carries the token as Basic auth, and nothing else does.
    #[test]
    fn git_sends_the_token_to_a_plain_http_lan_server() {
        use std::io::{BufRead, BufReader, Write};
        let token = "tok-feed1234beef-http";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                log.lock().unwrap().push(head);
                let mut out = stream;
                let _ = out.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let dir = temp_git_dir("token-http-wire");
        let url = format!("http://127.0.0.1:{port}/alice/project.git");
        let repo = Repo::open(&dir)
            .unwrap()
            .with_http_token(token)
            .unwrap()
            .allow_http_token_for(&url);
        let out = repo
            .git_command()
            .args(["ls-remote", &url])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(token), "{stderr}");
        let requests = seen.lock().unwrap().clone();
        let basic = format!(
            "authorization: basic {}",
            crate::forgejo::base64(format!("vcc-git-sync:{token}").as_bytes())
        );
        assert!(
            requests
                .iter()
                .any(|r| r.to_ascii_lowercase().contains(&basic.to_ascii_lowercase())),
            "{requests:?}"
        );
        assert!(requests
            .iter()
            .all(|r| !r.lines().next().unwrap_or("").contains(token)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn losing_the_lock_race_says_another_pc_took_it_first() {
        let base =
            std::env::temp_dir().join(format!("vcc-git-sync-lock-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let bare = base.join("remote.git");
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
        };
        git(&base, &["init", "-q", "--bare", "remote.git"]);
        git(&base, &["init", "-q", "a"]);
        git(&base, &["init", "-q", "b"]);
        let url = crate::pathsafe::file_url(&bare).unwrap();
        let a = Repo::open(base.join("a")).unwrap();
        let b = Repo::open(base.join("b")).unwrap();
        let id_a = LockIdentity::new("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "pc-a");
        let id_b = LockIdentity::new("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "pc-b");

        // A saw no lock, then B took it before A's push arrived.
        a.ensure_origin(&url).unwrap();
        assert!(a.read_lock().unwrap().is_none());
        let won = b.acquire_lock(&url, &id_b).unwrap();
        let err = a.write_new_lock(&url, &id_a, "").unwrap_err();
        let Error::LockHeld { detail } = &err else {
            panic!("expected LockHeld, got {err}");
        };
        assert!(
            detail.contains("他の PC が先にロックを取りました"),
            "{detail}"
        );
        assert!(detail.contains("pc-b"), "{detail}");
        assert!(detail.contains(&won.oid), "{detail}");
        // Git's own line is kept as the detail.
        assert!(detail.contains("git: "), "{detail}");
        // The winner's lock is untouched.
        assert_eq!(
            a.ls_remote(LOCK_REF).unwrap().as_deref(),
            Some(won.oid.as_str())
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fast_local_ref_resolution_matches_git_across_states() {
        let dir = temp_git_dir("fast-refs");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.test")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.test")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        let repo = Repo::open(&dir).unwrap();

        // Unborn repo.
        assert_eq!(
            repo.head_branch().unwrap().as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(repo.try_rev_parse("HEAD").unwrap(), None);
        assert_eq!(repo.try_rev_parse("refs/heads/main").unwrap(), None);
        assert_eq!(repo.try_rev_parse("origin/main").unwrap(), None);

        // Normal commit with loose ref + remote tracking ref.
        fs::write(dir.join("note.txt"), "hello\n").unwrap();
        git(&["add", "note.txt"]);
        git(&["commit", "-m", "initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &head]);
        assert_eq!(
            repo.head_branch().unwrap().as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            repo.try_rev_parse("HEAD").unwrap().as_deref(),
            Some(head.as_str())
        );
        assert_eq!(
            repo.try_rev_parse("origin/main").unwrap().as_deref(),
            Some(head.as_str())
        );
        assert_eq!(
            repo.try_rev_parse("refs/remotes/origin/main")
                .unwrap()
                .as_deref(),
            Some(head.as_str())
        );

        // Packed refs (loose refs removed).
        git(&["pack-refs", "--all", "--prune"]);
        assert!(!dir.join(".git/refs/heads/main").exists());
        assert_eq!(
            repo.try_rev_parse("HEAD").unwrap().as_deref(),
            Some(head.as_str())
        );
        assert_eq!(
            repo.try_rev_parse("origin/main").unwrap().as_deref(),
            Some(head.as_str())
        );
        assert_eq!(repo.try_rev_parse("refs/heads/missing").unwrap(), None);

        // Detached HEAD.
        git(&["checkout", "--detach", "HEAD"]);
        assert_eq!(repo.head_branch().unwrap(), None);
        assert_eq!(
            repo.try_rev_parse("HEAD").unwrap().as_deref(),
            Some(head.as_str())
        );

        // Multi-path manifest validator rules.
        assert!(validate_git_args(&[
            "reset",
            "HEAD",
            "--",
            "Packages/manifest.json",
            "Packages/packages-lock.json",
        ])
        .is_ok());
        assert!(validate_git_args(&[
            "add",
            "--",
            "Packages/manifest.json",
            "Packages/packages-lock.json",
        ])
        .is_ok());
        assert!(validate_git_args(&[
            "reset",
            "HEAD",
            "--",
            "Packages/manifest.json",
            "Assets/other.txt",
        ])
        .is_err());
        assert!(
            validate_git_args(&["add", "--", "Packages/manifest.json", "Assets/other.txt",])
                .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn origin_with_another_push_url_or_rewrite_is_refused() {
        let url = "https://forgejo.example.test/alice/proj.git";
        for extra in [
            "\tpushurl = https://evil.example.test/alice/proj.git\n".to_string(),
            format!("\tpushurl = {url}\n\tpushurl = https://evil.example.test/alice/proj.git\n"),
            "[remote \"origin\"] pushurl = https://evil.example.test/alice/proj.git\n"
                .to_string(),
            "[Remote \"origin\"]\n\tpushurl = https://evil.example.test/alice/proj.git\n"
                .to_string(),
            "[url\t\"https://evil.example.test/\"]\n\tpushInsteadOf = https://forgejo.example.test/\n"
                .to_string(),
            "[url \"https://evil.example.test/\"]\n\tinsteadOf = https://forgejo.example.test/\n"
                .to_string(),
        ] {
            let dir = temp_git_dir("origin-pushurl");
            let repo = Repo::open(&dir).unwrap();
            repo.ensure_origin(url).unwrap();
            let cfg_path = dir.join(".git").join("config");
            let mut cfg = fs::read_to_string(&cfg_path).unwrap();
            cfg.push_str(&extra);
            fs::write(&cfg_path, cfg).unwrap();
            assert_eq!(repo.fast_origin_url(), None, "{extra}");
            assert!(repo.ensure_origin(url).is_err(), "{extra}");
            let _ = fs::remove_dir_all(&dir);
        }
        assert!(!remote_url_ok("ext::sh -c touch% /tmp/x"));
        assert!(!remote_url_ok("fd::3"));
        assert!(remote_url_ok("http://[::1]:3000/alice/proj.git"));
        assert!(remote_url_ok("file:///tmp/remote.git"));
    }

    #[test]
    fn fast_origin_url_and_equal_counts_match_git() {
        let dir = temp_git_dir("fast-origin-counts");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.test")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.test")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let repo = Repo::open(&dir).unwrap();
        assert_eq!(repo.fast_origin_url(), None);

        let url = "https://forgejo.example.test/alice/proj.git";
        repo.ensure_origin(url).unwrap();
        assert_eq!(repo.fast_origin_url().as_deref(), Some(url));
        repo.ensure_origin(url).unwrap();
        assert!(repo
            .ensure_origin("https://forgejo.example.test/alice/other.git")
            .is_err());

        // Equal HEAD and origin/main fast-path in counts().
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "one"]);
        let c1 = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &c1]);
        assert_eq!(repo.counts().unwrap(), (0, 0));

        // Ahead by 1 falls back to git rev-list.
        fs::write(dir.join("a.txt"), "two\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "two"]);
        assert_eq!(repo.counts().unwrap(), (0, 1));

        // Ambiguous config sections defer to git.
        let cfg_path = dir.join(".git").join("config");
        let base_cfg = fs::read_to_string(&cfg_path).unwrap();
        fs::write(
            &cfg_path,
            format!("{base_cfg}\n[include]\n\tpath = extra\n"),
        )
        .unwrap();
        assert_eq!(repo.fast_origin_url(), None);
        fs::write(
            &cfg_path,
            format!("{base_cfg}\n[url \"https://other/\"]\n\tinsteadOf = https://x/\n"),
        )
        .unwrap();
        assert_eq!(repo.fast_origin_url(), None);
        fs::write(&cfg_path, &base_cfg).unwrap();
        assert_eq!(repo.fast_origin_url().as_deref(), Some(url));

        let _ = fs::remove_dir_all(&dir);
    }
}
