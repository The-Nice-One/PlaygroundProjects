//! Spatial-grid building picking, hover/selection overlay rendering, and mass-drag logic.

use bevy::picking::Pickable;
use bevy::picking::hover::HoverMap;
use bevy::prelude::*;

use crate::building_colors::{
    MAT_HIGHLIGHT_HOVER, MAT_HIGHLIGHT_MASS, MAT_HIGHLIGHT_SELECT, highlight_material_2d,
    highlight_material_3d, tier_srgb_color,
};
use crate::cache::{ColorMaterialCache, MaterialCache};
use crate::components::{MapCamera2d, MapCamera3d, OwnershipTier};
use crate::events::{
    BuildOnLotAction, ConvertBuildingAction, SelectionClearedEvent, ShowBuildingPanel,
    ToggleSelectionModeEvent,
};
use crate::lot_database::LotDatabase;
use crate::plugin::RenderMode;
use crate::sim_budget::SimulationBudget;
use crate::spatial_grid::BuildingSpatialGrid;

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

// Highlight overlay markers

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
) -> Option<u32> {
    if is_2d {
        let world_pos = camera.viewport_to_world_2d(cam_tf, cursor_screen).ok()?;
        spatial_grid.pick_2d(world_pos)
    } else {
        let ray = camera.viewport_to_world(cam_tf, cursor_screen).ok()?;
        spatial_grid.pick_ray_3d(ray)
    }
}

/// Updates `HoverState.hovered_bin` in Single mode using `BuildingSpatialGrid`.
/// Skips work when cursor position, camera transform, and spatial grid are all unchanged.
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
    ui_hover: UiHoverCheck,
    mut hover: ResMut<HoverState>,
    mut last_cursor: Local<Option<Vec2>>,
) {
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
    {
        return;
    }
    *last_cursor = Some(cursor_screen);

    let Ok((cam, cam_tf, is_2d)) = camera_q.single() else {
        return;
    };

    let hit = pick_at_screen_pos(cursor_screen, cam, cam_tf, is_2d.is_some(), &spatial_grid);
    if hover.hovered_bin != hit {
        hover.hovered_bin = hit;
    }
}

/// Handles tap/click building selection in Single mode across both 2D and 3D.
pub fn click_building_system(
    mouse: Res<ButtonInput<MouseButton>>,
    touches: Res<Touches>,
    windows: Query<&Window>,
    camera_q: Query<
        (&Camera, &GlobalTransform, Option<&MapCamera2d>),
        Or<(With<MapCamera3d>, With<MapCamera2d>)>,
    >,
    spatial_grid: Res<BuildingSpatialGrid>,
    ui_hover: UiHoverCheck,
    mut state: ResMut<SelectionState>,
    mut clr_ev: MessageWriter<SelectionClearedEvent>,
    mut panel_ev: MessageWriter<ShowBuildingPanel>,
    mut mouse_down_pos: Local<Option<Vec2>>,
    mut was_ui_active: Local<bool>,
    mut last_touch_time: Local<f32>,
    mut last_pan_time: Local<f32>,
    time: Res<Time>,
) {
    let is_ui_active = ui_hover.is_over_ui();
    let block_click = is_ui_active || *was_ui_active;
    *was_ui_active = is_ui_active;

    let Ok(window) = windows.single() else {
        return;
    };

    if touches.iter().count() > 0 || touches.iter_just_released().count() > 0 {
        *last_touch_time = time.elapsed_secs();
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
        *last_pan_time = time.elapsed_secs();
    }

    if mouse.just_pressed(MouseButton::Left) {
        *mouse_down_pos = if is_ui_active {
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
        let quiet_from_touch = time.elapsed_secs() - *last_touch_time > 0.5;
        let quiet_from_pan = time.elapsed_secs() - *last_pan_time > 0.5;

        if quiet_from_touch && quiet_from_pan {
            if let (Some(start), Some(end)) = (*mouse_down_pos, window.cursor_position()) {
                if start.distance_squared(end) < 100.0 {
                    release_pos = Some(end);
                }
            }
        }
        *mouse_down_pos = None;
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

    if let Some(bin) = pick_at_screen_pos(cursor_screen, cam, cam_tf, is_2d.is_some(), &spatial_grid)
    {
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
    lot_db: Res<LotDatabase>,
    mut commands: Commands,
    mut assets: HighlightAssets,
    overlays: HighlightQueries,
    mut prev: Local<HighlightCacheState>,
) {
    let cur_rm = render_mode.get().clone();
    let mode_changed = prev.last_mode.as_ref() != Some(&cur_rm);
    let grid_or_db_changed = spatial_grid.is_changed() || lot_db.is_changed() || mode_changed;
    let is_2d = cur_rm == RenderMode::Mode2D;
    let z_override = if is_2d { Some(7.0) } else { None };

    let target_hover =
        if *mode == SelectionMode::Single && hover.hovered_bin != selection.selected_bin {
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
                &spatial_grid,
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
                &spatial_grid,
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

    let target_mass: &[u32] = if *mode == SelectionMode::Mass {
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
            if let Some(mesh) =
                spatial_grid.build_overlay_mesh(target_mass, &assets.meshes, 0.015, z_override)
            {
                let handle = assets.meshes.add(mesh);
                let base_color = tier_srgb_color(OwnershipTier::MARKET);
                if is_2d {
                    let mat = assets.col_cache.get_or_create(
                        MAT_HIGHLIGHT_MASS,
                        &mut assets.mats2d,
                        || highlight_material_2d(base_color, false),
                    );
                    commands
                        .entity(ent)
                        .remove::<Mesh3d>()
                        .remove::<MeshMaterial3d<StandardMaterial>>()
                        .insert((Mesh2d(handle), MeshMaterial2d(mat), Visibility::Inherited));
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
                        .insert((Mesh3d(handle), MeshMaterial3d(mat), Visibility::Inherited));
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
    spatial_grid: &BuildingSpatialGrid,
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
    let Some(mesh) = spatial_grid.build_overlay_mesh(&[bin], meshes, 0.018, z_override) else {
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
        commands
            .entity(entity)
            .remove::<Mesh3d>()
            .remove::<MeshMaterial3d<StandardMaterial>>()
            .insert((Mesh2d(handle), MeshMaterial2d(mat), Visibility::Inherited));
    } else {
        let mat = mat_cache.get_or_create(&mat_key, mats3d, || {
            highlight_material_3d(base_color, is_selected)
        });
        commands
            .entity(entity)
            .remove::<Mesh2d>()
            .remove::<MeshMaterial2d<ColorMaterial>>()
            .insert((Mesh3d(handle), MeshMaterial3d(mat), Visibility::Inherited));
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

pub fn drag_selection_system(
    mouse_input: Res<ButtonInput<MouseButton>>,
    touches: Res<Touches>,
    windows: Query<&Window>,
    ui_hover: UiHoverCheck,
    mut drag: ResMut<DragState>,
    render_mode: Res<State<RenderMode>>,
    camera_q: Query<(&Camera, &GlobalTransform), Or<(With<MapCamera3d>, With<MapCamera2d>)>>,
    spatial_grid: Res<BuildingSpatialGrid>,
    lot_db: Res<LotDatabase>,
    budget: Res<SimulationBudget>,
    mut convert_w: MessageWriter<ConvertBuildingAction>,
    mut scratch_bins: Local<Vec<u32>>,
) {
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
    lot_db: &LotDatabase,
    budget: &SimulationBudget,
    scratch: &mut Vec<u32>,
) -> Vec<u32> {
    spatial_grid.collect_in_viewport_rect(camera, cam_tf, min, max, render_mode, scratch);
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
