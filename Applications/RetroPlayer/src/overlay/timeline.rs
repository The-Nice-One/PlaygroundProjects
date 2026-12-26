use super::OverlayCommand;
use crate::configuration::LyricsLayerConfig;
use crate::streaming::lyrics::{LyricLine, SyncGranularity};
use std::time::Instant;

const TRANSITION_DURATION_MS: f32 = 280.0;
const INTRO_PREVIEW_MS: u64 = 2000;
const GAP_FADE_THRESHOLD_MS: u64 = 3000;
const GAP_RESUME_LEAD_MS: u64 = 1500;
const DRIFT_SNAP_MS: i64 = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotRole {
    Past,
    Active,
    Upcoming,
}

#[derive(Debug, Clone, Copy)]
pub struct WordSweepState {
    pub active_unit_idx: usize,
    pub unit_progress: f32,
}

#[derive(Debug, Clone)]
pub struct SlotLine<'a> {
    #[allow(dead_code)]
    pub line_index: usize,
    pub line: &'a LyricLine,
    pub role: SlotRole,
    pub alpha: f32,
    pub slot_offset: f32,
    pub sweep: Option<WordSweepState>,
}

pub struct TimelineSnapshot<'a> {
    #[allow(dead_code)]
    pub granularity: SyncGranularity,
    pub slots: Vec<SlotLine<'a>>,
    pub needs_animation_frame: bool,
}

pub struct LyricTimelineState {
    track_id: u64,
    granularity: SyncGranularity,
    lines: Vec<LyricLine>,
    duration_ms: u64,
    base_pos_ms: u64,
    sync_instant: Instant,
    playing: bool,
    last_active_idx: Option<usize>,
    transition_start: Option<Instant>,
    prev_window_start: usize,
}

impl LyricTimelineState {
    pub fn new() -> Self {
        Self {
            track_id: 0,
            granularity: SyncGranularity::Plain,
            lines: Vec::new(),
            duration_ms: 0,
            base_pos_ms: 0,
            sync_instant: Instant::now(),
            playing: false,
            last_active_idx: None,
            transition_start: None,
            prev_window_start: 0,
        }
    }

    pub fn apply_command(&mut self, cmd: OverlayCommand, now: Instant) {
        match cmd {
            OverlayCommand::SetTrack {
                track_id,
                granularity,
                lines,
                duration_ms,
            } => {
                self.track_id = track_id;
                self.granularity = granularity;
                self.lines = lines;
                self.duration_ms = duration_ms;
                self.base_pos_ms = 0;
                self.sync_instant = now;
                self.last_active_idx = None;
                self.transition_start = None;
                self.prev_window_start = 0;
            }
            OverlayCommand::ClearTrack => {
                self.lines.clear();
                self.last_active_idx = None;
                self.transition_start = None;
            }
            OverlayCommand::Sync {
                track_id,
                position_ms,
                playing,
            } => {
                if track_id != self.track_id {
                    return;
                }
                let current_est = self.effective_pos_ms(now) as i64;
                let incoming = position_ms as i64;
                if self.playing != playing || (incoming - current_est).abs() > DRIFT_SNAP_MS {
                    self.base_pos_ms = position_ms;
                    self.sync_instant = now;
                }
                self.playing = playing;
            }
            OverlayCommand::Configure { .. } | OverlayCommand::Shutdown => {}
        }
    }

    pub fn effective_pos_ms(&self, now: Instant) -> u64 {
        if !self.playing {
            return self.base_pos_ms;
        }
        let elapsed = now.saturating_duration_since(self.sync_instant).as_millis() as u64;
        let pos = self.base_pos_ms.saturating_add(elapsed);
        if self.duration_ms > 0 {
            pos.min(self.duration_ms)
        } else {
            pos
        }
    }

    fn cubic_out(t: f32) -> f32 {
        let inv = 1.0 - t.clamp(0.0, 1.0);
        1.0 - inv * inv * inv
    }

    pub fn snapshot(
        &mut self,
        now: Instant,
        layer: &LyricsLayerConfig,
    ) -> Option<TimelineSnapshot<'_>> {
        if self.lines.is_empty() {
            return None;
        }
        let pos = self.effective_pos_ms(now);
        let active_idx = self.lines.iter().rposition(|l| l.start_ms <= pos);

        let Some(active) = active_idx else {
            if self.lines[0].start_ms.saturating_sub(pos) > INTRO_PREVIEW_MS {
                return None;
            }
            let end = (layer.lines_below + 1).min(self.lines.len());
            let slots = (0..end)
                .map(|idx| SlotLine {
                    line_index: idx,
                    line: &self.lines[idx],
                    role: SlotRole::Upcoming,
                    alpha: 0.72,
                    slot_offset: idx as f32,
                    sweep: None,
                })
                .collect();
            return Some(TimelineSnapshot {
                granularity: self.granularity,
                slots,
                needs_animation_frame: self.playing,
            });
        };

        if active + 1 < self.lines.len() {
            let gap_start = self.lines[active].end_ms;
            let next_start = self.lines[active + 1].start_ms;
            if pos > gap_start
                && next_start.saturating_sub(gap_start) > GAP_FADE_THRESHOLD_MS
                && next_start.saturating_sub(pos) > GAP_RESUME_LEAD_MS
            {
                return None;
            }
        }

        let start = active.saturating_sub(layer.lines_above);
        let end = (active + layer.lines_below + 1).min(self.lines.len());

        if self.last_active_idx != Some(active) {
            if self.last_active_idx.is_some() {
                self.transition_start = Some(now);
            } else {
                self.prev_window_start = start;
            }
            self.last_active_idx = Some(active);
        }

        let (ease, animating_scroll) = if let Some(t_start) = self.transition_start {
            let raw_t =
                now.saturating_duration_since(t_start).as_secs_f32() * 1000.0 / TRANSITION_DURATION_MS;
            if raw_t >= 1.0 {
                self.transition_start = None;
                self.prev_window_start = start;
                (1.0, false)
            } else {
                (Self::cubic_out(raw_t), true)
            }
        } else {
            (1.0, false)
        };

        let shift_lines = (start as f32 - self.prev_window_start as f32) * (1.0 - ease);
        let mut slots = Vec::new();

        if animating_scroll && self.prev_window_start < start {
            for idx in self.prev_window_start..start {
                let rel_slot = (idx as f32 - start as f32) + shift_lines;
                slots.push(SlotLine {
                    line_index: idx,
                    line: &self.lines[idx],
                    role: SlotRole::Past,
                    alpha: (1.0 - ease) * 0.72,
                    slot_offset: rel_slot,
                    sweep: None,
                });
            }
        }

        for idx in start..end {
            let role = if idx < active {
                SlotRole::Past
            } else if idx == active {
                SlotRole::Active
            } else {
                SlotRole::Upcoming
            };
            let is_newly_entering =
                animating_scroll && idx + 1 == end && start > self.prev_window_start;
            let enter_extra = if is_newly_entering {
                (1.0 - ease) * 0.6
            } else {
                0.0
            };
            let alpha = if role == SlotRole::Active {
                1.0
            } else if is_newly_entering {
                ease * 0.72
            } else {
                0.72
            };
            let sweep = if role == SlotRole::Active
                && self.granularity >= SyncGranularity::Word
                && !self.lines[idx].sub_units.is_empty()
            {
                let units = &self.lines[idx].sub_units;
                let u_idx = units.iter().rposition(|u| u.start_ms <= pos).unwrap_or(0);
                let unit = &units[u_idx];
                let progress = if pos < unit.start_ms {
                    0.0
                } else {
                    let dur = unit.end_ms.saturating_sub(unit.start_ms).max(1) as f32;
                    ((pos - unit.start_ms) as f32 / dur).clamp(0.0, 1.0)
                };
                Some(WordSweepState {
                    active_unit_idx: u_idx,
                    unit_progress: progress,
                })
            } else {
                None
            };

            slots.push(SlotLine {
                line_index: idx,
                line: &self.lines[idx],
                role,
                alpha,
                slot_offset: (idx - start) as f32 + shift_lines + enter_extra,
                sweep,
            });
        }

        Some(TimelineSnapshot {
            granularity: self.granularity,
            slots,
            needs_animation_frame: self.playing || animating_scroll,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::OverlayCommand;
    use crate::streaming::lyrics::TimedUnit;
    use std::time::{Duration, Instant};

    fn sample_lines() -> Vec<LyricLine> {
        vec![
            LyricLine {
                text: "Line zero".into(),
                start_ms: 5_000,
                end_ms: 8_000,
                sub_units: vec![
                    TimedUnit {
                        text: "Line ".into(),
                        start_ms: 5_000,
                        end_ms: 6_500,
                    },
                    TimedUnit {
                        text: "zero".into(),
                        start_ms: 6_500,
                        end_ms: 8_000,
                    },
                ],
            },
            LyricLine {
                text: "Line one".into(),
                start_ms: 8_000,
                end_ms: 11_000,
                sub_units: vec![],
            },
            LyricLine {
                text: "Line two".into(),
                start_ms: 11_000,
                end_ms: 14_000,
                sub_units: vec![],
            },
            LyricLine {
                text: "Line three".into(),
                start_ms: 14_000,
                end_ms: 17_000,
                sub_units: vec![],
            },
        ]
    }

    #[test]
    fn test_clock_extrapolation_pause_freeze_and_drift_snap() {
        let mut st = LyricTimelineState::new();
        let t0 = Instant::now();
        st.apply_command(
            OverlayCommand::SetTrack {
                track_id: 1,
                granularity: SyncGranularity::Word,
                lines: sample_lines(),
                duration_ms: 20_000,
            },
            t0,
        );
        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 5_000,
                playing: true,
            },
            t0,
        );
        assert_eq!(st.effective_pos_ms(t0 + Duration::from_millis(500)), 5_500);

        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 5_490,
                playing: true,
            },
            t0 + Duration::from_millis(500),
        );
        assert_eq!(st.effective_pos_ms(t0 + Duration::from_millis(500)), 5_500);

        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 8_500,
                playing: true,
            },
            t0 + Duration::from_millis(500),
        );
        assert_eq!(st.effective_pos_ms(t0 + Duration::from_millis(500)), 8_500);

        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 8_700,
                playing: false,
            },
            t0 + Duration::from_millis(700),
        );
        assert_eq!(st.effective_pos_ms(t0 + Duration::from_secs(10)), 8_700);
    }

    #[test]
    fn test_lines_above_and_below_windowing_and_word_sweep() {
        let mut st = LyricTimelineState::new();
        let t0 = Instant::now();
        st.apply_command(
            OverlayCommand::SetTrack {
                track_id: 1,
                granularity: SyncGranularity::Word,
                lines: sample_lines(),
                duration_ms: 20_000,
            },
            t0,
        );
        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 7_250,
                playing: true,
            },
            t0,
        );

        let mut layer = LyricsLayerConfig::default();
        layer.lines_above = 0;
        layer.lines_below = 2;
        let snap = st.snapshot(t0, &layer).unwrap();
        let indices: Vec<usize> = snap.slots.iter().map(|s| s.line_index).collect();
        assert_eq!(indices, vec![0, 1, 2]);
        let sweep = snap.slots[0].sweep.as_ref().unwrap();
        assert_eq!(sweep.active_unit_idx, 1);
        assert!((sweep.unit_progress - 0.5).abs() < 0.01);

        st.apply_command(
            OverlayCommand::Sync {
                track_id: 1,
                position_ms: 9_000,
                playing: true,
            },
            t0,
        );
        layer.lines_above = 1;
        layer.lines_below = 1;
        let snap_mid = st.snapshot(t0 + Duration::from_millis(300), &layer).unwrap();
        let mid_indices: Vec<usize> = snap_mid.slots.iter().map(|s| s.line_index).collect();
        assert_eq!(mid_indices, vec![0, 1, 2]);
        assert_eq!(snap_mid.slots[0].role, SlotRole::Past);
        assert_eq!(snap_mid.slots[1].role, SlotRole::Active);
        assert_eq!(snap_mid.slots[2].role, SlotRole::Upcoming);
    }
}
