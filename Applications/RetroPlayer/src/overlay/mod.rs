use crate::configuration::{LyricsLayerConfig, OverlayThemeMode};
use crate::overlay::renderer::OverlayRenderer;
use crate::overlay::surface::{OverlaySurface, compute_anchor_xy};
use crate::overlay::timeline::LyricTimelineState;
use crate::streaming::lyrics::{LyricLine, SyncGranularity};
use crate::theme::OverlayThemeColors;
use serde::{Deserialize, Serialize};
use std::io::BufRead;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub mod bridge;
pub mod renderer;
pub mod surface;
pub mod timeline;
#[cfg(target_os = "windows")]
pub mod win32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OverlayCommand {
    Configure {
        layer: LyricsLayerConfig,
        colors: OverlayThemeColors,
    },
    SetTrack {
        track_id: u64,
        granularity: SyncGranularity,
        lines: Vec<LyricLine>,
        duration_ms: u64,
    },
    ClearTrack,
    Sync {
        track_id: u64,
        position_ms: u64,
        playing: bool,
    },
    Shutdown,
}

fn create_surface() -> Box<dyn OverlaySurface> {
    #[cfg(target_os = "windows")]
    {
        match win32::Win32Surface::new() {
            Ok(s) => return Box::new(s),
            Err(e) => log::error!("Failed to initialize Win32 overlay surface: {}", e),
        }
    }
    Box::new(surface::NoopSurface)
}

pub fn resolve_active_colors<'a>(
    mode: OverlayThemeMode,
    terminal: &'a OverlayThemeColors,
    os: Option<&'a OverlayThemeColors>,
) -> &'a OverlayThemeColors {
    match mode {
        OverlayThemeMode::Terminal => terminal,
        OverlayThemeMode::Os => os.unwrap_or(terminal),
    }
}

pub fn run_overlay_process() {
    let mut surface = create_surface();
    let wakeup = surface.wakeup_handle();
    let (tx, rx) = mpsc::channel::<OverlayCommand>();

    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(raw) if !raw.trim().is_empty() => {
                    if let Ok(cmd) = serde_json::from_str::<OverlayCommand>(&raw) {
                        let is_shutdown = matches!(cmd, OverlayCommand::Shutdown);
                        let _ = tx.send(cmd);
                        wakeup.wake();
                        if is_shutdown {
                            return;
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = tx.send(OverlayCommand::Shutdown);
        wakeup.wake();
    });

    let mut timeline = LyricTimelineState::new();
    let mut renderer = OverlayRenderer::new();
    let mut layer = LyricsLayerConfig::default();
    let mut terminal_colors = OverlayThemeColors::default();
    let mut os_colors = surface.os_theme_colors();
    let mut last_metrics_check = Instant::now() - Duration::from_secs(1);
    let mut metrics = surface.display_metrics(layer.avoid_taskbar);
    let mut anchor_pos: Option<(f32, f32)> = None;

    loop {
        let now = Instant::now();
        let mut metrics_dirty = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                OverlayCommand::Configure {
                    layer: l,
                    colors: c,
                } => {
                    layer = l;
                    terminal_colors = c;
                    if layer.theme == OverlayThemeMode::Os {
                        os_colors = surface.os_theme_colors();
                    }
                    metrics_dirty = true;
                }
                OverlayCommand::Shutdown => {
                    let _ = surface.hide();
                    return;
                }
                other => timeline.apply_command(other, now),
            }
        }

        if surface.take_theme_changed() && layer.theme == OverlayThemeMode::Os {
            os_colors = surface.os_theme_colors();
        }

        if metrics_dirty || now.duration_since(last_metrics_check) >= Duration::from_millis(200) {
            metrics = surface.display_metrics(layer.avoid_taskbar);
            last_metrics_check = now;
        }

        let active_colors =
            resolve_active_colors(layer.theme, &terminal_colors, os_colors.as_ref());
        let snapshot = timeline.snapshot(now, &layer);
        let animating_timeline = snapshot.as_ref().is_some_and(|s| s.needs_animation_frame);
        let frame = renderer.render(snapshot.as_ref(), &layer, active_colors, metrics.dpi_scale);

        let mut easing_anchor = false;
        let is_visible = frame.is_some();
        if let Some(frame) = frame {
            let (tx_pos, ty_pos) =
                compute_anchor_xy(&metrics, frame.width, frame.height, &layer, layer.avoid_taskbar);
            let (ax, ay) = match anchor_pos {
                Some((cx, cy)) => {
                    let dx = tx_pos as f32 - cx;
                    let dy = ty_pos as f32 - cy;
                    if dx.abs() < 1.0 && dy.abs() < 1.0 {
                        (tx_pos as f32, ty_pos as f32)
                    } else {
                        easing_anchor = true;
                        (cx + dx * 0.28, cy + dy * 0.28)
                    }
                }
                None => (tx_pos as f32, ty_pos as f32),
            };
            anchor_pos = Some((ax, ay));
            let _ = surface.present(
                ax.round() as i32,
                ay.round() as i32,
                frame.width,
                frame.height,
                &frame.premul_rgba,
            );
        } else {
            anchor_pos = None;
            let _ = surface.hide();
        }

        let wait_ms = if animating_timeline || easing_anchor {
            16
        } else if is_visible && layer.avoid_taskbar {
            200
        } else {
            u32::MAX
        };
        if !surface.step(wait_ms) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_overlay_command_jsonl_roundtrip() {
        let cmd = OverlayCommand::Sync {
            track_id: 42,
            position_ms: 12_345,
            playing: true,
        };
        let line = serde_json::to_string(&cmd).unwrap();
        let parsed: OverlayCommand = serde_json::from_str(&line).unwrap();
        match parsed {
            OverlayCommand::Sync {
                track_id,
                position_ms,
                playing,
            } => {
                assert_eq!(track_id, 42);
                assert_eq!(position_ms, 12_345);
                assert!(playing);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn test_resolve_active_colors_mode_and_fallback() {
        let terminal = OverlayThemeColors::default();
        let os = OverlayThemeColors::from_os(true, [0, 103, 192, 255]);

        assert_eq!(
            resolve_active_colors(crate::configuration::OverlayThemeMode::Terminal, &terminal, Some(&os)),
            &terminal
        );
        assert_eq!(
            resolve_active_colors(crate::configuration::OverlayThemeMode::Os, &terminal, Some(&os)),
            &os
        );
        assert_eq!(
            resolve_active_colors(crate::configuration::OverlayThemeMode::Os, &terminal, None),
            &terminal
        );
    }
}
