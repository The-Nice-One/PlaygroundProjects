use retro_engine::Color;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayThemeColors {
    pub primary: [u8; 4],
    pub secondary: [u8; 4],
    pub accent: [u8; 4],
    #[serde(default = "default_card_bg")]
    pub card_bg: [u8; 4],
    #[serde(default = "default_card_border")]
    pub card_border: [u8; 4],
    #[serde(default = "default_text_shadow")]
    pub text_shadow: [u8; 4],
}

fn default_card_bg() -> [u8; 4] {
    [14, 16, 24, 255]
}

fn default_card_border() -> [u8; 4] {
    [0, 0, 0, 0]
}

fn default_text_shadow() -> [u8; 4] {
    [0, 0, 0, 255]
}

fn relative_luma(rgb: [u8; 4]) -> f32 {
    0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32
}

fn adjust_accent_for_surface(accent: [u8; 4], is_light: bool) -> [u8; 4] {
    let luma = relative_luma(accent);
    if is_light {
        const MAX_LIGHT_LUMA: f32 = 135.0;
        if luma > MAX_LIGHT_LUMA && luma > 0.0 {
            let k = MAX_LIGHT_LUMA / luma;
            return [
                (accent[0] as f32 * k).round() as u8,
                (accent[1] as f32 * k).round() as u8,
                (accent[2] as f32 * k).round() as u8,
                255,
            ];
        }
    } else {
        const MIN_DARK_LUMA: f32 = 115.0;
        if luma < MIN_DARK_LUMA {
            let t = if luma < 1.0 {
                0.55
            } else {
                ((MIN_DARK_LUMA - luma) / (255.0 - luma)).clamp(0.0, 0.75)
            };
            return [
                (accent[0] as f32 + (255.0 - accent[0] as f32) * t).round() as u8,
                (accent[1] as f32 + (255.0 - accent[1] as f32) * t).round() as u8,
                (accent[2] as f32 + (255.0 - accent[2] as f32) * t).round() as u8,
                255,
            ];
        }
    }
    [accent[0], accent[1], accent[2], 255]
}

pub fn color_to_rgba(color: Color) -> [u8; 4] {
    match color {
        Color::Reset | Color::White => [245, 245, 245, 255],
        Color::Grey => [200, 204, 214, 255],
        Color::Red => [245, 100, 105, 255],
        Color::Green => [100, 220, 140, 255],
        Color::Yellow => [245, 210, 95, 255],
        Color::Blue => [90, 165, 255, 255],
        Color::Magenta => [220, 120, 245, 255],
        Color::Cyan => [90, 220, 235, 255],
        Color::Black => [32, 34, 42, 255],
        Color::DarkGrey => [140, 146, 160, 255],
        Color::DarkRed => [195, 65, 70, 255],
        Color::DarkGreen => [65, 165, 100, 255],
        Color::DarkYellow => [200, 160, 60, 255],
        Color::DarkBlue => [75, 125, 220, 255],
        Color::DarkMagenta => [175, 85, 200, 255],
        Color::DarkCyan => [65, 175, 190, 255],
        _ => [245, 245, 245, 255],
    }
}

impl Default for OverlayThemeColors {
    fn default() -> Self {
        Self {
            primary: [245, 245, 245, 255],
            secondary: [185, 190, 200, 255],
            accent: [90, 165, 255, 255],
            card_bg: default_card_bg(),
            card_border: default_card_border(),
            text_shadow: default_text_shadow(),
        }
    }
}

impl OverlayThemeColors {
    pub fn from_theme(theme: &crate::configuration::Theme) -> Self {
        let primary = color_to_rgba(theme.primary);
        let accent = color_to_rgba(theme.accent);
        let raw_secondary = color_to_rgba(theme.secondary);
        let secondary = if matches!(theme.secondary, Color::Black | Color::DarkGrey) {
            [
                ((primary[0] as u16 * 3 + 120) / 4) as u8,
                ((primary[1] as u16 * 3 + 120) / 4) as u8,
                ((primary[2] as u16 * 3 + 120) / 4) as u8,
                255,
            ]
        } else {
            raw_secondary
        };

        Self {
            primary,
            secondary,
            accent,
            card_bg: default_card_bg(),
            card_border: default_card_border(),
            text_shadow: default_text_shadow(),
        }
    }

    pub fn from_os(is_light: bool, accent_rgba: [u8; 4]) -> Self {
        let accent = adjust_accent_for_surface(accent_rgba, is_light);
        if is_light {
            Self {
                primary: [24, 25, 30, 255],
                secondary: [92, 98, 110, 255],
                accent,
                card_bg: [248, 249, 252, 255],
                card_border: [0, 0, 0, 34],
                text_shadow: [255, 255, 255, 220],
            }
        } else {
            Self {
                primary: [243, 244, 248, 255],
                secondary: [176, 182, 194, 255],
                accent,
                card_bg: [28, 28, 32, 255],
                card_border: [255, 255, 255, 36],
                text_shadow: default_text_shadow(),
            }
        }
    }
}

#[macro_export]
macro_rules! theme {
    () => {
        $crate::configuration!().theme
    };
}

pub fn color_from_string(color: String) -> Color {
    match color.as_str() {
        "default" => Color::Reset,
        "white" => Color::White,
        "grey" => Color::Grey,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "black" => Color::Black,
        "dark-grey" => Color::DarkGrey,
        "dark-red" => Color::DarkRed,
        "dark-green" => Color::DarkGreen,
        "dark-yellow" => Color::DarkYellow,
        "dark-blue" => Color::DarkBlue,
        "dark-magenta" => Color::DarkMagenta,
        "dark-cyan" => Color::DarkCyan,
        _ => Color::Reset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::Theme;

    #[test]
    fn test_color_to_rgba_and_overlay_theme_legibility() {
        assert_eq!(color_to_rgba(Color::Reset), [245, 245, 245, 255]);
        assert_eq!(color_to_rgba(Color::Blue), [90, 165, 255, 255]);

        let dark_secondary_theme = Theme {
            primary: Color::Reset,
            secondary: Color::DarkGrey,
            accent: Color::Blue,
        };
        let colors = OverlayThemeColors::from_theme(&dark_secondary_theme);
        assert_eq!(colors.primary, [245, 245, 245, 255]);
        assert_eq!(colors.accent, [90, 165, 255, 255]);
        assert!(colors.secondary[0] >= 165 && colors.secondary[1] >= 165 && colors.secondary[2] >= 165);
        assert_eq!(colors.card_bg, [14, 16, 24, 255]);
        assert_eq!(colors.card_border, [0, 0, 0, 0]);
        assert_eq!(colors.text_shadow, [0, 0, 0, 255]);
    }

    #[test]
    fn test_overlay_theme_os_light_and_dark_contrast() {
        let dark_from_navy = OverlayThemeColors::from_os(false, [10, 20, 60, 255]);
        assert!(dark_from_navy.card_bg[0] < 45 && dark_from_navy.card_bg[2] < 45);
        assert!(dark_from_navy.card_border[0] > 200 && dark_from_navy.card_border[3] > 0);
        assert!(dark_from_navy.primary[0] > 220);
        assert_eq!(dark_from_navy.text_shadow, [0, 0, 0, 255]);
        // Very dark OS accent should be lifted so it remains legible on a dark card.
        assert!(dark_from_navy.accent[2] > 110);

        let light_from_yellow = OverlayThemeColors::from_os(true, [245, 240, 80, 255]);
        assert!(
            light_from_yellow.card_bg[0] > 235
                && light_from_yellow.card_bg[1] > 235
                && light_from_yellow.card_bg[2] > 235
        );
        assert!(light_from_yellow.card_border[0] < 30 && light_from_yellow.card_border[3] > 0);
        assert!(
            light_from_yellow.primary[0] < 40
                && light_from_yellow.primary[1] < 40
                && light_from_yellow.primary[2] < 40
        );
        assert!(light_from_yellow.secondary[0] < 130);
        assert!(light_from_yellow.text_shadow[0] > 200);
        // Pale yellow OS accent should be darkened for readable contrast on a light card.
        let light_luma = (light_from_yellow.accent[0] as u32 * 299
            + light_from_yellow.accent[1] as u32 * 587
            + light_from_yellow.accent[2] as u32 * 114)
            / 1000;
        assert!(light_luma < 145, "expected darkened accent, got luma {}", light_luma);
    }

    #[test]
    fn test_overlay_theme_colors_serde_legacy_defaults() {
        let legacy_json = r#"{"primary":[1,2,3,255],"secondary":[4,5,6,255],"accent":[7,8,9,255]}"#;
        let parsed: OverlayThemeColors = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.card_bg, [14, 16, 24, 255]);
        assert_eq!(parsed.card_border, [0, 0, 0, 0]);
        assert_eq!(parsed.text_shadow, [0, 0, 0, 255]);
    }
}
