//! Helpers for establishing inbound and outbound TCP connections.

use anyhow::Context;
pub use manguesechee_core::files::normalize_address;
use socket2::{Domain, Socket, Type};
use std::net::{Ipv6Addr, SocketAddr};
use tokio::net::{TcpListener, TcpStream};

use crate::transport::TcpTransport;

pub async fn listen(port: u16) -> anyhow::Result<TcpListener> {
    if let Ok(socket) = Socket::new(Domain::IPV6, Type::STREAM, None) {
        if socket.set_only_v6(false).is_ok() {
            socket.set_reuse_address(true)?;
            socket.set_nonblocking(true)?;
            let address = SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
            socket
                .bind(&address.into())
                .with_context(|| format!("failed to bind {address}"))?;
            socket.listen(128)?;
            return Ok(TcpListener::from_std(socket.into())?);
        }
    }
    TcpListener::bind(("0.0.0.0", port))
        .await
        .context("failed to bind IPv4 listener")
}

pub async fn connect(addr: &str) -> anyhow::Result<TcpTransport> {
    let target = normalize_address(addr)?;
    let stream = TcpStream::connect(&target)
        .await
        .with_context(|| format!("failed to connect to {target}"))?;
    Ok(TcpTransport::new(stream))
}

pub fn wrap(stream: TcpStream) -> TcpTransport {
    TcpTransport::new(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ipv4_dns_and_bracketed_ipv6_endpoints() {
        for (address, expected) in [
            ("192.168.1.20", "192.168.1.20:24800"),
            ("peer.local:24000", "peer.local:24000"),
            ("2001:db8::1", "[2001:db8::1]:24800"),
            ("[fe80::1%2]:24800", "[fe80::1%2]:24800"),
        ] {
            assert_eq!(normalize_address(address).unwrap(), expected);
        }
        for address in ["fe80::1:24800", "[fe80::1]:24800", "peer.local:0", ""] {
            assert!(normalize_address(address).is_err(), "{address}");
        }
    }

    #[tokio::test]
    async fn listens_on_ipv4_and_ipv6_when_available() -> anyhow::Result<()> {
        let listener = listen(0).await?;
        let local = listener.local_addr()?;
        connect(&format!("127.0.0.1:{}", local.port())).await?;
        listener.accept().await?;
        if local.is_ipv6() {
            connect(&format!("[::1]:{}", local.port())).await?;
            listener.accept().await?;
        }
        Ok(())
    }
}
