// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Separate test binary: GUI opt-in must not change other tests' CLI defaults.
#[cfg(windows)]
#[test]
fn gui_children_have_no_console_and_keep_all_three_pipes() {
    use std::io::Write;
    use std::process::Stdio;

    vcc_git_sync::process::hide_child_consoles();
    let script = r#"
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class ConsoleProbe { [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow(); }';
[Console]::Out.WriteLine([ConsoleProbe]::GetConsoleWindow().ToInt64());
[Console]::Out.WriteLine([Console]::ReadLine());
[Console]::Error.WriteLine('stderr preserved');
"#;
    let mut child = vcc_git_sync::process::command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin preserved\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).replace('\r', ""),
        "0\nstdin preserved\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "stderr preserved"
    );
}

#[test]
fn unity_detection_starts_commands_only_through_the_process_module() {
    let text = include_str!("../src/unity.rs");
    assert!(!text.contains("Command::new("), "use process::command");
}

#[cfg(windows)]
#[test]
fn the_windows_lister_works_after_the_gui_opt_in() {
    use vcc_git_sync::unity::{ProcessLister, SystemLister};
    vcc_git_sync::process::hide_child_consoles();
    let found = SystemLister.list_unity();
    assert!(found.is_ok(), "{found:?}");
}
