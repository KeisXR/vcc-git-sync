// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Unity process detection (V11).
//!
//! "Open" means the lockfile exists, or a Unity process that names this
//! project was found. A failed process listing is "unknown", never "running",
//! so it can only fall back to the lockfile-only rule used before.
//!
//! This module never opens, locks, or deletes `Temp/UnityLockfile`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::git_ops::UnityProbe;
use crate::pathsafe::{self, PathKeys};

/// Age a listing may have when the caller is only idle-polling.
pub const IDLE_TTL: Duration = Duration::from_secs(30);
/// Age a listing may have while a sync step is running.
pub const WATCH_TTL: Duration = Duration::from_secs(2);
/// After a failed listing, no new listing is started for this long.
pub const FAILURE_BACKOFF: Duration = Duration::from_secs(60);
/// A listing command that takes longer than this is killed and counts as failed.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(8);
/// A lockfile with no Unity behind it is reported as a suspected crash after this.
pub const CRASH_GRACE: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- types

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectArg {
    /// Possible values of `-projectPath`. `ps` loses quoting, so there can be several.
    Candidates(Vec<String>),
    /// No readable, absolute `-projectPath`.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnityProcess {
    pub pid: u32,
    pub project: ProjectArg,
}

/// The listing could not be obtained. This is not "no Unity".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListFailure(pub String);

impl std::fmt::Display for ListFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unity process listing failed: {}", self.0)
    }
}

/// `Ok(vec![])` means "no Unity process" for certain. `Err` means "unknown".
pub trait ProcessLister: Send + Sync {
    fn list_unity(&self) -> Result<Vec<UnityProcess>, ListFailure>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessView {
    Running,
    NotRunning { unattributed: bool },
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnityEvidence {
    Lockfile,
    Process,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnityVerdict {
    Closed,
    Open(UnityEvidence),
    /// The lockfile is there, but no Unity is running anywhere that could own it.
    LockfileOnly,
}

/// The table of the design, as a pure function.
pub fn classify(lockfile: bool, view: ProcessView) -> UnityVerdict {
    match (lockfile, view) {
        (false, ProcessView::Running) => UnityVerdict::Open(UnityEvidence::Process),
        (true, ProcessView::Running) => UnityVerdict::Open(UnityEvidence::Both),
        (true, ProcessView::NotRunning { unattributed: true }) => {
            UnityVerdict::Open(UnityEvidence::Lockfile)
        }
        (
            true,
            ProcessView::NotRunning {
                unattributed: false,
            },
        ) => UnityVerdict::LockfileOnly,
        (true, ProcessView::Unavailable) => UnityVerdict::Open(UnityEvidence::Lockfile),
        (false, _) => UnityVerdict::Closed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// List now.
    Fresh,
    /// A listing at most this old may be reused.
    Within(Duration),
}

/// Steps right before an action need a new listing; steps that only watch may
/// reuse a recent one. Unknown names are `Fresh`.
pub fn freshness_for(step: &str) -> Freshness {
    match step {
        "start" | "fetch" | "merge" | "lfs-fetch" | "lfs-checkout" | "resolve"
        | "identical-tree" => Freshness::Fresh,
        _ if step.starts_with("during:")
            || step.starts_with("after:")
            || step.starts_with("gate:") =>
        {
            Freshness::Within(WATCH_TTL)
        }
        _ => Freshness::Fresh,
    }
}

// ---------------------------------------------------------------- parsing

#[derive(Deserialize)]
struct WinRow {
    #[serde(rename = "ProcessId")]
    pid: u32,
    #[serde(rename = "CommandLine")]
    command_line: Option<String>,
}

/// Accepts empty output, one object, or an array.
pub fn parse_windows_json(text: &str) -> Result<Vec<UnityProcess>, ListFailure> {
    let trimmed = text.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| ListFailure(format!("bad JSON: {e}")))?;
    let rows: Vec<WinRow> = match value {
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>(),
        other => serde_json::from_value(other).map(|row| vec![row]),
    }
    .map_err(|e| ListFailure(format!("unexpected JSON shape: {e}")))?;
    Ok(rows
        .into_iter()
        .map(|row| UnityProcess {
            pid: row.pid,
            project: match row.command_line {
                Some(line) => project_from_args(&split_windows_args(&line)),
                None => ProjectArg::Unknown,
            },
        })
        .collect())
}

fn project_from_args(args: &[String]) -> ProjectArg {
    let found = args
        .iter()
        .position(|arg| arg.eq_ignore_ascii_case("-projectPath"));
    match found.and_then(|i| args.get(i + 1)) {
        Some(value) if pathsafe::is_absolute_spelling(value) => {
            ProjectArg::Candidates(vec![value.clone()])
        }
        _ => ProjectArg::Unknown,
    }
}

/// Splits like `CommandLineToArgvW`: `\"` is a quote, backslashes before a
/// quote are halved, and other backslashes are literal.
pub fn split_windows_args(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut in_quote = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let mut n = 0;
                while i < chars.len() && chars[i] == '\\' {
                    n += 1;
                    i += 1;
                }
                if i < chars.len() && chars[i] == '"' {
                    cur.extend(std::iter::repeat_n('\\', n / 2));
                    if n % 2 == 1 {
                        cur.push('"');
                        i += 1;
                    }
                } else {
                    cur.extend(std::iter::repeat_n('\\', n));
                }
                have = true;
                continue;
            }
            '"' => {
                in_quote = !in_quote;
                have = true;
            }
            c if c.is_whitespace() && !in_quote => {
                if have {
                    args.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                cur.push(c);
                have = true;
            }
        }
        i += 1;
    }
    if have {
        args.push(cur);
    }
    args
}

/// Parses `ps -axww -o pid=,args=`.
pub fn parse_ps(text: &str) -> Vec<UnityProcess> {
    text.lines().filter_map(parse_ps_line).collect()
}

fn parse_ps_line(line: &str) -> Option<UnityProcess> {
    let line = line.trim_start();
    let split = line.find(char::is_whitespace)?;
    let pid: u32 = line[..split].parse().ok()?;
    let rest = line[split..].trim_start();
    let exe = rest.find(" -").map_or(rest, |at| &rest[..at]);
    if !(exe == "Unity" || exe.ends_with("/Unity")) {
        return None;
    }
    // ASCII lowercasing keeps byte offsets, so the index is valid in `rest`.
    let lower = rest.to_ascii_lowercase();
    const FLAG: &str = " -projectpath ";
    let project = match lower.find(FLAG) {
        None => ProjectArg::Unknown,
        Some(at) => {
            let value = rest[at + FLAG.len()..].trim();
            let mut candidates: Vec<String> = Vec::new();
            let mut push = |text: &str| {
                let text = text.trim();
                if !text.is_empty()
                    && pathsafe::is_absolute_spelling(text)
                    && !candidates.iter().any(|c| c == text)
                {
                    candidates.push(text.to_string());
                }
            };
            for (at, _) in value.match_indices(" -") {
                push(&value[..at]);
            }
            push(value);
            if candidates.is_empty() {
                ProjectArg::Unknown
            } else {
                ProjectArg::Candidates(candidates)
            }
        }
    };
    Some(UnityProcess { pid, project })
}

// ---------------------------------------------------------------- listing

/// Lists Unity editors through an external command.
pub struct SystemLister;

impl ProcessLister for SystemLister {
    fn list_unity(&self) -> Result<Vec<UnityProcess>, ListFailure> {
        #[cfg(debug_assertions)]
        if std::env::var("VCC_GIT_SYNC_TEST_LISTER_FAIL").as_deref() == Ok("1") {
            return Err(ListFailure(
                "forced by VCC_GIT_SYNC_TEST_LISTER_FAIL".into(),
            ));
        }
        // Fast path on Windows: check the Win32 process snapshot before
        // starting PowerShell + CIM (~350-500ms each). When no `Unity.exe`
        // process exists, there are no command lines to read. If the snapshot
        // fails or any `Unity.exe` is present, fall through to PowerShell.
        #[cfg(windows)]
        if has_process_named_windows("Unity.exe") == Some(false) {
            return Ok(Vec::new());
        }
        let mut cmd = system_command();
        cmd.stdin(std::process::Stdio::null())
            .current_dir(std::env::temp_dir());
        let started = Instant::now();
        let out =
            crate::process::output_with_stop(&mut cmd, Duration::from_millis(20), &mut || {
                started.elapsed() > LIST_TIMEOUT
            })
            .map_err(|e| ListFailure(format!("cannot start the listing command: {e}")))?
            .ok_or_else(|| ListFailure("the listing command timed out".into()))?;
        if !out.status.success() {
            return Err(ListFailure(format!(
                "the listing command exited with {}",
                out.status
            )));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        #[cfg(windows)]
        {
            parse_windows_json(&text)
        }
        #[cfg(not(windows))]
        {
            Ok(parse_ps(&text))
        }
    }
}

#[cfg(windows)]
fn has_process_named_windows(target: &str) -> Option<bool> {
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == 0 || snap == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; 260],
    };
    let first = unsafe { Process32FirstW(snap, &mut entry) };
    if first == 0 {
        unsafe { CloseHandle(snap) };
        return None;
    }
    let mut found = false;
    loop {
        let len = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.sz_exe_file.len());
        let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
        if name.eq_ignore_ascii_case(target) {
            found = true;
            break;
        }
        if unsafe { Process32NextW(snap, &mut entry) } == 0 {
            break;
        }
    }
    unsafe { CloseHandle(snap) };
    Some(found)
}

#[cfg(windows)]
fn system_command() -> std::process::Command {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let exe = Path::new(&root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let mut cmd = crate::process::command(exe);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$ErrorActionPreference='Stop'; \
         [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); \
         Get-CimInstance Win32_Process -Filter \"Name='Unity.exe'\" | \
         Select-Object ProcessId,CommandLine | ConvertTo-Json -Compress",
    ]);
    cmd
}

#[cfg(not(windows))]
fn system_command() -> std::process::Command {
    let mut cmd = crate::process::command("ps");
    cmd.args(["-axww", "-o", "pid=,args="]);
    cmd.env(
        "LC_ALL",
        if cfg!(target_os = "macos") {
            "en_US.UTF-8"
        } else {
            "C.UTF-8"
        },
    );
    cmd
}

// ---------------------------------------------------------------- detector

/// A monotonic clock, as an offset from an arbitrary origin.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// A clock the test moves by hand.
#[derive(Default)]
pub struct ManualClock {
    now: Mutex<Duration>,
}

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        if let Ok(mut now) = self.now.lock() {
            *now += by;
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        self.now.lock().map(|now| *now).unwrap_or_default()
    }
}

#[derive(Default)]
struct DetectorState {
    cache: Option<(Duration, Vec<UnityProcess>)>,
    failed_at: Option<Duration>,
}

/// One per PC. Owns the cache, the TTL rules, and the wait after a failure.
pub struct UnityDetector {
    lister: Arc<dyn ProcessLister>,
    clock: Arc<dyn Clock>,
    state: Mutex<DetectorState>,
    calls: AtomicUsize,
}

impl UnityDetector {
    pub fn new(lister: Arc<dyn ProcessLister>, clock: Arc<dyn Clock>) -> Self {
        Self {
            lister,
            clock,
            state: Mutex::new(DetectorState::default()),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn system() -> Self {
        Self::new(Arc::new(SystemLister), Arc::new(SystemClock::default()))
    }

    /// How many times the lister was actually started.
    pub fn list_calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub fn processes(&self, freshness: Freshness) -> Result<Vec<UnityProcess>, ListFailure> {
        // Held across the listing on purpose: one listing at a time per PC.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = self.clock.now();
        if let Some(at) = state.failed_at {
            if now.saturating_sub(at) < FAILURE_BACKOFF {
                return Err(ListFailure("waiting after a failed listing".into()));
            }
        }
        if let (Freshness::Within(ttl), Some((at, found))) = (freshness, state.cache.as_ref()) {
            if now.saturating_sub(*at) < ttl {
                return Ok(found.clone());
            }
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.lister.list_unity() {
            Ok(found) => {
                state.failed_at = None;
                state.cache = Some((now, found.clone()));
                Ok(found)
            }
            Err(err) => {
                state.cache = None;
                state.failed_at = Some(now);
                Err(err)
            }
        }
    }
}

// ---------------------------------------------------------------- monitor

/// A detector plus the keys of one project.
#[derive(Clone)]
pub struct UnityMonitor {
    detector: Arc<UnityDetector>,
    keys: Arc<PathKeys>,
}

impl UnityMonitor {
    pub fn new(detector: Arc<UnityDetector>, project: &Path) -> crate::Result<Self> {
        Ok(Self {
            detector,
            keys: Arc::new(PathKeys::new(project, pathsafe::PROJECT_PATHS_FOLD_CASE)?),
        })
    }

    pub fn view(&self, freshness: Freshness) -> ProcessView {
        view_of(&self.detector, &self.keys, freshness)
    }

    /// `true` only when a process names this project. The lockfile is checked elsewhere.
    pub fn probe(&self) -> UnityProbe {
        let detector = self.detector.clone();
        let keys = self.keys.clone();
        Arc::new(move |step: &str| {
            view_of(&detector, &keys, freshness_for(step)) == ProcessView::Running
        })
    }
}

fn view_of(detector: &UnityDetector, project: &PathKeys, freshness: Freshness) -> ProcessView {
    let found = match detector.processes(freshness) {
        Ok(found) => found,
        Err(_) => return ProcessView::Unavailable,
    };
    let mut unattributed = false;
    for process in &found {
        let ProjectArg::Candidates(candidates) = &process.project else {
            unattributed = true;
            continue;
        };
        let mut attributed = false;
        for text in candidates {
            if !pathsafe::is_absolute_spelling(text) {
                continue;
            }
            attributed = true;
            if let Ok(keys) = PathKeys::new(Path::new(text), pathsafe::PROJECT_PATHS_FOLD_CASE) {
                if project.matches(&keys) {
                    return ProcessView::Running;
                }
            }
        }
        if !attributed {
            unattributed = true;
        }
    }
    ProcessView::NotRunning { unattributed }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("vcc-git-sync-unity-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cands(list: &[&str]) -> ProjectArg {
        ProjectArg::Candidates(list.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn u1_classify_table() {
        use ProcessView::*;
        use UnityEvidence::*;
        use UnityVerdict::*;
        assert_eq!(classify(false, Running), Open(Process));
        assert_eq!(classify(true, Running), Open(Both));
        assert_eq!(
            classify(true, NotRunning { unattributed: true }),
            Open(Lockfile)
        );
        assert_eq!(classify(true, Unavailable), Open(Lockfile));
        assert_eq!(
            classify(
                true,
                NotRunning {
                    unattributed: false
                }
            ),
            LockfileOnly
        );
        assert_eq!(
            classify(
                false,
                NotRunning {
                    unattributed: false
                }
            ),
            Closed
        );
        assert_eq!(classify(false, NotRunning { unattributed: true }), Closed);
        assert_eq!(classify(false, Unavailable), Closed);
    }

    #[test]
    fn u2_windows_json_shapes() {
        assert_eq!(parse_windows_json("").unwrap(), vec![]);
        assert_eq!(parse_windows_json("  \r\n").unwrap(), vec![]);
        assert_eq!(parse_windows_json("null").unwrap(), vec![]);
        let one = r#"{"ProcessId":7,"CommandLine":"\"C:\\Unity\\Unity.exe\" -projectPath \"D:\\a b\\p\" -useHub"}"#;
        assert_eq!(
            parse_windows_json(one).unwrap(),
            vec![UnityProcess {
                pid: 7,
                project: cands(&[r"D:\a b\p"])
            }]
        );
        let many = r#"[{"ProcessId":1,"CommandLine":null},{"ProcessId":2,"CommandLine":"Unity.exe -projectPath E:\\p"}]"#;
        let rows = parse_windows_json(many).unwrap();
        assert_eq!(rows[0].project, ProjectArg::Unknown);
        assert_eq!(rows[1].project, cands(&[r"E:\p"]));
        assert!(parse_windows_json("{not json").is_err());
        assert!(parse_windows_json(r#"{"ProcessId":"x"}"#).is_err());
    }

    #[test]
    fn u3_split_windows_args() {
        assert_eq!(split_windows_args(r#"a "b c" d"#), vec!["a", "b c", "d"]);
        assert_eq!(split_windows_args(r#"x "a\"b" y"#), vec!["x", "a\"b", "y"]);
        // A trailing backslash pair before the closing quote is one backslash.
        assert_eq!(split_windows_args(r#""C:\a b\\" z"#), vec![r"C:\a b\", "z"]);
        assert_eq!(split_windows_args(r"C:\a\b c"), vec![r"C:\a\b", "c"]);
        assert_eq!(
            split_windows_args(r#"-projectPath "D:\日本語 の\p""#),
            vec!["-projectPath", r"D:\日本語 の\p"]
        );
        assert_eq!(split_windows_args(r#""" x"#), vec!["", "x"]);
    }

    #[test]
    fn u4_project_flag_forms() {
        let args = |s: &str| split_windows_args(s);
        assert_eq!(
            project_from_args(&args(r"Unity.exe -projectpath C:\p")),
            cands(&[r"C:\p"])
        );
        assert_eq!(
            project_from_args(&args(r"Unity.exe -PROJECTPATH C:\p")),
            cands(&[r"C:\p"])
        );
        assert_eq!(
            project_from_args(&args("Unity.exe -projectPath")),
            ProjectArg::Unknown
        );
        assert_eq!(
            project_from_args(&args("Unity.exe -projectPath .")),
            ProjectArg::Unknown
        );
        assert_eq!(
            project_from_args(&args("Unity.exe -projectPath rel/p")),
            ProjectArg::Unknown
        );
        assert_eq!(project_from_args(&args("Unity.exe")), ProjectArg::Unknown);
    }

    #[test]
    fn u5_parse_ps() {
        let text = "\
  101 /opt/Unity/Editor/Unity -projectPath /home/u/My Project -useHub
  102 /Applications/Unity Hub.app/Contents/MacOS/Unity Hub --args -projectPath /x/y
  103 /opt/Unity/Editor/UnityShaderCompiler -projectPath /x/y
  104 /opt/Unity Hub/Editor/Unity -projectPath /x/日本語 の/p -batchmode
  105 /opt/Unity/Editor/Unity -projectpath /x/My -Project -useHub
  106 /opt/Unity/Editor/Unity -batchmode
  107 /opt/Unity/Editor/Unity -projectPath rel
  108 Unity -projectPath /abs
";
        let rows = parse_ps(text);
        let by = |pid: u32| {
            rows.iter()
                .find(|r| r.pid == pid)
                .map(|r| r.project.clone())
        };
        assert_eq!(
            by(101),
            Some(cands(&["/home/u/My Project", "/home/u/My Project -useHub"]))
        );
        assert_eq!(by(102), None);
        assert_eq!(by(103), None);
        assert_eq!(
            by(104),
            Some(cands(&["/x/日本語 の/p", "/x/日本語 の/p -batchmode"]))
        );
        assert_eq!(
            by(105),
            Some(cands(&[
                "/x/My",
                "/x/My -Project",
                "/x/My -Project -useHub"
            ]))
        );
        assert_eq!(by(106), Some(ProjectArg::Unknown));
        assert_eq!(by(107), Some(ProjectArg::Unknown));
        assert_eq!(by(108), Some(cands(&["/abs"])));
    }

    #[test]
    fn u6_other_programs_are_not_unity() {
        let text = "\
  1 claude -p run Unity.exe -projectPath /x/p
  2 grep -r Unity -projectPath /x/p
  3 /usr/bin/code --folder /x/p -projectPath /x/p
  4 /bin/bash -c /opt/Unity/Editor/Unity -projectPath /x/p
";
        assert!(parse_ps(text).is_empty());
    }

    #[test]
    fn u7_freshness_names() {
        for step in [
            "start",
            "fetch",
            "merge",
            "lfs-fetch",
            "lfs-checkout",
            "resolve",
            "identical-tree",
        ] {
            assert_eq!(freshness_for(step), Freshness::Fresh, "{step}");
        }
        for step in ["during:fetch", "after:merge", "gate:commit", "gate:push"] {
            assert_eq!(freshness_for(step), Freshness::Within(WATCH_TTL), "{step}");
        }
        for step in ["", "auto", "whatever", "after", "gate"] {
            assert_eq!(freshness_for(step), Freshness::Fresh, "{step}");
        }
    }

    struct Fake {
        answer: Mutex<Result<Vec<UnityProcess>, ListFailure>>,
    }

    impl Fake {
        fn new(answer: Result<Vec<UnityProcess>, ListFailure>) -> Arc<Self> {
            Arc::new(Self {
                answer: Mutex::new(answer),
            })
        }
        fn set(&self, answer: Result<Vec<UnityProcess>, ListFailure>) {
            *self.answer.lock().unwrap() = answer;
        }
    }

    impl ProcessLister for Fake {
        fn list_unity(&self) -> Result<Vec<UnityProcess>, ListFailure> {
            self.answer.lock().unwrap().clone()
        }
    }

    fn running(path: &str) -> Vec<UnityProcess> {
        vec![UnityProcess {
            pid: 1,
            project: cands(&[path]),
        }]
    }

    fn detector(fake: &Arc<Fake>) -> (Arc<UnityDetector>, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::default());
        (
            Arc::new(UnityDetector::new(fake.clone(), clock.clone())),
            clock,
        )
    }

    #[test]
    fn u8_idle_ticks_start_few_listings() {
        let dir = TempDir::new();
        let fake = Fake::new(Ok(vec![]));
        let (det, clock) = detector(&fake);
        let monitors: Vec<UnityMonitor> = (0..10)
            .map(|i| {
                let p = dir.path().join(format!("p{i}"));
                std::fs::create_dir_all(&p).unwrap();
                UnityMonitor::new(det.clone(), &p).unwrap()
            })
            .collect();
        for _ in 0..1200 {
            for m in &monitors {
                m.view(Freshness::Within(IDLE_TTL));
            }
            clock.advance(Duration::from_millis(500));
        }
        assert!(det.list_calls() <= 20, "{}", det.list_calls());
    }

    #[test]
    fn u9_fresh_lists_and_feeds_the_cache() {
        let fake = Fake::new(Ok(vec![]));
        let (det, _clock) = detector(&fake);
        det.processes(Freshness::Fresh).unwrap();
        det.processes(Freshness::Fresh).unwrap();
        assert_eq!(det.list_calls(), 2);
        det.processes(Freshness::Within(WATCH_TTL)).unwrap();
        assert_eq!(det.list_calls(), 2);
    }

    #[test]
    fn u10_failure_waits_and_drops_the_old_answer() {
        let dir = TempDir::new();
        let fake = Fake::new(Ok(running(&dir.path().to_string_lossy())));
        let (det, clock) = detector(&fake);
        let monitor = UnityMonitor::new(det.clone(), dir.path()).unwrap();
        assert_eq!(monitor.view(Freshness::Fresh), ProcessView::Running);
        fake.set(Err(ListFailure("boom".into())));
        clock.advance(Duration::from_secs(3));
        assert_eq!(
            monitor.view(Freshness::Within(WATCH_TTL)),
            ProcessView::Unavailable
        );
        let calls = det.list_calls();
        clock.advance(Duration::from_secs(59));
        assert_eq!(monitor.view(Freshness::Fresh), ProcessView::Unavailable);
        assert_eq!(det.list_calls(), calls);
        fake.set(Ok(vec![]));
        clock.advance(Duration::from_secs(2));
        assert_eq!(
            monitor.view(Freshness::Fresh),
            ProcessView::NotRunning {
                unattributed: false
            }
        );
    }

    #[test]
    fn u11_cached_running_expires() {
        let dir = TempDir::new();
        let fake = Fake::new(Ok(running(&dir.path().to_string_lossy())));
        let (det, clock) = detector(&fake);
        let monitor = UnityMonitor::new(det, dir.path()).unwrap();
        assert_eq!(monitor.view(Freshness::Fresh), ProcessView::Running);
        fake.set(Ok(vec![]));
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            monitor.view(Freshness::Within(IDLE_TTL)),
            ProcessView::Running
        );
        clock.advance(IDLE_TTL);
        assert_eq!(
            monitor.view(Freshness::Within(IDLE_TTL)),
            ProcessView::NotRunning {
                unattributed: false
            }
        );
    }

    #[test]
    fn views_distinguish_other_projects_and_unknown_unity() {
        let dir = TempDir::new();
        let mine = dir.path().join("proj");
        let other = dir.path().join("proj-2");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let fake = Fake::new(Ok(running(&other.to_string_lossy())));
        let (det, _clock) = detector(&fake);
        let monitor = UnityMonitor::new(det, &mine).unwrap();
        assert_eq!(
            monitor.view(Freshness::Fresh),
            ProcessView::NotRunning {
                unattributed: false
            }
        );
        fake.set(Ok(vec![UnityProcess {
            pid: 9,
            project: ProjectArg::Unknown,
        }]));
        assert_eq!(
            monitor.view(Freshness::Fresh),
            ProcessView::NotRunning { unattributed: true }
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_snapshot_sees_current_process_and_misses_absent_name() {
        let current = std::env::current_exe().unwrap();
        let name = current.file_name().unwrap().to_string_lossy();
        assert_eq!(has_process_named_windows(&name), Some(true));
        assert_eq!(
            has_process_named_windows("vcc-git-sync-definitely-absent-exe.exe"),
            Some(false)
        );
    }
}
