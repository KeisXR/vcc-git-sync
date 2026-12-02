// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The connection string (接続の文字列, DESIGN §22 "追記（2026-12-02）接続の文字列"): one pasted value that
//! carries the server URL, the user name and the access token.
//!
//! `vccsync1:` followed by base64url (no padding) of the UTF-8 JSON
//! `{"v":1,"url":"…","user":"…","token":"…"}`. The server's first start
//! (`server/scripts/init.sh`) prints one, and a PC that already has the
//! token registered can make one for another PC.
//!
//! The string is a secret: it holds the token. Nothing here prints it, and
//! no error message repeats the string or the token.

use serde::Deserialize;
use zeroize::Zeroize;

use crate::error::{Error, Result};

/// What every connection string of this version starts with.
pub const PREFIX: &str = "vccsync1:";

/// The parts of a connection string. The token is wiped on drop and never
/// printed by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionString {
    url: String,
    username: String,
    token: String,
}

impl std::fmt::Debug for ConnectionString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionString")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl Drop for ConnectionString {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

#[derive(Deserialize)]
struct Raw {
    v: Option<serde_json::Value>,
    url: Option<String>,
    user: Option<String>,
    token: Option<String>,
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(token) = &mut self.token {
            token.zeroize();
        }
    }
}

const NOT_A_CONNECTION_STRING: &str =
    "接続の文字列ではありません。vccsync1: で始まる文字列を、途中で切らずにそのまま貼り付けてください。";
const BROKEN: &str =
    "接続の文字列が壊れています。途中で切れたり、文字が足されたりしていないか確かめて、もう一度コピーしてください。";

impl ConnectionString {
    pub fn new(
        url: impl Into<String>,
        username: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            username: username.into(),
            token: token.into(),
        }
    }

    /// The server's root URL as written in the string.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// The access token. Hand it to the credential store and nowhere else.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// `vccsync1:` + base64url (no padding) of the JSON.
    pub fn encode(&self) -> String {
        // Borrowed, in the documented key order (the same as init.sh), so no
        // extra copy of the token is left behind.
        #[derive(serde::Serialize)]
        struct Out<'a> {
            v: u32,
            url: &'a str,
            user: &'a str,
            token: &'a str,
        }
        let mut json = serde_json::to_string(&Out {
            v: 1,
            url: &self.url,
            user: &self.username,
            token: &self.token,
        })
        .unwrap_or_default();
        let mut encoded = base64url_encode(json.as_bytes());
        json.zeroize();
        let mut out = String::with_capacity(PREFIX.len() + encoded.len());
        out.push_str(PREFIX);
        out.push_str(&encoded);
        encoded.zeroize();
        out
    }

    /// Reads a pasted string. Spaces and line breaks around it (and inside
    /// the encoded part, where a terminal may have wrapped it) are ignored.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let Some(rest) = text.strip_prefix(PREFIX) else {
            return Err(Error::message(prefix_problem(text)));
        };
        let mut payload: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
        let decoded = base64url_decode(&payload);
        payload.zeroize();
        let mut bytes = decoded.ok_or_else(|| Error::message(BROKEN))?;
        let raw = serde_json::from_slice::<Raw>(&bytes);
        bytes.zeroize();
        let raw = raw.map_err(|_| Error::message(BROKEN))?;
        if raw.v.as_ref().and_then(serde_json::Value::as_u64) != Some(1) {
            return Err(Error::message(
                "この接続の文字列は、このアプリが読めない形式です。アプリを新しい版に更新してから、もう一度貼り付けてください。",
            ));
        }
        let field = |value: &Option<String>| value.as_deref().unwrap_or("").trim().to_string();
        let url = field(&raw.url);
        let username = field(&raw.user);
        let token = field(&raw.token);
        let mut missing = Vec::new();
        if url.is_empty() {
            missing.push("サーバーの URL");
        }
        if username.is_empty() {
            missing.push("ユーザー名");
        }
        if token.is_empty() {
            missing.push("アクセストークン");
        }
        if !missing.is_empty() {
            return Err(Error::message(format!(
                "接続の文字列に{}が入っていません。サーバーで作り直してください。",
                missing.join("・")
            )));
        }
        let parsed = Self {
            url,
            username,
            token,
        };
        if !url_ok(&parsed.url) {
            return Err(Error::message(
                "接続の文字列のサーバーの URL が http:// か https:// で始まっていません。サーバーの FORGEJO_ROOT_URL を確かめて、作り直してください。",
            ));
        }
        Ok(parsed)
    }
}

/// The message for a string without `vccsync1:`. A later version's prefix
/// (`vccsync2:` and so on) asks for a newer app.
fn prefix_problem(text: &str) -> String {
    let newer = text
        .strip_prefix("vccsync")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(version, _)| {
            !version.is_empty() && version.chars().all(|c| c.is_ascii_digit()) && version != "1"
        });
    if newer {
        "この接続の文字列は、新しい版のアプリ向けです。アプリを新しい版に更新してから、もう一度貼り付けてください。".to_string()
    } else {
        NOT_A_CONNECTION_STRING.to_string()
    }
}

fn url_ok(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"));
    rest.is_some_and(|rest| {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        !host.is_empty() && !url.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[n as usize & 63] as char);
        }
    }
    out
}

/// Base64url without padding. Trailing `=` is tolerated; anything else
/// outside the alphabet, or a length that cannot be base64, is `None`.
fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    if text.len() % 4 == 1 {
        return None;
    }
    let value = |c: u8| -> Option<u32> { TABLE.iter().position(|&t| t == c).map(|i| i as u32) };
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for chunk in text.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= value(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "tok-SECRET-0123456789abcdef";

    fn sample() -> ConnectionString {
        ConnectionString::new("https://forgejo.example.test/", "alice", TOKEN)
    }

    fn wrap(json: &str) -> String {
        format!("{PREFIX}{}", base64url_encode(json.as_bytes()))
    }

    fn rejected(text: &str) -> String {
        let message = ConnectionString::parse(text).unwrap_err().to_string();
        assert!(!message.contains(TOKEN), "{message}");
        assert!(!message.contains("SECRET"), "{message}");
        if text.len() > PREFIX.len() + 4 {
            assert!(!message.contains(text.trim()), "{message}");
        }
        message
    }

    #[test]
    fn base64url_matches_rfc4648_without_padding() {
        assert_eq!(base64url_encode(b""), "");
        assert_eq!(base64url_encode(b"f"), "Zg");
        assert_eq!(base64url_encode(b"fo"), "Zm8");
        assert_eq!(base64url_encode(b"foo"), "Zm9v");
        assert_eq!(base64url_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url_encode(&[0xfb, 0xff]), "-_8");
        for text in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            let encoded = base64url_encode(text.as_bytes());
            assert_eq!(base64url_decode(&encoded).unwrap(), text.as_bytes());
        }
        assert_eq!(base64url_decode("Zg==").unwrap(), b"f");
        assert!(base64url_decode("Z").is_none());
        assert!(base64url_decode("Zm9v+").is_none());
        assert!(base64url_decode("Zm/v").is_none());
    }

    #[test]
    fn encode_and_parse_round_trip() {
        let original = sample();
        let text = original.encode();
        assert!(text.starts_with(PREFIX));
        assert!(!text.contains('='));
        assert!(!text.contains(TOKEN));
        let parsed = ConnectionString::parse(&text).unwrap();
        assert_eq!(parsed, original);
        assert_eq!(parsed.url(), "https://forgejo.example.test/");
        assert_eq!(parsed.username(), "alice");
        assert_eq!(parsed.token(), TOKEN);

        // Quotes, backslashes and non-ASCII survive the JSON.
        let odd = ConnectionString::new("http://192.168.1.20:3000/", "al\"i\\ce", "tök\"en\\x");
        assert_eq!(ConnectionString::parse(&odd.encode()).unwrap(), odd);
    }

    #[test]
    fn surrounding_and_wrapped_whitespace_is_ignored() {
        let text = sample().encode();
        let (head, tail) = text.split_at(PREFIX.len() + 10);
        let pasted = format!("\r\n  {head}\n{tail} \r\n");
        assert_eq!(ConnectionString::parse(&pasted).unwrap(), sample());
    }

    #[test]
    fn the_init_script_shape_parses() {
        // The JSON key order and spacing init.sh writes.
        let text = wrap(&format!(
            "{{\"v\":1,\"url\":\"http://localhost:3000/\",\"user\":\"alice\",\"token\":\"{TOKEN}\"}}"
        ));
        let parsed = ConnectionString::parse(&text).unwrap();
        assert_eq!(parsed.url(), "http://localhost:3000/");
        assert_eq!(parsed.token(), TOKEN);
        // And encode writes exactly that shape.
        let again = ConnectionString::new("http://localhost:3000/", "alice", TOKEN).encode();
        assert_eq!(again, text);
    }

    #[test]
    fn a_missing_or_unknown_prefix_is_refused() {
        let encoded = sample().encode();
        let payload = &encoded[PREFIX.len()..];
        let message = rejected(payload);
        assert!(message.contains("vccsync1:"), "{message}");
        let message = rejected("");
        assert!(message.contains("接続の文字列ではありません"), "{message}");
        let message = rejected(&format!("VCCSYNC1:{payload}"));
        assert!(message.contains("接続の文字列ではありません"), "{message}");
        let message = rejected(&format!("other:{payload}"));
        assert!(message.contains("接続の文字列ではありません"), "{message}");
        for newer in ["vccsync2:", "vccsync10:"] {
            let message = rejected(&format!("{newer}{payload}"));
            assert!(message.contains("新しい版のアプリ"), "{message}");
        }
    }

    #[test]
    fn invalid_base64_is_refused() {
        let encoded = sample().encode();
        let message = rejected(&format!("{encoded}+/"));
        assert!(message.contains("壊れています"), "{message}");
        let message = rejected(&format!("{encoded}*"));
        assert!(message.contains("壊れています"), "{message}");
        // Cut in the middle: one leftover character cannot be base64.
        let cut = &encoded[..PREFIX.len() + 5];
        let message = rejected(cut);
        assert!(message.contains("壊れています"), "{message}");
    }

    #[test]
    fn invalid_json_is_refused_without_echoing_it() {
        let message = rejected(&wrap(&format!("{{\"v\":1,\"token\":\"{TOKEN}\"")));
        assert!(message.contains("壊れています"), "{message}");
        let message = rejected(&wrap(&format!("not json {TOKEN}")));
        assert!(message.contains("壊れています"), "{message}");
        let message = rejected(&wrap(&format!(
            "{{\"v\":1,\"url\":5,\"user\":\"alice\",\"token\":\"{TOKEN}\"}}"
        )));
        assert!(message.contains("壊れています"), "{message}");
    }

    #[test]
    fn another_version_number_is_refused() {
        for v in ["2", "0", "\"1\"", "null"] {
            let message = rejected(&wrap(&format!(
                "{{\"v\":{v},\"url\":\"https://forgejo.example.test/\",\"user\":\"alice\",\"token\":\"{TOKEN}\"}}"
            )));
            assert!(message.contains("新しい版"), "{v}: {message}");
        }
        let message = rejected(&wrap(&format!(
            "{{\"url\":\"https://forgejo.example.test/\",\"user\":\"alice\",\"token\":\"{TOKEN}\"}}"
        )));
        assert!(message.contains("新しい版"), "{message}");
    }

    #[test]
    fn empty_fields_are_refused() {
        let cases = [
            (r#""url":"","user":"alice""#, "サーバーの URL"),
            (
                r#""url":"https://forgejo.example.test/","user":"  ""#,
                "ユーザー名",
            ),
            (r#""url":"https://forgejo.example.test/""#, "ユーザー名"),
        ];
        for (fields, what) in cases {
            let message = rejected(&wrap(&format!(
                "{{\"v\":1,{fields},\"token\":\"{TOKEN}\"}}"
            )));
            assert!(message.contains(what), "{fields}: {message}");
        }
        let message = rejected(&wrap(
            r#"{"v":1,"url":"https://forgejo.example.test/","user":"alice","token":""}"#,
        ));
        assert!(message.contains("アクセストークン"), "{message}");
    }

    #[test]
    fn a_url_that_is_not_http_or_https_is_refused() {
        for url in [
            "ftp://forgejo.example.test/",
            "forgejo.example.test",
            "https://",
            "file:///C:/repos",
            "https://forgejo.example.test/a b",
        ] {
            let message = rejected(&ConnectionString::new(url, "alice", TOKEN).encode());
            assert!(message.contains("http://"), "{url}: {message}");
        }
        for url in ["HTTPS://forgejo.example.test/", "http://192.168.1.20:3000"] {
            assert!(
                ConnectionString::parse(&ConnectionString::new(url, "alice", TOKEN).encode())
                    .is_ok()
            );
        }
    }

    #[test]
    fn debug_does_not_print_the_token() {
        let text = format!("{:?}", sample());
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("alice"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
}
