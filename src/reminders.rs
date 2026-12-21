//! Opt-in reminders, using the same durable inbox and retry queue as deck notices.
use crate::access::require_owner;
use crate::app::App;
use crate::game::{self, Clock, DAY_MS, DayState, HOUR_MS, MAX_FREEZES, Profile, Week};
use crate::notifications::{Notification, Outgoing};
use crate::store::{Error, Store};
use crate::web_util::store_error;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub use crate::recap::WeeklyRecap as Recap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub gentle_daily: bool,
    pub urgent_streak: bool,
    pub freeze_used: bool,
    pub freeze_refill: bool,
    pub milestone: bool,
    pub weekly_closing: bool,
    pub weekly_recap: bool,
    pub reminder_hour: u8,
    pub quiet_start: u8,
    pub quiet_end: u8,
    pub daily_limit: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            gentle_daily: false,
            urgent_streak: false,
            freeze_used: false,
            freeze_refill: false,
            milestone: false,
            weekly_closing: false,
            weekly_recap: false,
            reminder_hour: 20,
            quiet_start: 22,
            quiet_end: 9,
            daily_limit: 1,
        }
    }
}

impl Settings {
    pub fn valid(&self) -> bool {
        self.reminder_hour < 24
            && self.quiet_start < 24
            && self.quiet_end < 24
            && (1..=5).contains(&self.daily_limit)
    }

    /// Matching endpoints explicitly disable quiet hours.
    pub fn quiet(&self, hour: i64) -> bool {
        let (start, end) = (i64::from(self.quiet_start), i64::from(self.quiet_end));
        if start < end {
            (start..end).contains(&hour)
        } else if start > end {
            hour >= start || hour < end
        } else {
            false
        }
    }

    fn enabled(&self, kind: &str) -> bool {
        match kind {
            "reminder_daily" => self.gentle_daily,
            "reminder_urgent" => self.urgent_streak,
            "reminder_freeze_used" => self.freeze_used,
            "reminder_freeze_refill" => self.freeze_refill,
            "reminder_milestone" => self.milestone,
            "reminder_weekly_closing" => self.weekly_closing,
            "reminder_weekly_recap" => self.weekly_recap,
            _ => false,
        }
    }
}

pub fn initialize(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "create table if not exists reminder_settings (
             user text primary key,
             settings text not null
         ) without rowid;
         create table if not exists reminder_baselines (
             user text not null,
             kind text not null,
             since integer not null,
             primary key (user, kind)
         ) without rowid;",
    )?;
    Ok(())
}

pub fn settings(store: &Store, user: &str) -> Result<Settings, Error> {
    let saved: Option<String> = store
        .conn
        .query_row(
            "select settings from reminder_settings where user = ?1",
            [user],
            |row| row.get(0),
        )
        .optional()?;
    saved.map_or_else(
        || Ok(Settings::default()),
        |saved| Ok(serde_json::from_str(&saved)?),
    )
}

/// Full replacement, after authentication by the API handler. No historical
/// freeze or recap is announced when its switch is enabled for the first time.
pub fn save_settings(store: &mut Store, user: &str, value: &Settings) -> Result<(), Error> {
    save_settings_at(store, user, value, crate::app::now_ms())
}

fn save_settings_at(
    store: &mut Store,
    user: &str,
    value: &Settings,
    now_ms: i64,
) -> Result<(), Error> {
    if !value.valid() {
        return Err("hours must be 0–23 and daily limit must be 1–5".into());
    }
    let previous = settings(store, user)?;
    if previous == *value {
        return Ok(());
    }
    let tx = store.conn.transaction()?;
    tx.execute(
        "insert into reminder_settings (user, settings) values (?1, ?2)
         on conflict(user) do update set settings = excluded.settings",
        params![user, serde_json::to_string(value)?],
    )?;
    for (kind, before, after) in [
        ("freeze_used", previous.freeze_used, value.freeze_used),
        ("weekly_recap", previous.weekly_recap, value.weekly_recap),
    ] {
        if before != after {
            if after {
                // Record the user's opt-in time, not the next worker tick:
                // a rollover or server restart between them must not swallow
                // a freeze or recap that happened after the switch was saved.
                tx.execute(
                    "insert into reminder_baselines (user,kind,since) values (?1,?2,?3)
                     on conflict(user,kind) do update set since=excluded.since",
                    params![user, kind, now_ms],
                )?;
            } else {
                tx.execute(
                    "delete from reminder_baselines where user = ?1 and kind = ?2",
                    params![user, kind],
                )?;
            }
        }
    }
    // Retain still-enabled notices and their retry state when unrelated settings
    // change. Delivery rechecks their timing and relevance. Canceled rows remain
    // budget receipts, so toggling preferences cannot reset the daily limit.
    for kind in [
        "reminder_daily",
        "reminder_urgent",
        "reminder_freeze_used",
        "reminder_freeze_refill",
        "reminder_milestone",
        "reminder_weekly_closing",
        "reminder_weekly_recap",
    ] {
        if !value.enabled(kind) {
            tx.execute(
                "update notifications set pushed = 1, push_only = 1
                 where recipient = ?1 and kind = ?2",
                params![user, kind],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn baseline(store: &Store, user: &str, kind: &str, enabled: bool, now: i64) -> Result<i64, Error> {
    if !enabled {
        store.conn.execute(
            "delete from reminder_baselines where user = ?1 and kind = ?2",
            params![user, kind],
        )?;
        return Ok(now);
    }
    store.conn.execute(
        "insert or ignore into reminder_baselines (user, kind, since) values (?1, ?2, ?3)",
        params![user, kind, now],
    )?;
    Ok(store.conn.query_row(
        "select since from reminder_baselines where user = ?1 and kind = ?2",
        params![user, kind],
        |row| row.get(0),
    )?)
}

fn local_midnight(clock: &Clock, now: i64) -> i64 {
    let offset = clock.offset_west_min * 60_000;
    (now - offset).div_euclid(DAY_MS) * DAY_MS + offset
}

fn deadline(clock: &Clock, now: i64) -> i64 {
    clock.day_start_ms(clock.day(now) + 1)
}

/// Place the preferred wall-clock hour inside the current Anki day. Hours
/// before rollover belong to its final morning, rather than its opening day.
fn reminder_due(prefs: &Settings, clock: &Clock, now: i64) -> bool {
    let day_start = deadline(clock, now) - DAY_MS;
    let scheduled =
        day_start + (i64::from(prefs.reminder_hour) - clock.rollover_hour).rem_euclid(24) * HOUR_MS;
    now >= scheduled
}

/// Warn in the last two hours, or the final waking hour when quiet time covers
/// the cutoff. A 04:00 Anki cutoff and 22:00–09:00 quiet time warns at 21:00.
fn urgent_window(prefs: &Settings, clock: &Clock, now: i64) -> bool {
    deadline_window(prefs, clock, now, deadline(clock, now))
}

fn deadline_window(prefs: &Settings, clock: &Clock, now: i64, cutoff: i64) -> bool {
    if prefs.quiet(clock.hour(now)) {
        return false;
    }
    if cutoff - now <= 2 * HOUR_MS {
        return true;
    }
    if prefs.quiet_start == prefs.quiet_end {
        return false;
    }
    let mut quiet_at = local_midnight(clock, now) + i64::from(prefs.quiet_start) * HOUR_MS;
    if quiet_at <= now {
        quiet_at += DAY_MS;
    }
    let quiet_length =
        (i64::from(prefs.quiet_end) - i64::from(prefs.quiet_start)).rem_euclid(24) * HOUR_MS;
    quiet_at - now <= HOUR_MS && quiet_at < cutoff && quiet_at + quiet_length >= cutoff
}

fn unprotected(profile: &Profile) -> bool {
    profile.at_risk && !profile.today.counts() && profile.streak > 0 && profile.freezes == 0
}

fn refill_due(profile: &Profile) -> bool {
    profile.freezes_enabled
        && profile.stored_freezes < MAX_FREEZES
        && !profile.freeze_earned_today
        && profile.quests.iter().any(|quest| !quest.done)
}

fn next_milestone(profile: &Profile) -> Option<u64> {
    let next = profile.streak + 1;
    (!profile.today.counts()
        && ([3, 7, 14, 30, 50, 100, 200, 365, 500, 730, 1000].contains(&next)
            || (next > 1000 && next.is_multiple_of(100))))
    .then_some(next)
}

fn used_budget(store: &Store, user: &str, clock: &Clock, now: i64) -> Result<u8, Error> {
    let start = local_midnight(clock, now);
    let count: i64 = store.conn.query_row(
        "select count(*) from notifications where recipient = ?1
         and kind glob 'reminder_*' and created_at >= ?2 and created_at < ?3",
        params![user, start, start + DAY_MS],
        |row| row.get(0),
    )?;
    Ok(count.min(255) as u8)
}

struct Candidate {
    kind: &'static str,
    key: String,
    title: String,
    body: String,
    day: i64,
    topic: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryGuard {
    Deliver,
    Defer,
    Cancel,
}

/// Check immediately before a push retry. `created_at` from the public inbox is
/// in seconds, so read the stored millisecond timestamp instead of trusting it.
pub fn delivery_guard(
    store: &Store,
    user: &str,
    notice: &Notification,
    profile: &Profile,
    clock: &Clock,
    week: &Week,
    now: i64,
) -> Result<DeliveryGuard, Error> {
    let prefs = settings(store, user)?;
    if !prefs.enabled(&notice.kind) {
        return Ok(DeliveryGuard::Cancel);
    }
    let created: Option<i64> = store.conn.query_row(
        "select created_at from notifications where id = ?1 and recipient = ?2 and push_only = 0",
        params![notice.id, user], |row| row.get(0),
    ).optional()?;
    let Some(created) = created else {
        return Ok(DeliveryGuard::Cancel);
    };
    // Old retries must not wake somebody on a different day or consume today's
    // entire push allowance alongside newly generated notices.
    if local_midnight(clock, created) != local_midnight(clock, now) {
        return Ok(DeliveryGuard::Cancel);
    }
    // Today's setting can change after a study reminder was queued.
    let study_day = notice.day == profile.day && !profile.rest_day;
    let valid = match notice.kind.as_str() {
        "reminder_daily" => study_day && !profile.today.counts(),
        "reminder_urgent" => notice.day == profile.day && unprotected(profile),
        "reminder_milestone" => study_day && next_milestone(profile).is_some(),
        "reminder_freeze_refill" => notice.day == profile.day && refill_due(profile),
        "reminder_freeze_used" => profile
            .history
            .iter()
            .any(|day| day.state == DayState::Frozen && clock.day(day.at) == notice.day),
        "reminder_weekly_closing" => {
            own_week_end(clock, created) == own_week_end(clock, now) && profile.own_week_xp() > 0
        }
        "reminder_weekly_recap" => week.end_after(created) == week.end_after(now),
        _ => false,
    };
    if !valid {
        return Ok(DeliveryGuard::Cancel);
    }
    if prefs.quiet(clock.hour(now)) {
        return Ok(DeliveryGuard::Defer);
    }
    if matches!(
        notice.kind.as_str(),
        "reminder_daily" | "reminder_milestone" | "reminder_freeze_refill"
    ) && !reminder_due(&prefs, clock, now)
    {
        return Ok(DeliveryGuard::Defer);
    }
    if notice.kind == "reminder_urgent" && !urgent_window(&prefs, clock, now) {
        return Ok(DeliveryGuard::Cancel);
    }
    if notice.kind == "reminder_weekly_closing"
        && !deadline_window(&prefs, clock, now, own_week_end(clock, now))
    {
        return Ok(DeliveryGuard::Cancel);
    }
    Ok(DeliveryGuard::Deliver)
}

/// Refresh time-sensitive wording immediately before returning or delivering
/// an existing notice, including when freeze protection was changed meanwhile.
pub fn current_body(notice: &Notification, profile: &Profile, clock: &Clock, now: i64) -> String {
    match notice.kind.as_str() {
        "reminder_urgent" => urgent_body(profile, clock, now),
        "reminder_weekly_closing" => closing_body(profile, clock, now),
        _ => notice.body.clone(),
    }
}

fn urgent_body(profile: &Profile, clock: &Clock, now: i64) -> String {
    let hours = (deadline(clock, now) - now + HOUR_MS - 1) / HOUR_MS;
    format!(
        "Your {}-day streak ends in {hours} {} at your {:02}:00 Anki cutoff{}. {}",
        profile.streak,
        if hours == 1 { "hour" } else { "hours" },
        clock.rollover_hour,
        match profile.today.streak_minutes {
            0 => String::new(),
            needed => format!(
                ", with {} of {needed} minutes done",
                profile.today.minutes.min(needed)
            ),
        },
        if profile.freezes_enabled {
            "No freezes available."
        } else {
            "Streak protection is off."
        }
    )
}

/// When the week the player's current day counts toward closes for them: the start of
/// their own next Monday. An Anki day counts toward the week of its own date, so this is
/// before the board's switch for Berlin and after it for UTC-12 with a 04:00 rollover.
fn own_week_end(clock: &Clock, now: i64) -> i64 {
    clock.day_start_ms(game::monday_of(clock.day(now)) + 7)
}

/// The close in the player's own time, so a reset that falls on a Sunday evening in
/// California or a Monday morning in Berlin reads as what it is for them.
fn closing_body(profile: &Profile, clock: &Clock, now: i64) -> String {
    let end = own_week_end(clock, now);
    let hours = ((end - now + HOUR_MS - 1) / HOUR_MS).to_string();
    let minute = (end - local_midnight(clock, end)) / 60_000;
    let at = format!("{:02}:{:02}", minute / 60, minute % 60);
    let xp = profile.own_week_xp().to_string();
    if hours == "1" {
        crate::i18n::english(
            "The weekly competition closes for you in 1 hour, at {0}. You have {1} XP this week.",
            &[&at, &xp],
        )
    } else {
        crate::i18n::english(
            "The weekly competition closes for you in {0} hours, at {1}. You have {2} XP this week.",
            &[&hours, &at, &xp],
        )
    }
}

/// The player's own morning once their last day of the closed week is over: usually
/// Monday, since a day counts toward the week of its own date (see [`own_week_end`]).
/// Morning is the end of their quiet hours, or 09:00 without any; a last day that ends
/// later than that, with a rollover at noon say, is recapped as soon as it ends.
fn recap_due(prefs: &Settings, clock: &Clock, week_end: i64) -> i64 {
    let last_day_over = clock.day_start_ms(clock.day(week_end - 1) + 1);
    let morning = if prefs.quiet_start == prefs.quiet_end {
        9
    } else {
        i64::from(prefs.quiet_end)
    };
    last_day_over.max(local_midnight(clock, last_day_over) + morning * HOUR_MS)
}

/// One sentence a line, so each translates on its own; see [`crate::i18n::notification`].
fn recap_body(recap: &Recap, profile: &Profile) -> String {
    use crate::i18n::english;
    let (reviews, minutes, days, xp) = (
        recap.reviews.to_string(),
        recap.minutes.to_string(),
        recap.days_studied.to_string(),
        recap.xp.to_string(),
    );
    let mut lines = vec![if recap.reviews == 0 {
        english("No reviews last week.", &[])
    } else {
        english(
            "{0} reviews in {1} minutes over {2} study days, {3} XP.",
            &[&reviews, &minutes, &days, &xp],
        )
    }];
    if let Some(rank) = recap.rank {
        lines.push(english(
            "Place #{0} of {1} on the weekly board.",
            &[&rank.to_string(), &recap.ranked.to_string()],
        ));
    } else if recap.reviews == 0 {
        lines.push(english("Not ranked on the weekly board.", &[]));
    }
    if let Some((place, of)) = recap.circle_place {
        lines.push(english(
            "Among your friends: #{0} of {1}.",
            &[&place.to_string(), &of.to_string()],
        ));
    }
    let change = recap.improvement_xp.unsigned_abs().to_string();
    lines.push(match recap.improvement_xp.cmp(&0) {
        std::cmp::Ordering::Greater => english("{0} more XP than the previous week.", &[&change]),
        std::cmp::Ordering::Less => english("{0} fewer XP than the previous week.", &[&change]),
        std::cmp::Ordering::Equal => english("The same XP as the previous week.", &[]),
    });
    if let Some((date, best)) = &recap.best_day {
        lines.push(english(
            "Best day: {0} with {1} XP.",
            &[date, &best.to_string()],
        ));
    }
    if recap.daily_wins > 0 {
        lines.push(english(
            "Daily wins: {0}.",
            &[&recap.daily_wins.to_string()],
        ));
    }
    match profile.streak {
        0 => {}
        1 => lines.push(english("Current streak: 1 day.", &[])),
        streak => lines.push(english("Current streak: {0} days.", &[&streak.to_string()])),
    }
    lines.join("\n")
}

pub fn cancel(store: &mut Store, id: i64) -> Result<(), Error> {
    store.conn.execute(
        "update notifications set pushed = 1, push_only = 1 where id = ?1 and kind glob 'reminder_*'", [id],
    )?;
    Ok(())
}

/// Call on sync/tick before serving the inbox as well as before push delivery.
pub fn cancel_stale(
    store: &mut Store,
    user: &str,
    profile: &Profile,
    clock: &Clock,
    week: &Week,
    now: i64,
) -> Result<(), Error> {
    let notices = store.notifications(user, now)?;
    for notice in notices
        .iter()
        .filter(|notice| notice.kind.starts_with("reminder_"))
    {
        if delivery_guard(store, user, notice, profile, clock, week, now)? == DeliveryGuard::Cancel
        {
            cancel(store, notice.id)?;
        }
    }
    Ok(())
}

pub fn tick(
    store: &mut Store,
    user: &str,
    profile: &Profile,
    clock: &Clock,
    week: &Week,
    now_ms: i64,
    previous_week: Option<Recap>,
) -> Result<(), Error> {
    let prefs = settings(store, user)?;
    let freeze_since = baseline(store, user, "freeze_used", prefs.freeze_used, now_ms)?;
    let recap_since = baseline(store, user, "weekly_recap", prefs.weekly_recap, now_ms)?;
    cancel_stale(store, user, profile, clock, week, now_ms)?;
    if prefs.quiet(clock.hour(now_ms)) {
        return Ok(());
    }
    let day = profile.day;
    let urgent_key = format!("reminder:urgent:{day}");
    let urgent_seen = store.is_seen(user, &urgent_key)?;
    let due = reminder_due(&prefs, clock, now_ms);
    let mut candidates = Vec::new();
    if prefs.urgent_streak && unprotected(profile) && urgent_window(&prefs, clock, now_ms) {
        candidates.push(Candidate {
            kind: "reminder_urgent",
            key: urgent_key.clone(),
            title: "Your streak needs a review".to_string(),
            body: urgent_body(profile, clock, now_ms),
            day,
            topic: None,
        });
    }
    if prefs.freeze_used
        && let Some(frozen) = profile.history.iter().rev().find(|item| {
            item.state == DayState::Frozen
                && item.at + DAY_MS > freeze_since
                && item.at + DAY_MS <= now_ms
                && now_ms - (item.at + DAY_MS) < 2 * DAY_MS
        })
    {
        candidates.push(Candidate {
            kind: "reminder_freeze_used",
            key: format!("reminder:freeze_used:{}", frozen.date),
            title: if clock.day(now_ms) - clock.day(frozen.at) == 1 {
                // The usual case: the freeze covered the day that ended yesterday.
                "A freeze covered yesterday".to_string()
            } else {
                // Returning later: name the covered day instead of guessing.
                format!("A freeze covered {}", frozen.date)
            },
            body: format!(
                "You have {} {} left{}.",
                profile.stored_freezes,
                if profile.stored_freezes == 1 {
                    "freeze"
                } else {
                    "freezes"
                },
                if profile.freezes_enabled {
                    ""
                } else {
                    " in storage; streak protection is now off"
                }
            ),
            day: clock.day(frozen.at),
            topic: None,
        });
    }
    let week_end = own_week_end(clock, now_ms);
    if prefs.weekly_closing
        && profile.own_week_xp() > 0
        && deadline_window(&prefs, clock, now_ms, week_end)
    {
        candidates.push(Candidate {
            kind: "reminder_weekly_closing",
            key: format!("reminder:weekly_closing:{week_end}"),
            title: "The weekly competition closes soon".to_string(),
            body: closing_body(profile, clock, now_ms),
            day,
            topic: None,
        });
    }
    if due && !urgent_seen && !profile.rest_day {
        if prefs.milestone
            && let Some(next) = next_milestone(profile)
        {
            candidates.push(Candidate {
                kind: "reminder_milestone",
                key: format!("reminder:milestone:{day}"),
                title: "A streak milestone is one study day away".to_string(),
                body: match profile.today.streak_minutes {
                    0 => format!("Study today to reach {next} days in your streak."),
                    1 => format!("Study 1 minute today to reach {next} days in your streak."),
                    needed => {
                        format!("Study {needed} minutes today to reach {next} days in your streak.")
                    }
                },
                day,
                topic: None,
            });
        }
        if prefs.gentle_daily
            && !profile.today.counts()
            && !candidates
                .iter()
                .any(|candidate| candidate.kind == "reminder_milestone")
        {
            candidates.push(Candidate {
                kind: "reminder_daily",
                key: format!("reminder:daily:{day}"),
                title: "Time for a few reviews?".to_string(),
                body: match (profile.today.streak_minutes, profile.streak) {
                    (0, 0) => "A few reviews today can start your next streak.".into(),
                    (0, streak) => format!(
                        "You haven't studied today. Your {streak}-day streak is still waiting."
                    ),
                    (needed, 0) => format!(
                        "{} of {needed} minutes today. A little more can start your next streak.",
                        profile.today.minutes.min(needed)
                    ),
                    (needed, streak) => format!(
                        "{} of {needed} minutes today. Your {streak}-day streak is still waiting.",
                        profile.today.minutes.min(needed)
                    ),
                },
                day,
                topic: None,
            });
        }
    }
    if due && prefs.freeze_refill && refill_due(profile) {
        let remaining = profile.quests.iter().filter(|quest| !quest.done).count();
        candidates.push(Candidate {
            kind: "reminder_freeze_refill", key: format!("reminder:freeze_refill:{day}"), title: "Earn another streak freeze".to_string(),
            body: format!("Finish your {remaining} remaining daily {} to earn another freeze. You have {} of {MAX_FREEZES} stored.",
                if remaining == 1 { "quest" } else { "quests" }, profile.stored_freezes), day,
            topic: None,
        });
    }
    if prefs.weekly_recap
        && let Some(recap) = previous_week.filter(|recap| {
            recap.week_end > recap_since
                && now_ms >= recap_due(&prefs, clock, recap.week_end)
                && now_ms < recap.valid_until
        })
    {
        candidates.push(Candidate {
            kind: "reminder_weekly_recap",
            key: format!("reminder:weekly_recap:{}", recap.week_start),
            title: "Your weekly study recap".to_string(),
            body: recap_body(&recap, profile),
            day,
            topic: recap.rank.map(|rank| format!("place:{rank}")),
        });
    }
    for candidate in candidates {
        if store.is_seen(user, &candidate.key)? {
            continue;
        }
        let already_urgent = store.is_seen(user, &urgent_key)?;
        if already_urgent && matches!(candidate.kind, "reminder_daily" | "reminder_milestone") {
            continue;
        }
        let used = used_budget(store, user, clock, now_ms)?;
        let reserve = prefs.urgent_streak
            && unprotected(profile)
            && !already_urgent
            && candidate.kind != "reminder_urgent";
        let allowance = prefs.daily_limit.saturating_sub(u8::from(reserve));
        if used >= allowance {
            continue;
        }
        store.send_once_about(
            &Outgoing {
                to: user,
                from: "",
                title: &candidate.title,
                body: &candidate.body,
                kind: candidate.kind,
            },
            candidate.topic.as_deref(),
            &candidate.key,
            candidate.day,
            now_ms,
            false,
        )?;
    }
    Ok(())
}

async fn get_reminders(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
) -> Result<Json<Settings>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    settings(&app.store.lock().unwrap(), &user)
        .map(Json)
        .map_err(store_error)
}

async fn set_reminders(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    Json(settings): Json<Settings>,
) -> Result<Json<Settings>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    if !settings.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    save_settings(&mut app.store.lock().unwrap(), &user, &settings).map_err(store_error)?;
    Ok(Json(settings))
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new().route(
        "/api/community/reminders/{user}",
        get(get_reminders).post(set_reminders),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::{FreezePolicy, HistoryDay, Review};
    use crate::test_support::*;

    const DATE: i64 = 20_000;
    fn at(hour: i64) -> i64 {
        DATE * DAY_MS + hour * HOUR_MS
    }

    fn store() -> (Store, std::path::PathBuf) {
        let (store, path) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        (store, path)
    }

    // These fixtures use a simulated calendar; record settings at its baseline
    // instead of the host's wall clock. Event-boundary tests pass explicit times.
    fn save_settings(store: &mut Store, user: &str, value: &Settings) -> Result<(), Error> {
        super::save_settings_at(store, user, value, at(20))
    }

    fn profile(clock: &Clock, now: i64) -> Profile {
        game::compute_with_freezes(
            "hill",
            "hill",
            &[Review {
                id: now - DAY_MS,
                cid: 1,
                last_ivl: 1,
                ivl: None,
                ease: None,
                time_ms: 10_000,
                kind: 1,
            }],
            clock,
            &Week::default(),
            now,
            &FreezePolicy::default(),
        )
    }

    fn run(store: &mut Store, profile: &Profile, clock: &Clock, now: i64) {
        tick(store, "hill", profile, clock, &Week::default(), now, None).unwrap();
    }

    #[test]
    fn own_week_end_matches_fixture() {
        for case in game::weekly_fixture::cases() {
            assert_eq!(
                own_week_end(&case.clock, case.now_ms),
                case.expected.own_week_ends_at,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn quiet_hours_match_fixture() {
        #[derive(Deserialize)]
        struct Case {
            name: String,
            start: u8,
            end: u8,
            hour: i64,
            quiet: bool,
        }
        #[derive(Deserialize)]
        struct Fixture {
            cases: Vec<Case>,
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("../tests/fixtures/quiet_hours.json")).unwrap();
        for case in fixture.cases {
            let settings = Settings {
                quiet_start: case.start,
                quiet_end: case.end,
                ..Settings::default()
            };
            assert!(settings.valid(), "{}", case.name);
            assert_eq!(settings.quiet(case.hour), case.quiet, "{}", case.name);
        }
    }

    #[test]
    fn reminders_are_individually_opt_in_and_settings_validate() {
        let (mut store, path) = store();
        let defaults = settings(&store, "hill").unwrap();
        assert_eq!(defaults, Settings::default());
        assert_eq!(
            (
                defaults.reminder_hour,
                defaults.quiet_start,
                defaults.quiet_end,
                defaults.daily_limit
            ),
            (20, 22, 9, 1)
        );
        assert!(serde_json::from_str::<Settings>(r#"{"unknown": true}"#).is_err());
        run(
            &mut store,
            &profile(&Clock::default(), at(21)),
            &Clock::default(),
            at(21),
        );
        assert!(store.notifications("hill", at(21)).unwrap().is_empty());
        let bad = Settings {
            daily_limit: 0,
            ..defaults.clone()
        };
        assert!(save_settings(&mut store, "hill", &bad).is_err());
        let enabled = Settings {
            gentle_daily: true,
            ..defaults
        };
        save_settings(&mut store, "hill", &enabled).unwrap();
        run(
            &mut store,
            &profile(&Clock::default(), at(20)),
            &Clock::default(),
            at(20),
        );
        assert_eq!(store.notifications("hill", at(20)).unwrap().len(), 1);
        assert!(!settings(&store, "stranger").unwrap().gentle_daily);
        cleanup(store, path);
    }

    #[test]
    fn reopening_retires_legacy_risk_pushes_without_losing_deduplication() {
        let (mut store, path) = store();
        let notice = Outgoing {
            to: "hill",
            from: "",
            title: "Streak at risk",
            body: "Old global warning",
            kind: "risk",
        };
        store
            .send_once(&notice, "risk:legacy", DATE, at(20), true)
            .unwrap();
        assert_eq!(store.take_deck_deliveries(at(20)).unwrap().len(), 1);
        // As left by a server from before versioning.
        store.conn.execute_batch("pragma user_version = 0").unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert!(store.take_deck_deliveries(at(20)).unwrap().is_empty());
        assert!(store.is_seen("hill", "risk:legacy").unwrap());
        assert!(store.notifications("hill", at(20)).unwrap().is_empty());
        cleanup(store, path);
    }

    #[test]
    fn unrelated_settings_preserve_failed_urgent_delivery_and_its_budget() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let now = at(21);
        let p = profile(&clock, now);
        let mut prefs = Settings {
            urgent_streak: true,
            ..Settings::default()
        };
        save_settings(&mut store, "hill", &prefs).unwrap();
        run(&mut store, &p, &clock, now);
        let notice = store.notifications("hill", now).unwrap().remove(0);
        assert_eq!(notice.kind, "reminder_urgent");
        assert!(store.begin_push(notice.id, now).unwrap());
        store.finish_push(notice.id, false, now).unwrap();

        prefs.weekly_recap = true;
        super::save_settings_at(&mut store, "hill", &prefs, now + 1000).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let retry_at = now + 20_000;
        let inbox = store.notifications("hill", retry_at).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].id, notice.id);
        assert!(store.take_deck_deliveries(retry_at - 1).unwrap().is_empty());
        let pending = store.take_deck_deliveries(retry_at).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].notification.id, notice.id);
        assert_eq!(
            delivery_guard(
                &store,
                "hill",
                &notice,
                &p,
                &clock,
                &Week::default(),
                retry_at,
            )
            .unwrap(),
            DeliveryGuard::Deliver
        );
        run(&mut store, &p, &clock, retry_at);
        assert_eq!(store.notifications("hill", retry_at).unwrap().len(), 1);
        assert_eq!(used_budget(&store, "hill", &clock, retry_at).unwrap(), 1);

        prefs.quiet_start = 21;
        super::save_settings_at(&mut store, "hill", &prefs, retry_at).unwrap();
        assert_eq!(
            delivery_guard(
                &store,
                "hill",
                &notice,
                &p,
                &clock,
                &Week::default(),
                retry_at,
            )
            .unwrap(),
            DeliveryGuard::Defer,
            "retained notices still honor newly configured quiet hours"
        );

        prefs.urgent_streak = false;
        super::save_settings_at(&mut store, "hill", &prefs, retry_at).unwrap();
        assert!(store.notifications("hill", retry_at).unwrap().is_empty());
        assert!(store.take_deck_deliveries(retry_at).unwrap().is_empty());
        assert_eq!(used_budget(&store, "hill", &clock, retry_at).unwrap(), 1);
        assert!(
            store
                .is_seen("hill", &format!("reminder:urgent:{}", p.day))
                .unwrap()
        );
        cleanup(store, path);
    }

    #[test]
    fn retained_daily_reminder_waits_for_a_later_preferred_hour() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let p = profile(&clock, at(20));
        let mut prefs = Settings {
            gentle_daily: true,
            ..Settings::default()
        };
        save_settings(&mut store, "hill", &prefs).unwrap();
        run(&mut store, &p, &clock, at(20));
        let notice = store.notifications("hill", at(20)).unwrap().remove(0);
        prefs.reminder_hour = 21;
        super::save_settings_at(&mut store, "hill", &prefs, at(20) + 60_000).unwrap();
        for (now, expected) in [
            (at(20) + 60_000, DeliveryGuard::Defer),
            (at(21), DeliveryGuard::Deliver),
        ] {
            run(&mut store, &p, &clock, now);
            assert_eq!(
                delivery_guard(&store, "hill", &notice, &p, &clock, &Week::default(), now).unwrap(),
                expected
            );
            let inbox = store.notifications("hill", now).unwrap();
            assert_eq!(inbox.len(), 1);
            assert_eq!(inbox[0].id, notice.id);
            assert_eq!(used_budget(&store, "hill", &clock, now).unwrap(), 1);
        }
        cleanup(store, path);
    }

    #[test]
    fn quiet_hours_wrap_and_urgent_uses_last_allowed_window() {
        let prefs = Settings::default();
        let clock = Clock::default();
        for hour in [22, 23, 0, 8] {
            assert!(prefs.quiet(hour));
        }
        for hour in [9, 20, 21] {
            assert!(!prefs.quiet(hour));
        }
        assert!(!urgent_window(&prefs, &clock, at(20)));
        assert!(urgent_window(&prefs, &clock, at(21)));
        assert!(!urgent_window(&prefs, &clock, at(23)));
        let daytime = Settings {
            quiet_start: 9,
            quiet_end: 17,
            ..prefs.clone()
        };
        let morning_cutoff = Clock {
            rollover_hour: 10,
            ..clock
        };
        assert!(urgent_window(&daytime, &morning_cutoff, at(8)));
        assert!(daytime.quiet(10));
        assert!(!daytime.quiet(20));
        let chosen_overnight = Settings {
            quiet_start: 0,
            quiet_end: 0,
            ..prefs
        };
        assert!(urgent_window(&chosen_overnight, &clock, at(26)));
        let offset = Clock {
            offset_west_min: -120,
            ..clock
        };
        assert!(urgent_window(&Settings::default(), &offset, at(19)));
        let week_end = Week::default().end_after(at(20));
        assert!(deadline_window(
            &Settings::default(),
            &clock,
            week_end - 7 * HOUR_MS,
            week_end
        ));
        assert!(!deadline_window(
            &Settings::default(),
            &clock,
            week_end - 6 * HOUR_MS,
            week_end
        ));
        assert!(deadline_window(
            &Settings::default(),
            &offset,
            week_end - 9 * HOUR_MS,
            week_end
        ));
    }

    #[test]
    fn reminder_before_rollover_waits_for_the_end_of_each_anki_day() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let prefs = Settings {
            gentle_daily: true,
            reminder_hour: 1,
            quiet_start: 0,
            quiet_end: 0,
            ..Settings::default()
        };
        save_settings(&mut store, "hill", &prefs).unwrap();
        assert!(!reminder_due(&prefs, &clock, at(20)));
        assert!(reminder_due(&prefs, &clock, at(25)));
        run(&mut store, &profile(&clock, at(25)), &clock, at(25));
        assert_eq!(store.notifications("hill", at(25)).unwrap().len(), 1);
        run(&mut store, &profile(&clock, at(28)), &clock, at(28));
        run(&mut store, &profile(&clock, at(44)), &clock, at(44));
        assert_eq!(
            used_budget(&store, "hill", &clock, at(44)).unwrap(),
            1,
            "04:00 rollover must not trigger the next 01:00 reminder early"
        );
        assert!(store.notifications("hill", at(44)).unwrap().is_empty());
        run(&mut store, &profile(&clock, at(49)), &clock, at(49));
        let notice = store.notifications("hill", at(49)).unwrap().remove(0);
        assert_eq!(notice.day, clock.day(at(49)));
        let east = Clock {
            offset_west_min: -120,
            ..clock
        };
        assert!(
            reminder_due(&prefs, &east, at(23)),
            "01:00 local time is due"
        );
        assert!(
            !reminder_due(&prefs, &east, at(26)),
            "04:00 local rollover starts a new window"
        );
        cleanup(store, path);
    }

    #[test]
    fn freeze_baseline_is_the_saved_opt_in_even_if_worker_restarts_after_rollover() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let mut prefs = Settings {
            freeze_used: true,
            ..Settings::default()
        };
        super::save_settings_at(&mut store, "hill", &prefs, at(27)).unwrap();
        // An unrelated settings edit after rollover must retain the opt-in time.
        prefs.reminder_hour = 19;
        super::save_settings_at(&mut store, "hill", &prefs, at(29)).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let mut p = profile(&clock, at(33));
        p.history.push(HistoryDay {
            observed: 0,
            at: at(4),
            date: game::date_string(DATE),
            xp: 0,
            reviews: 0,
            time_ms: 0,
            new_cards: 0,
            streak: 1,
            frozen: true,
            streak_minutes: 0,
            state: game::DayState::Frozen,
        });
        run(&mut store, &p, &clock, at(33));
        assert_eq!(
            baseline(&store, "hill", "freeze_used", true, at(33)).unwrap(),
            at(27)
        );
        let notices = store.notifications("hill", at(33)).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, "reminder_freeze_used");
        // Re-enabling after a past event establishes a new backfill boundary.
        prefs.freeze_used = false;
        super::save_settings_at(&mut store, "hill", &prefs, at(34)).unwrap();
        prefs.freeze_used = true;
        super::save_settings_at(&mut store, "hill", &prefs, at(35)).unwrap();
        assert_eq!(
            baseline(&store, "hill", "freeze_used", true, at(36)).unwrap(),
            at(35)
        );
        cleanup(store, path);
    }

    #[test]
    fn recap_opted_in_before_week_end_survives_a_delayed_first_tick() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let week = Week::default();
        let end = week.end_after(at(20));
        let prefs = Settings {
            weekly_recap: true,
            quiet_start: 0,
            quiet_end: 0,
            ..Settings::default()
        };
        super::save_settings_at(&mut store, "hill", &prefs, end - HOUR_MS).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let now = end + DAY_MS + HOUR_MS;
        let p = profile(&clock, now);
        let recap = Recap {
            week_start: end - 7 * DAY_MS,
            week_end: end,
            valid_until: end + 7 * DAY_MS,
            days_studied: 5,
            xp: 500,
            daily_wins: 2,
            rank: Some(2),
            improvement_xp: 100,
            ..Recap::default()
        };
        tick(&mut store, "hill", &p, &clock, &week, now, Some(recap)).unwrap();
        assert_eq!(
            store.notifications("hill", now).unwrap()[0].kind,
            "reminder_weekly_recap"
        );
        assert_eq!(
            baseline(&store, "hill", "weekly_recap", true, now).unwrap(),
            end - HOUR_MS
        );
        cleanup(store, path);
    }

    #[test]
    fn recap_eligibility_uses_the_archive_clock_after_configuration_changes() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let archive_week = Week::default();
        let current_week = Week {
            rollover_hour: 5,
            ..archive_week
        };
        let end = archive_week.end_after(at(20));
        let prefs = Settings {
            weekly_recap: true,
            quiet_start: 0,
            quiet_end: 0,
            ..Settings::default()
        };
        super::save_settings_at(&mut store, "hill", &prefs, end - HOUR_MS).unwrap();
        let now = end + DAY_MS + HOUR_MS;
        let p = profile(&clock, now);
        let recap = Recap {
            week_start: end - 7 * DAY_MS,
            week_end: end,
            valid_until: end + 7 * DAY_MS,
            days_studied: 5,
            xp: 500,
            daily_wins: 2,
            rank: Some(2),
            improvement_xp: 100,
            ..Recap::default()
        };
        for _ in 0..2 {
            tick(
                &mut store,
                "hill",
                &p,
                &clock,
                &current_week,
                now,
                Some(recap.clone()),
            )
            .unwrap();
        }
        let notices = store.notifications("hill", now).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, "reminder_weekly_recap");

        // A new recipient avoids the first player's deduplication key, proving
        // the archive deadline itself prevents a stale recap from being queued.
        super::save_settings_at(&mut store, "friend", &prefs, end - HOUR_MS).unwrap();
        let expired = recap.valid_until;
        let p = profile(&clock, expired);
        tick(
            &mut store,
            "friend",
            &p,
            &clock,
            &current_week,
            expired,
            Some(recap),
        )
        .unwrap();
        assert!(store.notifications("friend", expired).unwrap().is_empty());
        cleanup(store, path);
    }

    #[test]
    fn urgent_requires_a_real_unprotected_streak_and_copy_distinguishes_paused_protection() {
        let (mut store, path) = store();
        let clock = Clock::default();
        save_settings(
            &mut store,
            "hill",
            &Settings {
                urgent_streak: true,
                ..Settings::default()
            },
        )
        .unwrap();
        let mut p = profile(&clock, at(21));
        p.freezes_enabled = true;
        p.freezes = 1;
        p.stored_freezes = 1;
        run(&mut store, &p, &clock, at(21));
        assert!(store.notifications("hill", at(21)).unwrap().is_empty());
        p.freezes = 0;
        p.freezes_enabled = false;
        p.today.reviews = 1;
        run(&mut store, &p, &clock, at(21));
        assert!(store.notifications("hill", at(21)).unwrap().is_empty());
        p.today.reviews = 0;
        p.streak = 0;
        run(&mut store, &p, &clock, at(21));
        assert!(
            store.notifications("hill", at(21)).unwrap().is_empty(),
            "an empty streak cannot be at risk"
        );
        p.streak = 1;
        run(&mut store, &p, &clock, at(21));
        let notices = store.notifications("hill", at(21)).unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].body.contains("protection is off"));
        assert!(!notices[0].body.contains("No freezes"));
        p.freezes_enabled = true;
        p.stored_freezes = 0;
        p.day += 1;
        run(&mut store, &p, &clock, at(45));
        let next = store.notifications("hill", at(45)).unwrap();
        assert_eq!(next.len(), 1);
        assert!(next[0].body.contains("No freezes available"));
        cleanup(store, path);
    }

    #[test]
    fn daily_budget_reserves_urgency_survives_restart_and_cancellation() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let mut p = profile(&clock, at(20));
        p.streak = 6;
        let prefs = Settings {
            gentle_daily: true,
            milestone: true,
            urgent_streak: true,
            daily_limit: 2,
            ..Settings::default()
        };
        save_settings(&mut store, "hill", &prefs).unwrap();
        run(&mut store, &p, &clock, at(20));
        let notices = store.notifications("hill", at(20)).unwrap();
        assert_eq!(
            notices.len(),
            1,
            "reserve the second slot for the later urgent warning"
        );
        assert_eq!(notices[0].kind, "reminder_milestone");
        cancel(&mut store, notices[0].id).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        initialize(&store.conn).unwrap();
        run(&mut store, &p, &clock, at(21));
        run(&mut store, &p, &clock, at(21));
        let notices = store.notifications("hill", at(21)).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, "reminder_urgent");
        assert_eq!(used_budget(&store, "hill", &clock, at(21)).unwrap(), 2);
        cleanup(store, path);
    }

    #[test]
    fn a_rest_day_sends_no_study_reminder() {
        let clock = Clock::default();
        for (rest_day, expected) in [(false, 1), (true, 0)] {
            let (mut store, path) = store();
            let mut p = profile(&clock, at(20));
            p.streak = 6;
            p.rest_day = rest_day;
            let prefs = Settings {
                gentle_daily: true,
                milestone: true,
                ..Settings::default()
            };
            save_settings(&mut store, "hill", &prefs).unwrap();
            run(&mut store, &p, &clock, at(20));
            let sent = store.notifications("hill", at(20)).unwrap().len();
            assert_eq!(sent, expected, "rest day: {rest_day}");
            cleanup(store, path);
        }
    }

    #[test]
    fn pending_study_reminders_cancel_on_a_new_rest_day() {
        let clock = Clock::default();
        for (gentle_daily, milestone, kind) in [
            (true, false, "reminder_daily"),
            (false, true, "reminder_milestone"),
        ] {
            let (mut store, path) = store();
            let mut p = profile(&clock, at(20));
            p.streak = 6;
            save_settings(
                &mut store,
                "hill",
                &Settings {
                    gentle_daily,
                    milestone,
                    ..Settings::default()
                },
            )
            .unwrap();
            run(&mut store, &p, &clock, at(20));
            let notice = store.notifications("hill", at(20)).unwrap().remove(0);
            assert_eq!(notice.kind, kind);
            assert_eq!(
                delivery_guard(
                    &store,
                    "hill",
                    &notice,
                    &p,
                    &clock,
                    &Week::default(),
                    at(20)
                )
                .unwrap(),
                DeliveryGuard::Deliver
            );

            p.rest_day = true;
            assert_eq!(
                delivery_guard(
                    &store,
                    "hill",
                    &notice,
                    &p,
                    &clock,
                    &Week::default(),
                    at(20)
                )
                .unwrap(),
                DeliveryGuard::Cancel
            );
            cancel_stale(&mut store, "hill", &p, &clock, &Week::default(), at(20)).unwrap();
            assert!(store.notifications("hill", at(20)).unwrap().is_empty());
            cleanup(store, path);
        }
    }

    #[test]
    fn delivery_rechecks_study_rollover_quiet_time_and_settings() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let p = profile(&clock, at(20));
        save_settings(
            &mut store,
            "hill",
            &Settings {
                gentle_daily: true,
                ..Settings::default()
            },
        )
        .unwrap();
        run(&mut store, &p, &clock, at(20));
        let notice = store.notifications("hill", at(20)).unwrap().remove(0);
        let guard = |store: &Store, p: &Profile, now| {
            delivery_guard(store, "hill", &notice, p, &clock, &Week::default(), now).unwrap()
        };
        assert_eq!(guard(&store, &p, at(20)), DeliveryGuard::Deliver);
        store
            .conn
            .execute(
                "update notifications set pushed = 1 where id = ?1",
                [notice.id],
            )
            .unwrap();
        assert_eq!(
            guard(&store, &p, at(20)),
            DeliveryGuard::Deliver,
            "already pushed notices remain in the inbox while current"
        );
        assert_eq!(guard(&store, &p, at(22)), DeliveryGuard::Defer);
        let mut studied = p.clone();
        studied.today.reviews = 1;
        assert_eq!(guard(&store, &studied, at(21)), DeliveryGuard::Cancel);
        assert_eq!(guard(&store, &p, at(28)), DeliveryGuard::Cancel);
        save_settings(&mut store, "hill", &Settings::default()).unwrap();
        assert_eq!(guard(&store, &p, at(21)), DeliveryGuard::Cancel);
        assert!(store.notifications("hill", at(21)).unwrap().is_empty());
        cleanup(store, path);
    }

    #[test]
    fn refill_is_only_for_enabled_unfinished_earning_opportunities() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let mut p = profile(&clock, at(20));
        p.freezes_enabled = false;
        save_settings(
            &mut store,
            "hill",
            &Settings {
                freeze_refill: true,
                ..Settings::default()
            },
        )
        .unwrap();
        run(&mut store, &p, &clock, at(20));
        assert!(store.notifications("hill", at(20)).unwrap().is_empty());
        p.freezes_enabled = true;
        p.stored_freezes = MAX_FREEZES;
        run(&mut store, &p, &clock, at(20));
        assert!(store.notifications("hill", at(20)).unwrap().is_empty());
        p.stored_freezes = 1;
        p.freeze_earned_today = true;
        run(&mut store, &p, &clock, at(20));
        assert!(store.notifications("hill", at(20)).unwrap().is_empty());
        p.freeze_earned_today = false;
        run(&mut store, &p, &clock, at(20));
        assert_eq!(
            store.notifications("hill", at(20)).unwrap()[0].kind,
            "reminder_freeze_refill"
        );
        p.quests.iter_mut().for_each(|quest| quest.done = true);
        cancel_stale(&mut store, "hill", &p, &clock, &Week::default(), at(21)).unwrap();
        assert!(store.notifications("hill", at(21)).unwrap().is_empty());
        cleanup(store, path);
    }

    #[test]
    fn freeze_used_suppresses_history_then_waits_until_waking_hours() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let mut p = profile(&clock, at(20));
        p.history.push(HistoryDay {
            observed: 0,
            at: at(4) - DAY_MS,
            date: game::date_string(DATE - 1),
            xp: 0,
            reviews: 0,
            time_ms: 0,
            new_cards: 0,
            streak: 1,
            frozen: true,
            streak_minutes: 0,
            state: game::DayState::Frozen,
        });
        save_settings(
            &mut store,
            "hill",
            &Settings {
                freeze_used: true,
                ..Settings::default()
            },
        )
        .unwrap();
        run(&mut store, &p, &clock, at(20));
        assert!(
            store.notifications("hill", at(20)).unwrap().is_empty(),
            "no historical freeze notification on opt-in"
        );
        p.history.push(HistoryDay {
            observed: 0,
            at: at(4),
            date: game::date_string(DATE),
            xp: 0,
            reviews: 0,
            time_ms: 0,
            new_cards: 0,
            streak: 1,
            frozen: true,
            streak_minutes: 0,
            state: game::DayState::Frozen,
        });
        p.day += 1;
        run(&mut store, &p, &clock, at(28));
        assert!(
            store.notifications("hill", at(28)).unwrap().is_empty(),
            "freeze consumed during quiet hours"
        );
        run(&mut store, &p, &clock, at(33));
        let notices = store.notifications("hill", at(33)).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, "reminder_freeze_used");
        assert_eq!(notices[0].title, "A freeze covered yesterday");
        assert_eq!(
            notices[0].body,
            format!(
                "You have {} {} left.",
                p.stored_freezes,
                if p.stored_freezes == 1 {
                    "freeze"
                } else {
                    "freezes"
                }
            )
        );
        run(&mut store, &p, &clock, at(34));
        assert_eq!(store.notifications("hill", at(34)).unwrap().len(), 1);
        cleanup(store, path);
    }

    #[test]
    fn freeze_used_after_a_missed_day_names_the_covered_day() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let mut p = profile(&clock, at(20));
        p.history.push(HistoryDay {
            observed: 0,
            at: at(4),
            date: game::date_string(DATE),
            xp: 0,
            reviews: 0,
            time_ms: 0,
            new_cards: 0,
            streak: 1,
            frozen: true,
            streak_minutes: 0,
            state: game::DayState::Frozen,
        });
        save_settings(
            &mut store,
            "hill",
            &Settings {
                freeze_used: true,
                ..Settings::default()
            },
        )
        .unwrap();
        // Returning a full day after the frozen day ended: not yesterday any more.
        p.day += 2;
        run(&mut store, &p, &clock, at(33) + DAY_MS);
        let notices = store.notifications("hill", at(33) + DAY_MS).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, "reminder_freeze_used");
        assert_eq!(
            notices[0].title,
            format!("A freeze covered {}", game::date_string(DATE))
        );
        cleanup(store, path);
    }

    #[test]
    fn weekly_recap_is_once_for_newly_finished_week_and_closing_needs_activity() {
        let (mut store, path) = store();
        let clock = Clock::default();
        let week = Week::default();
        let end = week.end_after(at(20));
        let prefs = Settings {
            weekly_recap: true,
            weekly_closing: true,
            quiet_start: 0,
            quiet_end: 0,
            daily_limit: 2,
            ..Settings::default()
        };
        save_settings(&mut store, "hill", &prefs).unwrap();
        let mut p = profile(&clock, at(20));
        let historical = Recap {
            week_start: end - 14 * DAY_MS,
            week_end: end - 7 * DAY_MS,
            valid_until: end,
            days_studied: 6,
            xp: 800,
            daily_wins: 2,
            rank: Some(1),
            improvement_xp: 50,
            ..Recap::default()
        };
        tick(
            &mut store,
            "hill",
            &p,
            &clock,
            &week,
            at(20),
            Some(historical),
        )
        .unwrap();
        assert!(
            store.notifications("hill", at(20)).unwrap().is_empty(),
            "no old recap when enabled"
        );
        p.week_xp = 0;
        run(&mut store, &p, &clock, end - HOUR_MS);
        assert!(
            store
                .notifications("hill", end - HOUR_MS)
                .unwrap()
                .is_empty()
        );
        p.week_xp = 500;
        run(&mut store, &p, &clock, end - HOUR_MS);
        let closing = &store.notifications("hill", end - HOUR_MS).unwrap()[0];
        assert_eq!(closing.kind, "reminder_weekly_closing");
        assert_eq!(
            closing.body,
            "The weekly competition closes for you in 1 hour, at 04:00. You have 500 XP this week."
        );
        let pacific = Clock {
            offset_west_min: 420,
            rollover_hour: 4,
        };
        assert!(
            closing_body(&p, &pacific, end - 3 * HOUR_MS)
                .starts_with("The weekly competition closes for you in 10 hours, at 04:00.")
        );
        let recap = Recap {
            week_start: end - 7 * DAY_MS,
            week_end: end,
            valid_until: end + 7 * DAY_MS,
            days_studied: 5,
            xp: 500,
            daily_wins: 2,
            rank: Some(2),
            improvement_xp: 100,
            reviews: 340,
            minutes: 95,
            ranked: 4,
            best_day: Some(("2024-10-02".into(), 180)),
            circle_place: Some((1, 3)),
            ..Recap::default()
        };
        let now = end + 5 * HOUR_MS;
        p.day = clock.day(now);
        tick(
            &mut store,
            "hill",
            &p,
            &clock,
            &week,
            now,
            Some(recap.clone()),
        )
        .unwrap();
        tick(&mut store, "hill", &p, &clock, &week, now, Some(recap)).unwrap();
        let notices = store.notifications("hill", now).unwrap();
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.kind == "reminder_weekly_recap")
                .count(),
            1
        );
        let recap = notices
            .iter()
            .find(|notice| notice.kind == "reminder_weekly_recap")
            .unwrap();
        assert_eq!(
            recap.body,
            [
                "340 reviews in 95 minutes over 5 study days, 500 XP.",
                "Place #2 of 4 on the weekly board.",
                "Among your friends: #1 of 3.",
                "100 more XP than the previous week.",
                "Best day: 2024-10-02 with 180 XP.",
                "Daily wins: 2.",
                "Current streak: 1 day.",
            ]
            .join("\n")
        );
        assert_eq!(recap.topic.as_deref(), Some("place:2"));
        let mut german = store
            .notifications("hill", now)
            .unwrap()
            .into_iter()
            .find(|notice| notice.kind == "reminder_weekly_recap")
            .unwrap();
        crate::i18n::notification(&mut german, "de", "");
        assert_eq!(
            german.body.lines().nth(1),
            Some("Platz 2 von 4 in der Wochenrangliste.")
        );
        assert_eq!(german.body.lines().count(), 7);
        cleanup(store, path);
    }

    #[test]
    fn the_recap_waits_for_each_players_monday_morning() {
        // The shared week closes on Monday 2024-10-07 at 04:00 UTC.
        let week = Week::default();
        let end = week.end_after(at(20));
        let prefs = Settings::default();
        let clock = |offset_west_min, rollover_hour| Clock {
            offset_west_min,
            rollover_hour,
        };
        // California's Sunday (21:00 at the close) and Buenos Aires's (01:00 on Monday) still
        // count toward the closed week until their 04:00 rollover; then quiet hours end at 09:00.
        assert_eq!(recap_due(&prefs, &clock(420, 4), end), end + 12 * HOUR_MS);
        assert_eq!(recap_due(&prefs, &clock(180, 4), end), end + 8 * HOUR_MS);
        // East of the week's time zone a Monday begins before the close, so it is that week's
        // last day and the recap comes on Tuesday morning.
        assert_eq!(recap_due(&prefs, &clock(-120, 4), end), end + 27 * HOUR_MS);
        // Without quiet hours morning is 09:00, and a day that ends later is recapped at once.
        let open = Settings {
            quiet_start: 0,
            quiet_end: 0,
            ..Settings::default()
        };
        assert_eq!(recap_due(&open, &clock(0, 4), end), end + 5 * HOUR_MS);
        assert_eq!(recap_due(&open, &clock(0, 12), end), end + 8 * HOUR_MS);

        let (mut store, path) = store();
        let pacific = clock(420, 4);
        save_settings(
            &mut store,
            "hill",
            &Settings {
                weekly_recap: true,
                ..Settings::default()
            },
        )
        .unwrap();
        let recap = Recap {
            week_start: end - 7 * DAY_MS,
            week_end: end,
            valid_until: end + 7 * DAY_MS,
            reviews: 10,
            ..Recap::default()
        };
        for (now, sent) in [
            (end + HOUR_MS, 0),
            (end + 11 * HOUR_MS, 0),
            (end + 12 * HOUR_MS, 1),
        ] {
            let p = profile(&pacific, now);
            tick(
                &mut store,
                "hill",
                &p,
                &pacific,
                &week,
                now,
                Some(recap.clone()),
            )
            .unwrap();
            assert_eq!(
                store.notifications("hill", now).unwrap().len(),
                sent,
                "at {now}"
            );
        }
        cleanup(store, path);
    }

    #[test]
    fn a_daily_minimum_keeps_reminders_going_until_it_is_met_and_says_so() {
        let (mut store, path) = store();
        let clock = Clock::default();
        save_settings(
            &mut store,
            "hill",
            &Settings {
                urgent_streak: true,
                gentle_daily: true,
                ..Settings::default()
            },
        )
        .unwrap();
        let mut p = profile(&clock, at(21));
        p.freezes = 0;
        p.freezes_enabled = true;
        p.today.reviews = 12;
        p.today.minutes = 6;
        p.today.streak_minutes = 10;
        assert!(unprotected(&p));
        run(&mut store, &p, &clock, at(21));
        let notices = store.notifications("hill", at(21)).unwrap();
        let urgent = notices
            .iter()
            .find(|notice| notice.kind == "reminder_urgent")
            .unwrap();
        assert!(
            urgent
                .body
                .contains("Anki cutoff, with 6 of 10 minutes done. No freezes available."),
            "{}",
            urgent.body
        );
        let guard = |p: &Profile| {
            delivery_guard(&store, "hill", urgent, p, &clock, &Week::default(), at(21)).unwrap()
        };
        assert_eq!(guard(&p), DeliveryGuard::Deliver);
        let mut done = p.clone();
        done.today.minutes = 10;
        assert!(!unprotected(&done));
        assert_eq!(guard(&done), DeliveryGuard::Cancel);
        assert_eq!(next_milestone(&done), None);
        cleanup(store, path);
    }

    #[tokio::test]
    async fn community_reminder_preferences_require_owner_auth_and_validate_before_saving() {
        let (app, path) = fixture();
        assert_eq!(
            get_reminders(
                State(app.clone()),
                UrlPath("cerro".into()),
                HeaderMap::new()
            )
            .await
            .err()
            .unwrap(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get_reminders(State(app.clone()), UrlPath("cerro".into()), headers("hill"))
                .await
                .err()
                .unwrap(),
            StatusCode::UNAUTHORIZED
        );
        let prefs = get_reminders(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
        )
        .await
        .unwrap()
        .0;
        assert!(!prefs.urgent_streak);
        let mut enabled = prefs.clone();
        enabled.urgent_streak = true;
        let _ = set_reminders(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(enabled.clone()),
        )
        .await
        .unwrap();
        let mut invalid = enabled.clone();
        invalid.quiet_start = 24;
        assert_eq!(
            set_reminders(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(invalid)
            )
            .await
            .err()
            .unwrap(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get_reminders(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro")
            )
            .await
            .unwrap()
            .0,
            enabled
        );
        assert!(
            !get_reminders(State(app.clone()), UrlPath("hill".into()), headers("hill"))
                .await
                .unwrap()
                .0
                .urgent_streak
        );
        cleanup(app, path);
    }
}
