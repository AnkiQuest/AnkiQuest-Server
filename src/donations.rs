//! Review data donations: a player's devices upload their Anki review exports, and the
//! server stores the files as they come, never opening them. Withdrawal records the
//! campaign's donor id and deletes the account's donations; the public feed lists the ids.

use crate::access;
use crate::app::{App, now_ms};
use crate::store::Error;
use crate::web_util::{bearer, hex, random_bytes, refuse, reply};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

/// The capability name for everything in this module, absent while `donations` is off.
pub(crate) const FEATURE: &str = "donations";
/// The public feed of withdrawn campaign donor ids, polled by the campaign.
pub(crate) const WITHDRAWALS_PATH: &str = "/api/campaign/withdrawals";
/// The header carrying the version of the donation disclosure the player agreed to.
const DISCLOSURE_HEADER: &str = "x-ankiquest-disclosure";
/// The header carrying the number of reviews in the export.
const REVIEWS_HEADER: &str = "x-ankiquest-reviews";
/// The donation disclosure this server takes: the version of what the prompt says is sent
/// and to whom. Any change to recipients or contents bumps it, which makes clients that
/// enrolled under an older version ask the player again.
pub(crate) const DISCLOSURE: i64 = 1;
/// The largest stored donation, like the campaign's own direct upload.
pub(crate) const MAX_BYTES: i64 = 150 * 1024 * 1024;
/// One accepted upload per device per day.
const DAY_MS: i64 = crate::game::DAY_MS;

/// The feed's name for itself, as agreed with the campaign.
const FEED_FORMAT: &str = "ankiquest-donation-withdrawals";

pub fn initialize(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "create table if not exists donations (
             id integer primary key autoincrement,
             user text not null,
             device text not null,
             reviews integer not null,
             disclosure integer not null,
             bytes integer not null,
             received_at integer not null
         );
         create index if not exists donations_of_device
             on donations (user, device, received_at);
         create table if not exists donation_withdrawals (
             campaign_id text primary key,
             withdrawn_at integer not null
         ) without rowid;",
    )?;
    Ok(())
}

/// A stored donation: what every list of them says about one file, never the file itself.
#[derive(Debug, Serialize)]
struct Donation {
    device: String,
    reviews: i64,
    disclosure: i64,
    bytes: i64,
    received_at: i64,
}

/// Whether `device` already donated in the day before `now`.
fn donated_today(conn: &Connection, user: &str, device: &str, now: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "select exists(select 1 from donations
         where user = ?1 and device = ?2 and received_at > ?3)",
        params![user, device, now - DAY_MS],
        |row| row.get(0),
    )
}

/// An upload's temporary file, removed when it goes out of use: also when the device
/// disconnects and the request ends halfway. Once renamed there is nothing left to remove.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn not_stored() -> Response {
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The donation could not be stored. Please try again.",
    )
}

fn donated_already() -> Response {
    refuse(
        StatusCode::TOO_MANY_REQUESTS,
        "This device already donated in the last day. Try again tomorrow.",
    )
}

fn of_user(conn: &Connection, user: &str) -> rusqlite::Result<Vec<Donation>> {
    conn.prepare(
        "select device, reviews, disclosure, bytes, received_at from donations
         where user = ?1 order by received_at, device",
    )?
    .query_map(params![user], |row| {
        Ok(Donation {
            device: row.get(0)?,
            reviews: row.get(1)?,
            disclosure: row.get(2)?,
            bytes: row.get(3)?,
            received_at: row.get(4)?,
        })
    })?
    .collect()
}

/// A whole-number request header, or `None` when it is missing or not a number.
fn number(headers: &HeaderMap, name: &str) -> Option<i64> {
    let value = headers.get(name)?.to_str().ok()?.trim().parse().ok()?;
    (value >= 0).then_some(value)
}

/// `PUT /api/donations/{user}/{device}`: the export of exactly the device asking, stored
/// as it comes. Its token must be the one asking, the disclosure the player agreed to
/// must be the current one, and one upload per device is accepted per day.
async fn upload(
    State(app): State<Arc<App>>,
    UrlPath((user, device)): UrlPath<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(token) = bearer(&headers) else {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "Send this device's own token to donate.",
        );
    };
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    if crate::accounts::device_id(&crate::accounts::token_hash(token)) != device {
        return refuse(
            StatusCode::FORBIDDEN,
            "That device id does not belong to this token.",
        );
    }
    let Some(disclosure) = number(&headers, DISCLOSURE_HEADER) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            &format!("Send the donation disclosure version in the {DISCLOSURE_HEADER} header."),
        );
    };
    if disclosure != DISCLOSURE {
        return refuse(
            StatusCode::BAD_REQUEST,
            &format!(
                "This server takes donations under disclosure version {DISCLOSURE} only; \
                 this upload was made under {disclosure}."
            ),
        );
    }
    let Some(reviews) = number(&headers, REVIEWS_HEADER) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            &format!("Send the number of reviews in the export in the {REVIEWS_HEADER} header."),
        );
    };
    // Asked again when it is stored, as another upload may finish meanwhile; here it saves
    // receiving a file that would be refused.
    let donated = donated_today(&app.store.lock().unwrap().conn, &user, &device, now_ms());
    match donated {
        Ok(false) => {}
        Ok(true) => return donated_already(),
        Err(error) => {
            log_error!(user: user, "reading {user}'s donations failed: {error}");
            return not_stored();
        }
    }

    let (temp, bytes) = match receive(&app.config.state_dir.join("donations"), body).await {
        Ok(received) => received,
        Err(StatusCode::BAD_REQUEST) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "The upload could not be read. Please try again.",
            );
        }
        Err(StatusCode::PAYLOAD_TOO_LARGE) => {
            return refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("Donations are limited to {} MB.", MAX_BYTES / 1024 / 1024),
            );
        }
        Err(_) => return not_stored(),
    };
    let donation = Donation {
        device,
        reviews,
        disclosure,
        bytes,
        received_at: now_ms(),
    };
    let owner = user.clone();
    match crate::app::spawn_blocking(move || commit(&app, &user, &headers, &donation, &temp)).await
    {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            log_error!(user: owner, "storing {owner}'s donation failed: {error}");
            not_stored()
        }
        Err(_) => not_stored(),
    }
}

/// Streams `body` to a temporary file in `dir`, counted as it comes: 150 MB never sits in
/// memory, and the store stays free meanwhile. The file and its size, or the status to refuse with.
async fn receive(dir: &Path, body: Body) -> Result<(Temp, i64), StatusCode> {
    let failed = |error: std::io::Error| {
        log_error!("donations: cannot write an upload: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    std::fs::create_dir_all(dir).map_err(failed)?;
    let random = random_bytes("upload randomness unavailable")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let temp = Temp(dir.join(format!(".tmp-{}", hex(&random))));
    let mut file = tokio::fs::File::create(&temp.0).await.map_err(failed)?;
    let mut bytes = 0i64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        bytes += chunk.len() as i64;
        if bytes > MAX_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        file.write_all(&chunk).await.map_err(failed)?;
    }
    // Only a flush reports the last write's error.
    file.flush().await.map_err(failed)?;
    file.sync_all().await.map_err(failed)?;
    Ok((temp, bytes))
}

/// Moves the received file into place and records it, replacing the device's donations with
/// no more reviews. One with more stays: after a reinstall or a restored backup it has
/// reviews the new one lacks. The sign-in is checked again, as it may have ended while the
/// file came in.
fn commit(
    app: &App,
    user: &str,
    headers: &HeaderMap,
    donation: &Donation,
    temp: &Temp,
) -> Result<Response, Error> {
    let files = app.config.state_dir.join("donations").join(user);
    let mut store = app.store.lock().unwrap();
    if !access::authorized(app, user, headers) {
        return Ok(refuse(StatusCode::UNAUTHORIZED, "Sign in first."));
    }
    ensure_rename_reconciled(&app.config.state_dir, user)?;
    let transaction = store.conn.transaction()?;
    if donated_today(&transaction, user, &donation.device, donation.received_at)? {
        return Ok(donated_already());
    }
    let replaced: Vec<i64> = transaction
        .prepare(
            "delete from donations where user = ?1 and device = ?2 and reviews <= ?3 returning id",
        )?
        .query_map(params![user, donation.device, donation.reviews], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    transaction.execute(
        "insert into donations (user, device, reviews, disclosure, bytes, received_at)
         values (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            user,
            donation.device,
            donation.reviews,
            donation.disclosure,
            donation.bytes,
            donation.received_at
        ],
    )?;
    std::fs::create_dir_all(&files)?;
    let file = files.join(transaction.last_insert_rowid().to_string());
    std::fs::rename(&temp.0, &file)?;
    if let Err(error) = transaction.commit() {
        let _ = std::fs::remove_file(&file);
        return Err(error.into());
    }
    for id in replaced {
        let _ = std::fs::remove_file(files.join(id.to_string()));
    }
    Ok(reply(
        StatusCode::OK,
        serde_json::json!({ "donation": donation }),
    ))
}

/// `GET /api/donations/{user}`: what is stored of the player's donations, never the files.
async fn list(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    match of_user(&app.store.lock().unwrap().conn, &user) {
        Ok(donations) => reply(
            StatusCode::OK,
            serde_json::json!({ "donations": donations }),
        ),
        Err(error) => {
            log_error!(user: user, "reading {user}'s donations failed: {error}");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The donations could not be read. Please try again.",
            )
        }
    }
}

/// The body of a withdrawal: the campaign's donor id as the app shows it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Withdrawal {
    campaign_id: String,
}

/// `PUT /api/donations/{user}/withdrawal`: records the campaign's donor id as withdrawn
/// and deletes every donation of the account. Repeating it changes nothing.
async fn withdraw(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if bearer(&headers).is_none() {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "Send the device token to withdraw your donations.",
        );
    }
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    let Ok(request) = serde_json::from_slice::<Withdrawal>(&body) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send the campaign id to withdraw your donations.",
        );
    };
    if !valid_campaign_id(&request.campaign_id) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send the campaign id as the app shows it, a lower-case UUID.",
        );
    }
    let owner = user.clone();
    match crate::app::spawn_blocking(move || withdraw_all(&app, &user, &request.campaign_id)).await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => {
            log_error!(user: owner, "withdrawing {owner}'s donations failed: {error}");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The withdrawal could not be recorded. Please try again.",
            )
        }
        Err(_) => refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The withdrawal could not be recorded. Please try again.",
        ),
    }
}

/// A lower-case UUIDv4, as the campaign's donor ids are written.
fn valid_campaign_id(id: &str) -> bool {
    let lower_hex = |slice: &[u8]| {
        slice
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    };
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && lower_hex(&bytes[..8])
        && lower_hex(&bytes[9..13])
        && lower_hex(&bytes[14..18])
        && lower_hex(&bytes[19..23])
        && lower_hex(&bytes[24..])
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8'..=b'9' | b'a'..=b'b')
}

/// Deletes the account's donation files first, then records the withdrawal, so a half-done
/// withdrawal leaves files deleted rather than a withdrawal without deletion. The store is
/// held throughout, so no upload is stored in between.
fn withdraw_all(app: &App, user: &str, campaign_id: &str) -> Result<(), Error> {
    let mut store = app.store.lock().unwrap();
    forget_files(&app.config.state_dir, user)?;
    let transaction = store.conn.transaction()?;
    transaction.execute(
        "insert or ignore into donation_withdrawals (campaign_id, withdrawn_at) values (?1, ?2)",
        params![campaign_id, now_ms()],
    )?;
    transaction.execute("delete from donations where user = ?1", [user])?;
    transaction.commit()?;
    Ok(())
}

// One store lock serializes donation moves. Install the journal before the move and
// leave it until the SQLite rename decision is durable. A temporary journal is
// harmless: the directory cannot have moved before the final journal was installed.
const RENAME_JOURNAL: &str = ".rename-in-progress.json";
const RENAME_TEMP: &str = ".rename-in-progress.tmp";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RenameJournal {
    old: String,
    new: String,
}

fn path_exists(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn directory_exists(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(std::io::Error::other("unexpected donation directory entry")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> std::io::Result<()> {
    // The production server runs on Unix. Other hosts still get the atomic rename
    // and process-crash recovery, without directory fsync durability.
    Ok(())
}

fn read_journal(base: &Path) -> std::io::Result<Option<RenameJournal>> {
    let path = base.join(RENAME_JOURNAL);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > 1024 {
        return Err(std::io::Error::other("invalid donation rename journal"));
    }
    let journal: RenameJournal =
        serde_json::from_slice(&std::fs::read(path)?).map_err(std::io::Error::other)?;
    if !crate::accounts::valid_username(&journal.old)
        || !crate::accounts::valid_username(&journal.new)
        || journal.old == journal.new
    {
        return Err(std::io::Error::other("invalid donation rename usernames"));
    }
    Ok(Some(journal))
}

fn install_journal(base: &Path, old: &str, new: &str) -> std::io::Result<()> {
    let path = base.join(RENAME_TEMP);
    let file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let temp = Temp(path);
    let written = serde_json::to_writer(
        &file,
        &RenameJournal {
            old: old.into(),
            new: new.into(),
        },
    )
    .map_err(std::io::Error::other)
    .and_then(|()| file.sync_all());
    drop(file);
    written?;
    std::fs::rename(&temp.0, base.join(RENAME_JOURNAL))?;
    sync_directory(base)
}

fn clear_journal(base: &Path) -> std::io::Result<()> {
    std::fs::remove_file(base.join(RENAME_JOURNAL))?;
    sync_directory(base)
}

/// Refuse writes/deletion for either affected name if a failed move still needs
/// recovery. Unrelated accounts do not have to stop donating.
pub(crate) fn ensure_rename_reconciled(state_dir: &Path, user: &str) -> std::io::Result<()> {
    if let Some(journal) = read_journal(&state_dir.join("donations"))?
        && (journal.old == user || journal.new == user)
    {
        return Err(std::io::Error::other(
            "donation rename recovery is required",
        ));
    }
    Ok(())
}

/// Recover solely on service startup, before accepting requests. The permanent
/// retired-name digest is written in the same SQL transaction as the account
/// rename, and survives later account deletion, so it is the durable decision.
pub(crate) fn recover_rename(state_dir: &Path, conn: &Connection) -> Result<(), Error> {
    let base = state_dir.join("donations");
    if let Some(journal) = read_journal(&base)? {
        let committed = crate::accounts::username_retired(conn, &journal.old)?;
        let (expected, other) = if committed {
            (base.join(&journal.new), base.join(&journal.old))
        } else {
            (base.join(&journal.old), base.join(&journal.new))
        };
        match (directory_exists(&expected)?, directory_exists(&other)?) {
            (true, false) => {}
            (false, true) => std::fs::rename(&other, &expected)?,
            _ => return Err("donation rename recovery found ambiguous directories".into()),
        }
        sync_directory(&base)?;
        clear_journal(&base)?;
    }
    // A crash before publishing the marker cannot have moved a directory.
    let temp = base.join(RENAME_TEMP);
    if path_exists(&temp)? {
        if !std::fs::symlink_metadata(&temp)?.is_file() {
            return Err("invalid temporary donation rename journal".into());
        }
        std::fs::remove_file(temp)?;
        sync_directory(&base)?;
    }
    Ok(())
}

/// Until the SQL transaction commits, dropping this guard restores the previous
/// directory name. If rollback fails the journal remains for safe startup recovery.
pub(crate) struct RenamedFiles {
    base: PathBuf,
    from: PathBuf,
    to: PathBuf,
    keep: bool,
}

impl RenamedFiles {
    pub(crate) fn keep(mut self) {
        self.keep = true;
        if let Err(error) = clear_journal(&self.base) {
            log_error!("donations: clearing the committed rename journal failed: {error}");
        }
    }

    fn rollback(&self) -> std::io::Result<()> {
        if directory_exists(&self.from)? || !directory_exists(&self.to)? {
            return Err(std::io::Error::other(
                "ambiguous donation directory rollback",
            ));
        }
        std::fs::rename(&self.to, &self.from)?;
        sync_directory(&self.base)?;
        clear_journal(&self.base)
    }
}

impl Drop for RenamedFiles {
    fn drop(&mut self) {
        if !self.keep
            && let Err(error) = self.rollback()
        {
            log_error!("donations: restoring the donation directory after rename failed: {error}");
        }
    }
}

pub(crate) fn user_files_exist(state_dir: &Path, user: &str) -> std::io::Result<bool> {
    path_exists(&state_dir.join("donations").join(user))
}

pub(crate) fn rename_files(
    state_dir: &Path,
    old: &str,
    new: &str,
) -> std::io::Result<Option<RenamedFiles>> {
    if !crate::accounts::valid_username(old) || !crate::accounts::valid_username(new) || old == new
    {
        return Err(std::io::Error::other("invalid donation rename usernames"));
    }
    let base = state_dir.join("donations");
    if read_journal(&base)?.is_some() || path_exists(&base.join(RENAME_TEMP))? {
        return Err(std::io::Error::other(
            "donation rename recovery is required",
        ));
    }
    let from = base.join(old);
    let to = base.join(new);
    if path_exists(&to)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "The donation directory already exists.",
        ));
    }
    if !directory_exists(&from)? {
        return Ok(None);
    }
    install_journal(&base, old, new)?;
    // If moving fails, leave the journal: startup will check both paths rather
    // than guessing whether the filesystem applied the move.
    std::fs::rename(&from, &to)?;
    let moved = RenamedFiles {
        base,
        from,
        to,
        keep: false,
    };
    sync_directory(&moved.base)?;
    Ok(Some(moved))
}

/// Removes every donation file of `user`; the rows go with `privacy::forget`.
/// Nothing is stored under a name the account no longer has a row for.
pub(crate) fn forget_files(state_dir: &Path, user: &str) -> Result<(), std::io::Error> {
    ensure_rename_reconciled(state_dir, user)?;
    match std::fs::remove_dir_all(state_dir.join("donations").join(user)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn withdrawn(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("select campaign_id from donation_withdrawals order by campaign_id")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// `GET /api/campaign/withdrawals`: the withdrawn donor ids, only the ids, for the
/// campaign's poll. They stay listed after the account is gone.
async fn feed(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let ids = match withdrawn(&app.store.lock().unwrap().conn) {
        Ok(ids) => ids,
        Err(error) => {
            log_error!("donations: reading the withdrawals failed: {error}");
            return refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The withdrawals could not be read.",
            );
        }
    };
    let body = serde_json::json!({ "format": FEED_FORMAT, "withdrawn": ids, "files": [] });
    let etag = format!(
        "\"{}\"",
        hex(&Sha256::digest(serde_json::to_vec(&body).unwrap()))
    );
    let caching = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, "max-age=300".to_string()),
    ];
    // A poller that still holds this etag, or any etag at all, gets an empty 304.
    let unchanged = headers.get(header::IF_NONE_MATCH).is_some_and(|given| {
        given.to_str().is_ok_and(|given| {
            let weak = format!("W/{etag}");
            given.split(',').any(|tag| {
                let tag = tag.trim();
                tag == "*" || tag == etag || tag == weak
            })
        })
    });
    if unchanged {
        return (caching, StatusCode::NOT_MODIFIED).into_response();
    }
    (caching, Json(body)).into_response()
}

/// The privacy page's donation item: what is stored, why, and how to withdraw.
pub fn privacy_section(language: &str) -> String {
    let t = |text: &str| crate::i18n::text(text, language);
    format!(
        "<li><strong>{}</strong>: {} {} {}</li>",
        t("Donated review data"),
        t(
            "If you turn on donating your review data, each device you enrol uploads a \
           copy of your Anki review export to this server. It holds your review history \
           and scheduling data, never the content of your cards."
        ),
        t(
            "For each file we store the device it came from, its size, when it arrived, the \
           version of the donation disclosure you agreed to and the number of reviews it \
           contains. We use your donation to improve review scheduling, and publish its review \
           history and scheduling data under the AGPL, never with your account name."
        ),
        t(
            "You can withdraw your donation at any time in the app's settings, which deletes \
           every copy of it on this server. Copies already published elsewhere cannot be \
           recalled."
        )
    )
}

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/donations/{user}/{device}", put(upload))
        .route("/api/donations/{user}", get(list))
        .route(
            "/api/donations/{user}/withdrawal",
            put(withdraw).layer(DefaultBodyLimit::max(4096)),
        )
        .route(WITHDRAWALS_PATH, get(feed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FixedClock, STUDY_TIME, call, cleanup, fixture, json_response};
    use std::convert::Infallible;

    /// A server with donations on: cerro and hill with configured tokens, open registration.
    fn donation_server() -> (Arc<App>, PathBuf) {
        crate::test_support::app_with(serde_json::json!({
            "registration": true,
            "donations": true,
            "configured_tokens": "enabled",
            "users": {
                "cerro": {"token": "cerro-secret"},
                "hill": {"token": "hill-secret"}
            }
        }))
    }

    /// The public device id of a token, as `/api/devices` shows it.
    fn device_of(token: &str) -> String {
        crate::accounts::device_id(&crate::accounts::token_hash(token))
    }

    /// The disclosure and review count every upload carries.
    const HEADERS: [(&str, &str); 2] = [
        ("x-ankiquest-disclosure", "1"),
        ("x-ankiquest-reviews", "7"),
    ];

    /// `PUT`s `body` as `device`'s donation, and the answer.
    async fn donate(
        app: &Arc<App>,
        user: &str,
        token: &str,
        device: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> (StatusCode, serde_json::Value) {
        let mut request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/api/donations/{user}/{device}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/octet-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        json_response(
            crate::test_support::route(app, request.body(Body::from(body.to_vec())).unwrap()).await,
        )
        .await
    }

    /// The stored donation files of `user`, their contents by file name.
    fn files(app: &Arc<App>, user: &str) -> Vec<(String, Vec<u8>)> {
        std::fs::read_dir(app.config.state_dir.join("donations").join(user))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(path).unwrap(),
                )
            })
            .collect()
    }

    /// The `/privacy` page, which `json_response` cannot carry as HTML.
    async fn privacy_page(app: &Arc<App>, language: &str) -> String {
        let response = crate::test_support::route(
            app,
            axum::http::Request::get("/privacy")
                .header("accept-language", language)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        String::from_utf8(
            axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn while_off_every_route_answers_404_and_the_capability_is_absent() {
        let (app, path) = fixture();
        let device = device_of("cerro-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/cerro/withdrawal",
            "cerro-secret",
            serde_json::json!({"campaign_id": "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, feed) = json_response(
            crate::test_support::route(
                &app,
                axum::http::Request::get(WITHDRAWALS_PATH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(feed.is_null());
        let (status, capabilities) = call(
            &app,
            "GET",
            crate::capabilities::PATH,
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !capabilities["features"].to_string().contains(FEATURE),
            "the capability is absent while donations are off"
        );
        assert!(
            !privacy_page(&app, "en")
                .await
                .contains("Donated review data"),
            "the privacy page says nothing about donations while they are off"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_donation_is_stored_as_it_comes_listed_and_downloaded() {
        let _clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        let (status, answer) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"an export as it comes",
            &HEADERS,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let stored = answer["donation"].clone();
        assert_eq!(stored["device"], device);
        assert_eq!(stored["bytes"], 21);
        assert_eq!(stored["reviews"], 7);
        assert_eq!(stored["disclosure"], 1);
        assert_eq!(stored["received_at"], STUDY_TIME);

        // The file holds the bytes as they came, named by its row.
        let files = files(&app, "cerro");
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].1, b"an export as it comes");

        let (status, list) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["donations"][0], stored, "the list says what is stored");

        // The data download lists the donation, without the file.
        let (status, download) = call(
            &app,
            "GET",
            "/api/export/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(download["donations"][0]["device"], device);
        assert!(!download.to_string().contains("an export as it comes"));

        let page = privacy_page(&app, "en").await;
        assert!(
            page.contains("Donated review data"),
            "the privacy page names it"
        );
        assert!(!page.contains("{{"), "every placeholder is filled");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_wrong_version_token_or_device_is_refused_and_stores_nothing() {
        let (app, path) = donation_server();
        let cerro = device_of("cerro-secret");
        let hill = device_of("hill-secret");
        // Only the current disclosure is taken; the error names the version.
        for version in ["2", "0"] {
            let (status, answer) = donate(
                &app,
                "cerro",
                "cerro-secret",
                &cerro,
                b"export",
                &[
                    ("x-ankiquest-disclosure", version),
                    ("x-ankiquest-reviews", "7"),
                ],
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{version}");
            assert!(
                answer["error"]
                    .as_str()
                    .unwrap()
                    .contains(&DISCLOSURE.to_string()),
                "the error names the current version: {answer}"
            );
        }
        // Missing or unusable headers are refused.
        for headers in [
            &[][..],
            &[("x-ankiquest-disclosure", "1")][..],
            &[
                ("x-ankiquest-disclosure", "1"),
                ("x-ankiquest-reviews", "many"),
            ][..],
        ] {
            let (status, _) =
                donate(&app, "cerro", "cerro-secret", &cerro, b"export", headers).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{headers:?}");
        }
        // Another player's token, another device's id, and no token at all.
        let (status, _) = donate(&app, "cerro", "hill-secret", &cerro, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &hill, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = donate(&app, "cerro", "wrong-token", &cerro, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "hill-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (_, list) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(
            list["donations"].as_array().unwrap().len(),
            0,
            "nothing was stored"
        );
        assert!(!app.config.state_dir.join("donations").exists());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_upload_over_the_limit_is_refused_and_leaves_nothing() {
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        // One reused kilobyte, sent more times than the limit holds, so no 150 MB is built.
        let too_much = Body::from_stream(futures_util::stream::iter(
            (0..=MAX_BYTES / 1024).map(|_| Ok::<_, Infallible>(Bytes::from_static(&[0; 1024]))),
        ));
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/api/donations/cerro/{device}"))
            .header("authorization", "Bearer cerro-secret")
            .header("x-ankiquest-disclosure", "1")
            .header("x-ankiquest-reviews", "1")
            .body(too_much)
            .unwrap();
        let (status, answer) = json_response(crate::test_support::route(&app, request).await).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            answer["error"].as_str().unwrap().contains("150 MB"),
            "the error names the limit: {answer}"
        );
        let left: Vec<_> = std::fs::read_dir(app.config.state_dir.join("donations"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert!(left.is_empty(), "a refused upload leaves nothing: {left:?}");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_upload_cut_off_halfway_leaves_nothing() {
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        let halfway = futures_util::stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"ex"))])
            .chain(futures_util::stream::pending());
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/api/donations/cerro/{device}"))
            .header("authorization", "Bearer cerro-secret")
            .header("x-ankiquest-disclosure", "1")
            .header("x-ankiquest-reviews", "1")
            .body(Body::from_stream(halfway))
            .unwrap();
        let upload = crate::test_support::route(&app, request);
        let cut_off = tokio::time::timeout(std::time::Duration::from_millis(200), upload).await;
        assert!(cut_off.is_err(), "the upload was still running");
        let dir = app.config.state_dir.join("donations");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn one_upload_per_device_is_accepted_per_day() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let cerro = device_of("cerro-secret");
        let hill = device_of("hill-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &cerro, b"first", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let (status, answer) =
            donate(&app, "cerro", "cerro-secret", &cerro, b"second", &HEADERS).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
        // Another player's device still uploads today.
        let (status, _) = donate(&app, "hill", "hill-secret", &hill, b"hill's", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        clock.set(STUDY_TIME + 25 * 3_600_000);
        let (status, _) =
            donate(&app, "cerro", "cerro-secret", &cerro, b"next day", &HEADERS).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a day later the device uploads again"
        );
        let (_, list) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(
            list["donations"].as_array().unwrap().len(),
            1,
            "the new file replaced the old one"
        );
        assert_eq!(files(&app, "cerro").len(), 1);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_smaller_reupload_keeps_both_and_a_larger_one_replaces_them() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        let upload = |reviews: &str, body: &'static [u8]| {
            let app = app.clone();
            let device = device.clone();
            let reviews = reviews.to_string();
            async move {
                donate(
                    &app,
                    "cerro",
                    "cerro-secret",
                    &device,
                    body,
                    &[
                        ("x-ankiquest-disclosure", "1"),
                        ("x-ankiquest-reviews", &reviews),
                    ],
                )
                .await
            }
        };
        let (status, _) = upload("100", b"full export").await;
        assert_eq!(status, StatusCode::OK);
        clock.set(STUDY_TIME + 25 * 3_600_000);
        let (status, _) = upload("50", b"restored backup").await;
        assert_eq!(status, StatusCode::OK, "a smaller export still arrives");
        let (_, list) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(
            list["donations"].as_array().unwrap().len(),
            2,
            "both are kept"
        );
        assert_eq!(files(&app, "cerro").len(), 2, "reviews must not be lost");
        clock.set(STUDY_TIME + 50 * 3_600_000);
        let (status, _) = upload("60", b"restored backup, studied on").await;
        assert_eq!(status, StatusCode::OK);
        let mut kept: Vec<_> = files(&app, "cerro").into_iter().map(|(_, b)| b).collect();
        kept.sort();
        assert_eq!(
            kept,
            [&b"full export"[..], b"restored backup, studied on"],
            "only the fuller donation stays beside the newest"
        );
        clock.set(STUDY_TIME + 75 * 3_600_000);
        let (status, _) = upload("120", b"newer full export").await;
        assert_eq!(status, StatusCode::OK);
        let (_, list) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(
            list["donations"].as_array().unwrap().len(),
            1,
            "a larger export replaces both"
        );
        let files = files(&app, "cerro");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].1, b"newer full export");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_withdrawal_deletes_every_donation_and_repeating_it_changes_nothing() {
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        donate(&app, "cerro", "cerro-secret", &device, b"export", &HEADERS).await;
        for bad in [
            "not a uuid",
            "d4519c4e-8c1a-5d3b-9f2e-1a2b3c4d5e6f",
            "d4519c4e8c1a4d3b9f2e1a2b3c4d5e6f",
            "D4519C4E-8C1A-4D3B-9F2E-1A2B3C4D5E6F",
        ] {
            let (status, _) = call(
                &app,
                "PUT",
                "/api/donations/cerro/withdrawal",
                "cerro-secret",
                serde_json::json!({"campaign_id": bad}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let id = "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f";
        let withdraw = || {
            let app = app.clone();
            let id = id.to_string();
            async move {
                call(
                    &app,
                    "PUT",
                    "/api/donations/cerro/withdrawal",
                    "cerro-secret",
                    serde_json::json!({"campaign_id": id}),
                )
                .await
            }
        };
        let (status, answer) = withdraw().await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
        assert!(
            !app.config
                .state_dir
                .join("donations")
                .join("cerro")
                .exists(),
            "the files are gone"
        );
        let (_, list) = call(
            &app,
            "GET",
            "/api/donations/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(list["donations"].as_array().unwrap().len(), 0);
        let (status, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(feed["withdrawn"], serde_json::json!([id]));
        assert_eq!(feed["files"], serde_json::json!([]));
        // Repeating the withdrawal changes nothing.
        let (status, _) = withdraw().await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(feed["withdrawn"], serde_json::json!([id]));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn renaming_an_account_keeps_donation_files_with_the_rows() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let original = files(&app, "ana");
        let flat = app.config.state_dir.join("donations").join(&original[0].0);
        assert_eq!(std::fs::read(flat).unwrap(), b"export");
        // A dropped filesystem move (for example after a failed SQL commit)
        // restores the original directory before a later retry.
        let moved = rename_files(&app.config.state_dir, "ana", "zoe")
            .unwrap()
            .unwrap();
        assert_eq!(files(&app, "zoe"), original);
        let marker = app
            .config
            .state_dir
            .join("donations")
            .join(".rename-in-progress.json");
        assert!(marker.is_file(), "the move must have a recoverable journal");
        drop(moved);
        assert!(!marker.exists(), "a successful rollback clears the journal");
        assert_eq!(files(&app, "ana"), original);
        assert!(!app.config.state_dir.join("donations").join("zoe").exists());
        let (status, saved) = call(
            &app,
            "POST",
            "/api/username/ana",
            &ana,
            serde_json::json!({"user": "zoe", "password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["user"], "zoe");
        let dir = app.config.state_dir.join("donations");
        assert!(!dir.join("ana").exists());
        assert_eq!(files(&app, "zoe"), original);
        let (status, listed) = call(
            &app,
            "GET",
            "/api/donations/zoe",
            &ana,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["donations"].as_array().unwrap().len(), 1);
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/zoe",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!dir.join("ana").exists());
        assert!(!dir.join("zoe").exists());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn rename_journal_recovers_before_and_after_the_database_commit() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let base = app.config.state_dir.join("donations");
        let original = files(&app, "ana");
        let recover = || {
            recover_rename(&app.config.state_dir, &app.store.lock().unwrap().conn).unwrap();
        };

        // Crash while writing a temporary journal: no move occurred.
        std::fs::write(base.join(RENAME_TEMP), b"partial journal").unwrap();
        recover();
        assert!(!base.join(RENAME_TEMP).exists());
        assert_eq!(files(&app, "ana"), original);
        // Crash after the journal became durable, but before moving the folder.
        install_journal(&base, "ana", "zoe").unwrap();
        recover();
        assert!(!base.join(RENAME_JOURNAL).exists());
        assert_eq!(files(&app, "ana"), original);

        // Simulate process death after the directory move, before SQL committed.
        let moved = rename_files(&app.config.state_dir, "ana", "zoe")
            .unwrap()
            .unwrap();
        std::mem::forget(moved);
        assert!(ensure_rename_reconciled(&app.config.state_dir, "ana").is_err());
        assert!(forget_files(&app.config.state_dir, "zoe").is_err());
        assert_eq!(files(&app, "zoe"), original);
        recover();
        assert_eq!(files(&app, "ana"), original);
        assert!(!base.join("zoe").exists());
        assert!(!base.join(RENAME_JOURNAL).exists());

        // The real rename commits the old-name reservation. Simulate a journal
        // surviving that commit with the directory on either side of the move.
        let (status, _) = call(
            &app,
            "POST",
            "/api/username/ana",
            &ana,
            serde_json::json!({"user": "zoe", "password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        install_journal(&base, "ana", "zoe").unwrap();
        recover();
        assert_eq!(files(&app, "zoe"), original);
        std::fs::rename(base.join("zoe"), base.join("ana")).unwrap();
        install_journal(&base, "ana", "zoe").unwrap();
        recover();
        assert_eq!(files(&app, "zoe"), original);
        assert!(!base.join("ana").exists());
        assert!(!base.join(RENAME_JOURNAL).exists());
        assert!(ensure_rename_reconciled(&app.config.state_dir, "zoe").is_ok());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn ambiguous_recovery_never_overwrites_or_deletes_either_directory() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let base = app.config.state_dir.join("donations");
        let original = files(&app, "ana");
        install_journal(&base, "ana", "zoe").unwrap();
        std::fs::create_dir(base.join("zoe")).unwrap();
        std::fs::write(base.join("zoe").join("unrelated"), b"keep").unwrap();
        assert!(recover_rename(&app.config.state_dir, &app.store.lock().unwrap().conn).is_err());
        assert!(base.join(RENAME_JOURNAL).exists());
        assert_eq!(files(&app, "ana"), original);
        assert_eq!(
            std::fs::read(base.join("zoe").join("unrelated")).unwrap(),
            b"keep"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn rename_refuses_to_adopt_an_existing_donation_directory() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let original = files(&app, "ana");
        let dir = app.config.state_dir.join("donations").join("zoe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("orphan"), b"unrelated").unwrap();
        let (status, _) = call(
            &app,
            "POST",
            "/api/username/ana",
            &ana,
            serde_json::json!({"user": "zoe", "password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(files(&app, "ana"), original);
        assert_eq!(
            std::fs::read(dir.join("orphan")).unwrap(),
            b"unrelated".to_vec()
        );
        assert_eq!(app.accounts.token_owner(&ana).as_deref(), Some("ana"));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn signing_a_device_out_deletes_nothing() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &app,
            "POST",
            "/api/devices/ana",
            &ana,
            serde_json::json!({"action": "sign_out", "id": device}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // The signed-out token no longer donates, and the donation stays.
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (_, again) = call(
            &app,
            "POST",
            "/api/accounts/tokens",
            "",
            serde_json::json!({"user": "ana", "password": "long enough pw", "device": "Pixel"}),
        )
        .await;
        let fresh = again["token"].as_str().unwrap().to_string();
        let (_, list) = call(
            &app,
            "GET",
            "/api/donations/ana",
            &fresh,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(
            list["donations"].as_array().unwrap().len(),
            1,
            "the donation stays"
        );
        assert_eq!(list["donations"][0]["device"], device);
        assert_eq!(files(&app, "ana").len(), 1);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn deleting_the_account_deletes_its_donations_and_the_withdrawal_stays_listed() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        let id = "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f";
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/ana/withdrawal",
            &ana,
            serde_json::json!({"campaign_id": id}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/ana",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            !app.config.state_dir.join("donations").join("ana").exists(),
            "the files are gone with the account"
        );
        let (_, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(
            feed["withdrawn"],
            serde_json::json!([id]),
            "the id stays listed"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_feed_answers_304_for_a_matching_etag_and_changes_when_a_withdrawal_arrives() {
        let (app, path) = donation_server();
        let feed = |if_none_match: Option<&str>| {
            let app = app.clone();
            let tag = if_none_match.map(String::from);
            async move {
                let mut request = axum::http::Request::builder()
                    .method("GET")
                    .uri(WITHDRAWALS_PATH);
                if let Some(tag) = tag {
                    request = request.header("if-none-match", tag);
                }
                let response =
                    crate::test_support::route(&app, request.body(Body::empty()).unwrap()).await;
                let status = response.status();
                let etag = response
                    .headers()
                    .get(header::ETAG)
                    .and_then(|tag| tag.to_str().ok())
                    .map(String::from);
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                    .await
                    .unwrap()
                    .to_vec();
                (status, etag, bytes)
            }
        };
        let (status, etag, body) = feed(None).await;
        assert_eq!(status, StatusCode::OK);
        let document: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(document["format"], FEED_FORMAT);
        assert_eq!(document["files"], serde_json::json!([]));
        assert_eq!(document["withdrawn"], serde_json::json!([]));
        let etag = etag.expect("the feed names an etag");

        let (status, _, body) = feed(Some(&etag)).await;
        assert_eq!(
            status,
            StatusCode::NOT_MODIFIED,
            "a matching etag answers 304"
        );
        assert!(body.is_empty());
        let (status, _, _) = feed(Some(&format!("W/{etag}"))).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "a weak etag matches too");
        let (status, _, _) = feed(Some("\"stale\"")).await;
        assert_eq!(status, StatusCode::OK, "another etag does not");

        // A new withdrawal changes the feed, so the old etag answers 200 again.
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/cerro/withdrawal",
            "cerro-secret",
            serde_json::json!({"campaign_id": "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _, _) = feed(Some(&etag)).await;
        assert_eq!(status, StatusCode::OK, "a changed feed has a new etag");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_privacy_page_translates_the_donation_notice() {
        let (app, path) = donation_server();
        let english = privacy_page(&app, "en").await;
        assert!(english.contains("Donated review data"));
        for (language, translated) in [
            ("de", "Gespendete Wiederholungsdaten"),
            ("es", "Datos de repaso donados"),
            ("fr", "Données de révisions offertes"),
            ("pt", "Dados de revisões doados"),
        ] {
            let page = privacy_page(&app, language).await;
            assert!(page.contains(translated), "{language}: {page}");
            assert!(
                !page.contains("Donated review data"),
                "{language} leaves the English heading behind"
            );
        }
        cleanup(app, path);
    }
}
