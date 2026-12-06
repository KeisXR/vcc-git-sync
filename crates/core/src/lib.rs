// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

pub mod autostart;
pub mod autosync;
pub mod bson_doc;
pub mod catalog;
pub mod conflict;
pub mod connection;
pub mod credentials;
pub mod editor;
pub mod engine;
pub mod error;
pub mod failure_text;
pub mod forgejo;
pub mod git_ops;
pub mod identity;
pub mod integrity;
pub mod litedb;
pub mod missing_tool;
pub mod onboard;
pub mod packages;
pub mod pathsafe;
pub mod process;
pub mod progress;
pub mod redact;
pub mod registry;
pub mod sandbox;
pub mod service;
pub mod snapshot;
pub mod templates;
pub mod timefmt;
pub mod transport;
pub mod unity;

pub use error::{Error, Result};

/// Drop a leading UTF-8 BOM. Windows PowerShell 5.1 (`Set-Content -Encoding
/// utf8`) and some editors write one, and project files are still valid.
/// For reading only: a file is never written back without its BOM.
pub(crate) fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// [`strip_bom`] for bytes that are parsed without a `String` first.
pub(crate) fn strip_bom_bytes(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}
