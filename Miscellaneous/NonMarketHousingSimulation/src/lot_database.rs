//! Asynchronous lot-level property data loading from binary lookup files.

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

use bevy::prelude::*;
use flate2::read::GzDecoder;

use crate::RUN_LOCAL;
use crate::components::{ConstructionSite, LotData, OwnershipTier};
use crate::loader::{TokioHandle, spawn_task};
use crate::plugin::AppState;
use crate::sim_budget::HousingStats;
use crate::tile_backend::http_get_bytes;

// Paths

pub const LOT_LOOKUP_PATH: &str = "./res/lot_lookup.bin.gz";
pub const LOT_DB_URL: &str = "https://content-spf.funguylabs.app/user-uploads/lot_lookup.bin.gz";

// Binary constants

const MAGIC: &[u8; 4] = b"LOTD";
const HEADER_SIZE: usize = 12;
const RECORD_SIZE: usize = 92;

// BinTiers

/// Lightweight snapshot of baseline lot records plus sparse player-modified tiers.
/// Cloned cheaply via `Arc` into each tile-load worker so vertex colors and
/// interactive spatial-grid entries can be built off the main thread.
#[derive(Resource, Default, Clone)]
pub struct BinTiers {
    pub baseline: Arc<Vec<LotData>>,
    pub overrides: Arc<HashMap<u32, OwnershipTier>>,
}

impl BinTiers {
    /// Returns the effective ownership tier byte if `bin` exists in `LotDatabase`.
    pub fn tier_for(&self, bin: u32) -> Option<u8> {
        if let Some(ov) = self.overrides.get(&bin) {
            return Some(ov.as_u8());
        }
        self.baseline
            .binary_search_by_key(&bin, |r| r.bin)
            .ok()
            .map(|idx| self.baseline[idx].ownership.as_u8())
    }
}

// LotDatabase

#[derive(Resource, Default)]
pub struct LotDatabase {
    /// Sorted ascending by BIN for O(log N) binary search without hash overhead.
    pub baseline: Arc<Vec<LotData>>,
    /// Sparse map of player-modified ownership tiers (`Converted` or `Construction`).
    pub overrides: HashMap<u32, OwnershipTier>,
    /// Active construction sites keyed by BIN.
    pub constructions: HashMap<u32, ConstructionSite>,
}

impl LotDatabase {
    /// Look up static property attributes for `bin`.
    pub fn get(&self, bin: u32) -> Option<&LotData> {
        let idx = self.baseline.binary_search_by_key(&bin, |r| r.bin).ok()?;
        Some(&self.baseline[idx])
    }

    /// Returns effective ownership tier including player conversions/constructions.
    pub fn effective_ownership(&self, bin: u32) -> Option<OwnershipTier> {
        if let Some(ov) = self.overrides.get(&bin) {
            return Some(*ov);
        }
        self.get(bin).map(|r| r.ownership)
    }

    /// Updates effective ownership for `bin` and mirrors it into `BinTiers`.
    pub fn set_override(
        &mut self,
        bin: u32,
        tier: OwnershipTier,
        bin_tiers: &mut BinTiers,
    ) {
        self.overrides.insert(bin, tier);
        Arc::make_mut(&mut bin_tiers.overrides).insert(bin, tier);
    }
}

// Async-load channel resource

#[derive(Resource)]
pub struct LotDbReceiver(pub tokio::sync::oneshot::Receiver<Result<LotDatabase, String>>);

// Startup system

/// Fires an async task to read, decompress, and parse the binary file.
/// Runs in `Startup`, and the channel receiver is polled each frame until ready.
pub fn start_lot_db_load(mut commands: Commands, handle: Res<TokioHandle>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    commands.insert_resource(LotDbReceiver(rx));

    spawn_task(
        async move {
            let path = if crate::RUN_LOCAL {
                LOT_LOOKUP_PATH
            } else {
                LOT_DB_URL
            };
            let result = load_and_parse(path).await;
            let _ = tx.send(result);
        },
        Some(&handle),
    );

    let source = if crate::RUN_LOCAL {
        "local disk"
    } else {
        "URL"
    };
    info!("LotDatabase: loading from {source} …");
}

// Poll system

/// Polls the oneshot receiver each frame. On success, inserts `LotDatabase`
/// and `BinTiers` as resources and transitions to `AppState::Playing`.
/// On failure or channel closed, logs a warning and transitions anyway so the
/// map still works without property data.
pub fn poll_lot_db_load(
    mut commands: Commands,
    mut receiver: Option<ResMut<LotDbReceiver>>,
    mut next_state: ResMut<NextState<AppState>>,
    mut stats: ResMut<HousingStats>,
) {
    let Some(ref mut rx) = receiver else {
        return;
    };

    use tokio::sync::oneshot::error::TryRecvError;
    match rx.0.try_recv() {
        Ok(Ok(db)) => {
            info!(
                "LotDatabase: {} records loaded — starting simulation",
                db.baseline.len()
            );

            let mut baseline_m = 0;
            let mut baseline_nm = 0;
            for lot in db.baseline.iter() {
                if lot.ownership.is_non_market() {
                    baseline_nm += lot.units_res as u32;
                } else if lot.ownership == OwnershipTier::Market {
                    baseline_m += lot.units_res as u32;
                }
            }

            stats.baseline_market = baseline_m;
            stats.baseline_nonmarket = baseline_nm;
            commands.insert_resource(BinTiers {
                baseline: Arc::clone(&db.baseline),
                overrides: Arc::new(HashMap::new()),
            });
            commands.insert_resource(db);
            commands.remove_resource::<LotDbReceiver>();
            next_state.set(AppState::Playing);
        }
        Ok(Err(e)) => {
            warn!("LotDatabase: load error — {e}  (continuing without property data)");
            commands.insert_resource(LotDatabase::default());
            commands.insert_resource(BinTiers::default());
            commands.remove_resource::<LotDbReceiver>();
            next_state.set(AppState::Playing);
        }
        Err(TryRecvError::Empty) => { /* not ready yet, try again next frame */ }
        Err(e) => {
            warn!("LotDatabase: channel error — {e}");
            commands.insert_resource(LotDatabase::default());
            commands.insert_resource(BinTiers::default());
            commands.remove_resource::<LotDbReceiver>();
            next_state.set(AppState::Playing);
        }
    }
}

// Async helpers

#[cfg(not(target_arch = "wasm32"))]
async fn get_compressed_bytes(url: &str) -> Result<Vec<u8>, String> {
    tokio::fs::read(url)
        .await
        .map_err(|e| format!("read '{url}': {e}"))
}

async fn load_and_parse(url: &str) -> Result<LotDatabase, String> {
    #[cfg(not(target_arch = "wasm32"))]
    let compressed = if RUN_LOCAL {
        get_compressed_bytes(url).await?
    } else {
        http_get_bytes(url).await?
    };

    #[cfg(target_arch = "wasm32")]
    let compressed = if RUN_LOCAL {
        error!("Local Lot Data loading is not supported on WASM");
        return Err("Local Lot Data loading is not supported on WASM".to_owned());
    } else {
        http_get_bytes(url).await?
    };

    #[cfg(not(target_arch = "wasm32"))]
    {
        tokio::task::spawn_blocking(move || parse_bytes(&compressed))
            .await
            .map_err(|e| format!("spawn_blocking: {e}"))?
    }
    #[cfg(target_arch = "wasm32")]
    {
        parse_bytes(&compressed)
    }
}

/// Streams gzip-compressed LOTD records directly into a compact sorted `Vec<LotData>`,
/// avoiding allocating the full uncompressed byte buffer in memory.
pub fn parse_bytes(compressed: &[u8]) -> Result<LotDatabase, String> {
    let mut gz = GzDecoder::new(Cursor::new(compressed));

    let mut header = [0u8; HEADER_SIZE];
    gz.read_exact(&mut header)
        .map_err(|e| format!("gzip/header read: {e}"))?;

    if &header[0..4] != MAGIC {
        return Err(format!("bad magic bytes: {:?}", &header[0..4]));
    }
    let record_size = u16::from_le_bytes([header[6], header[7]]) as usize;
    let count = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;

    if record_size != RECORD_SIZE {
        return Err(format!(
            "unexpected record size {record_size} bytes (expected {RECORD_SIZE})"
        ));
    }

    let mut records = Vec::with_capacity(count.min(2_000_000));
    let mut rec = [0u8; RECORD_SIZE];
    let mut prev_bin = 0u32;
    let mut sorted = true;

    for i in 0..count {
        gz.read_exact(&mut rec)
            .map_err(|e| format!("truncated at record {i}/{count}: {e}"))?;
        let parsed = parse_record(&rec);
        if i > 0 && parsed.bin < prev_bin {
            sorted = false;
        }
        prev_bin = parsed.bin;
        records.push(parsed);
    }

    if !sorted {
        records.sort_unstable_by_key(|r| r.bin);
    }

    Ok(LotDatabase {
        baseline: Arc::new(records),
        overrides: HashMap::new(),
        constructions: HashMap::new(),
    })
}

/// Parse one 92-byte record slice into a `LotData`.
fn parse_record(b: &[u8; RECORD_SIZE]) -> LotData {
    let bin = u32::from_le_bytes(b[0..4].try_into().unwrap());
    let bbl = u64::from_le_bytes(b[4..12].try_into().unwrap());
    let height_m = f32::from_le_bytes(b[12..16].try_into().unwrap());
    let assessed = u32::from_le_bytes(b[16..20].try_into().unwrap());
    let exempt = u32::from_le_bytes(b[20..24].try_into().unwrap());
    let lot_area = u32::from_le_bytes(b[24..28].try_into().unwrap());
    let res_far = f32::from_le_bytes(b[28..32].try_into().unwrap());
    let units_res = u16::from_le_bytes(b[32..34].try_into().unwrap());
    let units_total = u16::from_le_bytes(b[34..36].try_into().unwrap());
    let num_floors = b[36];
    let bldg_class = [b[38], b[39]];
    let ownership = OwnershipTier::from_u8(b[40]);

    let raw_owner = &b[44..92];
    let trimmed_end = raw_owner
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(raw_owner.len());
    let valid_owner = match std::str::from_utf8(&raw_owner[..trimmed_end]) {
        Ok(s) => s,
        Err(e) => std::str::from_utf8(&raw_owner[..e.valid_up_to()]).unwrap_or(""),
    };
    let mut owner = [0u8; 48];
    let owner_len = valid_owner.len();
    owner[..owner_len].copy_from_slice(valid_owner.as_bytes());

    LotData {
        bin,
        bbl,
        height_m,
        assessed,
        exempt,
        lot_area,
        res_far,
        units_res,
        units_total,
        num_floors,
        bldg_class,
        ownership,
        owner,
        owner_len: owner_len as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn streaming_parse_bytes_and_binary_search() {
        let mut raw = Vec::new();
        raw.extend_from_slice(MAGIC);
        raw.push(1); // version
        raw.push(0); // pad
        raw.extend_from_slice(&(RECORD_SIZE as u16).to_le_bytes());
        raw.extend_from_slice(&2u32.to_le_bytes());

        // Record 1: BIN 200 (intentionally out of order to test fallback sort)
        let mut r1 = [0u8; RECORD_SIZE];
        r1[0..4].copy_from_slice(&200u32.to_le_bytes());
        r1[32..34].copy_from_slice(&12u16.to_le_bytes());
        r1[40] = OwnershipTier::PARKING;
        r1[44..55].copy_from_slice(b"CITY LOT LLC"[..11].as_ref());
        raw.extend_from_slice(&r1);

        // Record 2: BIN 100
        let mut r2 = [0u8; RECORD_SIZE];
        r2[0..4].copy_from_slice(&100u32.to_le_bytes());
        r2[32..34].copy_from_slice(&40u16.to_le_bytes());
        r2[40] = OwnershipTier::MARKET;
        r2[44..54].copy_from_slice(b"OWNER TEST");
        raw.extend_from_slice(&r2);

        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).unwrap();
        let gz = enc.finish().unwrap();

        let mut db = parse_bytes(&gz).unwrap();
        assert_eq!(db.baseline.len(), 2);
        assert_eq!(db.baseline[0].bin, 100);
        assert_eq!(db.baseline[1].bin, 200);
        assert_eq!(db.get(100).unwrap().owner_str(), "OWNER TEST");
        assert_eq!(db.get(200).unwrap().owner_str(), "CITY LOT LL");
        assert!(db.get(999).is_none());

        let mut tiers = BinTiers {
            baseline: Arc::clone(&db.baseline),
            overrides: Arc::new(HashMap::new()),
        };
        assert_eq!(tiers.tier_for(100), Some(OwnershipTier::MARKET));
        db.set_override(100, OwnershipTier::Converted, &mut tiers);
        assert_eq!(tiers.tier_for(100), Some(OwnershipTier::CONVERTED));
        assert_eq!(db.effective_ownership(100), Some(OwnershipTier::Converted));
    }
}
