//! `/selftest` (admins only): live connection and speed check run from the
//! bot's own server. Every dependency the bot talks to gets one line with a
//! ✓/✗ mark, the total time in bold and a few details, mirroring what a user
//! request would hit: Telegram, Postgres + the worker queue, the worker
//! process, ytdlprs (version, searches, YouTube extraction), the public
//! catalogs (Deezer, iTunes, Spotify oEmbed, MusicBrainz, ListenBrainz), the
//! lyrics sources, a real audio-preview download for throughput, the local
//! ffmpeg/fpcalc binaries and the temp directory.
//!
//! All probes run concurrently with a hard per-probe ceiling, so the whole
//! report arrives in roughly the time of the slowest source (10-20 s). No
//! cache is consulted or written: search probes bypass both search caches and
//! nothing is recorded in Postgres.

use crate::bot::handlers::escape_html;
use crate::state::AppState;
use common::domain::{Lang, Provider};
use common::error::HandlerResult;
use common::i18n;
use common::version::VERSION;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use teloxide::prelude::*;
use teloxide::sugar::request::RequestLinkPreviewExt;
use teloxide::types::{Message, ParseMode};

/// Hard ceiling for one probe; a stuck source must not hold the report.
const PROBE_TIMEOUT: Duration = Duration::from_secs(25);
/// Ceiling for local subprocess probes (`--version`).
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);
/// Worker health endpoint inside the compose network; override with
/// `WORKER_HEALTH_URL` (`off` skips the probe).
const DEFAULT_WORKER_HEALTH_URL: &str = "http://worker:9091/healthz";
/// A well-known track every catalog and lyrics source has.
const PROBE_ARTIST: &str = "Metallica";
const PROBE_TITLE: &str = "Nothing Else Matters";
/// "Me at the zoo": the oldest, permanently available YouTube video (19 s).
/// Extraction breaks first when YouTube changes its player.
const PROBE_VIDEO_URL: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
/// Track used in Spotify's own Web API documentation.
const PROBE_SPOTIFY_TRACK: &str = "https://open.spotify.com/track/11dFghVXANMlKmJXsNCbNl";
/// Upper bound for any probe body (a Deezer 30 s preview is ~0.5 MB).
const MAX_PROBE_BYTES: usize = 8 * 1024 * 1024;
/// Size of the temp-directory write/read test.
const TMP_TEST_BYTES: usize = 4 * 1024 * 1024;
/// Telegram caps a message at 4096 UTF-16 units; leave room for entities.
const MAX_REPORT_CHARS: usize = 3900;

/// One self-test at a time per process: every run spawns ytdlprs probes.
static RUNNING: AtomicBool = AtomicBool::new(false);

struct RunGuard;

impl Drop for RunGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Outcome of one probe: the line printed in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLine {
    pub ok: bool,
    pub name: &'static str,
    pub elapsed: Duration,
    /// Plain text; escaped when rendered.
    pub detail: String,
}

/// Run `probe` under the per-probe timeout and time it.
async fn timed<F>(name: &'static str, probe: F) -> CheckLine
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let started = Instant::now();
    let outcome = tokio::time::timeout(PROBE_TIMEOUT, probe).await;
    let elapsed = started.elapsed();
    let (ok, detail) = match outcome {
        Ok(Ok(detail)) => (true, detail),
        Ok(Err(detail)) => (false, detail),
        Err(_) => (false, format!("no answer in {} s", PROBE_TIMEOUT.as_secs())),
    };
    CheckLine {
        ok,
        name,
        elapsed,
        detail,
    }
}

pub async fn handle(state: &AppState, bot: &Bot, msg: &Message, lang: Lang) -> HandlerResult {
    if RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        send(bot, msg, i18n::selftest_busy(lang).to_owned()).await?;
        return Ok(());
    }
    let _guard = RunGuard;

    send(bot, msg, i18n::selftest_running(lang).to_owned()).await?;
    let started = Instant::now();
    let lines = run_checks(state, bot).await;
    let report = render_report(lang, &lines, started.elapsed());
    send(bot, msg, report).await?;
    Ok(())
}

async fn send(bot: &Bot, msg: &Message, text: String) -> Result<(), teloxide::RequestError> {
    crate::bot::send::with_retry_after(|| {
        let mut request = bot
            .send_message(msg.chat.id, text.clone())
            .parse_mode(ParseMode::Html)
            .disable_link_preview(true);
        if let Some(thread) = msg.thread_id {
            request = request.message_thread_id(thread);
        }
        request
    })
    .await
    .map(|_| ())
}

/// Every probe, run concurrently. Order here is the order in the report.
pub async fn run_checks(state: &AppState, bot: &Bot) -> Vec<CheckLine> {
    let http = providers::http::client(PROBE_TIMEOUT).unwrap_or_else(|_| state.http.clone());
    let worker_url = std::env::var("WORKER_HEALTH_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_WORKER_HEALTH_URL.to_owned());
    let query = format!("{PROBE_ARTIST} {PROBE_TITLE}");

    let (
        telegram,
        postgres,
        worker,
        ytdlprs,
        youtube_search,
        youtube_extract,
        soundcloud_search,
        deezer_search,
        deezer_download,
        itunes,
        spotify,
        musicbrainz,
        listenbrainz,
        lrclib,
        lyrics_ovh,
        tools,
        tmp,
    ) = tokio::join!(
        timed("Telegram", check_telegram(state, bot)),
        timed("Postgres + queue", check_postgres(state)),
        timed("Worker", check_worker(&http, &worker_url)),
        timed("ytdlprs", check_ytdlprs(state)),
        timed(
            "YouTube: search",
            check_search(state, Provider::YouTube, &query)
        ),
        timed("YouTube: extraction", check_youtube_extract(state)),
        timed(
            "SoundCloud: search",
            check_search(state, Provider::SoundCloud, &query)
        ),
        timed(
            "Deezer: search",
            check_search(state, Provider::Deezer, &query)
        ),
        timed("Deezer: preview download", check_deezer_download(&http)),
        timed("Apple/iTunes: catalog", check_itunes(&http)),
        timed("Spotify: oEmbed", check_spotify(&http)),
        timed("MusicBrainz", check_musicbrainz(&http)),
        timed("ListenBrainz", check_listenbrainz(&http)),
        timed("Lyrics: LRCLIB", check_lrclib(state, &http)),
        timed("Lyrics: lyrics.ovh", check_lyrics_ovh(state, &http)),
        timed("ffmpeg + fpcalc", check_tools(state)),
        timed("Temp dir", check_tmp(state)),
    );
    vec![
        telegram,
        postgres,
        worker,
        ytdlprs,
        youtube_search,
        youtube_extract,
        soundcloud_search,
        deezer_search,
        deezer_download,
        itunes,
        spotify,
        musicbrainz,
        listenbrainz,
        lrclib,
        lyrics_ovh,
        tools,
        tmp,
    ]
}

pub fn render_report(lang: Lang, lines: &[CheckLine], total: Duration) -> String {
    let mut out = String::from(i18n::selftest_title(lang));
    out.push_str("\n\n");
    for line in lines {
        out.push_str(&render_line(line));
        out.push('\n');
    }
    let ok = lines.iter().filter(|line| line.ok).count();
    out.push_str(&format!(
        "\n{ok}/{} OK · {} total · v{VERSION}",
        lines.len(),
        secs(total)
    ));
    truncate_report(out)
}

fn render_line(line: &CheckLine) -> String {
    let mark = if line.ok { "✓" } else { "✗" };
    let mut text = format!(
        "{mark} {} · <b>{}</b>",
        escape_html(line.name),
        millis(line.elapsed)
    );
    let detail = line.detail.trim();
    if !detail.is_empty() {
        text.push_str(" · ");
        text.push_str(&escape_html(&shorten(detail, 220)));
    }
    text
}

/// Cut at a line boundary so no HTML tag or entity is split.
fn truncate_report(report: String) -> String {
    if report.chars().count() <= MAX_REPORT_CHARS {
        return report;
    }
    let mut out = String::new();
    for line in report.lines() {
        if out.chars().count() + line.chars().count() + 2 > MAX_REPORT_CHARS {
            out.push('…');
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn shorten(value: &str, max_chars: usize) -> String {
    let single_line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max_chars {
        return single_line;
    }
    let mut cut: String = single_line
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    cut.push('…');
    cut
}

fn millis(duration: Duration) -> String {
    format!("{} ms", duration.as_millis())
}

fn secs(duration: Duration) -> String {
    format!("{:.2} s", duration.as_secs_f64())
}

fn size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn speed(bytes: usize, elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return "n/a".to_owned();
    }
    let mbit = bytes as f64 * 8.0 / seconds / 1_000_000.0;
    format!("{mbit:.1} Mbit/s")
}

// ---------------------------------------------------------------- probes ---

async fn check_telegram(state: &AppState, bot: &Bot) -> Result<String, String> {
    let me = bot.get_me().await.map_err(|error| error.to_string())?;
    let username = me
        .user
        .username
        .clone()
        .unwrap_or_else(|| state.bot_username.clone());
    let api = match state.config.telegram_api_url.as_deref() {
        None => "cloud Bot API".to_owned(),
        Some(raw) => match url::Url::parse(raw) {
            Ok(url) => format!(
                "local Bot API ({}{})",
                url.host_str().unwrap_or("?"),
                url.port()
                    .map(|port| format!(":{port}"))
                    .unwrap_or_default()
            ),
            Err(_) => "custom Bot API".to_owned(),
        },
    };
    Ok(format!("@{username} · {api}"))
}

async fn check_postgres(state: &AppState) -> Result<String, String> {
    let ping_started = Instant::now();
    if !state.db.ping().await {
        return Err("SELECT 1 failed".to_owned());
    }
    let ping = ping_started.elapsed();
    let queue = state
        .db
        .queue_snapshot()
        .await
        .map_err(|error| format!("ping {} · queue query failed: {error}", millis(ping)))?;
    let oldest = queue
        .oldest_queued_age_secs
        .map(|age| format!(", oldest waits {age} s"))
        .unwrap_or_default();
    Ok(format!(
        "ping {} · queue: {} waiting, {} active{oldest}",
        millis(ping),
        queue.queued,
        queue.active
    ))
}

async fn check_worker(http: &reqwest::Client, url: &str) -> Result<String, String> {
    if url.eq_ignore_ascii_case("off") {
        return Ok("skipped (WORKER_HEALTH_URL=off)".to_owned());
    }
    let probe = http_probe(http, url).await?;
    let body = String::from_utf8_lossy(&probe.body);
    let body = shorten(body.trim(), 60);
    let text = format!("HTTP {} · {body}", probe.status);
    if probe.is_success() {
        Ok(text)
    } else {
        Err(text)
    }
}

async fn check_ytdlprs(state: &AppState) -> Result<String, String> {
    let version = tool_version(&state.config.ytdlp_path, "--version").await?;
    Ok(version)
}

async fn check_search(state: &AppState, source: Provider, query: &str) -> Result<String, String> {
    let allowed = state.config.search_providers.contains(&source);
    let note = if allowed {
        ""
    } else {
        " · not in SEARCH_PROVIDERS"
    };
    let results = state
        .manager
        .probe_search(source, query, 3)
        .await
        .map_err(|error| format!("{error}{note}"))?;
    let Some(first) = results.first() else {
        return Err(format!("0 results{note}"));
    };
    Ok(format!(
        "{} results · first: {}{note}",
        results.len(),
        first.meta.display_title()
    ))
}

async fn check_youtube_extract(state: &AppState) -> Result<String, String> {
    let meta = state
        .manager
        .probe_metadata(PROBE_VIDEO_URL)
        .await
        .map_err(|error| error.to_string())?;
    let duration = meta
        .duration_secs
        .map(|secs| format!(" · {}:{:02}", secs / 60, secs % 60))
        .unwrap_or_default();
    Ok(format!("{}{duration}", meta.title))
}

/// Real throughput test: resolve a track's 30 s preview through the public
/// Deezer API, then download the MP3 from Deezer's CDN.
async fn check_deezer_download(http: &reqwest::Client) -> Result<String, String> {
    let mut api_url = reqwest::Url::parse("https://api.deezer.com/search").map_err(err)?;
    api_url
        .query_pairs_mut()
        .append_pair("q", &format!("{PROBE_ARTIST} {PROBE_TITLE}"))
        .append_pair("limit", "1");
    let api = http_probe(http, api_url.as_str()).await?;
    if !api.is_success() {
        return Err(format!("API HTTP {}", api.status));
    }
    let page: serde_json::Value = serde_json::from_slice(&api.body).map_err(err)?;
    let preview = page
        .pointer("/data/0/preview")
        .and_then(serde_json::Value::as_str)
        .filter(|url| url.starts_with("https://"))
        .ok_or_else(|| format!("API {} · no preview URL in answer", secs(api.total)))?
        .to_owned();
    let file = http_probe(http, &preview).await?;
    if !file.is_success() {
        return Err(format!(
            "API {} · preview HTTP {}",
            secs(api.total),
            file.status
        ));
    }
    let transfer = file.total.saturating_sub(file.first_byte);
    let mut detail = format!(
        "API {} · preview {}: first byte {}, transfer {} ({})",
        secs(api.total),
        size(file.body.len()),
        secs(file.first_byte),
        secs(transfer),
        speed(file.body.len(), file.total)
    );
    if let Some(cache) = file.cache {
        detail.push_str(&format!(" · cache: {cache}"));
    }
    Ok(detail)
}

async fn check_itunes(http: &reqwest::Client) -> Result<String, String> {
    let mut url = reqwest::Url::parse("https://itunes.apple.com/search").map_err(err)?;
    url.query_pairs_mut()
        .append_pair("term", &format!("{PROBE_ARTIST} {PROBE_TITLE}"))
        .append_pair("entity", "song")
        .append_pair("limit", "3");
    json_probe(http, url.as_str(), |value| {
        value
            .get("resultCount")
            .and_then(serde_json::Value::as_u64)
            .map(|count| format!("{count} results"))
    })
    .await
}

async fn check_spotify(http: &reqwest::Client) -> Result<String, String> {
    let mut url = reqwest::Url::parse("https://open.spotify.com/oembed").map_err(err)?;
    url.query_pairs_mut()
        .append_pair("url", PROBE_SPOTIFY_TRACK);
    json_probe(http, url.as_str(), |value| {
        value
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(|title| format!("title: {title}"))
    })
    .await
}

async fn check_musicbrainz(http: &reqwest::Client) -> Result<String, String> {
    let mut url = reqwest::Url::parse("https://musicbrainz.org/ws/2/recording").map_err(err)?;
    url.query_pairs_mut()
        .append_pair(
            "query",
            &format!("recording:\"{PROBE_TITLE}\" AND artist:\"{PROBE_ARTIST}\""),
        )
        .append_pair("limit", "1")
        .append_pair("fmt", "json");
    json_probe(http, url.as_str(), |value| {
        value
            .get("count")
            .and_then(serde_json::Value::as_u64)
            .map(|count| format!("{count} recordings"))
    })
    .await
}

async fn check_listenbrainz(http: &reqwest::Client) -> Result<String, String> {
    let probe = http_probe(
        http,
        "https://api.listenbrainz.org/1/stats/sitewide/artists?count=1",
    )
    .await?;
    let text = format!(
        "HTTP {} · {} · first byte {}",
        probe.status,
        size(probe.body.len()),
        secs(probe.first_byte)
    );
    if probe.is_success() {
        Ok(text)
    } else {
        Err(text)
    }
}

async fn check_lrclib(state: &AppState, http: &reqwest::Client) -> Result<String, String> {
    let base = state.config.lrclib_base_url.trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{base}/api/search")).map_err(err)?;
    url.query_pairs_mut()
        .append_pair("q", &format!("{PROBE_ARTIST} {PROBE_TITLE}"));
    json_probe(http, url.as_str(), |value| {
        value
            .as_array()
            .map(|items| format!("{} matches", items.len()))
    })
    .await
}

async fn check_lyrics_ovh(state: &AppState, http: &reqwest::Client) -> Result<String, String> {
    let base = state.config.lyrics_ovh_base_url.trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{base}/")).map_err(err)?;
    url.path_segments_mut()
        .map_err(|_| "invalid LYRICS_OVH_BASE_URL".to_owned())?
        .pop_if_empty()
        .push(PROBE_ARTIST)
        .push(PROBE_TITLE);
    json_probe(http, url.as_str(), |value| {
        value
            .get("lyrics")
            .and_then(serde_json::Value::as_str)
            .map(|lyrics| format!("lyrics {} chars", lyrics.chars().count()))
    })
    .await
}

async fn check_tools(state: &AppState) -> Result<String, String> {
    let (ffmpeg, fpcalc) = tokio::join!(
        timed_tool(&state.config.ffmpeg_path, "-version"),
        timed_tool("fpcalc", "-version"),
    );
    let ok = ffmpeg.is_ok() && fpcalc.is_ok();
    let describe = |name: &str, outcome: &Result<(String, Duration), String>| match outcome {
        Ok((version, elapsed)) => format!("{name}: {version} ({})", millis(*elapsed)),
        Err(error) => format!("{name}: {error}"),
    };
    let text = format!(
        "{} · {}",
        describe("ffmpeg", &ffmpeg),
        describe("fpcalc", &fpcalc)
    );
    if ok { Ok(text) } else { Err(text) }
}

async fn check_tmp(state: &AppState) -> Result<String, String> {
    let dir = state.config.tmp_dir.clone();
    let path = dir.join(format!("selftest-{}.bin", uuid::Uuid::new_v4().simple()));
    let payload = vec![0x5a_u8; TMP_TEST_BYTES];
    let write_started = Instant::now();
    let write = async {
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(&path, &payload).await
    }
    .await;
    let write_elapsed = write_started.elapsed();
    if let Err(error) = write {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(format!("{}: write failed: {error}", dir.display()));
    }
    let read_started = Instant::now();
    let read = tokio::fs::read(&path).await;
    let read_elapsed = read_started.elapsed();
    let _ = tokio::fs::remove_file(&path).await;
    let data = read.map_err(|error| format!("{}: read failed: {error}", dir.display()))?;
    if data.len() != payload.len() {
        return Err(format!(
            "{}: read back {} of {}",
            dir.display(),
            size(data.len()),
            size(payload.len())
        ));
    }
    Ok(format!(
        "{} · write {} {}, read {}",
        dir.display(),
        size(TMP_TEST_BYTES),
        secs(write_elapsed),
        secs(read_elapsed)
    ))
}

// --------------------------------------------------------------- helpers ---

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

struct HttpProbe {
    status: u16,
    body: Vec<u8>,
    /// Time until the response headers arrived.
    first_byte: Duration,
    /// Headers plus the whole body.
    total: Duration,
    /// CDN/cache verdict when the server reports one.
    cache: Option<String>,
}

impl HttpProbe {
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

async fn http_probe(http: &reqwest::Client, url: &str) -> Result<HttpProbe, String> {
    let started = Instant::now();
    let mut response = http.get(url).send().await.map_err(describe_reqwest)?;
    let first_byte = started.elapsed();
    let status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let cache = header("x-cache")
        .or_else(|| header("cf-cache-status"))
        .or_else(|| header("x-cache-status"));
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(describe_reqwest)? {
        if body.len() + chunk.len() > MAX_PROBE_BYTES {
            return Err(format!("body larger than {}", size(MAX_PROBE_BYTES)));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(HttpProbe {
        status,
        body,
        first_byte,
        total: started.elapsed(),
        cache,
    })
}

/// GET a JSON endpoint; `summary` turns the parsed body into a short note.
async fn json_probe<F>(http: &reqwest::Client, url: &str, summary: F) -> Result<String, String>
where
    F: FnOnce(&serde_json::Value) -> Option<String>,
{
    let probe = http_probe(http, url).await?;
    let mut text = format!(
        "HTTP {} · {} · first byte {}",
        probe.status,
        size(probe.body.len()),
        secs(probe.first_byte)
    );
    if !probe.is_success() {
        return Err(text);
    }
    match serde_json::from_slice::<serde_json::Value>(&probe.body) {
        Ok(value) => {
            if let Some(note) = summary(&value) {
                text.push_str(" · ");
                text.push_str(&note);
            }
            Ok(text)
        }
        Err(_) => Err(format!("{text} · answer is not JSON")),
    }
}

/// Error text without the request URL (reqwest includes it by default).
fn describe_reqwest(error: reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_body() || error.is_decode() {
        "broken response body"
    } else if error.is_request() {
        "request failed"
    } else {
        "HTTP error"
    };
    let source = std::error::Error::source(&error)
        .map(|source| format!(": {source}"))
        .unwrap_or_default();
    format!("{kind}{source}")
}

async fn timed_tool(binary: &str, flag: &str) -> Result<(String, Duration), String> {
    let started = Instant::now();
    let version = tool_version(binary, flag).await?;
    Ok((version, started.elapsed()))
}

/// First line of `<binary> <flag>`, e.g. `ffmpeg version 7.1.1 …`.
async fn tool_version(binary: &str, flag: &str) -> Result<String, String> {
    let output = tokio::time::timeout(
        TOOL_TIMEOUT,
        tokio::process::Command::new(binary)
            .arg(flag)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("no answer in {} s", TOOL_TIMEOUT.as_secs()))?
    .map_err(|error| format!("cannot run: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    // `ffmpeg version 7.1.1 Copyright (c) …` → `ffmpeg version 7.1.1`.
    let first = first
        .split(" Copyright")
        .next()
        .unwrap_or(first)
        .trim()
        .to_owned();
    if !output.status.success() {
        return Err(format!("exit {}: {}", output.status, shorten(&first, 80)));
    }
    Ok(shorten(&first, 60))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ok: bool, name: &'static str, ms: u64, detail: &str) -> CheckLine {
        CheckLine {
            ok,
            name,
            elapsed: Duration::from_millis(ms),
            detail: detail.to_owned(),
        }
    }

    #[test]
    fn report_marks_each_check_and_counts_ok() {
        let lines = vec![
            line(true, "Telegram", 19, "@bot · cloud Bot API"),
            line(false, "Deezer: search", 25_000, "no answer in 25 s"),
        ];
        let report = render_report(Lang::En, &lines, Duration::from_millis(12_340));
        assert!(report.contains("✓ Telegram · <b>19 ms</b> · @bot · cloud Bot API"));
        assert!(report.contains("✗ Deezer: search · <b>25000 ms</b> · no answer in 25 s"));
        assert!(report.contains("1/2 OK · 12.34 s total"));
        assert!(report.contains(VERSION));
    }

    #[test]
    fn report_escapes_details() {
        let lines = vec![line(true, "Lyrics: LRCLIB", 5, "<b>x</b> & y")];
        let report = render_report(Lang::Uk, &lines, Duration::from_secs(1));
        assert!(report.contains("&lt;b&gt;x&lt;/b&gt; &amp; y"));
        assert!(report.starts_with(i18n::selftest_title(Lang::Uk)));
    }

    #[test]
    fn report_stays_under_telegram_limit() {
        let long = "x".repeat(400);
        let lines: Vec<CheckLine> = (0..40).map(|_| line(true, "ytdlprs", 1, &long)).collect();
        let report = render_report(Lang::En, &lines, Duration::from_secs(1));
        assert!(report.chars().count() <= MAX_REPORT_CHARS + 1);
        assert!(!report.contains("<b>…"));
    }

    #[test]
    fn units_render_readably() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(2048), "2.0 KB");
        assert_eq!(size(4_266_503), "4.1 MB");
        assert_eq!(speed(1_000_000, Duration::from_secs(1)), "8.0 Mbit/s");
        assert_eq!(shorten("a\n b   c", 10), "a b c");
        assert_eq!(shorten("abcdef", 4), "abc…");
    }

    #[tokio::test]
    async fn timed_reports_failures_and_success() {
        let ok = timed("x", async { Ok::<_, String>("fine".to_owned()) }).await;
        assert!(ok.ok);
        assert_eq!(ok.detail, "fine");
        let bad = timed("y", async { Err::<String, _>("boom".to_owned()) }).await;
        assert!(!bad.ok);
        assert_eq!(bad.detail, "boom");
    }

    #[tokio::test]
    async fn missing_tool_is_a_failure_not_a_panic() {
        let outcome = tool_version("/nonexistent/selftest-binary", "--version").await;
        assert!(outcome.is_err());
    }
}
