// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Where the Unity editor for a project is (DESIGN §10.1 step 5).
//!
//! The engine's launch starts the executable it is given with
//! `-projectPath <path>` (the CLI passes `--unity-exe`). The resident app has
//! no such argument, so this module picks the executable from the setting
//! "Unity の場所" and the project's `ProjectSettings/ProjectVersion.txt`:
//!
//! - The setting names a file: that file is the editor.
//! - The setting names a macOS `.app` bundle: `Contents/MacOS/Unity` in it.
//! - The setting names a folder: it is a Unity Hub editors folder, and the
//!   project's version is looked up under it.
//! - The setting is empty: the Unity Hub default editors folder of this OS.
//!
//! Nothing is started or written here. Reading other Unity Hub records
//! (`secondaryInstallPath.json`, editors added by hand) is left for M5.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// `m_EditorVersion` from `ProjectSettings/ProjectVersion.txt`.
pub fn project_unity_version(project: &Path) -> Option<String> {
    let text =
        fs::read_to_string(project.join("ProjectSettings").join("ProjectVersion.txt")).ok()?;
    crate::strip_bom(&text)
        .lines()
        .find_map(|line| line.trim().strip_prefix("m_EditorVersion:"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The Unity Hub editors folder that Hub uses when nothing else is set.
pub fn default_editors_root() -> Option<PathBuf> {
    if cfg!(windows) {
        let base = std::env::var_os("ProgramFiles")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        Some(base.join("Unity").join("Hub").join("Editor"))
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from("/Applications/Unity/Hub/Editor"))
    } else {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(|home| PathBuf::from(home).join("Unity").join("Hub").join("Editor"))
    }
}

/// The executable inside one installed version folder, for every layout Hub
/// uses (Windows, macOS, Linux). Only an existing file is returned.
fn in_version_folder(folder: &Path) -> Option<PathBuf> {
    [
        folder.join("Editor").join("Unity.exe"),
        folder
            .join("Unity.app")
            .join("Contents")
            .join("MacOS")
            .join("Unity"),
        folder.join("Editor").join("Unity"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn in_bundle(bundle: &Path) -> Option<PathBuf> {
    let exe = bundle.join("Contents").join("MacOS").join("Unity");
    exe.is_file().then_some(exe)
}

/// The editor to start for `project`. `configured` is the setting (may be
/// empty). The error says which version was looked for and where.
pub fn find_editor(project: &Path, configured: &str) -> Result<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let path = PathBuf::from(configured);
        if !path.is_absolute() {
            return Err(Error::message(
                "設定の「Unity の場所」は絶対パスで入力してください。",
            ));
        }
        if path.is_file() {
            return Ok(path);
        }
        if path.is_dir() {
            if path.extension().is_some_and(|ext| ext == "app") {
                return in_bundle(&path).ok_or_else(|| {
                    Error::message(format!(
                        "{} の中に Unity の実行ファイル（Contents/MacOS/Unity）がありません。",
                        path.display()
                    ))
                });
            }
            return by_version(project, &path);
        }
        return Err(Error::message(format!(
            "設定の「Unity の場所」（{}）が見つかりません。",
            path.display()
        )));
    }
    match default_editors_root() {
        Some(root) => by_version(project, &root),
        None => Err(Error::message(
            "Unity Hub の標準の場所が分かりません。設定の「Unity の場所」に Unity の実行ファイルを入力してください。",
        )),
    }
}

fn by_version(project: &Path, root: &Path) -> Result<PathBuf> {
    let version = project_unity_version(project).ok_or_else(|| {
        Error::message(
            "ProjectSettings/ProjectVersion.txt から Unity のバージョンを読めません。設定の「Unity の場所」に Unity の実行ファイルを入力してください。",
        )
    })?;
    in_version_folder(&root.join(&version)).ok_or_else(|| {
        Error::message(format!(
            "Unity {version} が {} にありません。Unity Hub でこのバージョンを入れるか、設定の「Unity の場所」に Unity の実行ファイル（またはエディタを入れたフォルダ）を入力してください。",
            root.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "vcc-git-sync-editor-{name}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn project(root: &Path, version: &str) -> PathBuf {
        let project = root.join("project");
        fs::create_dir_all(project.join("ProjectSettings")).unwrap();
        fs::write(
            project.join("ProjectSettings").join("ProjectVersion.txt"),
            format!("m_EditorVersion: {version}\nm_EditorVersionWithRevision: {version} (abc)\n"),
        )
        .unwrap();
        project
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }

    #[test]
    fn the_project_version_is_read_after_a_utf8_bom() {
        let tmp = Dir::new("bom");
        let project = tmp.0.join("project");
        fs::create_dir_all(project.join("ProjectSettings")).unwrap();
        fs::write(
            project.join("ProjectSettings").join("ProjectVersion.txt"),
            "\u{feff}m_EditorVersion: 2022.3.22f1\r\n",
        )
        .unwrap();
        assert_eq!(
            project_unity_version(&project).as_deref(),
            Some("2022.3.22f1")
        );
    }

    #[test]
    fn a_hub_folder_is_searched_by_the_project_version_in_every_layout() {
        let tmp = Dir::new("layouts");
        let project = project(&tmp.0, "2022.3.22f1");
        let root = tmp.0.join("Hub").join("Editor");
        let text = root.display().to_string();
        // Another version only: refused with the version and the folder.
        touch(&root.join("2021.3.1f1").join("Editor").join("Unity.exe"));
        let err = find_editor(&project, &text).unwrap_err().to_string();
        assert!(err.contains("2022.3.22f1"), "{err}");
        assert!(err.contains(&text), "{err}");
        for rel in [
            ["Editor", "Unity.exe"].as_slice(),
            ["Unity.app", "Contents", "MacOS", "Unity"].as_slice(),
            ["Editor", "Unity"].as_slice(),
        ] {
            let version = root.join("2022.3.22f1");
            let _ = fs::remove_dir_all(&version);
            let exe = rel.iter().fold(version, |path, part| path.join(part));
            touch(&exe);
            assert_eq!(find_editor(&project, &text).unwrap(), exe);
        }
    }

    #[test]
    fn a_file_or_a_bundle_is_used_as_given_and_a_relative_path_is_refused() {
        let tmp = Dir::new("given");
        let project = project(&tmp.0, "2022.3.22f1");
        let exe = tmp.0.join("my-unity");
        touch(&exe);
        assert_eq!(
            find_editor(&project, &format!("  {}  ", exe.display())).unwrap(),
            exe
        );
        let bundle = tmp.0.join("Unity.app");
        let inner = bundle.join("Contents").join("MacOS").join("Unity");
        fs::create_dir_all(&bundle).unwrap();
        assert!(find_editor(&project, &bundle.display().to_string()).is_err());
        touch(&inner);
        assert_eq!(
            find_editor(&project, &bundle.display().to_string()).unwrap(),
            inner
        );
        assert!(find_editor(&project, "relative/Unity").is_err());
        let missing = tmp.0.join("missing");
        let err = find_editor(&project, &missing.display().to_string())
            .unwrap_err()
            .to_string();
        assert!(err.contains("見つかりません"), "{err}");
    }

    #[test]
    fn a_project_without_a_version_names_the_setting() {
        let tmp = Dir::new("noversion");
        let project = tmp.0.join("bare");
        fs::create_dir_all(&project).unwrap();
        let err = find_editor(&project, &tmp.0.display().to_string())
            .unwrap_err()
            .to_string();
        assert!(err.contains("ProjectVersion.txt"), "{err}");
        assert_eq!(project_unity_version(&project), None);
    }
}
