use std::collections::HashSet;

use bevy::pbr::{DistanceFog, FogFalloff};
use bevy::prelude::*;

use crate::components::{MapCamera2d, MapCamera3d, MapLayer, TileCoord, TileRoot};
use crate::plugin::RenderMode;
use crate::streaming::camera::CameraState;
use crate::streaming::tile_stream::ActiveTileView;

// 3D Orbit Zoom cutoffs (`cam_dist` from camera to focus target), aligned with `desired_zoom_3d`:
// - z = 14 (`<= 275.0`): all buildings + minor clutter (`<= 250..265`)
// - z = 13 (`275.0..450.0`): OpenMapTiles large buildings (`area > ZRES12^2`) visible until `392..400`
// - z = 12 (`450.0..680.0`): arterials (`<= 520..535`), highways, water & ground
pub const SHOW_MINOR_CAM_DIST_3D: f32 = 250.0;
pub const HIDE_MINOR_CAM_DIST_3D: f32 = 265.0;
pub const SHOW_BUILDING_CAM_DIST_3D: f32 = 392.0;
pub const HIDE_BUILDING_CAM_DIST_3D: f32 = 400.0;
pub const SHOW_ARTERIAL_CAM_DIST_3D: f32 = 520.0;
pub const HIDE_ARTERIAL_CAM_DIST_3D: f32 = 535.0;

// Linear 3D horizon fog bounds (tunable if lowering draw distance on slower GPUs).
// Streaming unloads only tiles completely past `fog_end` so distant skyline dissolves seamlessly.
pub const MIN_FOG_START_3D: f32 = 340.0;
pub const MIN_FOG_END_3D: f32 = 640.0;

// 2D Orthographic Scale cutoffs, aligned with `desired_zoom_2d`:
// - z = 14 (`<= 0.30`): all buildings + minor clutter (`<= 0.24..0.255`)
// - z = 13 (`0.30..0.62`): large buildings visible until `0.47..0.49`
// - z = 12 (`0.62..1.25`): arterials visible until `0.95..1.02`
pub const SHOW_MINOR_SCALE_2D: f32 = 0.24;
pub const HIDE_MINOR_SCALE_2D: f32 = 0.255;
pub const SHOW_LOCAL_SCALE_2D: f32 = 0.47;
pub const HIDE_LOCAL_SCALE_2D: f32 = 0.49;
pub const SHOW_ARTERIAL_SCALE_2D: f32 = 0.95;
pub const HIDE_ARTERIAL_SCALE_2D: f32 = 1.02;

/// Tracks the exact set of tiles whose `"building"` layer is currently visible on screen.
/// Hover, click, mass-drag, and highlight overlays filter strictly against this set so hidden
/// buildings can never be highlighted or picked.
#[derive(Resource, Debug, Clone, Default)]
pub struct BuildingsPickable {
    pub tiles: HashSet<TileCoord>,
}

impl BuildingsPickable {
    #[inline]
    pub fn any(&self) -> bool {
        !self.tiles.is_empty()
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
/// All active frustum tiles render consistently into linear `DistanceFog`, eliminating mid-air
/// building popout while zooming out cleanly steps through `z = 14 -> z = 13 -> off`.
pub fn evaluate_layer_visibility_3d(
    layer: &str,
    coord_z: u8,
    target_z: u8,
    cam_dist: f32,
    currently_visible: bool,
) -> bool {
    if layer == "building" && (coord_z < 13 || coord_z < target_z) {
        return false;
    }
    match layer_tier(layer) {
        LayerTier::AlwaysVisible => true,
        LayerTier::Arterial => pass_hysteresis(
            cam_dist,
            SHOW_ARTERIAL_CAM_DIST_3D,
            HIDE_ARTERIAL_CAM_DIST_3D,
            currently_visible,
        ),
        LayerTier::LocalAndBuildings => pass_hysteresis(
            cam_dist,
            SHOW_BUILDING_CAM_DIST_3D,
            HIDE_BUILDING_CAM_DIST_3D,
            currently_visible,
        ),
        LayerTier::Minor => pass_hysteresis(
            cam_dist,
            SHOW_MINOR_CAM_DIST_3D,
            HIDE_MINOR_CAM_DIST_3D,
            currently_visible,
        ),
    }
}

/// Computes proportional 3D linear `DistanceFog` start/end bounds for the given camera distance.
#[inline]
pub fn fog_bounds_for_distance(cam_dist: f32) -> (f32, f32) {
    let start = (cam_dist * 0.90).max(MIN_FOG_START_3D);
    let end = (cam_dist * 1.65).max(MIN_FOG_END_3D);
    (start, end)
}

/// Toggles visibility of per-tile `MapLayer` meshes using progressive Google Maps LOD tiers
/// and updates proportional 3D `DistanceFog` and per-tile `BuildingsPickable.tiles`.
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
    mut layer_q: Query<(&ChildOf, &MapLayer, &mut Visibility), Without<TileRoot>>,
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
            let cam_dir = cam_gtf.forward().as_vec3();
            if !force
                && cam_pos.distance_squared(cam_state.last_cull_pos) <= 1.0
                && (cam_dist - cam_state.last_cull_scale).abs() <= 0.5
                && cam_dir.distance_squared(cam_state.last_cull_dir) <= 1e-4
            {
                return;
            }
            cam_state.last_cull_pos = cam_pos;
            cam_state.last_cull_scale = cam_dist;
            cam_state.last_cull_dir = cam_dir;

            if let Some(mut fog) = fog_opt {
                let (start, end) = fog_bounds_for_distance(cam_dist);
                fog.falloff = FogFalloff::Linear { start, end };
            }

            let mut next_pickable = HashSet::new();
            for (child_of, layer, mut vis) in &mut layer_q {
                let Ok(&coord) = parent_q.get(child_of.parent()) else {
                    continue;
                };
                if !active_view.visible_set.contains(&coord) {
                    continue;
                }
                let cur = *vis != Visibility::Hidden;
                let show = evaluate_layer_visibility_3d(
                    &layer.0,
                    coord.z,
                    active_view.target_z,
                    cam_dist,
                    cur,
                );
                if layer.0 == "building" && show {
                    next_pickable.insert(coord);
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

            if pickable.tiles != next_pickable {
                pickable.tiles = next_pickable;
            }
        }
        RenderMode::Mode2D => {
            let Ok((cam_gtf, cam_tf)) = cam_2d_q.single() else {
                return;
            };
            let cam_pos = cam_gtf.translation();
            let cam_scale = cam_tf.scale.x;
            let cam_dir = cam_gtf.up().as_vec3();
            if !force
                && cam_pos.distance_squared(cam_state.last_cull_pos) <= 1.0
                && (cam_scale - cam_state.last_cull_scale).abs() <= 0.002
                && cam_dir.distance_squared(cam_state.last_cull_dir) <= 1e-4
            {
                return;
            }
            cam_state.last_cull_pos = cam_pos;
            cam_state.last_cull_scale = cam_scale;
            cam_state.last_cull_dir = cam_dir;

            let mut next_pickable = HashSet::new();
            for (child_of, layer, mut vis) in &mut layer_q {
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
                    next_pickable.insert(coord);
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

            if pickable.tiles != next_pickable {
                pickable.tiles = next_pickable;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lod_progression_3d_distance_tiers() {
        // Close orbit (cam_dist = 200, z = 14): every layer visible.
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

        // Mid orbit (cam_dist = 330, z = 13): minor & park drop out, intermediate z = 13 buildings show.
        assert!(!evaluate_layer_visibility_3d("transportation_minor", 13, 13, 330.0, true));
        assert!(!evaluate_layer_visibility_3d("park", 13, 13, 330.0, true));
        assert!(evaluate_layer_visibility_3d("building", 13, 13, 330.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_local", 13, 13, 330.0, true));

        // Scrolling past 400 hides z=13 buildings, and scrolling one notch in (< 392) restores them.
        assert!(!evaluate_layer_visibility_3d("building", 13, 13, 402.0, true));
        assert!(evaluate_layer_visibility_3d("building", 13, 13, 390.0, false));

        // Overview orbit (cam_dist = 460, z = 12): buildings & local drop out, arterial & highway stay.
        assert!(!evaluate_layer_visibility_3d("building", 12, 12, 460.0, true));
        assert!(!evaluate_layer_visibility_3d("transportation_local", 12, 12, 460.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_arterial", 12, 12, 460.0, true));

        // Far regional orbit (cam_dist = 620, z = 12): arterials drop out; highway, water, and ground stay.
        assert!(!evaluate_layer_visibility_3d("transportation_arterial", 12, 12, 620.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_highway", 12, 12, 620.0, true));
        assert!(evaluate_layer_visibility_3d("water", 12, 12, 620.0, true));
        assert!(evaluate_layer_visibility_3d("ground", 12, 12, 620.0, true));
    }

    #[test]
    fn test_fallback_parent_never_draws_buildings_under_higher_target_zoom() {
        assert!(!evaluate_layer_visibility_3d("building", 13, 14, 200.0, true));
        assert!(!evaluate_layer_visibility_3d("building", 12, 14, 200.0, true));
        assert!(evaluate_layer_visibility_3d("transportation_highway", 12, 14, 200.0, false));
        assert!(evaluate_layer_visibility_3d("water", 12, 14, 200.0, false));
        assert!(evaluate_layer_visibility_3d("ground", 12, 14, 200.0, false));
    }

    #[test]
    fn test_lod_progression_2d_scale_tiers_and_fallback_buildings() {
        // Close scale (0.20, z = 14): everything visible.
        assert!(evaluate_layer_visibility_2d("transportation_minor", 14, 14, 0.20, false));
        assert!(evaluate_layer_visibility_2d("building", 14, 14, 0.20, false));

        // Mid zoom (0.38, z = 13): minor drops out, intermediate z = 13 large buildings show!
        assert!(!evaluate_layer_visibility_2d("transportation_minor", 13, 13, 0.38, true));
        assert!(evaluate_layer_visibility_2d("building", 13, 13, 0.38, false));

        // Scrolling past 0.49 hides z=13 buildings, and scrolling one notch in (0.46) restores them.
        assert!(!evaluate_layer_visibility_2d("building", 13, 13, 0.50, true));
        assert!(evaluate_layer_visibility_2d("building", 13, 13, 0.46, false));

        // Buildings never show on coarse parent fallback (coord_z=13 while target_z=14).
        assert!(!evaluate_layer_visibility_2d("building", 13, 14, 0.20, true));

        // Zoomed out to 0.70 (z = 12): minor, local, buildings hidden; arterial + highway + water + ground kept.
        assert!(!evaluate_layer_visibility_2d("transportation_minor", 12, 12, 0.70, true));
        assert!(!evaluate_layer_visibility_2d("building", 12, 12, 0.70, true));
        assert!(evaluate_layer_visibility_2d("transportation_arterial", 12, 12, 0.70, true));
        assert!(evaluate_layer_visibility_2d("transportation_highway", 12, 12, 0.70, true));

        // Regional overview (1.20): only AlwaysVisible tiers remain.
        assert!(!evaluate_layer_visibility_2d("transportation_arterial", 12, 12, 1.20, true));
        assert!(evaluate_layer_visibility_2d("transportation_highway", 12, 12, 1.20, true));
        assert!(evaluate_layer_visibility_2d("water", 12, 12, 1.20, true));
        assert!(evaluate_layer_visibility_2d("ground", 12, 12, 1.20, true));
    }
}
