//! Tile coordinate request generation based on camera movement and mode switches.

use bevy::prelude::*;

use crate::cache::TileLruCache;
use crate::components::{MapCamera2d, MapCamera3d, TileCoord};
use crate::events::LoadTileEvent;
use crate::plugin::MapConfig;

pub const LOAD_RADIUS: i64 = 1;

/// Flag set on mode switches so `camera_tile_streaming_system` re-requests tiles
/// even when the camera transform has not moved.
#[derive(Resource, Default)]
pub struct TileStreamDirty(pub bool);

/// Fires `LoadTileEvent` for the initial grid around the configured origin.
pub fn request_initial_tiles(config: Res<MapConfig>, mut events: MessageWriter<LoadTileEvent>) {
    let origin = config.origin_tile();
    let max_coord = (1i64 << origin.z) - 1;
    for dy in -LOAD_RADIUS..=LOAD_RADIUS {
        for dx in -LOAD_RADIUS..=LOAD_RADIUS {
            let tx = origin.x as i64 + dx;
            let ty = origin.y as i64 + dy;
            if tx < 0 || ty < 0 || tx > max_coord || ty > max_coord {
                continue;
            }
            events.write(LoadTileEvent {
                coord: TileCoord::new(origin.z, tx as u32, ty as u32),
            });
        }
    }
}

/// Fires `LoadTileEvent` for any missing tile within `LOAD_RADIUS` of the camera.
/// Skips work when the camera transform has not changed and no mode switch occurred.
pub fn camera_tile_streaming_system(
    camera_q: Query<
        (&GlobalTransform, Option<&MapCamera2d>),
        Or<(With<MapCamera3d>, With<MapCamera2d>)>,
    >,
    camera_changed_q: Query<
        (),
        (
            Changed<GlobalTransform>,
            Or<(With<MapCamera3d>, With<MapCamera2d>)>,
        ),
    >,
    config: Res<MapConfig>,
    cache: Res<TileLruCache>,
    mut dirty: ResMut<TileStreamDirty>,
    mut last_stream: Local<Option<(u8, i64, i64, u64)>>,
    mut events: MessageWriter<LoadTileEvent>,
) {
    if !dirty.0 && camera_changed_q.is_empty() {
        return;
    }

    let Ok((cam_tf, is_2d)) = camera_q.single() else {
        return;
    };
    let cam = cam_tf.translation();

    let tile_size = config.tile_world_size();
    if tile_size < 1e-6 {
        return;
    }

    let origin = config.origin_tile();
    let map_x = cam.x;
    let map_z = if is_2d.is_some() { -cam.y } else { cam.z };

    let cx = origin.x as i64 + (map_x / tile_size).floor() as i64;
    let cy = origin.y as i64 + (map_z / tile_size).floor() as i64;
    let epoch = cache.generation();

    let current_key = (origin.z, cx, cy, epoch);
    if !dirty.0 && *last_stream == Some(current_key) {
        return;
    }
    dirty.0 = false;
    *last_stream = Some(current_key);

    let max_coord = (1i64 << origin.z) - 1;
    let mut requested = 0;

    for dy in -LOAD_RADIUS..=LOAD_RADIUS {
        for dx in -LOAD_RADIUS..=LOAD_RADIUS {
            let tx = cx + dx;
            let ty = cy + dy;
            if tx < 0 || ty < 0 || tx > max_coord || ty > max_coord {
                continue;
            }
            let coord = TileCoord::new(origin.z, tx as u32, ty as u32);
            if !cache.is_loaded(&coord)
                && !cache.is_in_flight(&coord)
                && !cache.is_empty_tile(&coord)
            {
                events.write(LoadTileEvent { coord });
                requested += 1;
            }
        }
    }

    if requested > 0 {
        info!(
            "camera_tile_streaming_system: requested {} tiles. cam_x={}, cam_z={}, is_2d={}",
            requested,
            map_x,
            map_z,
            is_2d.is_some()
        );
    }
}
