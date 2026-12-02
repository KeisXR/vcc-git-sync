// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::pathsafe::paths_overlap;

/// Copy of one or more files. The originals are only read.
pub struct FileSnapshot {
    pub temp_dir: TempDir,
    pub sha256_before: String,
    pub copied_to: PathBuf,
}

pub struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| Error::io(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Copy `src` into a new directory under the system temp dir.
///
/// Retries when the file's size or mtime changes during the copy. The returned
/// directory is removed when dropped.
pub fn snapshot_file(src: &Path, label: &str) -> Result<FileSnapshot> {
    snapshot_family(src, &[], label)
}

/// Copy `src` and optional sidecars that currently exist.
pub fn snapshot_family(src: &Path, sidecars: &[&str], label: &str) -> Result<FileSnapshot> {
    if !src.is_file() {
        return Err(Error::message(format!(
            "{} does not exist: {}",
            label,
            src.display()
        )));
    }
    let mut last_change = None;
    'attempt: for _attempt in 0..3 {
        let before = stamp(src);
        let sha_before = sha256_file(src)?;
        let temp = make_temp_dir(label)?;
        if paths_overlap(src, temp.path())? {
            return Err(Error::safety(
                "refusing to place a read-copy inside the source file's directory",
            ));
        }
        let dest_name = src
            .file_name()
            .ok_or_else(|| Error::message("source path has no file name"))?;
        let copied_to = temp.path().join(dest_name);
        copy_shared(src, &copied_to)?;
        for suffix in sidecars {
            let sidecar = sibling_with_suffix(src, suffix);
            if sidecar.is_file() {
                let side_before = stamp(&sidecar);
                let side_name = format!("{}{suffix}", dest_name.to_string_lossy());
                copy_shared(&sidecar, &temp.path().join(side_name))?;
                if stamp(&sidecar) != side_before {
                    last_change = Some(format!("{label} sidecar changed during copy"));
                    thread::sleep(Duration::from_millis(50));
                    continue 'attempt;
                }
            }
        }
        let after = stamp(src);
        let sha_after_copy = sha256_file(src)?;
        if before == after && sha_before == sha_after_copy {
            return Ok(FileSnapshot {
                temp_dir: temp,
                sha256_before: sha_before,
                copied_to,
            });
        }
        last_change = Some(format!("{label} changed while it was being copied"));
        thread::sleep(Duration::from_millis(50));
    }
    Err(Error::message(last_change.unwrap_or_else(|| {
        format!("{label} changed while it was being copied")
    })))
}

pub fn read_copy(snapshot: &FileSnapshot) -> Result<Vec<u8>> {
    if !snapshot.copied_to.starts_with(snapshot.temp_dir.path()) {
        return Err(Error::safety(
            "refusing to read a snapshot that is not inside its temp directory",
        ));
    }
    fs::read(&snapshot.copied_to).map_err(|e| Error::io(&snapshot.copied_to, e))
}

fn sibling_with_suffix(src: &Path, suffix: &str) -> PathBuf {
    let mut name = src.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn stamp(path: &Path) -> Stamp {
    match fs::metadata(path) {
        Ok(meta) => Stamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        },
        Err(_) => Stamp {
            len: 0,
            modified: None,
        },
    }
}

fn copy_shared(src: &Path, dest: &Path) -> Result<()> {
    // `File::open` is read-only. Rust's Windows share mode allows other writers.
    let mut input = File::open(src).map_err(|e| Error::io(src, e))?;
    let mut output = File::create(dest).map_err(|e| Error::io(dest, e))?;
    std::io::copy(&mut input, &mut output).map_err(|e| Error::io(dest, e))?;
    Ok(())
}

/// A new, empty folder for one read-copy. The name is never shared: two
/// threads can read the clock in the same tick (macOS gives microseconds), so
/// the name also carries a per-process counter and a random part, and the
/// folder itself must not exist yet.
fn make_temp_dir(label: &str) -> Result<TempDir> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir().join("vcc-git-sync-readcache");
    fs::create_dir_all(&base).map_err(|e| Error::io(&base, e))?;
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!(
        "{label}-{}-{nanos}-{n}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    // `create_dir`, not `create_dir_all`: an existing folder is an error, never a shared one.
    fs::create_dir(&dir).map_err(|e| Error::io(&dir, e))?;
    Ok(TempDir {
        path: dir,
        keep: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_copy_folders_are_never_shared_between_threads() {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    (0..20)
                        .map(|_| make_temp_dir("unit").unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let dirs: Vec<TempDir> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let mut paths: Vec<&Path> = dirs.iter().map(|d| d.path()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 16 * 20);
    }
}
