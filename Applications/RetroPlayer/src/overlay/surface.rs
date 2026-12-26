use crate::configuration::{LyricsLayerConfig, OverlayPosition};
use crate::theme::OverlayThemeColors;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl OverlayRect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DisplayMetrics {
    pub full_rect: OverlayRect,
    pub work_rect: OverlayRect,
    pub dpi_scale: f32,
}

pub trait WakeupHandle: Send + Sync {
    fn wake(&self);
}

pub trait OverlaySurface {
    fn display_metrics(&self, avoid_taskbar: bool) -> DisplayMetrics;
    fn present(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        premul_rgba: &[u8],
    ) -> anyhow::Result<()>;
    fn hide(&mut self) -> anyhow::Result<()>;
    fn step(&mut self, wait_ms: u32) -> bool;
    fn wakeup_handle(&self) -> Box<dyn WakeupHandle>;
    fn os_theme_colors(&mut self) -> Option<OverlayThemeColors> {
        None
    }
    fn take_theme_changed(&mut self) -> bool {
        false
    }
}

pub fn apply_tray_protrusion(full: OverlayRect, tray: OverlayRect) -> OverlayRect {
    let mut work = full;
    let ix_left = full.left.max(tray.left);
    let ix_top = full.top.max(tray.top);
    let ix_right = full.right.min(tray.right);
    let ix_bottom = full.bottom.min(tray.bottom);
    if ix_right <= ix_left || ix_bottom <= ix_top {
        return work;
    }

    let ix_w = ix_right - ix_left;
    let ix_h = ix_bottom - ix_top;
    const THRESHOLD: i32 = 4;

    if ix_w > ix_h {
        if ix_bottom >= full.bottom - 2 && ix_h > THRESHOLD {
            work.bottom = work.bottom.min(ix_top);
        } else if ix_top <= full.top + 2 && ix_h > THRESHOLD {
            work.top = work.top.max(ix_bottom);
        }
    } else if ix_right >= full.right - 2 && ix_w > THRESHOLD {
        work.right = work.right.min(ix_left);
    } else if ix_left <= full.left + 2 && ix_w > THRESHOLD {
        work.left = work.left.max(ix_right);
    }
    work
}

pub fn compute_anchor_xy(
    metrics: &DisplayMetrics,
    box_w: u32,
    box_h: u32,
    layer: &LyricsLayerConfig,
    avoid_taskbar: bool,
) -> (i32, i32) {
    let area = if avoid_taskbar {
        metrics.work_rect
    } else {
        metrics.full_rect
    };
    let scale = metrics.dpi_scale.max(1.0);
    let mx = (layer.margin_x as f32 * scale).round() as i32;
    let my = (layer.margin_y as f32 * scale).round() as i32;
    let bw = box_w as i32;
    let bh = box_h as i32;

    let x = match layer.position {
        OverlayPosition::TopLeft | OverlayPosition::BottomLeft => area.left + mx,
        OverlayPosition::TopCenter | OverlayPosition::Center | OverlayPosition::BottomCenter => {
            area.left + (area.width() - bw) / 2
        }
        OverlayPosition::TopRight | OverlayPosition::BottomRight => area.right - mx - bw,
    };

    let y = match layer.position {
        OverlayPosition::TopLeft | OverlayPosition::TopCenter | OverlayPosition::TopRight => {
            area.top + my
        }
        OverlayPosition::Center => area.top + (area.height() - bh) / 2,
        OverlayPosition::BottomLeft
        | OverlayPosition::BottomCenter
        | OverlayPosition::BottomRight => area.bottom - my - bh,
    };

    (x, y)
}

#[allow(dead_code)]
pub struct NoopWakeup;
impl WakeupHandle for NoopWakeup {
    fn wake(&self) {}
}

#[allow(dead_code)]
pub struct NoopSurface;
impl OverlaySurface for NoopSurface {
    fn display_metrics(&self, _avoid_taskbar: bool) -> DisplayMetrics {
        let full = OverlayRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        DisplayMetrics {
            full_rect: full,
            work_rect: full,
            dpi_scale: 1.0,
        }
    }
    fn present(
        &mut self,
        _x: i32,
        _y: i32,
        _w: u32,
        _h: u32,
        _rgba: &[u8],
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn hide(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn step(&mut self, _wait_ms: u32) -> bool {
        false
    }
    fn wakeup_handle(&self) -> Box<dyn WakeupHandle> {
        Box::new(NoopWakeup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::{LyricsLayerConfig, OverlayPosition};

    #[test]
    fn test_compute_anchor_xy_and_taskbar_protrusion() {
        let full = OverlayRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work = OverlayRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let metrics = DisplayMetrics {
            full_rect: full,
            work_rect: work,
            dpi_scale: 1.0,
        };

        let mut layer = LyricsLayerConfig::default();
        layer.position = OverlayPosition::BottomCenter;
        layer.margin_x = 32;
        layer.margin_y = 48;

        let (x, y_work) = compute_anchor_xy(&metrics, 640, 140, &layer, true);
        assert_eq!(x, (1920 - 640) / 2);
        assert_eq!(y_work, 1032 - 48 - 140);

        let (_, y_full) = compute_anchor_xy(&metrics, 640, 140, &layer, false);
        assert_eq!(y_full, 1080 - 48 - 140);

        let popped = apply_tray_protrusion(
            full,
            OverlayRect {
                left: 0,
                top: 1032,
                right: 1920,
                bottom: 1080,
            },
        );
        assert_eq!(popped.bottom, 1032);

        let hidden = apply_tray_protrusion(
            full,
            OverlayRect {
                left: 0,
                top: 1078,
                right: 1920,
                bottom: 1082,
            },
        );
        assert_eq!(hidden.bottom, 1080);
    }
}
