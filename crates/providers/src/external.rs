//! Metadata-only integrations for Spotify, Apple Music and Deezer.
//!
//! These APIs never provide audio. We only read public metadata, then look the
//! same track up on an open source (usually YouTube via `ytsearch1`). Nothing
//! here attempts to bypass DRM or paid access.

use common::domain::{
    Album, AlbumRef, AlbumSearchResult, DownloadTarget, Provider, SearchResult, TrackKey,
    TrackMeta, TrackRequest,
};
use common::error::DownloadError;
use moka::future::Cache;
use serde::Deserialize;
use std::time::Duration;
use url::Url;

/// Which catalog entry an artwork lookup should target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkKind {
    Track,
    Album,
    Artist,
}

impl ArtworkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Album => "album",
            Self::Artist => "artist",
        }
    }
}

/// Catalog facts for the album-info message shown before an album download.
/// Every field is optional; the caption builder shows only what is present.
#[derive(Debug, Clone, Default)]
pub struct AlbumFacts {
    pub artist: Option<String>,
    pub release_year: Option<String>,
    pub label: Option<String>,
    pub genres: Vec<String>,
}

#[derive(Clone)]
pub struct ExternalResolver {
    client: reqwest::Client,
    album_facts_cache: Cache<String, AlbumFacts>,
}

impl ExternalResolver {
    pub fn new(timeout: Duration) -> Result<Self, reqwest::Error> {
        let client = crate::http::client(timeout)?;
        Ok(Self {
            client,
            album_facts_cache: Cache::builder()
                .max_capacity(256)
                .time_to_live(Duration::from_secs(600))
                .build(),
        })
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
        provider: &str,
        not_found_as_not_found: bool,
    ) -> Result<T, DownloadError> {
        let response = builder.send().await.map_err(map_reqwest)?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(if not_found_as_not_found {
                DownloadError::NotFound
            } else {
                DownloadError::SourceUnavailable(format!("{provider} endpoint not found"))
            });
        }
        if !status.is_success() {
            return Err(DownloadError::SourceUnavailable(format!(
                "{provider} request failed: {status}"
            )));
        }
        let bytes = crate::http::read_bounded(response, 2 * 1024 * 1024)
            .await
            .map_err(|err| DownloadError::SourceUnavailable(format!("{provider}: {err}")))?;
        serde_json::from_slice(&bytes).map_err(|error| {
            DownloadError::SourceUnavailable(format!("{provider} invalid response: {error}"))
        })
    }

    async fn cache_album_facts(&self, id: &str, facts: AlbumFacts) {
        self.album_facts_cache.insert(id.to_owned(), facts).await;
    }

    async fn cached_album_facts(&self, id: &str) -> Option<AlbumFacts> {
        self.album_facts_cache.get(id).await
    }

    /// Fill metadata for an external track and turn its target into a search.
    pub async fn resolve_track(&self, request: &mut TrackRequest) -> Result<(), DownloadError> {
        if !request.provider.is_external() {
            return Ok(());
        }
        let id = external_id(request)?;
        let meta = match request.provider {
            Provider::Spotify => {
                self.spotify_track(request.source_url.as_deref(), id)
                    .await?
            }
            Provider::AppleMusic => self.apple_track(id).await?,
            Provider::Deezer => self.deezer_track(id).await?,
            _ => unreachable!(),
        };
        request.target = DownloadTarget::Search(meta.search_query());
        request.meta = Some(meta);
        Ok(())
    }

    pub async fn resolve_album(
        &self,
        album: &AlbumRef,
        limit: usize,
    ) -> Result<Album, DownloadError> {
        match album.provider {
            Provider::Deezer => self.deezer_album(album, limit).await,
            Provider::AppleMusic => self.apple_album(album, limit).await,
            Provider::Spotify => Err(DownloadError::Unsupported(
                "Spotify albums and playlists need an authenticated API and are not supported; send individual track links or search by name".to_owned(),
            )),
            _ => Err(DownloadError::Unsupported(
                "this provider does not expose albums through metadata APIs".to_owned(),
            )),
        }
    }

    async fn spotify_track(
        &self,
        source_url: Option<&str>,
        id: &str,
    ) -> Result<TrackMeta, DownloadError> {
        let track_url = source_url
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://open.spotify.com/track/{id}"));
        let page_url = format!("https://open.spotify.com/track/{id}");
        let oembed_fut = self.get_json::<SpotifyOEmbed>(
            self.client
                .get("https://open.spotify.com/oembed")
                .query(&[("url", track_url.as_str())]),
            "Spotify oEmbed",
            true,
        );
        let html_fut = self.fetch_spotify_html(&page_url);
        let (oembed_res, html_meta) = tokio::join!(oembed_fut, html_fut);

        match oembed_res {
            Ok(body) => {
                let mut title = clean_title(&body.title);
                let mut performer = non_empty_str(body.author_name);
                let mut thumbnail_url = non_empty_str(body.thumbnail_url);
                let mut album = None;
                let mut duration_secs = None;
                if let Some(html) = html_meta {
                    if title.is_empty() {
                        title = html.title;
                    }
                    if performer.is_none() {
                        performer = html.performer;
                    }
                    album = html.album;
                    duration_secs = html.duration_secs;
                    if thumbnail_url.is_none() {
                        thumbnail_url = html.thumbnail_url;
                    }
                }
                if title.is_empty() {
                    return Err(DownloadError::NotFound);
                }
                Ok(TrackMeta {
                    title,
                    performer,
                    album,
                    duration_secs,
                    thumbnail_url,
                    genres: Vec::new(),
                })
            }
            Err(err) => {
                if let Some(html) = html_meta
                    && !html.title.is_empty()
                {
                    return Ok(html);
                }
                Err(err)
            }
        }
    }

    async fn fetch_spotify_html(&self, url: &str) -> Option<TrackMeta> {
        let response = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = crate::http::read_bounded(response, 512 * 1024).await.ok()?;
        let html = String::from_utf8_lossy(&bytes);
        Some(parse_spotify_html(&html))
    }

    async fn apple_track(&self, id: &str) -> Result<TrackMeta, DownloadError> {
        let body: ItunesResponse = self
            .get_json(
                self.client.get("https://itunes.apple.com/lookup").query(&[
                    ("id", id),
                    ("entity", "song"),
                    ("country", "us"),
                ]),
                "iTunes",
                true,
            )
            .await?;
        let Some(track) = body.results.into_iter().next() else {
            return Err(DownloadError::NotFound);
        };
        let Some(title) = track.track_name else {
            return Err(DownloadError::NotFound);
        };
        Ok(TrackMeta {
            title,
            performer: track.artist_name,
            album: track.collection_name,
            duration_secs: track
                .track_time_millis
                .and_then(|millis| u32::try_from(millis / 1000).ok()),
            thumbnail_url: track.artwork_url100.map(upgrade_artwork),
            genres: Vec::new(),
        })
    }

    async fn deezer_track(&self, id: &str) -> Result<TrackMeta, DownloadError> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DownloadError::Unsupported(
                "invalid Deezer track id".to_owned(),
            ));
        }
        let track: DeezerTrack = self
            .get_json(
                self.client
                    .get(format!("https://api.deezer.com/track/{id}")),
                "deezer",
                true,
            )
            .await?;
        check_deezer_error(track.error.as_ref())?;
        if track.title.trim().is_empty() {
            return Err(DownloadError::NotFound);
        }
        let performer = track
            .artist
            .and_then(|artist| non_empty_str(Some(artist.name)));
        let album_info = track.album;
        let album = album_info
            .as_ref()
            .and_then(|album| non_empty_str(album.title.clone()));
        let thumbnail_url = album_info
            .and_then(|album| {
                non_empty_str(album.cover_xl).or_else(|| non_empty_str(album.cover_big))
            })
            .or_else(|| non_empty_str(track.cover_xl));
        Ok(TrackMeta {
            title: track.title,
            performer,
            album,
            duration_secs: track.duration,
            thumbnail_url,
            genres: Vec::new(),
        })
    }

    /// Public Deezer search API (no auth). Results carry enough metadata to
    /// display inline; the audio itself is still matched on YouTube via the
    /// search query, exactly like single Spotify/Deezer track links.
    pub async fn deezer_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 20).to_string();
        let page: DeezerTrackList = self
            .get_json(
                self.client
                    .get("https://api.deezer.com/search")
                    .query(&[("q", query), ("limit", limit.as_str())]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(page.error.as_ref())?;
        Ok(deezer_results_from_page(page))
    }

    /// Public Deezer album search (no auth). Used by `/alb <name>`.
    pub async fn deezer_album_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumSearchResult>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 10).to_string();
        let page: DeezerAlbumList = self
            .get_json(
                self.client
                    .get("https://api.deezer.com/search/album")
                    .query(&[("q", query), ("limit", limit.as_str())]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(page.error.as_ref())?;
        Ok(deezer_albums_from_page(page))
    }

    /// Public Deezer playlist search (no auth). Used by `/playlist <name>`;
    /// Apple Music playlist URLs continue to resolve through the album path.
    pub async fn deezer_playlist_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumSearchResult>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 10).to_string();
        let page: DeezerPlaylistList = self
            .get_json(
                self.client
                    .get("https://api.deezer.com/search/playlist")
                    .query(&[("q", query), ("limit", limit.as_str())]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(page.error.as_ref())?;
        Ok(deezer_playlists_from_page(page))
    }

    /// Resolve real artwork for a Last.fm chart row. Last.fm frequently returns
    /// its grey-star placeholder for top tracks/artists, so the Deezer public
    /// catalog is used as a fallback. Returns the largest available image URL.
    pub async fn deezer_artwork(
        &self,
        kind: ArtworkKind,
        query: &str,
    ) -> Result<Option<String>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let endpoint = match kind {
            ArtworkKind::Track => "https://api.deezer.com/search",
            ArtworkKind::Album => "https://api.deezer.com/search/album",
            ArtworkKind::Artist => "https://api.deezer.com/search/artist",
        };
        let page: DeezerArtworkPage = self
            .get_json(
                self.client
                    .get(endpoint)
                    .query(&[("q", query), ("limit", "1")]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(page.error.as_ref())?;
        Ok(artwork_from_page(kind, page))
    }

    /// Public iTunes Search API, `entity=album` (no auth). Used by `/alb <name>`;
    /// chosen collections resolve through the same lookup path as Apple Music
    /// album links.
    pub async fn apple_album_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AlbumSearchResult>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 10).to_string();
        let body: ItunesResponse = self
            .get_json(
                self.client.get("https://itunes.apple.com/search").query(&[
                    ("term", query),
                    ("entity", "album"),
                    ("country", "US"),
                    ("limit", limit.as_str()),
                ]),
                "apple",
                false,
            )
            .await?;
        Ok(apple_albums_from_response(body))
    }

    /// Public iTunes Search API (no auth), used only when the user opted into
    /// album/genre tags and the source had no genre of its own. Picks a song
    /// within ±15 s of the candidate duration when duration is known; otherwise
    /// takes the first track with a genre. Returns (genre, album).
    pub async fn itunes_tags(
        &self,
        query: &str,
        duration_secs: Option<u32>,
    ) -> Result<Option<(String, Option<String>)>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let body: ItunesResponse = self
            .get_json(
                self.client.get("https://itunes.apple.com/search").query(&[
                    ("term", query),
                    ("entity", "song"),
                    ("country", "US"),
                    ("limit", "3"),
                ]),
                "apple",
                false,
            )
            .await?;
        for track in body.results {
            if track.wrapper_type.as_deref() != Some("track") {
                continue;
            }
            let Some(genre) = track
                .primary_genre_name
                .as_deref()
                .map(str::trim)
                .filter(|genre| !genre.is_empty())
            else {
                continue;
            };
            match duration_secs {
                None => return Ok(Some((genre.to_owned(), track.collection_name))),
                Some(wanted) => {
                    let distance = track
                        .track_time_millis
                        .map(|ms| (ms / 1000).abs_diff(u64::from(wanted)))
                        .unwrap_or(u64::MAX);
                    if distance <= 15 {
                        return Ok(Some((genre.to_owned(), track.collection_name)));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn deezer_album(&self, album: &AlbumRef, limit: usize) -> Result<Album, DownloadError> {
        let id = album_id_from_url(album.url.as_deref(), "deezer.com", &["album", "playlist"])
            .ok_or_else(|| DownloadError::Unsupported("invalid Deezer album URL".to_owned()))?;
        let endpoint = if album
            .url
            .as_deref()
            .is_some_and(|url| url.contains("/playlist/"))
        {
            "playlist"
        } else {
            "album"
        };
        let body: DeezerAlbum = self
            .get_json(
                self.client
                    .get(format!("https://api.deezer.com/{endpoint}/{id}")),
                "deezer",
                true,
            )
            .await?;
        check_deezer_error(body.error.as_ref())?;
        check_deezer_error(body.tracks.error.as_ref())?;

        if endpoint == "album" && !body.title.trim().is_empty() {
            self.cache_album_facts(
                &id,
                AlbumFacts {
                    artist: body
                        .artist
                        .map(|artist| artist.name)
                        .filter(|name| !name.trim().is_empty()),
                    release_year: body.release_date.as_deref().and_then(deezer_year),
                    label: body.label.filter(|label| !label.trim().is_empty()),
                    genres: body
                        .genres
                        .map(DeezerGenreList::into_names)
                        .unwrap_or_default(),
                },
            )
            .await;
        }

        let cover = non_empty_str(body.cover_xl).or_else(|| non_empty_str(body.cover_big));
        let album_name = body.title;
        let mut tracks = Vec::new();
        for track in body.tracks.data.into_iter().take(limit) {
            let meta = TrackMeta {
                title: track.title,
                performer: track.artist.map(|artist| artist.name),
                album: Some(album_name.clone()),
                duration_secs: track.duration,
                thumbnail_url: cover.clone(),
                genres: Vec::new(),
            };
            let track_id = track.id.to_string();
            tracks.push(external_request(Provider::Deezer, &track_id, meta));
        }
        if tracks.is_empty() {
            return Err(DownloadError::NotFound);
        }
        Ok(Album {
            title: album_name,
            provider: Provider::Deezer,
            tracks,
            source_url: album.url.clone(),
        })
    }

    /// Catalog facts from Deezer's anonymous `/album/{id}` endpoint (no API
    /// key). `None` for playlists — they carry no label/genre data — and for
    /// unknown ids, which Deezer answers with a 200 and no title.
    pub async fn deezer_album_facts(
        &self,
        source_url: Option<&str>,
    ) -> Result<Option<AlbumFacts>, DownloadError> {
        let Some(id) = album_id_from_url(source_url, "deezer.com", &["album"]) else {
            return Ok(None);
        };
        if let Some(cached) = self.cached_album_facts(&id).await {
            return Ok(Some(cached));
        }
        let body: DeezerAlbumDetail = self
            .get_json(
                self.client
                    .get(format!("https://api.deezer.com/album/{id}")),
                "deezer",
                true,
            )
            .await?;
        check_deezer_error(body.error.as_ref())?;
        if body.title.trim().is_empty() {
            return Ok(None);
        }
        let facts = AlbumFacts {
            artist: body
                .artist
                .map(|artist| artist.name)
                .filter(|name| !name.trim().is_empty()),
            release_year: body.release_date.as_deref().and_then(deezer_year),
            label: body.label.filter(|label| !label.trim().is_empty()),
            genres: body
                .genres
                .map(DeezerGenreList::into_names)
                .unwrap_or_default(),
        };
        self.cache_album_facts(&id, facts.clone()).await;
        Ok(Some(facts))
    }

    /// Top tracks of an artist by name, for `/artist <name>`. Deezer's
    /// anonymous `/artist/{id}/top` needs no key; `None` when the catalog
    /// does not know the artist.
    pub async fn artist_top(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Option<Vec<SearchResult>>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let search: DeezerArtistSearchPage = self
            .get_json(
                self.client
                    .get("https://api.deezer.com/search/artist")
                    .query(&[("q", query), ("limit", "1")]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(search.error.as_ref())?;
        let Some(artist) = search.data.into_iter().next() else {
            return Ok(None);
        };
        let limit_str = limit.clamp(1, 50).to_string();
        let top: DeezerTrackList = self
            .get_json(
                self.client
                    .get(format!("https://api.deezer.com/artist/{}/top", artist.id))
                    .query(&[("limit", limit_str.as_str())]),
                "deezer",
                false,
            )
            .await?;
        // Deezer can answer 200 with an error envelope. That is an outage, not
        // "this artist has no top tracks" (which callers render as "none").
        check_deezer_error(top.error.as_ref())?;
        let results = deezer_results_from_page(top);
        Ok((!results.is_empty()).then_some(results))
    }

    /// Up to `limit` tracks from Deezer related artists, interleaved round-robin.
    pub async fn deezer_similar_tracks(
        &self,
        artist: &str,
        exclude_title: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        let artist = artist.trim();
        if artist.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let search: DeezerArtistSearchPage = self
            .get_json(
                self.client
                    .get("https://api.deezer.com/search/artist")
                    .query(&[("q", artist), ("limit", "1")]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(search.error.as_ref())?;
        let Some(seed) = search.data.into_iter().next() else {
            return Ok(Vec::new());
        };
        let related: DeezerArtistSearchPage = self
            .get_json(
                self.client
                    .get(format!("https://api.deezer.com/artist/{}/related", seed.id))
                    .query(&[("limit", "6")]),
                "deezer",
                false,
            )
            .await?;
        check_deezer_error(related.error.as_ref())?;
        if related.data.is_empty() {
            return Ok(Vec::new());
        }

        let mut joins = tokio::task::JoinSet::new();
        for (idx, rel) in related.data.into_iter().take(6).enumerate() {
            let resolver = self.clone();
            joins.spawn(async move {
                let top = resolver
                    .get_json::<DeezerTrackList>(
                        resolver
                            .client
                            .get(format!("https://api.deezer.com/artist/{}/top", rel.id))
                            .query(&[("limit", "3")]),
                        "deezer",
                        false,
                    )
                    .await
                    .ok()
                    .filter(|page| page.error.is_none())
                    .map(deezer_results_from_page)
                    .unwrap_or_default();
                (idx, top)
            });
        }

        let mut buckets: Vec<(usize, Vec<SearchResult>)> = Vec::new();
        while let Some(joined) = joins.join_next().await {
            if let Ok(item) = joined {
                buckets.push(item);
            }
        }
        buckets.sort_by_key(|(idx, _)| *idx);

        let exclude_lc = exclude_title.trim().to_lowercase();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(limit);
        let max_depth = buckets.iter().map(|(_, v)| v.len()).max().unwrap_or(0);
        for round in 0..max_depth {
            for (_, bucket) in &buckets {
                let Some(track) = bucket.get(round) else {
                    continue;
                };
                if !exclude_lc.is_empty() && track.meta.title.trim().to_lowercase() == exclude_lc {
                    continue;
                }
                let dedup = format!(
                    "{}:{}",
                    track
                        .meta
                        .performer
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_lowercase(),
                    track.meta.title.trim().to_lowercase()
                );
                if seen.insert(dedup) {
                    out.push(track.clone());
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    async fn apple_album(&self, album: &AlbumRef, limit: usize) -> Result<Album, DownloadError> {
        if limit == 0 {
            return Err(DownloadError::NotFound);
        }
        let id = album_id_from_url(album.url.as_deref(), "music.apple.com", &["album"])
            .or_else(|| album_id_from_url(album.url.as_deref(), "itunes.apple.com", &["album"]))
            .ok_or_else(|| {
                DownloadError::Unsupported("invalid Apple Music album URL".to_owned())
            })?;
        let body: ItunesResponse = self
            .get_json(
                self.client.get("https://itunes.apple.com/lookup").query(&[
                    ("id", id.as_str()),
                    ("entity", "song"),
                    ("country", "us"),
                    ("limit", "200"),
                ]),
                "apple",
                true,
            )
            .await?;
        let mut title = album
            .title
            .clone()
            .unwrap_or_else(|| "Apple Music album".to_owned());
        let mut tracks = Vec::new();
        for track in body
            .results
            .into_iter()
            .filter(|item| item.wrapper_type.as_deref() == Some("track"))
        {
            let (Some(track_name), Some(track_id)) = (track.track_name, track.track_id) else {
                continue;
            };
            if let Some(collection) = track.collection_name.as_ref() {
                title = collection.clone();
            }
            let meta = TrackMeta {
                title: track_name,
                performer: track.artist_name,
                album: track.collection_name,
                duration_secs: track
                    .track_time_millis
                    .and_then(|millis| u32::try_from(millis / 1000).ok()),
                thumbnail_url: track.artwork_url100.map(upgrade_artwork),
                genres: Vec::new(),
            };
            tracks.push(external_request(
                Provider::AppleMusic,
                &track_id.to_string(),
                meta,
            ));
            if tracks.len() >= limit {
                break;
            }
        }
        if tracks.is_empty() {
            return Err(DownloadError::NotFound);
        }
        Ok(Album {
            title,
            provider: Provider::AppleMusic,
            tracks,
            source_url: album.url.clone(),
        })
    }
}

fn external_request(provider: Provider, id: &str, meta: TrackMeta) -> TrackRequest {
    let source_url = match provider {
        Provider::Spotify => format!("https://open.spotify.com/track/{id}"),
        Provider::AppleMusic => format!("https://music.apple.com/song/{id}"),
        Provider::Deezer => format!("https://www.deezer.com/track/{id}"),
        _ => String::new(),
    };
    let target = DownloadTarget::Search(meta.search_query());
    TrackRequest {
        key: TrackKey::new(format!("{}:track:{id}", provider.as_str())),
        provider,
        source_url: Some(source_url),
        meta: Some(meta),
        target,
    }
}

fn external_id(request: &TrackRequest) -> Result<&str, DownloadError> {
    let prefix = format!("{}:track:", request.provider.as_str());
    request
        .key
        .as_str()
        .strip_prefix(&prefix)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| DownloadError::Internal("cannot determine external track id".to_owned()))
}

fn clean_title(title: &str) -> String {
    let title = title.trim();
    // Spotify oEmbed sometimes returns "Song - song by Artist".
    title
        .split(" - song by ")
        .next()
        .unwrap_or(title)
        .trim()
        .to_owned()
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';')
            && semi <= 12
        {
            let entity = &after[1..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[amp + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len()
            && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'<')
        {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' {
            break;
        }
        if bytes[i] != b'=' {
            if i == name_start {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let val = &tag[val_start..i];
            if i < bytes.len() {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            &tag[val_start..i]
        };
        if name.eq_ignore_ascii_case(attr_name) {
            return Some(decode_html_entities(value));
        }
    }
    None
}

fn find_meta_tag_end(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut quote: Option<u8> = None;
    for (idx, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx + 1),
            None => {}
        }
    }
    None
}

fn parse_spotify_page_title(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    let without_suffix = trimmed
        .strip_suffix("| Spotify")
        .or_else(|| trimmed.strip_suffix("| spotify"))
        .unwrap_or(trimmed)
        .trim();
    for sep in [" - song and lyrics by ", " - song by "] {
        if let Some((title, artist)) = without_suffix.split_once(sep) {
            return (
                non_empty_str(Some(title.to_owned())),
                non_empty_str(Some(artist.to_owned())),
            );
        }
    }
    (non_empty_str(Some(without_suffix.to_owned())), None)
}

fn parse_spotify_html(html: &str) -> TrackMeta {
    let mut og_title: Option<String> = None;
    let mut musician: Option<String> = None;
    let mut og_description: Option<String> = None;
    let mut duration_secs: Option<u32> = None;
    let mut og_image: Option<String> = None;

    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let next_byte = html.as_bytes().get(start + 5).copied();
        if !matches!(next_byte, Some(b' ' | b'\t' | b'\r' | b'\n')) {
            pos = start + 5;
            continue;
        }
        let Some(tag_len) = find_meta_tag_end(&html[start..]) else {
            break;
        };
        let tag = &html[start..start + tag_len];
        let key = parse_html_attr(tag, "property")
            .or_else(|| parse_html_attr(tag, "name"))
            .map(|k| k.trim().to_ascii_lowercase());
        if let (Some(key), Some(content)) = (key, parse_html_attr(tag, "content")) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                match key.as_str() {
                    "og:title" if og_title.is_none() => og_title = Some(trimmed.to_owned()),
                    "music:musician_description" if musician.is_none() => {
                        musician = Some(trimmed.to_owned())
                    }
                    "og:description" if og_description.is_none() => {
                        og_description = Some(trimmed.to_owned())
                    }
                    "music:duration" if duration_secs.is_none() => {
                        duration_secs = trimmed.parse::<u32>().ok().filter(|&d| d > 0);
                    }
                    "og:image" if og_image.is_none() => og_image = Some(trimmed.to_owned()),
                    _ => {}
                }
            }
        }
        pos = start + tag_len;
    }

    let (page_title, page_artist) = lower
        .find("<title")
        .and_then(|start| {
            let open_end = html[start..].find('>')? + start + 1;
            let close = lower[open_end..].find("</title>")? + open_end;
            let decoded = decode_html_entities(&html[open_end..close]);
            Some(parse_spotify_page_title(&decoded))
        })
        .unwrap_or((None, None));

    let (desc_artist, desc_album) = og_description
        .as_deref()
        .map(|desc| {
            let parts: Vec<&str> = desc.split(" · ").map(str::trim).collect();
            if parts.len() >= 2 && !parts[0].starts_with("Listen to ") {
                let artist = non_empty_str(Some(parts[0].to_owned()));
                let album = if parts.len() >= 3 && !matches!(parts[1], "Song" | "Single" | "EP") {
                    non_empty_str(Some(parts[1].to_owned()))
                } else {
                    None
                };
                (artist, album)
            } else {
                (None, None)
            }
        })
        .unwrap_or((None, None));

    let title = og_title
        .map(|t| clean_title(&t))
        .filter(|t| !t.is_empty())
        .or(page_title)
        .unwrap_or_default();
    let performer = musician.or(desc_artist).or(page_artist);

    TrackMeta {
        title,
        performer,
        album: desc_album,
        duration_secs,
        thumbnail_url: og_image,
        genres: Vec::new(),
    }
}

fn upgrade_artwork(url: String) -> String {
    url.replace("100x100bb", "600x600bb")
}

fn non_empty_str(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn check_deezer_error(err: Option<&serde_json::Value>) -> Result<(), DownloadError> {
    let Some(err) = err else {
        return Ok(());
    };
    if err.get("code").and_then(|v| v.as_u64()) == Some(800) {
        return Err(DownloadError::NotFound);
    }
    let msg = err
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("deezer error");
    Err(DownloadError::SourceUnavailable(format!("deezer: {msg}")))
}

fn album_id_from_url(url: Option<&str>, host: &str, kinds: &[&str]) -> Option<String> {
    let url = Url::parse(url?).ok()?;
    let actual_host = url.host_str()?;
    let matches_host = actual_host == host
        || actual_host
            .strip_suffix(host)
            .is_some_and(|prefix| prefix.ends_with('.'));
    if !matches_host {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let index = segments.iter().position(|part| kinds.contains(part))?;
    segments
        .iter()
        .skip(index + 1)
        .rev()
        .find(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
        .map(|id| (*id).to_owned())
}

fn deezer_playlists_from_page(page: DeezerPlaylistList) -> Vec<AlbumSearchResult> {
    page.data
        .into_iter()
        .filter(|item| !item.title.trim().is_empty())
        .map(|item| AlbumSearchResult {
            provider: Provider::Deezer,
            url: item
                .link
                .unwrap_or_else(|| format!("https://www.deezer.com/playlist/{}", item.id)),
            title: item.title,
            artist: item
                .creator
                .and_then(|c| c.name)
                .or(item.creator_name)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            track_count: item.nb_tracks,
        })
        .collect()
}

fn deezer_albums_from_page(page: DeezerAlbumList) -> Vec<AlbumSearchResult> {
    let mut results = Vec::with_capacity(page.data.len());
    for item in page.data {
        let title = item.title.trim().to_owned();
        if title.is_empty() {
            continue;
        }
        results.push(AlbumSearchResult {
            provider: Provider::Deezer,
            url: format!("https://www.deezer.com/album/{}", item.id),
            title,
            artist: item.artist.map(|artist| artist.name),
            track_count: item.nb_tracks,
        });
    }
    results
}

fn apple_albums_from_response(body: ItunesResponse) -> Vec<AlbumSearchResult> {
    let mut results = Vec::with_capacity(body.results.len());
    for track in body.results {
        if track.wrapper_type.as_deref() != Some("collection") {
            continue;
        }
        let (Some(collection_id), Some(title)) = (track.collection_id, track.collection_name)
        else {
            continue;
        };
        let title = title.trim().to_owned();
        if title.is_empty() {
            continue;
        }
        results.push(AlbumSearchResult {
            provider: Provider::AppleMusic,
            url: format!("https://music.apple.com/us/album/{collection_id}"),
            title,
            artist: track.artist_name,
            track_count: track.track_count,
        });
    }
    results
}

fn deezer_results_from_page(page: DeezerTrackList) -> Vec<SearchResult> {
    let mut results = Vec::with_capacity(page.data.len());
    for track in page.data {
        let title = track.title.trim().to_owned();
        if title.is_empty() {
            continue;
        }
        let performer = track.artist.map(|artist| artist.name);
        let album_info = track.album;
        let album = album_info.as_ref().and_then(|album| album.title.clone());
        let thumbnail_url = album_info
            .and_then(|album| {
                non_empty_str(album.cover_xl).or_else(|| non_empty_str(album.cover_big))
            })
            .or_else(|| non_empty_str(track.cover_xl));
        let meta = TrackMeta {
            title,
            performer,
            album,
            duration_secs: track.duration,
            thumbnail_url,
            genres: Vec::new(),
        };
        let id = track.id.to_string();
        let source_url = format!("https://www.deezer.com/track/{id}");
        let target = DownloadTarget::Search(meta.search_query());
        results.push(SearchResult {
            key: TrackKey::new(format!("deezer:track:{id}")),
            provider: Provider::Deezer,
            source_url,
            meta,
            target,
        });
    }
    results
}

/// Pull the largest artwork URL out of a Deezer search response. Kept pure so
/// the three response shapes can be unit-tested without network access.
fn artwork_from_page(kind: ArtworkKind, page: DeezerArtworkPage) -> Option<String> {
    let first = page.data.into_iter().next()?;
    match kind {
        ArtworkKind::Track => first.album.and_then(|album| {
            non_empty_str(album.cover_xl)
                .or_else(|| non_empty_str(album.cover_big))
                .or_else(|| non_empty_str(album.cover_medium))
        }),
        ArtworkKind::Album => non_empty_str(first.cover_xl)
            .or_else(|| non_empty_str(first.cover_big))
            .or_else(|| non_empty_str(first.cover_medium)),
        ArtworkKind::Artist => non_empty_str(first.picture_xl)
            .or_else(|| non_empty_str(first.picture_big))
            .or_else(|| non_empty_str(first.picture_medium)),
    }
}

/// Track/album lookups by id: a 404 means the requested item is gone.
/// Never use `error`'s Display — reqwest embeds the full URL (with API keys).
fn map_reqwest(error: reqwest::Error) -> DownloadError {
    match error.status() {
        Some(reqwest::StatusCode::NOT_FOUND) => DownloadError::NotFound,
        Some(status) => {
            DownloadError::SourceUnavailable(format!("metadata request failed: {status}"))
        }
        None => {
            DownloadError::SourceUnavailable("metadata request failed: network error".to_owned())
        }
    }
}

#[derive(Debug, Deserialize)]
struct SpotifyOEmbed {
    title: String,
    #[serde(default)]
    author_name: Option<String>,
    #[serde(default)]
    thumbnail_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ItunesResponse {
    #[serde(default)]
    results: Vec<ItunesTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItunesTrack {
    #[serde(default)]
    wrapper_type: Option<String>,
    #[serde(default)]
    track_id: Option<u64>,
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    collection_name: Option<String>,
    #[serde(default)]
    track_time_millis: Option<u64>,
    #[serde(default)]
    artwork_url100: Option<String>,
    #[serde(default)]
    primary_genre_name: Option<String>,
    #[serde(default)]
    collection_id: Option<u64>,
    #[serde(default)]
    track_count: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct DeezerArtist {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize, Default)]
struct DeezerArtistSearchPage {
    #[serde(default)]
    data: Vec<DeezerArtist>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct DeezerAlbumInfo {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    cover_big: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeezerTrack {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    duration: Option<u32>,
    #[serde(default)]
    artist: Option<DeezerArtist>,
    #[serde(default)]
    album: Option<DeezerAlbumInfo>,
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
struct DeezerTrackList {
    #[serde(default)]
    data: Vec<DeezerTrack>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct DeezerAlbumList {
    #[serde(default)]
    data: Vec<DeezerAlbumItem>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct DeezerAlbumItem {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    nb_tracks: Option<u32>,
    #[serde(default)]
    artist: Option<DeezerArtist>,
}

#[derive(Debug, Deserialize)]
struct DeezerPlaylistList {
    #[serde(default)]
    data: Vec<DeezerPlaylistItem>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct DeezerNamed {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeezerPlaylistItem {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    nb_tracks: Option<u32>,
    #[serde(default)]
    creator: Option<DeezerNamed>,
    #[serde(default)]
    creator_name: Option<String>,
    #[serde(default)]
    link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeezerAlbum {
    #[serde(default)]
    title: String,
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    cover_big: Option<String>,
    #[serde(default)]
    artist: Option<DeezerArtist>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    genres: Option<DeezerGenreList>,
    #[serde(default)]
    tracks: DeezerTrackList,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
struct DeezerArtworkPage {
    #[serde(default)]
    data: Vec<DeezerArtworkItem>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
struct DeezerArtworkItem {
    #[serde(default)]
    album: Option<DeezerArtworkAlbum>,
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    cover_big: Option<String>,
    #[serde(default)]
    cover_medium: Option<String>,
    #[serde(default)]
    picture_xl: Option<String>,
    #[serde(default)]
    picture_big: Option<String>,
    #[serde(default)]
    picture_medium: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct DeezerArtworkAlbum {
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    cover_big: Option<String>,
    #[serde(default)]
    cover_medium: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeezerAlbumDetail {
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: Option<DeezerArtist>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    genres: Option<DeezerGenreList>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
struct DeezerGenreList {
    #[serde(default)]
    data: Vec<DeezerGenre>,
}

#[derive(Debug, Deserialize)]
struct DeezerGenre {
    #[serde(default)]
    name: Option<String>,
}

impl DeezerGenreList {
    fn into_names(self) -> Vec<String> {
        self.data
            .into_iter()
            .filter_map(|genre| genre.name)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect()
    }
}

/// Deezer dates arrive as "31-05-2018"; the caption wants just the year.
fn deezer_year(date: &str) -> Option<String> {
    date.split('-')
        .rev()
        .find(|part| part.len() == 4 && part.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deezer_album_facts() {
        let json = r#"{"title":"Night Drive","artist":{"id":13,"name":"Testo"},
            "release_date":"31-05-2018","label":"Star Records",
            "genres":{"data":[{"name":"Rock"},{"name":"Pop"},{"name":"  "}]}}"#;
        let detail: DeezerAlbumDetail = serde_json::from_str(json).expect("json");
        assert_eq!(detail.title, "Night Drive");
        assert_eq!(
            detail.artist.map(|artist| artist.name).as_deref(),
            Some("Testo")
        );
        assert_eq!(
            deezer_year(detail.release_date.as_deref().unwrap()).as_deref(),
            Some("2018")
        );
        assert_eq!(
            detail
                .genres
                .map(DeezerGenreList::into_names)
                .unwrap_or_default(),
            vec!["Rock".to_owned(), "Pop".to_owned()]
        );
        // Deezer's "record not found" answer is a 200 with no title.
        let missing: DeezerAlbumDetail =
            serde_json::from_str(r#"{"error":{"type":"DataException"}}"#).expect("json");
        assert!(missing.title.trim().is_empty());
    }

    #[test]
    fn parses_deezer_playlist_search_page() {
        let json = r#"{"data":[
            {"id":42,"title":"Night Drive","nb_tracks":17,"creator_name":"DJ Test",
             "link":"https://www.deezer.com/playlist/42"},
            {"id":43,"title":"   ","nb_tracks":1,"creator_name":null,"link":null}
        ]}"#;
        let page: DeezerPlaylistList = serde_json::from_str(json).expect("json");
        let items = deezer_playlists_from_page(page);
        assert_eq!(items.len(), 1, "blank titles are skipped");
        assert_eq!(items[0].title, "Night Drive");
        assert_eq!(items[0].track_count, Some(17));
        assert_eq!(items[0].artist.as_deref(), Some("DJ Test"));
        assert_eq!(items[0].url, "https://www.deezer.com/playlist/42");
    }

    #[test]
    fn parses_deezer_search_page() {
        // Shape captured from GET https://api.deezer.com/search?q=...&limit=2
        let json = r#"{
            "data": [
                {
                    "id": 1900001,
                    "title": "Metallica",
                    "link": "https://www.deezer.com/track/1900001",
                    "duration": 331,
                    "artist": { "id": 119, "name": "Metallica" },
                    "album": { "id": 256250622, "title": "Master Of Puppets",
                               "cover_medium": "https://x/250.jpg",
                               "cover_big": "https://x/500.jpg",
                               "cover_xl": "https://x/1000.jpg" }
                }
            ],
            "total": 1
        }"#;
        let page: DeezerTrackList = serde_json::from_str(json).expect("page");
        let results = deezer_results_from_page(page);
        assert_eq!(results.len(), 1);
        let track = &results[0];
        assert_eq!(track.key, TrackKey::new("deezer:track:1900001"));
        assert_eq!(track.provider, Provider::Deezer);
        assert_eq!(track.meta.performer.as_deref(), Some("Metallica"));
        assert_eq!(track.meta.title, "Metallica");
        assert_eq!(track.meta.duration_secs, Some(331));
        assert_eq!(track.meta.album.as_deref(), Some("Master Of Puppets"));
        assert_eq!(
            track.meta.thumbnail_url.as_deref(),
            Some("https://x/1000.jpg")
        );
        assert_eq!(
            track.target,
            DownloadTarget::Search("Metallica Metallica".to_owned())
        );
        assert_eq!(track.source_url, "https://www.deezer.com/track/1900001");
    }

    #[test]
    fn skips_empty_deezer_titles() {
        let json = r#"{ "data": [ { "id": 1, "title": "   " } ] }"#;
        let page: DeezerTrackList = serde_json::from_str(json).expect("page");
        assert!(deezer_results_from_page(page).is_empty());
    }

    #[test]
    fn strips_spotify_suffix() {
        assert_eq!(clean_title("Song - song by Artist"), "Song");
        assert_eq!(clean_title("Plain"), "Plain");
    }

    #[test]
    fn upgrades_artwork() {
        assert_eq!(
            upgrade_artwork("https://x/100x100bb.jpg".into()),
            "https://x/600x600bb.jpg"
        );
    }

    #[test]
    fn extracts_largest_artwork_from_deezer_payloads() {
        let track: DeezerArtworkPage = serde_json::from_str(
            r#"{ "data": [{ "album": { "cover_big": "https://x/500.jpg", "cover_xl": "https://x/1000.jpg" } }] }"#,
        )
        .expect("track");
        assert_eq!(
            artwork_from_page(ArtworkKind::Track, track).as_deref(),
            Some("https://x/1000.jpg")
        );

        let album: DeezerArtworkPage =
            serde_json::from_str(r#"{ "data": [{ "cover_big": "https://x/500.jpg" }] }"#)
                .expect("album");
        assert_eq!(
            artwork_from_page(ArtworkKind::Album, album).as_deref(),
            Some("https://x/500.jpg")
        );

        let artist: DeezerArtworkPage =
            serde_json::from_str(r#"{ "data": [{ "picture_xl": "https://x/artist.jpg" }] }"#)
                .expect("artist");
        assert_eq!(
            artwork_from_page(ArtworkKind::Artist, artist).as_deref(),
            Some("https://x/artist.jpg")
        );

        // Medium tier is the last resort when xl/big are absent.
        let medium_json = r#"{
            "data": [{
                "album": { "cover_medium": "https://x/250.jpg" },
                "cover_medium": "https://x/album-250.jpg",
                "picture_medium": "https://x/artist-250.jpg"
            }]
        }"#;
        assert_eq!(
            artwork_from_page(
                ArtworkKind::Track,
                serde_json::from_str(medium_json).expect("medium")
            )
            .as_deref(),
            Some("https://x/250.jpg")
        );
        assert_eq!(
            artwork_from_page(
                ArtworkKind::Album,
                serde_json::from_str(medium_json).expect("medium")
            )
            .as_deref(),
            Some("https://x/album-250.jpg")
        );
        assert_eq!(
            artwork_from_page(
                ArtworkKind::Artist,
                serde_json::from_str(medium_json).expect("medium")
            )
            .as_deref(),
            Some("https://x/artist-250.jpg")
        );

        let empty: DeezerArtworkPage = serde_json::from_str(r#"{ "data": [] }"#).expect("empty");
        assert_eq!(artwork_from_page(ArtworkKind::Track, empty), None);
    }

    #[test]
    fn error_mapping_never_leaks_the_url() {
        let error = reqwest::Client::new()
            .get("http://[::1")
            .build()
            .expect_err("malformed URL");
        let message = map_reqwest(error).to_string();
        assert!(!message.contains("::1"), "{message}");
        assert!(!message.contains("http"), "{message}");
    }

    #[test]
    fn parses_deezer_album_search_page() {
        // Shape captured from GET https://api.deezer.com/search/album?q=...&limit=2
        let json = r#"{
            "data": [
                {
                    "id": 256250622,
                    "title": "Master Of Puppets",
                    "nb_tracks": 8,
                    "artist": { "id": 119, "name": "Metallica" }
                },
                { "id": 1, "title": "   " }
            ],
            "total": 1
        }"#;
        let page: DeezerAlbumList = serde_json::from_str(json).expect("page");
        let results = deezer_albums_from_page(page);
        assert_eq!(results.len(), 1);
        let album = &results[0];
        assert_eq!(album.provider, Provider::Deezer);
        assert_eq!(album.url, "https://www.deezer.com/album/256250622");
        assert_eq!(album.title, "Master Of Puppets");
        assert_eq!(album.artist.as_deref(), Some("Metallica"));
        assert_eq!(album.track_count, Some(8));
        assert_eq!(
            album.into_album_ref().url.as_deref(),
            Some("https://www.deezer.com/album/256250622")
        );
    }

    #[test]
    fn parses_apple_album_search_response() {
        // Shape captured from GET https://itunes.apple.com/search?term=...&entity=album
        let json = r#"{
            "resultCount": 2,
            "results": [
                {
                    "wrapperType": "collection",
                    "collectionId": 1440848697,
                    "collectionName": "Master Of Puppets",
                    "artistName": "Metallica",
                    "trackCount": 10,
                    "artworkUrl100": "https://x/100x100bb.jpg"
                },
                { "wrapperType": "track", "trackId": 1, "trackName": "Skipped" }
            ]
        }"#;
        let body: ItunesResponse = serde_json::from_str(json).expect("response");
        let results = apple_albums_from_response(body);
        assert_eq!(results.len(), 1);
        let album = &results[0];
        assert_eq!(album.provider, Provider::AppleMusic);
        assert_eq!(album.url, "https://music.apple.com/us/album/1440848697");
        assert_eq!(album.title, "Master Of Puppets");
        assert_eq!(album.artist.as_deref(), Some("Metallica"));
        assert_eq!(album.track_count, Some(10));
    }

    #[test]
    fn parses_album_id() {
        assert_eq!(
            album_id_from_url(
                Some("https://www.deezer.com/en/album/12345"),
                "deezer.com",
                &["album"]
            ),
            Some("12345".into())
        );
    }

    #[test]
    fn decodes_html_entities_handles_named_and_numeric() {
        assert_eq!(
            decode_html_entities("Alison&#x27;s Halo &amp; Friends &quot;Live&quot; &#39;98"),
            "Alison's Halo & Friends \"Live\" '98"
        );
        assert_eq!(decode_html_entities("Plain & unknown;"), "Plain & unknown;");
    }

    #[test]
    fn parses_spotify_html_extracts_artist_album_and_duration() {
        let html = r#"<!DOCTYPE html>
<html><head>
<title>Dozen - song and lyrics by Alison&#x27;s Halo | Spotify</title>
<meta property="og:title" content="Dozen" />
<meta property="og:description" content="Alison&#x27;s Halo · Eyedazzler · Song · 1998" />
<meta name="music:musician_description" content="Alison&#x27;s Halo" />
<meta property="music:duration" content="313" />
<meta content="https://i.scdn.co/image/cover123" property="og:image" />
</head></html>"#;
        let meta = parse_spotify_html(html);
        assert_eq!(meta.title, "Dozen");
        assert_eq!(meta.performer.as_deref(), Some("Alison's Halo"));
        assert_eq!(meta.album.as_deref(), Some("Eyedazzler"));
        assert_eq!(meta.duration_secs, Some(313));
        assert_eq!(
            meta.thumbnail_url.as_deref(),
            Some("https://i.scdn.co/image/cover123")
        );
    }

    #[test]
    fn parses_spotify_html_falls_back_to_title_and_description() {
        let html = r#"<html><head>
<title>Song Title - song by Some Band | Spotify</title>
<meta property="og:description" content="Some Band · Debut LP · Song · 2021" />
</head></html>"#;
        let meta = parse_spotify_html(html);
        assert_eq!(meta.title, "Song Title");
        assert_eq!(meta.performer.as_deref(), Some("Some Band"));
        assert_eq!(meta.album.as_deref(), Some("Debut LP"));
    }
}
