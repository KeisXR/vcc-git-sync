// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Token registration through the OS credential store (DESIGN §3.1).
//!
//! The app never writes the token to its own files. It hands the token to
//! `git credential approve` on stdin, and git passes it to the configured
//! helper (Git Credential Manager on Windows, `osxkeychain` on macOS,
//! libsecret or similar on Linux). The token is not in a command line, a URL,
//! a log, or an error message. A helper that stores plain text
//! (`credential.helper = store`) is refused, and so is a machine with no
//! helper at all, because registering would then save nothing.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use zeroize::Zeroize;

use crate::error::{Error, Result};
use crate::forgejo::Secret;
use crate::redact::{redact_with_secrets, remote_has_userinfo};

/// `config_file` replaces the global git config for the child process only.
/// Tests use it to point at a fake helper. The app leaves it unset.
#[derive(Debug, Clone, Default)]
pub struct CredentialStore {
    pub config_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    protocol: String,
    host: String,
}

fn parse_target(url: &str) -> Result<Target> {
    if remote_has_userinfo(url) || url.contains(['\n', '\r', '\0', ' ']) {
        return Err(Error::safety("サーバーの URL に認証情報や空白は使えません"));
    }
    let (protocol, rest) = url.split_once("://").ok_or_else(|| {
        Error::message("サーバーの URL の先頭に http:// か https:// を付けてください")
    })?;
    if protocol != "https" && protocol != "http" {
        return Err(Error::message(
            "サーバーの URL は https:// か http:// で始めてください",
        ));
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.starts_with(['-', ':']) {
        return Err(Error::message("サーバーの URL にホスト名がありません"));
    }
    Ok(Target {
        protocol: protocol.to_string(),
        host: host.to_string(),
    })
}

fn check_username(username: &str) -> Result<()> {
    if username.is_empty() || username.contains(['\n', '\r', '\0', ':', '/']) {
        return Err(Error::message("ユーザー名が空か、使えない文字を含みます"));
    }
    Ok(())
}

/// How long a `git credential` call may take. The helpers answer at once
/// without prompts (`GCM_INTERACTIVE=never`); one that waits for something
/// is stopped instead of holding the caller forever.
const CREDENTIAL_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

fn wait_credential(child: std::process::Child) -> Result<std::process::Output> {
    let deadline = std::time::Instant::now() + CREDENTIAL_TIME_LIMIT;
    crate::process::wait_with_stop(child, std::time::Duration::from_millis(50), &mut || {
        std::time::Instant::now() >= deadline
    })
    .map_err(|err| Error::message(format!("git credential: {err}")))?
    .ok_or_else(|| {
        Error::message(format!(
            "git credential が {} 秒たっても終わらないので止めました。資格情報ストアを確かめてください",
            CREDENTIAL_TIME_LIMIT.as_secs()
        ))
    })
}

impl CredentialStore {
    fn git(&self) -> Command {
        let mut cmd = crate::process::command("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            // Git Credential Manager must not open a sign-in window for a status check.
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "");
        if let Some(file) = &self.config_file {
            cmd.env("GIT_CONFIG_GLOBAL", file)
                .env("GIT_CONFIG_NOSYSTEM", "1");
        }
        cmd
    }

    fn helpers(&self) -> Vec<String> {
        let output = self
            .git()
            .args(["config", "--get-all", "credential.helper"])
            .output();
        match output {
            Ok(output) => String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// `Ok` when the helper list can keep a token across restarts.
    pub fn check_helper(&self) -> Result<()> {
        let helpers = self.helpers();
        if helpers.is_empty() {
            return Err(Error::message(
                "Git の認証情報ヘルパーが設定されていません。Windows は Git Credential Manager、macOS は osxkeychain を設定してください。トークンは保存しませんでした。",
            ));
        }
        if helpers
            .iter()
            .any(|helper| helper.split_whitespace().next() == Some("store"))
        {
            return Err(Error::safety(
                "credential.helper が store（平文ファイル）です。トークンは保存しませんでした。OS の資格情報ストアに切り替えてください。",
            ));
        }
        Ok(())
    }

    fn run(&self, verb: &str, input: &str, secret: &str) -> Result<(bool, String)> {
        let mut child = self
            .git()
            .args(["credential", verb])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| Error::message(format!("git を起動できません: {err}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let output = wait_credential(child)?;
        let stderr = redact_with_secrets(&String::from_utf8_lossy(&output.stderr), &[secret]);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        Ok((
            output.status.success(),
            if stdout.is_empty() { stderr } else { stdout },
        ))
    }

    pub fn register(&self, server_url: &str, username: &str, token: &str) -> Result<()> {
        let target = parse_target(server_url)?;
        check_username(username)?;
        if token.len() < 8
            || token.contains(['\n', '\r', '\0'])
            || token.chars().any(char::is_whitespace)
        {
            return Err(Error::safety(
                "トークンが短いか、空白や改行を含んでいます。保存しませんでした",
            ));
        }
        self.check_helper()?;
        let input = format!(
            "protocol={}\nhost={}\nusername={username}\npassword={token}\n\n",
            target.protocol, target.host
        );
        let (ok, text) = self.run("approve", &input, token)?;
        if !ok {
            return Err(Error::message(format!(
                "トークンを資格情報ストアに渡せませんでした: {}",
                text.trim()
            )));
        }
        Ok(())
    }

    /// True when the helper returns a password for this server and user.
    /// The password itself is dropped here and never returned.
    pub fn is_registered(&self, server_url: &str, username: &str) -> Result<bool> {
        let target = parse_target(server_url)?;
        check_username(username)?;
        let input = format!(
            "protocol={}\nhost={}\nusername={username}\n\n",
            target.protocol, target.host
        );
        let (ok, text) = self.run("fill", &input, "")?;
        Ok(ok
            && text
                .lines()
                .any(|line| line.starts_with("password=") && line.len() > 9))
    }

    /// True when the helper has any credential for this server, such as a
    /// browser sign-in kept by Git Credential Manager (which answers only
    /// when no user name is asked for). The password is dropped here.
    pub fn is_signed_in(&self, server_url: &str) -> Result<bool> {
        let target = parse_target(server_url)?;
        let input = format!("protocol={}\nhost={}\n\n", target.protocol, target.host);
        let (ok, text) = self.run("fill", &input, "")?;
        Ok(ok
            && text
                .lines()
                .any(|line| line.starts_with("password=") && line.len() > 9))
    }

    /// The credential Git would send to this server, for the Forgejo API
    /// (DESIGN §3.1). The user name is tried first, then no user name (a
    /// browser sign-in kept by Git Credential Manager answers only then).
    /// No sign-in window opens. `None` when the store has nothing.
    pub fn fill(&self, server_url: &str, username: Option<&str>) -> Result<Option<Secret>> {
        let target = parse_target(server_url)?;
        let mut queries = Vec::new();
        if let Some(name) = username.map(str::trim).filter(|name| !name.is_empty()) {
            check_username(name)?;
            queries.push(format!(
                "protocol={}\nhost={}\nusername={name}\n\n",
                target.protocol, target.host
            ));
        }
        queries.push(format!(
            "protocol={}\nhost={}\n\n",
            target.protocol, target.host
        ));
        for query in queries {
            if let Some(secret) = self.fill_once(&query)? {
                return Ok(Some(secret));
            }
        }
        Ok(None)
    }

    /// The token registered for exactly this server and user, without
    /// falling back to a browser sign-in (which [`Self::fill`] would).
    /// `None` when the store has none for this user.
    pub fn registered_token(&self, server_url: &str, username: &str) -> Result<Option<Secret>> {
        let target = parse_target(server_url)?;
        check_username(username)?;
        let input = format!(
            "protocol={}
host={}
username={username}

",
            target.protocol, target.host
        );
        Ok(self
            .fill_once(&input)?
            .filter(|secret| secret.username().is_empty() || secret.username() == username))
    }

    fn fill_once(&self, input: &str) -> Result<Option<Secret>> {
        let mut child = self
            .git()
            .args(["credential", "fill"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| Error::message(format!("git を起動できません: {err}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let output = wait_credential(child)?;
        let mut stdout = output.stdout;
        let mut username = String::new();
        let mut password = String::new();
        if output.status.success() {
            for line in String::from_utf8_lossy(&stdout).lines() {
                if let Some(value) = line.strip_prefix("username=") {
                    username = value.to_string();
                } else if let Some(value) = line.strip_prefix("password=") {
                    password = value.to_string();
                }
            }
        }
        stdout.zeroize();
        if password.is_empty() {
            return Ok(None);
        }
        Ok(Some(Secret::new(username, password)))
    }

    pub fn forget(&self, server_url: &str, username: &str) -> Result<()> {
        let target = parse_target(server_url)?;
        check_username(username)?;
        let input = format!(
            "protocol={}\nhost={}\nusername={username}\n\n",
            target.protocol, target.host
        );
        let (ok, text) = self.run("reject", &input, "")?;
        if ok {
            Ok(())
        } else {
            Err(Error::message(format!(
                "トークンの削除に失敗: {}",
                text.trim()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_with_userinfo_or_odd_schemes_are_refused() {
        assert!(parse_target("https://user:tok@host/").is_err());
        assert!(parse_target("ftp://host/").is_err());
        assert!(parse_target("host").is_err());
        assert!(parse_target("https://").is_err());
        let ok = parse_target("https://forgejo.example.ts.net/alice").unwrap();
        assert_eq!(ok.host, "forgejo.example.ts.net");
    }

    fn store_with_helper(name: &str, helper: &str) -> (CredentialStore, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("vcc-git-sync-cred-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("gitconfig");
        std::fs::write(&config, format!("[credential]\n\thelper = {helper}\n")).unwrap();
        (
            CredentialStore {
                config_file: Some(config),
            },
            dir,
        )
    }

    #[test]
    fn a_browser_sign_in_counts_as_signed_in_but_not_as_a_registered_token() {
        // Like Git Credential Manager after a browser sign-in: it answers
        // only when git does not ask for a particular user name.
        let helper = r#""!f() { input=$(cat); case \"$1:$input\" in get:*username=*) ;; get:*) printf 'username=OAUTH_USER\\npassword=signed-in\\n' ;; esac; }; f""#;
        let (store, dir) = store_with_helper("signed-in", helper);
        let url = "https://forgejo.example.test/";
        assert!(!store.is_registered(url, "alice").unwrap());
        assert!(store.is_signed_in(url).unwrap());
        let _ = std::fs::remove_dir_all(&dir);

        let (empty, dir) = store_with_helper("none", r#""!f() { cat >/dev/null; }; f""#);
        assert!(!empty.is_signed_in(url).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
