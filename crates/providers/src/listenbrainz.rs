//! Public ListenBrainz client (`api.listenbrainz.org/1/`), requiring no API key.
//!
//! Used for `/lb <nick>` ("now playing" / latest listen in inline empty-query
//! mode), `/profile`, and `/collage` when the user has connected a public
//! ListenBrainz username.

use common::domain::{Lang, TrackMeta};
use common::error::DownloadError;
use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::cmp::Reverse;
use std::time::Duration;

const API_BASE: &str = "https://api.listenbrainz.org/1/";
const MAX_BODY_BYTES: u64 = 512 * 1024;

/// Period accepted by `/profile`, `/collage`, `/genres`, `/history`, `/dynamics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsPeriod {
    Week,
    Month,
    ThreeMonths,
    SixMonths,
    Year,
    Overall,
}

impl StatsPeriod {
    /// Short token used inside Telegram callback data (`lf:*`, `gn:*`, `dyn:*`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Week => "7day",
            Self::Month => "1month",
            Self::ThreeMonths => "3month",
            Self::SixMonths => "6month",
            Self::Year => "12month",
            Self::Overall => "overall",
        }
    }

    /// Range parameter expected by ListenBrainz `/1/stats/user/...` endpoints.
    pub fn lb_range(self) -> &'static str {
        match self {
            Self::Week => "week",
            Self::Month => "month",
            Self::ThreeMonths => "quarter",
            Self::SixMonths => "half_yearly",
            Self::Year => "year",
            Self::Overall => "all_time",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "7day" | "7days" | "week" | "7d" => Some(Self::Week),
            "1month" | "1months" | "month" | "1m" => Some(Self::Month),
            "3month" | "3months" | "3m" | "quarter" => Some(Self::ThreeMonths),
            "6month" | "6months" | "6m" | "half_yearly" => Some(Self::SixMonths),
            "12month" | "12months" | "12m" | "year" | "1y" => Some(Self::Year),
            "overall" | "all" | "alltime" | "all_time" => Some(Self::Overall),
            _ => None,
        }
    }

    /// Cutoff for local Postgres queries; `None` means "all time".
    pub fn window_secs(self) -> Option<i64> {
        match self {
            Self::Week => Some(7 * 86_400),
            Self::Month => Some(30 * 86_400),
            Self::ThreeMonths => Some(90 * 86_400),
            Self::SixMonths => Some(180 * 86_400),
            Self::Year => Some(365 * 86_400),
            Self::Overall => None,
        }
    }

    pub fn label(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (
                Self::Week,
                Lang::En
                | Lang::Pl
                | Lang::De
                | Lang::Cn
                | Lang::Jp
                | Lang::Fr
                | Lang::Nl
                | Lang::Cz
                | Lang::Be,
            ) => "7 days",
            (Self::Week, Lang::Uk) => "7 днів",
            (
                Self::Month,
                Lang::En
                | Lang::Pl
                | Lang::De
                | Lang::Cn
                | Lang::Jp
                | Lang::Fr
                | Lang::Nl
                | Lang::Cz
                | Lang::Be,
            ) => "1 month",
            (Self::Month, Lang::Uk) => "1 місяць",
            (
                Self::ThreeMonths,
                Lang::En
                | Lang::Pl
                | Lang::De
                | Lang::Cn
                | Lang::Jp
                | Lang::Fr
                | Lang::Nl
                | Lang::Cz
                | Lang::Be,
            ) => "3 months",
            (Self::ThreeMonths, Lang::Uk) => "3 місяці",
            (
                Self::SixMonths,
                Lang::En
                | Lang::Pl
                | Lang::De
                | Lang::Cn
                | Lang::Jp
                | Lang::Fr
                | Lang::Nl
                | Lang::Cz
                | Lang::Be,
            ) => "6 months",
            (Self::SixMonths, Lang::Uk) => "6 місяців",
            (
                Self::Year,
                Lang::En
                | Lang::Pl
                | Lang::De
                | Lang::Cn
                | Lang::Jp
                | Lang::Fr
                | Lang::Nl
                | Lang::Cz
                | Lang::Be,
            ) => "12 months",
            (Self::Year, Lang::Uk) => "12 місяців",
            (
                Self::Overall,
                Lang::En
                | Lang::Pl
                | Lang::De
                | Lang::Cn
                | Lang::Jp
                | Lang::Fr
                | Lang::Nl
                | Lang::Cz
                | Lang::Be,
            ) => "all time",
            (Self::Overall, Lang::Uk) => "весь час",
        }
    }
}

/// Which chart to fetch for `/profile` and `/collage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsKind {
    Tracks,
    Albums,
    Artists,
}

impl StatsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tracks => "tracks",
            Self::Albums => "albums",
            Self::Artists => "artists",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "track" | "tracks" | "trek" | "треки" | "т" => Some(Self::Tracks),
            "album" | "albums" | "альбом" | "альбоми" | "а" => Some(Self::Albums),
            "artist" | "artists" | "виконавець" | "виконавці" | "в" => {
                Some(Self::Artists)
            }
            _ => None,
        }
    }
}

/// One row of a profile or collage chart. `secondary` is the artist for tracks/albums.
#[derive(Debug, Clone)]
pub struct ScrobbleItem {
    pub name: String,
    pub secondary: Option<String>,
    pub playcount: u64,
    pub image_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProfileSummary {
    pub name: String,
    pub playcount: u64,
    pub tracks: u64,
    pub albums: u64,
    pub artists: u64,
    pub country: Option<String>,
}

/// One recently/now playing track.
#[derive(Debug, Clone)]
pub struct NowPlaying {
    pub meta: TrackMeta,
    pub is_now_playing: bool,
    pub url: Option<String>,
}

#[derive(Clone)]
pub struct ListenBrainzClient {
    client: reqwest::Client,
}

impl ListenBrainzClient {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: crate::http::client(Duration::from_secs(8))?,
        })
    }

    fn endpoint(&self, segments: &[&str]) -> Result<reqwest::Url, DownloadError> {
        let mut url = reqwest::Url::parse(API_BASE)
            .map_err(|err| DownloadError::SourceUnavailable(format!("listenbrainz url: {err}")))?;
        {
            let mut path = url.path_segments_mut().map_err(|()| {
                DownloadError::SourceUnavailable("listenbrainz invalid base url".to_owned())
            })?;
            path.pop_if_empty();
            for seg in segments {
                path.push(seg);
            }
        }
        Ok(url)
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<Option<T>, DownloadError> {
        let url = self.endpoint(segments)?;
        let response = self
            .client
            .get(url)
            .query(query)
            .send()
            .await
            .map_err(map_reqwest)?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Err(DownloadError::NotFound);
        }
        if status == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(DownloadError::SourceUnavailable(format!(
                "listenbrainz request failed: {status}"
            )));
        }
        let bytes = crate::http::read_bounded(response, MAX_BODY_BYTES)
            .await
            .map_err(|_| {
                DownloadError::SourceUnavailable(
                    "listenbrainz response empty, oversized, or failed".to_owned(),
                )
            })?;
        if bytes.is_empty() {
            return Ok(None);
        }
        serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            DownloadError::SourceUnavailable(format!("listenbrainz invalid response: {error}"))
        })
    }

    /// Fetch the user's currently playing track, falling back to the most recent listen.
    pub async fn now_playing(&self, user: &str) -> Result<Option<NowPlaying>, DownloadError> {
        let user = user.trim();
        if user.is_empty() {
            return Err(DownloadError::NotFound);
        }
        if let Some(body) = self
            .get_json::<ListensResponse>(&["user", user, "playing-now"], &[])
            .await?
            && let Some(item) = parse_latest_listen(&body, true, user)
        {
            return Ok(Some(item));
        }
        let Some(body) = self
            .get_json::<ListensResponse>(&["user", user, "listens"], &[("count", "1")])
            .await?
        else {
            return Ok(None);
        };
        Ok(parse_latest_listen(&body, false, user))
    }

    /// All-time listen totals and distinct counts for a ListenBrainz user.
    pub async fn profile(&self, user: &str) -> Result<ProfileSummary, DownloadError> {
        let user = user.trim();
        if user.is_empty() {
            return Err(DownloadError::NotFound);
        }
        let p_count = ["user", user, "listen-count"];
        let p_rec = ["stats", "user", user, "recordings"];
        let p_rel = ["stats", "user", user, "releases"];
        let p_art = ["stats", "user", user, "artists"];
        let q_all = [("range", "all_time"), ("count", "1")];
        let (count_res, rec_res, rel_res, art_res) = tokio::join!(
            self.get_json::<ListenCountResponse>(&p_count, &[]),
            self.get_json::<StatsResponse>(&p_rec, &q_all),
            self.get_json::<StatsResponse>(&p_rel, &q_all),
            self.get_json::<StatsResponse>(&p_art, &q_all),
        );
        let playcount = count_res?.map(|r| r.payload.count).unwrap_or(0);
        let extract_stat = |label: &'static str,
                            res: Result<Option<StatsResponse>, DownloadError>,
                            pick: fn(&StatsPayload) -> Option<u64>|
         -> u64 {
            match res {
                Ok(Some(r)) => pick(&r.payload).unwrap_or(0),
                Ok(None) => 0,
                Err(DownloadError::NotFound) => 0,
                Err(err) => {
                    tracing::warn!(user, kind = label, error = %err, "listenbrainz stats fetch failed");
                    0
                }
            }
        };
        let tracks = extract_stat("recordings", rec_res, |p| p.total_recording_count);
        let albums = extract_stat("releases", rel_res, |p| p.total_release_count);
        let artists = extract_stat("artists", art_res, |p| p.total_artist_count);
        Ok(ProfileSummary {
            name: user.to_owned(),
            playcount,
            tracks,
            albums,
            artists,
            country: None,
        })
    }

    /// Top tracks / albums / artists for a user in the given period.
    pub async fn top_items(
        &self,
        user: &str,
        period: StatsPeriod,
        kind: StatsKind,
        limit: usize,
    ) -> Result<Vec<ScrobbleItem>, DownloadError> {
        let user = user.trim();
        if user.is_empty() {
            return Err(DownloadError::NotFound);
        }
        let endpoint = match kind {
            StatsKind::Tracks => "recordings",
            StatsKind::Albums => "releases",
            StatsKind::Artists => "artists",
        };
        let count = limit.clamp(1, 100).to_string();
        let Some(body) = self
            .get_json::<StatsResponse>(
                &["stats", "user", user, endpoint],
                &[("range", period.lb_range()), ("count", count.as_str())],
            )
            .await?
        else {
            return Ok(Vec::new());
        };
        let mut items = parse_top_items(kind, body.payload);
        items.sort_by_key(|item| Reverse(item.playcount));
        items.truncate(limit.clamp(1, 100));
        Ok(items)
    }
}

fn map_reqwest(error: reqwest::Error) -> DownloadError {
    match error.status() {
        Some(StatusCode::NOT_FOUND) => DownloadError::NotFound,
        Some(status) => {
            DownloadError::SourceUnavailable(format!("listenbrainz request failed: {status}"))
        }
        None => {
            DownloadError::SourceUnavailable("listenbrainz request failed: network error".into())
        }
    }
}

fn caa_cover_url(release_mbid: Option<&str>, caa_id: Option<&serde_json::Value>) -> Option<String> {
    let mbid = release_mbid.map(str::trim).filter(|s| {
        !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })?;
    let id = match caa_id? {
        serde_json::Value::Number(n) => n.as_u64().filter(|&v| v > 0)?.to_string(),
        serde_json::Value::String(s) => {
            s.trim().parse::<u64>().ok().filter(|&v| v > 0)?.to_string()
        }
        _ => return None,
    };
    Some(format!(
        "https://coverartarchive.org/release/{mbid}/{id}-500.jpg"
    ))
}

fn parse_latest_listen(
    body: &ListensResponse,
    from_playing_now: bool,
    user: &str,
) -> Option<NowPlaying> {
    let listen = body.payload.listens.first()?;
    let tm = &listen.track_metadata;
    let title = tm.track_name.as_deref()?.trim();
    if title.is_empty() {
        return None;
    }
    let performer = tm
        .artist_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let album = tm
        .release_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let duration_secs = tm
        .additional_info
        .as_ref()
        .and_then(|info| info.duration_ms)
        .and_then(|ms| u32::try_from(ms / 1000).ok())
        .filter(|&secs| secs > 0);
    let thumbnail_url = tm
        .mbid_mapping
        .as_ref()
        .and_then(|m| caa_cover_url(m.caa_release_mbid.as_deref(), m.caa_id.as_ref()))
        .or_else(|| {
            tm.additional_info
                .as_ref()
                .and_then(|i| caa_cover_url(i.caa_release_mbid.as_deref(), i.caa_id.as_ref()))
        });
    let mut profile_url = reqwest::Url::parse("https://listenbrainz.org/user/").ok()?;
    profile_url
        .path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push(user);
    Some(NowPlaying {
        meta: TrackMeta {
            title: title.to_owned(),
            performer,
            album,
            duration_secs,
            thumbnail_url,
            genres: Vec::new(),
        },
        is_now_playing: from_playing_now || listen.playing_now.unwrap_or(false),
        url: Some(profile_url.into()),
    })
}

fn parse_top_items(kind: StatsKind, payload: StatsPayload) -> Vec<ScrobbleItem> {
    match kind {
        StatsKind::Tracks => payload
            .recordings
            .into_iter()
            .filter_map(|row| {
                let name = row.track_name?.trim().to_owned();
                if name.is_empty() {
                    return None;
                }
                let secondary = row
                    .artist_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let image_url = caa_cover_url(row.caa_release_mbid.as_deref(), row.caa_id.as_ref());
                Some(ScrobbleItem {
                    name,
                    secondary,
                    playcount: row.listen_count.unwrap_or(0),
                    image_url,
                })
            })
            .collect(),
        StatsKind::Albums => payload
            .releases
            .into_iter()
            .filter_map(|row| {
                let name = row.release_name?.trim().to_owned();
                if name.is_empty() {
                    return None;
                }
                let secondary = row
                    .artist_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let image_url = caa_cover_url(row.caa_release_mbid.as_deref(), row.caa_id.as_ref());
                Some(ScrobbleItem {
                    name,
                    secondary,
                    playcount: row.listen_count.unwrap_or(0),
                    image_url,
                })
            })
            .collect(),
        StatsKind::Artists => payload
            .artists
            .into_iter()
            .filter_map(|row| {
                let name = row.artist_name?.trim().to_owned();
                if name.is_empty() {
                    return None;
                }
                Some(ScrobbleItem {
                    name,
                    secondary: None,
                    playcount: row.listen_count.unwrap_or(0),
                    image_url: None,
                })
            })
            .collect(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ListensResponse {
    #[serde(default)]
    payload: ListensPayload,
}

#[derive(Debug, Default, Deserialize)]
struct ListensPayload {
    #[serde(default)]
    listens: Vec<ListenItem>,
}

#[derive(Debug, Default, Deserialize)]
struct ListenItem {
    #[serde(default)]
    playing_now: Option<bool>,
    #[serde(default)]
    track_metadata: TrackMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct TrackMetadata {
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    release_name: Option<String>,
    #[serde(default)]
    additional_info: Option<AdditionalInfo>,
    #[serde(default)]
    mbid_mapping: Option<MbidMapping>,
}

#[derive(Debug, Default, Deserialize)]
struct AdditionalInfo {
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    caa_id: Option<serde_json::Value>,
    #[serde(default)]
    caa_release_mbid: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MbidMapping {
    #[serde(default)]
    caa_id: Option<serde_json::Value>,
    #[serde(default)]
    caa_release_mbid: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ListenCountResponse {
    #[serde(default)]
    payload: ListenCountPayload,
}

#[derive(Debug, Default, Deserialize)]
struct ListenCountPayload {
    #[serde(default)]
    count: u64,
}

#[derive(Debug, Default, Deserialize)]
struct StatsResponse {
    #[serde(default)]
    payload: StatsPayload,
}

#[derive(Debug, Default, Deserialize)]
struct StatsPayload {
    #[serde(default)]
    total_recording_count: Option<u64>,
    #[serde(default)]
    total_release_count: Option<u64>,
    #[serde(default)]
    total_artist_count: Option<u64>,
    #[serde(default)]
    recordings: Vec<StatRecording>,
    #[serde(default)]
    releases: Vec<StatRelease>,
    #[serde(default)]
    artists: Vec<StatArtist>,
}

#[derive(Debug, Default, Deserialize)]
struct StatRecording {
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    listen_count: Option<u64>,
    #[serde(default)]
    caa_id: Option<serde_json::Value>,
    #[serde(default)]
    caa_release_mbid: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StatRelease {
    #[serde(default)]
    release_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    listen_count: Option<u64>,
    #[serde(default)]
    caa_id: Option<serde_json::Value>,
    #[serde(default)]
    caa_release_mbid: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StatArtist {
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    listen_count: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_period_maps_ranges_and_parses_aliases() {
        assert_eq!(StatsPeriod::Week.lb_range(), "week");
        assert_eq!(StatsPeriod::ThreeMonths.lb_range(), "quarter");
        assert_eq!(StatsPeriod::SixMonths.lb_range(), "half_yearly");
        assert_eq!(StatsPeriod::Overall.lb_range(), "all_time");
        assert_eq!(StatsPeriod::parse("7d"), Some(StatsPeriod::Week));
        assert_eq!(
            StatsPeriod::parse("quarter"),
            Some(StatsPeriod::ThreeMonths)
        );
        assert_eq!(StatsPeriod::parse("all_time"), Some(StatsPeriod::Overall));
    }

    #[test]
    fn parses_playing_now_with_caa_cover() {
        let json = r#"{
            "payload": {
                "count": 1,
                "playing_now": true,
                "listens": [{
                    "playing_now": true,
                    "track_metadata": {
                        "track_name": "Nude",
                        "artist_name": "Radiohead",
                        "release_name": "In Rainbows",
                        "additional_info": { "duration_ms": 255000 },
                        "mbid_mapping": {
                            "caa_id": 12345678,
                            "caa_release_mbid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
                        }
                    }
                }]
            }
        }"#;
        let parsed: ListensResponse = serde_json::from_str(json).expect("valid json");
        let now = parse_latest_listen(&parsed, true, "alice").expect("now playing");
        assert!(now.is_now_playing);
        assert_eq!(now.meta.title, "Nude");
        assert_eq!(now.meta.performer.as_deref(), Some("Radiohead"));
        assert_eq!(now.meta.album.as_deref(), Some("In Rainbows"));
        assert_eq!(now.meta.duration_secs, Some(255));
        assert_eq!(
            now.meta.thumbnail_url.as_deref(),
            Some(
                "https://coverartarchive.org/release/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/12345678-500.jpg"
            )
        );
    }

    #[test]
    fn parses_top_items_for_all_kinds() {
        let json = r#"{
            "payload": {
                "recordings": [
                    {"track_name": "Track A", "artist_name": "Artist 1", "listen_count": 5},
                    {"track_name": "Track B", "artist_name": "Artist 2", "listen_count": 12, "caa_id": "999", "caa_release_mbid": "rel-1"}
                ],
                "releases": [
                    {"release_name": "Album X", "artist_name": "Artist 1", "listen_count": 8, "caa_id": 42, "caa_release_mbid": "rel-2"}
                ],
                "artists": [
                    {"artist_name": "Artist 1", "listen_count": 20}
                ]
            }
        }"#;
        let parsed: StatsResponse = serde_json::from_str(json).expect("valid stats json");
        let tracks = parse_top_items(StatsKind::Tracks, parsed.payload);
        assert_eq!(tracks.len(), 2);
        assert_eq!(
            tracks[1].image_url.as_deref(),
            Some("https://coverartarchive.org/release/rel-1/999-500.jpg")
        );

        let parsed: StatsResponse = serde_json::from_str(json).expect("valid stats json");
        let albums = parse_top_items(StatsKind::Albums, parsed.payload);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Album X");
        assert_eq!(
            albums[0].image_url.as_deref(),
            Some("https://coverartarchive.org/release/rel-2/42-500.jpg")
        );

        let parsed: StatsResponse = serde_json::from_str(json).expect("valid stats json");
        let artists = parse_top_items(StatsKind::Artists, parsed.payload);
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Artist 1");
        assert!(artists[0].secondary.is_none());
    }
}
