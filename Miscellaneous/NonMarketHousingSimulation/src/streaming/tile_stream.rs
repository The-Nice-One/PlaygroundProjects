use std::collections::HashSet;

use bevy::prelude::*;

use crate::cache::TileLruCache;
use crate::components::{MapCamera2d, MapCamera3d, TileCoord, TileRoot};
use crate::events::{LoadTileEvent, UnloadTileEvent};
use crate::plugin::{MapConfig, RenderMode};
use crate::streaming::camera::CameraState;

/// Minimum zoom level requested by viewport tile streaming.
pub const MIN_STREAM_ZOOM: u8 = 10;
/// Maximum zoom level requested by viewport tile streaming.
pub const MAX_STREAM_ZOOM: u8 = 14;
/// Maximum active tiles targeted per viewport before stepping to a coarser zoom.
pub const MAX_VIEWPORT_TILES: usize = 30;
/// Minimum/maximum ground-plane streaming radius around focus in 3D view.
pub const MIN_STREAM_HORIZON_DIST: f32 = 480.0;
pub const MAX_STREAM_HORIZON_DIST: f32 = 1350.0;
/// Vertical / depth bias applied per zoom step behind `config.zoom` so child tiles draw over parents.
pub const FALLBACK_Z_STEP_2D: f32 = 10.0;
pub const FALLBACK_Y_STEP_3D: f32 = 0.25;

/// Tracks the currently targeted zoom level, viewport tile coverage, fallback tiles, and cache pins.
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

#[derive(bevy::ecs::system::SystemParam)]
pub struct TileStreamQueries<'w, 's> {
    pub cam_3d_q: Query<
        'w,
        's,
        (&'static Camera, &'static GlobalTransform),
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

/// Computes `(min_wx, min_wz), (max_wx, max_wz)` in world map ground coordinates for the 3D camera,
/// intersecting camera rays with `y = ground_y` and clamping far horizon rays cleanly.
pub fn viewport_world_bounds_3d(
    camera: &Camera,
    cam_tf: &GlobalTransform,
    ground_y: f32,
    focus: Vec3,
    max_horizon: f32,
) -> (Vec2, Vec2) {
    let focus_xz = Vec2::new(focus.x, focus.z);
    let fallback_r = max_horizon.min(300.0);
    let fallback = (
        focus_xz - Vec2::splat(fallback_r),
        focus_xz + Vec2::splat(fallback_r),
    );

    let Some(rect) = camera.logical_viewport_rect() else {
        return fallback;
    };

    let mut min_w = focus_xz;
    let mut max_w = focus_xz;
    let samples = [0.0f32, 0.25, 0.5, 0.75, 1.0];

    for &vy in &samples {
        for &vx in &[0.0f32, 0.5, 1.0] {
            let screen = Vec2::new(
                rect.min.x + rect.width() * vx,
                rect.min.y + rect.height() * vy,
            );
            let Ok(ray) = camera.viewport_to_world(cam_tf, screen) else {
                continue;
            };
            let dir = *ray.direction;
            let hit_xz = if dir.y < -1e-3 {
                let t = (ground_y - ray.origin.y) / dir.y;
                if t > 0.0 {
                    let hit = ray.origin + dir * t;
                    let rel = Vec2::new(hit.x, hit.z) - focus_xz;
                    let dist = rel.length();
                    if dist > max_horizon {
                        focus_xz + (rel / dist) * max_horizon
                    } else {
                        Vec2::new(hit.x, hit.z)
                    }
                } else {
                    let horiz = Vec2::new(dir.x, dir.z).normalize_or_zero();
                    focus_xz + horiz * max_horizon
                }
            } else {
                let horiz = Vec2::new(dir.x, dir.z).normalize_or_zero();
                focus_xz + horiz * max_horizon
            };
            min_w = min_w.min(hit_xz);
            max_w = max_w.max(hit_xz);
        }
    }

    (min_w, max_w)
}

/// Desired cartographic zoom for 2D orthographic view scale with hysteresis around `prev_z`.
pub fn desired_zoom_2d(scale: f32, prev_z: u8, min_z: u8, max_z: u8) -> u8 {
    let candidate = if scale <= 0.34 {
        14
    } else if scale <= 0.68 {
        13
    } else if scale <= 1.36 {
        12
    } else if scale <= 2.72 {
        11
    } else {
        10
    }
    .clamp(min_z, max_z);

    if prev_z < min_z || prev_z > max_z || candidate == prev_z {
        return candidate;
    }
    const H: f32 = 0.10;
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
        14 => 0.34,
        13 => 0.68,
        12 => 1.36,
        11 => 2.72,
        _ => 5.44,
    }
}

/// Desired cartographic zoom for 3D camera distance with hysteresis around `prev_z`.
pub fn desired_zoom_3d(cam_dist: f32, prev_z: u8, min_z: u8, max_z: u8) -> u8 {
    let candidate = if cam_dist <= 270.0 {
        14
    } else if cam_dist <= 440.0 {
        13
    } else if cam_dist <= 680.0 {
        12
    } else if cam_dist <= 940.0 {
        11
    } else {
        10
    }
    .clamp(min_z, max_z);

    if prev_z < min_z || prev_z > max_z || candidate == prev_z {
        return candidate;
    }
    const H: f32 = 0.08;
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
        14 => 270.0,
        13 => 440.0,
        12 => 680.0,
        11 => 940.0,
        _ => 1300.0,
    }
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

/// Picks a target zoom `z` in `[min_z..=max_z]` starting from `preferred_z` and stepping coarser
/// until viewport coverage fits within `max_tiles`.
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

    loop {
        let tiles = tiles_in_bounds(config, min_w, max_w, z, focus_w, 0.25);
        if tiles.len() <= max_tiles || z <= clamped_min {
            return (z, tiles);
        }
        z -= 1;
    }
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

    let (focus_w, min_w, max_w, preferred_z, cam_pos, cam_scale, cam_dir) = match *mode.get() {
        RenderMode::Mode3D => {
            let Ok((cam, cam_gtf)) = queries.cam_3d_q.single() else {
                return;
            };
            let cam_pos = cam_gtf.translation();
            let focus = cam_state.target;
            let focus_w = Vec2::new(focus.x, focus.z);
            let cam_dist = (cam_pos - focus).length();
            let horizon =
                (cam_dist * 1.4).clamp(MIN_STREAM_HORIZON_DIST, MAX_STREAM_HORIZON_DIST);
            let (min_w, max_w) =
                viewport_world_bounds_3d(cam, cam_gtf, config.ground_y, focus, horizon);
            let pref_z = desired_zoom_3d(cam_dist, active_view.target_z, min_z, max_z);
            (
                focus_w,
                min_w,
                max_w,
                pref_z,
                cam_pos,
                cam_dist,
                cam_gtf.forward().as_vec3(),
            )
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
            (
                focus_w,
                min_w,
                max_w,
                pref_z,
                cam_pos,
                scale,
                cam_gtf.up().as_vec3(),
            )
        }
    };

    let camera_moved = !tracker.initialized
        || tracker.last_pos.distance(cam_pos) > 1.0
        || (tracker.last_scale - cam_scale).abs() > 0.01
        || tracker.last_dir.distance_squared(cam_dir) > 1e-4;

    if !camera_moved && !stream_dirty.0 {
        return;
    }

    tracker.last_pos = cam_pos;
    tracker.last_scale = cam_scale;
    tracker.last_dir = cam_dir;
    tracker.initialized = true;
    stream_dirty.0 = false;

    let (target_z, desired_tiles) = select_target_zoom_and_tiles(
        &config,
        min_w,
        max_w,
        focus_w,
        preferred_z,
        min_z,
        max_z,
        MAX_VIEWPORT_TILES,
    );

    active_view.target_z = target_z;
    active_view.visible_target.clear();
    active_view.visible_set.clear();
    active_view.pinned.clear();

    let mut missing = Vec::new();

    for coord in &desired_tiles {
        active_view.visible_target.insert(*coord);
        active_view.pinned.insert(*coord);

        if cache.is_loaded(coord) {
            active_view.visible_set.insert(*coord);
            cache.touch(coord);
        } else if !cache.is_empty_tile(coord) {
            // Keep closest loaded ancestor visible while target child tile streams.
            let mut ancestor_z = coord.z.saturating_sub(1);
            while ancestor_z >= min_z {
                let anc = coord.ancestor_at(ancestor_z);
                if cache.is_loaded(&anc) {
                    active_view.visible_set.insert(anc);
                    active_view.pinned.insert(anc);
                    cache.touch(&anc);
                    break;
                }
                if ancestor_z == min_z {
                    break;
                }
                ancestor_z -= 1;
            }

            if !cache.is_in_flight(coord) {
                missing.push(*coord);
            }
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

    // Sync TileRoot visibility and fallback depth offsets so active zoom tiles paint over parents.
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
        // z=14 origin tile at (4824, 6159) sits at world (0, 0).
        let origin_z14 = TileCoord::new(14, 4824, 6159);
        assert_eq!(cfg.tile_world_xz(origin_z14), Vec2::ZERO);

        // Parent tile (2412, 3079) at z=13 covers children x=[4824, 4825], y=[6158, 6159].
        let parent_z13 = TileCoord::new(13, 2412, 3079);
        assert_eq!(parent_z13, origin_z14.parent().unwrap());

        let c00 = cfg.tile_world_xz(TileCoord::new(14, 4824, 6158));
        let c10 = cfg.tile_world_xz(TileCoord::new(14, 4825, 6158));
        let c01 = cfg.tile_world_xz(TileCoord::new(14, 4824, 6159));
        let c11 = cfg.tile_world_xz(TileCoord::new(14, 4825, 6159));
        let avg = (c00 + c10 + c01 + c11) * 0.25;
        assert!((cfg.tile_world_xz(parent_z13) - avg).length() < 1e-3);

        // Round-trip world_to_tile_xy at center of z=13 parent.
        let p_offset = cfg.tile_world_xz(parent_z13);
        let (rx, ry) = cfg.world_to_tile_xy(p_offset.x, p_offset.y, 13);
        assert_eq!((rx, ry), (2412, 3079));
    }

    #[test]
    fn test_select_target_zoom_caps_tile_count() {
        let cfg = test_config();
        // Large 1500x1000 world bounds cannot fit within 30 tiles at z=14 (100u/tile -> >150 tiles),
        // so it must step down cleanly to z=12 (400u/tile) or z=11.
        let min_w = Vec2::new(-750.0, -500.0);
        let max_w = Vec2::new(750.0, 500.0);
        let (z, tiles) =
            select_target_zoom_and_tiles(&cfg, min_w, max_w, Vec2::ZERO, 14, 10, 14, 30);
        assert!(z <= 12, "expected coarser zoom <= 12, got z={z}");
        assert!(tiles.len() <= 30, "expected <= 30 tiles, got {}", tiles.len());
        assert!(!tiles.is_empty());
    }
}
