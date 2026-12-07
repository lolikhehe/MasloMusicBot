//! Spotify playlist *transfer* import. We do not use Spotify's API (a playlist
//! track list needs credentials); instead we accept the exports that transfer
//! tools produce: plain `Artist – Title` lines, Spotify privacy-export CSV, or
//! JSON from TuneMyMusic / Soundiiz, and match each entry through the existing
//! public search providers. Entries are matched one at a time to avoid a burst
//! of requests on the operator's network.

use crate::bot::handlers::confirm_album;
use crate::state::AppState;
use common::domain::{Album, Lang, Provider, TrackRequest, UserRecord};
use common::error::HandlerResult;
use common::i18n;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{Document, Message, ParseMode};
use tokio::io::AsyncWrite;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

const MAX_TRACKS: usize = 60;
const MAX_IMPORT_BYTES: usize = 1_000_000;
const IMPORT_SEARCH_CONCURRENCY: usize = 4;

struct BoundedVecWriter {
    buf: Vec<u8>,
    max: usize,
    exceeded: bool,
}

impl AsyncWrite for BoundedVecWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.buf.len().saturating_add(data.len()) > self.max {
            self.exceeded = true;
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "import document exceeds maximum size",
            )));
        }
        self.buf.extend_from_slice(data);
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    artist: Option<String>,
    title: String,
}

/// Header keys differ across exporters: `Track Name`, `track_name`,
/// `Artist Name(s)`, `artists`. Strip separators so they all match.
fn normalize_key(key: &str) -> String {
    key.to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn title_key(key: &str) -> bool {
    matches!(
        normalize_key(key).as_str(),
        "title" | "name" | "track" | "trackname" | "song"
    )
}

fn artist_key(key: &str) -> bool {
    matches!(
        normalize_key(key).as_str(),
        "artist" | "artistname" | "artistnames" | "artists" | "performer"
    )
}

/// Minimal streaming CSV reader with quote support — enough for Spotify /
/// TuneMyMusic exports without pulling a whole crate into the binary.
fn from_csv(input: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = input.chars().peekable();
    let mut header_indices: Option<(usize, Option<usize>)> = None;

    let mut push_row = |cells: Vec<String>| -> bool {
        if !cells.iter().any(|value| !value.trim().is_empty()) {
            return false;
        }
        let (title_index, artist_index) = match header_indices {
            Some(indices) => indices,
            None => {
                let title_idx = cells.iter().position(|key| title_key(key));
                let artist_idx = cells.iter().position(|key| artist_key(key));
                match (title_idx, artist_idx) {
                    (Some(title), artist) => {
                        header_indices = Some((title, artist));
                        return false;
                    }
                    (None, _) => {
                        let indices = (0, (cells.len() > 1).then_some(1));
                        header_indices = Some(indices);
                        indices
                    }
                }
            }
        };
        if let Some(title) = cells
            .get(title_index)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            let artist = artist_index
                .and_then(|index| cells.get(index))
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            entries.push(Entry {
                artist,
                title: title.to_owned(),
            });
        }
        entries.len() > MAX_TRACKS
    };

    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                if quoted && chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = !quoted;
                }
            }
            ',' if !quoted => row.push(std::mem::take(&mut field)),
            '\n' if !quoted => {
                row.push(std::mem::take(&mut field));
                if push_row(std::mem::take(&mut row)) {
                    return entries;
                }
            }
            '\r' => {}
            _ => field.push(ch),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        let _ = push_row(row);
    }
    entries
}

fn collect_json(value: &serde_json::Value, out: &mut Vec<Entry>) {
    if out.len() > MAX_TRACKS {
        return;
    }
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json(item, out);
                if out.len() > MAX_TRACKS {
                    return;
                }
            }
        }
        serde_json::Value::Object(map) => {
            let title = map
                .iter()
                .find(|(key, _)| title_key(key))
                .and_then(|(_, value)| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let Some(title) = title {
                let artist = map
                    .iter()
                    .find(|(key, _)| artist_key(key))
                    .and_then(|(_, value)| match value {
                        serde_json::Value::String(text) => Some(text.as_str()),
                        serde_json::Value::Object(_) => {
                            value.get("name").and_then(|name| name.as_str())
                        }
                        serde_json::Value::Array(_) => value
                            .get(0)
                            .and_then(|first| first.get("name").or(Some(first)))
                            .and_then(|item| item.as_str()),
                        _ => None,
                    })
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                out.push(Entry {
                    artist,
                    title: title.to_owned(),
                });
                if out.len() > MAX_TRACKS {
                    return;
                }
            }
            for (key, child) in map {
                // Only descend into known collection keys; an `album` object
                // also has a `name` but is not a track.
                if matches!(
                    key.to_ascii_lowercase().as_str(),
                    "tracks" | "items" | "data" | "songs" | "results" | "playlist" | "entries"
                ) {
                    collect_json(child, out);
                    if out.len() > MAX_TRACKS {
                        return;
                    }
                }
            }
        }
        _ => {}
    }
}

fn from_lines(input: &str) -> Vec<Entry> {
    input
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .take(MAX_TRACKS + 1)
        .map(|line| {
            for separator in [" – ", " — ", " - ", " –", " —"] {
                if let Some((artist, title)) = line.split_once(separator) {
                    let artist = artist.trim();
                    let title = title.trim();
                    if !artist.is_empty() && !title.is_empty() {
                        return Entry {
                            artist: Some(artist.to_owned()),
                            title: title.to_owned(),
                        };
                    }
                }
            }
            Entry {
                artist: None,
                title: line.to_owned(),
            }
        })
        .collect()
}

/// Parse all supported transfer formats. Kept pure so it can be unit-tested
/// without a Telegram or network dependency.
fn parse_entries(content: &str) -> Vec<Entry> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        let mut entries = Vec::new();
        collect_json(&value, &mut entries);
        if !entries.is_empty() {
            return entries;
        }
    }
    if looks_like_csv(trimmed) {
        let entries = from_csv(trimmed);
        if !entries.is_empty() {
            return entries;
        }
    }
    from_lines(trimmed)
}

fn looks_like_csv(trimmed: &str) -> bool {
    let mut lines = trimmed.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    if !first.contains(',') {
        return false;
    }
    let first_commas = first.matches(',').count();
    let has_header = first
        .split(',')
        .any(|cell| title_key(cell) || artist_key(cell));
    if has_header {
        return true;
    }
    let second = lines.next();
    second.is_some_and(|line| line.matches(',').count() == first_commas)
}

/// `/import` with no arguments: wait for the next message from this user.
/// Telegram cannot send a command and a document in one update, so the playlist
/// always arrives separately.
pub async fn handle_import_prompt(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    lang: Lang,
) -> HandlerResult {
    if let Some(user) = msg.from.as_ref() {
        state.begin_import(user.id.0 as i64).await?;
    }
    bot.send_message(msg.chat.id, i18n::import_waiting(lang))
        .parse_mode(ParseMode::Html)
        .await?;
    Ok(())
}

pub async fn handle_import_args(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    arg: Option<&str>,
    user: &UserRecord,
) -> HandlerResult {
    let Some(content) = arg.map(str::trim).filter(|value| !value.is_empty()) else {
        return handle_import_prompt(state, bot, msg, user.lang).await;
    };
    process(state, bot, msg, user.lang, Some(user), content).await
}

fn is_import_cancel(text: &str) -> bool {
    matches!(
        text.trim().trim_start_matches('/').to_lowercase().as_str(),
        "cancel" | "off" | "скасувати" | "скасуй"
    )
}

/// The message that followed a bare `/import`. Plain text is treated as
/// `Artist – Title` lines; files go through `handle_document` instead.
pub async fn handle_import_text(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    text: &str,
    user: &UserRecord,
) -> HandlerResult {
    if is_import_cancel(text) {
        bot.send_message(msg.chat.id, i18n::import_cancelled(user.lang))
            .await?;
        return Ok(());
    }
    process(state, bot, msg, user.lang, Some(user), text.trim()).await
}

pub async fn handle_document(
    state: AppState,
    bot: Bot,
    msg: Message,
    document: &Document,
) -> HandlerResult {
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    if !msg.chat.is_private()
        && !msg
            .caption()
            .is_some_and(|c| c.trim_start().to_ascii_lowercase().starts_with("/import"))
    {
        return Ok(());
    }
    let user_id = from.id.0 as i64;
    let hint_lang = common::domain::Lang::from_telegram_hint(
        from.language_code.as_deref(),
        state.config.default_lang,
    );
    let (user_res, allowed_res) = tokio::join!(
        state.db.ensure_user(user_id, hint_lang),
        state.limiter.allow(user_id),
    );
    let user = user_res?;
    let lang = user.lang;
    if user.banned && !state.config.is_admin(user_id) {
        return Ok(());
    }
    if !allowed_res? {
        crate::bot::send::send_html(
            &bot,
            msg.chat.id,
            i18n::rate_limited(lang, state.config.rate_limit_per_min),
        )
        .await?;
        return Ok(());
    }
    let name = document
        .file_name
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = document
        .mime_type
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let supported = name.ends_with(".csv")
        || name.ends_with(".txt")
        || name.ends_with(".json")
        || mime.starts_with("text/")
        || mime.contains("json");
    if !supported {
        return Ok(());
    }
    let file = bot.get_file(document.file.id.clone()).await?;
    let bytes = if std::path::Path::new(&file.path).is_absolute() {
        // Local Bot API server: `getFile` returns an absolute path on its
        // volume. Its HTTP /file/bot<token>/... endpoint returns 404 in
        // --local mode, so read the shared volume directly (compose mounts it
        // read-only and adds the bot to gid 101). Cloud API paths are relative
        // and still go through Teloxide's HTTP download below.
        let meta = tokio::fs::metadata(&file.path).await?;
        if meta.len() > MAX_IMPORT_BYTES as u64 {
            bot.send_message(msg.chat.id, i18n::import_failed(lang))
                .await?;
            return Ok(());
        }
        tokio::fs::read(&file.path).await?
    } else {
        if u64::from(file.size) > MAX_IMPORT_BYTES as u64 {
            bot.send_message(msg.chat.id, i18n::import_failed(lang))
                .await?;
            return Ok(());
        }
        let initial_cap = usize::try_from(file.size)
            .unwrap_or(0)
            .min(MAX_IMPORT_BYTES);
        let mut writer = BoundedVecWriter {
            buf: Vec::with_capacity(initial_cap),
            max: MAX_IMPORT_BYTES,
            exceeded: false,
        };
        if let Err(error) = bot.download_file(&file.path, &mut writer).await {
            if writer.exceeded {
                bot.send_message(msg.chat.id, i18n::import_failed(lang))
                    .await?;
                return Ok(());
            }
            return Err(error.into());
        }
        writer.buf
    };
    let content = String::from_utf8_lossy(&bytes);
    process(&state, &bot, &msg, lang, Some(&user), &content).await
}

async fn process(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    lang: Lang,
    known_user: Option<&UserRecord>,
    content: &str,
) -> HandlerResult {
    let entries = parse_entries(content);
    if entries.is_empty() {
        bot.send_message(msg.chat.id, i18n::import_no_tracks(lang))
            .await?;
        return Ok(());
    }
    if entries.len() > MAX_TRACKS {
        bot.send_message(msg.chat.id, i18n::import_too_many(lang, MAX_TRACKS))
            .await?;
        return Ok(());
    }
    let user_id = msg
        .from
        .as_ref()
        .map(|user| user.id.0 as i64)
        .unwrap_or_default();
    let owned_user;
    let user = match known_user {
        Some(user) => user,
        None => {
            owned_user = state.db.ensure_user(user_id, lang).await?;
            &owned_user
        }
    };
    let progress = bot
        .send_message(msg.chat.id, i18n::import_progress(lang, entries.len()))
        .await?;
    let mut slots: Vec<Option<TrackRequest>> = vec![None; entries.len()];
    let mut searches = JoinSet::new();
    let sem = Arc::new(Semaphore::new(IMPORT_SEARCH_CONCURRENCY));
    let search_source = user.search_source;
    for (index, entry) in entries.iter().enumerate() {
        let query = match &entry.artist {
            Some(artist) => format!("{artist} {}", entry.title),
            None => entry.title.clone(),
        };
        let manager = state.manager.clone();
        let sem = sem.clone();
        searches.spawn(async move {
            let _permit = sem.acquire().await.ok()?;
            match manager.search(&query, 1, search_source).await {
                Ok(results) => results
                    .into_iter()
                    .next()
                    .map(|result| (index, result.into_request())),
                Err(error) => {
                    warn!(%error, query = %query, "playlist entry lookup failed");
                    None
                }
            }
        });
    }
    while let Some(joined) = searches.join_next().await {
        if let Ok(Some((index, request))) = joined {
            slots[index] = Some(request);
        }
    }
    let tracks: Vec<TrackRequest> = slots.into_iter().flatten().collect();
    if tracks.is_empty() {
        bot.edit_message_text(msg.chat.id, progress.id, i18n::import_no_tracks(lang))
            .await?;
        return Ok(());
    }
    // Do not silently truncate the playlist: surface how many lines had no
    // match in the confirmation text (the title is rendered there).
    let unresolved = (entries.len() - tracks.len()) as u32;
    let mut title = "Imported playlist".to_owned();
    if unresolved > 0 {
        title.push(' ');
        title.push_str(&i18n::import_unresolved(lang, unresolved));
    }
    let album = Album {
        title,
        provider: Provider::YouTube,
        tracks,
        source_url: None,
    };
    let user_id = msg
        .from
        .as_ref()
        .map(|user| user.id.0 as i64)
        .unwrap_or_default();
    confirm_album(state, bot, msg.chat.id, progress.id, lang, &album, user_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_import_cancel_words() {
        for text in ["cancel", "/cancel", "OFF", " скасувати ", "Скасуй"] {
            assert!(is_import_cancel(text), "{text} must cancel the prompt");
        }
        for text in ["Metallica – One", "cancel my subscription", ""] {
            assert!(!is_import_cancel(text), "{text} is playlist content");
        }
    }

    #[test]
    fn parses_plain_lines() {
        let entries = parse_entries(
            "Metallica – Enter Sandman\nNirvana - Smells Like Teen Spirit\nJust Title",
        );
        assert_eq!(
            entries,
            vec![
                Entry {
                    artist: Some("Metallica".into()),
                    title: "Enter Sandman".into()
                },
                Entry {
                    artist: Some("Nirvana".into()),
                    title: "Smells Like Teen Spirit".into()
                },
                Entry {
                    artist: None,
                    title: "Just Title".into()
                },
            ]
        );
    }

    #[test]
    fn parses_spotify_csv() {
        let entries = parse_entries(
            "track_name,artist_name,album_name\nOne,Metallica,Metallica\nEnter Sandman,Metallica,Metallica",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "One");
        assert_eq!(entries[0].artist.as_deref(), Some("Metallica"));
    }

    #[test]
    fn parses_spotify_extended_export_csv() {
        // Real Spotify "extended" privacy export: positional columns, headers
        // with spaces and parentheses (and a UTF-8 BOM). The title must come
        // from "Track Name", artist from "Artist Name(s)" — not from the
        // "Track URI" / "ISRC" columns that the old fallback used.
        let csv = "\u{feff}Track URI,ISRC,Track Name,Album Name,Artist Name(s),Duration (ms)\n\
                   spotify:track:abc,DEA123,L'Amour Toujours,Tecno Fes,\"GIGI D'AGOSTINO\",423186\n\
                   spotify:track:def,GBB456,Bubblegum Bitch,Electra Heart,MARINA,154666";
        let entries = parse_entries(csv);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "L'Amour Toujours");
        assert_eq!(entries[0].artist.as_deref(), Some("GIGI D'AGOSTINO"));
        assert_eq!(entries[1].title, "Bubblegum Bitch");
        assert_eq!(entries[1].artist.as_deref(), Some("MARINA"));
    }

    #[test]
    fn parses_transfer_json() {
        let json = r##"{"tracks":[{"name":"Walk","artist":{"name":"Pantera"}},{"title":"One","artist":"Metallica"}]}"##;
        let entries = parse_entries(json);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "Walk");
        assert_eq!(entries[0].artist.as_deref(), Some("Pantera"));
        assert_eq!(entries[1].artist.as_deref(), Some("Metallica"));
    }
}
