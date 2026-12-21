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
use rusqlite::{Connection, OptionalExtension, params};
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
/// The account revocation version captured at explicit device enrollment.
const CONSENT_HEADER: &str = "x-ankiquest-consent-epoch";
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
         ) without rowid;
         create table if not exists donation_consent (
             user text primary key,
             consent_epoch integer not null check (consent_epoch >= 0),
             campaign_id text unique
         ) without rowid;",
    )?;
    Ok(())
}

/// Revocation is account-wide, but consent remains local to each device. The
/// epoch starts at zero and changes on withdrawal. A campaign ID is minted
/// by this server only, never claimed from an arbitrary client UUID.
#[derive(Default)]
struct ConsentState {
    epoch: i64,
    campaign_id: Option<String>,
}

fn consent_state(conn: &Connection, user: &str) -> rusqlite::Result<ConsentState> {
    Ok(conn
        .query_row(
            "select consent_epoch, campaign_id from donation_consent where user = ?1",
            [user],
            |row| {
                Ok(ConsentState {
                    epoch: row.get(0)?,
                    campaign_id: row.get(1)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

fn stale_consent() -> Response {
    refuse(
        StatusCode::CONFLICT,
        "Donations were withdrawn. Ask for fresh consent before uploading again.",
    )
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
    let Some(epoch) = number(&headers, CONSENT_HEADER) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send the consent epoch captured at enrollment.",
        );
    };
    // Ask again when it is stored, but refuse stale consent before receiving a file.
    let donated = {
        let store = app.store.lock().unwrap();
        match consent_state(&store.conn, &user) {
            Ok(state) if state.epoch == epoch => {}
            Ok(_) => return stale_consent(),
            Err(error) => {
                log_error!(user: user, "reading {user}'s donation consent failed: {error}");
                return not_stored();
            }
        }
        donated_today(&store.conn, &user, &device, now_ms())
    };
    match donated {
        Ok(false) => {}
        Ok(true) => return donated_already(),
        Err(error) => {
            log_error!(user: user, "reading {user}'s donations failed: {error}");
            return not_stored();
        }
    }

    let (temp, bytes) = match receive(&app, &user, &headers, epoch, body).await {
        Ok(received) => received,
        Err(StatusCode::BAD_REQUEST) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "The upload could not be read. Please try again.",
            );
        }
        Err(StatusCode::CONFLICT) => return stale_consent(),
        Err(StatusCode::UNAUTHORIZED) => {
            return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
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
    match crate::app::spawn_blocking(move || commit(&app, &user, &headers, epoch, &donation, &temp))
        .await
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
async fn receive(
    app: &App,
    user: &str,
    headers: &HeaderMap,
    epoch: i64,
    body: Body,
) -> Result<(Temp, i64), StatusCode> {
    let dir = app.config.state_dir.join("donations");
    let failed = |error: std::io::Error| {
        log_error!("donations: cannot write an upload: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    std::fs::create_dir_all(&dir).map_err(failed)?;
    let random = random_bytes("upload randomness unavailable")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let temp = Temp(dir.join(format!(".tmp-{}", hex(&random))));
    let mut file = tokio::fs::File::create(&temp.0).await.map_err(failed)?;
    let mut bytes = 0i64;
    let mut stream = body.into_data_stream();
    // A stalled connection must not keep an upload alive after withdrawal or sign-out.
    let mut check = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        let chunk = tokio::select! {
            biased;
            _ = check.tick() => {
                let store = app.store.lock().unwrap();
                if !access::authorized(app, user, headers) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let state = consent_state(&store.conn, user).map_err(|error| {
                    log_error!(user: user, "reading {user}'s donation consent failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
                if state.epoch != epoch {
                    return Err(StatusCode::CONFLICT);
                }
                continue;
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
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
    epoch: i64,
    donation: &Donation,
    temp: &Temp,
) -> Result<Response, Error> {
    let files = app.config.state_dir.join("donations").join(user);
    let mut store = app.store.lock().unwrap();
    if !access::authorized(app, user, headers) {
        return Ok(refuse(StatusCode::UNAUTHORIZED, "Sign in first."));
    }
    let transaction = store.conn.transaction()?;
    // The device might still be signed in but its consent was revoked while streaming.
    if consent_state(&transaction, user)?.epoch != epoch {
        return Ok(stale_consent());
    }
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
    let store = app.store.lock().unwrap();
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    // In addition to the file metadata, this is the current account-wide revocation
    // state, not permission to enroll or upload automatically.
    match of_user(&store.conn, &user).and_then(|donations| {
        let state = consent_state(&store.conn, &user)?;
        Ok(serde_json::json!({
            "donations": donations,
            "consent_epoch": state.epoch,
            "campaign_id": state.campaign_id,
        }))
    }) {
        Ok(document) => reply(StatusCode::OK, document),
        Err(error) => {
            log_error!(user: user, "reading {user}'s donations failed: {error}");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The donations could not be read. Please try again.",
            )
        }
    }
}

/// A compare-and-swap request on the current account-wide consent epoch.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsentRequest {
    consent_epoch: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignEnrollment {
    consent_epoch: i64,
    disclosure: i64,
}

/// Generate an opaque UUIDv4; only server-issued IDs can enter its withdrawal feed.
fn new_campaign_id() -> Result<String, Error> {
    let mut random = random_bytes("campaign id randomness unavailable")?;
    random[6] = (random[6] & 0x0f) | 0x40;
    random[8] = (random[8] & 0x3f) | 0x80;
    let id = hex(&random[..16]);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &id[..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..]
    ))
}

/// Get or create the account's campaign ID after explicit campaign enrollment.
/// A previously client-generated campaign ID cannot be adopted as evidence of ownership.
async fn enroll_campaign(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if bearer(&headers).is_none() || !access::authorized(&app, &user, &headers) {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "Sign in with a device token first.",
        );
    }
    let Ok(request) = serde_json::from_slice::<CampaignEnrollment>(&body) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send the consent epoch and current disclosure version.",
        );
    };
    if request.consent_epoch < 0 || request.disclosure != DISCLOSURE {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send the current disclosure and a valid epoch.",
        );
    }
    let store = app.store.lock().unwrap();
    if !access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    match campaign_id(&store.conn, &user, request.consent_epoch) {
        Ok(Some(id)) => reply(StatusCode::OK, serde_json::json!({"campaign_id": id})),
        Ok(None) => stale_consent(),
        Err(error) => {
            log_error!(user: user, "issuing {user}'s campaign id failed: {error}");
            not_stored()
        }
    }
}

fn campaign_id(conn: &Connection, user: &str, epoch: i64) -> Result<Option<String>, Error> {
    let state = consent_state(conn, user)?;
    if state.epoch != epoch {
        return Ok(None);
    }
    if let Some(id) = state.campaign_id {
        return Ok(Some(id));
    }
    // Never reuse a withdrawn ID, even in the event of a random collision.
    let id = new_campaign_id()?;
    let used: bool = conn.query_row(
        "select exists(select 1 from donation_withdrawals where campaign_id = ?1
         union all select 1 from donation_consent where campaign_id = ?1)",
        [&id],
        |row| row.get(0),
    )?;
    if used {
        return Err("campaign id collision; retry enrollment".into());
    }
    conn.execute(
        "insert into donation_consent (user, consent_epoch, campaign_id) values (?1, ?2, ?3)
         on conflict(user) do update set campaign_id = excluded.campaign_id",
        params![user, epoch, id],
    )?;
    Ok(Some(id))
}

/// `PUT /api/donations/{user}/withdrawal`: revoke all current consent and delete every
/// donation of the account. Only the server-issued ID of this account is recorded.
/// Repeating a stale request must not withdraw a later enrollment.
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
    let Ok(request) = serde_json::from_slice::<ConsentRequest>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "Send the current consent epoch.");
    };
    if request.consent_epoch < 0 {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send a non-negative consent epoch.",
        );
    }
    let owner = user.clone();
    match crate::app::spawn_blocking(move || {
        withdraw_all(&app, &user, &headers, request.consent_epoch)
    })
    .await
    {
        Ok(Ok(answer)) => answer,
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

/// Deletes the account's donation files first, then records the withdrawal, so a half-done
/// withdrawal leaves files deleted rather than a withdrawal without deletion. The store is
/// held throughout, so no upload is stored in between.
fn withdraw_all(app: &App, user: &str, headers: &HeaderMap, epoch: i64) -> Result<Response, Error> {
    let mut store = app.store.lock().unwrap();
    // The device may have been signed out while the blocking worker was waiting.
    if !access::authorized(app, user, headers) {
        return Ok(refuse(StatusCode::UNAUTHORIZED, "Sign in first."));
    }
    let state = consent_state(&store.conn, user)?;
    if state.epoch != epoch {
        return Ok(stale_consent());
    }
    let next = epoch
        .checked_add(1)
        .ok_or("donation consent epoch overflow")?;
    forget_files(&app.config.state_dir, user)?;
    let transaction = store.conn.transaction()?;
    record_account_withdrawal(&transaction, user)?;
    transaction.execute(
        "insert into donation_consent (user, consent_epoch, campaign_id) values (?1, ?2, null)
         on conflict(user) do update set consent_epoch = excluded.consent_epoch, campaign_id = null",
        params![user, next],
    )?;
    transaction.execute("delete from donations where user = ?1", [user])?;
    transaction.commit()?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Record an authenticated account's server-issued ID before erasing its private state.
pub(crate) fn record_account_withdrawal(conn: &Connection, user: &str) -> rusqlite::Result<()> {
    conn.execute(
        "insert or ignore into donation_withdrawals (campaign_id, withdrawn_at)
         select campaign_id, ?2 from donation_consent where user = ?1 and campaign_id is not null",
        params![user, now_ms()],
    )?;
    Ok(())
}

/// Removes every donation file of `user`; the rows go with `privacy::forget`.
/// Nothing is stored under a name the account no longer has a row for.
pub(crate) fn forget_files(state_dir: &Path, user: &str) -> Result<(), std::io::Error> {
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
            "/api/donations/{user}/campaign-id",
            put(enroll_campaign).layer(DefaultBodyLimit::max(4096)),
        )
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
    const HEADERS: [(&str, &str); 3] = [
        ("x-ankiquest-disclosure", "1"),
        ("x-ankiquest-reviews", "7"),
        ("x-ankiquest-consent-epoch", "0"),
    ];

    async fn enroll_id(app: &Arc<App>, user: &str, token: &str, epoch: i64) -> String {
        let (status, answer) = call(
            app,
            "PUT",
            &format!("/api/donations/{user}/campaign-id"),
            token,
            serde_json::json!({"consent_epoch": epoch, "disclosure": DISCLOSURE}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let id = answer["campaign_id"].as_str().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(matches!(id.as_bytes()[19], b'8'..=b'9' | b'a'..=b'b'));
        id.to_string()
    }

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
            serde_json::json!({"consent_epoch": 0}),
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
        assert_eq!(list["consent_epoch"], 0);
        assert!(list["campaign_id"].is_null());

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
                    ("x-ankiquest-consent-epoch", "0"),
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
            .header("x-ankiquest-consent-epoch", "0")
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
            .header("x-ankiquest-consent-epoch", "0")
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
                        ("x-ankiquest-consent-epoch", "0"),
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
    async fn withdrawal_revokes_old_epochs_and_records_only_the_accounts_own_id() {
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let id = enroll_id(&app, "cerro", "cerro-secret", 0).await;
        assert_eq!(enroll_id(&app, "cerro", "cerro-secret", 0).await, id);
        let other_id = enroll_id(&app, "hill", "hill-secret", 0).await;
        assert_ne!(id, other_id);
        let (_, download) = call(
            &app,
            "GET",
            "/api/export/cerro",
            "cerro-secret",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(download["donation_consent"][0]["campaign_id"], id);
        assert_eq!(download["donation_consent"][0]["consent_epoch"], 0);
        for bad in [
            serde_json::json!({"campaign_id": other_id}),
            serde_json::json!({"consent_epoch": 0, "campaign_id": other_id}),
            serde_json::json!({"consent_epoch": -1}),
            serde_json::json!({"consent_epoch": "0"}),
        ] {
            let (status, _) = call(
                &app,
                "PUT",
                "/api/donations/cerro/withdrawal",
                "cerro-secret",
                bad,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let withdraw = || {
            let app = app.clone();
            async move {
                call(
                    &app,
                    "PUT",
                    "/api/donations/cerro/withdrawal",
                    "cerro-secret",
                    serde_json::json!({"consent_epoch": 0}),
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
                .exists()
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
        assert_eq!(list["consent_epoch"], 1);
        assert!(list["campaign_id"].is_null());
        let (_, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(feed["withdrawn"], serde_json::json!([id]));
        assert_eq!(feed["files"], serde_json::json!([]));
        assert_eq!(enroll_id(&app, "hill", "hill-secret", 0).await, other_id);
        // Old consent and a missing epoch refuse uploads before any file is received.
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"stale", &HEADERS).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"missing",
            &HEADERS[..2],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/cerro/campaign-id",
            "cerro-secret",
            serde_json::json!({"consent_epoch": 0, "disclosure": DISCLOSURE}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        // A fresh opt-in carries the new epoch and gets a new campaign ID.
        let fresh = enroll_id(&app, "cerro", "cerro-secret", 1).await;
        assert_ne!(fresh, id);
        let fresh_headers = [
            ("x-ankiquest-disclosure", "1"),
            ("x-ankiquest-reviews", "7"),
            ("x-ankiquest-consent-epoch", "1"),
        ];
        let (status, _) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"fresh",
            &fresh_headers,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // A retry of the previous withdrawal must not delete fresh donations or IDs.
        let (status, _) = withdraw().await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(files(&app, "cerro")[0].1, b"fresh");
        let (_, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(feed["withdrawn"], serde_json::json!([id]));
        assert_eq!(enroll_id(&app, "cerro", "cerro-secret", 1).await, fresh);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_in_flight_upload_cannot_survive_withdrawal() {
        let (app, path) = donation_server();
        let device = device_of("cerro-secret");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let body = futures_util::stream::once(async move {
            started_tx.send(()).unwrap();
            Ok::<_, Infallible>(Bytes::from_static(b"first"))
        })
        .chain(futures_util::stream::once(async move {
            release_rx.await.unwrap();
            Ok::<_, Infallible>(Bytes::from_static(b"last"))
        }));
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/api/donations/cerro/{device}"))
            .header("authorization", "Bearer cerro-secret")
            .header("x-ankiquest-disclosure", "1")
            .header("x-ankiquest-reviews", "7")
            .header("x-ankiquest-consent-epoch", "0")
            .body(Body::from_stream(body))
            .unwrap();
        let uploader = app.clone();
        let upload =
            tokio::spawn(async move { crate::test_support::route(&uploader, request).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
            .await
            .unwrap()
            .unwrap();
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/cerro/withdrawal",
            "cerro-secret",
            serde_json::json!({"consent_epoch": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // The client is still stalled. The periodic revocation check must cancel it.
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), upload)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let dir = app.config.state_dir.join("donations");
        assert!(std::fs::read_dir(dir).unwrap().next().is_none());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_caller_cannot_add_an_arbitrary_id_to_the_withdrawal_feed() {
        let (app, path) = donation_server();
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/cerro/withdrawal",
            "cerro-secret",
            serde_json::json!({"campaign_id": "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(feed["withdrawn"], serde_json::json!([]));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn withdrawal_after_the_device_signs_out_is_refused() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {ana}").parse().unwrap(),
        );
        assert!(access::authorized(&app, "ana", &headers));
        let (status, _) = call(
            &app,
            "POST",
            "/api/devices/ana",
            &ana,
            serde_json::json!({"action": "sign_out", "id": device}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Model the gap between the handler's initial check and the blocking worker.
        let result = withdraw_all(&app, "ana", &headers, 0).unwrap();
        assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(files(&app, "ana").len(), 1);
        let store = app.store.lock().unwrap();
        assert_eq!(of_user(&store.conn, "ana").unwrap().len(), 1);
        assert!(withdrawn(&store.conn).unwrap().is_empty());
        drop(store);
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
    async fn account_deletion_can_be_retried_if_donation_files_cannot_be_removed() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let root = app.config.state_dir.join("donations");
        let dir = root.join("ana");
        let saved = root.join(".test-ana");
        std::fs::rename(&dir, &saved).unwrap();
        // An unexpected regular file at the directory path makes remove_dir_all fail.
        std::fs::write(&dir, b"blocked").unwrap();

        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/ana",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(dir.exists());
        assert_eq!(app.accounts.token_owner(&ana).as_deref(), Some("ana"));
        let (_, listed) = call(
            &app,
            "GET",
            "/api/donations/ana",
            &ana,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(listed["donations"].as_array().unwrap().len(), 1);

        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(&saved, &dir).unwrap();
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/ana",
            &ana,
            serde_json::json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!dir.exists());
        assert!(app.accounts.token_owner(&ana).is_none());
        let (status, _) = donate(&app, "ana", &ana, &device, b"stale", &HEADERS).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_admin_removal_stays_queued_until_donation_files_are_removed() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let root = app.config.state_dir.join("donations");
        let dir = root.join("ana");
        let saved = root.join(".test-ana");
        std::fs::rename(&dir, &saved).unwrap();
        std::fs::write(&dir, b"blocked").unwrap();
        {
            let store = app.store.lock().unwrap();
            let conn = &store.conn;
            // The admin command deletes SQL rows and queues the running service's work.
            crate::privacy::forget(conn, "ana").unwrap();
            conn.execute(
                "insert into account_removals (user, requested_at) values ('ana', ?1)",
                [now_ms()],
            )
            .unwrap();
            crate::privacy::carry_out_removals(&app, conn).unwrap();
            assert!(
                conn.prepare("select 1 from account_removals where user = 'ana'")
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
        }
        assert!(app.accounts.token_owner(&ana).is_none());
        assert!(dir.exists());

        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(&saved, &dir).unwrap();
        {
            let store = app.store.lock().unwrap();
            let conn = &store.conn;
            crate::privacy::carry_out_removals(&app, conn).unwrap();
            assert!(
                !conn
                    .prepare("select 1 from account_removals where user = 'ana'")
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
        }
        assert!(!dir.exists());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn deleting_the_account_deletes_its_donations_and_the_withdrawal_stays_listed() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = device_of(&ana);
        donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        let id = enroll_id(&app, "ana", &ana, 0).await;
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
        enroll_id(&app, "cerro", "cerro-secret", 0).await;
        let (status, _) = call(
            &app,
            "PUT",
            "/api/donations/cerro/withdrawal",
            "cerro-secret",
            serde_json::json!({"consent_epoch": 0}),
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
