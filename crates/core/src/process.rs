// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Child process construction shared by Git, credentials, reg, and vrc-get.
//! The desktop opts in once, before starting workers. CLI defaults and all
//! stdin/stdout/stderr settings remain those of `std::process::Command`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
static HIDE_CONSOLES: AtomicBool = AtomicBool::new(false);

/// Called only by the resident GUI, before constructing any child process.
pub fn hide_child_consoles() {
    #[cfg(windows)]
    HIDE_CONSOLES.store(true, Ordering::Relaxed);
}

/// Folders where `git-lfs` and `vrc-get` are usually installed but that a
/// macOS GUI process does not see. Apps started from Finder or a LaunchAgent
/// get `PATH=/usr/bin:/bin:/usr/sbin:/sbin`, without Homebrew. Empty on
/// every other platform (DESIGN §22 追記（2026-12-01）).
pub fn standard_tool_dirs() -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        dirs.push(PathBuf::from(home).join(".cargo").join("bin"));
    }
    dirs
}

/// `current` with each of `extra` appended, in order, when `exists` says the
/// folder is there and `current` does not list it yet. The existing entries
/// keep their order, so system tools still win. `None` when nothing changes,
/// or when `current` is unset or empty (replacing it would drop the system's
/// default search path).
pub fn path_with_dirs(
    current: Option<&OsStr>,
    extra: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Option<OsString> {
    let current = current.filter(|value| !value.is_empty())?;
    let mut entries: Vec<PathBuf> = std::env::split_paths(current).collect();
    let mut changed = false;
    for dir in extra {
        if dir.as_os_str().is_empty() || entries.iter().any(|entry| entry == dir) || !exists(dir) {
            continue;
        }
        entries.push(dir.clone());
        changed = true;
    }
    if !changed {
        return None;
    }
    std::env::join_paths(entries).ok()
}

/// Called only by the resident GUI, first thing in `main`, while the process
/// has one thread (`set_var` is not safe once others read the environment).
/// Appends [`standard_tool_dirs`] that exist to `PATH`, so Git's LFS filter,
/// the LFS hooks, and `vrc-get` are found. Children inherit it. It does not
/// run a login shell. Returns the new `PATH` when it changed. Does nothing
/// outside macOS. The CLI does not call it: it keeps the terminal's `PATH`.
pub fn add_standard_tool_dirs() -> Option<OsString> {
    let dirs = standard_tool_dirs();
    if dirs.is_empty() {
        return None;
    }
    let path = path_with_dirs(std::env::var_os("PATH").as_deref(), &dirs, Path::is_dir)?;
    std::env::set_var("PATH", &path);
    Some(path)
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let cmd = Command::new(program);
    #[cfg(windows)]
    let cmd = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = cmd;
        if HIDE_CONSOLES.load(Ordering::Relaxed) {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    };
    cmd
}

/// Run `cmd` to completion, polling `stop` every `poll`.
///
/// Returns `Ok(None)` when `stop` fired: the child is killed and reaped. The
/// reader threads are not joined in that case, because a grandchild that still
/// holds the pipe would block the join forever.
pub fn output_with_stop(
    cmd: &mut Command,
    poll: Duration,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Output>> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn()?;
    wait_with_stop(child, poll, stop)
}

/// [`output_with_stop`] for a child that is already running with piped
/// stdout and stderr.
pub fn wait_with_stop(
    mut child: Child,
    poll: Duration,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Output>> {
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = reader(child.stdout.take().map(|p| Box::new(p) as _));
    let err = reader(child.stderr.take().map(|p| Box::new(p) as _));
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(Output {
                status,
                stdout: out.join().unwrap_or_default(),
                stderr: err.join().unwrap_or_default(),
            }));
        }
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(poll);
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    /// Prints `hi` on stdout and `err` on stderr.
    fn chatty() -> Command {
        #[cfg(unix)]
        {
            let mut cmd = command("sh");
            cmd.args(["-c", "echo hi; echo err >&2"]);
            cmd
        }
        #[cfg(windows)]
        {
            let mut cmd = command("cmd");
            cmd.args(["/c", "echo hi& echo err 1>&2"]);
            cmd
        }
    }

    /// Runs for about 30 seconds unless killed.
    fn sleeper() -> Command {
        #[cfg(unix)]
        {
            let mut cmd = command("sh");
            cmd.args(["-c", "exec sleep 30"]);
            cmd
        }
        #[cfg(windows)]
        {
            let mut cmd = command("ping");
            cmd.args(["-n", "30", "127.0.0.1"]);
            cmd
        }
    }

    /// Writes 300000 bytes to stdout.
    fn big() -> Command {
        #[cfg(unix)]
        {
            let mut cmd = command("sh");
            cmd.args(["-c", "head -c 300000 /dev/zero"]);
            cmd
        }
        #[cfg(windows)]
        {
            let mut cmd = command("powershell");
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::Out.Write('x' * 300000)",
            ]);
            cmd
        }
    }

    #[test]
    fn u15_completes_normally() {
        let out = output_with_stop(&mut chatty(), Duration::from_millis(5), &mut || false)
            .unwrap()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "err");
    }

    #[test]
    fn u15_stop_kills_the_child() {
        let started = std::time::Instant::now();
        let mut calls = 0;
        let out = output_with_stop(&mut sleeper(), Duration::from_millis(5), &mut || {
            calls += 1;
            calls > 3
        })
        .unwrap();
        assert!(out.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn u15_large_output_does_not_block() {
        let out = output_with_stop(&mut big(), Duration::from_millis(5), &mut || false)
            .unwrap()
            .unwrap();
        assert_eq!(out.stdout.len(), 300_000);
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    fn join(parts: &[&str]) -> OsString {
        std::env::join_paths(parts).unwrap()
    }

    fn split(value: &OsStr) -> Vec<PathBuf> {
        std::env::split_paths(value).collect()
    }

    #[cfg(unix)]
    const BASE: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    #[cfg(windows)]
    const BASE: [&str; 4] = [
        r"C:\Windows\system32",
        r"C:\Windows",
        r"C:\Program Files\Git\cmd",
        r"C:\Tools",
    ];

    #[cfg(unix)]
    const EXTRA: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/home/u/.cargo/bin"];
    #[cfg(windows)]
    const EXTRA: [&str; 3] = [
        r"C:\Homebrew\bin",
        r"C:\Local\bin",
        r"C:\Users\u\.cargo\bin",
    ];

    fn extra() -> Vec<PathBuf> {
        EXTRA.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn appends_existing_dirs_after_the_original_order() {
        let out = path_with_dirs(Some(&join(&BASE)), &extra(), |_| true).unwrap();
        let mut want: Vec<PathBuf> = BASE.iter().map(PathBuf::from).collect();
        want.extend(extra());
        assert_eq!(split(&out), want);
    }

    #[test]
    fn skips_dirs_that_do_not_exist() {
        let out = path_with_dirs(Some(&join(&BASE)), &extra(), |dir| {
            dir == Path::new(EXTRA[1])
        })
        .unwrap();
        let mut want: Vec<PathBuf> = BASE.iter().map(PathBuf::from).collect();
        want.push(PathBuf::from(EXTRA[1]));
        assert_eq!(split(&out), want);
        assert_eq!(
            path_with_dirs(Some(&join(&BASE)), &extra(), |_| false),
            None
        );
    }

    #[test]
    fn does_not_duplicate_or_reorder_listed_dirs() {
        // The shell put Homebrew first. It stays first, and is not added again.
        let current = join(&[EXTRA[0], BASE[0], BASE[1]]);
        let out = path_with_dirs(Some(&current), &extra(), |_| true).unwrap();
        assert_eq!(
            split(&out),
            [EXTRA[0], BASE[0], BASE[1], EXTRA[1], EXTRA[2]]
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
        // A trailing separator is the same folder.
        #[cfg(unix)]
        let all = join(&[
            "/usr/bin",
            "/opt/homebrew/bin/",
            "/usr/local/bin",
            "/home/u/.cargo/bin",
        ]);
        #[cfg(windows)]
        let all = join(&[BASE[0], r"C:\Homebrew\bin\", EXTRA[1], EXTRA[2]]);
        assert_eq!(path_with_dirs(Some(&all), &extra(), |_| true), None);
        // The same folder twice in `extra` is added once.
        let twice = vec![PathBuf::from(EXTRA[0]), PathBuf::from(EXTRA[0])];
        let out = path_with_dirs(Some(&join(&BASE)), &twice, |_| true).unwrap();
        assert_eq!(split(&out).len(), BASE.len() + 1);
    }

    #[test]
    fn leaves_an_unset_or_empty_path_alone() {
        assert_eq!(path_with_dirs(None, &extra(), |_| true), None);
        assert_eq!(
            path_with_dirs(Some(OsStr::new("")), &extra(), |_| true),
            None
        );
    }

    #[test]
    fn standard_dirs_are_macos_only() {
        let dirs = standard_tool_dirs();
        if cfg!(target_os = "macos") {
            assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
            assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
        } else {
            assert!(dirs.is_empty());
            // Nothing to add, so PATH is not touched.
            let before = std::env::var_os("PATH");
            assert_eq!(add_standard_tool_dirs(), None);
            assert_eq!(std::env::var_os("PATH"), before);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn cli_defaults_do_not_opt_into_gui_flags() {
        // Desktop opt-in is tested in its own integration-test process.
        assert!(!super::HIDE_CONSOLES.load(super::Ordering::Relaxed));
    }
}
