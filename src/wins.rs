//! Wins: every celebratory moment the server notices, kept per player so it can reach
//! friends in AnkiQuest or go anywhere as a card behind an unguessable link. Each kind has
//! a sharing policy the player chooses. See `docs/sharing.md`.

use crate::access::require_owner;
use crate::app::App;
use crate::game::Profile;
use crate::i18n::phrase;
use crate::notifications::Notification;
use crate::store::Error;
use crate::web_util::{base_url, base64url, random_bytes, store_error};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Every kind of win with its default policy.
pub(crate) const KINDS: [(&str, &str); 11] = [
    ("daily_goal", "ask"),
    ("streak_secured", "private"),
    ("streak", "ask"),
    ("level", "ask"),
    ("achievement", "ask"),
    ("record", "ask"),
    ("quest", "private"),
    ("conquered", "ask"),
    ("place", "ask"),
    ("challenge", "ask"),
    ("companion_unlocked", "ask"),
];

const POLICIES: [&str; 3] = ["private", "ask", "auto"];
const DEFAULT_CAP: u32 = 3;

pub fn initialize(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "create table if not exists wins (
             id integer primary key,
             user text not null,
             kind text not null,
             key text not null,
             day integer not null,
             created_at integer not null,
             title text not null,
             body text not null,
             stats text not null,
             art text not null,
             shared_friends integer not null default 0,
             link_token text unique,
             unique (user, key)
         );
         create table if not exists win_deliveries (
             win integer not null,
             recipient text not null,
             notification integer not null,
             day integer not null,
             automatic integer not null,
             send_until integer,
             primary key (win, recipient)
         ) without rowid;
         create index if not exists win_deliveries_recipient on win_deliveries (recipient, day);
         create table if not exists win_receipts (
             win integer not null references wins(id) on delete cascade,
             until integer not null,
             created_at integer not null,
             primary key (win, until)
         ) without rowid;
         create table if not exists win_receipt_floor (
             id integer primary key check (id = 1),
             until integer not null
         );
         create table if not exists win_auto_queue (win integer primary key);
         create table if not exists sharing_settings (
             user text primary key,
             policies text not null default '{}',
             daily_cap integer not null default 3
         ) without rowid;
         create table if not exists reactions (
             reactor text not null,
             notification integer not null,
             sender text not null,
             created_at integer not null,
             primary key (reactor, notification)
         ) without rowid;",
    )?;
    Ok(())
}

/// The kind of win an event key starts, if it is one.
pub(crate) fn kind_of(key: &str) -> Option<&'static str> {
    Some(match key.split_once(':')?.0 {
        "goal" => "daily_goal",
        "secured" => "streak_secured",
        "streak" => "streak",
        "level" => "level",
        "achievement" => "achievement",
        "record" => "record",
        "quest" => "quest",
        "conquered" => "conquered",
        "place" => "place",
        "challenge" => "challenge",
        "companion" => "companion_unlocked",
        "notification" => "moment",
        "deck" => "deck",
        _ => return None,
    })
}

/// The companion pose a win records. Ankilope keeps its legacy celebration mapping.
pub(crate) fn art(kind: &str, companion: &str) -> &'static str {
    let pose = match kind {
        "streak" | "streak_secured" => "streak",
        "place" | "record" => "winner",
        _ => "celebrate",
    };
    if companion == "ankilope" {
        "celebrate"
    } else {
        pose
    }
}

/// What every win records about the player at that moment.
pub(crate) fn stats(profile: &Profile) -> Value {
    json!({
        "streak": profile.streak,
        "level": profile.level,
        "reviews_today": profile.today.reviews,
        "minutes_today": profile.today.minutes,
    })
}

/// A top-three place on the weekly board: the completed-week award and a shared current place
/// both use this title, so the two read the same in wins, exports and shares.
const PLACE_TITLE: &str = phrase("#{0} on the weekly board");

/// The win title for `rank` on the weekly board.
pub(crate) fn place_title(rank: u64) -> String {
    crate::i18n::english(PLACE_TITLE, &[&rank.to_string()])
}

/// Stored texts that speak to the player, and how each reads when the player shares it.
/// The first pattern that matches wins, so more specific ones come first.
const OWN_WORDS: [(&str, &str); 16] = [
    (
        "You reached level {0} with {1} XP.",
        phrase("I reached level {0} with {1} XP."),
    ),
    // Companion unlocks; the level one comes after the one with XP, which it would also match.
    ("{0} joined you!", phrase("{0} joined me!")),
    ("You reached level {0}.", phrase("I reached level {0}.")),
    (
        "You have studied for {0} hours in total.",
        phrase("I have studied for {0} hours in total."),
    ),
    (
        "You kept a {0}-day streak.",
        phrase("I kept a {0}-day streak."),
    ),
    ("You found {0}.", phrase("I found {0}.")),
    ("You tamed {0} leeches.", phrase("I tamed {0} leeches.")),
    // Records: the span is one of `Records::SPANS`, each its own catalog entry.
    (
        "{0} XP in {1}, beating your old best of {2} XP.",
        "{0} XP in {1}, beating my old best of {2} XP.",
    ),
    (
        "You have studied {0} days in a row.",
        phrase("I have studied {0} days in a row."),
    ),
    (
        "Today counts toward your {0}-day streak.",
        phrase("Today counts toward my {0}-day streak."),
    ),
    (
        "A card you forgot {0} times now stays with you for weeks.",
        phrase("I forgot it {0} times, and now it stays with me for weeks."),
    ),
    ("Card conquered", phrase("I just conquered a card")),
    ("Leech tamed", phrase("I just tamed a leech")),
    (
        "You reached the goal in {0}.",
        phrase("I reached the goal in {0}."),
    ),
    (
        "You both finished your weekly goal. Well done!",
        phrase("We both finished our weekly goal."),
    ),
    ("Your weekly study recap", phrase("My weekly study recap")),
];

/// A finished quest's stored body, "{quest} (+{xp} XP)", as the player tells it.
const QUEST_WORDS: [(&str, &str); 7] = [
    (
        "Review {0} cards before noon (+{1} XP)",
        phrase("I reviewed {0} cards before noon today."),
    ),
    (
        "Review {0} mature cards (+{1} XP)",
        phrase("I reviewed {0} mature cards today."),
    ),
    (
        "Review {0} cards (+{1} XP)",
        phrase("I reviewed {0} cards today."),
    ),
    (
        "Study for {0} minutes (+{1} XP)",
        phrase("I studied for {0} minutes today."),
    ),
    (
        "Study in {0} separate sessions (+{1} XP)",
        phrase("I studied in {0} separate sessions today."),
    ),
    (
        "Reach a {0} card combo (+{1} XP)",
        phrase("I reached a {0} card combo today."),
    ),
    (
        "Learn {0} new cards (+{1} XP)",
        phrase("I learned {0} new cards today."),
    ),
];

/// The values `text` gives the placeholders of `pattern`, if it has that shape. The last
/// placeholder runs to the pattern's end, so a name with the suffix in it still matches.
fn capture<'a>(pattern: &str, text: &'a str) -> Option<Vec<&'a str>> {
    let mut parts = pattern.split('{');
    let mut rest = text.strip_prefix(parts.next()?)?;
    let parts: Vec<&str> = parts.collect();
    let mut values = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let (_, suffix) = part.split_once('}')?;
        let value = if index + 1 == parts.len() {
            rest.strip_suffix(suffix)?
        } else {
            &rest[..rest.find(suffix)?]
        };
        values.push(value);
        rest = &rest[value.len() + suffix.len()..];
    }
    rest.is_empty().then_some(values)
}

fn reword(text: &str, patterns: &[(&str, &str)]) -> String {
    patterns
        .iter()
        .find_map(|(from, to)| {
            capture(from, text).map(|values| crate::i18n::substitute(to, &values))
        })
        .unwrap_or_else(|| text.into())
}

/// A stored English title and body as the player would say them to friends. Texts that
/// don't speak to the player, such as "Daily goal reached!", stay as they are.
pub(crate) fn own_words(title: &str, body: &str) -> (String, String) {
    if let Some(body) = title
        .strip_prefix("Achievement: ")
        .and_then(crate::game::achieved)
    {
        return (title.into(), body);
    }
    let body = if title == "Quest complete" {
        reword(body, &QUEST_WORDS)
    } else {
        reword(body, &OWN_WORDS)
    };
    (reword(title, &OWN_WORDS), body)
}

/// How `win` reads once it leaves the player, in English: the card, the public page, the
/// invitation text and friends' rows. It speaks in the player's own words, and a conquered
/// card is named only when its owner added a label for it.
pub(crate) fn shared_words(conn: &Connection, win: &Win) -> rusqlite::Result<(String, String)> {
    if win.kind != "conquered" {
        return Ok(own_words(&win.title, &win.body));
    }
    let label = match win
        .key
        .strip_prefix("conquered:")
        .and_then(|at| at.parse::<i64>().ok())
    {
        Some(at) => crate::conquests::label_of(conn, &win.user, at)?,
        None => None,
    };
    // The stored body is game.rs's "A card you forgot {n} times …"; its one number is the lapses.
    let lapses = win
        .body
        .split_whitespace()
        .find_map(|word| word.parse::<u32>().ok());
    let title = if win.title == "Leech tamed" {
        "I just tamed a leech"
    } else {
        "I just conquered a card"
    };
    let body = match (label, lapses) {
        (Some(label), Some(n)) => {
            format!("I forgot “{label}” {n} times, and now it stays with me for weeks.")
        }
        (Some(label), None) => {
            format!("I kept forgetting “{label}”, and now it stays with me for weeks.")
        }
        (None, Some(n)) => format!("I forgot it {n} times, and now it stays with me for weeks."),
        (None, None) => "I kept forgetting it, and now it stays with me for weeks.".into(),
    };
    Ok((title.into(), body))
}

/// One stored win.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Win {
    pub(crate) id: i64,
    pub(crate) user: String,
    pub(crate) kind: String,
    pub(crate) key: String,
    pub(crate) day: i64,
    /// Milliseconds.
    pub(crate) created_at: i64,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) stats: Value,
    pub(crate) art: String,
    /// How many friends it reached.
    pub(crate) shared_friends: i64,
    pub(crate) link_token: Option<String>,
}

impl Win {
    /// The topic a notification about this win carries, so clients show the same art.
    pub(crate) fn topic(&self) -> String {
        if self.kind == "moment" {
            return self.stats["topic"].as_str().unwrap_or("moment").into();
        }
        match (self.kind.as_str(), self.stats["place"].as_u64()) {
            ("place", Some(place)) => format!("place:{place}"),
            _ => self
                .key
                .split_once(':')
                .map_or(&*self.key, |(t, _)| t)
                .into(),
        }
    }
}

const COLUMNS: &str =
    "id, user, kind, key, day, created_at, title, body, stats, art, shared_friends, link_token";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Win> {
    let stats: String = r.get(8)?;
    Ok(Win {
        id: r.get(0)?,
        user: r.get(1)?,
        kind: r.get(2)?,
        key: r.get(3)?,
        day: r.get(4)?,
        created_at: r.get(5)?,
        title: r.get(6)?,
        body: r.get(7)?,
        stats: serde_json::from_str(&stats).unwrap_or(Value::Null),
        art: r.get(9)?,
        shared_friends: r.get(10)?,
        link_token: r.get(11)?,
    })
}

fn find(conn: &Connection, user: &str, id: i64) -> rusqlite::Result<Option<Win>> {
    conn.query_row(
        &format!("select {COLUMNS} from wins where id = ?1 and user = ?2"),
        params![id, user],
        row,
    )
    .optional()
}

/// `user`'s win `id`, or `None` when it is someone else's or gone.
pub(crate) fn win(conn: &Connection, user: &str, id: i64) -> Option<Win> {
    find(conn, user, id).unwrap_or_else(|error| {
        log_error!("reading win {id} failed: {error}");
        None
    })
}

/// The win a public link points to, with its owner, while the link exists.
pub(crate) fn by_token(conn: &Connection, token: &str) -> Option<(String, Win)> {
    conn.query_row(
        &format!("select {COLUMNS} from wins where link_token = ?1"),
        [token],
        row,
    )
    .optional()
    .unwrap_or_else(|error| {
        log_error!("reading a win link failed: {error}");
        None
    })
    .map(|win| (win.user.clone(), win))
}

/// The link token of `user`'s win `id`, made once; `None` for decks or another player's win.
pub(crate) fn ensure_link(
    conn: &Connection,
    user: &str,
    id: i64,
) -> rusqlite::Result<Option<String>> {
    let Some(win) = find(conn, user, id)? else {
        return Ok(None);
    };
    // A deck's chosen name belongs only to its player and chosen recipients.
    if win.kind == "deck" {
        return Ok(None);
    }
    if let Some(token) = win.link_token {
        return Ok(Some(token));
    }
    let bytes = random_bytes("link randomness unavailable")
        .map_err(rusqlite::Error::ToSqlConversionFailure)?;
    let token = base64url(&bytes[..18]);
    conn.execute(
        "update wins set link_token = ?3 where id = ?1 and user = ?2",
        params![id, user, token],
    )?;
    Ok(Some(token))
}

/// Forgets the link of `user`'s win `id`; `false` when the win is not theirs.
pub(crate) fn revoke_link(conn: &Connection, user: &str, id: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "update wins set link_token = null where id = ?1 and user = ?2",
        params![id, user],
    )? > 0)
}

fn companion(conn: &Connection, user: &str) -> rusqlite::Result<String> {
    Ok(conn
        .query_row(
            "select companion from companion_preferences where user = ?1",
            [user],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| crate::companions::DEFAULT.into()))
}

/// A win for the moment `key`, once per player and key. Returns its id when it is new.
/// A win whose policy is `auto` waits for the next tick to reach friends.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create(
    conn: &Connection,
    user: &str,
    key: &str,
    day: i64,
    now_ms: i64,
    title: &str,
    body: &str,
    stats: &Value,
) -> rusqlite::Result<Option<i64>> {
    let Some(kind) = kind_of(key) else {
        return Ok(None);
    };
    let art = art(kind, &companion(conn, user)?);
    if conn.execute(
        "insert or ignore into wins (user, kind, key, day, created_at, title, body, stats, art)
         values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            user,
            kind,
            key,
            day,
            now_ms,
            title,
            body,
            stats.to_string(),
            art
        ],
    )? == 0
    {
        return Ok(None);
    }
    let id = conn.last_insert_rowid();
    if policy(conn, user, kind)? == "auto" {
        conn.execute("insert into win_auto_queue (win) values (?1)", [id])?;
    }
    Ok(Some(id))
}

/// The id of `user`'s win for `key`, keeping one now when there is none: for moments from
/// before wins were kept, so their card can still be shared. Unlike [`create`] it never queues
/// the win for friends, whatever the player's policy. `None` for a key that is no win.
#[allow(clippy::too_many_arguments)]
pub(crate) fn keep(
    conn: &Connection,
    user: &str,
    key: &str,
    day: i64,
    created_at: i64,
    title: &str,
    body: &str,
    stats: &Value,
) -> rusqlite::Result<Option<i64>> {
    let Some(kind) = kind_of(key) else {
        return Ok(None);
    };
    let art = art(kind, &companion(conn, user)?);
    conn.execute(
        "insert or ignore into wins (user, kind, key, day, created_at, title, body, stats, art)
         values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            user,
            kind,
            key,
            day,
            created_at,
            title,
            body,
            stats.to_string(),
            art
        ],
    )?;
    id_of(conn, user, key)
}

/// The wins a friend's `share` row `notification` carried, oldest first.
pub(crate) fn delivered(conn: &Connection, notification: i64) -> rusqlite::Result<Vec<Win>> {
    conn.prepare(&format!(
        "select {COLUMNS} from wins where id in
         (select win from win_deliveries where notification = ?1) order by id"
    ))?
    .query_map([notification], row)?
    .collect()
}

/// The id of `user`'s win for `key`, if there is one.
pub(crate) fn id_of(conn: &Connection, user: &str, key: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "select id from wins where user = ?1 and key = ?2",
        params![user, key],
        |r| r.get(0),
    )
    .optional()
}

/// The id of `user`'s first win whose key starts with `prefix`, and the rest of its key.
pub(crate) fn with_prefix(
    conn: &Connection,
    user: &str,
    prefix: &str,
) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "select id, substr(key, length(?2) + 1) from wins
         where user = ?1 and substr(key, 1, length(?2)) = ?2 order by id limit 1",
        params![user, prefix],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Marks notification `id` as being about win `win`.
pub(crate) fn attach(conn: &Connection, id: i64, win: i64) -> rusqlite::Result<()> {
    conn.execute(
        "update notifications set win_id = ?2 where id = ?1",
        params![id, win],
    )?;
    Ok(())
}

/// Marks the weekly recap that announced a place, sent after `since`, as being about its win.
pub(crate) fn attach_recap(
    conn: &Connection,
    user: &str,
    win: i64,
    topic: &str,
    since: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "update notifications set win_id = ?2 where recipient = ?1 and kind = 'reminder_weekly_recap'
         and topic = ?3 and win_id is null and created_at >= ?4",
        params![user, win, topic, since],
    )?;
    Ok(())
}

/// Takes `user`'s automatic wins that have not reached friends yet, oldest first.
pub(crate) fn take_automatic(conn: &Connection, user: &str) -> rusqlite::Result<Vec<Win>> {
    let wins = conn
        .prepare(&format!(
            "select {COLUMNS} from wins where user = ?1
             and id in (select win from win_auto_queue) order by id"
        ))?
        .query_map([user], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for win in &wins {
        conn.execute("delete from win_auto_queue where win = ?1", [win.id])?;
    }
    Ok(wins)
}

/// The player's sharing settings: a policy for every kind, and the daily cap.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Sharing {
    pub(crate) policies: BTreeMap<String, String>,
    pub(crate) daily_cap: u32,
}

pub(crate) fn sharing(conn: &Connection, user: &str) -> rusqlite::Result<Sharing> {
    let (stored, daily_cap): (String, u32) = conn
        .query_row(
            "select policies, daily_cap from sharing_settings where user = ?1",
            [user],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or_else(|| ("{}".into(), DEFAULT_CAP));
    let chosen: BTreeMap<String, String> = serde_json::from_str(&stored).unwrap_or_default();
    let policies = KINDS
        .iter()
        .map(|(kind, default)| {
            let policy = chosen
                .get(*kind)
                .filter(|policy| POLICIES.contains(&policy.as_str()))
                .map_or(*default, String::as_str);
            (kind.to_string(), policy.to_string())
        })
        .collect();
    Ok(Sharing {
        policies,
        daily_cap,
    })
}

pub(crate) fn policy(conn: &Connection, user: &str, kind: &str) -> rusqlite::Result<String> {
    Ok(sharing(conn, user)?
        .policies
        .remove(kind)
        .unwrap_or_else(|| "private".into()))
}

/// The public page and image of a link, under `base`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) url: String,
    pub(crate) image: String,
}

pub(crate) fn link(base: &str, token: &str) -> Link {
    Link {
        url: format!("{base}/w/{token}"),
        image: format!("{base}/w/{token}.png"),
    }
}

/// Gives a friend's `share` row the card image of its win, while the link exists.
pub(crate) fn decorate(notice: &mut Notification, base: &str) {
    if notice.kind == "share"
        && let Some(token) = &notice.link_token
    {
        notice.image = Some(link(base, token).image);
    }
}

#[derive(Debug, Serialize)]
struct Listed {
    id: i64,
    kind: String,
    key: String,
    day: i64,
    /// Seconds, like the inbox.
    created_at: i64,
    title: String,
    body: String,
    stats: Value,
    art: String,
    policy: String,
    shared_with_friends: bool,
    link: Option<Link>,
    /// What sharing it tells others, in the player's own words, when that differs from
    /// `title` and `body`.
    #[serde(skip_serializing_if = "Option::is_none")]
    share_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    share_body: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    limit: Option<u32>,
    before: Option<i64>,
}

fn list(
    conn: &Connection,
    user: &str,
    limit: u32,
    before: Option<i64>,
) -> rusqlite::Result<Vec<Win>> {
    conn.prepare(&format!(
        "select {COLUMNS} from wins where user = ?1 and (?2 is null or id < ?2)
         order by id desc limit ?3"
    ))?
    .query_map(params![user, before, limit], row)?
    .collect()
}

async fn get_wins(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    Query(page): Query<Page>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let limit = page.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) || page.before.is_some_and(|id| id <= 0) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let base = base_url(&app, &headers);
    let naming = crate::companions::Naming::of(&headers);
    let store = app.store.lock().unwrap();
    let language = crate::i18n::owned(&headers, &store, &user).map_err(store_error)?;
    let policies = sharing(&store.conn, &user).map_err(store_error)?.policies;
    let wins = list(&store.conn, &user, limit, page.before).map_err(store_error)?;
    let wins: Vec<Listed> = wins
        .into_iter()
        .map(|win| {
            let (share_title, share_body) = shared_words(&store.conn, &win)?;
            let differs = (share_title.as_str(), share_body.as_str())
                != (win.title.as_str(), win.body.as_str());
            let share = |text: &str| differs.then(|| crate::i18n::system_text(text, &language));
            Ok(Listed {
                share_title: share(&share_title),
                share_body: share(&share_body),
                policy: policies
                    .get(&win.kind)
                    .cloned()
                    .unwrap_or_else(|| "private".into()),
                link: win.link_token.as_deref().map(|token| link(&base, token)),
                id: win.id,
                created_at: win.created_at / 1000,
                title: crate::i18n::system_text(&win.title, &language),
                body: crate::i18n::system_text(&win.body, &language),
                kind: win.kind,
                key: naming.key(win.key),
                day: win.day,
                stats: win.stats,
                art: win.art,
                shared_with_friends: win.shared_friends > 0,
            })
        })
        .collect::<rusqlite::Result<_>>()
        .map_err(store_error)?;
    Ok(Json(json!({ "wins": wins })))
}

async fn delete_link(
    State(app): State<Arc<App>>,
    Path((user, id)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let store = app.store.lock().unwrap();
    if revoke_link(&store.conn, &user, id).map_err(store_error)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn get_sharing(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Sharing>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let store = app.store.lock().unwrap();
    Ok(Json(sharing(&store.conn, &user).map_err(store_error)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharingUpdate {
    #[serde(default)]
    pub(crate) policies: BTreeMap<String, String>,
    pub(crate) daily_cap: Option<u32>,
}

/// Applies `update` over the current settings; `None` when a kind, policy or cap is invalid.
pub(crate) fn update_sharing(
    conn: &Connection,
    user: &str,
    update: SharingUpdate,
) -> rusqlite::Result<Option<Sharing>> {
    let valid = update.policies.iter().all(|(kind, policy)| {
        KINDS.iter().any(|(known, _)| known == kind) && POLICIES.contains(&policy.as_str())
    }) && update.daily_cap.is_none_or(|cap| (1..=10).contains(&cap));
    if !valid {
        return Ok(None);
    }
    let mut current = sharing(conn, user)?;
    current.policies.extend(update.policies);
    if let Some(cap) = update.daily_cap {
        current.daily_cap = cap;
    }
    conn.execute(
        "insert into sharing_settings (user, policies, daily_cap) values (?1, ?2, ?3)
         on conflict (user) do update set policies = excluded.policies, daily_cap = excluded.daily_cap",
        params![
            user,
            serde_json::to_string(&current.policies).unwrap_or_default(),
            current.daily_cap
        ],
    )?;
    Ok(Some(current))
}

async fn set_sharing(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(update): Json<SharingUpdate>,
) -> Result<Json<Sharing>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let store = app.store.lock().unwrap();
    update_sharing(&store.conn, &user, update)
        .map_err(store_error)?
        .map(Json)
        .ok_or(StatusCode::BAD_REQUEST)
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/wins/{user}", get(get_wins))
        .route("/api/wins/{user}/{id}/link", delete(delete_link))
        .route("/api/sharing/{user}", get(get_sharing).put(set_sharing))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_support::*;

    pub(crate) fn moment(store: &Store, user: &str, key: &str) -> i64 {
        create(
            &store.conn,
            user,
            key,
            20_000,
            1_000,
            &format!("Title {key}"),
            "Body",
            &json!({"streak": 3}),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn moments_map_to_kinds_and_art() {
        for (key, kind, pose) in [
            ("goal:1", "daily_goal", "celebrate"),
            ("secured:1", "streak_secured", "streak"),
            ("streak:1:30", "streak", "streak"),
            ("level:5", "level", "celebrate"),
            ("achievement:x", "achievement", "celebrate"),
            ("record:day:1", "record", "winner"),
            ("quest:1:0", "quest", "celebrate"),
            ("conquered:7", "conquered", "celebrate"),
            ("place:1:2", "place", "winner"),
            ("challenge:4", "challenge", "celebrate"),
        ] {
            assert_eq!(kind_of(key), Some(kind), "{key}");
            assert_eq!(art(kind, "aki"), pose);
            assert_eq!(art(kind, "ankilope"), "celebrate");
            assert_eq!(art(kind, "cow"), pose);
            assert!(KINDS.iter().any(|(known, _)| *known == kind));
        }
        assert_eq!(kind_of("nudge:place:1"), None);
        assert_eq!(kind_of("reminder:daily:1"), None);
    }

    #[test]
    fn a_win_is_made_once_and_its_link_is_unguessable_reusable_and_revocable() {
        let (store, path) = crate::test_support::temporary_store();
        store.set_companion("hill", "ankilope").unwrap();
        let id = moment(&store, "hill", "record:day:20000");
        assert_eq!(
            create(
                &store.conn,
                "hill",
                "record:day:20000",
                1,
                1,
                "t",
                "b",
                &json!({})
            )
            .unwrap(),
            None
        );
        let found = win(&store.conn, "hill", id).unwrap();
        assert_eq!(found.kind, "record");
        assert_eq!(found.art, "celebrate");
        assert_eq!(found.stats["streak"], 3);
        assert!(win(&store.conn, "cerro", id).is_none());
        assert_eq!(ensure_link(&store.conn, "cerro", id).unwrap(), None);
        let token = ensure_link(&store.conn, "hill", id).unwrap().unwrap();
        assert!(token.len() >= 24, "{token}");
        assert_eq!(
            ensure_link(&store.conn, "hill", id).unwrap(),
            Some(token.clone())
        );
        let (owner, linked) = by_token(&store.conn, &token).unwrap();
        assert_eq!((owner.as_str(), linked.id), ("hill", id));
        let other = moment(&store, "hill", "level:3");
        assert_ne!(
            ensure_link(&store.conn, "hill", other).unwrap(),
            Some(token.clone())
        );
        assert!(!revoke_link(&store.conn, "cerro", id).unwrap());
        assert!(revoke_link(&store.conn, "hill", id).unwrap());
        assert!(by_token(&store.conn, &token).is_none());
        assert!(
            create(&store.conn, "hill", "nudge:x", 1, 1, "t", "b", &json!({}))
                .unwrap()
                .is_none()
        );
        cleanup(store, path);
    }

    #[test]
    fn every_kind_of_win_is_shared_in_the_players_own_words() {
        let cases = [
            (
                ("Level 4", "You reached level 4 with 900 XP."),
                ("Level 4", "I reached level 4 with 900 XP."),
                ("Nivel 4", "He alcanzado el nivel 4 con 900 XP."),
            ),
            (
                (
                    "New best 24 hours!",
                    "120 XP in 24 hours, beating your old best of 90 XP.",
                ),
                (
                    "New best 24 hours!",
                    "120 XP in 24 hours, beating my old best of 90 XP.",
                ),
                (
                    "¡Nuevo récord en 24 horas!",
                    "120 XP en 24 horas: he superado mi récord anterior de 90 XP.",
                ),
            ),
            (
                ("50-day streak!", "You have studied 50 days in a row."),
                ("50-day streak!", "I have studied 50 days in a row."),
                ("¡Racha de 50 días!", "He estudiado 50 días seguidos."),
            ),
            (
                ("Streak secured!", "Today counts toward your 5-day streak."),
                ("Streak secured!", "Today counts toward my 5-day streak."),
                ("¡Racha asegurada!", "Hoy cuenta para mi racha de 5 días."),
            ),
            (
                ("Daily goal reached!", "120 cards today in 35 minutes."),
                ("Daily goal reached!", "120 cards today in 35 minutes."),
                ("¡Meta diaria cumplida!", "120 tarjetas hoy en 35 minutos."),
            ),
            (
                (
                    "Achievement: First Hundred",
                    "Review 100 cards in total (+100 XP)",
                ),
                (
                    "Achievement: First Hundred",
                    "I have reviewed 100 cards in total.",
                ),
                (
                    "Logro: Las primeras cien",
                    "He repasado 100 tarjetas en total.",
                ),
            ),
            (
                (
                    "Achievement: Saved by the Ice",
                    "Have a streak freeze save you 1 times (+100 XP)",
                ),
                (
                    "Achievement: Saved by the Ice",
                    "A streak freeze saved me once.",
                ),
                (
                    "Logro: Salvado por el hielo",
                    "Un protector de racha me ha salvado una vez.",
                ),
            ),
            (
                (
                    "Achievement: Three Years In",
                    "Keep going for 3 years since your first review (+200 XP)",
                ),
                (
                    "Achievement: Three Years In",
                    "I have kept going for 3 years since my first review.",
                ),
                (
                    "Logro: Tres años de estudio",
                    "Llevo 3 años estudiando desde mi primer repaso.",
                ),
            ),
            (
                ("Quest complete", "Review 30 mature cards (+20 XP)"),
                ("Quest complete", "I reviewed 30 mature cards today."),
                ("Misión completada", "Hoy he repasado 30 tarjetas maduras."),
            ),
            (
                ("Quest complete", "Review 50 cards before noon (+20 XP)"),
                ("Quest complete", "I reviewed 50 cards before noon today."),
                (
                    "Misión completada",
                    "Hoy he repasado 50 tarjetas antes del mediodía.",
                ),
            ),
            (
                ("Quest complete", "Review 80 cards (+20 XP)"),
                ("Quest complete", "I reviewed 80 cards today."),
                ("Misión completada", "Hoy he repasado 80 tarjetas."),
            ),
            (
                (
                    "Challenge complete",
                    "You reached the goal in Spanish every day.",
                ),
                (
                    "Challenge complete",
                    "I reached the goal in Spanish every day.",
                ),
                (
                    "Meta completada",
                    "He alcanzado la meta en Spanish every day.",
                ),
            ),
            (
                (
                    "Weekly challenge complete",
                    "You both finished your weekly goal. Well done!",
                ),
                (
                    "Weekly challenge complete",
                    "We both finished our weekly goal.",
                ),
                (
                    "Reto semanal completado",
                    "Los dos hemos completado nuestro objetivo semanal.",
                ),
            ),
            (
                (
                    "#2 on the weekly board",
                    "900 XP over 5 study days last week.",
                ),
                (
                    "#2 on the weekly board",
                    "900 XP over 5 study days last week.",
                ),
                (
                    "Puesto 2 en la clasificación semanal",
                    "900 XP en 5 días de estudio la semana pasada.",
                ),
            ),
            // Shares stored before the place title was unified still translate.
            (
                (
                    "#1 on this week's leaderboard",
                    "I earned 900 XP this week.",
                ),
                (
                    "#1 on this week's leaderboard",
                    "I earned 900 XP this week.",
                ),
                (
                    "Puesto 1 en la clasificación de esta semana",
                    "He ganado 900 XP esta semana.",
                ),
            ),
        ];
        for ((title, body), english, spanish) in cases {
            let (shared_title, shared_body) = own_words(title, body);
            assert_eq!(
                (shared_title.as_str(), shared_body.as_str()),
                english,
                "{title}"
            );
            let spanish_words = (
                crate::i18n::system_text(&shared_title, "es"),
                crate::i18n::system_text(&shared_body, "es"),
            );
            assert_eq!(
                (spanish_words.0.as_str(), spanish_words.1.as_str()),
                spanish,
                "{title}"
            );
        }
        let recap = own_words(
            "Your weekly study recap",
            "5 study days, 900 XP, 3 daily wins. Place #2; 100 more XP than the previous week.",
        );
        assert_eq!(recap.0, "My weekly study recap");
        assert_eq!(
            crate::i18n::system_text(&recap.0, "de"),
            "Mein wöchentlicher Lernrückblick"
        );
        assert_eq!(
            own_words("Challenge complete", "You reached the goal in Read. Daily.").1,
            "I reached the goal in Read. Daily.",
            "a challenge name may end like the sentence does"
        );
        assert_eq!(
            own_words(
                "Card conquered",
                "A card you forgot 9 times now stays with you for weeks."
            ),
            (
                "I just conquered a card".into(),
                "I forgot it 9 times, and now it stays with me for weeks.".into()
            ),
            "a celebration without a win is quoted in the same words"
        );
    }

    #[test]
    fn every_achievement_has_its_own_words() {
        for title in crate::game::achievement_titles() {
            let words = crate::game::achieved(title).unwrap();
            assert!(words.starts_with('I') || words.starts_with('A'), "{words}");
            assert!(!words.contains("you"), "{words}");
        }
    }

    #[test]
    fn a_shared_conquered_card_speaks_for_its_player_and_names_the_card_only_when_labelled() {
        let (store, path) = crate::test_support::temporary_store();
        let make = |key: &str, title: &str, body: &str| {
            let id = create(&store.conn, "hill", key, 1, 1, title, body, &json!({}))
                .unwrap()
                .unwrap();
            win(&store.conn, "hill", id).unwrap()
        };
        let conquered = make(
            "conquered:500",
            "Card conquered",
            "A card you forgot 5 times now stays with you for weeks.",
        );
        assert_eq!(
            shared_words(&store.conn, &conquered).unwrap(),
            (
                "I just conquered a card".into(),
                "I forgot it 5 times, and now it stays with me for weeks.".into()
            ),
            "no card content without a label"
        );
        store
            .conn
            .execute(
                "insert into conquest_labels (user, at, label) values ('hill', 500, 'der Hund')",
                [],
            )
            .unwrap();
        assert_eq!(
            shared_words(&store.conn, &conquered).unwrap().1,
            "I forgot “der Hund” 5 times, and now it stays with me for weeks."
        );
        let leech = make(
            "conquered:600",
            "Leech tamed",
            "A card you forgot 9 times now stays with you for weeks.",
        );
        assert_eq!(
            shared_words(&store.conn, &leech).unwrap(),
            (
                "I just tamed a leech".into(),
                "I forgot it 9 times, and now it stays with me for weeks.".into()
            ),
            "another conquest's label is not used"
        );
        assert_eq!(
            crate::i18n::system_text(&shared_words(&store.conn, &conquered).unwrap().1, "de"),
            "Ich habe „der Hund“ 5-mal vergessen, und jetzt bleibt es mir wochenlang im Gedächtnis."
        );
        let level = make("level:3", "Level 3!", "You reached level 3.");
        assert_eq!(
            shared_words(&store.conn, &level).unwrap(),
            ("Level 3!".into(), "I reached level 3.".into())
        );
        cleanup(store, path);
    }

    #[test]
    fn sharing_settings_default_merge_and_reject_unknowns() {
        let (store, path) = crate::test_support::temporary_store();
        let defaults = sharing(&store.conn, "hill").unwrap();
        assert_eq!(defaults.daily_cap, 3);
        assert_eq!(defaults.policies.len(), KINDS.len());
        assert_eq!(defaults.policies["quest"], "private");
        assert_eq!(defaults.policies["daily_goal"], "ask");
        let update = |policies: &[(&str, &str)], daily_cap| SharingUpdate {
            policies: policies
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            daily_cap,
        };
        let changed = update_sharing(&store.conn, "hill", update(&[("level", "auto")], Some(5)))
            .unwrap()
            .unwrap();
        assert_eq!(changed.policies["level"], "auto");
        assert_eq!(changed.policies["streak"], "ask");
        let kept = update_sharing(&store.conn, "hill", update(&[("quest", "ask")], None))
            .unwrap()
            .unwrap();
        assert_eq!(
            (kept.policies["level"].as_str(), kept.daily_cap),
            ("auto", 5)
        );
        assert_eq!(sharing(&store.conn, "hill").unwrap(), kept);
        for bad in [
            update(&[("deck", "auto")], None),
            update(&[("level", "loud")], None),
            update(&[], Some(0)),
            update(&[], Some(11)),
        ] {
            assert!(update_sharing(&store.conn, "hill", bad).unwrap().is_none());
        }
        assert_eq!(sharing(&store.conn, "cerro").unwrap(), defaults);
        cleanup(store, path);
    }

    #[test]
    fn automatic_wins_wait_in_a_queue_taken_once() {
        let (store, path) = crate::test_support::temporary_store();
        update_sharing(
            &store.conn,
            "hill",
            SharingUpdate {
                policies: [("level".to_string(), "auto".to_string())].into(),
                daily_cap: None,
            },
        )
        .unwrap();
        let auto = moment(&store, "hill", "level:4");
        moment(&store, "hill", "achievement:x");
        let taken = take_automatic(&store.conn, "hill").unwrap();
        assert_eq!(taken.iter().map(|w| w.id).collect::<Vec<_>>(), [auto]);
        assert!(take_automatic(&store.conn, "hill").unwrap().is_empty());
        cleanup(store, path);
    }

    #[tokio::test]
    async fn the_list_is_private_newest_first_and_pages() {
        let (app, path) = fixture();
        let ids: Vec<i64> = {
            let store = app.store.lock().unwrap();
            ["level:2", "level:3", "level:4"]
                .iter()
                .map(|key| moment(&store, "hill", key))
                .collect()
        };
        let page = |user: &str, limit, before| {
            let app = app.clone();
            let user = user.to_string();
            async move {
                get_wins(
                    State(app),
                    UrlPath(user.clone()),
                    Query(Page { limit, before }),
                    headers(&user),
                )
                .await
                .map(|Json(page)| page["wins"].as_array().unwrap().clone())
            }
        };
        let id = |win: &Value| win["id"].as_i64().unwrap();
        let all = page("hill", None, None).await.unwrap();
        assert_eq!(all.iter().map(id).rev().collect::<Vec<_>>(), ids);
        assert_eq!(all[0]["policy"], "ask");
        assert_eq!(all[0]["created_at"], 1);
        assert_eq!(all[0]["link"], Value::Null);
        assert_eq!(all[0]["shared_with_friends"], false);
        let older = page("hill", Some(1), Some(ids[2])).await.unwrap();
        assert_eq!(older.iter().map(id).collect::<Vec<_>>(), [ids[1]]);
        assert!(page("cerro", None, None).await.unwrap().is_empty());
        assert_eq!(
            page("hill", Some(0), None).await.err(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            get_wins(
                State(app.clone()),
                UrlPath("hill".into()),
                Query(Page {
                    limit: None,
                    before: None
                }),
                headers("cerro"),
            )
            .await
            .err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        app.store
            .lock()
            .unwrap()
            .conn
            .execute("update wins set link_token = 'tok' where id = ?1", [ids[2]])
            .unwrap();
        let linked = page("hill", Some(1), None).await.unwrap();
        assert_eq!(linked[0]["link"]["image"], "/w/tok.png");
        let revoke = |user: &str, id| {
            delete_link(
                State(app.clone()),
                UrlPath((user.to_string(), id)),
                headers(user),
            )
        };
        assert_eq!(
            revoke("cerro", ids[2]).await.err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            revoke("hill", ids[2]).await.unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            page("hill", Some(1), None).await.unwrap()[0]["link"],
            Value::Null
        );
        cleanup(app, path);
    }
}
