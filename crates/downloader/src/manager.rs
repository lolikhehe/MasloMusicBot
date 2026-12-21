//! Cold-path orchestration: metadata resolution, in-flight deduplication,
//! bounded downloads, cover/tag preparation and cache recording.

use crate::zip::{
    AsyncTempDir, MAX_ZIP_BYTES, ZipOutcome, ZipWriter, exceeds_track_cap, zip_entry_name,
};
use audio;
use common::config::Config;
use common::domain::{
    Album, AlbumRef, AlbumSearchResult, CachedTrack, DownloadTarget, Provider, SearchResult,
    TrackKey, TrackMeta, TrackRequest,
};
use common::error::{AppResult, DownloadError};
use moka::future::Cache;
use providers::external::{AlbumFacts, ExternalResolver};
use providers::ytdlp::YtDlp;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use storage::Db;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

#[derive(Clone)]
pub struct PreparedAudio {
    pub meta: TrackMeta,
    pub audio_path: PathBuf,
    /// Full-size cover embedded into the audio tags.
    pub cover_path: Option<PathBuf>,
    /// Small (<200 KB) cover for Telegram's `thumbnail` parameter.
    pub thumb_path: Option<PathBuf>,
    /// Holds the temporary directory alive until the audio file is consumed.
    _dir: Arc<AsyncTempDir>,
    /// Keeps the singleflight entry alive until this audio (and every waiter's
    /// clone) is dropped, i.e. after the file id has been recorded.
    _inflight_guard: Option<Arc<InflightGuard>>,
}

impl PreparedAudio {
    pub fn file_name(&self) -> String {
        let extension = self
            .audio_path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("m4a");
        audio::safe_filename(&self.meta, extension)
    }
}

/// Optional ffmpeg post-processing. Failures are non-fatal: the original
/// prepared audio is kept so a bad ffmpeg invocation cannot lose a download.
pub async fn postprocess_audio(
    prepared: &mut PreparedAudio,
    format: &str,
    normalize: bool,
    ffmpeg_path: &str,
    ffmpeg_threads: u8,
) {
    let extension: String = match format {
        "m4a" => "m4a".to_owned(),
        "mp3" => "mp3".to_owned(),
        "flac" => "flac".to_owned(),
        "opus" => "opus".to_owned(),
        "auto" | "" => {
            if !normalize {
                return;
            }
            prepared
                .audio_path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("m4a")
                .to_owned()
        }
        _ => return,
    };
    let current_ext = prepared
        .audio_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("m4a");
    if !normalize && current_ext.eq_ignore_ascii_case(&extension) {
        return;
    }

    let filter_arg = if normalize {
        if let Some(gain_db) =
            audio::compute_normalization_gain_db(prepared.audio_path.clone(), -16.0, -1.5).await
        {
            if gain_db.abs() < 0.25 && current_ext.eq_ignore_ascii_case(&extension) {
                return;
            }
            Some(format!("volume={gain_db:.2}dB"))
        } else {
            Some("loudnorm=I=-16:TP=-1.5:LRA=11".to_owned())
        }
    } else {
        None
    };

    let stem = prepared
        .audio_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("audio");
    let target = prepared
        .audio_path
        .with_file_name(format!("{stem}.{}.{extension}", uuid::Uuid::new_v4()));

    let threads_arg = ffmpeg_threads.max(1).to_string();
    let mut command = tokio::process::Command::new(ffmpeg_path);
    command
        .env("MALLOC_ARENA_MAX", "2")
        .arg("-nostdin")
        .arg("-y")
        .arg("-loglevel")
        .arg("error")
        .arg("-threads")
        .arg(&threads_arg)
        .arg("-i")
        .arg(&prepared.audio_path)
        .arg("-vn");
    if let Some(filter) = &filter_arg {
        command.arg("-af").arg(filter);
    }
    match extension.as_str() {
        "mp3" => {
            command.args(["-c:a", "libmp3lame", "-b:a", "192k"]);
        }
        "m4a" => {
            command.args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]);
        }
        "flac" => {
            command.args(["-c:a", "flac"]);
        }
        "opus" => {
            command.args(["-c:a", "libopus", "-b:a", "128k"]);
        }
        _ => {}
    }
    command.kill_on_drop(true).arg(&target);

    match tokio::time::timeout(Duration::from_secs(30), command.output()).await {
        Ok(Ok(output))
            if output.status.success()
                && tokio::fs::metadata(&target)
                    .await
                    .is_ok_and(|metadata| metadata.len() > 0) =>
        {
            audio::tag_audio(
                target.clone(),
                prepared.meta.clone(),
                prepared.cover_path.clone(),
            )
            .await;
            prepared.audio_path = target;
            metrics::counter!("music_bot_audio_postprocessed_total").increment(1);
        }
        Ok(Ok(output)) => {
            let _ = tokio::fs::remove_file(&target).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(error = %stderr.trim(), "ffmpeg post-processing failed; keeping original audio");
        }
        Ok(Err(error)) => {
            let _ = tokio::fs::remove_file(&target).await;
            warn!(%error, "could not spawn ffmpeg; keeping original audio");
        }
        Err(_) => {
            let _ = tokio::fs::remove_file(&target).await;
            warn!("ffmpeg post-processing timed out; keeping original audio");
        }
    }
}

/// Aborts a detached cover task on every exit path. Dropping a bare
/// `JoinHandle` only detaches it, which would leave an ffmpeg child writing
/// into a `TempDir` that is deleted as soon as the download fails.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.as_ref() {
            handle.abort();
        }
    }
}

impl<T> AbortOnDrop<T> {
    /// Await in place so the handle stays owned by the guard (and is aborted
    /// by its Drop if this wait is cancelled by a timeout).
    async fn wait(&mut self) -> Result<T, tokio::task::JoinError> {
        let handle = self.0.as_mut().expect("cover join handle");
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *handle).poll(cx)).await
    }
}

type InflightResult = Result<PreparedAudio, Arc<DownloadError>>;
/// (track, quality, hq_cover) — cover quality is per-request, so a piggybacker
/// must not inherit the leader's cover choice.
type InflightKey = (TrackKey, u32, bool);

/// ZIP downloads share one sentinel user bucket; the real limiter is the
/// dedicated `zip_semaphore` held for the whole `zip_album` build.
const ZIP_USER_ID: i64 = 0;

/// How many recent (bytes, download_secs) samples feed the speed estimate.
const SPEED_SAMPLE_CAPACITY: usize = 16;

/// Mean bytes/sec over the recent samples, or `None` with no data.
fn mean_bps(samples: &VecDeque<(u64, u64)>) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let bytes: u64 = samples.iter().map(|(bytes, _)| *bytes).sum();
    let secs: u64 = samples.iter().map(|(_, secs)| *secs).sum();
    (secs > 0).then(|| bytes as f64 / secs as f64)
}

/// Pure ETA formula: bytes = duration_secs * quality_kbps * 1000 / 8, so
/// seconds = bytes / speed, floored at 1. `quality_kbps == 0` is the
/// FLAC-lossless sentinel — estimate those with a typical lossless rate
/// instead of multiplying by zero.
fn download_secs_for(duration_secs: u32, quality_kbps: u32, speed_bps: f64) -> f64 {
    if !speed_bps.is_finite() || speed_bps <= 0.0 {
        return 1.0;
    }
    let kbps = if quality_kbps == 0 {
        1000
    } else {
        quality_kbps
    };
    let bytes = f64::from(duration_secs) * f64::from(kbps) * 125.0;
    let secs = bytes / speed_bps;
    if secs.is_finite() { secs.max(1.0) } else { 1.0 }
}

/// Same ETA formula as [`DownloadManager::estimate_download_secs`] but driven by
/// a speed published by another replica, for queue-average estimates.
pub fn estimate_secs_from_bps(duration_secs: u32, quality_kbps: u32, speed_bps: f64) -> f64 {
    download_secs_for(duration_secs, quality_kbps, speed_bps)
}

/// Decrements the inflight gauge on **every** exit path, including cancellation
/// of the leader future (a plain decrement after `.await` leaks on cancel).
struct InflightMetricGuard;

impl InflightMetricGuard {
    fn new() -> Self {
        metrics::gauge!("music_bot_downloads_inflight").increment(1.0);
        Self
    }
}

impl Drop for InflightMetricGuard {
    fn drop(&mut self) {
        metrics::gauge!("music_bot_downloads_inflight").decrement(1.0);
    }
}

/// Removes this in-flight entry on **every** exit path, including a panic in
/// the leader. The leader holds one armed guard while downloading; on success
/// it disarms that guard and an identical guard travels inside the returned
/// `PreparedAudio`, keeping the entry alive until every consumer (which shares
/// it via `Arc`) has dropped its copy — i.e. after the file id is recorded.
struct InflightGuard {
    inflight: Arc<Mutex<HashMap<InflightKey, watch::Sender<Option<InflightResult>>>>>,
    key: InflightKey,
    armed: bool,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut map = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(&self.key);
        metrics::gauge!("music_bot_downloads_queued").set(map.len() as f64);
    }
}

pub struct DownloadManager {
    config: Arc<Config>,
    db: Db,
    ytdlp: YtDlp,
    external: ExternalResolver,
    cover_client: reqwest::Client,
    semaphore: Arc<Semaphore>,
    /// Caps whole-album ZIP builds: several concurrent 900 MB archives OOM the
    /// 2 GB container, so only one is allowed to build at a time.
    zip_semaphore: Arc<Semaphore>,
    /// Recent honest network-speed samples: (bytes, download-phase seconds).
    speed_samples: Arc<Mutex<VecDeque<(u64, u64)>>>,
    inflight: Arc<Mutex<HashMap<InflightKey, watch::Sender<Option<InflightResult>>>>>,
    user_semaphores: Cache<i64, Arc<Semaphore>>,
    search_cache: Cache<String, Vec<SearchResult>>,
    album_search_cache: Cache<String, Vec<AlbumSearchResult>>,
}

impl DownloadManager {
    pub fn new(config: Arc<Config>, db: Db, ytdlp: YtDlp, external: ExternalResolver) -> Self {
        let cover_client = providers::http::client(Duration::from_secs(20)).unwrap_or_default();
        let search_cap = if config.low_memory { 300 } else { 1_000 };
        let user_cap = if config.low_memory { 1_000 } else { 5_000 };
        let search_cache = Cache::builder()
            .max_capacity(search_cap)
            .time_to_live(Duration::from_secs(600))
            .build();
        let album_search_cache = Cache::builder()
            .max_capacity(search_cap)
            .time_to_live(Duration::from_secs(600))
            .build();
        let user_semaphores = Cache::builder()
            .max_capacity(user_cap)
            .time_to_idle(Duration::from_secs(3600))
            .build();
        Self {
            semaphore: Arc::new(Semaphore::new(config.max_concurrent_downloads)),
            zip_semaphore: Arc::new(Semaphore::new(1)),
            speed_samples: Arc::new(Mutex::new(VecDeque::with_capacity(SPEED_SAMPLE_CAPACITY))),
            config,
            db,
            ytdlp,
            external,
            cover_client,
            inflight: Arc::new(Mutex::new(HashMap::new())),
            user_semaphores,
            search_cache,
            album_search_cache,
        }
    }

    /// Mean bytes/sec measured over the last few completed downloads (network
    /// phase only: queue wait, cover work and Telegram upload are excluded).
    /// `None` until at least one download has been recorded.
    pub fn download_speed_bps(&self) -> Option<f64> {
        let samples = self
            .speed_samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        mean_bps(&samples)
    }

    /// Estimated download time in seconds for a track of `duration_secs` at
    /// `quality_kbps`, derived from the recent network speed. `None` when no
    /// samples exist yet. Never below 1 second.
    pub fn estimate_download_secs(&self, duration_secs: u32, quality_kbps: u32) -> Option<f64> {
        self.download_speed_bps()
            .map(|speed| download_secs_for(duration_secs, quality_kbps, speed))
    }

    fn record_speed_sample(&self, bytes: u64, download_secs: u64) {
        let mut samples = self
            .speed_samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if samples.len() == SPEED_SAMPLE_CAPACITY {
            samples.pop_front();
        }
        // Floor at 1s so a sub-second download cannot divide by zero later.
        samples.push_back((bytes, download_secs.max(1)));
    }

    pub async fn get_cached(&self, key: &TrackKey, quality: u32) -> AppResult<Option<CachedTrack>> {
        self.db.get_track(key, quality).await
    }

    pub async fn touch_cached(&self, key: &TrackKey, quality: u32) {
        // The reply to the user must not wait for this bookkeeping write:
        // it can take as long as a Postgres roundtrip takes on a busy host.
        let db = self.db.clone();
        let key = key.clone();
        tokio::spawn(async move {
            if let Err(error) = db.touch_track(&key, quality).await {
                warn!(%error, key = %key, "could not touch cache entry");
            }
        });
    }

    pub async fn purge(&self, key: &TrackKey) -> AppResult<bool> {
        self.db.purge_track(key).await
    }

    /// Record a track in the cache. `size_bytes` is the actual audio size.
    /// `chat_id`/`message_id` point at the message that carried the audio so a
    /// later cache hit can copy it instead of resending by file_id.
    #[allow(clippy::too_many_arguments)]
    pub async fn record(
        &self,
        request: &TrackRequest,
        meta: &TrackMeta,
        file_id: String,
        file_unique_id: String,
        quality: u32,
        size_bytes: Option<i64>,
        chat_id: Option<i64>,
        message_id: Option<i64>,
    ) -> AppResult<()> {
        self.db
            .put_track(
                &CachedTrack {
                    key: request.key.clone(),
                    file_id,
                    file_unique_id,
                    source_url: request.source_url.clone(),
                    provider: request.provider,
                    meta: meta.clone(),
                    chat_id,
                    message_id,
                },
                quality,
                size_bytes,
                chat_id,
                message_id,
            )
            .await
    }

    /// Search for tracks. `preferred` is the user's `/settings` choice; it is
    /// honored when allowed by the operator's SEARCH_PROVIDERS allow-list,
    /// falling back automatically across remaining allowed providers when one
    /// fails, times out, or returns nothing.
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        preferred: Provider,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        let normalized = query.trim().to_lowercase();
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        let mut sources: Vec<Provider> = Vec::new();
        for candidate in [
            preferred,
            Provider::YouTube,
            Provider::SoundCloud,
            Provider::Deezer,
        ] {
            if self.config.search_providers.contains(&candidate) && !sources.contains(&candidate) {
                sources.push(candidate);
            }
        }
        for candidate in &self.config.search_providers {
            if !sources.contains(candidate) {
                sources.push(*candidate);
            }
        }
        if sources.is_empty() {
            warn!("no search source allowed by SEARCH_PROVIDERS");
            return Ok(Vec::new());
        }
        if !self.config.search_providers.contains(&preferred) {
            warn!(%preferred, fallback = %sources[0], "user's search source not allowed by SEARCH_PROVIDERS; falling back");
        }

        let per_provider_timeout = self.config.metadata_timeout.min(Duration::from_secs(20));
        let mut last_error: Option<DownloadError> = None;
        let mut saw_empty = false;

        for source in sources {
            // The limit is part of the key: page turning re-asks with a bigger
            // limit and must not get the shorter first page back.
            let cache_key = format!("{}:{limit}:{normalized}", source.as_str());
            if let Some(cached) = self.search_cache.get(&cache_key).await
                && !cached.is_empty()
            {
                return Ok(cached);
            }
            // L2: Postgres-backed search cache survives restarts (10 min TTL).
            // The limit rides in the DB key's query slot.
            if let Ok(Some(payload)) = self
                .db
                .get_search_cache(source.as_str(), &format!("{limit}:{normalized}"))
                .await
                && let Ok(parsed) = serde_json::from_str::<Vec<SearchResult>>(&payload)
                && !parsed.is_empty()
            {
                self.search_cache.insert(cache_key, parsed.clone()).await;
                return Ok(parsed);
            }

            let attempt = tokio::time::timeout(per_provider_timeout, async {
                match source {
                    Provider::SoundCloud => self.ytdlp.search_soundcloud(query, limit).await,
                    Provider::Deezer => self.external.deezer_search(query, limit).await,
                    _ => self.ytdlp.search(query, limit).await,
                }
            })
            .await;

            match attempt {
                Ok(Ok(results)) if !results.is_empty() => {
                    self.search_cache.insert(cache_key, results.clone()).await;
                    if let Ok(payload) = serde_json::to_string(&results) {
                        let db = self.db.clone();
                        let provider = source.as_str().to_owned();
                        let query_key = format!("{limit}:{normalized}");
                        tokio::spawn(async move {
                            let _ = db
                                .put_search_cache(
                                    &provider,
                                    &query_key,
                                    &payload,
                                    Duration::from_secs(600),
                                )
                                .await;
                        });
                    }
                    return Ok(results);
                }
                Ok(Ok(_empty)) => {
                    debug!(%source, "search returned no results; trying next provider");
                    saw_empty = true;
                }
                Ok(Err(error)) => {
                    warn!(%source, %error, "search provider failed; trying next provider");
                    last_error = Some(error);
                }
                Err(_) => {
                    warn!(%source, "search provider timed out; trying next provider");
                    last_error = Some(DownloadError::SourceUnavailable(format!(
                        "{} search timed out",
                        source.display_name()
                    )));
                }
            }
        }

        if saw_empty {
            Ok(Vec::new())
        } else {
            Err(last_error.unwrap_or_else(|| {
                DownloadError::SourceUnavailable("all search providers failed".to_owned())
            }))
        }
    }

    /// Public playlist search for `/playlist <name>` (Deezer, no token).
    pub async fn search_playlists(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumSearchResult>, DownloadError> {
        self.external.deezer_playlist_search(query, limit).await
    }

    /// Search public album catalogs (Deezer + Apple Music) for `/alb <name>`.
    /// Failures on one source don't sink the other; both failing surfaces an
    /// error so the user knows the catalogs are unreachable, not empty.
    /// Candidates are deduplicated by (artist, title) and capped at `limit`.
    pub async fn search_albums(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumSearchResult>, DownloadError> {
        let normalized = query.trim().to_lowercase();
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 20);
        // The limit is part of the key: page turning re-asks with a bigger
        // limit and must not get the shorter first page back.
        let cache_key = format!("{limit}:{normalized}");
        if let Some(cached) = self.album_search_cache.get(&cache_key).await {
            return Ok(cached);
        }
        let (deezer, apple) = tokio::join!(
            self.external.deezer_album_search(query, limit),
            self.external.apple_album_search(query, limit),
        );
        let mut last_error = None;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for entry in [deezer, apple] {
            match entry {
                Ok(results) => {
                    for result in results {
                        if seen.insert(result.dedupe_key()) {
                            out.push(result);
                        }
                    }
                }
                Err(error) => {
                    warn!(%error, "album catalog search failed");
                    last_error = Some(error);
                }
            }
        }
        if out.is_empty()
            && let Some(error) = last_error
        {
            return Err(error);
        }
        out.truncate(limit);
        if !out.is_empty() {
            self.album_search_cache.insert(cache_key, out.clone()).await;
        }
        Ok(out)
    }

    /// iTunes tag lookup for the per-user album/genre tags feature; one
    /// public API call, metadata only. Bounded to 5 s so a slow API never
    /// holds the send. Returns None on any failure so the track still
    /// sends without tags.
    pub async fn itunes_tags(
        &self,
        query: &str,
        duration_secs: Option<u32>,
    ) -> Option<(String, Option<String>)> {
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.external.itunes_tags(query, duration_secs),
        )
        .await
        {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                warn!(%error, "iTunes tag lookup failed");
                None
            }
            Err(_) => {
                warn!("iTunes tag lookup timed out");
                None
            }
        }
    }

    /// Resolve missing collage artwork through the public Deezer catalog. One
    /// short metadata request, bounded to 6 s; `None` on any failure so the
    /// collage still renders with a placeholder cell.
    pub async fn artwork_url(
        &self,
        kind: providers::external::ArtworkKind,
        query: &str,
    ) -> Option<String> {
        match tokio::time::timeout(
            Duration::from_secs(6),
            self.external.deezer_artwork(kind, query),
        )
        .await
        {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                warn!(%error, "Deezer artwork lookup failed");
                None
            }
            Err(_) => {
                warn!("Deezer artwork lookup timed out");
                None
            }
        }
    }

    /// `/selftest` probe: one live search on `source`, bypassing both search
    /// caches so the timing reflects the real upstream round trip.
    pub async fn probe_search(
        &self,
        source: Provider,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        match source {
            Provider::SoundCloud => self.ytdlp.search_soundcloud(query, limit).await,
            Provider::Deezer => self.external.deezer_search(query, limit).await,
            _ => self.ytdlp.search(query, limit).await,
        }
    }

    /// `/selftest` probe: full ytdlprs metadata extraction for one URL (the
    /// step that breaks first when YouTube changes its player).
    pub async fn probe_metadata(&self, url: &str) -> Result<TrackMeta, DownloadError> {
        self.ytdlp.metadata(url).await.map(|info| info.meta)
    }

    /// Resolve just enough metadata to show a track in inline results without
    /// downloading it.
    pub async fn describe(&self, mut request: TrackRequest) -> Result<TrackRequest, DownloadError> {
        if !self.config.provider_enabled(request.provider) {
            return Err(DownloadError::ProviderDisabled(request.provider));
        }
        if request.provider.is_external() {
            self.external.resolve_track(&mut request).await?;
            return Ok(request);
        }
        if request.meta.is_none()
            && let DownloadTarget::Url(url) = &request.target
        {
            let info = self.ytdlp.metadata(url).await?;
            request.source_url.get_or_insert(info.source_url);
            request.meta = Some(info.meta);
        }
        Ok(request)
    }

    pub async fn resolve_album(&self, album: &AlbumRef) -> Result<Album, DownloadError> {
        if !self.config.provider_enabled(album.provider) {
            return Err(DownloadError::ProviderDisabled(album.provider));
        }
        if album.provider.is_external() {
            self.external
                .resolve_album(album, self.config.max_collection_tracks)
                .await
        } else {
            self.ytdlp
                .playlist(album, self.config.max_collection_tracks)
                .await
        }
    }

    /// Best-effort catalog facts for the album-info message: `None` when the
    /// source has nothing (non-Deezer albums, playlists, catalog misses).
    pub async fn album_facts(&self, album: &Album) -> Option<AlbumFacts> {
        if album.provider != Provider::Deezer {
            return None;
        }
        match self
            .external
            .deezer_album_facts(album.source_url.as_deref())
            .await
        {
            Ok(facts) => facts,
            Err(error) => {
                warn!(%error, "album facts unavailable");
                None
            }
        }
    }

    /// `/artist <name>`: the Deezer catalog's top tracks for the best match.
    pub async fn artist_top(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Option<Vec<SearchResult>>, DownloadError> {
        self.external.artist_top(query, limit).await
    }

    /// `/similar`: tracks from Deezer related artists, bounded to an 8s ceiling.
    pub async fn similar_tracks(
        &self,
        artist: &str,
        exclude_title: &str,
        limit: usize,
    ) -> Vec<SearchResult> {
        match tokio::time::timeout(
            Duration::from_secs(8),
            self.external
                .deezer_similar_tracks(artist, exclude_title, limit),
        )
        .await
        {
            Ok(Ok(items)) => items,
            Ok(Err(error)) => {
                warn!(%error, "deezer similar tracks lookup failed");
                Vec::new()
            }
            Err(_) => {
                warn!("deezer similar tracks lookup timed out");
                Vec::new()
            }
        }
    }

    /// Download once per key, even when several requests arrive together.
    /// `user_id` enforces the per-user cap on concurrently active downloads;
    /// cached sends never reach here and are not throttled by it.
    pub async fn prepare(
        &self,
        mut request: TrackRequest,
        quality: u32,
        user_id: i64,
        hq_cover: bool,
    ) -> Result<PreparedAudio, DownloadError> {
        if !self.config.provider_enabled(request.provider) {
            return Err(DownloadError::ProviderDisabled(request.provider));
        }

        let cache_key = (request.key.clone(), quality, hq_cover);
        let wait_timeout = self
            .config
            .download_timeout
            .saturating_mul(3)
            .saturating_add(Duration::from_secs(30));

        for _attempt in 0..3 {
            let existing_rx = {
                let inflight = self
                    .inflight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inflight.get(&cache_key).map(watch::Sender::subscribe)
            };

            let receiver = if let Some(rx) = existing_rx {
                Some(rx)
            } else {
                // Acquire the user download slot BEFORE registering as leader in
                // `inflight`, so a queued user does not stall followers as leader.
                let user_sem = self
                    .user_semaphores
                    .get_with(user_id, async {
                        Arc::new(Semaphore::new(self.config.max_active_downloads_per_user))
                    })
                    .await;
                let user_permit =
                    tokio::time::timeout(self.config.download_timeout, user_sem.acquire_owned())
                        .await
                        .map_err(|_| {
                            DownloadError::SourceUnavailable(
                                "timed out waiting for a user download slot".to_owned(),
                            )
                        })?
                        .map_err(|_| {
                            DownloadError::Internal("user download semaphore closed".to_owned())
                        })?;

                let (sender, receiver, queued) = {
                    let mut inflight = self
                        .inflight
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let (sender, receiver) = if let Some(existing) = inflight.get(&cache_key) {
                        (None, Some(existing.subscribe()))
                    } else {
                        let (tx, _rx) = watch::channel(None);
                        inflight.insert(cache_key.clone(), tx.clone());
                        (Some(tx), None)
                    };
                    (sender, receiver, inflight.len())
                };
                metrics::gauge!("music_bot_downloads_queued").set(queued as f64);

                if let Some(sender) = sender {
                    let _user_permit = user_permit;
                    let mut guard = InflightGuard {
                        inflight: Arc::clone(&self.inflight),
                        key: cache_key.clone(),
                        armed: true,
                    };
                    return match self.prepare_leader(request, quality, hq_cover).await {
                        Ok(mut prepared) => {
                            guard.armed = false;
                            // Follower copy intentionally has `_inflight_guard: None` to
                            // avoid an Arc reference cycle through the watch channel.
                            let follower_audio = prepared.clone();
                            prepared._inflight_guard = Some(Arc::new(InflightGuard {
                                inflight: Arc::clone(&self.inflight),
                                key: cache_key,
                                armed: true,
                            }));
                            let _ = sender.send(Some(Ok(follower_audio)));
                            Ok(prepared)
                        }
                        Err(error) => {
                            let _ = sender.send(Some(Err(Arc::new(error.clone()))));
                            Err(error)
                        }
                    };
                }
                drop(user_permit);
                receiver
            };

            if let Some(mut rx) = receiver {
                let outcome = tokio::time::timeout(wait_timeout, async {
                    rx.wait_for(Option::is_some)
                        .await
                        .map(|guard| guard.clone())
                })
                .await;
                match outcome {
                    Ok(Ok(Some(Ok(prepared)))) => return Ok(prepared),
                    Ok(Ok(Some(Err(error)))) => return Err((*error).clone()),
                    Ok(Ok(None)) => unreachable!("wait_for checked is_some"),
                    Ok(Err(_)) => {
                        // Leader dropped before publishing (cancelled/panicked):
                        // refresh from cache before retrying.
                        if let Ok(Some(cached)) = self.get_cached(&request.key, quality).await {
                            request.provider = cached.provider;
                            request.target = match &cached.source_url {
                                Some(url) if !cached.provider.is_external() => {
                                    DownloadTarget::Url(url.clone())
                                }
                                _ => DownloadTarget::Search(cached.meta.search_query()),
                            };
                            request.source_url = cached.source_url;
                            request.meta = Some(cached.meta);
                        }
                        continue;
                    }
                    Err(_) => {
                        return Err(DownloadError::SourceUnavailable(
                            "timed out waiting for the running download".to_owned(),
                        ));
                    }
                }
            }
        }

        Err(DownloadError::SourceUnavailable(
            "download leader aborted repeatedly".to_owned(),
        ))
    }

    async fn prepare_leader(
        &self,
        request: TrackRequest,
        quality: u32,
        hq_cover: bool,
    ) -> Result<PreparedAudio, DownloadError> {
        // RAII so a cancelled leader cannot drift the gauge.
        let _metric = InflightMetricGuard::new();
        self.prepare_leader_inner(request, quality, hq_cover).await
    }

    async fn prepare_leader_inner(
        &self,
        mut request: TrackRequest,
        quality: u32,
        hq_cover: bool,
    ) -> Result<PreparedAudio, DownloadError> {
        if request.provider.is_external()
            && (request.meta.is_none() || is_empty_search_query(&request.target))
        {
            self.external.resolve_track(&mut request).await?;
        }
        if is_empty_search_query(&request.target) {
            let query = request
                .meta
                .as_ref()
                .map(TrackMeta::search_query)
                .ok_or_else(|| {
                    DownloadError::Internal("cannot build a search query for the track".to_owned())
                })?;
            request.target = DownloadTarget::Search(query);
        }

        // Bound the acquire itself: an unbounded wait here stalls the whole
        // queue behind one stuck download.
        let _permit = tokio::time::timeout(self.config.download_timeout, self.semaphore.acquire())
            .await
            .map_err(|_| {
                DownloadError::SourceUnavailable("timed out waiting for a download slot".to_owned())
            })?
            .map_err(|_| DownloadError::Internal("download semaphore closed".to_owned()))?;

        let dir = Arc::new(
            AsyncTempDir::create_in(
                &format!("track-{}", uuid::Uuid::new_v4()),
                &self.config.tmp_dir,
            )
            .await
            .map_err(|error| {
                DownloadError::Internal(format!("cannot create temp directory: {error}"))
            })?,
        );

        // Overlap the cover download+resize with the audio download when the
        // thumbnail URL is already known (search picks always carry one).
        let mut cover_task = request
            .meta
            .as_ref()
            .and_then(|meta| meta.thumbnail_url.clone())
            .map(|url| {
                let client = self.cover_client.clone();
                let ffmpeg = self.config.ffmpeg_path.clone();
                let dir_keep = Arc::clone(&dir);
                AbortOnDrop(Some(tokio::spawn(async move {
                    audio::prepare_cover(&client, &ffmpeg, Some(&url), dir_keep.path(), hq_cover)
                        .await
                })))
            });

        info!(key = %request.key, target = ?request.target, "starting download");
        // Network-phase window: starts with the download, stops as soon as the
        // file is on disk — before cover/tag work or Telegram upload.
        let download_started = Instant::now();
        // Fallback chain: the same track on other openly available catalogs.
        // A bare restricted link with no metadata gives us nothing to search
        // for, so it gets only its own attempt; known tracks roll on to
        // YouTube and SoundCloud search until one serves the audio.
        let candidates = fallback_candidates(&request);
        let expected_duration = request.meta.as_ref().and_then(|meta| meta.duration_secs);
        let mut downloaded: Option<providers::ytdlp::DownloadedAudio> = None;
        let mut last_error: Option<DownloadError> = None;
        for (attempt, target) in candidates.iter().enumerate() {
            if attempt > 0 {
                metrics::counter!("music_bot_download_fallbacks_total").increment(1);
                warn!(key = %request.key, ?target, "source refused the track; trying another catalog");
                clear_dir(dir.path()).await;
            }
            match download_attempt(
                &self.ytdlp,
                target,
                dir.path(),
                quality,
                self.config.max_duration_secs,
                self.config.max_file_bytes(),
            )
            .await
            {
                Ok(mut value) => {
                    if let DownloadTarget::Search(query) = target
                        && is_duration_mismatch(expected_duration, value.meta.duration_secs)
                        && let Some(cand) = self
                            .resolve_duration_aware_candidate(query, expected_duration)
                            .await
                        && cand.meta.duration_secs.is_some_and(|dur| {
                            expected_duration.is_some_and(|exp| {
                                dur.abs_diff(exp)
                                    < value
                                        .meta
                                        .duration_secs
                                        .map_or(u32::MAX, |a| a.abs_diff(exp))
                            })
                        })
                    {
                        warn!(
                            key = %request.key,
                            expected = ?expected_duration,
                            actual = ?value.meta.duration_secs,
                            candidate = %cand.source_url,
                            "search result duration mismatch; retrying closer candidate"
                        );
                        clear_dir(dir.path()).await;
                        if let Ok(better) = download_attempt(
                            &self.ytdlp,
                            &DownloadTarget::Url(cand.source_url),
                            dir.path(),
                            quality,
                            self.config.max_duration_secs,
                            self.config.max_file_bytes(),
                        )
                        .await
                        {
                            value = better;
                        }
                    }
                    downloaded = Some(value);
                    break;
                }
                Err(error)
                    if matches!(target, DownloadTarget::Search(_))
                        && matches!(
                            error,
                            DownloadError::TooLong { .. } | DownloadError::TooLarge { .. }
                        ) =>
                {
                    let DownloadTarget::Search(query) = target else {
                        unreachable!();
                    };
                    warn!(key = %request.key, %error, "search result exceeded limit; searching shorter candidate");
                    if let Some(cand) = self
                        .resolve_duration_aware_candidate(query, expected_duration)
                        .await
                    {
                        clear_dir(dir.path()).await;
                        match download_attempt(
                            &self.ytdlp,
                            &DownloadTarget::Url(cand.source_url),
                            dir.path(),
                            quality,
                            self.config.max_duration_secs,
                            self.config.max_file_bytes(),
                        )
                        .await
                        {
                            Ok(value) => {
                                downloaded = Some(value);
                                break;
                            }
                            Err(retry_err) if fallback_triggers(&retry_err) => {
                                last_error = Some(retry_err);
                            }
                            Err(retry_err) => return Err(retry_err),
                        }
                    } else {
                        last_error = Some(error);
                    }
                }
                Err(error) if fallback_triggers(&error) => {
                    if !matches!(
                        last_error,
                        Some(DownloadError::TooLong { .. } | DownloadError::TooLarge { .. })
                    ) {
                        last_error = Some(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let Some(downloaded) = downloaded else {
            return Err(last_error.unwrap_or_else(|| {
                DownloadError::SourceUnavailable(
                    "all configured sources refused the track".to_owned(),
                )
            }));
        };

        // Snapshot honest network speed now: the audio exists on disk and no
        // cover/tag/upload time has been folded in yet.
        if let Ok(metadata) = tokio::fs::metadata(&downloaded.audio_path).await
            && metadata.len() > 0
        {
            self.record_speed_sample(metadata.len(), download_started.elapsed().as_secs().max(1));
        }

        let merged_meta = merge_meta(request.meta.as_ref(), &downloaded.meta);
        if let Some(duration) = merged_meta.duration_secs
            && u64::from(duration) > self.config.max_duration_secs
        {
            return Err(DownloadError::TooLong {
                limit: self.config.max_duration_secs,
                actual: u64::from(duration),
            });
        }
        let covers = match cover_task.take() {
            // HQ may fetch a second image URL and re-encode twice, so allow a
            // little more time than the old single-thumbnail path did. Taking
            // ownership guarantees `AbortOnDrop` aborts immediately on timeout.
            Some(mut guard) => tokio::time::timeout(Duration::from_secs(16), guard.wait())
                .await
                .ok()
                .and_then(|join| join.ok())
                .unwrap_or_default(),
            None => {
                audio::prepare_cover(
                    &self.cover_client,
                    &self.config.ffmpeg_path,
                    merged_meta.thumbnail_url.as_deref(),
                    dir.path(),
                    hq_cover,
                )
                .await
            }
        };

        let audio_path = downloaded.audio_path.clone();
        audio::tag_audio(
            audio_path.clone(),
            merged_meta.clone(),
            covers.embedded.clone(),
        )
        .await;
        drop(_permit);

        Ok(PreparedAudio {
            meta: merged_meta,
            audio_path,
            cover_path: covers.embedded,
            thumb_path: covers.thumbnail,
            _dir: dir,
            _inflight_guard: None,
        })
    }

    async fn resolve_duration_aware_candidate(
        &self,
        query: &str,
        expected_duration: Option<u32>,
    ) -> Option<SearchResult> {
        let max_secs = self.config.max_duration_secs;
        if let Ok(results) = self.ytdlp.search(query, 8).await
            && let Some(best) =
                pick_best_search_candidate(&results, query, expected_duration, max_secs)
        {
            return Some(best.clone());
        }
        if !query.to_lowercase().contains("audio") {
            let audio_query = format!("{query} audio");
            if let Ok(results) = self.ytdlp.search(&audio_query, 5).await
                && let Some(best) =
                    pick_best_search_candidate(&results, &audio_query, expected_duration, max_secs)
            {
                return Some(best.clone());
            }
        }
        None
    }

    /// Download the given tracks and pack them into a temp ZIP file on disk.
    /// A dedicated semaphore allows only one archive build+upload at a time.
    /// Downloads run two at a time without pair-barrier stalls; each finished
    /// track is streamed into the ZIP and its temp dir dropped immediately.
    pub async fn zip_album<F, Fut>(
        self: &Arc<Self>,
        keys: &[TrackKey],
        cached: HashMap<TrackKey, CachedTrack>,
        quality: u32,
        hq_cover: bool,
        mut is_cancelled: F,
    ) -> AppResult<ZipOutcome>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        if exceeds_track_cap(keys.len()) {
            return Err(DownloadError::SourceUnavailable(format!(
                "too many tracks ({}) to ZIP; at most {} are allowed",
                keys.len(),
                crate::zip::MAX_ZIP_TRACKS
            ))
            .into());
        }

        // Hold across build and Telegram upload so two 900 MB jobs don't overlap.
        let zip_permit = self
            .zip_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DownloadError::Internal("zip semaphore closed".to_owned()))?;

        let mut writer = ZipWriter::create_in(&self.config.tmp_dir, MAX_ZIP_BYTES).await?;
        let mut pending: VecDeque<(usize, CachedTrack)> = keys
            .iter()
            .enumerate()
            .filter_map(|(idx, key)| cached.get(key).cloned().map(|track| (idx + 1, track)))
            .collect();
        let mut tasks: JoinSet<(usize, Result<PreparedAudio, DownloadError>)> = JoinSet::new();
        while tasks.len() < 2
            && let Some((idx, track)) = pending.pop_front()
        {
            if is_cancelled().await {
                return Err(DownloadError::SourceUnavailable("cancelled".to_owned()).into());
            }
            let manager = Arc::clone(self);
            tasks.spawn(async move {
                let res = manager.prepare_zip_entry(track, quality, hq_cover).await;
                (idx, res)
            });
        }

        let mut tracks = 0usize;
        while let Some(joined) = tasks.join_next().await {
            if is_cancelled().await {
                return Err(DownloadError::SourceUnavailable("cancelled".to_owned()).into());
            }
            if let Some((idx, track)) = pending.pop_front() {
                let manager = Arc::clone(self);
                tasks.spawn(async move {
                    let res = manager.prepare_zip_entry(track, quality, hq_cover).await;
                    (idx, res)
                });
            }
            let (idx, res) = match joined {
                Ok(pair) => pair,
                Err(error) => {
                    warn!(%error, "album ZIP: download task panicked");
                    continue;
                }
            };
            let prepared = match res {
                Ok(prepared) => prepared,
                Err(error) => {
                    warn!(%error, "album ZIP: could not download track; skipping");
                    continue;
                }
            };
            let ext = prepared
                .audio_path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("m4a");
            let name = zip_entry_name(idx, &prepared.meta.title, ext);
            let write_res = writer.add_file_from_path(&name, &prepared.audio_path).await;
            drop(prepared);
            write_res?;
            tracks += 1;
        }

        if tracks == 0 {
            return Err(DownloadError::SourceUnavailable(
                "no track could be downloaded".to_owned(),
            )
            .into());
        }

        let (dir, path) = writer.finish().await?;
        Ok(ZipOutcome {
            path,
            tracks,
            _dir: dir,
            _permit: Some(zip_permit),
        })
    }

    async fn prepare_zip_entry(
        self: Arc<Self>,
        cached: CachedTrack,
        quality: u32,
        hq_cover: bool,
    ) -> Result<PreparedAudio, DownloadError> {
        // A cached track knows its real source (SoundCloud/Deezer keys are not
        // on YouTube): go straight to it instead of paying a failing search.
        // External providers (Spotify/AppleMusic/Deezer) only carry metadata;
        // download by search query instead of their web URL.
        let target = match &cached.source_url {
            Some(url) if !cached.provider.is_external() => DownloadTarget::Url(url.clone()),
            _ => DownloadTarget::Search(cached.meta.search_query()),
        };
        let request = TrackRequest {
            key: cached.key,
            provider: cached.provider,
            source_url: cached.source_url,
            meta: Some(cached.meta),
            target,
        };
        self.prepare(request, quality, ZIP_USER_ID, hq_cover).await
    }
}

/// Transient failures worth one retry: timeouts, resets, rate limiting and
/// YouTube's intermittent HTTP 403 (rate limiting as often as real refusals;
/// the fallback catalogs still run after a failed retry).
fn is_transient(error: &DownloadError) -> bool {
    match error {
        // Only the classified source-failure text carries HTTP status codes.
        // Match them word-ish so a digit run in a byte count (e.g. "14035456
        // bytes") can't be mistaken for a 403/429.
        DownloadError::SourceUnavailable(message) => {
            let lower = message.to_ascii_lowercase();
            lower.contains("timed out")
                || lower.contains("timeout")
                || lower.contains("connection")
                || lower.contains("reset")
                || lower.contains("too many requests")
                || has_http_status(&lower, 403)
                || has_http_status(&lower, 429)
        }
        // Size/duration/policy failures are final. Their Display text also
        // contains digit runs (sizes, seconds), so never substring-match it.
        _ => false,
    }
}

fn has_http_status(message: &str, code: u16) -> bool {
    message.contains(&format!("http {code}"))
        || message.contains(&format!(" {code} "))
        || message.starts_with(&format!("{code} "))
        || message.ends_with(&format!(" {code}"))
}

fn is_empty_search_query(target: &DownloadTarget) -> bool {
    matches!(
        target,
        DownloadTarget::Search(query) | DownloadTarget::SoundCloudSearch(query)
            if query.trim().is_empty()
    )
}

/// Only "this catalog can't serve it" failures roll on to the next source;
/// duration, size and policy failures are final.
fn fallback_triggers(error: &DownloadError) -> bool {
    matches!(
        error,
        DownloadError::Private
            | DownloadError::RegionLocked
            | DownloadError::NotFound
            | DownloadError::SourceUnavailable(_)
    )
}

/// Ordered candidates for the same track: original target first, then search
/// the open catalogs. No query (bare restricted link without metadata) means
/// there is nothing to search, so the original target is the only attempt.
fn fallback_candidates(request: &TrackRequest) -> Vec<DownloadTarget> {
    let mut candidates = vec![request.target.clone()];
    let Some(query) = fallback_query(request) else {
        return candidates;
    };
    let youtube = DownloadTarget::Search(query.clone());
    let soundcloud = DownloadTarget::SoundCloudSearch(query);
    match &request.target {
        DownloadTarget::Url(_) => {
            candidates.push(youtube);
            candidates.push(soundcloud);
        }
        DownloadTarget::Search(_) => candidates.push(soundcloud),
        DownloadTarget::SoundCloudSearch(_) => candidates.push(youtube),
    }
    candidates
}

/// The query to hunt the track elsewhere with: the search query itself, or —
/// for a URL with resolved metadata — "Artist Title".
fn fallback_query(request: &TrackRequest) -> Option<String> {
    match &request.target {
        DownloadTarget::Search(query) | DownloadTarget::SoundCloudSearch(query) => {
            let query = query.trim();
            (!query.is_empty()).then(|| query.to_owned())
        }
        DownloadTarget::Url(_) => request.meta.as_ref().and_then(|meta| {
            let query = meta.search_query();
            let query = query.trim();
            (!query.is_empty()).then(|| query.to_owned())
        }),
    }
}

async fn download_attempt(
    ytdlp: &providers::ytdlp::YtDlp,
    target: &DownloadTarget,
    dir: &Path,
    quality: u32,
    max_duration_secs: u64,
    max_bytes: u64,
) -> Result<providers::ytdlp::DownloadedAudio, DownloadError> {
    match ytdlp
        .download(target, dir, quality, max_duration_secs, max_bytes)
        .await
    {
        Ok(downloaded) => Ok(downloaded),
        Err(error) if is_transient(&error) => {
            warn!(?target, error = %error, "transient download failure; retrying once");
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            ytdlp
                .download(target, dir, quality, max_duration_secs, max_bytes)
                .await
        }
        Err(error) => Err(error),
    }
}

fn is_duration_mismatch(expected_secs: Option<u32>, actual_secs: Option<u32>) -> bool {
    let (Some(expected), Some(actual)) = (expected_secs, actual_secs) else {
        return false;
    };
    if expected == 0 {
        return false;
    }
    let diff = actual.abs_diff(expected);
    let tolerance = (expected / 4).max(30);
    diff > tolerance
}

fn pick_best_search_candidate<'a>(
    candidates: &'a [SearchResult],
    query: &str,
    expected_duration: Option<u32>,
    max_duration_secs: u64,
) -> Option<&'a SearchResult> {
    let query_lower = query.to_lowercase();
    candidates
        .iter()
        .enumerate()
        .filter(|(_, cand)| {
            cand.meta
                .duration_secs
                .is_none_or(|d| d > 0 && u64::from(d) <= max_duration_secs)
        })
        .max_by_key(|(idx, cand)| {
            score_search_candidate(cand, &query_lower, expected_duration, *idx)
        })
        .map(|(_, cand)| cand)
}

fn score_search_candidate(
    cand: &SearchResult,
    query_lower: &str,
    expected_duration: Option<u32>,
    rank: usize,
) -> i64 {
    let mut score: i64 = 0;
    if let Some(dur) = cand.meta.duration_secs {
        score += 1_000;
        if let Some(exp) = expected_duration
            && exp > 0
        {
            let diff = i64::from(dur.abs_diff(exp));
            score -= diff * 10;
            if !is_duration_mismatch(Some(exp), Some(dur)) {
                score += 500;
            }
        }
    }

    let title_lower = cand.meta.title.to_lowercase();
    let performer_lower = cand
        .meta
        .performer
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();

    for marker in [
        "full album",
        "full ep",
        "compilation",
        "1 hour",
        "hours",
        "playlist",
        "megamix",
        "album stream",
    ] {
        if title_lower.contains(marker) && !query_lower.contains(marker) {
            score -= 2_000;
        }
    }
    if (title_lower.contains(" mix")
        || title_lower.contains("(mix")
        || title_lower.contains("[mix"))
        && !query_lower.contains("mix")
    {
        score -= 500;
    }
    for marker in [
        "live",
        "cover",
        "slowed",
        "sped up",
        "nightcore",
        "karaoke",
        "instrumental",
        "8d audio",
    ] {
        if title_lower.contains(marker) && !query_lower.contains(marker) {
            score -= 400;
        }
    }

    if performer_lower.ends_with(" - topic") || performer_lower.contains("topic") {
        score += 300;
    }
    if title_lower.contains("official audio") || title_lower.contains("provided to youtube") {
        score += 200;
    } else if title_lower.contains("audio") && !query_lower.contains("audio") {
        score += 100;
    }

    score - (rank as i64) * 5
}

/// Remove leftover files from a failed attempt so the next candidate starts
/// on a clean directory (ytdlprs output template is fixed).
async fn clear_dir(dir: &Path) {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(_) => return,
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_type().await.is_ok_and(|kind| kind.is_file()) {
            // The early cover task may have written cover.jpg / cover_*.jpg
            // while the audio attempt was running; deleting them here would
            // race tagging.
            if entry.file_name().to_string_lossy().starts_with("cover") {
                continue;
            }
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

fn merge_meta(requested: Option<&TrackMeta>, downloaded: &TrackMeta) -> TrackMeta {
    let Some(requested) = requested else {
        return downloaded.clone().without_artist_prefix();
    };
    TrackMeta {
        title: if downloaded.title.trim().is_empty() {
            requested.title.clone()
        } else {
            downloaded.title.clone()
        },
        performer: downloaded
            .performer
            .clone()
            .or_else(|| requested.performer.clone()),
        album: requested.album.clone().or_else(|| downloaded.album.clone()),
        duration_secs: downloaded.duration_secs.or(requested.duration_secs),
        thumbnail_url: downloaded
            .thumbnail_url
            .clone()
            .or_else(|| requested.thumbnail_url.clone()),
        genres: if downloaded.genres.is_empty() {
            requested.genres.clone()
        } else {
            downloaded.genres.clone()
        },
    }
    .without_artist_prefix()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflight_guard_removes_entry_on_drop_and_panic() {
        let map = Arc::new(Mutex::new(HashMap::<
            InflightKey,
            watch::Sender<Option<InflightResult>>,
        >::new()));
        let key = (TrackKey::new("youtube:guard"), 192u32, false);
        let (tx, _rx) = watch::channel::<Option<InflightResult>>(None);
        map.lock().expect("lock").insert(key.clone(), tx);

        {
            let _guard = InflightGuard {
                inflight: Arc::clone(&map),
                key: key.clone(),
                armed: true,
            };
            assert_eq!(map.lock().expect("lock").len(), 1);
        }
        assert!(
            map.lock().expect("lock").is_empty(),
            "guard must clean up on normal exit"
        );

        // Panic path: the guard still runs Drop while the stack unwinds.
        let (tx, _rx) = watch::channel::<Option<InflightResult>>(None);
        map.lock().expect("lock").insert(key.clone(), tx);
        let map_for_panic = Arc::clone(&map);
        let key_for_panic = key.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = InflightGuard {
                inflight: map_for_panic,
                key: key_for_panic,
                armed: true,
            };
            panic!("simulated leader panic");
        }));
        assert!(result.is_err());
        assert!(
            map.lock().expect("lock").is_empty(),
            "guard must clean up on panic too"
        );
    }

    #[test]
    fn inflight_key_includes_hq_cover() {
        let key = TrackKey::new("youtube:key");
        assert_ne!((key.clone(), 320u32, false), (key, 320u32, true));
    }

    #[test]
    fn disarmed_inflight_guard_keeps_entry_for_consumers() {
        let map = Arc::new(Mutex::new(HashMap::<
            InflightKey,
            watch::Sender<Option<InflightResult>>,
        >::new()));
        let key = (TrackKey::new("youtube:handoff"), 320u32, true);
        let (tx, _rx) = watch::channel::<Option<InflightResult>>(None);
        map.lock().expect("lock").insert(key.clone(), tx);

        {
            // The leader's guard is disarmed on success: no eviction here.
            let _guard = InflightGuard {
                inflight: Arc::clone(&map),
                key: key.clone(),
                armed: false,
            };
        }
        assert_eq!(map.lock().expect("lock").len(), 1);

        // The shared guard in PreparedAudio outlives the leader and any single
        // waiter; the entry is removed only after the last consumer drops it.
        let shared = Arc::new(InflightGuard {
            inflight: Arc::clone(&map),
            key: key.clone(),
            armed: true,
        });
        let waiter_copy = Arc::clone(&shared);
        drop(shared);
        assert_eq!(map.lock().expect("lock").len(), 1);
        drop(waiter_copy);
        assert!(map.lock().expect("lock").is_empty());
    }

    #[test]
    fn is_transient_uses_typed_variants_not_substrings() {
        // A byte count / duration containing "403" must never be transient.
        assert!(!is_transient(&DownloadError::TooLarge {
            limit: 403,
            actual: 14_035_456,
        }));
        assert!(!is_transient(&DownloadError::TooLong {
            limit: 10_000,
            actual: 10_403,
        }));
        // Classified source text with a real status code / timeout is transient.
        assert!(is_transient(&DownloadError::SourceUnavailable(
            "HTTP 429 Too Many Requests".to_owned()
        )));
        assert!(is_transient(&DownloadError::SourceUnavailable(
            "ytdlprs timed out after 30s".to_owned()
        )));
        assert!(is_transient(&DownloadError::SourceUnavailable(
            "ERROR: HTTP 403 Forbidden".to_owned()
        )));
        // Digit runs inside a source message are not status codes.
        assert!(!is_transient(&DownloadError::SourceUnavailable(
            "server returned 14035456 bytes".to_owned()
        )));
    }

    #[tokio::test]
    async fn abort_on_drop_aborts_cover_task() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let observed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&observed);
        let guard = AbortOnDrop(Some(tokio::spawn(async move {
            let _flag = Flag(flag);
            std::future::pending::<()>().await;
        })));
        tokio::task::yield_now().await;
        drop(guard);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            observed.load(Ordering::SeqCst),
            "dropping the guard must abort the task"
        );
    }

    #[test]
    fn fallback_chain_starts_with_original_then_open_catalogs() {
        let request = TrackRequest {
            key: TrackKey::new("youtube:locked"),
            provider: Provider::YouTube,
            source_url: Some("https://youtu.be/locked".into()),
            meta: Some(TrackMeta {
                title: "Song".into(),
                performer: Some("Artist".into()),
                ..Default::default()
            }),
            target: DownloadTarget::Url("https://youtu.be/locked".into()),
        };
        assert_eq!(
            fallback_candidates(&request),
            vec![
                DownloadTarget::Url("https://youtu.be/locked".into()),
                DownloadTarget::Search("Artist Song".into()),
                DownloadTarget::SoundCloudSearch("Artist Song".into()),
            ]
        );

        let soundcloud = TrackRequest {
            target: DownloadTarget::SoundCloudSearch("Artist Song".into()),
            ..request.clone()
        };
        assert_eq!(
            fallback_candidates(&soundcloud),
            vec![
                DownloadTarget::SoundCloudSearch("Artist Song".into()),
                DownloadTarget::Search("Artist Song".into()),
            ]
        );

        // No metadata and a bare URL: nothing to search for, no fallback.
        let bare = TrackRequest {
            meta: None,
            ..request
        };
        assert_eq!(
            fallback_candidates(&bare),
            vec![DownloadTarget::Url("https://youtu.be/locked".into())]
        );
    }

    #[test]
    fn fallback_triggers_only_on_catalog_refusals() {
        assert!(fallback_triggers(&DownloadError::Private));
        assert!(fallback_triggers(&DownloadError::RegionLocked));
        assert!(fallback_triggers(&DownloadError::NotFound));
        assert!(fallback_triggers(&DownloadError::SourceUnavailable(
            "x".into()
        )));
        assert!(!fallback_triggers(&DownloadError::TooLong {
            limit: 100,
            actual: 101,
        }));
        assert!(!fallback_triggers(&DownloadError::TooLarge {
            limit: 100,
            actual: 101,
        }));
    }

    #[test]
    fn merges_requested_and_downloaded_metadata() {
        let requested = TrackMeta {
            title: "Requested".into(),
            performer: Some("Artist".into()),
            album: Some("Album".into()),
            duration_secs: Some(10),
            thumbnail_url: Some("https://x/cover.jpg".into()),
            genres: vec!["Rock".into()],
        };
        let downloaded = TrackMeta {
            title: "Downloaded".into(),
            performer: Some("Uploader".into()),
            ..Default::default()
        };
        let merged = merge_meta(Some(&requested), &downloaded);
        assert_eq!(merged.title, "Downloaded");
        assert_eq!(merged.performer.as_deref(), Some("Uploader"));
        assert_eq!(merged.album.as_deref(), Some("Album"));
        assert_eq!(merged.genres, vec!["Rock".to_owned()]);
        assert_eq!(merged.duration_secs, Some(10));
    }

    #[test]
    fn speed_ring_mean_and_empty() {
        let mut samples = VecDeque::new();
        assert_eq!(mean_bps(&samples), None);
        samples.push_back((1_000, 2));
        samples.push_back((3_000, 2));
        // 4000 bytes over 4s = 1000 B/s (mean over totals, not per-sample avg).
        assert_eq!(mean_bps(&samples), Some(1_000.0));
    }

    #[test]
    fn estimate_formula_matches_kbps_math_and_floors_at_one() {
        // 200s at 192 kbps = 200*192*125 = 4_800_000 bytes; / 1_000_000 B/s = 4.8s.
        let secs = download_secs_for(200, 192, 1_000_000.0);
        assert!((secs - 4.8).abs() < 1e-9, "got {secs}");
        // Tiny file at huge speed still reports at least one second.
        assert_eq!(download_secs_for(1, 8, 1e12), 1.0);
    }

    fn candidate(
        id: &str,
        title: &str,
        performer: Option<&str>,
        duration: Option<u32>,
    ) -> SearchResult {
        let url = format!("https://www.youtube.com/watch?v={id}");
        SearchResult {
            key: TrackKey::new(format!("youtube:{id}")),
            provider: Provider::YouTube,
            source_url: url.clone(),
            meta: TrackMeta {
                title: title.into(),
                performer: performer.map(str::to_owned),
                duration_secs: duration,
                ..Default::default()
            },
            target: DownloadTarget::Url(url),
        }
    }

    #[test]
    fn duration_mismatch_flags_significant_deviation() {
        assert!(!is_duration_mismatch(None, Some(300)));
        assert!(!is_duration_mismatch(Some(240), None));
        assert!(!is_duration_mismatch(Some(240), Some(260)));
        assert!(is_duration_mismatch(Some(240), Some(2484)));
        assert!(is_duration_mismatch(Some(60), Some(100)));
        assert!(is_duration_mismatch(Some(300), Some(60)));
    }

    #[test]
    fn pick_best_candidate_skips_full_album_and_matches_duration() {
        let candidates = vec![
            candidate(
                "full",
                "Eluveitie - Ànv (Full Album)",
                Some("Nuclear Blast"),
                Some(2484),
            ),
            candidate("live", "Eluveitie - Ànv (Live)", Some("FanCam"), Some(275)),
            candidate("topic", "Ànv", Some("Eluveitie - Topic"), Some(262)),
        ];
        let best = pick_best_search_candidate(&candidates, "Eluveitie Ànv", Some(260), 1200)
            .expect("candidate");
        assert_eq!(best.key.as_str(), "youtube:topic");
    }

    #[test]
    fn pick_best_candidate_returns_none_when_all_exceed_limit() {
        let candidates = vec![candidate("long1", "Full Album", None, Some(2484))];
        assert!(
            pick_best_search_candidate(&candidates, "Eluveitie Ànv", Some(260), 1200).is_none()
        );
    }
}
