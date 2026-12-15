//! Rename a self-service account and its references together. A token remains
//! the device's credential, including when its last saved path is stale.

use super::*;
use crate::{access, privacy};

const INTERVAL: i64 = 30 * 24 * HOUR_MS;
const TAKEN: &str = "That username is taken.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    user: String,
    password: Option<String>,
}

fn reservation(name: &str) -> Vec<u8> {
    Sha256::digest(format!("ankiquest/retired/{name}")).to_vec()
}

pub(super) fn retired(conn: &Connection, user: &str) -> rusqlite::Result<bool> {
    conn.prepare("select 1 from retired_usernames where digest = ?1")?
        .exists([reservation(user)])
}

pub(crate) async fn change_username(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(old): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !access::authorized(&app, &old, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    let Ok(request) = serde_json::from_slice::<Rename>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "Send a new username.");
    };
    let new = normalize_user(&request.user);
    if !valid_username(&new) || new == old {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Choose a different, valid username.",
        );
    }
    if app.config.users.contains_key(&old)
        || app.config.devs.contains(&old)
        || !app.accounts.contains(&old)
    {
        return refuse(
            StatusCode::CONFLICT,
            "The server operator manages this username.",
        );
    }
    let now = now_ms();
    let client = access::client_ip(&app.config, &headers, peer);
    if app.access.throttled(client, now) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in one minute.",
        );
    }
    let hash = match stored_hash(&app.store.lock().unwrap().conn, &old) {
        Ok(Some(hash)) => hash,
        Ok(None) => return refuse(StatusCode::UNAUTHORIZED, "Sign in first."),
        Err(err) => return internal(err),
    };
    if hash.is_empty() {
        if app
            .access
            .reauthenticated_until(&headers, &old, now)
            .is_none()
        {
            return access::reauth_first();
        }
    } else if !password_matches(&app, &old, request.password.as_deref().unwrap_or("")).await {
        app.access.failure(client, now);
        return refuse(StatusCode::FORBIDDEN, "That password is not right.");
    }

    // Drain in-flight requests using old paths. Never hold the write guard while
    // receiving a body or verifying a password.
    let Ok(_exclusive) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        app.accounts.names.write(),
    )
    .await
    else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "The server is busy. Try again shortly.",
        );
    };
    if !access::authorized(&app, &old, &headers)
        || (hash.is_empty()
            && app
                .access
                .reauthenticated_until(&headers, &old, now_ms())
                .is_none())
    {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    match rename(&app, &old, &new, &hash, now_ms()) {
        Ok(response) => response,
        Err(error) => internal(error),
    }
}

fn rename(app: &App, old: &str, new: &str, hash: &str, now: i64) -> Result<Response, Error> {
    let store = app.store.lock().unwrap();
    let tx = store.conn.unchecked_transaction()?;
    if stored_hash(&tx, old)?.as_deref() != Some(hash) {
        return Ok(refuse(StatusCode::UNAUTHORIZED, "Sign in first."));
    }
    if app.name_taken(new) || retired(&tx, new)? || privacy::mentioned(&tx, new)? {
        return Ok(refuse(StatusCode::CONFLICT, TAKEN));
    }
    if let Some(base) = &app.config.sync_base {
        if base.join(old).try_exists()? {
            return Ok(refuse(
                StatusCode::CONFLICT,
                "Ask the server operator to move your synced collection first.",
            ));
        }
        if base.join(new).try_exists()? {
            return Ok(refuse(StatusCode::CONFLICT, TAKEN));
        }
    }
    if tx
        .prepare("select 1 from username_changes where user = ?1 and changed_at > ?2")?
        .exists(params![old, now - INTERVAL])?
    {
        return Ok(refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "You can change your username once every 30 days.",
        ));
    }

    tx.execute_batch("pragma defer_foreign_keys = on")?;
    rewrite(&tx, old, new)?;
    tx.execute(
        "insert into username_changes (user,changed_at) values (?1,?2)
        on conflict(user) do update set changed_at=excluded.changed_at",
        params![new, now],
    )?;
    tx.execute(
        "insert into retired_usernames (digest) values (?1)",
        [reservation(old)],
    )?;
    if privacy::mentioned(&tx, old)? {
        return Err("a username reference was left behind".into());
    }
    let display: String =
        tx.query_row("select display from accounts where user=?1", [new], |r| {
            r.get(0)
        })?;
    tx.commit()?;

    let mut accounts = app.accounts.accounts.write().unwrap();
    accounts.remove(old);
    accounts.insert(
        new.into(),
        Account {
            display: display.clone(),
        },
    );
    drop(accounts);
    for owner in app.accounts.tokens.write().unwrap().values_mut() {
        if owner == old {
            *owner = new.into();
        }
    }
    app.access.rename_member(old, new);
    let mut players = app.players.write().unwrap();
    if let Some(player) = players.remove(old) {
        players.insert(new.into(), player);
    }
    app.forget_standing(old);
    app.forget_standing(new);
    Ok(reply(
        StatusCode::OK,
        serde_json::json!({"user":new, "display":display}),
    ))
}

fn rewrite(conn: &Connection, old: &str, new: &str) -> rusqlite::Result<()> {
    conn.execute(
        "update accounts set display=?2 where user=?1 and display=?1",
        [old, new],
    )?;
    // SQLite checks a < b on every row, even inside a deferred transaction.
    conn.execute(
        "update friendships set
        a=min(case when a=?1 then b else a end, ?2),
        b=max(case when a=?1 then b else a end, ?2)
        where a=?1 or b=?1",
        [old, new],
    )?;
    conn.execute(
        "update seen set key='conquest:' || ?2 || substr(key, length(?1)+10)
        where key glob 'conquest:' || ?1 || ':*'",
        [old, new],
    )?;
    conn.execute(
        "update seen set key=substr(key,1,length(key)-length(?1)) || ?2
        where key glob 'friend-nudge:*:' || ?1",
        [old, new],
    )?;
    update_messages(conn, old, new)?;
    // The privacy schema test classifies every text column. Only identifiers
    // from that static inventory go into this statement.
    for &(table, column) in privacy::NAMED {
        if table == "friendships" && matches!(column, "a" | "b") {
            continue;
        }
        conn.execute(
            &format!("update {table} set {column}=?2 where {column}=?1"),
            [old, new],
        )?;
    }
    Ok(())
}

// In player-authored text only change explicit handles and links. Generated
// messages can also contain the sender's username as a standalone word.
fn replace_name(text: &str, old: &str, new: &str, generated: bool) -> String {
    let mut out = String::new();
    let mut start = 0;
    let part = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    for (i, _) in text.match_indices(old) {
        let before = &text[..i];
        let end = i + old.len();
        if (generated || before.ends_with('@') || before.ends_with("/conquered/"))
            && !before.ends_with(part)
            && !text[end..].starts_with(part)
        {
            out.push_str(&text[start..i]);
            out.push_str(new);
            start = end;
        }
    }
    out.push_str(&text[start..]);
    out
}

fn update_messages(conn: &Connection, old: &str, new: &str) -> rusqlite::Result<()> {
    let mut query = conn.prepare(
        "select id, sender, kind, title, body, reply_to_title, reply_to_body, note
         from notifications where sender=?1 or recipient=?1",
    )?;
    let rows = query
        .query_map([old], |row| {
            let sender: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let outgoing = sender == old;
            let generated = outgoing && !matches!(kind.as_str(), "reply" | "message");
            let field = |n: usize, auto| -> rusqlite::Result<Option<String>> {
                Ok(row
                    .get::<_, Option<String>>(n)?
                    .map(|s| replace_name(&s, old, new, auto)))
            };
            Ok((
                row.get::<_, i64>(0)?,
                field(3, outgoing)?,
                field(4, generated)?,
                field(5, !outgoing)?,
                field(6, false)?,
                field(7, false)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut update = conn.prepare("update notifications set title=?2,body=?3,reply_to_title=?4,reply_to_body=?5,note=?6 where id=?1")?;
    for (id, title, body, reply_title, reply_body, note) in rows {
        update.execute(params![id, title, body, reply_title, reply_body, note])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    // Exercise every column, even optional features absent from a small
    // account. The route test also uses the production schema and constraints.
    #[test]
    fn moves_every_named_column() -> rusqlite::Result<()> {
        let conn = Connection::open_in_memory()?;
        let mut tables = BTreeMap::<&str, Vec<&str>>::new();
        for &(table, column) in privacy::NAMED {
            tables.entry(table).or_default().push(column);
        }
        for (table, columns) in tables {
            let extra = match table {
                "accounts" => ", display text default 'ana'",
                "seen" => ", key text default 'conquest:ana:12'",
                "notifications" => {
                    ", id integer primary key autoincrement, kind text default 'message',
                    title text default 'From ana', body text default 'ana sent @ana a note',
                    reply_to_title text, reply_to_body text, note text"
                }
                _ => "",
            };
            let names = columns
                .iter()
                .map(|name| format!("{name} text default 'ana'"))
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_batch(&format!(
                "create table {table} ({names}{extra}); insert into {table} default values;"
            ))?;
        }
        conn.execute_batch(
            "update friendships set b='zzz'; insert into friendships (a,b) values ('ada','ana')",
        )?;
        rewrite(&conn, "ana", "zoe")?;
        assert!(!privacy::mentioned(&conn, "ana")?);
        let (title, body): (String, String) =
            conn.query_row("select title, body from notifications", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        assert_eq!(title, "From zoe");
        assert_eq!(body, "ana sent @zoe a note");
        for &(table, column) in privacy::NAMED {
            assert!(
                conn.prepare(&format!("select 1 from {table} where {column}='zoe'"))?
                    .exists([])?,
                "{table}.{column}"
            );
        }
        Ok(())
    }

    #[test]
    fn avoids_accidental_replacements() {
        assert_eq!(
            replace_name(
                "ana @ana banana @ana-2 /conquered/ana/4",
                "ana",
                "zoe",
                false
            ),
            "ana @zoe banana @ana-2 /conquered/zoe/4"
        );
        assert_eq!(
            replace_name("From ana, to susana", "ana", "zoe", true),
            "From zoe, to susana"
        );
    }
}
