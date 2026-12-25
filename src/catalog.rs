//! Direct VPN Gate catalogue acquisition, reusing usque-core's validated
//! mirror racing, SHA-256 checks and atomic cache switching. No WARP tunnel
//! is opened: the directory is fetched over the physical network only.
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{
    CatalogueHttp, CatalogueStore, DirectCatalogueHttp, DirectoryDownloader, DirectoryError,
    DownloadProgress, ListQuery, ServerList, WarpCatalogueSource,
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

pub struct Catalogue {
    store: CatalogueStore,
    downloader: DirectoryDownloader,
}

impl Catalogue {
    pub fn new(cache_dir: &Path) -> Self {
        let store = CatalogueStore::new(cache_dir);
        let downloader = DirectoryDownloader::new(store.clone());
        Self { store, downloader }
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
}
