use super::timeline::{SlotRole, TimelineSnapshot, WordSweepState};
use crate::configuration::{LyricsLayerConfig, TextAlignment};
use crate::theme::OverlayThemeColors;
use cosmic_text::{
    Align, Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, SwashCache,
    SwashContent, Wrap,
};
use tiny_skia::{
    BlendMode, Color, FillRule, GradientStop, LinearGradient, Mask, MaskType, Paint, PathBuilder,
    Pixmap, PixmapPaint, Point, Rect, SpreadMode, Stroke, Transform,
};

pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub premul_rgba: Vec<u8>,
}

pub struct OverlayRenderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    smoothed_height: Option<f32>,
}

impl OverlayRenderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            smoothed_height: None,
        }
    }

    pub fn render(
        &mut self,
        snapshot: Option<&TimelineSnapshot<'_>>,
        layer: &LyricsLayerConfig,
        colors: &OverlayThemeColors,
        dpi_scale: f32,
    ) -> Option<RenderedFrame> {
        let snap = snapshot?;
        if snap.slots.is_empty() {
            return None;
        }

        let scale = dpi_scale.max(1.0);
        let box_w = (layer.width as f32 * scale).round() as u32;
        let pad_x = 20.0 * scale;
        let pad_y = 14.0 * scale;
        let line_gap = 6.0 * scale;
        let text_w = (box_w as f32 - 2.0 * pad_x).max(80.0);
        let base_font_px = layer.font_size * scale;
        let align = match layer.text_alignment {
            TextAlignment::Left => Align::Left,
            TextAlignment::Center => Align::Center,
            TextAlignment::Right => Align::Right,
        };
        let attrs = Attrs::new().family(Family::SansSerif);

        struct ShapedSlot {
            buf: Buffer,
            height: f32,
            slot_offset: f32,
            alpha: f32,
            role: SlotRole,
            sweep: Option<WordSweepState>,
            unit_byte_spans: Vec<(usize, usize)>,
        }

        let mut shaped = Vec::with_capacity(snap.slots.len());
        let mut target_content_h = 0.0f32;
        let slot_stride_default = base_font_px * 1.38 + line_gap;

        for slot in &snap.slots {
            let font_px = if slot.role == SlotRole::Active {
                base_font_px * 1.06
            } else {
                base_font_px * 0.94
            };
            let line_h = font_px * 1.36;
            let metrics = Metrics::new(font_px, line_h);

            let mut unit_byte_spans = Vec::new();
            let display_text = if !slot.line.sub_units.is_empty() {
                let mut combined = String::new();
                for unit in &slot.line.sub_units {
                    let start = combined.len();
                    let trimmed_len = unit.text.trim_end().len();
                    combined.push_str(&unit.text);
                    unit_byte_spans.push((start, start + trimmed_len.max(1).min(unit.text.len())));
                }
                combined
            } else {
                slot.line.text.clone()
            };

            let mut buf = Buffer::new(&mut self.font_system, metrics);
            {
                let mut b = buf.borrow_with(&mut self.font_system);
                b.set_size(Some(text_w), None);
                b.set_wrap(Wrap::Word);
                b.set_text(&display_text, &attrs, Shaping::Advanced, Some(align));
                b.shape_until_scroll(true);
            }
            let run_count = buf.layout_runs().count().max(1) as f32;
            let slot_h = run_count * line_h + line_gap;
            if slot.alpha > 0.25 {
                target_content_h += slot_h;
            }

            shaped.push(ShapedSlot {
                buf,
                height: slot_h,
                slot_offset: slot.slot_offset,
                alpha: slot.alpha,
                role: slot.role,
                sweep: slot.sweep,
                unit_byte_spans,
            });
        }

        let target_h = (target_content_h.max(slot_stride_default) + pad_y * 2.0).ceil();
        let smoothed_h = match self.smoothed_height {
            Some(prev) if (target_h - prev).abs() >= 0.5 => prev + (target_h - prev) * 0.35,
            _ => target_h,
        };
        self.smoothed_height = Some(smoothed_h);
        let box_h = smoothed_h.round().max(48.0) as u32;

        let mut pixmap = Pixmap::new(box_w, box_h)?;
        if layer.background_opacity > 0.01
            && let Some(bg_path) = rounded_rect_path(
                0.0,
                0.0,
                box_w as f32,
                box_h as f32,
                layer.corner_radius * scale,
            )
        {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            let bg_alpha = (layer.background_opacity * (colors.card_bg[3] as f32 / 255.0) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            paint.set_color_rgba8(colors.card_bg[0], colors.card_bg[1], colors.card_bg[2], bg_alpha);
            pixmap.fill_path(&bg_path, &paint, FillRule::Winding, Transform::identity(), None);

            if colors.card_border[3] > 0 {
                let inset = 0.5 * scale;
                if let Some(border_path) = rounded_rect_path(
                    inset,
                    inset,
                    (box_w as f32 - scale).max(1.0),
                    (box_h as f32 - scale).max(1.0),
                    (layer.corner_radius * scale - inset).max(0.0),
                ) {
                    let mut border_paint = Paint::default();
                    border_paint.anti_alias = true;
                    let border_alpha = (colors.card_border[3] as f32
                        * (layer.background_opacity / 0.55).clamp(0.35, 1.0))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                    border_paint.set_color_rgba8(
                        colors.card_border[0],
                        colors.card_border[1],
                        colors.card_border[2],
                        border_alpha,
                    );
                    let stroke = Stroke {
                        width: 1.0 * scale,
                        ..Default::default()
                    };
                    pixmap.stroke_path(
                        &border_path,
                        &border_paint,
                        &stroke,
                        Transform::identity(),
                        None,
                    );
                }
            }
        }

        let avg_slot_h = (target_content_h / snap.slots.len().max(1) as f32).max(slot_stride_default);
        let mut cumulative_y = pad_y;
        let mut y_positions = Vec::with_capacity(shaped.len());
        for item in &shaped {
            if item.slot_offset < 0.0 {
                y_positions.push(pad_y + item.slot_offset * item.height);
            } else {
                let extra_frac = item.slot_offset - item.slot_offset.floor();
                let y = cumulative_y + extra_frac * avg_slot_h;
                y_positions.push(y);
                cumulative_y += item.height;
            }
        }

        for (item, &y_top) in shaped.iter().zip(y_positions.iter()) {
            if y_top + item.height < 0.0 || y_top > box_h as f32 {
                continue;
            }

            if let Some(sweep) = item.sweep {
                self.draw_swept_line(
                    &mut pixmap,
                    &item.buf,
                    pad_x,
                    y_top,
                    item.alpha,
                    colors,
                    &item.unit_byte_spans,
                    sweep,
                    scale,
                    layer.background_opacity < 0.2,
                );
            } else {
                let rgb = match item.role {
                    SlotRole::Active => [colors.accent[0], colors.accent[1], colors.accent[2]],
                    SlotRole::Past | SlotRole::Upcoming => {
                        [colors.secondary[0], colors.secondary[1], colors.secondary[2]]
                    }
                };
                if layer.background_opacity < 0.2 {
                    draw_buffer_glyphs(
                        &mut pixmap,
                        &mut self.swash_cache,
                        &mut self.font_system,
                        &item.buf,
                        pad_x + 1.0 * scale,
                        y_top + 1.0 * scale,
                        [
                            colors.text_shadow[0],
                            colors.text_shadow[1],
                            colors.text_shadow[2],
                        ],
                        item.alpha * 0.65 * (colors.text_shadow[3] as f32 / 255.0),
                    );
                }
                draw_buffer_glyphs(
                    &mut pixmap,
                    &mut self.swash_cache,
                    &mut self.font_system,
                    &item.buf,
                    pad_x,
                    y_top,
                    rgb,
                    item.alpha,
                );
            }
        }

        Some(RenderedFrame {
            width: box_w,
            height: box_h,
            premul_rgba: pixmap.take(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_swept_line(
        &mut self,
        dst: &mut Pixmap,
        buf: &Buffer,
        origin_x: f32,
        origin_y: f32,
        alpha: f32,
        colors: &OverlayThemeColors,
        unit_spans: &[(usize, usize)],
        sweep: WordSweepState,
        scale: f32,
        shadow: bool,
    ) {
        let w = dst.width();
        let h = dst.height();
        let Some(mut base_layer) = Pixmap::new(w, h) else {
            return;
        };
        let Some(mut hi_layer) = Pixmap::new(w, h) else {
            return;
        };

        if shadow {
            draw_buffer_glyphs(
                dst,
                &mut self.swash_cache,
                &mut self.font_system,
                buf,
                origin_x + 1.0 * scale,
                origin_y + 1.0 * scale,
                [
                    colors.text_shadow[0],
                    colors.text_shadow[1],
                    colors.text_shadow[2],
                ],
                alpha * 0.65 * (colors.text_shadow[3] as f32 / 255.0),
            );
        }

        draw_buffer_glyphs(
            &mut base_layer,
            &mut self.swash_cache,
            &mut self.font_system,
            buf,
            origin_x,
            origin_y,
            [colors.primary[0], colors.primary[1], colors.primary[2]],
            alpha * 0.52,
        );
        draw_buffer_glyphs(
            &mut hi_layer,
            &mut self.swash_cache,
            &mut self.font_system,
            buf,
            origin_x,
            origin_y,
            [colors.accent[0], colors.accent[1], colors.accent[2]],
            alpha,
        );

        let active_span = unit_spans.get(sweep.active_unit_idx).copied().unwrap_or((0, 0));
        let Some(mut mask_fwd) = Pixmap::new(w, h) else {
            return;
        };
        let feather = 10.0 * scale;

        for run in buf.layout_runs() {
            if run.glyphs.is_empty() {
                continue;
            }
            let row_top = (origin_y + run.line_top).max(0.0);
            let row_h = run.line_height.max(1.0);
            let min_start = run.glyphs.iter().map(|g| g.start).min().unwrap_or(0);
            let max_end = run.glyphs.iter().map(|g| g.end).max().unwrap_or(0);

            let row_sweep_x = if max_end <= active_span.0 {
                w as f32
            } else if min_start >= active_span.1 && active_span.1 > active_span.0 {
                0.0
            } else {
                let mut x0 = f32::MAX;
                let mut x1 = 0.0f32;
                for g in run.glyphs.iter() {
                    if g.end > active_span.0 && g.start < active_span.1 {
                        x0 = x0.min(origin_x + g.x);
                        x1 = x1.max(origin_x + g.x + g.w);
                    }
                }
                if x0 <= x1 {
                    x0 + (x1 - x0) * sweep.unit_progress
                } else {
                    origin_x + run.line_w
                }
            };

            if row_sweep_x <= 0.0 {
                continue;
            }
            if row_sweep_x >= w as f32 {
                let mut p = Paint::default();
                p.set_color_rgba8(255, 255, 255, 255);
                if let Some(r) = Rect::from_xywh(0.0, row_top, w as f32, row_h) {
                    mask_fwd.fill_rect(r, &p, Transform::identity(), None);
                }
            } else if let Some(r) = Rect::from_xywh(0.0, row_top, row_sweep_x, row_h)
                && let Some(shader) = LinearGradient::new(
                    Point::from_xy((row_sweep_x - feather).max(0.0), 0.0),
                    Point::from_xy(row_sweep_x, 0.0),
                    vec![
                        GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, 255)),
                        GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 0)),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                )
            {
                let mut p = Paint::default();
                p.shader = shader;
                mask_fwd.fill_rect(r, &p, Transform::identity(), None);
            }
        }

        let Some(mut mask_inv) = Pixmap::new(w, h) else {
            return;
        };
        for (dst_px, fwd_px) in mask_inv
            .data_mut()
            .chunks_exact_mut(4)
            .zip(mask_fwd.data().chunks_exact(4))
        {
            let inv_a = 255u8.saturating_sub(fwd_px[3]);
            dst_px[0] = inv_a;
            dst_px[1] = inv_a;
            dst_px[2] = inv_a;
            dst_px[3] = inv_a;
        }

        let mut layer_paint = PixmapPaint::default();
        layer_paint.blend_mode = BlendMode::SourceOver;
        let base_mask = Mask::from_pixmap(mask_inv.as_ref(), MaskType::Alpha);
        let hi_mask = Mask::from_pixmap(mask_fwd.as_ref(), MaskType::Alpha);
        dst.draw_pixmap(
            0,
            0,
            base_layer.as_ref(),
            &layer_paint,
            Transform::identity(),
            Some(&base_mask),
        );
        dst.draw_pixmap(
            0,
            0,
            hi_layer.as_ref(),
            &layer_paint,
            Transform::identity(),
            Some(&hi_mask),
        );
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn draw_buffer_glyphs(
    pixmap: &mut Pixmap,
    swash_cache: &mut SwashCache,
    font_system: &mut FontSystem,
    buf: &Buffer,
    origin_x: f32,
    origin_y: f32,
    rgb: [u8; 3],
    alpha_mul: f32,
) {
    for run in buf.layout_runs() {
        for g in run.glyphs.iter() {
            let physical = g.physical((origin_x, origin_y + run.line_y), 1.0);
            blend_glyph_tinted(
                pixmap,
                swash_cache,
                font_system,
                physical.cache_key,
                physical.x,
                physical.y,
                rgb,
                alpha_mul,
            );
        }
    }
}

fn blend_glyph_tinted(
    pixmap: &mut Pixmap,
    swash_cache: &mut SwashCache,
    font_system: &mut FontSystem,
    cache_key: CacheKey,
    gx: i32,
    gy: i32,
    rgb: [u8; 3],
    alpha_mul: f32,
) {
    let Some(image) = swash_cache.get_image(font_system, cache_key) else {
        return;
    };
    let w = image.placement.width as i32;
    let h = image.placement.height as i32;
    if w <= 0 || h <= 0 {
        return;
    }
    let left = gx + image.placement.left;
    let top = gy - image.placement.top;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let dst = pixmap.data_mut();

    for row in 0..h {
        let py = top + row;
        if py < 0 || py >= ph {
            continue;
        }
        for col in 0..w {
            let px = left + col;
            if px < 0 || px >= pw {
                continue;
            }
            let src_idx = (row * w + col) as usize;
            let (sr, sg, sb, sa) = match image.content {
                SwashContent::Mask => {
                    let a = (image.data[src_idx] as f32 * alpha_mul)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    (rgb[0], rgb[1], rgb[2], a)
                }
                SwashContent::Color => {
                    let i = src_idx * 4;
                    let a = (image.data[i + 3] as f32 * alpha_mul)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    (image.data[i], image.data[i + 1], image.data[i + 2], a)
                }
                SwashContent::SubpixelMask => {
                    let i = src_idx * 4;
                    let cov = ((image.data[i] as u16
                        + image.data[i + 1] as u16
                        + image.data[i + 2] as u16)
                        / 3) as f32;
                    let a = (cov * alpha_mul).round().clamp(0.0, 255.0) as u8;
                    (rgb[0], rgb[1], rgb[2], a)
                }
            };
            if sa == 0 {
                continue;
            }
            let sa_f = sa as f32 / 255.0;
            let inv = 1.0 - sa_f;
            let di = ((py * pw + px) * 4) as usize;
            dst[di] = ((sr as f32 * sa_f).round() + dst[di] as f32 * inv).min(255.0) as u8;
            dst[di + 1] = ((sg as f32 * sa_f).round() + dst[di + 1] as f32 * inv).min(255.0) as u8;
            dst[di + 2] = ((sb as f32 * sa_f).round() + dst[di + 2] as f32 * inv).min(255.0) as u8;
            dst[di + 3] = (sa as f32 + dst[di + 3] as f32 * inv).min(255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::LyricsLayerConfig;
    use crate::overlay::OverlayCommand;
    use crate::overlay::timeline::LyricTimelineState;
    use crate::streaming::lyrics::{LyricLine, SyncGranularity, TimedUnit};
    use crate::theme::OverlayThemeColors;
    use std::time::Instant;

    #[test]
    fn test_renderer_produces_non_empty_premul_rgba() {
        let mut st = LyricTimelineState::new();
        let now = Instant::now();
        st.apply_command(
            OverlayCommand::SetTrack {
                track_id: 1,
                granularity: SyncGranularity::Word,
                lines: vec![
                    LyricLine {
                        text: "Last Christmas".into(),
                        start_ms: 0,
                        end_ms: 3000,
                        sub_units: vec![
                            TimedUnit {
                                text: "Last ".into(),
                                start_ms: 0,
                                end_ms: 1500,
                            },
                            TimedUnit {
                                text: "Christmas".into(),
                                start_ms: 1500,
                                end_ms: 3000,
                            },
                        ],
                    },
                    LyricLine {
                        text: "I gave you my heart".into(),
                        start_ms: 3000,
                        end_ms: 6000,
                        sub_units: vec![],
                    },
                ],
                duration_ms: 10_000,
            },
            now,
        );
        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 1800,
                playing: true,
            },
            now,
        );
        let layer = LyricsLayerConfig::default();
        let colors = OverlayThemeColors::default();
        let snap = st.snapshot(now, &layer).unwrap();
        let mut renderer = OverlayRenderer::new();
        let frame = renderer.render(Some(&snap), &layer, &colors, 1.0).unwrap();
        assert!(frame.width > 100 && frame.height > 40);
        assert_eq!(
            frame.premul_rgba.len(),
            (frame.width * frame.height * 4) as usize
        );
        assert!(frame.premul_rgba.iter().any(|&b| b > 0));
    }

    #[test]
    fn test_renderer_uses_theme_card_bg_and_border() {
        let mut st = LyricTimelineState::new();
        let now = Instant::now();
        st.apply_command(
            OverlayCommand::SetTrack {
                track_id: 2,
                granularity: SyncGranularity::Sentence,
                lines: vec![LyricLine {
                    text: "Hello Light Theme".into(),
                    start_ms: 0,
                    end_ms: 4000,
                    sub_units: vec![],
                }],
                duration_ms: 5000,
            },
            now,
        );
        st.apply_command(
            OverlayCommand::Sync {
                track_id: 2,
                position_ms: 500,
                playing: true,
            },
            now,
        );

        let mut layer = LyricsLayerConfig::default();
        layer.background_opacity = 0.85;
        let light_colors = OverlayThemeColors::from_os(true, [0, 103, 192, 255]);
        let snap = st.snapshot(now, &layer).unwrap();
        let mut renderer = OverlayRenderer::new();
        let frame = renderer.render(Some(&snap), &layer, &light_colors, 1.0).unwrap();

        let cx = frame.width / 2;
        let interior_idx = ((4 * frame.width + cx) * 4) as usize;
        let top_border_idx = (cx * 4) as usize;
        let interior = &frame.premul_rgba[interior_idx..interior_idx + 4];
        let border = &frame.premul_rgba[top_border_idx..top_border_idx + 4];

        // Light card interior should be light premultiplied gray-white, not hardcoded dark (14,16,24).
        assert!(
            interior[0] > 190 && interior[1] > 190 && interior[2] > 190,
            "expected light card fill, got {:?}",
            interior
        );
        // 1px dark hairline border should darken row 0 relative to row 4.
        assert!(
            border[0] < interior[0],
            "expected dark hairline border on row 0 ({:?}) < interior row 4 ({:?})",
            border,
            interior
        );
    }
}
