//! Direct VPN Gate catalogue acquisition, reusing usque-core's validated
//! mirror racing, SHA-256 checks and atomic cache switching. No WARP tunnel
//! is opened: the directory is fetched over the physical network only.
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{
    CatalogueHttp, CatalogueStore, DirectCatalogueHttp, DirectoryDownloader, DirectoryError,
    DownloadProgress, ListQuery, PreparedProfile, Selection, ServerList, ServerSummary,
    WarpCatalogueSource,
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
        let primary: Arc<dyn CatalogueHttp> = Arc::new(DirectCatalogueHttp::new()?);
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
        let primary: Arc<dyn CatalogueHttp> = Arc::new(DirectCatalogueHttp::new()?);
        self.downloader
            .probe_profile(selection, primary, &NoTunnelFallback, cancel)
            .await
    }
}
