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

    let (temp, bytes) = match receive(&app, body).await {
        Ok(received) => received,
        Err(StatusCode::BAD_REQUEST) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "The upload could not be read. Please try again.",
            );
        }
        Err(StatusCode::INSUFFICIENT_STORAGE) => {
            return refuse(
                StatusCode::INSUFFICIENT_STORAGE,
                "The donation storage limit has been reached. Please try again later.",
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

/// Count all files, including uncommitted uploads and old files without database rows.
fn storage_bytes(dir: &Path) -> std::io::Result<u64> {
    use std::io::{Error, ErrorKind};
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "donation storage is not a directory",
        ));
    }
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            // A disconnected upload may have dropped its temporary file.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "unexpected donation storage entry",
            ));
        }
        bytes = bytes.saturating_add(metadata.len());
    }
    Ok(bytes)
}

/// Reserve the entire per-upload maximum under the same lock as committing and deleting
/// donations. The reservation is the logical size of the temporary file, so even a
/// second process crash leaving an orphan is counted at the next upload.
fn reserve_upload(app: &App) -> Result<(Temp, std::fs::File), StatusCode> {
    let dir = app.config.state_dir.join("donations");
    let failed = |error: std::io::Error| {
        log_error!("donations: cannot reserve storage: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    let _store = app.store.lock().unwrap();
    std::fs::create_dir_all(&dir).map_err(failed)?;
    let used = storage_bytes(&dir).map_err(failed)?;
    if used.saturating_add(MAX_BYTES as u64) > app.config.donation_storage_limit_bytes {
        return Err(StatusCode::INSUFFICIENT_STORAGE);
    }
    let random = random_bytes("upload randomness unavailable")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = dir.join(format!(".tmp-{}", hex(&random)));
    let file = std::fs::File::options()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(failed)?;
    let temp = Temp(path);
    if let Err(error) = file.set_len(MAX_BYTES as u64) {
        drop(file);
        return Err(failed(error));
    }
    Ok((temp, file))
}

/// Streams the body into its reserved temporary file; the full upload never sits in
/// memory. A short upload releases the unused capacity before commit.
async fn receive(app: &App, body: Body) -> Result<(Temp, i64), StatusCode> {
    let failed = |error: std::io::Error| {
        log_error!("donations: cannot write an upload: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    let (temp, file) = reserve_upload(app)?;
    let mut file = tokio::fs::File::from_std(file);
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
    file.set_len(bytes as u64).await.map_err(failed)?;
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
    let files = app.config.state_dir.join("donations");
    let mut store = app.store.lock().unwrap();
    if !access::authorized(app, user, headers) {
        return Ok(refuse(StatusCode::UNAUTHORIZED, "Sign in first."));
    }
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
    let file = files.join(transaction.last_insert_rowid().to_string());
    // A rolled-back insert can reuse its ID, so replace any orphan at that path.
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
    let transaction = store.conn.transaction()?;
    forget_files(&transaction, &app.config.state_dir, user)?;
    transaction.execute(
        "insert or ignore into donation_withdrawals (campaign_id, withdrawn_at) values (?1, ?2)",
        params![campaign_id, now_ms()],
    )?;
    transaction.execute("delete from donations where user = ?1", [user])?;
    transaction.commit()?;
    Ok(())
}

fn file_ids(conn: &Connection, user: &str) -> rusqlite::Result<Vec<i64>> {
    conn.prepare("select id from donations where user = ?1 order by id")?
        .query_map([user], |row| row.get(0))?
        .collect()
}

/// Removes every donation file named by the account's rows, before those rows are
/// deleted. A missing file is harmless when retrying a partially completed removal.
pub(crate) fn forget_files(conn: &Connection, state_dir: &Path, user: &str) -> Result<(), Error> {
    let dir = state_dir.join("donations");
    for id in file_ids(conn, user)? {
        match std::fs::remove_file(dir.join(id.to_string())) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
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
        donation_server_with_limit(10 * 1024 * 1024 * 1024)
    }

    fn donation_server_with_limit(limit: u64) -> (Arc<App>, PathBuf) {
        crate::test_support::app_with(serde_json::json!({
            "registration": true,
            "donations": true,
            "donation_storage_limit_bytes": limit,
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
        let ids = file_ids(&app.store.lock().unwrap().conn, user).unwrap();
        let dir = app.config.state_dir.join("donations");
        ids.into_iter()
            .map(|id| {
                let name = id.to_string();
                let content = std::fs::read(dir.join(&name)).unwrap();
                (name, content)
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
    async fn quota_counts_other_accounts_and_in_flight_reservations() {
        let (app, path) = donation_server_with_limit(MAX_BYTES as u64);
        let (reservation, file) = reserve_upload(&app).unwrap();
        let other = device_of("hill-secret");
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"other", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        drop(file);
        drop(reservation);
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"other", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let own = device_of("cerro-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &own, b"more", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(files(&app, "hill")[0].1, b"other");
        assert!(files(&app, "cerro").is_empty());
        let dir = app.config.state_dir.join("donations");
        assert_eq!(storage_bytes(&dir).unwrap(), b"other".len() as u64);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Withdrawal releases only that account's bytes; the rejected upload can retry.
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/hill/withdrawal",
            "hill-secret",
            serde_json::json!({"campaign_id": "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(storage_bytes(&dir).unwrap(), 0);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &own, b"more", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(files(&app, "cerro")[0].1, b"more");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn replacing_a_donation_releases_capacity_for_another_account() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server_with_limit(MAX_BYTES as u64 + 5);
        let device = device_of("cerro-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"first", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let dir = app.config.state_dir.join("donations");
        assert_eq!(storage_bytes(&dir).unwrap(), 5);
        clock.set(STUDY_TIME + 25 * 3_600_000);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage_bytes(&dir).unwrap(), 3);
        assert_eq!(files(&app, "cerro").len(), 1);
        assert_eq!(files(&app, "cerro")[0].1, b"new");

        let other = device_of("hill-secret");
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"hi", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage_bytes(&dir).unwrap(), 5);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn quota_counts_orphaned_files_and_can_pause_all_uploads() {
        let (app, path) = donation_server_with_limit(MAX_BYTES as u64);
        let dir = app.config.state_dir.join("donations");
        std::fs::create_dir_all(&dir).unwrap();
        let orphan = dir.join(".tmp-interrupted");
        std::fs::write(&orphan, b"orphan").unwrap();
        let device = device_of("cerro-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(std::fs::read(&orphan).unwrap(), b"orphan");
        cleanup(app, path);

        let (app, path) = donation_server_with_limit(0);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert!(
            std::fs::read_dir(app.config.state_dir.join("donations"))
                .unwrap()
                .next()
                .is_none()
        );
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
        assert_eq!(
            std::fs::read_dir(app.config.state_dir.join("donations"))
                .unwrap()
                .count(),
            0,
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
        let dir = app.config.state_dir.join("donations");
        let stable_path = dir.join(&original[0].0);
        assert_eq!(std::fs::read(&stable_path).unwrap(), b"export");

        let other = device_of("hill-secret");
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"other", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let other_files = files(&app, "hill");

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
        assert!(files(&app, "ana").is_empty());
        assert_eq!(files(&app, "zoe"), original);
        assert_eq!(std::fs::read(&stable_path).unwrap(), b"export");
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

        // A filesystem error leaves the row linked to the account, so deletion can retry.
        let held = dir.join(".held");
        std::fs::rename(&stable_path, &held).unwrap();
        std::fs::create_dir(&stable_path).unwrap();
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/zoe",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            file_ids(&app.store.lock().unwrap().conn, "zoe")
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_dir(&stable_path).unwrap();
        std::fs::rename(held, &stable_path).unwrap();
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/zoe",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!stable_path.exists());
        assert_eq!(files(&app, "hill"), other_files);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_orphaned_file_is_replaced_at_the_reused_row_id() {
        let (app, path) = donation_server();
        let dir = app.config.state_dir.join("donations");
        let device = device_of("hill-secret");
        let (status, _) = donate(&app, "hill", "hill-secret", &device, b"keep", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let other_files = files(&app, "hill");

        // A crash after writing the file leaves it behind but rolls back the insert.
        let id = {
            let mut store = app.store.lock().unwrap();
            let transaction = store.conn.transaction().unwrap();
            transaction
                .execute(
                    "insert into donations (user, device, reviews, disclosure, bytes, received_at)
                     values ('hill', 'interrupted', 7, 1, 4, 0)",
                    [],
                )
                .unwrap();
            let id = transaction.last_insert_rowid().to_string();
            std::fs::write(dir.join(&id), b"lost").unwrap();
            transaction.rollback().unwrap();
            id
        };

        let device = device_of("cerro-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(std::fs::read(dir.join(&id)).unwrap(), b"new");
        assert_eq!(files(&app, "cerro"), vec![(id, b"new".to_vec())]);
        assert_eq!(files(&app, "hill"), other_files);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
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
            std::fs::read_dir(app.config.state_dir.join("donations"))
                .unwrap()
                .next()
                .is_none(),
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

    const FIRST: &str = "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f";
    const SECOND: &str = "8af9e62a-e9ba-4943-8547-0948fc9a72fd";

    async fn enroll(
        app: &Arc<App>,
        user: &str,
        token: &str,
        id: &str,
    ) -> (StatusCode, serde_json::Value) {
        call(
            app,
            "PUT",
            &format!("/api/donations/{user}/{id}/enrollment"),
            token,
            serde_json::json!({"disclosure": 1}),
        )
        .await
    }

    async fn retract(
        app: &Arc<App>,
        user: &str,
        token: &str,
        id: &str,
        recipient: &str,
    ) -> (StatusCode, serde_json::Value) {
        call(
            app,
            "PUT",
            &format!("/api/donations/{user}/{id}/retraction/{recipient}"),
            token,
            serde_json::Value::Null,
        )
        .await
    }

    #[tokio::test]
    async fn only_the_registered_account_can_retract_each_recipient() {
        let (app, path) = donation_server();
        let token = "cerro-secret";
        let (status, record) = enroll(&app, "cerro", token, FIRST).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["id"], FIRST);
        assert_eq!(record["consent"]["server"]["disclosure"], 1);
        assert_eq!(record["consent"]["campaign"]["kind"], "enrolled");
        assert_eq!(enroll(&app, "cerro", token, FIRST).await.1, record);

        let other = "hill-secret";
        let denied = retract(&app, "hill", other, FIRST, "campaign").await;
        assert_eq!(denied.0, StatusCode::NOT_FOUND);
        assert_eq!(retract(&app, "hill", other, SECOND, "campaign").await, denied);
        assert_eq!(enroll(&app, "hill", other, FIRST).await.0, StatusCode::CONFLICT);
        assert!(withdrawn(&app.store.lock().unwrap().conn).unwrap().is_empty());

        let (status, record) = retract(&app, "cerro", token, FIRST, "campaign").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["consent"]["campaign"]["kind"], "opted_out");
        assert_eq!(record["consent"]["server"]["kind"], "enrolled");
        assert_eq!(enroll(&app, "cerro", token, FIRST).await.0, StatusCode::CONFLICT);
        assert_eq!(enroll(&app, "cerro", token, SECOND).await.0, StatusCode::OK);
        assert_eq!(retract(&app, "cerro", token, FIRST, "campaign").await.1, record);
        assert_eq!(withdrawn(&app.store.lock().unwrap().conn).unwrap(), [FIRST]);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_second_device_shares_the_weekly_limit_and_server_retraction() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let phone = crate::test_support::sign_up(&app, "ana").await;
        let tablet = app.issue_token("ana", "Tablet").unwrap();
        let (status, enrolled) = enroll(&app, "ana", &phone, FIRST).await;
        assert_eq!(status, StatusCode::OK);
        let endpoint = format!("/api/donations/ana/{FIRST}");
        let (status, state) = call(&app, "GET", &endpoint, &tablet, serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state, enrolled);
        let (status, _) = donate(&app, "ana", &phone, FIRST, b"one", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        clock.set(STUDY_TIME + 7 * DAY_MS - 1);
        let (status, _) = donate(&app, "ana", &tablet, FIRST, b"two", &HEADERS).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        clock.set(STUDY_TIME + 7 * DAY_MS);
        let (status, _) = donate(&app, "ana", &tablet, FIRST, b"two", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let (status, state) = retract(&app, "ana", &phone, FIRST, "server").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state["consent"]["campaign"]["kind"], "enrolled");
        assert_eq!(state["consent"]["server"]["kind"], "opted_out");
        let (status, _) = donate(&app, "ana", &tablet, FIRST, b"late", &HEADERS).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(withdrawn(&app.store.lock().unwrap().conn).unwrap().is_empty());
        cleanup(app, path);
    }
}
