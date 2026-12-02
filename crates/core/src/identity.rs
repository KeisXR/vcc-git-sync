// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Install id and host label shared by the CLI and the resident app.
//!
//! The id is kept per clone in `.git/vcc-git-sync-install-id`, outside the
//! tracked tree. A copied sandbox must not inherit it, so the file lives in
//! `.git` and is never synced.

use std::fs;
use std::path::Path;

use crate::error::{Error, Result};
use crate::git_ops::{new_install_id, LockIdentity};

pub fn remember_install_id(repo: &Path, given: Option<String>) -> Result<String> {
    let path = repo.join(".git").join("vcc-git-sync-install-id");
    if let Some(id) = given {
        if path.parent().is_some_and(|dir| dir.is_dir()) {
            fs::write(&path, format!("{id}\n")).map_err(|e| Error::io(&path, e))?;
        }
        return Ok(id);
    }
    if path.is_file() {
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let text = text.trim();
        if !text.is_empty() {
            return Ok(text.to_string());
        }
    }
    let id = new_install_id();
    if path.parent().is_some_and(|dir| dir.is_dir()) {
        fs::write(&path, format!("{id}\n")).map_err(|e| Error::io(&path, e))?;
    }
    Ok(id)
}

pub fn default_host() -> String {
    for name in ["VCC_GIT_SYNC_HOST", "COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    system_host_name()
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_else(|| "unknown-host".to_string())
}

/// The kernel's host name. macOS has no `/etc/hostname`, and an app started
/// from Finder, launchd, or a LaunchAgent has no `HOSTNAME` in its
/// environment (shells set it without exporting it), so without this every
/// Mac was `unknown-host` in commit messages and lock owners.
#[cfg(unix)]
fn system_host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is writable for its whole length; gethostname
    // writes at most that many bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    // POSIX leaves the name unterminated when it is truncated.
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    clean_host_name(&String::from_utf8_lossy(&buf[..end]))
}

#[cfg(not(unix))]
fn system_host_name() -> Option<String> {
    None
}

/// Keeps only the first label of the kernel's host name. The rest is the
/// network's name, not the PC's: `.local` on a LAN, or the tailnet under
/// Tailscale (`pc.example-tailnet.ts.net`), which would otherwise go into
/// every auto commit message and lock and be sent to the server. Refuses a
/// name the lock label would refuse ([`host_ok`]), so the caller falls back
/// instead of failing later in `Engine::open` or a lock write. A name set
/// on purpose through `VCC_GIT_SYNC_HOST` does not pass through here.
#[cfg(any(unix, test))]
fn clean_host_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let name = name.split('.').next().unwrap_or(name);
    crate::git_ops::host_ok(name).then(|| name.to_string())
}

pub fn identity_for(
    repo: &Path,
    install_id: Option<String>,
    host: Option<String>,
) -> Result<LockIdentity> {
    let owner = remember_install_id(repo, install_id)?;
    Ok(LockIdentity::new(owner, host.unwrap_or_else(default_host)))
}

#[cfg(test)]
mod tests {
    use super::clean_host_name;

    #[test]
    fn host_names_keep_the_first_label_and_bad_ones_are_refused() {
        let ok = |raw: &str| clean_host_name(raw);
        assert_eq!(ok("Studio-Mac.local").as_deref(), Some("Studio-Mac"));
        assert_eq!(ok("Studio-Mac.LOCAL").as_deref(), Some("Studio-Mac"));
        assert_eq!(ok(" desk-pc\n").as_deref(), Some("desk-pc"));
        // The tailnet or domain is the network's name, not the PC's.
        assert_eq!(
            ok("studio-mac.example-tailnet.ts.net").as_deref(),
            Some("studio-mac")
        );
        assert_eq!(ok("desk-pc.lan.example.test").as_deref(), Some("desk-pc"));
        assert_eq!(ok("ローカル.local").as_deref(), Some("ローカル"));
        for bad in [
            "",
            ".local",
            "Someone's MacBook Air",
            "a/b",
            "a\\b",
            "tab\there",
            "nul\0here",
        ] {
            assert_eq!(ok(bad), None, "{bad:?}");
        }
        assert_eq!(ok(&"h".repeat(128)).map(|n| n.len()), Some(128));
        assert_eq!(ok(&"h".repeat(129)), None);
        // A name that fits only once the suffix is dropped is kept.
        assert_eq!(
            ok(&format!("{}.local", "h".repeat(128))).map(|n| n.len()),
            Some(128)
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_kernel_host_name_when_present_is_one_the_lock_accepts() {
        // Machines may have any host name, so only check what comes back.
        if let Some(name) = super::system_host_name() {
            assert_eq!(clean_host_name(&name).as_deref(), Some(name.as_str()));
        }
    }
}
