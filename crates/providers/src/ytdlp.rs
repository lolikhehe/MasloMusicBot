//! Thin async wrapper around the ytdlprs process. Commands are built as argv
//! arrays (never through a shell) and every invocation has a hard timeout.

use crate::url::{ParsedInput, parse_input};
use common::config::Config;
use common::domain::{
    Album, AlbumRef, DownloadTarget, Provider, SearchResult, TrackKey, TrackMeta, TrackRequest,
};
use common::error::DownloadError;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

#[derive(Clone)]
pub struct YtDlp {
    binary: String,
    ffmpeg: String,
    metadata_timeout: Duration,
    download_timeout: Duration,
    concurrent_fragments: u8,
    ffmpeg_threads: u8,
    cookies_path: Option<PathBuf>,
    extractor_args: Option<String>,
    /// Metadata/search calls spawn a ytdlprs probe per cache miss; a small
    /// dedicated semaphore keeps an inline-cache stampede bounded without
    /// throttling full downloads (those use the downloader semaphore).
    metadata_semaphore: Arc<Semaphore>,
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub meta: TrackMeta,
    pub source_url: String,
}

#[derive(Debug)]
pub struct DownloadedAudio {
    pub audio_path: PathBuf,
    pub meta: TrackMeta,
}

impl YtDlp {
    pub fn new(config: &Config) -> Self {
        Self {
            binary: config.ytdlp_path.clone(),
            ffmpeg: config.ffmpeg_path.clone(),
            metadata_timeout: config.metadata_timeout,
            download_timeout: config.download_timeout,
            concurrent_fragments: config.ytdlp_concurrent_fragments,
            ffmpeg_threads: config.ffmpeg_threads,
            cookies_path: config.ytdlp_cookies_path.clone(),
            extractor_args: build_youtube_extractor_args(
                config.ytdlp_player_client.as_deref(),
                config.ytdlp_po_token.as_deref(),
                config.ytdlp_visitor_data.as_deref(),
            ),
            metadata_semaphore: Arc::new(Semaphore::new(config.ytdlp_metadata_concurrency)),
        }
    }

    fn push_auth_args<'a>(&'a self, args: &mut Vec<&'a str>) {
        if let Some(cookies) = self.cookies_path.as_deref().and_then(|p| p.to_str()) {
            args.push("--cookies");
            args.push(cookies);
        }
        if let Some(extractor_args) = self.extractor_args.as_deref() {
            args.push("--extractor-args");
            args.push(extractor_args);
        }
    }

    /// YouTube search (`ytsearchN:`).
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        self.search_prefixed("ytsearch", Provider::YouTube, query, limit)
            .await
    }

    /// SoundCloud search (`scsearchN:`); audio itself is downloaded directly
    /// from SoundCloud, no `ytsearch` re-match involved.
    pub async fn search_soundcloud(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        self.search_prefixed("scsearch", Provider::SoundCloud, query, limit)
            .await
    }

    async fn search_prefixed(
        &self,
        prefix: &str,
        provider: Provider,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>, DownloadError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 20);
        let target = format!("{prefix}{limit}:{query}");
        let limit_arg = limit.to_string();
        let mut args = vec![
            "--ignore-config",
            "--dump-single-json",
            "--flat-playlist",
            "--skip-download",
            "--no-warnings",
            "--ignore-errors",
            "--playlist-end",
            &limit_arg,
            "--socket-timeout",
            "15",
            "--retries",
            "2",
        ];
        self.push_auth_args(&mut args);
        args.push("--");
        args.push(&target);
        let output = self.run_metadata(&args, self.metadata_timeout).await?;

        if !output.status.success() {
            return Err(classify_failure(
                &String::from_utf8_lossy(&output.stderr),
                self.metadata_timeout,
                0,
            ));
        }

        let info: Info = serde_json::from_slice(&output.stdout).map_err(|error| {
            DownloadError::SourceUnavailable(format!("invalid ytdlprs JSON: {error}"))
        })?;
        let entries = info.entries.unwrap_or_default();
        let mut seen = HashSet::new();
        let mut results = Vec::new();
        for entry in entries {
            if let Some(result) = search_result_from_entry(entry, provider)
                && seen.insert(result.key.clone())
            {
                results.push(result);
            }
        }
        Ok(results)
    }

    pub async fn metadata(&self, url: &str) -> Result<MediaInfo, DownloadError> {
        let mut args = vec![
            "--ignore-config",
            "--dump-single-json",
            "--no-playlist",
            "--skip-download",
            "--no-warnings",
            "--socket-timeout",
            "15",
            "--retries",
            "2",
        ];
        self.push_auth_args(&mut args);
        args.push("--");
        args.push(url);
        let output = self.run_metadata(&args, self.metadata_timeout).await?;
        if !output.status.success() {
            return Err(classify_failure(
                &String::from_utf8_lossy(&output.stderr),
                self.metadata_timeout,
                0,
            ));
        }
        let info: Info = serde_json::from_slice(&output.stdout).map_err(|error| {
            DownloadError::SourceUnavailable(format!("invalid ytdlprs JSON: {error}"))
        })?;
        if info.title.as_deref().unwrap_or_default().trim().is_empty() {
            return Err(DownloadError::NotFound);
        }
        let source_url = info.webpage_url.clone().unwrap_or_else(|| url.to_owned());
        Ok(MediaInfo {
            meta: info.into_meta(),
            source_url,
        })
    }

    /// Expand an album/playlist link through yt-dlp's flat playlist mode.
    pub async fn playlist(&self, album: &AlbumRef, limit: usize) -> Result<Album, DownloadError> {
        let url = album
            .url
            .as_deref()
            .ok_or_else(|| DownloadError::Unsupported("album has no URL".to_owned()))?;
        let limit = limit.clamp(1, 50);
        let limit_arg = limit.to_string();
        let mut args = vec![
            "--ignore-config",
            "--dump-single-json",
            "--flat-playlist",
            "--skip-download",
            "--no-warnings",
            "--ignore-errors",
            "--playlist-end",
            &limit_arg,
            "--socket-timeout",
            "15",
            "--retries",
            "2",
        ];
        self.push_auth_args(&mut args);
        args.push("--");
        args.push(url);
        let output = self.run_metadata(&args, self.metadata_timeout).await?;
        if !output.status.success() {
            return Err(classify_failure(
                &String::from_utf8_lossy(&output.stderr),
                self.metadata_timeout,
                0,
            ));
        }
        let info: Info = serde_json::from_slice(&output.stdout).map_err(|error| {
            DownloadError::SourceUnavailable(format!("invalid ytdlprs JSON: {error}"))
        })?;
        let title = info
            .title
            .clone()
            .or_else(|| album.title.clone())
            .unwrap_or_else(|| album.provider.display_name().to_owned());
        let mut tracks = Vec::new();
        for entry in info.entries.unwrap_or_default().into_iter().take(limit) {
            if let Some(track) = album_track_from_entry(entry, album.provider, &title) {
                tracks.push(track);
            }
        }
        if tracks.is_empty() {
            return Err(DownloadError::NotFound);
        }
        Ok(Album {
            title,
            provider: album.provider,
            tracks,
            source_url: album.url.clone(),
        })
    }

    pub async fn download(
        &self,
        target: &DownloadTarget,
        dir: &Path,
        quality: u32,
        max_duration_secs: u64,
        max_bytes: u64,
    ) -> Result<DownloadedAudio, DownloadError> {
        // Aligned with the command line in the spec (§9 етап 3): prefer m4a,
        // parallel fragments, socket timeouts, bounded retries, and `--` so a
        // target that starts with `-` can never be parsed as an option.
        // `--print after_move:filepath` prints the final (post-converted) path,
        // which we use verbatim; a slow fallback re-detects it by extension.
        // Lossless switch: quality == 0 means "best available source, keep it
        // in a FLAC container". YouTube never serves true lossless, so this is
        // a container/format decision (no re-encode quality settings), not a
        // promise of hi-res audio; the README says so.
        let lossless = quality == 0;
        let format_selector = if lossless {
            "bestaudio[acodec=flac]/bestaudio/best"
        } else {
            "bestaudio[ext=m4a]/bestaudio/best"
        };
        let output_template = dir.join("audio.%(ext)s");
        let is_search = target.is_search();
        let target_arg = target.ytdlp_argument();
        let max_bytes_arg = max_bytes.to_string();
        let fragments_arg = self.concurrent_fragments.to_string();
        let output_template_str = output_template.to_string_lossy();
        let target = &target_arg;
        let mut args: Vec<&str> = vec![
            "--ignore-config",
            "--no-playlist",
            "--no-warnings",
            "--no-progress",
            "--no-part",
            "-f",
            format_selector,
            "-N",
            fragments_arg.as_str(),
            "--socket-timeout",
            "15",
            "--retries",
            "3",
            "--max-filesize",
            max_bytes_arg.as_str(),
            "--write-info-json",
            "--output",
            &output_template_str,
            "--print",
            "after_move:filepath",
        ];
        if is_search {
            args.push("--max-downloads");
            args.push("1");
            args.push("--ignore-errors");
        }
        self.push_auth_args(&mut args);
        args.push("--");
        args.push(target);
        let output = self.run(&args, self.download_timeout).await?;
        let printed_path = stdout_last_line(&output.stdout);

        if !output.status.success() {
            return Err(classify_failure(
                &String::from_utf8_lossy(&output.stderr),
                self.download_timeout,
                max_bytes,
            ));
        }

        // Prefer the path ytdlprs printed via --print after_move:filepath; the
        // directory scan is the fallback for unexpected versions.
        let printed_is_file = match printed_path.as_deref() {
            Some(path) => tokio::fs::metadata(path)
                .await
                .is_ok_and(|meta| meta.is_file()),
            None => false,
        };
        let (audio_path, info_path) = if printed_is_file {
            let path = printed_path.as_deref().expect("checked");
            let audio = PathBuf::from(path);
            let info_path = find_info_only(&audio).await;
            (audio, info_path)
        } else {
            // With the bot's flags a zero-result search exits completely
            // silently: no log lines at all, and the only artifact is a
            // playlist-stub info json with `playlist_count: 0`. Surface it
            // as NotFound so the user sees "track not found" and the
            // catalog fallback chain runs, instead of the misleading
            // "downloaded but not prepared" Audio error.
            if search_stub(dir).await {
                return Err(DownloadError::NotFound);
            }
            find_output(dir).await?
        };
        let info = read_info(&info_path).await?;
        let meta = info.map(Info::into_meta).unwrap_or_default();

        if let Some(duration) = meta.duration_secs
            && u64::from(duration) > max_duration_secs
        {
            return Err(DownloadError::TooLong {
                limit: max_duration_secs,
                actual: u64::from(duration),
            });
        }

        let ext = audio_path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        let audio_path = if needs_transcode(ext, quality) {
            self.transcode_audio(&audio_path, dir, quality).await?
        } else {
            audio_path
        };

        let actual_bytes = tokio::fs::metadata(&audio_path).await?.len();
        if actual_bytes > max_bytes {
            return Err(DownloadError::TooLarge {
                limit: max_bytes,
                actual: actual_bytes,
            });
        }

        Ok(DownloadedAudio { audio_path, meta })
    }

    async fn transcode_audio(
        &self,
        src: &Path,
        dir: &Path,
        quality: u32,
    ) -> Result<PathBuf, DownloadError> {
        let lossless = quality == 0;
        let target = dir.join(if lossless {
            "audio.converted.flac"
        } else {
            "audio.converted.m4a"
        });
        let threads_arg = self.ffmpeg_threads.max(1).to_string();
        let mut command = Command::new(&self.ffmpeg);
        command
            .env("MALLOC_ARENA_MAX", "2")
            .args([
                "-nostdin",
                "-y",
                "-loglevel",
                "error",
                "-threads",
                &threads_arg,
                "-i",
            ])
            .arg(src)
            .arg("-vn");
        let bitrate_arg;
        if lossless {
            command.args(["-c:a", "flac"]);
        } else {
            bitrate_arg = format!("{}k", quality.clamp(64, 320));
            command.args([
                "-c:a",
                "aac",
                "-b:a",
                &bitrate_arg,
                "-movflags",
                "+faststart",
            ]);
        }
        command
            .arg(&target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(self.download_timeout, command.output())
            .await
            .map_err(|_| {
                DownloadError::Audio(format!(
                    "ffmpeg transcode timed out after {}s",
                    self.download_timeout.as_secs()
                ))
            })?
            .map_err(|error| DownloadError::Audio(format!("cannot start ffmpeg: {error}")))?;

        if !output.status.success()
            || !tokio::fs::metadata(&target)
                .await
                .is_ok_and(|meta| meta.len() > 0)
        {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DownloadError::Audio(format!(
                "ffmpeg transcode failed: {}",
                trim_log(&stderr)
            )));
        }

        let _ = tokio::fs::remove_file(src).await;
        Ok(target)
    }

    /// Metadata/search path: bound the number of concurrent ytdlprs probe
    /// processes. Full downloads deliberately bypass this semaphore (they are
    /// already bounded by the downloader's semaphore).
    async fn run_metadata(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<std::process::Output, DownloadError> {
        let deadline = tokio::time::Instant::now() + timeout;
        // The semaphore queue is bounded too: a stalled batch of probes can't
        // hold a caller forever. The wording deliberately avoids the "timed
        // out"/"timeout" words that manager.rs uses to classify retries.
        let _permit = tokio::time::timeout_at(deadline, self.metadata_semaphore.acquire())
            .await
            .map_err(|_| DownloadError::SourceUnavailable(queue_timeout_message(timeout)))?
            .map_err(|_| DownloadError::Internal("metadata semaphore closed".to_owned()))?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(DownloadError::SourceUnavailable(queue_timeout_message(
                timeout,
            )));
        }
        self.run(args, remaining).await
    }

    async fn run(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<std::process::Output, DownloadError> {
        debug!(binary = %self.binary, has_cookies = self.cookies_path.is_some(), "running ytdlprs");
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env("MALLOC_ARENA_MAX", "2")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| {
                DownloadError::SourceUnavailable(format!(
                    "ytdlprs timed out after {}s",
                    timeout.as_secs()
                ))
            })?
            .map_err(|error| {
                DownloadError::SourceUnavailable(format!("cannot start ytdlprs: {error}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(status = %output.status, stderr = %trim_log(&stderr), "ytdlprs failed");
        }
        Ok(output)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Info {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    track: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    creator: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    webpage_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    entries: Option<Vec<Info>>,
    #[serde(default)]
    thumbnails: Vec<Thumbnail>,
    /// yt-dlp exposes a `genres` array for some extractors (e.g. SoundCloud).
    #[serde(default)]
    genres: Option<Vec<String>>,
}

impl Info {
    fn into_meta(self) -> TrackMeta {
        let non_empty =
            |opt: Option<String>| opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let title = non_empty(self.track)
            .or_else(|| non_empty(self.title))
            .unwrap_or_default();
        let performer = non_empty(self.artist)
            .or_else(|| non_empty(self.creator))
            .or_else(|| non_empty(self.channel))
            .or_else(|| non_empty(self.uploader));
        let thumbnail_url = non_empty(self.thumbnail).or_else(|| best_thumbnail(self.thumbnails));
        let genres: Vec<String> = self
            .genres
            .unwrap_or_default()
            .into_iter()
            .map(|genre| genre.trim().to_owned())
            .filter(|genre| !genre.is_empty())
            .take(4)
            .collect();
        TrackMeta {
            title,
            performer,
            album: non_empty(self.album),
            duration_secs: duration_secs(self.duration),
            thumbnail_url,
            genres,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Thumbnail {
    #[serde(default)]
    url: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

fn best_thumbnail(thumbnails: Vec<Thumbnail>) -> Option<String> {
    thumbnails
        .into_iter()
        .filter(|thumbnail| !thumbnail.url.trim().is_empty())
        .max_by_key(|thumbnail| {
            thumbnail
                .width
                .unwrap_or(0)
                .saturating_mul(thumbnail.height.unwrap_or(0))
        })
        .map(|thumbnail| thumbnail.url)
}

fn duration_secs(duration: Option<f64>) -> Option<u32> {
    duration
        .filter(|value| *value > 0.0 && value.is_finite())
        .map(|value| value.round() as u32)
}

fn search_result_from_entry(mut entry: Info, provider: Provider) -> Option<SearchResult> {
    let key_prefix = provider.as_str();
    let source_url = entry
        .webpage_url
        .take()
        .or_else(|| entry.url.take().filter(|url| url.starts_with("http")))
        .or_else(|| {
            entry.id.take().map(|id| match provider {
                Provider::SoundCloud => format!("https://soundcloud.com/tracks/{id}"),
                _ => format!("https://www.youtube.com/watch?v={id}"),
            })
        })?;
    if !source_url.starts_with("http") {
        return None;
    }
    let key = match parse_input(&source_url) {
        ParsedInput::Track(track) => track.key,
        _ => TrackKey::new(format!("{key_prefix}:url:{source_url}")),
    };
    let meta = entry.into_meta();
    if meta.title.is_empty() {
        return None;
    }
    Some(SearchResult {
        key,
        provider,
        target: DownloadTarget::Url(source_url.clone()),
        source_url,
        meta,
    })
}

fn album_track_from_entry(
    mut entry: Info,
    provider: Provider,
    album: &str,
) -> Option<TrackRequest> {
    let source_url = entry
        .webpage_url
        .take()
        .or_else(|| entry.url.take().filter(|url| url.starts_with("http")))
        .or_else(|| {
            entry.id.take().map(|id| match provider {
                Provider::SoundCloud => format!("https://soundcloud.com/tracks/{id}"),
                _ => format!("https://www.youtube.com/watch?v={id}"),
            })
        })?;
    if !source_url.starts_with("http") {
        return None;
    }
    let mut meta = entry.into_meta();
    if meta.title.is_empty() {
        return None;
    }
    if meta.album.is_none() {
        meta.album = Some(album.to_owned());
    }
    let parsed = parse_input(&source_url);
    match parsed {
        ParsedInput::Track(mut track) => {
            track.meta = Some(meta);
            track.target = DownloadTarget::Url(source_url.clone());
            track.source_url = Some(source_url);
            Some(track)
        }
        _ => Some(TrackRequest {
            key: TrackKey::new(format!("{provider}:url:{source_url}")),
            provider,
            source_url: Some(source_url.clone()),
            meta: Some(meta),
            target: DownloadTarget::Url(source_url),
        }),
    }
}

/// The printed audio path is known: use its `.info.json` *sibling*. A plain
/// directory scan can pick up a stale stub from an earlier run and report the
/// wrong metadata (or defeat zero-result miss-detection).
async fn find_info_only(audio_path: &Path) -> Option<PathBuf> {
    let sibling = audio_path.with_extension("info.json");
    tokio::fs::metadata(&sibling)
        .await
        .is_ok_and(|meta| meta.is_file())
        .then_some(sibling)
}

/// No printed audio exists in the silent-search case, so a directory scan is
/// the only way to locate the zero-result stub.
async fn find_stub_info(dir: &Path) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".info.json") {
            return Some(entry.path());
        }
    }
    None
}

fn stdout_last_line(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let mut last = None;
    for line in text.lines() {
        let line = line.trim();
        if !line.is_empty() {
            last = Some(line.to_owned());
        }
    }
    last
}

/// Detect yt-dlp's silent zero-result search exit: with `--no-warnings
/// --no-progress` it prints nothing at all, exits 0, and leaves a playlist
/// stub (`playlist_count: 0`) instead of a track info json.
#[cfg(test)]
fn is_zero_count_stub(data: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct StubInfo {
        playlist_count: Option<i64>,
    }
    serde_json::from_slice::<StubInfo>(data)
        .ok()
        .and_then(|stub| stub.playlist_count)
        .is_some_and(|count| count == 0)
}

async fn search_stub(dir: &Path) -> bool {
    let Some(info) = find_stub_info(dir).await else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let Ok(file) = std::fs::File::open(&info) else {
            return false;
        };
        #[derive(Deserialize)]
        struct StubInfo {
            playlist_count: Option<i64>,
        }
        serde_json::from_reader::<_, StubInfo>(std::io::BufReader::new(file))
            .ok()
            .and_then(|stub| stub.playlist_count)
            .is_some_and(|count| count == 0)
    })
    .await
    .unwrap_or(false)
}

fn needs_transcode(ext: &str, quality: u32) -> bool {
    if quality == 0 {
        !ext.eq_ignore_ascii_case("flac")
    } else {
        !ext.eq_ignore_ascii_case("m4a") || quality < 128
    }
}

async fn find_output(dir: &Path) -> Result<(PathBuf, Option<PathBuf>), DownloadError> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut audio = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(
            ext.as_deref(),
            Some("m4a" | "mp3" | "opus" | "ogg" | "flac" | "webm" | "mp4")
        ) {
            audio.push(path);
        }
    }
    audio.sort_by_key(|path| {
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("m4a") => 0,
            Some("mp3") => 1,
            Some("opus") => 2,
            Some("ogg") => 3,
            Some("flac") => 4,
            Some("webm") => 5,
            _ => 6,
        }
    });
    let audio = audio
        .into_iter()
        .next()
        .ok_or_else(|| DownloadError::Audio("ytdlprs produced no audio file".to_owned()))?;
    let info = find_info_only(&audio).await;
    Ok((audio, info))
}

async fn read_info(path: &Option<PathBuf>) -> Result<Option<Info>, DownloadError> {
    let Some(path) = path.clone() else {
        return Ok(None);
    };
    let parsed = tokio::task::spawn_blocking(
        move || -> std::io::Result<Result<Info, serde_json::Error>> {
            let file = std::fs::File::open(&path)?;
            let result = serde_json::from_reader::<_, Info>(std::io::BufReader::with_capacity(
                16 * 1024,
                file,
            ));
            let _ = std::fs::remove_file(&path);
            Ok(result)
        },
    )
    .await
    .map_err(|error| DownloadError::Internal(format!("info json reader failed: {error}")))??;
    match parsed {
        Ok(info) => Ok(Some(info)),
        Err(error) => {
            warn!(%error, "could not parse ytdlprs info json");
            Ok(None)
        }
    }
}

fn build_youtube_extractor_args(
    player_client: Option<&str>,
    po_token: Option<&str>,
    visitor_data: Option<&str>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(client) = player_client.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("player_client={client}"));
    }
    if let Some(token) = po_token.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("po_token={token}"));
    }
    if let Some(vd) = visitor_data.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("visitor_data={vd}"));
    }
    (!parts.is_empty()).then(|| format!("youtube:{}", parts.join(";")))
}

/// Wording for the semaphore-queue timeout, kept outside manager.rs's
/// `is_transient` match patterns so it isn't retried across every source.
fn queue_timeout_message(timeout: Duration) -> String {
    format!(
        "ytdlprs metadata queue exceeded {}s — giving up on this source",
        timeout.as_secs()
    )
}

fn classify_failure(stderr: &str, timeout: Duration, max_bytes: u64) -> DownloadError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("private video")
        || lower.contains("this video is private")
        || lower.contains("login")
        || lower.contains("sign in")
        || lower.contains("age-restricted")
        || lower.contains("age restricted")
    {
        DownloadError::Private
    } else if lower.contains("not available in your country")
        || lower.contains("geo-restricted")
        || lower.contains("geo restricted")
        || lower.contains("blocked in your country")
        || lower.contains("not available in your region")
    {
        DownloadError::RegionLocked
    } else if lower.contains("max-filesize") || lower.contains("file is larger") {
        DownloadError::TooLarge {
            limit: max_bytes,
            actual: 0,
        }
    } else if lower.contains("video unavailable")
        || lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("has been removed")
        || lower.contains("no video formats")
    {
        DownloadError::NotFound
    } else if lower.contains("drm protected")
        || lower.contains("drm-encrypted")
        || lower.contains("sample-aes")
    {
        // The catalog has the track but refuses to serve it without a DRM
        // bypass; the bot's policy is to report, not to circumvent.
        DownloadError::NotFound
    } else if lower.contains("timed out") || lower.contains("timeout") {
        DownloadError::SourceUnavailable(format!("ytdlprs timed out after {}s", timeout.as_secs()))
    } else {
        DownloadError::SourceUnavailable(trim_log(stderr))
    }
}

fn redact_urls(input: &str) -> String {
    if !input.contains("http://") && !input.contains("https://") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest
        .find("https://")
        .into_iter()
        .chain(rest.find("http://"))
        .min()
    {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        let url_end = after
            .find(|c: char| {
                c.is_ascii_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ',')
            })
            .unwrap_or(after.len());
        let url = &after[..url_end];
        if let Some(q_idx) = url.find(['?', '#']) {
            out.push_str(&url[..q_idx]);
            let sep = &url[q_idx..q_idx + 1];
            out.push_str(sep);
            out.push_str("[redacted]");
        } else {
            out.push_str(url);
        }
        rest = &after[url_end..];
    }
    out.push_str(rest);
    out
}

fn trim_log(value: &str) -> String {
    const KEEP: usize = 2000;
    let value = redact_urls(value.trim());
    if value.len() <= KEEP {
        return value;
    }
    // Byte slicing must land on a char boundary: stderr can contain non-ASCII
    // titles and yt-dlp messages, and slicing inside a code point panics.
    let mut start = value.len() - KEEP;
    while !value.is_char_boundary(start) {
        start += 1;
    }
    value[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_private_errors() {
        assert!(matches!(
            classify_failure("ERROR: Private video", Duration::from_secs(1), 0),
            DownloadError::Private
        ));
    }

    #[test]
    fn detects_zero_result_search_stub() {
        // Real shape observed from `ytsearch1:<query>` with no results
        // (yt-dlp 2026.10.26): a playlist stub, no audio file, exit 0.
        let stub = br#"{"id":"q","title":"q","_type":"playlist","extractor":"youtube:search","playlist_count":0,"_version":{"version":"2026.10.26"}}"#;
        assert!(is_zero_count_stub(stub));
        // A real track info json has no playlist_count at all.
        let track = br#"{"id":"abc","title":"Song","duration":213,"ext":"m4a"}"#;
        assert!(!is_zero_count_stub(track));
        assert!(!is_zero_count_stub(b"not json"));
    }

    #[test]
    fn maps_region_errors() {
        assert!(matches!(
            classify_failure("not available in your country", Duration::from_secs(1), 0),
            DownloadError::RegionLocked
        ));
    }

    #[test]
    fn maps_drm_refusals_to_not_found() {
        // Real stderr observed on a SoundCloud result: "ERROR: [soundcloud]
        // 841134535: This video is DRM protected".
        assert!(matches!(
            classify_failure(
                "ERROR: This video is DRM protected",
                Duration::from_secs(1),
                0
            ),
            DownloadError::NotFound
        ));
    }

    #[test]
    fn duration_only_accepts_positive() {
        assert_eq!(duration_secs(Some(12.6)), Some(13));
        assert_eq!(duration_secs(Some(0.0)), None);
        assert_eq!(duration_secs(Some(f64::NAN)), None);
    }

    #[tokio::test]
    async fn picks_info_sibling_not_first_directory_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        // This stub sorts before `audio.info.json` alphabetically.
        let stale = dir.path().join("00-stale.info.json");
        tokio::fs::write(&stale, br#"{"playlist_count":0}"#)
            .await
            .expect("write stub");
        let sibling = dir.path().join("audio.info.json");
        tokio::fs::write(&sibling, br#"{"title":"This download"}"#)
            .await
            .expect("write sibling");
        let audio = dir.path().join("audio.m4a");
        assert_eq!(find_info_only(&audio).await, Some(sibling));
        assert_eq!(find_info_only(&dir.path().join("missing.m4a")).await, None);
    }

    #[test]
    fn queue_timeout_message_is_not_a_transient_retry() {
        let message = queue_timeout_message(Duration::from_secs(5)).to_ascii_lowercase();
        for pattern in [
            "timed out",
            "timeout",
            "connection",
            "reset",
            "too many requests",
            "403",
            "429",
        ] {
            assert!(!message.contains(pattern), "{pattern} in {message}");
        }
    }

    #[test]
    fn malformed_thumbnail_entry_does_not_break_info() {
        let info: Info = serde_json::from_str(
            r#"{"title":"Song","thumbnails":[{"width":100},{"url":"https://x/cover.jpg","width":50,"height":50}]}"#,
        )
        .expect("info");
        assert_eq!(
            info.into_meta().thumbnail_url.as_deref(),
            Some("https://x/cover.jpg")
        );
    }

    #[test]
    fn skips_redundant_m4a_and_flac_transcode() {
        assert!(!needs_transcode("m4a", 192));
        assert!(!needs_transcode("m4a", 320));
        assert!(!needs_transcode("m4a", 128));
        assert!(needs_transcode("m4a", 96));
        assert!(needs_transcode("webm", 192));
        assert!(needs_transcode("mp4", 192));
        assert!(!needs_transcode("flac", 0));
        assert!(needs_transcode("m4a", 0));
    }

    #[test]
    fn builds_youtube_extractor_args_when_set() {
        assert_eq!(build_youtube_extractor_args(None, None, None), None);
        assert_eq!(
            build_youtube_extractor_args(Some("ios,android_vr"), Some("ios+tok"), None).as_deref(),
            Some("youtube:player_client=ios,android_vr;po_token=ios+tok")
        );
    }

    #[test]
    fn trim_log_never_slices_inside_utf8() {
        // Total length 2002, so the old `len - 2000` start landed inside the
        // two-byte `ї` and panicked.
        let value = format!("a{}{}", "ї", "b".repeat(1999));
        assert_eq!(value.len(), 2002);
        let trimmed = trim_log(&value);
        assert!(trimmed.starts_with('b'));
        assert_eq!(trimmed.len(), 1999);
        assert_eq!(trim_log("short"), "short");
    }

    #[test]
    fn redact_urls_strips_signed_queries_and_preserves_http_status() {
        let sc = "ERROR: HTTP error during download: HTTP status 401 for https://api-v2.soundcloud.com/media/stream?track_authorization=secret.jwt.token";
        let redacted_sc = redact_urls(sc);
        assert_eq!(
            redacted_sc,
            "ERROR: HTTP error during download: HTTP status 401 for https://api-v2.soundcloud.com/media/stream?[redacted]"
        );
        assert!(!redacted_sc.contains("secret.jwt.token"));

        let yt = "ERROR: HTTP error during download: HTTP status 403 for https://rr3.googlevideo.com/videoplayback?expire=179&sig=abc123&ip=1.2.3.4 (retrying)";
        let redacted_yt = trim_log(yt);
        assert_eq!(
            redacted_yt,
            "ERROR: HTTP error during download: HTTP status 403 for https://rr3.googlevideo.com/videoplayback?[redacted] (retrying)"
        );
        assert!(!redacted_yt.contains("sig=abc123"));
        assert_eq!(
            redact_urls("plain https://example.com/watch"),
            "plain https://example.com/watch"
        );
    }
}
