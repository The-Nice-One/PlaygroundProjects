//! Tile fetching, decoding, caching, and budgeted entity spawning.

use bevy::picking::Pickable;
use bevy::prelude::*;
use flate2::bufread::GzDecoder;
use mvt_reader::Reader;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::building_colors::{MAT_BUILDING_UNIFIED, unified_building_material};
use crate::cache::{ColorMaterialCache, MaterialCache, RawTileCache, TileLruCache};
use crate::components::{MapCamera2d, MapCamera3d, MapLayer, TileCoord, TileRoot};
use crate::events::{LoadTileEvent, UnloadTileEvent};
use crate::lot_database::BinTiers;
use crate::mesher::EarcutScratch;
use crate::plugin::{MapConfig, RenderMode};
use crate::renderer::{RendererRegistry, RendererSnapshot, is_rail_class};
use crate::spatial_grid::{BuildingSpatialGrid, TileSpatialGrid};
use crate::streaming::{ActiveTileView, TileStreamDirty};
use crate::style::layer_style;
use crate::types::{ParsedFeature, convert_mvt_value};

/// Dyn-compatible tile source — uses `Pin<Box<dyn Future>>` instead of `async fn`
/// so the trait can be object-safe.
pub trait TileSource: Send + Sync + 'static {
    fn zoom_bounds(&self) -> (u8, u8) {
        (14, 14)
    }

    fn get_tile(
        &self,
        z: u8,
        x: u32,
        y: u32,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Vec<u8>>, String>> + Send>>;
}

// Async task spawning

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn_task<F>(fut: F, handle: Option<&TokioHandle>)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    handle.expect("TokioHandle missing on native").0.spawn(fut);
}

#[cfg(target_arch = "wasm32")]
pub fn spawn_task<F>(fut: F, _handle: Option<&TokioHandle>)
where
    F: std::future::Future<Output = ()> + 'static,
{
    wasm_bindgen_futures::spawn_local(fut);
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Resource, Clone)]
pub struct TokioHandle(pub tokio::runtime::Handle);

#[cfg(target_arch = "wasm32")]
#[derive(Resource, Clone)]
pub struct TokioHandle;

#[derive(Resource, Clone)]
pub struct TileQueue(pub Arc<Mutex<VecDeque<TileLoadOutcome>>>);

#[derive(Resource, Clone)]
pub struct ArcTileSource(pub Arc<dyn TileSource>);

impl ArcTileSource {
    pub fn new(s: impl TileSource) -> Self {
        Self(Arc::new(s))
    }
}

/// Yields control back to the browser's main thread to prevent blocking the render loop.
#[cfg(target_arch = "wasm32")]
async fn yield_to_browser() {
    use js_sys::Promise;
    use send_wrapper::SendWrapper;
    use wasm_bindgen_futures::JsFuture;
    let _ = SendWrapper::new(JsFuture::from(Promise::resolve(
        &wasm_bindgen::JsValue::UNDEFINED,
    )))
    .await;
}

// Tile render data

pub enum TileLoadOutcome {
    Ready(TileRenderData),
    Empty { coord: TileCoord, generation: u64 },
    Failed { coord: TileCoord, generation: u64 },
}

/// Produced off the main thread and consumed by `process_loaded_tiles_system`.
pub struct TileRenderData {
    pub coord: TileCoord,
    pub generation: u64,
    /// Non-building layers like roads, water, parks, etc.
    pub layer_meshes: Vec<LayerMeshPayload>,
    /// Unified vertex-colored building mesh for the entire tile.
    pub building_mesh: Option<Mesh>,
    /// Pre-built per-tile spatial index for interactive `LotDatabase` buildings.
    pub spatial_grid: TileSpatialGrid,
    /// Render state for mode-switching verification.
    pub mode: RenderMode,
}

pub struct LayerMeshPayload {
    pub layer: String,
    pub mesh: Mesh,
    pub mat_key: String,
}

// Load request system

pub fn handle_load_events_system(
    mut events: MessageReader<LoadTileEvent>,
    source: Option<Res<ArcTileSource>>,
    handle: Res<TokioHandle>,
    queue: Res<TileQueue>,
    raw_cache: Res<RawTileCache>,
    registry: Res<RendererRegistry>,
    config: Res<MapConfig>,
    bin_tiers: Res<BinTiers>,
    mode: Res<State<RenderMode>>,
    mut cache: ResMut<TileLruCache>,
    camera_q: Query<
        (&GlobalTransform, Option<&MapCamera2d>),
        Or<(With<MapCamera3d>, With<MapCamera2d>)>,
    >,
) {
    let Some(source) = source else {
        return;
    };

    let mut requests: Vec<(TileCoord, u64, f32)> = events
        .read()
        .filter_map(|ev| {
            cache
                .begin_load(ev.coord)
                .map(|epoch| (ev.coord, epoch, f32::MAX))
        })
        .collect();

    if requests.is_empty() {
        return;
    }

    let snapshot = registry.snapshot(config.clone(), bin_tiers.clone(), mode.get().clone());

    if let Ok((cam_tf, is_2d)) = camera_q.single() {
        let c = cam_tf.translation();
        let cam_xz = if is_2d.is_some() {
            Vec2::new(c.x, -c.y)
        } else {
            Vec2::new(c.x, c.z)
        };
        for (coord, _, dist) in &mut requests {
            *dist = cam_xz.distance(config.tile_world_xz(*coord));
        }
        requests.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal));
    }

    for (coord, generation, _) in requests {
        let src = Arc::clone(&source.0);
        let q = queue.0.clone();
        let rc = raw_cache.clone();
        let snap = snapshot.clone();

        spawn_task(
            async move {
                let mvt_bytes: Arc<Vec<u8>> = if let Some(cached) = rc.get(&coord) {
                    cached
                } else {
                    match src.get_tile(coord.z, coord.x, coord.y).await {
                        Ok(Some(raw)) => match decompress_if_gzip(raw) {
                            Ok(decompressed_vec) => {
                                let decompressed = Arc::new(decompressed_vec);
                                rc.insert(coord, Arc::clone(&decompressed));
                                decompressed
                            }
                            Err(e) => {
                                warn!("Tile decompress error for {coord}: {e}");
                                q.lock()
                                    .unwrap()
                                    .push_back(TileLoadOutcome::Failed { coord, generation });
                                return;
                            }
                        },
                        Ok(None) => {
                            q.lock()
                                .unwrap()
                                .push_back(TileLoadOutcome::Empty { coord, generation });
                            return;
                        }
                        Err(e) => {
                            warn!("Fetch error for {coord}: {e}");
                            q.lock()
                                .unwrap()
                                .push_back(TileLoadOutcome::Failed { coord, generation });
                            return;
                        }
                    }
                };

                if mvt_bytes.is_empty() {
                    q.lock()
                        .unwrap()
                        .push_back(TileLoadOutcome::Empty { coord, generation });
                    return;
                }

                #[cfg(target_arch = "wasm32")]
                yield_to_browser().await;

                match decode_mesh_tile(coord, generation, &mvt_bytes, &snap) {
                    Ok(data) => {
                        q.lock().unwrap().push_back(TileLoadOutcome::Ready(data));
                    }
                    Err(e) => {
                        warn!("Mesh build error for {coord}: {e}");
                        q.lock()
                            .unwrap()
                            .push_back(TileLoadOutcome::Failed { coord, generation });
                    }
                }
            },
            Some(&handle),
        );
    }
}

// Main-thread spawn system

pub fn process_loaded_tiles_system(
    queue: Res<TileQueue>,
    config: Res<MapConfig>,
    mode: Res<State<RenderMode>>,
    active_view: Res<ActiveTileView>,
    mut stream_dirty: ResMut<TileStreamDirty>,
    mut cache: ResMut<TileLruCache>,
    mut spatial_grid: ResMut<BuildingSpatialGrid>,
    mut mat_cache: ResMut<MaterialCache>,
    mut col_cache: ResMut<ColorMaterialCache>,
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut col_mats: ResMut<Assets<ColorMaterial>>,
    mut unload_ev: MessageWriter<UnloadTileEvent>,
) {
    #[cfg(target_arch = "wasm32")]
    const MAX_TILES_PER_FRAME: usize = 1;
    #[cfg(not(target_arch = "wasm32"))]
    const MAX_TILES_PER_FRAME: usize = 3;

    #[cfg(target_arch = "wasm32")]
    const MAX_ENTITIES_PER_FRAME: usize = 80;
    #[cfg(not(target_arch = "wasm32"))]
    const MAX_ENTITIES_PER_FRAME: usize = 400;

    let mut tile_budget = MAX_TILES_PER_FRAME;
    let mut entity_budget = MAX_ENTITIES_PER_FRAME;
    let mut q = queue.0.lock().unwrap();

    while tile_budget > 0 && entity_budget > 0 {
        let outcome = match q.pop_front() {
            Some(o) => o,
            None => break,
        };

        let mut data = match outcome {
            TileLoadOutcome::Empty { coord, generation } => {
                cache.mark_empty(coord, generation);
                stream_dirty.0 = true;
                continue;
            }
            TileLoadOutcome::Failed { coord, generation } => {
                cache.fail_load(&coord, generation);
                continue;
            }
            TileLoadOutcome::Ready(d) => d,
        };

        // Drop builds from superseded mode switches.
        if data.generation != cache.generation() || data.mode != *mode.get() {
            continue;
        }

        let estimated = 1 + data.layer_meshes.len() + usize::from(data.building_mesh.is_some());
        if estimated > entity_budget && entity_budget < MAX_ENTITIES_PER_FRAME {
            q.push_front(TileLoadOutcome::Ready(data));
            break;
        }
        tile_budget -= 1;
        entity_budget = entity_budget.saturating_sub(estimated);

        let coord = data.coord;
        let is_2d = *mode.get() == RenderMode::Mode2D;
        let mut offset = BuildingSpatialGrid::tile_origin_for_mode(&config, coord, mode.get().clone());
        let zoom_depth_steps = (config.zoom as i32 - coord.z as i32).max(0) as f32;
        if is_2d {
            // Coarse fallback tiles sit strictly underneath higher-zoom child tiles.
            offset.z -= zoom_depth_steps * 10.0;
        } else {
            offset.y -= zoom_depth_steps * 0.25;
        }
        let tile_tf = Transform::from_translation(offset);
        let root_vis = if active_view.visible_set.is_empty() || active_view.visible_set.contains(&coord)
        {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };

        let root_entity = commands
            .spawn((
                TileRoot,
                coord,
                tile_tf,
                GlobalTransform::from(tile_tf),
                root_vis,
                InheritedVisibility::default(),
            ))
            .id();

        let (evicted, replaced) =
            cache.finish_load_pinned(coord, root_entity, &active_view.pinned);
        stream_dirty.0 = true;
        if let Some(old_root) = replaced {
            commands.entity(old_root).despawn();
        }
        for evicted_coord in evicted {
            unload_ev.write(UnloadTileEvent {
                coord: evicted_coord,
            });
        }

        let mut building_mesh_handle: Handle<Mesh> = Handle::default();

        commands.entity(root_entity).with_children(|parent| {
            if is_2d {
                let white_mat = col_cache.get_or_create("base_2d", &mut col_mats, || {
                    ColorMaterial {
                        color: Color::WHITE,
                        ..default()
                    }
                });

                for payload in data.layer_meshes {
                    let z = match payload.layer.as_str() {
                        "ground" => 0.5,
                        "landcover" => 1.0,
                        "landuse" => 2.0,
                        "park" => 3.0,
                        "water" => 4.0,
                        "aeroway" => 4.5,
                        "aeroway_runway" => 4.6,
                        "transportation_minor" => 5.0,
                        "transportation_local" => 5.1,
                        "transportation_arterial" | "transportation" => 5.2,
                        "transportation_highway" => 5.3,
                        "transportation_rail" => 5.5,
                        _ => 0.0,
                    };
                    let local_tf = Transform::from_xyz(0.0, 0.0, z);
                    parent.spawn((
                        Mesh2d(meshes.add(payload.mesh)),
                        MeshMaterial2d(white_mat.clone()),
                        local_tf,
                        GlobalTransform::from_translation(offset + local_tf.translation),
                        Visibility::default(),
                        MapLayer(payload.layer),
                        Pickable::IGNORE,
                    ));
                }

                if let Some(mesh) = data.building_mesh {
                    building_mesh_handle = meshes.add(mesh);
                    let local_tf = Transform::from_xyz(0.0, 0.0, 6.0);
                    parent.spawn((
                        Mesh2d(building_mesh_handle.clone()),
                        MeshMaterial2d(white_mat),
                        local_tf,
                        GlobalTransform::from_translation(offset + local_tf.translation),
                        Visibility::default(),
                        MapLayer("building".to_owned()),
                        Pickable::IGNORE,
                    ));
                }
            } else {
                for payload in data.layer_meshes {
                    let style = layer_style(&payload.layer);
                    let mat = mat_cache.get_or_create(&payload.mat_key, &mut materials, || {
                        style.into_material()
                    });
                    let y_nudge = match payload.layer.as_str() {
                        "ground" | "landcover" => 0.00,
                        "landuse" => 0.02,
                        "park" => 0.04,
                        "aeroway" => 0.05,
                        "water" => 0.06,
                        "aeroway_runway" => 0.07,
                        "transportation_minor" => 0.075,
                        "transportation_local" => 0.08,
                        "transportation_arterial" | "transportation" => 0.085,
                        "transportation_highway" => 0.09,
                        "transportation_rail" => 0.10,
                        _ => 0.00,
                    };
                    let local_tf = Transform::from_xyz(0.0, y_nudge, 0.0);
                    parent.spawn((
                        Mesh3d(meshes.add(payload.mesh)),
                        MeshMaterial3d(mat),
                        local_tf,
                        GlobalTransform::from_translation(offset + local_tf.translation),
                        Visibility::default(),
                        MapLayer(payload.layer),
                        Pickable::IGNORE,
                    ));
                }

                if let Some(mesh) = data.building_mesh {
                    let mat = mat_cache.get_or_create(
                        MAT_BUILDING_UNIFIED,
                        &mut materials,
                        unified_building_material,
                    );
                    building_mesh_handle = meshes.add(mesh);
                    parent.spawn((
                        Mesh3d(building_mesh_handle.clone()),
                        MeshMaterial3d(mat),
                        Transform::default(),
                        GlobalTransform::from(tile_tf),
                        Visibility::default(),
                        MapLayer("building".to_owned()),
                        Pickable::IGNORE,
                    ));
                }
            }
        });

        data.spatial_grid.mesh_handle = building_mesh_handle;
        spatial_grid.insert_tile(data.spatial_grid);
    }
}

// Unload system

pub fn unload_tile_system(
    mut events: MessageReader<UnloadTileEvent>,
    mut commands: Commands,
    mut lru: ResMut<TileLruCache>,
    mut spatial_grid: ResMut<BuildingSpatialGrid>,
) {
    for ev in events.read() {
        if let Some(root) = lru.roots.get(&ev.coord).copied() {
            commands.entity(root).despawn();
        }
        lru.remove(&ev.coord);
        spatial_grid.remove_tile(&ev.coord);
    }
}

// Background worker

fn decompress_if_gzip(raw: Vec<u8>) -> Result<Vec<u8>, String> {
    if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut gz = GzDecoder::new(&raw[..]);
        let mut out = Vec::with_capacity(raw.len() * 2);
        gz.read_to_end(&mut out)
            .map_err(|e| format!("gzip: {e}"))?;
        return Ok(out);
    }
    Ok(raw)
}

fn decode_mesh_tile(
    coord: TileCoord,
    generation: u64,
    mvt_bytes: &[u8],
    snapshot: &RendererSnapshot,
) -> Result<TileRenderData, String> {
    static LOGGED_TILES: AtomicUsize = AtomicUsize::new(0);
    let log_layers = LOGGED_TILES.fetch_add(1, Ordering::Relaxed) < 4;

    let reader = Reader::new(mvt_bytes.to_vec()).map_err(|e| format!("mvt: {e}"))?;
    let layer_meta = reader
        .get_layer_metadata()
        .map_err(|e| format!("meta: {e}"))?;

    if log_layers {
        let names: Vec<String> = layer_meta
            .iter()
            .map(|m| format!("{}:{}", m.name, m.feature_count))
            .collect();
        info!("Decoded tile {coord} ({} B MVT): [{}]", mvt_bytes.len(), names.join(", "));
    }

    let mut layer_meshes = Vec::new();
    let mut building_mesh = None;
    let mut spatial_grid = TileSpatialGrid::build(
        coord,
        BuildingSpatialGrid::tile_origin_for_mode(&snapshot.config, coord, snapshot.mode.clone()),
        snapshot.mode == RenderMode::Mode2D,
        Vec::new(),
    );
    let mut scratch = EarcutScratch::default();
    let mut has_land_features = false;

    for meta in layer_meta {
        // Skip parsing features and property maps for unrendered layers (poi, housenumber, waterway, etc.),
        // and skip buildings completely on coarse overview tiles (z <= 12).
        if !snapshot.wants_layer(&meta.name) || (meta.name == "building" && coord.z < 13) {
            continue;
        }

        let raw_features = match reader.get_features(meta.layer_index) {
            Ok(f) => f,
            Err(_) => continue,
        };

        let features: Vec<ParsedFeature> = raw_features
            .into_iter()
            .map(|f| ParsedFeature {
                geometry: f.geometry,
                properties: f
                    .properties
                    .unwrap_or_default()
                    .iter()
                    .map(|(k, v)| (k.clone(), convert_mvt_value(v)))
                    .collect(),
            })
            .collect();

        if meta.name == "building" {
            let (mesh, grid) =
                snapshot.build_building_layer_unified(&features, coord, &mut scratch);
            if mesh.is_some() {
                has_land_features = true;
            }
            building_mesh = mesh;
            spatial_grid = grid;
        } else if meta.name == "aeroway" {
            let mut runways: Vec<&ParsedFeature> = Vec::new();
            let mut other: Vec<&ParsedFeature> = Vec::new();

            for f in &features {
                let class = f.prop_str("class").unwrap_or("");
                if class == "runway" || class == "taxiway" {
                    runways.push(f);
                } else {
                    other.push(f);
                }
            }

            if let Some((mesh, mat_key)) =
                snapshot.build_layer_refs("aeroway", &other, coord, &mut scratch)
            {
                has_land_features = true;
                layer_meshes.push(LayerMeshPayload {
                    layer: "aeroway".to_owned(),
                    mesh,
                    mat_key,
                });
            }
            if let Some((mesh, mat_key)) =
                snapshot.build_layer_refs("aeroway_runway", &runways, coord, &mut scratch)
            {
                has_land_features = true;
                layer_meshes.push(LayerMeshPayload {
                    layer: "aeroway_runway".to_owned(),
                    mesh,
                    mat_key,
                });
            }
        } else if meta.name == "transportation" {
            let mut highway_feats: Vec<&ParsedFeature> = Vec::new();
            let mut arterial_feats: Vec<&ParsedFeature> = Vec::new();
            let mut local_feats: Vec<&ParsedFeature> = Vec::new();
            let mut minor_feats: Vec<&ParsedFeature> = Vec::new();
            let mut rail_feats: Vec<&ParsedFeature> = Vec::new();

            for f in &features {
                let class = f.prop_str("class").unwrap_or("");
                let brunnel = f.prop_str("brunnel").unwrap_or("");

                if class == "ferry" {
                    continue;
                }
                if is_rail_class(class) {
                    if brunnel != "tunnel" {
                        rail_feats.push(f);
                    }
                    continue;
                }

                let is_ramp = f.prop_f32("ramp").unwrap_or(0.0) >= 0.5;
                match class {
                    "motorway" | "trunk" | "primary" => {
                        if is_ramp {
                            arterial_feats.push(f);
                        } else {
                            highway_feats.push(f);
                        }
                    }
                    "secondary" | "tertiary" | "busway" | "bus_guideway" => {
                        arterial_feats.push(f);
                    }
                    "service" | "path" | "footway" | "pedestrian" | "cycleway" | "track"
                    | "steps" | "bridleway" | "pier" | "bridge" | "platform" | "raceway" => {
                        minor_feats.push(f);
                    }
                    _ => {
                        // OpenMapTiles maps residential/unclassified/living_street to class="minor".
                        local_feats.push(f);
                    }
                }
            }

            for (sub_layer, list) in [
                ("transportation_highway", &highway_feats),
                ("transportation_arterial", &arterial_feats),
                ("transportation_local", &local_feats),
                ("transportation_minor", &minor_feats),
                ("transportation_rail", &rail_feats),
            ] {
                if let Some((mesh, mat_key)) =
                    snapshot.build_layer_refs(sub_layer, list, coord, &mut scratch)
                {
                    has_land_features = true;
                    layer_meshes.push(LayerMeshPayload {
                        layer: sub_layer.to_owned(),
                        mesh,
                        mat_key,
                    });
                }
            }
        } else {
            let normalized = if meta.name == "ocean" {
                "water"
            } else {
                meta.name.as_str()
            };
            let refs: Vec<&ParsedFeature> = features.iter().collect();
            if let Some((mesh, mat_key)) =
                snapshot.build_layer_refs(normalized, &refs, coord, &mut scratch)
            {
                if normalized != "water" {
                    has_land_features = true;
                }
                layer_meshes.push(LayerMeshPayload {
                    layer: normalized.to_owned(),
                    mesh,
                    mat_key,
                });
            }
        }
    }

    // Add a ground base quad underneath land/city tiles so gaps between blocks/streets
    // don't show empty void, while pure-ocean tiles remain water/clear.
    if has_land_features {
        layer_meshes.insert(
            0,
            LayerMeshPayload {
                layer: "ground".to_owned(),
                mesh: snapshot.build_ground_layer(coord),
                mat_key: "ground_flat".to_owned(),
            },
        );
    }

    Ok(TileRenderData {
        coord,
        generation,
        layer_meshes,
        building_mesh,
        spatial_grid,
        mode: snapshot.mode.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompress_gzip_handles_empty_mvt_payload_without_returning_raw_header() {
        // Exact 23-byte empty-deflate gzip sequence emitted by Tilemaker for 0-layer tiles.
        let empty_tilemaker_gz = vec![
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x01, 0x00, 0x00, 0xff,
            0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let decompressed = decompress_if_gzip(empty_tilemaker_gz).expect("valid empty gzip");
        assert!(decompressed.is_empty());

        // Non-gzip bytes pass straight through.
        let raw_pbf = vec![0x1a, 0x04, 0x74, 0x65];
        assert_eq!(decompress_if_gzip(raw_pbf.clone()).unwrap(), raw_pbf);

        // Corrupt gzip header must error rather than falling back to protobuf decode.
        assert!(decompress_if_gzip(vec![0x1f, 0x8b, 0x08, 0xff]).is_err());
    }
}
