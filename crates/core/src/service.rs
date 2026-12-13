// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The resident app's service layer (M3b IPC).
//!
//! Everything the Tauri commands do lives here so it can be tested without a
//! window: start and stop the sync hub for the projects whose switch is on,
//! keep a log of notices, open the conflict screen, register the token, and
//! turn start-at-login on or off. The Tauri side only forwards calls and
//! shows results.
//!
//! Only the projects that the registry reports as enabled, present, with a
//! ready `main`/`origin`, and either marked sandbox copies or real projects
//! where the user started sync in place, are started. Any other real project
//! never gets a syncer, whatever the config file says.
//!
//! M4 adds onboarding from the switch (DESIGN §10A.4): the confirmation
//! plan, the import of a sandbox, "copy, then import" for a real ALCOM
//! folder, stopping a half-made import, list ② from the server, and the
//! clone of a project that is only on the server. The switch is recorded
//! only after an import or a restore has finished. Since 2026-12-02 a real
//! ALCOM folder can also be started in place ([`AppService::onboard_in_place`],
//! DESIGN §22).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::autostart::Autostart;
use crate::autosync::{
    AnnouncedNotices, AutoSettings, HubHandle, NoticeKind, NoticeSink, OptionsFactory,
    ProjectStatus, RetractSink, SessionTiming, SyncHub, SyncNotice,
};
use crate::conflict::{self, Choice, ConflictView};
use crate::connection::ConnectionString;
use crate::credentials::CredentialStore;
use crate::engine::{
    Engine, EngineOptions, EngineReport, RecoverChoice, SessionLock, PACKAGES_UNREADABLE,
};
use crate::error::{Error, Result};
use crate::forgejo::{
    normalize_passphrase, pair_token_name, same_remote, server_base, AccessReport, ForgejoClient,
    Secret, ServerApi, DEFAULT_OWNER, PAIR_ACCOUNT,
};
use crate::git_ops::{unity_lockfile_present, UnityProbe};
use crate::identity::default_host;
use crate::identity::identity_for;
use crate::onboard::{
    self, check_new_folder, clone_project_with_progress, copy_for_onboarding_with_progress,
    list_server_projects, prepare_with_choices, CloneReport, CloneRequest, CloneToken,
    LocalProject, OnboardChoices, OnboardPlan, OnboardReport, OnboardRequest, ServerListing,
};
use crate::pathsafe::same_path;
use crate::progress::{OperationGuard, ProgressContext, ProgressSink};
use crate::redact::remote_has_userinfo;
use crate::registry::{
    add_manual, list_registry, set_enabled, ProjectRow, RegistryOptions, TraySummary,
};
use crate::transport::{site_key, token_transport, Transport, UNENCRYPTED_NOTICE};
use crate::unity::{ProcessLister, SystemClock, UnityDetector, UnityMonitor};

mod switch;
pub use switch::{
    spawn_off_retry_loop, spawn_off_retry_loop_until, OffRetry, SwitchOffReport, SwitchOnReport,
};
mod names;
mod restore;
pub use names::REPAIR_NAMES;

/// Adjusts the engine options the service builds. Tests use it to point
/// `vrc-get` at nothing and drop the disk margin.
pub type Tuner = Arc<dyn Fn(EngineOptions) -> EngineOptions + Send + Sync>;

/// Opens the Forgejo API for a server URL and an optional user name. The
/// app reads the secret from the OS store; tests hand in a fake server.
pub type ApiFactory = Arc<dyn Fn(&str, Option<&str>) -> Result<Box<dyn ServerApi>> + Send + Sync>;

/// Checks a server URL, user name, and token before the token is stored
/// (base URL, user, token, plain-http allow list). The app asks Forgejo;
/// tests hand in a fake.
pub type AccessChecker = Arc<dyn Fn(&str, &str, &str, &[String]) -> AccessReport + Send + Sync>;

/// The confirmation screen for one row (§10A.4 A, "copy, then import", or
/// "start sync here").
#[derive(Debug, Clone, Serialize)]
pub struct PlanView {
    /// `onboard`, `copy`, or `retry`, from the row, or `in-place` when the
    /// screen was asked for "この場所で同期を始める".
    pub mode: String,
    pub plan: OnboardPlan,
    /// For `copy`: where the copy goes unless the user changes it. For a
    /// taken name: where the server side would be cloned.
    pub suggested_dest: String,
    pub server_url: String,
}

/// List ② with what the clone screen needs.
#[derive(Debug, Clone, Serialize)]
pub struct ServerView {
    pub server_url: String,
    pub clone_root: String,
    #[serde(flatten)]
    pub listing: ServerListing,
}

/// A clone and whether the switch was turned on (only after a full restore).
#[derive(Debug, Clone, Serialize)]
pub struct CloneOutcome {
    #[serde(flatten)]
    pub report: CloneReport,
    pub enabled: bool,
    pub registry_note: Option<String>,
}

const LOG_LIMIT: usize = 200;

/// Default for [`AppService::with_engine_wait`]. A worker pull of a large
/// project can take a while; after this the screen asks to try again.
const ENGINE_WAIT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StoredNotice {
    pub id: u64,
    #[serde(flatten)]
    pub notice: SyncNotice,
}

#[derive(Default)]
struct NoticeLog {
    next: u64,
    items: Vec<StoredNotice>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TokenState {
    pub server_url: String,
    pub username: String,
    pub registered: bool,
    /// The server already has a credential without a token from this screen,
    /// for example a browser sign-in. Sync uses it; no token is needed.
    pub signed_in: bool,
    /// `Ok` text or the reason a token could not be kept. The token is never shown.
    pub helper_problem: Option<String>,
    /// `https`, `lan-http` (plain http on the LAN or a VPN), `allowed-http`
    /// (plain http the user allowed for this server), or empty when no URL
    /// is saved or plain http is not allowed there.
    pub transport: String,
    /// Shown while the server is plain http (DESIGN §22 2026-12-02).
    pub unencrypted_note: Option<String>,
    /// The saved server is in `plain_http_allowed`.
    pub plain_http_allowed: bool,
    /// What the registration found out (only in the answer to a register).
    pub check: Option<AccessReport>,
}

/// What [`AppService::pair`] did: the state after registering, and the name
/// of the token it created on the server (not secret).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PairOutcome {
    #[serde(flatten)]
    pub state: TokenState,
    pub token_name: String,
}

pub struct AppService {
    registry: RegistryOptions,
    credentials: CredentialStore,
    tuner: Option<Tuner>,
    exe: PathBuf,
    log: Arc<Mutex<NoticeLog>>,
    /// Called for every new notice, after it is logged. The app shows an OS notification here.
    on_notice: Option<NoticeSink>,
    /// Called for every real-time sync progress update.
    on_progress: Option<ProgressSink>,
    hub: Mutex<Option<HubHandle>>,
    unity: Arc<UnityDetector>,
    applying: Mutex<()>,
    onboarding: Mutex<()>,
    registry_lock: Mutex<()>,
    api: Option<ApiFactory>,
    checker: Option<AccessChecker>,
    /// One launch or open-unsynced recovery at a time (§10.1, §4.4).
    row_action: Mutex<()>,
    /// How long a launch or recovery waits for the sync worker (or the CLI)
    /// to let go of the engine lock before giving up.
    engine_wait: Duration,
    /// One switch-off, switch-on, at a time (DESIGN §10A.5).
    switching: Mutex<()>,
    /// Previous statuses kept visible while [`Self::start`] swaps the hub
    /// (e.g. after saving settings), so the UI does not flash "停止中".
    restarting_statuses: Mutex<Vec<ProjectStatus>>,
    /// What each project's syncer said last, kept across hub restarts so a
    /// restart does not say it again (DESIGN §22, 2026-12-04).
    announced: AnnouncedNotices,
    /// Session lock and wait-launch intervals (tests shorten them).
    timing: SessionTiming,
}

impl AppService {
    pub fn new(registry: RegistryOptions, exe: PathBuf) -> Self {
        Self {
            registry,
            credentials: CredentialStore::default(),
            tuner: None,
            exe,
            log: Arc::default(),
            on_notice: None,
            on_progress: None,
            hub: Mutex::new(None),
            unity: Arc::new(UnityDetector::system()),
            applying: Mutex::new(()),
            onboarding: Mutex::new(()),
            registry_lock: Mutex::new(()),
            api: None,
            checker: None,
            row_action: Mutex::new(()),
            engine_wait: ENGINE_WAIT,
            switching: Mutex::new(()),
            restarting_statuses: Mutex::new(Vec::new()),
            announced: AnnouncedNotices::new(),
            timing: SessionTiming::default(),
        }
    }

    /// Replaces the session lock and wait-launch intervals.
    pub fn with_session_timing(mut self, timing: SessionTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Replaces how long a launch or recovery waits for the engine lock.
    pub fn with_engine_wait(mut self, wait: Duration) -> Self {
        self.engine_wait = wait;
        self
    }

    /// Serializes every read/modify/write of `config.toml` (switches, manual
    /// rows, onboarding and clone). It is held only around the write, never
    /// across a copy, a push, or a clone, so the list stays responsive.
    pub fn registry_lock(&self) -> &Mutex<()> {
        &self.registry_lock
    }

    fn unity_probe(&self, path: &Path) -> Option<UnityProbe> {
        UnityMonitor::new(self.unity.clone(), path)
            .ok()
            .map(|monitor| monitor.probe())
    }

    /// Replaces how the Forgejo API is opened (tests use a fake server).
    pub fn with_api_factory(mut self, factory: ApiFactory) -> Self {
        self.api = Some(factory);
        self
    }

    /// Replaces how a token is checked before it is stored (tests).
    pub fn with_access_checker(mut self, checker: AccessChecker) -> Self {
        self.checker = Some(checker);
        self
    }

    pub fn with_credentials(mut self, store: CredentialStore) -> Self {
        self.credentials = store;
        self
    }

    pub fn with_tuner(mut self, tuner: Tuner) -> Self {
        self.tuner = Some(tuner);
        self
    }

    /// Replaces the process lister (tests use a fake one).
    pub fn with_unity_lister(mut self, lister: Arc<dyn ProcessLister>) -> Self {
        self.unity = Arc::new(UnityDetector::new(lister, Arc::new(SystemClock::default())));
        self
    }

    /// Called for every new notice, after it is logged. The app shows an OS notification here.
    pub fn with_notice_hook(mut self, hook: NoticeSink) -> Self {
        self.on_notice = Some(hook);
        self
    }

    /// Called for every real-time sync progress update (manual foreground and
    /// background autosync operations).
    pub fn with_progress_hook(mut self, hook: ProgressSink) -> Self {
        self.on_progress = Some(hook);
        self
    }

    pub(crate) fn progress_context(
        &self,
        operation: &str,
        project: Option<&Path>,
    ) -> Option<ProgressContext> {
        self.on_progress.as_ref().map(|hook| {
            let mut ctx = ProgressContext::new(operation, Arc::clone(hook));
            if let Some(path) = project {
                ctx = ctx.with_project(path.display().to_string());
            }
            ctx
        })
    }

    pub fn registry_options(&self) -> &RegistryOptions {
        &self.registry
    }

    pub fn settings(&self) -> AutoSettings {
        AutoSettings::load(&self.registry.config_path)
    }

    /// Saved now, used at the next [`Self::start`]. The hub is restarted so it takes effect at once.
    pub fn save_settings(&self, settings: &AutoSettings) -> Result<()> {
        settings.save(&self.registry.config_path)?;
        if self.is_running() {
            self.start()?;
        }
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.hub.lock().map(|hub| hub.is_some()).unwrap_or(false)
    }

    /// (Re)start the worker for the projects that are on.
    pub fn start(&self) -> Result<()> {
        let previous = self.statuses();
        if let Ok(mut fallback) = self.restarting_statuses.lock() {
            *fallback = previous;
        }
        let started = (|| -> Result<()> {
            self.stop();
            let tuner = self.tuner.clone();
            let unity = self.unity.clone();
            let factory: OptionsFactory = Arc::new(move |path: &Path| {
                let remote = origin_of(path)?;
                engine_options(path, &remote, &unity, tuner.as_ref())
            });
            let log = self.log.clone();
            let hook = self.on_notice.clone();
            let sink: NoticeSink = Arc::new(move |notice| {
                record(&log, notice.clone());
                if let Some(hook) = &hook {
                    hook(notice);
                }
            });
            let retract_log = self.log.clone();
            let retract: RetractSink = Arc::new(move |path: &str, key: &str| {
                if let Ok(mut log) = retract_log.lock() {
                    log.items.retain(|item| {
                        !(item.notice.kind == NoticeKind::PeerConflict
                            && item.notice.path == path
                            && item.notice.key == key)
                    });
                }
            });
            let paths = self.eligible()?;
            let mut hub = SyncHub::new(self.settings(), factory, sink)
                .with_timing(self.timing)
                .with_announced(self.announced.clone())
                .with_retract(retract);
            if let Some(progress) = &self.on_progress {
                hub = hub.with_progress_hook(Arc::clone(progress));
            }
            let handle = hub.spawn(Duration::from_millis(500));
            handle.enable(paths);
            if let Ok(mut slot) = self.hub.lock() {
                *slot = Some(handle);
            }
            Ok(())
        })();
        if let Ok(mut fallback) = self.restarting_statuses.lock() {
            fallback.clear();
        }
        started
    }

    pub fn stop(&self) {
        let handle = self.hub.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            handle.stop();
        }
    }

    /// Re-read the registry and start or stop syncers to match the switches.
    pub fn refresh(&self) -> Result<()> {
        let paths = self.eligible()?;
        if let Ok(slot) = self.hub.lock() {
            if let Some(handle) = slot.as_ref() {
                handle.enable(paths);
            }
        }
        Ok(())
    }

    fn eligible(&self) -> Result<Vec<PathBuf>> {
        let report = list_registry(&self.registry)?;
        if !report.config_readable {
            return Ok(Vec::new());
        }
        Ok(report
            .projects
            .iter()
            .filter(|row| {
                row.enabled
                    && row.folder_exists
                    && (row.sandbox || row.real_project)
                    && row.repo_ready
                    && !row.record_only
            })
            .map(|row| PathBuf::from(&row.path))
            .collect())
    }

    pub fn statuses(&self) -> Vec<ProjectStatus> {
        let mut items = self.raw_statuses();
        for item in &mut items {
            item.repair = names::repair_for(item);
        }
        items
    }

    fn raw_statuses(&self) -> Vec<ProjectStatus> {
        if let Ok(slot) = self.hub.lock() {
            if let Some(handle) = slot.as_ref() {
                return handle.statuses();
            }
        }
        self.restarting_statuses
            .lock()
            .map(|items| items.clone())
            .unwrap_or_default()
    }

    /// Ask the sync worker to look at one project now, for example when an
    /// editor plugin says Unity just closed: the remaining quiet time and
    /// the pull or retry wait are skipped and the normal cycle (commit, pull,
    /// push) runs on the worker thread, with all its checks (Unity open,
    /// engine lock, conflict pause). A paused project only has its pause
    /// re-checked. Returns at once; the result shows in [`Self::statuses`]
    /// and the notices. Refused for a project whose sync is not started
    /// (off, unknown, held by a switch, or the service is stopped); nothing
    /// is started then.
    pub fn sync_now(&self, project: &Path) -> Result<()> {
        // Match the path outside the hub lock: `same_path` touches the disk.
        let started: Vec<PathBuf> = {
            let slot = self.hub.lock().map_err(|_| Error::Busy)?;
            let handle = slot.as_ref().ok_or_else(not_started)?;
            handle
                .statuses()
                .into_iter()
                .map(|status| PathBuf::from(status.path))
                .collect()
        };
        let path = started
            .into_iter()
            .find(|path| path == project || same_path(path, project).unwrap_or(false))
            .ok_or_else(not_started)?;
        // The hub may have been stopped, restarted or told to hold the
        // project meanwhile: check again, without the disk this time.
        let slot = self.hub.lock().map_err(|_| Error::Busy)?;
        let handle = slot.as_ref().ok_or_else(not_started)?;
        let listed = handle
            .statuses()
            .iter()
            .any(|status| Path::new(&status.path) == path);
        if listed && handle.wake(path) {
            Ok(())
        } else {
            Err(not_started())
        }
    }

    pub fn tray(&self, enabled_count: usize) -> TraySummary {
        tray_for(&self.statuses(), enabled_count)
    }

    pub fn notices(&self) -> Vec<StoredNotice> {
        self.log
            .lock()
            .map(|log| log.items.clone())
            .unwrap_or_default()
    }

    pub fn dismiss(&self, id: Option<u64>) {
        if let Ok(mut log) = self.log.lock() {
            match id {
                Some(id) => log.items.retain(|item| item.id != id),
                None => log.items.clear(),
            }
        }
    }

    fn engine_for(&self, project: &Path) -> Result<Engine> {
        self.engine_with(project, |options| options)
    }

    /// [`Self::engine_for`] with extra options (the editor for a launch),
    /// applied before the test tuner.
    fn engine_with(
        &self,
        project: &Path,
        extra: impl FnOnce(EngineOptions) -> EngineOptions,
    ) -> Result<Engine> {
        let remote = origin_of(project)?;
        let id = identity_for(project, None, None)?;
        let mut options = extra(with_unity(
            EngineOptions::new(remote, id.owner, id.host),
            &self.unity,
            project,
        ));
        if let Some(tune) = &self.tuner {
            options = tune(options);
        }
        // The screen never offers the bypass, and the engine lock stays on.
        Engine::open(project, options.engine_lock(true).allow_locked_push(false))
    }

    /// Only a project that is currently started may open the conflict screen.
    fn require_started(&self, project: &Path) -> Result<()> {
        if self
            .statuses()
            .iter()
            .any(|s| Path::new(&s.path) == project)
        {
            Ok(())
        } else {
            Err(not_started())
        }
    }

    pub fn conflict_view(&self, project: &Path) -> Result<ConflictView> {
        self.require_started(project)?;
        // The worker checks a paused project too and holds the engine lock
        // for a moment; wait for it instead of failing the screen.
        let engine = self.engine_for(project)?;
        self.wait_engine(|| conflict::view(&engine))
    }

    pub fn conflict_apply(&self, project: &Path, choices: &[Choice]) -> Result<EngineReport> {
        // Reject duplicates throughout preview + apply, including between engine locks.
        let _applying = self.applying.try_lock().map_err(|_| Error::Busy)?;
        self.require_started(project)?;
        let ctx = self.progress_context("conflict_apply", Some(project));
        let mut guard = OperationGuard::start(ctx.as_ref(), "競合の解消を準備中");
        let res = (|| -> Result<EngineReport> {
            let sub = ctx.as_ref().map(|c| c.subtask());
            let engine = self.engine_with(project, move |o| o.progress(sub))?;
            self.wait_engine(|| conflict::apply(&engine, choices))
        })();
        let report = Engine::finish_engine_guard(&mut guard, res, "競合の解消が完了しました")?;
        if report.phase == "synced" || report.pushed {
            self.announced.clear(project);
            if let Ok(slot) = self.hub.lock() {
                if let Some(handle) = slot.as_ref() {
                    handle.resolved(project.to_path_buf());
                }
            }
        }
        Ok(report)
    }

    pub fn token_state(&self) -> TokenState {
        let settings = self.settings();
        let registered = if settings.server_url.is_empty() || settings.username.is_empty() {
            false
        } else {
            self.credentials
                .is_registered(&settings.server_url, &settings.username)
                .unwrap_or(false)
        };
        // Someone who signed in through the browser may never have typed a
        // URL here, so fall back to the origin of a switched-on project.
        let allowed = &settings.plain_http_allowed;
        let server = if settings.server_url.is_empty() {
            self.eligible().unwrap_or_default().iter().find_map(|path| {
                origin_of(path)
                    .ok()
                    .filter(|url| token_transport(url, allowed).is_ok())
            })
        } else {
            Some(settings.server_url.clone())
        };
        let transport = server
            .as_deref()
            .and_then(|url| token_transport(url, allowed).ok());
        let signed_in = !registered
            && transport.is_some()
            && server.is_some_and(|url| self.credentials.is_signed_in(&url).unwrap_or(false));
        let key = site_key(&settings.server_url);
        TokenState {
            plain_http_allowed: key.is_some() && allowed.iter().any(|entry| site_key(entry) == key),
            server_url: settings.server_url,
            username: settings.username,
            registered,
            signed_in,
            helper_problem: self.credentials.check_helper().err().map(|e| e.to_string()),
            transport: match transport {
                Some(Transport::Https) => "https",
                Some(Transport::LanHttp) => "lan-http",
                Some(Transport::AllowedHttp) => "allowed-http",
                None => "",
            }
            .to_string(),
            unencrypted_note: transport
                .filter(|t| !t.encrypted())
                .map(|_| UNENCRYPTED_NOTICE.to_string()),
            check: None,
        }
    }

    /// The URL as saved (`server_base`), the allow list with this server
    /// added when `allow_plain_http` is set and it is needed, and the
    /// transport. Refuses a plain http server outside the LAN that was not
    /// allowed, before anything is stored.
    fn checked_server(
        &self,
        server_url: &str,
        allow_plain_http: bool,
    ) -> Result<(String, Vec<String>, Transport)> {
        let base = server_base(server_url)?;
        let mut allowed = self.settings().plain_http_allowed;
        if allow_plain_http && token_transport(&base, &allowed).is_err() {
            allowed.push(base.clone());
        }
        let transport = token_transport(&base, &allowed)?;
        Ok((base, allowed, transport))
    }

    /// The token goes to the OS store and is not kept. The URL and user name
    /// are remembered in `settings.json` so the screen can show the state.
    pub fn token_register(
        &self,
        server_url: &str,
        username: &str,
        token: &str,
    ) -> Result<TokenState> {
        self.token_register_with(server_url, username, token, false)
    }

    /// [`Self::token_register`]. `allow_plain_http` allows this one server
    /// over plain http although it is not on the LAN by its address or name
    /// (see [`crate::transport`]); it is saved in `plain_http_allowed`.
    pub fn token_register_with(
        &self,
        server_url: &str,
        username: &str,
        token: &str,
        allow_plain_http: bool,
    ) -> Result<TokenState> {
        let (base, allowed, _) = self.checked_server(server_url, allow_plain_http)?;
        let username = username.trim();
        // Ask the server first, writing nothing there. A token it rejects
        // is not stored; anything else is stored with what was found.
        let check = match &self.checker {
            Some(checker) => checker(&base, username, token, &allowed),
            None => {
                match ForgejoClient::new_allowing(&base, Secret::new(username, token), &allowed) {
                    Ok(client) => client.check_access(username),
                    Err(err) => AccessReport {
                        problems: vec![err.to_string()],
                        ..AccessReport::default()
                    },
                }
            }
        };
        if check.token_valid == Some(false) {
            return Err(Error::message(format!(
                "トークンは保存しませんでした。{}",
                check.problems.join(" ")
            )));
        }
        self.credentials.register(&base, username, token)?;
        let mut settings = self.settings();
        settings.server_url = base;
        settings.username = username.to_string();
        settings.plain_http_allowed = allowed;
        settings.save(&self.registry.config_path)?;
        let mut state = self.token_state();
        state.check = Some(check);
        Ok(state)
    }

    /// Register from a pasted connection string (`vccsync1:…`, see
    /// [`crate::connection`]): the URL, user name and token in it go
    /// through [`Self::token_register_with`] unchanged, so the same store,
    /// access check, `ROOT_URL` report and plain-http rules apply.
    pub fn connect(&self, connection: &str) -> Result<TokenState> {
        self.connect_with(connection, false)
    }

    /// [`Self::connect`] with the plain-http allowance of
    /// [`Self::token_register_with`] for the server in the string.
    pub fn connect_with(&self, connection: &str, allow_plain_http: bool) -> Result<TokenState> {
        let parsed = ConnectionString::parse(connection)?;
        self.token_register_with(
            parsed.url(),
            parsed.username(),
            parsed.token(),
            allow_plain_http,
        )
    }

    /// Register with the server address and the one-time passphrase that
    /// `server/setup.sh pair` shows (DESIGN §22 「合言葉でつなぐ」).
    ///
    /// The passphrase is the password of [`PAIR_ACCOUNT`] for a few minutes.
    /// It is sent once, under the same plain-http rules as a token (checked
    /// before anything is sent), to create this PC's own token for
    /// `username` (default [`DEFAULT_OWNER`]) named after the PC. That token
    /// then goes through [`Self::token_register_with`] unchanged: the same
    /// store, access check, `ROOT_URL` report and plain-http rules. The
    /// passphrase is not kept.
    pub fn pair(
        &self,
        server_url: &str,
        username: Option<&str>,
        passphrase: &str,
        allow_plain_http: bool,
    ) -> Result<PairOutcome> {
        let (base, allowed, _) = self.checked_server(server_url, allow_plain_http)?;
        let owner = username
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_OWNER);
        let passphrase = normalize_passphrase(passphrase).ok_or_else(|| {
            Error::message(
                "合言葉の形が違います。サーバーの setup.sh が表示した、英字と数字の合言葉（例: ABCDE-FGHJK）を入れてください。",
            )
        })?;
        // The token can only be kept through a usable credential helper
        // (the check `token_register_with` makes when storing). Check it
        // before the passphrase is used, so that a refused helper leaves no
        // token on the server and the passphrase still works.
        self.credentials.check_helper()?;
        let client =
            ForgejoClient::new_allowing(&base, Secret::new(PAIR_ACCOUNT, passphrase), &allowed)?;
        let (token_name, secret) =
            client.mint_pair_token(owner, &pair_token_name(&default_host()))?;
        drop(client);
        let state = self
            .token_register_with(&base, owner, secret.password(), allow_plain_http)
            .map_err(|err| {
                Error::message(format!(
                    "{err}（サーバーにはトークン「{token_name}」ができています。サーバーの設定 → アプリケーション から消せます）"
                ))
            })?;
        Ok(PairOutcome { state, token_name })
    }

    /// A connection string for a server whose token is registered on this
    /// PC, to paste on another PC. `server_url` defaults to the saved one,
    /// `username` to the saved one when the server is the saved one. The
    /// token is read from the OS store; a browser sign-in does not count.
    /// The answer is a secret equal to the token.
    pub fn connection_string(
        &self,
        server_url: Option<&str>,
        username: Option<&str>,
    ) -> Result<String> {
        let settings = self.settings();
        let saved = Some(settings.server_url.as_str()).filter(|url| !url.trim().is_empty());
        let url = server_url
            .filter(|url| !url.trim().is_empty())
            .or(saved)
            .ok_or_else(|| {
                Error::message(
                    "サーバーの URL がありません。先にこの PC でトークンを登録してください。",
                )
            })?;
        let base = server_base(url)?;
        let same_server = saved
            .and_then(site_key)
            .is_some_and(|key| site_key(&base).as_deref() == Some(key.as_str()));
        let username = username
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                same_server
                    .then_some(settings.username.trim())
                    .filter(|name| !name.is_empty())
            })
            .ok_or_else(|| {
                Error::message(format!(
                    "{base} のユーザー名が分かりません。このサーバーのトークンを、この PC で登録してください。"
                ))
            })?;
        let secret = self
            .credentials
            .registered_token(&base, username)?
            .ok_or_else(|| {
                Error::message(format!(
                    "{base} の {username} のトークンが、この PC に登録されていません。ブラウザでのサインインからは作れません。"
                ))
            })?;
        Ok(ConnectionString::new(&base, username, secret.password()).encode())
    }

    pub fn token_forget(&self) -> Result<TokenState> {
        let settings = self.settings();
        if !settings.server_url.is_empty() && !settings.username.is_empty() {
            self.credentials
                .forget(&settings.server_url, &settings.username)?;
        }
        Ok(self.token_state())
    }

    pub fn autostart(&self) -> Result<Autostart> {
        Autostart::for_current_user(self.exe.clone())
    }

    /// Save the server URL and user name without a token, for a PC that
    /// signs in through the browser. Neither is secret.
    pub fn set_server(&self, server_url: &str, username: &str) -> Result<TokenState> {
        self.set_server_with(server_url, username, false)
    }

    /// [`Self::set_server`] with the same plain-http allowance as
    /// [`Self::token_register_with`].
    pub fn set_server_with(
        &self,
        server_url: &str,
        username: &str,
        allow_plain_http: bool,
    ) -> Result<TokenState> {
        let (base, allowed, _) = self.checked_server(server_url, allow_plain_http)?;
        let username = username.trim();
        if username.contains(['\n', '\r', '\0', ':', '/']) {
            return Err(Error::message("ユーザー名に使えない文字があります"));
        }
        let mut settings = self.settings();
        settings.server_url = base;
        settings.username = username.to_string();
        settings.plain_http_allowed = allowed;
        settings.save(&self.registry.config_path)?;
        Ok(self.token_state())
    }

    /// The Forgejo site: the saved URL, or the site of a switched-on project.
    pub fn server_url(&self) -> Result<String> {
        let settings = self.settings();
        if !settings.server_url.trim().is_empty() {
            return server_base(&settings.server_url);
        }
        for path in self.eligible().unwrap_or_default() {
            if let Some(site) = origin_of(&path).ok().and_then(|url| site_of(&url)) {
                return Ok(site);
            }
        }
        Err(Error::message(
            "サーバーの URL が未設定です。設定の「アクセストークン」でサーバーの URL を保存してください。",
        ))
    }

    fn open_api(&self) -> Result<(String, Box<dyn ServerApi>)> {
        let url = self.server_url()?;
        let settings = self.settings();
        let username = Some(settings.username.as_str()).filter(|name| !name.trim().is_empty());
        let api = match &self.api {
            Some(factory) => factory(&url, username)?,
            None => Box::new(ForgejoClient::from_credentials(
                &self.credentials,
                &url,
                username,
                &settings.plain_http_allowed,
            )?),
        };
        Ok((url, api))
    }

    /// The default parent folder for new projects (clones and copies).
    pub fn clone_root(&self) -> PathBuf {
        let saved = self.settings().clone_root;
        if !saved.trim().is_empty() {
            return PathBuf::from(saved.trim());
        }
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("vcc-git-sync-projects")
    }

    fn rows(&self) -> Result<Vec<ProjectRow>> {
        let report = list_registry(&self.registry)?;
        if !report.config_readable {
            return Err(Error::message(
                "設定ファイルを読めないので、取り込みも clone も行いません。",
            ));
        }
        Ok(report.projects)
    }

    fn row_for(&self, path: &Path) -> Result<ProjectRow> {
        self.rows()?
            .into_iter()
            .find(|row| same_path(path, Path::new(&row.path)).unwrap_or(false))
            .ok_or_else(|| Error::message("一覧にないフォルダです"))
    }

    fn other_paths(&self) -> Vec<PathBuf> {
        self.rows()
            .unwrap_or_default()
            .iter()
            .filter(|row| row.folder_exists)
            .map(|row| PathBuf::from(&row.path))
            .collect()
    }

    /// The confirmation screen. Writes nothing.
    pub fn onboard_plan(&self, path: &Path, repo_name: Option<&str>) -> Result<PlanView> {
        self.onboard_plan_for(path, repo_name, false)
    }

    /// [`Self::onboard_plan`]; `in_place` asks for the screen of
    /// "この場所で同期を始める" on a real folder (row `in_place`). Writes nothing.
    pub fn onboard_plan_for(
        &self,
        path: &Path,
        repo_name: Option<&str>,
        in_place: bool,
    ) -> Result<PlanView> {
        self.onboard_plan_with_choices(path, repo_name, in_place, &OnboardChoices::default())
    }

    /// [`Self::onboard_plan_for`] with the fixes the user picked on the
    /// screen, previewed as if they were already written. Writes nothing.
    pub fn onboard_plan_with_choices(
        &self,
        path: &Path,
        repo_name: Option<&str>,
        in_place: bool,
        choices: &OnboardChoices,
    ) -> Result<PlanView> {
        let row = self.row_for(path)?;
        if row.onboard.is_empty() {
            return Err(Error::message(row.switch_reason));
        }
        let in_place = in_place && row.onboard == "copy";
        if in_place && !row.in_place {
            return Err(Error::message(
                "このフォルダは、この場所では同期を始められません（すでに Git リポジトリです）。「コピーを作って取り込む」は使えます。",
            ));
        }
        let (server_url, api) = self.open_api()?;
        let plan = prepare_with_choices(
            path,
            repo_name,
            api.as_ref(),
            self.unity_probe(path).as_ref(),
            in_place,
            choices,
        )?;
        let suggested_dest = self
            .clone_root()
            .join(&plan.repo_name)
            .display()
            .to_string();
        Ok(PlanView {
            mode: if in_place {
                "in-place".to_string()
            } else {
                row.onboard
            },
            plan,
            suggested_dest,
            server_url,
        })
    }

    /// "この場所で同期を始める": the user confirmed `repo_name` on the
    /// in-place screen of a real ALCOM folder. Adds only `.git/`,
    /// `.gitignore`, `.gitattributes` and `.vcc-git-sync/project.json` to the
    /// folder (DESIGN §22, 2026-12-02), imports it, then turns it on. The
    /// checks run again first; a stop there writes nothing.
    pub fn onboard_in_place(&self, path: &Path, repo_name: &str) -> Result<OnboardReport> {
        self.onboard_in_place_with_choices(path, repo_name, &OnboardChoices::default())
    }

    /// [`Self::onboard_in_place`] that also writes the user's choices into
    /// the folder's `.gitignore` / `.gitattributes` (appended, existing
    /// lines kept) before the first commit.
    pub fn onboard_in_place_with_choices(
        &self,
        path: &Path,
        repo_name: &str,
        choices: &OnboardChoices,
    ) -> Result<OnboardReport> {
        let choices = choices.normalized()?;
        let _busy = self.onboarding.try_lock().map_err(|_| Error::Busy)?;
        let row = self.row_for(path)?;
        if row.onboard != "copy" || !row.in_place {
            return Err(Error::message(row.switch_reason));
        }
        // This PC's own note that the start happens here; the record the
        // start writes inside the folder counts only together with it.
        match self.registry_lock.lock() {
            Ok(_registry) => crate::registry::record_started_here(&self.registry, path)?,
            Err(_) => return Err(Error::Busy),
        }
        let ctx = self.progress_context("onboard", Some(path));
        let mut guard = OperationGuard::start(ctx.as_ref(), "取り込みを準備中");
        let res = (|| -> Result<OnboardReport> {
            let (_, api) = self.open_api()?;
            let sub = ctx.as_ref().map(|c| c.subtask());
            let mut report = onboard::onboard_with_progress(
                &OnboardRequest {
                    path: path.to_path_buf(),
                    repo_name: repo_name.to_string(),
                    host: None,
                    unity: self.unity_probe(path),
                    in_place: true,
                    http_token: None,
                    token_server: None,
                    plain_http: Vec::new(),
                    choices,
                    fail_at: None,
                },
                api.as_ref(),
                sub.as_ref(),
            )?;
            self.turn_on_after(path, &mut report);
            Ok(report)
        })();
        match &res {
            Ok(report) if report.status == "done" => {
                guard.finish_ok("取り込みが完了しました");
            }
            Ok(report) => {
                guard.finish_err("取り込みを完了できませんでした", report.message.clone());
            }
            Err(err) => {
                guard.finish_err("取り込みに失敗しました", err.to_string());
            }
        }
        res
    }

    /// Import a sandbox (or continue a stopped import) after the user
    /// confirmed `repo_name`, then turn its switch on.
    pub fn onboard_run(&self, path: &Path, repo_name: &str) -> Result<OnboardReport> {
        self.onboard_run_with_choices(path, repo_name, &OnboardChoices::default())
    }

    /// [`Self::onboard_run`] with the user's choices written before the
    /// first commit.
    pub fn onboard_run_with_choices(
        &self,
        path: &Path,
        repo_name: &str,
        choices: &OnboardChoices,
    ) -> Result<OnboardReport> {
        let choices = choices.normalized()?;
        let _busy = self.onboarding.try_lock().map_err(|_| Error::Busy)?;
        let row = self.row_for(path)?;
        if row.onboard != "onboard" && row.onboard != "retry" {
            return Err(Error::message(row.switch_reason));
        }
        let ctx = self.progress_context("onboard", Some(path));
        let mut guard = OperationGuard::start(ctx.as_ref(), "取り込みを準備中");
        let res = (|| -> Result<OnboardReport> {
            let (_, api) = self.open_api()?;
            let sub = ctx.as_ref().map(|c| c.subtask());
            let mut report = onboard::onboard_with_progress(
                &OnboardRequest {
                    path: path.to_path_buf(),
                    repo_name: repo_name.to_string(),
                    host: None,
                    unity: self.unity_probe(path),
                    in_place: false,
                    http_token: None,
                    token_server: None,
                    plain_http: Vec::new(),
                    choices,
                    fail_at: None,
                },
                api.as_ref(),
                sub.as_ref(),
            )?;
            self.turn_on_after(path, &mut report);
            Ok(report)
        })();
        match &res {
            Ok(report) if report.status == "done" => {
                guard.finish_ok("取り込みが完了しました");
            }
            Ok(report) => {
                guard.finish_err("取り込みを完了できませんでした", report.message.clone());
            }
            Err(err) => {
                guard.finish_err("取り込みに失敗しました", err.to_string());
            }
        }
        res
    }

    /// "コピーを作って取り込む": read the real folder, copy it to `dest`,
    /// list the copy as a manual project, import the copy, turn it on.
    /// The plan is checked on the original first, so a stop copies nothing.
    pub fn onboard_copy(
        &self,
        source: &Path,
        dest: &Path,
        repo_name: &str,
    ) -> Result<OnboardReport> {
        self.onboard_copy_with_choices(source, dest, repo_name, &OnboardChoices::default())
    }

    /// [`Self::onboard_copy`] with the user's choices. They are checked on
    /// the original as a preview (nothing is written there) and written only
    /// into the copy's `.gitignore` / `.gitattributes`.
    pub fn onboard_copy_with_choices(
        &self,
        source: &Path,
        dest: &Path,
        repo_name: &str,
        choices: &OnboardChoices,
    ) -> Result<OnboardReport> {
        let choices = choices.normalized()?;
        let _busy = self.onboarding.try_lock().map_err(|_| Error::Busy)?;
        let row = self.row_for(source)?;
        if row.onboard != "copy" {
            return Err(Error::message(row.switch_reason));
        }
        let ctx = self.progress_context("onboard", Some(dest));
        let mut guard = OperationGuard::start(ctx.as_ref(), "取り込みの準備中");
        let res = (|| -> Result<OnboardReport> {
            let (_, api) = self.open_api()?;
            let plan = prepare_with_choices(
                source,
                Some(repo_name),
                api.as_ref(),
                self.unity_probe(source).as_ref(),
                false,
                &choices,
            )?;
            if !plan.can_run {
                let status = if plan.name_taken.is_some() {
                    "name-taken"
                } else {
                    "blocked"
                };
                let mut reasons = plan.stop_reasons.clone();
                if plan.integrity.blocking {
                    reasons.push(format!(
                        "取り込み前の検査で止めました。{}",
                        plan.integrity.blocking_message()
                    ));
                }
                if let Some(repo) = &plan.name_taken {
                    reasons.push(format!(
                        "サーバーに同じ名前のリポジトリ「{}」があります。",
                        repo.name
                    ));
                }
                return Ok(OnboardReport {
                    status: status.to_string(),
                    message: format!("コピーは作っていません。{}", reasons.join(" ")),
                    path: source.display().to_string(),
                    plan: Some(plan.clone()),
                    repo: plan.name_taken,
                    remote: None,
                    project_id: None,
                    steps: Vec::new(),
                    leftovers: Vec::new(),
                    push: None,
                    warnings: Vec::new(),
                });
            }
            let copy_step = ctx.as_ref().map(|c| c.step(5, 35));
            copy_for_onboarding_with_progress(
                source,
                dest,
                &self.other_paths(),
                copy_step.as_ref(),
            )?;
            {
                let _registry = self.registry_lock.lock().map_err(|_| Error::Busy)?;
                add_manual(&self.registry, dest)?;
            }
            let onboard_step = ctx.as_ref().map(|c| c.step(35, 100));
            let mut report = onboard::onboard_with_progress(
                &OnboardRequest {
                    path: dest.to_path_buf(),
                    repo_name: repo_name.to_string(),
                    host: None,
                    unity: self.unity_probe(dest),
                    in_place: false,
                    http_token: None,
                    token_server: None,
                    plain_http: Vec::new(),
                    choices,
                    fail_at: None,
                },
                api.as_ref(),
                onboard_step.as_ref(),
            )?;
            report.steps.insert(0, "copy".to_string());
            self.turn_on_after(dest, &mut report);
            if report.status == "done" {
                report.message.push_str(&format!(
                    " 元のフォルダは変更していません。これからはコピー（{}）を ALCOM に「既存のプロジェクトを追加」で登録して使ってください。",
                    dest.display()
                ));
            }
            Ok(report)
        })();
        match &res {
            Ok(report) if report.status == "done" => {
                guard.finish_ok("取り込みが完了しました");
            }
            Ok(report) => {
                guard.finish_err("取り込みを完了できませんでした", report.message.clone());
            }
            Err(err) => {
                guard.finish_err("取り込みに失敗しました", err.to_string());
            }
        }
        res
    }

    fn turn_on_after(&self, path: &Path, report: &mut OnboardReport) {
        if report.status != "done" {
            return;
        }
        let enabled = match self.registry_lock.lock() {
            Ok(_registry) => set_enabled(&self.registry, path, true),
            Err(_) => Err(Error::Busy),
        };
        match enabled {
            Ok(_) => {
                let _ = self.refresh();
            }
            Err(err) => report
                .message
                .push_str(&format!(" ただし同期オンを記録できませんでした: {err}")),
        }
    }

    /// "取り込みをやめる". Nothing is deleted.
    pub fn onboard_abandon(&self, path: &Path) -> Result<OnboardReport> {
        let _busy = self.onboarding.try_lock().map_err(|_| Error::Busy)?;
        let row = self.row_for(path)?;
        if row.onboard != "retry" {
            return Err(Error::message("途中の取り込みはありません"));
        }
        let server = self.server_url().ok();
        onboard::abandon_with_server(path, server.as_deref())
    }

    /// List ②: synced projects on the server that this PC does not have.
    pub fn server_projects(&self) -> Result<ServerView> {
        let rows = self.rows()?;
        let (server_url, api) = self.open_api()?;
        let listing = server_listing(api.as_ref(), &rows)?;
        Ok(ServerView {
            server_url,
            clone_root: self.clone_root().display().to_string(),
            listing,
        })
    }

    /// Clone a project that is only on the server into `dest` (or the
    /// default folder). The switch is turned on only after LFS and VPM are
    /// restored; otherwise the folder is listed with the switch off, and
    /// turning it on retries the restore through normal sync.
    pub fn clone_server(&self, repo_name: &str, dest: Option<&Path>) -> Result<CloneOutcome> {
        let _busy = self.onboarding.try_lock().map_err(|_| Error::Busy)?;
        let dest = match dest {
            Some(dest) => dest.to_path_buf(),
            None => self.clone_root().join(repo_name),
        };
        let ctx = self.progress_context("clone", Some(&dest));
        let mut guard = OperationGuard::start(ctx.as_ref(), "クローンを準備中");
        let res = (|| -> Result<CloneOutcome> {
            let (_, api) = self.open_api()?;
            let rows = self.rows()?;
            let unity = self.unity.clone();
            let tuner = self.tuner.clone();
            let make = move |path: &Path, remote: &str| -> Result<EngineOptions> {
                engine_options(path, remote, &unity, tuner.as_ref())
            };
            let clone_step = ctx.as_ref().map(|c| c.step(0, 98));
            let report = clone_listed_with_progress(
                api.as_ref(),
                &rows,
                repo_name,
                &dest,
                None,
                &make,
                clone_step.as_ref(),
            )?;
            let _registry = self.registry_lock.lock().map_err(|_| Error::Busy)?;
            let outcome = record_clone(&self.registry, &dest, report);
            if outcome.enabled {
                let _ = self.refresh();
            }
            Ok(outcome)
        })();
        match &res {
            Ok(outcome) if outcome.report.status == "done" => {
                guard.finish_ok("クローンが完了しました");
            }
            Ok(outcome) => {
                guard.finish_err(
                    "クローンを完了できませんでした",
                    outcome
                        .report
                        .restore_error
                        .as_deref()
                        .unwrap_or(&outcome.report.message),
                );
            }
            Err(err) => {
                guard.finish_err("クローンに失敗しました", err.to_string());
            }
        }
        res
    }
}

/// List ② against the rows of the project list (the app's screen and
/// `app server-list`): the folders that exist here are matched by origin
/// or project id.
pub fn server_listing(api: &dyn ServerApi, rows: &[ProjectRow]) -> Result<ServerListing> {
    let local: Vec<LocalProject> = rows
        .iter()
        .filter(|row| row.folder_exists)
        .map(|row| LocalProject {
            path: row.path.clone(),
            remote: row.remote.clone(),
            project_id: row.project_id.clone(),
        })
        .collect();
    list_server_projects(api, &local)
}

/// The clone of list ② (the app's screen and `app clone`): the repository
/// `repo_name` of the signed-in user, which must carry
/// `.vcc-git-sync/project.json` and not be on this PC already (by origin or
/// project id), into `dest`, which must be absent or empty and outside the
/// listed projects. Then [`onboard::clone_project`] clones, marks, and
/// restores. The list is written by [`record_clone`].
pub fn clone_listed(
    api: &dyn ServerApi,
    rows: &[ProjectRow],
    repo_name: &str,
    dest: &Path,
    token: Option<&CloneToken>,
    make_options: &dyn Fn(&Path, &str) -> Result<EngineOptions>,
) -> Result<CloneReport> {
    clone_listed_with_progress(api, rows, repo_name, dest, token, make_options, None)
}

/// [`clone_listed`] with optional real-time progress reporting.
pub fn clone_listed_with_progress(
    api: &dyn ServerApi,
    rows: &[ProjectRow],
    repo_name: &str,
    dest: &Path,
    token: Option<&CloneToken>,
    make_options: &dyn Fn(&Path, &str) -> Result<EngineOptions>,
    progress: Option<&ProgressContext>,
) -> Result<CloneReport> {
    let mut guard = OperationGuard::start(progress, "クローンを準備中");
    let res = (|| -> Result<CloneReport> {
        // Only the one repository is checked, so the reason is exact.
        let owner = api.login()?;
        let repo = api.get_repo(&owner, repo_name)?.ok_or_else(|| {
            Error::message(format!("サーバーにリポジトリ「{repo_name}」がありません"))
        })?;
        let marker = api
            .project_file(&repo)?
            .and_then(|bytes| onboard::parse_marker(&bytes))
            .ok_or_else(|| {
                Error::message(format!(
                    "「{}」は同期用のリポジトリではありません（.vcc-git-sync/project.json がありません）",
                    repo.name
                ))
            })?;
        if let Some(row) = rows.iter().find(|row| {
            row.folder_exists
                && (row
                    .remote
                    .as_deref()
                    .is_some_and(|remote| same_remote(remote, &repo.clone_url))
                    || row.project_id.as_deref() == Some(marker.project_id.as_str()))
        }) {
            return Err(Error::message(format!(
                "このプロジェクトはすでにこのPCにあります: {}",
                row.path
            )));
        }
        let others: Vec<PathBuf> = rows
            .iter()
            .filter(|row| row.folder_exists)
            .map(|row| PathBuf::from(&row.path))
            .collect();
        check_new_folder(dest, &others)?;
        let sub = progress.map(|c| c.subtask());
        clone_project_with_progress(
            &CloneRequest {
                repo,
                dest: dest.to_path_buf(),
            },
            token,
            api,
            &others,
            make_options,
            sub.as_ref(),
        )
    })();
    match &res {
        Ok(report) if report.status == "done" => {
            guard.finish_ok("クローンが完了しました");
        }
        Ok(report) => {
            guard.finish_err(
                "クローンを完了できませんでした",
                report.restore_error.as_deref().unwrap_or(&report.message),
            );
        }
        Err(err) => {
            guard.finish_err("クローンに失敗しました", err.to_string());
        }
    }
    res
}

/// Add a clone to the list, and turn its switch on only when LFS and VPM
/// were restored (`done`). The caller serializes writes of the list.
pub fn record_clone(registry: &RegistryOptions, dest: &Path, report: CloneReport) -> CloneOutcome {
    let mut note = None;
    let mut enabled = false;
    match add_manual(registry, dest) {
        Ok(_) => {
            if report.status == "done" {
                match set_enabled(registry, dest, true) {
                    Ok(_) => enabled = true,
                    Err(err) => note = Some(format!("同期オンを記録できませんでした: {err}")),
                }
            } else {
                note = Some(
                    "復元が終わっていないので、スイッチはオフのままです。オンにすると同期が復元を再試行します。"
                        .to_string(),
                );
            }
        }
        Err(err) => note = Some(format!("一覧に追加できませんでした: {err}")),
    }
    CloneOutcome {
        report,
        enabled,
        registry_note: note,
    }
}

/// Engine options for a project, with Unity detection and the test tuner.
pub fn engine_options(
    path: &Path,
    remote: &str,
    unity: &Arc<UnityDetector>,
    tuner: Option<&Tuner>,
) -> Result<EngineOptions> {
    let id = identity_for(path, None, None)?;
    let options = with_unity(EngineOptions::new(remote, id.owner, id.host), unity, path);
    Ok(match tuner {
        Some(tune) => tune(options),
        None => options,
    })
}

/// `scheme://host[:port]/` of an http(s) remote, without userinfo. Whether
/// a token may go there is decided when the API is opened.
fn site_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let host = rest.split('/').next().filter(|host| !host.is_empty())?;
    if host.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{host}/"))
}

fn record(log: &Arc<Mutex<NoticeLog>>, notice: SyncNotice) {
    if let Ok(mut log) = log.lock() {
        log.next += 1;
        let id = log.next;
        log.items.push(StoredNotice { id, notice });
        let excess = log.items.len().saturating_sub(LOG_LIMIT);
        log.items.drain(..excess);
    }
}

fn origin_of(path: &Path) -> Result<String> {
    let mut cmd = crate::process::command("git");
    crate::git_ops::harden_git(&mut cmd, true);
    let output = cmd
        .current_dir(path)
        .args(["remote", "get-url", "origin"])
        .output()
        .map_err(|err| Error::message(format!("git: {err}")))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || text.is_empty() {
        return Err(Error::message("origin が設定されていません"));
    }
    if remote_has_userinfo(&text) {
        return Err(Error::safety("origin の URL に認証情報が入っています"));
    }
    Ok(text)
}

/// Process detection before the tuner runs, so a test tuner can still replace the probe.
fn with_unity(options: EngineOptions, detector: &Arc<UnityDetector>, path: &Path) -> EngineOptions {
    match UnityMonitor::new(detector.clone(), path) {
        Ok(monitor) => options.unity_monitor(Arc::new(monitor)),
        Err(_) => options,
    }
}

/// Projects that stopped until the user does something, by state, with what
/// the tray says when only that kind is stopped.
const STOPS: &[(&str, &str)] = &[
    (
        "paused-conflict",
        "競合しています。一覧を開いて、ファイルごとにどちらを採用するか選んでください",
    ),
    (
        "paused-open-unsynced",
        "同期の途中で Unity が開かれました。一覧を開いて、復帰の操作を選んでください",
    ),
    (
        "unity-crash-suspected",
        "Unity の異常終了が疑われます。一覧を開いて、対処を確かめてください",
    ),
    (
        "paused-missing",
        "プロジェクトのフォルダが見つかりません。一覧を開いて、新しい場所を指定してください",
    ),
];

/// The label and detail when something is not simply syncing: stopped,
/// failing, waiting for a lock, offline, or Unity open. `None` when every
/// started project is syncing normally.
fn tray_attention(statuses: &[ProjectStatus]) -> Option<(String, String)> {
    let count = |state: &str| statuses.iter().filter(|s| s.state == state).count();
    let stopped: Vec<&str> = STOPS
        .iter()
        .filter(|(state, _)| count(state) > 0)
        .map(|(_, detail)| *detail)
        .collect();
    let stops: usize = STOPS.iter().map(|(state, _)| count(state)).sum();
    let (label, detail) = if stops > 0 {
        let detail = match stopped.as_slice() {
            [one] => *one,
            _ => "競合やフォルダなしなど、止まっているプロジェクトがあります。一覧を開いて、それぞれの対処を確かめてください",
        };
        (format!("要対応 {stops} 件"), detail)
    } else if count("error") > 0 {
        ("エラー".to_string(), "同期できないプロジェクトがあります")
    } else if count("locked") > 0 {
        ("ロック待ち".to_string(), "ほかのPCが編集中のため送れません")
    } else if count("waiting-launch") > 0 {
        (
            "起動待ち".to_string(),
            "ほかのPCの終了を待って、同期してから Unity を開きます",
        )
    } else if count("offline") > 0 {
        (
            "オフライン".to_string(),
            "サーバーに届きません。変更はこのPCに残し、つながったら自動で同期を続けます",
        )
    } else if count("unity-running") > 0 {
        ("Unity 起動中".to_string(), "閉じるまで同期を待ちます")
    } else {
        return None;
    };
    Some((label, detail.to_string()))
}

/// Tray text from live states. "同期済み" appears only when every project
/// reports a successful cycle.
pub fn tray_for(statuses: &[ProjectStatus], enabled_count: usize) -> TraySummary {
    if enabled_count == 0 {
        return TraySummary {
            label: "停止中".to_string(),
            detail: "同期がオンのプロジェクトはありません".to_string(),
            enabled_count,
        };
    }
    let (label, detail) = if let Some(attention) = tray_attention(statuses) {
        attention
    } else if statuses.len() >= enabled_count
        && statuses
            .iter()
            .all(|s| s.state == "idle" && s.last_ok.is_some())
    {
        (
            format!("同期済み {enabled_count} 件"),
            "変更を監視しています".to_string(),
        )
    } else {
        (
            format!("同期オン {enabled_count} 件"),
            "状態を確認しています".to_string(),
        )
    };
    TraySummary {
        label,
        detail,
        enabled_count,
    }
}

/// The first line of the tray menu. Normally what the app does (`usual`,
/// from the registry); while something needs attention, the live state, so
/// the menu does not say "sending automatically" while offline.
pub fn tray_menu_line(statuses: &[ProjectStatus], usual: &str) -> String {
    match tray_attention(statuses) {
        Some((label, detail)) => format!("{label}：{detail}"),
        None => usual.to_string(),
    }
}

/// Used by the app to decide what an OS notification says.
pub fn notice_title(notice: &SyncNotice) -> String {
    let tag = match notice.kind {
        NoticeKind::Conflict => "競合",
        NoticeKind::Lock => "ロック",
        NoticeKind::Offline => "オフライン",
        NoticeKind::Error => "エラー",
        NoticeKind::PeerConflict => "相手の競合",
    };
    format!("[{tag}] {}", notice.project)
}

// ---------------------------------------------------------------------------
// "同期して Unity を起動" (DESIGN §10.1) and the recovery of a sync that Unity
// interrupted (§4.4, T12). Both run the engine from the screen while the sync
// worker may run it too: the engine lock decides, and these wait for it.

/// The result of "同期して Unity を起動".
#[derive(Debug, Clone, Serialize)]
pub struct LaunchOutcome {
    /// Unity was started. Only after the pull (and push) left it synced.
    pub launched: bool,
    /// Why Unity was not started. Empty when it was.
    pub reason: String,
    /// The editor that was started, or would have been.
    pub editor: String,
    pub report: EngineReport,
    /// The PC whose lock stopped the launch, and its last heartbeat (UTC,
    /// RFC 3339). Added 2026-12-04, like `lock_stale`.
    pub lock_owner: Option<String>,
    pub lock_heartbeat_at: Option<String>,
    /// That lock is stale-suspected: [`AppService::takeover_lock`] may take it.
    pub lock_stale: bool,
    /// That lock's commit, set with `lock_owner`: the `observed_oid` to pass
    /// to [`AppService::takeover_lock`]. Added 2026-12-04.
    pub lock_oid: Option<String>,
}

/// The recovery screen of a project paused as `open-unsynced`. Read-only.
#[derive(Debug, Clone, Serialize)]
pub struct RecoverView {
    /// The engine still records the interrupted sync.
    pub open_unsynced: bool,
    /// Unity is open now. Both choices are refused until it is closed.
    pub unity_open: bool,
    pub preview: String,
    /// `git status --short` lines (what "この状態を記録する" would commit).
    pub changes: Vec<String>,
    /// Lines left out of `changes`.
    pub more_changes: usize,
}

const RECOVER_LIST_LIMIT: usize = 200;

impl AppService {
    /// Pull (and push when this PC is ahead) under the engine lock, then
    /// start the editor with `-projectPath` only when the project is synced
    /// and passes the integrity check. Otherwise nothing is started and
    /// `reason` says why. The editor is found before anything runs, so a
    /// missing Unity changes nothing.
    pub fn launch_unity(&self, project: &Path) -> Result<LaunchOutcome> {
        let _busy = self.row_action.try_lock().map_err(|_| row_busy())?;
        self.require_started(project)?;
        let editor = crate::editor::find_editor(project, &self.settings().unity_path)?;
        if self.unity_open(project) {
            return Err(unity_open());
        }
        let ctx = self.progress_context("launch", Some(project));
        let mut guard = OperationGuard::start(ctx.as_ref(), "Unity 起動前の同期を準備中");
        let res = (|| -> Result<LaunchOutcome> {
            let exe = editor.clone();
            let sub = ctx.as_ref().map(|c| c.subtask());
            let engine = self.engine_with(project, move |options| {
                options.unity_exe(exe).detach_unity(true).progress(sub)
            })?;
            let report = self.wait_engine(|| engine.launch()).map_err(plain)?;
            let launched = report.ready_to_launch;
            Ok(LaunchOutcome {
                launched,
                reason: if launched {
                    String::new()
                } else {
                    launch_reason(&report)
                },
                editor: editor.display().to_string(),
                lock_owner: report.lock_owner.clone(),
                lock_heartbeat_at: report.lock_heartbeat_at.clone(),
                lock_stale: report.phase == "stale-suspected",
                lock_oid: report
                    .lock_owner
                    .as_ref()
                    .filter(|_| !report.lock_oid.is_empty())
                    .map(|_| report.lock_oid.clone()),
                report,
            })
        })();
        match &res {
            Ok(outcome) if outcome.launched => {
                guard.finish_ok("Unity を起動しました");
            }
            Ok(outcome) => {
                guard.finish_err("Unity を起動できませんでした", outcome.reason.clone());
            }
            Err(err) => {
                guard.finish_err("Unity 起動前の同期に失敗しました", err.to_string());
            }
        }
        res
    }

    /// "終わったら起動" (DESIGN §10.1): the worker looks at the lock every
    /// few seconds and, once the other PC has let go, runs the same launch
    /// as [`Self::launch_unity`]. Refused, with nothing started, for a
    /// project that is not started, while Unity is open here, or when no
    /// editor is found. The row shows `waiting-launch` until it launches or
    /// [`Self::cancel_wait_launch`], [`Self::stop`], a switch-off, or Unity
    /// opening here ends the wait.
    pub fn start_wait_launch(&self, project: &Path) -> Result<()> {
        self.require_started(project)?;
        if self.unity_open(project) {
            return Err(unity_open());
        }
        let editor = crate::editor::find_editor(project, &self.settings().unity_path)?;
        // Best effort: the name of the PC waited for, for the row.
        let host = self
            .engine_for(project)
            .and_then(|engine| engine.peek_remote_lock(None))
            .ok()
            .and_then(|lock| lock.owner_host);
        let slot = self.hub.lock().map_err(|_| Error::Busy)?;
        let handle = slot.as_ref().ok_or_else(not_started)?;
        if handle.start_wait_launch(project.to_path_buf(), editor, host) {
            Ok(())
        } else {
            Err(not_started())
        }
    }

    /// Stop waiting. Nothing else changes; a launch that already started is not undone.
    pub fn cancel_wait_launch(&self, project: &Path) -> Result<()> {
        let slot = self.hub.lock().map_err(|_| Error::Busy)?;
        let handle = slot.as_ref().ok_or_else(not_started)?;
        handle.cancel_wait_launch(project.to_path_buf());
        Ok(())
    }

    /// Take over another PC's stale-suspected lock (DESIGN §6.3), only by
    /// compare-and-swap against `observed_oid`, the lock the user was shown.
    /// A live or changed lock is refused. `main` is not sent; the lock is
    /// held as a session lock until Unity has been opened and closed, or
    /// until the next push after the launch grace.
    pub fn takeover_lock(&self, project: &Path, observed_oid: &str) -> Result<SessionLock> {
        let _busy = self.row_action.try_lock().map_err(|_| row_busy())?;
        self.require_started(project)?;
        let engine = self.engine_for(project)?;
        self.wait_engine(|| engine.takeover_stale_lock(observed_oid))
            .map_err(plain)
    }

    /// The user has seen that the session lock was lost while Unity was
    /// open: automatic sending resumes (a divergence becomes a conflict
    /// save as always; nothing is overwritten).
    pub fn acknowledge_lock_lost(&self, project: &Path) -> Result<()> {
        self.require_started(project)?;
        let engine = self.engine_for(project)?;
        self.wait_engine(|| engine.clear_session_lock_lost())
            .map_err(plain)?;
        self.resume(project);
        Ok(())
    }

    /// What the recovery choice would act on. Does not change the worktree.
    pub fn recover_view(&self, project: &Path) -> Result<RecoverView> {
        self.require_started(project)?;
        let engine = self.engine_for(project)?;
        let report = self
            .wait_engine(|| engine.recover(RecoverChoice::Preview, false))
            .map_err(plain)?;
        let (changes, more_changes) = short_status(project)?;
        Ok(RecoverView {
            open_unsynced: report.phase == "open-unsynced",
            unity_open: self.unity_open(project),
            preview: report.preview,
            changes,
            more_changes,
        })
    }

    /// "同期をやり直す" (`retry`) or "この状態を記録する" (`record`) for a
    /// project paused as `open-unsynced`, the same as `sync recover --choose
    /// <choice> --confirm`. Refused while Unity is open. When the pause is
    /// gone, the worker is told to resume, as after a conflict is resolved.
    pub fn recover_open(&self, project: &Path, choice: &str) -> Result<EngineReport> {
        let choice = match choice {
            "retry" => RecoverChoice::Retry,
            "record" => RecoverChoice::Record,
            other => {
                return Err(Error::message(format!(
                    "復帰の選択が分かりません（{other}）"
                )))
            }
        };
        let _busy = self.row_action.try_lock().map_err(|_| row_busy())?;
        self.require_started(project)?;
        if self.unity_open(project) {
            return Err(unity_open());
        }
        let engine = self.engine_for(project)?;
        let preview = self
            .wait_engine(|| engine.recover(RecoverChoice::Preview, false))
            .map_err(plain)?;
        if preview.phase != "open-unsynced" {
            if preview.phase != "paused-conflict" {
                // Recovered elsewhere (the CLI). Resume now, not at the next re-check.
                self.resume(project);
            }
            return Err(Error::message(
                "復帰が必要な状態ではありません。同期を再開します。",
            ));
        }
        let ctx = self.progress_context("recover", Some(project));
        let mut guard = OperationGuard::start(ctx.as_ref(), "復帰処理を準備中");
        let sub = ctx.as_ref().map(|c| c.subtask());
        let res = self
            .engine_with(project, move |o| o.progress(sub))
            .and_then(|engine| {
                self.wait_engine(|| engine.recover(choice, true))
                    .map_err(plain)
            });
        let report = Engine::finish_engine_guard(&mut guard, res, "復帰処理が完了しました")?;
        if report.phase != "open-unsynced" {
            self.resume(project);
        }
        Ok(report)
    }

    fn resume(&self, project: &Path) {
        self.announced.clear(project);
        if let Ok(slot) = self.hub.lock() {
            if let Some(handle) = slot.as_ref() {
                handle.resolved(project.to_path_buf());
            }
        }
    }

    /// The lockfile, or the process check right now.
    fn unity_open(&self, project: &Path) -> bool {
        unity_lockfile_present(project)
            || self
                .unity_probe(project)
                .is_some_and(|probe| probe("start"))
    }

    /// Retries while the worker (or the CLI) holds the engine lock.
    fn wait_engine<T>(&self, mut op: impl FnMut() -> Result<T>) -> Result<T> {
        let deadline = std::time::Instant::now() + self.engine_wait;
        loop {
            match op() {
                Err(Error::Busy) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(250));
                }
                other => return other,
            }
        }
    }
}

fn not_started() -> Error {
    Error::message("このプロジェクトは同期がオンになっていません")
}

fn row_busy() -> Error {
    Error::message("別の起動か復帰を実行しています。終わるまでお待ちください。")
}

fn unity_open() -> Error {
    Error::message("Unity が開いています。Unity を閉じてから、もう一度押してください。")
}

/// Engine errors reach the screen as they are, except these.
fn plain(err: Error) -> Error {
    match err {
        Error::Busy => Error::message(
            "ほかの同期の処理（自動同期か CLI）が終わらないため、実行しませんでした。少し待ってから、もう一度押してください。",
        ),
        Error::UnityOpen { .. } | Error::UnityInterrupted { .. } => unity_open(),
        other => other,
    }
}

/// Why the launch did not start Unity, for the screen (§10.1 step 6).
pub fn launch_reason(report: &EngineReport) -> String {
    let text = match report.phase.as_str() {
        "open-unsynced" => "前回の同期の途中で Unity が開かれた状態のままです。先に「同期をやり直す」か「この状態を記録する」を選んでください。",
        "paused-conflict" => "競合しています。先に「競合を解決する」でファイルごとに選んでください。",
        "offline" | "pending-push" | "release-pending" => "サーバーに届かないため、最新にできませんでした。つながってから、もう一度押してください。",
        "locked" | "stale-suspected" if report.lock_owner.is_some() => {
            let host = report.lock_owner.as_deref().unwrap_or_default();
            let seen = report
                .lock_heartbeat_at
                .as_deref()
                .map(|at| format!("、最後の応答 {at}"))
                .unwrap_or_default();
            let text = if report.phase == "locked" {
                format!("{host} が編集中（ロック{seen}）のため、起動しませんでした。終わるのを待って起動することもできます。")
            } else {
                format!("{host} のロックが古くなっている疑いがあります（{}）。自動では奪いません。そのPCを確認するか、引き継いでください。", seen.trim_start_matches('、'))
            };
            return finish_reason(text, report);
        }
        "locked" => "ほかのPCが編集中（ロック）のため、最新にできませんでした。",
        "stale-suspected" => "ほかのPCのロックが古くなっている疑いがあります。自動では奪いません。そのPCを確認してください。",
        "lock-lost" if report.lock_state == "lost" => "ロックがほかのPCに移った（または外された）ままのため、起動しませんでした。このPCの変更は送らずに残してあります。相手のPCの変更を確かめて「再開」を選んでから、もう一度押してください。",
        "lock-unknown" | "lock-lost" | "lock-ref-unsupported" => "ロックの状態を読めないため、最新か確かめられませんでした。",
        "lfs-incomplete" => "LFS のファイルの取得が終わっていません。",
        "resolve-failed" if report.resolve_state == PACKAGES_UNREADABLE => "Packages のファイル（manifest.json か vpm-manifest.json）を読めません。中身を直してから、もう一度押してください。",
        "resolve-failed" => "パッケージの復元（vrc-get resolve）に失敗しました。",
        _ if report.integrity_blocking => "整合性の検査で止めました。",
        _ if report.synced => "Unity が開いています。",
        _ => "同期が完了していません。",
    };
    finish_reason(text.to_string(), report)
}

fn finish_reason(text: String, report: &EngineReport) -> String {
    let mut parts = vec![format!("{text}（{}）", report.phase)];
    parts.extend(
        report
            .messages
            .iter()
            .filter(|line| line.starts_with("block "))
            .cloned(),
    );
    parts.join("\n")
}

/// `git status --short`, read-only (`--no-optional-locks`).
fn short_status(project: &Path) -> Result<(Vec<String>, usize)> {
    let mut cmd = crate::process::command("git");
    crate::git_ops::harden_git(&mut cmd, true);
    let output = cmd
        .current_dir(project)
        .args([
            "--no-optional-locks",
            "-c",
            "core.quotePath=false",
            "status",
            "--short",
        ])
        .output()
        .map_err(|err| Error::message(format!("git: {err}")))?;
    if !output.status.success() {
        return Err(Error::message(format!(
            "git status: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    let more = lines.len().saturating_sub(RECOVER_LIST_LIMIT);
    Ok((lines.into_iter().take(RECOVER_LIST_LIMIT).collect(), more))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launch_or_recovery_is_refused_while_one_runs() {
        let service = AppService::new(
            RegistryOptions {
                config_path: PathBuf::new(),
                vcc_root: PathBuf::new(),
            },
            PathBuf::new(),
        );
        let guard = service.row_action.lock().unwrap();
        for result in [
            service.launch_unity(Path::new("unused")).map(|_| ()),
            service
                .recover_open(Path::new("unused"), "retry")
                .map(|_| ()),
        ] {
            let text = result.unwrap_err().to_string();
            assert!(text.contains("実行しています"), "{text}");
        }
        drop(guard);
        // Released: the started-project check answers instead.
        let text = service
            .launch_unity(Path::new("unused"))
            .unwrap_err()
            .to_string();
        assert!(text.contains("オンになっていません"), "{text}");
        let text = service
            .recover_open(Path::new("unused"), "delete")
            .unwrap_err()
            .to_string();
        assert!(text.contains("分かりません"), "{text}");
    }

    #[test]
    fn duplicate_conflict_apply_is_rejected_without_blocking_status() {
        let service = AppService::new(
            RegistryOptions {
                config_path: PathBuf::new(),
                vcc_root: PathBuf::new(),
            },
            PathBuf::new(),
        );
        let guard = service.applying.lock().unwrap();
        assert!(matches!(
            service.conflict_apply(Path::new("unused"), &[]),
            Err(Error::Busy)
        ));
        assert!(service.statuses().is_empty());
        assert!(service.notices().is_empty());
        drop(guard);
        // The guard is released; the normal project eligibility check runs.
        assert!(!matches!(
            service.conflict_apply(Path::new("unused"), &[]),
            Err(Error::Busy)
        ));
    }
}
