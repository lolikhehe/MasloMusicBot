//! Release-notes broadcast.
//!
//! Called once at startup, after Telegram connectivity is confirmed. Patch
//! releases are intentionally silent — users should not be spammed by hotfix
//! deploys. A notice goes out when the major or minor version increases
//! (4.0 → 4.1, 4.1 → 4.2, 4.x → 5.0), carrying the newest block of
//! `PATCH_NOTES.md`.
//! The `announced_version` row in `meta` remembers the last announced build,
//! so a restart never messages anyone twice. Delivery is best-effort: one
//! blocked/unreachable user cannot stop the rest.

use crate::bot::send;
use crate::state::AppState;
use common::error::AppResult;
use common::version::{PATCH_NOTES, VERSION};
use std::time::Duration;
use teloxide::prelude::*;
use tracing::{info, warn};

const ANNOUNCED_VERSION_KEY: &str = "announced_version";
/// Stay below Telegram's group-wide message rate limits on large user bases.
const SEND_DELAY: Duration = Duration::from_millis(80);

/// Only the newest release block: the whole changelog outgrew Telegram's
/// 4096-char limit (announce PMs failed with "message is too long").
/// Shared with `/changelog`, which has the same size problem.
pub(crate) fn first_release_block(notes: &str) -> String {
    let normalized = notes.replace("\r\n", "\n");
    let first = normalized
        .split("\n\n")
        .next()
        .unwrap_or(&normalized)
        .trim();
    if first.encode_utf16().count() <= 3900 {
        return first.to_owned();
    }
    let mut units = 0usize;
    let mut cut = String::with_capacity(first.len().min(3900 * 2 + 3));
    for ch in first.chars() {
        let len = ch.len_utf16();
        if units + len > 3899 {
            break;
        }
        units += len;
        cut.push(ch);
    }
    cut.push('…');
    cut
}

fn major_minor_of(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor))
}

/// One notice per major or minor version bump. `None` means a fresh
/// installation, which gets the current release's notes once. Patch releases
/// and rollbacks never re-announce.
fn notice_due(current: &str, announced: Option<&str>) -> bool {
    let Some(current_mm) = major_minor_of(current) else {
        return false;
    };
    match announced.and_then(major_minor_of) {
        None => true,
        Some(previous_mm) => current_mm > previous_mm,
    }
}

pub async fn announce_update(bot: &Bot, state: &AppState) -> AppResult<()> {
    let announced = state.db.get_meta(ANNOUNCED_VERSION_KEY).await?;
    if !notice_due(VERSION, announced.as_deref()) {
        return Ok(());
    }

    // Atomic CAS: only one booting replica claims the broadcast for VERSION.
    if !state.db.claim_announced_version(VERSION).await? {
        return Ok(());
    }

    let users = state.db.active_user_ids().await?;
    let notes = first_release_block(PATCH_NOTES);
    let notes = std::sync::Arc::new(notes);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    let mut pace = tokio::time::interval(SEND_DELAY);
    pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tasks = tokio::task::JoinSet::new();
    let mut sent = 0usize;
    let mut failed = 0usize;

    for (user_id, lang) in users {
        pace.tick().await;
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let bot = bot.clone();
        let notes = std::sync::Arc::clone(&notes);
        tasks.spawn(async move {
            let _permit = permit;
            let text = common::i18n::update_notice(lang, &notes);
            match send::send_html(&bot, ChatId(user_id), text).await {
                Ok(_) => true,
                Err(error) => {
                    warn!(user_id, %error, "could not deliver update notice");
                    false
                }
            }
        });
        while let Some(res) = tasks.try_join_next() {
            match res {
                Ok(true) => sent += 1,
                Ok(false) | Err(_) => failed += 1,
            }
        }
    }
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok(true) => sent += 1,
            Ok(false) | Err(_) => failed += 1,
        }
    }

    info!(
        version = VERSION,
        sent, failed, "update notice broadcast complete"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_release_block_drops_history_and_caps_monsters() {
        let real = first_release_block(PATCH_NOTES);
        assert!(real.contains(VERSION), "newest block matches VERSION");
        assert!(
            !real.contains("\n\n"),
            "only one block, no accumulated history"
        );
        assert!(
            real.chars().count() <= 3901,
            "always fits a Telegram message"
        );

        let monster = "3.0.0 (2026-11-19) — x\n".to_owned() + &"• bullet\n".repeat(2000);
        let cut = first_release_block(&monster);
        assert!(cut.chars().count() <= 3901);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn parses_major_minor_components() {
        assert_eq!(major_minor_of("2.5.1"), Some((2, 5)));
        assert_eq!(major_minor_of("4.1.0"), Some((4, 1)));
        assert_eq!(major_minor_of("10.1"), Some((10, 1)));
        assert_eq!(major_minor_of("3"), None);
        assert_eq!(major_minor_of("garbage"), None);
    }

    #[test]
    fn announces_major_and_minor_bumps_only() {
        assert!(notice_due("4.1.0", None), "fresh install gets one notice");
        assert!(notice_due("4.1.0", Some("4.0.0")), "minor bump announces");
        assert!(!notice_due("4.1.1", Some("4.1.0")), "patch is silent");
        assert!(
            !notice_due("4.1.0", Some("4.1.0")),
            "same version is silent"
        );
        assert!(notice_due("5.0.0", Some("4.1.0")), "major bump announces");
        assert!(
            !notice_due("4.0.0", Some("4.1.0")),
            "rollback must not announce"
        );
        assert!(!notice_due("bad", Some("4.0.0")));
    }
}
