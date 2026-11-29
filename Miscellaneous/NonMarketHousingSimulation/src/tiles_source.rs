//! PMTiles and MBTiles async readers for local and remote data.

use crate::loader::TileSource;
#[cfg(target_arch = "wasm32")]
use crate::tile_backend::BrowserHttpBackend;
#[cfg(not(target_arch = "wasm32"))]
use crate::tile_backend::ReqwestHttpBackend;
use pmtiles::{AsyncPmTilesReader, HashMapCache, TileCoord as PmtCoord, TileId};
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
type Backend = ReqwestHttpBackend;
#[cfg(target_arch = "wasm32")]
type Backend = BrowserHttpBackend;

pub struct PmTilesTileSource {
    /// `AsyncPmTilesReader::get_tile` takes `&self` and `HashMapCache` uses an
    /// internal `RwLock`, allowing concurrent tile range fetches without a mutex.
    reader: Arc<AsyncPmTilesReader<Backend, HashMapCache>>,
    zoom_bounds: (u8, u8),
}

impl PmTilesTileSource {
    pub async fn new(url: String) -> Result<Self, String> {
        #[cfg(not(target_arch = "wasm32"))]
        let backend = ReqwestHttpBackend {
            url,
            client: reqwest::Client::builder()
                .build()
                .map_err(|e| e.to_string())?,
        };
        #[cfg(target_arch = "wasm32")]
        let backend = BrowserHttpBackend { url };

        let reader = AsyncPmTilesReader::try_from_source_and_cache(backend, HashMapCache::default())
            .await
            .map_err(|e| format!("PMTiles reader init fail: {:?}", e))?;

        let header = reader.get_header();
        let min_z = header.min_zoom.min(header.max_zoom);
        let max_z = header.max_zoom.max(min_z);
        bevy::log::info!(
            "PMTiles header loaded: zoom {min_z}..={max_z}, type={:?}",
            header.tile_type
        );

        Ok(Self {
            reader: Arc::new(reader),
            zoom_bounds: (min_z, max_z),
        })
    }
}

impl TileSource for PmTilesTileSource {
    fn zoom_bounds(&self) -> (u8, u8) {
        self.zoom_bounds
    }

    fn get_tile(
        &self,
        z: u8,
        x: u32,
        y: u32,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<u8>>, String>> + Send>>
    {
        let reader = Arc::clone(&self.reader);
        Box::pin(async move {
            let Ok(pmt_coord) = PmtCoord::new(z, x, y) else {
                return Ok(None);
            };
            let tile_id = TileId::from(pmt_coord);
            Ok(reader
                .get_tile(tile_id)
                .await
                .map_err(|e| format!("{:?}", e))?
                .map(|b| b.to_vec()))
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
pub struct MbtilesTileSource {
    pool: mbtiles::MbtilesPool,
    zoom_bounds: (u8, u8),
}

#[cfg(not(target_arch = "wasm32"))]
impl MbtilesTileSource {
    pub async fn open(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let pool = mbtiles::MbtilesPool::open_readonly(path).await?;
        let zoom_bounds = match pool.get_metadata().await {
            Ok(meta) => {
                let min_z = meta.tilejson.minzoom.unwrap_or(14);
                let max_z = meta.tilejson.maxzoom.unwrap_or(14).max(min_z);
                bevy::log::info!("MBTiles metadata loaded: zoom {min_z}..={max_z}");
                (min_z, max_z)
            }
            Err(_) => (14, 14),
        };
        Ok(Self { pool, zoom_bounds })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl TileSource for MbtilesTileSource {
    fn zoom_bounds(&self) -> (u8, u8) {
        self.zoom_bounds
    }

    fn get_tile(
        &self,
        z: u8,
        x: u32,
        y: u32,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<u8>>, String>> + Send>>
    {
        let pool = self.pool.clone();
        Box::pin(async move { pool.get_tile(z, x, y).await.map_err(|e| e.to_string()) })
    }
}
