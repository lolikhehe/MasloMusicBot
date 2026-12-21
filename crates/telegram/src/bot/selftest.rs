//! `/selftest` (admins only): live connection and speed check run from the
//! bot's own server. Every dependency the bot talks to gets one line with a
//! ✓/✗ mark, the total time in bold and a few details, mirroring what a user
//! request would hit: Telegram, Postgres + the worker queue, the worker
//! process (Postgres heartbeat), ytdlprs (version, searches, YouTube extraction), the public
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
/// `meta` row the worker refreshes every [`WORKER_HEARTBEAT_EVERY`]. The bot
/// and the worker share only Postgres on every platform (docker compose,
/// Northflank, …), so the heartbeat works without knowing the worker's
/// hostname or port. `WORKER_HEALTH_URL` adds an HTTP `/healthz` probe on top.
pub const WORKER_HEARTBEAT_KEY: &str = "worker_heartbeat";
/// How often the worker writes its heartbeat.
pub const WORKER_HEARTBEAT_EVERY: Duration = Duration::from_secs(30);
/// A heartbeat older than this means no worker is draining the queue.
const WORKER_HEARTBEAT_STALE_SECS: i64 = 90;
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

    let update_age = (common::time::unix_now() - msg.date.timestamp()).max(0);
    let started = Instant::now();
    send(bot, msg, i18n::selftest_running(lang).to_owned()).await?;
    // Telegram dates are whole seconds; an hour-old update is a replay, not
    // a delivery delay worth reporting.
    let delivery = if update_age <= 3_600 {
        format!(
            " · update reached the bot {} after it was sent",
            human_age(update_age)
        )
    } else {
        String::new()
    };
    let reply = CheckLine {
        ok: true,
        name: "Bot: reply",
        elapsed: started.elapsed(),
        detail: format!("sendMessage round trip{delivery}"),
    };
    let mut lines = vec![reply];
    lines.extend(run_checks(state, bot).await);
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
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("off"));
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
        bot_metrics,
        process,
        worker_stats,
        cache_lookup,
        cpu_engines,
        loudness,
    ) = tokio::join!(
        timed("Telegram", check_telegram(state, bot)),
        timed("Postgres + queue", check_postgres(state)),
        timed("Worker", check_worker(state, &http, worker_url.as_deref())),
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
        check_bot_metrics(state, &http),
        timed("Bot process", check_process(state)),
        check_worker_stats(state),
        timed("Cache lookup", check_cache_lookup(state)),
        bench_cpu_engines(state),
        bench_loudness(state),
    );
    let [url_parser, cover_resize, collage_render] = cpu_engines;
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
        bot_metrics,
        process,
        worker_stats,
        cache_lookup,
        url_parser,
        cover_resize,
        collage_render,
        loudness,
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
    let mut text = if line.elapsed.is_zero() {
        format!("{mark} {}", escape_html(line.name))
    } else {
        format!(
            "{mark} {} · <b>{}</b>",
            escape_html(line.name),
            millis(line.elapsed)
        )
    };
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
    let micros = duration.as_secs_f64() * 1_000_000.0;
    if micros < 10.0 {
        format!("{micros:.2} µs")
    } else if micros < 1_000.0 {
        format!("{micros:.0} µs")
    } else if micros < 10_000.0 {
        format!("{:.1} ms", micros / 1_000.0)
    } else {
        format!("{} ms", duration.as_millis())
    }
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

/// Worker liveness from its Postgres heartbeat, plus `GET WORKER_HEALTH_URL`
/// when the operator set one.
async fn check_worker(
    state: &AppState,
    http: &reqwest::Client,
    health_url: Option<&str>,
) -> Result<String, String> {
    let raw = state
        .db
        .get_meta(WORKER_HEARTBEAT_KEY)
        .await
        .map_err(|error| format!("heartbeat query failed: {error}"))?;
    let heartbeat = describe_heartbeat(raw.as_deref(), common::time::unix_now());
    let Some(url) = health_url else {
        return heartbeat;
    };
    let http_part = match http_probe(http, url).await {
        Ok(probe) => {
            let body = String::from_utf8_lossy(&probe.body);
            let text = format!("healthz HTTP {} {}", probe.status, shorten(body.trim(), 40));
            if probe.is_success() {
                Ok(text)
            } else {
                Err(text)
            }
        }
        Err(error) => Err(format!("healthz {error}")),
    };
    match (heartbeat, http_part) {
        (Ok(beat), Ok(http)) => Ok(format!("{beat} · {http}")),
        (Ok(beat), Err(http)) | (Err(beat), Ok(http)) | (Err(beat), Err(http)) => {
            Err(format!("{beat} · {http}"))
        }
    }
}

/// What the worker publishes in its heartbeat row: liveness plus the
/// latency of its own Rust pipeline, read from its Prometheus histograms.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkerHeartbeat {
    /// Unix seconds of the last write.
    pub at: i64,
    pub worker: String,
    pub rss_mb: Option<f64>,
    pub downloads: Option<LatencyStats>,
    pub uploads: Option<LatencyStats>,
    pub download_errors: u64,
}

/// Count and latency quantiles of one histogram since process start.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LatencyStats {
    pub count: u64,
    pub avg_secs: f64,
    pub p50_secs: f64,
    pub p95_secs: f64,
}

/// Build the worker's heartbeat from its own `/metrics` text.
pub fn worker_heartbeat(now: i64, worker_id: &str, metrics_text: &str) -> WorkerHeartbeat {
    WorkerHeartbeat {
        at: now,
        worker: worker_id.to_owned(),
        rss_mb: process_rss_mb(),
        downloads: histogram_stats(metrics_text, "music_bot_download_seconds"),
        uploads: histogram_stats(metrics_text, "music_bot_upload_seconds"),
        download_errors: counter_total(metrics_text, "music_bot_download_errors_total") as u64,
    }
}

fn parse_heartbeat(raw: Option<&str>) -> Result<WorkerHeartbeat, String> {
    let raw = raw.ok_or_else(|| {
        "no heartbeat yet: the worker is not running or predates 4.3.3".to_owned()
    })?;
    serde_json::from_str(raw).map_err(|_| "unreadable heartbeat".to_owned())
}

fn describe_heartbeat(raw: Option<&str>, now: i64) -> Result<String, String> {
    let beat = parse_heartbeat(raw)?;
    let age = (now - beat.at).max(0);
    let worker: String = beat.worker.chars().take(8).collect();
    let mut text = format!("heartbeat {} ago · worker {worker}", human_age(age));
    if let Some(rss) = beat.rss_mb {
        text.push_str(&format!(" · RSS {rss:.0} MB"));
    }
    if age <= WORKER_HEARTBEAT_STALE_SECS {
        Ok(text)
    } else {
        Err(format!("last {text}: no worker is taking jobs"))
    }
}

fn human_age(secs: i64) -> String {
    match secs {
        0..=119 => format!("{secs} s"),
        120..=7_199 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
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

// ------------------------------------------- bot's own speed and engines ---

/// Handler and inline latency since process start, from the bot's own
/// Prometheus histograms. The bold time is the median handler latency.
async fn check_bot_metrics(state: &AppState, http: &reqwest::Client) -> CheckLine {
    let name = "Bot: handlers (since start)";
    let Some(addr) = state.config.metrics_addr else {
        return CheckLine {
            ok: true,
            name,
            elapsed: Duration::ZERO,
            detail: "metrics are off (METRICS_ADDR)".to_owned(),
        };
    };
    let host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        addr.ip().to_string()
    };
    let url = format!("http://{host}:{}/metrics", addr.port());
    let text = match http_probe(http, &url).await {
        Ok(probe) if probe.is_success() => String::from_utf8_lossy(&probe.body).into_owned(),
        Ok(probe) => {
            return CheckLine {
                ok: false,
                name,
                elapsed: Duration::ZERO,
                detail: format!("own /metrics HTTP {}", probe.status),
            };
        }
        Err(error) => {
            return CheckLine {
                ok: false,
                name,
                elapsed: Duration::ZERO,
                detail: format!("own /metrics: {error}"),
            };
        }
    };
    let Some(requests) = histogram_stats(&text, "music_bot_request_seconds") else {
        return CheckLine {
            ok: true,
            name,
            elapsed: Duration::ZERO,
            detail: "no requests since start".to_owned(),
        };
    };
    let mut detail = format!(
        "median · {} requests · avg {} · p95 {}",
        requests.count,
        secs_short(requests.avg_secs),
        secs_short(requests.p95_secs)
    );
    if let Some(inline) = histogram_stats(&text, "music_bot_inline_seconds") {
        detail.push_str(&format!(
            " · inline p50 {}, p95 {}",
            secs_short(inline.p50_secs),
            secs_short(inline.p95_secs)
        ));
    }
    let total = counter_total(&text, "music_bot_requests_total");
    if total > 0.0 {
        let hits = counter_total(&text, "music_bot_cache_hits_total");
        detail.push_str(&format!(
            " · cache hits {:.0}%",
            (hits / total * 100.0).min(100.0)
        ));
    }
    CheckLine {
        ok: true,
        name,
        elapsed: Duration::from_secs_f64(requests.p50_secs),
        detail,
    }
}

async fn check_process(state: &AppState) -> Result<String, String> {
    let mut detail = format!("uptime {}", state.uptime());
    if let Some(rss) = process_rss_mb() {
        detail.push_str(&format!(" · RSS {rss:.0} MB"));
    }
    if let Some(threads) = proc_status_field("Threads:") {
        detail.push_str(&format!(" · {threads} threads"));
    }
    Ok(detail)
}

/// The worker's download/upload latency, published in its heartbeat. The
/// bold time is the median cold download.
async fn check_worker_stats(state: &AppState) -> CheckLine {
    let name = "Worker: downloads (since start)";
    let raw = state.db.get_meta(WORKER_HEARTBEAT_KEY).await;
    let beat = match raw {
        Ok(raw) => parse_heartbeat(raw.as_deref()),
        Err(error) => Err(format!("heartbeat query failed: {error}")),
    };
    let beat = match beat {
        Ok(beat) => beat,
        Err(detail) => {
            return CheckLine {
                ok: false,
                name,
                elapsed: Duration::ZERO,
                detail,
            };
        }
    };
    let Some(downloads) = beat.downloads else {
        return CheckLine {
            ok: true,
            name,
            elapsed: Duration::ZERO,
            detail: "no downloads since the worker started".to_owned(),
        };
    };
    let mut detail = format!(
        "median · {} downloads · avg {} · p95 {}",
        downloads.count,
        secs_short(downloads.avg_secs),
        secs_short(downloads.p95_secs)
    );
    if let Some(uploads) = beat.uploads {
        detail.push_str(&format!(
            " · upload p50 {}, p95 {}",
            secs_short(uploads.p50_secs),
            secs_short(uploads.p95_secs)
        ));
    }
    if beat.download_errors > 0 {
        detail.push_str(&format!(" · {} failed", beat.download_errors));
    }
    CheckLine {
        ok: true,
        name,
        elapsed: Duration::from_secs_f64(downloads.p50_secs),
        detail,
    }
}

/// One track-cache lookup (the fast path every repeat request takes).
async fn check_cache_lookup(state: &AppState) -> Result<String, String> {
    let key = common::domain::TrackKey::new(format!(
        "youtube:selftest-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let hit = state
        .manager
        .get_cached(&key, 320)
        .await
        .map_err(|error| error.to_string())?;
    Ok(if hit.is_some() {
        "unexpected hit for a random key".to_owned()
    } else {
        "Postgres track cache (miss for a random key)".to_owned()
    })
}

const URL_SAMPLES: [&str; 8] = [
    "https://www.youtube.com/watch?v=jNQXAC9IVRw",
    "https://youtu.be/jNQXAC9IVRw",
    "https://music.youtube.com/watch?v=jNQXAC9IVRw",
    "https://open.spotify.com/track/11dFghVXANMlKmJXsNCbNl",
    "https://www.deezer.com/track/3135556",
    "https://soundcloud.com/artist/track",
    "https://music.apple.com/us/album/x/1440833098?i=1440833523",
    "Metallica — Nothing Else Matters",
];
const URL_ROUNDS: usize = 2_000;

/// CPU-bound engines run one after another on one blocking thread, so they
/// do not skew each other's timings.
async fn bench_cpu_engines(state: &AppState) -> [CheckLine; 3] {
    let dir = state.config.tmp_dir.clone();
    tokio::task::spawn_blocking(move || {
        [
            bench_url_parser_sync(),
            bench_cover_resize_sync(),
            bench_collage_sync(&dir),
        ]
    })
    .await
    .unwrap_or_else(|error| {
        [
            failed_bench("Rust: link parser", &error),
            failed_bench("Rust: cover resize", &error),
            failed_bench("Rust: collage 3×3", &error),
        ]
    })
}

/// Offline link → provider/key parsing, the first step of every request.
fn bench_url_parser_sync() -> CheckLine {
    let started = Instant::now();
    for _ in 0..URL_ROUNDS {
        for sample in URL_SAMPLES {
            std::hint::black_box(providers::key_from_input(std::hint::black_box(sample)));
        }
    }
    let total = started.elapsed();
    let ops = (URL_ROUNDS * URL_SAMPLES.len()) as u32;
    CheckLine {
        ok: true,
        name: "Rust: link parser",
        elapsed: total / ops,
        detail: format!("per link · {ops} links in {}", millis(total)),
    }
}

fn synthetic_jpeg(side: u32, seed: u32) -> Option<Vec<u8>> {
    let image = image::RgbImage::from_fn(side, side, |x, y| {
        image::Rgb([
            ((x + seed * 37) % 256) as u8,
            ((y + seed * 53) % 256) as u8,
            ((x ^ y) % 256) as u8,
        ])
    });
    let mut out = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut out),
            image::ImageFormat::Jpeg,
        )
        .ok()?;
    Some(out)
}

/// Decode + resize + re-encode of album art, done for every delivered track.
fn bench_cover_resize_sync() -> CheckLine {
    let name = "Rust: cover resize";
    let Some(source) = synthetic_jpeg(1000, 1) else {
        return failed_bench(name, "cannot build a test JPEG");
    };
    const ROUNDS: u32 = 3;
    let started = Instant::now();
    let mut last = None;
    for _ in 0..ROUNDS {
        last = collage::downscale_cover(&source, 320);
    }
    let per = started.elapsed() / ROUNDS;
    match last {
        Some(out) => CheckLine {
            ok: true,
            name,
            elapsed: per,
            detail: format!(
                "per cover · 1000×1000 JPEG {} → 320 px {}",
                size(source.len()),
                size(out.len())
            ),
        },
        None => failed_bench(name, "downscale returned nothing"),
    }
}

/// `/collage` renderer: 9 cover decodes, canvas drawing and PNG encode.
fn bench_collage_sync(dir: &std::path::Path) -> CheckLine {
    let name = "Rust: collage 3×3";
    let items: Option<Vec<collage::CollageItem>> = (0..9u32)
        .map(|index| {
            synthetic_jpeg(400, index).map(|cover| collage::CollageItem {
                name: format!("Track {index}"),
                secondary: Some("Artist".to_owned()),
                playcount: u64::from(100 - index),
                cover: Some(cover.into()),
            })
        })
        .collect();
    let Some(items) = items else {
        return failed_bench(name, "cannot build test covers");
    };
    if let Err(error) = std::fs::create_dir_all(dir) {
        return failed_bench(name, error);
    }
    let path = dir.join(format!("selftest-{}.png", uuid::Uuid::new_v4().simple()));
    let started = Instant::now();
    let result = collage::render("Self-test", &items, 3, &path);
    let elapsed = started.elapsed();
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    let _ = std::fs::remove_file(&path);
    match result {
        Ok(()) => CheckLine {
            ok: true,
            name,
            elapsed,
            detail: format!("9 covers → PNG {}", size(bytes as usize)),
        },
        Err(error) => failed_bench(name, error),
    }
}

async fn bench_loudness(state: &AppState) -> CheckLine {
    bench_loudness_in(&state.config.tmp_dir).await
}

/// `/normalize` engine: pure-Rust EBU R128 loudness + true peak over 10 s of
/// generated 44.1 kHz stereo audio.
async fn bench_loudness_in(dir: &std::path::Path) -> CheckLine {
    let name = "Rust: loudness EBU R128";
    const SECONDS: u32 = 10;
    let path = dir.join(format!("selftest-{}.wav", uuid::Uuid::new_v4().simple()));
    if let Err(error) = tokio::fs::create_dir_all(dir).await {
        return failed_bench(name, error);
    }
    if let Err(error) = tokio::fs::write(&path, sine_wav(SECONDS)).await {
        return failed_bench(name, error);
    }
    let started = Instant::now();
    let gain = audio::compute_normalization_gain_db(path.clone(), -14.0, -1.0).await;
    let elapsed = started.elapsed();
    let _ = tokio::fs::remove_file(&path).await;
    match gain {
        Some(gain) => CheckLine {
            ok: true,
            name,
            elapsed,
            detail: format!(
                "{SECONDS} s of audio · {:.0}× realtime · gain {gain:+.1} dB",
                f64::from(SECONDS) / elapsed.as_secs_f64().max(1e-6)
            ),
        },
        None => failed_bench(name, "analysis returned nothing"),
    }
}

/// 16-bit PCM stereo WAV with a 440 Hz tone at about -12 dBFS.
fn sine_wav(seconds: u32) -> Vec<u8> {
    const RATE: u32 = 44_100;
    const CHANNELS: u16 = 2;
    let frames = RATE * seconds;
    let data_len = frames * u32::from(CHANNELS) * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * u32::from(CHANNELS) * 2).to_le_bytes());
    out.extend_from_slice(&(CHANNELS * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        let phase = f64::from(frame) * 440.0 * std::f64::consts::TAU / f64::from(RATE);
        let sample = (phase.sin() * 0.25 * f64::from(i16::MAX)) as i16;
        for _ in 0..CHANNELS {
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
    out
}

fn failed_bench(name: &'static str, error: impl std::fmt::Display) -> CheckLine {
    CheckLine {
        ok: false,
        name,
        elapsed: Duration::ZERO,
        detail: error.to_string(),
    }
}

/// Seconds as a compact human value: `85 ms`, `1.24 s`.
fn secs_short(seconds: f64) -> String {
    if seconds < 1.0 {
        format!("{:.0} ms", seconds * 1000.0)
    } else {
        format!("{seconds:.2} s")
    }
}

fn proc_status_field(field: &str) -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .map(|value| value.trim().to_owned())
}

/// Resident memory of this process (Linux), in MB.
pub fn process_rss_mb() -> Option<f64> {
    let value = proc_status_field("VmRSS:")?;
    let kb: f64 = value.split_whitespace().next()?.parse().ok()?;
    Some(kb / 1024.0)
}

/// Sum of a counter over all label sets in Prometheus text format.
pub fn counter_total(text: &str, name: &str) -> f64 {
    text.lines()
        .filter_map(|line| metric_sample(line, name))
        .map(|(_, value)| value)
        .sum()
}

/// `metric{labels} value` → (labels, value) when the metric name matches.
fn metric_sample<'a>(line: &'a str, name: &str) -> Option<(&'a str, f64)> {
    let rest = line.strip_prefix(name)?;
    let (labels, value) = if let Some(inner) = rest.strip_prefix('{') {
        let close = inner.find('}')?;
        (&inner[..close], &inner[close + 1..])
    } else if rest.starts_with(' ') {
        ("", rest)
    } else {
        return None;
    };
    let value = value.split_whitespace().next()?.parse::<f64>().ok()?;
    Some((labels, value))
}

/// Count, mean and p50/p95 (linear interpolation inside buckets, like
/// PromQL's `histogram_quantile`) of a histogram summed over label sets.
/// `None` when the histogram has no samples.
pub fn histogram_stats(text: &str, name: &str) -> Option<LatencyStats> {
    let bucket_name = format!("{name}_bucket");
    let mut buckets: Vec<(f64, f64)> = Vec::new();
    for (labels, value) in text
        .lines()
        .filter_map(|line| metric_sample(line, &bucket_name))
    {
        let le = labels.split(',').find_map(|pair| {
            let raw = pair.trim().strip_prefix("le=")?.trim_matches('"');
            if raw == "+Inf" {
                Some(f64::INFINITY)
            } else {
                raw.parse::<f64>().ok()
            }
        })?;
        match buckets.iter_mut().find(|(bound, _)| *bound == le) {
            Some((_, count)) => *count += value,
            None => buckets.push((le, value)),
        }
    }
    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let count = counter_total(text, &format!("{name}_count"));
    if count <= 0.0 || buckets.is_empty() {
        return None;
    }
    let sum = counter_total(text, &format!("{name}_sum"));
    let quantile = |q: f64| {
        let rank = q * count;
        let mut lower_bound = 0.0;
        let mut lower_count = 0.0;
        for &(bound, cumulative) in &buckets {
            if cumulative >= rank {
                if bound.is_infinite() {
                    return lower_bound;
                }
                let in_bucket = cumulative - lower_count;
                if in_bucket <= 0.0 {
                    return bound;
                }
                return lower_bound + (bound - lower_bound) * (rank - lower_count) / in_bucket;
            }
            lower_bound = bound;
            lower_count = cumulative;
        }
        lower_bound
    };
    Some(LatencyStats {
        count: count as u64,
        avg_secs: sum / count,
        p50_secs: quantile(0.5),
        p95_secs: quantile(0.95),
    })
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

    fn beat_json(at: i64, worker: &str) -> String {
        serde_json::to_string(&WorkerHeartbeat {
            at,
            worker: worker.to_owned(),
            rss_mb: Some(84.6),
            ..WorkerHeartbeat::default()
        })
        .unwrap()
    }

    #[test]
    fn heartbeat_age_decides_worker_status() {
        let now = 1_000_000;
        let fresh = describe_heartbeat(Some(&beat_json(now - 12, "abcdef0123456789")), now);
        assert_eq!(
            fresh,
            Ok("heartbeat 12 s ago · worker abcdef01 · RSS 85 MB".to_owned())
        );
        let stale = describe_heartbeat(Some(&beat_json(now - 600, "w")), now).unwrap_err();
        assert!(stale.contains("10 min ago"), "{stale}");
        assert!(describe_heartbeat(None, now).is_err());
        assert!(describe_heartbeat(Some("garbage"), now).is_err());
    }

    const METRICS: &str = "\
# TYPE music_bot_request_seconds histogram
music_bot_request_seconds_bucket{kind=\"text\",le=\"0.01\"} 2
music_bot_request_seconds_bucket{kind=\"text\",le=\"0.1\"} 8
music_bot_request_seconds_bucket{kind=\"text\",le=\"1\"} 10
music_bot_request_seconds_bucket{kind=\"text\",le=\"+Inf\"} 10
music_bot_request_seconds_sum{kind=\"text\"} 0.9
music_bot_request_seconds_count{kind=\"text\"} 10
music_bot_request_seconds_bucket{kind=\"callback\",le=\"0.01\"} 0
music_bot_request_seconds_bucket{kind=\"callback\",le=\"0.1\"} 0
music_bot_request_seconds_bucket{kind=\"callback\",le=\"1\"} 10
music_bot_request_seconds_bucket{kind=\"callback\",le=\"+Inf\"} 10
music_bot_request_seconds_sum{kind=\"callback\"} 5.1
music_bot_request_seconds_count{kind=\"callback\"} 10
music_bot_requests_total{kind=\"text\"} 10
music_bot_requests_total{kind=\"callback\"} 10
music_bot_cache_hits_total 5
";

    #[test]
    fn histograms_merge_label_sets_and_interpolate_quantiles() {
        let stats = histogram_stats(METRICS, "music_bot_request_seconds").unwrap();
        assert_eq!(stats.count, 20);
        assert!((stats.avg_secs - 0.3).abs() < 1e-9);
        // Merged cumulative buckets: ≤0.01 → 2, ≤0.1 → 8, ≤1 → 20.
        // 10th of 20 sits in (0.1, 1]: 0.1 + 0.9 × 2/12 = 0.25.
        assert!((stats.p50_secs - 0.25).abs() < 1e-9, "{}", stats.p50_secs);
        // 19th of 20: 0.1 + 0.9 × 11/12 = 0.925.
        assert!((stats.p95_secs - 0.925).abs() < 1e-9, "{}", stats.p95_secs);
        assert!(histogram_stats(METRICS, "music_bot_inline_seconds").is_none());
        assert_eq!(counter_total(METRICS, "music_bot_requests_total"), 20.0);
        assert_eq!(counter_total(METRICS, "music_bot_cache_hits_total"), 5.0);
    }

    #[test]
    fn worker_heartbeat_reads_its_histograms() {
        let text = METRICS.replace("music_bot_request_seconds", "music_bot_download_seconds");
        let beat = worker_heartbeat(7, "id", &text);
        assert_eq!(beat.at, 7);
        assert_eq!(beat.downloads.map(|stats| stats.count), Some(20));
        assert!(beat.uploads.is_none());
        let round = parse_heartbeat(Some(&serde_json::to_string(&beat).unwrap())).unwrap();
        assert_eq!(round, beat);
    }

    #[test]
    fn rust_engine_benchmarks_run() {
        let url = bench_url_parser_sync();
        assert!(url.ok, "{url:?}");
        let cover = bench_cover_resize_sync();
        assert!(cover.ok, "{cover:?}");
        let dir = tempfile::tempdir().unwrap();
        let collage = bench_collage_sync(dir.path());
        assert!(collage.ok, "{collage:?}");
    }

    #[tokio::test]
    async fn loudness_benchmark_runs_on_a_generated_wav() {
        let dir = tempfile::tempdir().unwrap();
        let line = bench_loudness_in(dir.path()).await;
        assert!(line.ok, "{line:?}");
        assert!(line.detail.contains("realtime"), "{}", line.detail);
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
