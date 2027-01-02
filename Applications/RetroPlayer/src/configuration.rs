use crate::PROJECT_DIRECTORY;
use crate::theme::color_from_string;
use crate::{logger, logger::*};
use anyhow::Result;
use retro_engine::Color;
use serde::{Deserialize, Serialize};
use std::{
    fs::{create_dir_all, read, write},
    path::PathBuf,
    sync::{LazyLock, RwLock},
};

const DEFAULT_CONFIGURATION_CONTENT: &str = "# Inside the \"\" (quotes) type the path to your song directory.
songs_directory = \"\"
# Optional additional playlist directories. The first item is treated as the
# primary list when no saved selection exists.
song_directories = []
# Automatically restore the last selected playlist directory on startup.
restore_last_playlist = true
# Automatically shuffle the playlist on startup and on playlist switch.
preshuffle = false

# Change 'false' to 'true' to enable Discord rich presence feature.
discord_presence = false

# Colors used by the application. The following colors are supported for each of the fields below the theme section.
# default, white, grey, red, green, yellow, blue, magenta, cyan, black, dark-grey, dark-red, dark-green, dark-yellow, dark-blue, dark-magenta, dark-cyan.
[theme]
primary = \"default\"
secondary = \"dark-grey\"
accent = \"blue\"

# Online recommendations + download feature (MusicBrainz/ListenBrainz/Last.fm -> yt-dlp).
[streaming]
enabled = true
# Enable streaming mode: continuously downloads & inserts recommended tracks into playback queue.
streaming_mode = false
# How many recommended tracks to fetch per refresh.
recommendations_per_fetch = 8
# ListenBrainz LB Radio mode: \"easy\", \"medium\", or \"hard\" (controls how loosely
# \"similar\" is interpreted).
listenbrainz_mode = \"easy\"
# Path to the yt-dlp executable, or just \"yt-dlp\" if it's on your PATH.
ytdlp_path = \"yt-dlp\"
# Path to the ffmpeg executable, or just \"ffmpeg\" if it's on your PATH.
ffmpeg_path = \"ffmpeg\"
# Output container format for downloaded tracks: \"mp3\" (audio only) or \"mp4\" (video + audio).
download_format = \"mp3\"
# Where downloaded tracks are saved. Leave blank to use songs_directory.
download_directory = \"\"
# Maximum number of downloaded recommendation songs to keep per playlist (0 to disable pruning).
recommendations_cache_limit = 30

# Optional MP4 download & FFmpeg compression settings (used when download_format = \"mp4\").
[streaming.mp4]
# Compression preset: \"original\" (no video re-encode), \"balanced\", \"compact\", or \"custom\".
preset = \"original\"
# Optional overrides (take precedence over preset; used directly when preset = \"custom\"):
# crf = 23
# encoder_preset = \"medium\"
# audio_bitrate = \"192k\"
# max_height = 1080
# faststart = true

# Genre/mood tag embedding, Option C+ indexing, and cross-restart history.
[streaming.metadata]
embed_in_audio = true
index_on_streaming = true
backfill_missing = false
backfill_recommendations = false
backfill_cooldown_hours = 24
played_history_limit = 500

# Lyrics fetching & embedding configuration.
[lyrics]
enabled = true
prefer_synced = true
save_lrc_file = true
embed_in_audio = true
# Automatically fetch missing lyrics and upgrade plain/sentence lyrics toward word-synced
# for tracks in the active playlist on startup and playlist switch.
backfill_missing = false
# Also scan direct audio files in the active playlist's recommendations/ folder.
backfill_recommendations = false
# Minimum hours before re-checking a track that previously returned not_found, plain, or sentence (0 disables cooldown).
backfill_cooldown_hours = 24
# Minimum hours before re-polling APIs for AI-aligned word-sync tracks hoping for human upgrades (0 disables cooldown).
ai_upgrade_cooldown_hours = 168

# Local ONNX forced alignment and MV offset calibration configuration.
[lyrics.alignment]
enabled = false
auto_align_on_download = true
auto_align_on_backfill = true
calibrate_offsets = true
model_tier = \"auto\"
vocal_separation = \"adaptive\"
auto_download_models = true
min_confidence = 0.45
confidence_mode = \"mean\"

# Floating desktop lyrics overlay widget configuration.
[lyrics_layer]
enabled = false
theme = \"terminal\"
position = \"bottom-center\"
text_alignment = \"center\"
lines_above = 0
lines_below = 2
width = 640
margin_x = 32
margin_y = 48
font_size = 20.0
background_opacity = 0.55
corner_radius = 12.0
avoid_taskbar = true
restart_on_crash = true
max_restart_attempts = 3
";

pub fn get_configuration_path() -> Result<PathBuf> {
    let configuration_directory = PROJECT_DIRECTORY.config_dir();
    create_dir_all(configuration_directory)?;
    return Ok(configuration_directory.join("Configuration.toml"));
}

pub fn get_runtime_state_path() -> Result<PathBuf> {
    let data_directory = PROJECT_DIRECTORY.data_dir();
    create_dir_all(data_directory)?;
    Ok(data_directory.join("runtime_state.json"))
}

pub static CONFIGURATION: LazyLock<RwLock<Configuration>> = LazyLock::new(|| {
    fn get_configuration() -> Result<Configuration> {
        logger!().add_entry(
            EntryId::Configuration,
            logger::Entry::new(String::from("Getting configuration")),
        );
        let configuration_path = get_configuration_path()?;

        let configuration_file_result = read(&configuration_path);
        if configuration_file_result.is_err() {
            write(&configuration_path, DEFAULT_CONFIGURATION_CONTENT)?;
        }

        let configuration_file = read(&configuration_path)?;
        let configuration: ConfigurationTemplate = toml::from_slice(&configuration_file)?;
        logger!()
            .get_entry(EntryId::Configuration)
            .unwrap()
            .complete("Loaded configuration");
        return Ok(configuration.into());
    }
    RwLock::new(get_configuration().unwrap_or(Configuration::default()))
});

#[macro_export]
macro_rules! configuration {
    () => {
        $crate::CONFIGURATION.read().unwrap()
    };
}

#[derive(Serialize, Deserialize)]
pub struct ThemeTemplate {
    pub primary: String,
    pub secondary: String,
    pub accent: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadFormat {
    #[default]
    Mp3,
    Mp4,
}

impl DownloadFormat {
    pub fn from_config_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "mp3" => Self::Mp3,
            "mp4" => Self::Mp4,
            other => {
                log::warn!(
                    "Unknown streaming.download_format '{}', falling back to mp3",
                    other
                );
                Self::Mp3
            }
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Mp4 => "mp4",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Mp4Preset {
    #[default]
    Original,
    Balanced,
    Compact,
    Custom,
}

impl Mp4Preset {
    pub fn from_config_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "original" => Self::Original,
            "balanced" => Self::Balanced,
            "compact" => Self::Compact,
            "custom" => Self::Custom,
            other => {
                log::warn!(
                    "Unknown streaming.mp4.preset '{}', falling back to original",
                    other
                );
                Self::Original
            }
        }
    }
}

fn default_mp4_preset() -> String {
    "original".to_string()
}

fn default_download_format() -> String {
    "mp3".to_string()
}

fn default_ffmpeg_path() -> String {
    "ffmpeg".to_string()
}

fn normalize_encoder_preset(s: &str) -> String {
    const VALID: &[&str] = &[
        "ultrafast",
        "superfast",
        "veryfast",
        "faster",
        "fast",
        "medium",
        "slow",
        "slower",
        "veryslow",
    ];
    let lower = s.trim().to_ascii_lowercase();
    if VALID.contains(&lower.as_str()) {
        lower
    } else {
        log::warn!(
            "Unknown streaming.mp4.encoder_preset '{}', falling back to medium",
            s
        );
        "medium".to_string()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Mp4Template {
    #[serde(default = "default_mp4_preset")]
    pub preset: String,
    #[serde(default)]
    pub crf: Option<u8>,
    #[serde(default)]
    pub encoder_preset: Option<String>,
    #[serde(default)]
    pub audio_bitrate: Option<String>,
    #[serde(default)]
    pub max_height: Option<u32>,
    #[serde(default)]
    pub faststart: Option<bool>,
}

impl Default for Mp4Template {
    fn default() -> Self {
        Self {
            preset: default_mp4_preset(),
            crf: None,
            encoder_preset: None,
            audio_bitrate: None,
            max_height: None,
            faststart: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Mp4Config {
    pub preset: Mp4Preset,
    pub crf: Option<u8>,
    pub encoder_preset: Option<String>,
    pub audio_bitrate: Option<String>,
    pub max_height: Option<u32>,
    pub faststart: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedMp4Profile {
    pub reencode_video: bool,
    pub crf: u8,
    pub encoder_preset: String,
    pub audio_bitrate: String,
    pub max_height: Option<u32>,
    pub faststart: bool,
}

impl From<Mp4Template> for Mp4Config {
    fn from(val: Mp4Template) -> Self {
        Self {
            preset: Mp4Preset::from_config_str(&val.preset),
            crf: val.crf.map(|c| c.min(51)),
            encoder_preset: val.encoder_preset.map(|s| normalize_encoder_preset(&s)),
            audio_bitrate: val
                .audio_bitrate
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            max_height: val.max_height.filter(|&h| h > 0),
            faststart: val.faststart,
        }
    }
}

impl Mp4Config {
    pub fn resolve_profile(&self) -> ResolvedMp4Profile {
        let (base_reencode, base_crf, base_enc_preset, base_audio_bitrate, base_max_height) =
            match self.preset {
                Mp4Preset::Original => (false, 23, "medium", "256k", None),
                Mp4Preset::Balanced => (true, 23, "medium", "192k", None),
                Mp4Preset::Compact => (true, 28, "medium", "128k", Some(720)),
                Mp4Preset::Custom => (true, 23, "medium", "192k", None),
            };

        let reencode_video =
            base_reencode || self.crf.is_some() || self.encoder_preset.is_some();

        ResolvedMp4Profile {
            reencode_video,
            crf: self.crf.unwrap_or(base_crf),
            encoder_preset: self
                .encoder_preset
                .clone()
                .unwrap_or_else(|| base_enc_preset.to_string()),
            audio_bitrate: self
                .audio_bitrate
                .clone()
                .unwrap_or_else(|| base_audio_bitrate.to_string()),
            max_height: self.max_height.or(base_max_height),
            faststart: self.faststart.unwrap_or(true),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct StreamingTemplate {
    #[serde(default = "default_streaming_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub streaming_mode: bool,
    #[serde(default = "default_recommendations_per_fetch")]
    pub recommendations_per_fetch: usize,
    #[serde(default = "default_listenbrainz_mode")]
    pub listenbrainz_mode: String,
    #[serde(default = "default_ytdlp_path")]
    pub ytdlp_path: String,
    #[serde(default = "default_ffmpeg_path")]
    pub ffmpeg_path: String,
    #[serde(default = "default_download_format")]
    pub download_format: String,
    #[serde(default)]
    pub download_directory: String,
    #[serde(default = "default_recommendations_cache_limit")]
    pub recommendations_cache_limit: usize,
    #[serde(default)]
    pub mp4: Mp4Template,
    #[serde(default)]
    pub metadata: MetadataTemplate,
}

impl Default for StreamingTemplate {
    fn default() -> Self {
        Self {
            enabled: true,
            streaming_mode: false,
            recommendations_per_fetch: 8,
            listenbrainz_mode: "easy".to_string(),
            ytdlp_path: "yt-dlp".to_string(),
            ffmpeg_path: "ffmpeg".to_string(),
            download_format: "mp3".to_string(),
            download_directory: String::new(),
            recommendations_cache_limit: 30,
            mp4: Mp4Template::default(),
            metadata: MetadataTemplate::default(),
        }
    }
}

fn default_played_history_limit() -> usize {
    500
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MetadataTemplate {
    #[serde(default = "default_true")]
    pub embed_in_audio: bool,
    #[serde(default = "default_true")]
    pub index_on_streaming: bool,
    #[serde(default)]
    pub backfill_missing: bool,
    #[serde(default)]
    pub backfill_recommendations: bool,
    #[serde(default = "default_backfill_cooldown_hours")]
    pub backfill_cooldown_hours: u64,
    #[serde(default = "default_played_history_limit")]
    pub played_history_limit: usize,
}

impl Default for MetadataTemplate {
    fn default() -> Self {
        Self {
            embed_in_audio: true,
            index_on_streaming: true,
            backfill_missing: false,
            backfill_recommendations: false,
            backfill_cooldown_hours: default_backfill_cooldown_hours(),
            played_history_limit: default_played_history_limit(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MetadataConfig {
    pub embed_in_audio: bool,
    pub index_on_streaming: bool,
    pub backfill_missing: bool,
    pub backfill_recommendations: bool,
    pub backfill_cooldown_hours: u64,
    pub played_history_limit: usize,
}

impl From<MetadataTemplate> for MetadataConfig {
    fn from(val: MetadataTemplate) -> Self {
        Self {
            embed_in_audio: val.embed_in_audio,
            index_on_streaming: val.index_on_streaming,
            backfill_missing: val.backfill_missing,
            backfill_recommendations: val.backfill_recommendations,
            backfill_cooldown_hours: val.backfill_cooldown_hours,
            played_history_limit: val.played_history_limit,
        }
    }
}

impl Default for MetadataConfig {
    fn default() -> Self {
        MetadataTemplate::default().into()
    }
}

fn default_streaming_enabled() -> bool {
    true
}
fn default_recommendations_per_fetch() -> usize {
    8
}
fn default_recommendations_cache_limit() -> usize {
    30
}
fn default_listenbrainz_mode() -> String {
    "easy".to_string()
}
fn default_ytdlp_path() -> String {
    "yt-dlp".to_string()
}
fn default_restore_last_playlist() -> bool {
    true
}

fn default_backfill_cooldown_hours() -> u64 {
    24
}

fn default_ai_upgrade_cooldown_hours() -> u64 {
    168
}

fn default_alignment_model_tier() -> String {
    "auto".to_string()
}

fn default_alignment_vocal_separation() -> String {
    "adaptive".to_string()
}

fn default_alignment_min_confidence() -> f32 {
    0.45
}

fn default_alignment_confidence_mode() -> String {
    "mean".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AlignmentTemplate {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_align_on_download: bool,
    #[serde(default = "default_true")]
    pub auto_align_on_backfill: bool,
    #[serde(default = "default_true")]
    pub calibrate_offsets: bool,
    #[serde(default = "default_alignment_model_tier")]
    pub model_tier: String,
    #[serde(default = "default_alignment_vocal_separation")]
    pub vocal_separation: String,
    #[serde(default = "default_true")]
    pub auto_download_models: bool,
    #[serde(default = "default_alignment_min_confidence")]
    pub min_confidence: f32,
    #[serde(default = "default_alignment_confidence_mode")]
    pub confidence_mode: String,
}

impl Default for AlignmentTemplate {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_align_on_download: true,
            auto_align_on_backfill: true,
            calibrate_offsets: true,
            model_tier: default_alignment_model_tier(),
            vocal_separation: default_alignment_vocal_separation(),
            auto_download_models: true,
            min_confidence: default_alignment_min_confidence(),
            confidence_mode: default_alignment_confidence_mode(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LyricsTemplate {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub prefer_synced: bool,
    #[serde(default = "default_true")]
    pub save_lrc_file: bool,
    #[serde(default = "default_true")]
    pub embed_in_audio: bool,
    #[serde(default)]
    pub apple_developer_token: Option<String>,
    #[serde(default)]
    pub genius_access_token: Option<String>,
    #[serde(default)]
    pub backfill_missing: bool,
    #[serde(default)]
    pub backfill_recommendations: bool,
    #[serde(default = "default_backfill_cooldown_hours")]
    pub backfill_cooldown_hours: u64,
    #[serde(default = "default_ai_upgrade_cooldown_hours")]
    pub ai_upgrade_cooldown_hours: u64,
    #[serde(default)]
    pub alignment: AlignmentTemplate,
}

fn default_true() -> bool {
    true
}

impl Default for LyricsTemplate {
    fn default() -> Self {
        Self {
            enabled: true,
            prefer_synced: true,
            save_lrc_file: true,
            embed_in_audio: true,
            apple_developer_token: None,
            genius_access_token: None,
            backfill_missing: false,
            backfill_recommendations: false,
            backfill_cooldown_hours: default_backfill_cooldown_hours(),
            ai_upgrade_cooldown_hours: default_ai_upgrade_cooldown_hours(),
            alignment: AlignmentTemplate::default(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayPosition {
    TopLeft,
    TopCenter,
    TopRight,
    Center,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl OverlayPosition {
    pub fn from_config_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "top-left" => Self::TopLeft,
            "top-center" => Self::TopCenter,
            "top-right" => Self::TopRight,
            "center" => Self::Center,
            "bottom-left" => Self::BottomLeft,
            "bottom-center" => Self::BottomCenter,
            "bottom-right" => Self::BottomRight,
            other => {
                log::warn!(
                    "Unknown lyrics_layer.position '{}', falling back to bottom-center",
                    other
                );
                Self::BottomCenter
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TextAlignment {
    Left,
    Center,
    Right,
}

impl TextAlignment {
    pub fn from_config_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Self::Left,
            "center" => Self::Center,
            "right" => Self::Right,
            other => {
                log::warn!(
                    "Unknown lyrics_layer.text_alignment '{}', falling back to center",
                    other
                );
                Self::Center
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayThemeMode {
    #[default]
    Terminal,
    Os,
}

impl OverlayThemeMode {
    pub fn from_config_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "terminal" => Self::Terminal,
            "os" => Self::Os,
            other => {
                log::warn!(
                    "Unknown lyrics_layer.theme '{}', falling back to terminal",
                    other
                );
                Self::Terminal
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LyricsLayerTemplate {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_layer_theme")]
    pub theme: String,
    #[serde(default = "default_layer_position")]
    pub position: String,
    #[serde(default = "default_layer_alignment")]
    pub text_alignment: String,
    #[serde(default)]
    pub lines_above: usize,
    #[serde(default = "default_lines_below")]
    pub lines_below: usize,
    #[serde(default = "default_layer_width")]
    pub width: u32,
    #[serde(default = "default_layer_margin_x")]
    pub margin_x: i32,
    #[serde(default = "default_layer_margin_y")]
    pub margin_y: i32,
    #[serde(default = "default_layer_font_size")]
    pub font_size: f32,
    #[serde(default = "default_layer_bg_opacity")]
    pub background_opacity: f32,
    #[serde(default = "default_layer_corner_radius")]
    pub corner_radius: f32,
    #[serde(default = "default_true")]
    pub avoid_taskbar: bool,
    #[serde(default = "default_true")]
    pub restart_on_crash: bool,
    #[serde(default = "default_max_restart_attempts")]
    pub max_restart_attempts: u32,
}

fn default_layer_theme() -> String {
    "terminal".to_string()
}
fn default_layer_position() -> String {
    "bottom-center".to_string()
}
fn default_layer_alignment() -> String {
    "center".to_string()
}
fn default_lines_below() -> usize {
    2
}
fn default_layer_width() -> u32 {
    640
}
fn default_layer_margin_x() -> i32 {
    32
}
fn default_layer_margin_y() -> i32 {
    48
}
fn default_layer_font_size() -> f32 {
    20.0
}
fn default_layer_bg_opacity() -> f32 {
    0.55
}
fn default_layer_corner_radius() -> f32 {
    12.0
}
fn default_max_restart_attempts() -> u32 {
    3
}

impl Default for LyricsLayerTemplate {
    fn default() -> Self {
        Self {
            enabled: false,
            theme: default_layer_theme(),
            position: default_layer_position(),
            text_alignment: default_layer_alignment(),
            lines_above: 0,
            lines_below: default_lines_below(),
            width: default_layer_width(),
            margin_x: default_layer_margin_x(),
            margin_y: default_layer_margin_y(),
            font_size: default_layer_font_size(),
            background_opacity: default_layer_bg_opacity(),
            corner_radius: default_layer_corner_radius(),
            avoid_taskbar: true,
            restart_on_crash: true,
            max_restart_attempts: default_max_restart_attempts(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ConfigurationTemplate {
    pub songs_directory: String,
    #[serde(default)]
    pub song_directories: Vec<String>,
    #[serde(default = "default_restore_last_playlist")]
    pub restore_last_playlist: bool,
    #[serde(default)]
    pub preshuffle: bool,
    pub discord_presence: bool,
    pub theme: ThemeTemplate,
    #[serde(default)]
    pub streaming: StreamingTemplate,
    #[serde(default)]
    pub lyrics: LyricsTemplate,
    #[serde(default, alias = "lyrics-layer")]
    pub lyrics_layer: LyricsLayerTemplate,
}

pub struct Theme {
    pub primary: Color,
    pub secondary: Color,
    pub accent: Color,
}

#[derive(Clone)]
pub struct StreamingConfig {
    pub enabled: bool,
    pub streaming_mode: bool,
    pub recommendations_per_fetch: usize,
    pub listenbrainz_mode: String,
    pub ytdlp_path: String,
    pub ffmpeg_path: String,
    pub download_format: DownloadFormat,
    pub download_directory: String,
    pub recommendations_cache_limit: usize,
    pub mp4: Mp4Config,
    pub metadata: MetadataConfig,
}

impl From<StreamingTemplate> for StreamingConfig {
    fn from(value: StreamingTemplate) -> Self {
        StreamingConfig {
            enabled: value.enabled,
            streaming_mode: value.streaming_mode,
            recommendations_per_fetch: value.recommendations_per_fetch,
            listenbrainz_mode: value.listenbrainz_mode,
            ytdlp_path: value.ytdlp_path,
            ffmpeg_path: value.ffmpeg_path,
            download_format: DownloadFormat::from_config_str(&value.download_format),
            download_directory: value.download_directory,
            recommendations_cache_limit: value.recommendations_cache_limit,
            mp4: value.mp4.into(),
            metadata: value.metadata.into(),
        }
    }
}

impl std::default::Default for StreamingConfig {
    fn default() -> Self {
        StreamingConfig {
            enabled: true,
            streaming_mode: false,
            recommendations_per_fetch: 8,
            listenbrainz_mode: "easy".to_string(),
            ytdlp_path: "yt-dlp".to_string(),
            ffmpeg_path: "ffmpeg".to_string(),
            download_format: DownloadFormat::Mp3,
            download_directory: String::new(),
            recommendations_cache_limit: 30,
            mp4: Mp4Config::default(),
            metadata: MetadataConfig::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AlignmentConfig {
    pub enabled: bool,
    pub auto_align_on_download: bool,
    pub auto_align_on_backfill: bool,
    pub calibrate_offsets: bool,
    pub model_tier: String,
    pub vocal_separation: String,
    pub auto_download_models: bool,
    pub min_confidence: f32,
    pub confidence_mode: String,
}

impl From<AlignmentTemplate> for AlignmentConfig {
    fn from(val: AlignmentTemplate) -> Self {
        Self {
            enabled: val.enabled,
            auto_align_on_download: val.auto_align_on_download,
            auto_align_on_backfill: val.auto_align_on_backfill,
            calibrate_offsets: val.calibrate_offsets,
            model_tier: val.model_tier,
            vocal_separation: val.vocal_separation,
            auto_download_models: val.auto_download_models,
            min_confidence: val.min_confidence.clamp(0.0, 1.0),
            confidence_mode: val.confidence_mode,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LyricsConfig {
    pub enabled: bool,
    pub prefer_synced: bool,
    pub save_lrc_file: bool,
    pub embed_in_audio: bool,
    pub apple_developer_token: Option<String>,
    pub genius_access_token: Option<String>,
    pub backfill_missing: bool,
    pub backfill_recommendations: bool,
    pub backfill_cooldown_hours: u64,
    pub ai_upgrade_cooldown_hours: u64,
    pub alignment: AlignmentConfig,
}

impl From<LyricsTemplate> for LyricsConfig {
    fn from(val: LyricsTemplate) -> Self {
        Self {
            enabled: val.enabled,
            prefer_synced: val.prefer_synced,
            save_lrc_file: val.save_lrc_file,
            embed_in_audio: val.embed_in_audio,
            apple_developer_token: val.apple_developer_token,
            genius_access_token: val.genius_access_token,
            backfill_missing: val.backfill_missing,
            backfill_recommendations: val.backfill_recommendations,
            backfill_cooldown_hours: val.backfill_cooldown_hours,
            ai_upgrade_cooldown_hours: val.ai_upgrade_cooldown_hours,
            alignment: val.alignment.into(),
        }
    }
}

impl Default for LyricsConfig {
    fn default() -> Self {
        LyricsTemplate::default().into()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LyricsLayerConfig {
    pub enabled: bool,
    pub theme: OverlayThemeMode,
    pub position: OverlayPosition,
    pub text_alignment: TextAlignment,
    pub lines_above: usize,
    pub lines_below: usize,
    pub width: u32,
    pub margin_x: i32,
    pub margin_y: i32,
    pub font_size: f32,
    pub background_opacity: f32,
    pub corner_radius: f32,
    pub avoid_taskbar: bool,
    pub restart_on_crash: bool,
    pub max_restart_attempts: u32,
}

impl From<LyricsLayerTemplate> for LyricsLayerConfig {
    fn from(val: LyricsLayerTemplate) -> Self {
        Self {
            enabled: val.enabled,
            theme: OverlayThemeMode::from_config_str(&val.theme),
            position: OverlayPosition::from_config_str(&val.position),
            text_alignment: TextAlignment::from_config_str(&val.text_alignment),
            lines_above: val.lines_above,
            lines_below: val.lines_below,
            width: val.width.max(160),
            margin_x: val.margin_x.max(0),
            margin_y: val.margin_y.max(0),
            font_size: val.font_size.max(8.0),
            background_opacity: val.background_opacity.clamp(0.0, 1.0),
            corner_radius: val.corner_radius.max(0.0),
            avoid_taskbar: val.avoid_taskbar,
            restart_on_crash: val.restart_on_crash,
            max_restart_attempts: val.max_restart_attempts,
        }
    }
}

impl Default for LyricsLayerConfig {
    fn default() -> Self {
        LyricsLayerTemplate::default().into()
    }
}

pub struct Configuration {
    pub songs_directory: String,
    pub song_directories: Vec<String>,
    pub restore_last_playlist: bool,
    pub preshuffle: bool,
    pub discord_presence: bool,
    pub theme: Theme,
    pub streaming: StreamingConfig,
    pub lyrics: LyricsConfig,
    pub lyrics_layer: LyricsLayerConfig,
}

impl From<ConfigurationTemplate> for Configuration {
    fn from(value: ConfigurationTemplate) -> Self {
        Configuration {
            songs_directory: value.songs_directory,
            song_directories: value.song_directories,
            restore_last_playlist: value.restore_last_playlist,
            preshuffle: value.preshuffle,
            discord_presence: value.discord_presence,
            theme: Theme {
                primary: color_from_string(value.theme.primary),
                secondary: color_from_string(value.theme.secondary),
                accent: color_from_string(value.theme.accent),
            },
            streaming: value.streaming.into(),
            lyrics: value.lyrics.into(),
            lyrics_layer: value.lyrics_layer.into(),
        }
    }
}

impl std::default::Default for Configuration {
    fn default() -> Self {
        Configuration {
            songs_directory: String::new(),
            song_directories: vec![],
            restore_last_playlist: true,
            preshuffle: false,
            discord_presence: false,
            theme: Theme {
                primary: Color::Reset,
                secondary: Color::DarkGrey,
                accent: Color::Blue,
            },
            streaming: StreamingConfig::default(),
            lyrics: LyricsConfig::default(),
            lyrics_layer: LyricsLayerConfig::default(),
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
struct RuntimeState {
    #[serde(default)]
    last_playlist: Option<String>,
}

pub fn load_last_playlist() -> Option<String> {
    let state_path = get_runtime_state_path().ok()?;
    let content = std::fs::read_to_string(state_path).ok()?;
    let state: RuntimeState = serde_json::from_str(&content).ok()?;
    state.last_playlist
}

pub fn save_last_playlist(path: String) -> Result<()> {
    let state_path = get_runtime_state_path()?;
    let state = RuntimeState {
        last_playlist: Some(path),
    };
    let content = serde_json::to_string_pretty(&state)?;
    std::fs::write(state_path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_configuration_template_defaults() {
        let content = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
        "#;
        let config_tmpl: ConfigurationTemplate = toml::from_str(content).unwrap();
        assert_eq!(config_tmpl.preshuffle, false);
        assert_eq!(config_tmpl.streaming.streaming_mode, false);
        assert_eq!(config_tmpl.streaming.recommendations_cache_limit, 30);

        let config: Configuration = config_tmpl.into();
        assert_eq!(config.preshuffle, false);
        assert_eq!(config.streaming.streaming_mode, false);
        assert_eq!(config.streaming.recommendations_cache_limit, 30);
    }

    #[test]
    fn test_configuration_template_custom_values() {
        let content = r#"
            songs_directory = "C:/Music"
            preshuffle = true
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            streaming_mode = true
            recommendations_cache_limit = 50
        "#;
        let config_tmpl: ConfigurationTemplate = toml::from_str(content).unwrap();
        assert_eq!(config_tmpl.preshuffle, true);
        assert_eq!(config_tmpl.streaming.streaming_mode, true);
        assert_eq!(config_tmpl.streaming.recommendations_cache_limit, 50);

        let config: Configuration = config_tmpl.into();
        assert_eq!(config.preshuffle, true);
        assert_eq!(config.streaming.streaming_mode, true);
        assert_eq!(config.streaming.recommendations_cache_limit, 50);
    }

    #[test]
    fn test_lyrics_backfill_config_defaults_and_legacy_compat() {
        let legacy_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [lyrics]
            enabled = true
            prefer_synced = true
            save_lrc_file = false
            embed_in_audio = true
        "#;
        let tmpl: ConfigurationTemplate = toml::from_str(legacy_toml).unwrap();
        let cfg: Configuration = tmpl.into();
        assert!(!cfg.lyrics.backfill_missing);
        assert!(!cfg.lyrics.backfill_recommendations);
        assert_eq!(cfg.lyrics.backfill_cooldown_hours, 24);
        assert_eq!(cfg.lyrics.genius_access_token, None);
    }

    #[test]
    fn test_lyrics_backfill_config_custom_values() {
        let custom_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [lyrics]
            enabled = true
            prefer_synced = false
            save_lrc_file = true
            embed_in_audio = false
            backfill_missing = true
            backfill_recommendations = true
            backfill_cooldown_hours = 12
            genius_access_token = "tok_123"
        "#;
        let tmpl: ConfigurationTemplate = toml::from_str(custom_toml).unwrap();
        let cfg: Configuration = tmpl.into();
        assert!(cfg.lyrics.backfill_missing);
        assert!(cfg.lyrics.backfill_recommendations);
        assert_eq!(cfg.lyrics.backfill_cooldown_hours, 12);
        assert_eq!(cfg.lyrics.genius_access_token.as_deref(), Some("tok_123"));
    }

    #[test]
    fn test_alignment_config_defaults_and_custom() {
        let legacy_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [lyrics]
            enabled = true
        "#;
        let legacy: Configuration = toml::from_str::<ConfigurationTemplate>(legacy_toml).unwrap().into();
        assert_eq!(legacy.lyrics.ai_upgrade_cooldown_hours, 168);
        assert!(!legacy.lyrics.alignment.enabled);
        assert!(legacy.lyrics.alignment.auto_align_on_download);
        assert!(legacy.lyrics.alignment.auto_align_on_backfill);
        assert!(legacy.lyrics.alignment.calibrate_offsets);
        assert_eq!(legacy.lyrics.alignment.model_tier, "auto");
        assert_eq!(legacy.lyrics.alignment.vocal_separation, "adaptive");
        assert!(legacy.lyrics.alignment.auto_download_models);
        assert!((legacy.lyrics.alignment.min_confidence - 0.45).abs() < 1.0e-6);
        assert_eq!(legacy.lyrics.alignment.confidence_mode, "mean");

        let custom_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [lyrics]
            enabled = true
            ai_upgrade_cooldown_hours = 72
            [lyrics.alignment]
            enabled = true
            auto_align_on_download = false
            auto_align_on_backfill = true
            calibrate_offsets = false
            model_tier = "multilingual"
            vocal_separation = "always"
            auto_download_models = false
            min_confidence = 0.62
            confidence_mode = "top50"
        "#;
        let custom: Configuration = toml::from_str::<ConfigurationTemplate>(custom_toml).unwrap().into();
        assert_eq!(custom.lyrics.ai_upgrade_cooldown_hours, 72);
        assert!(custom.lyrics.alignment.enabled);
        assert!(!custom.lyrics.alignment.auto_align_on_download);
        assert!(custom.lyrics.alignment.auto_align_on_backfill);
        assert!(!custom.lyrics.alignment.calibrate_offsets);
        assert_eq!(custom.lyrics.alignment.model_tier, "multilingual");
        assert_eq!(custom.lyrics.alignment.vocal_separation, "always");
        assert!(!custom.lyrics.alignment.auto_download_models);
        assert!((custom.lyrics.alignment.min_confidence - 0.62).abs() < 1.0e-6);
        assert_eq!(custom.lyrics.alignment.confidence_mode, "top50");
    }

    #[test]
    fn test_lyrics_layer_defaults_and_alias() {
        let legacy_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
        "#;
        let legacy_tmpl: ConfigurationTemplate = toml::from_str(legacy_toml).unwrap();
        let legacy_cfg: Configuration = legacy_tmpl.into();
        assert!(!legacy_cfg.lyrics_layer.enabled);
        assert_eq!(legacy_cfg.lyrics_layer.theme, OverlayThemeMode::Terminal);
        assert_eq!(legacy_cfg.lyrics_layer.position, OverlayPosition::BottomCenter);
        assert_eq!(legacy_cfg.lyrics_layer.text_alignment, TextAlignment::Center);
        assert_eq!(legacy_cfg.lyrics_layer.lines_above, 0);
        assert_eq!(legacy_cfg.lyrics_layer.lines_below, 2);
        assert_eq!(legacy_cfg.lyrics_layer.width, 640);
        assert_eq!(legacy_cfg.lyrics_layer.avoid_taskbar, true);
        assert_eq!(legacy_cfg.lyrics_layer.restart_on_crash, true);
        assert_eq!(legacy_cfg.lyrics_layer.max_restart_attempts, 3);

        let kebab_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }

            [lyrics-layer]
            enabled = true
            theme = "OS"
            position = "TOP-RIGHT"
            text_alignment = "right"
            lines_above = 1
            lines_below = 1
            width = 80
            font_size = 4.0
            background_opacity = 1.5
            corner_radius = -4.0
            avoid_taskbar = false
            restart_on_crash = false
            max_restart_attempts = 5
        "#;
        let kebab_tmpl: ConfigurationTemplate = toml::from_str(kebab_toml).unwrap();
        let kebab_cfg: Configuration = kebab_tmpl.into();
        assert!(kebab_cfg.lyrics_layer.enabled);
        assert_eq!(kebab_cfg.lyrics_layer.theme, OverlayThemeMode::Os);
        assert_eq!(kebab_cfg.lyrics_layer.position, OverlayPosition::TopRight);
        assert_eq!(kebab_cfg.lyrics_layer.text_alignment, TextAlignment::Right);
        assert_eq!(kebab_cfg.lyrics_layer.lines_above, 1);
        assert_eq!(kebab_cfg.lyrics_layer.lines_below, 1);
        assert_eq!(kebab_cfg.lyrics_layer.width, 160);
        assert_eq!(kebab_cfg.lyrics_layer.font_size, 8.0);
        assert_eq!(kebab_cfg.lyrics_layer.background_opacity, 1.0);
        assert_eq!(kebab_cfg.lyrics_layer.corner_radius, 0.0);
        assert!(!kebab_cfg.lyrics_layer.avoid_taskbar);
        assert!(!kebab_cfg.lyrics_layer.restart_on_crash);
        assert_eq!(kebab_cfg.lyrics_layer.max_restart_attempts, 5);
    }

    #[test]
    fn test_lyrics_layer_invalid_enum_fallbacks() {
        let invalid_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }

            [lyrics_layer]
            theme = "glass"
            position = "diagonal-corner"
            text_alignment = "justified"
        "#;
        let cfg: Configuration = toml::from_str::<ConfigurationTemplate>(invalid_toml)
            .unwrap()
            .into();
        assert_eq!(cfg.lyrics_layer.theme, OverlayThemeMode::Terminal);
        assert_eq!(cfg.lyrics_layer.position, OverlayPosition::BottomCenter);
        assert_eq!(cfg.lyrics_layer.text_alignment, TextAlignment::Center);

        let default_cfg: Configuration = toml::from_str::<ConfigurationTemplate>(DEFAULT_CONFIGURATION_CONTENT)
            .unwrap()
            .into();
        assert_eq!(default_cfg.lyrics_layer.theme, OverlayThemeMode::Terminal);
    }

    #[test]
    fn test_mp4_streaming_config_defaults_and_presets() {
        let legacy_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            enabled = true
        "#;
        let legacy_cfg: Configuration = toml::from_str::<ConfigurationTemplate>(legacy_toml)
            .unwrap()
            .into();
        assert_eq!(legacy_cfg.streaming.download_format, DownloadFormat::Mp3);
        assert_eq!(legacy_cfg.streaming.ffmpeg_path, "ffmpeg");
        assert_eq!(legacy_cfg.streaming.mp4.preset, Mp4Preset::Original);
        let orig = legacy_cfg.streaming.mp4.resolve_profile();
        assert!(!orig.reencode_video);
        assert_eq!(orig.audio_bitrate, "256k");
        assert_eq!(orig.max_height, None);
        assert!(orig.faststart);

        let balanced_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            download_format = "MP4"
            ffmpeg_path = "C:/tools/ffmpeg.exe"
            [streaming.mp4]
            preset = "balanced"
        "#;
        let balanced_cfg: Configuration = toml::from_str::<ConfigurationTemplate>(balanced_toml)
            .unwrap()
            .into();
        assert_eq!(balanced_cfg.streaming.download_format, DownloadFormat::Mp4);
        assert_eq!(balanced_cfg.streaming.ffmpeg_path, "C:/tools/ffmpeg.exe");
        let bal = balanced_cfg.streaming.mp4.resolve_profile();
        assert!(bal.reencode_video);
        assert_eq!(bal.crf, 23);
        assert_eq!(bal.encoder_preset, "medium");
        assert_eq!(bal.audio_bitrate, "192k");
        assert_eq!(bal.max_height, None);
        assert!(bal.faststart);

        let compact_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            download_format = "mp4"
            [streaming.mp4]
            preset = "compact"
        "#;
        let compact_cfg: Configuration = toml::from_str::<ConfigurationTemplate>(compact_toml)
            .unwrap()
            .into();
        let cmp = compact_cfg.streaming.mp4.resolve_profile();
        assert!(cmp.reencode_video);
        assert_eq!(cmp.crf, 28);
        assert_eq!(cmp.audio_bitrate, "128k");
        assert_eq!(cmp.max_height, Some(720));
    }

    #[test]
    fn test_mp4_streaming_config_overrides_clamping_and_fallbacks() {
        let override_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            download_format = "mp4"
            [streaming.mp4]
            preset = "original"
            crf = 99
            encoder_preset = "fast"
            audio_bitrate = "256k"
            max_height = 0
            faststart = false
        "#;
        let cfg: Configuration = toml::from_str::<ConfigurationTemplate>(override_toml)
            .unwrap()
            .into();
        let prof = cfg.streaming.mp4.resolve_profile();
        assert!(prof.reencode_video);
        assert_eq!(prof.crf, 51);
        assert_eq!(prof.encoder_preset, "fast");
        assert_eq!(prof.audio_bitrate, "256k");
        assert_eq!(prof.max_height, None);
        assert!(!prof.faststart);

        let original_capped_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            download_format = "mp4"
            [streaming.mp4]
            preset = "original"
            max_height = 1080
        "#;
        let capped_cfg: Configuration = toml::from_str::<ConfigurationTemplate>(original_capped_toml)
            .unwrap()
            .into();
        let capped_prof = capped_cfg.streaming.mp4.resolve_profile();
        assert!(!capped_prof.reencode_video);
        assert_eq!(capped_prof.max_height, Some(1080));

        let invalid_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            download_format = "avi"
            [streaming.mp4]
            preset = "turbo"
            encoder_preset = "ludicrous"
        "#;
        let invalid_cfg: Configuration = toml::from_str::<ConfigurationTemplate>(invalid_toml)
            .unwrap()
            .into();
        assert_eq!(invalid_cfg.streaming.download_format, DownloadFormat::Mp3);
        assert_eq!(invalid_cfg.streaming.mp4.preset, Mp4Preset::Original);
        assert_eq!(invalid_cfg.streaming.mp4.resolve_profile().encoder_preset, "medium");

        let default_cfg: Configuration =
            toml::from_str::<ConfigurationTemplate>(DEFAULT_CONFIGURATION_CONTENT)
                .unwrap()
                .into();
        assert_eq!(default_cfg.streaming.download_format, DownloadFormat::Mp3);
        assert_eq!(default_cfg.streaming.ffmpeg_path, "ffmpeg");
        assert_eq!(default_cfg.streaming.mp4.preset, Mp4Preset::Original);
    }

    #[test]
    fn test_streaming_metadata_config_defaults_and_overrides() {
        let legacy_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            enabled = true
        "#;
        let legacy_cfg: Configuration =
            toml::from_str::<ConfigurationTemplate>(legacy_toml)
                .unwrap()
                .into();
        assert!(legacy_cfg.streaming.metadata.embed_in_audio);
        assert!(legacy_cfg.streaming.metadata.index_on_streaming);
        assert!(!legacy_cfg.streaming.metadata.backfill_missing);
        assert!(!legacy_cfg.streaming.metadata.backfill_recommendations);
        assert_eq!(legacy_cfg.streaming.metadata.backfill_cooldown_hours, 24);
        assert_eq!(legacy_cfg.streaming.metadata.played_history_limit, 500);

        let custom_toml = r#"
            songs_directory = "C:/Music"
            discord_presence = false
            theme = { primary = "default", secondary = "dark-grey", accent = "blue" }
            [streaming]
            enabled = true
            [streaming.metadata]
            embed_in_audio = false
            index_on_streaming = false
            backfill_missing = true
            backfill_recommendations = true
            backfill_cooldown_hours = 12
            played_history_limit = 250
        "#;
        let custom_cfg: Configuration =
            toml::from_str::<ConfigurationTemplate>(custom_toml)
                .unwrap()
                .into();
        assert!(!custom_cfg.streaming.metadata.embed_in_audio);
        assert!(!custom_cfg.streaming.metadata.index_on_streaming);
        assert!(custom_cfg.streaming.metadata.backfill_missing);
        assert!(custom_cfg.streaming.metadata.backfill_recommendations);
        assert_eq!(custom_cfg.streaming.metadata.backfill_cooldown_hours, 12);
        assert_eq!(custom_cfg.streaming.metadata.played_history_limit, 250);

        let default_cfg: Configuration =
            toml::from_str::<ConfigurationTemplate>(DEFAULT_CONFIGURATION_CONTENT)
                .unwrap()
                .into();
        assert!(default_cfg.streaming.metadata.embed_in_audio);
        assert!(default_cfg.streaming.metadata.index_on_streaming);
        assert!(!default_cfg.streaming.metadata.backfill_missing);
        assert_eq!(default_cfg.streaming.metadata.played_history_limit, 500);
    }
}
