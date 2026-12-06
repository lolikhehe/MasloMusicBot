//! Inline mode (`@bot query`) and the `chosen_inline_result` follow-up.
//!
//! Cached tracks answer immediately with `CachedAudio` (Telegram streams the
//! existing file_id, no bot involvement). Uncached results are articles whose
//! inline keyboard forces `inline_message_id` to be present, so the bot can
//! later swap the placeholder for the audio via `editMessageMedia`.
//! Bot API forbids uploading a fresh file into an inline message: the new
//! media must reference a previously uploaded `file_id`, so a cold track is
//! first uploaded to the `STORAGE_CHAT_ID` channel — or, when no storage
//! channel is configured, to the user's own private chat — and the resulting
//! `file_id` is cached and used to edit the placeholder in place. No group
//! membership is required for `editMessageMedia` on an inline message (§9,
//! етап 7).
//!
//! `inline_query` fires on every keystroke, so results are per-user and the
//! answer of a stale query is silently dropped (generation counter).

use crate::bot::handlers::{
    caption_with_flac_fallback, deliver_track, enrich_tags, fetch_genres, merge_genres,
    prepare_with_flac_fallback, truncate,
};
use crate::bot::send;
use crate::state::AppState;
use common::domain::{
    CachedTrack, DownloadTarget, Lang, Provider, TrackKey, TrackMeta, TrackRequest,
};
use common::error::HandlerResult;
use common::i18n;
use providers::{ParsedInput, parse_input};
use std::collections::HashMap;
use teloxide::prelude::*;
use teloxide::types::{
    ChosenInlineResult, FileId, InlineKeyboardButton, InlineKeyboardMarkup, InlineQuery,
    InlineQueryResult, InlineQueryResultArticle, InlineQueryResultCachedAudio, InputFile,
    InputMedia, InputMediaAudio, InputMessageContent, InputMessageContentText,
};
use tracing::{info, warn};

pub async fn handle_inline(state: AppState, bot: Bot, query: InlineQuery) -> HandlerResult {
    let started = std::time::Instant::now();
    let user_id = query.from.id.0 as i64;
    let preferred = common::domain::Lang::from_telegram_hint(
        query.from.language_code.as_deref(),
        state.config.default_lang,
    );
    let (user_res, allowed_res) = tokio::join!(
        state.db.ensure_user(user_id, preferred),
        state.inline_limiter.allow(user_id),
    );
    let user = user_res?;
    let lang = user.lang;

    if user.banned && !state.config.is_admin(user_id) {
        bot.answer_inline_query(query.id.clone(), Vec::new())
            .await?;
        return Ok(());
    }
    if !allowed_res? {
        bot.answer_inline_query(query.id.clone(), Vec::new())
            .await?;
        return Ok(());
    }

    let text = query.query.trim();
    let short = text.chars().count() < 2;
    // Telegram's native inline pagination: the panel shows a "next" arrow
    // and re-asks the same query with an incremented offset.
    let offset: usize = query.offset.trim().parse().unwrap_or(0);

    let (generation, mut generation_rx) = state.bump_inline_generation(user_id).await;
    if *generation_rx.borrow() != generation {
        info!("stale inline query dropped");
        return Ok(());
    }

    // With fewer than 2 chars: empty answer — unless the user connected
    // ListenBrainz, in which case we propose the currently playing/recent track.
    let requests: Vec<TrackRequest> = if short {
        match listenbrainz_now_playing(&state, &user).await {
            Some(request) => vec![request],
            None => Vec::new(),
        }
    } else {
        tokio::select! {
            result = async {
                search_requests(&state, &user, text, offset).await
            } => result,
            _ = generation_rx.changed() => {
                info!("inline query superseded; dropping in-flight search");
                return Ok(());
            }
        }
    };

    // The user typed more while we were searching; Telegram already knows.
    if *generation_rx.borrow() != generation {
        info!("stale inline query dropped");
        return Ok(());
    }

    let keys: Vec<String> = requests
        .iter()
        .map(|request| request.key.to_string())
        .collect();
    let track_keys: Vec<TrackKey> = requests.iter().map(|r| r.key.clone()).collect();
    let (heard_res, cached_res) = tokio::join!(
        state.db.heard_before(user_id, &keys),
        state.db.tracks_for_keys(&track_keys, user.quality),
    );
    let heard = heard_res.unwrap_or_default();
    let mut cached_map: HashMap<TrackKey, CachedTrack> = cached_res?
        .into_iter()
        .map(|track| (track.key.clone(), track))
        .collect();

    let enrich_enabled = user.tags_enabled || user.genre_analysis;
    let mut caption_tasks = tokio::task::JoinSet::new();
    let mut cached_by_idx: Vec<Option<CachedTrack>> = Vec::with_capacity(requests.len());
    for (idx, request) in requests.iter().enumerate() {
        if let Some(cached) = cached_map.remove(&request.key) {
            if enrich_enabled {
                let st = state.clone();
                let c = cached.clone();
                caption_tasks.spawn(async move {
                    let cap = cached_inline_caption(&st, &c, true).await;
                    (idx, cap)
                });
            }
            cached_by_idx.push(Some(cached));
        } else {
            cached_by_idx.push(None);
        }
    }
    let mut captions: HashMap<usize, String> = HashMap::with_capacity(caption_tasks.len());
    while !caption_tasks.is_empty() {
        tokio::select! {
            res = caption_tasks.join_next() => {
                if let Some(Ok((idx, cap))) = res {
                    captions.insert(idx, cap);
                }
            }
            _ = generation_rx.changed() => {
                info!("inline query superseded during caption enrichment");
                return Ok(());
            }
        }
    }

    let page_full = !short && requests.len() >= 10;
    let keyboard = inline_keyboard(&state, lang);
    let mut results = Vec::with_capacity(requests.len());
    let mut selections: Vec<(String, TrackRequest)> = Vec::with_capacity(requests.len());
    for (idx, request) in requests.into_iter().enumerate() {
        let selection_id = state.new_selection_id();
        let title = request
            .meta
            .as_ref()
            .map(|meta| meta.display_title())
            .unwrap_or_else(|| "Audio".to_owned());

        // Cached tracks answer instantly with the stored file_id. teloxide's
        // CachedAudio does support a caption, so the compact signature goes out
        // here too — no article + editMessageMedia round trip needed.
        if let Some(cached) = cached_by_idx[idx].take() {
            // Caption from the cached metadata (richer than search-result
            // `request.meta`) + Last.fm/iTunes genre enrichment, same as
            // normal-chat cached delivery.
            let caption = captions
                .remove(&idx)
                .unwrap_or_else(|| compact_caption(&state.bot_username, Some(&cached.meta)));
            let audio = InlineQueryResultCachedAudio::new(
                selection_id.clone(),
                FileId(cached.file_id.clone()),
            )
            .caption(caption);
            selections.push((selection_id, request));
            results.push(InlineQueryResult::CachedAudio(audio));
            continue;
        }

        let description = request
            .meta
            .as_ref()
            .map(|meta| {
                let mut parts = Vec::new();
                if let Some(performer) = meta.performer.as_deref() {
                    parts.push(performer.to_owned());
                }
                if let Some(album) = meta.album.as_deref() {
                    parts.push(album.to_owned());
                }
                if let Some(duration) = meta.duration_secs {
                    parts.push(format_duration(duration));
                }
                if heard.contains(request.key.as_str()) {
                    parts.push("↩".to_owned());
                }
                parts.join(" • ")
            })
            .filter(|value| !value.is_empty());

        let placeholder = if request.key.as_str().starts_with("lb:")
            || request.key.as_str().starts_with("lastfm:")
        {
            i18n::now_playing_inline(lang, &title)
        } else {
            i18n::downloading_track(lang, &title)
        };
        let content = InputMessageContent::Text(InputMessageContentText::new(placeholder));
        let mut article = InlineQueryResultArticle::new(selection_id.clone(), title, content);
        if let Some(description) = description {
            article = article.description(description);
        }
        if let Some(thumbnail) = request
            .meta
            .as_ref()
            .and_then(|meta| meta.thumbnail_url.as_deref())
            .and_then(|url| reqwest::Url::parse(url).ok())
        {
            article = article.thumbnail_url(thumbnail);
        }
        if let Some(source) = request
            .source_url
            .as_deref()
            .and_then(|url| reqwest::Url::parse(url).ok())
        {
            article = article.url(source);
        }
        article = article.reply_markup(keyboard.clone());
        selections.push((selection_id, request));
        results.push(InlineQueryResult::Article(article));
    }
    // One batch write instead of one INSERT per result on every keystroke.
    let selection_refs: Vec<(String, &TrackRequest)> = selections
        .iter()
        .map(|(id, request)| (id.clone(), request))
        .collect();
    state
        .put_selections(crate::state::selection::TRACK, user_id, &selection_refs)
        .await?;

    metrics::histogram!("music_bot_inline_seconds").record(started.elapsed().as_secs_f64());
    // Results are personalized by the user's /settings search source, so
    // server-side caching must be off: a 30 s shared cache meant the old
    // source kept being served after the user switched it.
    let mut answer = bot
        .answer_inline_query(query.id.clone(), results)
        .cache_time(0)
        .is_personal(true);
    if page_full {
        answer = answer.next_offset((offset + 10).to_string());
    }
    answer.await?;
    Ok(())
}

/// Telegram shows the audio title itself; keep the caption to a few short
/// lines so inline results stay compact even with many genre tags.
fn compact_caption(bot_username: &str, meta: Option<&TrackMeta>) -> String {
    match meta {
        Some(meta) => i18n::inline_caption(
            // The artist already rides the audio's performer line; the
            // parenthesized caption line carries the album when known.
            meta.album.as_deref().or(meta.performer.as_deref()),
            &meta.hashtags(8),
            bot_username,
        ),
        None => i18n::inline_caption(None, &[], bot_username),
    }
}

/// Compact inline caption for a cached track: render `cached.meta` and, when
/// the user opted into tags / the genre analyzer, merge in Last.fm/iTunes
/// genres — the same `enrich_tags` step normal-chat cached delivery runs.
async fn cached_inline_caption(state: &AppState, cached: &CachedTrack, enabled: bool) -> String {
    let mut meta = cached.meta.clone();
    enrich_tags(state, &mut meta, enabled).await;
    compact_caption(&state.bot_username, Some(&meta))
}

fn inline_keyboard(state: &AppState, lang: Lang) -> InlineKeyboardMarkup {
    let url = if state.bot_username.is_empty() {
        reqwest::Url::parse("https://t.me").expect("static Telegram URL is valid")
    } else {
        reqwest::Url::parse(&format!("https://t.me/{}", state.bot_username))
            .unwrap_or_else(|_| reqwest::Url::parse("https://t.me").expect("valid URL"))
    };
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::url(
        i18n::open_bot(lang),
        url,
    )]])
}

pub async fn handle_chosen(state: AppState, bot: Bot, result: ChosenInlineResult) -> HandlerResult {
    let user_id = result.from.id.0 as i64;
    let preferred = common::domain::Lang::from_telegram_hint(
        result.from.language_code.as_deref(),
        state.config.default_lang,
    );
    let (user_res, sel_res) = tokio::join!(
        state.db.ensure_user(user_id, preferred),
        state.get_selection::<common::domain::TrackRequest>(
            &result.result_id,
            crate::state::selection::TRACK,
        ),
    );
    let user = user_res?;
    let lang = user.lang;

    if user.banned && !state.config.is_admin(user_id) {
        if let Some(inline_message_id) = result.inline_message_id.clone() {
            let _ = bot
                .edit_message_text_inline(inline_message_id, i18n::banned(lang))
                .await;
        }
        return Ok(());
    }

    let Some(request) = sel_res? else {
        // Cached results never need a message edit (Telegram streams the file
        // itself), and expired selections simply cannot be resolved anymore.
        if let Some(inline_message_id) = result.inline_message_id.clone() {
            let _ = bot
                .edit_message_text_inline(inline_message_id, i18n::selection_expired(lang))
                .await;
        }
        return Ok(());
    };

    // Cached path: the file_id already exists, so the audio is either already
    // posted by Telegram (CachedAudio, no inline_message_id) or the placeholder
    // message can be replaced with the audio right away.
    if let Some(cached) = state.manager.get_cached(&request.key, user.quality).await? {
        state.manager.touch_cached(&request.key, user.quality).await;
        metrics::counter!("music_bot_cache_hits_total").increment(1);
        let enrich = user.tags_enabled || user.genre_analysis;
        let Some(inline_message_id) = result.inline_message_id.clone() else {
            let _ = cached_inline_caption(&state, &cached, enrich).await;
            return Ok(());
        };
        let key_str = request.key.as_str();
        let (caption, fav_markup) = tokio::join!(
            cached_inline_caption(&state, &cached, enrich),
            crate::bot::handlers::fav_markup_for(&state.db, user_id, key_str),
        );
        let mut edit =
            bot.edit_message_media_inline(inline_message_id, cached_media(&cached, Some(caption)));
        if let Some(markup) = fav_markup {
            edit = edit.reply_markup(markup);
        }
        match edit.await {
            Ok(_) => {
                // Record genres already stored with the cache entry (the
                // caption enrichment above doesn't mutate `cached.meta`).
                if user.genre_analysis && !cached.meta.genres.is_empty() {
                    let track_key = request.key.to_string();
                    let _ = state
                        .db
                        .record_genres(user_id, &track_key, &cached.meta.genres)
                        .await;
                }
                return Ok(());
            }
            Err(error) if send::is_invalid_file_id(&error) => {
                warn!(%error, "inline cached file id rejected; purging");
                state.manager.purge(&request.key).await?;
            }
            Err(error) => {
                warn!(%error, "could not edit inline message with cached audio");
                return Ok(());
            }
        }
    }

    metrics::counter!("music_bot_downloads_total").increment(1);
    let enrich = user.tags_enabled || user.genre_analysis;
    let genre_task = if enrich
        && request
            .meta
            .as_ref()
            .is_some_and(|meta| meta.genres.len() < 8)
    {
        let st = state.clone();
        let seed = request.meta.clone().unwrap_or_default();
        Some(tokio::spawn(async move { fetch_genres(&st, &seed).await }))
    } else {
        None
    };
    let (prepared, flac_fell_back) =
        match prepare_with_flac_fallback(&state, &request, user.quality, user_id, user.hq_cover)
            .await
        {
            Ok(value) => value,
            Err(error) => {
                if let Some(task) = genre_task {
                    task.abort();
                }
                metrics::counter!("music_bot_download_errors_total").increment(1);
                if let Some(inline_message_id) = result.inline_message_id.clone() {
                    let _ = bot
                        .edit_message_text_inline(inline_message_id, i18n::error(lang, &error))
                        .await;
                }
                return Ok(());
            }
        };

    let mut prepared = prepared;
    match genre_task {
        Some(task) => match task.await {
            Ok(tags) => merge_genres(&mut prepared.meta, tags),
            Err(error) => warn!(%error, "parallel inline genre lookup failed"),
        },
        None => enrich_tags(&state, &mut prepared.meta, enrich).await,
    }
    let size_bytes = tokio::fs::metadata(&prepared.audio_path)
        .await
        .ok()
        .map(|meta| meta.len() as i64);

    // An inline message may only carry a previously uploaded `file_id` — fresh
    // uploads are forbidden ("a new file can't be uploaded; use a previously
    // uploaded file via its file_id or specify a URL"). Mint a `file_id` in the
    // first chat we know we can reach: the storage channel if configured,
    // otherwise the user's own private chat with the bot (they started the bot
    // to use inline mode, so the send always lands there). The placeholder in
    // the group is then edited to the audio — no group membership needed — and
    // the `file_id` is cached so the next pick answers instantly via
    // `CachedAudio`. The PM copy is the only durable holder of that `file_id`;
    // keep it (deleting the storage message may invalidate the cached id).
    let upload_targets = [
        state.config.storage_chat_id.map(ChatId),
        Some(ChatId(user_id)),
    ]
    .into_iter()
    .flatten();
    let caption = caption_with_flac_fallback(
        Some(compact_caption(&state.bot_username, Some(&prepared.meta))),
        flac_fell_back,
    );
    let mut minted: Option<(String, String, i64, i64)> = None;
    for chat in upload_targets {
        match send::send_prepared(&bot, chat, &prepared, caption.clone(), None).await {
            Ok(message) => match send::extract_file_id(&message) {
                Some((file_id, file_unique_id)) => {
                    minted = Some((
                        file_id,
                        file_unique_id,
                        message.chat.id.0,
                        i64::from(message.id.0),
                    ));
                    break;
                }
                None => warn!(
                    chat = chat.0,
                    "inline file_id upload yielded no audio file_id"
                ),
            },
            Err(error) => warn!(%error, chat = chat.0, "inline file_id upload failed"),
        }
    }

    // The storage/PM message must NOT be deleted (the cached `file_id` may die
    // with it — spec §9, етап 7).
    let Some((file_id, file_unique_id, chat_id, message_id)) = minted else {
        warn!("could not mint file_id for inline result; falling back to private delivery");
        fallback_private(&state, &bot, &result, request, user_id, &user).await;
        return Ok(());
    };

    let track_key = request.key.to_string();
    let inline_msg = result.inline_message_id.clone();
    let (record_res, genres_res, fav_markup) = tokio::join!(
        state.manager.record(
            &request,
            &prepared.meta,
            file_id.clone(),
            file_unique_id.clone(),
            // Cache what was actually sent (320 m4a after a FLAC size fallback).
            if flac_fell_back { 320 } else { user.quality },
            size_bytes,
            Some(chat_id),
            Some(message_id),
        ),
        async {
            if user.genre_analysis {
                Some(
                    state
                        .db
                        .record_genres(user_id, &track_key, &prepared.meta.genres)
                        .await,
                )
            } else {
                None
            }
        },
        async {
            if inline_msg.is_some() {
                crate::bot::handlers::fav_markup_for(&state.db, user_id, &track_key).await
            } else {
                None
            }
        },
    );
    if let Err(error) = record_res {
        warn!(%error, "could not record inline file_id in cache");
    }
    if let Some(Err(error)) = genres_res {
        warn!(%error, "could not record genres for inline upload");
    }
    metrics::counter!("music_bot_uploads_total").increment(1);
    if let Some(inline_message_id) = inline_msg {
        let media = file_id_media(&prepared, &file_id, caption.clone());
        let mut edit = bot.edit_message_media_inline(inline_message_id.clone(), media);
        if let Some(markup) = fav_markup {
            edit = edit.reply_markup(markup);
        }
        match edit.await {
            Ok(_) => return Ok(()),
            Err(error) => {
                warn!(
                    %error,
                    inline_message_id_len = inline_message_id.len(),
                    "could not edit inline message with minted file_id; delivering to PM instead"
                );
                // Best-effort pointer in the inline message; the track itself
                // is delivered to the user's private chat.
                let _ = bot
                    .edit_message_text_inline(inline_message_id, i18n::sent_to_private(lang))
                    .await;
            }
        }
    }
    // The inline message could not carry the audio for this particular result:
    // deliver it to the user's private chat. The file_id was just recorded
    // above, so the delivery is an instant cache hit.
    let chat = ChatId(user_id);
    let _ = deliver_track(&state, &bot, chat, request, user_id, &user).await;
    Ok(())
}

fn cached_media(cached: &CachedTrack, caption: Option<String>) -> InputMedia {
    let mut media = InputMediaAudio::new(InputFile::file_id(FileId(cached.file_id.clone())));
    media.title = Some(truncate(&cached.meta.title, 128));
    media.caption = caption;
    media.performer = cached
        .meta
        .performer
        .as_deref()
        .map(|value| truncate(value, 128));
    media.duration = cached
        .meta
        .duration_secs
        .map(|value| value.min(u16::MAX as u32) as u16);
    InputMedia::Audio(media)
}

fn file_id_media(
    prepared: &downloader::PreparedAudio,
    file_id: &str,
    caption: Option<String>,
) -> InputMedia {
    let mut media = InputMediaAudio::new(InputFile::file_id(FileId(file_id.to_owned())));
    media.title = Some(truncate(&prepared.meta.title, 128));
    media.caption = caption;
    media.performer = prepared
        .meta
        .performer
        .as_deref()
        .map(|value| truncate(value, 128));
    media.duration = prepared
        .meta
        .duration_secs
        .map(|value| value.min(u16::MAX as u32) as u16);
    InputMedia::Audio(media)
}

async fn fallback_private(
    state: &AppState,
    bot: &Bot,
    result: &ChosenInlineResult,
    request: TrackRequest,
    user_id: i64,
    user: &common::domain::UserRecord,
) {
    // Fix the inline placeholder so the chat doesn't keep a stale
    // "Downloading…" message; the audio arrives in private chat instead.
    if let Some(inline_message_id) = result.inline_message_id.clone()
        && let Err(error) = bot
            .edit_message_text_inline(inline_message_id, i18n::sent_to_private(user.lang))
            .await
    {
        warn!(%error, "could not edit inline placeholder to point at private chat");
    }
    let chat = ChatId(user_id);
    info!("falling back to private delivery for inline result");
    let _ = deliver_track(state, bot, chat, request, user_id, user).await;
}

/// The search side of an inline query: parse, describe or search the user's
/// chosen source. Split out so the caller can race it against the next
/// keystroke (generation watch).
async fn search_requests(
    state: &AppState,
    user: &common::domain::UserRecord,
    text: &str,
    offset: usize,
) -> Vec<TrackRequest> {
    match parse_input(text) {
        ParsedInput::Track(request) => match state.manager.describe(request).await {
            Ok(request) => vec![request],
            Err(error) => {
                warn!(%error, "inline metadata resolution failed");
                Vec::new()
            }
        },
        ParsedInput::Search(query) => {
            match state
                .manager
                .search(&query, offset + 10, user.search_source)
                .await
            {
                Ok(results) => results
                    .into_iter()
                    .skip(offset)
                    .map(|result| result.into_request())
                    .collect(),
                Err(error) => {
                    warn!(%error, "inline search failed");
                    Vec::new()
                }
            }
        }
        ParsedInput::Album(_) => Vec::new(),
        ParsedInput::Unsupported(reason) => {
            info!(%reason, "unsupported inline input");
            Vec::new()
        }
    }
}

/// Track the user is (most likely) playing on ListenBrainz. `None` when
/// ListenBrainz is not connected, nothing is playing, or the fetch failed.
async fn listenbrainz_now_playing(
    state: &AppState,
    user: &common::domain::UserRecord,
) -> Option<TrackRequest> {
    let nick = user.lastfm_user.as_deref()?;
    match state.listenbrainz.now_playing(nick).await {
        Ok(Some(now)) => {
            let artist = now.meta.performer.clone().unwrap_or_default();
            let query = if artist.is_empty() {
                now.meta.title.clone()
            } else {
                format!("{artist} {}", now.meta.title)
            };
            Some(TrackRequest {
                key: TrackKey::new(format!("lb:{}", slugify(&artist, &now.meta.title))),
                provider: Provider::YouTube,
                source_url: now.url,
                meta: Some(now.meta),
                target: DownloadTarget::Search(query),
            })
        }
        Ok(None) => None,
        Err(error) => {
            warn!(%error, nick, "listenbrainz now playing fetch failed");
            None
        }
    }
}

/// Deterministic, filename-safe-ish slug used for the Last.fm cache key so
/// the same track maps to one cached entry across users and restarts.
fn slugify(artist: &str, title: &str) -> String {
    let mut out = String::with_capacity(artist.len() + title.len() + 1);
    let mut last_dash = true; // no leading dash
    for c in format!("{artist} {title}").chars() {
        if c.is_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn format_duration(seconds: u32) -> String {
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    format!("{minutes}:{seconds:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::domain::{Lang, Provider};
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::Duration;

    fn meta_with_genres(genres: &[&str]) -> TrackMeta {
        TrackMeta {
            title: "Song".to_owned(),
            performer: Some("Artist".to_owned()),
            album: Some("Album".to_owned()),
            genres: genres.iter().map(|g| (*g).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn hashtag_count(caption: &str) -> usize {
        caption
            .split_whitespace()
            .filter(|word| word.starts_with('#'))
            .count()
    }

    #[test]
    fn compact_caption_emits_eight_hashtags_not_one() {
        let genres: Vec<&str> = vec![
            "Rock", "Pop", "Jazz", "Blues", "Soul", "Funk", "Metal", "Punk", "Disco", "Reggae",
        ];
        let caption = compact_caption("testbot", Some(&meta_with_genres(&genres)));
        assert_eq!(
            hashtag_count(&caption),
            8,
            "inline caption must render up to 8 genre hashtags, got: {caption}"
        );
    }

    #[test]
    fn compact_caption_without_meta_has_no_hashtags() {
        let caption = compact_caption("testbot", None);
        assert_eq!(hashtag_count(&caption), 0);
    }

    #[tokio::test]
    async fn cached_inline_caption_uses_cached_meta_and_enriched_genres() {
        let state = test_state();
        let cached = CachedTrack {
            key: TrackKey::new("youtube:artist-song"),
            file_id: "file-id".to_owned(),
            file_unique_id: "file-unique-id".to_owned(),
            source_url: None,
            provider: Provider::YouTube,
            // Cached metadata with a single genre, as search results give.
            meta: meta_with_genres(&["Rock"]),
            chat_id: None,
            message_id: None,
        };
        // Pre-seed the genre cache with Last.fm-style community tags so no
        // network is touched; `enrich_tags` merges these into cached.meta.
        let cache_key = cached
            .meta
            .without_artist_prefix()
            .search_query()
            .to_lowercase();
        let enriched: Vec<String> = [
            "Thrash Metal",
            "Groove Metal",
            "Heavy Metal",
            "Speed Metal",
            "Death Metal",
            "Black Metal",
            "Power Metal",
            "Progressive Metal",
        ]
        .iter()
        .map(|g| (*g).to_owned())
        .collect();
        state.genre_cache.insert(cache_key, enriched).await;

        // NOTE: a separate request.meta with different genres must be ignored;
        // the caption is built from `cached.meta`, not the search request.
        let caption = cached_inline_caption(&state, &cached, true).await;

        assert_eq!(
            hashtag_count(&caption),
            8,
            "cached inline caption must render 8 genre hashtags, got: {caption}"
        );
        assert!(caption.contains("#Rock"), "cached.meta genre kept");
        assert!(caption.contains("#ThrashMetal"), "enriched genre merged in");
    }

    #[tokio::test]
    async fn cached_inline_caption_disabled_skips_enrichment() {
        let state = test_state();
        let cached = CachedTrack {
            key: TrackKey::new("youtube:artist-song"),
            file_id: "file-id".to_owned(),
            file_unique_id: "file-unique-id".to_owned(),
            source_url: None,
            provider: Provider::YouTube,
            meta: meta_with_genres(&["Rock"]),
            chat_id: None,
            message_id: None,
        };
        // `enabled = false` => `enrich_tags` no-op; only cached.meta genres show.
        let caption = cached_inline_caption(&state, &cached, false).await;
        assert_eq!(hashtag_count(&caption), 1);
        assert!(caption.contains("#Rock"));
    }

    fn test_state() -> AppState {
        let config = Arc::new(test_config());
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/unused")
            .expect("lazy pool parses URL without connecting");
        let db = storage::Db::from_pool(pool);
        let ytdlp = providers::ytdlp::YtDlp::new(&config);
        let external = providers::external::ExternalResolver::new(Duration::from_secs(1))
            .expect("external resolver builds");
        let manager = Arc::new(downloader::DownloadManager::new(
            config.clone(),
            db.clone(),
            ytdlp,
            external,
        ));
        AppState::new(config, db, manager, "testbot".to_owned(), None)
    }

    fn test_config() -> common::config::Config {
        common::config::Config {
            token: "test".to_owned(),
            telegram_api_url: None,
            database_url: "postgres://localhost/unused".to_owned(),
            tmp_dir: std::env::temp_dir(),
            enabled_providers: HashSet::new(),
            search_providers: HashSet::new(),
            max_duration_secs: 0,
            max_file_mb: 0,
            max_collection_tracks: 0,
            max_active_downloads_per_user: 1,
            rate_limit_per_min: 0,
            rate_limit_inline_per_min: 0,
            acoustid_api_key: None,
            max_concurrent_downloads: 1,
            admins: HashSet::new(),
            default_lang: Lang::En,
            storage_chat_id: None,
            ytdlp_path: "ytdlprs".to_owned(),
            ffmpeg_path: "ffmpeg".to_owned(),
            log_level: "info".to_owned(),
            log_json: false,
            metrics_addr: None,
            download_timeout: Duration::from_secs(1),
            metadata_timeout: Duration::from_secs(1),
            bot_api_wait: Duration::from_secs(1),
            lrclib_base_url: String::new(),
            lyrics_ovh_base_url: String::new(),
            webhook_url: None,
            webhook_addr: "0.0.0.0:0".parse().expect("valid socket addr"),
            webhook_secret: None,
            webhook_max_connections: 1,
            ytdlp_metadata_concurrency: 2,
            ytdlp_concurrent_fragments: 2,
            ffmpeg_threads: 1,
            collage_concurrency: 1,
            worker_drain_cap: 4,
            low_memory: true,
            ytdlp_cookies_path: None,
            ytdlp_player_client: None,
            ytdlp_po_token: None,
            ytdlp_visitor_data: None,
        }
    }
}
