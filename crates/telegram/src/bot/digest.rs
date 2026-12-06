//! Opt-in personal digests and the Postgres-backed planner.
//!
//! Every replica runs the same one-minute sweep. A due row is claimed with a
//! compare-and-swap on `next_send_at`, so only the replica that wins the CAS
//! sends the message. Quiet hours postpone the row without resetting the
//! schedule; a Telegram delivery failure disables the plan instead of retrying
//! forever (the usual cause is a blocked/unknown user).

use crate::state::AppState;
use common::domain::Lang;
use common::error::HandlerResult;
use common::i18n;
use common::time;
use std::sync::Arc;
use teloxide::prelude::*;
use teloxide::types::{ChatId, MessageId, ParseMode};
use tokio::sync::Semaphore;
use tokio::time::MissedTickBehavior;
use tracing::warn;

const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// Auto-delete due-scan interval, attached to the same detached task.
const DELETE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// Podcast due-poll interval, attached to the same detached task.
const FEED_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// Hourly refresh of the recommendation materialized views.
const RECS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
const DAILY_SECS: i64 = 86_400;
const WEEKLY_SECS: i64 = 7 * 86_400;
const SEND_HOUR_UTC: i64 = 9;

/// Next 09:00 UTC strictly after `now` (next Monday for a weekly plan).
/// 1970-01-01 was a Thursday, hence the `+3` when mapping to 0 = Monday.
pub fn next_send_time(now: i64, weekly: bool) -> i64 {
    let day = now.div_euclid(86_400);
    let seconds = now.rem_euclid(86_400);
    let mut target_day = day + i64::from(seconds >= SEND_HOUR_UTC * 3_600);
    if weekly {
        let weekday = (target_day + 3).rem_euclid(7); // 0 = Monday
        target_day += (7 - weekday) % 7;
    }
    target_day * 86_400 + SEND_HOUR_UTC * 3_600
}

fn parse_quiet(value: &str) -> Option<(i16, i16)> {
    let (start, end) = value.split_once('-')?;
    let start = start.parse::<i16>().ok()?;
    let end = end.parse::<i16>().ok()?;
    ((0..24).contains(&start) && (0..24).contains(&end)).then_some((start, end))
}

fn quiet_from_schedule(schedule: Option<&common::domain::DigestSchedule>) -> (i16, i16) {
    schedule
        .map(|row| (row.quiet_start_utc, row.quiet_end_utc))
        .unwrap_or((0, 0))
}

pub async fn handle_digest(
    state: &AppState,
    bot: &Bot,
    msg: &Message,
    arg: Option<&str>,
    lang: Lang,
) -> HandlerResult {
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let user_id = from.id.0 as i64;
    let tokens: Vec<&str> = arg.unwrap_or("").split_whitespace().collect();
    let now = time::unix_now();
    let current = state.db.get_digest_schedule(user_id).await?;

    match tokens.as_slice() {
        [] | ["status"] => {
            let text = match current {
                Some(row) => i18n::digest_status(
                    lang,
                    i18n::digest_period_label(lang, row.period == "daily"),
                    &time::utc_stamp(row.next_send_at),
                    &i18n::digest_window_label(lang, row.quiet_start_utc, row.quiet_end_utc),
                    row.enabled,
                ),
                None => i18n::digest_not_enabled(lang).to_owned(),
            };
            bot.send_message(msg.chat.id, text)
                .parse_mode(ParseMode::Html)
                .await?;
        }
        ["off"] => {
            state.db.disable_digest(user_id).await?;
            bot.send_message(msg.chat.id, i18n::digest_disabled(lang))
                .await?;
        }
        ["daily"] | ["weekly"] => {
            let weekly = tokens[0] == "weekly";
            let (quiet_start, quiet_end) = quiet_from_schedule(current.as_ref());
            let next = next_send_time(now, weekly);
            state
                .db
                .set_digest_schedule(
                    user_id,
                    if weekly { "weekly" } else { "daily" },
                    true,
                    next,
                    quiet_start,
                    quiet_end,
                )
                .await?;
            let text = i18n::digest_enabled(
                lang,
                i18n::digest_period_label(lang, !weekly),
                &time::utc_stamp(next),
            );
            bot.send_message(msg.chat.id, text)
                .parse_mode(ParseMode::Html)
                .await?;
        }
        ["quiet", value] => {
            let (quiet_start, quiet_end) = if value.eq_ignore_ascii_case("off") {
                (0, 0)
            } else if let Some(window) = parse_quiet(value) {
                window
            } else {
                bot.send_message(msg.chat.id, i18n::digest_usage(lang))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            };
            let (period, enabled, next) = current
                .as_ref()
                .map(|row| (row.period.clone(), row.enabled, row.next_send_at))
                .unwrap_or_else(|| ("daily".to_owned(), true, next_send_time(now, false)));
            state
                .db
                .set_digest_schedule(user_id, &period, enabled, next, quiet_start, quiet_end)
                .await?;
            let text = i18n::digest_quiet_set(
                lang,
                &i18n::digest_window_label(lang, quiet_start, quiet_end),
            );
            bot.send_message(msg.chat.id, text)
                .parse_mode(ParseMode::Html)
                .await?;
        }
        _ => {
            bot.send_message(msg.chat.id, i18n::digest_usage(lang))
                .parse_mode(ParseMode::Html)
                .await?;
        }
    }
    Ok(())
}

/// Spawn the detached one-minute planner. Safe to call once per process; with
/// several replicas the database CAS is the actual lock. The same task also
/// runs the five-minute auto-delete due-scan.
pub fn spawn(bot: Bot, state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut delete_ticker = tokio::time::interval(DELETE_INTERVAL);
        delete_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut feed_ticker = tokio::time::interval(FEED_POLL_INTERVAL);
        feed_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut recs_ticker = tokio::time::interval(RECS_INTERVAL);
        recs_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let sweep_lock = Arc::new(Semaphore::new(1));
        let delete_lock = Arc::new(Semaphore::new(1));
        let feed_lock = Arc::new(Semaphore::new(1));
        let recs_lock = Arc::new(Semaphore::new(1));

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    // Single-flight guard + detached task so slow sweeps skip
                    // overlapping ticks without stalling other timers.
                    let Ok(permit) = sweep_lock.clone().try_acquire_owned() else {
                        continue;
                    };
                    let bot = bot.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(error) = sweep(&bot, &state).await {
                            warn!(%error, "digest sweep failed");
                        }
                    });
                }
                _ = delete_ticker.tick() => {
                    let Ok(permit) = delete_lock.clone().try_acquire_owned() else {
                        continue;
                    };
                    let bot = bot.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        sweep_deletions(&bot, &state).await;
                    });
                }
                _ = feed_ticker.tick() => {
                    let Ok(permit) = feed_lock.clone().try_acquire_owned() else {
                        continue;
                    };
                    let bot = bot.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        crate::bot::podcast::poll_feeds(&state, &bot).await;
                    });
                }
                _ = recs_ticker.tick() => {
                    let Ok(permit) = recs_lock.clone().try_acquire_owned() else {
                        continue;
                    };
                    let state = state.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let now = time::unix_now();
                        let claimed = state
                            .db
                            .claim_rec_refresh(now, now - 3_600)
                            .await
                            .unwrap_or(false);
                        if claimed
                            && let Err(error) = state.db.refresh_rec_views().await
                        {
                            warn!(%error, "rec views refresh failed");
                        }
                    });
                }
            }
        }
    });
}

/// Delete messages whose auto-delete deadline has passed. Transient failures
/// (`RetryAfter`, network/5xx) leave the row for the next tick; permanent
/// Telegram API errors clear it in one batched delete.
async fn sweep_deletions(bot: &Bot, state: &AppState) {
    let due = match state.db.due_sent_messages(30).await {
        Ok(due) => due,
        Err(error) => {
            warn!(%error, "auto-delete due scan failed");
            return;
        }
    };
    let mut cleared: Vec<(i64, i32)> = Vec::with_capacity(due.len());
    let mut iter = due.into_iter().peekable();
    while let Some(entry) = iter.next() {
        let mut not_found = false;
        match bot
            .delete_message(ChatId(entry.chat_id), MessageId(entry.message_id))
            .await
        {
            Ok(_) => {
                cleared.push((entry.chat_id, entry.message_id));
            }
            Err(teloxide::RequestError::RetryAfter(_)) => {
                // Keep the row so the next tick retries without blocking now.
            }
            Err(teloxide::RequestError::Api(api_error)) => {
                not_found = api_error
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("not found");
                if !not_found {
                    warn!(%api_error, chat_id = entry.chat_id, "auto-delete permanent API error");
                }
                cleared.push((entry.chat_id, entry.message_id));
            }
            Err(error) => {
                warn!(%error, chat_id = entry.chat_id, "auto-delete deletion failed");
            }
        }
        if !not_found && let Some(next) = iter.peek() {
            // Telegram allows ~30 deletes/minute per chat; 2s only throttles
            // consecutive deletes in the same chat, 50ms across distinct chats.
            let delay = if next.chat_id == entry.chat_id {
                std::time::Duration::from_secs(2)
            } else {
                std::time::Duration::from_millis(50)
            };
            tokio::time::sleep(delay).await;
        }
    }
    if !cleared.is_empty()
        && let Err(error) = state.db.delete_sent_messages_batch(&cleared).await
    {
        warn!(%error, "could not clear auto-delete rows");
    }
}

async fn sweep(bot: &Bot, state: &AppState) -> common::error::AppResult<()> {
    let now = time::unix_now();
    let due = state.db.due_digests(now, 50).await?;
    for entry in due {
        if time::in_quiet_window(
            time::utc_hour(now),
            entry.quiet_start_utc,
            entry.quiet_end_utc,
        ) {
            let _ = state
                .db
                .defer_digest(entry.user_id, entry.next_send_at, now + 3_600)
                .await;
            continue;
        }

        let weekly = entry.period == "weekly";
        let next = next_send_time(now, weekly);
        // Claim before querying/sending so two replicas can never double-send.
        if !state
            .db
            .claim_digest(entry.user_id, entry.next_send_at, next)
            .await?
        {
            continue;
        }

        let window = if weekly { WEEKLY_SECS } else { DAILY_SECS };
        let summary = match state
            .db
            .digest_summary(entry.user_id, now.saturating_sub(window))
            .await
        {
            Ok(summary) => summary,
            Err(error) => {
                warn!(%error, user_id = entry.user_id, "digest summary failed; deferring");
                let _ = state.db.defer_digest(entry.user_id, next, now + 300).await;
                continue;
            }
        };
        let text = i18n::digest_message(
            entry.lang,
            i18n::digest_period_label(entry.lang, !weekly),
            summary.listens,
            summary.tracks,
            &summary.genres,
            &summary.top_tracks,
        );
        match bot
            .send_message(ChatId(entry.user_id), text)
            .parse_mode(ParseMode::Html)
            .await
        {
            Ok(_) => {
                metrics::counter!("music_bot_digests_sent_total").increment(1);
            }
            Err(teloxide::RequestError::RetryAfter(wait)) => {
                let delay = i64::from(wait.seconds()).max(60);
                warn!(
                    user_id = entry.user_id,
                    delay, "digest hit rate limit; deferring"
                );
                let _ = state
                    .db
                    .defer_digest(entry.user_id, next, now.saturating_add(delay))
                    .await;
                metrics::counter!("music_bot_digests_failed_total").increment(1);
            }
            Err(error @ (teloxide::RequestError::Network(_) | teloxide::RequestError::Io(_))) => {
                warn!(%error, user_id = entry.user_id, "digest transient delivery error; deferring");
                let _ = state.db.defer_digest(entry.user_id, next, now + 300).await;
                metrics::counter!("music_bot_digests_failed_total").increment(1);
            }
            Err(error) => {
                warn!(%error, user_id = entry.user_id, "digest delivery failed; disabling plan");
                let _ = state.db.disable_digest(entry.user_id).await;
                metrics::counter!("music_bot_digests_failed_total").increment(1);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_send_is_at_nine_utc() {
        // 2023-11-14 22:13 UTC -> next day 09:00 UTC.
        let now = 1_700_000_000;
        let next = next_send_time(now, false);
        assert_eq!(time::utc_stamp(next), "2023-11-15 09:00");
    }

    #[test]
    fn weekly_next_send_is_a_monday() {
        // 2023-11-14 is a Tuesday -> next Monday 2023-11-20.
        let now = 1_700_000_000;
        let next = next_send_time(now, true);
        assert_eq!(time::utc_stamp(next), "2023-11-20 09:00");
    }

    #[test]
    fn parses_quiet_windows() {
        assert_eq!(parse_quiet("23-7"), Some((23, 7)));
        assert_eq!(parse_quiet("9-18"), Some((9, 18)));
        assert_eq!(parse_quiet("24-7"), None);
        assert_eq!(parse_quiet("x-y"), None);
    }
}
