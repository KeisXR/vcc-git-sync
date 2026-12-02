// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use crate::error::{Error, Result};
use crate::timefmt::format_unix_millis;

/// A BSON value, limited to the types LiteDB writes into documents.
#[derive(Debug, Clone, PartialEq)]
pub enum Bson {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    String(String),
    DateTimeMillis(i64),
    ObjectId(String),
    Document(Vec<(String, Bson)>),
    Array(Vec<Bson>),
    Binary(Vec<u8>),
}

impl Bson {
    pub fn as_document(&self) -> Option<&[(String, Bson)]> {
        match self {
            Bson::Document(fields) => Some(fields),
            _ => None,
        }
    }

    pub fn get<'a>(&'a self, name: &str) -> Option<&'a Bson> {
        self.as_document()
            .and_then(|fields| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Bson::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Bson::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Bson::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_datetime_rfc3339(&self) -> Option<String> {
        match self {
            Bson::DateTimeMillis(ms) => Some(format_unix_millis(*ms)),
            _ => None,
        }
    }
}

/// Parse one BSON document at `start`. Returns the value and the index just past it.
pub fn parse_document(buf: &[u8], start: usize) -> Result<(Bson, usize)> {
    if start + 4 > buf.len() {
        return Err(Error::message("truncated BSON document length"));
    }
    let len = i32::from_le_bytes(buf[start..start + 4].try_into().unwrap()) as usize;
    if len < 5 || start + len > buf.len() {
        return Err(Error::message(format!(
            "BSON document length {len} does not fit"
        )));
    }
    let end = start + len;
    if buf[end - 1] != 0 {
        return Err(Error::message("BSON document is missing its trailing NUL"));
    }
    let mut pos = start + 4;
    let mut fields = Vec::new();
    while pos < end - 1 {
        let typ = buf[pos];
        pos += 1;
        let (name, next) = read_cstring(buf, pos, end - 1)?;
        pos = next;
        let (value, next) = read_value(typ, buf, pos, end - 1)?;
        pos = next;
        fields.push((name, value));
    }
    if pos != end - 1 {
        return Err(Error::message(
            "BSON document ended before its declared length",
        ));
    }
    Ok((Bson::Document(fields), end))
}

fn read_value(typ: u8, buf: &[u8], pos: usize, limit: usize) -> Result<(Bson, usize)> {
    match typ {
        0x01 => {
            let end = need(buf, pos, 8, limit)?;
            let bits = u64::from_le_bytes(buf[pos..end].try_into().unwrap());
            Ok((Bson::Double(f64::from_bits(bits)), end))
        }
        0x02 => {
            let (text, end) = read_bson_string(buf, pos, limit)?;
            Ok((Bson::String(text), end))
        }
        0x03 => parse_document(buf, pos),
        0x04 => {
            let (doc, end) = parse_document(buf, pos)?;
            let items = match doc {
                Bson::Document(fields) => fields.into_iter().map(|(_, v)| v).collect(),
                other => vec![other],
            };
            Ok((Bson::Array(items), end))
        }
        0x05 => {
            let len_end = need(buf, pos, 4, limit)?;
            let len = i32::from_le_bytes(buf[pos..len_end].try_into().unwrap());
            if len < 0 {
                return Err(Error::message("negative BSON binary length"));
            }
            let sub_end = need(buf, len_end, 1, limit)?;
            let data_end = need(buf, sub_end, len as usize, limit)?;
            Ok((Bson::Binary(buf[sub_end..data_end].to_vec()), data_end))
        }
        0x07 => {
            let end = need(buf, pos, 12, limit)?;
            Ok((Bson::ObjectId(hex_encode(&buf[pos..end])), end))
        }
        0x08 => {
            let end = need(buf, pos, 1, limit)?;
            Ok((Bson::Bool(buf[pos] != 0), end))
        }
        0x09 => {
            let end = need(buf, pos, 8, limit)?;
            let ms = i64::from_le_bytes(buf[pos..end].try_into().unwrap());
            Ok((Bson::DateTimeMillis(ms), end))
        }
        0x0A => Ok((Bson::Null, pos)),
        0x10 => {
            let end = need(buf, pos, 4, limit)?;
            let n = i32::from_le_bytes(buf[pos..end].try_into().unwrap());
            Ok((Bson::Int(i64::from(n)), end))
        }
        0x12 => {
            let end = need(buf, pos, 8, limit)?;
            let n = i64::from_le_bytes(buf[pos..end].try_into().unwrap());
            Ok((Bson::Int(n), end))
        }
        0x13 => {
            let end = need(buf, pos, 16, limit)?;
            Ok((Bson::Binary(buf[pos..end].to_vec()), end))
        }
        0xFF | 0x7F => Ok((Bson::Null, pos)),
        other => Err(Error::message(format!("unsupported BSON type {other:#x}"))),
    }
}

fn read_bson_string(buf: &[u8], pos: usize, limit: usize) -> Result<(String, usize)> {
    let len_end = need(buf, pos, 4, limit)?;
    let len = i32::from_le_bytes(buf[pos..len_end].try_into().unwrap());
    if len < 1 {
        return Err(Error::message("BSON string length is too small"));
    }
    let data_end = need(buf, len_end, len as usize, limit)?;
    if buf[data_end - 1] != 0 {
        return Err(Error::message("BSON string is missing its trailing NUL"));
    }
    let text = std::str::from_utf8(&buf[len_end..data_end - 1])
        .map_err(|_| Error::message("BSON string is not UTF-8"))?
        .to_string();
    Ok((text, data_end))
}

fn read_cstring(buf: &[u8], pos: usize, limit: usize) -> Result<(String, usize)> {
    let slice = buf
        .get(pos..limit)
        .ok_or_else(|| Error::message("truncated BSON field name"))?;
    let end = slice
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| Error::message("BSON field name is not NUL-terminated"))?;
    let text = std::str::from_utf8(&slice[..end])
        .map_err(|_| Error::message("BSON field name is not UTF-8"))?
        .to_string();
    Ok((text, pos + end + 1))
}

fn need(buf: &[u8], pos: usize, n: usize, limit: usize) -> Result<usize> {
    let end = pos
        .checked_add(n)
        .ok_or_else(|| Error::message("BSON offset overflow"))?;
    if end > buf.len() || end > limit {
        return Err(Error::message("truncated BSON value"));
    }
    Ok(end)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_small_document() {
        // { "Path": "C:/p", "Type": 8, "Ok": true }
        let mut buf = Vec::new();
        let body = {
            let mut b = Vec::new();
            b.push(0x02);
            b.extend_from_slice(b"Path\0");
            let s = b"C:/p\0";
            b.extend_from_slice(&(s.len() as i32).to_le_bytes());
            b.extend_from_slice(s);
            b.push(0x10);
            b.extend_from_slice(b"Type\0");
            b.extend_from_slice(&8i32.to_le_bytes());
            b.push(0x08);
            b.extend_from_slice(b"Ok\0");
            b.push(1);
            b
        };
        let len = (4 + body.len() + 1) as i32;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&body);
        buf.push(0);
        let (doc, end) = parse_document(&buf, 0).unwrap();
        assert_eq!(end, buf.len());
        assert_eq!(doc.get("Path").and_then(Bson::as_str), Some("C:/p"));
        assert_eq!(doc.get("Type").and_then(Bson::as_i64), Some(8));
        assert_eq!(doc.get("Ok").and_then(Bson::as_bool), Some(true));
    }
}
