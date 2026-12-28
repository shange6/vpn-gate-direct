//! Direct VPN Gate catalogue acquisition, reusing usque-core's validated
//! mirror racing, SHA-256 checks and atomic cache switching. No WARP tunnel
//! is opened: metadata and per-node `.ovpn` profiles are fetched over HTTP(S),
//! optionally through an HTTP CONNECT proxy, while the OpenVPN tunnel itself
//! always connects directly to the node.
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{
    CONNECT_TIMEOUT, CatalogueHttp, CatalogueStore, DirectCatalogueHttp, DirectoryDownloader,
    DirectoryError, DownloadProgress, ListQuery, PreparedProfile, RESPONSE_TIMEOUT, Selection,
    ServerList, ServerSummary, WarpCatalogueSource, approved_url, response_limit,
};

/// The standalone client has no WARP fallback. When direct acquisition fails,
/// the cached directory stays intact and the refresh reports Unavailable.
struct NoTunnelFallback;

#[async_trait]
impl WarpCatalogueSource for NoTunnelFallback {
    async fn open(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Arc<dyn CatalogueHttp>, DirectoryError> {
        Err(DirectoryError::Unavailable)
    }
}

/// Information-only HTTP client: uses an HTTP CONNECT proxy for HTTPS
/// catalogue and profile downloads, with the same URL allowlist, size limits
/// and timeout budget as `DirectCatalogueHttp`.
struct ProxyCatalogueHttp {
    client: reqwest::Client,
}

impl ProxyCatalogueHttp {
    fn new(proxy: &str) -> Result<Self, DirectoryError> {
        let proxy = reqwest::Proxy::all(proxy).map_err(|_| DirectoryError::Request)?;
        let client = reqwest::Client::builder()
            .proxy(proxy)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(RESPONSE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| DirectoryError::Request)?;
        Ok(Self { client })
    }
}

#[async_trait]
impl CatalogueHttp for ProxyCatalogueHttp {
    async fn get(
        &self,
        url: &str,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, DirectoryError> {
        if !approved_url(url) {
            return Err(DirectoryError::Request);
        }
        let limit = response_limit(url);
        let request = async {
            let mut response = self
                .client
                .get(url)
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .send()
                .await
                .map_err(request_error)?;
            if response.status() != reqwest::StatusCode::OK {
                return Err(DirectoryError::Request);
            }
            if response.content_length().is_some_and(|n| n > limit as u64) {
                return Err(DirectoryError::SizeLimit);
            }
            if response
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .is_some_and(|v| v != "identity")
            {
                return Err(DirectoryError::InvalidDirectory);
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(request_error)? {
                if chunk.len() > limit.saturating_sub(bytes.len()) {
                    return Err(DirectoryError::SizeLimit);
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(DirectoryError::Cancelled),
            result = request => result,
        }
    }
}

fn request_error(error: reqwest::Error) -> DirectoryError {
    if error.is_timeout() {
        DirectoryError::Timeout
    } else {
        DirectoryError::Request
    }
}

/// Resolve the proxy used only for catalogue/profile HTTP(S) downloads.
/// `VPN_GATE_DIRECT_HTTP_PROXY` is preferred; `VPN_GATE_DIRECT_PROXY` is kept
/// as a backwards-compatible alias. The physical OpenVPN tunnel never uses it.
fn info_proxy() -> Option<String> {
    ["VPN_GATE_DIRECT_HTTP_PROXY", "VPN_GATE_DIRECT_PROXY"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.trim().is_empty()))
}

fn info_http() -> Result<Arc<dyn CatalogueHttp>, DirectoryError> {
    match info_proxy() {
        Some(proxy) => Ok(Arc::new(ProxyCatalogueHttp::new(proxy.trim())?)),
        None => Ok(Arc::new(DirectCatalogueHttp::new()?)),
    }
}

#[derive(Clone)]
pub struct Catalogue {
    store: CatalogueStore,
    downloader: Arc<DirectoryDownloader>,
}

impl Catalogue {
    pub fn new(cache_dir: &Path) -> Self {
        let store = CatalogueStore::new(cache_dir);
        let downloader = DirectoryDownloader::new(store.clone());
        Self {
            store,
            downloader: Arc::new(downloader),
        }
    }

    pub fn store(&self) -> &CatalogueStore {
        &self.store
    }

    pub async fn refresh(&self) -> Result<DownloadProgress, DirectoryError> {
        let primary = info_http()?;
        self.downloader
            .refresh(primary, &NoTunnelFallback, &CancellationToken::new())
            .await
    }

    pub fn list(&self, query: &ListQuery) -> Result<ServerList, DirectoryError> {
        self.store.list(query)
    }

    /// Resolve one node's OpenVPN profile on demand from the pinned pool config,
    /// with SHA-256 validation and local caching. No WARP underlay.
    pub async fn profile(
        &self,
        selection: &Selection,
        cancel: &CancellationToken,
    ) -> Result<(ServerSummary, PreparedProfile), DirectoryError> {
        let primary = info_http()?;
        self.downloader
            .probe_profile(selection, primary, &NoTunnelFallback, cancel)
            .await
    }
}
