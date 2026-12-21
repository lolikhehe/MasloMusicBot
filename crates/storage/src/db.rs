//! Postgres persistence. Only metadata, Telegram file identifiers and
//! short-lived coordination state are stored; audio bytes are never kept by
//! the bot.
//!
//! Static SQL goes through `sqlx::query!`/`query_scalar!` so column names and
//! bind types are checked at compile time against the schema in
//! `migrations/`. The only runtime-built statement is the batched genre upsert,
//! whose number of rows is data-dependent.
//!
//! All replicas share this database: selections, search cache, rate limits and
//! the once-per-version announcement marker work with webhooks and polling.

use common::domain::{
    CachedTrack, DigestDue, DigestSchedule, DigestSummary, DynamicsCell, FeedDue, FeedEpisode,
    Lang, ListenEntry, Provider, RecItem, Stats, SubRow, Subscriber, TrackKey, TrackMeta,
    UserRecord, UserStats,
};
use common::error::{AppError, AppResult};
use serde::de::DeserializeOwned;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgPool};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
    /// `(last_seen_by_user, last_prune_ts)`. The message hot path only reads
    /// the user row; this throttle keeps it from turning every message into a
    /// write transaction.
    seen: Arc<Mutex<(HashMap<i64, i64>, i64)>>,
}

/// Worker queue depth reported by `/selftest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub queued: i64,
    pub active: i64,
    pub oldest_queued_age_secs: Option<i64>,
}

/// `last_seen_at` is bookkeeping for the release broadcast and admin stats;
/// one write per active user per five minutes is plenty.
const LAST_SEEN_INTERVAL_SECS: i64 = 5 * 60;

/// Maximum entries kept in the per-replica `last_seen_at` throttle map.
const SEEN_HARD_CAP: usize = 32_768;

/// Default lifetime of a callback selection. Matches `AppState::selection_ttl`,
/// used by the batch writer which has no per-row TTL parameter.
const SELECTION_TTL_SECS: i64 = 30 * 60;

/// A claimed download job older than this (unix seconds) is treated as
/// abandoned and may be requeued by a booting replica. Newer leases belong to
/// a live worker and must be left alone.
const JOB_LEASE_SECS: i64 = 15 * 60;

/// A cancel request older than this may be finalized: its worker died mid-cancel
/// and can no longer write the terminal status itself.
const CANCEL_GRACE_SECS: i64 = 15 * 60;

/// One saved-album bookmark. `added_at` is a unix timestamp, like every other
/// row-struct time field in this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAlbum {
    pub album_key: String,
    pub title: String,
    pub artist: String,
    pub cover_url: Option<String>,
    pub payload_json: String,
    pub added_at: i64,
}

/// A sent message queued for auto-delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessageRef {
    pub chat_id: i64,
    pub message_id: i32,
}

/// A job atomically claimed by a worker via `FOR UPDATE SKIP LOCKED`.
#[derive(Debug, Clone)]
pub struct ClaimedJob {
    pub id: String,
    pub user_id: i64,
    pub kind: String,
    pub payload: serde_json::Value,
}

/// All-time local listen summary from `listens` + `tracks`, used when
/// ListenBrainz is not connected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalProfileSummary {
    pub playcount: u64,
    pub tracks: u64,
    pub albums: u64,
    pub artists: u64,
}

/// Target dimension for [`Db::local_top_items`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalTopKind {
    Tracks,
    Albums,
    Artists,
}

/// One row of a local top-items chart from `listens` + `tracks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTopItem {
    pub name: String,
    pub secondary: Option<String>,
    pub playcount: u64,
    pub image_url: Option<String>,
}

impl Db {
    pub async fn connect(database_url: &str) -> AppResult<Self> {
        let statement_cache = env_usize("DB_STATEMENT_CACHE", 64, 0, 512);
        let max_connections = env_usize("DB_MAX_CONNECTIONS", 12, 2, 64) as u32;
        let options = PgConnectOptions::from_str(database_url)
            .map_err(|error| AppError::Config(format!("DATABASE_URL: {error}")))?
            // This database holds a cache of Telegram file ids and counters,
            // not billing data. Skipping the WAL flush per write removes a
            // multi-millisecond fsync from the cache-hit bookkeeping path;
            // losing the last few writes after a crash only costs a re-download.
            .options([("synchronous_commit", "off")])
            .statement_cache_capacity(statement_cache);
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(1)
            .idle_timeout(Duration::from_secs(120))
            .acquire_timeout(Duration::from_secs(5))
            .test_before_acquire(false)
            .before_acquire(|conn, meta| {
                Box::pin(async move {
                    if meta.idle_for > Duration::from_secs(30) {
                        conn.ping().await?;
                    }
                    Ok(true)
                })
            })
            .connect_with(options)
            .await
            .map_err(db_err)?;
        Self::migrate(&pool).await?;
        Ok(Self::from_pool(pool))
    }

    pub async fn migrate(pool: &PgPool) -> AppResult<()> {
        // `migrate!` embeds the SQL at compile time and records checksums, so
        // an accidental edit to an applied migration is detected on startup.
        sqlx::migrate!("../../migrations")
            .run(pool)
            .await
            .map_err(|error| AppError::Other(error.into()))?;
        // A replica that crashed mid-download leaves a claimed job behind. Only
        // reclaim stale leases so a booting replica cannot reset a job that
        // another replica is still actively working on.
        let db = Self::from_pool(pool.clone());
        let now = unix_now();
        // A worker that died after a cancel request cannot settle its own row;
        // do it here so the key is not locked by an active cancelled job.
        let _ = db.finalize_cancelled_jobs(now).await;
        let _ = db.requeue_stale_jobs().await;
        let _ = sqlx::query!("DELETE FROM search_cache WHERE expires_at < $1", now)
            .execute(pool)
            .await;
        let _ = sqlx::query!("DELETE FROM selections WHERE expires_at < $1", now)
            .execute(pool)
            .await;
        Ok(())
    }

    /// Reclaim stale active leases whose workers appear dead so queued items
    /// continue draining.
    pub async fn requeue_stale_jobs(&self) -> AppResult<u64> {
        let now = unix_now();
        let result = sqlx::query!(
            "UPDATE download_jobs
             SET status = 'queued', claimed_by = NULL, updated_at = $1
             WHERE status IN ('downloading', 'uploading') AND cancel_requested = false
               AND updated_at < $2",
            now,
            now - JOB_LEASE_SECS
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// Hand back any active jobs still owned by `worker` on graceful shutdown
    /// timeout so another replica can pick them up immediately.
    pub async fn requeue_worker_jobs(&self, worker: &str) -> AppResult<u64> {
        let result = sqlx::query!(
            "UPDATE download_jobs
             SET status = 'queued', claimed_by = NULL, updated_at = $2
             WHERE claimed_by = $1
               AND status IN ('downloading', 'uploading')
               AND cancel_requested = false",
            worker,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// Settle jobs whose worker died after a cancel request. The grace window
    /// gives a live worker mid-cancel time to write the terminal status itself.
    pub async fn finalize_cancelled_jobs(&self, now: i64) -> AppResult<u64> {
        let result = sqlx::query!(
            "UPDATE download_jobs
             SET status = 'cancelled', cancel_requested = false, updated_at = $1
             WHERE status IN ('queued','downloading','uploading')
               AND cancel_requested AND updated_at < $2",
            now,
            now - CANCEL_GRACE_SECS
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// Periodic counterparts of the one-shot cleanup in `migrate()`.
    pub async fn delete_expired_selections(&self) -> AppResult<()> {
        sqlx::query!("DELETE FROM selections WHERE expires_at < $1", unix_now())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub async fn delete_expired_search_cache(&self) -> AppResult<()> {
        sqlx::query!("DELETE FROM search_cache WHERE expires_at < $1", unix_now())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// Record a sent message for auto-delete. A repeated message id refreshes
    /// both its owner and its deadline instead of failing on the primary key.
    pub async fn track_sent_message(
        &self,
        chat_id: i64,
        message_id: i32,
        user_id: i64,
        delete_after_secs: i64,
    ) -> AppResult<()> {
        sqlx::query!(
            "INSERT INTO sent_messages (chat_id, message_id, user_id, delete_after)
             VALUES ($1, $2, $3, to_timestamp(EXTRACT(EPOCH FROM now())::bigint + $4))
             ON CONFLICT (chat_id, message_id) DO UPDATE SET
                 user_id = excluded.user_id,
                 delete_after = excluded.delete_after",
            chat_id,
            message_id,
            user_id,
            delete_after_secs
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Messages whose auto-delete deadline has passed, soonest first.
    pub async fn due_sent_messages(&self, limit: i64) -> AppResult<Vec<SentMessageRef>> {
        let rows = sqlx::query!(
            "SELECT chat_id, message_id FROM sent_messages
             WHERE delete_after <= now()
             ORDER BY delete_after
             LIMIT $1",
            limit
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| SentMessageRef {
                chat_id: row.chat_id,
                message_id: row.message_id,
            })
            .collect())
    }

    pub async fn delete_sent_message(&self, chat_id: i64, message_id: i32) -> AppResult<()> {
        sqlx::query!(
            "DELETE FROM sent_messages WHERE chat_id = $1 AND message_id = $2",
            chat_id,
            message_id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn delete_sent_messages_batch(&self, pairs: &[(i64, i32)]) -> AppResult<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let chat_ids: Vec<i64> = pairs.iter().map(|&(c, _)| c).collect();
        let message_ids: Vec<i32> = pairs.iter().map(|&(_, m)| m).collect();
        sqlx::query!(
            "DELETE FROM sent_messages
             WHERE (chat_id, message_id) IN (
                 SELECT * FROM unnest($1::bigint[], $2::int[])
             )",
            &chat_ids,
            &message_ids
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Janitor safety net: drop rows that were already due more than
    /// `older_than_secs` ago (e.g. the bot was down when they came due).
    pub async fn delete_stale_sent_messages(&self, older_than_secs: i64) -> AppResult<u64> {
        let result = sqlx::query!(
            "DELETE FROM sent_messages
             WHERE delete_after < to_timestamp(EXTRACT(EPOCH FROM now())::bigint - $1)",
            older_than_secs
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// Drop only finished jobs older than `retention_secs`; active and recently
    /// finished jobs stay so a slow replica can still report their outcome.
    pub async fn delete_old_finished_jobs(&self, retention_secs: i64) -> AppResult<()> {
        sqlx::query!(
            "DELETE FROM download_jobs
             WHERE status IN ('done', 'failed', 'cancelled') AND updated_at < $1",
            unix_now() - retention_secs
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Wrap an existing pool (used by `#[sqlx::test]`, which creates one
    /// isolated database per test and applies migrations itself).
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            seen: Arc::new(Mutex::new((HashMap::new(), 0))),
        }
    }

    /// `/selftest`: worker queue depth. `oldest_queued_at` is the unix time of
    /// the oldest job still waiting for a worker (`None` when nothing waits).
    pub async fn queue_snapshot(&self) -> AppResult<QueueSnapshot> {
        let row = sqlx::query!(
            r#"SELECT
                 COUNT(*) FILTER (WHERE status = 'queued' AND NOT cancel_requested) AS "queued!",
                 COUNT(*) FILTER (WHERE status IN ('downloading', 'uploading')) AS "active!",
                 MIN(created_at) FILTER (WHERE status = 'queued' AND NOT cancel_requested) AS oldest_queued_at
               FROM download_jobs
               WHERE status IN ('queued', 'downloading', 'uploading')"#
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(QueueSnapshot {
            queued: row.queued,
            active: row.active,
            oldest_queued_age_secs: row
                .oldest_queued_at
                .map(|created| (unix_now() - created).max(0)),
        })
    }

    /// Lightweight liveness check used by /healthz.
    pub async fn ping(&self) -> bool {
        sqlx::query_scalar!("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .map(|value| value == Some(1))
            .unwrap_or(false)
    }

    pub async fn get_track(&self, key: &TrackKey, quality: u32) -> AppResult<Option<CachedTrack>> {
        let row = sqlx::query!(
            "SELECT track_key, quality, file_id, file_unique_id, source_url, provider, title,
                    performer, album, duration_secs, size_bytes, thumbnail_url, genres,
                    chat_id, message_id
             FROM tracks WHERE track_key = $1 AND quality = $2",
            key.as_str(),
            i64::from(quality)
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(row.map(|row| {
            let provider = row
                .provider
                .parse::<Provider>()
                .unwrap_or(Provider::YouTube);
            CachedTrack {
                key: TrackKey(row.track_key),
                file_id: row.file_id,
                file_unique_id: row.file_unique_id,
                source_url: row.source_url,
                provider,
                meta: TrackMeta {
                    title: row.title,
                    performer: row.performer,
                    album: row.album,
                    duration_secs: row
                        .duration_secs
                        .and_then(|value| u32::try_from(value).ok()),
                    thumbnail_url: row.thumbnail_url,
                    genres: serde_json::from_str(&row.genres).unwrap_or_default(),
                },
                chat_id: row.chat_id,
                message_id: row.message_id,
            }
        }))
    }

    /// Batch variant of `get_track`: rows for a set of keys at one quality.
    /// Callers dedup per key; `(track_key, quality)` is already the primary key.
    pub async fn tracks_for_keys(
        &self,
        keys: &[TrackKey],
        quality: u32,
    ) -> AppResult<Vec<CachedTrack>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = keys.iter().map(|key| key.as_str().to_owned()).collect();
        let rows = sqlx::query!(
            "SELECT track_key, quality, file_id, file_unique_id, source_url, provider, title,
                    performer, album, duration_secs, size_bytes, thumbnail_url, genres,
                    chat_id, message_id
             FROM tracks WHERE track_key = ANY($1) AND quality = $2",
            &keys,
            i64::from(quality)
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(rows
            .into_iter()
            .map(|row| CachedTrack {
                key: TrackKey(row.track_key),
                file_id: row.file_id,
                file_unique_id: row.file_unique_id,
                source_url: row.source_url,
                provider: row
                    .provider
                    .parse::<Provider>()
                    .unwrap_or(Provider::YouTube),
                meta: TrackMeta {
                    title: row.title,
                    performer: row.performer,
                    album: row.album,
                    duration_secs: row
                        .duration_secs
                        .and_then(|value| u32::try_from(value).ok()),
                    thumbnail_url: row.thumbnail_url,
                    genres: serde_json::from_str(&row.genres).unwrap_or_default(),
                },
                chat_id: row.chat_id,
                message_id: row.message_id,
            })
            .collect())
    }

    /// Find an already-downloaded track by the Telegram file id of the audio
    /// the bot sent. Used by `/convert` when replying to a track message.
    pub async fn track_by_file_id(&self, file_id: &str) -> AppResult<Option<CachedTrack>> {
        let row = sqlx::query!(
            "SELECT track_key, quality, file_id, file_unique_id, source_url, provider, title,
                    performer, album, duration_secs, thumbnail_url, genres, chat_id, message_id
             FROM tracks WHERE file_id = $1
             ORDER BY last_used_at DESC
             LIMIT 1",
            file_id
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(row.map(|row| CachedTrack {
            key: TrackKey(row.track_key),
            file_id: row.file_id,
            file_unique_id: row.file_unique_id,
            source_url: row.source_url,
            provider: row
                .provider
                .parse::<Provider>()
                .unwrap_or(Provider::YouTube),
            meta: TrackMeta {
                title: row.title,
                performer: row.performer,
                album: row.album,
                duration_secs: row
                    .duration_secs
                    .and_then(|value| u32::try_from(value).ok()),
                thumbnail_url: row.thumbnail_url,
                genres: serde_json::from_str(&row.genres).unwrap_or_default(),
            },
            chat_id: row.chat_id,
            message_id: row.message_id,
        }))
    }

    pub async fn put_track(
        &self,
        track: &CachedTrack,
        quality: u32,
        size_bytes: Option<i64>,
        chat_id: Option<i64>,
        message_id: Option<i64>,
    ) -> AppResult<()> {
        let now = unix_now();
        let genres = serde_json::to_string(&track.meta.genres).unwrap_or_else(|_| "[]".to_owned());
        sqlx::query!(
            "INSERT INTO tracks
                (track_key, quality, file_id, file_unique_id, source_url, provider, title, performer,
                 album, duration_secs, size_bytes, thumbnail_url, genres, created_at, last_used_at, uses,
                 chat_id, message_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, 1, $16, $17)
             ON CONFLICT(track_key, quality) DO UPDATE SET
                file_id = excluded.file_id,
                file_unique_id = excluded.file_unique_id,
                source_url = excluded.source_url,
                provider = excluded.provider,
                title = excluded.title,
                performer = excluded.performer,
                album = excluded.album,
                duration_secs = excluded.duration_secs,
                size_bytes = excluded.size_bytes,
                thumbnail_url = excluded.thumbnail_url,
                genres = excluded.genres,
                last_used_at = excluded.last_used_at,
                uses = tracks.uses + 1,
                chat_id = excluded.chat_id,
                message_id = excluded.message_id",
            track.key.as_str(),
            i64::from(quality),
            track.file_id,
            track.file_unique_id,
            track.source_url,
            track.provider.as_str(),
            track.meta.title,
            track.meta.performer,
            track.meta.album,
            track.meta.duration_secs.map(i64::from),
            size_bytes,
            track.meta.thumbnail_url,
            genres,
            now,
            now,
            chat_id,
            message_id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn touch_track(&self, key: &TrackKey, quality: u32) -> AppResult<()> {
        sqlx::query!(
            "UPDATE tracks SET last_used_at = $1, uses = uses + 1
             WHERE track_key = $2 AND quality = $3",
            unix_now(),
            key.as_str(),
            i64::from(quality)
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn purge_track(&self, key: &TrackKey) -> AppResult<bool> {
        let result = sqlx::query!("DELETE FROM tracks WHERE track_key = $1", key.as_str())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// One statement instead of three round trips; `/stats` runs on demand but
    /// the three scans used to hit the same rows separately.
    pub async fn stats(&self) -> AppResult<Stats> {
        let row = sqlx::query!(
            "SELECT t.tracks, (SELECT COUNT(*) FROM users) AS users, t.sends
             FROM (SELECT COUNT(*) AS tracks, COALESCE(SUM(uses), 0)::BIGINT AS sends FROM tracks) t"
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(Stats {
            tracks: row.tracks.unwrap_or_default(),
            users: row.users.unwrap_or_default(),
            sends: row.sends.unwrap_or_default(),
        })
    }

    /// L2 search cache: fetch a cached payload if it has not expired.
    pub async fn get_search_cache(&self, provider: &str, query: &str) -> AppResult<Option<String>> {
        let row = sqlx::query!(
            "SELECT result FROM search_cache
             WHERE provider = $1 AND query = $2 AND expires_at >= $3",
            provider,
            query,
            unix_now()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|row| row.result))
    }

    /// L2 search cache: store a payload with a TTL.
    pub async fn put_search_cache(
        &self,
        provider: &str,
        query: &str,
        result_json: &str,
        ttl: Duration,
    ) -> AppResult<()> {
        let expires_at = unix_now() + ttl.as_secs() as i64;
        sqlx::query!(
            "INSERT INTO search_cache (provider, query, result, expires_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT(provider, query) DO UPDATE SET
                result = excluded.result,
                expires_at = excluded.expires_at",
            provider,
            query,
            result_json,
            expires_at
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Message hot path. The common case (returning user) is a single `SELECT`;
    /// `last_seen_at` is only written once per `LAST_SEEN_INTERVAL_SECS`.
    /// First contact inserts the row and returns its defaults.
    pub async fn ensure_user(&self, id: i64, fallback: Lang) -> AppResult<UserRecord> {
        if let Some(user) = self.user_by_id(id).await? {
            self.touch_last_seen(id).await;
            return Ok(user);
        }

        let now = unix_now();
        // `DO NOTHING` keeps a concurrent first message from failing with a
        // unique-constraint error; both replicas end up reading the same row.
        sqlx::query!(
            "INSERT INTO users (user_id, language, quality, banned, created_at, last_seen_at)
             VALUES ($1, $2, 192, 0, $3, $4)
             ON CONFLICT(user_id) DO NOTHING",
            id,
            fallback.code(),
            now,
            now
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        self.mark_seen(id, now);

        self.user_by_id(id)
            .await?
            .ok_or_else(|| AppError::Message("user row disappeared after insert".to_owned()))
    }

    pub async fn user_by_id(&self, id: i64) -> AppResult<Option<UserRecord>> {
        let row = sqlx::query!(
            "SELECT language, quality, banned, search_source, tags_enabled, lastfm_user,
                    hq_cover, lastfm_stats, genre_analysis, album_info, audio_format,
                    normalize_audio, auto_delete_hours
             FROM users WHERE user_id = $1",
            id
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|row| UserRecord {
            lang: Lang::from_code(&row.language).unwrap_or(Lang::En),
            quality: u32::try_from(row.quality).unwrap_or(192),
            banned: row.banned != 0,
            search_source: row
                .search_source
                .parse::<Provider>()
                .unwrap_or(Provider::YouTube),
            tags_enabled: row.tags_enabled != 0,
            lastfm_user: row.lastfm_user,
            hq_cover: row.hq_cover != 0,
            lastfm_stats: row.lastfm_stats != 0,
            genre_analysis: row.genre_analysis != 0,
            album_info: row.album_info != 0,
            audio_format: row.audio_format,
            normalize_audio: row.normalize_audio != 0,
            auto_delete_hours: row.auto_delete_hours,
        }))
    }

    /// Write `last_seen_at` at most once per interval per user per replica.
    async fn touch_last_seen(&self, id: i64) {
        const WATERMARK: usize = 8_192;
        const PRUNE_COOLDOWN_SECS: i64 = 60;
        let now = unix_now();
        {
            let mut guard = self
                .seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (ref mut seen, ref mut last_prune) = *guard;
            if seen.len() > WATERMARK && now.saturating_sub(*last_prune) >= PRUNE_COOLDOWN_SECS {
                seen.retain(|_, stamp| now.saturating_sub(*stamp) < LAST_SEEN_INTERVAL_SECS);
                *last_prune = now;
            }
            if let Some(stamp) = seen.get(&id)
                && now.saturating_sub(*stamp) < LAST_SEEN_INTERVAL_SECS
            {
                return;
            }
            if seen.len() < SEEN_HARD_CAP || seen.contains_key(&id) {
                seen.insert(id, now);
            }
        }
        if let Err(error) = sqlx::query!(
            "UPDATE users SET last_seen_at = $1 WHERE user_id = $2",
            now,
            id
        )
        .execute(&self.pool)
        .await
        {
            warn!(%error, user_id = id, "failed to update last_seen_at");
        }
    }

    fn mark_seen(&self, id: i64, now: i64) {
        let mut guard = self
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (ref mut seen, _) = *guard;
        if seen.len() >= SEEN_HARD_CAP && !seen.contains_key(&id) {
            seen.retain(|_, stamp| now.saturating_sub(*stamp) < LAST_SEEN_INTERVAL_SECS);
        }
        if seen.len() < SEEN_HARD_CAP || seen.contains_key(&id) {
            seen.insert(id, now);
        }
    }

    pub async fn set_language(&self, id: i64, lang: Lang) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET language = $1, last_seen_at = $2 WHERE user_id = $3",
            lang.code(),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_quality(&self, id: i64, quality: u32) -> AppResult<()> {
        // 0 is the lossless sentinel (FLAC); keep it, clamp the rest.
        let quality = if quality == 0 {
            0
        } else {
            quality.clamp(64, 320)
        } as i64;
        sqlx::query!(
            "UPDATE users SET quality = $1, last_seen_at = $2 WHERE user_id = $3",
            quality,
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_search_source(&self, id: i64, source: Provider) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET search_source = $1, last_seen_at = $2 WHERE user_id = $3",
            source.as_str(),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_lastfm_user(&self, id: i64, lastfm_user: Option<&str>) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET lastfm_user = $1, last_seen_at = $2 WHERE user_id = $3",
            lastfm_user,
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_hq_cover(&self, id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET hq_cover = $1, last_seen_at = $2 WHERE user_id = $3",
            i64::from(enabled),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_lastfm_stats(&self, id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET lastfm_stats = $1, last_seen_at = $2 WHERE user_id = $3",
            i64::from(enabled),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Per-user auto-delete lifetime in hours; `None` disables auto-delete.
    /// Mirrors `set_lastfm_stats`: one UPDATE, same `last_seen_at` write.
    pub async fn set_auto_delete_hours(&self, user_id: i64, hours: Option<i32>) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET auto_delete_hours = $1, last_seen_at = $2 WHERE user_id = $3",
            hours,
            unix_now(),
            user_id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Read side for the auto-delete setting. Kept as a dedicated accessor so
    /// callers don't pay for the column on the message hot path (`user_by_id`).
    pub async fn auto_delete_hours(&self, user_id: i64) -> AppResult<Option<i32>> {
        Ok(sqlx::query_scalar!(
            "SELECT auto_delete_hours FROM users WHERE user_id = $1",
            user_id
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .flatten())
    }

    pub async fn set_genre_analysis(&self, id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET genre_analysis = $1, last_seen_at = $2 WHERE user_id = $3",
            i64::from(enabled),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_album_info(&self, id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET album_info = $1, last_seen_at = $2 WHERE user_id = $3",
            i64::from(enabled),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Add the track to the caller's favorites; returns `true` when it was
    /// added and `false` when an existing entry was removed (toggle).
    pub async fn toggle_favorite(
        &self,
        id: i64,
        key: &str,
        title: &str,
        performer: Option<&str>,
    ) -> AppResult<bool> {
        // Both statements share one transaction: a concurrent toggle cannot
        // observe the row between the insert and the delete.
        let mut transaction = self.pool.begin().await.map_err(db_err)?;
        let inserted = sqlx::query!(
            "INSERT INTO favorites (user_id, track_key, title, performer, added_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id, track_key) DO NOTHING",
            id,
            key,
            title,
            performer,
            unix_now()
        )
        .execute(&mut *transaction)
        .await
        .map_err(db_err)?
        .rows_affected()
            > 0;
        if inserted {
            transaction.commit().await.map_err(db_err)?;
            return Ok(true);
        }
        sqlx::query!(
            "DELETE FROM favorites WHERE user_id = $1 AND track_key = $2",
            id,
            key
        )
        .execute(&mut *transaction)
        .await
        .map_err(db_err)?;
        transaction.commit().await.map_err(db_err)?;
        Ok(false)
    }

    pub async fn is_favorite(&self, id: i64, key: &str) -> AppResult<bool> {
        let row = sqlx::query!(
            "SELECT 1 AS present FROM favorites WHERE user_id = $1 AND track_key = $2 LIMIT 1",
            id,
            key
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.is_some())
    }

    /// `(key, title, performer)` saved via the ⭐ button, newest first.
    pub async fn favorites(
        &self,
        id: i64,
        limit: u64,
    ) -> AppResult<Vec<(String, String, Option<String>)>> {
        let rows = sqlx::query!(
            "SELECT track_key, title, performer FROM favorites
             WHERE user_id = $1 ORDER BY added_at DESC LIMIT $2",
            id,
            limit as i64
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| (row.track_key, row.title, row.performer))
            .collect())
    }

    /// Save an album bookmark. `album_key` is its dedup identity, so saving a
    /// second time is a no-op. Returns `true` only when a new row was inserted.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_album(
        &self,
        user_id: i64,
        album_key: &str,
        title: &str,
        artist: &str,
        cover_url: Option<&str>,
        payload_json: &str,
    ) -> AppResult<bool> {
        let result = sqlx::query!(
            "INSERT INTO saved_albums
                (user_id, album_key, title, artist, cover_url, payload_json)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (user_id, album_key) DO NOTHING",
            user_id,
            album_key,
            title,
            artist,
            cover_url,
            payload_json
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Remove one saved album. Returns `false` when it was not saved.
    pub async fn delete_saved_album(&self, user_id: i64, album_key: &str) -> AppResult<bool> {
        let result = sqlx::query!(
            "DELETE FROM saved_albums WHERE user_id = $1 AND album_key = $2",
            user_id,
            album_key
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Saved albums, newest first.
    pub async fn saved_albums(
        &self,
        user_id: i64,
        limit: u32,
        offset: u32,
    ) -> AppResult<Vec<SavedAlbum>> {
        let rows = sqlx::query!(
            "SELECT album_key, title, artist, cover_url, payload_json,
                    EXTRACT(EPOCH FROM added_at)::BIGINT AS added_at
             FROM saved_albums WHERE user_id = $1
             ORDER BY added_at DESC, album_key ASC
             LIMIT $2 OFFSET $3",
            user_id,
            i64::from(limit),
            i64::from(offset)
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| SavedAlbum {
                album_key: row.album_key,
                title: row.title,
                artist: row.artist,
                cover_url: row.cover_url,
                payload_json: row.payload_json,
                added_at: row.added_at.unwrap_or_default(),
            })
            .collect())
    }

    pub async fn count_saved_albums(&self, user_id: i64) -> AppResult<i64> {
        Ok(sqlx::query_scalar!(
            "SELECT COUNT(*) FROM saved_albums WHERE user_id = $1",
            user_id
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?
        .unwrap_or_default())
    }

    /// Keys from the list the caller has already listened to (the ↩ marker).
    pub async fn heard_before(
        &self,
        id: i64,
        keys: &[String],
    ) -> AppResult<std::collections::HashSet<String>> {
        if keys.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let rows = sqlx::query!(
            "SELECT DISTINCT track_key FROM listens WHERE user_id = $1 AND track_key = ANY($2)",
            id,
            keys
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|row| row.track_key).collect())
    }

    pub async fn set_audio_format(&self, id: i64, format: &str) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET audio_format = $1, last_seen_at = $2 WHERE user_id = $3",
            format,
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_normalize_audio(&self, id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET normalize_audio = $1, last_seen_at = $2 WHERE user_id = $3",
            i64::from(enabled),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn audio_prefs(&self, id: i64) -> AppResult<(String, bool)> {
        let row = sqlx::query!(
            "SELECT audio_format, normalize_audio FROM users WHERE user_id = $1",
            id
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row
            .map(|row| (row.audio_format, row.normalize_audio != 0))
            .unwrap_or_else(|| ("auto".to_owned(), false)))
    }

    pub async fn set_chat_enabled(
        &self,
        chat_id: i64,
        enabled: bool,
        added_by: i64,
    ) -> AppResult<()> {
        sqlx::query!(
            "INSERT INTO chats (chat_id, enabled, added_by, created_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT(chat_id) DO UPDATE SET enabled = excluded.enabled,
                added_by = excluded.added_by",
            chat_id,
            enabled,
            added_by,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn chat_enabled(&self, chat_id: i64) -> AppResult<bool> {
        Ok(
            sqlx::query_scalar!("SELECT enabled FROM chats WHERE chat_id = $1", chat_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?
                .unwrap_or(false),
        )
    }

    /// Record one downloaded track for the genre analyzer. The user's toggle is
    /// checked in the same statement that deduplicates the track, so there is
    /// no separate read; genres are upserted in one multi-row statement.
    /// Returns `true` when the track was new (its genres were counted).
    pub async fn record_genres(
        &self,
        id: i64,
        track_key: &str,
        genres: &[String],
    ) -> AppResult<bool> {
        if genres.is_empty() {
            return Ok(false);
        }
        // Genres may repeat within one track's tag list ("Rock", "rock");
        // count each distinct label once, keeping the first spelling.
        let mut unique: Vec<String> = Vec::with_capacity(genres.len());
        for genre in genres {
            let genre = genre.trim();
            if genre.is_empty() || unique.iter().any(|seen| seen.eq_ignore_ascii_case(genre)) {
                continue;
            }
            unique.push(genre.to_owned());
        }
        if unique.is_empty() {
            return Ok(false);
        }
        let now = unix_now();
        let recorded = sqlx::query_scalar!(
            "WITH dedup AS (
                 INSERT INTO user_genre_tracks (user_id, track_key, created_at)
                 SELECT $1, $2, $3
                 WHERE EXISTS (SELECT 1 FROM users WHERE user_id = $1 AND genre_analysis = 1)
                 ON CONFLICT DO NOTHING
                 RETURNING 1
             ),
             e AS (
                 INSERT INTO user_genre_events (user_id, genre, created_at)
                 SELECT $1, g, $3 FROM dedup, unnest($4::text[]) AS g
             ),
             t AS (
                 INSERT INTO user_genres (user_id, genre, listens, updated_at)
                 SELECT $1, g, 1, $3 FROM dedup, unnest($4::text[]) AS g
                 ON CONFLICT (user_id, genre) DO UPDATE SET
                     listens = user_genres.listens + 1,
                     updated_at = excluded.updated_at
             )
             SELECT EXISTS (SELECT 1 FROM dedup)",
            id,
            track_key,
            now,
            &unique
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(recorded.unwrap_or(false))
    }

    /// Most-listened genres for one user, highest first.
    pub async fn top_genres(&self, id: i64, limit: usize) -> AppResult<Vec<(String, i64)>> {
        let rows = sqlx::query!(
            "SELECT genre, listens FROM user_genres
             WHERE user_id = $1
             ORDER BY listens DESC, genre ASC
             LIMIT $2",
            id,
            limit.clamp(1, 50) as i64
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| (row.genre, row.listens))
            .collect())
    }

    /// Genre counts within a time window, for `/genres [bars] [period]`.
    pub async fn top_genres_since(
        &self,
        id: i64,
        limit: usize,
        since: i64,
    ) -> AppResult<Vec<(String, i64)>> {
        let rows = sqlx::query!(
            "SELECT genre, COUNT(*) AS listens FROM user_genre_events
             WHERE user_id = $1 AND created_at >= $2
             GROUP BY genre
             ORDER BY listens DESC, genre ASC
             LIMIT $3",
            id,
            since,
            limit.clamp(1, 50) as i64
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| (row.genre, row.listens.unwrap_or_default()))
            .collect())
    }

    /// Counters for `/me`. Durations are taken from the cached metadata of
    /// distinct counted tracks (best known quality), never from disk.
    pub async fn user_stats(&self, id: i64) -> AppResult<UserStats> {
        let row = sqlx::query!(
            "SELECT
                 (SELECT COUNT(*) FROM user_genre_tracks WHERE user_id = $1) AS tracks,
                 (SELECT COALESCE(SUM(listens), 0)::BIGINT FROM user_genres WHERE user_id = $1) AS listens,
                 (SELECT COUNT(*) FROM user_genres WHERE user_id = $1) AS genres,
                 (SELECT COALESCE(SUM(duration), 0)::BIGINT FROM (
                      SELECT MAX(t.duration_secs) AS duration
                      FROM user_genre_tracks g
                      JOIN tracks t ON t.track_key = g.track_key
                      WHERE g.user_id = $1
                      GROUP BY g.track_key
                  ) d) AS seconds",
            id
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(UserStats {
            tracks: row.tracks.unwrap_or_default(),
            listens: row.listens.unwrap_or_default(),
            genres: row.genres.unwrap_or_default(),
            seconds: row.seconds.unwrap_or_default(),
        })
    }

    /// Number of distinct tracks counted by the analyzer.
    pub async fn genre_track_count(&self, id: i64) -> AppResult<i64> {
        let count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM user_genre_tracks WHERE user_id = $1",
            id
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(count.unwrap_or_default())
    }

    pub async fn set_tags_enabled(&self, id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query!(
            "UPDATE users SET tags_enabled = $1, last_seen_at = $2 WHERE user_id = $3",
            i64::from(enabled),
            unix_now(),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_banned(&self, id: i64, banned: bool) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE users SET banned = $1 WHERE user_id = $2",
            i64::from(banned),
            id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Recipients of the release notice: everyone who has used the bot and is
    /// not banned, most recently seen first.
    pub async fn active_user_ids(&self) -> AppResult<Vec<(i64, Lang)>> {
        let rows = sqlx::query!(
            "SELECT user_id, language FROM users WHERE banned = 0 ORDER BY last_seen_at DESC"
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let lang = Lang::from_code(&row.language).unwrap_or(Lang::En);
                (row.user_id, lang)
            })
            .collect())
    }

    pub async fn get_meta(&self, key: &str) -> AppResult<Option<String>> {
        sqlx::query_scalar!("SELECT meta_value FROM meta WHERE meta_key = $1", key)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn set_meta(&self, key: &str, value: &str) -> AppResult<()> {
        sqlx::query!(
            "INSERT INTO meta (meta_key, meta_value) VALUES ($1, $2)
             ON CONFLICT(meta_key) DO UPDATE SET meta_value = excluded.meta_value",
            key,
            value
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Atomically claim the `announced_version` slot so only one booting replica
    /// broadcasts release notes for `version`.
    pub async fn claim_announced_version(&self, version: &str) -> AppResult<bool> {
        let result = sqlx::query!(
            "INSERT INTO meta (meta_key, meta_value)
             VALUES ('announced_version', $1)
             ON CONFLICT (meta_key) DO UPDATE
             SET meta_value = excluded.meta_value
             WHERE meta.meta_value IS DISTINCT FROM excluded.meta_value",
            version
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    // ---- Listening history, genre dynamics and digests (v2.5) ------------

    /// Append one delivered track to the history. Only metadata is persisted;
    /// audio, covers and lyrics are never written to disk by the bot.
    pub async fn record_listen(
        &self,
        user_id: i64,
        track_key: &str,
        title: &str,
        performer: Option<&str>,
        genres: &[String],
    ) -> AppResult<()> {
        if title.trim().is_empty() {
            return Ok(());
        }
        let genres = serde_json::to_value(genres).unwrap_or_else(|_| serde_json::json!([]));
        sqlx::query!(
            "INSERT INTO listens (user_id, track_key, title, performer, genres, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
            user_id,
            track_key,
            title,
            performer,
            genres,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Most recent listens in a time window, newest first.
    pub async fn list_listens(
        &self,
        user_id: i64,
        since: i64,
        limit: i64,
    ) -> AppResult<Vec<ListenEntry>> {
        let rows = sqlx::query!(
            "SELECT title, performer, created_at FROM listens
             WHERE user_id = $1 AND created_at >= $2
             ORDER BY created_at DESC, id DESC
             LIMIT $3",
            user_id,
            since,
            limit.clamp(1, 50)
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| ListenEntry {
                title: row.title,
                performer: row.performer,
                created_at: row.created_at,
            })
            .collect())
    }

    pub async fn count_listens(&self, user_id: i64, since: i64) -> AppResult<i64> {
        let count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM listens WHERE user_id = $1 AND created_at >= $2",
            user_id,
            since
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(count.unwrap_or_default())
    }

    /// All-time local listening totals from `listens` joined with cached `tracks`
    /// metadata (for distinct album counts).
    pub async fn local_profile_summary(&self, user_id: i64) -> AppResult<LocalProfileSummary> {
        let row = sqlx::query!(
            "SELECT
                 COUNT(*)::BIGINT AS playcount,
                 COUNT(DISTINCT l.track_key)::BIGINT AS tracks,
                 COUNT(DISTINCT NULLIF(BTRIM(t.album), ''))::BIGINT AS albums,
                 COUNT(DISTINCT NULLIF(BTRIM(l.performer), ''))::BIGINT AS artists
             FROM listens l
             LEFT JOIN LATERAL (
                 SELECT album
                 FROM tracks t
                 WHERE t.track_key = l.track_key
                 ORDER BY t.last_used_at DESC
                 LIMIT 1
             ) t ON true
             WHERE l.user_id = $1",
            user_id
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(LocalProfileSummary {
            playcount: row.playcount.unwrap_or_default().max(0) as u64,
            tracks: row.tracks.unwrap_or_default().max(0) as u64,
            albums: row.albums.unwrap_or_default().max(0) as u64,
            artists: row.artists.unwrap_or_default().max(0) as u64,
        })
    }

    /// Top tracks, albums, or artists from the user's local Postgres `listens`
    /// history since `since` (unix seconds).
    pub async fn local_top_items(
        &self,
        user_id: i64,
        since: i64,
        kind: LocalTopKind,
        limit: i64,
    ) -> AppResult<Vec<LocalTopItem>> {
        let limit = limit.clamp(1, 100);
        match kind {
            LocalTopKind::Tracks => {
                let rows = sqlx::query!(
                    "SELECT
                         l.title,
                         NULLIF(BTRIM(COALESCE(l.performer, '')), '') AS performer,
                         COUNT(*)::BIGINT AS playcount,
                         MAX(NULLIF(BTRIM(t.thumbnail_url), '')) AS image_url
                     FROM listens l
                     LEFT JOIN LATERAL (
                         SELECT thumbnail_url
                         FROM tracks t
                         WHERE t.track_key = l.track_key
                         ORDER BY t.last_used_at DESC
                         LIMIT 1
                     ) t ON true
                     WHERE l.user_id = $1 AND l.created_at >= $2
                     GROUP BY l.title, NULLIF(BTRIM(COALESCE(l.performer, '')), '')
                     ORDER BY playcount DESC, l.title ASC
                     LIMIT $3",
                    user_id,
                    since,
                    limit
                )
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
                Ok(rows
                    .into_iter()
                    .map(|row| LocalTopItem {
                        name: row.title,
                        secondary: row.performer,
                        playcount: row.playcount.unwrap_or_default().max(0) as u64,
                        image_url: row.image_url,
                    })
                    .collect())
            }
            LocalTopKind::Albums => {
                let rows = sqlx::query!(
                    "SELECT
                         BTRIM(t.album) AS name,
                         MAX(NULLIF(BTRIM(l.performer), '')) AS artist,
                         COUNT(*)::BIGINT AS playcount,
                         MAX(NULLIF(BTRIM(t.thumbnail_url), '')) AS image_url
                     FROM listens l
                     INNER JOIN LATERAL (
                         SELECT album, thumbnail_url
                         FROM tracks t
                         WHERE t.track_key = l.track_key
                           AND t.album IS NOT NULL AND BTRIM(t.album) <> ''
                         ORDER BY t.last_used_at DESC
                         LIMIT 1
                     ) t ON true
                     WHERE l.user_id = $1 AND l.created_at >= $2
                     GROUP BY BTRIM(t.album)
                     ORDER BY playcount DESC, BTRIM(t.album) ASC
                     LIMIT $3",
                    user_id,
                    since,
                    limit
                )
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
                Ok(rows
                    .into_iter()
                    .filter_map(|row| {
                        let name = row.name?;
                        Some(LocalTopItem {
                            name,
                            secondary: row.artist,
                            playcount: row.playcount.unwrap_or_default().max(0) as u64,
                            image_url: row.image_url,
                        })
                    })
                    .collect())
            }
            LocalTopKind::Artists => {
                let rows = sqlx::query!(
                    "SELECT
                         BTRIM(l.performer) AS name,
                         COUNT(*)::BIGINT AS playcount
                     FROM listens l
                     WHERE l.user_id = $1
                       AND l.created_at >= $2
                       AND l.performer IS NOT NULL
                       AND BTRIM(l.performer) <> ''
                     GROUP BY BTRIM(l.performer)
                     ORDER BY playcount DESC, BTRIM(l.performer) ASC
                     LIMIT $3",
                    user_id,
                    since,
                    limit
                )
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
                Ok(rows
                    .into_iter()
                    .filter_map(|row| {
                        let name = row.name?;
                        Some(LocalTopItem {
                            name,
                            secondary: None,
                            playcount: row.playcount.unwrap_or_default().max(0) as u64,
                            image_url: None,
                        })
                    })
                    .collect())
            }
        }
    }

    /// Genre listens grouped into fixed unix-second buckets. The chart layer
    /// turns this sparse list into a dense matrix for the selected window.
    pub async fn genre_dynamics(
        &self,
        user_id: i64,
        since: i64,
        bucket_secs: i64,
    ) -> AppResult<Vec<DynamicsCell>> {
        let rows = sqlx::query!(
            "SELECT (created_at / $2) * $2 AS bucket, genre, COUNT(*) AS listens
             FROM user_genre_events
             WHERE user_id = $1 AND created_at >= $3
             GROUP BY bucket, genre
             ORDER BY bucket ASC, listens DESC, genre ASC",
            user_id,
            bucket_secs.max(1),
            since
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| DynamicsCell {
                bucket: row.bucket.unwrap_or_default(),
                genre: row.genre,
                listens: row.listens.unwrap_or_default(),
            })
            .collect())
    }

    /// Create or update a user's digest plan. `last_sent_at` is deliberately
    /// not cleared, so changing the hour does not re-send an old digest.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_digest_schedule(
        &self,
        user_id: i64,
        period: &str,
        enabled: bool,
        next_send_at: i64,
        quiet_start: i16,
        quiet_end: i16,
    ) -> AppResult<()> {
        let now = unix_now();
        sqlx::query!(
            "INSERT INTO digest_schedule
                (user_id, period, enabled, next_send_at, quiet_start_utc, quiet_end_utc,
                 created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7)
             ON CONFLICT(user_id) DO UPDATE SET
                period = excluded.period,
                enabled = excluded.enabled,
                next_send_at = excluded.next_send_at,
                quiet_start_utc = excluded.quiet_start_utc,
                quiet_end_utc = excluded.quiet_end_utc,
                updated_at = excluded.updated_at",
            user_id,
            period,
            enabled,
            next_send_at,
            quiet_start,
            quiet_end,
            now
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_digest_schedule(&self, user_id: i64) -> AppResult<Option<DigestSchedule>> {
        let row = sqlx::query!(
            "SELECT period, enabled, next_send_at, last_sent_at, quiet_start_utc, quiet_end_utc
             FROM digest_schedule WHERE user_id = $1",
            user_id
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|row| DigestSchedule {
            period: row.period,
            enabled: row.enabled,
            next_send_at: row.next_send_at,
            last_sent_at: row.last_sent_at,
            quiet_start_utc: row.quiet_start_utc,
            quiet_end_utc: row.quiet_end_utc,
        }))
    }

    /// Due plans joined with the user's language. The CAS in
    /// `claim_digest`/`defer_digest` makes the claim safe with N replicas.
    pub async fn due_digests(&self, now: i64, limit: i64) -> AppResult<Vec<DigestDue>> {
        let rows = sqlx::query!(
            "SELECT s.user_id, s.period, s.next_send_at, s.quiet_start_utc, s.quiet_end_utc,
                    u.language
             FROM digest_schedule s
             JOIN users u ON u.user_id = s.user_id
             WHERE s.enabled AND s.next_send_at <= $1 AND u.banned = 0
             ORDER BY s.next_send_at ASC
             LIMIT $2",
            now,
            limit.clamp(1, 200)
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| DigestDue {
                user_id: row.user_id,
                lang: Lang::from_code(&row.language).unwrap_or(Lang::En),
                period: row.period,
                next_send_at: row.next_send_at,
                quiet_start_utc: row.quiet_start_utc,
                quiet_end_utc: row.quiet_end_utc,
            })
            .collect())
    }

    /// Atomically move a claimed plan to its next slot. Returns false when the
    /// row was already claimed/deleted by another replica.
    pub async fn claim_digest(
        &self,
        user_id: i64,
        expected_next: i64,
        next_send_at: i64,
    ) -> AppResult<bool> {
        let now = unix_now();
        let result = sqlx::query!(
            "UPDATE digest_schedule
             SET next_send_at = $3, last_sent_at = $4, updated_at = $4
             WHERE user_id = $1 AND enabled = true AND next_send_at = $2",
            user_id,
            expected_next,
            next_send_at,
            now
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Move a due plan forward without marking it sent (quiet hours, retry).
    pub async fn defer_digest(
        &self,
        user_id: i64,
        expected_next: i64,
        next_send_at: i64,
    ) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE digest_schedule SET next_send_at = $3, updated_at = $4
             WHERE user_id = $1 AND enabled = true AND next_send_at = $2",
            user_id,
            expected_next,
            next_send_at,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn disable_digest(&self, user_id: i64) -> AppResult<()> {
        sqlx::query!(
            "UPDATE digest_schedule SET enabled = false, updated_at = $2 WHERE user_id = $1",
            user_id,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn digest_summary(&self, user_id: i64, since: i64) -> AppResult<DigestSummary> {
        let row = sqlx::query!(
            r#"WITH user_listens AS (
                   SELECT track_key, title, performer, genres
                   FROM listens
                   WHERE user_id = $1 AND created_at >= $2
               ),
               counts AS (
                   SELECT COUNT(*)::BIGINT AS listens,
                          COUNT(DISTINCT track_key)::BIGINT AS tracks
                   FROM user_listens
               ),
               top_genres AS (
                   SELECT g.genre, COUNT(*)::BIGINT AS listens
                   FROM user_listens l
                   CROSS JOIN LATERAL jsonb_array_elements_text(l.genres) AS g(genre)
                   GROUP BY g.genre
                   ORDER BY listens DESC, g.genre ASC
                   LIMIT 5
               ),
               top_tracks AS (
                   SELECT title, performer, COUNT(*)::BIGINT AS listens
                   FROM user_listens
                   GROUP BY title, performer
                   ORDER BY listens DESC, title ASC
                   LIMIT 5
               )
               SELECT
                   c.listens,
                   c.tracks,
                   COALESCE(
                       (SELECT jsonb_agg(jsonb_build_array(genre, listens) ORDER BY listens DESC, genre ASC)
                        FROM top_genres),
                       '[]'::jsonb
                   ) AS "genres!",
                   COALESCE(
                       (SELECT jsonb_agg(jsonb_build_array(title, performer, listens) ORDER BY listens DESC, title ASC)
                        FROM top_tracks),
                       '[]'::jsonb
                   ) AS "top_tracks!"
               FROM counts c"#,
            user_id,
            since
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        let listens = row.listens.unwrap_or_default();
        let tracks = row.tracks.unwrap_or_default();
        if listens == 0 {
            return Ok(DigestSummary {
                listens: 0,
                tracks: 0,
                genres: Vec::new(),
                top_tracks: Vec::new(),
            });
        }
        let genres = row
            .genres
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let arr = entry.as_array()?;
                let genre = arr.first()?.as_str()?.to_owned();
                let count = arr.get(1)?.as_i64()?;
                Some((genre, count))
            })
            .collect();
        let top_tracks = row
            .top_tracks
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let arr = entry.as_array()?;
                let title = arr.first()?.as_str()?.to_owned();
                let performer = arr.get(1).and_then(|v| v.as_str()).map(str::to_owned);
                let count = arr.get(2)?.as_i64()?;
                Some((title, performer, count))
            })
            .collect();
        Ok(DigestSummary {
            listens,
            tracks,
            genres,
            top_tracks,
        })
    }

    // ---- Shared state for webhooks / multiple replicas -------------------

    /// Store a callback selection with a TTL. Every replica reads the same row,
    /// so a callback delivered to a different instance still resolves.
    pub async fn put_selection(
        &self,
        id: &str,
        kind: &str,
        user_id: i64,
        payload: serde_json::Value,
        ttl: Duration,
    ) -> AppResult<()> {
        sqlx::query!(
            "INSERT INTO selections (id, kind, user_id, payload, expires_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT(id) DO UPDATE SET
                kind = excluded.kind,
                user_id = excluded.user_id,
                payload = excluded.payload,
                expires_at = excluded.expires_at",
            id,
            kind,
            user_id,
            payload,
            unix_now() + ttl.as_secs() as i64
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Batch writer for callback selections. Rows are `(id, kind, user_id,
    /// payload_json)`; every row gets the same TTL and conflict handling as
    /// `put_selection`, in one round trip.
    pub async fn put_selections(&self, rows: &[(String, String, i64, String)]) -> AppResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = rows.iter().map(|row| row.0.clone()).collect();
        let kinds: Vec<String> = rows.iter().map(|row| row.1.clone()).collect();
        let user_ids: Vec<i64> = rows.iter().map(|row| row.2).collect();
        let payloads: Vec<String> = rows.iter().map(|row| row.3.clone()).collect();
        let expires_at = unix_now() + SELECTION_TTL_SECS;
        sqlx::query!(
            "INSERT INTO selections (id, kind, user_id, payload, expires_at)
             SELECT row.id, row.kind, row.user_id, row.payload::jsonb, $5
             FROM unnest($1::text[], $2::text[], $3::bigint[], $4::text[])
                  AS row(id, kind, user_id, payload)
             ON CONFLICT(id) DO UPDATE SET
                 kind = excluded.kind,
                 user_id = excluded.user_id,
                 payload = excluded.payload,
                 expires_at = excluded.expires_at",
            &ids,
            &kinds,
            &user_ids,
            &payloads,
            expires_at
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Fetch and deserialize a selection, checking its kind and expiry.
    pub async fn get_selection<T: DeserializeOwned>(
        &self,
        id: &str,
        kind: &str,
    ) -> AppResult<Option<T>> {
        let now = unix_now();
        let row = sqlx::query!(
            r#"SELECT payload::text AS "payload!" FROM selections
               WHERE id = $1 AND kind = $2 AND expires_at >= $3"#,
            id,
            kind,
            now
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        match serde_json::from_str(&row.payload) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                // A legacy payload the current type cannot decode is useless to
                // the caller; treat it like an expired row so callbacks never
                // error out on old data.
                warn!(%error, id, kind, "dropping selection with undecodable payload");
                let _ = sqlx::query!("DELETE FROM selections WHERE id = $1", id)
                    .execute(&self.pool)
                    .await;
                Ok(None)
            }
        }
    }

    /// Fetch and deserialize a selection only if it belongs to `user_id` and is unexpired.
    pub async fn get_selection_for_user<T: DeserializeOwned>(
        &self,
        id: &str,
        kind: &str,
        user_id: i64,
    ) -> AppResult<Option<T>> {
        let now = unix_now();
        let row = sqlx::query!(
            r#"SELECT payload::text AS "payload!" FROM selections
               WHERE id = $1 AND kind = $2 AND user_id = $3 AND expires_at >= $4"#,
            id,
            kind,
            user_id,
            now
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        match serde_json::from_str(&row.payload) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                warn!(%error, id, kind, user_id, "dropping selection with undecodable payload");
                let _ = sqlx::query!(
                    "DELETE FROM selections WHERE id = $1 AND user_id = $2",
                    id,
                    user_id
                )
                .execute(&self.pool)
                .await;
                Ok(None)
            }
        }
    }

    pub async fn delete_selection(&self, id: &str) -> AppResult<()> {
        sqlx::query!("DELETE FROM selections WHERE id = $1", id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// Atomically consume a non-expired selection. Two webhook replicas cannot
    /// both act on the same one-shot prompt (e.g. a pending `/import`).
    pub async fn take_selection(&self, id: &str, kind: &str) -> AppResult<bool> {
        let result = sqlx::query!(
            "DELETE FROM selections WHERE id = $1 AND kind = $2 AND expires_at >= $3",
            id,
            kind,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Atomically consume a non-expired selection and return its raw payload.
    /// One statement replaces the `get_selection` + `delete_selection` pair,
    /// closing the window where two replicas could both act on a one-shot
    /// callback (or a duplicate delivery could be replayed).
    pub async fn consume_selection(&self, id: &str, kind: &str) -> AppResult<Option<String>> {
        sqlx::query_scalar!(
            r#"DELETE FROM selections
               WHERE id = $1 AND kind = $2 AND expires_at >= $3
               RETURNING payload::text AS "payload!""#,
            id,
            kind,
            unix_now()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    /// Atomically consume an unexpired selection only if it belongs to `user_id`.
    pub async fn consume_selection_for_user(
        &self,
        id: &str,
        kind: &str,
        user_id: i64,
    ) -> AppResult<Option<String>> {
        sqlx::query_scalar!(
            r#"DELETE FROM selections
               WHERE id = $1 AND kind = $2 AND user_id = $3 AND expires_at >= $4
               RETURNING payload::text AS "payload!""#,
            id,
            kind,
            user_id,
            unix_now()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    // ---- Persistent download jobs ----------------------------------------

    /// Enqueue one job. Returns `false` when the id or an active job for the
    /// same user/key already exists; a fresh insert wakes an idle worker via
    /// `NOTIFY new_job`. No conflict target: both the id PK and the partial
    /// active-key index must suppress the insert atomically.
    pub async fn enqueue_job(
        &self,
        id: &str,
        user_id: i64,
        kind: &str,
        payload: serde_json::Value,
    ) -> AppResult<bool> {
        let now = unix_now();
        let inserted = sqlx::query_scalar!(
            "WITH ins AS (
                 INSERT INTO download_jobs
                     (id, user_id, kind, status, payload, created_at, updated_at)
                 VALUES ($1, $2, $3, 'queued', $4, $5, $5)
                 ON CONFLICT DO NOTHING
                 RETURNING id
             ),
             n AS MATERIALIZED (
                 SELECT pg_notify('new_job', id) FROM ins
             )
             SELECT EXISTS (SELECT 1 FROM n)",
            id,
            user_id,
            kind,
            payload,
            now
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(inserted.unwrap_or(false))
    }

    /// Claim the oldest queued job. The subquery locks the row with
    /// `SKIP LOCKED`, so several workers never claim the same job.
    pub async fn claim_next_job(&self, worker: &str) -> AppResult<Option<ClaimedJob>> {
        let row = sqlx::query!(
            "UPDATE download_jobs
             SET status = 'downloading', claimed_by = $1, updated_at = $2
             WHERE id = (
                 SELECT id FROM download_jobs
                 WHERE status = 'queued' AND NOT cancel_requested
                 ORDER BY created_at
                 FOR UPDATE SKIP LOCKED
                 LIMIT 1
             )
             RETURNING id, user_id, kind, payload",
            worker,
            unix_now()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|row| ClaimedJob {
            id: row.id,
            user_id: row.user_id,
            kind: row.kind,
            payload: row.payload,
        }))
    }

    /// True while the user has a `key` request queued, downloading or uploading.
    pub async fn find_active_job_for_user_key(&self, user_id: i64, key: &str) -> AppResult<bool> {
        Ok(sqlx::query_scalar!(
            "SELECT EXISTS(
                 SELECT 1 FROM download_jobs
                 WHERE user_id = $1 AND payload->>'key' = $2
                   AND status IN ('queued','downloading','uploading')
             )",
            user_id,
            key
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?
        .unwrap_or(false))
    }

    /// Keep an active job's lease alive and optionally move it between
    /// download/upload. Returns `false` if the row is no longer owned,
    /// active, or was cancelled.
    pub async fn touch_job(
        &self,
        id: &str,
        status: Option<&str>,
        claimed_by: &str,
    ) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE download_jobs
             SET status = COALESCE($2, status), updated_at = $4
             WHERE id = $1 AND claimed_by = $3
               AND status IN ('downloading','uploading')
               AND NOT cancel_requested",
            id,
            status,
            claimed_by,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Publish the measured mean download speed for ETA estimates on other
    /// replicas. Stored in `meta` as a decimal string.
    pub async fn publish_download_speed(&self, mean_bps: f64) -> AppResult<()> {
        self.set_meta("download_speed_bps", &mean_bps.to_string())
            .await
    }

    pub async fn read_download_speed(&self) -> AppResult<Option<f64>> {
        Ok(self
            .get_meta("download_speed_bps")
            .await?
            .and_then(|value| value.parse().ok()))
    }

    /// Move an active job to its terminal status. Only the claiming worker may
    /// write it: a requeued and re-claimed row must not be settled by the old
    /// owner's late write. A pending cancel still wins over the worker's own
    /// result, and the flag is cleared so a reused id inherits no stale cancel.
    pub async fn finish_job(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
        claimed_by: &str,
    ) -> AppResult<()> {
        sqlx::query!(
            "UPDATE download_jobs
             SET status = CASE WHEN cancel_requested THEN 'cancelled' ELSE $2 END,
                 error = $3, updated_at = $4, cancel_requested = false
             WHERE id = $1 AND claimed_by = $5 AND status IN ('queued', 'downloading', 'uploading')",
            id,
            status,
            error,
            unix_now(),
            claimed_by
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn request_cancel(&self, id: &str, user_id: i64) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE download_jobs
             SET status = CASE WHEN status = 'queued' THEN 'cancelled' ELSE status END,
                 cancel_requested = CASE WHEN status = 'queued' THEN false ELSE true END,
                 updated_at = $3
             WHERE id = $1 AND user_id = $2
               AND status IN ('queued', 'downloading', 'uploading')",
            id,
            user_id,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// `/stop`: flag every active job of a user as cancelled in one statement.
    pub async fn cancel_all_jobs_for_user(&self, user_id: i64) -> AppResult<u64> {
        let result = sqlx::query!(
            "UPDATE download_jobs
             SET status = CASE WHEN status = 'queued' THEN 'cancelled' ELSE status END,
                 cancel_requested = CASE WHEN status = 'queued' THEN false ELSE true END,
                 updated_at = $2
             WHERE user_id = $1
               AND status IN ('queued', 'downloading', 'uploading')
               AND NOT cancel_requested",
            user_id,
            unix_now()
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// `/stop`: drop every pending one-shot prompt (playlist import, album
    /// picks, lyrics choices) so no stray follow-up is acted on afterwards.
    pub async fn clear_user_selections(&self, user_id: i64) -> AppResult<u64> {
        let result = sqlx::query!("DELETE FROM selections WHERE user_id = $1", user_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    pub async fn job_cancel_requested(&self, id: &str) -> AppResult<bool> {
        Ok(sqlx::query_scalar!(
            "SELECT cancel_requested FROM download_jobs WHERE id = $1",
            id
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .unwrap_or(false))
    }

    pub async fn list_jobs(
        &self,
        user_id: i64,
        limit: i64,
    ) -> AppResult<Vec<(String, String, String, bool)>> {
        let rows = sqlx::query!(
            "SELECT id, kind, status, cancel_requested FROM download_jobs
             WHERE user_id = $1 ORDER BY created_at DESC LIMIT $2",
            user_id,
            limit
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| (row.id, row.kind, row.status, row.cancel_requested))
            .collect())
    }

    /// Atomic fixed-window rate limit shared by all replicas. Returns `false`
    /// when the user has spent the budget for the current minute.
    /// Current fixed-window hit count (used by the two-replica integration test).
    pub async fn rate_limit_hits(&self, user_id: i64) -> AppResult<i64> {
        Ok(
            sqlx::query_scalar!("SELECT hits FROM rate_limits WHERE user_id = $1", user_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?
                .unwrap_or_default(),
        )
    }

    pub async fn allow(&self, user_id: i64, limit: i64) -> AppResult<bool> {
        let now = unix_now();
        let window = now - now.rem_euclid(60);
        let row = sqlx::query!(
            "INSERT INTO rate_limits (user_id, window_start, hits) VALUES ($1, $2, 1)
             ON CONFLICT (user_id) DO UPDATE SET
                window_start = CASE
                    WHEN rate_limits.window_start < $2 THEN $2
                    ELSE rate_limits.window_start END,
                hits = CASE
                    WHEN rate_limits.window_start < $2 THEN 1
                    ELSE rate_limits.hits + 1 END
             RETURNING hits",
            user_id,
            window
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.hits <= limit)
    }

    // ---- Recommendations ---------------------------------------------------

    /// One ranked query: priority 1 from time-decayed co-listens, priority 2
    /// from globally popular items for cold users. Already-heard items are
    /// filtered in both branches.
    pub async fn recommendations(&self, user_id: i64, limit: i64) -> AppResult<Vec<RecItem>> {
        let rows = sqlx::query!(
            r#"
            WITH heard AS (
                SELECT DISTINCT lower(btrim(title)) AS title_key,
                       lower(btrim(coalesce(performer, ''))) AS performer_key
                FROM listens WHERE user_id = $1
            ),
            seed AS (
                SELECT DISTINCT lower(btrim(title)) AS title_key,
                       lower(btrim(coalesce(performer, ''))) AS performer_key
                FROM listens
                WHERE user_id = $1 AND created_at >= $2::bigint - 90 * 86400::bigint
            ),
            cooccur AS (
                SELECT c.b_t AS title_key, c.b_p AS performer_key, c.score
                FROM mv_rec_cooccurrence c
                JOIN seed s ON s.title_key = c.a_t AND s.performer_key = c.a_p
                UNION ALL
                SELECT c.a_t AS title_key, c.a_p AS performer_key, c.score
                FROM mv_rec_cooccurrence c
                JOIN seed s ON s.title_key = c.b_t AND s.performer_key = c.b_p
            ),
            candidates AS (
                SELECT co.title_key, co.performer_key,
                       coalesce(sum(co.score), 0.0)::float8 AS score, 1 AS priority
                FROM cooccur co
                WHERE NOT EXISTS (
                    SELECT 1 FROM heard h
                    WHERE h.title_key = co.title_key AND h.performer_key = co.performer_key
                )
                AND NOT EXISTS (
                    SELECT 1 FROM seed s2
                    WHERE s2.title_key = co.title_key AND s2.performer_key = co.performer_key
                )
                GROUP BY co.title_key, co.performer_key
                UNION ALL
                SELECT st.title_key AS title_key, st.performer_key AS performer_key,
                       st.listeners::float8 AS score, 2 AS priority
                FROM mv_rec_item_stats st
                WHERE NOT EXISTS (
                    SELECT 1 FROM heard h
                    WHERE h.title_key = st.title_key AND h.performer_key = st.performer_key
                )
                AND NOT EXISTS (
                    SELECT 1 FROM seed s2
                    WHERE s2.title_key = st.title_key AND s2.performer_key = st.performer_key
                )
            ),
            deduped AS (
                SELECT c.*, row_number() OVER (
                    PARTITION BY title_key, performer_key
                    ORDER BY priority ASC, score DESC
                ) AS dup_rn
                FROM candidates c
            ),
            ranked AS (
                SELECT d.title_key, d.performer_key, d.score, d.priority,
                       row_number() OVER (
                           PARTITION BY d.priority
                           ORDER BY d.score DESC, d.title_key, d.performer_key
                       ) AS rn
                FROM deduped d
                WHERE d.dup_rn = 1
            )
            SELECT coalesce(st.title, '') AS title,
                   coalesce(st.performer, '') AS performer,
                   coalesce(st.canonical_key, '') AS track_key,
                   coalesce(r.score, 0.0)::float8 AS score
            FROM ranked r
            JOIN mv_rec_item_stats st
              ON st.title_key = r.title_key AND st.performer_key = r.performer_key
            WHERE r.rn <= $3
              AND EXISTS (SELECT 1 FROM listens l WHERE l.user_id = $1)
            ORDER BY r.priority, r.score DESC
            LIMIT $3
            "#,
            user_id,
            unix_now(),
            limit
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| RecItem {
                title: row.title.unwrap_or_default(),
                performer: row.performer.unwrap_or_default(),
                track_key: row.track_key.unwrap_or_default(),
                score: row.score.unwrap_or_default(),
            })
            .collect())
    }

    /// Claim a refresh slot: the marker is written only when the last refresh
    /// is at most `stale_after` seconds old (or has never run).
    pub async fn claim_rec_refresh(&self, now: i64, stale_after: i64) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE meta SET meta_value = $1
             WHERE meta_key = 'rec_refreshed_at'
               AND coalesce(meta_value::bigint, 0) <= $2",
            now.to_string(),
            stale_after
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Rebuild the recommendation views outside a transaction. `CONCURRENTLY`
    /// keeps reads alive; both views have a UNIQUE index for it.
    pub async fn refresh_rec_views(&self) -> AppResult<()> {
        sqlx::query("REFRESH MATERIALIZED VIEW CONCURRENTLY mv_rec_item_stats")
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        sqlx::query("REFRESH MATERIALIZED VIEW CONCURRENTLY mv_rec_cooccurrence")
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    // ---- Podcast feeds -----------------------------------------------------

    pub async fn due_feeds(&self, now: i64, limit: i64) -> AppResult<Vec<FeedDue>> {
        let rows = sqlx::query!(
            "SELECT id, url, etag, last_modified, interval_secs, fail_count, next_poll_at
             FROM feeds
             WHERE enabled AND next_poll_at <= $1
             ORDER BY next_poll_at LIMIT $2",
            now,
            limit
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| FeedDue {
                id: row.id,
                url: row.url,
                etag: row.etag,
                last_modified: row.last_modified,
                interval_secs: row.interval_secs,
                fail_count: row.fail_count,
                next_poll_at: row.next_poll_at,
            })
            .collect())
    }

    /// Extend a feed's lease only if its poll slot still matches `expected_next`.
    pub async fn claim_feed(
        &self,
        id: i64,
        expected_next: i64,
        lease_until: i64,
    ) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE feeds SET next_poll_at = $3
             WHERE id = $1 AND enabled AND next_poll_at = $2",
            id,
            expected_next,
            lease_until
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Commit a finished poll. A stale lease means another worker took over,
    /// so its result is discarded.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_feed(
        &self,
        id: i64,
        expected_lease: i64,
        next_poll_at: i64,
        fail_count: i32,
        last_error: Option<&str>,
        title: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> AppResult<bool> {
        let result = sqlx::query!(
            "UPDATE feeds
             SET next_poll_at = $3, fail_count = $4, last_error = $5,
                 title = CASE WHEN $6 = '' THEN title ELSE $6 END,
                 etag = $7, last_modified = $8
             WHERE id = $1 AND next_poll_at = $2",
            id,
            expected_lease,
            next_poll_at,
            fail_count,
            last_error,
            title,
            etag,
            last_modified
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn disable_feed(&self, id: i64) -> AppResult<()> {
        sqlx::query!("UPDATE feeds SET enabled = false WHERE id = $1", id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// Insert a feed or re-enable an existing one, returning `(id, created)`.
    pub async fn insert_feed(&self, url: &str, title: &str, now: i64) -> AppResult<(i64, bool)> {
        let row = sqlx::query!(
            r#"INSERT INTO feeds (url, title, next_poll_at, added_at)
               VALUES ($1, $2, $3, $3)
               ON CONFLICT (url) DO UPDATE SET
                   enabled = true,
                   fail_count = CASE WHEN NOT feeds.enabled THEN 0 ELSE feeds.fail_count END,
                   last_error = CASE WHEN NOT feeds.enabled THEN NULL ELSE feeds.last_error END,
                   next_poll_at = CASE WHEN NOT feeds.enabled THEN excluded.next_poll_at ELSE feeds.next_poll_at END
               RETURNING id, (xmax = 0) AS "created!""#,
            url,
            title,
            now
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok((row.id, row.created))
    }

    pub async fn subscribe(&self, user_id: i64, chat_id: i64, feed_id: i64) -> AppResult<bool> {
        let result = sqlx::query!(
            "INSERT INTO podcast_subs (user_id, chat_id, feed_id) VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
            user_id,
            chat_id,
            feed_id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn unsubscribe(&self, user_id: i64, chat_id: i64, feed_id: i64) -> AppResult<()> {
        sqlx::query!(
            "DELETE FROM podcast_subs WHERE user_id = $1 AND chat_id = $2 AND feed_id = $3",
            user_id,
            chat_id,
            feed_id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn delete_orphan_feed(&self, feed_id: i64) -> AppResult<()> {
        sqlx::query!(
            "DELETE FROM feeds WHERE id = $1
             AND NOT EXISTS (SELECT 1 FROM podcast_subs WHERE feed_id = $1)",
            feed_id
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn list_subs(&self, user_id: i64, chat_id: i64) -> AppResult<Vec<SubRow>> {
        let rows = sqlx::query!(
            "SELECT f.id AS feed_id, f.title AS title
             FROM podcast_subs s JOIN feeds f ON f.id = s.feed_id
             WHERE s.user_id = $1 AND s.chat_id = $2
             ORDER BY f.id",
            user_id,
            chat_id
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| SubRow {
                feed_id: row.feed_id,
                title: row.title,
            })
            .collect())
    }

    pub async fn count_user_feeds(&self, user_id: i64) -> AppResult<i64> {
        Ok(sqlx::query_scalar!(
            "SELECT count(*) FROM podcast_subs WHERE user_id = $1",
            user_id
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?
        .unwrap_or_default())
    }

    pub async fn count_feeds(&self) -> AppResult<i64> {
        Ok(sqlx::query_scalar!("SELECT count(*) FROM feeds")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?
            .unwrap_or_default())
    }

    pub async fn episode_guids(
        &self,
        feed_id: i64,
        candidate_guids: &[String],
    ) -> AppResult<Vec<String>> {
        if candidate_guids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_scalar!(
            "SELECT guid FROM feed_episodes WHERE feed_id = $1 AND guid = ANY($2)",
            feed_id,
            candidate_guids
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    pub async fn insert_episodes(&self, feed_id: i64, eps: &[FeedEpisode]) -> AppResult<()> {
        if eps.is_empty() {
            return Ok(());
        }
        let guids: Vec<String> = eps.iter().map(|ep| ep.guid.clone()).collect();
        let titles: Vec<String> = eps.iter().map(|ep| ep.title.clone()).collect();
        let urls: Vec<String> = eps.iter().map(|ep| ep.url.clone()).collect();
        let published: Vec<Option<i64>> = eps.iter().map(|ep| ep.published_at).collect();
        sqlx::query!(
            "INSERT INTO feed_episodes (feed_id, guid, title, url, published_at)
             SELECT $1, r.guid, r.title, r.url, r.published_at
             FROM unnest($2::text[], $3::text[], $4::text[], $5::bigint[])
                  AS r(guid, title, url, published_at)
             ON CONFLICT (feed_id, guid) DO NOTHING",
            feed_id,
            &guids,
            &titles,
            &urls,
            &published as &[Option<i64>]
        )
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn subscribers_for_feed(&self, feed_id: i64) -> AppResult<Vec<Subscriber>> {
        let rows = sqlx::query!(
            "SELECT u.user_id AS user_id, s.chat_id AS chat_id, u.language AS language
             FROM podcast_subs s JOIN users u ON u.user_id = s.user_id
             WHERE s.feed_id = $1 AND u.banned = 0",
            feed_id
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|row| Subscriber {
                user_id: row.user_id,
                chat_id: row.chat_id,
                language: Lang::from_code(&row.language).unwrap_or(Lang::En),
            })
            .collect())
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn db_err(error: sqlx::Error) -> AppError {
    AppError::Other(error.into())
}

fn env_usize(key: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(default, |val| val.clamp(min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db(pool: PgPool) -> Db {
        Db::migrate(&pool).await.expect("migrate");
        Db::from_pool(pool)
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn stores_tracks_and_users(pool: PgPool) {
        let db = db(pool).await;
        let key = TrackKey::new("youtube:abc");
        let track = CachedTrack {
            key: key.clone(),
            file_id: "FILE".into(),
            file_unique_id: "UNIQUE".into(),
            source_url: Some("https://youtube.com/watch?v=abc".into()),
            provider: Provider::YouTube,
            meta: TrackMeta {
                title: "Song".into(),
                performer: Some("Artist".into()),
                duration_secs: Some(123),
                ..Default::default()
            },
            chat_id: None,
            message_id: None,
        };
        assert!(db.get_track(&key, 192).await.expect("miss").is_none());
        db.put_track(&track, 192, Some(1_234_567), None, None)
            .await
            .expect("put");
        db.put_track(&track, 320, Some(3_456_789), None, None)
            .await
            .expect("put 320");
        let cached = db.get_track(&key, 192).await.expect("get").expect("some");
        assert_eq!(cached.file_id, "FILE");
        assert_eq!(cached.meta.performer.as_deref(), Some("Artist"));

        let user = db.ensure_user(42, Lang::Uk).await.expect("user");
        assert_eq!(user.lang, Lang::Uk);
        db.set_quality(42, 320).await.expect("quality");
        db.set_language(42, Lang::En).await.expect("lang");
        let user = db.ensure_user(42, Lang::Uk).await.expect("user");
        assert_eq!(user.quality, 320);
        assert_eq!(user.lang, Lang::En);
        assert_eq!(user.search_source, Provider::YouTube);
        assert!(!user.tags_enabled);
        db.set_search_source(42, Provider::Deezer)
            .await
            .expect("source");
        db.set_tags_enabled(42, true).await.expect("tags");
        let user = db.ensure_user(42, Lang::Uk).await.expect("user");
        assert_eq!(user.search_source, Provider::Deezer);
        assert!(user.tags_enabled);
        assert!(user.lastfm_user.is_none());
        db.set_lastfm_user(42, Some("TestUser"))
            .await
            .expect("lastfm set");
        db.set_hq_cover(42, true).await.expect("hq cover");
        let user = db.ensure_user(42, Lang::Uk).await.expect("user");
        assert_eq!(user.lastfm_user.as_deref(), Some("TestUser"));
        assert!(user.hq_cover);
        assert!(user.album_info);
        db.set_album_info(42, false).await.expect("album info");
        let user = db.ensure_user(42, Lang::Uk).await.expect("user");
        assert!(!user.album_info);
        db.set_album_info(42, true).await.expect("album info on");

        db.record_listen(
            42,
            "deezer:track:2246288",
            "Alison",
            Some("Slowdive"),
            &["Dream Pop".to_owned()],
        )
        .await
        .expect("listen");
        let heard = db
            .heard_before(
                42,
                &["deezer:track:2246288".to_owned(), "youtube:x".to_owned()],
            )
            .await
            .expect("heard");
        assert!(heard.contains("deezer:track:2246288"));
        assert!(!heard.contains("youtube:x"));
        assert!(
            !db.is_favorite(42, "deezer:track:2246288")
                .await
                .expect("fav off")
        );
        assert!(
            db.toggle_favorite(42, "deezer:track:2246288", "Alison", Some("Slowdive"))
                .await
                .expect("fav add")
        );
        assert!(
            db.is_favorite(42, "deezer:track:2246288")
                .await
                .expect("fav on")
        );
        assert!(
            !db.toggle_favorite(42, "deezer:track:2246288", "Alison", Some("Slowdive"))
                .await
                .expect("fav remove")
        );
        let favorites = db.favorites(42, 30).await.expect("favorites");
        assert!(favorites.is_empty(), "toggled back off");
        db.toggle_favorite(42, "deezer:track:2246288", "Alison", Some("Slowdive"))
            .await
            .expect("fav add again");
        let favorites = db.favorites(42, 30).await.expect("favorites");
        assert_eq!(favorites.len(), 1);
        assert_eq!(favorites[0].0, "deezer:track:2246288");
        assert_eq!(favorites[0].1, "Alison");
        assert_eq!(favorites[0].2.as_deref(), Some("Slowdive"));
        db.set_lastfm_user(42, None).await.expect("lastfm off");
        let user = db.ensure_user(42, Lang::Uk).await.expect("user");
        assert!(user.lastfm_user.is_none());

        assert!(db.purge_track(&key).await.expect("purge"));
        assert!(db.get_track(&key, 192).await.expect("get").is_none());
        assert!(db.get_track(&key, 320).await.expect("get").is_none());
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn genre_analyzer_deduplicates_and_respects_toggle(pool: PgPool) {
        let db = db(pool).await;
        let user = db.ensure_user(99, Lang::En).await.expect("user");
        assert!(!user.genre_analysis);

        assert!(
            !db.record_genres(99, "youtube:one", &["Rock".to_owned()])
                .await
                .expect("record off")
        );
        assert_eq!(db.genre_track_count(99).await.expect("count"), 0);

        db.set_genre_analysis(99, true).await.expect("toggle");
        assert!(
            db.record_genres(
                99,
                "youtube:one",
                &["Rock".to_owned(), "Metal".to_owned(), "rock".to_owned()]
            )
            .await
            .expect("record one")
        );
        assert!(
            !db.record_genres(99, "youtube:one", &["Rock".to_owned()])
                .await
                .expect("record replay")
        );
        assert!(
            db.record_genres(99, "youtube:two", &["Rock".to_owned()])
                .await
                .expect("record two")
        );
        let top = db.top_genres(99, 10).await.expect("top");
        assert_eq!(top, vec![("Rock".to_owned(), 2), ("Metal".to_owned(), 1)]);
        assert_eq!(db.genre_track_count(99).await.expect("count"), 2);

        db.set_genre_analysis(99, false).await.expect("toggle off");
        assert!(
            !db.record_genres(99, "youtube:three", &["Jazz".to_owned()])
                .await
                .expect("record off again")
        );
        assert_eq!(db.genre_track_count(99).await.expect("count"), 2);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn genre_events_support_periods_and_user_stats(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(77, Lang::En).await.expect("user");
        db.set_genre_analysis(77, true).await.expect("toggle");
        db.record_genres(77, "youtube:a", &["Rock".to_owned(), "Jazz".to_owned()])
            .await
            .expect("record a");

        let all = db.top_genres_since(77, 10, 0).await.expect("all time");
        assert_eq!(all.len(), 2);
        let now = unix_now();
        let old = db.top_genres_since(77, 10, now + 60).await.expect("future");
        assert!(old.is_empty(), "future window must contain no events");

        let stats = db.user_stats(77).await.expect("stats");
        assert_eq!(stats.tracks, 1);
        assert_eq!(stats.listens, 2);
        assert_eq!(stats.genres, 2);
        assert_eq!(stats.seconds, 0);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn ensure_user_throttles_last_seen_writes(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(5, Lang::En).await.expect("create");

        sqlx::query!("UPDATE users SET last_seen_at = 0 WHERE user_id = 5")
            .execute(&db.pool)
            .await
            .expect("reset");
        db.seen.lock().expect("seen").0.remove(&5);
        db.ensure_user(5, Lang::En).await.expect("touch");
        assert!(last_seen(&db, 5).await > 0);

        sqlx::query!("UPDATE users SET last_seen_at = 0 WHERE user_id = 5")
            .execute(&db.pool)
            .await
            .expect("reset");
        db.ensure_user(5, Lang::En).await.expect("throttled touch");
        assert_eq!(last_seen(&db, 5).await, 0);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn stats_counts_tracks_and_users(pool: PgPool) {
        let db = db(pool).await;
        let key = TrackKey::new("youtube:stats");
        let track = CachedTrack {
            key: key.clone(),
            file_id: "FILE".into(),
            file_unique_id: "UNIQUE".into(),
            source_url: None,
            provider: Provider::YouTube,
            meta: TrackMeta::default(),
            chat_id: None,
            message_id: None,
        };
        db.put_track(&track, 192, Some(1000), None, None)
            .await
            .expect("put");
        db.put_track(&track, 320, Some(2000), None, None)
            .await
            .expect("put");
        db.ensure_user(1, Lang::En).await.expect("user");
        let stats = db.stats().await.expect("stats");
        assert_eq!(stats.tracks, 2);
        assert_eq!(stats.users, 1);
        assert!(stats.sends >= 0);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn search_cache_roundtrip(pool: PgPool) {
        let db = db(pool).await;
        db.put_search_cache("youtube", "soft", "[\"x\"]", Duration::from_secs(60))
            .await
            .expect("put");
        assert_eq!(
            db.get_search_cache("youtube", "soft")
                .await
                .expect("get")
                .as_deref(),
            Some("[\"x\"]")
        );
        assert!(
            db.get_search_cache("youtube", "absent")
                .await
                .expect("miss")
                .is_none()
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn shared_selection_and_rate_limit(pool: PgPool) {
        let db = db(pool).await;
        db.put_selection(
            "abc",
            "track",
            7,
            serde_json::json!({"value": 1}),
            Duration::from_secs(60),
        )
        .await
        .expect("put selection");
        let value: serde_json::Value = db
            .get_selection("abc", "track")
            .await
            .expect("get")
            .expect("some");
        assert_eq!(value["value"], 1);
        let wrong: Option<serde_json::Value> =
            db.get_selection("abc", "album").await.expect("kind");
        assert!(wrong.is_none());
        // One-shot prompts are consumed atomically: the second caller loses.
        db.put_selection(
            "take-me",
            "track",
            7,
            serde_json::json!({"value": 1}),
            Duration::from_secs(60),
        )
        .await
        .expect("put take");
        assert!(db.take_selection("take-me", "track").await.expect("take"));
        assert!(
            !db.take_selection("take-me", "track")
                .await
                .expect("second take must fail")
        );

        db.delete_selection("abc").await.expect("delete");
        assert!(
            db.get_selection::<serde_json::Value>("abc", "track")
                .await
                .expect("get")
                .is_none()
        );

        assert!(db.allow(7, 2).await.expect("first"));
        assert!(db.allow(7, 2).await.expect("second"));
        assert!(!db.allow(7, 2).await.expect("third"));
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn consume_selection_returns_payload_once(pool: PgPool) {
        let db = db(pool).await;
        db.put_selection(
            "once",
            "track",
            7,
            serde_json::json!({"v": 42}),
            Duration::from_secs(60),
        )
        .await
        .expect("put");
        let first = db
            .consume_selection("once", "track")
            .await
            .expect("consume")
            .expect("some");
        let value: serde_json::Value = serde_json::from_str(&first).expect("valid payload");
        assert_eq!(value["v"], 42);
        assert!(
            db.consume_selection("once", "track")
                .await
                .expect("consume again")
                .is_none(),
            "a consumed selection must not be returned twice"
        );
        // Wrong kind or expired rows must not be consumed either.
        db.put_selection(
            "other-kind",
            "track",
            7,
            serde_json::json!({}),
            Duration::from_secs(60),
        )
        .await
        .expect("put other");
        assert!(
            db.consume_selection("other-kind", "album")
                .await
                .expect("wrong kind")
                .is_none()
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn get_selection_drops_legacy_payload(pool: PgPool) {
        let db = db(pool).await;
        db.put_selection(
            "legacy",
            "track",
            7,
            serde_json::json!({"old": true}),
            Duration::from_secs(60),
        )
        .await
        .expect("put");
        let parsed: Option<Vec<u32>> = db.get_selection("legacy", "track").await.expect("get");
        assert!(parsed.is_none(), "undecodable payload treated as expired");
        let remaining: i64 =
            sqlx::query_scalar!("SELECT COUNT(*) FROM selections WHERE id = 'legacy'")
                .fetch_one(&db.pool)
                .await
                .expect("count")
                .unwrap_or_default();
        assert_eq!(remaining, 0, "legacy row deleted after decode failure");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn audio_prefs_and_group_mode_roundtrip(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(88, Lang::En).await.expect("user");
        assert_eq!(
            db.audio_prefs(88).await.expect("prefs"),
            ("auto".to_owned(), false)
        );
        db.set_audio_format(88, "mp3").await.expect("format");
        db.set_normalize_audio(88, true).await.expect("normalize");
        assert_eq!(
            db.audio_prefs(88).await.expect("prefs"),
            ("mp3".to_owned(), true)
        );
        let user = db.ensure_user(88, Lang::En).await.expect("user");
        assert_eq!(user.audio_format, "mp3");
        assert!(user.normalize_audio);

        assert!(!db.chat_enabled(-1001).await.expect("chat"));
        db.set_chat_enabled(-1001, true, 88).await.expect("enable");
        assert!(db.chat_enabled(-1001).await.expect("chat"));
        db.set_chat_enabled(-1001, false, 88)
            .await
            .expect("disable");
        assert!(!db.chat_enabled(-1001).await.expect("chat"));
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn jobs_are_claimed_cancelled_and_listed(pool: PgPool) {
        let db = db(pool).await;
        let payload = serde_json::json!({"key": "youtube:job"});
        assert!(
            db.enqueue_job("job-1", 42, "track", payload.clone())
                .await
                .expect("enqueue")
        );
        assert!(
            !db.enqueue_job("job-1", 42, "track", payload.clone())
                .await
                .expect("duplicate enqueue must fail")
        );
        let claimed = db
            .claim_next_job("replica-a")
            .await
            .expect("claim")
            .expect("one queued job");
        assert_eq!(claimed.id, "job-1");
        assert_eq!(claimed.user_id, 42);
        assert_eq!(claimed.kind, "track");
        assert_eq!(claimed.payload, payload);
        assert!(
            db.claim_next_job("replica-b")
                .await
                .expect("empty claim")
                .is_none()
        );
        assert!(!db.job_cancel_requested("job-1").await.expect("flag"));
        assert!(db.request_cancel("job-1", 42).await.expect("cancel"));
        assert!(db.job_cancel_requested("job-1").await.expect("flag"));
        assert!(!db.request_cancel("job-1", 43).await.expect("wrong user"));

        let jobs = db.list_jobs(42, 10).await.expect("list");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].0, "job-1");
        assert_eq!(jobs[0].1, "track");
        assert!(jobs[0].3);

        db.finish_job("job-1", "cancelled", None, "replica-a")
            .await
            .expect("finish");
        let jobs = db.list_jobs(42, 10).await.expect("list");
        assert_eq!(jobs[0].2, "cancelled");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn finish_job_honours_cancel_and_ignores_terminal(pool: PgPool) {
        let db = db(pool).await;
        db.enqueue_job("j-cancel", 1, "track", serde_json::json!({}))
            .await
            .expect("enqueue");
        db.claim_next_job("w").await.expect("claim").expect("job");
        assert!(db.request_cancel("j-cancel", 1).await.expect("cancel"));
        // Worker finishes after the cancel check: the pending cancel wins.
        db.finish_job("j-cancel", "done", None, "w")
            .await
            .expect("finish");
        let jobs = db.list_jobs(1, 10).await.expect("jobs");
        assert_eq!(jobs[0].2, "cancelled");
        assert!(!jobs[0].3, "cancel_requested cleared on finish");

        // A late second writer must not overwrite an already-terminal job.
        db.finish_job("j-cancel", "done", None, "w")
            .await
            .expect("late finish");
        let jobs = db.list_jobs(1, 10).await.expect("jobs after late finish");
        assert_eq!(jobs[0].2, "cancelled");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn only_claiming_worker_can_write_a_job(pool: PgPool) {
        let db = db(pool).await;
        db.enqueue_job(
            "owner-1",
            3,
            "track",
            serde_json::json!({"key": "owner-key"}),
        )
        .await
        .expect("enqueue");
        let claimed = db
            .claim_next_job("old-worker")
            .await
            .expect("claim")
            .expect("job");
        assert_eq!(claimed.id, "owner-1");
        // Simulate a lease requeue and re-claim by a different worker.
        sqlx::query!(
            "UPDATE download_jobs SET status = 'queued', claimed_by = NULL, updated_at = 0
             WHERE id = 'owner-1'"
        )
        .execute(&db.pool)
        .await
        .expect("requeue");
        let reclaimed = db
            .claim_next_job("new-worker")
            .await
            .expect("reclaim")
            .expect("job");
        assert_eq!(reclaimed.id, "owner-1");

        db.finish_job("owner-1", "done", None, "old-worker")
            .await
            .expect("late old finish");
        assert!(
            !db.touch_job("owner-1", Some("uploading"), "old-worker")
                .await
                .expect("late old touch")
        );
        let status: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'owner-1'")
                .fetch_one(&db.pool)
                .await
                .expect("status");
        assert_eq!(
            status, "downloading",
            "old owner cannot settle or move the row"
        );

        db.finish_job("owner-1", "done", None, "new-worker")
            .await
            .expect("new owner finish");
        let final_status: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'owner-1'")
                .fetch_one(&db.pool)
                .await
                .expect("final status");
        assert_eq!(final_status, "done");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn finalize_cancelled_jobs_settles_only_stale_cancels(pool: PgPool) {
        let db = db(pool).await;
        let now = unix_now();
        // Worker died mid-cancel: request and lease predate the grace window.
        seed_job(
            &db,
            "stale-cancel",
            "queued",
            now - 1000,
            now - 1000,
            "dead",
        )
        .await;
        sqlx::query!("UPDATE download_jobs SET cancel_requested = true WHERE id = 'stale-cancel'")
            .execute(&db.pool)
            .await
            .expect("flag stale");
        // Live worker is still inside the grace window: leave its cancel alone.
        seed_job(&db, "fresh-cancel", "downloading", now, now, "live").await;
        sqlx::query!("UPDATE download_jobs SET cancel_requested = true WHERE id = 'fresh-cancel'")
            .execute(&db.pool)
            .await
            .expect("flag fresh");

        assert_eq!(db.finalize_cancelled_jobs(now).await.expect("finalize"), 1);

        let stale_status: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'stale-cancel'")
                .fetch_one(&db.pool)
                .await
                .expect("stale status");
        let stale_flag: bool = sqlx::query_scalar!(
            "SELECT cancel_requested FROM download_jobs WHERE id = 'stale-cancel'"
        )
        .fetch_one(&db.pool)
        .await
        .expect("stale flag");
        assert_eq!(stale_status, "cancelled");
        assert!(!stale_flag, "cancel flag cleared so the key is free again");
        let fresh_status: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'fresh-cancel'")
                .fetch_one(&db.pool)
                .await
                .expect("fresh status");
        let fresh_flag: bool = sqlx::query_scalar!(
            "SELECT cancel_requested FROM download_jobs WHERE id = 'fresh-cancel'"
        )
        .fetch_one(&db.pool)
        .await
        .expect("fresh flag");
        assert_eq!(fresh_status, "downloading");
        assert!(fresh_flag, "live worker's cancel must survive");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn enqueue_job_dedups_active_key(pool: PgPool) {
        let db = db(pool).await;
        assert!(
            db.enqueue_job("dedup-1", 9, "track", serde_json::json!({"key": "k"}))
                .await
                .expect("first")
        );
        assert!(
            !db.enqueue_job("dedup-2", 9, "track", serde_json::json!({"key": "k"}))
                .await
                .expect("second")
        );
        let claimed = db.claim_next_job("w").await.expect("claim").expect("job");
        assert_eq!(claimed.id, "dedup-1");
        db.finish_job("dedup-1", "done", None, "w")
            .await
            .expect("finish");
        assert!(
            db.enqueue_job("dedup-3", 9, "track", serde_json::json!({"key": "k"}))
                .await
                .expect("reenqueue after terminal")
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn listens_feed_history_dynamics_and_digest(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(11, Lang::En).await.expect("user");
        db.set_genre_analysis(11, true).await.expect("toggle");
        let now = unix_now();
        db.record_listen(11, "yt:a", "Song A", Some("Artist"), &["Rock".into()])
            .await
            .expect("listen a");
        db.record_listen(11, "yt:b", "Song B", None, &["Jazz".into()])
            .await
            .expect("listen b");
        db.record_genres(11, "yt:a", &["Rock".into()])
            .await
            .expect("genres a");
        db.record_genres(11, "yt:b", &["Jazz".into()])
            .await
            .expect("genres b");

        let history = db.list_listens(11, now - 60, 10).await.expect("history");
        assert_eq!(history.len(), 2);
        assert_eq!(db.count_listens(11, now - 60).await.expect("count"), 2);
        assert_eq!(history[0].title, "Song B");
        let dynamics = db
            .genre_dynamics(11, now - 60, 3_600)
            .await
            .expect("dynamics");
        assert_eq!(dynamics.len(), 2);
        let summary = db.digest_summary(11, now - 60).await.expect("summary");
        assert_eq!(summary.listens, 2);
        assert_eq!(summary.tracks, 2);
        assert_eq!(summary.genres.len(), 2);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn local_profile_and_top_items_aggregate_listens(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(55, Lang::En).await.expect("user");
        let meta_a = TrackMeta {
            title: "Song A".into(),
            performer: Some("Artist 1".into()),
            album: Some("Album X".into()),
            thumbnail_url: Some("https://img.example/a.jpg".into()),
            ..Default::default()
        };
        let meta_b = TrackMeta {
            title: "Song B".into(),
            performer: Some("Artist 2".into()),
            album: None,
            thumbnail_url: None,
            ..Default::default()
        };
        let track_a = CachedTrack {
            key: TrackKey::new("yt:a"),
            file_id: "file-a".into(),
            file_unique_id: "uniq-a".into(),
            source_url: None,
            provider: Provider::YouTube,
            meta: meta_a,
            chat_id: None,
            message_id: None,
        };
        let track_b = CachedTrack {
            key: TrackKey::new("yt:b"),
            file_id: "file-b".into(),
            file_unique_id: "uniq-b".into(),
            source_url: None,
            provider: Provider::YouTube,
            meta: meta_b,
            chat_id: None,
            message_id: None,
        };
        db.put_track(&track_a, 192, None, None, None)
            .await
            .expect("put a");
        db.put_track(&track_b, 192, None, None, None)
            .await
            .expect("put b");

        let now = unix_now();
        db.record_listen(55, "yt:a", "Song A", Some("Artist 1"), &[])
            .await
            .expect("l1");
        db.record_listen(55, "yt:a", "Song A", Some("Artist 1"), &[])
            .await
            .expect("l2");
        db.record_listen(55, "yt:b", "Song B", Some("Artist 2"), &[])
            .await
            .expect("l3");

        let profile = db.local_profile_summary(55).await.expect("local profile");
        assert_eq!(
            profile,
            LocalProfileSummary {
                playcount: 3,
                tracks: 2,
                albums: 1,
                artists: 2,
            }
        );

        let top_tracks = db
            .local_top_items(55, now - 60, LocalTopKind::Tracks, 5)
            .await
            .expect("top tracks");
        assert_eq!(top_tracks.len(), 2);
        assert_eq!(top_tracks[0].name, "Song A");
        assert_eq!(top_tracks[0].playcount, 2);
        assert_eq!(
            top_tracks[0].image_url.as_deref(),
            Some("https://img.example/a.jpg")
        );

        let top_albums = db
            .local_top_items(55, now - 60, LocalTopKind::Albums, 5)
            .await
            .expect("top albums");
        assert_eq!(top_albums.len(), 1);
        assert_eq!(top_albums[0].name, "Album X");
        assert_eq!(top_albums[0].playcount, 2);

        let top_artists = db
            .local_top_items(55, now - 60, LocalTopKind::Artists, 5)
            .await
            .expect("top artists");
        assert_eq!(top_artists.len(), 2);
        assert_eq!(top_artists[0].name, "Artist 1");
        assert_eq!(top_artists[0].playcount, 2);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn digest_schedule_claim_is_atomic(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(12, Lang::Uk).await.expect("user");
        let now = unix_now();
        db.set_digest_schedule(12, "daily", true, now - 10, 23, 7)
            .await
            .expect("set");
        let due = db.due_digests(now, 10).await.expect("due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].lang, Lang::Uk);
        assert!(
            db.claim_digest(12, now - 10, now + 86_400)
                .await
                .expect("claim")
        );
        assert!(
            !db.claim_digest(12, now - 10, now + 86_400)
                .await
                .expect("second claim must fail")
        );
        assert!(db.due_digests(now, 10).await.expect("due after").is_empty());
        let schedule = db
            .get_digest_schedule(12)
            .await
            .expect("get")
            .expect("some");
        assert_eq!(schedule.period, "daily");
        assert!(schedule.last_sent_at.is_some());
        assert!(
            db.defer_digest(12, now + 86_400, now + 100_000)
                .await
                .expect("defer")
        );
        db.disable_digest(12).await.expect("disable");
        assert!(
            !db.get_digest_schedule(12)
                .await
                .expect("get")
                .expect("some")
                .enabled
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn ping_works(pool: PgPool) {
        let db = db(pool).await;
        assert!(db.ping().await);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn meta_and_announcement_recipients(pool: PgPool) {
        let db = db(pool).await;
        assert!(
            db.get_meta("announced_version")
                .await
                .expect("get")
                .is_none()
        );
        db.ensure_user(7, Lang::Uk).await.expect("user 7");
        db.ensure_user(8, Lang::En).await.expect("user 8");
        db.set_banned(8, true).await.expect("ban");
        let recipients = db.active_user_ids().await.expect("recipients");
        assert_eq!(recipients.len(), 1);
        assert_eq!(recipients[0].0, 7);
        assert!(matches!(recipients[0].1, Lang::Uk));

        db.set_meta("announced_version", "1.1.0")
            .await
            .expect("set");
        assert_eq!(
            db.get_meta("announced_version")
                .await
                .expect("get")
                .as_deref(),
            Some("1.1.0")
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn put_selections_and_tracks_for_keys(pool: PgPool) {
        let db = db(pool).await;
        let rows = vec![
            (
                "sel-a".to_owned(),
                "track".to_owned(),
                7,
                serde_json::json!({"v": 1}).to_string(),
            ),
            (
                "sel-b".to_owned(),
                "album".to_owned(),
                8,
                serde_json::json!({"v": 2}).to_string(),
            ),
        ];
        db.put_selections(&rows).await.expect("put batch");
        let a: serde_json::Value = db
            .get_selection("sel-a", "track")
            .await
            .expect("get a")
            .expect("some");
        assert_eq!(a["v"], 1);
        let b: serde_json::Value = db
            .get_selection("sel-b", "album")
            .await
            .expect("get b")
            .expect("some");
        assert_eq!(b["v"], 2);
        // Same conflict path as put_selection: id overwrites all other columns.
        db.put_selections(&[(
            "sel-a".to_owned(),
            "album".to_owned(),
            9,
            serde_json::json!({"v": 3}).to_string(),
        )])
        .await
        .expect("upsert");
        assert!(
            db.get_selection::<serde_json::Value>("sel-a", "track")
                .await
                .expect("old kind")
                .is_none()
        );
        let updated: serde_json::Value = db
            .get_selection("sel-a", "album")
            .await
            .expect("get updated")
            .expect("some");
        assert_eq!(updated["v"], 3);

        let key = TrackKey::new("youtube:batch");
        let track = CachedTrack {
            key: key.clone(),
            file_id: "FILE".into(),
            file_unique_id: "UNIQUE".into(),
            source_url: None,
            provider: Provider::YouTube,
            meta: TrackMeta {
                title: "Batch".into(),
                ..Default::default()
            },
            chat_id: None,
            message_id: None,
        };
        db.put_track(&track, 192, Some(1000), None, None)
            .await
            .expect("put");
        let other = CachedTrack {
            key: TrackKey::new("youtube:other"),
            ..track.clone()
        };
        db.put_track(&other, 192, Some(1000), None, None)
            .await
            .expect("put other");
        let found = db
            .tracks_for_keys(&[key.clone(), TrackKey::new("youtube:missing")], 192)
            .await
            .expect("keys");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, key);
        assert_eq!(found[0].meta.title, "Batch");
        assert!(
            db.tracks_for_keys(&[], 192)
                .await
                .expect("empty keys")
                .is_empty()
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn periodic_cleanup_deletes_expired_rows_and_old_jobs(pool: PgPool) {
        let db = db(pool).await;
        db.put_selection(
            "old-sel",
            "track",
            1,
            serde_json::json!({}),
            Duration::from_secs(60),
        )
        .await
        .expect("old selection");
        db.put_selection(
            "fresh-sel",
            "track",
            1,
            serde_json::json!({}),
            Duration::from_secs(60),
        )
        .await
        .expect("fresh selection");
        db.put_search_cache("yt", "old", "[]", Duration::from_secs(60))
            .await
            .expect("old cache");
        db.put_search_cache("yt", "fresh", "[]", Duration::from_secs(60))
            .await
            .expect("fresh cache");
        sqlx::query!("UPDATE selections SET expires_at = 0 WHERE id = 'old-sel'")
            .execute(&db.pool)
            .await
            .expect("backdate selection");
        sqlx::query!("UPDATE search_cache SET expires_at = 0 WHERE query = 'old'")
            .execute(&db.pool)
            .await
            .expect("backdate cache");

        db.enqueue_job("old-done", 1, "track", serde_json::json!({}))
            .await
            .expect("old job");
        db.claim_next_job("w")
            .await
            .expect("claim old")
            .expect("job");
        db.finish_job("old-done", "done", None, "w")
            .await
            .expect("finish old");
        db.enqueue_job("fresh-done", 1, "track", serde_json::json!({}))
            .await
            .expect("fresh job");
        db.claim_next_job("w")
            .await
            .expect("claim fresh")
            .expect("job");
        db.finish_job("fresh-done", "done", None, "w")
            .await
            .expect("finish fresh");
        sqlx::query!("UPDATE download_jobs SET updated_at = 0 WHERE id = 'old-done'")
            .execute(&db.pool)
            .await
            .expect("backdate job");

        db.delete_expired_selections()
            .await
            .expect("selection cleanup");
        db.delete_expired_search_cache()
            .await
            .expect("cache cleanup");
        db.delete_old_finished_jobs(60).await.expect("job cleanup");

        let old_sel: i64 =
            sqlx::query_scalar!("SELECT COUNT(*) FROM selections WHERE id = 'old-sel'")
                .fetch_one(&db.pool)
                .await
                .expect("count old selection")
                .unwrap_or_default();
        assert_eq!(old_sel, 0);
        assert!(
            db.get_selection::<serde_json::Value>("fresh-sel", "track")
                .await
                .expect("fresh selection")
                .is_some()
        );
        assert!(
            db.get_search_cache("yt", "old")
                .await
                .expect("old cache")
                .is_none()
        );
        assert!(
            db.get_search_cache("yt", "fresh")
                .await
                .expect("fresh cache")
                .is_some()
        );
        let jobs = db.list_jobs(1, 10).await.expect("jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].0, "fresh-done");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn saved_albums_save_list_delete(pool: PgPool) {
        let db = db(pool).await;
        assert!(
            db.save_album(
                42,
                "deezer:album:1",
                "Album A",
                "Artist A",
                Some("https://cover/a"),
                r#"{"source":"deezer","id":"1"}"#,
            )
            .await
            .expect("save")
        );
        assert!(
            !db.save_album(42, "deezer:album:1", "Album A", "Artist A", None, "{}")
                .await
                .expect("duplicate")
        );
        assert_eq!(db.count_saved_albums(42).await.expect("count"), 1);
        assert!(
            db.save_album(
                42,
                "youtube:album:2",
                "Album B",
                "Artist B",
                None,
                r#"{"source":"youtube","id":"2"}"#,
            )
            .await
            .expect("save 2")
        );
        assert_eq!(db.count_saved_albums(42).await.expect("count"), 2);

        // Both rows share the same `now()`; backdate one for deterministic order.
        sqlx::query!(
            "UPDATE saved_albums SET added_at = now() - interval '1 hour'
             WHERE user_id = 42 AND album_key = 'deezer:album:1'"
        )
        .execute(&db.pool)
        .await
        .expect("backdate album");

        let list = db.saved_albums(42, 10, 0).await.expect("list");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].album_key, "youtube:album:2");
        assert_eq!(list[0].title, "Album B");
        assert_eq!(list[1].album_key, "deezer:album:1");
        assert_eq!(list[1].artist, "Artist A");
        assert_eq!(list[1].cover_url.as_deref(), Some("https://cover/a"));
        assert_eq!(list[1].payload_json, r#"{"source":"deezer","id":"1"}"#);
        assert!(list[0].added_at > list[1].added_at);

        let page = db.saved_albums(42, 1, 1).await.expect("page");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].album_key, "deezer:album:1");
        assert!(
            db.saved_albums(43, 10, 0)
                .await
                .expect("other user")
                .is_empty()
        );

        assert!(
            db.delete_saved_album(42, "deezer:album:1")
                .await
                .expect("delete")
        );
        assert!(
            !db.delete_saved_album(42, "deezer:album:1")
                .await
                .expect("delete again")
        );
        assert_eq!(db.count_saved_albums(42).await.expect("count after"), 1);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn saved_albums_order_is_stable_with_tied_timestamps(pool: PgPool) {
        let db = db(pool).await;
        for (key, title) in [
            ("z:album", "Zed"),
            ("a:album", "Alpha"),
            ("m:album", "Middle"),
        ] {
            db.save_album(42, key, title, "Artist", None, "{}")
                .await
                .expect("save");
        }
        // Give every row an identical added_at so only the tiebreaker decides.
        sqlx::query!(
            "UPDATE saved_albums SET added_at = now() - interval '1 hour' WHERE user_id = 42"
        )
        .execute(&db.pool)
        .await
        .expect("tie timestamps");

        let list = db.saved_albums(42, 10, 0).await.expect("list");
        let keys: Vec<&str> = list.iter().map(|album| album.album_key.as_str()).collect();
        assert_eq!(keys, vec!["a:album", "m:album", "z:album"]);

        // The same order holds across pages, so pagination cannot skip/duplicate.
        let first = db.saved_albums(42, 1, 0).await.expect("page 0");
        let second = db.saved_albums(42, 1, 1).await.expect("page 1");
        let third = db.saved_albums(42, 1, 2).await.expect("page 2");
        assert_eq!(first[0].album_key, "a:album");
        assert_eq!(second[0].album_key, "m:album");
        assert_eq!(third[0].album_key, "z:album");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn sent_messages_track_due_delete(pool: PgPool) {
        let db = db(pool).await;
        db.track_sent_message(-1001, 10, 42, 60)
            .await
            .expect("track");
        assert!(db.due_sent_messages(10).await.expect("due").is_empty());

        // Upsert refreshes both the owner and the deadline.
        db.track_sent_message(-1001, 10, 43, 3600)
            .await
            .expect("refresh");
        let owner: i64 = sqlx::query_scalar!(
            "SELECT user_id FROM sent_messages WHERE chat_id = -1001 AND message_id = 10"
        )
        .fetch_one(&db.pool)
        .await
        .expect("owner");
        assert_eq!(owner, 43);
        assert!(
            db.due_sent_messages(10)
                .await
                .expect("due after refresh")
                .is_empty()
        );

        sqlx::query!(
            "UPDATE sent_messages SET delete_after = now() - interval '1 second'
             WHERE chat_id = -1001 AND message_id = 10"
        )
        .execute(&db.pool)
        .await
        .expect("backdate");
        let due = db.due_sent_messages(10).await.expect("due");
        assert_eq!(
            due,
            vec![SentMessageRef {
                chat_id: -1001,
                message_id: 10
            }]
        );

        db.delete_sent_message(-1001, 10).await.expect("delete");
        assert!(
            db.due_sent_messages(10)
                .await
                .expect("due after delete")
                .is_empty()
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn delete_stale_sent_messages_only_removes_old(pool: PgPool) {
        let db = db(pool).await;
        db.track_sent_message(-2001, 1, 42, 60)
            .await
            .expect("old track");
        db.track_sent_message(-2001, 2, 42, 60)
            .await
            .expect("fresh track");
        sqlx::query!(
            "UPDATE sent_messages SET delete_after = now() - interval '2 hours'
             WHERE chat_id = -2001 AND message_id = 1"
        )
        .execute(&db.pool)
        .await
        .expect("backdate old");
        sqlx::query!(
            "UPDATE sent_messages SET delete_after = now() - interval '10 seconds'
             WHERE chat_id = -2001 AND message_id = 2"
        )
        .execute(&db.pool)
        .await
        .expect("backdate fresh");

        assert_eq!(db.delete_stale_sent_messages(60).await.expect("janitor"), 1);
        let remaining = sqlx::query!(
            "SELECT message_id FROM sent_messages WHERE chat_id = -2001 ORDER BY message_id"
        )
        .fetch_all(&db.pool)
        .await
        .expect("remaining");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].message_id, 2);
        assert_eq!(
            db.delete_stale_sent_messages(60)
                .await
                .expect("janitor again"),
            0
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn auto_delete_hours_roundtrip(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(42, Lang::En).await.expect("user");
        assert_eq!(db.auto_delete_hours(42).await.expect("default"), None);
        db.set_auto_delete_hours(42, Some(24)).await.expect("set");
        assert_eq!(db.auto_delete_hours(42).await.expect("get"), Some(24));
        db.set_auto_delete_hours(42, None).await.expect("clear");
        assert_eq!(db.auto_delete_hours(42).await.expect("get cleared"), None);
    }

    async fn seed_job(
        db: &Db,
        id: &str,
        status: &str,
        created_at: i64,
        updated_at: i64,
        claimed_by: &str,
    ) {
        sqlx::query!(
            "INSERT INTO download_jobs
                (id, user_id, kind, status, payload, created_at, updated_at, claimed_by)
             VALUES ($1, 1, 'track', $2, '{}'::jsonb, $3, $4, $5)",
            id,
            status,
            created_at,
            updated_at,
            claimed_by
        )
        .execute(&db.pool)
        .await
        .expect("seed job");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn download_speed_roundtrip(pool: PgPool) {
        let db = db(pool).await;
        assert_eq!(db.read_download_speed().await.expect("empty"), None);
        db.publish_download_speed(1234.5).await.expect("publish");
        assert_eq!(db.read_download_speed().await.expect("read"), Some(1234.5));
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn queue_is_fifo_and_active_key_is_tracked(pool: PgPool) {
        let db = db(pool).await;
        assert!(
            db.enqueue_job("j1", 7, "track", serde_json::json!({"key": "k1"}))
                .await
                .expect("j1")
        );
        assert!(
            db.enqueue_job("j2", 7, "track", serde_json::json!({"key": "k2"}))
                .await
                .expect("j2")
        );
        // created_at is whole seconds; backdate one row to make FIFO explicit.
        sqlx::query!("UPDATE download_jobs SET created_at = 0 WHERE id = 'j1'")
            .execute(&db.pool)
            .await
            .expect("backdate");
        assert!(
            db.find_active_job_for_user_key(7, "k1")
                .await
                .expect("k1 queued")
        );
        let first = db.claim_next_job("w1").await.expect("claim").expect("j1");
        assert_eq!(first.id, "j1");
        let second = db.claim_next_job("w2").await.expect("claim").expect("j2");
        assert_eq!(second.id, "j2");
        assert_ne!(first.id, second.id, "two claims never return the same row");
        assert!(
            db.claim_next_job("w3")
                .await
                .expect("empty claim")
                .is_none()
        );
        assert!(
            db.find_active_job_for_user_key(7, "k1")
                .await
                .expect("k1 active")
        );
        assert!(
            db.find_active_job_for_user_key(7, "k2")
                .await
                .expect("k2 active")
        );
        assert!(
            !db.find_active_job_for_user_key(8, "k1")
                .await
                .expect("other user")
        );
        assert!(
            !db.find_active_job_for_user_key(7, "nope")
                .await
                .expect("missing key")
        );
        db.finish_job("j1", "done", None, "w1")
            .await
            .expect("finish");
        assert!(
            !db.find_active_job_for_user_key(7, "k1")
                .await
                .expect("done")
        );
        assert!(
            db.find_active_job_for_user_key(7, "k2")
                .await
                .expect("still active")
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn touch_job_advances_lease_only_for_active_jobs(pool: PgPool) {
        let db = db(pool).await;
        seed_job(&db, "touch-1", "downloading", 100, 0, "w1").await;
        seed_job(&db, "touch-2", "queued", 100, 0, "w2").await;
        assert!(
            db.touch_job("touch-1", Some("uploading"), "w1")
                .await
                .expect("touch")
        );
        let status: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'touch-1'")
                .fetch_one(&db.pool)
                .await
                .expect("status");
        assert_eq!(status, "uploading");
        let updated: i64 =
            sqlx::query_scalar!("SELECT updated_at FROM download_jobs WHERE id = 'touch-1'")
                .fetch_one(&db.pool)
                .await
                .expect("updated_at");
        assert!(updated > 0, "touch advances updated_at");
        assert!(
            !db.touch_job("touch-2", Some("downloading"), "w2")
                .await
                .expect("no-op")
        );
        let queued: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'touch-2'")
                .fetch_one(&db.pool)
                .await
                .expect("status");
        assert_eq!(queued, "queued", "touch ignores non-active jobs");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn enqueue_notifies_new_job(pool: PgPool) {
        let db = db(pool).await;
        // A dedicated pool keeps LISTEN from holding the test pool's only
        // connection while the enqueue needs one.
        let options = db.pool.connect_options();
        let listener_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with((*options).clone())
            .await
            .expect("listener pool");
        let mut listener = sqlx::postgres::PgListener::connect_with(&listener_pool)
            .await
            .expect("listener");
        listener.listen("new_job").await.expect("listen");
        assert!(
            db.enqueue_job("n-1", 7, "track", serde_json::json!({}))
                .await
                .expect("enqueue")
        );
        let notification = tokio::time::timeout(Duration::from_secs(2), listener.recv())
            .await
            .expect("notify within 2s")
            .expect("recv");
        assert_eq!(notification.channel(), "new_job");
        assert_eq!(notification.payload(), "n-1");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn recommendations_collapses_aliases(pool: PgPool) {
        let db = db(pool).await;
        let none = &[] as &[String];
        // A is heard by 11 (youtube) and 12 (alias key, same title/performer).
        db.record_listen(11, "youtube:a", "Alpha", Some("Artist A"), none)
            .await
            .expect("A/11");
        db.record_listen(12, "deezer:track:x", " Alpha ", Some(" artist a "), none)
            .await
            .expect("A/12 alias");
        // B is heard by 11, 12 and 13 -> pairs (A,B) and (B,C) reach 2 users.
        db.record_listen(11, "youtube:b", "Beta", Some("Artist B"), none)
            .await
            .expect("B/11");
        db.record_listen(12, "youtube:b", "Beta", Some("Artist B"), none)
            .await
            .expect("B/12");
        db.record_listen(13, "youtube:b", "Beta", Some("Artist B"), none)
            .await
            .expect("B/13");
        // C is unknown to 11, heard by 12 and 13; 12's "youtube:c1" is modal.
        db.record_listen(12, "youtube:c1", "Gamma", Some("Artist C"), none)
            .await
            .expect("C/12 first");
        db.record_listen(12, "youtube:c1", "Gamma", Some("Artist C"), none)
            .await
            .expect("C/12 second");
        db.record_listen(13, "youtube:c2", "Gamma", Some("Artist C"), none)
            .await
            .expect("C/13");

        db.refresh_rec_views().await.expect("refresh");

        let recs = db.recommendations(11, 8).await.expect("recommendations");
        let keys: Vec<&str> = recs.iter().map(|r| r.track_key.as_str()).collect();
        assert!(keys.contains(&"youtube:c1"), "C recommended: {keys:?}");
        assert!(!keys.contains(&"youtube:a"), "A already heard: {keys:?}");
        assert!(!keys.contains(&"youtube:b"), "B already heard: {keys:?}");
        let c = recs
            .iter()
            .find(|r| r.track_key == "youtube:c1")
            .expect("C");
        assert_eq!(c.title, "Gamma");
        assert_eq!(c.performer, "Artist C");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn cold_user_gets_global_fallback_and_empty_user_gets_nothing(pool: PgPool) {
        let db = db(pool).await;
        let none = &[] as &[String];
        db.record_listen(21, "youtube:a", "Alpha", Some("Artist A"), none)
            .await
            .expect("cold user's one listen");
        db.record_listen(31, "youtube:b", "Beta", Some("Artist B"), none)
            .await
            .expect("B");
        db.record_listen(32, "youtube:c", "Gamma", Some("Artist C"), none)
            .await
            .expect("C");
        db.refresh_rec_views().await.expect("refresh");

        let recs = db.recommendations(21, 8).await.expect("recommendations");
        let keys: Vec<&str> = recs.iter().map(|r| r.track_key.as_str()).collect();
        assert!(keys.contains(&"youtube:b"), "priority-2 fallback: {keys:?}");
        assert!(keys.contains(&"youtube:c"), "priority-2 fallback: {keys:?}");
        assert!(
            !keys.contains(&"youtube:a"),
            "heard item filtered: {keys:?}"
        );
        assert!(
            db.recommendations(99, 8).await.expect("empty").is_empty(),
            "user without listens gets nothing"
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn claim_rec_refresh_is_a_cas(pool: PgPool) {
        let db = db(pool).await;
        let now = unix_now();
        assert!(db.claim_rec_refresh(now, 3600).await.expect("first claim"));
        assert!(!db.claim_rec_refresh(now, 3600).await.expect("second claim"));
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn feeds_due_claim_and_finish(pool: PgPool) {
        let db = db(pool).await;
        let now = unix_now();
        let (due, due_created) = db
            .insert_feed("https://a/rss", "A", now - 100)
            .await
            .expect("due feed");
        assert!(due_created);
        let (future, future_created) = db
            .insert_feed("https://b/rss", "B", now + 1000)
            .await
            .expect("future feed");
        assert!(future_created);
        let (off, off_created) = db
            .insert_feed("https://c/rss", "C", now - 100)
            .await
            .expect("off feed");
        assert!(off_created);
        assert_eq!(
            db.insert_feed("https://a/rss", "A", now)
                .await
                .expect("dup feed"),
            (due, false)
        );
        db.disable_feed(off).await.expect("disable");

        let rows = db.due_feeds(now, 10).await.expect("due feeds");
        assert_eq!(rows.len(), 1, "only enabled and due feeds");
        assert_eq!(rows[0].id, due);
        assert_eq!(rows[0].url, "https://a/rss");
        assert_eq!(rows[0].interval_secs, 3600);
        assert_eq!(rows[0].fail_count, 0);

        let lease = now + 600;
        assert!(db.claim_feed(due, now - 100, lease).await.expect("claim"));
        assert!(
            !db.claim_feed(due, now - 100, lease)
                .await
                .expect("stale claim")
        );
        assert!(
            db.due_feeds(now, 10)
                .await
                .expect("claimed not due")
                .is_empty()
        );

        assert!(
            !db.finish_feed(due, now - 100, lease + 100, 0, None, "A", Some("e1"), None)
                .await
                .expect("stale finish")
        );
        assert!(
            db.finish_feed(
                due,
                lease,
                lease + 100,
                2,
                Some("boom"),
                "A2",
                Some("e2"),
                Some("Mon")
            )
            .await
            .expect("finish")
        );
        let rows = db.due_feeds(lease + 100, 10).await.expect("after finish");
        assert_eq!(rows.len(), 1);
        let title: String = sqlx::query_scalar!("SELECT title FROM feeds WHERE id = $1", due)
            .fetch_one(&db.pool)
            .await
            .expect("title");
        assert_eq!(title, "A2");
        assert_eq!(rows[0].etag.as_deref(), Some("e2"));
        assert_eq!(rows[0].last_modified.as_deref(), Some("Mon"));
        assert_eq!(rows[0].fail_count, 2);

        // Empty title is a "keep the stored value" sentinel (304 / failed poll).
        let lease2 = lease + 200;
        assert!(
            db.claim_feed(due, lease + 100, lease2)
                .await
                .expect("re-claim")
        );
        assert!(
            db.finish_feed(due, lease2, lease2 + 100, 0, None, "", None, None)
                .await
                .expect("finish keep title")
        );
        let title2: String = sqlx::query_scalar!("SELECT title FROM feeds WHERE id = $1", due)
            .fetch_one(&db.pool)
            .await
            .expect("title2");
        assert_eq!(
            title2, "A2",
            "empty title sentinel must not blank the title"
        );
        let _ = future;
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn episodes_and_subs_are_deduplicated(pool: PgPool) {
        let db = db(pool).await;
        db.ensure_user(41, Lang::En).await.expect("user 41");
        db.ensure_user(42, Lang::Uk).await.expect("user 42");
        let (feed, _) = db
            .insert_feed("https://a/rss", "A", unix_now())
            .await
            .expect("feed");

        let eps = vec![
            common::domain::FeedEpisode {
                guid: "g1".into(),
                title: "One".into(),
                url: "https://a/1".into(),
                published_at: Some(10),
            },
            common::domain::FeedEpisode {
                guid: "g2".into(),
                title: "Two".into(),
                url: "https://a/2".into(),
                published_at: None,
            },
        ];
        db.insert_episodes(feed, &eps)
            .await
            .expect("insert episodes");
        db.insert_episodes(feed, &eps)
            .await
            .expect("duplicate episodes");
        let guids = db
            .episode_guids(feed, &["g1".to_owned(), "g2".to_owned()])
            .await
            .expect("guids");
        assert_eq!(guids.len(), 2, "episodes dedup on (feed_id, guid)");

        assert!(db.subscribe(41, 100, feed).await.expect("sub 41/100"));
        assert!(!db.subscribe(41, 100, feed).await.expect("dup sub"));
        assert!(db.subscribe(41, 200, feed).await.expect("sub 41/200"));
        assert!(db.subscribe(42, 100, feed).await.expect("sub 42/100"));
        assert_eq!(db.count_user_feeds(41).await.expect("count 41"), 2);
        assert_eq!(db.count_user_feeds(42).await.expect("count 42"), 1);
        assert_eq!(db.count_feeds().await.expect("count feeds"), 1);
        let subs = db.list_subs(41, 100).await.expect("list subs");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].feed_id, feed);
        assert_eq!(subs[0].title, "A");
        let recipients = db.subscribers_for_feed(feed).await.expect("recipients");
        assert_eq!(recipients.len(), 3);
        assert!(
            recipients
                .iter()
                .any(|r| r.user_id == 42 && r.language == Lang::Uk)
        );
        db.unsubscribe(42, 100, feed).await.expect("unsub");
        assert_eq!(
            db.subscribers_for_feed(feed)
                .await
                .expect("recipients")
                .len(),
            2
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn delete_orphan_feed_and_cascade(pool: PgPool) {
        let db = db(pool).await;
        let now = unix_now();
        let (kept, _) = db
            .insert_feed("https://kept/rss", "Kept", now)
            .await
            .expect("kept");
        let (orphan, _) = db
            .insert_feed("https://orphan/rss", "Orphan", now)
            .await
            .expect("orphan");
        db.subscribe(7, 1, kept).await.expect("sub kept");
        db.insert_episodes(
            kept,
            &[common::domain::FeedEpisode {
                guid: "g".into(),
                title: "T".into(),
                url: "https://kept/1".into(),
                published_at: None,
            }],
        )
        .await
        .expect("episode");

        db.delete_orphan_feed(kept)
            .await
            .expect("keep subscribed feed");
        db.delete_orphan_feed(orphan).await.expect("delete orphan");
        assert_eq!(db.count_feeds().await.expect("feeds"), 1);

        sqlx::query!("DELETE FROM feeds WHERE id = $1", kept)
            .execute(&db.pool)
            .await
            .expect("cascade feed delete");
        assert!(
            db.episode_guids(kept, &["g".to_owned()])
                .await
                .expect("episodes")
                .is_empty()
        );
        assert_eq!(db.count_user_feeds(7).await.expect("subs"), 0);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn recommendations_bidirectional_and_cross_priority_dedup(pool: PgPool) {
        let db = db(pool).await;
        let none = &[] as &[String];
        // User 101 hears "Zebra" ('zebra' > 'alpha'), so mv_rec_cooccurrence stores
        // (a_t='alpha', b_t='zebra'). Recommendations must traverse b -> a and dedup
        // 'alpha' across priority 1 (cooccurrence) and priority 2 (global fallback).
        db.record_listen(101, "youtube:zebra", "Zebra", Some("Artist Z"), none)
            .await
            .expect("101 zebra");
        for uid in [102, 103] {
            db.record_listen(uid, "youtube:alpha", "Alpha", Some("Artist A"), none)
                .await
                .expect("alpha");
            db.record_listen(uid, "youtube:zebra", "Zebra", Some("Artist Z"), none)
                .await
                .expect("zebra");
        }
        db.record_listen(104, "youtube:mid", "Mid", Some("Artist M"), none)
            .await
            .expect("mid");

        db.refresh_rec_views().await.expect("refresh");

        let recs = db.recommendations(101, 8).await.expect("recommendations");
        let keys: Vec<&str> = recs.iter().map(|r| r.track_key.as_str()).collect();
        assert_eq!(
            keys.iter().filter(|&&k| k == "youtube:alpha").count(),
            1,
            "alpha must appear once after cross-priority dedup: {keys:?}"
        );
        let alpha_pos = keys
            .iter()
            .position(|&k| k == "youtube:alpha")
            .expect("alpha recommended");
        let mid_pos = keys
            .iter()
            .position(|&k| k == "youtube:mid")
            .expect("mid fallback");
        assert!(
            alpha_pos < mid_pos,
            "b->a cooccurrence (priority 1) must rank ahead of fallback (priority 2): {keys:?}"
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn request_cancel_cancels_queued_immediately_and_flags_active(pool: PgPool) {
        let db = db(pool).await;
        assert!(
            db.enqueue_job("rc-queued", 7, "track", serde_json::json!({}))
                .await
                .expect("enqueue queued")
        );
        assert!(
            db.request_cancel("rc-queued", 7)
                .await
                .expect("cancel queued")
        );
        let row = sqlx::query!(
            "SELECT status, cancel_requested FROM download_jobs WHERE id = 'rc-queued'"
        )
        .fetch_one(&db.pool)
        .await
        .expect("fetch queued");
        assert_eq!(row.status, "cancelled");
        assert!(!row.cancel_requested);
        assert!(
            db.claim_next_job("w1").await.expect("claim").is_none(),
            "cancelled queued job must never be claimed"
        );

        assert!(
            db.enqueue_job("rc-active", 7, "track", serde_json::json!({}))
                .await
                .expect("enqueue active")
        );
        let claimed = db
            .claim_next_job("w1")
            .await
            .expect("claim")
            .expect("active");
        assert_eq!(claimed.id, "rc-active");
        assert!(
            !db.request_cancel("rc-active", 8)
                .await
                .expect("wrong user cancel")
        );
        assert!(
            db.request_cancel("rc-active", 7)
                .await
                .expect("cancel active")
        );
        let active_row = sqlx::query!(
            "SELECT status, cancel_requested FROM download_jobs WHERE id = 'rc-active'"
        )
        .fetch_one(&db.pool)
        .await
        .expect("fetch active");
        assert_eq!(active_row.status, "downloading");
        assert!(active_row.cancel_requested);
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn requeue_worker_jobs_hands_back_only_uncancelled_active_jobs(pool: PgPool) {
        let db = db(pool).await;
        seed_job(&db, "rw-1", "downloading", 100, 100, "w1").await;
        seed_job(&db, "rw-2", "uploading", 100, 100, "w1").await;
        seed_job(&db, "rw-3", "downloading", 100, 100, "w2").await;
        seed_job(&db, "rw-4", "done", 100, 100, "w1").await;
        sqlx::query!("UPDATE download_jobs SET cancel_requested = true WHERE id = 'rw-2'")
            .execute(&db.pool)
            .await
            .expect("flag cancel");

        assert_eq!(db.requeue_worker_jobs("w1").await.expect("requeue"), 1);

        let rw1 = sqlx::query!("SELECT status, claimed_by FROM download_jobs WHERE id = 'rw-1'")
            .fetch_one(&db.pool)
            .await
            .expect("rw1");
        assert_eq!(rw1.status, "queued");
        assert!(rw1.claimed_by.is_none());

        let rw2_status: String =
            sqlx::query_scalar!("SELECT status FROM download_jobs WHERE id = 'rw-2'")
                .fetch_one(&db.pool)
                .await
                .expect("rw2");
        assert_eq!(rw2_status, "uploading");

        let rw3 = sqlx::query!("SELECT status, claimed_by FROM download_jobs WHERE id = 'rw-3'")
            .fetch_one(&db.pool)
            .await
            .expect("rw3");
        assert_eq!(rw3.status, "downloading");
        assert_eq!(rw3.claimed_by.as_deref(), Some("w2"));
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn selection_for_user_enforces_owner_kind_and_expiry(pool: PgPool) {
        let db = db(pool).await;
        db.put_selection(
            "sel-user",
            "track",
            50,
            serde_json::json!({"v": 1}),
            Duration::from_secs(60),
        )
        .await
        .expect("put");
        assert!(
            db.get_selection_for_user::<serde_json::Value>("sel-user", "track", 51)
                .await
                .expect("wrong owner")
                .is_none()
        );
        assert!(
            db.get_selection_for_user::<serde_json::Value>("sel-user", "album", 50)
                .await
                .expect("wrong kind")
                .is_none()
        );
        assert_eq!(
            db.get_selection_for_user::<serde_json::Value>("sel-user", "track", 50)
                .await
                .expect("owner")
                .expect("some")["v"],
            1
        );
        assert!(
            db.consume_selection_for_user("sel-user", "track", 51)
                .await
                .expect("wrong owner consume")
                .is_none()
        );
        assert!(
            db.consume_selection_for_user("sel-user", "track", 50)
                .await
                .expect("owner consume")
                .is_some()
        );
        assert!(
            db.consume_selection_for_user("sel-user", "track", 50)
                .await
                .expect("re-consume")
                .is_none()
        );

        db.put_selection(
            "sel-expired",
            "track",
            50,
            serde_json::json!({"v": 2}),
            Duration::ZERO,
        )
        .await
        .expect("put expired");
        sqlx::query!(
            "UPDATE selections SET expires_at = $1 WHERE id = 'sel-expired'",
            unix_now() - 1
        )
        .execute(&db.pool)
        .await
        .expect("backdate expiry");
        assert!(
            db.get_selection_for_user::<serde_json::Value>("sel-expired", "track", 50)
                .await
                .expect("expired get")
                .is_none()
        );
        assert!(
            db.consume_selection_for_user("sel-expired", "track", 50)
                .await
                .expect("expired consume")
                .is_none()
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn claim_announced_version_is_cas_per_version(pool: PgPool) {
        let db = db(pool).await;
        assert!(
            db.claim_announced_version("4.2.0")
                .await
                .expect("first 4.2.0")
        );
        assert!(
            !db.claim_announced_version("4.2.0")
                .await
                .expect("dup 4.2.0")
        );
        assert!(
            db.claim_announced_version("4.2.1")
                .await
                .expect("bump 4.2.1")
        );
        assert!(
            !db.claim_announced_version("4.2.1")
                .await
                .expect("dup 4.2.1")
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn insert_feed_returns_created_and_reenables_disabled_feed(pool: PgPool) {
        let db = db(pool).await;
        let now = unix_now();
        let (id, created) = db
            .insert_feed("https://reenable/rss", "Feed", now - 10)
            .await
            .expect("create");
        assert!(created);

        let (id2, created2) = db
            .insert_feed("https://reenable/rss", "Feed", now)
            .await
            .expect("dup");
        assert_eq!(id2, id);
        assert!(!created2);

        db.disable_feed(id).await.expect("disable");
        sqlx::query!(
            "UPDATE feeds SET fail_count = 3, last_error = 'timeout' WHERE id = $1",
            id
        )
        .execute(&db.pool)
        .await
        .expect("seed error");

        let (id3, created3) = db
            .insert_feed("https://reenable/rss", "Feed", now)
            .await
            .expect("reenable");
        assert_eq!(id3, id);
        assert!(!created3);

        let due = db.due_feeds(now, 10).await.expect("due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
        assert_eq!(due[0].fail_count, 0);
    }

    async fn last_seen(db: &Db, id: i64) -> i64 {
        sqlx::query_scalar!("SELECT last_seen_at FROM users WHERE user_id = $1", id)
            .fetch_one(&db.pool)
            .await
            .expect("last_seen")
    }
}
