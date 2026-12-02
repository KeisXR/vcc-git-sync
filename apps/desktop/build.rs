// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

fn main() {
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "project_list",
            "project_enable",
            "project_disable",
            "project_add",
            "project_remove",
            "sync_status",
            "notices_dismiss",
            "conflict_view",
            "conflict_apply",
            "token_state",
            "token_register",
            "token_forget",
            "token_connect",
            "token_pair",
            "token_connection_string",
            "autostart_get",
            "autostart_set",
            "settings_get",
            "settings_set",
            "server_set",
            "server_projects",
            "server_clone",
            "onboard_plan",
            "onboard_run",
            "onboard_copy",
            "onboard_in_place",
            "onboard_abandon",
            "folder_open",
            "project_switch_off",
            "project_switch_on",
            "project_relocate",
            "unity_launch",
            "recover_view",
            "recover_apply",
        ]),
    ))
    .expect("failed to run the Tauri build script")
}
