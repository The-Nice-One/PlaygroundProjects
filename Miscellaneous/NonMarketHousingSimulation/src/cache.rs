//! LRU caching and material re-use primitives for GPU and tile memory management.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use bevy::pbr::StandardMaterial;
use bevy::prelude::*;

use crate::components::TileCoord;

// Material cache

/// Stores one `Handle<StandardMaterial>` per layer-style key.
#[derive(Resource, Default)]
pub struct MaterialCache {
    cache: HashMap<String, Handle<StandardMaterial>>,
}

impl MaterialCache {
    /// Return a cached handle if one exists for `key`, otherwise call `build`,
    /// insert the result into `Assets<StandardMaterial>`, cache, and return it.
    pub fn get_or_create(
        &mut self,
        key: &str,
        materials: &mut Assets<StandardMaterial>,
        build: impl FnOnce() -> StandardMaterial,
    ) -> Handle<StandardMaterial> {
        self.cache
            .entry(key.to_owned())
            .or_insert_with(|| materials.add(build()))
            .clone()
    }
}

#[derive(Resource, Default)]
pub struct ColorMaterialCache {
    cache: HashMap<String, Handle<ColorMaterial>>,
}

impl ColorMaterialCache {
    pub fn get_or_create(
        &mut self,
        key: &str,
        materials: &mut Assets<ColorMaterial>,
        build: impl FnOnce() -> ColorMaterial,
    ) -> Handle<ColorMaterial> {
        self.cache
            .entry(key.to_owned())
            .or_insert_with(|| materials.add(build()))
            .clone()
    }
}

// Raw decompressed MVT tile cache

struct RawTileCacheInner {
    max_tiles: usize,
    entries: HashMap<TileCoord, Arc<Vec<u8>>>,
    order: VecDeque<TileCoord>,
}

impl RawTileCacheInner {
    fn new(max_tiles: usize) -> Self {
        let cap = max_tiles.max(1);
        Self {
            max_tiles: cap,
            entries: HashMap::with_capacity(cap + 1),
            order: VecDeque::with_capacity(cap + 1),
        }
    }

    fn get(&mut self, coord: &TileCoord) -> Option<Arc<Vec<u8>>> {
        let val = self.entries.get(coord).cloned()?;
        self.order.retain(|c| c != coord);
        self.order.push_back(*coord);
        Some(val)
    }

    fn insert(&mut self, coord: TileCoord, bytes: Arc<Vec<u8>>) {
        if self.entries.contains_key(&coord) {
            self.order.retain(|c| *c != coord);
        } else if self.entries.len() >= self.max_tiles {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
        self.entries.insert(coord, bytes);
        self.order.push_back(coord);
    }
}

/// Thread-safe LRU cache storing decompressed MVT bytes so 2D/3D mode toggles
/// skip network fetches and gzip decompression.
#[derive(Resource, Clone)]
pub struct RawTileCache {
    inner: Arc<Mutex<RawTileCacheInner>>,
}

impl RawTileCache {
    pub fn new(max_tiles: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RawTileCacheInner::new(max_tiles))),
        }
    }

    pub fn get(&self, coord: &TileCoord) -> Option<Arc<Vec<u8>>> {
        self.inner.lock().unwrap().get(coord)
    }

    pub fn insert(&self, coord: TileCoord, bytes: Arc<Vec<u8>>) {
        self.inner.lock().unwrap().insert(coord, bytes);
    }
}

impl Default for RawTileCache {
    fn default() -> Self {
        Self::new(32)
    }
}

// Tile LRU cache

/// Tracks loaded tiles in LRU order and signals which tile to evict when
/// `max_tiles` is exceeded. Uses a monotonic `generation` epoch to discard
/// stale in-flight builds after 2D/3D mode switches.
#[derive(Resource)]
pub struct TileLruCache {
    /// Maximum number of tiles kept in GPU memory simultaneously.
    pub max_tiles: usize,
    /// Maps tile coordinates to their root entity ID for O(1) despawning.
    pub roots: HashMap<TileCoord, Entity>,
    /// Front = LRU (oldest), back = MRU (newest).
    order: VecDeque<TileCoord>,
    loaded: HashSet<TileCoord>,
    /// Tiles whose load request is in-flight for the current generation.
    in_flight: HashSet<TileCoord>,
    /// Tiles confirmed absent (`Ok(None)`) in the tile source so we avoid re-requesting them.
    empty: HashSet<TileCoord>,
    /// Incremented whenever loaded tiles are cleared (e.g., 2D <-> 3D mode switch).
    generation: u64,
}

impl TileLruCache {
    pub fn new(max_tiles: usize) -> Self {
        let cap = max_tiles.max(1);
        Self {
            max_tiles: cap,
            roots: HashMap::with_capacity(cap + 1),
            order: VecDeque::with_capacity(cap + 1),
            loaded: HashSet::with_capacity(cap + 1),
            in_flight: HashSet::new(),
            empty: HashSet::new(),
            generation: 0,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    // In-flight tracking

    /// Returns `Some(generation)` if the tile should be fetched (not loaded,
    /// in-flight, or known empty), marking it as in-flight as a side effect.
    pub fn begin_load(&mut self, coord: TileCoord) -> Option<u64> {
        if self.loaded.contains(&coord)
            || self.in_flight.contains(&coord)
            || self.empty.contains(&coord)
        {
            return None;
        }
        self.in_flight.insert(coord);
        Some(self.generation)
    }

    /// Clears `in_flight` on a transient fetch/decode failure so the tile can be retried.
    pub fn fail_load(&mut self, coord: &TileCoord, epoch: u64) {
        if epoch == self.generation {
            self.in_flight.remove(coord);
        }
    }

    /// Marks `coord` as absent in the tile source (`Ok(None)`).
    pub fn mark_empty(&mut self, coord: TileCoord, epoch: u64) {
        if epoch == self.generation {
            self.in_flight.remove(&coord);
            self.empty.insert(coord);
        }
    }

    // LRU access

    /// Called when a tile finishes spawning on the main thread.
    /// Returns `(evicted_lru_coord, replaced_existing_root)` so callers never leak entities.
    pub fn finish_load(
        &mut self,
        coord: TileCoord,
        root: Entity,
    ) -> (Option<TileCoord>, Option<Entity>) {
        self.in_flight.remove(&coord);

        if self.loaded.contains(&coord) {
            self.order.retain(|c| *c != coord);
            self.order.push_back(coord);
            let old = self.roots.insert(coord, root);
            return (None, old);
        }

        self.loaded.insert(coord);
        self.roots.insert(coord, root);
        self.order.push_back(coord);

        if self.loaded.len() > self.max_tiles {
            let evicted = self.order.pop_front().unwrap();
            self.loaded.remove(&evicted);
            (Some(evicted), None)
        } else {
            (None, None)
        }
    }

    /// Mark a tile as manually unloaded.
    pub fn remove(&mut self, coord: &TileCoord) {
        self.loaded.remove(coord);
        self.in_flight.remove(coord);
        self.roots.remove(coord);
        self.order.retain(|c| c != coord);
    }

    /// Clears all loaded and in-flight state and advances `generation` for mode switches.
    /// Returns all previously loaded `(coord, root_entity)` pairs for immediate despawn.
    pub fn clear_for_mode_switch(&mut self) -> Vec<(TileCoord, Entity)> {
        self.generation = self.generation.wrapping_add(1);
        self.loaded.clear();
        self.in_flight.clear();
        self.order.clear();
        self.roots.drain().collect()
    }

    // Queries

    pub fn is_loaded(&self, coord: &TileCoord) -> bool {
        self.loaded.contains(coord)
    }

    pub fn is_in_flight(&self, coord: &TileCoord) -> bool {
        self.in_flight.contains(coord)
    }

    pub fn is_empty_tile(&self, coord: &TileCoord) -> bool {
        self.empty.contains(coord)
    }
}

impl Default for TileLruCache {
    fn default() -> Self {
        Self::new(64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_tile_cache_evicts_lru_and_promotes_hits() {
        let cache = RawTileCache::new(2);
        let c1 = TileCoord::new(14, 1, 1);
        let c2 = TileCoord::new(14, 2, 2);
        let c3 = TileCoord::new(14, 3, 3);

        cache.insert(c1, Arc::new(vec![1]));
        cache.insert(c2, Arc::new(vec![2]));
        // Promote c1 so c2 becomes LRU
        assert_eq!(*cache.get(&c1).unwrap(), vec![1]);
        cache.insert(c3, Arc::new(vec![3]));

        assert!(cache.get(&c1).is_some());
        assert!(cache.get(&c2).is_none());
        assert!(cache.get(&c3).is_some());
    }

    #[test]
    fn tile_lru_cache_tracks_failures_empty_and_generations() {
        let mut lru = TileLruCache::new(2);
        let c1 = TileCoord::new(14, 1, 1);
        let c2 = TileCoord::new(14, 2, 2);

        let g0 = lru.begin_load(c1).unwrap();
        assert!(lru.begin_load(c1).is_none()); // already in flight

        // Transient failure allows retry
        lru.fail_load(&c1, g0);
        assert!(lru.begin_load(c1).is_some());

        // Empty tile suppresses future requests
        lru.mark_empty(c2, g0);
        assert!(lru.is_empty_tile(&c2));
        assert!(lru.begin_load(c2).is_none());

        // Finish load and advance generation on mode switch
        let (evicted, replaced) = lru.finish_load(c1, Entity::from_bits(1));
        assert!(evicted.is_none());
        assert!(replaced.is_none());
        let drained = lru.clear_for_mode_switch();
        assert_eq!(drained.len(), 1);
        assert_eq!(lru.generation(), g0 + 1);
        assert!(!lru.is_loaded(&c1));
    }
}
