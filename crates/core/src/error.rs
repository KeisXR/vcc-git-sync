// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::path::PathBuf;

/// Errors from the sync core. Git output stored here is already redacted.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),

    #[error("safety: {0}")]
    Safety(String),

    #[error("unity is open; refusing to start {operation}")]
    UnityOpen { operation: String },

    #[error("unity opened during {operation}; later steps were not started")]
    UnityInterrupted { operation: String },

    #[error("別の同期処理が実行中")]
    Busy,

    #[error("offline: {0}")]
    Offline(String),

    #[error("LFS送信失敗: {0}")]
    LfsSend(String),

    #[error("{0}")]
    Integrity(String),

    /// The send finished. Resolve did not. Callers exit 2, not 1.
    #[error("{0}")]
    Incomplete(String),

    #[error("histories diverged (ahead {ahead}, behind {behind}); refusing to merge or reset")]
    Diverged { ahead: u32, behind: u32 },

    #[error("LFS restore is incomplete ({detail})")]
    LfsIncomplete { detail: String },

    #[error(
        "remote main has history that is not a fast-forward of HEAD ({remote_oid}); refusing to push"
    )]
    RemoteHistory { remote_oid: String },

    #[error("lock is held by someone else ({detail})")]
    LockHeld { detail: String },

    #[error("git exited {status}: {output}")]
    Git { status: i32, output: String },

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("io error: {0}")]
    IoBare(#[from] std::io::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl Error {
    pub fn message(text: impl Into<String>) -> Self {
        Error::Message(text.into())
    }

    pub fn safety(text: impl Into<String>) -> Self {
        Error::Safety(text.into())
    }

    pub fn is_safety(&self) -> bool {
        matches!(self, Error::Safety(_) | Error::UnityOpen { .. })
    }

    /// 2 means the send succeeded and resolve is still incomplete.
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::Incomplete(_) => 2,
            _ => 1,
        }
    }

    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
