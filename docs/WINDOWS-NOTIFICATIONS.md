# Windows desktop notifications

The resident desktop registers `app.vcc-git-sync.desktop` (from
`apps/desktop/tauri.conf.json`) under
`HKCU\Software\Classes\AppUserModelId` with the product display name at each
startup. Registration overwrites only `DisplayName`, requires no administrator
rights, and works when running the executable directly. It uses `reg.exe` through
the shared process helper after the GUI enables hidden child consoles. The
process AUMID is set before Tauri creates windows. Registration failures do not
stop synchronization; they are reported to stderr and the window's error event.

The Windows notice hook sends through notify-rust with an explicit app ID,
regardless of the executable's directory. macOS and Linux retain the Tauri
notification plugin. Notices are still recorded before the OS notification hook
runs; a failed toast does not remove a notice or interrupt synchronization.

## Why a separate Windows path is needed

Checked against the Cargo registry sources locked by this repository:

- `tauri-plugin-notification 2.8.1`, `src/desktop.rs`: it starts with the Tauri
  identifier, but deliberately omits `Notification::app_id` when the executable's
  parent directory ends with `target\debug` or `target\release`. Its asynchronous
  send also discards the underlying notification error.
- `notify-rust 4.19.0`, `src/windows.rs`: a missing app ID falls back to
  `Toast::POWERSHELL_APP_ID`; it does not read the process AUMID.
- `tauri-winrt-notification 0.8.1`, `src/lib.rs`: `Toast::show` calls
  `CreateToastNotifierWithId` with the supplied ID. Its
  `examples/unpackaged_app.rs` demonstrates per-user AppUserModelId registration.

Consequently, setting only the process AUMID would not repair direct runs from
`target\release`. Runs elsewhere also need the app's identity registered without
relying on an installer. Windows owns the notification preferences under
`Notifications\Settings`; the app does not create or change those values.

Microsoft documents the requirement to set the process ID before presenting UI:
[SetCurrentProcessExplicitAppUserModelID](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-setcurrentprocessexplicitappusermodelid).
The [Toolkit's unpackaged registration implementation](https://github.com/CommunityToolkit/WindowsCommunityToolkit/blob/main/Microsoft.Toolkit.Uwp.Notifications/Toasts/Compat/ToastNotificationManagerCompat.cs)
also uses the per-user AppUserModelId key and DisplayName value.

## Device verification (a Windows 11 PC)

1. Exit the previous desktop process and run the new
   `target\release\vcc-git-sync-desktop.exe` as the normal user.
2. Check `reg query HKCU\Software\Classes\AppUserModelId\app.vcc-git-sync.desktop`:
   `DisplayName` should be `vcc-git-sync`. Restart twice to check repeatability and
   verify no console flashes.
3. Trigger a fresh lock, offline, conflict, and error notice using sandbox projects.
   Confirm each appears as an vcc-git-sync toast and remains in the in-window list.
   Use a fresh notice for each attempt; existing notices are not replayed at startup.
4. Check Windows notification settings / notification center after a send. If a
   banner is suppressed, check Windows notification permissions and Do Not Disturb.
5. Repeat from an executable directory outside `target`, and with `--background`.
   Notification click activation / relaunch is not implemented by this change.
6. Check the tray tooltip on startup with enabled projects, then through stopped,
   offline, locked, conflict, and synced states. It should contain only the current
   state. The old code did not concatenate labels, but initialized the shell icon
   with a hardcoded `停止中`; it now uses the current state at icon creation and
   retries any failed tooltip update on the next polling cycle. Check the shell's
   remembered icon name as well; its display behavior requires a real desktop.

Unit tests validate the registration arguments and AUMID encoding without writing
to the registry, setting a test process identity, or showing toasts. CI compilation
and tests cannot establish that Windows actually displayed a banner.
