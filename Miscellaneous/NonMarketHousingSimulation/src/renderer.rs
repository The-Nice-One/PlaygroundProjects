//! Feature renderers for buildings, lines, polygons, and off-thread tile meshing.

use std::collections::HashMap;
use std::sync::Arc;

use bevy::asset::RenderAssetUsages;
use bevy::prelude::*;

use crate::building_colors::tier_srgb_color;
use crate::components::{OwnershipTier, TileCoord};
use crate::lot_database::BinTiers;
use crate::mesher::{
    EarcutScratch, MeshData, append_geometry_to_mesh, append_geometry_to_mesh_2d,
    append_tile_ground_quad,
};
use crate::plugin::{MapConfig, RenderMode};
use crate::spatial_grid::{BuildingEntry, BuildingSpatialGrid, TileSpatialGrid};
use crate::style::road_class_width;
use crate::types::ParsedFeature;

/// Returns true for rail-based transport classes.
pub fn is_rail_class(class: &str) -> bool {
    matches!(
        class,
        "rail"
            | "subway"
            | "narrow_gauge"
            | "tram"
            | "monorail"
            | "funicular"
            | "light_rail"
            | "transit"
            | "metro"
            | "railway"
    )
}

/// Returns true for ferry and boat-way transport classes.
pub fn is_ferry_class(class: &str) -> bool {
    class == "ferry"
}

// Feature renderer trait

pub trait FeatureRenderer: Send + Sync {
    fn append_feature(
        &self,
        feature: &ParsedFeature,
        layer: &str,
        coord: TileCoord,
        config: &MapConfig,
        mode: &RenderMode,
        color: [f32; 4],
        scratch: &mut EarcutScratch,
        out: &mut MeshData,
    ) -> bool;

    fn material_key(&self) -> &'static str;
}

// Concrete renderers

pub struct BuildingRenderer;

impl FeatureRenderer for BuildingRenderer {
    fn material_key(&self) -> &'static str {
        "building"
    }

    fn append_feature(
        &self,
        feature: &ParsedFeature,
        _layer: &str,
        coord: TileCoord,
        config: &MapConfig,
        mode: &RenderMode,
        color: [f32; 4],
        scratch: &mut EarcutScratch,
        out: &mut MeshData,
    ) -> bool {
        let scale = config.tile_scale_for_zoom(coord.z);
        let hs = config.height_scale;
        if *mode == RenderMode::Mode2D {
            append_geometry_to_mesh_2d(&feature.geometry, scale, 0.0, 0.0, color, scratch, out)
        } else {
            let render_min = feature.prop_f32("render_min_height").unwrap_or(0.0) * hs;
            let render_top = feature.prop_f32("render_height").unwrap_or(3.66) * hs;
            let bot = config.ground_y + render_min;
            let top = (config.ground_y + render_top).max(bot + 0.5 * hs);
            append_geometry_to_mesh(
                &feature.geometry,
                scale,
                bot,
                Some(top),
                0.0,
                color,
                scratch,
                out,
            )
        }
    }
}

pub struct FlatPolygonRenderer;

impl FeatureRenderer for FlatPolygonRenderer {
    fn material_key(&self) -> &'static str {
        "flat"
    }

    fn append_feature(
        &self,
        feature: &ParsedFeature,
        _layer: &str,
        coord: TileCoord,
        config: &MapConfig,
        mode: &RenderMode,
        color: [f32; 4],
        scratch: &mut EarcutScratch,
        out: &mut MeshData,
    ) -> bool {
        // Z/Y offset is applied at the entity Transform level in loader.rs.
        let scale = config.tile_scale_for_zoom(coord.z);
        if *mode == RenderMode::Mode2D {
            append_geometry_to_mesh_2d(&feature.geometry, scale, 0.0, 0.0, color, scratch, out)
        } else {
            append_geometry_to_mesh(
                &feature.geometry,
                scale,
                config.ground_y,
                None,
                0.0,
                color,
                scratch,
                out,
            )
        }
    }
}

pub struct LineRenderer {
    pub width_override: Option<f32>,
}

impl FeatureRenderer for LineRenderer {
    fn material_key(&self) -> &'static str {
        "line"
    }

    fn append_feature(
        &self,
        feature: &ParsedFeature,
        _layer: &str,
        coord: TileCoord,
        config: &MapConfig,
        mode: &RenderMode,
        color: [f32; 4],
        scratch: &mut EarcutScratch,
        out: &mut MeshData,
    ) -> bool {
        let class = feature.prop_str("class").unwrap_or("residential");
        let brunnel = feature.prop_str("brunnel").unwrap_or("");

        if is_ferry_class(class) || is_rail_class(class) || brunnel == "tunnel" {
            return false;
        }

        let scale = config.tile_scale_for_zoom(coord.z);
        let width = self
            .width_override
            .map(|w| w * (scale / config.tile_scale.max(1e-6)))
            .unwrap_or_else(|| road_class_width(class, scale));
        if *mode == RenderMode::Mode2D {
            append_geometry_to_mesh_2d(&feature.geometry, scale, 0.0, width, color, scratch, out)
        } else {
            append_geometry_to_mesh(
                &feature.geometry,
                scale,
                config.ground_y + 0.01,
                None,
                width,
                color,
                scratch,
                out,
            )
        }
    }
}

/// Renders above-ground subway, commuter rail, tram, and light-rail lines.
/// Tunnel segments and ferry routes are always skipped.
pub struct RailLineRenderer;

impl FeatureRenderer for RailLineRenderer {
    fn material_key(&self) -> &'static str {
        "rail_line"
    }

    fn append_feature(
        &self,
        feature: &ParsedFeature,
        _layer: &str,
        coord: TileCoord,
        config: &MapConfig,
        mode: &RenderMode,
        color: [f32; 4],
        scratch: &mut EarcutScratch,
        out: &mut MeshData,
    ) -> bool {
        let class = feature.prop_str("class").unwrap_or("");
        let brunnel = feature.prop_str("brunnel").unwrap_or("");

        if !is_rail_class(class) || is_ferry_class(class) || brunnel == "tunnel" {
            return false;
        }

        let scale = config.tile_scale_for_zoom(coord.z);
        let width = road_class_width("rail", scale);
        if *mode == RenderMode::Mode2D {
            append_geometry_to_mesh_2d(&feature.geometry, scale, 0.0, width, color, scratch, out)
        } else {
            // Slight y-lift so rail sits just above road surfaces in 3D without z-fighting.
            append_geometry_to_mesh(
                &feature.geometry,
                scale,
                config.ground_y + 0.02,
                None,
                width,
                color,
                scratch,
                out,
            )
        }
    }
}

// Registry

#[derive(Resource, Default)]
pub struct RendererRegistry {
    renderers: HashMap<String, Arc<dyn FeatureRenderer>>,
    default: Option<Arc<dyn FeatureRenderer>>,
}

impl RendererRegistry {
    pub fn register(&mut self, layer: impl Into<String>, r: impl FeatureRenderer + 'static) {
        self.renderers.insert(layer.into(), Arc::new(r));
    }

    pub fn snapshot(
        &self,
        config: MapConfig,
        bin_tiers: BinTiers,
        mode: RenderMode,
    ) -> RendererSnapshot {
        RendererSnapshot {
            renderers: self.renderers.clone(),
            default: self.default.clone(),
            config,
            bin_tiers,
            mode,
        }
    }
}

// Snapshot

#[derive(Clone)]
pub struct RendererSnapshot {
    renderers: HashMap<String, Arc<dyn FeatureRenderer>>,
    default: Option<Arc<dyn FeatureRenderer>>,
    pub config: MapConfig,
    pub bin_tiers: BinTiers,
    pub mode: RenderMode,
}

impl RendererSnapshot {
    fn get_renderer(&self, layer: &str) -> Option<&Arc<dyn FeatureRenderer>> {
        self.renderers.get(layer).or(self.default.as_ref())
    }

    /// Returns true if an MVT layer name has any active renderer and should be decoded.
    pub fn wants_layer(&self, layer: &str) -> bool {
        if layer == "waterway" {
            return false;
        }
        matches!(layer, "building" | "aeroway" | "transportation" | "ocean")
            || self.get_renderer(layer).is_some()
    }

    /// Builds a per-tile ground base quad sized for `coord.z` so land tiles have a
    /// continuous surface underneath roads, parks, water, and buildings.
    pub fn build_ground_layer(&self, coord: TileCoord) -> Mesh {
        let is_2d = self.mode == RenderMode::Mode2D;
        let scale = self.config.tile_scale_for_zoom(coord.z);
        let plane = if is_2d { 0.0 } else { self.config.ground_y - 0.02 };
        let color = if is_2d {
            crate::style::layer_style("ground")
                .color
                .to_linear()
                .to_f32_array()
        } else {
            [1.0, 1.0, 1.0, 1.0]
        };
        let mut md = MeshData::default();
        append_tile_ground_quad(scale, plane, color, is_2d, &mut md);
        md.into_bevy_mesh(is_2d, RenderAssetUsages::RENDER_WORLD, is_2d)
    }

    /// Merge all features in `features` of a non-building layer into a single GPU `Mesh`.
    pub fn build_layer_refs(
        &self,
        layer: &str,
        features: &[&ParsedFeature],
        coord: TileCoord,
        scratch: &mut EarcutScratch,
    ) -> Option<(Mesh, String)> {
        if layer == "waterway" || features.is_empty() {
            return None;
        }

        let effective_layer = if layer == "ocean" { "water" } else { layer };
        let renderer = self
            .get_renderer(effective_layer)
            .or_else(|| {
                effective_layer
                    .starts_with("transportation_")
                    .then(|| self.get_renderer("transportation"))
                    .flatten()
            })?;
        let is_2d = self.mode == RenderMode::Mode2D;

        let color = if is_2d {
            crate::style::layer_style(effective_layer)
                .color
                .to_linear()
                .to_f32_array()
        } else {
            [1.0, 1.0, 1.0, 1.0]
        };

        let mat_key = format!("{effective_layer}_{}", renderer.material_key());

        let mut combined = MeshData::default();
        for feature in features {
            renderer.append_feature(
                feature,
                layer,
                coord,
                &self.config,
                &self.mode,
                color,
                scratch,
                &mut combined,
            );
        }
        if combined.is_empty() {
            return None;
        }

        // Only 2D meshes read vertex colors on non-building layers; 3D uses StandardMaterial base_color.
        let mesh = combined.into_bevy_mesh(is_2d, RenderAssetUsages::RENDER_WORLD, is_2d);
        Some((mesh, mat_key))
    }

    /// Merge ALL buildings in the tile into a single unified vertex-colored `Mesh`,
    /// while indexing interactive `LotDatabase` buildings into an off-thread `TileSpatialGrid`.
    pub fn build_building_layer_unified(
        &self,
        features: &[ParsedFeature],
        coord: TileCoord,
        scratch: &mut EarcutScratch,
    ) -> (Option<Mesh>, TileSpatialGrid) {
        let is_2d = self.mode == RenderMode::Mode2D;
        let tile_origin =
            BuildingSpatialGrid::tile_origin_for_mode(&self.config, coord, self.mode.clone());

        let Some(renderer) = self.get_renderer("building") else {
            return (
                None,
                TileSpatialGrid::build(coord, tile_origin, is_2d, Vec::new()),
            );
        };

        let mut combined = MeshData::default();
        let mut entries: Vec<BuildingEntry> = Vec::new();

        for feature in features {
            let bin = feature
                .prop_str("bin")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);

            let db_tier = if bin > 0 {
                self.bin_tiers.tier_for(bin)
            } else {
                None
            };
            let tier = db_tier.unwrap_or(OwnershipTier::MARKET);
            let color = tier_srgb_color(tier).to_linear().to_f32_array();

            let vert_start = combined.positions.len() as u32;
            let index_start = combined.indices.len() as u32;

            let added = renderer.append_feature(
                feature,
                "building",
                coord,
                &self.config,
                &self.mode,
                color,
                scratch,
                &mut combined,
            );
            if !added {
                continue;
            }

            let vert_end = combined.positions.len() as u32;
            let index_end = combined.indices.len() as u32;

            // Only buildings present in LotDatabase can be inspected, converted, or built on.
            if db_tier.is_some() {
                if let Some((min, max)) =
                    slice_aabb(&combined.positions[vert_start as usize..vert_end as usize])
                {
                    entries.push(BuildingEntry {
                        bin,
                        min,
                        max,
                        center: (min + max) * 0.5,
                        vert_start,
                        vert_end,
                        index_start,
                        index_end,
                    });
                }
            }
        }

        let mesh = if combined.is_empty() {
            None
        } else {
            Some(combined.into_bevy_mesh(
                true,
                RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
                true,
            ))
        };

        let grid = TileSpatialGrid::build(coord, tile_origin, is_2d, entries);
        (mesh, grid)
    }
}

fn slice_aabb(positions: &[[f32; 3]]) -> Option<(Vec3, Vec3)> {
    if positions.is_empty() {
        return None;
    }

    let mut min = Vec3::splat(f32::MAX);
    let mut max = Vec3::splat(f32::MIN);
    for &[x, y, z] in positions {
        min = min.min(Vec3::new(x, y, z));
        max = max.max(Vec3::new(x, y, z));
    }
    Some((min, max))
}
