// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Japanese tray and project list, plus the M3b sync loop.
//!
//! Commands forward to `vcc_git_sync::service::AppService`, which owns the sync
//! worker, the notice log, the conflict screen, the token store, and
//! start-at-login. The service is built from the platform config path (or
//! `VCC_GIT_SYNC_CONFIG` / `VCC_GIT_SYNC_VCC_ROOT`). Only marked sandbox copies
//! and real projects where the user started sync in place are ever started.
//!
//! The Windows subsystem is `windows` for debug builds too. Device checks use
//! `cargo build`, and a console window is not part of the tray UI.

#![windows_subsystem = "windows"]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use vcc_git_sync::autosync::{AutoSettings, ProjectStatus, SyncNotice};
use vcc_git_sync::conflict::{Choice, ConflictView};
use vcc_git_sync::engine::EngineReport;
use vcc_git_sync::onboard::OnboardReport;
use vcc_git_sync::registry::{
    add_manual, list_registry, registry_options, remove_config, set_enabled, tray_summary,
    MutationReport, RegistryReport,
};
use vcc_git_sync::service::{
    spawn_off_retry_loop, tray_menu_line, AppService, CloneOutcome, LaunchOutcome, PairOutcome,
    PlanView, RecoverView, ServerView, StoredNotice, SwitchOffReport, SwitchOnReport, TokenState,
};

mod notifications;

const TRAY_ID: &str = "main";

struct Session {
    config: Option<PathBuf>,
    root: Option<PathBuf>,
    paths: Vec<String>,
    generation: u64,
    menu: Menu<tauri::Wry>,
    /// The menu's first line, its usual text (from the registry), and what
    /// it shows now. [`spawn_tray_updates`] keeps it on the live state.
    detail: Option<MenuItem<tauri::Wry>>,
    usual: String,
    shown: String,
}

enum SwitchAction {
    Enable,
    Disable,
    Add,
    Remove,
}

fn main() {
    // First, while this is the only thread: Finder and LaunchAgent start the
    // app without Homebrew on PATH, so Git could not find git-lfs.
    vcc_git_sync::process::add_standard_tool_dirs();
    vcc_git_sync::process::hide_child_consoles();
    let context = tauri::generate_context!();
    let notification_setup = notifications::initialize(context.config());
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            let handle = app.handle().clone();
            if let Err(err) = &notification_setup {
                eprintln!("{err}");
                let _ = handle.emit("registry-error", err);
            }
            let exe = std::env::current_exe().unwrap_or_default();
            let hook_handle = handle.clone();
            let service = Arc::new(
                AppService::new(registry_options(None, None), exe).with_notice_hook(Arc::new(
                    move |notice: SyncNotice| {
                        let _ = hook_handle.emit("sync-notice", &notice);
                        notifications::show(&hook_handle, &notice);
                    },
                )),
            );
            app.manage(service.clone());
            // Read the initial project list before starting the sync worker so
            // the tray menu is not built while the first Git command holds
            // `.git/index.lock`.
            let report = list_registry(&registry_options(None, None))
                .unwrap_or_else(|err| stopped(err.to_string()));
            // Registry read/modify/write cycles are serialized by
            // `AppService::registry_lock`, shared with onboarding and clone.
            if let Err(err) = service.start() {
                let _ = handle.emit("registry-error", err.to_string());
            }
            if std::env::args().any(|arg| arg == vcc_git_sync::autostart::BACKGROUND_FLAG) {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            let menu = Menu::with_id(app, "project-switch")?;
            app.manage(Mutex::new(Session {
                config: None,
                root: None,
                paths: Vec::new(),
                generation: 0,
                menu: menu.clone(),
                detail: None,
                usual: String::new(),
                shown: String::new(),
            }));
            let label = service.tray(report.tray.enabled_count).label;
            let icon = tray_icon();
            // The macOS menu bar wants a black-and-clear template image that
            // the system tints for light and dark bars; the green dot was hard
            // to see there. Windows and Linux keep the colored icon.
            #[cfg(target_os = "macos")]
            let tray = TrayIconBuilder::with_id(TRAY_ID)
                .icon(template_tray_icon())
                .icon_as_template(true);
            #[cfg(not(target_os = "macos"))]
            let tray = TrayIconBuilder::with_id(TRAY_ID).icon(icon.clone());
            let _tray = tray
                .tooltip(tray_tooltip(&label))
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| handle_menu(app, event.id.as_ref()))
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_icon(icon);
            }
            let state = app.state::<Mutex<Session>>();
            let (menu, generation) = remember(state.inner(), None, None, &report);
            let line = tray_menu_line(&service.statuses(), &report.tray.detail);
            if let Ok(item) = fill_menu(&menu, generation, &report, &line) {
                keep_detail(state.inner(), item, &report.tray.detail, line);
            }
            spawn_off_retry_loop(service.clone());
            spawn_tray_updates(handle, service);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            project_list,
            project_enable,
            project_disable,
            project_add,
            project_remove,
            sync_status,
            notices_dismiss,
            conflict_view,
            conflict_apply,
            token_state,
            token_register,
            token_forget,
            token_connect,
            token_pair,
            token_connection_string,
            autostart_get,
            autostart_set,
            settings_get,
            settings_set,
            server_set,
            server_projects,
            server_clone,
            onboard_plan,
            onboard_run,
            onboard_copy,
            onboard_in_place,
            onboard_abandon,
            folder_open,
            project_switch_off,
            project_switch_on,
            project_relocate,
            unity_launch,
            recover_view,
            recover_apply
        ])
        .run(context)
        .expect("vcc-git-sync の画面を開始できませんでした");
}

/// All disk, Git, credential-helper, and registry operations run off the UI thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn project_list(
    app: AppHandle,
    config: Option<String>,
    root: Option<String>,
) -> Result<RegistryReport, String> {
    blocking(move || {
        let service = app.state::<Arc<AppService>>().inner().clone();
        let _guard = service
            .registry_lock()
            .lock()
            .map_err(|err| err.to_string())?;
        let (config, root) = scope_from(config, root);
        let report = list_registry(&registry_options(config.as_deref(), root.as_deref()))
            .map_err(|err| err.to_string())?;
        publish(
            &app,
            app.state::<Mutex<Session>>().inner(),
            config,
            root,
            &report,
        )?;
        Ok(report)
    })
    .await
}

#[tauri::command]
async fn project_enable(
    app: AppHandle,
    path: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<MutationReport, String> {
    blocking(move || {
        mutate(
            &app,
            app.state::<Mutex<Session>>().inner(),
            path,
            config,
            root,
            SwitchAction::Enable,
        )
    })
    .await
}

#[tauri::command]
async fn project_disable(
    app: AppHandle,
    path: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<MutationReport, String> {
    blocking(move || {
        mutate(
            &app,
            app.state::<Mutex<Session>>().inner(),
            path,
            config,
            root,
            SwitchAction::Disable,
        )
    })
    .await
}

#[tauri::command]
async fn project_add(
    app: AppHandle,
    path: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<MutationReport, String> {
    blocking(move || {
        mutate(
            &app,
            app.state::<Mutex<Session>>().inner(),
            path,
            config,
            root,
            SwitchAction::Add,
        )
    })
    .await
}

#[tauri::command]
async fn project_remove(
    app: AppHandle,
    path: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<MutationReport, String> {
    blocking(move || {
        mutate(
            &app,
            app.state::<Mutex<Session>>().inner(),
            path,
            config,
            root,
            SwitchAction::Remove,
        )
    })
    .await
}

#[derive(Serialize)]
struct SyncSnapshot {
    projects: Vec<ProjectStatus>,
    notices: Vec<StoredNotice>,
    label: String,
    detail: String,
}

fn snapshot(service: &AppService) -> SyncSnapshot {
    let enabled = service.statuses().len();
    let tray = service.tray(enabled);
    SyncSnapshot {
        projects: service.statuses(),
        notices: service.notices(),
        label: tray.label,
        detail: tray.detail,
    }
}

/// Sync states whose transitions can change whether a project's switch is
/// available (e.g. startup Git lock cleared, Unity opened/closed, folder moved).
fn is_switch_blocking_state(state: &str) -> bool {
    matches!(state, "starting" | "unity-running" | "paused-missing")
}

fn states_key(statuses: &[ProjectStatus]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = statuses
        .iter()
        .map(|s| (s.path.clone(), s.state.clone()))
        .collect();
    pairs.sort();
    pairs
}

fn switch_boundary_crossed(prev: &[(String, String)], next: &[(String, String)]) -> bool {
    let prev_map: std::collections::BTreeMap<&str, &str> =
        prev.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect();
    next.iter().any(|(path, state)| {
        prev_map.get(path.as_str()).is_some_and(|old| {
            *old != state.as_str()
                && (is_switch_blocking_state(old) || is_switch_blocking_state(state))
        })
    })
}

fn refresh_tray_menu(app: &AppHandle, service: &AppService, statuses: &[ProjectStatus]) {
    let Some(state) = app.try_state::<Mutex<Session>>() else {
        return;
    };
    let Ok(_guard) = service.registry_lock().try_lock() else {
        return;
    };
    let (config, root) = {
        let guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
        (guard.config.clone(), guard.root.clone())
    };
    let Ok(report) = list_registry(&registry_options(config.as_deref(), root.as_deref())) else {
        return;
    };
    let (menu, generation) = remember(state.inner(), config, root, &report);
    let line = tray_menu_line(statuses, &report.tray.detail);
    if let Ok(item) = fill_menu(&menu, generation, &report, &line) {
        keep_detail(state.inner(), item, &report.tray.detail, line);
    }
}

fn tray_tooltip(label: &str) -> String {
    format!("vcc-git-sync - {label}")
}

/// Keeps the tray tooltip and the open window current without the UI polling Git.
fn spawn_tray_updates(app: AppHandle, service: Arc<AppService>) {
    std::thread::spawn(move || {
        let mut last = String::new();
        let mut last_states: Vec<(String, String)> = Vec::new();
        loop {
            std::thread::sleep(Duration::from_secs(3));
            let snap = snapshot(&service);
            let next_states = states_key(&snap.projects);
            let tooltip = tray_tooltip(&snap.label);
            if tooltip != last {
                if let Some(tray) = app.tray_by_id(TRAY_ID) {
                    if tray.set_tooltip(Some(&tooltip)).is_ok() {
                        last = tooltip;
                    }
                }
            }
            if switch_boundary_crossed(&last_states, &next_states) {
                refresh_tray_menu(&app, &service, &snap.projects);
            } else {
                update_menu_line(&app, &snap.projects);
            }
            last_states = next_states;
            let _ = app.emit("sync-status", &snap);
        }
    });
}

/// The menu's first line follows the live state (offline, stopped, ...),
/// not only the registry's "sending automatically".
fn update_menu_line(app: &AppHandle, statuses: &[ProjectStatus]) {
    let Some(state) = app.try_state::<Mutex<Session>>() else {
        return;
    };
    let (item, line) = {
        let guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
        let line = tray_menu_line(statuses, &guard.usual);
        match guard.detail.clone() {
            Some(item) if line != guard.shown => (item, line),
            _ => return,
        }
    };
    // Not under the session lock: the menu change runs on the main thread.
    if item.set_text(menu_label(&line)).is_ok() {
        let mut guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
        if guard.detail.as_ref().map(|d| d.id()) == Some(item.id()) {
            guard.shown = line;
        }
    }
}

#[tauri::command]
fn sync_status(service: State<'_, Arc<AppService>>) -> SyncSnapshot {
    snapshot(&service)
}

#[tauri::command]
fn notices_dismiss(service: State<'_, Arc<AppService>>, id: Option<u64>) {
    service.dismiss(id);
}

#[tauri::command]
async fn conflict_view(
    service: State<'_, Arc<AppService>>,
    path: String,
) -> Result<ConflictView, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service.conflict_view(&path).map_err(|err| err.to_string())
    })
    .await
}

#[tauri::command]
async fn conflict_apply(
    service: State<'_, Arc<AppService>>,
    path: String,
    choices: Vec<Choice>,
) -> Result<EngineReport, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service
            .conflict_apply(&path, &choices)
            .map_err(|err| err.to_string())
    })
    .await
}

/// "同期して Unity を起動" (§10.1). Waits for the sync worker's engine lock.
#[tauri::command]
async fn unity_launch(
    service: State<'_, Arc<AppService>>,
    path: String,
) -> Result<LaunchOutcome, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service.launch_unity(&path).map_err(|err| err.to_string())
    })
    .await
}

/// The open-unsynced recovery screen (§4.4). Does not change the worktree.
#[tauri::command]
async fn recover_view(
    service: State<'_, Arc<AppService>>,
    path: String,
) -> Result<RecoverView, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service.recover_view(&path).map_err(|err| err.to_string())
    })
    .await
}

/// `choice` is `retry` (同期をやり直す) or `record` (この状態を記録する).
#[tauri::command]
async fn recover_apply(
    service: State<'_, Arc<AppService>>,
    path: String,
    choice: String,
) -> Result<EngineReport, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service
            .recover_open(&path, &choice)
            .map_err(|err| err.to_string())
    })
    .await
}

#[tauri::command]
async fn token_state(service: State<'_, Arc<AppService>>) -> Result<TokenState, String> {
    let service = service.inner().clone();
    blocking(move || Ok(service.token_state())).await
}

/// The token is passed once, handed to the OS store, and dropped.
#[tauri::command]
async fn token_register(
    service: State<'_, Arc<AppService>>,
    server_url: String,
    username: String,
    token: String,
    allow_plain_http: Option<bool>,
) -> Result<TokenState, String> {
    let service = service.inner().clone();
    blocking(move || {
        service
            .token_register_with(
                &server_url,
                &username,
                &token,
                allow_plain_http.unwrap_or(false),
            )
            .map_err(|err| err.to_string())
    })
    .await
}

/// A pasted connection string (URL, user name and token in one value).
/// Registered through the same path as [`token_register`]; the string is
/// dropped afterwards.
#[tauri::command]
async fn token_connect(
    service: State<'_, Arc<AppService>>,
    connection: String,
    allow_plain_http: Option<bool>,
) -> Result<TokenState, String> {
    let service = service.inner().clone();
    blocking(move || {
        service
            .connect_with(&connection, allow_plain_http.unwrap_or(false))
            .map_err(|err| err.to_string())
    })
    .await
}

/// The server address and the one-time passphrase from the server's
/// `setup.sh pair`. This PC gets its own token, registered through the same
/// path as [`token_register`]; the passphrase is dropped afterwards.
#[tauri::command]
async fn token_pair(
    service: State<'_, Arc<AppService>>,
    server_url: String,
    username: Option<String>,
    passphrase: String,
    allow_plain_http: Option<bool>,
) -> Result<PairOutcome, String> {
    let service = service.inner().clone();
    blocking(move || {
        service
            .pair(
                &server_url,
                username.as_deref(),
                &passphrase,
                allow_plain_http.unwrap_or(false),
            )
            .map_err(|err| err.to_string())
    })
    .await
}

/// The connection string of the saved server, for another PC. A secret.
#[tauri::command]
async fn token_connection_string(service: State<'_, Arc<AppService>>) -> Result<String, String> {
    let service = service.inner().clone();
    blocking(move || {
        service
            .connection_string(None, None)
            .map_err(|err| err.to_string())
    })
    .await
}

#[tauri::command]
async fn token_forget(service: State<'_, Arc<AppService>>) -> Result<TokenState, String> {
    let service = service.inner().clone();
    blocking(move || service.token_forget().map_err(|err| err.to_string())).await
}

#[tauri::command]
async fn autostart_get(service: State<'_, Arc<AppService>>) -> Result<bool, String> {
    let service = service.inner().clone();
    blocking(move || {
        service
            .autostart()
            .and_then(|auto| auto.is_enabled())
            .map_err(|err| err.to_string())
    })
    .await
}

#[tauri::command]
async fn autostart_set(service: State<'_, Arc<AppService>>, enabled: bool) -> Result<bool, String> {
    let service = service.inner().clone();
    blocking(move || {
        let auto = service.autostart().map_err(|err| err.to_string())?;
        if enabled {
            auto.enable()
        } else {
            auto.disable()
        }
        .map_err(|err| err.to_string())?;
        auto.is_enabled().map_err(|err| err.to_string())
    })
    .await
}

#[tauri::command]
async fn settings_get(service: State<'_, Arc<AppService>>) -> Result<AutoSettings, String> {
    let service = service.inner().clone();
    blocking(move || Ok(service.settings())).await
}

#[tauri::command]
async fn settings_set(
    service: State<'_, Arc<AppService>>,
    settings: AutoSettings,
) -> Result<AutoSettings, String> {
    let service = service.inner().clone();
    blocking(move || {
        let mut next = settings;
        next.debounce_seconds = next.debounce_seconds.clamp(5, 3600);
        next.pull_interval_seconds = next.pull_interval_seconds.clamp(30, 86_400);
        next.retry_seconds = next.retry_seconds.clamp(10, 3600);
        // The server and user name are owned by the token screen.
        let current = service.settings();
        next.server_url = current.server_url;
        next.username = current.username;
        next.plain_http_allowed = current.plain_http_allowed;
        next.clone_root = next.clone_root.trim().to_string();
        if !next.clone_root.is_empty() && !Path::new(&next.clone_root).is_absolute() {
            return Err("clone 先の既定フォルダは絶対パスで入力してください。".to_string());
        }
        next.unity_path = next.unity_path.trim().to_string();
        if !next.unity_path.is_empty() && !Path::new(&next.unity_path).is_absolute() {
            return Err("Unity の場所は絶対パスで入力してください。".to_string());
        }
        service
            .save_settings(&next)
            .map_err(|err| err.to_string())?;
        Ok(service.settings())
    })
    .await
}

/// Save the server URL and user name without a token (browser sign-in).
#[tauri::command]
async fn server_set(
    service: State<'_, Arc<AppService>>,
    server_url: String,
    username: String,
    allow_plain_http: Option<bool>,
) -> Result<TokenState, String> {
    let service = service.inner().clone();
    blocking(move || {
        service
            .set_server_with(&server_url, &username, allow_plain_http.unwrap_or(false))
            .map_err(|err| err.to_string())
    })
    .await
}

/// List ②: synced projects on the server that this PC does not have.
#[tauri::command]
async fn server_projects(service: State<'_, Arc<AppService>>) -> Result<ServerView, String> {
    let service = service.inner().clone();
    blocking(move || service.server_projects().map_err(|err| err.to_string())).await
}

/// Clone one of them (§10A.4 C). `dest` empty means the default folder.
#[tauri::command]
async fn server_clone(
    service: State<'_, Arc<AppService>>,
    repo_name: String,
    dest: Option<String>,
) -> Result<CloneOutcome, String> {
    let service = service.inner().clone();
    blocking(move || {
        let dest = optional_path(dest);
        service
            .clone_server(&repo_name, dest.as_deref())
            .map_err(|err| err.to_string())
    })
    .await
}

/// The confirmation screen. Writes nothing.
#[tauri::command]
async fn onboard_plan(
    service: State<'_, Arc<AppService>>,
    path: String,
    repo_name: Option<String>,
    in_place: Option<bool>,
) -> Result<PlanView, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        let name = repo_name.filter(|name| !name.trim().is_empty());
        service
            .onboard_plan_for(&path, name.as_deref(), in_place.unwrap_or(false))
            .map_err(|err| err.to_string())
    })
    .await
}

/// "この場所で同期を始める" for a real ALCOM folder, after its screen.
#[tauri::command]
async fn onboard_in_place(
    service: State<'_, Arc<AppService>>,
    path: String,
    repo_name: String,
) -> Result<OnboardReport, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service
            .onboard_in_place(&path, &repo_name)
            .map_err(|err| err.to_string())
    })
    .await
}

/// "初回送信": import a sandbox (or continue a stopped import).
#[tauri::command]
async fn onboard_run(
    service: State<'_, Arc<AppService>>,
    path: String,
    repo_name: String,
) -> Result<OnboardReport, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service
            .onboard_run(&path, &repo_name)
            .map_err(|err| err.to_string())
    })
    .await
}

/// "コピーを作って取り込む" for a real ALCOM folder.
#[tauri::command]
async fn onboard_copy(
    service: State<'_, Arc<AppService>>,
    source: String,
    dest: String,
    repo_name: String,
) -> Result<OnboardReport, String> {
    let service = service.inner().clone();
    blocking(move || {
        let source = require_path(source)?;
        let dest = require_path(dest)?;
        service
            .onboard_copy(&source, &dest, &repo_name)
            .map_err(|err| err.to_string())
    })
    .await
}

/// "取り込みをやめる". Nothing is deleted.
#[tauri::command]
async fn onboard_abandon(
    service: State<'_, Arc<AppService>>,
    path: String,
) -> Result<OnboardReport, String> {
    let service = service.inner().clone();
    blocking(move || {
        let path = require_path(path)?;
        service
            .onboard_abandon(&path)
            .map_err(|err| err.to_string())
    })
    .await
}

/// "フォルダを開く" in Explorer or Finder. Only an existing directory.
#[tauri::command]
async fn folder_open(path: String) -> Result<(), String> {
    blocking(move || {
        let path = require_path(path)?;
        // Absolute only, so nothing can be read as an option of the opener.
        if !path.is_absolute() {
            return Err("フォルダは絶対パスで指定してください。".to_string());
        }
        let meta = std::fs::symlink_metadata(&path).map_err(|err| err.to_string())?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("フォルダではありません。".to_string());
        }
        let path = if cfg!(windows) {
            PathBuf::from(path.to_string_lossy().replace('/', "\\"))
        } else {
            path
        };
        let program = if cfg!(windows) {
            "explorer"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        // The openers hand the folder to the desktop and return at once, so
        // wait for them here (no zombie in the resident app). Explorer exits
        // with 1 even when it opened the folder, so the code is not checked.
        vcc_git_sync::process::command(program)
            .arg(&path)
            .status()
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
    .await
}

/// A switch result and the list as the screen shows it.
#[derive(Serialize)]
struct Switched<T: Serialize> {
    result: T,
    registry: RegistryReport,
}

/// Re-read the list in the screen's scope and update the tray menu.
fn relist(
    app: &AppHandle,
    config: Option<String>,
    root: Option<String>,
) -> Result<RegistryReport, String> {
    let service = app.state::<Arc<AppService>>().inner().clone();
    let _guard = service
        .registry_lock()
        .lock()
        .map_err(|err| err.to_string())?;
    let (config, root) = scope_from(config, root);
    let report = list_registry(&registry_options(config.as_deref(), root.as_deref()))
        .map_err(|err| err.to_string())?;
    publish(
        app,
        app.state::<Mutex<Session>>().inner(),
        config,
        root,
        &report,
    )?;
    Ok(report)
}

/// Switch off (DESIGN §10A.5). `mode`: `ask`, `push`, or `keep`.
#[tauri::command]
async fn project_switch_off(
    app: AppHandle,
    path: String,
    mode: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<Switched<SwitchOffReport>, String> {
    blocking(move || {
        let service = app.state::<Arc<AppService>>().inner().clone();
        let path = require_path(path)?;
        let result = service
            .switch_off(&path, &mode)
            .map_err(|err| err.to_string())?;
        let registry = relist(&app, config, root)?;
        Ok(Switched { result, registry })
    })
    .await
}

/// Switch on again: record, check, fetch and compare, then start syncing.
#[tauri::command]
async fn project_switch_on(
    app: AppHandle,
    path: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<Switched<SwitchOnReport>, String> {
    blocking(move || {
        let service = app.state::<Arc<AppService>>().inner().clone();
        let path = require_path(path)?;
        let result = service.switch_on(&path).map_err(|err| err.to_string())?;
        let registry = relist(&app, config, root)?;
        Ok(Switched { result, registry })
    })
    .await
}

/// Point a row whose folder is gone at its new folder (DESIGN §10A.6).
#[tauri::command]
async fn project_relocate(
    app: AppHandle,
    path: String,
    new_path: String,
    config: Option<String>,
    root: Option<String>,
) -> Result<Switched<MutationReport>, String> {
    blocking(move || {
        let service = app.state::<Arc<AppService>>().inner().clone();
        let new_path = require_path(new_path)?;
        let result = service
            .relocate_project(Path::new(&path), &new_path)
            .map_err(|err| err.to_string())?;
        let registry = relist(&app, config, root)?;
        Ok(Switched { result, registry })
    })
    .await
}

/// Same shape as a `MutationReport` for the window's `registry-changed` listener.
#[derive(Serialize)]
struct MenuSwitched {
    message: String,
    registry: RegistryReport,
}

/// The tray's オン／オフ use the same steps as the window. When unsent
/// commits need a choice, the window opens with the question.
fn apply_switch_menu(app: &AppHandle, kind: &str, generation: u64, index: usize) {
    let service = app.state::<Arc<AppService>>().inner().clone();
    let state = app.state::<Mutex<Session>>();
    let (config, root, path) = {
        let guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
        if guard.generation != generation {
            return;
        }
        (
            guard.config.clone(),
            guard.root.clone(),
            guard.paths.get(index).cloned(),
        )
    };
    let Some(path) = path else {
        return;
    };
    let message = if kind == "enable" {
        service
            .switch_on(Path::new(&path))
            .map(|report| report.message)
    } else {
        service.switch_off(Path::new(&path), "ask").map(|report| {
            if report.state == "choose" {
                show_main(app);
                let _ = app.emit("switch-off-choose", &report);
            }
            report.message
        })
    };
    let config = config.map(|path| path.display().to_string());
    let root = root.map(|path| path.display().to_string());
    match message {
        Ok(message) => {
            if let Ok(registry) = relist(app, config, root) {
                let _ = app.emit("registry-changed", &MenuSwitched { message, registry });
            }
        }
        Err(err) => {
            let _ = app.emit("registry-error", err.to_string());
        }
    }
}

fn mutate(
    app: &AppHandle,
    state: &Mutex<Session>,
    path: String,
    config: Option<String>,
    root: Option<String>,
    action: SwitchAction,
) -> Result<MutationReport, String> {
    let service = app.state::<Arc<AppService>>().inner().clone();
    let _guard = service
        .registry_lock()
        .lock()
        .map_err(|err| err.to_string())?;
    let path = require_path(path)?;
    let (config, root) = scope_from(config, root);
    let options = registry_options(config.as_deref(), root.as_deref());
    let report = match action {
        SwitchAction::Enable => set_enabled(&options, &path, true),
        SwitchAction::Disable => set_enabled(&options, &path, false),
        SwitchAction::Add => add_manual(&options, &path),
        SwitchAction::Remove => remove_config(&options, &path),
    }
    .map_err(|err| err.to_string())?;
    publish(app, state, config, root, &report.registry)?;
    Ok(report)
}

fn publish(
    app: &AppHandle,
    state: &Mutex<Session>,
    config: Option<PathBuf>,
    root: Option<PathBuf>,
    report: &RegistryReport,
) -> Result<(), String> {
    let (menu, generation) = remember(state, config, root, report);
    let line = match app.try_state::<Arc<AppService>>() {
        Some(service) => tray_menu_line(&service.statuses(), &report.tray.detail),
        None => report.tray.detail.clone(),
    };
    let item = fill_menu(&menu, generation, report, &line)?;
    keep_detail(state, item, &report.tray.detail, line);
    if let Some(service) = app.try_state::<Arc<AppService>>() {
        let _ = service.refresh();
        let label = service.tray(report.tray.enabled_count).label;
        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            let _ = tray.set_tooltip(Some(tray_tooltip(&label)));
        }
    } else if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(tray_tooltip(&report.tray.label)));
    }
    Ok(())
}

fn remember(
    state: &Mutex<Session>,
    config: Option<PathBuf>,
    root: Option<PathBuf>,
    report: &RegistryReport,
) -> (Menu<tauri::Wry>, u64) {
    let mut guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
    guard.config = config;
    guard.root = root;
    guard.paths = report
        .projects
        .iter()
        .map(|project| project.path.clone())
        .collect();
    guard.generation = guard.generation.wrapping_add(1);
    (guard.menu.clone(), guard.generation)
}

fn keep_detail(state: &Mutex<Session>, item: MenuItem<tauri::Wry>, usual: &str, shown: String) {
    let mut guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
    guard.detail = Some(item);
    guard.usual = usual.to_string();
    guard.shown = shown;
}

/// Rebuilds the menu. Returns the first line so it can follow the live state.
fn fill_menu(
    menu: &Menu<tauri::Wry>,
    generation: u64,
    report: &RegistryReport,
    line: &str,
) -> Result<MenuItem<tauri::Wry>, String> {
    let app = menu.app_handle();
    loop {
        match menu.remove_at(0) {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(err) => return Err(err.to_string()),
        }
    }

    let detail = MenuItem::with_id(
        app,
        format!("detail-{generation}"),
        menu_label(line),
        false,
        None::<&str>,
    )
    .map_err(|err| err.to_string())?;
    let show = MenuItem::with_id(
        app,
        format!("show-{generation}"),
        "一覧を開く",
        true,
        None::<&str>,
    )
    .map_err(|err| err.to_string())?;
    let quit = MenuItem::with_id(
        app,
        format!("quit-{generation}"),
        "終了",
        true,
        None::<&str>,
    )
    .map_err(|err| err.to_string())?;
    let top_sep = PredefinedMenuItem::separator(app).map_err(|err| err.to_string())?;
    let bottom_sep = PredefinedMenuItem::separator(app).map_err(|err| err.to_string())?;

    let mut child_items = Vec::new();
    for (index, project) in report.projects.iter().enumerate() {
        let mut children = Vec::new();
        if project.switch_enabled {
            children.push(menu_action(app, "enable", generation, index)?);
        }
        if project.can_disable {
            children.push(menu_action(app, "disable", generation, index)?);
        }
        if project.can_remove {
            children.push(menu_action(app, "remove", generation, index)?);
        }
        if children.is_empty() {
            children.push(
                MenuItem::with_id(
                    app,
                    format!("noop-{generation}-{index}"),
                    "操作できません",
                    false,
                    None::<&str>,
                )
                .map_err(|err| err.to_string())?,
            );
        }
        child_items.push(children);
    }

    let mut submenus = Vec::new();
    for (index, project) in report.projects.iter().enumerate() {
        let refs = item_refs(&child_items[index]);
        let submenu = Submenu::with_id_and_items(
            app,
            format!("project-{generation}-{index}"),
            menu_label(&project.name),
            true,
            &refs,
        )
        .map_err(|err| err.to_string())?;
        submenus.push(submenu);
    }

    let submenu_refs = item_refs(&submenus);
    let mut refs: Vec<&dyn IsMenuItem<tauri::Wry>> = Vec::new();
    refs.push(&detail);
    refs.push(&top_sep);
    refs.extend(submenu_refs.iter().copied());
    refs.push(&bottom_sep);
    refs.push(&show);
    refs.push(&quit);
    menu.append_items(&refs).map_err(|err| err.to_string())?;
    Ok(detail)
}

fn menu_action(
    app: &AppHandle,
    kind: &str,
    generation: u64,
    index: usize,
) -> Result<MenuItem<tauri::Wry>, String> {
    let label = match kind {
        "enable" => "オンにする",
        "disable" => "オフにする",
        "remove" => "設定から外す",
        _ => "操作できません",
    };
    MenuItem::with_id(
        app,
        format!("{kind}-{generation}-{index}"),
        label,
        true,
        None::<&str>,
    )
    .map_err(|err| err.to_string())
}

fn item_refs<T>(items: &[T]) -> Vec<&dyn IsMenuItem<tauri::Wry>>
where
    T: IsMenuItem<tauri::Wry>,
{
    items
        .iter()
        .map(|item| item as &dyn IsMenuItem<tauri::Wry>)
        .collect()
}

fn handle_menu(app: &AppHandle, id: &str) {
    match tray_action(id) {
        TrayAction::Show => show_main(app),
        TrayAction::Quit => app.exit(0),
        TrayAction::Enable { generation, index } => apply_menu(app, "enable", generation, index),
        TrayAction::Disable { generation, index } => apply_menu(app, "disable", generation, index),
        TrayAction::Remove { generation, index } => apply_menu(app, "remove", generation, index),
        TrayAction::Ignore => {}
    }
}

fn apply_menu(app: &AppHandle, kind: &str, generation: u64, index: usize) {
    let app = app.clone();
    let kind = kind.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        apply_menu_blocking(&app, &kind, generation, index)
    });
}

fn apply_menu_blocking(app: &AppHandle, kind: &str, generation: u64, index: usize) {
    if matches!(kind, "enable" | "disable") {
        return apply_switch_menu(app, kind, generation, index);
    }
    let service = app.state::<Arc<AppService>>().inner().clone();
    let Ok(_guard) = service.registry_lock().lock() else {
        return;
    };
    let state = app.state::<Mutex<Session>>();
    let (config, root, path) = {
        let guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
        if guard.generation != generation {
            return;
        }
        (
            guard.config.clone(),
            guard.root.clone(),
            guard.paths.get(index).cloned(),
        )
    };
    let Some(path) = path else {
        return;
    };
    let options = registry_options(config.as_deref(), root.as_deref());
    let result = match kind {
        "enable" => set_enabled(&options, Path::new(&path), true),
        "disable" => set_enabled(&options, Path::new(&path), false),
        "remove" => remove_config(&options, Path::new(&path)),
        _ => return,
    };
    match result {
        Ok(report) => {
            if publish(app, state.inner(), config, root, &report.registry).is_err() {
                let _ = app.emit("registry-error", "トレイの表示を更新できませんでした。");
            }
            let _ = app.emit("registry-changed", &report);
        }
        Err(err) => {
            let _ = app.emit("registry-error", err.to_string());
        }
    }
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn tray_icon() -> tauri::image::Image<'static> {
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = dx * dx + dy * dy;
            let pixel = ((y * size + x) * 4) as usize;
            let color = if dist <= 11.5 * 11.5 {
                [36, 92, 73, 255]
            } else if dist <= 14.2 * 14.2 {
                [244, 241, 234, 255]
            } else {
                continue;
            };
            rgba[pixel..pixel + 4].copy_from_slice(&color);
        }
    }
    tauri::image::Image::new_owned(rgba, size, size)
}

/// Side of the menu bar icon in pixels: 18 points at 2x.
#[cfg(any(target_os = "macos", test))]
const TEMPLATE_SIZE: u32 = 36;

/// Two arrows chasing each other around a circle, like the app icon, in
/// black with coverage in alpha. Edges are anti-aliased with 4x4 samples.
#[cfg(any(target_os = "macos", test))]
fn template_tray_rgba() -> Vec<u8> {
    let size = TEMPLATE_SIZE as usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let mut hits = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = x as f32 + (sx as f32 + 0.5) / 4.0;
                    let py = y as f32 + (sy as f32 + 0.5) / 4.0;
                    if in_sync_mark(px, py) {
                        hits += 1;
                    }
                }
            }
            rgba[(y * size + x) * 4 + 3] = (hits * 255 / 16) as u8;
        }
    }
    rgba
}

#[cfg(target_os = "macos")]
fn template_tray_icon() -> tauri::image::Image<'static> {
    tauri::image::Image::new_owned(template_tray_rgba(), TEMPLATE_SIZE, TEMPLATE_SIZE)
}

/// Point test in pixel space. Angles are in degrees on screen, where 0 is
/// right and 90 is down, so increasing angle runs clockwise.
#[cfg(any(target_os = "macos", test))]
fn in_sync_mark(px: f32, py: f32) -> bool {
    const CENTER: f32 = TEMPLATE_SIZE as f32 / 2.0;
    const RADIUS: f32 = 12.4;
    const STROKE: f32 = 3.9;
    const HEAD: f32 = 5.0;
    const HEAD_ANGLE: f32 = 32.0;
    // Each arc ends where its arrowhead starts.
    const ARCS: [(f32, f32); 2] = [(195.0, 322.0), (15.0, 142.0)];
    let (dx, dy) = (px - CENTER, py - CENTER);
    let dist = (dx * dx + dy * dy).sqrt();
    let angle = dy.atan2(dx).to_degrees().rem_euclid(360.0);
    let at = |degrees: f32, radius: f32| {
        let r = degrees.to_radians();
        (CENTER + radius * r.cos(), CENTER + radius * r.sin())
    };
    ARCS.iter().any(|&(start, end)| {
        let on_arc = (dist - RADIUS).abs() <= STROKE / 2.0 && (start..=end).contains(&angle);
        let head = [
            at(end + HEAD_ANGLE, RADIUS),
            at(end, RADIUS + HEAD),
            at(end, RADIUS - HEAD),
        ];
        on_arc || in_triangle((px, py), head)
    })
}

#[cfg(any(target_os = "macos", test))]
fn in_triangle(p: (f32, f32), [a, b, c]: [(f32, f32); 3]) -> bool {
    let side = |u: (f32, f32), v: (f32, f32)| (v.0 - u.0) * (p.1 - u.1) - (v.1 - u.1) * (p.0 - u.0);
    let (d1, d2, d3) = (side(a, b), side(b, c), side(c, a));
    let negative = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let positive = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(negative && positive)
}

fn stopped(message: String) -> RegistryReport {
    RegistryReport {
        config_path: String::new(),
        vcc_root: String::new(),
        message,
        used_source: None,
        warnings: Vec::new(),
        projects: Vec::new(),
        tray: tray_summary(&[]),
        config_readable: false,
        config_writable: false,
    }
}

fn scope_from(config: Option<String>, root: Option<String>) -> (Option<PathBuf>, Option<PathBuf>) {
    (optional_path(config), optional_path(root))
}

fn optional_path(value: Option<String>) -> Option<PathBuf> {
    let text = value?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn require_path(path: String) -> Result<PathBuf, String> {
    optional_path(Some(path)).ok_or_else(|| "フォルダのパスを入力してください。".to_string())
}

fn menu_label(text: &str) -> String {
    text.replace('&', "&&")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayAction {
    Show,
    Quit,
    Enable { generation: u64, index: usize },
    Disable { generation: u64, index: usize },
    Remove { generation: u64, index: usize },
    Ignore,
}

/// Menu ids are `show-<generation>`, `quit-<generation>`, or
/// `<enable|disable|remove>-<generation>-<index>`. Anything else is ignored,
/// including a bare `quit`, so the exit path can be tested without a window.
fn tray_action(id: &str) -> TrayAction {
    if let Some(rest) = id.strip_prefix("show-") {
        if digits(rest) {
            return TrayAction::Show;
        }
    }
    if let Some(rest) = id.strip_prefix("quit-") {
        if digits(rest) {
            return TrayAction::Quit;
        }
    }
    match split_menu_id(id) {
        Some(("enable", generation, index)) => TrayAction::Enable { generation, index },
        Some(("disable", generation, index)) => TrayAction::Disable { generation, index },
        Some(("remove", generation, index)) => TrayAction::Remove { generation, index },
        _ => TrayAction::Ignore,
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|ch| ch.is_ascii_digit())
}

fn split_menu_id(id: &str) -> Option<(&str, u64, usize)> {
    let (kind, rest) = id.split_once('-')?;
    let (generation, index) = rest.split_once('-')?;
    if generation.is_empty() || index.is_empty() || index.contains('-') {
        return None;
    }
    match kind {
        "enable" | "disable" | "remove" => {
            Some((kind, generation.parse().ok()?, index.parse().ok()?))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        menu_label, optional_path, split_menu_id, template_tray_rgba, tray_action, TrayAction,
        TEMPLATE_SIZE,
    };

    #[test]
    fn blocking_commands_leave_the_async_executor_responsive() {
        use std::sync::mpsc;
        use std::time::Duration;
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        tauri::async_runtime::block_on(async move {
            let caller = std::thread::current().id();
            let applying = tauri::async_runtime::spawn(super::blocking(move || {
                assert_ne!(std::thread::current().id(), caller);
                started_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|err| err.to_string())?;
                Ok(())
            }));
            super::blocking(move || {
                started_rx
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|err| err.to_string())?;
                Ok(())
            })
            .await
            .unwrap();
            // A second command completes while the first is still applying.
            assert_eq!(super::blocking(|| Ok(42)).await.unwrap(), 42);
            release_tx.send(()).unwrap();
            applying.await.unwrap().unwrap();
        });
    }

    #[test]
    fn blank_scope_uses_the_platform_default() {
        assert!(optional_path(None).is_none());
        assert!(optional_path(Some("   ".to_string())).is_none());
        let path = optional_path(Some(
            "  C:\\vcc-git-sync-sandbox\\config.toml  ".to_string(),
        ))
        .expect("path");
        assert_eq!(
            path,
            std::path::PathBuf::from("C:\\vcc-git-sync-sandbox\\config.toml")
        );
    }

    #[test]
    fn menu_ids_include_the_generation() {
        assert_eq!(split_menu_id("enable-3-1"), Some(("enable", 3, 1)));
        assert_eq!(split_menu_id("disable-0-0"), Some(("disable", 0, 0)));
        assert_eq!(split_menu_id("remove-9-2"), Some(("remove", 9, 2)));
        assert!(split_menu_id("show").is_none());
        assert!(split_menu_id("show-1").is_none());
        assert!(split_menu_id("enable-3").is_none());
        assert!(split_menu_id("noop-3-1").is_none());
        assert!(split_menu_id("enable-3-1-extra").is_none());
    }

    #[test]
    fn quit_is_only_the_generated_tray_id() {
        assert_eq!(tray_action("quit-4"), TrayAction::Quit);
        assert_eq!(tray_action("show-4"), TrayAction::Show);
        assert_eq!(
            tray_action("enable-4-0"),
            TrayAction::Enable {
                generation: 4,
                index: 0
            }
        );
        assert_eq!(
            tray_action("disable-4-1"),
            TrayAction::Disable {
                generation: 4,
                index: 1
            }
        );
        assert_eq!(tray_action("quit"), TrayAction::Ignore);
        assert_eq!(tray_action("quit-"), TrayAction::Ignore);
        assert_eq!(tray_action("quit-4-extra"), TrayAction::Ignore);
        assert_eq!(tray_action("detail-4"), TrayAction::Ignore);
        assert_eq!(tray_action("noop-4-0"), TrayAction::Ignore);
    }

    #[test]
    fn menu_labels_escape_mnemonics() {
        assert_eq!(menu_label("A&B"), "A&&B");
        assert_eq!(menu_label("停止中"), "停止中");
    }

    #[test]
    fn switch_boundary_detects_starting_and_unity_transitions() {
        let starting = vec![("/p".to_string(), "starting".to_string())];
        let idle = vec![("/p".to_string(), "idle".to_string())];
        let unity = vec![("/p".to_string(), "unity-running".to_string())];
        let offline = vec![("/p".to_string(), "offline".to_string())];
        assert!(super::switch_boundary_crossed(&starting, &idle));
        assert!(super::switch_boundary_crossed(&idle, &unity));
        assert!(super::switch_boundary_crossed(&unity, &idle));
        assert!(!super::switch_boundary_crossed(&idle, &offline));
        assert!(!super::switch_boundary_crossed(&idle, &idle));
    }

    #[test]
    fn tray_tooltip_includes_app_name_and_state() {
        assert_eq!(
            super::tray_tooltip("同期済み 1 件"),
            "vcc-git-sync - 同期済み 1 件"
        );
        assert_eq!(super::tray_tooltip("停止中"), "vcc-git-sync - 停止中");
    }

    #[test]
    fn tray_icon_files_are_present() {
        let png = include_bytes!("../icons/icon.png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 32);
        let ico = include_bytes!("../icons/icon.ico");
        assert!(ico.starts_with(&[0, 0, 1, 0]));
        assert!(ico.len() > 64);
    }

    #[test]
    fn the_menu_bar_template_is_black_and_turns_onto_itself() {
        let size = TEMPLATE_SIZE as usize;
        let rgba = template_tray_rgba();
        assert_eq!(rgba.len(), size * size * 4);
        let alpha = |x: usize, y: usize| rgba[(y * size + x) * 4 + 3];
        // A template image is black; only alpha carries the shape.
        assert!(rgba
            .chunks(4)
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0));
        // Clear corners and middle, some solid ink on the ring.
        for (x, y) in [(0, 0), (size - 1, 0), (0, size - 1), (size / 2, size / 2)] {
            assert_eq!(alpha(x, y), 0, "({x}, {y})");
        }
        let solid = rgba.chunks(4).filter(|px| px[3] == 255).count();
        assert!(solid > 120 && solid < size * size / 2, "{solid}");
        // The two arrows are the same shape turned half a circle.
        for y in 0..size {
            for x in 0..size {
                let (a, b) = (alpha(x, y), alpha(size - 1 - x, size - 1 - y));
                assert!(a.abs_diff(b) <= 64, "({x}, {y}): {a} vs {b}");
            }
        }
        if std::env::var_os("VCC_GIT_SYNC_PRINT_TRAY").is_some() {
            for y in 0..size {
                let row: String = (0..size)
                    .map(|x| match alpha(x, y) {
                        0 => ' ',
                        1..=127 => '+',
                        _ => '#',
                    })
                    .collect();
                println!("{row}");
            }
        }
    }
}
