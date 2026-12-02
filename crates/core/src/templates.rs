// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Unity repo templates embedded from `templates/`.
//!
//! Existing `.gitignore` and `.gitattributes` files are left in place.
//! The managed VPM block is the only region this module rewrites.

use std::fs;
use std::path::Path;

use crate::error::{Error, Result};

const GITIGNORE: &str = include_str!("../../../templates/.gitignore");
const GITATTRIBUTES: &str = include_str!("../../../templates/.gitattributes");

pub const MANAGED_START: &str =
    "# >>> vcc-git-sync managed: VPM packages (自動生成。手で編集しない) >>>";
pub const MANAGED_END: &str = "# <<< vcc-git-sync managed <<<";

const MANIFEST_EOL_LINES: &[&str] = &[
    "/Packages/manifest.json text eol=lf",
    "/Packages/packages-lock.json text eol=lf",
    "/Packages/vpm-manifest.json text eol=lf",
];

/// Write the embedded templates when the destination files are absent.
pub fn install_templates(project: &Path) -> Result<()> {
    write_if_absent(&project.join(".gitignore"), GITIGNORE)?;
    write_if_absent(&project.join(".gitattributes"), GITATTRIBUTES)?;
    Ok(())
}

/// Append the manifest `eol=lf` lines when an existing attributes file lacks them.
///
/// This does not renormalize other paths. Callers must not rewrite blobs that
/// are already in HEAD when the only difference is the newline style.
pub fn ensure_manifest_eol(project: &Path) -> Result<()> {
    let path = project.join(".gitattributes");
    if !path.is_file() {
        return Ok(());
    }
    let mut text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let mut changed = false;
    for line in MANIFEST_EOL_LINES {
        // Compare without a leading BOM (git skips it too), but keep it in
        // the text that is written back.
        if crate::strip_bom(&text)
            .lines()
            .any(|existing| existing.trim() == *line)
        {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
        changed = true;
    }
    if changed {
        fs::write(&path, text).map_err(|e| Error::io(&path, e))?;
    }
    Ok(())
}

/// How many manifest `eol=lf` lines [`ensure_manifest_eol`] would append to
/// an existing `.gitattributes` (0 when it has them all or there is none).
pub fn manifest_eol_missing(project: &Path) -> usize {
    let Ok(text) = fs::read_to_string(project.join(".gitattributes")) else {
        return 0;
    };
    MANIFEST_EOL_LINES
        .iter()
        .filter(|line| {
            !crate::strip_bom(&text)
                .lines()
                .any(|existing| existing.trim() == **line)
        })
        .count()
}

pub(crate) fn manifest_json_rel(path: &str) -> bool {
    matches!(
        path,
        "Packages/manifest.json" | "Packages/packages-lock.json" | "Packages/vpm-manifest.json"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PackageSyncPlan {
    /// `--track-packages-content`: keep package directories in Git.
    pub track_contents: bool,
    /// Handmade or locally modified package directories to un-ignore.
    pub track_dirs: Vec<String>,
}

/// Replace the managed block. The default ignores package directories.
pub fn sync_managed_block(project: &Path, plan: &PackageSyncPlan) -> Result<()> {
    let path = project.join(".gitignore");
    if !path.is_file() {
        fs::write(&path, GITIGNORE).map_err(|e| Error::io(&path, e))?;
    }
    let mut text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let block = render_managed_block(plan);
    if let Some(rewritten) = replace_managed_block(&text, &block) {
        text = rewritten;
    } else {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&block);
    }
    fs::write(&path, text).map_err(|e| Error::io(&path, e))
}

/// The `.gitignore` the first commit would get, for a read-only preview.
pub fn gitignore_preview(plan: &PackageSyncPlan) -> String {
    let block = render_managed_block(plan);
    replace_managed_block(GITIGNORE, &block).unwrap_or_else(|| format!("{GITIGNORE}\n{block}"))
}

/// The embedded `.gitattributes`, for a read-only preview.
pub fn gitattributes_template() -> &'static str {
    GITATTRIBUTES
}

pub fn render_managed_block(plan: &PackageSyncPlan) -> String {
    let mut body = String::from(MANAGED_START);
    body.push('\n');
    if plan.track_contents {
        body.push_str("# --track-packages-content: Packages 配下の中身も追跡する\n");
    } else {
        body.push_str(
            "# package.json の name/version が vpm-manifest.json の locked と一致するフォルダは同期しない。\n",
        );
        body.push_str("/Packages/*\n");
        body.push_str("!/Packages/manifest.json\n");
        body.push_str("!/Packages/packages-lock.json\n");
        body.push_str("!/Packages/vpm-manifest.json\n");
        let mut names: Vec<&str> = plan
            .track_dirs
            .iter()
            .map(String::as_str)
            .filter(|name| package_dir_ok(name))
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            body.push_str("!/Packages/");
            body.push_str(name);
            body.push_str("/\n");
            body.push_str("!/Packages/");
            body.push_str(name);
            body.push_str("/**\n");
        }
    }
    body.push_str(MANAGED_END);
    body.push('\n');
    body
}

fn replace_managed_block(text: &str, block: &str) -> Option<String> {
    let start = text.find(MANAGED_START)?;
    let end_rel = text[start..].find(MANAGED_END)?;
    let end = start + end_rel + MANAGED_END.len();
    let mut out = String::new();
    out.push_str(&text[..start]);
    out.push_str(block.trim_end_matches('\n'));
    out.push_str(&text[end..]);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

pub(crate) fn package_dir_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\'])
        && !name.contains("..")
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

fn write_if_absent(path: &Path, contents: &str) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
    }
    fs::write(path, contents).map_err(|e| Error::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_block_matches_the_embedded_template() {
        let block = render_managed_block(&PackageSyncPlan {
            track_contents: false,
            track_dirs: Vec::new(),
        });
        assert!(GITIGNORE.contains(block.trim_end()));
        assert!(GITIGNORE.contains("/Packages/*\n"));
        assert!(GITIGNORE.contains("!/Packages/manifest.json\n"));
        assert!(GITIGNORE.contains("!/Packages/packages-lock.json\n"));
        assert!(GITIGNORE.contains("!/Packages/vpm-manifest.json\n"));
        assert!(GITIGNORE.contains("/[Ll]ibrary/"));
        assert!(GITIGNORE.contains("/[Uu]ser[Ss]ettings/"));
        assert!(GITATTRIBUTES.contains("*.png filter=lfs"));
        assert!(GITATTRIBUTES.contains("*.unitypackage filter=lfs"));
        assert!(GITATTRIBUTES.contains("/Packages/manifest.json text eol=lf\n"));
        assert!(GITATTRIBUTES.contains("/Packages/packages-lock.json text eol=lf\n"));
        assert!(GITATTRIBUTES.contains("/Packages/vpm-manifest.json text eol=lf\n"));
        assert!(!GITATTRIBUTES.lines().any(|line| {
            let line = line.trim();
            line.starts_with("*.unity ")
                || line.starts_with("*.prefab ")
                || line.starts_with("*.asset ")
                || line.starts_with("*.mat ")
                || line.starts_with("*.anim ")
                || line.starts_with("*.controller ")
        }));
    }

    #[test]
    fn managed_block_lists_only_safe_package_names() {
        let block = render_managed_block(&PackageSyncPlan {
            track_contents: false,
            track_dirs: vec![
                "com.local.tools".to_string(),
                "../escape".to_string(),
                "com.local.tools".to_string(),
            ],
        });
        assert!(block.contains("!/Packages/com.local.tools/\n"));
        assert!(block.contains("!/Packages/com.local.tools/**\n"));
        assert!(!block.contains("escape"));
        let all = render_managed_block(&PackageSyncPlan {
            track_contents: true,
            track_dirs: vec!["com.vrchat.base".to_string()],
        });
        assert!(!all.contains("/Packages/*"));
        assert!(all.contains("--track-packages-content"));
    }

    #[test]
    fn attributes_with_a_utf8_bom_are_left_as_they_are() {
        let dir = std::env::temp_dir().join(format!(
            "vcc-git-sync-templates-bom-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut text = String::from("\u{feff}");
        for line in MANIFEST_EOL_LINES {
            text.push_str(line);
            text.push('\n');
        }
        let path = dir.join(".gitattributes");
        fs::write(&path, &text).unwrap();
        let result = ensure_manifest_eol(&dir);
        let after = fs::read(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        result.unwrap();
        assert_eq!(after, text.as_bytes(), "the BOM and the lines stay once");
    }
}
