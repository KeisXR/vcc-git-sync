// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

/// Remove credential material from text that might be logged.
///
/// Covers `Authorization` headers and `scheme://userinfo@host` URLs.
/// Extra secret strings (tokens, base64 blobs) are replaced as well.
pub fn redact_with_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if starts_with_ignore_ascii_case(&bytes[i..], b"authorization:") {
            let line_end = text[i..]
                .find(['\n', '\r'])
                .map(|n| i + n)
                .unwrap_or(text.len());
            out.push_str("Authorization: [redacted]");
            i = line_end;
            continue;
        }
        if url_scheme_at(bytes, i).is_some() {
            if let Some(replaced) = redact_url(&text[i..]) {
                out.push_str(&replaced.text);
                i += replaced.consumed;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    let mut redacted = out;
    for secret in secrets {
        if secret.len() >= 4 {
            redacted = redacted.replace(secret, "[redacted]");
        }
    }
    redacted
}

pub fn redact(text: &str) -> String {
    redact_with_secrets(text, &[])
}

/// `true` when an http(s) URL carries userinfo (`user`, `user:pass`, or `:pass`).
pub fn remote_has_userinfo(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let Some(rest) = rest else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    host.contains('@')
}

struct UrlRedact {
    text: String,
    consumed: usize,
}

fn redact_url(text: &str) -> Option<UrlRedact> {
    let scheme_len = if text.starts_with("https://") {
        8
    } else if text.starts_with("http://") {
        7
    } else {
        return None;
    };
    let rest = &text[scheme_len..];
    let host_end = rest
        .find(['/', '?', '#', ' ', '\n', '\r', '\t'])
        .unwrap_or(rest.len());
    let authority = &rest[..host_end];
    let at = authority.rfind('@')?;
    let userinfo = &authority[..at];
    let host = &authority[at + 1..];
    let consumed = scheme_len + host_end;
    let scheme = &text[..scheme_len];
    let text = if userinfo.is_empty() {
        format!("{scheme}[redacted]@{host}")
    } else if let Some((user, _)) = userinfo.split_once(':') {
        if user.is_empty() {
            format!("{scheme}[redacted]@{host}")
        } else {
            format!("{scheme}{user}:[redacted]@{host}")
        }
    } else {
        format!("{scheme}[redacted]@{host}")
    };
    Some(UrlRedact { text, consumed })
}

fn url_scheme_at(bytes: &[u8], i: usize) -> Option<()> {
    if bytes[i..].starts_with(b"https://") || bytes[i..].starts_with(b"http://") {
        Some(())
    } else {
        None
    }
}

fn starts_with_ignore_ascii_case(hay: &[u8], needle: &[u8]) -> bool {
    if hay.len() < needle.len() {
        return false;
    }
    hay[..needle.len()].eq_ignore_ascii_case(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_header_userinfo_and_extra_secret() {
        let raw = "Authorization: Bearer super-secret\nsee https://oauth2:super-secret@git.example/r.git\n";
        let out = redact_with_secrets(raw, &["super-secret"]);
        assert!(!out.contains("super-secret"), "{out}");
        assert!(out.contains("Authorization: [redacted]"));
        assert!(out.contains("https://oauth2:[redacted]@git.example/r.git"));
    }

    #[test]
    fn detects_userinfo() {
        assert!(remote_has_userinfo("https://user:token@host/repo.git"));
        assert!(remote_has_userinfo("http://token@host/repo"));
        assert!(!remote_has_userinfo("https://host/repo.git"));
        assert!(!remote_has_userinfo("file:///tmp/repo.git"));
        assert!(!remote_has_userinfo("git@host:user/repo.git"));
    }
}
