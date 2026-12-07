//! Command parsing and handlers. Commands are parsed manually so `@botname`
//! suffixes and admin arguments behave predictably in groups.

use crate::bot::handlers::{escape_html, spawn_download_countdown, truncate_escaped_utf16};
use crate::bot::send::truncate;
use crate::state::AppState;
use common::domain::{Lang, Provider};
use common::error::HandlerResult;
use common::i18n;
use providers::key_from_input;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, InputFile, Message, ParseMode};
use tracing::warn;

/// Albums shown per `/albums` page.
const ALBUMS_PER_PAGE: u32 = 10;

/// One saved album on an `alib` selection page. The `alv:` callback indexes
/// into the page's Vec of these, so every detail stays server-side.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedAlbumRef {
    pub album_key: String,
    pub title: String,
    pub artist: String,
    pub cover_url: Option<String>,
    pub payload_json: String,
}

/// Payload of one `alib` selection: offset lets the detail/remove handlers
/// reopen exactly the page the user came from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumPageSelection {
    pub offset: u32,
    pub items: Vec<SavedAlbumRef>,
}

impl SavedAlbumRef {
    /// Rebuild the album identity saved at delivery time. The same `AlbumRef`
    /// shape the `/alb` flow resolves, so the download path is shared.
    pub fn album_ref(&self) -> Option<common::domain::AlbumRef> {
        let payload: serde_json::Value = serde_json::from_str(&self.payload_json).ok()?;
        let source = payload.get("source")?.as_str()?;
        let id = payload.get("id")?.as_str()?;
        Some(common::domain::AlbumRef {
            provider: source.parse().ok()?,
            url: Some(id.to_owned()),
            title: Some(self.title.clone()),
        })
    }
}

/// Render one `/albums` page into a header + keyboard. `None` means the library
/// is empty; the offset is clamped so removed items never leave a blank page.
pub async fn albums_page(
    state: &AppState,
    user_id: i64,
    lang: Lang,
    offset: u32,
) -> common::error::AppResult<Option<(String, InlineKeyboardMarkup)>> {
    let count = state.db.count_saved_albums(user_id).await?;
    if count == 0 {
        return Ok(None);
    }
    let per_page = i64::from(ALBUMS_PER_PAGE);
    // Clamp to the start of the final page so ▶ never overlaps pages.
    let max_offset = ((count - 1) / per_page) * per_page;
    let offset = i64::from(offset).min(max_offset).max(0) as u32;
    let rows = state
        .db
        .saved_albums(user_id, ALBUMS_PER_PAGE, offset)
        .await?;
    let items: Vec<SavedAlbumRef> = rows
        .into_iter()
        .map(|row| SavedAlbumRef {
            album_key: row.album_key,
            title: row.title,
            artist: row.artist,
            cover_url: row.cover_url,
            payload_json: row.payload_json,
        })
        .collect();
    let selection_id = state.new_selection_id();
    let selection = AlbumPageSelection { offset, items };
    state
        .put_selections(
            crate::state::selection::ALBUM_LIBRARY,
            user_id,
            &[(selection_id.clone(), &selection)],
        )
        .await?;
    let mut keyboard: Vec<Vec<InlineKeyboardButton>> = selection
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            vec![InlineKeyboardButton::callback(
                truncate(&format!("{} — {}", item.title, item.artist), 60),
                format!("alv:{selection_id}:{index}"),
            )]
        })
        .collect();
    let mut arrows = Vec::new();
    if offset > 0 {
        arrows.push(InlineKeyboardButton::callback(
            "◀",
            format!("alp:{}", offset.saturating_sub(ALBUMS_PER_PAGE)),
        ));
    }
    if i64::from(offset) + per_page < count {
        arrows.push(InlineKeyboardButton::callback(
            "▶",
            format!("alp:{}", offset + ALBUMS_PER_PAGE),
        ));
    }
    if !arrows.is_empty() {
        keyboard.push(arrows);
    }
    let header = format!("{} ({})", i18n::albums_title(lang), count);
    Ok(Some((header, InlineKeyboardMarkup::new(keyboard))))
}

/// Auto-delete submenu: current value + hint + Off/1/6/12/24 + back.
pub fn autodelete_view(lang: Lang, hours: Option<i32>) -> (String, InlineKeyboardMarkup) {
    let mut text = match hours {
        Some(hours) => i18n::autodelete_current(lang, hours as u32),
        None => i18n::autodelete_off(lang).to_owned(),
    };
    text.push_str("\n\n");
    text.push_str(i18n::autodelete_hint(lang));
    let rows = vec![
        vec![
            InlineKeyboardButton::callback(i18n::autodelete_off(lang), "s:ad:off"),
            InlineKeyboardButton::callback(i18n::autodelete_hour_1(lang), "s:ad:1"),
        ],
        vec![
            InlineKeyboardButton::callback(i18n::autodelete_hour_6(lang), "s:ad:6"),
            InlineKeyboardButton::callback(i18n::autodelete_hour_12(lang), "s:ad:12"),
        ],
        vec![InlineKeyboardButton::callback(
            i18n::autodelete_hour_24(lang),
            "s:ad:24",
        )],
        vec![InlineKeyboardButton::callback(
            i18n::back_button(lang),
            "s:adback",
        )],
    ];
    (text, InlineKeyboardMarkup::new(rows))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Start,
    Help,
    Settings,
    Stats,
    Ban(Option<i64>),
    Unban(Option<i64>),
    Purge(Option<String>),
    /// `/lb` — show status; `/lb <nick>` — connect ListenBrainz; `/lb off` — disconnect.
    ListenBrainz(Option<String>),
    /// `/alb <name>` — search public album catalogs (Deezer / Apple Music) and
    /// download the chosen album track by track.
    AlbumSearch(Option<String>),
    /// `/trk <query or link>` — search or download a track (works in groups too).
    TrackSearch(Option<String>),
    /// `/profile` / `/lbstats` [period] — listening summary (ListenBrainz or local library).
    Profile(Option<String>),
    /// `/collage <tracks|albums|artists> [NxN] [period]` — PNG chart.
    Collage(Option<String>),
    /// `/import <playlist text>` or an uploaded CSV/TXT/JSON document.
    Import(Option<String>),
    /// `/genres [bars]` — per-user genre analyzer chart.
    GenreStats(Option<String>),
    /// `/lyrics [Artist — Title]` — public lyrics lookup; falls back to the
    /// last delivered track or an audio reply.
    Lyrics(Option<String>),
    /// `/changelog` — show release notes without a broadcast.
    Changelog,
    /// `/me` — the caller's own counters.
    UserStats,
    /// `/history [period]` — recent listening history from Postgres.
    History(Option<String>),
    /// `/dynamics [period]` — genre dynamics over time chart.
    Dynamics(Option<String>),
    /// `/digest daily|weekly|off|quiet HH-HH|status` — personal digest planner.
    Digest(Option<String>),
    /// `/broadcast <text>` — admin-only one-off notice.
    Broadcast(Option<String>),
    Queue,
    Cancel(Option<String>),
    /// `/stop` — cancel every active action for the caller.
    Stop,
    Convert(Option<String>),
    Normalize(Option<String>),
    Playlist(Option<String>),
    /// `/fav` — saved tracks, re-served instantly from the Telegram cache.
    Favorites,
    /// `/albums` — paginated library of saved albums.
    Albums,
    /// `/recs` — personalized picks from the user's listening history.
    Recs,
    /// `/recognize` in reply to audio — identify by acoustic fingerprint.
    Recognize,
    /// `/similar` in reply to a bot track — similar tracks as buttons.
    Similar,
    /// `/artist <name>` — top catalog tracks of an artist as buttons.
    Artist(Option<String>),
    /// `/cover` in reply to a bot track — the 1000px album art as a photo.
    Cover,
    /// `/pod <RSS/Atom URL>` — subscribe; `/pod list` / `/pod del <n>`.
    Podcast(Option<String>),
    /// `/groupmode on|off` — admin-only opt-in for this group.
    GroupMode(Option<String>),
    Unknown(String),
}

pub fn parse_command(text: &str, bot_username: &str) -> Option<Command> {
    let text = text.trim();
    let rest = text.strip_prefix('/')?;
    let head_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let head = &rest[..head_end];
    let (name, target) = head
        .split_once('@')
        .map(|(name, target)| (name, Some(target)))
        .unwrap_or((head, None));

    if let Some(target) = target
        && !target.eq_ignore_ascii_case(bot_username)
    {
        return None;
    }

    // Preserve newlines and internal whitespace for `/import` and `/broadcast`.
    let args = rest[head_end..].trim().to_owned();
    let name_lower = name.to_lowercase();
    let command = match name_lower.as_str() {
        "start" => Command::Start,
        "help" => Command::Help,
        "settings" => Command::Settings,
        "stats" => Command::Stats,
        "listenbrainz" | "lb" | "lastfm" => {
            Command::ListenBrainz((!args.is_empty()).then_some(args))
        }
        "alb" => Command::AlbumSearch((!args.is_empty()).then_some(args)),
        "trk" | "track" | "трек" => Command::TrackSearch((!args.is_empty()).then_some(args)),
        "profile" | "lbstats" | "lastfmstats" => {
            Command::Profile((!args.is_empty()).then_some(args))
        }
        "collage" => Command::Collage((!args.is_empty()).then_some(args)),
        "import" => Command::Import((!args.is_empty()).then_some(args)),
        "genres" | "genre" | "analysis" | "жанри" | "аналітика" => {
            Command::GenreStats((!args.is_empty()).then_some(args))
        }
        "lyrics" | "lyric" | "текст" | "лірика" => {
            Command::Lyrics((!args.is_empty()).then_some(args))
        }
        "changelog" | "зміни" => Command::Changelog,
        "me" | "mystats" | "моястатистика" => Command::UserStats,
        "history" | "історія" => Command::History((!args.is_empty()).then_some(args)),
        "dynamics" | "динаміка" => Command::Dynamics((!args.is_empty()).then_some(args)),
        "digest" | "дайджест" => Command::Digest((!args.is_empty()).then_some(args)),
        "broadcast" | "розсилка" => Command::Broadcast((!args.is_empty()).then_some(args)),
        "queue" | "черга" => Command::Queue,
        "cancel" | "скасувати" => Command::Cancel((!args.is_empty()).then_some(args)),
        "stop" | "стоп" => Command::Stop,
        "convert" | "формат" => Command::Convert((!args.is_empty()).then_some(args)),
        "normalize" | "нормалізація" => {
            Command::Normalize((!args.is_empty()).then_some(args))
        }
        "playlist" | "плейлист" => Command::Playlist((!args.is_empty()).then_some(args)),
        "fav" | "favorites" | "обране" | "улюблене" => Command::Favorites,
        "albums" | "альбоми" => Command::Albums,
        "recs" | "рекомендації" | "поради" => Command::Recs,
        "recognize" | "recognise" | "розпізнати" => Command::Recognize,
        "similar" | "схожі" => Command::Similar,
        "artist" | "виконавець" => Command::Artist((!args.is_empty()).then_some(args)),
        "cover" | "обкладинка" => Command::Cover,
        "pod" | "podcast" | "подкаст" | "подкасти" => {
            Command::Podcast((!args.is_empty()).then_some(args))
        }
        "groupmode" | "група" => Command::GroupMode((!args.is_empty()).then_some(args)),
        "ban" => Command::Ban(args.parse::<i64>().ok()),
        "unban" => Command::Unban(args.parse::<i64>().ok()),
        "purge" => Command::Purge((!args.is_empty()).then_some(args)),
        other => Command::Unknown(other.to_owned()),
    };
    Some(command)
}

pub fn settings_keyboard(
    lang: Lang,
    quality: u32,
    search_source: Provider,
) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = [128u32, 192, 256, 320]
        .chunks(2)
        .map(|chunk| {
            chunk
                .iter()
                .map(|value| {
                    let check = if *value == quality { "✓ " } else { "" };
                    InlineKeyboardButton::callback(
                        format!("{check}{value} kbps"),
                        format!("s:q:{value}"),
                    )
                })
                .collect()
        })
        .collect();
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{}{}",
            if quality == 0 { "✓ " } else { "" },
            i18n::quality_lossless_label(lang)
        ),
        "s:q:0",
    )]);
    rows.push(
        Provider::SEARCH_CHOICES
            .into_iter()
            .map(|candidate| {
                let check = if candidate == search_source {
                    "✓ "
                } else {
                    ""
                };
                InlineKeyboardButton::callback(
                    format!("{check}{}", candidate.display_name()),
                    format!("s:src:{}", candidate.as_str()),
                )
            })
            .collect(),
    );
    rows.push(vec![InlineKeyboardButton::callback(
        i18n::additional_menu_button(lang),
        "s:advmenu",
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{} {}",
            i18n::language_menu_button(lang),
            i18n::language_button(lang)
        ),
        "s:langmenu",
    )]);
    InlineKeyboardMarkup::new(rows)
}

/// Advanced settings submenu: the rarely-used toggles live here so the main
/// /settings view stays compact. `s:advback` returns to /settings.
pub fn additional_keyboard(
    lang: Lang,
    tags_enabled: bool,
    hq_cover: bool,
    lastfm_stats: bool,
    genre_analysis: bool,
    album_info: bool,
) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{}{}",
            if tags_enabled { "✓ " } else { "" },
            i18n::tags_label(lang)
        ),
        format!("s:tags:{}", u8::from(!tags_enabled)),
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{}{}",
            if hq_cover { "✓ " } else { "" },
            i18n::hq_cover_label(lang)
        ),
        format!("s:hq:{}", u8::from(!hq_cover)),
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{}{}",
            if lastfm_stats { "✓ " } else { "" },
            i18n::lastfm_stats_label(lang)
        ),
        format!("s:lstats:{}", u8::from(!lastfm_stats)),
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{}{}",
            if genre_analysis { "✓ " } else { "" },
            i18n::genre_analysis_label(lang)
        ),
        format!("s:gan:{}", u8::from(!genre_analysis)),
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        format!(
            "{}{}",
            if album_info { "✓ " } else { "" },
            i18n::album_info_label(lang)
        ),
        format!("s:ain:{}", u8::from(!album_info)),
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        i18n::genre_chart_label(lang),
        "gn:c:10",
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        i18n::autodelete_label(lang),
        "s:admenu",
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        i18n::back_button(lang),
        "s:advback",
    )]);
    InlineKeyboardMarkup::new(rows)
}

/// Separate language submenu: every offered language gets its own button and
/// the current choice is marked. `s:langback` returns to `/settings`.
pub fn language_keyboard(lang: Lang) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Lang::ALL
        .chunks(2)
        .map(|chunk| {
            chunk
                .iter()
                .map(|candidate| {
                    let mark = if *candidate == lang { "✓ " } else { "" };
                    InlineKeyboardButton::callback(
                        format!("{mark}{}", candidate.native_name()),
                        format!("s:lang:{}", candidate.code()),
                    )
                })
                .collect()
        })
        .collect();
    rows.push(vec![InlineKeyboardButton::callback(
        i18n::back_button(lang),
        "s:langback",
    )]);
    InlineKeyboardMarkup::new(rows)
}

pub async fn handle_command(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    command: Command,
) -> HandlerResult {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let anonymous_group_admin = matches!(command, Command::GroupMode(_))
        && msg
            .sender_chat
            .as_ref()
            .is_some_and(|chat| chat.id == msg.chat.id);
    if user.is_bot && !anonymous_group_admin {
        return Ok(());
    }
    let user_id = user.id.0 as i64;
    let preferred =
        Lang::from_telegram_hint(user.language_code.as_deref(), state.config.default_lang);
    let user_record = if anonymous_group_admin {
        common::domain::UserRecord {
            lang: preferred,
            quality: 320,
            search_source: Provider::YouTube,
            tags_enabled: true,
            lastfm_user: None,
            hq_cover: false,
            lastfm_stats: true,
            banned: false,
            genre_analysis: true,
            album_info: false,
            audio_format: "auto".to_owned(),
            normalize_audio: false,
            auto_delete_hours: None,
        }
    } else {
        state.db.ensure_user(user_id, preferred).await?
    };
    let lang = user_record.lang;
    let is_admin = state.config.is_admin(user_id);

    if user_record.banned && !is_admin {
        send_plain(bot, msg.chat.id, i18n::banned(lang)).await?;
        return Ok(());
    }

    match command {
        Command::Start => {
            let text = personalize(i18n::start(lang), &state.bot_username);
            send_plain(bot, msg.chat.id, text).await?;
        }
        Command::Help | Command::Unknown(_) => {
            let text = personalize(i18n::help(lang, is_admin), &state.bot_username);
            send_plain(bot, msg.chat.id, text).await?;
        }
        Command::Settings => {
            let (body, markup) = crate::bot::callbacks::main_settings_view(state, &user_record);
            bot.send_message(msg.chat.id, body)
                .parse_mode(ParseMode::Html)
                .reply_markup(markup)
                .await?;
        }
        Command::Stats => {
            if !is_admin {
                send_plain(bot, msg.chat.id, i18n::admin_only(lang)).await?;
                return Ok(());
            }
            let stats = state.db.stats().await?;
            let text = i18n::stats(lang, &stats, &state.uptime());
            send_plain(bot, msg.chat.id, text).await?;
        }
        Command::Ban(target) => {
            if !is_admin {
                send_plain(bot, msg.chat.id, i18n::admin_only(lang)).await?;
                return Ok(());
            }
            let Some(target) = target else {
                send_plain(bot, msg.chat.id, i18n::invalid_user_id(lang)).await?;
                return Ok(());
            };
            state.db.set_banned(target, true).await?;
            send_plain(bot, msg.chat.id, i18n::ban_ok(lang, target, true)).await?;
        }
        Command::Unban(target) => {
            if !is_admin {
                send_plain(bot, msg.chat.id, i18n::admin_only(lang)).await?;
                return Ok(());
            }
            let Some(target) = target else {
                send_plain(bot, msg.chat.id, i18n::invalid_user_id(lang)).await?;
                return Ok(());
            };
            state.db.set_banned(target, false).await?;
            send_plain(bot, msg.chat.id, i18n::ban_ok(lang, target, false)).await?;
        }
        Command::ListenBrainz(arg) => match arg.as_deref() {
            None => {
                let text = i18n::lastfm_status(lang, user_record.lastfm_user.as_deref());
                send_plain(bot, msg.chat.id, text).await?;
            }
            Some(value) => {
                let value = value.trim();
                if matches!(
                    value.to_ascii_lowercase().as_str(),
                    "off" | "reset" | "none"
                ) {
                    state.db.set_lastfm_user(user_id, None).await?;
                    send_plain(bot, msg.chat.id, i18n::lastfm_disconnected(lang)).await?;
                    return Ok(());
                }
                if !is_valid_listenbrainz_username(value) {
                    send_plain(bot, msg.chat.id, i18n::lastfm_invalid(lang)).await?;
                    return Ok(());
                }
                match state.listenbrainz.now_playing(value).await {
                    Ok(Some(now)) => {
                        state.db.set_lastfm_user(user_id, Some(value)).await?;
                        let title = now.meta.display_title();
                        send_plain(
                            bot,
                            msg.chat.id,
                            i18n::lastfm_connected_track(
                                lang,
                                &escape_html(value),
                                &escape_html(&title),
                            ),
                        )
                        .await?;
                    }
                    Ok(None) => {
                        state.db.set_lastfm_user(user_id, Some(value)).await?;
                        send_plain(bot, msg.chat.id, i18n::lastfm_no_activity(lang, value)).await?;
                    }
                    Err(common::error::DownloadError::NotFound) => {
                        send_plain(bot, msg.chat.id, i18n::lastfm_not_found(lang)).await?;
                    }
                    Err(error) => {
                        warn!(%error, nick = value, "listenbrainz lookup failed at connect time");
                        send_plain(bot, msg.chat.id, i18n::lastfm_disabled(lang)).await?;
                    }
                }
            }
        },
        Command::Profile(period) => {
            crate::bot::stats::handle_profile(state, bot, msg, period.as_deref(), &user_record)
                .await?;
        }
        Command::Collage(args) => {
            crate::bot::stats::handle_collage(state, bot, msg, args.as_deref(), &user_record)
                .await?;
        }
        Command::Import(content) => {
            crate::bot::import::handle_import_args(
                state,
                bot,
                msg,
                content.as_deref(),
                &user_record,
            )
            .await?;
        }
        Command::GenreStats(args) => {
            crate::bot::stats::handle_genres(state, bot, msg, args.as_deref(), &user_record)
                .await?;
        }
        Command::Lyrics(query) => {
            crate::bot::lyrics::handle_lyrics(state, bot, msg, query, lang).await?;
        }
        Command::Changelog => {
            send_plain(
                bot,
                msg.chat.id,
                render_changelog(lang, common::version::PATCH_NOTES),
            )
            .await?;
        }
        Command::UserStats => {
            let stats = state.db.user_stats(user_id).await?;
            send_plain(
                bot,
                msg.chat.id,
                i18n::user_stats(
                    lang,
                    stats.tracks,
                    stats.listens,
                    stats.genres,
                    stats.seconds,
                ),
            )
            .await?;
        }
        Command::History(arg) => {
            crate::bot::history::handle_history(state, bot, msg, arg.as_deref(), lang).await?;
        }
        Command::Dynamics(arg) => {
            crate::bot::history::handle_dynamics(state, bot, msg, arg.as_deref(), lang).await?;
        }
        Command::Digest(arg) => {
            crate::bot::digest::handle_digest(state, bot, msg, arg.as_deref(), lang).await?;
        }
        Command::Broadcast(text) => {
            if !is_admin {
                send_plain(bot, msg.chat.id, i18n::admin_only(lang)).await?;
                return Ok(());
            }
            let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
                send_plain(bot, msg.chat.id, i18n::broadcast_usage(lang)).await?;
                return Ok(());
            };
            let body = crate::bot::handlers::escape_html(text.trim());
            if body.encode_utf16().count() > 4096 {
                send_plain(bot, msg.chat.id, i18n::broadcast_usage(lang)).await?;
                return Ok(());
            }
            if state.broadcast_active.swap(true, Ordering::AcqRel) {
                send_plain(bot, msg.chat.id, i18n::job_already_running(lang)).await?;
                return Ok(());
            }
            struct BroadcastGuard(Arc<AtomicBool>);
            impl Drop for BroadcastGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let guard = BroadcastGuard(Arc::clone(&state.broadcast_active));
            let targets = match state.db.active_user_ids().await {
                Ok(targets) => targets,
                Err(error) => {
                    drop(guard);
                    return Err(error.into());
                }
            };
            let bot = bot.clone();
            let admin_chat = msg.chat.id;
            tokio::spawn(async move {
                let _guard = guard;
                let mut sent = 0usize;
                let mut failed = 0usize;
                let total = targets.len();
                for (index, (target, _)) in targets.into_iter().enumerate() {
                    // `body` is already escaped; send_plain would see no literal '<'
                    // and render the entities as text. Keep Html mode explicitly.
                    match crate::bot::send::send_html(&bot, ChatId(target), body.clone()).await {
                        Ok(_) => sent += 1,
                        Err(error) => {
                            failed += 1;
                            warn!(%error, user_id = target, "broadcast delivery failed");
                        }
                    }
                    if index + 1 < total {
                        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    }
                }
                if let Err(error) =
                    send_plain(&bot, admin_chat, i18n::broadcast_result(lang, sent, failed)).await
                {
                    warn!(%error, "could not deliver broadcast summary");
                }
            });
        }
        Command::Queue => {
            let jobs = state.db.list_jobs(user_id, 10).await?;
            let has_queued = jobs.iter().any(|(_, _, status, _)| status == "queued");
            // ETA from the speed published by the worker; a 3-minute, 192 kbps
            // track stands in for the average queued job.
            let avg_secs = if has_queued {
                state
                    .db
                    .read_download_speed()
                    .await?
                    .map(|bps| downloader::manager::estimate_secs_from_bps(180, 192, bps))
            } else {
                None
            };
            let active = jobs
                .iter()
                .filter(|(_, _, status, _)| matches!(status.as_str(), "downloading" | "uploading"))
                .count() as u32;
            // list_jobs is newest-first; a queue position is oldest queued job
            // first, so number them from the reverse of that listing.
            let mut queued_positions = std::collections::HashMap::new();
            let mut position = 0u32;
            for (id, _, status, _) in jobs.iter().rev() {
                if status == "queued" {
                    position += 1;
                    queued_positions.insert(id.clone(), position);
                }
            }
            let mut text = i18n::queue_title(lang).to_owned();
            if jobs.is_empty() {
                text.push_str(i18n::queue_empty(lang));
            } else {
                for (id, kind, status, cancelling) in jobs {
                    let mut line = i18n::queue_item(lang, &id, &kind, &status, cancelling);
                    if let Some(queued_position) = queued_positions.get(&id)
                        && let Some(avg) = avg_secs
                    {
                        // Active jobs finish first, then the queued ones in order.
                        let minutes = eta_minutes(avg, active, *queued_position);
                        line.push(' ');
                        line.push_str(&i18n::queue_eta(lang, minutes));
                    }
                    text.push_str(&line);
                }
            }
            text.push_str(&format!("\n— {}", common::version::DEV_CHANNEL_HANDLE));
            send_plain(bot, msg.chat.id, text).await?;
        }
        Command::Cancel(id) => {
            let Some(id) = id.filter(|value| !value.trim().is_empty()) else {
                send_plain(bot, msg.chat.id, i18n::cancel_usage(lang)).await?;
                return Ok(());
            };
            let ok = state.db.request_cancel(id.trim(), user_id).await?;
            send_plain(bot, msg.chat.id, i18n::cancel_result(lang, ok)).await?;
        }
        Command::Stop => {
            let (jobs, prompts) = tokio::try_join!(
                state.db.cancel_all_jobs_for_user(user_id),
                state.db.clear_user_selections(user_id),
            )?;
            send_plain(bot, msg.chat.id, i18n::stop_result(lang, jobs, prompts)).await?;
        }
        Command::Convert(format) => {
            let Some(value) = format
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| matches!(value.as_str(), "auto" | "m4a" | "mp3" | "flac" | "opus"))
            else {
                send_plain(bot, msg.chat.id, i18n::convert_usage(lang)).await?;
                return Ok(());
            };

            // Replying to a bot-sent audio converts *that* track; a bare
            // `/convert <fmt>` still only changes the default for new ones.
            let reply_file_id = msg.reply_to_message().and_then(|m| {
                m.audio()
                    .map(|audio| audio.file.id.0.clone())
                    .or_else(|| m.document().map(|doc| doc.file.id.0.clone()))
            });
            if let Some(file_id) = reply_file_id {
                if !state.limiter.allow(user_id).await? {
                    send_plain(
                        bot,
                        msg.chat.id,
                        i18n::rate_limited(lang, state.config.rate_limit_per_min),
                    )
                    .await?;
                    return Ok(());
                }
                let Some(cached) = state.db.track_by_file_id(&file_id).await? else {
                    send_plain(bot, msg.chat.id, i18n::convert_reply_no_track(lang)).await?;
                    return Ok(());
                };
                let Some(url) = cached.source_url.clone() else {
                    send_plain(bot, msg.chat.id, i18n::convert_reply_no_track(lang)).await?;
                    return Ok(());
                };
                state.db.set_audio_format(user_id, &value).await?;
                let mut convert_user = user_record.clone();
                convert_user.audio_format = value.clone();
                let request = common::domain::TrackRequest {
                    key: cached.key.clone(),
                    provider: cached.provider,
                    source_url: Some(url.clone()),
                    meta: Some(cached.meta.clone()),
                    target: common::domain::DownloadTarget::Url(url),
                };
                // Honest download-only ETA; unknown duration stays silent.
                let secs = cached.meta.duration_secs.and_then(|duration| {
                    state
                        .manager
                        .estimate_download_secs(duration, convert_user.quality)
                });
                let base = i18n::downloading(lang).to_owned();
                let text = if let Some(secs) = secs {
                    format!("{} {}", base, i18n::download_eta(lang, secs))
                } else {
                    base.clone()
                };
                let progress = bot.send_message(msg.chat.id, text).await?;
                let countdown = secs.map(|secs| {
                    spawn_download_countdown(
                        bot,
                        msg.chat.id,
                        progress.id,
                        base,
                        (secs.ceil() as u64).max(1),
                        lang,
                        false,
                    )
                });
                let result = crate::bot::handlers::deliver_track(
                    state,
                    bot,
                    msg.chat.id,
                    request,
                    user_id,
                    &convert_user,
                )
                .await;
                if let Some(handle) = &countdown {
                    handle.abort();
                    // Let any in-flight ticker edit resolve so the final edit lands last.
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                let text = match result {
                    Ok(_) => i18n::convert_reply_done(lang, &value),
                    Err(error) => {
                        i18n::convert_reply_failed(lang, &escape_html(&error.to_string()))
                    }
                };
                let _ = crate::bot::handlers::edit_html(bot, msg.chat.id, progress.id, text).await;
                return Ok(());
            }

            state.db.set_audio_format(user_id, &value).await?;
            send_plain(
                bot,
                msg.chat.id,
                i18n::convert_saved(lang, &value, user_record.normalize_audio),
            )
            .await?;
        }
        Command::Favorites => {
            let rows = state.db.favorites(user_id, 30).await?;
            // One batch fetch instead of up to 30 sequential get_cached SELECTs.
            // Dedup per key; favorites() already returns newest-first order.
            let mut seen = std::collections::HashSet::new();
            let keys: Vec<common::domain::TrackKey> = rows
                .iter()
                .filter(|&(key, _, _)| seen.insert(key.as_str()))
                .map(|(key, _, _)| common::domain::TrackKey(key.clone()))
                .collect();
            let cached = state.db.tracks_for_keys(&keys, user_record.quality).await?;
            let by_key: std::collections::HashMap<&str, &common::domain::CachedTrack> = cached
                .iter()
                .map(|track| (track.key.as_str(), track))
                .collect();
            let mut buttons: Vec<Vec<InlineKeyboardButton>> = Vec::with_capacity(rows.len());
            let mut selections: Vec<(String, common::domain::TrackRequest)> =
                Vec::with_capacity(rows.len());
            for (key, _title, _performer) in rows {
                // Only favorites with a live Telegram file_id can be replayed;
                // the rest silently drop off the list until re-downloaded.
                let Some(cached) = by_key.get(key.as_str()) else {
                    continue;
                };
                let request = common::domain::TrackRequest {
                    key: cached.key.clone(),
                    provider: cached.provider,
                    source_url: cached.source_url.clone(),
                    meta: Some(cached.meta.clone()),
                    target: common::domain::DownloadTarget::Search(cached.meta.search_query()),
                };
                let selection_id = state.new_selection_id();
                let label = truncate(&cached.meta.display_title(), 60);
                buttons.push(vec![InlineKeyboardButton::callback(
                    format!("⭐ {label}"),
                    format!("q:{selection_id}"),
                )]);
                selections.push((selection_id, request));
            }
            if buttons.is_empty() {
                send_plain(bot, msg.chat.id, i18n::favorites_empty(lang)).await?;
                return Ok(());
            }
            let selection_refs: Vec<(String, &common::domain::TrackRequest)> = selections
                .iter()
                .map(|(id, request)| (id.clone(), request))
                .collect();
            state
                .put_selections(crate::state::selection::TRACK, user_id, &selection_refs)
                .await?;
            bot.send_message(msg.chat.id, i18n::favorites_title(lang))
                .reply_markup(InlineKeyboardMarkup::new(buttons))
                .await?;
        }
        Command::Albums => {
            let Some((text, markup)) = albums_page(state, user_id, lang, 0).await? else {
                send_plain(bot, msg.chat.id, i18n::albums_empty(lang)).await?;
                return Ok(());
            };
            bot.send_message(msg.chat.id, text)
                .parse_mode(ParseMode::Html)
                .reply_markup(markup)
                .await?;
        }
        Command::Recs => {
            let recs = match state.db.recommendations(user_id, 8).await {
                Ok(recs) => recs,
                Err(error) => {
                    warn!("recommendations failed for user {user_id}: {error}");
                    Vec::new()
                }
            };
            if recs.is_empty() {
                crate::bot::send::send_html(bot, msg.chat.id, i18n::recs_empty(lang)).await?;
                return Ok(());
            }
            let listens = state.db.count_listens(user_id, 0).await.unwrap_or(0);
            let header = format!(
                "{}\n{}",
                i18n::recs_header(lang),
                i18n::recs_basis(lang, listens as u32)
            );
            let results: Vec<common::domain::SearchResult> = recs
                .iter()
                .map(|r| {
                    let query = format!("{} {}", r.performer, r.title);
                    common::domain::SearchResult {
                        key: common::domain::TrackKey::new(r.track_key.clone()),
                        provider: user_record.search_source,
                        source_url: String::new(),
                        meta: common::domain::TrackMeta {
                            title: r.title.clone(),
                            performer: Some(r.performer.clone()),
                            duration_secs: None,
                            ..Default::default()
                        },
                        target: common::domain::DownloadTarget::Search(query),
                    }
                })
                .collect();
            // Recs are already heard-excluded in SQL, so the ↩ set stays empty.
            let heard = std::collections::HashSet::new();
            let rows =
                crate::bot::handlers::search_result_rows(state, user_id, &results, &heard, 0)
                    .await?;
            bot.send_message(msg.chat.id, header)
                .parse_mode(ParseMode::Html)
                .reply_markup(InlineKeyboardMarkup::new(rows))
                .await?;
        }
        Command::Recognize => {
            crate::bot::recognize::handle_recognize(state, bot, msg, &user_record, user_id).await?;
        }
        Command::Similar => {
            if !state.limiter.allow(user_id).await? {
                send_plain(
                    bot,
                    msg.chat.id,
                    i18n::rate_limited(lang, state.config.rate_limit_per_min),
                )
                .await?;
                return Ok(());
            }
            let reply_file_id = msg.reply_to_message().and_then(|m| {
                m.audio()
                    .map(|audio| audio.file.id.0.clone())
                    .or_else(|| m.document().map(|doc| doc.file.id.0.clone()))
            });
            let Some(file_id) = reply_file_id else {
                send_plain(bot, msg.chat.id, i18n::similar_usage(lang)).await?;
                return Ok(());
            };
            let Some(cached) = state.db.track_by_file_id(&file_id).await? else {
                send_plain(bot, msg.chat.id, i18n::similar_usage(lang)).await?;
                return Ok(());
            };
            let Some(artist) = cached
                .meta
                .performer
                .as_deref()
                .map(str::trim)
                .filter(|artist| !artist.is_empty())
            else {
                send_plain(bot, msg.chat.id, i18n::similar_usage(lang)).await?;
                return Ok(());
            };
            let progress = bot.send_message(msg.chat.id, i18n::searching(lang)).await?;
            let results = state
                .manager
                .similar_tracks(artist, &cached.meta.title, 10)
                .await;
            if results.is_empty() {
                let _ = crate::bot::handlers::edit_html(
                    bot,
                    msg.chat.id,
                    progress.id,
                    i18n::similar_none(lang),
                )
                .await;
                return Ok(());
            }
            let keys: Vec<String> = results
                .iter()
                .map(|result| result.key.to_string())
                .collect();
            let heard = state
                .db
                .heard_before(user_id, &keys)
                .await
                .unwrap_or_default();
            let rows =
                match crate::bot::handlers::search_result_rows(state, user_id, &results, &heard, 0)
                    .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        // Don't leave the searching placeholder behind on failure.
                        let _ = bot.delete_message(msg.chat.id, progress.id).await;
                        return Err(error.into());
                    }
                };
            let subject = escape_html(&cached.meta.display_title());
            let header = i18n::similar_title(lang, &subject);
            let markup = InlineKeyboardMarkup::new(rows);
            let edited = bot
                .edit_message_text(msg.chat.id, progress.id, header.clone())
                .parse_mode(ParseMode::Html)
                .reply_markup(markup.clone())
                .await;
            if edited.is_err() {
                let _ = bot.delete_message(msg.chat.id, progress.id).await;
                bot.send_message(msg.chat.id, header)
                    .parse_mode(ParseMode::Html)
                    .reply_markup(markup)
                    .await?;
            }
        }
        Command::Artist(name) => {
            if !state.limiter.allow(user_id).await? {
                send_plain(
                    bot,
                    msg.chat.id,
                    i18n::rate_limited(lang, state.config.rate_limit_per_min),
                )
                .await?;
                return Ok(());
            }
            let Some(name) = name
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            else {
                send_plain(bot, msg.chat.id, i18n::artist_usage(lang)).await?;
                return Ok(());
            };
            let progress = bot.send_message(msg.chat.id, i18n::searching(lang)).await?;
            match state.manager.artist_top(&name, 8).await {
                Ok(Some(results)) if !results.is_empty() => {
                    let keys: Vec<String> = results
                        .iter()
                        .map(|result| result.key.to_string())
                        .collect();
                    let heard = state
                        .db
                        .heard_before(user_id, &keys)
                        .await
                        .unwrap_or_default();
                    let rows = match crate::bot::handlers::search_result_rows(
                        state, user_id, &results, &heard, 0,
                    )
                    .await
                    {
                        Ok(rows) => rows,
                        Err(error) => {
                            let _ = bot.delete_message(msg.chat.id, progress.id).await;
                            return Err(error.into());
                        }
                    };
                    let header = i18n::artist_title(lang, &escape_html(&name));
                    let markup = InlineKeyboardMarkup::new(rows);
                    let edited = bot
                        .edit_message_text(msg.chat.id, progress.id, header.clone())
                        .parse_mode(ParseMode::Html)
                        .reply_markup(markup.clone())
                        .await;
                    if edited.is_err() {
                        let _ = bot.delete_message(msg.chat.id, progress.id).await;
                        bot.send_message(msg.chat.id, header)
                            .parse_mode(ParseMode::Html)
                            .reply_markup(markup)
                            .await?;
                    }
                }
                Err(error) => {
                    let _ = crate::bot::handlers::edit_html(
                        bot,
                        msg.chat.id,
                        progress.id,
                        i18n::error(lang, &error),
                    )
                    .await;
                }
                _ => {
                    let _ = crate::bot::handlers::edit_html(
                        bot,
                        msg.chat.id,
                        progress.id,
                        i18n::artist_none(lang),
                    )
                    .await;
                }
            }
        }
        Command::Cover => {
            if !state.limiter.allow(user_id).await? {
                send_plain(
                    bot,
                    msg.chat.id,
                    i18n::rate_limited(lang, state.config.rate_limit_per_min),
                )
                .await?;
                return Ok(());
            }
            let reply_file_id = msg.reply_to_message().and_then(|m| {
                m.audio()
                    .map(|audio| audio.file.id.0.clone())
                    .or_else(|| m.document().map(|doc| doc.file.id.0.clone()))
            });
            let Some(file_id) = reply_file_id else {
                send_plain(bot, msg.chat.id, i18n::cover_usage(lang)).await?;
                return Ok(());
            };
            let Some(cached) = state.db.track_by_file_id(&file_id).await? else {
                send_plain(bot, msg.chat.id, i18n::cover_usage(lang)).await?;
                return Ok(());
            };
            let Some(url) = cached
                .meta
                .thumbnail_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
            else {
                send_plain(bot, msg.chat.id, i18n::cover_none(lang)).await?;
                return Ok(());
            };
            let url = crate::bot::handlers::hq_cover_url(url);
            match providers::http::fetch_bytes(&state.http, &url, 8 * 1024 * 1024).await {
                Some(bytes) => {
                    bot.send_photo(msg.chat.id, InputFile::memory(bytes))
                        .await?;
                }
                None => {
                    send_plain(bot, msg.chat.id, i18n::cover_none(lang)).await?;
                }
            }
        }
        Command::Normalize(value) => {
            let Some(enabled) = value.as_deref().and_then(|value| {
                match value.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "увімк" => Some(true),
                    "off" | "false" | "0" | "вимк" => Some(false),
                    _ => None,
                }
            }) else {
                send_plain(bot, msg.chat.id, i18n::normalize_usage(lang)).await?;
                return Ok(());
            };
            state.db.set_normalize_audio(user_id, enabled).await?;
            send_plain(
                bot,
                msg.chat.id,
                i18n::convert_saved(lang, &user_record.audio_format, enabled),
            )
            .await?;
        }
        Command::Podcast(args) => {
            crate::bot::podcast::handle_podcast(state, bot, msg, lang, args).await?;
        }
        Command::GroupMode(value) => {
            if msg.chat.is_private() {
                send_plain(bot, msg.chat.id, i18n::groupmode_private_only(lang)).await?;
                return Ok(());
            }
            // The static ADMIN_IDS list is not enough: a group owner/admin must
            // be able to opt the group in. Query Telegram for chat privileges.
            let chat_admin = msg
                .sender_chat
                .as_ref()
                .is_some_and(|chat| chat.id == msg.chat.id)
                || matches!(
                    bot.get_chat_member(msg.chat.id, user.id).await,
                    Ok(member) if member.is_privileged()
                );
            if !is_admin && !chat_admin {
                send_plain(bot, msg.chat.id, i18n::admin_only(lang)).await?;
                return Ok(());
            }
            let Some(enabled) = value.as_deref().and_then(|value| {
                match value.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "увімк" => Some(true),
                    "off" | "false" | "0" | "вимк" => Some(false),
                    _ => None,
                }
            }) else {
                send_plain(bot, msg.chat.id, i18n::groupmode_usage(lang)).await?;
                return Ok(());
            };
            state
                .db
                .set_chat_enabled(msg.chat.id.0, enabled, user_id)
                .await?;
            state.set_chat_allowed_cache(msg.chat.id.0, enabled).await;
            send_plain(bot, msg.chat.id, i18n::groupmode_result(lang, enabled)).await?;
        }
        Command::Playlist(query) => {
            if !state.limiter.allow(user_id).await? {
                send_plain(
                    bot,
                    msg.chat.id,
                    i18n::rate_limited(lang, state.config.rate_limit_per_min),
                )
                .await?;
                return Ok(());
            }
            let Some(query) = query
                .as_deref()
                .map(str::trim)
                .filter(|query| !query.is_empty())
            else {
                send_plain(bot, msg.chat.id, i18n::playlist_usage(lang)).await?;
                return Ok(());
            };
            let progress = bot
                .send_message(msg.chat.id, i18n::playlist_searching(lang))
                .await?;
            let candidates = match state.manager.search_playlists(query, 6).await {
                Ok(candidates) => candidates,
                Err(error) => {
                    let _ = bot.delete_message(msg.chat.id, progress.id).await;
                    warn!(%error, "/playlist catalog search failed");
                    send_plain(bot, msg.chat.id, i18n::error(lang, &error)).await?;
                    return Ok(());
                }
            };
            if candidates.is_empty() {
                bot.edit_message_text(msg.chat.id, progress.id, i18n::no_playlists_found(lang))
                    .await?;
                return Ok(());
            }
            let mut rows = Vec::with_capacity(candidates.len());
            let mut selections: Vec<(String, common::domain::AlbumRef)> =
                Vec::with_capacity(candidates.len());
            for candidate in &candidates {
                let selection_id = state.new_selection_id();
                selections.push((selection_id.clone(), candidate.into_album_ref()));
                rows.push(vec![InlineKeyboardButton::callback(
                    crate::bot::handlers::truncate(&album_button_label(lang, candidate), 60),
                    format!("alq:{selection_id}"),
                )]);
            }
            let selection_refs: Vec<(String, &common::domain::AlbumRef)> = selections
                .iter()
                .map(|(id, album)| (id.clone(), album))
                .collect();
            if let Err(error) = state
                .put_selections(crate::state::selection::ALBUM_REF, user_id, &selection_refs)
                .await
            {
                let _ = bot.delete_message(msg.chat.id, progress.id).await;
                return Err(error.into());
            }
            let header = i18n::playlist_results(
                lang,
                &crate::bot::handlers::escape_html(query),
                candidates.len(),
            );
            let keyboard = InlineKeyboardMarkup::new(rows);
            if let Err(error) = bot
                .edit_message_text(msg.chat.id, progress.id, header.clone())
                .parse_mode(ParseMode::Html)
                .reply_markup(keyboard.clone())
                .await
            {
                let _ = bot.delete_message(msg.chat.id, progress.id).await;
                warn!(%error, "could not edit playlist list; sending a new message");
                bot.send_message(msg.chat.id, header)
                    .parse_mode(ParseMode::Html)
                    .reply_markup(keyboard)
                    .await?;
            }
        }
        Command::AlbumSearch(query) => {
            if !state.limiter.allow(user_id).await? {
                send_plain(
                    bot,
                    msg.chat.id,
                    i18n::rate_limited(lang, state.config.rate_limit_per_min),
                )
                .await?;
                return Ok(());
            }
            let Some(query) = query
                .as_deref()
                .map(str::trim)
                .filter(|query| !query.is_empty())
            else {
                send_plain(bot, msg.chat.id, i18n::album_search_usage(lang)).await?;
                return Ok(());
            };
            let progress = bot
                .send_message(msg.chat.id, i18n::album_searching(lang))
                .await?;
            let candidates = match state.manager.search_albums(query, 6).await {
                Ok(candidates) => candidates,
                Err(error) => {
                    let _ = bot.delete_message(msg.chat.id, progress.id).await;
                    warn!(%error, "/alb catalog search failed");
                    send_plain(bot, msg.chat.id, i18n::error(lang, &error)).await?;
                    return Ok(());
                }
            };
            if candidates.is_empty() {
                bot.edit_message_text(msg.chat.id, progress.id, i18n::no_albums_found(lang))
                    .await?;
                return Ok(());
            }
            let mut rows = Vec::with_capacity(candidates.len());
            let mut selections: Vec<(String, common::domain::AlbumRef)> =
                Vec::with_capacity(candidates.len());
            for candidate in &candidates {
                let selection_id = state.new_selection_id();
                selections.push((selection_id.clone(), candidate.into_album_ref()));
                rows.push(vec![InlineKeyboardButton::callback(
                    album_button_label(lang, candidate),
                    format!("alq:{selection_id}"),
                )]);
            }
            let selection_refs: Vec<(String, &common::domain::AlbumRef)> = selections
                .iter()
                .map(|(id, album)| (id.clone(), album))
                .collect();
            if let Err(error) = state
                .put_selections(crate::state::selection::ALBUM_REF, user_id, &selection_refs)
                .await
            {
                let _ = bot.delete_message(msg.chat.id, progress.id).await;
                return Err(error.into());
            }
            let keyboard = InlineKeyboardMarkup::new(rows);
            let header =
                i18n::album_search_results(lang, &crate::bot::handlers::escape_html(query));
            let edited = bot
                .edit_message_text(msg.chat.id, progress.id, header.clone())
                .parse_mode(ParseMode::Html)
                .reply_markup(keyboard.clone())
                .await;
            if edited.is_err() {
                let _ = bot.delete_message(msg.chat.id, progress.id).await;
                bot.send_message(msg.chat.id, header)
                    .parse_mode(ParseMode::Html)
                    .reply_markup(keyboard)
                    .await?;
            }
        }
        Command::TrackSearch(query) => {
            let Some(query) = query
                .as_deref()
                .map(str::trim)
                .filter(|query| !query.is_empty())
            else {
                send_plain(bot, msg.chat.id, i18n::track_search_usage(lang)).await?;
                return Ok(());
            };
            if !state.limiter.allow(user_id).await? {
                send_plain(
                    bot,
                    msg.chat.id,
                    i18n::rate_limited(lang, state.config.rate_limit_per_min),
                )
                .await?;
                return Ok(());
            }
            crate::bot::handlers::handle_user_input(
                state,
                bot,
                msg.chat.id,
                user_id,
                &user_record,
                query,
            )
            .await?;
        }
        Command::Purge(input) => {
            if !is_admin {
                send_plain(bot, msg.chat.id, i18n::admin_only(lang)).await?;
                return Ok(());
            }
            let Some(input) = input else {
                send_plain(bot, msg.chat.id, i18n::invalid_purge_usage(lang)).await?;
                return Ok(());
            };
            let key = key_from_input(&input);
            let removed = state.manager.purge(&key).await?;
            let text = if removed {
                i18n::purge_ok(lang, &escape_html(key.as_str()))
            } else {
                i18n::purge_missing(lang).to_owned()
            };
            // purge_ok contains <code> entities; force Html so they render.
            crate::bot::send::send_html(bot, msg.chat.id, text).await?;
        }
    }
    Ok(())
}

/// Button label for an `/alb` candidate: "Artist — Title · N tracks · Deezer".
fn album_button_label(lang: Lang, candidate: &common::domain::AlbumSearchResult) -> String {
    let artist = candidate
        .artist
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty());
    let mut label = match artist {
        Some(artist) => format!("{artist} — {}", candidate.title),
        None => candidate.title.clone(),
    };
    if let Some(count) = candidate.track_count {
        label.push_str(&i18n::album_tracks_count(lang, count));
    }
    label.push_str(" · ");
    label.push_str(candidate.provider.display_name());
    crate::bot::handlers::truncate(&label, 60)
}

/// Round the estimated wait up to whole minutes, never below one.
fn eta_minutes(avg_secs: f64, active: u32, queued_position: u32) -> u32 {
    ((avg_secs * f64::from(active + queued_position) / 60.0).ceil() as u64).max(1) as u32
}

/// ListenBrainz usernames: 1–64 chars, latin letters/digits/`_`/`-`/`.`.
fn is_valid_listenbrainz_username(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// `/changelog` shows only the newest release section: the accumulated
/// PATCH_NOTES.md outgrew Telegram's 4096-char limit. The final cap is a guard
/// against oversized future sections (and HTML escaping widening them).
fn render_changelog(lang: Lang, notes: &str) -> String {
    let notes = crate::bot::announce::first_release_block(notes);
    let mut text = i18n::changelog_title(lang).to_owned();
    text.push_str(&escape_html(&notes));
    truncate_escaped_utf16(&text, 3900)
}

async fn send_plain(
    bot: &Bot,
    chat: ChatId,
    text: impl Into<String>,
) -> Result<(), teloxide::RequestError> {
    // Some strings contain HTML markup or escaped entities (`&lt;`); parse
    // those as HTML so entities are rendered instead of shown literally.
    let text = text.into();
    let html = text.contains('<') || text.contains("&lt;") || text.contains("&gt;");
    let result = if html {
        crate::bot::send::with_retry_after(|| {
            bot.send_message(chat, text.clone())
                .parse_mode(ParseMode::Html)
        })
        .await
        .map(|_| ())
    } else {
        crate::bot::send::with_retry_after(|| bot.send_message(chat, text.clone()))
            .await
            .map(|_| ())
    };
    if let Err(error) = result {
        warn!(%error, "could not send command text; retrying without entities");
        // Drop ParseMode::Html so malformed HTML entities cannot fail the retry.
        const MAX_TEXT_CHARS: usize = 2040;
        let safe = crate::bot::handlers::truncate(&text, MAX_TEXT_CHARS);
        crate::bot::send::with_retry_after(|| bot.send_message(chat, safe.clone()))
            .await
            .map(|_| ())?;
    }
    Ok(())
}

fn personalize(text: impl Into<String>, username: &str) -> String {
    if username.is_empty() {
        text.into()
    } else {
        text.into().replace("@this_bot", &format!("@{username}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_album_and_recognize_aliases() {
        assert_eq!(parse_command("/albums", "bot"), Some(Command::Albums));
        assert_eq!(parse_command("/альбоми", "bot"), Some(Command::Albums));
        assert_eq!(parse_command("/АЛЬБОМИ", "bot"), Some(Command::Albums));
        assert_eq!(
            parse_command("/ЖАНРИ", "bot"),
            Some(Command::GenreStats(None))
        );
        assert_eq!(parse_command("/recognize", "bot"), Some(Command::Recognize));
        assert_eq!(
            parse_command("/розпізнати", "bot"),
            Some(Command::Recognize)
        );
        assert_eq!(parse_command("/recs", "bot"), Some(Command::Recs));
        assert_eq!(parse_command("/РЕКОМЕНДАЦІЇ", "bot"), Some(Command::Recs));
        assert_eq!(parse_command("/поради", "bot"), Some(Command::Recs));
    }

    #[test]
    fn queue_eta_rounds_up_and_floors_at_one() {
        assert_eq!(eta_minutes(60.0, 1, 2), 3);
        assert_eq!(eta_minutes(0.0, 0, 1), 1);
        assert_eq!(eta_minutes(30.5, 2, 1), 2);
    }

    #[test]
    fn changelog_shows_only_newest_section_within_telegram_limit() {
        let notes = format!(
            "3.0.2 (2026-11-20) — newest\n{}\n\n2.0.0 (older)\n{}\n\n1.0.0 (ancient)\n{}",
            "• fresh line\n".repeat(400),
            "• old line\n".repeat(400),
            "• ancient line\n".repeat(400),
        );
        assert!(notes.chars().count() > 4096, "fixture must overflow");

        let rendered = render_changelog(Lang::En, &notes);
        assert!(rendered.chars().count() <= 3900, "rendered too long");
        assert!(rendered.contains("3.0.2"), "newest section kept");
        assert!(!rendered.contains("2.0.0"), "history dropped");
        assert!(!rendered.contains("1.0.0"), "history dropped");
        assert!(rendered.contains("What's new"), "title kept");
    }

    #[test]
    fn parses_commands_and_suffix() {
        assert_eq!(parse_command("/start", "bot"), Some(Command::Start));
        assert_eq!(
            parse_command("/help@other", "bot"),
            None,
            "commands addressed to another bot are ignored"
        );
        assert_eq!(
            parse_command("/ban 42", "bot"),
            Some(Command::Ban(Some(42)))
        );
        assert_eq!(parse_command("/ban x", "bot"), Some(Command::Ban(None)));
        assert_eq!(
            parse_command("/purge youtube:abc", "bot"),
            Some(Command::Purge(Some("youtube:abc".into())))
        );
        assert_eq!(
            parse_command("/alb master of puppets", "bot"),
            Some(Command::AlbumSearch(Some("master of puppets".into())))
        );
        assert_eq!(
            parse_command("/alb", "bot"),
            Some(Command::AlbumSearch(None))
        );
        assert_eq!(
            parse_command("/trk Candlemass Solitude", "bot"),
            Some(Command::TrackSearch(Some("Candlemass Solitude".into())))
        );
        assert_eq!(
            parse_command("/track@bot Metallica", "bot"),
            Some(Command::TrackSearch(Some("Metallica".into())))
        );
        assert_eq!(
            parse_command("/трек", "bot"),
            Some(Command::TrackSearch(None))
        );
        assert_eq!(parse_command("/trk@otherbot test", "bot"), None);
        assert_eq!(parse_command("/changelog", "bot"), Some(Command::Changelog));
        assert_eq!(parse_command("/me", "bot"), Some(Command::UserStats));
        assert_eq!(
            parse_command("/broadcast hello everyone", "bot"),
            Some(Command::Broadcast(Some("hello everyone".into())))
        );
        assert_eq!(
            parse_command("/lyrics Artist — Title", "bot"),
            Some(Command::Lyrics(Some("Artist — Title".into())))
        );
        assert_eq!(
            parse_command("/history 7d", "bot"),
            Some(Command::History(Some("7d".into())))
        );
        assert_eq!(
            parse_command("/dynamics", "bot"),
            Some(Command::Dynamics(None))
        );
        assert_eq!(
            parse_command("/digest quiet 23-7", "bot"),
            Some(Command::Digest(Some("quiet 23-7".into())))
        );
    }

    #[test]
    fn parses_podcast_aliases() {
        assert_eq!(parse_command("/pod", "bot"), Some(Command::Podcast(None)));
        assert_eq!(
            parse_command("/podcast", "bot"),
            Some(Command::Podcast(None))
        );
        assert_eq!(
            parse_command("/подкаст", "bot"),
            Some(Command::Podcast(None))
        );
        assert_eq!(
            parse_command("/ПОДКАСТИ", "bot"),
            Some(Command::Podcast(None))
        );
        assert_eq!(
            parse_command("/pod https://x/feed.xml", "bot"),
            Some(Command::Podcast(Some("https://x/feed.xml".into())))
        );
    }

    #[test]
    fn parses_listenbrainz_and_profile_aliases() {
        assert_eq!(
            parse_command("/lb alice", "bot"),
            Some(Command::ListenBrainz(Some("alice".into())))
        );
        assert_eq!(
            parse_command("/listenbrainz", "bot"),
            Some(Command::ListenBrainz(None))
        );
        assert_eq!(
            parse_command("/lastfm alice", "bot"),
            Some(Command::ListenBrainz(Some("alice".into())))
        );
        assert_eq!(
            parse_command("/lbstats 1m", "bot"),
            Some(Command::Profile(Some("1m".into())))
        );
        assert!(is_valid_listenbrainz_username("alice.bob_1-2"));
        assert!(!is_valid_listenbrainz_username(""));
        assert!(!is_valid_listenbrainz_username(".."));
        assert!(!is_valid_listenbrainz_username("bad/user"));
    }
}
