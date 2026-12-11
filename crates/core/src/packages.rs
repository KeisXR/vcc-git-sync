// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Package classification and a sandbox-only `vrc-get resolve` observation.
//!
//! The agreed M0 default tracks `Packages/manifest.json`,
//! `Packages/packages-lock.json`, and `Packages/vpm-manifest.json` only.
//! A directory is VPM-managed when its `package.json` `name` and `version`
//! match `vpm-manifest.json` `locked`. ALCOM writes those folders as
//! `source: embedded` / `version: file:<name>` in `packages-lock.json`, so
//! that file is not used for this decision. Handmade folders, and folders
//! whose `package.json` is missing or disagrees with `locked`, stay tracked.
//! `--track-packages-content` is the only switch that tracks VPM bodies.

use std::fs;
use std::path::Path;
use std::process::Stdio;

use serde::Serialize;

use crate::error::{Error, Result};
use crate::git_ops::unity_lockfile_present;
use crate::pathsafe::{git_posix_path, same_path};
use crate::sandbox::require_sync_target;
use crate::snapshot::sha256_file;
use crate::templates::PackageSyncPlan;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PackageEntry {
    pub name: String,
    pub class: String,
    pub version: Option<String>,
    pub source: Option<String>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PackageReport {
    pub fetchability_verified: bool,
    pub track_contents: bool,
    pub vrc_get_available: bool,
    pub detail: String,
    pub packages: Vec<PackageEntry>,
    pub file_dependencies: Vec<String>,
    /// Package directories whose files stay in Git.
    pub tracked_dirs: Vec<String>,
    /// Locked packages whose bodies are not committed.
    pub ignored_dirs: Vec<String>,
    pub sync_plan: PackageSyncPlan,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolveObservation {
    pub ran: bool,
    pub program: String,
    pub project: String,
    pub exit_code: Option<i32>,
    pub vpm_manifest_before: Option<String>,
    pub vpm_manifest_after: Option<String>,
    pub packages_lock_before: Option<String>,
    pub packages_lock_after: Option<String>,
    pub vpm_manifest_changed: bool,
    pub packages_lock_changed: bool,
    pub output: String,
}

const LOCAL_WARNING: &str = "vpm-manifest.json に無いので追跡します（手制作・ローカル）";
const MISMATCH_WARNING: &str = "package.json の name/version が vpm-manifest.json の locked と一致しないので追跡します（ローカル改造の可能性）";
const UNREADABLE_WARNING: &str =
    "package.json が無い、または読めないので追跡します（ローカル改造の可能性）";
const VRC_GET_MISSING: &str = "vrc-get が PATH にありません。VPM パッケージの中身はこの PC では vrc-get resolve で復元できません。";

pub fn classify_packages(project: &Path) -> Result<PackageReport> {
    classify_packages_with(project, false)
}

pub fn classify_packages_with(project: &Path, track_contents: bool) -> Result<PackageReport> {
    let manifest = read_vpm_manifest(project)?;
    let mut folders = Vec::new();
    let packages_dir = project.join("Packages");
    if let Ok(entries) = fs::read_dir(&packages_dir) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            folders.push(name);
        }
    }
    folders.sort();

    let mut packages = Vec::new();
    let mut tracked_dirs = Vec::new();
    let mut ignored_dirs = Vec::new();
    let mut listed = std::collections::BTreeSet::new();
    for folder in &folders {
        let pkg = read_package_json(&packages_dir.join(folder));
        let in_manifest = manifest.mentions(folder)
            || pkg
                .as_ref()
                .is_some_and(|item| manifest.mentions(&item.name));
        let matches_locked = pkg.as_ref().is_some_and(|item| {
            folder == &item.name
                && manifest.locked_version(&item.name) == Some(item.version.as_str())
        });
        let (class, warning) = if matches_locked {
            ("vpm", None)
        } else if !in_manifest {
            ("local", Some(LOCAL_WARNING.to_string()))
        } else if pkg.is_none() {
            ("modified", Some(UNREADABLE_WARNING.to_string()))
        } else {
            ("modified", Some(MISMATCH_WARNING.to_string()))
        };
        let warning = if track_contents { None } else { warning };
        if matches_locked && !track_contents {
            ignored_dirs.push(folder.clone());
        } else {
            tracked_dirs.push(folder.clone());
        }
        let _ = listed.insert(folder.clone());
        if let Some(pkg) = &pkg {
            let _ = listed.insert(pkg.name.clone());
        }
        packages.push(PackageEntry {
            name: folder.clone(),
            class: class.to_string(),
            version: pkg.as_ref().map(|item| item.version.clone()),
            source: manifest.url(folder),
            warning,
        });
    }
    for (name, locked) in &manifest.locked {
        if listed.contains(name) {
            continue;
        }
        packages.push(PackageEntry {
            name: name.clone(),
            class: "vpm".to_string(),
            version: Some(locked.version.clone()),
            source: locked.url.clone(),
            warning: None,
        });
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name).then(a.class.cmp(&b.class)));
    tracked_dirs.sort();
    tracked_dirs.dedup();
    ignored_dirs.sort();
    ignored_dirs.dedup();
    let file_dependencies = read_file_dependencies(project)?;
    let vrc_get_available = vrc_get_on_path();
    let detail = if track_contents {
        "--track-packages-content のため、Packages の中身も追跡します。".to_string()
    } else {
        "既定では manifest.json、packages-lock.json、vpm-manifest.json だけを追跡します。\
         package.json の name と version が vpm-manifest.json の locked と一致するフォルダの中身は同期しません。\
         packages-lock.json の embedded / file: では判定しません。"
            .to_string()
    };
    Ok(PackageReport {
        fetchability_verified: false,
        track_contents,
        vrc_get_available,
        detail,
        packages,
        file_dependencies,
        sync_plan: PackageSyncPlan {
            track_contents,
            track_dirs: tracked_dirs.clone(),
        },
        tracked_dirs,
        ignored_dirs,
    })
}

pub fn package_warnings(report: &PackageReport) -> Vec<String> {
    let mut warnings = Vec::new();
    if !report.vrc_get_available {
        warnings.push(VRC_GET_MISSING.to_string());
    }
    if report.track_contents {
        warnings.push("Packages の中身を追跡します（--track-packages-content）。".to_string());
    } else if !report.ignored_dirs.is_empty() {
        warnings.push(
            "vpm-manifest.json の locked と package.json の name/version が一致するパッケージの中身は追跡しません。各 PC で vrc-get resolve が必要です。"
                .to_string(),
        );
    }
    for entry in &report.packages {
        if let Some(warning) = &entry.warning {
            warnings.push(format!("{}: {warning}", entry.name));
        }
    }
    for dep in &report.file_dependencies {
        warnings.push(format!(
            "{dep}: manifest.json の file: 参照はプロジェクトの外を指すため同期できません"
        ));
    }
    warnings
}

/// Run `vrc-get resolve -p <sandbox>` and record hashes of the two JSON files.
pub fn observe_resolve(project: &Path) -> Result<ResolveObservation> {
    observe_resolve_with(project, "vrc-get")
}

pub fn observe_resolve_with(project: &Path, program: &str) -> Result<ResolveObservation> {
    require_sync_target(project)?;
    if unity_lockfile_present(project) {
        return Err(Error::UnityOpen {
            operation: "resolve".to_string(),
        });
    }
    if program.is_empty() || program.contains(['\0', '\n', '\r']) || program.starts_with('-') {
        return Err(Error::safety("refusing to launch this resolve program"));
    }
    let project_arg = git_posix_path(project)?;
    if !same_path(project, Path::new(&project_arg))? {
        return Err(Error::safety(
            "refusing to resolve a path that does not match the sandbox",
        ));
    }
    let args = ["resolve", "-p", project_arg.as_str()];
    if !resolve_args_ok(&args, project)? {
        return Err(Error::safety(
            "refusing a resolve command that is not `resolve -p <sandbox>`",
        ));
    }

    let vpm = project.join("Packages").join("vpm-manifest.json");
    let lock = project.join("Packages").join("packages-lock.json");
    let vpm_before = hash_opt(&vpm)?;
    let lock_before = hash_opt(&lock)?;

    // `resolve` downloads packages; a generous bound keeps a stalled
    // download from holding the sync forever.
    let deadline = std::time::Instant::now() + RESOLVE_TIME_LIMIT;
    let output = crate::process::output_with_stop(
        crate::process::command(program)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null()),
        std::time::Duration::from_millis(100),
        &mut || std::time::Instant::now() >= deadline,
    );
    let output = match output {
        Ok(Some(output)) => output,
        Ok(None) => {
            return Err(Error::message(format!(
                "{program} resolve が {} 分たっても終わらないので止めました",
                RESOLVE_TIME_LIMIT.as_secs() / 60
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::message(format!(
                "{program} was not found; resolve was not run and no project file was changed by this tool"
            )));
        }
        Err(err) => return Err(Error::io(project, err)),
    };

    let vpm_after = hash_opt(&vpm)?;
    let lock_after = hash_opt(&lock)?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Ok(ResolveObservation {
        ran: true,
        program: program.to_string(),
        project: project_arg,
        exit_code: output.status.code(),
        vpm_manifest_changed: vpm_before != vpm_after,
        packages_lock_changed: lock_before != lock_after,
        vpm_manifest_before: vpm_before,
        vpm_manifest_after: vpm_after,
        packages_lock_before: lock_before,
        packages_lock_after: lock_after,
        output: text,
    })
}

fn resolve_args_ok(args: &[&str], project: &Path) -> Result<bool> {
    let ["resolve", "-p", path] = args else {
        return Ok(false);
    };
    if path.starts_with('-') {
        return Ok(false);
    }
    same_path(project, Path::new(path))
}

const RESOLVE_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn vrc_get_on_path() -> bool {
    // Only whether it starts; a `--version` that hangs is cut off.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    crate::process::output_with_stop(
        crate::process::command("vrc-get")
            .arg("--version")
            .stdin(Stdio::null()),
        std::time::Duration::from_millis(50),
        &mut || std::time::Instant::now() >= deadline,
    )
    .is_ok()
}

struct LockedEntry {
    version: String,
    url: Option<String>,
}

struct VpmManifest {
    locked: std::collections::BTreeMap<String, LockedEntry>,
    dependencies: std::collections::BTreeSet<String>,
}

impl VpmManifest {
    fn mentions(&self, name: &str) -> bool {
        self.locked.contains_key(name) || self.dependencies.contains(name)
    }

    fn locked_version(&self, name: &str) -> Option<&str> {
        self.locked.get(name).map(|entry| entry.version.as_str())
    }

    fn url(&self, name: &str) -> Option<String> {
        self.locked.get(name).and_then(|entry| entry.url.clone())
    }
}

struct PackageJson {
    name: String,
    version: String,
}

fn read_vpm_manifest(project: &Path) -> Result<VpmManifest> {
    let path = project.join("Packages").join("vpm-manifest.json");
    if !path.is_file() {
        return Ok(VpmManifest {
            locked: std::collections::BTreeMap::new(),
            dependencies: std::collections::BTreeSet::new(),
        });
    }
    let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let value = parse_json(&text)
        .map_err(|err| Error::message(format!("could not parse {}: {err}", path.display())))?;
    let mut locked = std::collections::BTreeMap::new();
    if let Some(entries) = value.get("locked").and_then(|v| v.as_object()) {
        for (name, body) in entries {
            let Some(version) = body.get("version").and_then(|v| v.as_str()) else {
                continue;
            };
            let version = version.trim();
            if version.is_empty() {
                continue;
            }
            let url = body
                .get("url")
                .or_else(|| body.get("repository"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            locked.insert(
                name.clone(),
                LockedEntry {
                    version: version.to_string(),
                    url,
                },
            );
        }
    }
    let mut dependencies = std::collections::BTreeSet::new();
    if let Some(entries) = value.get("dependencies").and_then(|v| v.as_object()) {
        for name in entries.keys() {
            dependencies.insert(name.clone());
        }
    }
    Ok(VpmManifest {
        locked,
        dependencies,
    })
}

/// `None` means the file is missing, unreadable, or has no name and version.
fn read_package_json(dir: &Path) -> Option<PackageJson> {
    let text = fs::read_to_string(dir.join("package.json")).ok()?;
    let value = parse_json(&text).ok()?;
    let name = value.get("name")?.as_str()?.trim();
    let version = value.get("version")?.as_str()?.trim();
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some(PackageJson {
        name: name.to_string(),
        version: version.to_string(),
    })
}

fn read_file_dependencies(project: &Path) -> Result<Vec<String>> {
    let path = project.join("Packages").join("manifest.json");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let value = parse_json(&text)
        .map_err(|err| Error::message(format!("could not parse {}: {err}", path.display())))?;
    let Some(deps) = value.get("dependencies").and_then(|v| v.as_object()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (name, spec) in deps {
        let Some(spec) = spec.as_str() else {
            continue;
        };
        if spec.starts_with("file:") {
            out.push(format!("{name} -> {spec}"));
        }
    }
    out.sort();
    Ok(out)
}

/// Parse a JSON file from `Packages/`. `serde_json` rejects a UTF-8 BOM.
fn parse_json(text: &str) -> serde_json::Result<serde_json::Value> {
    serde_json::from_str(crate::strip_bom(text))
}

fn hash_opt(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(sha256_file(path)?))
}
