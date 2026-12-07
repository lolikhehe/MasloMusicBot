//! Free, zero-API-key metadata enrichment:
//! - MusicBrainz (`/ws/2/recording`, `/ws/2/artist`) + TheAudioDB (`123` public key)
//!   for 5–8 subgenres per track, behind a global >=1050 ms MusicBrainz rate gate
//!   and 24-hour `moka` caches.
//! - Localized Wikipedia (`<lang>.wikipedia.org` via `langlinks` or direct search)
//!   + TheAudioDB for `/alb` artist biographies, album history, and band photos.

use common::domain::{Lang, clean_genres};
use moka::future::Cache;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MB_BASE: &str = "https://musicbrainz.org/ws/2";
const AUDIODB_BASE: &str = "https://www.theaudiodb.com/api/v1/json/123";
const USER_AGENT: &str = "MasloMusicBot/4.0 (https://t.me/MaslougazeMusicBot)";
const MB_MIN_INTERVAL: Duration = Duration::from_millis(1050);
const MAX_BODY_BYTES: u64 = 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone, Default)]
pub struct AlbumDossier {
    pub bio: Option<String>,
    pub album_history: Option<String>,
    pub band_photos: Vec<String>,
}

#[derive(Clone)]
pub struct MetadataClient {
    client: reqwest::Client,
    mb_gate: Arc<Mutex<Option<Instant>>>,
    artist_genres: Cache<String, Vec<String>>,
    audiodb_artists: Cache<String, Option<AudioDbArtist>>,
    album_dossiers: Cache<(String, String, Lang), AlbumDossier>,
}

impl MetadataClient {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: crate::http::client(Duration::from_secs(10))?,
            mb_gate: Arc::new(Mutex::new(None)),
            artist_genres: Cache::builder()
                .max_capacity(2_000)
                .time_to_live(CACHE_TTL)
                .build(),
            audiodb_artists: Cache::builder()
                .max_capacity(1_000)
                .time_to_live(CACHE_TTL)
                .build(),
            album_dossiers: Cache::builder()
                .max_capacity(500)
                .time_to_live(CACHE_TTL)
                .build(),
        })
    }

    async fn mb_pace(&self) {
        let mut last = self.mb_gate.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < MB_MIN_INTERVAL {
                tokio::time::sleep(MB_MIN_INTERVAL - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
        pace_mb: bool,
    ) -> Result<T, ()> {
        if pace_mb {
            self.mb_pace().await;
        }
        let response = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .query(query)
            .send()
            .await
            .map_err(|_| ())?;
        if !response.status().is_success() {
            return Err(());
        }
        let bytes = crate::http::read_bounded(response, MAX_BODY_BYTES)
            .await
            .map_err(|_| ())?;
        serde_json::from_slice(&bytes).map_err(|_| ())
    }

    /// Extract up to 8 cleaned subgenres for a track using MusicBrainz recordings,
    /// MusicBrainz artist genres+tags (cached 24h), and TheAudioDB fallback.
    pub async fn track_genres(&self, artist: &str, title: &str) -> Vec<String> {
        let artist = artist.trim();
        let title = title.trim();
        if artist.is_empty() && title.is_empty() {
            return Vec::new();
        }

        let mut raw: Vec<String> = Vec::new();
        let mut mbid: Option<String> = None;

        if !title.is_empty() {
            let query = if artist.is_empty() {
                format!("recording:\"{}\"", escape_lucene(title))
            } else {
                format!(
                    "recording:\"{}\" AND artist:\"{}\"",
                    escape_lucene(title),
                    escape_lucene(artist)
                )
            };
            if let Ok(resp) = self
                .get_json::<MbRecordingSearch>(
                    &format!("{MB_BASE}/recording/"),
                    &[("query", query.as_str()), ("fmt", "json"), ("limit", "3")],
                    true,
                )
                .await
            {
                let mut rec_tags: Vec<(i64, String)> = Vec::new();
                for rec in resp.recordings {
                    if mbid.is_none() {
                        mbid = rec
                            .artist_credit
                            .into_iter()
                            .filter_map(|ac| ac.artist.map(|a| a.id))
                            .find(|id| !id.is_empty());
                    }
                    for tag in rec.tags {
                        if tag.count.unwrap_or(1) > 0 && !tag.name.trim().is_empty() {
                            rec_tags.push((tag.count.unwrap_or(1), tag.name));
                        }
                    }
                }
                rec_tags.sort_by_key(|a| std::cmp::Reverse(a.0));
                raw.extend(rec_tags.into_iter().map(|(_, name)| name));
            }
        }

        let mut cleaned = clean_genres(raw.clone(), 8);
        if !artist.is_empty() {
            let artist_key = artist.to_lowercase();
            let artist_tags = if let Some(cached) = self.artist_genres.get(&artist_key).await {
                Some(cached)
            } else if cleaned.len() < 5 {
                self.artist_genres
                    .try_get_with(
                        artist_key,
                        self.fetch_mb_artist_genres(artist, mbid.as_deref()),
                    )
                    .await
                    .ok()
            } else {
                None
            };
            if let Some(tags) = artist_tags
                && !tags.is_empty()
            {
                raw.extend(tags);
                cleaned = clean_genres(raw.clone(), 8);
            }
        }

        if cleaned.len() < 3
            && !artist.is_empty()
            && let Some(adb) = self.fetch_audiodb_artist(artist).await
        {
            if let Some(genre) = adb.str_genre {
                raw.push(genre);
            }
            if let Some(style) = adb.str_style {
                for part in style.split([',', '/', ';']) {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        raw.push(trimmed.to_owned());
                    }
                }
            }
            cleaned = clean_genres(raw, 8);
        }

        cleaned
    }

    async fn fetch_mb_artist_genres(
        &self,
        artist: &str,
        known_mbid: Option<&str>,
    ) -> Result<Vec<String>, ()> {
        let mbid = match known_mbid {
            Some(id) if !id.is_empty() => id.to_owned(),
            _ => {
                let query = format!("artist:\"{}\"", escape_lucene(artist));
                let search = self
                    .get_json::<MbArtistSearch>(
                        &format!("{MB_BASE}/artist/"),
                        &[("query", query.as_str()), ("fmt", "json"), ("limit", "1")],
                        true,
                    )
                    .await?;
                let Some(first) = search.artists.into_iter().next() else {
                    return Ok(Vec::new());
                };
                first.id
            }
        };
        let detail = self
            .get_json::<MbArtistDetail>(
                &format!("{MB_BASE}/artist/{mbid}"),
                &[("inc", "genres+tags"), ("fmt", "json")],
                true,
            )
            .await?;
        let mut combined: Vec<(i64, String)> = Vec::new();
        for g in detail.genres {
            if g.count.unwrap_or(1) > 0 && !g.name.trim().is_empty() {
                combined.push((g.count.unwrap_or(1) + 1000, g.name));
            }
        }
        for t in detail.tags {
            if t.count.unwrap_or(1) > 0 && !t.name.trim().is_empty() {
                combined.push((t.count.unwrap_or(1), t.name));
            }
        }
        combined.sort_by_key(|a| std::cmp::Reverse(a.0));
        Ok(combined.into_iter().map(|(_, name)| name).collect())
    }

    /// Fetch localized artist biography, album history, and band/fanart photos.
    pub async fn album_dossier(&self, artist: &str, album_title: &str, lang: Lang) -> AlbumDossier {
        let artist = artist.trim();
        let album_title = album_title.trim();
        if artist.is_empty() {
            return AlbumDossier::default();
        }
        let cache_key = (artist.to_lowercase(), album_title.to_lowercase(), lang);
        if let Some(cached) = self.album_dossiers.get(&cache_key).await {
            return cached;
        }
        let target_lang = lang.wiki_code();

        let (wiki_artist, wiki_album, adb_artist, adb_album) = tokio::join!(
            self.fetch_wiki_artist(artist, target_lang),
            self.fetch_wiki_album(artist, album_title, target_lang),
            self.fetch_audiodb_artist(artist),
            self.fetch_audiodb_album(artist, album_title),
        );

        let (wiki_bio, wiki_photo) = wiki_artist;
        let bio = wiki_bio.or_else(|| {
            adb_artist
                .as_ref()
                .and_then(|a| a.localized_bio(lang))
                .map(|s| s.trim().to_owned())
                .filter(|s| s.chars().count() >= 20)
        });
        let album_history = wiki_album.or_else(|| {
            adb_album
                .as_ref()
                .and_then(|a| a.localized_description(lang))
                .map(|s| s.trim().to_owned())
                .filter(|s| s.chars().count() >= 20)
        });

        let mut raw_photos: Vec<String> = Vec::new();
        if let Some(adb) = &adb_artist {
            for candidate in [
                adb.str_artist_fanart.as_deref(),
                adb.str_artist_fanart2.as_deref(),
                adb.str_artist_fanart3.as_deref(),
                adb.str_artist_fanart4.as_deref(),
                adb.str_artist_wide_thumb.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                raw_photos.push(candidate.to_owned());
            }
        }
        if let Some(url) = wiki_photo {
            raw_photos.push(url);
        }
        if let Some(thumb) = adb_artist
            .as_ref()
            .and_then(|a| a.str_artist_thumb.as_deref())
        {
            raw_photos.push(thumb.to_owned());
        }

        let mut seen = HashSet::new();
        let mut band_photos = Vec::new();
        for url in raw_photos {
            if let Some(clean) = normalize_photo_url(&url)
                && is_usable_band_photo_url(&clean)
                && seen.insert(clean.clone())
            {
                band_photos.push(clean);
            }
        }

        let dossier = AlbumDossier {
            bio,
            album_history,
            band_photos,
        };
        if dossier.bio.is_some()
            || dossier.album_history.is_some()
            || !dossier.band_photos.is_empty()
        {
            self.album_dossiers.insert(cache_key, dossier.clone()).await;
        }
        dossier
    }

    async fn fetch_audiodb_artist(&self, artist: &str) -> Option<AudioDbArtist> {
        let key = artist.trim().to_lowercase();
        if key.is_empty() {
            return None;
        }
        self.audiodb_artists
            .try_get_with(key, async {
                let resp = self
                    .get_json::<AudioDbArtistResponse>(
                        &format!("{AUDIODB_BASE}/search.php"),
                        &[("s", artist)],
                        false,
                    )
                    .await?;
                Ok::<_, ()>(resp.artists.unwrap_or_default().into_iter().next())
            })
            .await
            .ok()
            .flatten()
    }

    async fn fetch_audiodb_album(&self, artist: &str, album_title: &str) -> Option<AudioDbAlbum> {
        if artist.is_empty() || album_title.is_empty() {
            return None;
        }
        let resp = self
            .get_json::<AudioDbAlbumResponse>(
                &format!("{AUDIODB_BASE}/searchalbum.php"),
                &[("s", artist), ("a", album_title)],
                false,
            )
            .await
            .ok()?;
        resp.album.unwrap_or_default().into_iter().next()
    }

    async fn fetch_wiki_artist(
        &self,
        artist: &str,
        target_lang: &str,
    ) -> (Option<String>, Option<String>) {
        let query = format!("{artist} band OR musician OR singer");
        let en_hits = self.wiki_search("en", &query).await;
        if let Some(hit) = pick_wiki_candidate(&en_hits, artist, None)
            && let Some(page) = self.wiki_page("en", &hit.title, Some(target_lang)).await
        {
            let photo = page.image_url.clone();
            let en_extract = page.extract.as_deref().and_then(trim_wiki_extract);
            if target_lang != "en"
                && let Some(local_title) = page.langlink
                && let Some(local_page) = self.wiki_page(target_lang, &local_title, None).await
                && let Some(local_bio) = local_page.extract.as_deref().and_then(trim_wiki_extract)
            {
                return (Some(local_bio), photo.or(local_page.image_url));
            }
            if en_extract.is_some() || photo.is_some() {
                return (en_extract, photo);
            }
        }

        if target_lang != "en" {
            let local_hits = self.wiki_search(target_lang, artist).await;
            if let Some(hit) = pick_wiki_candidate(&local_hits, artist, None)
                && let Some(page) = self.wiki_page(target_lang, &hit.title, None).await
            {
                let bio = page.extract.as_deref().and_then(trim_wiki_extract);
                return (bio, page.image_url);
            }
        }

        (None, None)
    }

    async fn fetch_wiki_album(
        &self,
        artist: &str,
        album_title: &str,
        target_lang: &str,
    ) -> Option<String> {
        if album_title.is_empty() {
            return None;
        }
        let query = format!("{album_title} {artist} album");
        let en_hits = self.wiki_search("en", &query).await;
        if let Some(hit) = pick_wiki_candidate(&en_hits, artist, Some(album_title))
            && let Some(page) = self.wiki_page("en", &hit.title, Some(target_lang)).await
        {
            if target_lang != "en"
                && let Some(local_title) = page.langlink
                && let Some(local_page) = self.wiki_page(target_lang, &local_title, None).await
                && let Some(local_hist) = local_page.extract.as_deref().and_then(trim_wiki_extract)
            {
                return Some(local_hist);
            }
            if let Some(hist) = page.extract.as_deref().and_then(trim_wiki_extract) {
                return Some(hist);
            }
        }

        if target_lang != "en" {
            let local_query = format!("{album_title} {artist}");
            let local_hits = self.wiki_search(target_lang, &local_query).await;
            if let Some(hit) = pick_wiki_candidate(&local_hits, artist, Some(album_title))
                && let Some(page) = self.wiki_page(target_lang, &hit.title, None).await
            {
                return page.extract.as_deref().and_then(trim_wiki_extract);
            }
        }

        None
    }

    async fn wiki_search(&self, wiki_lang: &str, query: &str) -> Vec<WikiSearchHit> {
        let url = format!("https://{wiki_lang}.wikipedia.org/w/api.php");
        let Ok(resp) = self
            .get_json::<WikiSearchResponse>(
                &url,
                &[
                    ("action", "query"),
                    ("list", "search"),
                    ("srsearch", query),
                    ("srlimit", "5"),
                    ("format", "json"),
                ],
                false,
            )
            .await
        else {
            return Vec::new();
        };
        resp.query.map(|q| q.search).unwrap_or_default()
    }

    async fn wiki_page(
        &self,
        wiki_lang: &str,
        title: &str,
        want_langlink: Option<&str>,
    ) -> Option<WikiPageResult> {
        let url = format!("https://{wiki_lang}.wikipedia.org/w/api.php");
        let prop = if want_langlink.is_some() {
            "extracts|pageprops|pageimages|langlinks"
        } else {
            "extracts|pageprops|pageimages"
        };
        let mut params = vec![
            ("action", "query"),
            ("prop", prop),
            ("explaintext", "1"),
            ("exsectionformat", "plain"),
            ("piprop", "original|thumbnail"),
            ("pithumbsize", "1200"),
            ("redirects", "1"),
            ("titles", title),
            ("format", "json"),
        ];
        if let Some(target) = want_langlink {
            params.push(("lllang", target));
        }
        let resp = self
            .get_json::<WikiPagesResponse>(&url, &params, false)
            .await
            .ok()?;
        let pages = resp.query?.pages?;
        let page = pages.into_values().next()?;
        if page.missing.is_some() {
            return None;
        }
        if page
            .pageprops
            .as_ref()
            .and_then(|p| p.disambiguation.as_ref())
            .is_some()
        {
            return None;
        }
        let image_url = page
            .original
            .and_then(|i| i.source)
            .or_else(|| page.thumbnail.and_then(|i| i.source))
            .filter(|u| is_usable_band_photo_url(u));
        let langlink = want_langlink.and_then(|target| {
            page.langlinks
                .into_iter()
                .find(|ll| ll.lang == target)
                .map(|ll| ll.title)
        });
        Some(WikiPageResult {
            extract: page.extract,
            image_url,
            langlink,
        })
    }
}

fn escape_lucene(input: &str) -> String {
    const SPECIAL: &[char] = &[
        '+', '-', '&', '|', '!', '(', ')', '{', '}', '[', ']', '^', '"', '~', '*', '?', ':', '\\',
        '/',
    ];
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        if SPECIAL.contains(&ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn normalize_photo_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") {
        Some(trimmed.to_owned())
    } else {
        trimmed
            .strip_prefix("http://")
            .map(|rest| format!("https://{rest}"))
    }
}

/// Filter out Wikipedia/Wikimedia SVG emblems, flags, icons, and placeholder graphics.
pub fn is_usable_band_photo_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return false;
    }
    const BAD_TOKENS: &[&str] = &[
        ".svg",
        ".gif",
        ".ico",
        "logo",
        "icon",
        "flag_of_",
        "commons-logo",
        "wikidata",
        "wikisource",
        "symbol",
        "ambox",
        "padlock",
        "question_book",
        "crystal_clear",
        "loudspeaker",
        "no_image",
        "placeholder",
    ];
    if BAD_TOKENS.iter().any(|tok| lower.contains(tok)) {
        return false;
    }
    lower.contains(".jpg")
        || lower.contains(".jpeg")
        || lower.contains(".png")
        || lower.contains(".webp")
        || lower.contains("theaudiodb.com")
}

/// Pick the best Wikipedia search result, avoiding disambiguation pages and
/// artist bios when searching specifically for an album.
pub fn pick_wiki_candidate<'a>(
    hits: &'a [WikiSearchHit],
    artist: &str,
    album_title: Option<&str>,
) -> Option<&'a WikiSearchHit> {
    let artist_lc = artist.trim().to_lowercase();
    let album_lc = album_title.map(|a| a.trim().to_lowercase());

    let mut best: Option<(i32, &'a WikiSearchHit)> = None;
    for hit in hits {
        let title_lc = hit.title.to_lowercase();
        let snip_lc = hit.snippet.to_lowercase();
        if title_lc.contains("disambiguation") || title_lc.contains("неоднозначність")
        {
            continue;
        }
        let mut score: i32 = 0;

        if let Some(album) = &album_lc {
            // Avoid selecting the artist's main biography page when looking for an album.
            if title_lc == artist_lc && album != &artist_lc {
                continue;
            }
            if title_lc == *album || title_lc.starts_with(&format!("{album} (")) {
                score += 10;
            } else if title_lc.contains(album) {
                score += 6;
            }
            if title_lc.contains("album")
                || title_lc.contains("(ep)")
                || title_lc.contains("альбом")
            {
                score += 6;
            }
            if snip_lc.contains("album")
                || snip_lc.contains("альбом")
                || snip_lc.contains("studio")
                || snip_lc.contains("released")
            {
                score += 4;
            }
            if !artist_lc.is_empty() && snip_lc.contains(&artist_lc) {
                score += 5;
            }
            if score < 5 {
                continue;
            }
        } else {
            if title_lc == artist_lc || title_lc.starts_with(&format!("{artist_lc} (")) {
                score += 10;
            } else if title_lc.contains(&artist_lc) {
                score += 5;
            }
            if [
                "band",
                "musician",
                "singer",
                "rapper",
                "duo",
                "group",
                "dj",
                "composer",
                "гурт",
                "співа",
                "музикант",
                "группа",
                "zespół",
            ]
            .iter()
            .any(|kw| snip_lc.contains(kw) || title_lc.contains(kw))
            {
                score += 5;
            }
            if score < 5 {
                continue;
            }
        }

        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, hit));
        }
    }
    best.map(|(_, hit)| hit)
}

/// Trim trailing tabular/reference Wikipedia sections (Track listing, Charts,
/// References, Discography, etc.) while keeping the narrative intro/history.
pub fn trim_wiki_extract(text: &str) -> Option<String> {
    const STOP_HEADINGS: &[&str] = &[
        "track listing",
        "tracklist",
        "personnel",
        "charts",
        "weekly charts",
        "year-end charts",
        "certifications",
        "release history",
        "references",
        "external links",
        "see also",
        "notes",
        "discography",
        "filmography",
        "awards",
        "awards and nominations",
        "band members",
        "members",
        "список композицій",
        "треклист",
        "учасники запису",
        "учасники",
        "склад",
        "чарти",
        "примітки",
        "джерела",
        "посилання",
        "див. також",
        "дискографія",
        "нагороди",
        "спіс кампазіцый",
        "lista utworów",
        "dyskografia",
        "titelliste",
        "diskografie",
        "liste des titres",
        "discographie",
        "seznam skladeb",
        "nummerlijst",
        "曲目リスト",
        "曲目列表",
    ];

    let mut out = String::with_capacity(text.len().min(4096));
    let mut pending_blank = false;
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let lower_unicode = trimmed.to_lowercase();
        if STOP_HEADINGS
            .iter()
            .any(|h| lower == *h || lower_unicode == *h)
        {
            break;
        }
        if trimmed.is_empty() {
            if !out.is_empty() {
                pending_blank = true;
            }
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
            if pending_blank {
                out.push('\n');
            }
        }
        pending_blank = false;
        out.push_str(line.trim_end());
    }
    (out.chars().count() >= 40).then_some(out)
}

#[derive(Debug, Default, Deserialize)]
struct MbRecordingSearch {
    #[serde(default)]
    recordings: Vec<MbRecording>,
}

#[derive(Debug, Default, Deserialize)]
struct MbRecording {
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    tags: Vec<MbTag>,
}

#[derive(Debug, Default, Deserialize)]
struct MbArtistCredit {
    #[serde(default)]
    artist: Option<MbArtistRef>,
}

#[derive(Debug, Default, Deserialize)]
struct MbArtistRef {
    #[serde(default)]
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct MbArtistSearch {
    #[serde(default)]
    artists: Vec<MbArtistRef>,
}

#[derive(Debug, Default, Deserialize)]
struct MbArtistDetail {
    #[serde(default)]
    genres: Vec<MbTag>,
    #[serde(default)]
    tags: Vec<MbTag>,
}

#[derive(Debug, Default, Deserialize)]
struct MbTag {
    #[serde(default)]
    name: String,
    #[serde(default)]
    count: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AudioDbArtistResponse {
    #[serde(default)]
    artists: Option<Vec<AudioDbArtist>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioDbArtist {
    #[serde(default)]
    str_genre: Option<String>,
    #[serde(default)]
    str_style: Option<String>,
    #[serde(default)]
    str_artist_thumb: Option<String>,
    #[serde(default)]
    str_artist_wide_thumb: Option<String>,
    #[serde(default)]
    str_artist_fanart: Option<String>,
    #[serde(default)]
    str_artist_fanart2: Option<String>,
    #[serde(default)]
    str_artist_fanart3: Option<String>,
    #[serde(default)]
    str_artist_fanart4: Option<String>,
    #[serde(default, rename = "strBiographyEN")]
    str_biography_en: Option<String>,
    #[serde(default, rename = "strBiographyDE")]
    str_biography_de: Option<String>,
    #[serde(default, rename = "strBiographyFR")]
    str_biography_fr: Option<String>,
    #[serde(default, rename = "strBiographyCN")]
    str_biography_cn: Option<String>,
    #[serde(default, rename = "strBiographyJP")]
    str_biography_jp: Option<String>,
    #[serde(default, rename = "strBiographyNL")]
    str_biography_nl: Option<String>,
    #[serde(default, rename = "strBiographyPL")]
    str_biography_pl: Option<String>,
}

impl AudioDbArtist {
    fn localized_bio(&self, lang: Lang) -> Option<&str> {
        let preferred = match lang {
            Lang::De => self.str_biography_de.as_deref(),
            Lang::Fr => self.str_biography_fr.as_deref(),
            Lang::Cn => self.str_biography_cn.as_deref(),
            Lang::Jp => self.str_biography_jp.as_deref(),
            Lang::Nl => self.str_biography_nl.as_deref(),
            Lang::Pl => self.str_biography_pl.as_deref(),
            _ => None,
        };
        preferred
            .filter(|s| !s.trim().is_empty())
            .or(self.str_biography_en.as_deref())
            .filter(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Default, Deserialize)]
struct AudioDbAlbumResponse {
    #[serde(default)]
    album: Option<Vec<AudioDbAlbum>>,
}

#[derive(Debug, Default, Deserialize)]
struct AudioDbAlbum {
    #[serde(default, rename = "strDescriptionEN")]
    str_description_en: Option<String>,
    #[serde(default, rename = "strDescriptionDE")]
    str_description_de: Option<String>,
    #[serde(default, rename = "strDescriptionFR")]
    str_description_fr: Option<String>,
    #[serde(default, rename = "strDescriptionCN")]
    str_description_cn: Option<String>,
    #[serde(default, rename = "strDescriptionJP")]
    str_description_jp: Option<String>,
    #[serde(default, rename = "strDescriptionNL")]
    str_description_nl: Option<String>,
    #[serde(default, rename = "strDescriptionPL")]
    str_description_pl: Option<String>,
}

impl AudioDbAlbum {
    fn localized_description(&self, lang: Lang) -> Option<&str> {
        let preferred = match lang {
            Lang::De => self.str_description_de.as_deref(),
            Lang::Fr => self.str_description_fr.as_deref(),
            Lang::Cn => self.str_description_cn.as_deref(),
            Lang::Jp => self.str_description_jp.as_deref(),
            Lang::Nl => self.str_description_nl.as_deref(),
            Lang::Pl => self.str_description_pl.as_deref(),
            _ => None,
        };
        preferred
            .filter(|s| !s.trim().is_empty())
            .or(self.str_description_en.as_deref())
            .filter(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WikiSearchHit {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub snippet: String,
}

#[derive(Debug, Default, Deserialize)]
struct WikiSearchResponse {
    #[serde(default)]
    query: Option<WikiSearchQuery>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiSearchQuery {
    #[serde(default)]
    search: Vec<WikiSearchHit>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiPagesResponse {
    #[serde(default)]
    query: Option<WikiPagesQuery>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiPagesQuery {
    #[serde(default)]
    pages: Option<std::collections::HashMap<String, WikiPage>>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiPage {
    #[serde(default)]
    missing: Option<serde_json::Value>,
    #[serde(default)]
    extract: Option<String>,
    #[serde(default)]
    pageprops: Option<WikiPageProps>,
    #[serde(default)]
    original: Option<WikiImage>,
    #[serde(default)]
    thumbnail: Option<WikiImage>,
    #[serde(default)]
    langlinks: Vec<WikiLangLink>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiPageProps {
    #[serde(default)]
    disambiguation: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiImage {
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WikiLangLink {
    #[serde(default)]
    lang: String,
    #[serde(default, rename = "*")]
    title: String,
}

struct WikiPageResult {
    extract: Option<String>,
    image_url: Option<String>,
    langlink: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_wiki_extract_stops_at_post_narrative_sections() {
        let raw = "In Rainbows is the seventh studio album by Radiohead.\n\nRecording\nThey recorded it in Oxfordshire.\n\nTrack listing\n1. 15 Step\n2. Bodysnatchers\n\nReferences\n1. Foo";
        let trimmed = trim_wiki_extract(raw).expect("non-empty extract");
        assert!(trimmed.contains("Oxfordshire"));
        assert!(!trimmed.contains("15 Step"));
        assert!(!trimmed.contains("References"));
    }

    #[test]
    fn usable_band_photo_filters_svgs_and_logos() {
        assert!(is_usable_band_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/Radiohead_2016.jpg"
        ));
        assert!(is_usable_band_photo_url(
            "https://www.theaudiodb.com/images/media/artist/fanart/abc.jpg"
        ));
        assert!(!is_usable_band_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/logo.svg"
        ));
        assert!(!is_usable_band_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/Commons-logo.png"
        ));
        assert!(!is_usable_band_photo_url(
            "https://upload.wikimedia.org/wikipedia/commons/Flag_of_the_UK.png"
        ));
    }

    #[test]
    fn pick_wiki_candidate_prefers_album_and_avoids_disambiguation() {
        let hits = vec![
            WikiSearchHit {
                title: "In Rainbows (disambiguation)".into(),
                snippet: "may refer to".into(),
            },
            WikiSearchHit {
                title: "Radiohead".into(),
                snippet: "English rock band formed in 1985".into(),
            },
            WikiSearchHit {
                title: "In Rainbows".into(),
                snippet: "is the seventh studio album by the English rock band Radiohead".into(),
            },
        ];
        let album = pick_wiki_candidate(&hits, "Radiohead", Some("In Rainbows")).expect("album");
        assert_eq!(album.title, "In Rainbows");

        let artist = pick_wiki_candidate(&hits, "Radiohead", None).expect("artist");
        assert_eq!(artist.title, "Radiohead");
    }
}
