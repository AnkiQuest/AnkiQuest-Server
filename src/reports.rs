//! A report keeps only the selected item. The people who run the server read
//! it with the admin command; the reported player is not told.
use crate::access::require_owner;
use crate::app::{App, now_ms};
use crate::game::DAY_MS;
use crate::notifications::ACTIVITY_AGE_MS;
use crate::social::{Viewer, has_blocked, is_member};
use crate::web_util::{hex, random_bytes, store_error};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_AGE: i64 = 90 * DAY_MS;
const AFTER_RESOLUTION: i64 = 30 * DAY_MS;
const DAILY_LIMIT: i64 = 10;
const BODY_LIMIT: usize = 4096;

pub(crate) fn initialize(conn: &Connection) -> Result<(), crate::Error> {
    // Source rows can be edited or deleted. Keep a snapshot, with no
    // dependency on the inbox, group or profile after submission.
    conn.execute_batch(
        "create table if not exists abuse_reports (
             id integer primary key autoincrement,
             receipt text not null unique,
             reporter text not null,
             target text not null check (target != reporter),
             kind text not null check (kind in ('notification','group','profile')),
             source integer not null,
             reason text not null check (reason in ('spam','harassment','other')),
             evidence text not null,
             submitted integer not null,
             resolved integer,
             expires integer not null,
             unique (reporter, target, kind, source)
         ) strict;
         create index if not exists abuse_reports_expiry on abuse_reports (expires);
         create index if not exists abuse_reports_target on abuse_reports (target);
         create table if not exists report_limits (
             user text primary key,
             resets integer not null,
             used integer not null
         ) strict;
         create index if not exists report_limits_reset on report_limits (resets);",
    )?;
    Ok(())
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/reports/{user}", get(list).post(submit))
        .route("/api/reports/{user}/{receipt}", delete(withdraw))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    source: Source,
    reason: Reason,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Notification(i64),
    Group(i64),
    Profile(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Spam,
    Harassment,
    Other,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::Spam => "spam",
            Self::Harassment => "harassment",
            Self::Other => "other",
        }
    }
}

struct Item {
    target: String,
    kind: &'static str,
    source: i64,
    evidence: String,
}

impl Source {
    fn visible_item(
        self,
        app: &App,
        conn: &Connection,
        user: &str,
        now: i64,
    ) -> rusqlite::Result<Option<Item>> {
        match self {
            Self::Notification(id) => conn
                .query_row(
                    "select sender, body from notifications n
                     where n.id = ?1 and recipient = ?2 and sender not in ('', ?2)
                       and push_only = 0 and created_at >= ?3 and completion_cancelled = 0
                       and (kind in ('message','reply') or
                           (kind = 'group_invite' and exists (
                               select 1 from group_invitations i
                               where i.notification = n.id and i.group_id = n.group_id
                                 and i.user = ?2 and i.invited_by = n.sender
                                 and i.state = 'pending' and i.created_at >= ?3
                                 and not exists (select 1 from silenced
                                     where recipient = ?2 and sender = i.invited_by))))",
                    params![id, user, now - ACTIVITY_AGE_MS],
                    |row| {
                        Ok(Item {
                            target: row.get(0)?,
                            kind: "notification",
                            source: id,
                            evidence: row.get(1)?,
                        })
                    },
                )
                .optional(),
            Self::Group(id) => {
                if !is_member(conn, id, user)? {
                    return Ok(None);
                }
                conn.query_row(
                    "select m.user, g.name from groups g join group_members m
                     on m.group_id = g.id where g.id = ?1 and m.owner = 1",
                    [id],
                    |row| {
                        Ok(Item {
                            target: row.get(0)?,
                            kind: "group",
                            source: id,
                            evidence: row.get(1)?,
                        })
                    },
                )
                .optional()
            }
            Self::Profile(target) => {
                let viewer = Viewer {
                    member: Some(user.to_string()),
                    community: false,
                };
                // Blocking someone hides their profile, and must not stop a report about them.
                if !app.is_user(&target)
                    || !(app.visible(conn, &viewer, &target)? || has_blocked(conn, user, &target)?)
                {
                    return Ok(None);
                }
                Ok(Some(Item {
                    evidence: app.display(&target),
                    target,
                    kind: "profile",
                    source: 0,
                }))
            }
        }
    }
}

async fn submit(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Submission>,
) -> Result<Json<Value>, StatusCode> {
    let mut store = app.store.lock().unwrap();
    require_owner(&app, &user, &headers)?;
    let tx = store.conn.transaction().map_err(store_error)?;
    let now = now_ms();
    let item = request
        .source
        .visible_item(&app, &tx, &user, now)
        .map_err(store_error)?
        .filter(|item| item.target != user && app.is_user(&item.target))
        .ok_or(StatusCode::NOT_FOUND)?;

    // A retry preserves the original item and costs no further allowance.
    prune(&tx, now).map_err(store_error)?;
    let previous: Option<String> = tx
        .query_row(
            "select receipt from abuse_reports
             where reporter = ?1 and target = ?2 and kind = ?3 and source = ?4",
            params![user, item.target, item.kind, item.source],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    if let Some(receipt) = previous {
        return Ok(Json(json!({"receipt": receipt})));
    }

    // Only the aggregate count survives withdrawal. It cannot identify a
    // source, target or receipt, and expires with the reporting window.
    let charged = tx
        .execute(
            "insert into report_limits (user, resets, used) values (?1, ?2, 1)
             on conflict(user) do update set used = used + 1 where used < ?3",
            params![user, now + DAY_MS, DAILY_LIMIT],
        )
        .map_err(store_error)?;
    if charged == 0 {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let receipt = hex(&random_bytes("receipt randomness unavailable").map_err(store_error)?);
    let reason = request.reason.name();
    tx.execute(
        "insert into abuse_reports
         (receipt, reporter, target, kind, source, reason, evidence, submitted, expires)
         values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            receipt,
            user,
            item.target,
            item.kind,
            item.source,
            reason,
            item.evidence,
            now,
            now + MAX_AGE
        ],
    )
    .map_err(store_error)?;
    tx.commit().map_err(store_error)?;
    Ok(Json(json!({"receipt": receipt})))
}

// The same minimal receipt list as the reporter's export. No source,
// reason, target or moderation status is needed to withdraw later.
async fn list(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let store = app.store.lock().unwrap();
    require_owner(&app, &user, &headers)?;
    let rows = receipts(&store.conn, &user, now_ms()).map_err(store_error)?;
    Ok(Json(json!({"reports": rows})))
}

async fn withdraw(
    State(app): State<Arc<App>>,
    Path((user, receipt)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let store = app.store.lock().unwrap();
    require_owner(&app, &user, &headers)?;
    let removed = store
        .conn
        .execute(
            "delete from abuse_reports where reporter = ?1 and receipt = ?2",
            params![user, receipt],
        )
        .map_err(store_error)?;
    if removed != 0 {
        // The report is gone either way. The worker clears the log when this could not.
        match clear_log(&store.conn) {
            Ok(true) => {}
            Ok(false) => log_warning!("a withdrawn report stays in the database log for now"),
            Err(error) => log_error!("clearing the database log failed: {error}"),
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Empties SQLite's write-ahead log, which keeps the text of deleted reports until it is
/// overwritten. `false` when another process is reading the database.
pub(crate) fn clear_log(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row("pragma wal_checkpoint(truncate)", [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|busy| busy == 0)
}

pub(crate) fn receipts(conn: &Connection, user: &str, now: i64) -> rusqlite::Result<Vec<Value>> {
    conn.prepare(
        "select receipt, submitted from abuse_reports
         where reporter = ?1 and expires > ?2 order by submitted desc, id desc",
    )?
    .query_map(params![user, now], |row| {
        let receipt: String = row.get(0)?;
        let submitted: i64 = row.get(1)?;
        Ok(json!({"receipt": receipt, "submitted": submitted}))
    })?
    .collect()
}

pub(crate) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute("delete from abuse_reports where expires <= ?1", [now])?;
    conn.execute("delete from report_limits where resets <= ?1", [now])?;
    Ok(())
}

/// Only the operator CLI can read evidence. Output one JSON object per
/// line so a message cannot introduce a terminal command or a second row.
pub(crate) fn queue(conn: &Connection, now: i64) -> rusqlite::Result<String> {
    let mut output = String::new();
    let mut query = conn.prepare(
        "select id, target, kind, source, reason, evidence, submitted, resolved
         from abuse_reports where expires > ?1 order by resolved is not null, id limit 100",
    )?;
    let mut rows = query.query([now])?;
    while let Some(row) = rows.next()? {
        let item = json!({
            "id": row.get::<_, i64>(0)?,
            "target": row.get::<_, String>(1)?,
            "kind": row.get::<_, String>(2)?,
            "source": row.get::<_, i64>(3)?,
            "reason": row.get::<_, String>(4)?,
            "evidence": row.get::<_, String>(5)?,
            "submitted": row.get::<_, i64>(6)?,
            "resolved": row.get::<_, Option<i64>>(7)?,
        });
        output.push_str(&item.to_string());
        output.push('\n');
    }
    Ok(output)
}

/// The first resolution is the audit time and can only shorten retention.
pub(crate) fn resolve(conn: &Connection, id: i64, now: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "update abuse_reports set resolved = ?2, expires = min(expires, ?3)
         where id = ?1 and resolved is null and expires > ?2",
        params![id, now, now + AFTER_RESOLUTION],
    )?;
    Ok(changed != 0)
}

pub(crate) mod email;

#[cfg(test)]
mod tests;
