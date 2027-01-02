pub mod align_adapter;
pub mod backfill;
pub mod cache;
pub mod coordinator;
pub mod feedback;
pub mod guidelines;
pub mod http;
pub mod library;
pub mod lyrics;
pub mod recommend;
pub mod scoring;
pub mod session;
pub mod tags;
pub mod track_cache;
pub mod ytdlp;

#[allow(unused_imports)]
pub use backfill::{
    BackfillTarget, MetadataBackfillMode, MetadataBackfillSummary, NetworkMetadataBackend,
    TrackMetadataUpdate, run_metadata_backfill_with_backend, scan_cached_playlist_profiles,
};
#[allow(unused_imports)]
pub use cache::{
    BackfillStatus, LyricsBackfillCache, normalize_cache_key, prune_cache, record_download,
};
pub use coordinator::StreamingCoordinator;
#[allow(unused_imports)]
pub use feedback::{PlaybackOutcome, StopReason, classify_playback_outcome};
#[allow(unused_imports)]
pub use guidelines::{GuidelineStrictness, PlaylistGuidelines, load_playlist_guidelines};
pub use library::LibraryIndex;
#[allow(unused_imports)]
pub use lyrics::{
    LocalLyricsState, LyricsQuery, SyncGranularity, TrackLyrics, fetch_best_lyrics,
    inspect_local_lyrics_state, is_strict_upgrade, load_lyrics_for_track, should_attempt_upgrade,
    state_to_backfill_status,
};
pub use recommend::{RecommendedTrack, StreamingConfigSnapshot};
#[allow(unused_imports)]
pub use session::{DownloadOptions, DownloadOrigin, RefreshMode, StreamingEvent, StreamingSession};
#[allow(unused_imports)]
pub use tags::TagProfile;
#[allow(unused_imports)]
pub use track_cache::TRACK_METADATA_CACHE_FILE;
