//! Minimal HTTP CONNECT and SOCKS5 (TCP) listeners on top of a DirectGate.
//!
//! Limitation of this stage: target hostnames are resolved with the system
//! resolver before opening the tunnel socket, so DNS is not yet tunneled.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::tunnel::DirectGate;

pub struct ProxyServer {
    pub bind: SocketAddr,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl ProxyServer {
    pub async fn start(
        bind: SocketAddr,
        gate: Arc<DirectGate>,
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|e| format!("bind proxy {bind}: {e}"))?;
        let local = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        let next_port = AtomicU16::new(40_000);
        let accept_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((client, _)) = accepted else { break; };
                        let gate = gate.clone();
                        let cancel = accept_cancel.clone();
                        let port = next_port.fetch_add(1, Ordering::Relaxed);
                        tokio::spawn(async move {
                            let _ = handle_client(client, gate, port, cancel).await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            bind: local,
            cancel,
            task,
        })
    }

    pub async fn shutdown(self) {
        self.cancel.cancel();
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn resolve_target(host: &str, port: u16) -> Result<SocketAddr, String> {
    let ip: IpAddr = host
        .parse()
        .map_err(|_| format!("hostname resolution not implemented in stage two: {host}"))?;
    Ok(SocketAddr::new(ip, port))
}

async fn handle_client(
    mut client: TcpStream,
    gate: Arc<DirectGate>,
    local_port: u16,
    cancel: CancellationToken,
) -> Result<(), String> {
    let mut first = [0u8; 1];
    client
        .read_exact(&mut first)
        .await
        .map_err(|e| format!("read proxy greeting: {e}"))?;
    let target = match first[0] {
        5 => socks5_target(&mut client).await?,
        b'C' => http_connect_target(&mut client).await?,
        other => return Err(format!("unsupported proxy protocol byte: {other:#x}")),
    };
    let remote = resolve_target(&target.0, target.1).await?;
    let mut tunnel = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        gate.tcp_connect(remote, local_port),
    )
    .await
    .map_err(|_| "tunnel connect timed out".to_string())??;

    tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        result = copy_bidirectional(&mut client, &mut tunnel) => {
            result.map(|_| ()).map_err(|e| format!("proxy relay: {e}"))
        }
    }
}

async fn http_connect_target(client: &mut TcpStream) -> Result<(String, u16), String> {
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .map_err(|e| format!("read CONNECT line: {e}"))?;
    loop {
        let mut header = String::new();
        reader
            .read_line(&mut header)
            .await
            .map_err(|e| format!("read CONNECT header: {e}"))?;
        if header == "\r\n" || header.is_empty() {
            break;
        }
    }
    let Some(authority) = line
        .trim()
        .strip_prefix("CONNECT ")
        .and_then(|rest| rest.split_whitespace().next())
    else {
        let _ = reader
            .get_mut()
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await;
        return Err("expected HTTP CONNECT".into());
    };
    let (host, port) = parse_authority(authority)?;
    reader
        .get_mut()
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .map_err(|e| format!("send CONNECT reply: {e}"))?;
    Ok((host, port))
}

fn parse_authority(authority: &str) -> Result<(String, u16), String> {
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| format!("missing port in authority: {authority}"))?;
    let port: u16 = port
        .parse()
        .map_err(|_| format!("invalid port in authority: {authority}"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return Err("empty host".into());
    }
    Ok((host.to_owned(), port))
}

async fn socks5_target(client: &mut TcpStream) -> Result<(String, u16), String> {
    let mut methods_len = [0u8; 1];
    client
        .read_exact(&mut methods_len)
        .await
        .map_err(|e| format!("read SOCKS5 methods: {e}"))?;
    let mut methods = vec![0u8; methods_len[0] as usize];
    client
        .read_exact(&mut methods)
        .await
        .map_err(|e| format!("read SOCKS5 methods: {e}"))?;
    client
        .write_all(&[5, 0])
        .await
        .map_err(|e| format!("send SOCKS5 greeting: {e}"))?;

    let mut header = [0u8; 4];
    client
        .read_exact(&mut header)
        .await
        .map_err(|e| format!("read SOCKS5 request: {e}"))?;
    if header[0] != 5 || header[1] != 1 {
        return Err("unsupported SOCKS5 command".into());
    }
    let host = match header[3] {
        1 => {
            let mut octets = [0u8; 4];
            client
                .read_exact(&mut octets)
                .await
                .map_err(|e| format!("read SOCKS5 IPv4: {e}"))?;
            Ipv4Addr::from(octets).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            client
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("read SOCKS5 domain length: {e}"))?;
            let mut bytes = vec![0u8; len[0] as usize];
            client
                .read_exact(&mut bytes)
                .await
                .map_err(|e| format!("read SOCKS5 domain: {e}"))?;
            String::from_utf8(bytes).map_err(|_| "invalid SOCKS5 domain".to_string())?
        }
        4 => {
            let mut octets = [0u8; 16];
            client
                .read_exact(&mut octets)
                .await
                .map_err(|e| format!("read SOCKS5 IPv6: {e}"))?;
            Ipv6Addr::from(octets).to_string()
        }
        other => return Err(format!("unsupported SOCKS5 ATYP: {other}")),
    };
    let mut port = [0u8; 2];
    client
        .read_exact(&mut port)
        .await
        .map_err(|e| format!("read SOCKS5 port: {e}"))?;
    let port = u16::from_be_bytes(port);
    client
        .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|e| format!("send SOCKS5 reply: {e}"))?;
    Ok((host, port))
}
