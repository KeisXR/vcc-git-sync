// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Where a token may travel without encryption (DESIGN §3.1, §22
//! 2026-12-02 「HTTP のサーバーとトークン」).
//!
//! `https://` always may. `http://` may when the host, as written in the URL,
//! is a loopback, private, link-local, or CGNAT address (Tailscale and other
//! VPNs use 100.64.0.0/10), `localhost`, a `.local` name, or a single-label
//! name (a LAN name such as `nas`). Any other `http://` host is refused unless
//! the user allowed that exact server (`scheme://host:port`) in the settings
//! or with a CLI flag.
//!
//! The decision looks only at the text of the URL. Names are never resolved,
//! so a DNS answer cannot turn a public name into an allowed one. A name that
//! looks numeric (`2130706433`, `0x7f000001`) is not treated as a LAN name,
//! because some resolvers read it as an address.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::error::{Error, Result};
use crate::redact::remote_has_userinfo;

/// Shown once when a token goes to a plain `http://` server.
pub const UNENCRYPTED_NOTICE: &str =
    "この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。";

/// How a token reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Https,
    /// `http://` to a host that is on the LAN or a VPN by its address or name.
    LanHttp,
    /// `http://` to another host that the user allowed by its URL.
    AllowedHttp,
}

impl Transport {
    pub fn encrypted(self) -> bool {
        self == Transport::Https
    }
}

/// `scheme://host[:port]` of a URL in lower case, with the default port
/// dropped, for comparing servers. `None` for other schemes, userinfo, or no
/// host.
pub fn site_key(url: &str) -> Option<String> {
    let parts = split(url)?;
    let default = if parts.scheme == "https" { 443 } else { 80 };
    Some(match parts.port {
        Some(port) if port != default => format!("{}://{}:{port}", parts.scheme, parts.host),
        _ => format!("{}://{}", parts.scheme, parts.host),
    })
}

/// Canonical `scheme://host[:port]/[prefix/]` for comparing a server's
/// `ROOT_URL` with the URL this PC connects to. Scheme and host are lower case,
/// the default port is dropped (like [`site_key`]), and the path prefix always
/// starts and ends with `/`. `None` for invalid URLs, userinfo, query, or
/// fragment.
pub fn root_url_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.contains(['\r', '\n', '\0', ' ', '?', '#', '\\']) {
        return None;
    }
    let site = site_key(trimmed)?;
    let (_, rest) = trimmed.split_once("://")?;
    let path = match rest.find('/') {
        Some(index) => &rest[index..],
        None => "/",
    };
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        Some(format!("{site}/"))
    } else {
        Some(format!("{site}{path}/"))
    }
}

struct Parts {
    scheme: &'static str,
    /// Lower case. An IPv6 address keeps its brackets.
    host: String,
    port: Option<u16>,
}

fn split(url: &str) -> Option<Parts> {
    let url = url.trim();
    if remote_has_userinfo(url) {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "https" => "https",
        "http" => "http",
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (addr, after) = inner.split_once(']')?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?.parse::<u16>().ok()?),
        };
        (format!("[{}]", addr.to_ascii_lowercase()), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_ascii_lowercase(), Some(port.parse::<u16>().ok()?)),
            None => (authority.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() || host == "[]" {
        return None;
    }
    Some(Parts { scheme, host, port })
}

/// True when the host, as written, is on this PC, the LAN, or a VPN.
/// `host` has no port; an IPv6 address may keep its brackets.
pub fn lan_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().is_ok_and(lan_v6);
    }
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return lan_v4(v4);
    }
    if let Ok(v6) = host.parse::<Ipv6Addr>() {
        return lan_v6(v6);
    }
    let name = host.strip_suffix('.').unwrap_or(&host);
    if name.is_empty()
        || !name
            .split('.')
            .all(|label| !label.is_empty() && label_ok(label))
    {
        return false;
    }
    if name == "localhost" || name.ends_with(".localhost") || name.ends_with(".local") {
        return true;
    }
    // A single label is a LAN name, unless it could be read as a number
    // (`2130706433`, `0x7f000001`).
    !name.contains('.') && name.starts_with(|c: char| c.is_ascii_alphabetic()) && !numeric(name)
}

fn label_ok(label: &str) -> bool {
    label.len() <= 63
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

fn numeric(name: &str) -> bool {
    name.chars().all(|c| c.is_ascii_digit())
        || name
            .strip_prefix("0x")
            .is_some_and(|hex| hex.chars().all(|c| c.is_ascii_hexdigit()))
}

fn lan_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()
        || a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
}

fn lan_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return lan_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// Whether a token may be sent to `url`, and how. `allowed` holds server
/// URLs the user allowed for plain http; they are compared by
/// [`site_key`], so a path or a trailing `/` does not matter.
pub fn token_transport(url: &str, allowed: &[String]) -> Result<Transport> {
    let parts = split(url).ok_or_else(|| {
        Error::message("サーバーの URL は http:// か https:// で始め、ホスト名を書いてください")
    })?;
    if parts.scheme == "https" {
        return Ok(Transport::Https);
    }
    if lan_host(&parts.host) {
        return Ok(Transport::LanHttp);
    }
    let key = site_key(url);
    if key.is_some()
        && allowed
            .iter()
            .any(|entry| site_key(entry).is_some() && site_key(entry) == key)
    {
        return Ok(Transport::AllowedHttp);
    }
    Err(Error::safety(format!(
        "{} は暗号化されていない http:// で、家の LAN や VPN の中のアドレスに見えないので、トークンを送りません。サーバーを https:// にするか、このサーバーに限って http を許可してください（アプリは「アクセストークン」の欄で「このサーバーに限って、暗号化されていない http:// でトークンを送ることを許可する」に印を付けて登録、CLI は --allow-plain-http {}）。",
        key.as_deref().unwrap_or("このサーバー"),
        key.as_deref().unwrap_or("<URL>")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_addresses_and_names_are_allowed() {
        for host in [
            "127.0.0.1",
            "127.8.9.10",
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.20",
            "169.254.10.10",
            "100.64.0.1",
            "100.127.255.254",
            "[::1]",
            "[fd12:3456::1]",
            "[fc00::1]",
            "[fe80::1]",
            "[::ffff:192.168.1.2]",
            "::1",
            "localhost",
            "LOCALHOST",
            "forgejo.localhost",
            "nas.local",
            "nas.local.",
            "nas",
            "home-server",
            "forgejo2",
        ] {
            assert!(lan_host(host), "{host} should be a LAN host");
        }
    }

    #[test]
    fn public_or_odd_hosts_are_refused() {
        for host in [
            "192.0.2.10",
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "11.0.0.1",
            "192.169.0.1",
            "0.0.0.0",
            "[2001:db8::1]",
            "[::ffff:8.8.8.8]",
            "forgejo.example.test",
            "example.com",
            "x.local.example.test",
            "localhost.example.test",
            "nas.ts.net",
            "2130706433",
            "0x7f000001",
            "1nas",
            "-nas",
            "",
            "nas_1",
            "na s",
            "10.1",
            "010.0.0.1",
        ] {
            assert!(!lan_host(host), "{host} should not be a LAN host");
        }
    }

    #[test]
    fn transport_follows_the_url() {
        assert_eq!(
            token_transport("https://forgejo.example.test/", &[]).unwrap(),
            Transport::Https
        );
        assert_eq!(
            token_transport("HTTP://192.168.1.20:3000/", &[]).unwrap(),
            Transport::LanHttp
        );
        assert_eq!(
            token_transport("http://nas:3000/sub/", &[]).unwrap(),
            Transport::LanHttp
        );
        let err = token_transport("http://forgejo.example.test:3000/", &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("https://"), "{err}");
        assert!(err.contains("http を許可"), "{err}");
        assert!(token_transport("ftp://nas/", &[]).is_err());
        assert!(token_transport("http://user:pw@nas/", &[]).is_err());
        assert!(token_transport("nas:3000", &[]).is_err());
    }

    #[test]
    fn an_explicit_allow_covers_only_that_server() {
        let allowed = vec!["http://forgejo.example.test:3000/".to_string()];
        assert_eq!(
            token_transport("http://Forgejo.Example.Test:3000/alice/p.git", &allowed).unwrap(),
            Transport::AllowedHttp
        );
        for other in [
            "http://forgejo.example.test/",
            "http://forgejo.example.test:3001/",
            "http://other.example.test:3000/",
            "http://forgejo.example.test.evil.example:3000/",
        ] {
            assert!(token_transport(other, &allowed).is_err(), "{other}");
        }
        let default_port = vec!["http://forgejo.example.test".to_string()];
        assert_eq!(
            token_transport("http://forgejo.example.test:80/", &default_port).unwrap(),
            Transport::AllowedHttp
        );
    }

    #[test]
    fn site_keys_ignore_case_path_and_default_port() {
        assert_eq!(site_key("HTTP://NAS:80/a/b").as_deref(), Some("http://nas"));
        assert_eq!(
            site_key("https://h.example.test:443").as_deref(),
            Some("https://h.example.test")
        );
        assert_eq!(
            site_key("http://[FE80::1]:3000/").as_deref(),
            Some("http://[fe80::1]:3000")
        );
        assert!(site_key("http://u:p@h/").is_none());
        assert!(site_key("http://h:notaport/").is_none());
        assert!(site_key("file:///x").is_none());
    }

    #[test]
    fn root_url_keys_normalize_scheme_host_default_port_and_keep_subpath() {
        assert_eq!(
            root_url_key("HTTP://NAS:80").as_deref(),
            Some("http://nas/")
        );
        assert_eq!(root_url_key("http://nas/").as_deref(), Some("http://nas/"));
        assert_eq!(
            root_url_key("https://Forgejo.Example.Test:443/forgejo").as_deref(),
            Some("https://forgejo.example.test/forgejo/")
        );
        assert_eq!(
            root_url_key("https://forgejo.example.test/forgejo/").as_deref(),
            Some("https://forgejo.example.test/forgejo/")
        );
        assert_ne!(
            root_url_key("http://192.168.1.20:3000/forgejo/"),
            root_url_key("http://192.168.1.20:3000/")
        );
        assert_ne!(
            root_url_key("http://192.168.1.20:3000/"),
            root_url_key("https://192.168.1.20:3000/")
        );
        assert_ne!(
            root_url_key("http://192.168.1.20:3000/"),
            root_url_key("http://192.168.1.20:3001/")
        );
        assert!(root_url_key("http://u:p@nas/").is_none());
        assert!(root_url_key("http://nas/?x=1").is_none());
        assert!(root_url_key("http://nas/#frag").is_none());
    }
}
