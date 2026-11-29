//! Per-layer visual styling, colors, and line widths for the PBR renderer.

use bevy::pbr::StandardMaterial;
use bevy::prelude::*;

// Style descriptor

pub struct LayerStyle {
    pub color: Color,
    pub roughness: f32,
    pub metallic: f32,
    pub double_sided: bool,
    pub unlit: bool,
    pub emissive: LinearRgba,
}

impl Default for LayerStyle {
    fn default() -> Self {
        Self {
            color: Color::srgb(0.55, 0.55, 0.55),
            roughness: 0.9,
            metallic: 0.0,
            double_sided: true, // visible from both sides which is good for flat quads
            unlit: false,
            emissive: LinearRgba::BLACK,
        }
    }
}

impl LayerStyle {
    pub fn into_material(self) -> StandardMaterial {
        StandardMaterial {
            base_color: self.color,
            perceptual_roughness: self.roughness,
            metallic: self.metallic,
            double_sided: self.double_sided,
            cull_mode: if self.double_sided {
                None
            } else {
                Some(bevy::render::render_resource::Face::Back)
            },
            unlit: self.unlit,
            emissive: self.emissive,
            ..default()
        }
    }
}

// Per-layer lookup

/// Returns a visually distinct style per OpenMapTiles layer name.
pub fn layer_style(layer: &str) -> LayerStyle {
    match layer {
        // Base ground (easy to tweak globally from here)
        "ground" => LayerStyle {
            color: Color::srgb(0.11, 0.12, 0.15),
            roughness: 1.0,
            ..default()
        },

        // Ground cover
        "landcover" => LayerStyle {
            color: Color::srgb(0.24, 0.44, 0.22), // muted green beneath parks
            roughness: 1.0,
            ..default()
        },
        "landuse" => LayerStyle {
            color: Color::srgb(0.18, 0.22, 0.20), // subtle urban parcel fill
            roughness: 1.0,
            ..default()
        },
        "park" | "nature" => LayerStyle {
            color: Color::srgb(0.24, 0.62, 0.22), // park green
            roughness: 1.0,
            ..default()
        },

        // Water
        "water" | "ocean" | "water_name" => LayerStyle {
            color: Color::srgb(0.38, 0.68, 0.92), // harbor & river blue
            roughness: 0.1,
            metallic: 0.0,
            ..default()
        },

        // Buildings
        "building" => LayerStyle {
            color: Color::srgb(0.88, 0.78, 0.60), // tan or sand color
            roughness: 0.85,
            double_sided: false,
            ..default()
        },

        // Hierarchical Google Maps road tiers
        "transportation_highway" => LayerStyle {
            color: Color::srgb(0.86, 0.88, 0.92), // crisp trunk highlight
            roughness: 0.90,
            double_sided: false,
            ..default()
        },
        "transportation_arterial" | "transportation" => LayerStyle {
            color: Color::srgb(0.64, 0.66, 0.70), // secondary / tertiary avenues
            roughness: 0.95,
            double_sided: false,
            ..default()
        },
        "transportation_local" => LayerStyle {
            color: Color::srgb(0.45, 0.47, 0.51), // residential street grid
            roughness: 0.95,
            double_sided: false,
            ..default()
        },
        "transportation_minor" | "transportation_name" => LayerStyle {
            color: Color::srgb(0.32, 0.34, 0.38), // alleys, footpaths, service lanes
            roughness: 0.95,
            double_sided: false,
            ..default()
        },

        // Rail, subway, commuter train, etc.
        "transportation_rail" => LayerStyle {
            color: Color::srgb(0.55, 0.56, 0.64),
            roughness: 0.60,
            metallic: 0.30,
            double_sided: false,
            ..default()
        },

        // Administrative
        "boundary" => LayerStyle {
            color: Color::srgb(0.90, 0.20, 0.20), // bright red
            roughness: 0.8,
            ..default()
        },

        // Aeroway
        "aeroway" => LayerStyle {
            color: Color::srgb(0.36, 0.38, 0.42),
            roughness: 0.9,
            ..default()
        },
        "aeroway_runway" => LayerStyle {
            color: Color::srgb(0.54, 0.56, 0.60),
            roughness: 0.95,
            ..default()
        },

        // POI / labels
        "poi" | "place" | "housenumber" => LayerStyle {
            color: Color::srgb(0.95, 0.75, 0.10), // bright amber
            roughness: 0.5,
            metallic: 0.2,
            ..default()
        },

        _ => LayerStyle::default(),
    }
}

pub fn road_class_width(class: &str, tile_scale: f32) -> f32 {
    let mvt_width: f32 = match class {
        "motorway" => 30.0,
        "trunk" => 24.0,
        "primary" => 20.0,
        "secondary" => 15.0,
        "tertiary" | "busway" | "bus_guideway" => 11.0,
        "minor" | "residential" | "unclassified" | "living_street" | "road" => 8.0,
        "minor_construction" | "primary_construction" | "secondary_construction"
        | "tertiary_construction" | "service" | "pier" | "bridge" => 5.5,
        "track" | "path" | "footway" | "cycleway" | "pedestrian" | "steps" | "bridleway" => 3.0,
        "rail" | "transit" => 5.0,
        "runway" => 35.0,
        "taxiway" => 18.0,
        _ => 7.0,
    };
    mvt_width * tile_scale
}
