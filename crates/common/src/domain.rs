//! Core value types shared by the bot, providers, cache and downloader.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// User interface language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Lang {
    #[default]
    En,
    Uk,
    Pl,
    De,
    Cn,
    Jp,
    Fr,
    Nl,
    Cz,
    Be,
}

impl Lang {
    /// All languages offered in the settings submenu.
    pub const ALL: [Self; 10] = [
        Self::En,
        Self::Uk,
        Self::Pl,
        Self::De,
        Self::Cn,
        Self::Jp,
        Self::Fr,
        Self::Nl,
        Self::Cz,
        Self::Be,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Uk => "uk",
            Self::Pl => "pl",
            Self::De => "de",
            Self::Cn => "cn",
            Self::Jp => "jp",
            Self::Fr => "fr",
            Self::Nl => "nl",
            Self::Cz => "cz",
            Self::Be => "be",
        }
    }

    /// ISO language subdomain used for `<lang>.wikipedia.org`.
    pub const fn wiki_code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Uk => "uk",
            Self::Pl => "pl",
            Self::De => "de",
            Self::Cn => "zh",
            Self::Jp => "ja",
            Self::Fr => "fr",
            Self::Nl => "nl",
            Self::Cz => "cs",
            Self::Be => "be",
        }
    }

    /// Label shown in the language submenu, in that language itself.
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::Uk => "Українська",
            Self::Pl => "Polski",
            Self::De => "Deutsch",
            Self::Cn => "中文",
            Self::Jp => "日本語",
            Self::Fr => "Français",
            Self::Nl => "Nederlands",
            Self::Cz => "Čeština",
            Self::Be => "Беларуская",
        }
    }

    pub fn from_code(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        let mut buf = [0u8; 16];
        if trimmed.len() > buf.len() || !trimmed.is_ascii() {
            return None;
        }
        for (dst, src) in buf.iter_mut().zip(trimmed.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        match std::str::from_utf8(&buf[..trimmed.len()]).ok()? {
            "en" | "english" => Some(Self::En),
            "uk" | "ua" | "ukrainian" => Some(Self::Uk),
            "pl" | "polish" => Some(Self::Pl),
            "de" | "german" => Some(Self::De),
            "cn" | "zh" | "chinese" => Some(Self::Cn),
            "jp" | "ja" | "japanese" => Some(Self::Jp),
            "fr" | "french" => Some(Self::Fr),
            "nl" | "dutch" => Some(Self::Nl),
            "cz" | "cs" | "czech" => Some(Self::Cz),
            "be" | "belarusian" => Some(Self::Be),
            _ => None,
        }
    }

    /// Map a Telegram `language_code` to a supported UI language, falling
    /// back to `fallback` when unknown (spec §9 етап 6: мова з налаштувань,
    /// за відсутності — з language_code Telegram).
    pub fn from_telegram_hint(code: Option<&str>, fallback: Self) -> Self {
        let Some(value) = code.map(str::trim).filter(|s| !s.is_empty()) else {
            return fallback;
        };
        let primary = value.split(['-', '_']).next().unwrap_or(value);
        if primary.eq_ignore_ascii_case("uk") || primary.eq_ignore_ascii_case("ru") {
            Self::Uk
        } else if primary.eq_ignore_ascii_case("en") {
            Self::En
        } else {
            Self::from_code(primary)
                .or_else(|| Self::from_code(value))
                .unwrap_or(fallback)
        }
    }
}

/// A supported music source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    YouTube,
    YouTubeMusic,
    SoundCloud,
    Bandcamp,
    Spotify,
    AppleMusic,
    Deezer,
    /// Podcast episodes delivered from a user-supplied RSS/Atom feed.
    Podcast,
}

impl Provider {
    pub const ALL: [Self; 8] = [
        Self::YouTube,
        Self::YouTubeMusic,
        Self::SoundCloud,
        Self::Bandcamp,
        Self::Spotify,
        Self::AppleMusic,
        Self::Deezer,
        Self::Podcast,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::YouTubeMusic => "youtube_music",
            Self::SoundCloud => "soundcloud",
            Self::Bandcamp => "bandcamp",
            Self::Spotify => "spotify",
            Self::AppleMusic => "apple_music",
            Self::Deezer => "deezer",
            Self::Podcast => "podcast",
        }
    }

    /// External providers supply metadata only; the audio is matched on an
    /// open source (YouTube by default).
    pub const fn is_external(self) -> bool {
        matches!(self, Self::Spotify | Self::AppleMusic | Self::Deezer)
    }

    /// Sources the user can pick for inline/text search in `/settings`.
    /// Spotify is deliberately absent: there is no anonymous search API.
    pub const SEARCH_CHOICES: [Self; 3] = [Self::YouTube, Self::SoundCloud, Self::Deezer];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::YouTubeMusic => "YouTube Music",
            Self::SoundCloud => "SoundCloud",
            Self::Bandcamp => "Bandcamp",
            Self::Spotify => "Spotify",
            Self::AppleMusic => "Apple Music",
            Self::Deezer => "Deezer",
            Self::Podcast => "Podcast",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let trimmed = value.trim();
        let mut buf = [0u8; 16];
        if trimmed.len() > buf.len() || !trimmed.is_ascii() {
            return Err(());
        }
        for (dst, src) in buf.iter_mut().zip(trimmed.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        match std::str::from_utf8(&buf[..trimmed.len()]).map_err(|_| ())? {
            "youtube" | "yt" => Ok(Self::YouTube),
            "youtube_music" | "youtube-music" | "ytmusic" | "ytm" => Ok(Self::YouTubeMusic),
            "soundcloud" | "sc" => Ok(Self::SoundCloud),
            "bandcamp" | "bc" => Ok(Self::Bandcamp),
            "spotify" | "sp" => Ok(Self::Spotify),
            "apple_music" | "apple-music" | "applemusic" | "apple" => Ok(Self::AppleMusic),
            "deezer" | "dz" => Ok(Self::Deezer),
            "podcast" | "pod" => Ok(Self::Podcast),
            _ => Err(()),
        }
    }
}

/// Stable cache identity for a track. It is derived offline from the input,
/// never from network metadata, so a cache lookup needs no network access.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackKey(pub String);

impl TrackKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TrackKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Human-readable metadata shown by Telegram and written into audio tags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackMeta {
    pub title: String,
    pub performer: Option<String>,
    pub album: Option<String>,
    pub duration_secs: Option<u32>,
    pub thumbnail_url: Option<String>,
    /// Genre names as reported by the source (ytdlprs / Deezer / iTunes);
    /// empty when the source does not provide them.
    #[serde(default)]
    pub genres: Vec<String>,
}

impl TrackMeta {
    pub fn display_title(&self) -> String {
        match &self.performer {
            Some(performer) if !performer.trim().is_empty() => {
                format!("{performer} — {}", self.title)
            }
            _ => self.title.clone(),
        }
    }

    /// Telegram renders "performer – title"; strip a duplicated artist prefix
    /// that downloaded video titles often carry ("Artist - Title",
    /// "Artist Title") so the chat doesn't show the name twice.
    pub fn without_artist_prefix(&self) -> Self {
        let stripped = self.stripped_title();
        if stripped.len() == self.title.len() {
            self.clone()
        } else {
            let mut meta = self.clone();
            meta.title = stripped.to_owned();
            meta
        }
    }

    /// Borrowing variant of [`Self::without_artist_prefix`] for send paths that
    /// only need the title. Avoids cloning the whole metadata (including the
    /// genre vector) on every cached delivery.
    pub fn stripped_title(&self) -> &str {
        const SEPARATORS: &str = "-–—:|•/\\";
        let title = self.title.trim();
        let Some(artist) = self
            .performer
            .as_deref()
            .map(str::trim)
            .filter(|artist| !artist.is_empty())
        else {
            return &self.title;
        };
        let Some(after_prefix) = strip_prefix_case_insensitive(title, artist) else {
            return &self.title;
        };
        if !after_prefix
            .chars()
            .next()
            .is_some_and(|ch| ch.is_whitespace() || SEPARATORS.contains(ch))
        {
            return &self.title;
        }
        let rest = after_prefix
            .trim_start()
            .trim_start_matches(|ch| SEPARATORS.contains(ch))
            .trim_start();
        if rest.is_empty() { &self.title } else { rest }
    }

    pub fn search_query(&self) -> String {
        match &self.performer {
            Some(performer) if !performer.trim().is_empty() => {
                format!("{} {}", performer.trim(), self.title.trim())
            }
            _ => self.title.trim().to_owned(),
        }
    }

    /// Caption for the sent audio when the per-user tags setting is on:
    /// the exact album title (when known) and genre hashtags. Language
    /// neutral on purpose. `None` when there is nothing to show.
    pub fn tags_caption(&self) -> Option<String> {
        let album = self
            .album
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty());
        let mut out = String::new();
        if let Some(album) = album {
            out.push_str("💿 ");
            out.push_str(album);
        }
        let mut first_tag = true;
        for genre in self.genres.iter().take(8) {
            let before = out.len();
            if first_tag {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
            } else {
                out.push(' ');
            }
            if push_genre_hashtag(&mut out, genre) {
                first_tag = false;
            } else {
                out.truncate(before);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// Up to `max` genre hashtags, in source order. Shared by the full tags
    /// caption and the compact inline caption.
    pub fn hashtags(&self, max: usize) -> Vec<String> {
        self.genres
            .iter()
            .take(max)
            .filter_map(|genre| {
                let mut tag = String::with_capacity(genre.len() + 1);
                push_genre_hashtag(&mut tag, genre).then_some(tag)
            })
            .collect()
    }
}

fn strip_prefix_case_insensitive<'a>(haystack: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_ascii() {
        let len = prefix.len();
        let head = haystack.as_bytes().get(..len)?;
        return head
            .eq_ignore_ascii_case(prefix.as_bytes())
            .then(|| &haystack[len..]);
    }
    let mut h_iter = haystack.char_indices();
    for p_ch in prefix.chars() {
        let (_, h_ch) = h_iter.next()?;
        if !h_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let end = h_iter.next().map_or(haystack.len(), |(idx, _)| idx);
    Some(&haystack[end..])
}

/// Sanitize a genre name into a readable Telegram hashtag: split on any
/// separator, title-case each word (`alternative rock` → `#AlternativeRock`).
fn push_genre_hashtag(out: &mut String, genre: &str) -> bool {
    if genre.trim().eq_ignore_ascii_case("r&b") {
        out.push_str("#RnB");
        return true;
    }
    let start_len = out.len();
    out.push('#');
    let mut wrote_word = false;
    for word in genre
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        wrote_word = true;
        let mut characters = word.chars();
        if let Some(first) = characters.next() {
            for ch in first.to_uppercase() {
                out.push(ch);
            }
            for ch in characters.flat_map(char::to_lowercase) {
                out.push(ch);
            }
        }
    }
    if !wrote_word {
        out.truncate(start_len);
        false
    } else {
        true
    }
}

/// Community tags include a lot of non-genre noise ("seen live", countries,
/// "_private tag 1", ...). Drop it, de-duplicate case-insensitively, preserve
/// source order, and keep at most `max` useful genres.
pub fn clean_genres(tags: Vec<String>, max: usize) -> Vec<String> {
    const NOISE: &[&str] = &[
        "seen live",
        "favorites",
        "favourites",
        "favorite",
        "favourite",
        "own",
        "awesome",
        "liked",
        "love",
        "good",
        "best",
        "cool",
        "music",
        "songs",
        "seen",
        "want",
        "all time favorite",
        "my top",
        "top",
        "chill",
        "uk",
        "usa",
        "us",
        "american",
        "british",
        "english",
        "german",
        "french",
        "swedish",
        "finnish",
        "ukrainian",
        "polish",
        "japanese",
        "dutch",
        "canadian",
        "australian",
        "russian",
        "norwegian",
        "italian",
        "spanish",
        "rock groups",
        "bands",
        "male vocalists",
        "female vocalists",
        "the lost generation",
    ];
    let mut result: Vec<String> = Vec::with_capacity(max.min(tags.len()));
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('_')
            || trimmed.chars().count() > 30
            || NOISE
                .iter()
                .any(|noise| noise.eq_ignore_ascii_case(trimmed))
            || result
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        result.push(trimmed.to_owned());
        if result.len() >= max {
            break;
        }
    }
    result
}

/// What ytdlprs should be pointed at. URLs are validated by the provider layer;
/// `Search` is passed as a `ytsearch5:` pseudo-URL, `SoundCloudSearch` as
/// `scsearch5:` (paired with `--max-downloads 1 --ignore-errors` so an
/// age-gated, DRM-only, or unavailable top hit rolls onto the next candidate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadTarget {
    Url(String),
    Search(String),
    SoundCloudSearch(String),
}

impl DownloadTarget {
    pub fn ytdlp_argument(&self) -> String {
        match self {
            Self::Url(url) => url.clone(),
            Self::Search(query) => format!("ytsearch5:{query}"),
            Self::SoundCloudSearch(query) => format!("scsearch5:{query}"),
        }
    }

    pub fn is_search(&self) -> bool {
        matches!(self, Self::Search(_) | Self::SoundCloudSearch(_))
    }
}

/// A fully resolved request for one track. `key` is stable across restarts.
/// Serialization lets selections live in Postgres so webhook callbacks can be
/// handled by any replica.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackRequest {
    pub key: TrackKey,
    pub provider: Provider,
    pub source_url: Option<String>,
    pub meta: Option<TrackMeta>,
    pub target: DownloadTarget,
}

/// A playlist/album input that still needs to be expanded into tracks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumRef {
    pub provider: Provider,
    pub url: Option<String>,
    pub title: Option<String>,
}

/// Expanded album. Tracks are downloaded one by one to keep memory bounded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Album {
    pub title: String,
    pub provider: Provider,
    pub tracks: Vec<TrackRequest>,
    pub source_url: Option<String>,
}

/// A public-catalog album candidate for `/alb <name>`. Deezer and Apple Music
/// are searched in parallel; candidates are shown as a keyboard and the
/// chosen one is resolved through the regular album pipeline.
#[derive(Debug, Clone)]
pub struct AlbumSearchResult {
    pub provider: Provider,
    pub url: String,
    pub title: String,
    pub artist: Option<String>,
    pub track_count: Option<u32>,
}

impl AlbumSearchResult {
    /// Normalized identity of the album, used to merge Deezer/Apple listings.
    pub fn dedupe_key(&self) -> String {
        let artist = self.artist.as_deref().unwrap_or("").trim().to_lowercase();
        format!("{artist}|{}", self.title.trim().to_lowercase())
    }

    pub fn into_album_ref(&self) -> AlbumRef {
        AlbumRef {
            provider: self.provider,
            url: Some(self.url.clone()),
            title: Some(self.title.clone()),
        }
    }
}

/// One page of search results to continue from: `pg:` callbacks carry the
/// absolute window offset; `offset` is only read by legacy `more:` buttons.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchPage {
    pub query: String,
    pub source: Provider,
    pub offset: u32,
}

#[derive(Debug, Clone)]
pub struct UserRecord {
    pub lang: Lang,
    pub quality: u32,
    pub banned: bool,
    /// Per-user search source used for inline and text search.
    pub search_source: Provider,
    /// Per-user switch for the album/genre tags caption on sent tracks.
    pub tags_enabled: bool,
    /// Connected public Last.fm username (inline "now playing" suggestions).
    pub lastfm_user: Option<String>,
    /// Per-user switch for high-quality audio covers (1000px, JPEG q2).
    pub hq_cover: bool,
    /// Per-user switch for Last.fm scrobble stats (/profile, /collage).
    pub lastfm_stats: bool,
    /// Per-user switch for the genre analyzer (/genres).
    pub genre_analysis: bool,
    /// Per-user switch for the album-info photo sent before album downloads.
    pub album_info: bool,
    /// Output container chosen by `/convert`: `auto`, `m4a`, `mp3`, `flac`, `opus`.
    pub audio_format: String,
    /// Opt-in ffmpeg loudnorm pass.
    pub normalize_audio: bool,
    /// Per-user auto-delete lifetime in hours; `None` = feature off.
    pub auto_delete_hours: Option<i32>,
}

impl UserRecord {
    /// Default synthetic user settings for anonymous/channel contexts where no
    /// per-user row exists in Postgres.
    pub fn default_for(lang: Lang) -> Self {
        Self {
            lang,
            quality: 192,
            banned: false,
            search_source: Provider::YouTube,
            tags_enabled: true,
            lastfm_user: None,
            hq_cover: false,
            lastfm_stats: false,
            genre_analysis: false,
            album_info: false,
            audio_format: "auto".to_owned(),
            normalize_audio: false,
            auto_delete_hours: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedTrack {
    pub key: TrackKey,
    pub file_id: String,
    pub file_unique_id: String,
    pub source_url: Option<String>,
    pub provider: Provider,
    pub meta: TrackMeta,
    /// Chat of the message that first carried this file_id. With `message_id`
    /// it lets cache hits be delivered with `copy_message`, which preserves
    /// the rendered title/performer that a plain file_id resend loses.
    pub chat_id: Option<i64>,
    pub message_id: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub tracks: i64,
    pub users: i64,
    pub sends: i64,
}

/// Per-user counters for `/me`. Only tracks counted by the opt-in genre
/// analyzer are known individually; `listens` comes from the aggregate table.
#[derive(Debug, Clone, Default)]
pub struct UserStats {
    pub tracks: i64,
    pub listens: i64,
    pub genres: i64,
    /// Sum of the best-known duration of each distinct counted track, in secs.
    pub seconds: i64,
}

/// One row of the listening history (`/history`). Metadata only.
#[derive(Debug, Clone)]
pub struct ListenEntry {
    pub title: String,
    pub performer: Option<String>,
    pub created_at: i64,
}

/// A user's durable digest planner row (`digest_schedule`).
#[derive(Debug, Clone)]
pub struct DigestSchedule {
    /// `daily` or `weekly`.
    pub period: String,
    pub enabled: bool,
    pub next_send_at: i64,
    pub last_sent_at: Option<i64>,
    /// Half-open UTC hour window [start, end); equal values mean "no quiet hours".
    pub quiet_start_utc: i16,
    pub quiet_end_utc: i16,
}

/// A due digest claimed by the scheduler, joined with the user's language.
#[derive(Debug, Clone)]
pub struct DigestDue {
    pub user_id: i64,
    pub lang: Lang,
    pub period: String,
    pub next_send_at: i64,
    pub quiet_start_utc: i16,
    pub quiet_end_utc: i16,
}

/// Aggregated payload used to compose one digest message.
#[derive(Debug, Clone, Default)]
pub struct DigestSummary {
    pub listens: i64,
    pub tracks: i64,
    pub genres: Vec<(String, i64)>,
    pub top_tracks: Vec<(String, Option<String>, i64)>,
}

/// One `(time bucket, genre)` cell of the genre dynamics chart.
#[derive(Debug, Clone)]
pub struct DynamicsCell {
    pub bucket: i64,
    pub genre: String,
    pub listens: i64,
}

/// One search result before the user picks it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub key: TrackKey,
    pub provider: Provider,
    pub source_url: String,
    pub meta: TrackMeta,
    pub target: DownloadTarget,
}

/// One collaborative-filtering recommendation. `score` is a time-decayed
/// co-listen weight for priority-1 rows and a plain listener count for the
/// global priority-2 fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecItem {
    pub title: String,
    pub performer: String,
    pub track_key: String,
    pub score: f64,
}

/// A podcast feed that is due for a poll.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedDue {
    pub id: i64,
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub interval_secs: i64,
    pub fail_count: i32,
    pub next_poll_at: i64,
}

/// One feed a user is subscribed to (scoped to a chat).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubRow {
    pub feed_id: i64,
    pub title: String,
}

/// A subscriber to deliver a new episode to, with their UI language.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscriber {
    pub user_id: i64,
    pub chat_id: i64,
    pub language: Lang,
}

/// One episode discovered in a feed poll.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedEpisode {
    pub guid: String,
    pub title: String,
    pub url: String,
    pub published_at: Option<i64>,
}

impl SearchResult {
    pub fn into_request(self) -> TrackRequest {
        TrackRequest {
            key: self.key,
            provider: self.provider,
            source_url: Some(self.source_url),
            meta: Some(self.meta),
            target: self.target,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_language_round_trips() {
        for lang in Lang::ALL {
            assert_eq!(Lang::from_code(lang.code()), Some(lang));
            assert!(!lang.native_name().is_empty());
        }
        assert_eq!(Lang::ALL.len(), 10);
    }

    #[test]
    fn artist_prefix_is_stripped_from_title() {
        let base = TrackMeta {
            title: "First Fragment - Mort Éphémère".into(),
            performer: Some("First Fragment".into()),
            ..Default::default()
        };
        assert_eq!(base.without_artist_prefix().title, "Mort Éphémère");

        let spaced = TrackMeta {
            title: "First Fragment Mort Éphémère".into(),
            ..base.clone()
        };
        assert_eq!(spaced.without_artist_prefix().title, "Mort Éphémère");

        let dash = TrackMeta {
            title: "Metallica – Master of Puppets".into(),
            performer: Some("metallica".into()),
            ..Default::default()
        };
        assert_eq!(dash.without_artist_prefix().title, "Master of Puppets");

        // No artist prefix at all: untouched.
        let plain = TrackMeta {
            title: "Master of Puppets".into(),
            performer: Some("Metallica".into()),
            ..Default::default()
        };
        assert_eq!(plain.without_artist_prefix().title, "Master of Puppets");

        // Title is only the artist: keep it (better than an empty title).
        let only_artist = TrackMeta {
            title: "Metallica".into(),
            performer: Some("Metallica".into()),
            ..Default::default()
        };
        assert_eq!(only_artist.without_artist_prefix().title, "Metallica");

        // No performer: untouched.
        let anon = TrackMeta {
            title: "First Fragment Mort Éphémère".into(),
            performer: None,
            ..Default::default()
        };
        assert_eq!(
            anon.without_artist_prefix().title,
            "First Fragment Mort Éphémère"
        );
    }

    #[test]
    fn provider_round_trip() {
        for provider in Provider::ALL {
            assert_eq!(provider.as_str().parse::<Provider>(), Ok(provider));
        }
    }

    #[test]
    fn tags_caption_builds_album_and_hashtags() {
        let meta = TrackMeta {
            title: "Enter Sandman".into(),
            performer: Some("Metallica".into()),
            album: Some("Metallica (Remastered 2021)".into()),
            genres: vec!["Heavy Metal".into(), "r&b".into()],
            ..Default::default()
        };
        assert_eq!(
            meta.tags_caption().as_deref(),
            Some("💿 Metallica (Remastered 2021)\n\n#HeavyMetal #RnB")
        );
        let bare = TrackMeta {
            title: "x".into(),
            album: None,
            genres: vec![],
            ..Default::default()
        };
        assert!(bare.tags_caption().is_none());
        let album_only = TrackMeta {
            title: "x".into(),
            album: Some("  ".into()),
            genres: vec!["Metal".into()],
            ..Default::default()
        };
        assert_eq!(album_only.tags_caption().as_deref(), Some("#Metal"));
    }

    #[test]
    fn clean_genres_drops_noise_and_duplicates() {
        let cleaned = super::clean_genres(
            vec![
                " Thrash Metal ".into(),
                "seen live".into(),
                "THRASH METAL".into(),
                "heavy metal".into(),
                "favorites".into(),
                "hard rock".into(),
            ],
            3,
        );
        assert_eq!(cleaned, ["Thrash Metal", "heavy metal", "hard rock"]);
    }

    #[test]
    fn search_choices_roundtrip_through_str() {
        for provider in Provider::SEARCH_CHOICES {
            assert_eq!(provider.as_str().parse::<Provider>(), Ok(provider));
        }
        assert!(!Provider::SEARCH_CHOICES.contains(&Provider::Spotify));
    }

    #[test]
    fn display_title_uses_em_dash() {
        let meta = TrackMeta {
            title: "Song".into(),
            performer: Some("Artist".into()),
            ..Default::default()
        };
        assert_eq!(meta.display_title(), "Artist — Song");
    }

    #[test]
    fn stripped_title_requires_separator_or_space_boundary() {
        let yes = TrackMeta {
            title: "Yesterday".into(),
            performer: Some("Yes".into()),
            ..Default::default()
        };
        assert_eq!(yes.stripped_title(), "Yesterday");

        let dash = TrackMeta {
            title: "Artist - Song".into(),
            performer: Some("Artist".into()),
            ..Default::default()
        };
        assert_eq!(dash.stripped_title(), "Song");

        let space = TrackMeta {
            title: "Air — Modular".into(),
            performer: Some("Air".into()),
            ..Default::default()
        };
        assert_eq!(space.stripped_title(), "Modular");
    }

    #[test]
    fn telegram_hint_handles_regional_bcp47_tags() {
        assert_eq!(
            Lang::from_telegram_hint(Some("zh-hans"), Lang::En),
            Lang::Cn
        );
        assert_eq!(Lang::from_telegram_hint(Some("de-AT"), Lang::En), Lang::De);
        assert_eq!(Lang::from_telegram_hint(Some("fr-CA"), Lang::En), Lang::Fr);
        assert_eq!(Lang::from_telegram_hint(Some("ja-JP"), Lang::En), Lang::Jp);
        assert_eq!(Lang::from_telegram_hint(Some("cs-CZ"), Lang::En), Lang::Cz);
        assert_eq!(Lang::from_telegram_hint(Some("be-BY"), Lang::En), Lang::Be);
        assert_eq!(Lang::from_telegram_hint(Some("nl-BE"), Lang::En), Lang::Nl);
        assert_eq!(Lang::from_telegram_hint(Some("pl-PL"), Lang::En), Lang::Pl);
    }
}
