//! Ownership-tier color palette and `StandardMaterial` / `ColorMaterial` builders.

use crate::components::OwnershipTier;
use bevy::color::Hsla;
use bevy::prelude::*;

// Material cache keys

pub const MAT_BUILDING_UNIFIED: &str = "building_unified";
pub const MAT_HIGHLIGHT_HOVER: &str = "building_highlight_hover";
pub const MAT_HIGHLIGHT_SELECT: &str = "building_highlight_select";
pub const MAT_HIGHLIGHT_MASS: &str = "building_highlight_mass";

// sRGB tier colors

/// sRGB `Color` for the building's visual material of a given ownership tier.
pub fn tier_srgb_color(tier: u8) -> Color {
    match tier {
        OwnershipTier::CITY => Color::srgb(0.85, 0.28, 0.18), // terracotta
        OwnershipTier::AUTHORITY => Color::srgb(0.90, 0.40, 0.10), // deep orange for NYCHA
        OwnershipTier::EXEMPT_RES => Color::srgb(0.82, 0.66, 0.08), // gold for HDFC
        OwnershipTier::KEYWORD => Color::srgb(0.58, 0.28, 0.82), // violet for Mitchell-Lama
        OwnershipTier::PARKING => Color::srgb(0.18, 0.72, 0.32), // green for buildable parking
        OwnershipTier::CONVERTED => Color::srgb(0.0, 0.8, 1.0), // cyan
        OwnershipTier::CONSTRUCTION => Color::srgb(1.0, 0.5, 0.0), // orange
        _ => Color::srgb(0.88, 0.78, 0.60),                   // warm sand (market)
    }
}

/// Returns a boosted highlight `Color` for hover or selection overlays.
/// 2D uses an additive lightness lift so light sand market buildings stand out clearly
/// without PBR emissive glow; edit the lift values here to tune contrast.
pub fn highlight_color(base: Color, is_selected: bool) -> Color {
    let mut hsla: Hsla = base.into();
    hsla.saturation = (hsla.saturation * 1.55).min(1.0);
    let l_bump = if is_selected { 1.3 } else { 1.15 };
    hsla.lightness = (hsla.lightness * l_bump).min(1.0);
    hsla.into()
}

/// Higher-contrast unlit 2D variant so pale buildings pop noticeably over tile layers.
pub fn highlight_color_2d(base: Color, is_selected: bool) -> Color {
    let mut hsla: Hsla = base.into();
    hsla.saturation = (hsla.saturation * 1.65).min(1.0);
    let l_add = if is_selected { 0.24 } else { 0.16 };
    hsla.lightness = (hsla.lightness + l_add).clamp(0.0, 0.96);
    hsla.into()
}

/// sRGB color used in UI badges and the map legend.
pub fn tier_ui_color(tier: u8) -> Color {
    tier_srgb_color(tier)
}

/// Label for each ownership tier.
pub fn tier_label(tier: u8) -> &'static str {
    match tier {
        OwnershipTier::CITY => "City-Owned",
        OwnershipTier::AUTHORITY => "Public Authority (NYCHA)",
        OwnershipTier::EXEMPT_RES => "Exempt Residential (HDFC)",
        OwnershipTier::KEYWORD => "Regulated (Mitchell-Lama)",
        OwnershipTier::PARKING => "Parking / Garage",
        OwnershipTier::CONVERTED => "City Acquired (Player)",
        OwnershipTier::CONSTRUCTION => "Under Construction",
        _ => "Market Rate",
    }
}

// Material builders

/// Single vertex-color material for all unified per-tile buildings.
pub fn unified_building_material() -> StandardMaterial {
    StandardMaterial {
        base_color: Color::WHITE,
        perceptual_roughness: 0.85,
        metallic: 0.0,
        double_sided: false,
        cull_mode: Some(bevy::render::render_resource::Face::Back),
        ..default()
    }
}

/// Highlight 3D material for hovered, selected, or mass-dragged overlays.
pub fn highlight_material_3d(base: Color, is_selected: bool) -> StandardMaterial {
    let col = highlight_color(base, is_selected);
    let lin = col.to_linear();
    StandardMaterial {
        base_color: col,
        emissive: LinearRgba::new(lin.red * 0.25, lin.green * 0.25, lin.blue * 0.25, 1.0),
        perceptual_roughness: 0.65,
        metallic: 0.0,
        double_sided: false,
        cull_mode: Some(bevy::render::render_resource::Face::Back),
        ..default()
    }
}

/// Highlight 2D material for hovered, selected, or mass-dragged overlays.
/// Uses `AlphaMode2d::Blend` (the default) so `Transparent2d` depth-sorts overlays
/// by `Transform.translation.z` cleanly above `z = 6.0` buildings.
pub fn highlight_material_2d(base: Color, is_selected: bool) -> ColorMaterial {
    ColorMaterial {
        color: highlight_color_2d(base, is_selected),
        ..default()
    }
}
