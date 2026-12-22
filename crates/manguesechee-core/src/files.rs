use anyhow::ensure;
use std::net::{Ipv6Addr, SocketAddr};
use std::path::Path;

/// Encode an absolute local filesystem path as a percent-encoded file URI.
pub fn path_to_file_uri(path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut uri = String::from("file://");
    for &b in bytes {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(b as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(uri, "%{:02X}", b);
            }
        }
    }
    uri
}

pub fn normalize_address(address: &str) -> anyhow::Result<String> {
    let address = address.trim();
    if let Ok(socket) = address.parse::<SocketAddr>() {
        ensure!(socket.port() != 0, "peer port must be nonzero");
        if let SocketAddr::V6(ipv6) = socket {
            ensure!(
                !ipv6.ip().is_unicast_link_local() || ipv6.scope_id() != 0,
                "IPv6 link-local addresses require an interface index, such as [fe80::1%2]:24800"
            );
        }
        return Ok(socket.to_string());
    }
    if let Ok(ip) = address.parse::<Ipv6Addr>() {
        return normalize_address(&SocketAddr::from((ip, 24800)).to_string());
    }

    let (host, port) = address.split_once(':').unwrap_or((address, "24800"));
    ensure!(
        !host.is_empty()
            && !host.contains(['[', ']', '%'])
            && !host.contains(char::is_whitespace)
            && port.parse::<u16>().is_ok_and(|p| p != 0),
        "invalid peer address; use host:port or [IPv6]:port"
    );
    Ok(format!("{host}:{port}"))
}

/// `normalize_address` for comparisons where an invalid value matches nothing.
pub fn normalized(address: &str) -> Option<String> {
    normalize_address(address).ok()
}
