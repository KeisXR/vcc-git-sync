// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Forgejo API for onboarding (DESIGN §3.1, §10A.2, §10A.4).
//!
//! Only four calls are used: who am I, my repositories, one repository, and
//! creating a private repository. `.vcc-git-sync/project.json` is read from the
//! default branch through the raw endpoint.
//!
//! Scopes (checked on a stock Forgejo 15.0.11 in Docker): `write:repository`
//! is enough to search, look up, and read files, and to clone and push.
//! `GET /user` needs `read:user`, and creating a repository under the user
//! (`POST /user/repos`) needs `write:user`. Without `read:user` the user name
//! from the credential store stands in for `GET /user`. A browser sign-in
//! (OAuth through Git Credential Manager) is not limited this way.
//!
//! The secret comes from the OS credential store through `git credential
//! fill` (the same entry Git uses, including a browser sign-in kept by Git
//! Credential Manager). It is sent as HTTP Basic, like Git does, so a
//! personal token and an OAuth token both work. It is never put in a URL, a
//! command line, a log, or an error, and it is wiped from memory on drop.
//! Redirects are not followed, so the header never leaves the server. A
//! plain `http://` server gets the header only when
//! [`crate::transport::token_transport`] allows it (a LAN or VPN address or
//! name, or a server the user allowed by its URL).

use std::io::Read;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::credentials::CredentialStore;
use crate::error::{Error, Result};
use crate::redact::{redact_with_secrets, remote_has_userinfo};
use crate::transport::{root_url_key, site_key, token_transport, Transport};

/// Path of the project marker inside a repository (DESIGN §3.3).
pub const PROJECT_FILE: &str = ".vcc-git-sync/project.json";

const MAX_NAME: usize = 100;
const PAGE: usize = 50;
const MAX_PAGES: usize = 40;

/// A repository as the screens need it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerRepo {
    pub id: i64,
    pub owner: String,
    pub name: String,
    pub clone_url: String,
    pub default_branch: String,
    pub empty: bool,
    pub private: bool,
    pub updated_at: String,
    /// Kilobytes, as Forgejo reports it. 0 when unknown.
    pub size_kb: u64,
}

/// Result of a create call. `Exists` means nothing was created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created(ServerRepo),
    Exists,
}

/// Result of [`ServerApi::protect_main`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// The rule was created now.
    Applied,
    /// A rule for `main` was already there.
    AlreadyProtected,
}

/// Whether the server's configured `ROOT_URL` (`FORGEJO_ROOT_URL`) matches
/// the URL this PC connects to. When it differs, Git LFS uploads fail because
/// Forgejo builds LFS upload URLs from `ROOT_URL`, not the request Host.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RootUrlStatus {
    /// Scheme, host (case-insensitive), normalized port, and path prefix match.
    Ok,
    /// Differs from the URL this PC uses.
    Mismatch,
    /// Could not be read from the server.
    #[default]
    Unknown,
}

/// Result of comparing the server's `ROOT_URL` with the client URL.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RootUrlCheck {
    pub status: RootUrlStatus,
    pub server_root_url: Option<String>,
    pub client_url: Option<String>,
}

impl RootUrlCheck {
    pub fn unknown() -> Self {
        Self::default()
    }

    pub fn mismatch_message(&self) -> Option<String> {
        if self.status != RootUrlStatus::Mismatch {
            return None;
        }
        let server = self.server_root_url.as_deref()?;
        let client = self.client_url.as_deref()?;
        Some(root_url_mismatch_message(server, client))
    }
}

/// Note shown when the server's `ROOT_URL` could not be read by any method.
pub const ROOT_URL_UNKNOWN_NOTE: &str =
    "サーバーのアドレスの設定（FORGEJO_ROOT_URL）は確かめられませんでした。";

/// Plain-words guidance when the server's `ROOT_URL` differs from the URL
/// this PC connects to.
pub fn root_url_mismatch_message(server_root_url: &str, client_url: &str) -> String {
    format!(
        "サーバーの設定では、このサーバーのアドレスは {server_root_url} ですが、この PC は {client_url} でつないでいます。このままでは、大きなファイル（画像や音声など）の送信が失敗します。サーバーの server/.env の FORGEJO_ROOT_URL を {client_url} にして、docker compose up -d し直してください。VPN を使っているなら、VPN の中のアドレス1つを、すべての PC で使うのが確実です。"
    )
}

/// What onboarding needs from the server. Tests use a fake on bare repos.
pub trait ServerApi: Send + Sync {
    /// The account the secret belongs to. Repositories are created under it.
    fn login(&self) -> Result<String>;
    /// Repositories owned by [`Self::login`].
    fn list_repos(&self) -> Result<Vec<ServerRepo>>;
    /// `None` when there is no repository by that name (case-insensitive).
    fn get_repo(&self, owner: &str, name: &str) -> Result<Option<ServerRepo>>;
    /// Bytes of `.vcc-git-sync/project.json` on the default branch, if present.
    fn project_file(&self, repo: &ServerRepo) -> Result<Option<Vec<u8>>>;
    /// Create a private, empty repository with `main` as its default branch.
    fn create_repo(&self, name: &str) -> Result<CreateOutcome>;
    /// Protect `main` against force pushes and deletion (DESIGN §6.6). Lock
    /// refs and conflict branches are not covered. A rule that already
    /// exists counts as success. Works on an empty repository, before the
    /// first push.
    fn protect_main(&self, repo: &ServerRepo) -> Result<Protection>;
    /// Whether `main` has such a rule, read without writing.
    fn main_protected(&self, repo: &ServerRepo) -> Result<bool>;
    /// True when [`Self::login`] already showed that creating will be refused
    /// (no `read:user`, so certainly no `write:user`). The plan stops early.
    fn cannot_create(&self) -> bool {
        false
    }
    /// Compare the server's configured `ROOT_URL` with the URL this PC uses.
    /// Defaults to `Unknown` for non-HTTP implementations (such as [`LocalServer`]).
    fn root_url_check(&self) -> RootUrlCheck {
        RootUrlCheck::unknown()
    }
}

/// A credential that wipes itself on drop and never prints.
pub struct Secret {
    username: String,
    password: String,
}

impl Secret {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }

    /// The user name the store returned. Not secret.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The password or token, for building a connection string on this PC.
    pub(crate) fn password(&self) -> &str {
        &self.password
    }

    /// The header value. The caller wipes it; the joined and encoded
    /// intermediates are wiped here (Base64 is the token in another form).
    fn basic(&self) -> String {
        let mut joined = format!("{}:{}", self.username, self.password);
        let mut encoded = base64(joined.as_bytes());
        joined.zeroize();
        let mut header = String::with_capacity(6 + encoded.len());
        header.push_str("Basic ");
        header.push_str(&encoded);
        encoded.zeroize();
        header
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.username.zeroize();
        self.password.zeroize();
    }
}

#[cfg(not(any(feature = "rustls", feature = "native-tls")))]
compile_error!(
    "vcc-git-sync requires a TLS backend feature: enable `rustls` (default) or `native-tls`."
);

/// Build the HTTP client for Forgejo API calls.
///
/// TLS backend selection:
/// - `native-tls` enabled (including when both `rustls` and `native-tls` are
///   enabled via Cargo feature unification or `--all-features`): explicitly
///   attaches `ureq::native_tls::TlsConnector::new()` via `.tls_connector(...)`
///   because `ureq` 2.12 never activates `native-tls` automatically in
///   `AgentBuilder::new()`.
/// - `rustls` only (default): uses `ureq`'s built-in `rustls` + `webpki-roots`
///   connector (no OpenSSL dependency).
/// - Neither enabled: rejected at compile time.
fn build_agent() -> Result<ureq::Agent> {
    let builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(60))
        .timeout_write(Duration::from_secs(60))
        .redirects(0);

    #[cfg(feature = "native-tls")]
    let builder = {
        let connector = ureq::native_tls::TlsConnector::new()
            .map_err(|err| Error::message(format!("TLS の初期化に失敗しました: {err}")))?;
        builder.tls_connector(std::sync::Arc::new(connector))
    };

    Ok(builder.build())
}

/// Forgejo over HTTPS (or plain http on the LAN) with a secret from the
/// credential store.
pub struct ForgejoClient {
    base: String,
    transport: Transport,
    secret: Secret,
    agent: ureq::Agent,
    limited: std::sync::atomic::AtomicBool,
    observed_root_url: std::sync::Mutex<Option<Option<String>>>,
}

impl std::fmt::Debug for ForgejoClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgejoClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl ForgejoClient {
    /// `server_url` is the site root, such as `https://forgejo.example.ts.net/`.
    /// A plain http URL is accepted only on the LAN or a VPN (see
    /// [`crate::transport`]).
    pub fn new(server_url: &str, secret: Secret) -> Result<Self> {
        Self::new_allowing(server_url, secret, &[])
    }

    /// [`Self::new`] where `plain_http` lists server URLs the user allowed
    /// for plain http outside the LAN rule.
    pub fn new_allowing(server_url: &str, secret: Secret, plain_http: &[String]) -> Result<Self> {
        let base = server_base(server_url)?;
        let transport = token_transport(&base, plain_http)?;
        let agent = build_agent()?;
        Ok(Self {
            base,
            transport,
            secret,
            agent,
            limited: std::sync::atomic::AtomicBool::new(false),
            observed_root_url: std::sync::Mutex::new(None),
        })
    }

    /// Read the secret Git would use for this server. A browser sign-in kept
    /// by Git Credential Manager answers only without a user name, so that is
    /// tried second. No sign-in window is opened.
    pub fn from_credentials(
        store: &CredentialStore,
        server_url: &str,
        username: Option<&str>,
        plain_http: &[String],
    ) -> Result<Self> {
        // Refuse before anything is read from the store.
        token_transport(&server_base(server_url)?, plain_http)?;
        let secret = store.fill(server_url, username)?.ok_or_else(|| {
            Error::message(
                "サーバーの認証情報がありません。設定の「アクセストークン」で登録するか、ブラウザでサインインしてください。",
            )
        })?;
        Self::new_allowing(server_url, secret, plain_http)
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Whether the token travels encrypted.
    pub fn transport(&self) -> Transport {
        self.transport
    }

    fn url(&self, path: &str) -> String {
        format!("{}api/v1/{}", self.base, path.trim_start_matches('/'))
    }

    fn send(&self, request: ureq::Request, body: Option<serde_json::Value>) -> Result<Reply> {
        let mut auth = self.secret.basic();
        let request = request
            .set("Authorization", &auth)
            .set("Accept", "application/json");
        let result = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        auth.zeroize();
        match result {
            Ok(response) => Ok(Reply {
                status: response.status(),
                location: response.header("location").map(str::to_string),
                body: read_body(response)?,
            }),
            Err(ureq::Error::Status(status, response)) => Ok(Reply {
                status,
                location: response.header("location").map(str::to_string),
                body: read_body(response).unwrap_or_default(),
            }),
            Err(ureq::Error::Transport(transport)) => Err(Error::Offline(format!(
                "サーバーに接続できません: {}",
                self.clean(&transport.to_string())
            ))),
        }
    }

    fn send_anonymous(&self, request: ureq::Request) -> Result<Reply> {
        let request = request.set("Accept", "application/json");
        match request.call() {
            Ok(response) => Ok(Reply {
                status: response.status(),
                location: response.header("location").map(str::to_string),
                body: read_body(response)?,
            }),
            Err(ureq::Error::Status(status, response)) => Ok(Reply {
                status,
                location: response.header("location").map(str::to_string),
                body: read_body(response).unwrap_or_default(),
            }),
            Err(ureq::Error::Transport(transport)) => Err(Error::Offline(format!(
                "サーバーに接続できません: {}",
                self.clean(&transport.to_string())
            ))),
        }
    }

    fn remember_root_url(&self, root_url: Option<String>) {
        if let Ok(mut slot) = self.observed_root_url.lock() {
            *slot = Some(root_url);
        }
    }

    /// Fallback for reading `ROOT_URL` when `GET /api/v1/user` did not carry
    /// `html_url` or an error `url`. Sent without `Authorization` and without
    /// following redirects, only to `self.base`.
    fn root_url_from_openid(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct OpenIdConfig {
            #[serde(default)]
            issuer: String,
        }
        let url = format!("{}.well-known/openid-configuration", self.base);
        let reply = self.send_anonymous(self.agent.get(&url)).ok()?;
        if reply.status != 200 {
            return None;
        }
        let config: OpenIdConfig = serde_json::from_slice(&reply.body).ok()?;
        server_base(&config.issuer).ok()
    }

    fn evaluate_root_url(&self, server_root_url: Option<String>) -> RootUrlCheck {
        let Some(server_root_url) = server_root_url else {
            return RootUrlCheck {
                status: RootUrlStatus::Unknown,
                server_root_url: None,
                client_url: Some(self.base.clone()),
            };
        };
        let server_root_url = self.clean(&server_root_url);
        let (Some(client_key), Some(server_key)) =
            (root_url_key(&self.base), root_url_key(&server_root_url))
        else {
            return RootUrlCheck {
                status: RootUrlStatus::Unknown,
                server_root_url: None,
                client_url: Some(self.base.clone()),
            };
        };
        let status = if client_key == server_key {
            RootUrlStatus::Ok
        } else {
            RootUrlStatus::Mismatch
        };
        RootUrlCheck {
            status,
            server_root_url: Some(server_root_url),
            client_url: Some(self.base.clone()),
        }
    }

    fn clean(&self, text: &str) -> String {
        redact_with_secrets(text, &[self.secret.password.as_str()])
    }

    fn failure(&self, what: &str, reply: &Reply) -> Error {
        match reply.status {
            401 => Error::message(format!(
                "{what}: サーバーにサインインできませんでした（401）。トークンを登録し直すか、同期を一度実行してサインインを更新してください。"
            )),
            403 if String::from_utf8_lossy(&reply.body).contains("write:user") => {
                Error::message(format!(
                    "{what}: トークンの権限が足りません（403）。リポジトリの作成には「repository: 読み書き（write:repository）」に加えて「user: 読み書き（write:user）」が要ります。権限を足したトークンを登録し直してください。"
                ))
            }
            403 => Error::message(format!(
                "{what}: 権限がありません（403）。トークンに write:repository があるか確認してください。"
            )),
            status if (300..400).contains(&status) => Error::message(format!(
                "{what}: サーバーが転送を返しました（{status}）。サーバーの URL を確認してください。"
            )),
            status => {
                let text = String::from_utf8_lossy(&reply.body);
                let text: String = self.clean(&text).chars().take(200).collect();
                Error::message(format!("{what}: サーバーが {status} を返しました: {text}"))
            }
        }
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, what: &str, path: &str) -> Result<Option<T>> {
        let reply = self.send(self.agent.get(&self.url(path)), None)?;
        if reply.status == 404 {
            return Ok(None);
        }
        if reply.status != 200 {
            return Err(self.failure(what, &reply));
        }
        Ok(Some(serde_json::from_slice(&reply.body).map_err(
            |err| Error::message(format!("{what}: 応答を読めません: {err}")),
        )?))
    }
    /// Forgejo answers `GET /api/v1/repos/{owner}/{repo}` with a 301 redirect
    /// to the new repository path when `{repo}` was renamed, and creating a
    /// new repository under the old name succeeds and replaces the redirect.
    /// Treat only a redirect on the exact same server to another `owner/repo`
    /// API path as "name is free"; never follow the redirect.
    fn is_renamed_repo_redirect(&self, reply: &Reply, owner: &str, name: &str) -> bool {
        if !matches!(reply.status, 301 | 302 | 307 | 308) {
            return false;
        }
        let Some(location) = reply.location.as_deref() else {
            return false;
        };
        is_renamed_repo_location(&self.base, location, owner, name)
    }
}

fn is_renamed_repo_location(base: &str, location: &str, owner: &str, name: &str) -> bool {
    let location = location.trim();
    if location.is_empty() || location.contains(['\r', '\n', '\0', ' ', '?', '#', '\\']) {
        return false;
    }
    let Some((_, base_rest)) = base.split_once("://") else {
        return false;
    };
    let Some(base_slash) = base_rest.find('/') else {
        return false;
    };
    let base_path = &base_rest[base_slash..];
    let target_path = if location.starts_with('/') {
        if location.starts_with("//") {
            return false;
        }
        location
    } else {
        let (Some(base_site), Some(loc_site)) = (site_key(base), site_key(location)) else {
            return false;
        };
        if base_site != loc_site {
            return false;
        }
        let Some((_, loc_rest)) = location.split_once("://") else {
            return false;
        };
        let Some(loc_slash) = loc_rest.find('/') else {
            return false;
        };
        &loc_rest[loc_slash..]
    };
    let prefix = format!("{base_path}api/v1/repos/");
    let Some(tail) = target_path.strip_prefix(&prefix) else {
        return false;
    };
    let Some((target_owner, target_repo)) = tail.split_once('/') else {
        return false;
    };
    if target_repo.contains('/') || !segment_ok(target_owner) || !repo_name_ok(target_repo) {
        return false;
    }
    !(target_owner.eq_ignore_ascii_case(owner) && target_repo.eq_ignore_ascii_case(name))
}

struct Reply {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

/// What registering a token found out about the server and the token
/// (DESIGN §3.1). Nothing on the server is written to find this out. `None`
/// means "could not be checked".
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct AccessReport {
    pub reachable: bool,
    pub token_valid: Option<bool>,
    /// The account the token belongs to, when `read:user` allows asking.
    pub login: Option<String>,
    /// `read:repository` or more: lists and clones work.
    pub can_read_repository: Option<bool>,
    /// `write:repository`: pushes, the lock, and branch protection work.
    pub can_write_repository: Option<bool>,
    /// `write:user` (with `write:repository`): the first PC can create the
    /// repository on the server.
    pub can_create_repository: Option<bool>,
    /// Whether the server's configured `ROOT_URL` matches the URL this PC uses.
    pub root_url_status: RootUrlStatus,
    /// The server's configured `ROOT_URL`, when the server reported it.
    pub server_root_url: Option<String>,
    /// Concrete things to fix, in the screen's words.
    pub problems: Vec<String>,
    /// What could not be checked, and why.
    pub notes: Vec<String>,
}

impl AccessReport {
    pub fn ok(&self) -> bool {
        self.reachable && self.token_valid == Some(true) && self.problems.is_empty()
    }
}

const RECREATE: &str = "サーバーにブラウザでサインインし、右上のアイコン → 設定 → アプリケーション で、repository と user を「読み書き」にしたトークンを作り直して、登録し直してください。";

const NO_WRITE_USER: &str = "トークンに user の読み書きの権限がありません。1台目でサーバーにリポジトリを作る（取り込む）ときに要ります（2台目で受け取るだけなら、このままでも使えます）。";

fn scope_refused(reply: &Reply, scope: &str) -> bool {
    reply.status == 403 && String::from_utf8_lossy(&reply.body).contains(scope)
}

/// Extract Forgejo's `ROOT_URL` from `GET /api/v1/user`'s `html_url`
/// (e.g. `http://host:3000/forgejo/alice` -> `http://host:3000/forgejo/`).
fn root_url_from_user_html(html_url: &str, login: &str) -> Option<String> {
    let login = login.trim();
    if login.is_empty() || login.contains('/') {
        return None;
    }
    let url = server_base(html_url).ok()?;
    let without_slash = url.strip_suffix('/')?;
    let (prefix, last) = without_slash.rsplit_once('/')?;
    let (_, after_scheme) = prefix.split_once("://")?;
    if after_scheme.is_empty() || !last.eq_ignore_ascii_case(login) {
        return None;
    }
    server_base(prefix).ok()
}

/// Extract Forgejo's `ROOT_URL` from an API error JSON's `url` field
/// (e.g. `http://host:3000/forgejo/api/swagger` -> `http://host:3000/forgejo/`).
fn root_url_from_error_body(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct ApiError {
        #[serde(default)]
        url: String,
    }
    let err: ApiError = serde_json::from_slice(body).ok()?;
    let url = server_base(&err.url).ok()?;
    let prefix = url.strip_suffix("/api/swagger/")?;
    let (_, after_scheme) = prefix.split_once("://")?;
    if after_scheme.is_empty() {
        return None;
    }
    server_base(prefix).ok()
}

impl ForgejoClient {
    /// Check that the server answers, the token is valid, and which of the
    /// scopes the app needs it has, without writing anything.
    ///
    /// Scopes cannot be read back with a token, so each one is checked by a
    /// request that the scope check either refuses (403 naming the scope) or
    /// lets through to a step that is certain to refuse it anyway: creating a
    /// repository with no name (422), and adding branch protection to a
    /// repository that does not exist (404; its absence is checked first).
    /// Checked on Forgejo 15.0.12 (docs/SERVER-RESULTS.md).
    pub fn check_access(&self, username: &str) -> AccessReport {
        let mut out = AccessReport::default();
        let version = match self.send(self.agent.get(&self.url("version")), None) {
            Ok(reply) => reply,
            Err(err) => {
                out.problems.push(format!(
                    "サーバーに届きません。URL（http/https、アドレス、ポート）と、サーバーが動いているかを確かめてください。{err}"
                ));
                return out;
            }
        };
        out.reachable = true;
        match version.status {
            200 if String::from_utf8_lossy(&version.body).contains("\"version\"") => {}
            401 => {
                out.token_valid = Some(false);
                out.problems.push(format!(
                    "トークンが無効です（401）。ユーザー名とトークンを確かめてください。{RECREATE}"
                ));
                return out;
            }
            status if (300..400).contains(&status) => {
                out.problems.push(format!(
                    "サーバーが別の URL へ転送しました（{status}）。サーバーを立てた人に正しい URL（https:// かもしれません）を確かめてください。"
                ));
                return out;
            }
            status => {
                out.problems.push(format!(
                    "この URL に Forgejo の API が見つかりません（{status}）。Forgejo のトップページの URL を入れてください（例: http://192.168.1.20:3000/）。"
                ));
                return out;
            }
        }
        let user = match self.send(self.agent.get(&self.url("user")), None) {
            Ok(reply) => reply,
            Err(err) => {
                out.notes
                    .push(format!("権限を確かめる途中で接続が切れました: {err}"));
                return out;
            }
        };
        let mut server_root_url: Option<String> = None;
        match user.status {
            200 => {
                out.token_valid = Some(true);
                if let Ok(found) = serde_json::from_slice::<ApiUser>(&user.body) {
                    server_root_url = root_url_from_user_html(&found.html_url, &found.login);
                    if !username.trim().is_empty()
                        && !found.login.eq_ignore_ascii_case(username.trim())
                    {
                        out.problems.push(format!(
                            "このトークンの持ち主は「{0}」です。ユーザー名を「{0}」にして登録し直してください。",
                            found.login
                        ));
                    }
                    out.login = Some(found.login);
                }
            }
            401 => {
                out.token_valid = Some(false);
                out.problems.push(format!(
                    "トークンが無効です（401）。ユーザー名とトークンを確かめてください。{RECREATE}"
                ));
                return out;
            }
            403 if scope_refused(&user, "read:user") => {
                out.token_valid = Some(true);
                out.can_create_repository = Some(false);
                out.problems.push(format!("{NO_WRITE_USER}{RECREATE}"));
                server_root_url = root_url_from_error_body(&user.body);
            }
            status => {
                server_root_url = root_url_from_error_body(&user.body);
                out.notes.push(format!(
                    "トークンを確かめられませんでした（GET /user が {status}）"
                ));
            }
        }
        let owner = out
            .login
            .clone()
            .unwrap_or_else(|| username.trim().to_string());
        // Read access to repositories.
        if let Ok(reply) = self.send(self.agent.get(&self.url("repos/search?limit=1")), None) {
            if reply.status == 200 {
                out.can_read_repository = Some(true);
                out.token_valid = Some(true);
            } else if scope_refused(&reply, "read:repository") {
                out.can_read_repository = Some(false);
                out.can_write_repository = Some(false);
                out.can_create_repository = Some(false);
            }
        }
        // write:user and write:repository together: creating a repository
        // with no name is refused by validation (422) after the scope check.
        if out.can_create_repository.is_none() {
            match self.send(
                self.agent.post(&self.url("user/repos")),
                Some(serde_json::json!({})),
            ) {
                Ok(reply) if reply.status == 422 => {
                    out.can_create_repository = Some(true);
                    out.can_write_repository = Some(true);
                }
                Ok(reply) if scope_refused(&reply, "write:user") => {
                    out.can_create_repository = Some(false);
                    out.problems.push(format!("{NO_WRITE_USER}{RECREATE}"));
                }
                Ok(reply) if scope_refused(&reply, "write:repository") => {
                    out.can_create_repository = Some(false);
                    out.can_write_repository = Some(false);
                }
                Ok(reply) => out.notes.push(format!(
                    "リポジトリを作れるかを確かめられませんでした（{}）",
                    reply.status
                )),
                Err(err) => out.notes.push(format!(
                    "リポジトリを作れるかを確かめられませんでした: {err}"
                )),
            }
        }
        // write:repository alone: branch protection on a repository that
        // does not exist is refused with 404 after the scope check.
        if out.can_write_repository.is_none()
            && out.can_read_repository != Some(false)
            && segment_ok(&owner)
        {
            let probe = format!(
                "vcc-git-sync-permission-check-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            );
            let absent = self
                .send(
                    self.agent.get(&self.url(&format!("repos/{owner}/{probe}"))),
                    None,
                )
                .is_ok_and(|reply| reply.status == 404);
            if absent {
                match self.send(
                    self.agent
                        .post(&self.url(&format!("repos/{owner}/{probe}/branch_protections"))),
                    Some(serde_json::json!({})),
                ) {
                    Ok(reply) if reply.status == 404 => out.can_write_repository = Some(true),
                    Ok(reply) if scope_refused(&reply, "write:repository") => {
                        out.can_write_repository = Some(false)
                    }
                    _ => {}
                }
            }
        }
        if out.can_write_repository.is_none() {
            out.notes
                .push("repository の書き込みの権限は確かめられませんでした".to_string());
        }
        if out.can_read_repository == Some(false) || out.can_write_repository == Some(false) {
            out.problems.push(format!(
                "トークンに repository の読み書きの権限がありません。同期（受け取り・送信・ロック）に要ります。{RECREATE}"
            ));
        }
        let server_root_url = server_root_url.or_else(|| self.root_url_from_openid());
        self.remember_root_url(server_root_url.clone());
        let root_check = self.evaluate_root_url(server_root_url);
        out.root_url_status = root_check.status;
        out.server_root_url = root_check.server_root_url.clone();
        match root_check.status {
            RootUrlStatus::Ok => {}
            RootUrlStatus::Mismatch => {
                if let Some(msg) = root_check.mismatch_message() {
                    out.problems.push(msg);
                }
            }
            RootUrlStatus::Unknown => {
                out.notes.push(ROOT_URL_UNKNOWN_NOTE.to_string());
            }
        }
        out
    }
}

/// The account `server/setup.sh pair` opens for one pairing and deletes
/// right after (DESIGN §22 「合言葉でつなぐ」). Its password is the one-time
/// passphrase, and it is a site admin only so that it may create a token
/// for the owner account; it owns nothing.
pub const PAIR_ACCOUNT: &str = "vcc-git-sync-pair";

/// The admin account `server/compose.yaml` creates unless `.env` names
/// another (`FORGEJO_ADMIN_USER`).
pub const DEFAULT_OWNER: &str = "vcc";

/// The scopes a paired token gets: the same as `server/scripts/init.sh`.
pub const PAIR_SCOPES: [&str; 2] = ["write:repository", "write:user"];

/// The passphrase as typed (`ABCDE-FGHJK`, any case, spaces or hyphens
/// anywhere) in the form `setup.sh` sets as the password: ASCII letters and
/// digits in upper case. `None` when anything else is left or the length is
/// not 8 to 64.
pub fn normalize_passphrase(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    (cleaned.chars().all(|ch| ch.is_ascii_alphanumeric()) && (8..=64).contains(&cleaned.len()))
        .then_some(cleaned)
}

/// `vcc-git-sync-<pc name>`: the token name a pairing asks for, so the
/// server's token list shows which PC holds which token. Characters other
/// than ASCII letters, digits, `-`, `_` and `.` become `-`.
pub fn pair_token_name(host: &str) -> String {
    let mut name: String = host
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .take(60)
        .collect();
    name = name.trim_matches('-').to_string();
    if name.is_empty() {
        name.push_str("pc");
    }
    format!("vcc-git-sync-{name}")
}

const PASSPHRASE_REFUSED: &str = "合言葉が違うか、期限が切れています（401）。サーバーで setup.sh pair（Windows は setup.ps1 pair）をもう一度実行して、表示された新しい合言葉を入れてください。";

/// An API error body from Forgejo carries the site's swagger URL.
fn forgejo_error_body(body: &[u8]) -> bool {
    root_url_from_error_body(body).is_some()
}

impl ForgejoClient {
    /// Create an access token for `owner` named `name` (or `name-2`, … when
    /// the name is taken) with [`PAIR_SCOPES`], signing in as this client's
    /// secret: [`PAIR_ACCOUNT`] and the passphrase. Returns the name used
    /// and the token as the owner's secret. Nothing is printed; errors name
    /// neither the passphrase nor the token.
    pub fn mint_pair_token(&self, owner: &str, name: &str) -> Result<(String, Secret)> {
        #[derive(Deserialize)]
        struct Created {
            #[serde(default)]
            sha1: String,
        }
        let owner = owner.trim();
        if !segment_ok(owner) {
            return Err(Error::message("ユーザー名に使えない文字があります"));
        }
        let url = self.url(&format!("users/{owner}/tokens"));
        for attempt in 1..=20 {
            let candidate = if attempt == 1 {
                name.to_string()
            } else {
                format!("{name}-{attempt}")
            };
            let mut reply = self
                .send(
                    self.agent.post(&url),
                    Some(serde_json::json!({ "name": candidate, "scopes": PAIR_SCOPES })),
                )
                .map_err(|err| match err {
                    Error::Offline(text) => Error::Offline(format!(
                        "サーバーに届きません。アドレス（http/https、ポート）と、サーバーが動いているかを確かめてください。{text}"
                    )),
                    other => other,
                })?;
            let taken = matches!(reply.status, 400 | 409 | 422)
                && String::from_utf8_lossy(&reply.body).contains("used already");
            if taken {
                continue;
            }
            let result = match reply.status {
                201 => match serde_json::from_slice::<Created>(&reply.body) {
                    Ok(mut created) if !created.sha1.trim().is_empty() => {
                        let secret = Secret::new(owner, created.sha1.trim());
                        created.sha1.zeroize();
                        Ok((candidate, secret))
                    }
                    _ => Err(Error::message(
                        "サーバーの答えにトークンがありませんでした。この URL が Forgejo かを確かめてください。",
                    )),
                },
                401 if forgejo_error_body(&reply.body) => Err(Error::message(PASSPHRASE_REFUSED)),
                401 => Err(Error::message(format!(
                    "サインインを断られました（401）。{PASSPHRASE_REFUSED} アドレスが Forgejo のものかも確かめてください。"
                ))),
                403 if String::from_utf8_lossy(&reply.body).contains("change your password") => {
                    Err(Error::message(
                        "サーバーの準備が途中です（403）。サーバーで setup.sh pair をもう一度実行してください。",
                    ))
                }
                403 => Err(Error::message(format!(
                    "サーバーが {owner} のトークンを作るのを断りました（403）。サーバーで setup.sh pair をもう一度実行してください。"
                ))),
                404 if forgejo_error_body(&reply.body) => Err(Error::message(format!(
                    "ユーザー「{owner}」がサーバーにありません（404）。サーバーの setup.sh が表示したユーザー名を入れてください。"
                ))),
                status if (300..400).contains(&status) => Err(Error::message(format!(
                    "サーバーが別の URL へ転送しました（{status}）。サーバーの setup.sh が表示したアドレスをそのまま入れてください（https:// かもしれません）。"
                ))),
                status => Err(Error::message(format!(
                    "この URL に Forgejo の API が見つかりません（{status}）。サーバーの setup.sh が表示したアドレス（例: http://192.168.1.20:3000/）を入れてください。"
                ))),
            };
            reply.body.zeroize();
            return result;
        }
        Err(Error::message(format!(
            "トークンの名前「{name}」が使用済みで、別の名前も空いていませんでした。サーバーのトークンを整理してください。"
        )))
    }
}

fn read_body(response: ureq::Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    response
        .into_reader()
        .take(8 * 1024 * 1024)
        .read_to_end(&mut body)
        .map_err(|err| Error::Offline(format!("応答の受信に失敗しました: {err}")))?;
    Ok(body)
}

#[derive(Deserialize)]
struct ApiUser {
    login: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Deserialize, Default)]
struct SearchResult {
    #[serde(default)]
    data: Vec<ApiRepo>,
}

#[derive(Deserialize)]
struct ApiRepo {
    id: i64,
    name: String,
    owner: ApiUser,
    clone_url: String,
    #[serde(default)]
    default_branch: String,
    #[serde(default)]
    empty: bool,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    size: u64,
}

impl From<ApiRepo> for ServerRepo {
    fn from(repo: ApiRepo) -> Self {
        ServerRepo {
            id: repo.id,
            owner: repo.owner.login,
            name: repo.name,
            clone_url: repo.clone_url,
            default_branch: if repo.default_branch.is_empty() {
                "main".to_string()
            } else {
                repo.default_branch
            },
            empty: repo.empty,
            private: repo.private,
            updated_at: repo.updated_at,
            size_kb: repo.size,
        }
    }
}

impl ForgejoClient {
    /// A repository from the server's reply, refused when its `clone_url`
    /// is not on this server: it becomes `origin` and is cloned, pushed to
    /// and fetched from, so a server must not be able to point it at another
    /// host, port or scheme (`ssh://`, `file://`, a local path).
    fn checked_repo(&self, repo: ApiRepo) -> Result<ServerRepo> {
        clone_url_on_site(&repo.clone_url, &self.base)?;
        Ok(repo.into())
    }
}

/// `Ok` when `clone_url` is an `http`/`https` URL on the same
/// `scheme://host[:port]` as `server` ([`site_key`]), whatever the token.
pub fn clone_url_on_site(clone_url: &str, server: &str) -> Result<()> {
    let site = site_key(clone_url).filter(|_| {
        let lower = clone_url.trim_start().to_ascii_lowercase();
        lower.starts_with("https://") || lower.starts_with("http://")
    });
    if site.is_some() && site == site_key(server) {
        return Ok(());
    }
    Err(Error::safety(format!(
        "サーバーが返した clone の URL（{}）が、設定したサーバー（{}）と scheme・ホスト・ポートのどれかで違うので使いません。サーバーの FORGEJO_ROOT_URL（ROOT_URL）が、アプリに入れた URL と同じか確かめてください",
        crate::redact::redact(clone_url),
        server
    )))
}

impl ServerApi for ForgejoClient {
    /// `GET /user` needs `read:user`. A token with only `write:repository`
    /// is refused there (Forgejo 15.0.11), so the user name the credential
    /// store returned is used instead; repositories are then looked up by
    /// that owner, which `write:repository` allows.
    fn login(&self) -> Result<String> {
        let reply = self.send(self.agent.get(&self.url("user")), None)?;
        if reply.status == 200 {
            let user: ApiUser = serde_json::from_slice(&reply.body).map_err(|err| {
                Error::message(format!("ユーザーの確認: 応答を読めません: {err}"))
            })?;
            if let Some(root) = root_url_from_user_html(&user.html_url, &user.login) {
                self.remember_root_url(Some(root));
            }
            return Ok(user.login);
        }
        if reply.status == 403 && segment_ok(&self.secret.username) {
            if let Some(root) = root_url_from_error_body(&reply.body) {
                self.remember_root_url(Some(root));
            }
            self.limited
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(self.secret.username.clone());
        }
        Err(self.failure("ユーザーの確認", &reply))
    }

    /// `/repos/search` works with `write:repository` alone, unlike
    /// `/user/repos`. It also returns repositories shared with the user, so
    /// callers keep only the ones owned by [`Self::login`].
    fn list_repos(&self) -> Result<Vec<ServerRepo>> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let path = format!("repos/search?limit={PAGE}&page={page}");
            let found: SearchResult = self
                .get_json("リポジトリの一覧", &path)?
                .unwrap_or_default();
            let done = found.data.len() < PAGE;
            for repo in found.data {
                out.push(self.checked_repo(repo)?);
            }
            if done {
                break;
            }
        }
        Ok(out)
    }

    fn get_repo(&self, owner: &str, name: &str) -> Result<Option<ServerRepo>> {
        if !segment_ok(owner) || !repo_name_ok(name) {
            return Ok(None);
        }
        let path = format!("repos/{owner}/{name}");
        let reply = self.send(self.agent.get(&self.url(&path)), None)?;
        if reply.status == 404 || self.is_renamed_repo_redirect(&reply, owner, name) {
            return Ok(None);
        }
        if reply.status != 200 {
            return Err(self.failure("リポジトリの確認", &reply));
        }
        let repo: ApiRepo = serde_json::from_slice(&reply.body)
            .map_err(|err| Error::message(format!("リポジトリの確認: 応答を読めません: {err}")))?;
        Ok(Some(self.checked_repo(repo)?))
    }

    fn project_file(&self, repo: &ServerRepo) -> Result<Option<Vec<u8>>> {
        // `empty` is not consulted: Forgejo updates it a moment after a push.
        // The raw endpoint answers 404 while there is no default branch.
        if !segment_ok(&repo.owner) || !repo_name_ok(&repo.name) {
            return Ok(None);
        }
        let branch = if branch_ok(&repo.default_branch) {
            repo.default_branch.as_str()
        } else {
            "main"
        };
        let path = format!(
            "repos/{}/{}/raw/{PROJECT_FILE}?ref={branch}",
            repo.owner, repo.name
        );
        let reply = self.send(self.agent.get(&self.url(&path)), None)?;
        match reply.status {
            200 => Ok(Some(reply.body)),
            404 => Ok(None),
            _ => Err(self.failure("project.json の取得", &reply)),
        }
    }

    fn cannot_create(&self) -> bool {
        self.limited.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn root_url_check(&self) -> RootUrlCheck {
        let observed = self
            .observed_root_url
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        let server_root = match observed {
            Some(found) => found,
            None => {
                let found = self.root_url_from_openid();
                self.remember_root_url(found.clone());
                found
            }
        };
        self.evaluate_root_url(server_root)
    }

    fn create_repo(&self, name: &str) -> Result<CreateOutcome> {
        if !repo_name_ok(name) {
            return Err(Error::message(format!(
                "リポジトリ名に使えない文字があります: {name}"
            )));
        }
        let body = serde_json::json!({
            "name": name,
            "private": true,
            "auto_init": false,
            "default_branch": "main",
            "description": "vcc-git-sync",
        });
        let reply = self.send(self.agent.post(&self.url("user/repos")), Some(body))?;
        match reply.status {
            201 => {
                let repo: ApiRepo = serde_json::from_slice(&reply.body).map_err(|err| {
                    Error::message(format!("リポジトリの作成: 応答を読めません: {err}"))
                })?;
                Ok(CreateOutcome::Created(self.checked_repo(repo)?))
            }
            409 => Ok(CreateOutcome::Exists),
            _ => Err(self.failure("リポジトリの作成", &reply)),
        }
    }

    /// `POST /repos/{owner}/{repo}/branch_protections` with
    /// `{"rule_name":"main","enable_push":true,"apply_to_admins":true}`:
    /// fast-forward pushes stay allowed, force pushes and deletion of `main`
    /// are refused for everyone (Forgejo 15 has no force-push switch for a
    /// protected branch). `403 Branch protection already exist` is success.
    /// `write:repository` is enough for the owner (docs/SERVER-RESULTS.md).
    fn protect_main(&self, repo: &ServerRepo) -> Result<Protection> {
        if !segment_ok(&repo.owner) || !repo_name_ok(&repo.name) {
            return Err(Error::message("リポジトリ名に使えない文字があります"));
        }
        let body = serde_json::json!({
            "rule_name": "main",
            "enable_push": true,
            "apply_to_admins": true,
        });
        let path = format!("repos/{}/{}/branch_protections", repo.owner, repo.name);
        let reply = self.send(self.agent.post(&self.url(&path)), Some(body))?;
        let text = String::from_utf8_lossy(&reply.body).to_ascii_lowercase();
        match reply.status {
            201 => Ok(Protection::Applied),
            403 if text.contains("already exist") => Ok(Protection::AlreadyProtected),
            404 => Err(Error::message(
                "サーバーがブランチ保護の API に応えませんでした（404。古い Forgejo か、リポジトリが見つかりません）",
            )),
            403 => Err(Error::message(
                "トークンに、このリポジトリの設定を変える権限がありません（403）",
            )),
            _ => Err(self.failure("main の保護", &reply)),
        }
    }

    fn main_protected(&self, repo: &ServerRepo) -> Result<bool> {
        if !segment_ok(&repo.owner) || !repo_name_ok(&repo.name) {
            return Err(Error::message("リポジトリ名に使えない文字があります"));
        }
        #[derive(Deserialize)]
        struct Rule {
            #[serde(default)]
            rule_name: String,
            #[serde(default)]
            branch_name: String,
        }
        let path = format!("repos/{}/{}/branch_protections", repo.owner, repo.name);
        let rules: Vec<Rule> = self
            .get_json("main の保護の確認", &path)?
            .ok_or_else(|| {
                Error::message(
                    "サーバーがブランチ保護の API に応えませんでした（404。古い Forgejo か、リポジトリが見つかりません）",
                )
            })?;
        Ok(rules
            .iter()
            .any(|rule| rule.rule_name == "main" || rule.branch_name == "main"))
    }
}

/// Marker line of the `update` hook [`LocalServer`] puts in a bare
/// repository to protect `main`.
const LOCAL_HOOK_MARK: &str = "# vcc-git-sync: protect main";

/// Refuses a non-fast-forward update or a deletion of `refs/heads/main`.
/// Other refs (the lock, conflict branches) pass. Works for SHA-1 and SHA-256.
const LOCAL_HOOK: &str = r#"#!/bin/sh
# vcc-git-sync: protect main
test "$1" = refs/heads/main || exit 0
case "$3" in *[!0]*) ;; *) echo "vcc-git-sync: main is protected from deletion" >&2; exit 1;; esac
case "$2" in *[!0]*) ;; *) exit 0;; esac
git merge-base --is-ancestor "$2" "$3" && exit 0
echo "vcc-git-sync: main is protected from force push" >&2
exit 1
"#;

/// `https://host[:port]/[prefix/]` with a trailing slash. No userinfo,
/// query, or fragment. Spaces around the URL are dropped and the scheme is
/// written in lower case. A URL without `http://` or `https://` is refused
/// with a request to write one; the scheme is not guessed.
pub fn server_base(url: &str) -> Result<String> {
    let url = url.trim();
    if remote_has_userinfo(url) || url.contains(['\n', '\r', '\0', ' ', '?', '#']) {
        return Err(Error::safety(
            "サーバーの URL に認証情報や空白、? や # は使えません",
        ));
    }
    let lower = url.to_ascii_lowercase();
    let scheme = if lower.starts_with("https://") {
        "https"
    } else if lower.starts_with("http://") {
        "http"
    } else {
        return Err(Error::message(
            "サーバーの URL の先頭に http:// か https:// を付けてください（例: http://192.168.1.20:3000/ 、https://forgejo.example.test/）。どちらかはサーバーを立てた人に確かめてください",
        ));
    };
    let rest = &url[scheme.len() + 3..];
    if rest.split('/').next().unwrap_or("").is_empty() {
        return Err(Error::message("サーバーの URL にホスト名がありません"));
    }
    let mut base = format!("{scheme}://{rest}");
    if !base.ends_with('/') {
        base.push('/');
    }
    Ok(base)
}

/// Forgejo's repository name rule, minus the names it reserves.
pub fn repo_name_ok(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && !name.starts_with('.')
        && name != ".."
        && !lower.ends_with(".git")
        && !lower.ends_with(".wiki")
        && !lower.ends_with(".rss")
        && !lower.ends_with(".atom")
}

fn segment_ok(owner: &str) -> bool {
    !owner.is_empty()
        && owner
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && !owner.starts_with('.')
}

fn branch_ok(branch: &str) -> bool {
    !branch.is_empty()
        && branch
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/'))
        && !branch.contains("..")
}

/// A repository name from a folder name: ASCII letters, digits, `-`, `_`,
/// `.`. Other characters are dropped and spaces become `-`. A name with
/// nothing left becomes `project-<8 hex>`.
pub fn suggest_repo_name(folder: &str) -> String {
    let mut out = String::new();
    for ch in folder.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.') {
            out.push(ch);
        } else if (ch == '-' || ch.is_whitespace()) && !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut name = out
        .trim_matches(|ch| ch == '-' || ch == '.')
        .chars()
        .take(MAX_NAME)
        .collect::<String>();
    while !repo_name_ok(&name) && !name.is_empty() {
        let lower = name.to_ascii_lowercase();
        let cut = [".git", ".wiki", ".rss", ".atom"]
            .iter()
            .find(|suffix| lower.ends_with(*suffix))
            .map(|suffix| suffix.len())
            .unwrap_or(1);
        name.truncate(name.len() - cut);
        name = name.trim_matches(|ch| ch == '-' || ch == '.').to_string();
    }
    if name.is_empty() {
        let id = uuid::Uuid::new_v4().simple().to_string();
        return format!("project-{}", &id[..8]);
    }
    name
}

/// Compare remotes the way a person would: scheme and host case, a trailing
/// `/` or `.git`, and `\` against `/` do not matter.
pub fn same_remote(a: &str, b: &str) -> bool {
    let (left, right) = (remote_key(a), remote_key(b));
    !left.is_empty() && left == right
}

fn remote_key(url: &str) -> String {
    let url = url.trim().replace('\\', "/");
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    match url.find("://") {
        Some(index) => {
            let (scheme, rest) = url.split_at(index);
            let rest = &rest[3..];
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            format!(
                "{}://{}/{}",
                scheme.to_ascii_lowercase(),
                host.to_ascii_lowercase(),
                path
            )
        }
        None => url.to_string(),
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// A folder of bare repositories `<root>/<name>.git` standing in for Forgejo,
/// with `file://` clone URLs. For the CLI's `--local-server` (tests and trials
/// without a server). It uses no secret. Repository ids are derived from the
/// lower-case name, so a retry finds the same id.
#[derive(Debug, Clone)]
pub struct LocalServer {
    root: std::path::PathBuf,
}

/// The owner [`LocalServer`] answers with.
pub const LOCAL_OWNER: &str = "local";

impl LocalServer {
    /// `root` must be an absolute path. It is created when missing.
    pub fn new(root: &std::path::Path) -> Result<Self> {
        if !root.is_absolute() {
            return Err(Error::message(
                "--local-server には絶対パスを指定してください",
            ));
        }
        std::fs::create_dir_all(root).map_err(|err| Error::io(root, err))?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    fn repo(&self, dir_name: &str) -> Result<ServerRepo> {
        use sha2::{Digest, Sha256};
        let name = dir_name
            .strip_suffix(".git")
            .unwrap_or(dir_name)
            .to_string();
        let digest = Sha256::digest(name.to_ascii_lowercase().as_bytes());
        let mut id = [0u8; 8];
        id[1..].copy_from_slice(&digest[..7]);
        let bare = self.root.join(dir_name);
        let empty = !crate::process::command("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/main"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        Ok(ServerRepo {
            id: i64::from_be_bytes(id),
            owner: LOCAL_OWNER.to_string(),
            clone_url: crate::pathsafe::file_url(&bare)?,
            name,
            default_branch: "main".to_string(),
            empty,
            private: true,
            updated_at: String::new(),
            size_kb: 0,
        })
    }

    fn dir_names(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.root).map_err(|err| Error::io(&self.root, err))? {
            let entry = entry.map_err(|err| Error::io(&self.root, err))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".git") && entry.path().is_dir() {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }
}

impl ServerApi for LocalServer {
    fn login(&self) -> Result<String> {
        Ok(LOCAL_OWNER.to_string())
    }

    fn list_repos(&self) -> Result<Vec<ServerRepo>> {
        self.dir_names()?
            .iter()
            .map(|name| self.repo(name))
            .collect()
    }

    fn get_repo(&self, owner: &str, name: &str) -> Result<Option<ServerRepo>> {
        if !owner.eq_ignore_ascii_case(LOCAL_OWNER) {
            return Ok(None);
        }
        let wanted = format!("{name}.git").to_ascii_lowercase();
        match self
            .dir_names()?
            .into_iter()
            .find(|dir| dir.to_ascii_lowercase() == wanted)
        {
            Some(dir) => self.repo(&dir).map(Some),
            None => Ok(None),
        }
    }

    fn project_file(&self, repo: &ServerRepo) -> Result<Option<Vec<u8>>> {
        let bare = self.root.join(format!("{}.git", repo.name));
        let spec = format!("main:{PROJECT_FILE}");
        let output = crate::process::command("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["show", &spec])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|err| Error::io(&bare, err))?;
        Ok(output.status.success().then_some(output.stdout))
    }

    fn create_repo(&self, name: &str) -> Result<CreateOutcome> {
        if !repo_name_ok(name) {
            return Err(Error::message(format!(
                "リポジトリ名「{name}」は使えません"
            )));
        }
        if self.get_repo(LOCAL_OWNER, name)?.is_some() {
            return Ok(CreateOutcome::Exists);
        }
        let dir = format!("{name}.git");
        let bare = self.root.join(&dir);
        let status = crate::process::command("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&bare)
            .stdin(std::process::Stdio::null())
            .status()
            .map_err(|err| Error::io(&bare, err))?;
        if !status.success() {
            return Err(Error::message(format!(
                "{} に bare リポジトリを作れませんでした",
                bare.display()
            )));
        }
        self.repo(&dir).map(CreateOutcome::Created)
    }

    /// A folder has no server settings, so `main` is protected the way a
    /// bare repository can be: an `update` hook that refuses a force push or
    /// a deletion of `main`. Someone else's `update` hook is not replaced.
    fn protect_main(&self, repo: &ServerRepo) -> Result<Protection> {
        let hook = self
            .root
            .join(format!("{}.git", repo.name))
            .join("hooks")
            .join("update");
        match std::fs::read_to_string(&hook) {
            Ok(text) if text.contains(LOCAL_HOOK_MARK) => return Ok(Protection::AlreadyProtected),
            Ok(_) => {
                return Err(Error::message(format!(
                    "{} に別の update フックがあるので、置き換えませんでした",
                    hook.display()
                )))
            }
            Err(_) => {}
        }
        if let Some(dir) = hook.parent() {
            std::fs::create_dir_all(dir).map_err(|err| Error::io(dir, err))?;
        }
        std::fs::write(&hook, LOCAL_HOOK).map_err(|err| Error::io(&hook, err))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .map_err(|err| Error::io(&hook, err))?;
        }
        Ok(Protection::Applied)
    }

    fn main_protected(&self, repo: &ServerRepo) -> Result<bool> {
        let hook = self
            .root
            .join(format!("{}.git", repo.name))
            .join("hooks")
            .join("update");
        Ok(std::fs::read_to_string(hook).is_ok_and(|text| text.contains(LOCAL_HOOK_MARK)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(b"alice:tok"), "YWxpY2U6dG9r");
    }

    #[test]
    fn names_follow_forgejo_rules() {
        assert_eq!(suggest_repo_name("My Avatar 2"), "My-Avatar-2");
        assert_eq!(suggest_repo_name("avatar_v1.2"), "avatar_v1.2");
        assert_eq!(suggest_repo_name("  -.hidden-  "), "hidden");
        assert_eq!(suggest_repo_name("world.git"), "world");
        assert!(suggest_repo_name("アバター").starts_with("project-"));
        assert!(suggest_repo_name("アバター x").eq("x"));
        assert!(repo_name_ok("a-b_c.d"));
        assert!(!repo_name_ok(".x"));
        assert!(!repo_name_ok("x.git"));
        assert!(!repo_name_ok("a/b"));
        assert!(!repo_name_ok(""));
        assert!(!repo_name_ok(&"a".repeat(101)));
    }

    #[test]
    fn remotes_compare_loosely() {
        assert!(same_remote(
            "HTTPS://Forgejo.Example/alice/Proj.git",
            "https://forgejo.example/alice/Proj/"
        ));
        assert!(!same_remote(
            "https://forgejo.example/alice/proj",
            "https://forgejo.example/alice/Proj"
        ));
        assert!(!same_remote("", ""));
    }

    #[test]
    fn server_base_rejects_secrets_and_adds_slash() {
        assert_eq!(
            server_base("https://forgejo.example").unwrap(),
            "https://forgejo.example/"
        );
        assert!(server_base("https://u:p@forgejo.example").is_err());
        assert!(server_base("https://forgejo.example/?token=x").is_err());
        assert!(server_base("ftp://forgejo.example").is_err());
        assert!(server_base("https:///x").is_err());
    }

    #[test]
    fn server_base_tolerates_spaces_case_and_slashes_but_not_a_missing_scheme() {
        assert_eq!(
            server_base("  HTTP://192.168.1.20:3000  ").unwrap(),
            "http://192.168.1.20:3000/"
        );
        assert_eq!(
            server_base("https://forgejo.example.test/sub/").unwrap(),
            "https://forgejo.example.test/sub/"
        );
        let err = server_base("192.168.1.20:3000").unwrap_err().to_string();
        assert!(err.contains("http:// か https://"), "{err}");
        assert!(server_base("forgejo.example.test").is_err());
    }

    #[test]
    fn a_public_http_server_gets_no_token_unless_allowed() {
        let secret = || Secret::new("alice", "tok-SECRET-123");
        let err = ForgejoClient::new("http://forgejo.example.test:3000/", secret())
            .unwrap_err()
            .to_string();
        assert!(err.contains("https://"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
        let allowed = ForgejoClient::new_allowing(
            "http://forgejo.example.test:3000",
            secret(),
            &["http://forgejo.example.test:3000/".to_string()],
        )
        .unwrap();
        assert_eq!(allowed.transport(), Transport::AllowedHttp);
        // Another port is another server.
        assert!(ForgejoClient::new_allowing(
            "http://forgejo.example.test:3001/",
            secret(),
            &["http://forgejo.example.test:3000/".to_string()],
        )
        .is_err());
        assert_eq!(
            ForgejoClient::new("http://192.168.1.20:3000/", secret())
                .unwrap()
                .transport(),
            Transport::LanHttp
        );
        assert_eq!(
            ForgejoClient::new("https://forgejo.example.test/", secret())
                .unwrap()
                .transport(),
            Transport::Https
        );
    }

    /// One-request-per-connection HTTP stand-in. `reply` maps the request
    /// line to (status line, body). Returns the base URL and the log.
    fn serve(
        reply: fn(&str) -> (&'static str, String),
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        serve_with_location(move |line, _base| {
            let (status, text) = reply(line);
            (status, Some("http://elsewhere.invalid/".to_string()), text)
        })
    }

    fn serve_with_location<F>(reply: F) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str) -> (&'static str, Option<String>, String) + Send + 'static,
    {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let base_for_thread = base.clone();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0u8; length];
                let _ = std::io::Read::read_exact(&mut reader, &mut body);
                head.push_str(&String::from_utf8_lossy(&body));
                let first = head.lines().next().unwrap_or("").to_string();
                seen.lock().unwrap().push(head);
                let (status, location, text) = reply(&first, &base_for_thread);
                let location_header = match location {
                    Some(loc) => format!("Location: {loc}\r\n"),
                    None => String::new(),
                };
                let mut out = stream;
                let _ = write!(
                    out,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{location_header}Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        (base, log)
    }

    const PASSPHRASE: &str = "PQRSTUVWXY";

    fn pair_client(base: &str) -> ForgejoClient {
        ForgejoClient::new(base, Secret::new(PAIR_ACCOUNT, PASSPHRASE)).unwrap()
    }

    fn assert_no_secret(text: &str) {
        for secret in [PASSPHRASE, "tok-PAIRED-SECRET-0001"] {
            assert!(!text.contains(secret), "{text}");
        }
        // The Basic header is the passphrase in another form.
        let basic = base64(format!("{PAIR_ACCOUNT}:{PASSPHRASE}").as_bytes());
        assert!(!text.contains(&basic), "{text}");
    }

    #[test]
    fn a_passphrase_is_read_as_typed_and_a_token_is_named_after_the_pc() {
        assert_eq!(
            normalize_passphrase(" abcde-fghjk \n").as_deref(),
            Some("ABCDEFGHJK")
        );
        assert_eq!(
            normalize_passphrase("ABCD EFGH").as_deref(),
            Some("ABCDEFGH")
        );
        assert_eq!(normalize_passphrase("ABC-DEF"), None, "too short");
        assert_eq!(normalize_passphrase("ABCDE-FGHJ!"), None);
        assert_eq!(normalize_passphrase("ＡＢＣＤＥＦＧＨＪＫ"), None);
        assert_eq!(pair_token_name("pc-a"), "vcc-git-sync-pc-a");
        assert_eq!(pair_token_name(" My PC/2 "), "vcc-git-sync-My-PC-2");
        assert_eq!(pair_token_name("ＰＣ"), "vcc-git-sync-pc");
        assert_eq!(pair_token_name(""), "vcc-git-sync-pc");
    }

    #[test]
    fn pairing_creates_a_token_for_the_owner_signed_in_as_the_pair_account() {
        let (base, log) = serve(|line| {
            if line.starts_with("POST /api/v1/users/alice/tokens ") {
                (
                    "201 Created",
                    r#"{"id":5,"name":"vcc-git-sync-pc-a","sha1":"tok-PAIRED-SECRET-0001","token_last_eight":"ET-0001"}"#.to_string(),
                )
            } else {
                ("500 Internal Server Error", "{}".to_string())
            }
        });
        let (name, secret) = pair_client(&base)
            .mint_pair_token("alice", "vcc-git-sync-pc-a")
            .unwrap();
        assert_eq!(name, "vcc-git-sync-pc-a");
        assert_eq!(secret.username(), "alice");
        assert_eq!(secret.password(), "tok-PAIRED-SECRET-0001");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        let basic = base64(format!("{PAIR_ACCOUNT}:{PASSPHRASE}").as_bytes());
        assert!(log[0].contains(&format!("Basic {basic}")), "{}", log[0]);
        assert!(
            log[0].ends_with(
                r#"{"name":"vcc-git-sync-pc-a","scopes":["write:repository","write:user"]}"#
            ),
            "{}",
            log[0]
        );
    }

    #[test]
    fn pairing_takes_the_next_name_when_one_is_taken() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let (base, log) = serve_with_location(move |_line, _base| {
            if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                (
                    "400 Bad Request",
                    None,
                    r#"{"message":"access token name has been used already","url":"http://192.168.1.20:3000/api/swagger"}"#.to_string(),
                )
            } else {
                (
                    "201 Created",
                    None,
                    r#"{"id":6,"sha1":"tok-PAIRED-SECRET-0001"}"#.to_string(),
                )
            }
        });
        let (name, _) = pair_client(&base)
            .mint_pair_token("alice", "vcc-git-sync-pc-a")
            .unwrap();
        assert_eq!(name, "vcc-git-sync-pc-a-3");
        let log = log.lock().unwrap();
        assert!(
            log[1].contains(r#""name":"vcc-git-sync-pc-a-2""#),
            "{}",
            log[1]
        );
    }

    #[test]
    fn a_wrong_passphrase_a_missing_user_and_a_stranger_are_told_apart() {
        let (base, _) = serve(|line| {
            if line.starts_with("POST /api/v1/users/alice/tokens ") {
                (
                    "401 Unauthorized",
                    r#"{"message":"user's password is invalid PQRSTUVWXY","url":"http://192.168.1.20:3000/api/swagger"}"#.to_string(),
                )
            } else if line.starts_with("POST /api/v1/users/bob/tokens ") {
                (
                    "404 Not Found",
                    r#"{"message":"user does not exist","url":"http://192.168.1.20:3000/api/swagger"}"#.to_string(),
                )
            } else {
                ("404 Not Found", "<html>not here</html>".to_string())
            }
        });
        let client = pair_client(&base);
        let err = client
            .mint_pair_token("alice", "vcc-git-sync-pc-a")
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("合言葉が違うか、期限が切れています"),
            "{text}"
        );
        assert_no_secret(&text);
        assert_no_secret(&format!("{err:?}"));
        let text = client
            .mint_pair_token("bob", "vcc-git-sync-pc-a")
            .unwrap_err()
            .to_string();
        assert!(text.contains("「bob」がサーバーにありません"), "{text}");
        let text = client
            .mint_pair_token("carol", "vcc-git-sync-pc-a")
            .unwrap_err()
            .to_string();
        assert!(text.contains("Forgejo の API が見つかりません"), "{text}");
        assert!(client.mint_pair_token("../x", "n").is_err());
    }

    #[test]
    fn an_unreachable_server_is_named_without_the_passphrase() {
        // A port nothing listens on: bind, note it, and close it again.
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let err = pair_client(&format!("http://127.0.0.1:{port}/"))
            .mint_pair_token("alice", "vcc-git-sync-pc-a")
            .unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
        assert!(err.to_string().contains("サーバーに届きません"), "{err}");
        assert_no_secret(&err.to_string());
        assert_no_secret(&format!("{err:?}"));
        // The passphrase follows the same plain-http rule as a token.
        let refused = ForgejoClient::new(
            "http://forgejo.example.test:3000/",
            Secret::new(PAIR_ACCOUNT, PASSPHRASE),
        )
        .unwrap_err()
        .to_string();
        assert_no_secret(&refused);
    }

    const REPO: &str = r#"{"id":7,"name":"avatar","owner":{"login":"alice"},"clone_url":"https://h/alice/avatar.git","default_branch":"main","empty":false,"private":true,"updated_at":"t","size":3}"#;

    #[test]
    fn a_clone_url_off_the_server_is_refused_without_a_token_too() {
        let base = "http://192.168.1.20:3000/";
        for good in [
            "http://192.168.1.20:3000/alice/avatar.git",
            "HTTP://192.168.1.20:3000/alice/avatar.git",
        ] {
            assert!(clone_url_on_site(good, base).is_ok(), "{good}");
        }
        for bad in [
            "ssh://git@192.168.1.20:3000/alice/avatar.git",
            "file:///tmp/avatar.git",
            "/tmp/avatar.git",
            "C:/repos/avatar.git",
            "\\\\192.168.1.20\\share\\avatar.git",
            "ext::sh -c touch% /tmp/x",
            "http://192.168.1.21:3000/alice/avatar.git",
            "http://192.168.1.20/alice/avatar.git",
            "https://192.168.1.20:3000/alice/avatar.git",
            "http://u:p@192.168.1.20:3000/alice/avatar.git",
            "",
        ] {
            assert!(clone_url_on_site(bad, base).is_err(), "{bad}");
        }
        // Through the client: get_repo, list_repos and create_repo all refuse.
        let (base, _log) = serve_with_location(|line, _base| {
            let repo = REPO.replace("https://h/", "ssh://git@elsewhere.invalid/");
            let (status, text) = if line.starts_with("GET /api/v1/repos/search") {
                ("200 OK", format!(r#"{{"ok":true,"data":[{repo}]}}"#))
            } else if line.starts_with("GET /api/v1/repos/alice/avatar ") {
                ("200 OK", repo)
            } else if line.starts_with("POST /api/v1/user/repos") {
                ("201 Created", repo)
            } else {
                ("404 Not Found", "{}".to_string())
            };
            (status, None, text)
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let err = client.get_repo("alice", "avatar").unwrap_err().to_string();
        assert!(err.contains("ROOT_URL"), "{err}");
        assert!(client.list_repos().is_err());
        assert!(client.create_repo("avatar").is_err());
    }

    #[test]
    fn a_repository_scope_token_falls_back_and_cannot_create() {
        // The clone URL is on the server the client was given.
        let (base, log) = serve_with_location(|line, base| {
            let repo = REPO.replace("https://h/", base);
            let (status, text) = if line.starts_with("GET /api/v1/user ") {
                (
                    "403 Forbidden",
                    r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#.to_string(),
                )
            } else if line.starts_with("GET /api/v1/repos/search") {
                ("200 OK", format!(r#"{{"ok":true,"data":[{repo}]}}"#))
            } else if line.starts_with("GET /api/v1/repos/alice/avatar ") {
                ("200 OK", repo)
            } else if line.starts_with("POST /api/v1/user/repos") {
                (
                    "403 Forbidden",
                    r#"{"message":"token does not have at least one of required scope(s): [write:user] tok-SECRET-123"}"#.to_string(),
                )
            } else {
                ("404 Not Found", "{}".to_string())
            };
            (status, None, text)
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        assert!(!client.cannot_create());
        assert_eq!(client.login().unwrap(), "alice");
        assert!(client.cannot_create());
        let repos = client.list_repos().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].clone_url, format!("{base}alice/avatar.git"));
        assert_eq!(client.get_repo("alice", "avatar").unwrap().unwrap().id, 7);
        assert!(client.get_repo("alice", "missing").unwrap().is_none());
        assert!(client.get_repo("alice", "../x").unwrap().is_none());
        let err = client.create_repo("new").unwrap_err().to_string();
        assert!(err.contains("write:user"), "{err}");
        assert!(!err.contains("tok-SECRET-123"), "{err}");
        let log = log.lock().unwrap();
        let basic = format!("authorization: basic {}", base64(b"alice:tok-SECRET-123"));
        assert!(log.iter().all(|request| request
            .to_ascii_lowercase()
            .contains(&basic.to_ascii_lowercase())));
        assert!(log
            .iter()
            .all(|request| !request.lines().next().unwrap().contains("SECRET")));
        let create = log.iter().find(|r| r.starts_with("POST")).unwrap();
        assert!(create.contains(r#""private":true"#), "{create}");
        assert!(create.contains(r#""auto_init":false"#), "{create}");
        assert!(create.contains(r#""default_branch":"main""#), "{create}");
    }

    #[test]
    fn conflicts_redirects_and_raw_files() {
        let (base, log) = serve(|line| {
            if line.starts_with("POST /api/v1/user/repos") {
                ("409 Conflict", r#"{"message":"exists"}"#.to_string())
            } else if line.starts_with("GET /api/v1/user ") {
                ("302 Found", String::new())
            } else if line.starts_with(
                "GET /api/v1/repos/alice/avatar/raw/.vcc-git-sync/project.json?ref=main",
            ) {
                ("200 OK", "{\"v\":1}".to_string())
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        assert_eq!(client.create_repo("avatar").unwrap(), CreateOutcome::Exists);
        let err = client.login().unwrap_err().to_string();
        assert!(err.contains("転送"), "{err}");
        let repo: ServerRepo = serde_json::from_str::<ApiRepo>(REPO).unwrap().into();
        assert_eq!(client.project_file(&repo).unwrap().unwrap(), b"{\"v\":1}");
        let mut other = repo.clone();
        other.name = "other".to_string();
        assert!(client.project_file(&other).unwrap().is_none());
        // The redirect was not followed: no request reached another host.
        assert_eq!(log.lock().unwrap().len(), 4);
    }

    #[test]
    fn protecting_main_sends_the_rule_and_treats_an_existing_one_as_success() {
        let repo: ServerRepo = serde_json::from_str::<ApiRepo>(REPO).unwrap().into();
        let (base, log) = serve(|line| {
            if line.starts_with("POST /api/v1/repos/alice/avatar/branch_protections ") {
                ("201 Created", r#"{"rule_name":"main"}"#.to_string())
            } else if line.starts_with("GET /api/v1/repos/alice/avatar/branch_protections ") {
                (
                    "200 OK",
                    r#"[{"branch_name":"main","rule_name":"main"}]"#.to_string(),
                )
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        assert_eq!(client.protect_main(&repo).unwrap(), Protection::Applied);
        assert!(client.main_protected(&repo).unwrap());
        let posted = log.lock().unwrap()[0].clone();
        assert!(posted.contains(r#""rule_name":"main""#), "{posted}");
        assert!(posted.contains(r#""enable_push":true"#), "{posted}");
        assert!(posted.contains(r#""apply_to_admins":true"#), "{posted}");

        let (base, _) = serve(|line| {
            if line.starts_with("POST") {
                (
                    "403 Forbidden",
                    r#"{"message":"Branch protection already exist"}"#.to_string(),
                )
            } else {
                ("200 OK", r#"[{"rule_name":"other"}]"#.to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        assert_eq!(
            client.protect_main(&repo).unwrap(),
            Protection::AlreadyProtected
        );
        assert!(!client.main_protected(&repo).unwrap());

        let (base, _) = serve(|line| {
            if line.starts_with("POST") {
                (
                    "403 Forbidden",
                    r#"{"message":"token does not have at least one of required scope(s): [write:repository]"}"#.to_string(),
                )
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let err = client.protect_main(&repo).unwrap_err().to_string();
        assert!(err.contains("403"), "{err}");
        let err = client.main_protected(&repo).unwrap_err().to_string();
        assert!(err.contains("404"), "{err}");
    }

    #[test]
    fn a_local_server_protects_main_with_an_update_hook() {
        let root =
            std::env::temp_dir().join(format!("vcc-git-sync-local-protect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = LocalServer::new(&root).unwrap();
        let CreateOutcome::Created(repo) = server.create_repo("avatar").unwrap() else {
            panic!("not created");
        };
        assert!(!server.main_protected(&repo).unwrap());
        assert_eq!(server.protect_main(&repo).unwrap(), Protection::Applied);
        assert_eq!(
            server.protect_main(&repo).unwrap(),
            Protection::AlreadyProtected
        );
        assert!(server.main_protected(&repo).unwrap());

        let work = root.join("work");
        let git = |args: &[&str]| {
            crate::process::command("git")
                .current_dir(&work)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(args)
                .output()
                .unwrap()
        };
        std::fs::create_dir_all(&work).unwrap();
        assert!(git(&["init", "-q", "-b", "main"]).status.success());
        assert!(git(&["remote", "add", "origin", &repo.clone_url])
            .status
            .success());
        assert!(git(&["commit", "-q", "--allow-empty", "-m", "a"])
            .status
            .success());
        assert!(git(&["push", "-q", "origin", "main"]).status.success());
        assert!(git(&["commit", "-q", "--allow-empty", "-m", "b"])
            .status
            .success());
        assert!(
            git(&["push", "-q", "origin", "main"]).status.success(),
            "fast-forward passes"
        );
        // The lock ref is not covered: a parentless replacement passes.
        assert!(git(&["checkout", "-q", "--orphan", "lock"])
            .status
            .success());
        assert!(git(&["commit", "-q", "--allow-empty", "-m", "l1"])
            .status
            .success());
        assert!(
            git(&["push", "-q", "origin", "HEAD:refs/vcc-git-sync/lock"])
                .status
                .success()
        );
        assert!(
            git(&["commit", "-q", "--amend", "--allow-empty", "-m", "l2"])
                .status
                .success()
        );
        assert!(git(&[
            "push",
            "-q",
            "--force",
            "origin",
            "HEAD:refs/vcc-git-sync/lock"
        ])
        .status
        .success());
        // A force push and a deletion of main are refused.
        assert!(git(&["checkout", "-q", "main"]).status.success());
        assert!(git(&["reset", "-q", "--hard", "HEAD~1"]).status.success());
        let forced = git(&["push", "--force", "origin", "main"]);
        assert!(!forced.status.success());
        assert!(String::from_utf8_lossy(&forced.stderr).contains("protected from force push"));
        let deleted = git(&["push", "origin", ":refs/heads/main"]);
        assert!(!deleted.status.success());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn version_and_search(line: &str) -> Option<(&'static str, String)> {
        if line.starts_with("GET /api/v1/version ") {
            Some(("200 OK", r#"{"version":"15.0.12"}"#.to_string()))
        } else if line.starts_with("GET /api/v1/repos/search") {
            Some(("200 OK", r#"{"ok":true,"data":[]}"#.to_string()))
        } else if line.starts_with("GET /api/v1/repos/alice/vcc-git-sync-permission-check-") {
            Some(("404 Not Found", "{}".to_string()))
        } else {
            None
        }
    }

    #[test]
    fn the_access_check_finds_a_full_token_without_writing() {
        let (base, log) = serve(|line| {
            if let Some(reply) = version_and_search(line) {
                reply
            } else if line.starts_with("GET /api/v1/user ") {
                ("200 OK", r#"{"login":"alice"}"#.to_string())
            } else if line.starts_with("POST /api/v1/user/repos ") {
                (
                    "422 Unprocessable Entity",
                    r#"{"message":"[Name]: Required"}"#.to_string(),
                )
            } else {
                ("500 Internal Server Error", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.login.as_deref(), Some("alice"));
        assert_eq!(report.can_create_repository, Some(true));
        assert_eq!(report.can_write_repository, Some(true));
        // The only write-shaped request is a create with no name.
        let log = log.lock().unwrap();
        let posts: Vec<_> = log.iter().filter(|r| r.starts_with("POST")).collect();
        assert_eq!(posts.len(), 1, "{log:?}");
        assert!(posts[0].ends_with("{}"), "{}", posts[0]);
    }

    #[test]
    fn the_access_check_names_the_missing_scopes() {
        // write:repository only: no read:user, so no write:user.
        let (base, log) = serve(|line| {
            if let Some(reply) = version_and_search(line) {
                reply
            } else if line.starts_with("GET /api/v1/user ") {
                (
                    "403 Forbidden",
                    r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#.to_string(),
                )
            } else if line.starts_with("POST /api/v1/repos/alice/vcc-git-sync-permission-check-") {
                ("404 Not Found", "{}".to_string())
            } else {
                ("500 Internal Server Error", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.token_valid, Some(true));
        assert_eq!(report.can_create_repository, Some(false));
        assert_eq!(report.can_write_repository, Some(true));
        assert_eq!(report.problems.len(), 1, "{report:?}");
        assert!(report.problems[0].contains("user の読み書きの権限がありません"));
        assert!(report.problems[0].contains("設定 → アプリケーション"));
        assert!(!log
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST /api/v1/user/repos")));

        // Read-only scopes: neither creating nor writing.
        let (base, _) = serve(|line| {
            if let Some(reply) = version_and_search(line) {
                reply
            } else if line.starts_with("GET /api/v1/user ") {
                ("200 OK", r#"{"login":"alice"}"#.to_string())
            } else if line.starts_with("POST /api/v1/user/repos ") {
                (
                    "403 Forbidden",
                    r#"{"message":"token does not have at least one of required scope(s): [write:user]"}"#.to_string(),
                )
            } else if line.starts_with("POST /api/v1/repos/alice/vcc-git-sync-permission-check-") {
                (
                    "403 Forbidden",
                    r#"{"message":"token does not have at least one of required scope(s): [write:repository]"}"#.to_string(),
                )
            } else {
                ("500 Internal Server Error", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.can_create_repository, Some(false));
        assert_eq!(report.can_write_repository, Some(false));
        let all = report.problems.join("\n");
        assert!(all.contains("user の読み書き"), "{all}");
        assert!(all.contains("repository の読み書き"), "{all}");
    }

    #[test]
    fn the_access_check_reports_a_bad_token_another_owner_and_a_wrong_url() {
        let (base, _) = serve(|_| {
            (
                "401 Unauthorized",
                r#"{"message":"access token does not exist"}"#.to_string(),
            )
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.token_valid, Some(false));
        assert!(report.problems[0].contains("無効"), "{report:?}");
        assert!(!report.problems[0].contains("SECRET"));

        let (base, _) = serve(|line| {
            if let Some(reply) = version_and_search(line) {
                reply
            } else if line.starts_with("GET /api/v1/user ") {
                ("200 OK", r#"{"login":"vcc"}"#.to_string())
            } else if line.starts_with("POST /api/v1/user/repos ") {
                ("422 Unprocessable Entity", "{}".to_string())
            } else {
                ("500 Internal Server Error", "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert!(report.problems[0].contains("「vcc」"), "{report:?}");

        let (base, _) = serve(|_| ("404 Not Found", "<html></html>".to_string()));
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert!(report.reachable);
        assert!(
            report.problems[0].contains("Forgejo の API が見つかりません"),
            "{report:?}"
        );

        let client = ForgejoClient::new(
            "http://127.0.0.1:1/",
            Secret::new("alice", "tok-SECRET-123"),
        )
        .unwrap();
        let report = client.check_access("alice");
        assert!(!report.reachable);
        assert!(report.problems[0].contains("届きません"), "{report:?}");
    }

    #[test]
    fn an_unreachable_server_is_offline() {
        let client = ForgejoClient::new(
            "http://127.0.0.1:1/",
            Secret::new("alice", "tok-SECRET-123"),
        )
        .unwrap();
        let err = client.login().unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err}");
        assert!(!err.to_string().contains("SECRET"));
    }

    #[test]
    fn renamed_repo_redirect_on_same_server_is_treated_as_free_without_following() {
        let (other_base, other_log) = serve(|_| ("200 OK", REPO.to_string()));
        let other_target = format!("{other_base}api/v1/repos/alice/MyWorld-old");
        let (base, log) = serve_with_location(move |line, base| {
            if line.starts_with("GET /api/v1/repos/alice/MyWorld ") {
                (
                    "301 Moved Permanently",
                    Some("/api/v1/repos/alice/MyWorld-old".to_string()),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/Abs302 ") {
                (
                    "302 Found",
                    Some(format!("{base}api/v1/repos/alice/Abs302-old")),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/Abs307 ") {
                (
                    "307 Temporary Redirect",
                    Some("/api/v1/repos/bob/Abs307".to_string()),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/Abs308 ") {
                (
                    "308 Permanent Redirect",
                    Some(format!("{base}api/v1/repos/alice/Abs308-renamed")),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/OtherHost ") {
                (
                    "301 Moved Permanently",
                    Some(
                        "http://forgejo.example.test/api/v1/repos/alice/OtherHost-old".to_string(),
                    ),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/OtherPort ") {
                (
                    "301 Moved Permanently",
                    Some(other_target.clone()),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/HttpsShift ") {
                (
                    "301 Moved Permanently",
                    Some(
                        base.replacen("http://", "https://", 1)
                            + "api/v1/repos/alice/HttpsShift-old",
                    ),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/NotApi ") {
                (
                    "301 Moved Permanently",
                    Some("/alice/NotApi-old".to_string()),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/SameCase ") {
                (
                    "301 Moved Permanently",
                    Some("/api/v1/repos/alice/samecase".to_string()),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/NoLocation ") {
                ("301 Moved Permanently", None, String::new())
            } else if line.starts_with("GET /api/v1/repos/alice/ProtoRel ") {
                (
                    "301 Moved Permanently",
                    Some("//forgejo.example.test/api/v1/repos/alice/ProtoRel-old".to_string()),
                    String::new(),
                )
            } else if line.starts_with("GET /api/v1/repos/alice/Status303 ") {
                (
                    "303 See Other",
                    Some("/api/v1/repos/alice/Status303-old".to_string()),
                    String::new(),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();

        // (a) Same-server redirects to another owner/repo API path are treated as free.
        assert!(client.get_repo("alice", "MyWorld").unwrap().is_none());
        assert!(client.get_repo("alice", "Abs302").unwrap().is_none());
        assert!(client.get_repo("alice", "Abs307").unwrap().is_none());
        assert!(client.get_repo("alice", "Abs308").unwrap().is_none());

        // (b) Other redirects still stop with the URL error.
        for name in [
            "OtherHost",
            "OtherPort",
            "HttpsShift",
            "NotApi",
            "SameCase",
            "NoLocation",
            "ProtoRel",
            "Status303",
        ] {
            let err = client.get_repo("alice", name).unwrap_err().to_string();
            assert!(
                err.contains("転送") && err.contains("URL を確認してください"),
                "{name}: {err}"
            );
            assert!(!err.contains("tok-SECRET-123"), "{name}: {err}");
        }

        // (c) Redirects were never followed: neither the same-server new path
        // nor the second server received any request or token.
        assert!(other_log.lock().unwrap().is_empty());
        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 12, "{seen:?}");
        assert!(seen
            .iter()
            .all(|req| !req.lines().next().unwrap().contains("-old")
                && !req.lines().next().unwrap().contains("-renamed")
                && !req.lines().next().unwrap().contains("/bob/")));
    }

    #[test]
    fn renamed_repo_location_checks_scheme_host_port_prefix_and_shape() {
        assert!(is_renamed_repo_location(
            "https://forgejo.example.test/",
            "/api/v1/repos/alice/MyWorld-old",
            "alice",
            "MyWorld",
        ));
        assert!(is_renamed_repo_location(
            "https://forgejo.example.test/",
            "https://forgejo.example.test:443/api/v1/repos/alice/MyWorld-old",
            "alice",
            "MyWorld",
        ));
        assert!(is_renamed_repo_location(
            "https://forgejo.example.test/sub/",
            "/sub/api/v1/repos/alice/MyWorld-old",
            "alice",
            "MyWorld",
        ));
        assert!(!is_renamed_repo_location(
            "https://forgejo.example.test/sub/",
            "/api/v1/repos/alice/MyWorld-old",
            "alice",
            "MyWorld",
        ));
        assert!(!is_renamed_repo_location(
            "https://forgejo.example.test/",
            "http://forgejo.example.test/api/v1/repos/alice/MyWorld-old",
            "alice",
            "MyWorld",
        ));
        assert!(!is_renamed_repo_location(
            "https://forgejo.example.test/",
            "/api/v1/repos/alice/MyWorld-old/branches",
            "alice",
            "MyWorld",
        ));
        assert!(!is_renamed_repo_location(
            "https://forgejo.example.test/",
            "/api/v1/repos/alice/MyWorld?x=1",
            "alice",
            "MyWorld",
        ));
        assert!(!is_renamed_repo_location(
            "https://forgejo.example.test/",
            "api/v1/repos/alice/MyWorld-old",
            "alice",
            "MyWorld",
        ));
    }

    #[test]
    fn root_url_check_handles_match_host_port_scheme_subpath_403_unknown_and_no_token_leak() {
        // Helper for a full-scope server where `GET /api/v1/user` returns `html_url`.
        let make_user_server = |html_url_fn: fn(&str) -> String| {
            serve_with_location(move |line, base| {
                if let Some((status, body)) = version_and_search(line) {
                    (status, None, body)
                } else if line.starts_with("GET /api/v1/user ") {
                    let html = html_url_fn(base);
                    (
                        "200 OK",
                        None,
                        format!(r#"{{"login":"alice","html_url":"{html}"}}"#),
                    )
                } else if line.starts_with("POST /api/v1/user/repos ") {
                    (
                        "422 Unprocessable Entity",
                        None,
                        r#"{"message":"[Name]: Required"}"#.to_string(),
                    )
                } else {
                    ("404 Not Found", None, "{}".to_string())
                }
            })
        };

        // (a) Match via GET /api/v1/user html_url (no extra openid request needed).
        let (base, log) = make_user_server(|base| format!("{base}alice"));
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.root_url_status, RootUrlStatus::Ok);
        assert_eq!(report.server_root_url.as_deref(), Some(base.as_str()));
        assert!(report.notes.is_empty(), "{report:?}");
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("openid-configuration")),
            "openid fallback is skipped when /user already gave html_url"
        );
        // Also via ServerApi::login + root_url_check.
        assert_eq!(client.login().unwrap(), "alice");
        assert_eq!(client.root_url_check().status, RootUrlStatus::Ok);

        // (b) Host mismatch.
        let (base, _) = make_user_server(|_| "http://192.168.1.20:3000/alice".to_string());
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.token_valid, Some(true));
        assert_eq!(report.root_url_status, RootUrlStatus::Mismatch);
        assert_eq!(
            report.server_root_url.as_deref(),
            Some("http://192.168.1.20:3000/")
        );
        assert!(report
            .problems
            .iter()
            .any(|p| p.contains("http://192.168.1.20:3000/")
                && p.contains(&base)
                && p.contains("FORGEJO_ROOT_URL")));

        // (c) Port mismatch (same host 127.0.0.1, different port).
        let (base, _) = make_user_server(|_| "http://127.0.0.1:3000/alice".to_string());
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Mismatch);
        assert_eq!(
            report.server_root_url.as_deref(),
            Some("http://127.0.0.1:3000/")
        );

        // (d) http vs https mismatch.
        let (base, _) =
            make_user_server(|base| format!("{}alice", base.replacen("http://", "https://", 1)));
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Mismatch);
        assert!(report
            .server_root_url
            .as_deref()
            .is_some_and(|u| u.starts_with("https://")));

        // (e) Subpath: matching subpath passes; missing or different subpath mismatches.
        let (base, _) = serve_with_location(|line, base| {
            if line.starts_with("GET /forgejo/api/v1/version ") {
                ("200 OK", None, r#"{"version":"15.0.12"}"#.to_string())
            } else if line.starts_with("GET /forgejo/api/v1/user ") {
                (
                    "200 OK",
                    None,
                    format!(r#"{{"login":"alice","html_url":"{base}forgejo/alice"}}"#),
                )
            } else if line.starts_with("GET /forgejo/api/v1/repos/search") {
                ("200 OK", None, r#"{"ok":true,"data":[]}"#.to_string())
            } else if line.starts_with("POST /forgejo/api/v1/user/repos ") {
                (
                    "422 Unprocessable Entity",
                    None,
                    r#"{"message":"[Name]: Required"}"#.to_string(),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let sub_base = format!("{base}forgejo/");
        let client = ForgejoClient::new(&sub_base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.root_url_status, RootUrlStatus::Ok);
        assert_eq!(report.server_root_url.as_deref(), Some(sub_base.as_str()));

        let (base, _) = serve_with_location(|line, base| {
            if line.starts_with("GET /forgejo/api/v1/version ") {
                ("200 OK", None, r#"{"version":"15.0.12"}"#.to_string())
            } else if line.starts_with("GET /forgejo/api/v1/user ") {
                // Server thinks ROOT_URL has no `/forgejo/` subpath.
                (
                    "200 OK",
                    None,
                    format!(r#"{{"login":"alice","html_url":"{base}alice"}}"#),
                )
            } else if line.starts_with("GET /forgejo/api/v1/repos/search") {
                ("200 OK", None, r#"{"ok":true,"data":[]}"#.to_string())
            } else if line.starts_with("POST /forgejo/api/v1/user/repos ") {
                (
                    "422 Unprocessable Entity",
                    None,
                    r#"{"message":"[Name]: Required"}"#.to_string(),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let sub_base = format!("{base}forgejo/");
        let client = ForgejoClient::new(&sub_base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Mismatch);
        assert_eq!(report.server_root_url.as_deref(), Some(base.as_str()));

        // (f) 403 (no read:user): read ROOT_URL from the error JSON's `url` field.
        let (base, log) = serve_with_location(|line, base| {
            if let Some((status, body)) = version_and_search(line) {
                (status, None, body)
            } else if line.starts_with("GET /api/v1/user ") {
                (
                    "403 Forbidden",
                    None,
                    format!(
                        r#"{{"message":"token does not have at least one of required scope(s): [read:user]","url":"{base}api/swagger"}}"#
                    ),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Ok);
        assert_eq!(report.server_root_url.as_deref(), Some(base.as_str()));
        assert!(!log
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("openid-configuration")));

        let (base, _) = serve_with_location(|line, _| {
            if let Some((status, body)) = version_and_search(line) {
                (status, None, body)
            } else if line.starts_with("GET /api/v1/user ") {
                (
                    "403 Forbidden",
                    None,
                    r#"{"message":"token does not have at least one of required scope(s): [read:user]","url":"http://100.64.0.10:3000/api/swagger"}"#.to_string(),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Mismatch);
        assert_eq!(
            report.server_root_url.as_deref(),
            Some("http://100.64.0.10:3000/")
        );
        assert!(report
            .problems
            .iter()
            .any(|p| p.contains("http://100.64.0.10:3000/") && p.contains(&base)));

        // (g) Unreadable from anywhere (no html_url, no swagger url, openid returns 404).
        let (base, _) = serve_with_location(|line, _| {
            if let Some((status, body)) = version_and_search(line) {
                (status, None, body)
            } else if line.starts_with("GET /api/v1/user ") {
                ("200 OK", None, r#"{"login":"alice"}"#.to_string())
            } else if line.starts_with("POST /api/v1/user/repos ") {
                (
                    "422 Unprocessable Entity",
                    None,
                    r#"{"message":"[Name]: Required"}"#.to_string(),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.root_url_status, RootUrlStatus::Unknown);
        assert_eq!(report.server_root_url, None);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("確かめられませんでした")));

        // (h) Auxiliary openid-configuration sends NO token and never follows redirects.
        let (other_base, other_log) = serve(|_| ("200 OK", r#"{"issuer":"http://evil/"}"#.into()));
        let redirect_target = format!("{other_base}.well-known/openid-configuration");
        let (base, log) = serve_with_location(move |line, _| {
            if let Some((status, body)) = version_and_search(line) {
                (status, None, body)
            } else if line.starts_with("GET /api/v1/user ") {
                ("200 OK", None, r#"{"login":"alice"}"#.to_string())
            } else if line.starts_with("POST /api/v1/user/repos ") {
                (
                    "422 Unprocessable Entity",
                    None,
                    r#"{"message":"[Name]: Required"}"#.to_string(),
                )
            } else if line.starts_with("GET /.well-known/openid-configuration ") {
                ("302 Found", Some(redirect_target.clone()), String::new())
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Unknown);
        assert!(
            other_log.lock().unwrap().is_empty(),
            "redirect from openid-configuration must never be followed"
        );
        let seen = log.lock().unwrap();
        let openid_req = seen
            .iter()
            .find(|r| r.starts_with("GET /.well-known/openid-configuration "))
            .expect("openid fallback should be queried once");
        assert!(
            !openid_req.to_ascii_lowercase().contains("authorization:"),
            "openid-configuration must not carry Authorization header: {openid_req}"
        );
        assert!(
            !openid_req.contains("SECRET")
                && !openid_req.contains(&base64(b"alice:tok-SECRET-123")),
            "openid-configuration must not carry token: {openid_req}"
        );

        // And when openid-configuration returns 200 with issuer, it is read without sending the token.
        let (base, log) = serve_with_location(|line, _| {
            if let Some((status, body)) = version_and_search(line) {
                (status, None, body)
            } else if line.starts_with("GET /api/v1/user ") {
                ("200 OK", None, r#"{"login":"alice"}"#.to_string())
            } else if line.starts_with("POST /api/v1/user/repos ") {
                (
                    "422 Unprocessable Entity",
                    None,
                    r#"{"message":"[Name]: Required"}"#.to_string(),
                )
            } else if line.starts_with("GET /.well-known/openid-configuration ") {
                (
                    "200 OK",
                    None,
                    r#"{"issuer":"http://192.168.1.20:3000/"}"#.to_string(),
                )
            } else {
                ("404 Not Found", None, "{}".to_string())
            }
        });
        let client = ForgejoClient::new(&base, Secret::new("alice", "tok-SECRET-123")).unwrap();
        let report = client.check_access("alice");
        assert_eq!(report.root_url_status, RootUrlStatus::Mismatch);
        assert_eq!(
            report.server_root_url.as_deref(),
            Some("http://192.168.1.20:3000/")
        );
        let seen = log.lock().unwrap();
        let openid_req = seen
            .iter()
            .find(|r| r.starts_with("GET /.well-known/openid-configuration "))
            .unwrap();
        assert!(!openid_req.to_ascii_lowercase().contains("authorization:"));
    }

    #[test]
    fn secret_never_prints() {
        let secret = Secret::new("alice", "super-secret-token");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        let client = ForgejoClient::new("https://forgejo.example", secret).unwrap();
        assert!(!format!("{client:?}").contains("super-secret"));
    }

    #[test]
    fn https_client_initializes_and_runs_configured_tls_backend() {
        use std::io::{Read, Write};

        let client = ForgejoClient::new(
            "https://forgejo.example.test/",
            Secret::new("alice", "tok-SECRET-123"),
        )
        .unwrap();
        assert_eq!(client.transport(), Transport::Https);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut first = [0u8; 1];
            let read_ok = stream.read_exact(&mut first).is_ok();
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
            (read_ok, first[0])
        });

        let client = ForgejoClient::new(
            &format!("https://127.0.0.1:{port}/"),
            Secret::new("alice", "tok-SECRET-123"),
        )
        .unwrap();
        let err = client.login().unwrap_err();
        let (read_ok, first_byte) = handle.join().unwrap();

        assert!(read_ok, "expected TLS ClientHello byte from client");
        assert_eq!(first_byte, 0x16, "expected TLS handshake record (0x16)");
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
        let text = err.to_string();
        assert!(!text.contains("no TLS backend is configured"), "{text}");
        assert!(!text.contains("tok-SECRET-123"), "{text}");
        assert!(!text.contains(&base64(b"alice:tok-SECRET-123")), "{text}");
        #[cfg(feature = "native-tls")]
        assert!(text.contains("native_tls"), "{text}");
        #[cfg(not(feature = "native-tls"))]
        assert!(text.contains("tls connection init failed"), "{text}");
    }
}
