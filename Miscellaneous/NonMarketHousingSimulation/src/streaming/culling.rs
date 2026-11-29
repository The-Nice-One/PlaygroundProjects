//! Distance-based visibility culling for merged map and building layers.

use bevy::prelude::*;

use crate::components::{MapCamera2d, MapCamera3d, MapLayer};
use crate::plugin::LodOptimizationEnabled;
use crate::streaming::CameraState;

/// Horizontal distance from focus center at which unified building meshes are hidden.
pub const BUILDING_LAYER_CULL_RADIUS: f32 = 380.0;
/// Horizontal distance from focus center at which major map layers (roads, rail) are hidden.
pub const MAP_LAYER_CULL_RADIUS: f32 = 450.0;
/// Horizontal distance from focus center at which minor decorative layers are hidden.
pub const MINOR_LAYER_CULL_RADIUS: f32 = 260.0;

const CULL_MOVE_THRESHOLD_SQ: f32 = 4.0 * 4.0;

/// Toggles visibility of merged tile meshes (`MapLayer`) based on horizontal distance
/// from the camera focus target (`CameraState.target` in 3D, camera XY in 2D).
pub fn cull_map_layers_system(
    camera_q: Query<
        (&GlobalTransform, Option<&MapCamera2d>),
        Or<(With<MapCamera3d>, With<MapCamera2d>)>,
    >,
    mut layer_q: Query<(&GlobalTransform, &MapLayer, &mut Visibility)>,
    mut state: ResMut<CameraState>,
    lod: Res<LodOptimizationEnabled>,
    new_layers: Query<(), Added<MapLayer>>,
) {
    let Ok((cam_tf, is_2d)) = camera_q.single() else {
        return;
    };

    let is_2d_mode = is_2d.is_some();
    let focus_pos = if is_2d_mode {
        let cam = cam_tf.translation();
        Vec3::new(cam.x, cam.y, 0.0)
    } else {
        Vec3::new(state.target.x, 0.0, state.target.z)
    };

    let force_refresh = lod.is_changed() || !new_layers.is_empty();

    if !lod.0 {
        for (_, _, mut vis) in &mut layer_q {
            if *vis != Visibility::Inherited {
                *vis = Visibility::Inherited;
            }
        }
        state.last_cull_pos = focus_pos;
        return;
    }

    let moved_sq = focus_pos.distance_squared(state.last_cull_pos);
    if !force_refresh && moved_sq < CULL_MOVE_THRESHOLD_SQ {
        return;
    }
    state.last_cull_pos = focus_pos;

    let major_radius_sq = MAP_LAYER_CULL_RADIUS * MAP_LAYER_CULL_RADIUS;
    let minor_radius_sq = MINOR_LAYER_CULL_RADIUS * MINOR_LAYER_CULL_RADIUS;
    let building_radius_sq = BUILDING_LAYER_CULL_RADIUS * BUILDING_LAYER_CULL_RADIUS;

    for (gtf, layer, mut vis) in &mut layer_q {
        if layer.0 == "water" {
            if *vis != Visibility::Inherited {
                *vis = Visibility::Inherited;
            }
            continue;
        }

        let limit_sq = match layer.0.as_str() {
            "park" | "landuse" | "landcover" | "transportation_minor" => minor_radius_sq,
            "building" => building_radius_sq,
            _ => major_radius_sq,
        };

        let p = gtf.translation();
        let layer_pos = if is_2d_mode {
            Vec3::new(p.x, p.y, 0.0)
        } else {
            Vec3::new(p.x, 0.0, p.z)
        };

        let dist_sq = focus_pos.distance_squared(layer_pos);
        if dist_sq > limit_sq {
            if *vis != Visibility::Hidden {
                *vis = Visibility::Hidden;
            }
        } else if *vis != Visibility::Inherited {
            *vis = Visibility::Inherited;
        }
    }
}
