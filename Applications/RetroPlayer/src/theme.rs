use retro_engine::Color;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayThemeColors {
    pub primary: [u8; 4],
    pub secondary: [u8; 4],
    pub accent: [u8; 4],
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
    }
}
