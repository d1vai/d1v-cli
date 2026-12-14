//! Whether a model endpoint is on this machine or the local network.
//!
//! Requests to such endpoints (Ollama, LM Studio, a vLLM box on the LAN) skip any system
//! or environment proxy: a proxy usually cannot reach them, and offline it is not there
//! at all. Everything else keeps the proxy settings.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The host of a URL (`http://user@host:port/path`), lowercased, without brackets.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(inner) = authority.strip_prefix('[') {
        inner.split(']').next().unwrap_or(inner)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.to_ascii_lowercase()
}

/// True for `localhost`, `*.localhost`, `*.local` (Bonjour), loopback, private IPv4
/// (10/8, 172.16/12, 192.168/16), link-local, and IPv6 loopback, unique-local and
/// link-local addresses.
pub fn is_local_address(url: &str) -> bool {
    let host = host_of(url);
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => is_local_v4(ip),
        Ok(IpAddr::V6(ip)) => is_local_v6(ip),
        Err(_) => false,
    }
}

fn is_local_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local()
}

fn is_local_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_local_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// The HTTP client a model client builds by default for `base_url`: a 30 s connect
/// timeout, and no proxy for local and LAN addresses.
pub(crate) fn http_client_for(base_url: &str) -> reqwest::Client {
    let mut builder =
        reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(30));
    if is_local_address(base_url) {
        builder = builder.no_proxy();
    }
    builder.build().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_and_lan_addresses() {
        for url in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:1234/v1",
            "http://192.168.1.20:8000/v1",
            "http://10.0.0.5/v1",
            "http://172.16.3.4:8080/v1",
            "http://172.31.255.1/v1",
            "http://169.254.10.1/v1",
            "http://gpu-box.local:8000/v1",
            "http://[::1]:11434/v1",
            "http://[fd12:3456::1]:8000/v1",
            "http://[fe80::1]/v1",
            "http://user@192.168.0.2:8000/v1",
        ] {
            assert!(is_local_address(url), "{url} should be local");
        }
    }

    #[test]
    fn internet_addresses() {
        for url in [
            "https://pai.d1v.ai/v1",
            "https://api.openai.com/v1",
            "http://172.32.0.1/v1",
            "http://8.8.8.8/v1",
            "https://fcbarcelona.com/v1",
            "https://localhost.example.com/v1",
            "http://[2001:db8::1]/v1",
        ] {
            assert!(!is_local_address(url), "{url} should not be local");
        }
    }
}
