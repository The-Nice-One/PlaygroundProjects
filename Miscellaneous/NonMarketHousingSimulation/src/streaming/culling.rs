use bevy::pbr::{DistanceFog, FogFalloff};
use bevy::prelude::*;

use crate::components::{MapCamera2d, MapCamera3d, MapLayer, TileCoord, TileRoot};
use crate::plugin::RenderMode;
use crate::streaming::camera::CameraState;
use crate::streaming::tile_stream::ActiveTileView;

// Google Maps–style LOD thresholds (3D Euclidean camera distance and 2D orthographic scale)
pub const SHOW_MINOR_DIST_3D: f32 = 270.0;
pub const HIDE_MINOR_DIST_3D: f32 = 310.0;
pub const SHOW_LOCAL_DIST_3D: f32 = 335.0;
pub const HIDE_LOCAL_DIST_3D: f32 = 385.0;
pub const SHOW_ARTERIAL_DIST_3D: f32 = 445.0;
pub const HIDE_ARTERIAL_DIST_3D: f32 = 515.0;

pub const SHOW_MINOR_SCALE_2D: f32 = 0.255;
pub const HIDE_MINOR_SCALE_2D: f32 = 0.305;
pub const SHOW_LOCAL_SCALE_2D: f32 = 0.44;
pub const HIDE_LOCAL_SCALE_2D: f32 = 0.52;
pub const SHOW_ARTERIAL_SCALE_2D: f32 = 0.84;
pub const HIDE_ARTERIAL_SCALE_2D: f32 = 0.96;

/// Tracks whether building hover/click picking is active at the current zoom level.
#[derive(Resource, Debug, Clone, Copy)]
pub struct BuildingsPickable(pub bool);

impl Default for BuildingsPickable {
    fn default() -> Self {
        Self(true)
    }
}

/// Hierarchical Google Maps–style cartographic visibility tier for map layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerTier {
    AlwaysVisible,
    Arterial,
    LocalAndBuildings,
    Minor,
}

#[inline]
pub fn layer_tier(layer: &str) -> LayerTier {
    match layer {
        "ground" | "water" | "ocean" | "water_name" | "transportation_highway"
        | "transportation_rail" => LayerTier::AlwaysVisible,
        "transportation_arterial" | "transportation" => LayerTier::Arterial,
        "building" | "transportation_local" | "aeroway" | "aeroway_runway" => {
            LayerTier::LocalAndBuildings
        }
        _ => LayerTier::Minor,
    }
}

#[inline]
fn pass_hysteresis(metric: f32, show_max: f32, hide_above: f32, currently_visible: bool) -> bool {
    if currently_visible {
        metric <= hide_above
    } else {
        metric <= show_max
    }
}

/// Evaluates whether a layer in a visible tile should be shown in 2D orthographic view.
pub fn evaluate_layer_visibility_2d(
    layer: &str,
    coord_z: u8,
    target_z: u8,
    cam_scale: f32,
    currently_visible: bool,
) -> bool {
    if layer == "building" && (coord_z < 13 || coord_z < target_z) {
        return false;
    }
    match layer_tier(layer) {
        LayerTier::AlwaysVisible => true,
        LayerTier::Arterial => pass_hysteresis(
            cam_scale,
            SHOW_ARTERIAL_SCALE_2D,
            HIDE_ARTERIAL_SCALE_2D,
            currently_visible,
        ),
        LayerTier::LocalAndBuildings => pass_hysteresis(
            cam_scale,
            SHOW_LOCAL_SCALE_2D,
            HIDE_LOCAL_SCALE_2D,
            currently_visible,
        ),
        LayerTier::Minor => pass_hysteresis(
            cam_scale,
            SHOW_MINOR_SCALE_2D,
            HIDE_MINOR_SCALE_2D,
            currently_visible,
        ),
    }
}

/// Evaluates whether a layer in a visible tile should be shown in 3D perspective view.
pub fn evaluate_layer_visibility_3d(
    layer: &str,
    coord_z: u8,
    target_z: u8,
    tile_cam_dist: f32,
    currently_visible: bool,
) -> bool {
    if layer == "building" && (coord_z < 13 || coord_z < target_z) {
        return false;
    }
    match layer_tier(layer) {
        LayerTier::AlwaysVisible => true,
        LayerTier::Arterial => pass_hysteresis(
            tile_cam_dist,
            SHOW_ARTERIAL_DIST_3D,
            HIDE_ARTERIAL_DIST_3D,
            currently_visible,
        ),
        LayerTier::LocalAndBuildings => pass_hysteresis(
            tile_cam_dist,
            SHOW_LOCAL_DIST_3D,
            HIDE_LOCAL_DIST_3D,
            currently_visible,
        ),
        LayerTier::Minor => pass_hysteresis(
            tile_cam_dist,
            SHOW_MINOR_DIST_3D,
            HIDE_MINOR_DIST_3D,
            currently_visible,
        ),
    }
}

/// Computes proportional 3D linear `DistanceFog` start/end bounds for the given camera distance.
#[inline]
pub fn fog_bounds_for_distance(cam_dist: f32) -> (f32, f32) {
    let start = (cam_dist * 0.90).max(340.0);
    let end = (cam_dist * 1.65).max(640.0);
    (start, end)
}

/// Toggles visibility of per-tile `MapLayer` meshes using progressive Google Maps LOD tiers
/// and updates proportional 3D `DistanceFog` and `BuildingsPickable`.
#[allow(clippy::too_many_arguments)]
pub fn cull_map_layers_system(
    mode: Res<State<RenderMode>>,
    mut cam_state: ResMut<CameraState>,
    active_view: Res<ActiveTileView>,
    mut pickable: ResMut<BuildingsPickable>,
    mut cam_3d_q: Query<
        (&GlobalTransform, Option<&mut DistanceFog>),
        (With<MapCamera3d>, Without<MapLayer>),
    >,
    cam_2d_q: Query<
        (&GlobalTransform, &Transform),
        (With<MapCamera2d>, Without<MapCamera3d>, Without<MapLayer>),
    >,
    parent_q: Query<&TileCoord, With<TileRoot>>,
    mut layer_q: Query<
        (&ChildOf, &GlobalTransform, &MapLayer, &mut Visibility),
        Without<TileRoot>,
    >,
    new_layers: Query<(), Added<MapLayer>>,
) {
    let force = mode.is_changed() || active_view.is_changed() || !new_layers.is_empty();

    match *mode.get() {
        RenderMode::Mode3D => {
            let Ok((cam_gtf, fog_opt)) = cam_3d_q.single_mut() else {
                return;
            };
            let cam_pos = cam_gtf.translation();
            let cam_dist = cam_pos.distance(cam_state.target);
            if !force
                && cam_pos.distance_squared(cam_state.last_cull_pos) <= 1.0
                && (cam_dist - cam_state.last_cull_scale).abs() <= 0.5
            {
                return;
            }
            cam_state.last_cull_pos = cam_pos;
            cam_state.last_cull_scale = cam_dist;

            if let Some(mut fog) = fog_opt {
                let (start, end) = fog_bounds_for_distance(cam_dist);
                fog.falloff = FogFalloff::Linear { start, end };
            }

            let mut any_buildings_visible = false;
            for (child_of, layer_gtf, layer, mut vis) in &mut layer_q {
                let Ok(&coord) = parent_q.get(child_of.parent()) else {
                    continue;
                };
                if !active_view.visible_set.contains(&coord) {
                    continue;
                }
                let dist = layer_gtf.translation().distance(cam_pos);
                let cur = *vis != Visibility::Hidden;
                let show = evaluate_layer_visibility_3d(
                    &layer.0,
                    coord.z,
                    active_view.target_z,
                    dist,
                    cur,
                );
                if layer.0 == "building" && show {
                    any_buildings_visible = true;
                }
                let desired = if show {
                    Visibility::Inherited
                } else {
                    Visibility::Hidden
                };
                if *vis != desired {
                    *vis = desired;
                }
            }

            let pick_now = active_view.target_z >= 13
                && (any_buildings_visible
                    || evaluate_layer_visibility_3d(
                        "building",
                        active_view.target_z,
                        active_view.target_z,
                        cam_dist,
                        pickable.0,
                    ));
            if pickable.0 != pick_now {
                pickable.0 = pick_now;
            }
        }
        RenderMode::Mode2D => {
            let Ok((cam_gtf, cam_tf)) = cam_2d_q.single() else {
                return;
            };
            let cam_pos = cam_gtf.translation();
            let cam_scale = cam_tf.scale.x;
            if !force
                && cam_pos.distance_squared(cam_state.last_cull_pos) <= 1.0
                && (cam_scale - cam_state.last_cull_scale).abs() <= 0.002
            {
                return;
            }
            cam_state.last_cull_pos = cam_pos;
            cam_state.last_cull_scale = cam_scale;

            let mut any_buildings_visible = false;
            for (child_of, _, layer, mut vis) in &mut layer_q {
                let Ok(&coord) = parent_q.get(child_of.parent()) else {
                    continue;
                };
                if !active_view.visible_set.contains(&coord) {
                    continue;
                }
                let cur = *vis != Visibility::Hidden;
                let show = evaluate_layer_visibility_2d(
                    &layer.0,
                    coord.z,
                    active_view.target_z,
                    cam_scale,
                    cur,
                );
                if layer.0 == "building" && show {
                    any_buildings_visible = true;
                }
                let desired = if show {
                    Visibility::Inherited
                } else {
                    Visibility::Hidden
                };
                if *vis != desired {
                    *vis = desired;
                }
            }

            let pick_now = active_view.target_z >= 13
                && (any_buildings_visible
                    || evaluate_layer_visibility_2d(
                        "building",
                        active_view.target_z,
                        active_view.target_z,
                        cam_scale,
                        pickable.0,
                    ));
            if pickable.0 != pick_now {
                pickable.0 = pick_now;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lod_progression_3d_distance_tiers() {
        // Close zoom (dist = 200): every layer visible.
        for layer in [
            "transportation_minor",
            "park",
            "building",
            "transportation_local",
            "transportation_arterial",
            "transportation_highway",
            "water",
            "ground",
        ] {
            assert!(
                evaluate_layer_visibility_3d(layer, 14, 14, 200.0, false),
                "expected {layer} visible at dist 200"
            );
        }

        // Mid zoom (dist = 330): minor & park drop out, buildings/local/arterial/highway/water stay.
        assert!(!evaluate_layer_visibility_3d("transportation_minor", 14, 14, 330.0, true));
        assert!(!evaluate_layer_visibility_3d("park", 14, 14, 330.0, true));
        assert!(evaluate_layer_visibility_3d("building", 14, 14, 330.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_local", 14, 14, 330.0, true));

        // Overview zoom (dist = 420): buildings & local drop out, arterial & highway stay.
        assert!(!evaluate_layer_visibility_3d("building", 14, 14, 420.0, true));
        assert!(!evaluate_layer_visibility_3d("transportation_local", 14, 14, 420.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_arterial", 14, 14, 420.0, true));

        // Far zoom (dist = 600): arterials drop out; highway, water, and ground stay visible.
        assert!(!evaluate_layer_visibility_3d("transportation_arterial", 14, 14, 600.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_highway", 14, 14, 600.0, true));
        assert!(evaluate_layer_visibility_3d("water", 14, 14, 600.0, true));
        assert!(evaluate_layer_visibility_3d("ground", 14, 14, 600.0, true));
    }

    #[test]
    fn test_lod_progression_2d_scale_tiers_and_fallback_buildings() {
        // Close scale (0.20): everything visible on target z=14 tile.
        assert!(evaluate_layer_visibility_2d("transportation_minor", 14, 14, 0.20, false));
        assert!(evaluate_layer_visibility_2d("building", 14, 14, 0.20, false));

        // Buildings never show on coarse parent fallback (coord_z=13 while target_z=14).
        assert!(!evaluate_layer_visibility_2d("building", 13, 14, 0.20, true));

        // Zoomed out to 0.65: minor, local, buildings hidden; arterial + highway + water + ground kept.
        assert!(!evaluate_layer_visibility_2d("transportation_minor", 14, 14, 0.65, true));
        assert!(!evaluate_layer_visibility_2d("building", 14, 14, 0.65, true));
        assert!(evaluate_layer_visibility_2d("transportation_arterial", 14, 14, 0.65, true));
        assert!(evaluate_layer_visibility_2d("transportation_highway", 14, 14, 0.65, true));

        // Regional overview (1.20): only AlwaysVisible tiers remain.
        assert!(!evaluate_layer_visibility_2d("transportation_arterial", 14, 14, 1.20, true));
        assert!(evaluate_layer_visibility_2d("transportation_highway", 14, 14, 1.20, true));
        assert!(evaluate_layer_visibility_2d("water", 14, 14, 1.20, true));
        assert!(evaluate_layer_visibility_2d("ground", 14, 14, 1.20, true));
    }
}
