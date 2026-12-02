// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Start-at-login, opt-in (DESIGN §15.2 M3).
//!
//! Off by default. Turning it on writes one per-user entry that launches the
//! app with `--background`. Turning it off removes exactly that entry. There
//! is no system-wide entry and no admin rights. The entry is the source of
//! truth: `is_enabled` reads it back instead of keeping a flag.
//!
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `vcc-git-sync`.
//! - macOS: `~/Library/LaunchAgents/net.vcc-git-sync.app.plist`.
//! - Linux: `$XDG_CONFIG_HOME/autostart/vcc-git-sync.desktop`.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

pub const ENTRY_NAME: &str = "vcc-git-sync";
pub const BACKGROUND_FLAG: &str = "--background";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Windows,
    MacOs,
    Linux,
}

impl Flavor {
    pub fn current() -> Self {
        if cfg!(windows) {
            Flavor::Windows
        } else if cfg!(target_os = "macos") {
            Flavor::MacOs
        } else {
            Flavor::Linux
        }
    }
}

/// `home` and `config_home` are injected so tests never touch the real user profile.
#[derive(Debug, Clone)]
pub struct Autostart {
    pub flavor: Flavor,
    pub exe: PathBuf,
    pub home: PathBuf,
    pub config_home: PathBuf,
}

impl Autostart {
    pub fn for_current_user(exe: PathBuf) -> Result<Self> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| Error::message("ホームフォルダを特定できません"))?;
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(Self {
            flavor: Flavor::current(),
            exe,
            home,
            config_home,
        })
    }

    fn entry_path(&self) -> Option<PathBuf> {
        match self.flavor {
            Flavor::Windows => None,
            Flavor::MacOs => Some(
                self.home
                    .join("Library")
                    .join("LaunchAgents")
                    .join("net.vcc-git-sync.app.plist"),
            ),
            Flavor::Linux => Some(
                self.config_home
                    .join("autostart")
                    .join("vcc-git-sync.desktop"),
            ),
        }
    }

    fn check_exe(&self) -> Result<()> {
        let text = self.exe.to_string_lossy();
        if !self.exe.is_absolute() || text.contains(['"', '\n', '\r', '%', '<', '>', '&']) {
            return Err(Error::safety(
                "自動起動に使う実行ファイルのパスが絶対パスでないか、使えない文字を含みます",
            ));
        }
        Ok(())
    }

    pub fn is_enabled(&self) -> Result<bool> {
        match self.entry_path() {
            Some(path) => Ok(path.is_file()),
            None => windows_query(),
        }
    }

    pub fn enable(&self) -> Result<()> {
        self.check_exe()?;
        match self.entry_path() {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
                }
                fs::write(&path, self.render()).map_err(|err| Error::io(&path, err))
            }
            None => windows_set(&windows_command(&self.exe)),
        }
    }

    pub fn disable(&self) -> Result<()> {
        match self.entry_path() {
            Some(path) => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(Error::io(&path, err)),
            },
            None => windows_remove(),
        }
    }

    fn render(&self) -> String {
        let exe = self.exe.display();
        match self.flavor {
            Flavor::MacOs => format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>net.vcc-git-sync.app</string>\n  <key>ProgramArguments</key>\n  <array><string>{exe}</string><string>{BACKGROUND_FLAG}</string></array>\n  <key>RunAtLoad</key><true/>\n</dict>\n</plist>\n"
            ),
            _ => format!(
                "[Desktop Entry]\nType=Application\nName=vcc-git-sync\nExec=\"{exe}\" {BACKGROUND_FLAG}\nX-GNOME-Autostart-enabled=true\n"
            ),
        }
    }
}

/// The value written under the Run key. Quoted so a path with spaces works.
pub fn windows_command(exe: &Path) -> String {
    format!("\"{}\" {BACKGROUND_FLAG}", exe.display())
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn reg(args: &[&str]) -> Result<std::process::Output> {
    crate::process::command("reg")
        .args(args)
        .output()
        .map_err(|err| Error::message(format!("reg.exe: {err}")))
}

#[cfg(windows)]
fn windows_query() -> Result<bool> {
    Ok(reg(&["query", RUN_KEY, "/v", ENTRY_NAME])?.status.success())
}

#[cfg(windows)]
fn windows_set(command: &str) -> Result<()> {
    let out = reg(&[
        "add", RUN_KEY, "/v", ENTRY_NAME, "/t", "REG_SZ", "/d", command, "/f",
    ])?;
    if out.status.success() {
        Ok(())
    } else {
        Err(Error::message("自動起動の登録に失敗しました"))
    }
}

#[cfg(windows)]
fn windows_remove() -> Result<()> {
    if !windows_query()? {
        return Ok(());
    }
    let out = reg(&["delete", RUN_KEY, "/v", ENTRY_NAME, "/f"])?;
    if out.status.success() {
        Ok(())
    } else {
        Err(Error::message("自動起動の解除に失敗しました"))
    }
}

#[cfg(not(windows))]
fn windows_query() -> Result<bool> {
    Err(Error::message("Windows 以外ではレジストリを使いません"))
}

#[cfg(not(windows))]
fn windows_set(_command: &str) -> Result<()> {
    windows_query().map(|_| ())
}

#[cfg(not(windows))]
fn windows_remove() -> Result<()> {
    windows_query().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vcc-git-sync-autostart-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make(flavor: Flavor, dir: &Path) -> Autostart {
        let exe = if cfg!(windows) {
            r"C:\Apps\vcc git sync.exe"
        } else {
            "/opt/vcc git sync/vcc-git-sync-desktop"
        };
        Autostart {
            flavor,
            exe: PathBuf::from(exe),
            home: dir.to_path_buf(),
            config_home: dir.join(".config"),
        }
    }

    #[test]
    fn off_by_default_then_on_then_off_for_the_file_flavors() {
        for (flavor, tag) in [(Flavor::Linux, "linux"), (Flavor::MacOs, "mac")] {
            let dir = temp(tag);
            let auto = make(flavor, &dir);
            assert!(!auto.is_enabled().unwrap());
            auto.enable().unwrap();
            assert!(auto.is_enabled().unwrap());
            let body = fs::read_to_string(auto.entry_path().unwrap()).unwrap();
            assert!(body.contains("--background"), "{body}");
            assert!(body.contains("vcc git sync"), "{body}");
            auto.disable().unwrap();
            assert!(!auto.is_enabled().unwrap());
            auto.disable().unwrap();
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn relative_or_quoted_paths_are_refused() {
        let dir = temp("bad");
        let mut auto = make(Flavor::Linux, &dir);
        auto.exe = PathBuf::from("relative/app");
        assert!(auto.enable().is_err());
        auto.exe = PathBuf::from("/opt/a\"b");
        assert!(auto.enable().is_err());
        assert!(!dir.join(".config").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_value_is_quoted() {
        let text = windows_command(Path::new(r"C:\Program Files\vcc-git-sync\app.exe"));
        assert_eq!(
            text,
            "\"C:\\Program Files\\vcc-git-sync\\app.exe\" --background"
        );
    }
}
