// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One path normalizer for comparisons, sandbox marks, and Git arguments.
//!
//! Windows `canonicalize` yields `\\?\C:\...`. That spelling is not the same
//! `Path` prefix as `C:\...`, and joining `Prefix` + `RootDir` with `/`
//! produces `d://...`. Both forms are reduced here before any comparison.
//! Git receives `C:/...` (or `//server/share/...`) with the original casing.

use std::fs;
use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use crate::error::{Error, Result};

/// `true` when the paths are the same or one contains the other.
///
/// Comparison is lexical (`.` and `..` removed, no symlink follow) and, when
/// the paths exist, also uses the symlink-resolved form. `case_insensitive`
/// folds case, which is what Windows path checks need.
pub fn paths_overlap_with(a: &Path, b: &Path, case_insensitive: bool) -> Result<bool> {
    let a_keys = candidate_keys(a, case_insensitive)?;
    let b_keys = candidate_keys(b, case_insensitive)?;
    for ak in &a_keys {
        for bk in &b_keys {
            if keys_overlap(ak, bk) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn paths_overlap(a: &Path, b: &Path) -> Result<bool> {
    paths_overlap_with(a, b, cfg!(windows))
}

/// Stable comparison key. On Windows the key is lowercased and `\\?\` is removed.
pub fn path_key(path: &Path) -> Result<String> {
    path_key_with(path, cfg!(windows))
}

pub fn path_key_with(path: &Path, case_insensitive: bool) -> Result<String> {
    let parts = lexical_parts(&make_absolute(path)?, case_insensitive)?;
    Ok(join_parts(&parts))
}

/// `true` when any lexical or canonical spelling of `a` matches one of `b`.
pub fn same_path(a: &Path, b: &Path) -> Result<bool> {
    same_path_with(a, b, cfg!(windows))
}

pub fn same_path_with(a: &Path, b: &Path, case_insensitive: bool) -> Result<bool> {
    let a_keys = candidate_keys(a, case_insensitive)?;
    let b_keys = candidate_keys(b, case_insensitive)?;
    Ok(a_keys.iter().any(|ak| b_keys.iter().any(|bk| ak == bk)))
}

/// Absolute path for Git, `file://` URLs, and sandbox marks.
///
/// `\\?\` and `\\?\UNC\` are stripped. Slashes are `/`. Case is preserved.
pub fn git_posix_path(path: &Path) -> Result<String> {
    let absolute = make_absolute(path)?;
    let basis = if absolute.exists() {
        absolute.canonicalize().unwrap_or(absolute)
    } else if let Some(parent) = absolute.parent() {
        if let (Some(name), Ok(parent_canon)) = (absolute.file_name(), parent.canonicalize()) {
            parent_canon.join(name)
        } else {
            absolute
        }
    } else {
        absolute
    };
    let text = join_parts(&lexical_parts(&basis, false)?);
    if text.starts_with('-') {
        return Err(Error::safety("refusing a path that starts with '-'"));
    }
    Ok(text)
}

/// `file://` URL Git accepts on both Linux (`file:///tmp/...`) and Windows (`file:///C:/...`).
pub fn file_url(path: &Path) -> Result<String> {
    let posix = git_posix_path(path)?;
    if let Some(unc) = posix.strip_prefix("//") {
        Ok(format!("file://{unc}"))
    } else if posix.starts_with('/') {
        Ok(format!("file://{posix}"))
    } else {
        Ok(format!("file:///{posix}"))
    }
}

/// Project paths are compared case-insensitively on Windows and macOS.
pub const PROJECT_PATHS_FOLD_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// Comparison keys of one path, built once. `matches` is an exact match of
/// any lexical or canonical spelling; it never treats a parent as a match.
#[derive(Debug, Clone, Default)]
pub struct PathKeys {
    keys: Vec<Vec<String>>,
}

impl PathKeys {
    pub fn new(path: &Path, case_insensitive: bool) -> Result<Self> {
        Ok(Self {
            keys: candidate_keys(path, case_insensitive)?,
        })
    }

    pub fn matches(&self, other: &PathKeys) -> bool {
        self.keys.iter().any(|a| other.keys.iter().any(|b| a == b))
    }
}

/// `true` for `C:\...`, `C:/...`, UNC, `\\?\...`, and `/...` spellings.
/// A relative spelling must not reach `make_absolute`: it would resolve
/// against this process's working directory and match by accident.
pub fn is_absolute_spelling(text: &str) -> bool {
    let slashed = strip_verbatim(&text.replace('\\', "/"));
    let bytes = slashed.as_bytes();
    slashed.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/')
}

fn candidate_keys(path: &Path, case_insensitive: bool) -> Result<Vec<Vec<String>>> {
    let absolute = make_absolute(path)?;
    let mut keys = vec![lexical_parts(&absolute, case_insensitive)?];
    if let Ok(canon) = absolute.canonicalize() {
        push_unique(&mut keys, lexical_parts(&canon, case_insensitive)?);
    } else if let Some(parent) = absolute.parent() {
        if let Some(name) = absolute.file_name() {
            if let Ok(parent_canon) = parent.canonicalize() {
                push_unique(
                    &mut keys,
                    lexical_parts(&parent_canon.join(name), case_insensitive)?,
                );
            }
        }
    }
    if let Ok(canon) = path.canonicalize() {
        push_unique(&mut keys, lexical_parts(&canon, case_insensitive)?);
    }
    Ok(keys)
}

fn push_unique(keys: &mut Vec<Vec<String>>, key: Vec<String>) {
    if !keys.contains(&key) {
        keys.push(key);
    }
}

fn make_absolute(path: &Path) -> Result<PathBuf> {
    // Turn `\` into `/` and drop `\\?\` before asking whether the path is
    // absolute. Otherwise `\tmp\proj` is a relative name on Unix, and
    // `\\?\C:\proj` is a different prefix from `C:\proj` on Windows.
    let text = slash_form(path);
    if Path::new(&text).is_absolute() || looks_like_windows_abs(&text) {
        Ok(PathBuf::from(text))
    } else {
        let cwd = std::env::current_dir().map_err(|e| Error::io(PathBuf::from("."), e))?;
        Ok(cwd.join(text))
    }
}

fn slash_form(path: &Path) -> String {
    strip_verbatim(&path.to_string_lossy().replace('\\', "/"))
}

fn looks_like_windows_abs(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || text.starts_with("//")
}

/// Remove the Win32 verbatim prefix after backslashes have been turned into `/`.
fn strip_verbatim(slash_form: &str) -> String {
    let Some(rest) = slash_form.strip_prefix("//?/") else {
        return slash_form.to_string();
    };
    // `get`: byte 4 may fall inside a multi-byte character (`//?/abあ`).
    if rest
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case("unc/"))
    {
        format!("//{}", &rest[4..])
    } else {
        rest.to_string()
    }
}

fn lexical_parts(path: &Path, case_insensitive: bool) -> Result<Vec<String>> {
    let slashed = strip_verbatim(&path.to_string_lossy().replace('\\', "/"));
    let nfc: String = slashed.nfc().collect();
    let text = if case_insensitive {
        nfc.to_lowercase()
    } else {
        nfc
    };
    let (anchor, rest) = split_anchor(&text);
    let mut parts = Vec::new();
    if let Some(anchor) = anchor {
        parts.push(anchor);
    }
    for piece in rest.split('/') {
        if piece.is_empty() || piece == "." {
            continue;
        }
        if piece == ".." {
            if parts.last().is_some_and(|last| !is_anchor(last)) {
                parts.pop();
            }
            continue;
        }
        parts.push(piece.to_string());
    }
    if parts.is_empty() {
        return Err(Error::message(format!(
            "could not normalize path {}",
            path.display()
        )));
    }
    Ok(parts)
}

fn split_anchor(text: &str) -> (Option<String>, &str) {
    if let Some(rest) = text.strip_prefix("//") {
        let mut iter = rest.splitn(3, '/');
        let server = iter.next().unwrap_or("");
        let share = iter.next().unwrap_or("");
        let tail = iter.next().unwrap_or("");
        if !server.is_empty() && !share.is_empty() {
            return (Some(format!("//{server}/{share}")), tail);
        }
    }
    if text.starts_with('/') {
        return (Some("/".to_string()), text.trim_start_matches('/'));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = text[..2].to_string();
        let rest = text[2..].trim_start_matches('/');
        return (Some(drive), rest);
    }
    (None, text)
}

fn is_anchor(part: &str) -> bool {
    part == "/" || part.starts_with("//") || is_drive(part)
}

fn is_drive(part: &str) -> bool {
    let bytes = part.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn join_parts(parts: &[String]) -> String {
    if parts.is_empty() {
        return String::new();
    }
    if parts[0] == "/" {
        if parts.len() == 1 {
            return "/".to_string();
        }
        return format!("/{}", parts[1..].join("/"));
    }
    if is_drive(&parts[0]) || parts[0].starts_with("//") {
        if parts.len() == 1 {
            return if is_drive(&parts[0]) {
                format!("{}/", parts[0])
            } else {
                parts[0].clone()
            };
        }
        return format!("{}/{}", parts[0], parts[1..].join("/"));
    }
    parts.join("/")
}

fn keys_overlap(a: &[String], b: &[String]) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

/// Create `dir` (and its parents) unless it exists, refusing a symlink at
/// `dir` itself: files written into it would land wherever it points.
pub(crate) fn create_real_dir(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::safety(format!(
            "{} is a symlink; refusing to write into it (シンボリックリンクは同期しない)",
            dir.display()
        ))),
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(Error::safety(format!(
            "{} is not a folder; refusing to write into it",
            dir.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))
        }
        Err(err) => Err(Error::io(dir, err)),
    }
}

/// Write `contents` to a new file next to `path` and rename it over
/// `path`. The rename replaces the directory entry itself, so a symlink
/// planted at `path` after the check is replaced, never followed.
pub(crate) fn replace_file(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| Error::message(format!("{} has no file name", path.display())))?;
    let tmp = path.with_file_name(format!(
        ".{}.vcc-git-sync-{}.tmp",
        name.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Error::io(&tmp, e))?;
        file.write_all(contents).map_err(|e| Error::io(&tmp, e))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| Error::io(path, e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn writes_never_follow_a_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "vcc-git-sync-pathsafe-links-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let target = outside.join("victim.txt");
        fs::write(&target, "keep").unwrap();
        // A symlinked folder (e.g. `.vcc-git-sync` -> elsewhere) is refused.
        let linked_dir = dir.join(".vcc-git-sync");
        std::os::unix::fs::symlink(&outside, &linked_dir).unwrap();
        let err = create_real_dir(&linked_dir).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        // A symlinked file is replaced, its target untouched.
        let link = dir.join("onboard.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        replace_file(&link, b"new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        assert!(!fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&link).unwrap(), "new");
        // A planted fixed-name temp file does not matter any more.
        std::os::unix::fs::symlink(&target, dir.join("onboard.json.tmp")).unwrap();
        replace_file(&link, b"again").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        create_real_dir(&dir.join("fresh").join("nested")).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verbatim_prefix_with_multibyte_text_does_not_panic() {
        assert_eq!(strip_verbatim("//?/abあ"), "abあ");
        assert_eq!(strip_verbatim("//?/あ"), "あ");
        assert_eq!(strip_verbatim("//?/UNC/host/share"), "//host/share");
        assert_eq!(strip_verbatim("//?/C:/x"), "C:/x");
        let _ = same_path(Path::new("\\\\?\\abあ"), Path::new("//?/abあ"));
        let _ = same_path(Path::new("//?/abあ"), Path::new("/x"));
    }

    #[test]
    fn overlap_rules() {
        let root = Path::new("/sandbox-check");
        assert!(paths_overlap_with(root, root, false).unwrap());
        assert!(paths_overlap_with(&root.join("proj"), &root.join("proj/Assets"), false).unwrap());
        assert!(paths_overlap_with(&root.join("proj/Assets"), &root.join("proj"), false).unwrap());
        assert!(!paths_overlap_with(&root.join("proj"), &root.join("proj-copy"), false).unwrap());
        assert!(!paths_overlap_with(&root.join("proj"), &root.join("other"), false).unwrap());
        assert!(paths_overlap_with(&root.join("Proj"), &root.join("proj/sub"), true).unwrap());
        assert!(!paths_overlap_with(&root.join("Proj"), &root.join("proj/sub"), false).unwrap());
    }

    #[test]
    fn nfc_keys_match() {
        let nfc = Path::new("/vrc/が");
        let nfd: String = "/vrc/\u{304b}\u{3099}".to_string();
        assert_eq!(path_key(nfc).unwrap(), path_key(Path::new(&nfd)).unwrap());
    }

    #[test]
    fn windows_verbatim_drive_and_unc_share_one_key() {
        assert_eq!(
            path_key_with(Path::new(r"\\?\C:\alcom\Proj"), true).unwrap(),
            "c:/alcom/proj"
        );
        assert_eq!(
            path_key_with(Path::new(r"C:\alcom\Proj"), true).unwrap(),
            path_key_with(Path::new("C:/alcom/Proj"), true).unwrap()
        );
        assert_eq!(
            path_key_with(Path::new(r"D:\ALCOM\x"), true).unwrap(),
            "d:/alcom/x"
        );
        assert_eq!(
            path_key_with(Path::new(r"D://ALCOM//x/"), true).unwrap(),
            "d:/alcom/x"
        );
        assert!(same_path_with(
            Path::new(r"C:\alcom\Proj"),
            Path::new(r"\\?\C:\alcom\Proj"),
            true
        )
        .unwrap());
        assert_eq!(
            path_key_with(Path::new(r"\\?\UNC\Server\Share\Proj"), true).unwrap(),
            "//server/share/proj"
        );
        assert_eq!(
            path_key_with(Path::new(r"\\Server\Share\Proj"), false).unwrap(),
            "//Server/Share/Proj"
        );
        assert!(
            !paths_overlap_with(Path::new(r"D:\ALCOM"), Path::new(r"D:\ALCOM-other"), true)
                .unwrap()
        );
        assert!(paths_overlap_with(
            Path::new(r"D:\ALCOM"),
            Path::new(r"\\?\D:\ALCOM\MyWorld"),
            true
        )
        .unwrap());
    }

    #[test]
    fn git_posix_keeps_case_and_drops_verbatim() {
        assert_eq!(
            join_parts(&lexical_parts(Path::new(r"\\?\C:\ALCOM\Proj"), false).unwrap()),
            "C:/ALCOM/Proj"
        );
        assert_eq!(
            join_parts(&lexical_parts(Path::new(r"\\?\unc\Server\Share\A"), false).unwrap()),
            "//Server/Share/A"
        );
        assert_eq!(
            join_parts(&lexical_parts(Path::new("/tmp/Foo"), false).unwrap()),
            "/tmp/Foo"
        );
    }

    fn keys(text: &str, fold: bool) -> PathKeys {
        PathKeys::new(Path::new(text), fold).unwrap()
    }

    #[test]
    fn u12_path_keys_spellings() {
        let base = keys(r"C:\Users\me\My Proj", true);
        for same in [
            "C:/Users/me/My Proj",
            "C:/Users/me/My Proj/",
            "C://Users//me//My Proj",
            r"\\?\C:\Users\me\My Proj",
            r"c:\users\ME\my proj",
            r"C:\Users\me\.\x\..\My Proj",
        ] {
            assert!(base.matches(&keys(same, true)), "{same}");
        }
        let unc = keys(r"\\Srv\Share\P", true);
        assert!(unc.matches(&keys(r"\\?\UNC\srv\share\P", true)));
        let nfc = keys("/vrc/が", false);
        assert!(nfc.matches(&keys("/vrc/\u{304b}\u{3099}", false)));
    }

    #[test]
    fn u13_path_keys_are_exact() {
        let proj = keys("/w/proj", false);
        assert!(!proj.matches(&keys("/w/proj-2", false)));
        assert!(!proj.matches(&keys("/w/proj/Assets", false)));
        assert!(!proj.matches(&keys("/w", false)));
    }

    #[test]
    fn u14_case_folding_follows_the_platform_flag() {
        assert!(keys("/w/Proj", true).matches(&keys("/w/proj", true)));
        assert!(!keys("/w/Proj", false).matches(&keys("/w/proj", false)));
        let a = PathKeys::new(Path::new("/w/Proj"), PROJECT_PATHS_FOLD_CASE).unwrap();
        let b = PathKeys::new(Path::new("/w/proj"), PROJECT_PATHS_FOLD_CASE).unwrap();
        assert_eq!(a.matches(&b), cfg!(any(windows, target_os = "macos")));
    }

    #[test]
    fn absolute_spellings() {
        for yes in ["/a", r"C:\a", "c:/a", r"\\srv\share", r"\\?\C:\a"] {
            assert!(is_absolute_spelling(yes), "{yes}");
        }
        for no in [".", "a/b", "", "C:", r"C:a", "..\\x"] {
            assert!(!is_absolute_spelling(no), "{no}");
        }
    }
}
