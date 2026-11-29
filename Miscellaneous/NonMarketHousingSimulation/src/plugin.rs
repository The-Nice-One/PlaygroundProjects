//! Main MapSimulationPlugin registering systems, resources, and state.

use bevy::pbr::{DistanceFog, FogFalloff};
use bevy::prelude::*;
use bevy::ui::UiScale;

use crate::building_panel::{
    ToggleKnob, ToggleTrack, hide_building_panel_system, spawn_hud,
    update_building_panel_system, update_hud_system,
};
use crate::cache::{ColorMaterialCache, MaterialCache, RawTileCache, TileLruCache};
use crate::components::{MapCamera2d, MapCamera3d, TileCoord};
use crate::events::{
    BuildOnLotAction, ConvertBuildingAction, LoadTileEvent, SelectionClearedEvent,
    ShowBuildingPanel, ToggleSelectionModeEvent, UnloadTileEvent,
};
use crate::interaction::{
    DragState, HoverState, SelectionMode, SelectionState, clear_selection_system,
    click_building_system, drag_selection_system, draw_selection_box_system, hover_building_system,
    reset_overlay_entities_system, spawn_highlight_overlays, sync_building_highlights_system,
    toggle_selection_mode_system,
};
use crate::loader::{
    ArcTileSource, TileQueue, TokioHandle, handle_load_events_system, process_loaded_tiles_system,
    spawn_task, unload_tile_system,
};
use crate::lot_database::{BinTiers, LotDatabase, poll_lot_db_load, start_lot_db_load};
use crate::renderer::RendererRegistry;
use crate::sim_budget::{
    HousingStats, SimulationBudget, advance_year_system, process_build_actions_system,
    process_convert_actions_system,
};
use crate::spatial_grid::BuildingSpatialGrid;
use crate::streaming::{
    ActiveTileView, BuildingsPickable, CameraState, MIN_STREAM_ZOOM, TileStreamDirty,
    camera_controller_2d_system, camera_controller_system, camera_tile_streaming_system,
    cull_map_layers_system, fog_bounds_for_distance, request_initial_tiles,
};
#[cfg(target_arch = "wasm32")]
use crate::tiles_source::PmTilesTileSource;
#[cfg(not(target_arch = "wasm32"))]
use crate::tiles_source::{MbtilesTileSource, PmTilesTileSource};
use std::sync::{Arc, Mutex};

// App state

#[derive(States, Default, Clone, Eq, PartialEq, Hash, Debug, Reflect)]
pub enum AppState {
    #[default]
    Loading,
    Playing,
}

#[derive(States, Clone, Eq, PartialEq, Debug, Hash, Default, Reflect)]
pub enum RenderMode {
    #[default]
    Mode3D,
    Mode2D,
}

#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
enum PlaySet {
    Input,
    Actions,
    Clear,
    Panels,
    Visuals,
}

// Loading screen marker

#[derive(Component)]
pub struct LoadingScreen;

// MapConfig

#[derive(Resource, Debug, Clone, Reflect)]
#[reflect(Resource)]
pub struct MapConfig {
    pub tile_size: f32,
    pub tile_scale: f32,
    pub height_scale: f32,
    pub ground_y: f32,
    pub lru_capacity: usize,
    pub zoom: u8,
    pub origin_x: u32,
    pub origin_y: u32,
    pub source_min_zoom: u8,
    pub source_max_zoom: u8,
}

impl Default for MapConfig {
    fn default() -> Self {
        Self {
            tile_size: 81.92,
            tile_scale: 0.02,
            height_scale: 0.0442,
            ground_y: 0.0,
            lru_capacity: 256,
            zoom: 14,
            origin_x: 0,
            origin_y: 0,
            source_min_zoom: 10,
            source_max_zoom: 14,
        }
    }
}

impl MapConfig {
    /// Spatial scale multiplier for tiles at zoom `z` relative to base `self.zoom`
    /// (`1.0` at z14, `2.0` at z13, `4.0` at z12, `8.0` at z11, `16.0` at z10).
    #[inline]
    pub fn zoom_span(&self, z: u8) -> f32 {
        if z <= self.zoom {
            (1u64 << (self.zoom - z) as u32) as f32
        } else {
            1.0 / (1u64 << (z - self.zoom) as u32) as f32
        }
    }

    /// Coordinate-space -> world-space multiplier for geometry inside a tile at zoom `z`.
    #[inline]
    pub fn tile_scale_for_zoom(&self, z: u8) -> f32 {
        self.tile_scale * self.zoom_span(z)
    }

    /// World-space side length of one square tile at zoom `z`.
    #[inline]
    pub fn tile_world_size_for_zoom(&self, z: u8) -> f32 {
        self.tile_size * self.zoom_span(z)
    }

    /// World-space size of one base square tile.
    #[allow(dead_code)]
    pub fn tile_world_size(&self) -> f32 {
        self.tile_size
    }

    /// Origin tile as a `TileCoord`.
    #[allow(dead_code)]
    pub fn origin_tile(&self) -> TileCoord {
        TileCoord::new(self.zoom, self.origin_x, self.origin_y)
    }

    /// World-space XZ position of the center of `coord`.
    pub fn tile_world_xz(&self, coord: TileCoord) -> Vec2 {
        let off = self.tile_world_offset(coord);
        Vec2::new(off.x, off.z)
    }

    /// World-space translation for a tile's root `Transform`, keeping coarse overview tiles
    /// aligned with their child tiles at `self.zoom`.
    pub fn tile_world_offset(&self, coord: TileCoord) -> Vec3 {
        let span = self.zoom_span(coord.z);
        let dx =
            (coord.x as f32 * span + 0.5 * (span - 1.0) - self.origin_x as f32) * self.tile_size;
        let dz =
            (coord.y as f32 * span + 0.5 * (span - 1.0) - self.origin_y as f32) * self.tile_size;
        Vec3::new(dx, 0.0, dz)
    }

    /// Maps ground-plane `(wx, wz)` world coordinates to slippy-map tile `(x, y)` indices at zoom `z`.
    pub fn world_to_tile_xy(&self, wx: f32, wz: f32, z: u8) -> (i64, i64) {
        let span = self.zoom_span(z) as f64;
        let base_x = self.origin_x as f64 + (wx as f64 / self.tile_size as f64) + 0.5;
        let base_y = self.origin_y as f64 + (wz as f64 / self.tile_size as f64) + 0.5;
        ((base_x / span).floor() as i64, (base_y / span).floor() as i64)
    }
}

// Plugin

#[derive(Resource, Clone)]
pub struct MapSimulationPlugin {
    pub config: MapConfig,
    pub pmtiles_url: String,
    #[cfg(not(target_arch = "wasm32"))]
    pub mbtiles_path: String,
}

#[derive(Resource)]
struct TileSourceReceiver(tokio::sync::oneshot::Receiver<Result<ArcTileSource, String>>);

impl Plugin for MapSimulationPlugin {
    fn build(&self, app: &mut App) {
        // State
        app.init_state::<AppState>();
        app.init_state::<RenderMode>();

        // Resources
        app.insert_resource(self.clone())
            .insert_resource(self.config.clone())
            .insert_resource(CameraState::default())
            .insert_resource(SelectionState::default())
            .init_resource::<HoverState>()
            .init_resource::<SelectionMode>()
            .init_resource::<DragState>()
            .init_resource::<MaterialCache>()
            .init_resource::<ColorMaterialCache>()
            .insert_resource(TileLruCache::new(self.config.lru_capacity))
            .insert_resource(RawTileCache::new(self.config.lru_capacity))
            .init_resource::<BuildingSpatialGrid>()
            .init_resource::<ActiveTileView>()
            .init_resource::<BuildingsPickable>()
            .init_resource::<TileStreamDirty>()
            .init_resource::<RendererRegistry>()
            .init_resource::<LotDatabase>()
            .init_resource::<BinTiers>()
            .init_resource::<SimulationBudget>()
            .init_resource::<HousingStats>()
            .insert_resource(ClearColor(Color::srgb(0.08, 0.09, 0.12)))
            .insert_resource(GlobalAmbientLight {
                color: Color::WHITE,
                brightness: 200.0,
                ..default()
            });

        // Messages
        app.add_message::<LoadTileEvent>()
            .add_message::<UnloadTileEvent>()
            .add_message::<SelectionClearedEvent>()
            .add_message::<ShowBuildingPanel>()
            .add_message::<ConvertBuildingAction>()
            .add_message::<BuildOnLotAction>()
            .add_message::<ToggleSelectionModeEvent>();

        // Tokio runtime for native
        #[cfg(not(target_arch = "wasm32"))]
        {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            app.insert_resource(TokioHandle(rt.handle().clone()));
            std::mem::forget(rt);
        }
        // stub handle for WASM
        #[cfg(target_arch = "wasm32")]
        app.insert_resource(TokioHandle);

        // Tile queue
        app.insert_resource(TileQueue(Arc::new(Mutex::new(
            std::collections::VecDeque::new(),
        ))));

        // Startup
        app.add_systems(
            Startup,
            (
                setup_renderer_registry,
                setup_tile_source,
                start_lot_db_load,
                spawn_loading_screen,
                setup_mobile_ui_scale,
            ),
        );

        // Loading state
        app.add_systems(
            Update,
            poll_lot_db_load.run_if(in_state(AppState::Loading)),
        );
        app.add_systems(
            Update,
            poll_tile_source_load.run_if(resource_exists::<TileSourceReceiver>),
        );
        app.add_systems(OnExit(AppState::Loading), despawn_loading_screen);

        // Playing startup
        app.add_systems(
            OnEnter(AppState::Playing),
            (request_initial_tiles, spawn_hud, spawn_highlight_overlays),
        );

        // Playing update pipelines
        app.configure_sets(
            Update,
            (
                PlaySet::Input,
                PlaySet::Actions,
                PlaySet::Clear,
                PlaySet::Panels,
                PlaySet::Visuals,
            )
                .chain(),
        );

        app.configure_sets(
            Update,
            PlaySet::Input.after(cull_map_layers_system),
        );

        app.add_systems(
            Update,
            (
                (camera_controller_system, camera_controller_2d_system),
                camera_tile_streaming_system,
                handle_load_events_system,
                process_loaded_tiles_system,
                cull_map_layers_system,
            )
                .chain()
                .run_if(in_state(AppState::Playing)),
        );

        app.add_systems(
            PostUpdate,
            unload_tile_system.run_if(in_state(AppState::Playing)),
        );

        app.add_systems(
            Update,
            (
                toggle_selection_mode_system.in_set(PlaySet::Input),
                (hover_building_system, click_building_system)
                    .in_set(PlaySet::Input)
                    .after(toggle_selection_mode_system)
                    .run_if(resource_equals(SelectionMode::Single)),
                drag_selection_system
                    .in_set(PlaySet::Input)
                    .after(toggle_selection_mode_system)
                    .run_if(resource_equals(SelectionMode::Mass)),
                draw_selection_box_system
                    .in_set(PlaySet::Visuals)
                    .run_if(resource_changed::<DragState>),
                (
                    process_convert_actions_system,
                    process_build_actions_system,
                    advance_year_system,
                )
                    .in_set(PlaySet::Actions),
                clear_selection_system.in_set(PlaySet::Clear),
                (update_building_panel_system, hide_building_panel_system).in_set(PlaySet::Panels),
                (
                    sync_building_highlights_system,
                    update_hud_system,
                    update_toggle_button_system,
                )
                    .in_set(PlaySet::Visuals),
            )
                .run_if(in_state(AppState::Playing)),
        );

        app.add_systems(Update, toggle_render_mode);
        app.add_systems(
            OnEnter(RenderMode::Mode2D),
            (switch_to_2d, reset_overlay_entities_system),
        );
        app.add_systems(
            OnEnter(RenderMode::Mode3D),
            (switch_to_3d, reset_overlay_entities_system),
        );
    }
}

// Setup helpers

fn setup_tile_source(
    mut commands: Commands,
    plugin: Res<MapSimulationPlugin>,
    handle: Res<TokioHandle>,
) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    commands.insert_resource(TileSourceReceiver(rx));

    let url = plugin.pmtiles_url.clone();

    #[cfg(not(target_arch = "wasm32"))]
    let path = plugin.mbtiles_path.clone();
    spawn_task(
        async move {
            if crate::RUN_LOCAL {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let res = MbtilesTileSource::open(&path)
                        .await
                        .map(ArcTileSource::new)
                        .map_err(|e| format!("Failed to open local mbtiles '{}': {}", path, e));
                    let _ = tx.send(res);
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = tx.send(Err(
                        "Local MBTiles loading is not supported on WASM".to_owned(),
                    ));
                }
            } else {
                let res = PmTilesTileSource::new(url)
                    .await
                    .map(ArcTileSource::new)
                    .map_err(|e| format!("Failed to initialize PMTiles source: {e}"));
                let _ = tx.send(res);
            }
        },
        Some(&handle),
    );
}

fn poll_tile_source_load(
    mut commands: Commands,
    mut receiver: Option<ResMut<TileSourceReceiver>>,
    mut config: ResMut<MapConfig>,
    mut stream_dirty: ResMut<TileStreamDirty>,
) {
    let Some(ref mut rx) = receiver else {
        return;
    };
    use tokio::sync::oneshot::error::TryRecvError;
    match rx.0.try_recv() {
        Ok(Ok(source)) => {
            let (raw_min, raw_max) = source.0.zoom_bounds();
            let clamped_min = raw_min.max(MIN_STREAM_ZOOM).min(config.zoom);
            let clamped_max = raw_max.max(clamped_min).min(config.zoom);
            config.source_min_zoom = clamped_min;
            config.source_max_zoom = clamped_max;
            info!(
                "Tile source zoom bounds: header={raw_min}..={raw_max}, active={clamped_min}..={clamped_max}"
            );
            commands.insert_resource(source);
            commands.remove_resource::<TileSourceReceiver>();
            stream_dirty.0 = true;
        }
        Ok(Err(e)) => {
            error!("{e}");
            commands.remove_resource::<TileSourceReceiver>();
        }
        Err(TryRecvError::Empty) => {}
        Err(e) => {
            error!("Tile source channel closed: {e}");
            commands.remove_resource::<TileSourceReceiver>();
        }
    }
}

fn setup_renderer_registry(mut registry: ResMut<RendererRegistry>) {
    use crate::renderer::{BuildingRenderer, FlatPolygonRenderer, LineRenderer, RailLineRenderer};
    registry.register("building", BuildingRenderer);
    for layer in [
        "transportation",
        "transportation_highway",
        "transportation_arterial",
        "transportation_local",
        "transportation_minor",
        "aeroway_runway",
    ] {
        registry.register(
            layer,
            LineRenderer {
                width_override: None,
            },
        );
    }
    registry.register("transportation_rail", RailLineRenderer);
    registry.register("ground", FlatPolygonRenderer);
    registry.register("water", FlatPolygonRenderer);
    registry.register("ocean", FlatPolygonRenderer);
    registry.register("landuse", FlatPolygonRenderer);
    registry.register("landcover", FlatPolygonRenderer);
    registry.register("park", FlatPolygonRenderer);
    registry.register("aeroway", FlatPolygonRenderer);
}

// Updates the top-center toggle button appearance only when RenderMode changes or knob spawns.
fn update_toggle_button_system(
    state: Res<State<RenderMode>>,
    track_q: Query<Entity, With<ToggleTrack>>,
    added_knobs: Query<(), Added<ToggleKnob>>,
    mut knob_q: Query<&mut Node, With<ToggleKnob>>,
) {
    if !state.is_changed() && added_knobs.is_empty() {
        return;
    }
    if track_q.is_empty() {
        return;
    }

    let is_2d = matches!(state.get(), RenderMode::Mode2D);
    for mut node in &mut knob_q {
        node.position_type = PositionType::Absolute;
        node.top = Val::Px(3.0);
        if is_2d {
            node.left = Val::Px(3.0);
            node.right = Val::Auto;
        } else {
            node.left = Val::Auto;
            node.right = Val::Px(3.0);
        }
    }
}

fn spawn_loading_screen(mut commands: Commands) {
    commands
        .spawn((
            Node {
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(16.0),
                ..default()
            },
            BackgroundColor(Color::srgba(0.04, 0.04, 0.10, 0.97)),
            LoadingScreen,
        ))
        .with_children(|p| {
            p.spawn((
                Text::new("NYC Housing Simulation"),
                TextFont {
                    font_size: FontSize::Px(28.0),
                    ..default()
                },
                TextColor(Color::WHITE),
            ));
            p.spawn((
                Text::new("Loading property data..."),
                TextFont {
                    font_size: FontSize::Px(16.0),
                    ..default()
                },
                TextColor(Color::srgb(0.55, 0.55, 0.65)),
            ));
        });
}

fn despawn_loading_screen(query: Query<Entity, With<LoadingScreen>>, mut commands: Commands) {
    for e in &query {
        commands.entity(e).despawn();
    }
}

fn toggle_render_mode(
    keyboard_input: Res<ButtonInput<KeyCode>>,
    state: Res<State<RenderMode>>,
    mut next_state: ResMut<NextState<RenderMode>>,
) {
    if keyboard_input.just_pressed(KeyCode::Tab) {
        next_state.set(match state.get() {
            RenderMode::Mode3D => RenderMode::Mode2D,
            RenderMode::Mode2D => RenderMode::Mode3D,
        });
    }
}

fn reset_tiles_for_mode_switch(
    commands: &mut Commands,
    lru: &mut TileLruCache,
    spatial_grid: &mut BuildingSpatialGrid,
    hover: &mut HoverState,
    drag: &mut DragState,
    stream_dirty: &mut TileStreamDirty,
) {
    for (_, root) in lru.clear_for_mode_switch() {
        commands.entity(root).despawn();
    }
    spatial_grid.clear();
    hover.hovered_bin = None;
    drag.start = None;
    drag.current = None;
    drag.preview_bins.clear();
    stream_dirty.0 = true;
}

fn switch_to_2d(
    camera3d_q: Query<Entity, With<MapCamera3d>>,
    mut commands: Commands,
    mut lru: ResMut<TileLruCache>,
    mut spatial_grid: ResMut<BuildingSpatialGrid>,
    mut hover: ResMut<HoverState>,
    mut drag: ResMut<DragState>,
    mut stream_dirty: ResMut<TileStreamDirty>,
    state: Res<CameraState>,
) {
    for e in &camera3d_q {
        commands.entity(e).despawn();
    }
    commands.spawn((
        Camera2d,
        Transform::from_xyz(state.target.x, -state.target.z, 0.0)
            .with_scale(Vec3::new(1.0 / 8.0, 1.0 / 8.0, 1.0))
            .with_rotation(Quat::from_rotation_z(state.angle_2d)),
        MapCamera2d,
    ));
    reset_tiles_for_mode_switch(
        &mut commands,
        &mut lru,
        &mut spatial_grid,
        &mut hover,
        &mut drag,
        &mut stream_dirty,
    );
}

fn switch_to_3d(
    camera2d_q: Query<Entity, With<MapCamera2d>>,
    mut commands: Commands,
    mut lru: ResMut<TileLruCache>,
    mut spatial_grid: ResMut<BuildingSpatialGrid>,
    mut hover: ResMut<HoverState>,
    mut drag: ResMut<DragState>,
    mut stream_dirty: ResMut<TileStreamDirty>,
    state: Res<CameraState>,
) {
    for e in &camera2d_q {
        commands.entity(e).despawn();
    }

    let offset = if state.orbit_offset_3d.length_squared() > 1.0 {
        state.orbit_offset_3d
    } else {
        Vec3::new(0.0, 180.0, 120.0)
    };
    let (fog_start, fog_end) = fog_bounds_for_distance(offset.length());
    commands.spawn((
        Camera3d::default(),
        Projection::Perspective(PerspectiveProjection {
            near: 0.25,
            far: 4000.0,
            ..default()
        }),
        Transform::from_translation(state.target + offset).looking_at(state.target, Vec3::Y),
        DistanceFog {
            color: Color::srgb(0.08, 0.09, 0.12),
            falloff: FogFalloff::Linear {
                start: fog_start,
                end: fog_end,
            },
            ..default()
        },
        MapCamera3d,
    ));
    reset_tiles_for_mode_switch(
        &mut commands,
        &mut lru,
        &mut spatial_grid,
        &mut hover,
        &mut drag,
        &mut stream_dirty,
    );
}

fn setup_mobile_ui_scale(mut ui_scale: ResMut<UiScale>) {
    #[allow(unused_assignments, unused_mut)]
    let mut is_mobile = false;

    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        is_mobile = true;
    }

    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            if let Ok(navigator) = window.navigator().user_agent() {
                let user_agent = navigator.to_lowercase();
                if user_agent.contains("mobi")
                    || user_agent.contains("android")
                    || user_agent.contains("iphone")
                {
                    is_mobile = true;
                }
            }
        }
    }

    if is_mobile {
        ui_scale.0 = 0.72;
    }
}
