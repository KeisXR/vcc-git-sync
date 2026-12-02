// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Minimal reader for LiteDB 5 data files (file version 8).
//!
//! Only the header collection directory and the `projects` data pages are
//! interpreted. The original file is never opened by this module; callers
//! pass an in-memory copy.

use std::collections::HashMap;

use crate::bson_doc::{parse_document, Bson};
use crate::error::{Error, Result};

const PAGE_SIZE: usize = 8192;
const MAGIC: &[u8] = b"** This is a LiteDB file **";
const HEADER_MAGIC_AT: usize = 32;
const HEADER_VERSION_AT: usize = 59;
const COLLECTIONS_AT: usize = 192;
const V4_MAGIC_AT: usize = 25;
const V4_VERSION_AT: usize = 52;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteProject {
    pub object_id: Option<String>,
    pub path: String,
    pub unity_version: Option<String>,
    pub type_code: Option<i64>,
    pub last_modified: Option<String>,
    pub favorite: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct LiteDbFile {
    pub file_version: u8,
    pub collections: Vec<(String, u32)>,
    pub projects: Vec<LiteProject>,
}

pub fn parse_litedb(bytes: &[u8]) -> Result<LiteDbFile> {
    if bytes.len() < PAGE_SIZE || !bytes.len().is_multiple_of(PAGE_SIZE) {
        return Err(Error::message(
            "file is not a LiteDB 5 data file (size is not a multiple of 8192)",
        ));
    }
    if bytes.get(HEADER_MAGIC_AT..HEADER_MAGIC_AT + MAGIC.len()) == Some(MAGIC) {
        let version = bytes[HEADER_VERSION_AT];
        if version != 8 {
            return Err(Error::message(format!(
                "unsupported LiteDB file version {version} (this reader implements version 8)"
            )));
        }
        return parse_v8(bytes);
    }
    if bytes.get(V4_MAGIC_AT..V4_MAGIC_AT + MAGIC.len()) == Some(MAGIC) {
        let version = bytes.get(V4_VERSION_AT).copied().unwrap_or(0);
        return Err(Error::message(format!(
            "LiteDB 4 data file (file version {version}) is not supported by the minimal reader"
        )));
    }
    Err(Error::message("file does not start with a LiteDB header"))
}

fn parse_v8(bytes: &[u8]) -> Result<LiteDbFile> {
    let area_end = COLLECTIONS_AT + 8000;
    if bytes.len() < area_end {
        return Err(Error::message("LiteDB header page is truncated"));
    }
    let (collections_doc, _) =
        parse_document(&bytes[COLLECTIONS_AT..area_end], 0).map_err(|e| {
            Error::message(format!(
                "could not read the LiteDB collection directory: {e}"
            ))
        })?;
    let fields = collections_doc
        .as_document()
        .ok_or_else(|| Error::message("LiteDB collection directory is not a document"))?;
    let mut collections = Vec::new();
    for (name, value) in fields {
        let Some(id) = value.as_i64() else {
            continue;
        };
        if id < 0 {
            continue;
        }
        collections.push((name.clone(), id as u32));
    }
    let Some((_, projects_col)) = collections.iter().find(|(name, _)| name == "projects") else {
        return Err(Error::message(format!(
            "LiteDB file has no projects collection (found: {})",
            collection_names(&collections)
        )));
    };

    let mut blocks: HashMap<(u32, u8), DataBlock> = HashMap::new();
    let page_count = bytes.len() / PAGE_SIZE;
    for page_index in 0..page_count {
        let page = &bytes[page_index * PAGE_SIZE..(page_index + 1) * PAGE_SIZE];
        if page[4] != 4 {
            continue;
        }
        let col_id = u32_at(page, 19);
        if col_id != *projects_col {
            continue;
        }
        let highest = page[30];
        let items = page[23];
        if highest == 255 || items == 0 {
            continue;
        }
        for index in 0..=highest {
            let length_addr = PAGE_SIZE - (usize::from(index) + 1) * 4;
            let position = u16_at(page, length_addr + 2) as usize;
            let length = u16_at(page, length_addr) as usize;
            if position == 0 || length < 6 {
                continue;
            }
            if position + length > PAGE_SIZE {
                return Err(Error::message(format!(
                    "LiteDB data block {page_index}:{index} is outside its page"
                )));
            }
            let segment = &page[position..position + length];
            blocks.insert(
                (page_index as u32, index),
                DataBlock {
                    extend: segment[0] != 0,
                    next_page: u32_at(segment, 1),
                    next_index: segment[5],
                    payload: segment[6..].to_vec(),
                },
            );
        }
    }

    let mut projects = Vec::new();
    let mut keys: Vec<(u32, u8)> = blocks.keys().copied().collect();
    keys.sort_unstable();
    for key in keys {
        let Some(block) = blocks.get(&key) else {
            continue;
        };
        if block.extend {
            continue;
        }
        let mut payload = block.payload.clone();
        let mut next_page = block.next_page;
        let mut next_index = block.next_index;
        let mut guard = 0;
        while !is_empty_address(next_page, next_index) {
            guard += 1;
            if guard > 64 {
                return Err(Error::message(
                    "LiteDB document chain is too long or cyclic",
                ));
            }
            let Some(next) = blocks.get(&(next_page, next_index)) else {
                return Err(Error::message(format!(
                    "LiteDB document chain points at missing block {next_page}:{next_index}"
                )));
            };
            payload.extend_from_slice(&next.payload);
            next_page = next.next_page;
            next_index = next.next_index;
        }
        if payload.is_empty() {
            continue;
        }
        let (doc, _) = parse_document(&payload, 0).map_err(|e| {
            Error::message(format!(
                "could not parse a projects document at page {}: {e}",
                key.0
            ))
        })?;
        if let Some(project) = project_from_document(&doc) {
            projects.push(project);
        }
    }
    projects.sort_by(|a, b| a.path.cmp(&b.path).then(a.object_id.cmp(&b.object_id)));

    Ok(LiteDbFile {
        file_version: 8,
        collections,
        projects,
    })
}

struct DataBlock {
    extend: bool,
    next_page: u32,
    next_index: u8,
    payload: Vec<u8>,
}

fn project_from_document(doc: &Bson) -> Option<LiteProject> {
    let path = doc.get("Path").and_then(Bson::as_str)?.to_string();
    if path.is_empty() {
        return None;
    }
    Some(LiteProject {
        object_id: doc.get("_id").and_then(|v| match v {
            Bson::ObjectId(id) => Some(id.clone()),
            Bson::String(id) => Some(id.clone()),
            _ => None,
        }),
        path,
        unity_version: doc
            .get("UnityVersion")
            .and_then(Bson::as_str)
            .map(str::to_string),
        type_code: doc.get("Type").and_then(Bson::as_i64),
        last_modified: doc.get("LastModified").and_then(Bson::as_datetime_rfc3339),
        favorite: doc.get("Favorite").and_then(Bson::as_bool),
    })
}

fn is_empty_address(page: u32, index: u8) -> bool {
    page == u32::MAX && index == 255
}

fn collection_names(collections: &[(String, u32)]) -> String {
    if collections.is_empty() {
        return "(none)".to_string();
    }
    collections
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn u16_at(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn u32_at(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_real_litedb5_fixture() {
        let bytes = include_bytes!("../tests/fixtures/vcc-projects.liteDb");
        let file = parse_litedb(bytes).unwrap();
        assert_eq!(file.file_version, 8);
        let mut paths: Vec<_> = file.projects.iter().map(|p| p.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                r"C:\VRC\AvatarOne",
                r"D:\VRC\WorldTwo",
                r"E:\VRC\アバター",
                r"F:\VRC\Starter",
            ]
        );
        let avatar = file
            .projects
            .iter()
            .find(|p| p.path == r"C:\VRC\AvatarOne")
            .unwrap();
        assert_eq!(avatar.unity_version.as_deref(), Some("2022.3.22f1"));
        assert_eq!(avatar.type_code, Some(8));
        assert_eq!(
            avatar.last_modified.as_deref(),
            Some("2026-11-04T01:02:03Z")
        );
        assert_eq!(avatar.favorite, Some(true));
        let starter = file
            .projects
            .iter()
            .find(|p| p.path == r"F:\VRC\Starter")
            .unwrap();
        assert_eq!(starter.type_code, Some(9));
        assert_eq!(
            starter.last_modified.as_deref(),
            Some("2025-12-31T23:59:58Z")
        );
    }

    #[test]
    fn rejects_litedb4_magic() {
        let mut bytes = vec![0u8; 8192];
        bytes[25..25 + MAGIC.len()].copy_from_slice(MAGIC);
        bytes[52] = 7;
        let err = parse_litedb(&bytes).unwrap_err().to_string();
        assert!(err.contains("LiteDB 4"), "{err}");
    }
}
