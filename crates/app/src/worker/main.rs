//! Worker replica: claims persisted download jobs and drives the same shared
//! delivery pipeline the bot uses. It only sends/edits Telegram messages — it
//! never polls for updates.

mod guard;
mod pipeline;

// Reuse the bot's health/metrics listener and tmp-only janitor verbatim;
// /healthz stays 503 until the worker is about to enter its claim loop.
#[path = "../health.rs"]
mod health;
#[path = "../janitor.rs"]
mod janitor;

use anyhow::Context;
use common::config::Config;
use common::shutdown;
use downloader::DownloadManager;
use providers::acoustid::AcoustId;
use providers::{ExternalResolver, YtDlp};
use sqlx::postgres::PgListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use storage::Db;
use telegram::state::AppState;
use teloxide::prelude::Requester;
use tokio::task::JoinSet;
use tracing::{info, warn};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Clone)]
pub(crate) struct WorkerState {
    pub(crate) app: AppState,
    pub(crate) bot: teloxide::Bot,
}

fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    common::runtime::build_tokio_runtime()?.block_on(async_main())
}

async fn async_main() -> anyhow::Result<()> {
    let config = Arc::new(Config::from_env()?);
    init_tracing(&config);

    let metrics_handle = common::metrics::install()?;
    tokio::fs::create_dir_all(&config.tmp_dir).await?;

    // Runs migrations and the stale-lease requeue — a worker crash must hand
    // its claimed rows back to the queue.
    let db = Db::connect(&config.database_url).await?;
    janitor::spawn_tmp_only(config.tmp_dir.clone());
    let ready = Arc::new(AtomicBool::new(false));
    // The heartbeat reads the same histograms /metrics serves, so it needs its
    // own handle even when the HTTP listener is off.
    let heartbeat_metrics = metrics_handle.clone();
    if let Some(addr) = config.metrics_addr {
        health::serve(addr, db.clone(), metrics_handle, ready.clone()).await?;
    } else {
        drop(metrics_handle);
    }

    let ytdlp = YtDlp::new(&config);
    let external = ExternalResolver::new(config.metadata_timeout)?;
    let manager = Arc::new(DownloadManager::new(
        config.clone(),
        db.clone(),
        ytdlp,
        external,
    ));
    let bot = make_bot(&config)?;
    wait_for_bot_api(&config, &bot).await;
    // Delivery never uses the bot username, so a transient getMe failure must
    // not keep the worker from draining the queue.
    let bot_username = tokio::time::timeout(Duration::from_secs(5), bot.get_me())
        .await
        .ok()
        .and_then(|res| res.ok())
        .and_then(|me| me.user.username)
        .unwrap_or_else(|| "music_bot_worker".to_owned());
    let acoustid = config
        .acoustid_api_key
        .clone()
        .map(AcoustId::new)
        .transpose()?;
    let app = AppState::new(config.clone(), db.clone(), manager, bot_username, acoustid);
    let state = WorkerState { app, bot };
    let worker_id = state.app.worker_id.clone();

    // NOTIFY wakes the worker immediately; the 5s tick is the safety net if a
    // notification is lost or the listener is down.
    let notify = Arc::new(tokio::sync::Notify::new());
    let listener_task_handle = tokio::spawn(listener_task(config.clone(), notify.clone()));
    let mut poll = tokio::time::interval(Duration::from_secs(5));
    poll.tick().await; // consume the immediate first tick
    let mut tasks: JoinSet<()> = JoinSet::new();
    let shutting_down = Arc::new(AtomicBool::new(false));

    info!(%worker_id, "worker ready; waiting for jobs");
    ready.store(true, Ordering::Relaxed);
    let heartbeat_task = tokio::spawn(heartbeat_loop(
        db.clone(),
        worker_id.clone(),
        heartbeat_metrics,
    ));
    drain(&db, &worker_id, &state, &mut tasks, &shutting_down).await;

    let shutdown_future = shutdown::wait_for_shutdown();
    tokio::pin!(shutdown_future);
    loop {
        tokio::select! {
            _ = &mut shutdown_future => {
                info!("shutdown requested; stopping job claims");
                shutting_down.store(true, Ordering::Release);
                break;
            }
            _ = notify.notified() => {
                drain(&db, &worker_id, &state, &mut tasks, &shutting_down).await;
            }
            _ = poll.tick() => {
                drain(&db, &worker_id, &state, &mut tasks, &shutting_down).await;
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result {
                    warn!(%error, "in-flight job task panicked");
                }
                drain(&db, &worker_id, &state, &mut tasks, &shutting_down).await;
            }
        }
    }

    // Stop claiming, abort the listener, then let in-flight jobs finish within
    // the compose stop grace (60s). The 55s cap leaves room for requeuing
    // unfinished rows and the final telemetry flush.
    ready.store(false, Ordering::Relaxed);
    listener_task_handle.abort();
    heartbeat_task.abort();
    let finish = tokio::time::timeout(Duration::from_secs(55), async {
        while tasks.join_next().await.is_some() {}
    });
    if finish.await.is_err() {
        let remaining = tasks.len();
        warn!(
            remaining,
            "shutdown drain timed out; aborting and requeuing in-flight jobs"
        );
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        if let Err(error) = db.requeue_worker_jobs(&worker_id).await {
            warn!(%error, "could not requeue worker jobs on shutdown timeout");
        }
    }
    info!("worker stopped");
    Ok(())
}

/// Publishes liveness and this worker's download/upload latency to Postgres,
/// where the bot's `/selftest` reads it. Postgres is the one thing the bot and
/// the worker always share, whatever the hosting (compose, Northflank, …).
async fn heartbeat_loop(
    db: Db,
    worker_id: String,
    metrics: metrics_exporter_prometheus::PrometheusHandle,
) {
    use telegram::bot::selftest::{WORKER_HEARTBEAT_EVERY, WORKER_HEARTBEAT_KEY, worker_heartbeat};
    let mut tick = tokio::time::interval(WORKER_HEARTBEAT_EVERY);
    loop {
        tick.tick().await;
        let beat = worker_heartbeat(common::time::unix_now(), &worker_id, &metrics.render());
        match serde_json::to_string(&beat) {
            Ok(value) => {
                if let Err(error) = db.set_meta(WORKER_HEARTBEAT_KEY, &value).await {
                    warn!(%error, "could not write worker heartbeat");
                }
            }
            Err(error) => warn!(%error, "could not encode worker heartbeat"),
        }
    }
}

/// Owns the PgListener so reconnection never borrows across the main select.
/// On any failure it drops the listener and retries with 1s→30s backoff; the
/// poll tick keeps the worker functional throughout.
async fn listener_task(config: Arc<Config>, notify: Arc<tokio::sync::Notify>) {
    let mut backoff = Duration::from_secs(1);
    let mut attempts = 0usize;
    loop {
        match connect_listener(&config).await {
            Ok(mut listener) => {
                backoff = Duration::from_secs(1);
                attempts = 0;
                // Catch any jobs enqueued while the listener was disconnected.
                notify.notify_one();
                loop {
                    match listener.recv().await {
                        Ok(_) => notify.notify_one(),
                        Err(error) => {
                            warn!(%error, "job listener recv failed; reconnecting");
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                attempts += 1;
                warn!(%error, attempt = attempts, "could not connect job listener");
            }
        }
        // A burst of 10 failed attempts still yields; the outer loop keeps
        // trying instead of giving up permanently.
        if attempts >= 10 {
            attempts = 0;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn connect_listener(config: &Config) -> anyhow::Result<PgListener> {
    // sqlx 0.9's `connect` takes the URL directly and owns its reconnect pool.
    let mut listener = PgListener::connect(&config.database_url).await?;
    listener.listen("new_job").await?;
    Ok(listener)
}

/// Reap finished tasks, then claim up to `DRAIN_CAP` queued rows per pass.
async fn drain(
    db: &Db,
    worker_id: &str,
    state: &WorkerState,
    tasks: &mut JoinSet<()>,
    shutting_down: &AtomicBool,
) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            warn!(%error, "in-flight job task panicked");
        }
    }
    loop {
        if shutting_down.load(Ordering::Acquire) {
            break;
        }
        // Stop claiming at the cap; the 5s fallback tick drains the remainder.
        if tasks.len() >= state.app.config.worker_drain_cap {
            break;
        }
        match db.claim_next_job(worker_id).await {
            Ok(Some(job)) => {
                let id = job.id.clone();
                info!(
                    job_id = %id,
                    kind = %job.kind,
                    user_id = job.user_id,
                    "claimed download job"
                );
                let ws = state.clone();
                tasks.spawn(async move {
                    if let Err(error) = crate::pipeline::execute(ws, job).await {
                        warn!(%error, job_id = %id, "job execution failed");
                    }
                });
            }
            Ok(None) => break,
            Err(error) => {
                warn!(%error, "could not claim next job");
                break;
            }
        }
    }
}

fn init_tracing(config: &Config) {
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(&config.log_level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let builder = fmt().with_env_filter(filter);
    if config.log_json {
        builder
            .json()
            .with_current_span(false)
            .with_span_list(false)
            .init();
    } else {
        builder.init();
    }
}

fn make_bot(config: &Config) -> anyhow::Result<teloxide::Bot> {
    let bot = teloxide::Bot::new(config.token.clone());
    match &config.telegram_api_url {
        Some(url) => {
            let parsed = reqwest::Url::parse(url)
                .with_context(|| format!("TELEGRAM_API_URL is not a valid URL: {url}"))?;
            tracing::info!(%parsed, "using custom Bot API endpoint");
            Ok(bot.set_api_url(parsed))
        }
        None => Ok(bot),
    }
}

async fn wait_for_bot_api(config: &Config, bot: &teloxide::Bot) {
    let Some(url) = &config.telegram_api_url else {
        return;
    };
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return;
    };
    let Some(host) = parsed.host_str().map(str::to_owned) else {
        return;
    };
    let port = parsed.port_or_known_default().unwrap_or(443);
    let deadline = std::time::Instant::now() + config.bot_api_wait;
    let mut backoff = Duration::from_millis(250);

    loop {
        let reachable = matches!(
            tokio::time::timeout(
                Duration::from_secs(2),
                tokio::net::TcpStream::connect((host.as_str(), port)),
            )
            .await,
            Ok(Ok(_))
        );
        if reachable
            && matches!(
                tokio::time::timeout(Duration::from_secs(2), bot.get_me()).await,
                Ok(Ok(_))
            )
        {
            return;
        }
        if std::time::Instant::now() >= deadline {
            warn!(
                host = %host,
                port,
                "Bot API server not ready within {:?}; starting worker anyway",
                config.bot_api_wait
            );
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(2));
    }
}
