//! Shared core for the `vpn-gate-direct` CLI and GUI binaries.
pub mod catalog;
pub mod probe;
pub mod proxy;
pub mod tunnel;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{ListQuery, Selection, ServerSummary};

use crate::catalog::Catalogue;
use crate::proxy::ProxyServer;
use crate::tunnel::DirectGate;

pub const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:10809";
pub const DEFAULT_SOCKS5_ADDR: &str = "127.0.0.1:10808";

pub fn cache_dir() -> PathBuf {
    std::env::var_os("VPN_GATE_DIRECT_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let base = std::env::var_os("LOCALAPPDATA")
                .or_else(|| std::env::var_os("XDG_DATA_HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            base.join("vpn-gate-direct")
        })
}

/// Environment fallback for the CLI. GUI supplies its own setting explicitly.
pub fn env_info_proxy() -> Option<String> {
    ["VPN_GATE_DIRECT_HTTP_PROXY", "VPN_GATE_DIRECT_PROXY"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.trim().is_empty()))
}

pub fn env_tunnel_proxy() -> Option<String> {
    std::env::var("VPN_GATE_DIRECT_TUNNEL_PROXY")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

pub fn env_debug() -> bool {
    std::env::var("VPN_GATE_DIRECT_DEBUG")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// The core list API caps one page at 100 rows; walk offsets for full runs.
pub fn collect_all(
    catalog: &Catalogue,
    query: &ListQuery,
) -> Result<Vec<ServerSummary>, Box<dyn std::error::Error>> {
    let mut all = Vec::new();
    loop {
        let mut page = query.clone();
        page.offset = all.len();
        page.limit = 100;
        let list = catalog.list(&page)?;
        if list.servers.is_empty() {
            break;
        }
        all.extend(list.servers);
        if all.len() >= list.total {
            break;
        }
    }
    Ok(all)
}

pub struct Serving {
    pub server_id: String,
    pub server_ip: IpAddr,
    pub ipv4: Ipv4Addr,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    pub http_bind: SocketAddr,
    pub socks_bind: SocketAddr,
    gate: Arc<DirectGate>,
    http: ProxyServer,
    socks: ProxyServer,
}

impl Serving {
    pub async fn start(
        catalog: &Catalogue,
        server: &ServerSummary,
        tunnel_proxy: Option<String>,
        http_addr: SocketAddr,
        socks_addr: SocketAddr,
    ) -> Result<Self, String> {
        let selection = Selection {
            server_id: server.id.clone(),
            config_sha256: server.config_sha256.clone(),
        };
        let (_, profile) = catalog
            .profile(&selection, &CancellationToken::new())
            .await
            .map_err(|e| format!("profile: {e:?}"))?;
        let gate = Arc::new(DirectGate::connect(profile, tunnel_proxy).await?);
        let cancel = CancellationToken::new();
        let http = match ProxyServer::start(http_addr, gate.clone(), cancel.clone()).await {
            Ok(server) => server,
            Err(e) => {
                gate.shutdown().await;
                return Err(format!("http proxy: {e}"));
            }
        };
        let socks = match ProxyServer::start(socks_addr, gate.clone(), cancel.clone()).await {
            Ok(server) => server,
            Err(e) => {
                http.shutdown().await;
                gate.shutdown().await;
                return Err(format!("socks5 proxy: {e}"));
            }
        };
        Ok(Self {
            server_id: server.id.clone(),
            server_ip: server.ip,
            ipv4: gate.ipv4,
            mtu: gate.mtu,
            dns: gate.dns.clone(),
            http_bind: http.bind,
            socks_bind: socks.bind,
            gate,
            http,
            socks,
        })
    }

    pub async fn shutdown(self) {
        self.http.shutdown().await;
        self.socks.shutdown().await;
        self.gate.shutdown().await;
    }
}
