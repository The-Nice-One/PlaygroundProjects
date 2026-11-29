use std::collections::HashSet;

use bevy::prelude::*;

use crate::cache::TileLruCache;
use crate::components::{MapCamera2d, MapCamera3d, TileCoord, TileRoot};
use crate::events::{LoadTileEvent, UnloadTileEvent};
use crate::plugin::{MapConfig, RenderMode};
use crate::streaming::camera::CameraState;
use crate::streaming::culling::fog_bounds_for_distance;

/// Minimum zoom level requested by viewport tile streaming.
pub const MIN_STREAM_ZOOM: u8 = 10;
/// Maximum zoom level requested by viewport tile streaming.
pub const MAX_STREAM_ZOOM: u8 = 14;
/// Overall active tile budget (continuous viewport target estimate for 2D & fallback safety).
pub const MAX_VIEWPORT_TILES: usize = 96;
/// High safety ceiling for 3D frustum-and-fog selection so wide monitors never clip active tiles.
pub const MAX_3D_STREAM_TILES: usize = 144;
/// Conservative upper height (world units above `ground_y`) for 3D tile bounding boxes so tall
/// buildings near screen edges or fog horizon stay loaded until wholly obscured by linear fog.
pub const MAX_TILE_BUILDING_HEIGHT: f32 = 30.0;
/// Hysteresis padding outside linear `fog_end` (where Bevy DistanceFog is already 100% opaque).
pub const FOG_ENTER_PAD: f32 = 8.0;
pub const FOG_KEEP_PAD: f32 = 36.0;
/// Vertical / depth bias applied per zoom step behind `config.zoom` so child tiles draw over parents.
pub const FALLBACK_Z_STEP_2D: f32 = 10.0;
pub const FALLBACK_Y_STEP_3D: f32 = 0.25;

/// Tracks the currently targeted zoom level, viewport tile coverage, fallback tiles, and pins.
#[derive(Resource, Debug, Clone)]
pub struct ActiveTileView {
    pub target_z: u8,
    pub visible_target: HashSet<TileCoord>,
    pub visible_set: HashSet<TileCoord>,
    pub pinned: HashSet<TileCoord>,
}

impl Default for ActiveTileView {
    fn default() -> Self {
        Self {
            target_z: MAX_STREAM_ZOOM,
            visible_target: HashSet::new(),
            visible_set: HashSet::new(),
            pinned: HashSet::new(),
        }
    }
}

/// Set to `true` whenever tile availability, zoom bounds, or render mode changes so the active
/// viewport tile set recomputes immediately even when the camera is stationary.
#[derive(Resource, Debug, Clone, Copy, Default)]
pub struct TileStreamDirty(pub bool);

#[derive(Default)]
pub struct StreamCameraTracker {
    pub last_pos: Vec3,
    pub last_scale: f32,
    pub last_dir: Vec3,
    pub initialized: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct FrustumPlanes3d {
    pub cam_pos: Vec3,
    pub focus_xz: Vec2,
    /// Inward-pointing unit normals for `[near, left, right, top, bottom]` planes through `cam_pos`.
    pub normals: [Vec3; 5],
}

impl FrustumPlanes3d {
    /// Builds 5 inward unit frustum normals from camera world basis vectors and half-FOV tangents.
    pub fn from_basis(
        cam_pos: Vec3,
        focus_xz: Vec2,
        fwd: Vec3,
        right: Vec3,
        up: Vec3,
        tan_half_fov_x: f32,
        tan_half_fov_y: f32,
    ) -> Self {
        let fwd_n = fwd.normalize_or(Vec3::NEG_Z);
        let right_n = right.normalize_or(Vec3::X);
        let up_n = up.normalize_or(Vec3::Y);
        let tx = tan_half_fov_x.clamp(0.15, 2.5);
        let ty = tan_half_fov_y.clamp(0.15, 2.5);

        Self {
            cam_pos,
            focus_xz,
            normals: [
                fwd_n,
                (fwd_n * tx + right_n).normalize_or(fwd_n),
                (fwd_n * tx - right_n).normalize_or(fwd_n),
                (fwd_n * ty - up_n).normalize_or(fwd_n),
                (fwd_n * ty + up_n).normalize_or(fwd_n),
            ],
        }
    }

    /// Extracts perspective frustum planes directly from the active 3D camera projection.
    pub fn from_camera(cam_tf: &GlobalTransform, projection: &Projection, focus: Vec3) -> Self {
        let (tan_x, tan_y) = match projection {
            Projection::Perspective(p) => {
                let ty = (p.fov * 0.5).tan().max(0.15);
                let tx = ty * p.aspect_ratio.max(0.5);
                (tx, ty)
            }
            _ => (0.74, 0.42),
        };
        Self::from_basis(
            cam_tf.translation(),
            Vec2::new(focus.x, focus.z),
            cam_tf.forward().as_vec3(),
            cam_tf.right().as_vec3(),
            cam_tf.up().as_vec3(),
            tan_x,
            tan_y,
        )
    }
}

#[derive(bevy::ecs::system::SystemParam)]
pub struct TileStreamQueries<'w, 's> {
    pub cam_3d_q: Query<
        'w,
        's,
        (&'static Projection, &'static GlobalTransform),
        (With<MapCamera3d>, Without<TileRoot>),
    >,
    pub cam_2d_q: Query<
        'w,
        's,
        (&'static Camera, &'static GlobalTransform, &'static Transform),
        (With<MapCamera2d>, Without<MapCamera3d>, Without<TileRoot>),
    >,
    pub tile_roots_q: Query<
        'w,
        's,
        (
            Entity,
            &'static TileCoord,
            &'static mut Transform,
            &'static mut Visibility,
        ),
        (With<TileRoot>, Without<MapCamera3d>, Without<MapCamera2d>),
    >,
}

/// Triggers initial tile streaming at the configured origin once the tile source or game mode enters.
pub fn request_initial_tiles(
    config: Res<MapConfig>,
    mut cache: ResMut<TileLruCache>,
    mut load_ev: MessageWriter<LoadTileEvent>,
    mut stream_dirty: ResMut<TileStreamDirty>,
) {
    stream_dirty.0 = true;
    for dy in -1i32..=1 {
        for dx in -1i32..=1 {
            let x = (config.origin_x as i64 + dx as i64).max(0) as u32;
            let y = (config.origin_y as i64 + dy as i64).max(0) as u32;
            let coord = TileCoord::new(config.zoom, x, y);
            if !cache.is_loaded(&coord) && !cache.is_in_flight(&coord) && !cache.is_empty_tile(&coord)
            {
                cache.touch(&coord);
                load_ev.write(LoadTileEvent { coord });
            }
        }
    }
}

/// Computes `(min_wx, min_wz), (max_wx, max_wz)` in world map ground coordinates for the 2D camera.
pub fn viewport_world_bounds_2d(
    camera: &Camera,
    cam_tf: &GlobalTransform,
    fallback_half_extent: f32,
) -> (Vec2, Vec2) {
    let cam_pos = cam_tf.translation();
    let fallback = (
        Vec2::new(
            cam_pos.x - fallback_half_extent,
            -cam_pos.y - fallback_half_extent,
        ),
        Vec2::new(
            cam_pos.x + fallback_half_extent,
            -cam_pos.y + fallback_half_extent,
        ),
    );

    let Some(rect) = camera.logical_viewport_rect() else {
        return fallback;
    };

    let screen_corners = [
        Vec2::new(rect.min.x, rect.min.y),
        Vec2::new(rect.max.x, rect.min.y),
        Vec2::new(rect.min.x, rect.max.y),
        Vec2::new(rect.max.x, rect.max.y),
    ];

    let mut min_w = Vec2::splat(f32::INFINITY);
    let mut max_w = Vec2::splat(f32::NEG_INFINITY);
    let mut any_valid = false;

    for corner in screen_corners {
        if let Ok(world_2d) = camera.viewport_to_world_2d(cam_tf, corner) {
            // Map 2D orthographic (x, y) to ground (wx, wz) = (x, -y).
            let map_pt = Vec2::new(world_2d.x, -world_2d.y);
            min_w = min_w.min(map_pt);
            max_w = max_w.max(map_pt);
            any_valid = true;
        }
    }

    if any_valid {
        (min_w, max_w)
    } else {
        fallback
    }
}

/// Minimum Euclidean 3D distance from `cam_pos` to a tile's conservative 3D AABB `[min_y..max_y]`.
/// Because Bevy linear `DistanceFog` uses `length(fragment - cam_pos)`, any tile with
/// `d_min >= fog_end` renders 100% opaque in `ClearColor` fog and can load/unload invisibly.
#[inline]
pub fn tile_aabb_min_distance_3d(
    cam_pos: Vec3,
    tile_xz: Vec2,
    half_tw: f32,
    min_y: f32,
    max_y: f32,
) -> f32 {
    let closest = Vec3::new(
        cam_pos.x.clamp(tile_xz.x - half_tw, tile_xz.x + half_tw),
        cam_pos.y.clamp(min_y, max_y),
        cam_pos.z.clamp(tile_xz.y - half_tw, tile_xz.y + half_tw),
    );
    cam_pos.distance(closest)
}

/// Tests whether a tile touches the linear-fog sphere (`d_min <= fog_end + fog_pad`) AND
/// intersects the 5-plane camera frustum expanded by off-screen side pre-load margins
/// (or sits directly beneath the camera / focus bubble).
#[inline]
pub fn tile_in_frustum_and_fog(
    tile_xz: Vec2,
    tile_size: f32,
    ground_y: f32,
    frustum: &FrustumPlanes3d,
    fog_end: f32,
    is_prev_visible: bool,
) -> bool {
    let half_tw = tile_size * 0.5;
    let max_y = ground_y + MAX_TILE_BUILDING_HEIGHT;
    let min_dist = tile_aabb_min_distance_3d(frustum.cam_pos, tile_xz, half_tw, ground_y, max_y);

    let fog_limit = fog_end + if is_prev_visible { FOG_KEEP_PAD } else { FOG_ENTER_PAD };
    if min_dist > fog_limit {
        return false;
    }

    let side_margin = if is_prev_visible {
        tile_size * 1.15
    } else {
        tile_size * 0.65
    };
    let cam_xz = Vec2::new(frustum.cam_pos.x, frustum.cam_pos.z);
    let near_bubble = tile_size * 0.90 + side_margin * 0.25;
    if tile_xz.distance(cam_xz) <= near_bubble || tile_xz.distance(frustum.focus_xz) <= near_bubble {
        return true;
    }

    let half_y = MAX_TILE_BUILDING_HEIGHT * 0.5;
    let box_offset = Vec3::new(tile_xz.x, ground_y + half_y, tile_xz.y) - frustum.cam_pos;
    for n in frustum.normals {
        let signed_dist = box_offset.dot(n);
        let proj_r = n.x.abs() * half_tw + n.y.abs() * half_y + n.z.abs() * half_tw;
        if signed_dist + proj_r < -side_margin {
            return false;
        }
    }
    true
}

/// Desired cartographic zoom for 2D orthographic view scale with small anti-jitter hysteresis.
/// Steps progressively `z = 14` (all buildings) -> `z = 13` (large `area > ZRES12^2` buildings)
/// -> `z = 12..10`, holding `z = 13` past the building hide band (`0.47..0.49`) so a single zoom-in
/// notch restores cached `z = 13` buildings immediately.
pub fn desired_zoom_2d(scale: f32, prev_z: u8, min_z: u8, max_z: u8) -> u8 {
    let candidate = if scale <= 0.30 {
        14
    } else if scale <= 0.62 {
        13
    } else if scale <= 1.25 {
        12
    } else if scale <= 2.50 {
        11
    } else {
        10
    }
    .clamp(min_z, max_z);

    if prev_z < min_z || prev_z > max_z || candidate == prev_z {
        return candidate;
    }
    const H: f32 = 0.015;
    if candidate < prev_z {
        let thresh = threshold_between_zoom_2d(prev_z);
        if scale < thresh * (1.0 + H) {
            return prev_z;
        }
    } else {
        let thresh = threshold_between_zoom_2d(prev_z + 1);
        if scale > thresh * (1.0 - H) {
            return prev_z;
        }
    }
    candidate
}

fn threshold_between_zoom_2d(upper_z: u8) -> f32 {
    match upper_z {
        14 => 0.30,
        13 => 0.62,
        12 => 1.25,
        11 => 2.50,
        _ => 5.00,
    }
}

/// Desired cartographic zoom for 3D camera distance with tight anti-jitter hysteresis.
/// Steps cleanly `z = 14` (all buildings) -> `z = 13` (large buildings out to `400.0`) -> `z = 12..10`,
/// holding `z = 13` cached out to `450.0` so scrolling back in one notch restores buildings cleanly.
pub fn desired_zoom_3d(cam_dist: f32, prev_z: u8, min_z: u8, max_z: u8) -> u8 {
    let candidate = if cam_dist <= 275.0 {
        14
    } else if cam_dist <= 450.0 {
        13
    } else if cam_dist <= 680.0 {
        12
    } else if cam_dist <= 920.0 {
        11
    } else {
        10
    }
    .clamp(min_z, max_z);

    if prev_z < min_z || prev_z > max_z || candidate == prev_z {
        return candidate;
    }
    const H: f32 = 0.015;
    if candidate < prev_z {
        let thresh = threshold_between_zoom_3d(prev_z);
        if cam_dist < thresh * (1.0 + H) {
            return prev_z;
        }
    } else {
        let thresh = threshold_between_zoom_3d(prev_z + 1);
        if cam_dist > thresh * (1.0 - H) {
            return prev_z;
        }
    }
    candidate
}

fn threshold_between_zoom_3d(upper_z: u8) -> f32 {
    match upper_z {
        14 => 275.0,
        13 => 450.0,
        12 => 680.0,
        11 => 920.0,
        _ => 1250.0,
    }
}

/// Position-invariant continuous estimate of tiles spanned by `[min_w..max_w]` at zoom `z`.
/// Using continuous world dimensions ensures panning across tile boundaries never toggles `target_z`.
#[inline]
pub fn continuous_tile_count_estimate(
    config: &MapConfig,
    min_w: Vec2,
    max_w: Vec2,
    z: u8,
    tile_margin: f32,
) -> f32 {
    let tw = config.tile_world_size_for_zoom(z).max(1e-3);
    let cols = (max_w.x - min_w.x).abs() / tw + tile_margin * 2.0 + 1.0;
    let rows = (max_w.y - min_w.y).abs() / tw + tile_margin * 2.0 + 1.0;
    cols * rows
}

/// Computes all slippy-map `TileCoord`s at zoom `z` overlapping `bounds` plus `tile_margin`,
/// ordered closest-to-`focus_w` first so center screen tiles stream first.
pub fn tiles_in_bounds(
    config: &MapConfig,
    min_w: Vec2,
    max_w: Vec2,
    z: u8,
    focus_w: Vec2,
    tile_margin: f32,
) -> Vec<TileCoord> {
    let pad = config.tile_world_size_for_zoom(z) * tile_margin;
    let (x0_raw, y0_raw) = config.world_to_tile_xy(min_w.x - pad, min_w.y - pad, z);
    let (x1_raw, y1_raw) = config.world_to_tile_xy(max_w.x + pad, max_w.y + pad, z);

    let max_coord = (1i64 << z) - 1;
    let x0 = x0_raw.min(x1_raw).clamp(0, max_coord);
    let x1 = x0_raw.max(x1_raw).clamp(0, max_coord);
    let y0 = y0_raw.min(y1_raw).clamp(0, max_coord);
    let y1 = y0_raw.max(y1_raw).clamp(0, max_coord);

    let mut coords = Vec::new();
    for y in y0..=y1 {
        for x in x0..=x1 {
            coords.push(TileCoord::new(z, x as u32, y as u32));
        }
    }

    coords.sort_by(|a, b| {
        let da = (config.tile_world_xz(*a) - focus_w).length_squared();
        let db = (config.tile_world_xz(*b) - focus_w).length_squared();
        da.total_cmp(&db)
    });
    coords
}

/// Picks `target_z` in `[min_z..=max_z]` starting from `preferred_z` using position-invariant
/// continuous tile estimates so panning sideways at fixed zoom never flickers across seams.
pub fn select_target_zoom_and_tiles(
    config: &MapConfig,
    min_w: Vec2,
    max_w: Vec2,
    focus_w: Vec2,
    preferred_z: u8,
    min_z: u8,
    max_z: u8,
    max_tiles: usize,
) -> (u8, Vec<TileCoord>) {
    let clamped_min = min_z.min(max_z);
    let mut z = preferred_z.clamp(clamped_min, max_z);

    while z > clamped_min
        && continuous_tile_count_estimate(config, min_w, max_w, z, 0.25) > max_tiles as f32
    {
        z -= 1;
    }

    let tiles = tiles_in_bounds(config, min_w, max_w, z, focus_w, 0.25);
    (z, tiles)
}

/// Selects tiles inside the 3D perspective frustum (expanded by off-screen side pre-load
/// margins) that touch the linear fog sphere out to `fog_end`, skipping only tiles whose entire
/// 3D AABB lies past full fog opacity.
pub fn select_3d_frustum_tiles(
    config: &MapConfig,
    frustum: &FrustumPlanes3d,
    preferred_z: u8,
    min_z: u8,
    max_z: u8,
    fog_end: f32,
    prev_visible: &HashSet<TileCoord>,
) -> (u8, Vec<TileCoord>) {
    let clamped_min = min_z.min(max_z);
    let mut target_z = preferred_z.clamp(clamped_min, max_z);
    let cam_xz = Vec2::new(frustum.cam_pos.x, frustum.cam_pos.z);

    let collect_at_zoom = |z: u8| -> Vec<TileCoord> {
        let tw = config.tile_world_size_for_zoom(z);
        let max_reach = fog_end + FOG_KEEP_PAD + tw;
        let min_b = cam_xz - Vec2::splat(max_reach);
        let max_b = cam_xz + Vec2::splat(max_reach);
        tiles_in_bounds(config, min_b, max_b, z, cam_xz, 0.0)
            .into_iter()
            .filter(|coord| {
                tile_in_frustum_and_fog(
                    config.tile_world_xz(*coord),
                    tw,
                    config.ground_y,
                    frustum,
                    fog_end,
                    prev_visible.contains(coord),
                )
            })
            .collect()
    };

    let mut tiles = collect_at_zoom(target_z);
    while target_z > clamped_min && tiles.len() > MAX_3D_STREAM_TILES {
        target_z -= 1;
        tiles = collect_at_zoom(target_z);
    }

    (target_z, tiles)
}

/// Evaluates viewport ground coverage, updates `ActiveTileView`, requests missing tiles, evicts
/// off-screen LRU tiles, and syncs `TileRoot` visibility + fallback Z/Y offsets.
#[allow(clippy::too_many_arguments)]
pub fn camera_tile_streaming_system(
    mode: Res<State<RenderMode>>,
    cam_state: Res<CameraState>,
    config: Res<MapConfig>,
    mut cache: ResMut<TileLruCache>,
    mut load_ev: MessageWriter<LoadTileEvent>,
    mut unload_ev: MessageWriter<UnloadTileEvent>,
    mut active_view: ResMut<ActiveTileView>,
    mut stream_dirty: ResMut<TileStreamDirty>,
    mut tracker: Local<StreamCameraTracker>,
    mut queries: TileStreamQueries,
) {
    let min_z = config.source_min_zoom.max(MIN_STREAM_ZOOM).min(config.zoom);
    let max_z = config.source_max_zoom.min(MAX_STREAM_ZOOM).min(config.zoom);

    enum StreamPlan {
        Mode3D {
            frustum: FrustumPlanes3d,
            preferred_z: u8,
            cam_dist: f32,
            fog_end: f32,
            cam_pos: Vec3,
            cam_dir: Vec3,
        },
        Mode2D {
            focus_w: Vec2,
            min_w: Vec2,
            max_w: Vec2,
            preferred_z: u8,
            cam_pos: Vec3,
            cam_scale: f32,
            cam_dir: Vec3,
        },
    }

    let plan = match *mode.get() {
        RenderMode::Mode3D => {
            let Ok((proj, cam_gtf)) = queries.cam_3d_q.single() else {
                return;
            };
            let cam_pos = cam_gtf.translation();
            let focus = cam_state.target;
            let cam_dist = (cam_pos - focus).length();
            let (_, fog_end) = fog_bounds_for_distance(cam_dist);
            let frustum = FrustumPlanes3d::from_camera(cam_gtf, proj, focus);
            let pref_z = desired_zoom_3d(cam_dist, active_view.target_z, min_z, max_z);
            StreamPlan::Mode3D {
                frustum,
                preferred_z: pref_z,
                cam_dist,
                fog_end,
                cam_pos,
                cam_dir: cam_gtf.forward().as_vec3(),
            }
        }
        RenderMode::Mode2D => {
            let Ok((cam, cam_gtf, cam_tf)) = queries.cam_2d_q.single() else {
                return;
            };
            let cam_pos = cam_tf.translation;
            let scale = cam_tf.scale.x;
            let focus_w = Vec2::new(cam_pos.x, -cam_pos.y);
            let (min_w, max_w) = viewport_world_bounds_2d(cam, cam_gtf, 150.0 * scale);
            let pref_z = desired_zoom_2d(scale, active_view.target_z, min_z, max_z);
            StreamPlan::Mode2D {
                focus_w,
                min_w,
                max_w,
                preferred_z: pref_z,
                cam_pos,
                cam_scale: scale,
                cam_dir: cam_gtf.up().as_vec3(),
            }
        }
    };

    let (cam_pos, cam_scale, cam_dir) = match &plan {
        StreamPlan::Mode3D {
            cam_pos,
            cam_dist,
            cam_dir,
            ..
        } => (*cam_pos, *cam_dist, *cam_dir),
        StreamPlan::Mode2D {
            cam_pos,
            cam_scale,
            cam_dir,
            ..
        } => (*cam_pos, *cam_scale, *cam_dir),
    };

    let scale_tol = (tracker.last_scale.abs() * 0.005).max(0.001);
    let camera_moved = !tracker.initialized
        || tracker.last_pos.distance(cam_pos) > 1.0
        || (tracker.last_scale - cam_scale).abs() > scale_tol
        || tracker.last_dir.distance_squared(cam_dir) > 1e-4;

    if !camera_moved && !stream_dirty.0 {
        return;
    }

    tracker.last_pos = cam_pos;
    tracker.last_scale = cam_scale;
    tracker.last_dir = cam_dir;
    tracker.initialized = true;
    stream_dirty.0 = false;

    let (target_z, desired_tiles) = match plan {
        StreamPlan::Mode3D {
            frustum,
            preferred_z,
            fog_end,
            ..
        } => select_3d_frustum_tiles(
            &config,
            &frustum,
            preferred_z,
            min_z,
            max_z,
            fog_end,
            &active_view.visible_target,
        ),
        StreamPlan::Mode2D {
            focus_w,
            min_w,
            max_w,
            preferred_z,
            ..
        } => select_target_zoom_and_tiles(
            &config,
            min_w,
            max_w,
            focus_w,
            preferred_z,
            min_z,
            max_z,
            MAX_VIEWPORT_TILES,
        ),
    };

    active_view.target_z = target_z;
    active_view.visible_target.clear();
    active_view.visible_set.clear();
    active_view.pinned.clear();

    let mut missing = Vec::new();
    let mut fallback_needed = Vec::new();

    for coord in &desired_tiles {
        active_view.visible_target.insert(*coord);
        active_view.pinned.insert(*coord);

        if cache.is_loaded(coord) {
            active_view.visible_set.insert(*coord);
            cache.touch(coord);
        } else if !cache.is_empty_tile(coord) {
            // Keep closest loaded ancestor visible while target child tile streams.
            let mut found_ancestor = false;
            let mut ancestor_z = coord.z.saturating_sub(1);
            while ancestor_z >= min_z {
                let anc = coord.ancestor_at(ancestor_z);
                if cache.is_loaded(&anc) {
                    active_view.visible_set.insert(anc);
                    active_view.pinned.insert(anc);
                    cache.touch(&anc);
                    found_ancestor = true;
                    break;
                }
                if ancestor_z == min_z {
                    break;
                }
                ancestor_z -= 1;
            }
            if !found_ancestor {
                fallback_needed.push(*coord);
            }
            if !cache.is_in_flight(coord) {
                missing.push(*coord);
            }
        }
    }

    // If zooming out to a coarse tile that has no loaded ancestor, keep loaded child tiles visible
    // briefly until the coarse tile finishes streaming.
    if !fallback_needed.is_empty() {
        let loaded_descendants: Vec<TileCoord> = cache
            .iter_loaded()
            .filter(|lc| {
                fallback_needed
                    .iter()
                    .any(|need| lc.z > need.z && lc.ancestor_at(need.z) == *need)
            })
            .copied()
            .collect();
        for desc in loaded_descendants {
            active_view.visible_set.insert(desc);
            active_view.pinned.insert(desc);
            cache.touch(&desc);
        }
    }

    for coord in missing {
        load_ev.write(LoadTileEvent { coord });
    }

    // Evict unpinned off-screen tiles over LRU capacity via the central unload pipeline.
    let evicted = cache.evict_excess_unpinned(&active_view.pinned);
    for coord in evicted {
        unload_ev.write(UnloadTileEvent { coord });
    }

    // Sync TileRoot visibility and fallback depth offsets so higher-zoom tiles draw over coarse ones.
    let is_2d = *mode.get() == RenderMode::Mode2D;
    for (_, coord, mut tf, mut vis) in &mut queries.tile_roots_q {
        if active_view.visible_set.contains(coord) {
            if *vis != Visibility::Inherited {
                *vis = Visibility::Inherited;
            }
            let depth_steps = (config.zoom as i32 - coord.z as i32).max(0) as f32;
            let offset = config.tile_world_xz(*coord);
            if is_2d {
                tf.translation = Vec3::new(offset.x, -offset.y, -depth_steps * FALLBACK_Z_STEP_2D);
            } else {
                tf.translation = Vec3::new(offset.x, -depth_steps * FALLBACK_Y_STEP_3D, offset.y);
            }
        } else if *vis != Visibility::Hidden {
            *vis = Visibility::Hidden;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> MapConfig {
        MapConfig {
            zoom: 14,
            origin_x: 4824,
            origin_y: 6159,
            ..Default::default()
        }
    }

    #[test]
    fn test_multi_zoom_tile_world_offset_alignment() {
        let cfg = test_config();
        let origin_z14 = TileCoord::new(14, 4824, 6159);
        assert_eq!(cfg.tile_world_xz(origin_z14), Vec2::ZERO);

        let parent_z13 = TileCoord::new(13, 2412, 3079);
        assert_eq!(parent_z13, origin_z14.parent().unwrap());

        let c00 = cfg.tile_world_xz(TileCoord::new(14, 4824, 6158));
        let c10 = cfg.tile_world_xz(TileCoord::new(14, 4825, 6158));
        let c01 = cfg.tile_world_xz(TileCoord::new(14, 4824, 6159));
        let c11 = cfg.tile_world_xz(TileCoord::new(14, 4825, 6159));
        let avg = (c00 + c10 + c01 + c11) * 0.25;
        assert!((cfg.tile_world_xz(parent_z13) - avg).length() < 1e-3);

        let p_offset = cfg.tile_world_xz(parent_z13);
        let (rx, ry) = cfg.world_to_tile_xy(p_offset.x, p_offset.y, 13);
        assert_eq!((rx, ry), (2412, 3079));
    }

    #[test]
    fn test_select_target_zoom_caps_tile_count() {
        let cfg = test_config();
        let min_w = Vec2::new(-1400.0, -900.0);
        let max_w = Vec2::new(1400.0, 900.0);
        let (z, tiles) =
            select_target_zoom_and_tiles(&cfg, min_w, max_w, Vec2::ZERO, 14, 10, 14, 48);
        assert!(z <= 12, "expected coarser zoom <= 12, got z={z}");
        assert!(tiles.len() <= 48, "expected <= 48 tiles, got {}", tiles.len());
        assert!(!tiles.is_empty());
    }

    #[test]
    fn test_panning_across_tile_seams_at_constant_zoom_keeps_stable_target_z() {
        let cfg = test_config();
        // Fixed viewport dimensions matching 1920x1080 at street 2D scale (~0.28).
        let half_ext = Vec2::new(268.8, 151.2);
        let preferred_z = desired_zoom_2d(0.28, 14, 10, 14);
        assert_eq!(preferred_z, 14);

        let mut prev_z = None;
        for step in 0..=20 {
            let shift = (step as f32 / 20.0) * cfg.tile_size;
            let focus = Vec2::new(shift, shift * 0.7);
            let (z, tiles) = select_target_zoom_and_tiles(
                &cfg,
                focus - half_ext,
                focus + half_ext,
                focus,
                preferred_z,
                10,
                14,
                MAX_VIEWPORT_TILES,
            );
            assert_eq!(z, 14);
            assert!(!tiles.is_empty());
            if let Some(p) = prev_z {
                assert_eq!(z, p, "target_z must never oscillate across tile seams on step {step}");
            }
            prev_z = Some(z);
        }
    }

    #[test]
    fn test_low_pitch_horizon_view_loads_up_to_fog_without_truncation() {
        let cfg = test_config();
        let cam_pos = Vec3::new(140.0, 35.0, 140.0);
        let fwd = Vec3::new(-1.0, -0.15, -1.0).normalize();
        let right = fwd.cross(Vec3::Y).normalize();
        let up = right.cross(fwd).normalize();
        let frustum = FrustumPlanes3d::from_basis(
            cam_pos,
            Vec2::ZERO,
            fwd,
            right,
            up,
            0.74,
            0.42,
        );
        let fog_end = 640.0;
        let (target_z, tiles) = select_3d_frustum_tiles(
            &cfg,
            &frustum,
            14,
            10,
            14,
            fog_end,
            &HashSet::new(),
        );

        assert_eq!(target_z, 14, "tilted horizon view must keep z=14 buildings");
        assert!(!tiles.is_empty());
        assert!(tiles.len() <= MAX_3D_STREAM_TILES);
        // Tiles strictly past fog_end + FOG_ENTER_PAD or well behind camera must be skipped.
        for coord in &tiles {
            let xz = cfg.tile_world_xz(*coord);
            let min_d = tile_aabb_min_distance_3d(
                cam_pos,
                xz,
                cfg.tile_world_size_for_zoom(target_z) * 0.5,
                cfg.ground_y,
                cfg.ground_y + MAX_TILE_BUILDING_HEIGHT,
            );
            assert!(
                min_d <= fog_end + FOG_ENTER_PAD + 1e-3,
                "tile {coord} completely inside fog ({min_d} > {}) should not load",
                fog_end + FOG_ENTER_PAD
            );
        }
        let far_behind = TileCoord::new(14, 4830, 6165);
        assert!(!tiles.contains(&far_behind));
    }

    #[test]
    fn test_fog_aabb_exclusion_skips_fully_fogged_tiles_and_keeps_partial_tiles() {
        let cfg = test_config();
        let fog_end = 640.0;
        let cam_pos = Vec3::new(0.0, 25.0, 200.0);
        let frustum = FrustumPlanes3d::from_basis(
            cam_pos,
            Vec2::ZERO,
            Vec3::NEG_Z,
            Vec3::X,
            Vec3::Y,
            0.74,
            0.42,
        );

        let tw = cfg.tile_world_size_for_zoom(14);
        // Center at z = -470 means nearest edge is at -470 + 40.96 = -429.04, distance from cam z=200 is ~629 (< 640) -> partially visible!
        assert!(tile_in_frustum_and_fog(
            Vec2::new(0.0, -470.0),
            tw,
            0.0,
            &frustum,
            fog_end,
            false
        ));
        // Center at z = -500 means nearest edge is at -500 + 40.96 = -459.04, distance from cam z=200 is ~659 (> 648) -> wholly in fog!
        assert!(!tile_in_frustum_and_fog(
            Vec2::new(0.0, -500.0),
            tw,
            0.0,
            &frustum,
            fog_end,
            false
        ));
    }

    #[test]
    fn test_frustum_side_and_fog_hysteresis_stable_on_yaw_rotation() {
        let cfg = test_config();
        let make_frustum = |yaw_rad: f32| {
            let horiz = Vec3::new(yaw_rad.sin(), 0.0, -yaw_rad.cos()).normalize();
            let cam_pos = Vec3::new(0.0, 40.0, 0.0) - horiz * 200.0;
            let fwd = (horiz + Vec3::new(0.0, -0.18, 0.0)).normalize();
            let right = fwd.cross(Vec3::Y).normalize();
            let up = right.cross(fwd).normalize();
            FrustumPlanes3d::from_basis(cam_pos, Vec2::ZERO, fwd, right, up, 0.74, 0.42)
        };

        let fog_end = 640.0;
        let (_, initial) = select_3d_frustum_tiles(
            &cfg,
            &make_frustum(0.0),
            14,
            10,
            14,
            fog_end,
            &HashSet::new(),
        );
        let initial_set: HashSet<TileCoord> = initial.iter().copied().collect();
        let back_tile = *initial.last().expect("at least one tile");

        // Rotating 3 degrees around target keeps active horizon/side tiles stable without popping.
        let (_, rotated) = select_3d_frustum_tiles(
            &cfg,
            &make_frustum(0.052),
            14,
            10,
            14,
            fog_end,
            &initial_set,
        );
        assert!(
            rotated.contains(&back_tile),
            "horizon tile {back_tile} should stay retained across small yaw rotation"
        );
    }

    #[test]
    fn test_zoom_progression_keeps_intermediate_z13_band() {
        assert_eq!(desired_zoom_3d(200.0, 14, 10, 14), 14);
        assert_eq!(desired_zoom_3d(330.0, 14, 10, 14), 13);
        assert_eq!(desired_zoom_3d(420.0, 13, 10, 14), 13);
        assert_eq!(desired_zoom_3d(520.0, 13, 10, 14), 12);

        assert_eq!(desired_zoom_2d(0.20, 14, 10, 14), 14);
        assert_eq!(desired_zoom_2d(0.38, 14, 10, 14), 13);
        assert_eq!(desired_zoom_2d(0.55, 13, 10, 14), 13);
        assert_eq!(desired_zoom_2d(0.80, 13, 10, 14), 12);
    }
}
