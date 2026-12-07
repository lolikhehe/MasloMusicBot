//! Listening statistics (`/profile`, `/lbstats`) and PNG collages (`/collage`).
//! Uses ListenBrainz (`api.listenbrainz.org/1/`) when `/lb <nick>` is connected,
//! falling back to the user's local Postgres `listens` / `tracks` history when
//! no ListenBrainz account is linked or ListenBrainz has no data for the period.

use crate::bot::handlers::escape_html;
use crate::bot::send;
use crate::state::AppState;
use common::domain::{Lang, UserRecord};
use common::error::HandlerResult;
use common::i18n;
use providers::external::ArtworkKind;
use providers::http;
use providers::listenbrainz::{ProfileSummary, ScrobbleItem, StatsKind, StatsPeriod};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use storage::LocalTopKind;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, InputFile, ParseMode};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Hard ceiling for one collage cover. Last.fm/Deezer artwork is far smaller;
/// the cap only stops a misbehaving host from buffering an unbounded body.
const MAX_COVER_BYTES: u64 = 4 * 1024 * 1024;
/// Simultaneous artwork resolutions/downloads per collage.
const COVER_PARALLELISM: usize = 4;

struct Context {
    nick: Option<String>,
    user_id: i64,
    lang: Lang,
}

async fn context(
    bot: &Bot,
    chat: ChatId,
    user_id: i64,
    user: &UserRecord,
) -> Result<Option<Context>, BoxError> {
    let lang = user.lang;
    if !user.lastfm_stats {
        send::send_html(bot, chat, i18n::lastfm_stats_disabled(lang)).await?;
        return Ok(None);
    }
    let nick = user
        .lastfm_user
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Ok(Some(Context {
        nick,
        user_id,
        lang,
    }))
}

fn since_for(period: StatsPeriod) -> i64 {
    period.window_secs().map_or(0, |window| unix_now() - window)
}

fn map_local_items(rows: Vec<storage::LocalTopItem>) -> Vec<ScrobbleItem> {
    rows.into_iter()
        .map(|row| ScrobbleItem {
            name: row.name,
            secondary: row.secondary,
            playcount: row.playcount,
            image_url: row.image_url,
        })
        .collect()
}

fn local_kind(kind: StatsKind) -> LocalTopKind {
    match kind {
        StatsKind::Tracks => LocalTopKind::Tracks,
        StatsKind::Albums => LocalTopKind::Albums,
        StatsKind::Artists => LocalTopKind::Artists,
    }
}

async fn local_profile_and_top(
    state: &AppState,
    user_id: i64,
    period: StatsPeriod,
    fallback_name: &str,
) -> Result<(ProfileSummary, Vec<ScrobbleItem>), BoxError> {
    let since = since_for(period);
    let (local_summary, local_top) = tokio::try_join!(
        state.db.local_profile_summary(user_id),
        state
            .db
            .local_top_items(user_id, since, LocalTopKind::Tracks, 5),
    )?;
    let summary = ProfileSummary {
        name: fallback_name.to_owned(),
        playcount: local_summary.playcount,
        tracks: local_summary.tracks,
        albums: local_summary.albums,
        artists: local_summary.artists,
        country: None,
    };
    Ok((summary, map_local_items(local_top)))
}

/// First level of the `/profile` menu: short labels that fit a phone screen.
/// A 12-button grid with names like "Треки 10×10" gets truncated by Telegram.
fn collage_kind_keyboard(lang: Lang, period: StatsPeriod) -> InlineKeyboardMarkup {
    let (tracks, albums, artists) = if lang == Lang::Uk {
        ("🎵 Треки", "💿 Альбоми", "👤 Виконавці")
    } else {
        ("🎵 Tracks", "💿 Albums", "👤 Artists")
    };
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(tracks, format!("lf:m:tracks:{}", period.as_str())),
        InlineKeyboardButton::callback(albums, format!("lf:m:albums:{}", period.as_str())),
        InlineKeyboardButton::callback(artists, format!("lf:m:artists:{}", period.as_str())),
    ]])
}

/// Second level: grid sizes for the chosen kind, plus a back button.
fn collage_grid_keyboard(lang: Lang, kind: StatsKind, period: StatsPeriod) -> InlineKeyboardMarkup {
    let back = if lang == Lang::Uk {
        "« Назад"
    } else {
        "« Back"
    };
    InlineKeyboardMarkup::new(vec![
        [3u8, 5, 8, 10]
            .into_iter()
            .map(|grid| {
                InlineKeyboardButton::callback(
                    format!("{grid}×{grid}"),
                    format!("lf:c:{}:{grid}:{}", kind.as_str(), period.as_str()),
                )
            })
            .collect(),
        vec![InlineKeyboardButton::callback(
            back,
            format!("lf:b:{}", period.as_str()),
        )],
    ])
}

/// Edit the existing `/profile` message in place when navigating the menu.
/// `kind = None` rebuilds the first level (the back button).
pub async fn handle_collage_menu_callback(
    state: &AppState,
    bot: &Bot,
    query: &CallbackQuery,
    user: &UserRecord,
    kind: Option<StatsKind>,
    period: StatsPeriod,
) -> HandlerResult {
    let Some(message) = query.regular_message() else {
        return Ok(());
    };
    // Group opt-in gate, same as the /profile, /collage and genre command paths.
    if !message.chat.is_private() && !state.chat_allowed(message.chat.id.0).await? {
        send::send_html(bot, message.chat.id, i18n::private_only(user.lang)).await?;
        return Ok(());
    }
    let markup = match kind {
        Some(kind) => collage_grid_keyboard(user.lang, kind, period),
        None => collage_kind_keyboard(user.lang, period),
    };
    bot.edit_message_reply_markup(message.chat.id, message.id)
        .reply_markup(markup)
        .await?;
    Ok(())
}

pub async fn handle_profile(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    arg: Option<&str>,
    user: &UserRecord,
) -> HandlerResult {
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let user_id = from.id.0 as i64;
    let lang = user.lang;
    let Some(context) = context(bot, msg.chat.id, user_id, user).await? else {
        return Ok(());
    };
    let token = arg
        .and_then(|value| value.split_whitespace().next())
        .unwrap_or("");
    let period = StatsPeriod::parse(token).unwrap_or(StatsPeriod::ThreeMonths);

    let fallback_name = Some(from.full_name())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if lang == Lang::Uk {
                "Твоя бібліотека".to_owned()
            } else {
                "Your library".to_owned()
            }
        });

    let lb_result = if let Some(nick) = context.nick.as_deref() {
        let (summary_res, top_res) = tokio::join!(
            state.listenbrainz.profile(nick),
            state
                .listenbrainz
                .top_items(nick, period, StatsKind::Tracks, 5),
        );
        match summary_res {
            Ok(summary) => {
                let top = top_res.unwrap_or_default();
                (summary.playcount > 0 || !top.is_empty()).then_some((summary, top))
            }
            Err(error) => {
                warn!(%error, nick, "listenbrainz profile lookup failed; trying local fallback");
                None
            }
        }
    } else {
        None
    };

    let (summary, top) = match lb_result {
        Some(pair) => pair,
        None => {
            let (local_summary, local_top) =
                local_profile_and_top(state, user_id, period, &fallback_name).await?;
            if local_summary.playcount == 0 {
                send::send_html(bot, msg.chat.id, i18n::lastfm_not_connected(lang)).await?;
                return Ok(());
            }
            (local_summary, local_top)
        }
    };
    let top_lines: Vec<String> = top
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let title = escape_html(&item.name);
            match item.secondary.as_deref().map(escape_html) {
                Some(artist) if !artist.is_empty() => format!(
                    "{}. {title} — {artist} · <b>{}</b>",
                    index + 1,
                    item.playcount
                ),
                _ => format!("{}. {title} · <b>{}</b>", index + 1, item.playcount),
            }
        })
        .collect();
    let text = i18n::profile_summary(
        lang,
        &summary.name,
        summary.playcount,
        summary.tracks,
        summary.albums,
        summary.artists,
        summary.country.as_deref(),
        period.label(lang),
        &top_lines,
    );
    bot.send_message(msg.chat.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(collage_kind_keyboard(lang, period))
        .await?;
    Ok(())
}

fn parse_grid(value: &str) -> Option<u8> {
    let (left, right) = value.split_once(['x', 'X', '×'])?;
    let left = left.parse::<u8>().ok()?;
    let right = right.parse::<u8>().ok()?;
    if left == right && (3..=10).contains(&left) {
        Some(left)
    } else {
        None
    }
}

pub async fn handle_collage(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    arg: Option<&str>,
    user: &UserRecord,
) -> HandlerResult {
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let user_id = from.id.0 as i64;
    let lang = user.lang;
    let Some(context) = context(bot, msg.chat.id, user_id, user).await? else {
        return Ok(());
    };
    let tokens: Vec<&str> = arg.unwrap_or("").split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 3 {
        send::send_html(bot, msg.chat.id, i18n::collage_usage(lang)).await?;
        return Ok(());
    }
    let Some(kind) = tokens.first().and_then(|value| StatsKind::parse(value)) else {
        send::send_html(bot, msg.chat.id, i18n::collage_usage(lang)).await?;
        return Ok(());
    };
    let grid = match tokens.get(1) {
        Some(value) => match parse_grid(value) {
            Some(grid) => grid,
            None => {
                send::send_html(bot, msg.chat.id, i18n::collage_usage(lang)).await?;
                return Ok(());
            }
        },
        None => 5,
    };
    let period = match tokens.get(2) {
        Some(value) => match StatsPeriod::parse(value) {
            Some(period) => period,
            None => {
                send::send_html(bot, msg.chat.id, i18n::collage_usage(lang)).await?;
                return Ok(());
            }
        },
        None => StatsPeriod::ThreeMonths,
    };
    send_collage(state, bot, msg.chat.id, &context, kind, grid, period).await
}

/// Shared by the command and the `/profile` keyboard callback.
async fn send_collage(
    state: &AppState,
    bot: &Bot,
    chat: ChatId,
    context: &Context,
    kind: StatsKind,
    grid: u8,
    period: StatsPeriod,
) -> HandlerResult {
    let limit = usize::from(grid) * usize::from(grid);
    let mut items: Vec<ScrobbleItem> = if let Some(nick) = context.nick.as_deref() {
        state
            .listenbrainz
            .top_items(nick, period, kind, limit)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if items.is_empty() {
        let local = state
            .db
            .local_top_items(
                context.user_id,
                since_for(period),
                local_kind(kind),
                limit as i64,
            )
            .await?;
        items = map_local_items(local);
    }
    if items.is_empty() {
        bot.send_message(chat, i18n::collage_failed(context.lang))
            .await?;
        return Ok(());
    }
    let _collage_permit = state.collage_sem.acquire().await;
    // Last.fm artwork is used when real; its grey-star placeholder is filtered
    // out in the client, in which case the public Deezer catalog is asked for
    // the actual cover. Unique queries and unique URLs are each resolved once,
    // so a 10x10 "top albums" chart with repeated records does far less work
    // than before, and every duplicate cell shares one `Arc<[u8]>`.
    let artwork_kind = match kind {
        StatsKind::Tracks => ArtworkKind::Track,
        StatsKind::Albums => ArtworkKind::Album,
        StatsKind::Artists => ArtworkKind::Artist,
    };
    let query_for = |item: &ScrobbleItem| match kind {
        StatsKind::Artists => item.name.clone(),
        StatsKind::Tracks | StatsKind::Albums => format!(
            "{} {}",
            item.secondary.as_deref().unwrap_or_default(),
            item.name
        ),
    };

    let mut pending: HashMap<String, (String, Vec<usize>)> = HashMap::new();
    let mut url_targets: HashMap<String, Vec<usize>> = HashMap::new();
    let mut started_urls: HashSet<String> = HashSet::new();
    let mut downloads = JoinSet::new();
    let download_semaphore = Arc::new(Semaphore::new(COVER_PARALLELISM));

    let spawn_download = |downloads: &mut JoinSet<Option<(String, Vec<u8>)>>, url: String| {
        let semaphore = download_semaphore.clone();
        downloads.spawn(async move {
            let _permit = semaphore.acquire().await.ok()?;
            let bytes = http::fetch_public_bytes(&url, MAX_COVER_BYTES).await?;
            // Empty/1x1 responses are not useful covers; let the cell fall
            // back to the plain dark placeholder.
            if bytes.len() <= 512 {
                return None;
            }
            let bytes = if bytes.len() > 64 * 1024 {
                tokio::task::spawn_blocking(move || {
                    collage::downscale_cover(&bytes, 210).unwrap_or(bytes)
                })
                .await
                .ok()?
            } else {
                bytes
            };
            Some((url, bytes))
        });
    };

    for (index, item) in items.iter().enumerate() {
        if let Some(url) = &item.image_url {
            url_targets.entry(url.clone()).or_default().push(index);
            if started_urls.insert(url.clone()) {
                spawn_download(&mut downloads, url.clone());
            }
            continue;
        }
        let query = query_for(item);
        let cache_key = format!("{}:{}", artwork_kind.as_str(), query.trim().to_lowercase());
        pending
            .entry(cache_key)
            .or_insert_with(|| (query, Vec::new()))
            .1
            .push(index);
    }

    let mut resolves = JoinSet::new();
    let resolve_semaphore = Arc::new(Semaphore::new(COVER_PARALLELISM));
    for (cache_key, (query, indexes)) in pending {
        if let Some(cached) = state.artwork_cache.get(&cache_key).await {
            if let Some(url) = cached {
                url_targets.entry(url.clone()).or_default().extend(indexes);
                if started_urls.insert(url.clone()) {
                    spawn_download(&mut downloads, url);
                }
            }
            continue;
        }
        let state = state.clone();
        let semaphore = resolve_semaphore.clone();
        resolves.spawn(async move {
            let _permit = semaphore.acquire().await.ok()?;
            let resolved = state.manager.artwork_url(artwork_kind, &query).await;
            state
                .artwork_cache
                .insert(cache_key, resolved.clone())
                .await;
            Some((indexes, resolved))
        });
    }
    while let Some(result) = resolves.join_next().await {
        if let Ok(Some((indexes, Some(url)))) = result {
            url_targets.entry(url.clone()).or_default().extend(indexes);
            if started_urls.insert(url.clone()) {
                spawn_download(&mut downloads, url);
            }
        }
    }

    let mut covers: Vec<Option<Arc<[u8]>>> = vec![None; items.len()];
    while let Some(result) = downloads.join_next().await {
        if let Ok(Some((url, bytes))) = result {
            let shared: Arc<[u8]> = bytes.into();
            if let Some(indexes) = url_targets.get(&url) {
                for &index in indexes {
                    covers[index] = Some(shared.clone());
                }
            }
        }
    }

    let cells: Vec<collage::CollageItem> = items
        .into_iter()
        .enumerate()
        .map(|(index, item)| collage::CollageItem {
            name: item.name,
            secondary: item.secondary,
            playcount: item.playcount,
            cover: covers[index].take(),
        })
        .collect();
    let label = match (kind, context.lang) {
        (
            StatsKind::Tracks,
            Lang::En
            | Lang::Pl
            | Lang::De
            | Lang::Cn
            | Lang::Jp
            | Lang::Fr
            | Lang::Nl
            | Lang::Cz
            | Lang::Be,
        ) => "Top tracks",
        (StatsKind::Tracks, Lang::Uk) => "Топ треків",
        (
            StatsKind::Albums,
            Lang::En
            | Lang::Pl
            | Lang::De
            | Lang::Cn
            | Lang::Jp
            | Lang::Fr
            | Lang::Nl
            | Lang::Cz
            | Lang::Be,
        ) => "Top albums",
        (StatsKind::Albums, Lang::Uk) => "Топ альбомів",
        (
            StatsKind::Artists,
            Lang::En
            | Lang::Pl
            | Lang::De
            | Lang::Cn
            | Lang::Jp
            | Lang::Fr
            | Lang::Nl
            | Lang::Cz
            | Lang::Be,
        ) => "Top artists",
        (StatsKind::Artists, Lang::Uk) => "Топ виконавців",
    };
    let title = format!("{label} · {}", period.label(context.lang));
    let path = state
        .config
        .tmp_dir
        .join(format!("collage-{}.png", uuid::Uuid::new_v4().simple()));
    // Decoding 100 covers and encoding a multi-megapixel PNG is CPU work;
    // keeping it off the async workers matters when several charts overlap.
    let render_path = path.clone();
    let rendered =
        tokio::task::spawn_blocking(move || collage::render(&title, &cells, grid, &render_path))
            .await;
    match rendered {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(%error, "collage render failed");
            bot.send_message(chat, i18n::collage_failed(context.lang))
                .await?;
            return Ok(());
        }
        Err(error) => {
            warn!(%error, "collage render task failed");
            bot.send_message(chat, i18n::collage_failed(context.lang))
                .await?;
            return Ok(());
        }
    }
    let result = bot.send_photo(chat, InputFile::file(&path)).await;
    let _ = tokio::fs::remove_file(&path).await;
    if let Err(error) = result {
        warn!(%error, "collage upload failed");
    }
    Ok(())
}

fn genre_keyboard(bars: u8, period: StatsPeriod, lang: Lang) -> InlineKeyboardMarkup {
    let row: Vec<InlineKeyboardButton> = [5u8, 8, 10, 12, 15, 20]
        .into_iter()
        .map(|value| {
            let check = if value == bars { "✓ " } else { "" };
            InlineKeyboardButton::callback(
                format!("{check}{value}"),
                format!("gn:c:{value}:{}", period.as_str()),
            )
        })
        .collect();
    let periods: Vec<InlineKeyboardButton> = [
        StatsPeriod::Week,
        StatsPeriod::Month,
        StatsPeriod::ThreeMonths,
        StatsPeriod::SixMonths,
        StatsPeriod::Year,
        StatsPeriod::Overall,
    ]
    .into_iter()
    .map(|candidate| {
        let check = if candidate == period { "✓ " } else { "" };
        InlineKeyboardButton::callback(
            format!("{check}{}", candidate.label(lang)),
            format!("gn:p:{}:{bars}", candidate.as_str()),
        )
    })
    .collect();
    let mut rows = vec![row];
    rows.extend(periods.chunks(3).map(<[InlineKeyboardButton]>::to_vec));
    InlineKeyboardMarkup::new(rows)
}

fn genre_display(value: &str) -> String {
    if value.eq_ignore_ascii_case("r&b") {
        return "R&B".to_owned();
    }
    value
        .split_whitespace()
        .map(|word| {
            let mut characters = word.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

pub async fn handle_genres(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    arg: Option<&str>,
    user: &UserRecord,
) -> HandlerResult {
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let user_id = from.id.0 as i64;
    let lang = user.lang;
    if !user.genre_analysis {
        send::send_html(bot, msg.chat.id, i18n::genre_chart_disabled(lang)).await?;
        return Ok(());
    }
    let tokens: Vec<&str> = arg.unwrap_or("").split_whitespace().collect();
    let invalid = tokens
        .iter()
        .any(|value| value.parse::<u8>().is_err() && StatsPeriod::parse(value).is_none());
    if invalid || tokens.len() > 2 {
        send::send_html(bot, msg.chat.id, i18n::genre_chart_usage_period(lang)).await?;
        return Ok(());
    }
    let bars = tokens
        .iter()
        .find_map(|value| value.parse::<u8>().ok())
        .unwrap_or(10)
        .clamp(5, 20);
    let period = tokens
        .iter()
        .find_map(|value| StatsPeriod::parse(value))
        .unwrap_or(StatsPeriod::Overall);
    send_genre_chart(state, bot, msg.chat.id, user_id, user, bars, period).await
}

async fn send_genre_chart(
    state: &AppState,
    bot: &Bot,
    chat: ChatId,
    user_id: i64,
    user: &UserRecord,
    bars: u8,
    period: StatsPeriod,
) -> HandlerResult {
    let lang = user.lang;
    if !user.genre_analysis {
        send::send_html(bot, chat, i18n::genre_chart_disabled(lang)).await?;
        return Ok(());
    }
    // `Overall` has no window: use epoch, not "now" (which filters out every
    // recorded listen and made /genres always report "no data").
    let since = period.window_secs().map_or(0, |window| unix_now() - window);
    let rows = state
        .db
        .top_genres_since(user_id, usize::from(bars), since)
        .await?;
    if rows.is_empty() {
        bot.send_message(chat, i18n::genre_chart_empty(lang))
            .await?;
        return Ok(());
    }
    // The bars count listen events, so the subtitle must sum them too — a
    // distinct-track total (83) next to bars summing to 223 looked wrong.
    let total_listens: i64 = rows.iter().map(|(_, listens)| *listens).sum();
    let items: Vec<collage::BarItem> = rows
        .iter()
        .map(|(genre, listens)| collage::BarItem {
            label: genre_display(genre),
            value: (*listens).max(1) as u64,
        })
        .collect();
    let title = i18n::genre_chart_title(lang);
    let subtitle = format!(
        "{} · {}",
        i18n::genre_chart_subtitle(lang, total_listens, items.len()),
        period.label(lang)
    );
    let path = state
        .config
        .tmp_dir
        .join(format!("genres-{}.png", uuid::Uuid::new_v4().simple()));
    let render_path = path.clone();
    let title_for_render = title.to_owned();
    let subtitle_for_render = subtitle.clone();
    let rendered = tokio::task::spawn_blocking(move || {
        collage::render_bars(
            &title_for_render,
            &subtitle_for_render,
            &items,
            &render_path,
        )
    })
    .await;
    match rendered {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(%error, "genre chart render failed");
            bot.send_message(chat, i18n::genre_chart_failed(lang))
                .await?;
            return Ok(());
        }
        Err(error) => {
            warn!(%error, "genre chart render task failed");
            bot.send_message(chat, i18n::genre_chart_failed(lang))
                .await?;
            return Ok(());
        }
    }
    let result = bot
        .send_photo(chat, InputFile::file(&path))
        .caption(subtitle)
        .reply_markup(genre_keyboard(bars, period, lang))
        .await;
    let _ = tokio::fs::remove_file(&path).await;
    if let Err(error) = result {
        warn!(%error, "genre chart upload failed");
    }
    Ok(())
}

/// Resolve the `gn:c:<bars>` callback from `/genres` and the settings button.
pub async fn handle_genre_chart_callback(
    state: &AppState,
    bot: &Bot,
    query: &CallbackQuery,
    user: &UserRecord,
    bars: u8,
    period: StatsPeriod,
) -> HandlerResult {
    let Some(message) = query.regular_message() else {
        return Ok(());
    };
    // Group opt-in gate, same as the collage callback and the /genres command.
    if !message.chat.is_private() && !state.chat_allowed(message.chat.id.0).await? {
        send::send_html(bot, message.chat.id, i18n::private_only(user.lang)).await?;
        return Ok(());
    }
    send_genre_chart(
        state,
        bot,
        message.chat.id,
        query.from.id.0 as i64,
        user,
        bars.clamp(5, 20),
        period,
    )
    .await
}

/// Resolve the `lf:c:<kind>:<grid>:<period>` callback from `/profile`.
pub async fn handle_collage_callback(
    state: &AppState,
    bot: &Bot,
    query: &CallbackQuery,
    user: &UserRecord,
    kind: StatsKind,
    grid: u8,
    period: StatsPeriod,
) -> HandlerResult {
    let Some(message) = query.regular_message() else {
        return Ok(());
    };
    // Group opt-in gate, same as the /profile and /collage command path.
    if !message.chat.is_private() && !state.chat_allowed(message.chat.id.0).await? {
        send::send_html(bot, message.chat.id, i18n::private_only(user.lang)).await?;
        return Ok(());
    }
    let Some(context) = context(bot, message.chat.id, query.from.id.0 as i64, user).await? else {
        return Ok(());
    };
    send_collage(state, bot, message.chat.id, &context, kind, grid, period).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use teloxide::types::InlineKeyboardButtonKind;

    #[test]
    fn profile_menu_labels_fit_and_callbacks_round_trip() {
        let kind_menu = collage_kind_keyboard(Lang::Uk, StatsPeriod::ThreeMonths);
        let row = &kind_menu.inline_keyboard[0];
        assert_eq!(row.len(), 3, "one button per stat kind");
        for button in row {
            assert!(
                button.text.chars().count() <= 12,
                "kind label gets truncated: {}",
                button.text
            );
            let InlineKeyboardButtonKind::CallbackData(data) = &button.kind else {
                panic!("kind button must be a callback");
            };
            let parts: Vec<&str> = data.strip_prefix("lf:m:").unwrap().split(':').collect();
            assert_eq!(parts.len(), 2);
            assert!(StatsKind::parse(parts[0]).is_some());
            assert!(StatsPeriod::parse(parts[1]).is_some());
        }

        let grid_menu =
            collage_grid_keyboard(Lang::Uk, StatsKind::Tracks, StatsPeriod::ThreeMonths);
        assert_eq!(grid_menu.inline_keyboard.len(), 2, "sizes row + back row");
        let sizes = &grid_menu.inline_keyboard[0];
        assert_eq!(sizes.len(), 4);
        for button in sizes {
            assert!(
                button.text.chars().count() <= 5,
                "grid label gets truncated: {}",
                button.text
            );
            let InlineKeyboardButtonKind::CallbackData(data) = &button.kind else {
                panic!("grid button must be a callback");
            };
            let parts: Vec<&str> = data.strip_prefix("lf:c:").unwrap().split(':').collect();
            assert_eq!(parts.len(), 3);
            assert!(
                parts[1]
                    .parse::<u8>()
                    .is_ok_and(|grid| (3..=10).contains(&grid))
            );
        }
        let back = &grid_menu.inline_keyboard[1][0];
        assert!(
            matches!(&back.kind, InlineKeyboardButtonKind::CallbackData(data) if data.starts_with("lf:b:")),
            "back button must return to the first level"
        );
    }
}
