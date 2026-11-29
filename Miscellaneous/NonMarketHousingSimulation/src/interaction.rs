//! Spatial-grid building picking, hover/selection overlay rendering, and mass-drag logic.

use std::collections::HashSet;

use bevy::camera::primitives::Aabb;
use bevy::camera::visibility::VisibilityClass;
use bevy::picking::Pickable;
use bevy::picking::hover::HoverMap;
use bevy::prelude::*;

use crate::building_colors::{
    MAT_HIGHLIGHT_HOVER, MAT_HIGHLIGHT_MASS, MAT_HIGHLIGHT_SELECT, highlight_material_2d,
    highlight_material_3d, tier_srgb_color,
};
use crate::cache::{ColorMaterialCache, MaterialCache};
use crate::components::{MapCamera2d, MapCamera3d, OwnershipTier, TileCoord};
use crate::events::{
    BuildOnLotAction, ConvertBuildingAction, SelectionClearedEvent, ShowBuildingPanel,
    ToggleSelectionModeEvent,
};
use crate::lot_database::LotDatabase;
use crate::plugin::RenderMode;
use crate::sim_budget::SimulationBudget;
use crate::spatial_grid::BuildingSpatialGrid;
use crate::streaming::BuildingsPickable;

// Selection state

#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    #[default]
    Single,
    Mass,
}

#[derive(Resource, Default)]
pub struct DragState {
    pub start: Option<Vec2>,
    pub current: Option<Vec2>,
    pub preview_bins: Vec<u32>,
}

#[derive(Resource, Default)]
pub struct SelectionState {
    pub selected_bin: Option<u32>,
}

#[derive(Resource, Default)]
pub struct HoverState {
    pub hovered_bin: Option<u32>,
}

// Highlight overlay Z-ordering in 2D (`Transparent2d` sorts by `GlobalTransform.translation.z`,
// strictly above `building` meshes at `z = 6.0` while child mesh vertices sit at local `z = 0.0`).
pub const OVERLAY_Z_2D_HOVER: f32 = 7.0;
pub const OVERLAY_Z_2D_MASS: f32 = 7.2;
pub const OVERLAY_Z_2D_SELECT: f32 = 7.5;

#[derive(Component)]
pub struct HoverHighlightMarker;

#[derive(Component)]
pub struct SelectHighlightMarker;

#[derive(Component)]
pub struct MassHighlightMarker;

/// Visualizes the selection box using a UI node.
#[derive(Component)]
pub struct SelectionBoxUi;

// UI hover guard

#[derive(bevy::ecs::system::SystemParam)]
pub struct UiHoverCheck<'w, 's> {
    hover_map: Res<'w, HoverMap>,
    ui_nodes: Query<'w, 's, (), With<Node>>,
}

impl UiHoverCheck<'_, '_> {
    fn is_over_ui(&self) -> bool {
        self.hover_map
            .values()
            .any(|hits| hits.keys().any(|entity| self.ui_nodes.contains(*entity)))
    }
}

// Unified 2D/3D Picking & Hover

fn pick_at_screen_pos(
    cursor_screen: Vec2,
    camera: &Camera,
    cam_tf: &GlobalTransform,
    is_2d: bool,
    spatial_grid: &BuildingSpatialGrid,
    active_tiles: &HashSet<TileCoord>,
) -> Option<u32> {
    if is_2d {
        let world_pos = camera.viewport_to_world_2d(cam_tf, cursor_screen).ok()?;
        spatial_grid.pick_2d_in_tiles(world_pos, Some(active_tiles))
    } else {
        let ray = camera.viewport_to_world(cam_tf, cursor_screen).ok()?;
        spatial_grid.pick_ray_3d_in_tiles(ray, Some(active_tiles))
    }
}

/// Updates `HoverState.hovered_bin` in Single mode using `BuildingSpatialGrid`.
/// Skips work when cursor position, camera transform, and spatial grid are all unchanged.
#[allow(clippy::too_many_arguments)]
pub fn hover_building_system(
    windows: Query<&Window>,
    touches: Res<Touches>,
    camera_q: Query<
        (&Camera, &GlobalTransform, Option<&MapCamera2d>),
        Or<(With<MapCamera3d>, With<MapCamera2d>)>,
    >,
    camera_changed: Query<
        (),
        (
            Changed<GlobalTransform>,
            Or<(With<MapCamera3d>, With<MapCamera2d>)>,
        ),
    >,
    spatial_grid: Res<BuildingSpatialGrid>,
    pickable: Res<BuildingsPickable>,
    ui_hover: UiHoverCheck,
    mut hover: ResMut<HoverState>,
    mut last_cursor: Local<Option<Vec2>>,
) {
    if !pickable.any() {
        if hover.hovered_bin.is_some() {
            hover.hovered_bin = None;
        }
        return;
    }

    let Ok(window) = windows.single() else {
        return;
    };
    let mut cursor_screen = window.cursor_position();
    if let Some(touch) = touches.iter().next() {
        cursor_screen = Some(touch.position());
    }

    let Some(cursor_screen) = cursor_screen else {
        *last_cursor = None;
        if hover.hovered_bin.is_some() {
            hover.hovered_bin = None;
        }
        return;
    };

    if ui_hover.is_over_ui() {
        *last_cursor = Some(cursor_screen);
        if hover.hovered_bin.is_some() {
            hover.hovered_bin = None;
        }
        return;
    }

    if *last_cursor == Some(cursor_screen)
        && camera_changed.is_empty()
        && !spatial_grid.is_changed()
        && !pickable.is_changed()
    {
        return;
    }
    *last_cursor = Some(cursor_screen);

    let Ok((cam, cam_tf, is_2d)) = camera_q.single() else {
        return;
    };

    let hit = pick_at_screen_pos(
        cursor_screen,
        cam,
        cam_tf,
        is_2d.is_some(),
        &spatial_grid,
        &pickable.tiles,
    );
    if hover.hovered_bin != hit {
        hover.hovered_bin = hit;
    }
}

#[derive(Default)]
pub struct ClickInputTracker {
    mouse_down_pos: Option<Vec2>,
    was_ui_active: bool,
    last_touch_time: f32,
    last_pan_time: f32,
}

/// Handles tap/click building selection in Single mode across both 2D and 3D.
#[allow(clippy::too_many_arguments)]
pub fn click_building_system(
    mouse: Res<ButtonInput<MouseButton>>,
    touches: Res<Touches>,
    windows: Query<&Window>,
    camera_q: Query<
        (&Camera, &GlobalTransform, Option<&MapCamera2d>),
        Or<(With<MapCamera3d>, With<MapCamera2d>)>,
    >,
    spatial_grid: Res<BuildingSpatialGrid>,
    pickable: Res<BuildingsPickable>,
    ui_hover: UiHoverCheck,
    mut state: ResMut<SelectionState>,
    mut clr_ev: MessageWriter<SelectionClearedEvent>,
    mut panel_ev: MessageWriter<ShowBuildingPanel>,
    mut tracker: Local<ClickInputTracker>,
    time: Res<Time>,
) {
    let is_ui_active = ui_hover.is_over_ui();
    let block_click = is_ui_active || tracker.was_ui_active;
    tracker.was_ui_active = is_ui_active;

    let Ok(window) = windows.single() else {
        return;
    };

    if touches.iter().count() > 0 || touches.iter_just_released().count() > 0 {
        tracker.last_touch_time = time.elapsed_secs();
    }

    let mut touch_is_panning = false;
    for touch in touches.iter() {
        if touch.position().distance_squared(touch.start_position()) >= 100.0 {
            touch_is_panning = true;
        }
    }
    for touch in touches.iter_just_released() {
        if touch.position().distance_squared(touch.start_position()) >= 100.0 {
            touch_is_panning = true;
        }
    }
    if touch_is_panning {
        tracker.last_pan_time = time.elapsed_secs();
    }

    if mouse.just_pressed(MouseButton::Left) {
        tracker.mouse_down_pos = if is_ui_active {
            None
        } else {
            window.cursor_position()
        };
    }

    let mut release_pos: Option<Vec2> = None;

    if let Some(touch) = touches.iter_just_released().next() {
        if touch.position().distance_squared(touch.start_position()) < 100.0 {
            release_pos = Some(touch.position());
        }
    }

    if mouse.just_released(MouseButton::Left) {
        let quiet_from_touch = time.elapsed_secs() - tracker.last_touch_time > 0.5;
        let quiet_from_pan = time.elapsed_secs() - tracker.last_pan_time > 0.5;

        if quiet_from_touch && quiet_from_pan {
            if let (Some(start), Some(end)) = (tracker.mouse_down_pos, window.cursor_position()) {
                if start.distance_squared(end) < 100.0 {
                    release_pos = Some(end);
                }
            }
        }
        tracker.mouse_down_pos = None;
    }

    let Some(cursor_screen) = release_pos else {
        return;
    };

    if block_click {
        return;
    }

    let Ok((cam, cam_tf, is_2d)) = camera_q.single() else {
        return;
    };

    let hit = if pickable.any() {
        pick_at_screen_pos(
            cursor_screen,
            cam,
            cam_tf,
            is_2d.is_some(),
            &spatial_grid,
            &pickable.tiles,
        )
    } else {
        None
    };

    if let Some(bin) = hit {
        state.selected_bin = Some(bin);
        panel_ev.write(ShowBuildingPanel { bin });
    } else if state.selected_bin.take().is_some() {
        clr_ev.write(SelectionClearedEvent);
    }
}

// Persistent Highlight Overlays

/// Spawns the 3 reusable highlight overlay entities once when entering `Playing`.
pub fn spawn_highlight_overlays(mut commands: Commands) {
    commands.spawn((
        HoverHighlightMarker,
        Transform::IDENTITY,
        Visibility::Hidden,
        Pickable::IGNORE,
    ));
    commands.spawn((
        SelectHighlightMarker,
        Transform::IDENTITY,
        Visibility::Hidden,
        Pickable::IGNORE,
    ));
    commands.spawn((
        MassHighlightMarker,
        Transform::IDENTITY,
        Visibility::Hidden,
        Pickable::IGNORE,
    ));
}

/// Clears cross-mode mesh components, cached AABBs, and `VisibilityClass` when toggling
/// between 2D and 3D so stale `Mesh3d`/`Mesh2d` bounds never leak across render pipelines.
pub fn reset_overlay_entities_system(
    mut commands: Commands,
    overlays: Query<
        Entity,
        Or<(
            With<HoverHighlightMarker>,
            With<SelectHighlightMarker>,
            With<MassHighlightMarker>,
        )>,
    >,
) {
    for ent in &overlays {
        commands
            .entity(ent)
            .remove::<Mesh3d>()
            .remove::<MeshMaterial3d<StandardMaterial>>()
            .remove::<Mesh2d>()
            .remove::<MeshMaterial2d<ColorMaterial>>()
            .remove::<Aabb>()
            .remove::<VisibilityClass>()
            .insert((
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
                Visibility::Hidden,
            ));
    }
}

#[derive(bevy::ecs::system::SystemParam)]
pub struct HighlightAssets<'w> {
    meshes: ResMut<'w, Assets<Mesh>>,
    mats3d: ResMut<'w, Assets<StandardMaterial>>,
    mats2d: ResMut<'w, Assets<ColorMaterial>>,
    mat_cache: ResMut<'w, MaterialCache>,
    col_cache: ResMut<'w, ColorMaterialCache>,
}

#[derive(bevy::ecs::system::SystemParam)]
pub struct HighlightQueries<'w, 's> {
    hover_q: Query<'w, 's, Entity, With<HoverHighlightMarker>>,
    select_q: Query<'w, 's, Entity, With<SelectHighlightMarker>>,
    mass_q: Query<'w, 's, Entity, With<MassHighlightMarker>>,
}

#[derive(Default)]
pub struct HighlightCacheState {
    last_hover_bin: Option<u32>,
    last_select_bin: Option<u32>,
    last_mass_bins: Vec<u32>,
    last_mode: Option<RenderMode>,
}

/// Rebuilds the tiny overlay mesh only when `HoverState`, `SelectionState`,
/// `DragState`, `BuildingSpatialGrid`, `LotDatabase`, or `RenderMode` changes.
pub fn sync_building_highlights_system(
    hover: Res<HoverState>,
    selection: Res<SelectionState>,
    drag: Res<DragState>,
    mode: Res<SelectionMode>,
    render_mode: Res<State<RenderMode>>,
    spatial_grid: Res<BuildingSpatialGrid>,
    pickable: Res<BuildingsPickable>,
    lot_db: Res<LotDatabase>,
    mut commands: Commands,
    mut assets: HighlightAssets,
    overlays: HighlightQueries,
    mut prev: Local<HighlightCacheState>,
) {
    let cur_rm = render_mode.get().clone();
    let mode_changed = prev.last_mode.as_ref() != Some(&cur_rm);
    if mode_changed {
        prev.last_hover_bin = None;
        prev.last_select_bin = None;
        prev.last_mass_bins.clear();
    }
    let grid_or_db_changed =
        spatial_grid.is_changed() || lot_db.is_changed() || pickable.is_changed() || mode_changed;
    let is_2d = cur_rm == RenderMode::Mode2D;
    // Keep 2D vertex z at 0.0 and place the layer Z on Transform so Transparent2d sorts above z=6.0 buildings.
    let z_override = if is_2d { Some(0.0) } else { None };

    let target_hover = if *mode == SelectionMode::Single
        && pickable.any()
        && hover.hovered_bin != selection.selected_bin
    {
        hover.hovered_bin
    } else {
        None
    };

    if target_hover != prev.last_hover_bin || (grid_or_db_changed && target_hover.is_some()) {
        prev.last_hover_bin = target_hover;
        if let Ok(ent) = overlays.hover_q.single() {
            update_single_highlight(
                ent,
                target_hover,
                false,
                MAT_HIGHLIGHT_HOVER,
                OVERLAY_Z_2D_HOVER,
                &spatial_grid,
                &pickable.tiles,
                &lot_db,
                is_2d,
                z_override,
                &mut commands,
                &mut assets.meshes,
                &mut assets.mats3d,
                &mut assets.mats2d,
                &mut assets.mat_cache,
                &mut assets.col_cache,
            );
        }
    }

    if selection.selected_bin != prev.last_select_bin
        || (grid_or_db_changed && selection.selected_bin.is_some())
    {
        prev.last_select_bin = selection.selected_bin;
        if let Ok(ent) = overlays.select_q.single() {
            update_single_highlight(
                ent,
                selection.selected_bin,
                true,
                MAT_HIGHLIGHT_SELECT,
                OVERLAY_Z_2D_SELECT,
                &spatial_grid,
                &pickable.tiles,
                &lot_db,
                is_2d,
                z_override,
                &mut commands,
                &mut assets.meshes,
                &mut assets.mats3d,
                &mut assets.mats2d,
                &mut assets.mat_cache,
                &mut assets.col_cache,
            );
        }
    }

    let target_mass: &[u32] = if *mode == SelectionMode::Mass && pickable.any() {
        &drag.preview_bins
    } else {
        &[]
    };
    if target_mass != prev.last_mass_bins.as_slice()
        || (grid_or_db_changed && !target_mass.is_empty())
    {
        prev.last_mass_bins.clear();
        prev.last_mass_bins.extend_from_slice(target_mass);

        if let Ok(ent) = overlays.mass_q.single() {
            if let Some(mesh) = spatial_grid.build_overlay_mesh_in_tiles(
                target_mass,
                Some(&pickable.tiles),
                &assets.meshes,
                0.015,
                z_override,
            ) {
                let handle = assets.meshes.add(mesh);
                let base_color = tier_srgb_color(OwnershipTier::MARKET);
                if is_2d {
                    let mat = assets.col_cache.get_or_create(
                        MAT_HIGHLIGHT_MASS,
                        &mut assets.mats2d,
                        || highlight_material_2d(base_color, false),
                    );
                    let tf = Transform::from_xyz(0.0, 0.0, OVERLAY_Z_2D_MASS);
                    commands
                        .entity(ent)
                        .remove::<Mesh3d>()
                        .remove::<MeshMaterial3d<StandardMaterial>>()
                        .insert((
                            Mesh2d(handle),
                            MeshMaterial2d(mat),
                            tf,
                            GlobalTransform::from(tf),
                            Visibility::Inherited,
                        ));
                } else {
                    let mat = assets.mat_cache.get_or_create(
                        MAT_HIGHLIGHT_MASS,
                        &mut assets.mats3d,
                        || highlight_material_3d(base_color, false),
                    );
                    commands
                        .entity(ent)
                        .remove::<Mesh2d>()
                        .remove::<MeshMaterial2d<ColorMaterial>>()
                        .insert((
                            Mesh3d(handle),
                            MeshMaterial3d(mat),
                            Transform::IDENTITY,
                            GlobalTransform::IDENTITY,
                            Visibility::Inherited,
                        ));
                }
            } else {
                commands.entity(ent).insert(Visibility::Hidden);
            }
        }
    }

    prev.last_mode = Some(cur_rm);
}

#[allow(clippy::too_many_arguments)]
fn update_single_highlight(
    entity: Entity,
    bin_opt: Option<u32>,
    is_selected: bool,
    key_prefix: &str,
    layer_z_2d: f32,
    spatial_grid: &BuildingSpatialGrid,
    active_tiles: &HashSet<TileCoord>,
    lot_db: &LotDatabase,
    is_2d: bool,
    z_override: Option<f32>,
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    mats3d: &mut Assets<StandardMaterial>,
    mats2d: &mut Assets<ColorMaterial>,
    mat_cache: &mut MaterialCache,
    col_cache: &mut ColorMaterialCache,
) {
    let Some(bin) = bin_opt else {
        commands.entity(entity).insert(Visibility::Hidden);
        return;
    };
    let Some(mesh) =
        spatial_grid.build_overlay_mesh_in_tiles(&[bin], Some(active_tiles), meshes, 0.018, z_override)
    else {
        commands.entity(entity).insert(Visibility::Hidden);
        return;
    };

    let tier = lot_db
        .effective_ownership(bin)
        .unwrap_or(OwnershipTier::Market)
        .as_u8();
    let base_color = tier_srgb_color(tier);
    let mat_key = format!("{key_prefix}_{tier}");
    let handle = meshes.add(mesh);

    if is_2d {
        let mat = col_cache.get_or_create(&mat_key, mats2d, || {
            highlight_material_2d(base_color, is_selected)
        });
        let tf = Transform::from_xyz(0.0, 0.0, layer_z_2d);
        commands
            .entity(entity)
            .remove::<Mesh3d>()
            .remove::<MeshMaterial3d<StandardMaterial>>()
            .insert((
                Mesh2d(handle),
                MeshMaterial2d(mat),
                tf,
                GlobalTransform::from(tf),
                Visibility::Inherited,
            ));
    } else {
        let mat = mat_cache.get_or_create(&mat_key, mats3d, || {
            highlight_material_3d(base_color, is_selected)
        });
        commands
            .entity(entity)
            .remove::<Mesh2d>()
            .remove::<MeshMaterial2d<ColorMaterial>>()
            .insert((
                Mesh3d(handle),
                MeshMaterial3d(mat),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
                Visibility::Inherited,
            ));
    }
}

// Clear selection & toggle mode

pub fn clear_selection_system(
    mut events: ParamSet<(
        MessageReader<SelectionClearedEvent>,
        MessageWriter<SelectionClearedEvent>,
    )>,
    mut convert_events: MessageReader<ConvertBuildingAction>,
    mut build_events: MessageReader<BuildOnLotAction>,
    mut state: ResMut<SelectionState>,
) {
    let mut action_fired = false;
    for _ in convert_events.read() {
        action_fired = true;
    }
    for _ in build_events.read() {
        action_fired = true;
    }

    let mut should_clear = action_fired;
    for _ in events.p0().read() {
        should_clear = true;
    }

    if should_clear {
        state.selected_bin = None;
        if action_fired {
            events.p1().write(SelectionClearedEvent);
        }
    }
}

pub fn toggle_selection_mode_system(
    mut events: MessageReader<ToggleSelectionModeEvent>,
    mut mode: ResMut<SelectionMode>,
    mut drag: ResMut<DragState>,
    mut hover: ResMut<HoverState>,
) {
    for _ in events.read() {
        *mode = match *mode {
            SelectionMode::Single => {
                hover.hovered_bin = None;
                SelectionMode::Mass
            }
            SelectionMode::Mass => {
                drag.start = None;
                drag.current = None;
                drag.preview_bins.clear();
                SelectionMode::Single
            }
        };
        info!("Selection Mode: {:?}", *mode);
    }
}

// Mass drag selection (only runs in SelectionMode::Mass)

#[allow(clippy::too_many_arguments)]
pub fn drag_selection_system(
    mouse_input: Res<ButtonInput<MouseButton>>,
    touches: Res<Touches>,
    windows: Query<&Window>,
    ui_hover: UiHoverCheck,
    mut drag: ResMut<DragState>,
    render_mode: Res<State<RenderMode>>,
    camera_q: Query<(&Camera, &GlobalTransform), Or<(With<MapCamera3d>, With<MapCamera2d>)>>,
    spatial_grid: Res<BuildingSpatialGrid>,
    pickable: Res<BuildingsPickable>,
    lot_db: Res<LotDatabase>,
    budget: Res<SimulationBudget>,
    mut convert_w: MessageWriter<ConvertBuildingAction>,
    mut scratch_bins: Local<Vec<u32>>,
) {
    if !pickable.any() {
        if drag.start.is_some() || !drag.preview_bins.is_empty() {
            drag.start = None;
            drag.current = None;
            drag.preview_bins.clear();
        }
        return;
    }

    let Ok(window) = windows.single() else {
        return;
    };

    let mut input_just_pressed = mouse_input.just_pressed(MouseButton::Left);
    let mut input_pressed = mouse_input.pressed(MouseButton::Left);
    let mut input_just_released = mouse_input.just_released(MouseButton::Left);
    let mut cursor_pos = window.cursor_position();

    if let Some(touch) = touches.iter_just_pressed().next() {
        input_just_pressed = true;
        input_pressed = true;
        cursor_pos = Some(touch.position());
    } else if let Some(touch) = touches.iter().next() {
        input_pressed = true;
        cursor_pos = Some(touch.position());
    } else if let Some(touch) = touches.iter_just_released().next() {
        input_just_released = true;
        cursor_pos = Some(touch.position());
    }

    if input_just_released {
        if let (Some(start), Some(end)) = (drag.start, cursor_pos.or(drag.current)) {
            if let Ok((camera, cam_tf)) = camera_q.single() {
                let min = Vec2::new(start.x.min(end.x), start.y.min(end.y));
                let max = Vec2::new(start.x.max(end.x), start.y.max(end.y));
                let affordable = collect_affordable_market_bins(
                    camera,
                    cam_tf,
                    min,
                    max,
                    render_mode.get().clone(),
                    &spatial_grid,
                    &pickable.tiles,
                    &lot_db,
                    &budget,
                    &mut scratch_bins,
                );
                if !affordable.is_empty() {
                    info!("Mass converting {} buildings...", affordable.len());
                    for bin in affordable {
                        convert_w.write(ConvertBuildingAction { bin });
                    }
                }
            }
        }
        drag.start = None;
        drag.current = None;
        drag.preview_bins.clear();
        return;
    }

    let Some(cursor_pos) = cursor_pos else {
        return;
    };

    if input_just_pressed {
        if ui_hover.is_over_ui() {
            return;
        }
        drag.start = Some(cursor_pos);
        drag.current = Some(cursor_pos);
    } else if input_pressed {
        if drag.start.is_none() {
            return;
        }
        if drag.current != Some(cursor_pos) {
            drag.current = Some(cursor_pos);
        } else {
            return;
        }
    } else {
        return;
    }

    if let (Some(start), Some(current)) = (drag.start, drag.current) {
        if let Ok((camera, cam_tf)) = camera_q.single() {
            let min = Vec2::new(start.x.min(current.x), start.y.min(current.y));
            let max = Vec2::new(start.x.max(current.x), start.y.max(current.y));
            let affordable = collect_affordable_market_bins(
                camera,
                cam_tf,
                min,
                max,
                render_mode.get().clone(),
                &spatial_grid,
                &pickable.tiles,
                &lot_db,
                &budget,
                &mut scratch_bins,
            );
            if drag.preview_bins != affordable {
                drag.preview_bins = affordable;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_affordable_market_bins(
    camera: &Camera,
    cam_tf: &GlobalTransform,
    min: Vec2,
    max: Vec2,
    render_mode: RenderMode,
    spatial_grid: &BuildingSpatialGrid,
    active_tiles: &HashSet<TileCoord>,
    lot_db: &LotDatabase,
    budget: &SimulationBudget,
    scratch: &mut Vec<u32>,
) -> Vec<u32> {
    spatial_grid.collect_in_viewport_rect(
        camera,
        cam_tf,
        min,
        max,
        render_mode,
        Some(active_tiles),
        scratch,
    );
    let mut total_cost = 0u64;
    let mut selected = Vec::new();
    for &bin in scratch.iter() {
        let Some(lot) = lot_db.get(bin) else {
            continue;
        };
        let eff = lot_db.effective_ownership(bin).unwrap_or(lot.ownership);
        if eff == OwnershipTier::Market && lot.units_res > 0 {
            let cost = lot.conversion_one_time_cost();
            if budget.can_afford(total_cost + cost) {
                total_cost += cost;
                selected.push(bin);
            }
        }
    }
    selected
}

pub fn draw_selection_box_system(
    drag: Res<DragState>,
    ui_scale: Res<bevy::ui::UiScale>,
    mut query: Query<&mut Node, With<SelectionBoxUi>>,
) {
    let Ok(mut node) = query.single_mut() else {
        return;
    };
    if let (Some(start), Some(current)) = (drag.start, drag.current) {
        let scale = ui_scale.0;
        node.display = Display::Flex;
        node.left = Val::Px(start.x.min(current.x) / scale);
        node.top = Val::Px(start.y.min(current.y) / scale);
        node.width = Val::Px((start.x - current.x).abs() / scale);
        node.height = Val::Px((start.y - current.y).abs() / scale);
    } else if node.display != Display::None {
        node.display = Display::None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial_grid::{BuildingEntry, TileSpatialGrid};
    use bevy::asset::RenderAssetUsages;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::mesh::{Indices, PrimitiveTopology, VertexAttributeValues};
    use bevy::state::app::StatesPlugin;

    #[test]
    fn test_2d_highlight_overlays_sort_above_buildings_and_reset_cleanly() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, StatesPlugin));
        app.insert_resource(Assets::<Mesh>::default());
        app.insert_resource(Assets::<StandardMaterial>::default());
        app.insert_resource(Assets::<ColorMaterial>::default());
        app.insert_state(RenderMode::Mode2D);
        app.init_resource::<MaterialCache>();
        app.init_resource::<ColorMaterialCache>();
        app.init_resource::<LotDatabase>();
        app.insert_resource(SelectionMode::Single);
        app.insert_resource(HoverState {
            hovered_bin: Some(101),
        });
        app.insert_resource(SelectionState {
            selected_bin: Some(202),
        });
        app.insert_resource(DragState::default());

        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::MAIN_WORLD,
        );
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [-5.0, -5.0, 6.0],
                [5.0, -5.0, 6.0],
                [0.0, 5.0, 6.0],
                [10.0, 10.0, 6.0],
                [14.0, 10.0, 6.0],
                [12.0, 14.0, 6.0],
            ],
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 0.0, 1.0]; 6]);
        mesh.insert_indices(Indices::U32(vec![0, 1, 2, 3, 4, 5]));
        let mesh_handle = app
            .world_mut()
            .resource_mut::<Assets<Mesh>>()
            .add(mesh);

        let entries = vec![
            BuildingEntry {
                bin: 101,
                min: Vec3::new(-5.0, -5.0, 0.0),
                max: Vec3::new(5.0, 5.0, 1.0),
                center: Vec3::ZERO,
                vert_start: 0,
                vert_end: 3,
                index_start: 0,
                index_end: 3,
            },
            BuildingEntry {
                bin: 202,
                min: Vec3::new(10.0, 10.0, 0.0),
                max: Vec3::new(14.0, 14.0, 1.0),
                center: Vec3::new(12.0, 12.0, 0.0),
                vert_start: 3,
                vert_end: 6,
                index_start: 3,
                index_end: 6,
            },
        ];
        let coord = TileCoord::new(14, 4824, 6159);
        let mut tile_grid = TileSpatialGrid::build(coord, Vec3::ZERO, true, entries);
        tile_grid.mesh_handle = mesh_handle;

        let mut grid = BuildingSpatialGrid::default();
        grid.insert_tile(tile_grid);
        app.insert_resource(grid);
        app.insert_resource(BuildingsPickable {
            tiles: HashSet::from([coord]),
        });

        app.add_systems(Startup, spawn_highlight_overlays);
        app.add_systems(Update, sync_building_highlights_system);
        app.update();

        // Check hover (z=7.0) and select (z=7.5) overlays and zeroed vertex Z in 2D.
        {
            let mut hover_q = app
                .world_mut()
                .query_filtered::<(&Transform, &Mesh2d), With<HoverHighlightMarker>>();
            let (h_tf, h_mesh) = hover_q.single(app.world()).unwrap();
            assert_eq!(h_tf.translation.z, OVERLAY_Z_2D_HOVER);
            assert!(h_tf.translation.z > 6.0);
            let h_mesh_handle = h_mesh.0.clone();

            let mut select_q = app
                .world_mut()
                .query_filtered::<&Transform, With<SelectHighlightMarker>>();
            let s_tf = select_q.single(app.world()).unwrap();
            assert_eq!(s_tf.translation.z, OVERLAY_Z_2D_SELECT);
            assert!(s_tf.translation.z > 6.0);

            let meshes = app.world().resource::<Assets<Mesh>>();
            let h_asset = meshes.get(&h_mesh_handle).unwrap();
            let Some(VertexAttributeValues::Float32x3(verts)) =
                h_asset.attribute(Mesh::ATTRIBUTE_POSITION)
            else {
                panic!("expected overlay Float32x3 vertices");
            };
            assert!(verts.iter().all(|v| v[2] == 0.0));
        }

        // Check mass preview overlay (z=7.2).
        app.world_mut().insert_resource(SelectionMode::Mass);
        app.world_mut().resource_mut::<DragState>().preview_bins = vec![101];
        app.update();

        {
            let mut mass_q = app
                .world_mut()
                .query_filtered::<&Transform, With<MassHighlightMarker>>();
            let m_tf = mass_q.single(app.world()).unwrap();
            assert_eq!(m_tf.translation.z, OVERLAY_Z_2D_MASS);
            assert!(m_tf.translation.z > 6.0);
        }

        // Hiding the tile's building layer clears hover, select, and mass overlays so hidden
        // buildings never appear on hover or stay floating after zoom-out.
        app.world_mut()
            .resource_mut::<BuildingsPickable>()
            .tiles
            .clear();
        app.update();
        {
            let mut vis_q = app.world_mut().query_filtered::<
                &Visibility,
                Or<(
                    With<HoverHighlightMarker>,
                    With<SelectHighlightMarker>,
                    With<MassHighlightMarker>,
                )>,
            >();
            for vis in vis_q.iter(app.world()) {
                assert_eq!(*vis, Visibility::Hidden);
            }
        }

        // Reset overlay entities across mode switch and ensure clean strip.
        app.world_mut()
            .run_system_once(reset_overlay_entities_system)
            .unwrap();
        let mut all_q = app.world_mut().query_filtered::<(
            &Transform,
            &Visibility,
            Option<&Mesh2d>,
            Option<&Mesh3d>,
        ), Or<(
            With<HoverHighlightMarker>,
            With<SelectHighlightMarker>,
            With<MassHighlightMarker>,
        )>>();
        for (tf, vis, m2, m3) in all_q.iter(app.world()) {
            assert_eq!(*tf, Transform::IDENTITY);
            assert_eq!(*vis, Visibility::Hidden);
            assert!(m2.is_none() && m3.is_none());
        }
    }
}
