use super::OverlayCommand;
use crate::configuration::LyricsLayerConfig;
use crate::logger::{Entry, EntryId};
use crate::streaming::lyrics::{LyricLine, SyncGranularity};
use crate::theme::OverlayThemeColors;
use crate::logger;
use std::io::Write;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

const HEALTHY_UPTIME_SECS: u64 = 30;
const BACKOFF_MS: [u64; 3] = [250, 1000, 2000];

pub struct RestartTracker {
    restart_on_crash: bool,
    max_attempts: u32,
    consecutive_attempts: u32,
    started_at: Option<Instant>,
    exhausted: bool,
}

impl RestartTracker {
    pub fn new(restart_on_crash: bool, max_attempts: u32) -> Self {
        Self {
            restart_on_crash,
            max_attempts,
            consecutive_attempts: 0,
            started_at: None,
            exhausted: false,
        }
    }

    pub fn mark_started(&mut self, now: Instant) {
        self.started_at = Some(now);
    }

    pub fn consecutive_attempts(&self) -> u32 {
        self.consecutive_attempts
    }

    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    pub fn on_crash(&mut self, now: Instant) -> Option<Duration> {
        if !self.restart_on_crash || self.max_attempts == 0 {
            self.exhausted = true;
            return None;
        }
        if let Some(started) = self.started_at
            && now.saturating_duration_since(started) >= Duration::from_secs(HEALTHY_UPTIME_SECS)
        {
            self.consecutive_attempts = 0;
        }
        if self.consecutive_attempts >= self.max_attempts {
            self.exhausted = true;
            return None;
        }
        let delay_idx = (self.consecutive_attempts as usize).min(BACKOFF_MS.len() - 1);
        self.consecutive_attempts += 1;
        Some(Duration::from_millis(BACKOFF_MS[delay_idx]))
    }
}

struct CachedTrack {
    track_id: u64,
    granularity: SyncGranularity,
    lines: Vec<LyricLine>,
    duration_ms: u64,
}

pub struct OverlayBridge {
    layer: LyricsLayerConfig,
    colors: OverlayThemeColors,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    tracker: RestartTracker,
    next_restart_at: Option<Instant>,
    cached_track: Option<CachedTrack>,
    cached_sync: Option<(u64, u64, bool)>,
    last_sent_sync: Option<(u64, u64, bool, Instant)>,
}

impl OverlayBridge {
    pub fn new(layer: LyricsLayerConfig, colors: OverlayThemeColors) -> Self {
        let tracker = RestartTracker::new(layer.restart_on_crash, layer.max_restart_attempts);
        let mut bridge = Self {
            layer,
            colors,
            child: None,
            stdin: None,
            tracker,
            next_restart_at: None,
            cached_track: None,
            cached_sync: None,
            last_sent_sync: None,
        };
        if bridge.layer.enabled {
            bridge.spawn_and_replay();
        }
        bridge
    }

    fn spawn_and_replay(&mut self) {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let mut cmd = Command::new(exe);
        cmd.arg("--lyrics-overlay")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }

        match cmd.spawn() {
            Ok(mut child) => {
                self.stdin = child.stdin.take();
                self.child = Some(child);
                self.tracker.mark_started(Instant::now());
                logger!().add_entry(
                    EntryId::LyricsLayer,
                    Entry::new_complete("Lyrics overlay started"),
                );

                let cfg_cmd = OverlayCommand::Configure {
                    layer: self.layer.clone(),
                    colors: self.colors.clone(),
                };
                self.send_cmd(&cfg_cmd);

                if let Some(track) = &self.cached_track {
                    let track_cmd = OverlayCommand::SetTrack {
                        track_id: track.track_id,
                        granularity: track.granularity,
                        lines: track.lines.clone(),
                        duration_ms: track.duration_ms,
                    };
                    self.send_cmd(&track_cmd);
                } else {
                    self.send_cmd(&OverlayCommand::ClearTrack);
                }

                if let Some((tid, pos, playing)) = self.cached_sync {
                    self.send_cmd(&OverlayCommand::Sync {
                        track_id: tid,
                        position_ms: pos,
                        playing,
                    });
                }
            }
            Err(e) => {
                logger!().add_entry(
                    EntryId::LyricsLayer,
                    Entry::new(format!("Failed to start lyrics overlay: {}", e)),
                );
                self.handle_crash();
            }
        }
    }

    fn send_cmd(&mut self, cmd: &OverlayCommand) {
        let Some(stdin) = self.stdin.as_mut() else {
            return;
        };
        if let Ok(line) = serde_json::to_string(cmd)
            && (writeln!(stdin, "{}", line).is_err() || stdin.flush().is_err())
        {
            self.stdin = None;
            self.handle_crash();
        }
    }

    fn handle_crash(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.wait();
        }
        self.stdin = None;
        if let Some(delay) = self.tracker.on_crash(Instant::now()) {
            self.next_restart_at = Some(Instant::now() + delay);
            logger!().add_entry(
                EntryId::LyricsLayer,
                Entry::new(format!(
                    "Lyrics overlay exited unexpectedly; restarting (attempt {}/{})...",
                    self.tracker.consecutive_attempts(),
                    self.layer.max_restart_attempts
                )),
            );
        } else {
            self.next_restart_at = None;
            if let Some(entry) = logger!().get_entry(EntryId::LyricsLayer) {
                entry.fail(format!(
                    "Lyrics overlay disabled after {} restart attempts",
                    self.layer.max_restart_attempts
                ));
            } else {
                logger!().add_entry(
                    EntryId::LyricsLayer,
                    Entry::new("Lyrics overlay disabled after reaching max restart attempts"),
                );
            }
        }
    }

    pub fn set_track(
        &mut self,
        track_id: u64,
        granularity: SyncGranularity,
        lines: Vec<LyricLine>,
        duration_ms: u64,
    ) {
        self.cached_track = Some(CachedTrack {
            track_id,
            granularity,
            lines: lines.clone(),
            duration_ms,
        });
        self.cached_sync = None;
        self.last_sent_sync = None;
        if self.layer.enabled && !self.tracker.is_exhausted() {
            self.send_cmd(&OverlayCommand::SetTrack {
                track_id,
                granularity,
                lines,
                duration_ms,
            });
        }
    }

    pub fn clear_track(&mut self) {
        self.cached_track = None;
        self.cached_sync = None;
        self.last_sent_sync = None;
        if self.layer.enabled && !self.tracker.is_exhausted() {
            self.send_cmd(&OverlayCommand::ClearTrack);
        }
    }

    pub fn sync(&mut self, track_id: u64, position_ms: u64, playing: bool) {
        self.cached_sync = Some((track_id, position_ms, playing));
        if !self.layer.enabled || self.tracker.is_exhausted() {
            return;
        }
        let now = Instant::now();
        let should_send = match self.last_sent_sync {
            Some((prev_tid, prev_pos, prev_play, prev_t)) => {
                prev_tid != track_id
                    || prev_play != playing
                    || now.duration_since(prev_t) >= Duration::from_millis(90)
                    || (position_ms as i64 - prev_pos as i64).abs() > 250
            }
            None => true,
        };
        if should_send {
            self.last_sent_sync = Some((track_id, position_ms, playing, now));
            self.send_cmd(&OverlayCommand::Sync {
                track_id,
                position_ms,
                playing,
            });
        }
    }

    pub fn poll(&mut self) {
        if !self.layer.enabled || self.tracker.is_exhausted() {
            return;
        }
        if let Some(child) = self.child.as_mut() {
            if let Ok(Some(_status)) = child.try_wait() {
                self.child = None;
                self.stdin = None;
                self.handle_crash();
            }
        } else if let Some(at) = self.next_restart_at
            && Instant::now() >= at
        {
            self.next_restart_at = None;
            self.spawn_and_replay();
        }
    }

    pub fn shutdown(&mut self) {
        self.next_restart_at = None;
        if let Some(mut stdin) = self.stdin.take()
            && let Ok(line) = serde_json::to_string(&OverlayCommand::Shutdown)
        {
            let _ = writeln!(stdin, "{}", line);
            let _ = stdin.flush();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

impl Drop for OverlayBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_restart_tracker_backoff_limit_and_uptime_reset() {
        let mut rt = RestartTracker::new(true, 3);
        let t0 = Instant::now();
        rt.mark_started(t0);

        assert_eq!(
            rt.on_crash(t0 + Duration::from_secs(2)),
            Some(Duration::from_millis(250))
        );
        assert_eq!(rt.consecutive_attempts(), 1);

        rt.mark_started(t0 + Duration::from_secs(3));
        assert_eq!(
            rt.on_crash(t0 + Duration::from_secs(4)),
            Some(Duration::from_secs(1))
        );

        rt.mark_started(t0 + Duration::from_secs(5));
        assert_eq!(
            rt.on_crash(t0 + Duration::from_secs(6)),
            Some(Duration::from_secs(2))
        );

        rt.mark_started(t0 + Duration::from_secs(8));
        assert_eq!(rt.on_crash(t0 + Duration::from_secs(9)), None);
        assert!(rt.is_exhausted());

        let mut rt2 = RestartTracker::new(true, 2);
        rt2.mark_started(t0);
        assert!(rt2.on_crash(t0 + Duration::from_secs(1)).is_some());
        rt2.mark_started(t0 + Duration::from_secs(2));
        assert!(rt2.on_crash(t0 + Duration::from_secs(35)).is_some());
        assert_eq!(rt2.consecutive_attempts(), 1);
    }
}
