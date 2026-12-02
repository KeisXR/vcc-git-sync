// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Portable Windows runs need the same registered identity as installed runs.
//! Do not write Notifications/Settings: those values belong to Windows and
//! include the user's notification preferences.

use tauri::{AppHandle, Emitter};
#[cfg(not(windows))]
use tauri_plugin_notification::NotificationExt;
use vcc_git_sync::autosync::SyncNotice;
use vcc_git_sync::service::notice_title;

/// Run before Tauri creates any windows, and before sync workers can send notices.
pub fn initialize(config: &tauri::Config) -> Result<(), String> {
    #[cfg(windows)]
    {
        let app_id = wide_app_id(&config.identifier)?;
        #[link(name = "shell32")]
        extern "system" {
            fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
        }
        // SAFETY: app_id is a validated, NUL-terminated UTF-16 string that lives
        // through the call. The API copies it and does not retain the pointer.
        let result = unsafe { SetCurrentProcessExplicitAppUserModelID(app_id.as_ptr()) };
        if result < 0 {
            return Err(format!(
                "SetCurrentProcessExplicitAppUserModelID: {result:#010x}"
            ));
        }
        let name = config.product_name.as_deref().unwrap_or(&config.identifier);
        let args = registration_args(&config.identifier, name)?;
        let output = vcc_git_sync::process::command("reg.exe")
            .args(args)
            .output()
            .map_err(|err| format!("通知のアプリ登録に失敗しました: reg.exe: {err}"))?;
        if !output.status.success() {
            return Err(format!("通知のアプリ登録に失敗しました: {}", output.status));
        }
    }
    #[cfg(not(windows))]
    let _ = config;
    Ok(())
}

pub fn show(app: &AppHandle, notice: &SyncNotice) {
    let app = app.clone();
    let title = notice_title(notice).to_string();
    // The Git detail stays in the app's notice list; the toast gets the sentence.
    let body = format!(
        "{}\n{}",
        notice.title,
        vcc_git_sync::failure_text::without_detail(&notice.message)
    );
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        let result = notify_rust::Notification::new()
            // Always explicit: the plugin skips this in target/{debug,release},
            // and notify-rust otherwise falls back to PowerShell's identity.
            .app_id(&app.config().identifier)
            .summary(&title)
            .body(&body)
            .show()
            .map(|_| ())
            .map_err(|err| err.to_string());
        #[cfg(not(windows))]
        let result = app
            .notification()
            .builder()
            .title(title)
            .body(body)
            .show()
            .map_err(|err| err.to_string());
        if let Err(err) = result {
            let message = format!("OS 通知を表示できませんでした: {err}");
            eprintln!("{message}");
            let _ = app.emit("registry-error", message);
        }
    });
}

#[cfg(any(windows, test))]
fn wide_app_id(identifier: &str) -> Result<Vec<u16>, String> {
    // AUMIDs allow at most 128 UTF-16 code units and no spaces. Restrict our
    // configured ID to a single registry subkey as well.
    let wide: Vec<u16> = identifier.encode_utf16().collect();
    if wide.is_empty()
        || wide.len() > 128
        || identifier
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '/')
    {
        return Err("通知のアプリ ID が不正です".to_string());
    }
    Ok(wide.into_iter().chain([0]).collect())
}

#[cfg(any(windows, test))]
fn registration_args(identifier: &str, display_name: &str) -> Result<Vec<String>, String> {
    wide_app_id(identifier)?;
    if display_name.is_empty() || display_name.contains('\0') {
        return Err("通知のアプリ名が不正です".to_string());
    }
    // Pass separate arguments directly to reg.exe, never through a shell.
    // /f makes repeated launches idempotent; no admin rights or installer needed.
    Ok(vec![
        "add".into(),
        format!(r"HKCU\Software\Classes\AppUserModelId\{identifier}"),
        "/v".into(),
        "DisplayName".into(),
        "/t".into(),
        "REG_SZ".into(),
        "/d".into(),
        display_name.into(),
        "/f".into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_per_user_repeatable_and_preserves_display_name() {
        let context: tauri::Context<tauri::Wry> = tauri::generate_context!();
        let config = context.config();
        assert_eq!(config.identifier, "app.vcc-git-sync.desktop");
        let name = "vcc-git-sync & \"portable\"";
        let args = registration_args(&config.identifier, name).unwrap();
        assert_eq!(args, registration_args(&config.identifier, name).unwrap());
        assert_eq!(
            args,
            [
                "add",
                r"HKCU\Software\Classes\AppUserModelId\app.vcc-git-sync.desktop",
                "/v",
                "DisplayName",
                "/t",
                "REG_SZ",
                "/d",
                name,
                "/f",
            ]
        );
    }

    #[test]
    fn app_id_is_validated_and_nul_terminated_for_the_shell_api() {
        assert_eq!(
            wide_app_id("app.vcc-git-sync.desktop").unwrap().last(),
            Some(&0)
        );
        assert!(wide_app_id(&"a".repeat(128)).is_ok());
        for id in [
            "",
            "a b",
            "a\0b",
            "a\nb",
            r"a\b",
            "a/b",
            &"a".repeat(129),
            &"😀".repeat(65),
        ] {
            assert!(wide_app_id(id).is_err(), "{id:?}");
        }
        assert!(registration_args("app.test", "").is_err());
        assert!(registration_args("app.test", "a\0b").is_err());
    }
}
