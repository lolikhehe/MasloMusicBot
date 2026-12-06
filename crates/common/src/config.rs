//! Environment-only configuration. Invalid or unsafe values fail fast at
//! startup instead of surfacing in the middle of a download.

use crate::domain::{Lang, Provider};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct Config {
    pub token: String,
    pub telegram_api_url: Option<String>,
    pub database_url: String,
    pub tmp_dir: PathBuf,
    pub enabled_providers: HashSet<Provider>,
    pub search_providers: HashSet<Provider>,
    pub max_duration_secs: u64,
    pub max_file_mb: u64,
    /// Cap on tracks per collection (album/playlist) per the spec (default 25).
    pub max_collection_tracks: usize,
    /// Per-user cap on concurrently active downloads (spec: e.g. 2).
    pub max_active_downloads_per_user: usize,
    pub rate_limit_per_min: u32,
    /// Inline queries fire once per keystroke; a separate (looser) budget.
    pub rate_limit_inline_per_min: u32,
    /// Optional AcoustID API key; enables sound-based recognition of uploaded
    /// audio via Chromaprint (fpcalc) + the AcoustID lookup API.
    pub acoustid_api_key: Option<String>,
    pub max_concurrent_downloads: usize,
    pub admins: HashSet<i64>,
    pub default_lang: Lang,
    pub storage_chat_id: Option<i64>,
    pub ytdlp_path: String,
    pub ffmpeg_path: String,
    pub log_level: String,
    pub log_json: bool,
    pub metrics_addr: Option<SocketAddr>,
    pub download_timeout: Duration,
    pub metadata_timeout: Duration,
    pub bot_api_wait: Duration,
    /// Public lyrics APIs (no token, no scraping). Overridable for local mocks.
    pub lrclib_base_url: String,
    pub lyrics_ovh_base_url: String,
    /// When set, the bot receives updates via webhook instead of long polling.
    /// Required for running more than one replica behind a load balancer.
    pub webhook_url: Option<url::Url>,
    /// Local address the webhook HTTP server binds to (default 0.0.0.0:8080).
    pub webhook_addr: SocketAddr,
    /// Optional secret token; when unset teloxide generates one.
    pub webhook_secret: Option<String>,
    /// Max simultaneous HTTPS connections Telegram opens to the webhook (1-100).
    pub webhook_max_connections: u8,
    /// Max concurrent metadata/search ytdlprs probe subprocesses.
    pub ytdlp_metadata_concurrency: usize,
    /// Concurrent fragment downloads (`-N`) per ytdlprs invocation.
    pub ytdlp_concurrent_fragments: u8,
    /// Max worker threads passed to ffmpeg (`-threads`).
    pub ffmpeg_threads: u8,
    /// Max concurrent collage renders & cover fan-outs.
    pub collage_concurrency: usize,
    /// Max jobs a worker claims into memory at once.
    pub worker_drain_cap: usize,
    /// Tightens in-memory cache bounds for small (256-512 MB) containers.
    pub low_memory: bool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let token = env_required("TELOXIDE_TOKEN")?;
        if token.trim().is_empty() {
            bail!("TELOXIDE_TOKEN is empty");
        }

        let telegram_api_url = env_optional("TELEGRAM_API_URL")
            .map(|value| validate_http_url("TELEGRAM_API_URL", &value))
            .transpose()?;

        let database_url = match env_optional("DATABASE_URL") {
            Some(value) => validate_database_url(&value)?,
            None => "sqlite://data/bot.db".to_owned(),
        };

        let enabled_providers = parse_providers(
            &env_optional("ENABLED_PROVIDERS").unwrap_or_else(|| "all".to_owned()),
            Provider::ALL.as_slice(),
        )?;
        // Search sources the operator allows bot-wide. Default is everything
        // that can be searched anonymously; set SEARCH_PROVIDERS=youtube to
        // pin the old behavior. Spotify is not searchable without OAuth.
        let search_providers = parse_providers(
            &env_optional("SEARCH_PROVIDERS")
                .unwrap_or_else(|| "youtube,soundcloud,deezer".to_owned()),
            &[
                Provider::YouTube,
                Provider::YouTubeMusic,
                Provider::SoundCloud,
                Provider::Deezer,
            ],
        )?;

        // MAX_COLLECTION_TRACKS is the spec name (§9 stage 6), default 25;
        // MAX_ALBUM_TRACKS is the legacy alias kept for compatibility.
        let collection_default = env_optional("MAX_ALBUM_TRACKS")
            .map(|v| v.parse::<usize>().context("MAX_ALBUM_TRACKS"))
            .transpose()?
            .unwrap_or(25);
        let max_collection_tracks = env_parse("MAX_COLLECTION_TRACKS", collection_default)?;
        let max_active_downloads_per_user = env_parse("MAX_ACTIVE_DOWNLOADS_PER_USER", 2usize)?;
        let max_concurrent_downloads = env_parse("MAX_CONCURRENT_DOWNLOADS", 4usize)?;
        if max_collection_tracks == 0 || max_collection_tracks > 50 {
            bail!("MAX_COLLECTION_TRACKS must be between 1 and 50");
        }
        if max_active_downloads_per_user == 0 || max_active_downloads_per_user > 16 {
            bail!("MAX_ACTIVE_DOWNLOADS_PER_USER must be between 1 and 16");
        }
        if max_concurrent_downloads == 0 || max_concurrent_downloads > 64 {
            bail!("MAX_CONCURRENT_DOWNLOADS must be between 1 and 64");
        }

        let metrics_addr = match env_optional("METRICS_ADDR") {
            None => Some("0.0.0.0:9090".parse().context("METRICS_ADDR")?),
            Some(value) if value.is_empty() || value.eq_ignore_ascii_case("off") => None,
            Some(value) => Some(value.parse().context("METRICS_ADDR must be host:port")?),
        };

        let admins = env_optional("ADMINS")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(|part| {
                        part.parse::<i64>()
                            .with_context(|| format!("invalid admin id: {part}"))
                    })
                    .collect::<Result<HashSet<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        if admins.is_empty() {
            warn!("ADMINS is empty or unset; every admin command will be denied (fail-closed)");
        }

        let storage_chat_id = env_optional("STORAGE_CHAT_ID")
            .map(|value| {
                value
                    .trim()
                    .parse::<i64>()
                    .with_context(|| format!("STORAGE_CHAT_ID must be a numeric chat id: {value}"))
            })
            .transpose()?;

        let acoustid_api_key = env_optional("ACOUSTID_API_KEY");

        let webhook_url = env_optional("WEBHOOK_URL")
            .map(|value| url::Url::parse(&value).with_context(|| format!("WEBHOOK_URL: {value}")))
            .transpose()?;
        if let Some(url) = &webhook_url
            && !matches!(url.scheme(), "https" | "http")
        {
            bail!("WEBHOOK_URL must be http(s)");
        }
        let webhook_secret = env_optional("WEBHOOK_SECRET");
        if let Some(secret) = &webhook_secret
            && (!(1..=256).contains(&secret.len())
                || !secret
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'))
        {
            bail!("WEBHOOK_SECRET must be 1-256 chars of [A-Za-z0-9_-]");
        }
        let webhook_max_connections = env_parse("WEBHOOK_MAX_CONNECTIONS", 40u8)?;
        if !(1..=100).contains(&webhook_max_connections) {
            bail!("WEBHOOK_MAX_CONNECTIONS must be between 1 and 100");
        }
        let ytdlp_metadata_concurrency =
            env_parse("YTDLP_METADATA_CONCURRENCY", 3usize)?.clamp(1, 16);
        let ytdlp_concurrent_fragments = env_parse("YTDLP_CONCURRENT_FRAGMENTS", 2u8)?.clamp(1, 8);
        let ffmpeg_threads = env_parse("FFMPEG_THREADS", 2u8)?.clamp(1, 16);
        let collage_concurrency = env_parse("COLLAGE_CONCURRENCY", 2usize)?.clamp(1, 8);
        let worker_drain_cap = env_parse("WORKER_DRAIN_CAP", 6usize)?.clamp(1, 32);
        let low_memory = env_optional("LOW_MEMORY")
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));

        let mut tmp_dir =
            PathBuf::from(env_optional("TMP_DIR").unwrap_or_else(|| "./data/tmp".to_owned()));
        if tmp_dir.as_os_str().is_empty() {
            tmp_dir = PathBuf::from("./data/tmp");
        }

        Ok(Self {
            token,
            telegram_api_url,
            database_url,
            tmp_dir,
            enabled_providers,
            search_providers,
            max_duration_secs: env_parse("MAX_DURATION_SECS", 1200u64)?,
            max_file_mb: env_parse("MAX_FILE_MB", 100u64)?.clamp(1, 2000),
            max_collection_tracks,
            max_active_downloads_per_user,
            rate_limit_per_min: env_parse("RATE_LIMIT_PER_MIN", 10u32)?,
            rate_limit_inline_per_min: env_parse("RATE_LIMIT_INLINE_PER_MIN", 120u32)?,
            max_concurrent_downloads,
            admins,
            storage_chat_id,
            acoustid_api_key,
            default_lang: env_optional("DEFAULT_LANG")
                .and_then(|value| Lang::from_code(&value))
                .unwrap_or(Lang::En),
            ytdlp_path: env_optional("YTDLPRS_PATH")
                .or_else(|| env_optional("YTDLP_PATH"))
                .unwrap_or_else(|| "ytdlprs".to_owned()),
            ffmpeg_path: env_optional("FFMPEG_PATH").unwrap_or_else(|| "ffmpeg".to_owned()),
            log_level: env_optional("LOG_LEVEL").unwrap_or_else(|| "info".to_owned()),
            log_json: env_optional("LOG_FORMAT")
                .map(|value| value.eq_ignore_ascii_case("json"))
                .unwrap_or(false),
            metrics_addr,
            download_timeout: Duration::from_secs(env_parse("DOWNLOAD_TIMEOUT_SECS", 300u64)?),
            metadata_timeout: Duration::from_secs(env_parse("METADATA_TIMEOUT_SECS", 30u64)?),
            bot_api_wait: Duration::from_secs(env_parse("BOT_API_WAIT_SECS", 20u64)?),
            lrclib_base_url: env_optional("LRCLIB_BASE_URL")
                .unwrap_or_else(|| "https://lrclib.net".to_owned())
                .trim_end_matches('/')
                .to_owned(),
            lyrics_ovh_base_url: env_optional("LYRICS_OVH_BASE_URL")
                .unwrap_or_else(|| "https://api.lyrics.ovh/v1".to_owned())
                .trim_end_matches('/')
                .to_owned(),
            webhook_url,
            webhook_addr: env_parse("WEBHOOK_ADDR", "0.0.0.0:8080".parse::<SocketAddr>()?)?,
            webhook_secret,
            webhook_max_connections,
            ytdlp_metadata_concurrency,
            ytdlp_concurrent_fragments,
            ffmpeg_threads,
            collage_concurrency,
            worker_drain_cap,
            low_memory,
        })
    }

    pub fn is_admin(&self, user_id: i64) -> bool {
        self.admins.contains(&user_id)
    }

    pub fn provider_enabled(&self, provider: Provider) -> bool {
        self.enabled_providers.contains(&provider)
    }

    pub fn max_file_bytes(&self) -> u64 {
        // The ceiling depends on which Bot API endpoint serves the upload:
        // cloud api.telegram.org rejects audio above 50 MB; the bundled local
        // server (TELEGRAM_API_URL set, docker compose --profile local) uses
        // MTProto and accepts up to ~2 GB. The env value can never exceed the
        // active mode's ceiling.
        let ceiling = if self.telegram_api_url.is_some() {
            2_000_000_000
        } else {
            49_000_000
        };
        self.max_file_mb.saturating_mul(1_000_000).min(ceiling)
    }
}

fn env_optional(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_required(key: &str) -> Result<String> {
    env_optional(key).with_context(|| format!("{key} is required"))
}

fn env_parse<T>(key: &str, default: T) -> Result<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    match env_optional(key) {
        Some(value) => value
            .parse::<T>()
            .map_err(|error| anyhow::anyhow!("{key}={}: {error}", clip(&value))),
        None => Ok(default),
    }
}

/// Capped, password-free echo of a bad value for error messages.
fn clip(value: &str) -> String {
    const LIMIT: usize = 64;
    let mut chars = value.chars();
    let head: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Postgres-only at runtime; the sqlite URL is the unset fallback. The value is
/// never echoed in errors because it carries the password.
fn validate_database_url(value: &str) -> Result<String> {
    if !(value.starts_with("postgres://") || value.starts_with("postgresql://")) {
        bail!("DATABASE_URL must start with postgres:// or postgresql://");
    }
    let parsed = url::Url::parse(value)
        .map_err(|_| anyhow::anyhow!("DATABASE_URL is not a valid postgres URL"))?;
    if parsed.host_str().is_none() {
        // Hostless URLs are valid when the socket path rides in the query:
        // `postgresql:///db?host=/var/run/postgresql`.
        if parsed.query().is_some_and(|q| q.contains("host=")) {
            return Ok(value.to_owned());
        }
        bail!("DATABASE_URL must include a host");
    }
    Ok(value.to_owned())
}

/// Accept the legacy scheme-less form (`host:port`) by prefixing http, then
/// require a real http(s) URL with a host so bad values fail at startup.
fn validate_http_url(key: &str, value: &str) -> Result<String> {
    if value.chars().any(char::is_whitespace) {
        bail!("{key} must not contain whitespace");
    }
    let normalized = if value.contains("://") {
        value.trim_end_matches('/').to_owned()
    } else {
        format!("http://{}", value.trim_end_matches('/'))
    };
    let parsed = url::Url::parse(&normalized)
        .map_err(|_| anyhow::anyhow!("{key} is not a valid http(s) URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!("{key} must be an http(s) URL with a host");
    }
    Ok(normalized)
}

fn parse_providers(value: &str, allowed: &[Provider]) -> Result<HashSet<Provider>> {
    let mut result = HashSet::new();
    if value.trim().eq_ignore_ascii_case("all") {
        return Ok(allowed.iter().copied().collect());
    }
    for part in value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let provider = Provider::from_str(part)
            .map_err(|_| anyhow::anyhow!("unknown provider in ENABLED_PROVIDERS: {part}"))?;
        if !allowed.contains(&provider) {
            bail!("provider {} is not supported here", provider);
        }
        result.insert(provider);
    }
    if result.is_empty() {
        bail!("at least one provider must be enabled");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_provider_lists() {
        let parsed = parse_providers("youtube, soundcloud,spotify", Provider::ALL.as_slice())
            .expect("providers");
        assert!(parsed.contains(&Provider::YouTube));
        assert!(parsed.contains(&Provider::SoundCloud));
        assert!(parsed.contains(&Provider::Spotify));
        assert!(!parsed.contains(&Provider::Deezer));
    }

    #[test]
    fn search_only_allows_youtube() {
        assert!(parse_providers("soundcloud", &[Provider::YouTube]).is_err());
    }

    #[test]
    fn database_url_requires_postgres_scheme_and_host() {
        assert!(validate_database_url("postgresql://u:p@db:5432/bot").is_ok());
        assert!(validate_database_url("postgres://db/bot").is_ok());
        assert!(validate_database_url("sqlite://data/bot.db").is_err());
        assert!(validate_database_url("postgresql://").is_err());
        let err = validate_database_url("mysql://secret@db/bot")
            .unwrap_err()
            .to_string();
        assert!(err.contains("DATABASE_URL"));
        assert!(!err.contains("secret"));
    }

    #[test]
    fn telegram_api_url_requires_http_host() {
        assert_eq!(
            validate_http_url("TELEGRAM_API_URL", "host:8081/").unwrap(),
            "http://host:8081"
        );
        assert!(validate_http_url("TELEGRAM_API_URL", "https://api.example.org").is_ok());
        assert!(validate_http_url("TELEGRAM_API_URL", "ftp://host").is_err());
        assert!(validate_http_url("TELEGRAM_API_URL", "http://").is_err());
        assert!(validate_http_url("TELEGRAM_API_URL", "http://host junk").is_err());
    }

    #[test]
    fn clip_truncates_long_values() {
        assert_eq!(clip("short"), "short");
        let clipped = clip(&"x".repeat(80));
        assert_eq!(clipped.chars().count(), 65);
        assert!(clipped.ends_with('…'));
    }
}
