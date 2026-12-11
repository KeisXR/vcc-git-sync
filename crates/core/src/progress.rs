// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Real-time progress reporting types, parsers, and scoped guards.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

static TEMP_PROGRESS_SEQ: AtomicU64 = AtomicU64::new(1);

/// Real-time progress payload emitted during sync and onboarding operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncProgress {
    /// Operation identifier, e.g. `"onboard"`, `"clone"`, `"pull"`, `"push"`, `"sync"`, `"restore"`.
    pub operation: String,
    /// Optional target project path this event belongs to.
    pub project: Option<String>,
    /// Current stage identifier, e.g. `"copy"`, `"commit"`, `"lfs_upload"`, `"push"`, `"done"`, `"failed"`.
    pub stage: String,
    /// Short user-facing status text without secrets, tokens, or file paths.
    pub message: String,
    /// Current processed item, file, or object count within the active stage.
    pub current: u64,
    /// Total item, file, or object count when known.
    pub total: Option<u64>,
    /// Transferred or copied bytes so far when measurable.
    pub bytes_done: Option<u64>,
    /// Total bytes to transfer or copy when measurable.
    pub bytes_total: Option<u64>,
    /// Overall operation progress percentage (`0..=100`) when known.
    pub percent: Option<u8>,
    /// `true` for periodic background auto-sync ticks.
    pub background: bool,
    /// `true` when the operation has reached a terminal state (`"done"` or `"failed"`).
    pub done: bool,
    /// Redacted failure summary when `stage == "failed"`.
    pub error: Option<String>,
}

/// Callback sink receiving progress updates.
pub type ProgressSink = Arc<dyn Fn(SyncProgress) + Send + Sync>;

/// Thread-safe, composable progress context threaded through core operations.
#[derive(Clone)]
pub struct ProgressContext {
    sink: ProgressSink,
    operation: String,
    project: Option<String>,
    background: bool,
    subtask: bool,
    range_start: u8,
    range_end: u8,
    high_water: Arc<AtomicU8>,
}

impl std::fmt::Debug for ProgressContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressContext")
            .field("operation", &self.operation)
            .field("project", &self.project)
            .field("background", &self.background)
            .field("subtask", &self.subtask)
            .field("range_start", &self.range_start)
            .field("range_end", &self.range_end)
            .finish()
    }
}

impl ProgressContext {
    /// Creates a top-level progress context for a manual foreground operation.
    pub fn new(operation: impl Into<String>, sink: ProgressSink) -> Self {
        Self {
            sink,
            operation: operation.into(),
            project: None,
            background: false,
            subtask: false,
            range_start: 0,
            range_end: 100,
            high_water: Arc::new(AtomicU8::new(0)),
        }
    }

    /// Associates a target project path with all events emitted through this context.
    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Marks whether this context belongs to a periodic background sync tick.
    pub fn with_background(mut self, background: bool) -> Self {
        self.background = background;
        self
    }

    /// Returns a child context that shares the same operation, range, and sink,
    /// but will not emit terminal `"done"` / `"failed"` events when dropped.
    pub fn subtask(&self) -> Self {
        Self {
            sink: Arc::clone(&self.sink),
            operation: self.operation.clone(),
            project: self.project.clone(),
            background: self.background,
            subtask: true,
            range_start: self.range_start,
            range_end: self.range_end,
            high_water: Arc::clone(&self.high_water),
        }
    }

    /// Returns a subtask context whose stage percentages (`0..=100`) map linearly
    /// into `[min_pct, max_pct]` inside the current context's range.
    pub fn step(&self, min_pct: u8, max_pct: u8) -> Self {
        let lo = min_pct.min(100);
        let hi = max_pct.clamp(lo, 100);
        let span = self.range_end.saturating_sub(self.range_start) as u16;
        let mapped_start = self.range_start + ((span * lo as u16) / 100) as u8;
        let mapped_end = (self.range_start + ((span * hi as u16) / 100) as u8).max(mapped_start);
        Self {
            sink: Arc::clone(&self.sink),
            operation: self.operation.clone(),
            project: self.project.clone(),
            background: self.background,
            subtask: true,
            range_start: mapped_start,
            range_end: mapped_end,
            high_water: Arc::clone(&self.high_water),
        }
    }

    pub fn operation(&self) -> &str {
        &self.operation
    }

    pub fn is_background(&self) -> bool {
        self.background
    }

    pub fn is_subtask(&self) -> bool {
        self.subtask
    }

    /// Maps a local percentage (`0..=100`) into this context's sub-range and
    /// clamps monotonically using the shared high-water mark.
    pub fn map_percent(&self, local_percent: u8) -> u8 {
        let clamped = local_percent.min(100) as u16;
        let span = self.range_end.saturating_sub(self.range_start) as u16;
        let raw = self
            .range_start
            .saturating_add(((span * clamped) / 100) as u8);
        let mapped = raw.min(100);
        let mut prev = self.high_water.load(Ordering::Relaxed);
        loop {
            let next = mapped.max(prev);
            match self.high_water.compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    /// Emits a non-terminal progress event, applying the current operation name,
    /// background flag, and monotonic percentage mapping.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_stage(
        &self,
        stage: impl Into<String>,
        message: impl Into<String>,
        current: u64,
        total: Option<u64>,
        bytes_done: Option<u64>,
        bytes_total: Option<u64>,
        local_percent: Option<u8>,
    ) {
        let percent = local_percent.map(|p| self.map_percent(p));
        (self.sink)(SyncProgress {
            operation: self.operation.clone(),
            project: self.project.clone(),
            stage: stage.into(),
            message: message.into(),
            current,
            total,
            bytes_done,
            bytes_total,
            percent,
            background: self.background,
            done: false,
            error: None,
        });
    }

    /// Emits a terminal completion event (`stage = "done"`, `done = true`).
    pub fn emit_done(&self, message: impl Into<String>) {
        self.high_water.store(100, Ordering::Relaxed);
        (self.sink)(SyncProgress {
            operation: self.operation.clone(),
            project: self.project.clone(),
            stage: "done".to_string(),
            message: message.into(),
            current: 1,
            total: Some(1),
            bytes_done: None,
            bytes_total: None,
            percent: Some(100),
            background: self.background,
            done: true,
            error: None,
        });
    }

    /// Emits a terminal failure event (`stage = "failed"`, `done = true`).
    pub fn emit_failed(&self, message: impl Into<String>, error: impl Into<String>) {
        (self.sink)(SyncProgress {
            operation: self.operation.clone(),
            project: self.project.clone(),
            stage: "failed".to_string(),
            message: message.into(),
            current: 0,
            total: None,
            bytes_done: None,
            bytes_total: None,
            percent: None,
            background: self.background,
            done: true,
            error: Some(error.into()),
        });
    }
}

/// Emits a terminal completion or failure event when a top-level operation finishes or drops.
pub struct OperationGuard {
    ctx: Option<ProgressContext>,
    finished: Arc<AtomicBool>,
}

impl OperationGuard {
    /// Starts an operation guard if `ctx` is a top-level (non-subtask) context.
    pub fn start(ctx: Option<&ProgressContext>, initial_message: &str) -> Self {
        let Some(ctx) = ctx else {
            return Self {
                ctx: None,
                finished: Arc::new(AtomicBool::new(true)),
            };
        };
        if ctx.is_subtask() {
            return Self {
                ctx: None,
                finished: Arc::new(AtomicBool::new(true)),
            };
        }
        ctx.emit_stage("prepare", initial_message, 0, None, None, None, Some(0));
        Self {
            ctx: Some(ctx.clone()),
            finished: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Marks the operation completed successfully.
    pub fn finish_ok(&mut self, message: impl Into<String>) {
        if let Some(ctx) = &self.ctx {
            if !self.finished.swap(true, Ordering::SeqCst) {
                ctx.emit_done(message);
            }
        }
    }

    /// Marks the operation failed with a concise error description.
    pub fn finish_err(&mut self, message: impl Into<String>, error: impl Into<String>) {
        if let Some(ctx) = &self.ctx {
            if !self.finished.swap(true, Ordering::SeqCst) {
                ctx.emit_failed(message, error);
            }
        }
    }

    /// Wraps a `crate::Result<T>` so that any error automatically emits `failed`
    /// while callers can finish with `finish_ok` on success (or let `Drop` catch panics).
    pub fn record_result<T, E: std::fmt::Display>(
        &mut self,
        res: std::result::Result<T, E>,
        ok_message: &str,
        fail_message: &str,
    ) -> std::result::Result<T, E> {
        match res {
            Ok(val) => {
                self.finish_ok(ok_message);
                Ok(val)
            }
            Err(err) => {
                self.finish_err(fail_message, err.to_string());
                Err(err)
            }
        }
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if let Some(ctx) = &self.ctx {
            if !self.finished.swap(true, Ordering::SeqCst) {
                ctx.emit_failed("処理が中断されました", "処理が完了する前に終了しました");
            }
        }
    }
}

/// Unique temporary file for `GIT_LFS_PROGRESS`, cleaned up on drop.
pub struct TempProgressFile {
    path: PathBuf,
}

impl TempProgressFile {
    /// Creates an empty unique file in the system temp directory.
    pub fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = TEMP_PROGRESS_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("vcc-git-sync-lfs-progress-{pid}-{seq}.log"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temp progress file",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempProgressFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Direction reported by Git LFS in `GIT_LFS_PROGRESS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfsDirection {
    Download,
    Upload,
    Checkout,
}

impl LfsDirection {
    pub fn stage(self) -> &'static str {
        match self {
            Self::Download => "lfs_download",
            Self::Upload => "lfs_upload",
            Self::Checkout => "lfs_checkout",
        }
    }
}

/// Parsed single line from `GIT_LFS_PROGRESS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LfsProgress {
    pub direction: LfsDirection,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub percent: Option<u8>,
}

/// Parses one line written by Git LFS (`GIT_LFS_PROGRESS`):
/// `<direction> <current>/<totalFiles> <bytesSoFar>/<bytesTotal> <path>`
///
/// Only the first three whitespace-separated fields are read so filenames with
/// spaces or Unicode characters parse cleanly without exposing paths.
pub fn parse_lfs_progress_line(line: &str) -> Option<LfsProgress> {
    let mut parts = line.split_whitespace();
    let dir = match parts.next()? {
        "download" => LfsDirection::Download,
        "upload" => LfsDirection::Upload,
        "checkout" => LfsDirection::Checkout,
        _ => return None,
    };
    let (files_done, files_total) = parse_slash_pair(parts.next()?)?;
    let (bytes_done, bytes_total) = parse_slash_pair(parts.next()?)?;
    let percent = if bytes_total > 0 {
        Some(((bytes_done.min(bytes_total) as u128 * 100) / bytes_total as u128).min(100) as u8)
    } else if files_total > 0 {
        Some(((files_done.min(files_total) as u128 * 100) / files_total as u128).min(100) as u8)
    } else {
        None
    };
    Some(LfsProgress {
        direction: dir,
        files_done,
        files_total,
        bytes_done,
        bytes_total,
        percent,
    })
}

fn parse_slash_pair(token: &str) -> Option<(u64, u64)> {
    let (left, right) = token.split_once('/')?;
    let a = left.parse::<u64>().ok()?;
    let b = right.parse::<u64>().ok()?;
    Some((a, b))
}

/// Internal Git `--progress` phase extracted from stderr segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitPhase {
    Enumerating,
    Counting,
    Compressing,
    Writing,
    Receiving,
    Resolving,
    Unpacking,
    Updating,
    Filtering,
}

/// Parsed Git `--progress` stderr segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitProgress {
    pub phase: GitPhase,
    pub percent: u8,
    pub current: Option<u64>,
    pub total: Option<u64>,
}

/// Parses one `\r`- or `\n`-delimited segment from Git `--progress` stderr output.
pub fn parse_git_progress_segment(segment: &str) -> Option<GitProgress> {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_remote = trimmed
        .strip_prefix("remote:")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let (label, rest) = without_remote.split_once(':')?;
    let phase = match label.trim().to_ascii_lowercase().as_str() {
        "enumerating objects" => GitPhase::Enumerating,
        "counting objects" => GitPhase::Counting,
        "compressing objects" => GitPhase::Compressing,
        "writing objects" => GitPhase::Writing,
        "receiving objects" => GitPhase::Receiving,
        "resolving deltas" => GitPhase::Resolving,
        "unpacking objects" => GitPhase::Unpacking,
        "updating files" | "checking out files" => GitPhase::Updating,
        "filtering content" => GitPhase::Filtering,
        _ => return None,
    };
    let pct_idx = rest.find('%')?;
    let before_pct = rest[..pct_idx].trim_end();
    let digits_start = before_pct
        .char_indices()
        .rfind(|(_, c)| !c.is_ascii_digit())
        // Step over the whole character: it may be multi-byte (`é5%`).
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let digits = &before_pct[digits_start..];
    if digits.is_empty() {
        return None;
    }
    let percent = digits.parse::<u8>().ok()?.min(100);
    let (current, total) = rest[pct_idx + 1..]
        .split_once('(')
        .and_then(|(_, after_open)| after_open.split_once(')'))
        .and_then(|(inside, _)| parse_slash_pair(inside.trim()))
        .map(|(a, b)| (Some(a), Some(b)))
        .unwrap_or((None, None));
    Some(GitProgress {
        phase,
        percent,
        current,
        total,
    })
}

/// Maps a single Git command's internal sub-phases to a smooth command-level `0..=100` percentage.
pub fn map_git_command_percent(is_push: bool, g: &GitProgress) -> u8 {
    let (lo, hi) = if is_push {
        match g.phase {
            GitPhase::Enumerating | GitPhase::Counting => (0u8, 10u8),
            GitPhase::Compressing => (10, 25),
            GitPhase::Writing => (25, 95),
            GitPhase::Resolving | GitPhase::Unpacking => (95, 99),
            GitPhase::Filtering => (10, 90),
            GitPhase::Receiving | GitPhase::Updating => (0, 100),
        }
    } else {
        match g.phase {
            GitPhase::Enumerating | GitPhase::Counting | GitPhase::Compressing => (0, 15),
            GitPhase::Receiving => (15, 75),
            GitPhase::Resolving | GitPhase::Unpacking => (75, 85),
            GitPhase::Updating => (85, 98),
            GitPhase::Filtering => (80, 99),
            GitPhase::Writing => (0, 100),
        }
    };
    let span = hi.saturating_sub(lo) as u16;
    lo.saturating_add(((span * g.percent as u16) / 100) as u8)
        .min(100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn multibyte_text_before_the_percent_does_not_panic() {
        let parsed = parse_git_progress_segment("remote: Counting objects: é5% (1/20)").unwrap();
        assert_eq!(parsed.percent, 5);
        assert_eq!(parsed.current, Some(1));
        let parsed = parse_git_progress_segment("Receiving objects: \u{fffd}42%").unwrap();
        assert_eq!(parsed.percent, 42);
        assert!(parse_git_progress_segment("Counting objects: あ%").is_none());
    }

    #[test]
    fn parses_lfs_progress_with_spaces_and_unicode_paths() {
        let line = "upload 2/5 5242880/10485760 Assets/アバター 衣装/Model v2.fbx";
        let parsed = parse_lfs_progress_line(line).expect("should parse upload line");
        assert_eq!(parsed.direction, LfsDirection::Upload);
        assert_eq!(parsed.files_done, 2);
        assert_eq!(parsed.files_total, 5);
        assert_eq!(parsed.bytes_done, 5_242_880);
        assert_eq!(parsed.bytes_total, 10_485_760);
        assert_eq!(parsed.percent, Some(50));

        let dl = parse_lfs_progress_line("download 3/3 0/0 Assets/empty.bin").unwrap();
        assert_eq!(dl.direction, LfsDirection::Download);
        assert_eq!(dl.percent, Some(100));

        let co = parse_lfs_progress_line("checkout 1/4 25/100 Assets/a.png").unwrap();
        assert_eq!(co.direction, LfsDirection::Checkout);
        assert_eq!(co.percent, Some(25));

        assert_eq!(parse_lfs_progress_line("invalid line"), None);
    }

    #[test]
    fn parses_git_progress_segments() {
        let g =
            parse_git_progress_segment("Receiving objects:  42% (126/300), 12.34 MiB | 5.20 MiB/s")
                .expect("receiving objects");
        assert_eq!(g.phase, GitPhase::Receiving);
        assert_eq!(g.percent, 42);
        assert_eq!(g.current, Some(126));
        assert_eq!(g.total, Some(300));

        let remote = parse_git_progress_segment("remote: Compressing objects: 100% (18/18), done.")
            .expect("remote compressing");
        assert_eq!(remote.phase, GitPhase::Compressing);
        assert_eq!(remote.percent, 100);
        assert_eq!(remote.current, Some(18));
        assert_eq!(remote.total, Some(18));

        let writing = parse_git_progress_segment("Writing objects:   5% (1/20)").unwrap();
        assert_eq!(writing.phase, GitPhase::Writing);
        assert_eq!(writing.percent, 5);
        assert!(map_git_command_percent(true, &writing) >= 25);

        let counting = parse_git_progress_segment("Counting objects: 100% (12/12), done.").unwrap();
        assert_eq!(counting.phase, GitPhase::Counting);
        assert!(map_git_command_percent(true, &counting) <= 10);

        assert_eq!(parse_git_progress_segment("Everything up-to-date"), None);
    }

    #[test]
    fn step_ranges_and_monotonic_high_water_work() {
        let events = Arc::new(Mutex::new(Vec::<SyncProgress>::new()));
        let recorded = Arc::clone(&events);
        let sink: ProgressSink = Arc::new(move |ev| {
            recorded.lock().unwrap().push(ev);
        });
        let ctx = ProgressContext::new("onboard", sink).with_project("C:/proj/MyAvatar");
        {
            let mut guard = OperationGuard::start(Some(&ctx), "準備中");
            let copy = ctx.step(10, 40);
            copy.emit_stage("copy", "複製中", 1, Some(2), Some(50), Some(100), Some(50));
            copy.emit_stage(
                "copy",
                "複製中",
                2,
                Some(2),
                Some(100),
                Some(100),
                Some(100),
            );
            // Lower percentage in later step stays monotonic.
            let push = ctx.step(50, 90);
            push.emit_stage("push", "送信中", 0, None, None, None, Some(10));
            guard.finish_ok("完了");
        }
        let list = events.lock().unwrap();
        let percents: Vec<Option<u8>> = list.iter().map(|e| e.percent).collect();
        assert_eq!(
            percents,
            vec![Some(0), Some(25), Some(40), Some(54), Some(100)]
        );
        assert!(list.iter().all(|e| e.operation == "onboard"));
        assert!(list
            .iter()
            .all(|e| e.project.as_deref() == Some("C:/proj/MyAvatar")));
        assert!(list.iter().all(|e| !e.background));
        assert_eq!(list.last().unwrap().stage, "done");
        assert!(list.last().unwrap().done);
    }

    #[test]
    fn guard_drop_emits_failed_unless_subtask_or_finished() {
        let events = Arc::new(Mutex::new(Vec::<SyncProgress>::new()));
        let recorded = Arc::clone(&events);
        let sink: ProgressSink = Arc::new(move |ev| {
            recorded.lock().unwrap().push(ev);
        });
        let ctx = ProgressContext::new("clone", sink);
        {
            let _sub = OperationGuard::start(Some(&ctx.subtask()), "無視");
        }
        assert!(events.lock().unwrap().is_empty());

        {
            let _guard = OperationGuard::start(Some(&ctx), "開始");
        }
        let list = events.lock().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].stage, "failed");
        assert!(list[1].done);
        assert!(list[1].error.is_some());
    }

    #[test]
    fn temp_progress_file_is_created_and_cleaned_up() {
        let path = {
            let tmp = TempProgressFile::new().expect("create temp progress file");
            assert!(tmp.path().exists());
            tmp.path().to_path_buf()
        };
        assert!(!path.exists());
    }
}
