//! What a player can do about their data: download all of it, or delete their account and everything with it.
//! Every table is listed in `OWNED` or `SHARED`, and a test fails when a new one is not, so nothing new escapes deletion or export.

use crate::accounts::{has_password, password_matches};
use crate::web_util::base64;
use crate::web_util::escape;
use crate::web_util::{refuse, reply};
use crate::{access, app::App, app::now_ms, i18n};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::{Json, Router, routing::get};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;

/// Who runs this server, for the privacy notice.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub operator: Option<String>,
    pub contact: Option<String>,
    pub hosting: Option<String>,
    /// The company whose proxy all traffic to the server passes through.
    pub proxy: Option<String>,
    /// Where donated review data is stored, when that isn't on the server itself.
    pub donation_storage: Option<String>,
    /// The URL of a legal notice served elsewhere. Wins over `address`.
    pub imprint: Option<String>,
    /// The operator's postal address. With it, the server serves its own legal notice at
    /// [`LEGAL_NOTICE`].
    pub address: Option<String>,
}

/// The legal notice the server serves from the operator settings.
pub(crate) const LEGAL_NOTICE: &str = "/legal-notice";

impl Notice {
    /// Who runs the server, as HTML.
    pub(crate) fn operator(&self) -> String {
        self.operator.as_deref().map_or_else(
            || "the person who runs this AnkiQuest server".to_string(),
            escape,
        )
    }

    /// The contact address as a sentence of HTML, or nothing.
    pub(crate) fn contact(&self) -> String {
        self.contact.as_deref().map_or_else(String::new, |contact| {
            let contact = escape(contact);
            format!(" Contact: <a href=\"mailto:{contact}\">{contact}</a>.")
        })
    }

    /// The link to the legal notice as HTML, or nothing.
    pub(crate) fn imprint(&self) -> String {
        let url = match (&self.imprint, &self.address) {
            (Some(url), _) => escape(url),
            (None, Some(_)) => LEGAL_NOTICE.to_string(),
            (None, None) => return String::new(),
        };
        format!(" <a href=\"{url}\">Legal notice</a>.")
    }

    /// The postal address as HTML lines, or `None` when the operator gave none.
    fn address(&self) -> Option<String> {
        let address = self.address.as_deref()?;
        let lines: Vec<String> = address
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(escape)
            .collect();
        Some(lines.join("<br>"))
    }
}

/// What a download contains: (section, query taking the player as ?1).
const EXPORT: &[(&str, &str)] = &[
    ("account", "select user, display, created_at from accounts where user = ?1"),
    ("devices", "select t.device, t.created_at, u.last_used_at from account_tokens t
         left join account_token_uses u on u.token_hash = t.token_hash where t.user = ?1"),
    ("sign_in_links", "select provider, subject, created_at from sign_in_links where user = ?1"),
    // Whether two-factor is on, not its secret: a download should not be a way to copy it.
    ("two_factor", "select state, updated_at from two_factor where user = ?1"),
    ("accepted_terms", "select version, accepted_at from accepted_terms where user = ?1 order by version"),
    ("username_changes", "select changed_at from username_changes where user = ?1"),
    ("visibility", "select public, old_default from visibility where user = ?1"),
    ("reviews", "select id, cid, last_ivl, ivl, time_ms, kind, ease from reviews where user = ?1 order by id"),
    ("undone_reviews", "select id from review_undos where user = ?1 order by id"),
    ("review_offsets", "select id, offset_west_min from review_offsets where user = ?1 order by id"),
    ("anki_day", "select offset_west_min, rollover_hour from clocks where user = ?1"),
    ("anki_day_history", "select effective_from_ms, offset_west_min, rollover_hour
         from clock_history where user = ?1 order by effective_from_ms"),
    ("syncs", "select received_at from review_syncs where user = ?1"),
    ("donation_collections", "select id, disclosure, server, campaign from donation_collections
         where user = ?1 order by id"),
    ("donations", "select device as id, reviews, disclosure, bytes, received_at from donations
         where user = ?1 order by received_at, device"),
    ("observed_cards", "select cid, reps, type, interval, last_review_time_secs, read_at_ms
         from observed_cards where user = ?1 order by cid"),
    ("observed_answers", "select cid, at, kind, last_ivl, ivl, timing
         from observed_answers where user = ?1 order by at, cid"),
    ("observed_days", "select day, cards, read_at_ms from observed_days where user = ?1 order by day"),
    ("language", "select language from languages where user = ?1"),
    ("companion", "select companion from companion_preferences where user = ?1"),
    ("companion_unlocks", "select unlock, unlocked_at from companion_unlocks where user = ?1 order by unlock"),
    ("synced_settings", "select key, value, updated_at from synced_settings where user = ?1 order by key"),
    ("reminders", "select settings from reminder_settings where user = ?1"),
    ("rest_days", "select weekday from rest_days where user = ?1 order by weekday"),
    ("streak_freeze_opt_out", "select at from freeze_opt_outs where user = ?1"),
    ("legacy_freeze_player", "select 1 as legacy from freeze_legacy_players where user = ?1"),
    ("streak_minimum", "select minutes from player_streak_minutes where user = ?1"),
    ("reminder_baselines", "select kind, since from reminder_baselines where user = ?1"),
    ("seen", "select key from seen where user = ?1 order by key"),
    ("encouragement", "select * from player_settings where user = ?1"),
    ("deck_alerts", "select enabled from incoming_settings where user = ?1"),
    ("muted_deck_senders", "select sender from incoming_muted_senders where recipient = ?1"),
    ("muted_nudge_senders", "select sender from friend_nudge_muted_senders where recipient = ?1"),
    ("muted_people", "select sender, created_at from muted_people where recipient = ?1"),
    ("blocked_people", "select blocked, created_at from blocked_people where blocker = ?1"),
    ("global_board_hides", "select target, created_at from global_board_hides where viewer = ?1"),
    ("unsubscribed_senders", "select sender from sender_unsubscriptions where recipient = ?1"),
    ("unsubscribed_decks", "select sender, deck_id from unsubscribed_decks where recipient = ?1"),
    ("subscription_baselines", "select sender, deck_id, day from subscription_baselines where recipient = ?1"),
    ("decks", "select id, name, enabled from decks where owner = ?1"),
    ("deck_recipients", "select deck_id, recipient from deck_recipients where owner = ?1"),
    ("deck_completions", "select deck_id, day from deck_completions where owner = ?1 order by day"),
    ("notifications_received", "select * from notifications where recipient = ?1 order by id"),
    // What the sender wrote, without delivery state, which would show who muted them.
    ("messages_sent", "select id, recipient, kind, title, body, day, created_at, read_at, replied,
         reply_to_title, reply_to_body, note, challenge_id, group_id, win_id
         from notifications where sender = ?1 order by id"),
    ("deck_copies_sent", "select o.id, o.deck, o.created_at, length(o.package) as bytes, group_concat(r.recipient) as recipients
         from deck_copy_offers o left join deck_copy_recipients r on r.offer = o.id where o.sender = ?1 group by o.id"),
    ("deck_copies_received", "select o.id, o.sender, o.deck, o.created_at from deck_copy_offers o
         join deck_copy_recipients r on r.offer = o.id where r.recipient = ?1"),
    ("challenges_created", "select * from community_challenges where creator = ?1"),
    ("challenge_memberships", "select * from community_members where user = ?1"),
    ("challenge_requests", "select request_id, challenge, payload from community_requests where creator = ?1"),
    ("weekly_suggestions", "select * from community_weekly_suggestions where owner = ?1 or friend = ?1"),
    ("groups", "select g.id, g.name, m.owner, m.joined_at from group_members m join groups g on g.id = m.group_id where m.user = ?1"),
    // Only the invitee sees whether they declined, as the app shows the owner no difference.
    ("group_invitations", "select group_id, user, invited_by, created_at,
         case when user = ?1 then state end as state from group_invitations
         where user = ?1 or invited_by = ?1 order by created_at"),
    ("friendships", "select case when a = ?1 then b else a end as friend, requested_by, accepted, created_at
         from friendships where a = ?1 or b = ?1"),
    ("avatar", "select revision, image from avatars where user = ?1"),
    // Without the pictures, which the player uploaded and still has.
    ("companion_packs", "select sha256, id, name, version, licence, credit, notice, size, uploaded_at
         from player_packs where user = ?1 order by name"),
    ("shown_pack", "select sha256 from shown_packs where user = ?1"),
    ("pack_reports", "select sha256, reason, created_at from pack_reports where reporter = ?1"),
    ("wins", "select id, kind, key, day, created_at, title, body, stats, art, shared_friends, link_token from wins where user = ?1 order by id"),
    ("conquest_labels", "select at, label from conquest_labels where user = ?1 order by at"),
    ("conquest_tells", "select at, told_at from conquest_tells where user = ?1 order by at"),
    ("conquest_tell_rows", "select at, notification from conquest_tell_rows where user = ?1 order by at"),
    ("server_log", "select at, level, message from server_log where user = ?1 order by at"),
    ("announcements_sent", "select id, title, body, groups, recipients, created_at from announcements where sender = ?1 order by id"),
    ("pending_removal", "select requested_at from account_removals where user = ?1"),
    ("wins", "select id, kind, key, day, created_at, title, body, stats, art, shared_friends, link_token
         from wins where user = ?1 order by id"),
    ("win_receipts", "select r.win, r.until, r.created_at from win_receipts r
         join wins w on w.id = r.win where w.user = ?1 order by r.win, r.until"),
    ("wins_delivered", "select d.win, d.recipient, d.day, d.automatic, d.send_until from win_deliveries d
         join wins w on w.id = d.win where w.user = ?1 order by d.win"),
    ("daily_goal", "select mode, value, reached_day from goals where user = ?1"),
    ("sharing", "select policies, daily_cap from sharing_settings where user = ?1"),
    ("reactions", "select reactor, notification, sender, created_at from reactions
         where reactor = ?1 or sender = ?1 order by created_at"),
];

/// Owned tables left out of the download, with why.
#[cfg(test)]
const NOT_EXPORTED: &[(&str, &str)] = &[
    (
        "abuse_reports",
        "only the reporter's unexpired receipts, exported separately",
    ),
    ("report_limits", "a one-day submission counter"),
    ("win_auto_queue", "a queue the server empties within a tick"),
    (
        "pack_uploads",
        "upload times kept for a day, for the upload limit",
    ),
    (
        "two_factor_recovery",
        "hashes of single-use recovery codes, which cannot be read back",
    ),
    (
        "sync_signatures",
        "file times and sizes of the sync server's copy, to skip unchanged imports",
    ),
];

/// Rows that belong to the player alone: (table, condition on ?1).
const OWNED: &[(&str, &str)] = &[
    (
        "account_token_uses",
        "token_hash in (select token_hash from account_tokens where user = ?1)",
    ),
    ("account_tokens", "user = ?1"),
    ("visibility", "user = ?1"),
    ("reviews", "user = ?1"),
    // The rows go here; the files next to the database are removed with them.
    ("donation_collections", "user = ?1"),
    ("donations", "user = ?1"),
    ("clocks", "user = ?1"),
    ("clock_history", "user = ?1"),
    ("review_undos", "user = ?1"),
    ("review_offsets", "user = ?1"),
    ("review_syncs", "user = ?1"),
    ("observed_cards", "user = ?1"),
    ("observed_answers", "user = ?1"),
    ("observed_days", "user = ?1"),
    ("sync_signatures", "user = ?1"),
    (
        "seen",
        "user = ?1 or key glob 'friend-nudge:*:' || ?1 or key glob 'conquest:' || ?1 || ':*'",
    ),
    ("languages", "user = ?1"),
    ("companion_preferences", "user = ?1"),
    ("companion_unlocks", "user = ?1"),
    ("synced_settings", "user = ?1"),
    ("reminder_settings", "user = ?1"),
    ("reminder_baselines", "user = ?1"),
    ("freeze_opt_outs", "user = ?1"),
    ("rest_days", "user = ?1"),
    ("freeze_legacy_players", "user = ?1"),
    ("player_streak_minutes", "user = ?1"),
    ("player_settings", "user = ?1"),
    ("incoming_settings", "user = ?1"),
    ("incoming_muted_senders", "recipient = ?1 or sender = ?1"),
    (
        "friend_nudge_muted_senders",
        "recipient = ?1 or sender = ?1",
    ),
    ("muted_people", "recipient = ?1 or sender = ?1"),
    ("blocked_people", "blocker = ?1 or blocked = ?1"),
    ("global_board_hides", "viewer = ?1 or target = ?1"),
    ("sender_unsubscriptions", "recipient = ?1 or sender = ?1"),
    ("unsubscribed_decks", "recipient = ?1 or sender = ?1"),
    ("subscription_baselines", "recipient = ?1 or sender = ?1"),
    ("decks", "owner = ?1"),
    ("deck_recipients", "owner = ?1 or recipient = ?1"),
    ("deck_completions", "owner = ?1"),
    (
        "deck_copy_recipients",
        "recipient = ?1 or offer in (select id from deck_copy_offers where sender = ?1)",
    ),
    ("deck_copy_offers", "sender = ?1"),
    ("notifications", "recipient = ?1 or sender = ?1"),
    ("abuse_reports", "reporter = ?1 or target = ?1"),
    ("report_limits", "user = ?1"),
    ("community_members", "user = ?1"),
    ("community_requests", "creator = ?1"),
    ("community_weekly_suggestions", "owner = ?1 or friend = ?1"),
    ("friendships", "a = ?1 or b = ?1 or requested_by = ?1"),
    ("group_invitations", "user = ?1 or invited_by = ?1"),
    ("avatars", "user = ?1"),
    ("player_packs", "user = ?1"),
    ("shown_packs", "user = ?1"),
    ("pack_reports", "reporter = ?1"),
    ("pack_uploads", "user = ?1"),
    (
        "win_receipts",
        "win in (select id from wins where user = ?1)",
    ),
    ("wins", "user = ?1"),
    ("conquest_labels", "user = ?1"),
    ("conquest_tells", "user = ?1"),
    ("conquest_tell_rows", "user = ?1"),
    ("server_log", "user = ?1"),
    ("announcements", "sender = ?1"),
    ("account_removals", "user = ?1"),
    ("username_changes", "user = ?1"),
    ("accepted_terms", "user = ?1"),
    ("sign_in_links", "user = ?1"),
    ("two_factor", "user = ?1"),
    ("two_factor_recovery", "user = ?1"),
    (
        "win_auto_queue",
        "win in (select id from wins where user = ?1)",
    ),
    (
        "win_deliveries",
        "recipient = ?1 or win in (select id from wins where user = ?1)",
    ),
    ("reactions", "reactor = ?1 or sender = ?1"),
    ("wins", "user = ?1"),
    ("goals", "user = ?1"),
    ("sharing_settings", "user = ?1"),
    ("accounts", "user = ?1"),
];

/// Every column that holds a player's name. `forget` clears them all, and the startup check
/// looks through them for players the server no longer knows.
pub(crate) const NAMED: &[(&str, &str)] = &[
    ("abuse_reports", "reporter"),
    ("abuse_reports", "target"),
    ("report_limits", "user"),
    ("accepted_terms", "user"),
    ("account_removals", "user"),
    ("username_changes", "user"),
    ("account_tokens", "user"),
    ("accounts", "user"),
    ("announcements", "sender"),
    ("avatars", "user"),
    ("blocked_people", "blocked"),
    ("blocked_people", "blocker"),
    ("clock_history", "user"),
    ("review_undos", "user"),
    ("review_offsets", "user"),
    ("clocks", "user"),
    ("community_challenges", "creator"),
    ("community_members", "user"),
    ("community_requests", "creator"),
    ("community_weekly_suggestions", "friend"),
    ("community_weekly_suggestions", "owner"),
    ("companion_preferences", "user"),
    ("companion_unlocks", "user"),
    ("conquest_labels", "user"),
    ("conquest_tell_rows", "user"),
    ("conquest_tells", "user"),
    ("deck_completions", "owner"),
    ("deck_copy_offers", "sender"),
    ("deck_copy_recipients", "recipient"),
    ("deck_recipients", "owner"),
    ("deck_recipients", "recipient"),
    ("decks", "owner"),
    ("donation_collections", "user"),
    ("donations", "user"),
    ("freeze_legacy_players", "user"),
    ("freeze_opt_outs", "user"),
    ("rest_days", "user"),
    ("friend_nudge_muted_senders", "recipient"),
    ("friend_nudge_muted_senders", "sender"),
    ("friendships", "a"),
    ("friendships", "b"),
    ("friendships", "requested_by"),
    ("global_board_hides", "viewer"),
    ("global_board_hides", "target"),
    ("goals", "user"),
    ("group_invitations", "invited_by"),
    ("group_invitations", "user"),
    ("group_members", "user"),
    ("groups", "created_by"),
    ("incoming_muted_senders", "recipient"),
    ("incoming_muted_senders", "sender"),
    ("incoming_settings", "user"),
    ("languages", "user"),
    ("muted_people", "recipient"),
    ("muted_people", "sender"),
    ("notifications", "recipient"),
    ("notifications", "sender"),
    ("observed_answers", "user"),
    ("observed_cards", "user"),
    ("observed_days", "user"),
    ("pack_reports", "reporter"),
    ("pack_uploads", "user"),
    ("player_packs", "user"),
    ("player_settings", "user"),
    ("player_streak_minutes", "user"),
    ("reactions", "reactor"),
    ("reactions", "sender"),
    ("reminder_baselines", "user"),
    ("reminder_settings", "user"),
    ("review_syncs", "user"),
    ("reviews", "user"),
    ("seen", "user"),
    ("sender_unsubscriptions", "recipient"),
    ("sender_unsubscriptions", "sender"),
    ("server_log", "user"),
    ("sharing_settings", "user"),
    ("shown_packs", "user"),
    ("sign_in_links", "user"),
    ("subscription_baselines", "recipient"),
    ("subscription_baselines", "sender"),
    ("sync_signatures", "user"),
    ("synced_settings", "user"),
    ("two_factor", "user"),
    ("two_factor_recovery", "user"),
    ("unsubscribed_decks", "recipient"),
    ("unsubscribed_decks", "sender"),
    ("visibility", "user"),
    ("win_deliveries", "recipient"),
    ("wins", "user"),
];

/// Text columns that hold something other than a player's name.
#[cfg(test)]
const NOT_NAMES: &[&str] = &[
    "abuse_reports.evidence",
    "abuse_reports.kind",
    "abuse_reports.reason",
    "abuse_reports.receipt",
    "account_token_uses.token_hash",
    "account_tokens.device",
    "account_tokens.token_hash",
    "accounts.display",
    "accounts.password_hash",
    "announcements.body",
    "announcements.groups",
    "announcements.title",
    "community_challenges.kind",
    "community_challenges.title",
    "community_members.status",
    "community_requests.payload",
    "community_requests.request_id",
    "companion_preferences.companion",
    "companion_unlocks.unlock",
    // Past winners stay in the community's history.
    "competition_meta.payload",
    "competition_periods.key",
    "competition_periods.kind",
    "competition_periods.payload",
    "conquest_labels.label",
    // Crash reports are stripped of account and device identifiers before they are stored.
    "crash_reports.android_version",
    "crash_reports.report",
    "crash_reports.signature",
    "crash_signatures.app_versions",
    "crash_signatures.exception",
    "crash_signatures.signature",
    "deck_completions.deck_id",
    "deck_copy_offers.deck",
    "deck_recipients.deck_id",
    "decks.id",
    "decks.name",
    // The campaign's donor id, kept after the account is gone so its feed stays complete.
    "donation_withdrawals.campaign_id",
    "donation_collections.id",
    "donation_store_deletions.id",
    "donation_collections.server",
    "donation_collections.campaign",
    "donations.device",
    "goals.mode",
    "group_invitations.state",
    "groups.invite",
    "groups.name",
    "languages.language",
    "notifications.body",
    "notifications.kind",
    "notifications.note",
    "notifications.reply_to_body",
    "notifications.reply_to_title",
    "notifications.title",
    "notifications.topic",
    "observed_answers.timing",
    "pack_removals.sha256",
    "pack_reports.reason",
    "pack_reports.sha256",
    "player_packs.credit",
    "player_packs.id",
    "player_packs.licence",
    "player_packs.name",
    "player_packs.notice",
    "player_packs.sha256",
    "reminder_baselines.kind",
    "reminder_settings.settings",
    // Keys can name another player; `forget` matches those patterns.
    "seen.key",
    "server_log.level",
    "server_log.message",
    "server_settings.key",
    "server_settings.value",
    "sharing_settings.policies",
    "shown_packs.sha256",
    "sign_in_links.provider",
    "sign_in_links.subject",
    "subscription_baselines.deck_id",
    "sync_signatures.files",
    "synced_settings.key",
    "synced_settings.value",
    "two_factor.secret",
    "two_factor.state",
    "two_factor_recovery.code_hash",
    "unsubscribed_decks.deck_id",
    "wins.art",
    "wins.body",
    "wins.key",
    "wins.kind",
    "wins.link_token",
    "wins.stats",
    "wins.title",
];

/// Name columns that `forget` clears outside `OWNED`.
#[cfg(test)]
const FORGOTTEN_SEPARATELY: &[(&str, &str)] = &[
    ("group_members", "user"),
    ("groups", "created_by"),
    ("community_challenges", "creator"),
];

/// Tables without per-player rows, or handled separately in `forget`.
#[cfg(test)]
const SHARED: &[&str] = &[
    "retired_usernames",
    "server_settings",
    // The deadline up to which Undo receipts were deleted; one row, about no player.
    "win_receipt_floor",
    "competition_meta",
    "competition_periods",
    "community_refresh",
    "freeze_policy",
    "community_challenges",
    "community_deferred_goals",
    "community_weekly_goals",
    "groups",
    "group_members",
    // Not linked to any account; deleted after 30 days.
    "crash_reports",
    "crash_signatures",
    // Hashes of companion packs administrators removed; about no player.
    "pack_removals",
    // Withdrawn campaign donor ids, listed for the campaign's feed for good.
    "donation_withdrawals",
    // Collection IDs a donation store still has to delete; kept past the account until
    // the store confirms.
    "donation_store_deletions",
    // The last report id the operators were emailed about; one row, about no player.
    "report_email",
];

fn value(value: ValueRef) -> serde_json::Value {
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(n) => n.into(),
        ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
        ValueRef::Blob(bytes) => base64(bytes).into(),
    }
}

/// Everything stored about `user`, as one JSON document.
pub fn export(conn: &Connection, user: &str) -> rusqlite::Result<serde_json::Value> {
    let mut document = serde_json::Map::new();
    document.insert("user".into(), user.into());
    let now = now_ms();
    document.insert("exported_at".into(), now.into());
    let receipts = crate::reports::receipts(conn, user, now)?;
    if !receipts.is_empty() {
        document.insert("report_receipts".into(), receipts.into());
    }
    for (section, query) in EXPORT {
        let mut statement = conn.prepare(query)?;
        let names: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(String::from)
            .collect();
        let rows = statement
            .query_map([user], |row| {
                let mut object = serde_json::Map::new();
                for (index, name) in names.iter().enumerate() {
                    object.insert(name.clone(), value(row.get_ref(index)?));
                }
                Ok(serde_json::Value::Object(object))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        document.insert((*section).into(), rows.into());
    }
    Ok(document.into())
}

/// Deletes the player's rows everywhere, and returns how many rows went from each table.
/// Groups pass to their next member, and goals the player created end for everyone.
pub fn forget(conn: &Connection, user: &str) -> rusqlite::Result<Vec<(String, usize)>> {
    let transaction = conn.unchecked_transaction()?;
    let removed = forget_rows(&transaction, user)?;
    transaction.commit()?;
    Ok(removed)
}

/// The admin command already holds a write transaction while removing the files.
pub(crate) fn forget_rows(
    transaction: &Connection,
    user: &str,
) -> rusqlite::Result<Vec<(String, usize)>> {
    // Keep only the public IDs. Never let a later account register a retired ID.
    transaction.execute(
        "insert or ignore into donation_withdrawals (campaign_id, withdrawn_at)
         select id, ?2 from donation_collections where user = ?1",
        rusqlite::params![user, now_ms()],
    )?;
    let mut removed = BTreeMap::<String, usize>::new();
    let groups: Vec<i64> = transaction
        .prepare("select group_id from group_members where user = ?1")?
        .query_map([user], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if !groups.is_empty() {
        removed.insert("group_members".into(), groups.len());
    }
    for group in groups {
        crate::social::leave(transaction, group, user)?;
    }
    // Who created a group is not shown anywhere, and the group lives on with its members.
    transaction.execute(
        "update groups set created_by = '' where created_by = ?1",
        [user],
    )?;
    // The statements are written out, not built from a table name, so no future
    // caller can hand the query a name it does not name itself.
    for sql in [
        "delete from community_members where challenge in
         (select id from community_challenges where creator = ?1)",
        "delete from community_deferred_goals where challenge in
         (select id from community_challenges where creator = ?1)",
        "delete from community_weekly_goals where challenge in
         (select id from community_challenges where creator = ?1)",
        "delete from notifications where challenge_id in
         (select id from community_challenges where creator = ?1)",
        "update community_weekly_suggestions set challenge = null where challenge in
         (select id from community_challenges where creator = ?1)",
    ] {
        transaction.execute(sql, [user])?;
    }
    let challenges = transaction.execute(
        "delete from community_challenges where creator = ?1",
        [user],
    )?;
    if challenges > 0 {
        removed.insert("community_challenges".into(), challenges);
    }
    for (table, condition) in OWNED {
        let count =
            transaction.execute(&format!("delete from {table} where {condition}"), [user])?;
        if count > 0 {
            *removed.entry((*table).to_string()).or_default() += count;
        }
    }
    Ok(removed.into_iter().collect())
}

/// Whether any row names `user`.
pub fn mentioned(conn: &Connection, user: &str) -> rusqlite::Result<bool> {
    for (table, column) in NAMED {
        if conn
            .prepare(&format!(
                "select 1 from {table} where {column} = ?1 limit 1"
            ))?
            .exists([user])?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Rows per table, for each player named somewhere.
pub type Footprints = BTreeMap<String, BTreeMap<String, i64>>;

/// Players named in some row but not in `known`, with how many rows name them in each table.
pub fn unknown_players(
    conn: &Connection,
    known: &BTreeSet<String>,
) -> rusqlite::Result<Footprints> {
    let mut unknown = Footprints::new();
    for (table, column) in NAMED {
        let rows: Vec<(String, i64)> = conn
            .prepare(&format!(
                "select {column}, count(*) from {table} where {column} != '' group by {column}"
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (user, count) in rows {
            // The owner of a donation made without an account is not a player.
            if !known.contains(&user) && !crate::donations::is_code(&user) {
                *unknown
                    .entry(user)
                    .or_default()
                    .entry((*table).to_string())
                    .or_default() += count;
            }
        }
    }
    Ok(unknown)
}

/// Warns in the server log about rows of players who are neither configured, nor an account,
/// nor in the sync folder, for example after a player was taken out of the configuration.
/// Nothing is deleted: `admin remove-player` does that once someone has looked.
pub fn warn_about_unknown_players(app: &App) {
    let mut known: BTreeSet<String> = app.config.users.keys().cloned().collect();
    known.extend(app.accounts.users());
    if let Some(base) = &app.config.sync_base {
        match crate::worker::sync_users(base) {
            Ok(users) => known.extend(users),
            Err(error) => {
                log_error!(
                    "skipped the check for unknown players: the sync folder could not be read: {error}"
                );
                return;
            }
        }
    }
    let found = unknown_players(&app.store.lock().unwrap().conn, &known);
    match found {
        Ok(found) => {
            for (user, tables) in found {
                let rows: Vec<String> = tables
                    .iter()
                    .filter(|(table, _)| {
                        !matches!(table.as_str(), "abuse_reports" | "report_limits")
                    })
                    .map(|(table, count)| format!("{table} {count}"))
                    .collect();
                if rows.is_empty() {
                    continue;
                }
                log_warning!(
                    user: user,
                    "rows of {user}, who is not configured, an account or in the sync folder: {}. admin remove-player {user} deletes them",
                    rows.join(", ")
                );
            }
        }
        Err(error) => log_error!("the check for unknown players failed: {error}"),
    }
}

/// Drops a forgotten account from memory and signs it out everywhere.
fn unload(app: &App, user: &str) {
    app.accounts.remove(user);
    app.players.write().unwrap().remove(user);
    app.forget_standing(user);
    app.access.revoke_member(user);
}

/// Removes the accounts an admin asked to remove with `admin remove-player`.
pub fn carry_out_removals(app: &App, conn: &Connection) -> rusqlite::Result<()> {
    let users: Vec<String> = conn
        .prepare("select user from account_removals")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for user in users {
        // Keep the removal queued if deleting a file fails, so a retry still has the row IDs.
        if let Err(error) = crate::donations::forget_files(conn, &app.config.state_dir, &user) {
            log_error!(user: user, "deleting {user}'s donation files failed: {error}");
            unload(app, &user);
            continue;
        }
        forget(conn, &user)?;
        unload(app, &user);
        log_info!("an account was removed, as an admin asked");
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deletion {
    #[serde(default)]
    password: Option<String>,
    /// The username older pages sent for accounts without a password. It proves nothing,
    /// so it is accepted and ignored.
    #[serde(default, rename = "confirm")]
    _confirm: Option<serde::de::IgnoredAny>,
}

async fn download(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    let document = export(&app.store.lock().unwrap().conn, &user);
    match document {
        Ok(document) => (
            [
                (header::CACHE_CONTROL, "no-store".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"ankiquest-{user}.json\""),
                ),
            ],
            Json(document),
        )
            .into_response(),
        Err(error) => {
            log_error!("data export failed: {error}");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The download could not be prepared. Please try again.",
            )
        }
    }
}

async fn account(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    let created: rusqlite::Result<(i64, bool)> = app.store.lock().unwrap().conn.query_row(
        "select created_at, password_hash != '' from accounts where user = ?1",
        [&user],
        |r| Ok((r.get(0)?, r.get(1)?)),
    );
    let confirmed_until = app.access.reauthenticated_until(&headers, &user, now_ms());
    match created {
        Ok((created_at, password)) => reply(
            StatusCode::OK,
            serde_json::json!({"user": user, "display": app.display(&user), "created_at": created_at, "password": password, "confirmed_until": confirmed_until}),
        ),
        Err(_) => refuse(
            StatusCode::NOT_FOUND,
            "This player is not a self-service account.",
        ),
    }
}

/// Deletes the account. The password is asked for again, or an account without one must
/// have signed in with its provider again from this browser in the last few minutes, so
/// someone who only holds a signed-in device cannot do it.
async fn delete(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(user): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    if !app.accounts.contains(&user) {
        return refuse(
            StatusCode::CONFLICT,
            "This player comes from the server configuration. Ask whoever runs the server to remove it.",
        );
    }
    let parsed = if body.iter().all(u8::is_ascii_whitespace) {
        Ok(Deletion::default())
    } else {
        serde_json::from_slice::<Deletion>(&body)
    };
    let Ok(request) = parsed else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Enter your password to delete your account.",
        );
    };
    let now = now_ms();
    let client = access::client_ip(&app.config, &headers, peer);
    if app.access.throttled(client, now) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in one minute.",
        );
    }
    let has_password = has_password(&app.store.lock().unwrap().conn, &user).unwrap_or(true);
    if !has_password {
        if app
            .access
            .reauthenticated_until(&headers, &user, now)
            .is_none()
        {
            return access::reauth_first();
        }
    } else if let Some(password) = &request.password {
        if !password_matches(&app, &user, password).await {
            app.access.failure(client, now);
            return refuse(StatusCode::FORBIDDEN, "That password is not right.");
        }
    } else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Enter your password to delete your account.",
        );
    }
    let store = app.store.lock().unwrap();
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    if let Err(error) = crate::donations::forget_files(&store.conn, &app.config.state_dir, &user) {
        log_error!(user: user, "deleting {user}'s donation files failed: {error}");
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Your account could not be deleted. Please try again.",
        );
    }
    if let Err(error) = forget(&store.conn, &user) {
        log_error!("account deletion failed: {error}");
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Your account could not be deleted. Please try again.",
        );
    }
    unload(&app, &user);
    drop(store);
    log_info!("an account was deleted");
    StatusCode::NO_CONTENT.into_response()
}

/// The privacy notice, filled in with who runs this server. `donations` is the review
/// data donation item, built by [`crate::donations::privacy_section`], or empty while
/// the server has donations switched off.
pub fn notice_page(
    notice: &Notice,
    push: bool,
    log_days: u32,
    sign_in: &[crate::oauth::Provider],
    donations: &str,
) -> String {
    let hosting = notice.hosting.as_deref().map_or_else(
        || "The server is run by the operator above.".to_string(),
        |hosting| format!("The server runs at {}, which processes the data only on the operator's behalf (Art. 28 GDPR).", escape(hosting)),
    );
    let proxy = notice.proxy.as_deref().map_or_else(String::new, |proxy| {
        format!(" All traffic between you and the server passes through {}, which processes the data only on the operator's behalf (Art. 28 GDPR).", escape(proxy))
    });
    let storage = match notice.donation_storage.as_deref() {
        Some(place) if !donations.is_empty() => {
            format!(" Donated review data is stored {}.", escape(place))
        }
        _ => String::new(),
    };
    let push = if push {
        "If the operator has set up phone push for you, the title and text of each notification pass through the ntfy push service on their way to your phone."
    } else {
        "The add-on and the app fetch notifications from this server; no push service is involved."
    };
    let logs = if log_days == 0 {
        "until the operator deletes them".to_string()
    } else {
        format!("for {log_days} days")
    };
    let sign_in = match sign_in {
        [] => String::new(),
        providers => {
            let names: Vec<&str> = providers.iter().map(|p| p.name()).collect();
            let names = match names.as_slice() {
                [one] => (*one).to_string(),
                [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
                [] => unreachable!(),
            };
            format!(
                "<li><strong>Signing in with {names}</strong>: if you use it, we receive your account ID there, your name, and for GitHub and GitLab your username. They only prefill the username and display name you choose when you sign up. We store the account ID and when you linked it, nothing else from the provider. The provider learns that you signed in to AnkiQuest. You can unlink it in Settings.</li>"
            )
        }
    };
    // The campaign gets donations straight from the player's device.
    let recipients = if donations.is_empty() {
        ""
    } else {
        ", except the RWKV campaign if you donate to it"
    };
    // Donations rest on consent, everything else on the service the player signed up for.
    let consented = if donations.is_empty() {
        ""
    } else {
        ", except donated review data,"
    };
    web!("privacy.html")
        .replace("{{recipients}}", recipients)
        .replace("{{consented}}", consented)
        .replace("{{proxy}}", &proxy)
        .replace("{{storage}}", &storage)
        .replace("{{sign_in}}", &sign_in)
        .replace("{{operator}}", &notice.operator())
        .replace("{{contact}}", &notice.contact())
        .replace("{{imprint}}", &notice.imprint())
        .replace("{{hosting}}", &hosting)
        .replace("{{push}}", push)
        .replace("{{logs}}", &logs)
        .replace("{{donations}}", donations)
}

async fn privacy_page(State(app): State<Arc<App>>, headers: HeaderMap) -> Html<String> {
    // The donation item is translated for the browser's language: the page is public,
    // so no account's chosen language is known.
    let donations = if app.config.donations {
        i18n::selected(&headers, &app.store.lock().unwrap(), "")
            .map(|language| crate::donations::privacy_section(&app.config, &language))
            .unwrap_or_default()
    } else {
        String::new()
    };
    Html(notice_page(
        &app.config.privacy,
        app.config
            .ntfy
            .as_deref()
            .is_some_and(|ntfy| !ntfy.trim().is_empty()),
        app.config.log_retention_days,
        &app.config.oauth.providers(),
        &donations,
    ))
}

/// The legal notice from the operator settings; 404 without an address.
async fn legal_notice(State(app): State<Arc<App>>) -> Response {
    let notice = &app.config.privacy;
    let Some(address) = notice.address() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let page = web!("legal-notice.html")
        .replace("{{operator}}", &notice.operator())
        .replace("{{address}}", &address)
        .replace("{{contact}}", &notice.contact());
    Html(page).into_response()
}

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/privacy", get(privacy_page))
        .route(LEGAL_NOTICE, get(legal_notice))
        .route("/api/export/{user}", get(download))
        .route(
            "/api/accounts/{user}",
            get(account)
                .delete(delete)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cleanup, route_from};
    use axum::body::{Body, to_bytes};

    use axum::http::Request;
    use std::path::PathBuf;

    fn fixture() -> (Arc<App>, PathBuf) {
        crate::test_support::app_with(serde_json::json!({
            "registration": true,
            "configured_tokens": "enabled",
            "users": {"alice": {"token": "alice-token"}},
            "privacy": {"operator": "Ada <Operator>", "contact": "privacy@example.org"}
        }))
    }

    async fn call(
        app: &Arc<App>,
        method: &str,
        path: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(if body.is_null() {
                String::new()
            } else {
                body.to_string()
            }))
            .unwrap();
        let response = route_from(app, request, "192.0.2.9:40000").await;
        let status = response.status();
        (
            status,
            to_bytes(response.into_body(), 1 << 22)
                .await
                .unwrap()
                .to_vec(),
        )
    }

    async fn sign_up(app: &Arc<App>, user: &str) -> String {
        let (_, body) = call(
            app,
            "POST",
            "/api/accounts",
            "",
            serde_json::json!({"user": user, "password": "long enough pw"}),
        )
        .await;
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn count(app: &App, sql: &str) -> i64 {
        app.store
            .lock()
            .unwrap()
            .conn
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn seed(app: &App, user: &str, other: &str) {
        let conn = &app.store.lock().unwrap().conn;
        conn.execute_batch(&format!(
            "insert into reviews (user, id, cid, last_ivl, time_ms, kind) values ('{user}', 1, 10, 1, 5000, 1), ('{other}', 2, 20, 1, 5000, 1);
             insert into clocks (user, offset_west_min, rollover_hour) values ('{user}', 0, 4);
             insert into languages (user, language) values ('{user}', 'es');
             insert into decks (owner, id, name, enabled) values ('{user}', 'd1', 'Spanish', 1), ('{other}', 'd2', 'French', 1);
             insert into deck_recipients (owner, deck_id, recipient) values ('{user}', 'd1', '{other}'), ('{other}', 'd2', '{user}');
             insert into notifications (recipient, sender, title, body, day, created_at, kind) values ('{other}', '{user}', 'hi', 'from {user}', 1, 1, 'reply'), ('{user}', '{other}', 'hey', 'to {user}', 1, 1, 'reply'), ('{other}', '', 'kept', 'kept', 1, 1, 'nudge');
             insert into avatars (user, revision, image) values ('{user}', 1, x'89504e47');
             insert into community_challenges (id, creator, title, kind, cooperative, target, start_at, end_at) values (5, '{user}', 'Mine', 'reviews', 1, 10, 0, 1), (6, '{other}', 'Theirs', 'reviews', 1, 10, 0, 1);
             insert into community_members (challenge, user, status) values (5, '{other}', 'active'), (6, '{user}', 'active'), (6, '{other}', 'active');"
        ))
        .unwrap();
    }

    #[test]
    fn every_table_is_either_owned_or_shared() {
        let (app, path) = fixture();
        let tables: BTreeSet<String> = app
            .store
            .lock()
            .unwrap()
            .conn
            .prepare(
                "select name from sqlite_master where type = 'table' and name not like 'sqlite_%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let known: BTreeSet<String> = OWNED
            .iter()
            .map(|(table, _)| table.to_string())
            .chain(SHARED.iter().map(|t| t.to_string()))
            .collect();
        assert_eq!(
            tables, known,
            "decide how deletion and export treat every new table"
        );
        cleanup(app, path);
    }

    #[test]
    fn every_text_column_is_known_to_hold_a_name_or_not() {
        let (app, path) = fixture();
        let columns: BTreeSet<String> = app
            .store
            .lock()
            .unwrap()
            .conn
            .prepare(
                "select m.name || '.' || c.name from sqlite_master m join pragma_table_info(m.name) c
                 where m.type = 'table' and m.name not like 'sqlite_%'
                   and (upper(c.type) like '%TEXT%' or c.type = '')",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let named: BTreeSet<String> = NAMED
            .iter()
            .map(|(table, column)| format!("{table}.{column}"))
            .collect();
        let classified: BTreeSet<String> = named
            .iter()
            .cloned()
            .chain(NOT_NAMES.iter().map(|c| c.to_string()))
            .collect();
        assert_eq!(
            classified.len(),
            NAMED.len() + NOT_NAMES.len(),
            "a column is listed twice"
        );
        assert_eq!(
            columns, classified,
            "add a new text column to NAMED if it holds a player's name, otherwise to NOT_NAMES"
        );
        cleanup(app, path);
    }

    #[test]
    fn forgetting_clears_every_column_that_names_a_player() {
        let missing: Vec<String> = NAMED
            .iter()
            .filter(|named| !FORGOTTEN_SEPARATELY.contains(named))
            .filter(|(table, column)| {
                !OWNED.iter().any(|(owned, condition)| {
                    owned == table
                        && condition
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .any(|word| word == *column)
                })
            })
            .map(|(table, column)| format!("{table}.{column}"))
            .collect();
        assert!(missing.is_empty(), "OWNED does not clear {missing:?}");
    }

    #[test]
    fn rows_of_players_the_server_does_not_know_are_found_and_kept() {
        let (app, path) = fixture();
        seed(&app, "gone", "alice");
        {
            let conn = &app.store.lock().unwrap().conn;
            let known: BTreeSet<String> = ["alice".to_string()].into();
            let unknown = unknown_players(conn, &known).unwrap();
            assert_eq!(unknown.keys().collect::<Vec<_>>(), ["gone"]);
            let tables = &unknown["gone"];
            assert_eq!(tables["reviews"], 1);
            assert_eq!(tables["deck_recipients"], 2, "as owner and as recipient");
            assert_eq!(tables["notifications"], 2, "as sender and as recipient");
            assert!(mentioned(conn, "gone").unwrap());
            let removed = forget(conn, "gone").unwrap();
            assert!(removed.contains(&("reviews".to_string(), 1)), "{removed:?}");
            assert!(unknown_players(conn, &known).unwrap().is_empty());
            assert!(!mentioned(conn, "gone").unwrap());
        }
        cleanup(app, path);
    }

    #[test]
    fn every_owned_table_is_in_the_download_or_says_why_not() {
        let missing: Vec<&str> = OWNED
            .iter()
            .map(|(table, _)| *table)
            .filter(|table| {
                !NOT_EXPORTED.iter().any(|(skipped, _)| skipped == table)
                    && !EXPORT.iter().any(|(_, query)| {
                        query
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .any(|word| word == *table)
                    })
            })
            .collect();
        assert!(missing.is_empty(), "export or explain: {missing:?}");
    }

    #[tokio::test]
    async fn the_download_holds_the_players_data_and_nobody_elses() {
        let (app, path) = fixture();
        let ana = sign_up(&app, "ana").await;
        seed(&app, "ana", "alice");
        let (status, body) = call(
            &app,
            "GET",
            "/api/export/ana",
            &ana,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let document: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(document["account"][0]["user"], "ana");
        assert_eq!(document["reviews"].as_array().unwrap().len(), 1);
        assert_eq!(document["messages_sent"][0]["body"], "from ana");
        assert_eq!(document["notifications_received"][0]["body"], "to ana");
        assert_eq!(document["avatar"][0]["image"], "iVBORw==");
        let text = String::from_utf8(body).unwrap();
        assert!(
            !text.contains("argon2") && !text.contains("token_hash"),
            "no secrets in the download"
        );
        assert!(
            !text.contains("French"),
            "nothing of other players' own data"
        );
        let (status, _) = call(
            &app,
            "GET",
            "/api/export/ana",
            "alice-token",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn deleting_an_account_removes_it_everywhere_and_keeps_everyone_else() {
        let (app, path) = fixture();
        let ana = sign_up(&app, "ana").await;
        let bo = sign_up(&app, "bobby").await;
        seed(&app, "ana", "alice");
        call(
            &app,
            "POST",
            "/api/social/ana",
            &ana,
            serde_json::json!({"action": "create_group", "name": "Club"}),
        )
        .await;
        let invite: String = app
            .store
            .lock()
            .unwrap()
            .conn
            .query_row("select invite from groups", [], |r| r.get(0))
            .unwrap();
        call(
            &app,
            "POST",
            "/api/social/bobby",
            &bo,
            serde_json::json!({"action": "join", "invite": invite}),
        )
        .await;
        call(
            &app,
            "POST",
            "/api/social/ana",
            &ana,
            serde_json::json!({"action": "befriend", "user": "bobby"}),
        )
        .await;

        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/ana",
            &ana,
            serde_json::json!({"password": "wrong password"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/ana",
            &bo,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/alice",
            "alice-token",
            serde_json::json!({"password": "x"}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "configured players are removed by the operator"
        );

        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/ana",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let document = export(&app.store.lock().unwrap().conn, "ana").unwrap();
        for (section, rows) in document.as_object().unwrap() {
            if let Some(rows) = rows.as_array() {
                assert!(rows.is_empty(), "{section} still holds {rows:?}");
            }
        }
        assert_eq!(
            count(&app, "select count(*) from reviews where user = 'alice'"),
            1
        );
        assert_eq!(
            count(&app, "select count(*) from decks where owner = 'alice'"),
            1
        );
        assert_eq!(count(&app, "select count(*) from deck_recipients"), 0);
        assert_eq!(
            count(&app, "select count(*) from notifications"),
            1,
            "only the message that did not involve ana is left"
        );
        assert_eq!(
            count(&app, "select count(*) from community_challenges"),
            1,
            "goals ana created end for everyone"
        );
        assert_eq!(count(&app, "select count(*) from community_members"), 1);
        assert_eq!(
            count(
                &app,
                "select count(*) from group_members where user = 'bobby' and owner = 1"
            ),
            1,
            "the group passes on"
        );
        assert_eq!(count(&app, "select count(*) from friendships"), 0);
        assert!(!app.accounts.contains("ana"));
        let (status, _) = call(
            &app,
            "GET",
            "/api/social/ana",
            &ana,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the old token stops working"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_legal_notice_comes_from_the_operator_settings() {
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "private_site": true,
            "privacy": {
                "operator": "Ada <Operator>",
                "contact": "privacy@example.org",
                "address": "Example Street 1\n\n12345 <Town>\n"
            }
        }));
        let (status, body) = call(&app, "GET", LEGAL_NOTICE, "", serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::OK, "public, also on a private site");
        let page = String::from_utf8(body).unwrap();
        assert!(page.contains("Ada &lt;Operator&gt;"));
        assert!(page.contains("Example Street 1<br>12345 &lt;Town&gt;"));
        assert!(page.contains("mailto:privacy@example.org"));
        assert!(!page.contains("{{"), "every placeholder is filled");
        let (_, body) = call(&app, "GET", "/privacy", "", serde_json::Value::Null).await;
        let privacy = String::from_utf8(body).unwrap();
        assert!(privacy.contains(&format!(r#"<a href="{LEGAL_NOTICE}">Legal notice</a>"#)));
        cleanup(app, path);

        let (app, path) = fixture();
        let (status, _) = call(&app, "GET", LEGAL_NOTICE, "", serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "no address, no legal notice");
        cleanup(app, path);
    }

    #[test]
    fn an_imprint_url_wins_over_the_served_legal_notice() {
        let both = Notice {
            imprint: Some("https://example.org/imprint".into()),
            address: Some("Example Street 1".into()),
            ..Notice::default()
        };
        assert_eq!(
            both.imprint(),
            r#" <a href="https://example.org/imprint">Legal notice</a>."#
        );
        assert_eq!(Notice::default().imprint(), "");
    }

    #[tokio::test]
    async fn the_privacy_notice_names_the_operator_and_is_public() {
        let (app, path) = fixture();
        let (status, body) = call(&app, "GET", "/privacy", "", serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8(body).unwrap();
        assert!(page.contains("Ada &lt;Operator&gt;"));
        assert!(page.contains("mailto:privacy@example.org"));
        assert!(!page.contains("{{"), "every placeholder is filled");
        assert!(
            page.contains("Your profile is private unless you make it public")
                && page.contains("listed on the global leaderboard")
                && page.contains("untick <strong>Public profile</strong>"),
            "the notice says what is off by default and how to change it"
        );
        assert!(!page.contains("passes through") && !page.contains("Donated review data"));
        let elsewhere = Notice {
            hosting: Some("Example Hosting".into()),
            proxy: Some("Example <Proxy>, USA".into()),
            donation_storage: Some("on hardware the operator runs in Germany".into()),
            ..Notice::default()
        };
        let named = notice_page(&elsewhere, false, 0, &[], "<li>donations</li>");
        for text in [
            "The server runs at Example Hosting, which processes",
            "passes through Example &lt;Proxy&gt;, USA, which processes",
            "Donated review data is stored on hardware the operator runs in Germany.",
            "We process this, except donated review data, to provide",
        ] {
            assert!(named.contains(text), "{text}: {named}");
        }
        assert!(
            !notice_page(&elsewhere, false, 0, &[], "").contains("onated review data"),
            "a server without donations says nothing about them"
        );
        let anonymous = notice_page(&Notice::default(), false, 0, &[], "");
        assert!(
            anonymous.contains("the person who runs this AnkiQuest server")
                && !anonymous.contains("{{")
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_admin_can_remove_an_account_while_the_server_runs() {
        let (app, path) = fixture();
        let ana = sign_up(&app, "ana").await;
        seed(&app, "ana", "alice");
        let backups = path.join("backups");
        let run = |user: &str| {
            crate::admin::people(
                &crate::admin::Setup {
                    state_dir: &path,
                    backups: &backups,
                    configured: ["alice".to_owned()].into(),
                    sync_base: None,
                },
                crate::admin::Command::RemovePlayer(user.into()),
                now_ms(),
            )
        };
        assert!(run("nobody").is_err());
        assert!(run("ana").unwrap().contains("within a minute"));
        assert!(
            app.accounts.contains("ana"),
            "the service unloads it when it picks the removal up"
        );
        assert_eq!(
            count(&app, "select count(*) from reviews where user = 'ana'"),
            0
        );
        carry_out_removals(&app, &app.store.lock().unwrap().conn).unwrap();
        assert!(!app.accounts.contains("ana"));
        assert_eq!(count(&app, "select count(*) from account_removals"), 0);
        assert_eq!(
            count(&app, "select count(*) from reviews where user = 'alice'"),
            1
        );
        let (status, _) = call(
            &app,
            "GET",
            "/api/export/ana",
            &ana,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        cleanup(app, path);
    }

    #[test]
    fn forgetting_a_name_with_an_underscore_keeps_lookalike_names() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("create table seen (user text, key text)")
            .unwrap();
        conn.execute_batch(
            "insert into seen values ('x', 'conquest:a_b:1'), ('x', 'conquest:axb:1'),
                                     ('x', 'friend-nudge:1:a_b'), ('x', 'friend-nudge:1:axb')",
        )
        .unwrap();
        let (_, clause) = OWNED.iter().find(|(table, _)| *table == "seen").unwrap();
        conn.execute(&format!("delete from seen where {clause}"), ["a_b"])
            .unwrap();
        let left: Vec<String> = conn
            .prepare("select key from seen order by key")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, ["conquest:axb:1", "friend-nudge:1:axb"]);
    }
}
