//! Execution of a claimed job. The payload contract is owned by the bot-side
//! enqueue path; this module only decodes it and drives the *shared* delivery
//! functions in `telegram::bot::handlers`.

use crate::WorkerState;
use crate::guard::JobGuard;
use common::domain::{Album, AlbumRef, Provider, TrackRequest, UserRecord};
use common::error::{AppError, DownloadError};
use common::i18n;
use downloader::MAX_ZIP_TRACKS;
use serde::Deserialize;
use std::fmt::Display;
use std::time::Duration;
use storage::Db;
use storage::db::ClaimedJob;
use telegram::bot::handlers::{
    self, deliver_album_in, deliver_track_inner_in, edit_html, escape_html,
    spawn_download_countdown,
};
use telegram::bot::send;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardMarkup, InputFile, MessageId, ParseMode, ThreadId,
};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

pub enum JobSpec {
    Track {
        request: TrackRequest,
        chat_id: i64,
        thread_id: Option<i32>,
        silent: bool,
    },
    Album {
        album: Album,
        chat_id: i64,
        thread_id: Option<i32>,
        card_id: i32,
    },
    Zip {
        source: String,
        id: String,
        chat_id: i64,
        thread_id: Option<i32>,
        card_id: i32,
    },
}

#[derive(Deserialize)]
struct TrackPayload {
    chat_id: i64,
    #[serde(default)]
    thread_id: Option<i32>,
    request: TrackRequest,
    #[serde(default)]
    silent: bool,
}

#[derive(Deserialize)]
struct AlbumPayload {
    chat_id: i64,
    #[serde(default)]
    thread_id: Option<i32>,
    card_id: i32,
    album: Album,
}

#[derive(Deserialize)]
struct ZipPayload {
    chat_id: i64,
    #[serde(default)]
    thread_id: Option<i32>,
    card_id: i32,
    source: String,
    id: String,
}

/// Decode a claimed row into a typed job. Extra keys (`key`, `title`) in the
/// payload are deliberately ignored: the ledger row itself is the dedup key.
pub fn decode_claimed(job: &ClaimedJob) -> anyhow::Result<JobSpec> {
    let payload = job.payload.clone();
    match job.kind.as_str() {
        "track" => {
            let parsed: TrackPayload = serde_json::from_value(payload)?;
            Ok(JobSpec::Track {
                request: parsed.request,
                chat_id: parsed.chat_id,
                thread_id: parsed.thread_id,
                silent: parsed.silent,
            })
        }
        "album" => {
            let parsed: AlbumPayload = serde_json::from_value(payload)?;
            Ok(JobSpec::Album {
                album: parsed.album,
                chat_id: parsed.chat_id,
                thread_id: parsed.thread_id,
                card_id: parsed.card_id,
            })
        }
        "zip" => {
            let parsed: ZipPayload = serde_json::from_value(payload)?;
            Ok(JobSpec::Zip {
                source: parsed.source,
                id: parsed.id,
                chat_id: parsed.chat_id,
                thread_id: parsed.thread_id,
                card_id: parsed.card_id,
            })
        }
        other => anyhow::bail!("unknown job kind: {other}"),
    }
}

/// ytdlprs stderr can embed enclosure URLs carrying tokens; never persist or log
/// them verbatim. Keep only the first line, redact URLs, cap at 200 chars.
fn short_error(e: &impl Display) -> String {
    let raw = e.to_string();
    let first_line = raw.lines().next().unwrap_or("");
    let mut safe = String::with_capacity(first_line.len());
    let mut rest = first_line;
    while let Some(pos) = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        safe.push_str(&rest[..pos]);
        let token = &rest[pos..];
        let end = token.find(char::is_whitespace).unwrap_or(token.len());
        safe.push_str("[url]");
        rest = &token[end..];
    }
    safe.push_str(rest);
    if safe.chars().count() > 200 {
        safe = safe.chars().take(200).collect();
    }
    safe
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run one claimed job. The guard's `Drop` marks an unwind as failed, so a
/// panic anywhere below still settles the ledger row.
pub async fn execute(ws: WorkerState, job: ClaimedJob) -> anyhow::Result<()> {
    // Guard first so even a decode error settles the ledger row via Drop.
    let guard = JobGuard::from_claimed(&job, ws.app.db.clone(), ws.app.worker_id.clone());
    // Long jobs (e.g. a 25-track album) outlive the 900s lease; touch it every
    // 60s so a process restart cannot requeue a row we are still delivering.
    let hb_guard = guard.clone();
    let _hb = AbortOnDrop(tokio::spawn(async move {
        let interval = Duration::from_secs(60);
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if !hb_guard.heartbeat(None).await {
                break;
            }
        }
    }));
    let spec = match decode_claimed(&job) {
        Ok(spec) => spec,
        Err(error) => {
            guard.finish("failed", Some(&short_error(&error))).await;
            return Err(error);
        }
    };
    let outcome = match spec {
        JobSpec::Track {
            request,
            chat_id,
            thread_id,
            silent,
        } => {
            execute_track(
                &ws,
                &guard,
                request,
                chat_id,
                thread_id.map(|id| ThreadId(MessageId(id))),
                silent,
            )
            .await
        }
        JobSpec::Album {
            album,
            chat_id,
            thread_id,
            card_id,
        } => {
            execute_album(
                &ws,
                &guard,
                album,
                chat_id,
                thread_id.map(|id| ThreadId(MessageId(id))),
                card_id,
            )
            .await
        }
        JobSpec::Zip {
            source,
            id,
            chat_id,
            thread_id,
            card_id,
        } => {
            execute_zip(
                &ws,
                &guard,
                source,
                id,
                chat_id,
                thread_id.map(|id| ThreadId(MessageId(id))),
                card_id,
            )
            .await
        }
    };
    if let Err(ref error) = outcome {
        guard.finish("failed", Some(&short_error(error))).await;
    }
    outcome
}

/// Best-effort speed sample publication: the manager's rolling mean is global,
/// so one sample per completed prepare is enough for the dashboard.
async fn publish_speed(ws: &WorkerState, db: &Db) {
    if let Some(bps) = ws.app.manager.download_speed_bps()
        && let Err(error) = db.publish_download_speed(bps).await
    {
        warn!(%error, "could not publish download speed");
    }
}

async fn execute_track(
    ws: &WorkerState,
    guard: &JobGuard,
    request: TrackRequest,
    chat_id: i64,
    thread_id: Option<ThreadId>,
    silent: bool,
) -> anyhow::Result<()> {
    let db = &ws.app.db;
    let user = if guard.user_id < 0 || silent {
        UserRecord::default_for(ws.app.config.default_lang)
    } else {
        let Some(user) = db.user_by_id(guard.user_id).await? else {
            guard.finish("failed", Some("user not found")).await;
            return Ok(());
        };
        user
    };
    let lang = user.lang;
    let chat = ChatId(chat_id);
    let status = if silent {
        None
    } else {
        Some(send::send_html_in(&ws.bot, chat, thread_id, i18n::downloading(lang)).await?)
    };

    let outcome = deliver_track_inner_in(
        &ws.app,
        &ws.bot,
        chat,
        thread_id,
        request,
        guard.user_id,
        &user,
        Some((guard.id.clone(), db.clone())),
    )
    .await;

    match &outcome {
        Ok(delivery) => {
            info!(
                job_id = %guard.id,
                chat_id,
                thread_id = ?thread_id.map(|t| t.0.0),
                delivery = ?delivery,
                "track job completed"
            );
            publish_speed(ws, db).await;
            guard.finish("done", None).await;
            if let Some(status) = status {
                let _ = ws.bot.delete_message(chat, status.id).await;
            }
        }
        Err(error) => {
            if guard.cancelled().await {
                guard.finish("cancelled", None).await;
                if let Some(status) = status {
                    let _ = edit_html(&ws.bot, chat, status.id, i18n::job_cancelled(lang)).await;
                }
            } else {
                let safe_error = short_error(error);
                guard.finish("failed", Some(&safe_error)).await;
                if let Some(status) = status {
                    let text = handlers::error_text(lang, error);
                    let _ = edit_html(&ws.bot, chat, status.id, text).await;
                }
                warn!(error = %safe_error, job_id = %guard.id, "worker track delivery failed");
            }
        }
    }
    Ok(())
}

async fn execute_album(
    ws: &WorkerState,
    guard: &JobGuard,
    album: Album,
    chat_id: i64,
    thread_id: Option<ThreadId>,
    card_id: i32,
) -> anyhow::Result<()> {
    let db = &ws.app.db;
    let Some(user) = db.user_by_id(guard.user_id).await? else {
        guard.finish("failed", Some("user not found")).await;
        return Ok(());
    };
    let lang = user.lang;
    let chat = ChatId(chat_id);
    let status = send::send_html_in(
        &ws.bot,
        chat,
        thread_id,
        i18n::album_started(lang, &album.title, album.tracks.len()),
    )
    .await?;
    // Stop the source card from being a second tap target (the row is the dedup).
    strip_card_buttons(&ws.bot, chat, card_id).await;

    let result = deliver_album_in(
        &ws.app,
        &ws.bot,
        chat,
        thread_id,
        status.id,
        guard.user_id,
        &user,
        album,
        Some((guard.id.clone(), db.clone())),
    )
    .await;

    // Cancellation always wins over the delivery result (mirrors the bot path).
    if guard.cancelled().await {
        guard.finish("cancelled", None).await;
        let _ = edit_html(&ws.bot, chat, status.id, i18n::job_cancelled(lang)).await;
    } else {
        match &result {
            Ok(delivered) if *delivered > 0 => {
                publish_speed(ws, db).await;
                guard.finish("done", None).await;
                let _ = ws.bot.delete_message(chat, status.id).await;
            }
            Ok(_) => {
                guard.finish("failed", None).await;
                let _ = ws.bot.delete_message(chat, status.id).await;
            }
            Err(error) => {
                let safe_error = short_error(error);
                guard.finish("failed", Some(&safe_error)).await;
                let text = handlers::error_text(lang, error);
                let _ = edit_html(&ws.bot, chat, status.id, text).await;
                warn!(error = %safe_error, job_id = %guard.id, "worker album delivery failed");
            }
        }
    }
    Ok(())
}

/// Panic-safe bookkeeping for a ZIP job: on unwind the ledger row is settled
/// and the temporary status message removed. Both are best-effort and
/// idempotent, so overlapping with the normal tail cleanup is harmless.
struct ZipCleanupGuard {
    db: Db,
    bot: Bot,
    chat: ChatId,
    status_id: MessageId,
    job_id: String,
    worker_id: String,
    armed: bool,
}

impl Drop for ZipCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let db = self.db.clone();
        let bot = self.bot.clone();
        let chat = self.chat;
        let status_id = self.status_id;
        let job_id = self.job_id.clone();
        let worker_id = self.worker_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = db.finish_job(&job_id, "failed", None, &worker_id).await;
                let _ = bot.delete_message(chat, status_id).await;
            });
        }
    }
}

async fn strip_card_buttons(bot: &Bot, chat: ChatId, card_id: i32) {
    let _ = bot
        .edit_message_reply_markup(chat, MessageId(card_id))
        .reply_markup(InlineKeyboardMarkup::new(
            Vec::<Vec<InlineKeyboardButton>>::new(),
        ))
        .await;
}

async fn execute_zip(
    ws: &WorkerState,
    guard: &JobGuard,
    source: String,
    id: String,
    chat_id: i64,
    thread_id: Option<ThreadId>,
    card_id: i32,
) -> anyhow::Result<()> {
    let db = &ws.app.db;
    let Some(user) = db.user_by_id(guard.user_id).await? else {
        guard.finish("failed", Some("user not found")).await;
        return Ok(());
    };
    let lang = user.lang;
    let quality = user.quality;
    let hq_cover = user.hq_cover;
    let chat = ChatId(chat_id);
    strip_card_buttons(&ws.bot, chat, card_id).await;

    let status = match send::send_html_in(&ws.bot, chat, thread_id, i18n::album_packing(lang)).await
    {
        Ok(message) => message,
        Err(error) => {
            let safe_error = short_error(&error);
            warn!(error = %safe_error, job_id = %guard.id, "could not create ZIP status message");
            guard.finish("failed", Some(&safe_error)).await;
            return Ok(());
        }
    };
    let status_id = status.id;
    let mut cleanup = ZipCleanupGuard {
        db: db.clone(),
        bot: ws.bot.clone(),
        chat,
        status_id,
        job_id: guard.id.clone(),
        worker_id: ws.app.worker_id.clone(),
        armed: true,
    };

    // Inner work returns error text to report (`None` on success). All exit
    // paths converge on the tail cleanup below.
    let failure: Option<String> = async {
        if guard.cancelled().await {
            return None;
        }
        // Resolve first, bounded: the ETA must reflect the real track count.
        let resolved = tokio::time::timeout(Duration::from_secs(20), async {
            let provider: Provider = source
                .parse()
                .map_err(|_| DownloadError::Unsupported("unknown album source".to_owned()))?;
            let album = ws
                .app
                .manager
                .resolve_album(&AlbumRef {
                    provider,
                    url: Some(id.clone()),
                    title: None,
                })
                .await?;
            let all_keys: Vec<_> = album.tracks.iter().map(|track| track.key.clone()).collect();
            // `zip_album` rejects >MAX_ZIP_TRACKS keys; pack the first ones.
            let selected = all_keys.len().min(MAX_ZIP_TRACKS);
            let keys: Vec<_> = all_keys[..selected].to_vec();
            let durations: Vec<u32> = album.tracks[..selected]
                .iter()
                .filter_map(|track| track.meta.as_ref()?.duration_secs)
                .collect();
            let mut zip_quality = quality;
            let mut cached_rows = db.tracks_for_keys(&keys, zip_quality).await?;
            if cached_rows.is_empty() && zip_quality == 0 {
                cached_rows = db.tracks_for_keys(&keys, 320).await?;
                if !cached_rows.is_empty() {
                    zip_quality = 320;
                }
            }
            let cached_map: std::collections::HashMap<_, _> = cached_rows
                .into_iter()
                .map(|track| (track.key.clone(), track))
                .collect();
            Ok::<_, AppError>((album.title, keys, cached_map, durations, zip_quality))
        })
        .await;
        let (title, keys, mut cached_map, durations, mut zip_quality) = match resolved {
            Ok(Ok(resolved)) => resolved,
            Ok(Err(error)) => {
                return Some(i18n::error(
                    lang,
                    &DownloadError::Internal(short_error(&error)),
                ));
            }
            Err(_) => {
                return Some(i18n::error(
                    lang,
                    &DownloadError::Internal("album resolve timed out".to_owned()),
                ));
            }
        };
        if guard.cancelled().await {
            return None;
        }
        if cached_map.is_empty() {
            return Some(i18n::album_pack_no_tracks(lang).to_owned());
        }
        let base = i18n::album_packing(lang).to_owned();
        let estimate = if durations.is_empty() {
            None
        } else {
            let total: f64 = durations
                .iter()
                .filter_map(|&duration| {
                    ws.app.manager.estimate_download_secs(duration, zip_quality)
                })
                .sum();
            (total > 0.0).then(|| (total / 2.0).max(1.0))
        };
        let countdown = match estimate {
            Some(estimate) => {
                let eta = i18n::download_eta(lang, estimate);
                let _ = edit_html(&ws.bot, chat, status_id, format!("{base} {eta}")).await;
                Some(AbortOnDrop(spawn_download_countdown(
                    &ws.bot,
                    chat,
                    status_id,
                    base,
                    (estimate.ceil() as u64).max(1),
                    lang,
                    true,
                )))
            }
            None => {
                let _ = edit_html(&ws.bot, chat, status_id, base).await;
                None
            }
        };
        let mut result = tokio::time::timeout(
            Duration::from_secs(10 * 60),
            ws.app
                .manager
                .zip_album(&keys, cached_map.clone(), zip_quality, hq_cover, || async {
                    guard.cancelled().await
                }),
        )
        .await;
        if zip_quality == 0
            && !guard.cancelled().await
            && let Ok(Err(ref error)) = result
        {
            let lower = short_error(error).to_ascii_lowercase();
            if lower.contains("too large") || lower.contains("no track could be downloaded") {
                if let Ok(rows_320) = db.tracks_for_keys(&keys, 320).await {
                    for row in rows_320 {
                        cached_map.entry(row.key.clone()).or_insert(row);
                    }
                }
                if !cached_map.is_empty() {
                    zip_quality = 320;
                    result = tokio::time::timeout(
                        Duration::from_secs(10 * 60),
                        ws.app.manager.zip_album(
                            &keys,
                            cached_map,
                            zip_quality,
                            hq_cover,
                            || async { guard.cancelled().await },
                        ),
                    )
                    .await;
                }
            }
        }
        drop(countdown);
        if guard.cancelled().await {
            return None;
        }
        match result {
            Ok(Ok(outcome)) => {
                let safe: String = title
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || "-_. ".contains(c) {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let filename = format!("{}.zip", handlers::truncate(&safe, 80));
                let caption = i18n::albums_item(lang, &escape_html(&title), outcome.tracks as u32);
                let input = InputFile::file(&outcome.path).file_name(filename);
                let mut doc_req = ws
                    .bot
                    .send_document(chat, input)
                    .caption(caption)
                    .parse_mode(ParseMode::Html);
                if let Some(tid) = thread_id {
                    doc_req = doc_req.message_thread_id(tid);
                }
                match doc_req.await {
                    Ok(message) => {
                        ws.app.maybe_track_deletion(
                            guard.user_id,
                            chat,
                            message.id,
                            user.auto_delete_hours,
                        );
                    }
                    Err(error) => {
                        let safe_error = short_error(&error);
                        warn!(error = %safe_error, job_id = %guard.id, "album ZIP upload failed");
                        return Some(i18n::error(lang, &DownloadError::Internal(safe_error)));
                    }
                }
                None
            }
            Ok(Err(error)) => {
                let safe_error = short_error(&error);
                let lower = safe_error.to_ascii_lowercase();
                Some(if lower.contains("too large") {
                    i18n::album_pack_too_large(lang, 900)
                } else if lower.contains("no track could be downloaded") {
                    i18n::album_pack_no_tracks(lang).to_owned()
                } else {
                    i18n::error(lang, &DownloadError::Internal(safe_error))
                })
            }
            Err(_) => Some(i18n::error(
                lang,
                &DownloadError::Internal("ZIP timed out".to_owned()),
            )),
        }
    }
    .await;

    cleanup.armed = false;
    let _ = ws.bot.delete_message(chat, status_id).await;
    if guard.cancelled().await {
        guard.finish("cancelled", None).await;
    } else if failure.is_none() {
        publish_speed(ws, db).await;
        guard.finish("done", None).await;
    } else {
        guard.finish("failed", failure.as_deref()).await;
        if let Some(text) = failure {
            let _ = send::send_html_in(&ws.bot, chat, thread_id, text).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::domain::{DownloadTarget, TrackKey};

    fn sample_track_request() -> TrackRequest {
        TrackRequest {
            key: TrackKey::new("youtube:thread_test"),
            provider: Provider::YouTube,
            source_url: Some("https://youtu.be/thread_test".to_owned()),
            meta: None,
            target: DownloadTarget::Url("https://youtu.be/thread_test".to_owned()),
        }
    }

    #[test]
    fn decode_claimed_track_supports_optional_thread_id() {
        let req = sample_track_request();
        let with_thread = ClaimedJob {
            id: "j1".to_owned(),
            user_id: 42,
            kind: "track".to_owned(),
            payload: serde_json::json!({
                "key": "youtube:thread_test",
                "chat_id": -100123456,
                "thread_id": 777,
                "request": &req,
            }),
        };
        match decode_claimed(&with_thread).expect("decode with thread_id") {
            JobSpec::Track {
                chat_id,
                thread_id,
                silent,
                ..
            } => {
                assert_eq!(chat_id, -100123456);
                assert_eq!(thread_id, Some(777));
                assert!(!silent);
            }
            _ => panic!("expected Track job spec"),
        }

        let legacy_without_thread = ClaimedJob {
            id: "j2".to_owned(),
            user_id: 42,
            kind: "track".to_owned(),
            payload: serde_json::json!({
                "key": "youtube:thread_test",
                "chat_id": -100123456,
                "request": &req,
            }),
        };
        match decode_claimed(&legacy_without_thread).expect("decode legacy without thread_id") {
            JobSpec::Track { thread_id, .. } => assert_eq!(thread_id, None),
            _ => panic!("expected Track job spec"),
        }
    }
}
