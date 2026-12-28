//! Direct OpenVPN tunnel over a physical TCP socket, bridged to a userspace
//! IP stack. No WARP, no OS VPN interface: the caller exposes HTTP/SOCKS5
//! listeners on top of `DirectGate::channel`.
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, tcp::OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use ts_netstack_smoltcp::{
    CreateSocket,
    netcore::{Channel, Config, HasChannel, NetstackControl},
    piped,
};
use usque_core::vpngate::PreparedProfile;
use usque_openvpn::{Event, NetworkConfig, Session};

const OPENVPN_FRAME_MAX: usize = u16::MAX as usize;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(30);

/// Open the physical TCP socket to the OpenVPN endpoint. Information
/// (catalogue and `.ovpn` profile) may be fetched through an HTTP proxy, but
/// the tunnel itself connects directly to the node by default. Only an
/// explicit `VPN_GATE_DIRECT_TUNNEL_PROXY=http://host:port` overrides this.
async fn open_physical(
    remote: SocketAddr,
    tunnel_proxy: Option<&str>,
) -> Result<TcpStream, String> {
    let Some(proxy) = tunnel_proxy.map(str::trim).filter(|s| !s.is_empty()) else {
        return TcpStream::connect(remote)
            .await
            .map_err(|e| format!("connect {remote}: {e}"));
    };
    let proxy_host = proxy
        .trim()
        .strip_prefix("http://")
        .or_else(|| proxy.trim().strip_prefix("https://"))
        .unwrap_or(proxy.trim())
        .trim_end_matches('/');
    let target = remote.to_string();
    let mut stream = TcpStream::connect(proxy_host)
        .await
        .map_err(|e| format!("connect proxy {proxy_host}: {e}"))?;
    let request = format!(
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| format!("proxy CONNECT write: {e}"))?;
    let mut response = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while response.len() < 8192 {
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|e| format!("proxy CONNECT read: {e}"))?;
        response.push(byte[0]);
        if response.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&response);
    let status = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("");
    if status != "200" {
        return Err(format!("proxy CONNECT rejected: {}", head.lines().next().unwrap_or("")));
    }
    Ok(stream)
}

pub struct DirectGate {
    pub channel: Channel,
    pub ipv4: Ipv4Addr,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl DirectGate {
    pub async fn connect(
        profile: PreparedProfile,
        tunnel_proxy: Option<String>,
    ) -> Result<Self, String> {
        let remote = profile.remote;
        let mut session = Session::start(profile.content(), remote)
            .map_err(|e| format!("OpenVPN start: {e}"))?;
        let input = session.input();
        let cancel = CancellationToken::new();
        let debug = std::env::var("VPN_GATE_DIRECT_DEBUG")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let generation = Arc::new(AtomicU64::new(0));
        let writer: Arc<Mutex<Option<OwnedWriteHalf>>> = Arc::new(Mutex::new(None));
        let (net_tx, net_rx) = oneshot::channel::<(Channel, NetworkConfig)>();

        let event_cancel = cancel.clone();
        let event_input = input.clone();
        let event_generation = generation.clone();
        let event_writer = writer.clone();
        let task = tokio::spawn(async move {
            let mut net_tx = Some(net_tx);
            let mut pipe_tx: Option<ts_netstack_smoltcp::WakingPipeSender> = None;
            loop {
                tokio::select! {
                    _ = event_cancel.cancelled() => {
                        event_input.stop();
                        break;
                    }
                    event = session.next_event() => match event {
                        Ok(Event::Dial { generation: g }) => {
                            if debug {
                                eprintln!("ovpn[{g}]: dial");
                            }
                            event_generation.store(g, Ordering::Release);
                            match open_physical(remote, tunnel_proxy.as_deref()).await {
                                Ok(stream) => {
                                    if debug {
                                        eprintln!("ovpn[{g}]: physical connected {remote}");
                                    }
                                    let (read_half, write_half) = stream.into_split();
                                    *event_writer.lock().await = Some(write_half);
                                    let connected = event_input.transport_connected(g).await;
                                    if debug {
                                        eprintln!("ovpn[{g}]: transport_connected={connected:?}");
                                    }
                                    let reader_input = event_input.clone();
                                    let reader_cancel = event_cancel.clone();
                                    tokio::spawn(async move {
                                        let mut read_half = read_half;
                                        let mut len_buf = [0u8; 2];
                                        let mut frames = 0u64;
                                        loop {
                                            tokio::select! {
                                                _ = reader_cancel.cancelled() => break,
                                                result = read_half.read_exact(&mut len_buf) => {
                                                    if result.is_err() { break; }
                                                    let len = u16::from_be_bytes(len_buf) as usize;
                                                    if len == 0 || len > OPENVPN_FRAME_MAX { break; }
                                                    let mut buf = vec![0u8; len];
                                                    if read_half.read_exact(&mut buf).await.is_err() {
                                                        if debug { eprintln!("ovpn[{g}]: reader read failed"); }
                                                        break;
                                                    }
                                                    frames += 1;
                                                    if debug && frames <= 3 {
                                                        eprintln!("ovpn[{g}]: recv frame #{frames} len={len}");
                                                    }
                                                    if reader_input.receive_transport(g, &buf).await.is_err() {
                                                        if debug { eprintln!("ovpn[{g}]: receive_transport failed"); }
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        if debug { eprintln!("ovpn[{g}]: reader exit frames={frames}"); }
                                        let _ = reader_input.transport_failed(g).await;
                                    });
                                }
                                Err(error) => {
                                    if debug {
                                        eprintln!("ovpn[{g}]: physical dial failed: {error}");
                                    }
                                    let _ = event_input.transport_failed(g).await;
                                }
                            }
                        }
                        Ok(Event::TransportPacket { packet, .. }) => {
                            if debug {
                                eprintln!("ovpn: send frame len={}", packet.len());
                            }
                            if packet.len() <= OPENVPN_FRAME_MAX {
                                let mut frame = Vec::with_capacity(packet.len() + 2);
                                frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
                                frame.extend_from_slice(&packet);
                                if let Some(write_half) = event_writer.lock().await.as_mut()
                                    && write_half.write_all(&frame).await.is_err()
                                {
                                    let g = event_generation.load(Ordering::Acquire);
                                    let _ = event_input.transport_failed(g).await;
                                }
                            }
                        }
                        Ok(Event::IpPacket { packet, .. }) => {
                            if let Some(sender) = &pipe_tx {
                                sender.send(&packet);
                            }
                        }
                        Ok(Event::Network { config, .. }) => {
                            if let Some(tx) = net_tx.take() {
                                let mut stack_config = Config::default();
                                stack_config.mtu = config.mtu as usize;
                                let (stack, pipe) = piped(stack_config);
                                let channel = stack.command_channel();
                                let _stack_task = stack.spawn_tokio();
                                pipe_tx = Some(pipe.tx);
                                let pipe_input = event_input.clone();
                                let pipe_generation = event_generation.clone();
                                let pipe_cancel = event_cancel.clone();
                                tokio::spawn(async move {
                                    let mut rx = pipe.rx;
                                    loop {
                                        tokio::select! {
                                            _ = pipe_cancel.cancelled() => break,
                                            packet = rx.recv_async() => {
                                                let Some(packet) = packet else { break; };
                                                let g = pipe_generation.load(Ordering::Acquire);
                                                if pipe_input.send_ip(g, &packet).await.is_err() { break; }
                                            }
                                        }
                                    }
                                });
                                let _ = tx.send((channel, config));
                            }
                        }
                        Ok(Event::State { generation, name, error, fatal }) => {
                            if debug {
                                eprintln!("ovpn[{generation}]: state={name} error={error} fatal={fatal}");
                            }
                        }
                        Ok(Event::Stopped) => {
                            if debug {
                                eprintln!("ovpn: stopped");
                            }
                            break;
                        }
                        Err(error) => {
                            if debug {
                                eprintln!("ovpn: event error: {error}");
                            }
                        }
                    }
                }
            }
            let _ = session.shutdown().await;
        });

        let (channel, config) = tokio::time::timeout(NETWORK_TIMEOUT, net_rx)
            .await
            .map_err(|_| "OpenVPN network setup timed out".to_string())?
            .map_err(|_| "OpenVPN stopped before network setup".to_string())?;
        let ipv4 = config.ipv4.ok_or("OpenVPN did not assign IPv4")?;
        channel
            .set_ips([IpAddr::V4(ipv4)])
            .await
            .map_err(|e| format!("configure userspace IP: {e}"))?;
        Ok(Self {
            channel,
            ipv4,
            mtu: config.mtu,
            dns: config.dns_servers,
            cancel,
            task,
        })
    }

    /// Opens a TCP connection through the VPN Gate tunnel.
    pub async fn tcp_connect(
        &self,
        remote: SocketAddr,
        local_port: u16,
    ) -> Result<ts_netstack_smoltcp::netsock::TcpStream, String> {
        let local = SocketAddr::new(IpAddr::V4(self.ipv4), local_port);
        self.channel
            .tcp_connect(local, remote)
            .await
            .map_err(|e| format!("tunnel connect: {e}"))
    }

    pub async fn shutdown(&self) {
        self.cancel.cancel();
        self.task.abort();
    }
}
