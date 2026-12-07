//! Shared state injected into every teloxide handler.

use common::config::Config;
use common::domain::{Provider, TrackKey, TrackMeta};
use common::error::AppResult;
use downloader::DownloadManager;
use moka::future::Cache;
use providers::acoustid::AcoustId;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use storage::Db;
use tokio::sync::Semaphore;

type FavLocks = Mutex<HashMap<(i64, String), Arc<tokio::sync::Mutex<()>>>>;

/// Process-local guards that serialize one-shot user actions. Entries are
/// short-lived and bounded by the number of distinct (user, item) pairs.
#[derive(Default)]
pub(crate) struct Inflight {
    favs: FavLocks,
}

impl Inflight {
    /// Per-(user, track) favorite toggle lock; holding it serializes taps.
    pub(crate) fn fav_lock(&self, user_id: i64, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self
            .favs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The map is only advisory serialization, so a hard clear beats an
        // unbounded one-mutex-per-track leak; a rare clear just lets two
        // simultaneous taps race once more.
        if map.len() >= 4096 {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
            if map.len() >= 4096 {
                map.clear();
            }
        }
        map.entry((user_id, key.to_owned()))
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

/// Minimal identity of the last successfully delivered track. Used by
/// `/lyrics` with no arguments, so users don't have to retype Artist — Title.
#[derive(Clone)]
pub struct LastTrack {
    pub key: TrackKey,
    pub title: String,
    pub performer: Option<String>,
    pub provider: Provider,
}

/// Postgres-backed fixed-window limiter. Every replica decrements the same
/// counter, so a webhook farm cannot be bypassed by hopping between instances.
#[derive(Clone)]
pub struct SharedLimiter {
    db: Db,
    limit: i64,
}

impl SharedLimiter {
    pub async fn allow(&self, user_id: i64) -> AppResult<bool> {
        self.db.allow(user_id, self.limit).await
    }
}

#[derive(Clone)]
pub struct AppState(Arc<AppStateInner>);

impl Deref for AppState {
    type Target = AppStateInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct AppStateInner {
    pub config: Arc<Config>,
    pub db: Db,
    pub manager: Arc<DownloadManager>,
    pub limiter: SharedLimiter,
    /// Separate, much looser limiter for inline queries: Telegram emits one
    /// query per keystroke, so the regular budget is exhausted almost
    /// instantly while the user is typing. Default 120/min.
    pub inline_limiter: SharedLimiter,
    pub bot_username: String,
    pub started_at: Instant,
    /// Watch channel per user, fired on every inline generation bump.
    /// Lets in-flight searches abort instantly when the user keeps typing
    /// instead of running a ytdlprs subprocess to the end and discarding its
    /// output.
    pub inline_generation_tx: Cache<i64, tokio::sync::watch::Sender<u64>>,
    /// Public ListenBrainz client (zero API key), used for `/lb` and `/profile` / `/collage`.
    pub listenbrainz: providers::listenbrainz::ListenBrainzClient,
    /// Free metadata enrichment (MusicBrainz + TheAudioDB + Wikipedia) for genres and `/alb` info.
    pub metadata: providers::metadata::MetadataClient,
    /// RSS/Atom podcast feed client; `None` when the pooled HTTP client cannot
    /// be built, in which case podcast commands report an invalid feed.
    pub feed: Option<providers::feed::FeedClient>,
    /// Genre lookups are repeated on cache hits and album replays; keep them in
    /// memory for a day so we don't hammer Last.fm/iTunes per send.
    pub genre_cache: Cache<String, Vec<String>>,
    /// Resolved collage artwork URLs (Last.fm or Deezer catalog). In-memory
    /// only; each collage re-downloads the image bytes so nothing accumulates
    /// on the operator's disk.
    pub artwork_cache: Cache<String, Option<String>>,
    /// Shared pooled client for artwork/catalog HTTP calls (Last.fm, Deezer,
    /// iTunes, cover images). Reusing it keeps TLS handshakes and idle
    /// connections out of every collage request.
    pub http: reqwest::Client,
    /// Acoustic fingerprint recognition through AcoustID; `None` when the
    /// operator did not set ACOUSTID_API_KEY.
    pub acoustid: Option<AcoustId>,
    /// Public lyrics lookup (LRCLIB with lyrics.ovh fallback). Metadata only —
    /// no lyrics are persisted to disk.
    pub lyrics: providers::lyrics::LyricsClient,
    /// 24-hour in-memory lyrics cache (positive and negative results). No disk
    /// caching: text lives only as long as this process.
    pub lyrics_cache: Cache<String, Option<providers::lyrics::Lyrics>>,
    /// Last track sent to each user, kept in memory for the duration of a
    /// session. Bounded and expiring; lets `/lyrics` work without an argument.
    pub last_tracks: Cache<i64, LastTrack>,
    /// Callback selections live in Postgres (not in this process) so a webhook
    /// callback delivered to another replica still resolves.
    pub selection_ttl: Duration,
    /// Identifies this replica in the shared job ledger.
    pub worker_id: String,
    /// Bounds concurrent `/recognize` downloads + `fpcalc` runs.
    pub recognize_sem: Arc<Semaphore>,
    /// Bounds concurrent collage renders + cover fan-outs.
    pub collage_sem: Arc<Semaphore>,
    /// Process-local dedup/serialization guards for ZIP packing and favorites.
    pub(crate) inflight: Arc<Inflight>,
    /// Short-lived per-replica cache of group opt-in checks.
    pub chat_allowed_cache: Cache<i64, bool>,
    /// Guards against concurrent admin `/broadcast` runs on one replica.
    pub broadcast_active: Arc<AtomicBool>,
}

/// Selection kinds stored in the `selections` table.
pub mod selection {
    pub const TRACK: &str = "track";
    pub const ALBUM: &str = "album";
    pub const ALBUM_REF: &str = "album_ref";
    pub const LYRICS: &str = "lyrics";
    /// One-shot `/import` prompt: the next message from this user is a playlist.
    pub const PENDING_IMPORT: &str = "pending_import";
    /// Search page cursor for the "more results" button.
    pub const SEARCH_PAGE: &str = "search_page";
    /// One `/albums` page: the album keys/buttons shown on that page.
    pub const ALBUM_LIBRARY: &str = "alib";
}

impl AppState {
    pub fn new(
        config: Arc<Config>,
        db: Db,
        manager: Arc<DownloadManager>,
        bot_username: String,
        acoustid: Option<AcoustId>,
    ) -> Self {
        let listenbrainz =
            providers::listenbrainz::ListenBrainzClient::new().expect("listenbrainz HTTP client");
        let metadata = providers::metadata::MetadataClient::new().expect("metadata HTTP client");
        let feed = match providers::feed::FeedClient::new() {
            Ok(client) => Some(client),
            Err(error) => {
                tracing::warn!(%error, "could not build feed client; podcasts disabled");
                None
            }
        };
        let low_mem = config.low_memory;
        let genre_cache = Cache::builder()
            .max_capacity(if low_mem { 1_500 } else { 5_000 })
            .time_to_live(Duration::from_secs(24 * 60 * 60))
            .build();
        let artwork_cache = Cache::builder()
            .max_capacity(if low_mem { 1_000 } else { 5_000 })
            .time_to_live(Duration::from_secs(24 * 60 * 60))
            .build();
        // 6 s is enough for every public catalog and cover host used here; the
        // client is shared so keep-alive connections are reused across charts.
        let http = providers::http::client(Duration::from_secs(6)).unwrap_or_default();
        let lyrics = providers::lyrics::LyricsClient::new(
            http.clone(),
            config.lrclib_base_url.clone(),
            config.lyrics_ovh_base_url.clone(),
        );
        let lyrics_cache = Cache::builder()
            .max_capacity(if low_mem { 500 } else { 2_000 })
            .time_to_live(Duration::from_secs(24 * 60 * 60))
            .build();
        let last_tracks = Cache::builder()
            .max_capacity(if low_mem { 1_500 } else { 10_000 })
            .time_to_live(Duration::from_secs(30 * 60))
            .build();
        let limiter = SharedLimiter {
            db: db.clone(),
            limit: i64::from(config.rate_limit_per_min),
        };
        let inline_limiter = SharedLimiter {
            db: db.clone(),
            limit: i64::from(config.rate_limit_inline_per_min),
        };
        let inline_generation_tx = Cache::builder()
            .max_capacity(if low_mem { 1_500 } else { 10_000 })
            .time_to_idle(Duration::from_secs(600))
            .build();
        let chat_allowed_cache = Cache::builder()
            .max_capacity(if low_mem { 1_000 } else { 5_000 })
            .time_to_live(Duration::from_secs(30))
            .build();
        let collage_concurrency = config.collage_concurrency;
        Self(Arc::new(AppStateInner {
            config,
            db,
            manager,
            limiter,
            inline_limiter,
            bot_username,
            started_at: Instant::now(),
            inline_generation_tx,
            listenbrainz,
            metadata,
            feed,
            genre_cache,
            artwork_cache,
            http,
            acoustid,
            lyrics,
            lyrics_cache,
            last_tracks,
            selection_ttl: Duration::from_secs(30 * 60),
            worker_id: uuid::Uuid::new_v4().simple().to_string(),
            recognize_sem: Arc::new(Semaphore::new(3)),
            collage_sem: Arc::new(Semaphore::new(collage_concurrency)),
            inflight: Arc::new(Inflight::default()),
            chat_allowed_cache,
            broadcast_active: Arc::new(AtomicBool::new(false)),
        }))
    }

    /// Persist a callback payload so any replica can resolve the button press.
    pub async fn put_selection<T: Serialize>(
        &self,
        id: &str,
        kind: &str,
        user_id: i64,
        payload: &T,
    ) -> AppResult<()> {
        let value = serde_json::to_value(payload)
            .map_err(|error| common::error::AppError::Other(error.into()))?;
        self.db
            .put_selection(id, kind, user_id, value, self.selection_ttl)
            .await
    }

    /// Serialize and batch-write callback selections in one round trip. Same
    /// TTL and `ON CONFLICT` semantics as `put_selection`.
    pub async fn put_selections<T: Serialize>(
        &self,
        kind: &str,
        user_id: i64,
        items: &[(String, &T)],
    ) -> AppResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut rows = Vec::with_capacity(items.len());
        for (id, payload) in items {
            let json = serde_json::to_string(payload)
                .map_err(|error| common::error::AppError::Other(error.into()))?;
            rows.push((id.clone(), kind.to_owned(), user_id, json));
        }
        self.db.put_selections(&rows).await
    }

    pub async fn get_selection<T: DeserializeOwned>(
        &self,
        id: &str,
        kind: &str,
    ) -> AppResult<Option<T>> {
        self.db.get_selection(id, kind).await
    }

    pub async fn get_selection_for_user<T: DeserializeOwned>(
        &self,
        id: &str,
        kind: &str,
        user_id: i64,
    ) -> AppResult<Option<T>> {
        self.db.get_selection_for_user(id, kind, user_id).await
    }

    pub async fn consume_selection<T: DeserializeOwned>(
        &self,
        id: &str,
        kind: &str,
    ) -> AppResult<Option<T>> {
        let Some(raw) = self.db.consume_selection(id, kind).await? else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|error| common::error::AppError::Other(error.into()))
    }

    pub async fn consume_selection_for_user<T: DeserializeOwned>(
        &self,
        id: &str,
        kind: &str,
        user_id: i64,
    ) -> AppResult<Option<T>> {
        let Some(raw) = self
            .db
            .consume_selection_for_user(id, kind, user_id)
            .await?
        else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|error| common::error::AppError::Other(error.into()))
    }

    pub async fn delete_selection(&self, id: &str) -> AppResult<()> {
        self.db.delete_selection(id).await
    }

    /// Remember that a user answered `/import` with no arguments: the next
    /// message (a file or pasted track lines) is the playlist itself. The
    /// marker lives in Postgres, so a follow-up delivered to another replica
    /// still resolves. Keyed by user: a new `/import` replaces the old prompt.
    pub async fn begin_import(&self, user_id: i64) -> AppResult<()> {
        let key = format!("import:{user_id}");
        self.put_selection(
            &key,
            selection::PENDING_IMPORT,
            user_id,
            &serde_json::json!({}),
        )
        .await
    }

    /// Atomically consume the pending prompt. Returns false once it has been
    /// used or expired, so a stray message can never be imported twice.
    pub async fn take_pending_import(&self, user_id: i64) -> AppResult<bool> {
        let key = format!("import:{user_id}");
        self.db
            .take_selection(&key, selection::PENDING_IMPORT)
            .await
    }

    /// Remember a successfully sent track for argument-less `/lyrics`.
    pub async fn remember_track(
        &self,
        user_id: i64,
        meta: &TrackMeta,
        key: &TrackKey,
        provider: Provider,
    ) {
        let title = meta.stripped_title().to_owned();
        if title.is_empty() {
            return;
        }
        self.last_tracks
            .insert(
                user_id,
                LastTrack {
                    key: key.clone(),
                    title,
                    performer: meta.performer.clone(),
                    provider,
                },
            )
            .await;
    }

    /// Private chats are always allowed; groups need an admin's opt-in.
    pub async fn chat_allowed(&self, chat_id: i64) -> AppResult<bool> {
        if chat_id > 0 {
            return Ok(true);
        }
        if let Some(allowed) = self.chat_allowed_cache.get(&chat_id).await {
            return Ok(allowed);
        }
        let allowed = self.db.chat_enabled(chat_id).await?;
        self.chat_allowed_cache.insert(chat_id, allowed).await;
        Ok(allowed)
    }

    pub async fn set_chat_allowed_cache(&self, chat_id: i64, allowed: bool) {
        self.chat_allowed_cache.insert(chat_id, allowed).await;
    }

    pub fn new_selection_id(&self) -> String {
        let mut id = uuid::Uuid::new_v4().simple().to_string();
        id.truncate(16);
        id
    }

    /// Bump the per-user inline generation counter; returns `(generation, rx)`.
    /// Atomic per key via `watch::Sender::send_modify`. Wakes any in-flight
    /// search for this user so it can abort early.
    pub async fn bump_inline_generation(
        &self,
        user_id: i64,
    ) -> (u64, tokio::sync::watch::Receiver<u64>) {
        let tx = self
            .inline_generation_tx
            .get_with(user_id, async { tokio::sync::watch::channel(0u64).0 })
            .await;
        let mut generation = 0u64;
        tx.send_modify(|current| {
            *current += 1;
            generation = *current;
        });
        let rx = tx.subscribe();
        (generation, rx)
    }

    /// Queue a successfully sent audio/document for auto-delete when the user
    /// has enabled it. Skipping the spawn when `auto_delete_hours` is `None`
    /// avoids a Postgres read on every sent track.
    pub fn maybe_track_deletion(
        &self,
        user_id: i64,
        chat_id: teloxide::types::ChatId,
        message_id: teloxide::types::MessageId,
        auto_delete_hours: Option<i32>,
    ) {
        let Some(hours) = auto_delete_hours else {
            return;
        };
        let db = self.db.clone();
        tokio::spawn(async move {
            if let Err(error) = db
                .track_sent_message(chat_id.0, message_id.0, user_id, i64::from(hours) * 3600)
                .await
            {
                tracing::warn!(%error, "could not queue sent message for auto-delete");
            }
        });
    }

    pub fn uptime(&self) -> String {
        let seconds = self.started_at.elapsed().as_secs();
        let days = seconds / 86_400;
        let hours = (seconds % 86_400) / 3_600;
        let minutes = (seconds % 3_600) / 60;
        if days > 0 {
            format!("{days}d {hours}h {minutes}m")
        } else if hours > 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{minutes}m")
        }
    }
}
