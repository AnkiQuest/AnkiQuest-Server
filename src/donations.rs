//! A synced collection belongs to one owner, an account or a retraction code, and enrolls
//! both recipients together.
//! Retractions are independent. A retired ID cannot be enrolled again.

use crate::access;
use crate::app::{App, now_ms};
use crate::store::Error;
use crate::web_util::{bearer, hex, random_bytes, refuse, reply};
use ankiquest_donation_history::{
    ArchiveWorker, StagedUpload, StorageError, UploadBudget, UploadPlan, finish_swaps,
    recover_uploads,
};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

/// The capability name for everything in this module, absent while `donations` is off.
pub(crate) const FEATURE: &str = "donations";
/// The capability name for donating without an account, absent unless both switches are on.
pub(crate) const WITHOUT_ACCOUNT_FEATURE: &str = "donations_without_account";
/// Every request a device without an account sends, public also on a private site: the
/// retraction code decides.
pub(crate) const WITHOUT_ACCOUNT_PATH: &str = "/api/accountless-donations/";
/// The public feed of withdrawn campaign donor ids, polled by the campaign.
pub(crate) const WITHDRAWALS_PATH: &str = "/api/campaign/withdrawals";
/// The header carrying the version of the donation disclosure the player agreed to.
const DISCLOSURE_HEADER: &str = "x-ankiquest-disclosure";
/// The header carrying the number of reviews in the export.
const REVIEWS_HEADER: &str = "x-ankiquest-reviews";
/// The header carrying the retraction code. Never log its value.
const CODE_HEADER: &str = "x-ankiquest-retraction-code";
/// A code is 16 random bytes in lower-case hexadecimal.
const CODE_CHARS: usize = 32;
/// Marks a code's hash in the `user` columns. No username contains a colon.
const CODE_PREFIX: &str = "code:";
/// The donation disclosure this server takes: the version of what the prompt says is sent
/// and to whom. Any change to recipients or contents bumps it, which makes clients that
/// enrolled under an older version ask the player again.
pub(crate) const DISCLOSURE: i64 = 1;
/// The largest stored donation, like the campaign's own direct upload.
pub(crate) const MAX_BYTES: i64 = 150 * 1024 * 1024;
// Reserve the whole input, isolated snapshot and new history while the
// existing history still counts. No transfer can borrow a worker's space.
pub(crate) const RESERVATION: u64 = 3 * MAX_BYTES as u64;
pub(crate) const BUDGET: UploadBudget = UploadBudget {
    archive: MAX_BYTES as u64,
    snapshot: MAX_BYTES as u64,
    output: MAX_BYTES as u64,
};

/// How long an upload may take. A stalled one reserves space others can't use.
const TRANSFER: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// How many collections of one account can donate to this server at the same time.
const ACCOUNT_COLLECTIONS: i64 = 20;

/// Anyone can donate without an account, so these are tighter: the archive itself,
const CODE_ARCHIVE_BYTES: i64 = 50 * 1024 * 1024;
/// how long it may take to arrive,
const CODE_TRANSFER: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// how many uploads run at once, one for each address,
const CODE_UPLOADS: usize = 2;
/// how many enrollments and uploads one address may send in an hour,
const CODE_REQUESTS_PER_HOUR: usize = 10;
/// and how many collections can enroll. Retracted ones count, as their IDs stay retired.
const CODE_COLLECTIONS: i64 = 10_000;

/// The same weekly limit applies across all devices with this collection.
const DAY_MS: i64 = crate::game::DAY_MS;
const WEEK_MS: i64 = 7 * DAY_MS;

/// The feed's name for itself, as agreed with the campaign.
const FEED_FORMAT: &str = "ankiquest-donation-withdrawals";

/// Who decides about a collection's donation.
#[derive(Clone)]
enum Owner {
    Account(String),
    /// [`CODE_PREFIX`] and the hash of the retraction code, which only the device keeps.
    Code(String),
}

impl Owner {
    fn hash(code: &str) -> Option<Self> {
        let valid = code.len() == CODE_CHARS
            && code
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        valid.then(|| Self::Code(format!("{CODE_PREFIX}{}", hex(&Sha256::digest(code)))))
    }

    /// The owner a request's retraction code proves.
    fn of_code(headers: &HeaderMap) -> Option<Self> {
        let mut values = headers.get_all(CODE_HEADER).iter();
        let code = values.next()?.to_str().ok()?;
        values.next().is_none().then(|| Self::hash(code))?
    }

    /// What the `user` columns hold for this owner.
    fn key(&self) -> &str {
        match self {
            Self::Account(key) | Self::Code(key) => key,
        }
    }

    /// A session can end during an upload. A code was proven when it was hashed.
    fn authorized(&self, app: &App, headers: &HeaderMap) -> bool {
        match self {
            Self::Account(user) => signed_in(app, user, headers),
            Self::Code(_) => true,
        }
    }

    fn transfer(&self) -> std::time::Duration {
        match self {
            Self::Account(_) => TRANSFER,
            Self::Code(_) => CODE_TRANSFER,
        }
    }

    fn archive_bytes(&self) -> i64 {
        match self {
            Self::Account(_) => MAX_BYTES,
            Self::Code(_) => CODE_ARCHIVE_BYTES,
        }
    }
}

/// Whether a `user` column holds a retraction code's hash instead of a username.
pub(crate) fn is_code(key: &str) -> bool {
    key.starts_with(CODE_PREFIX)
}

/// How answers mark a donation made without an account.
fn mark(key: &str) -> Option<serde_json::Value> {
    is_code(key).then(|| serde_json::json!({"kind": "code"}))
}

/// Whether this server takes new donations without an account.
pub(crate) fn without_account(config: &crate::config::Config) -> bool {
    config.donations && config.donations_without_account
}

/// Requests without an account, by client address, and running uploads of accounts. Only in
/// memory, never with a donation.
#[derive(Default)]
pub(crate) struct Traffic {
    pub(crate) hourly: crate::crash_reports::Limiter,
    uploading: Mutex<HashSet<IpAddr>>,
    /// The accounts with an upload running now.
    accounts: Mutex<HashSet<String>>,
}

/// One running upload without an account. Dropping it lets the next one start.
struct Slot {
    app: Arc<App>,
    client: IpAddr,
}

impl Slot {
    fn take(app: &Arc<App>, client: IpAddr) -> Result<Self, StatusCode> {
        let client = crate::crash_reports::client_key(client);
        let mut uploading = app.donation_traffic.uploading.lock().unwrap();
        if uploading.contains(&client) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        if uploading.len() >= CODE_UPLOADS {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        uploading.insert(client);
        Ok(Self {
            app: app.clone(),
            client,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut uploading = self.app.donation_traffic.uploading.lock().unwrap();
        uploading.remove(&self.client);
    }
}

fn too_many() -> Response {
    refuse(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many donations from this address. Please try again later.",
    )
}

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
         create table if not exists donation_collections (
             id text primary key,
             -- An account, or code: and the hash of a retraction code.
             user text not null,
             disclosure integer not null check (disclosure > 0),
             server text not null check (server in ('active', 'retracting', 'retracted')),
             campaign text not null check (campaign in ('active', 'retracted'))
         ) without rowid;
         create index if not exists donations_of_user on donation_collections (user, id);
         -- Collections whose file a donation store still has to delete. Only the
         -- collection ID: it stays here after the account is gone, until the store
         -- confirms.
         create table if not exists donation_store_deletions (
             id text primary key
         ) without rowid;",
    )?;
    // A legacy device hash cannot identify a collection. Preserve every file and row.
    if conn
        .prepare(
            "select 1 from donations d where not exists (
                 select 1 from donation_collections c where c.id = d.device and c.user = d.user
             )",
        )?
        .exists([])?
    {
        return Err("donations need an explicit collection migration".into());
    }
    Ok(())
}

/// A stored donation: what every list of them says about one file, never the file itself.
#[derive(Debug, Serialize)]
struct Donation {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<serde_json::Value>,
    reviews: i64,
    disclosure: i64,
    bytes: i64,
    received_at: i64,
}

/// The device column now stores the synced collection ID.
pub(crate) fn donated_recently(
    conn: &Connection,
    user: &str,
    id: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "select exists(select 1 from donations
         where user = ?1 and device = ?2 and received_at > ?3)",
        params![user, id, now - WEEK_MS],
        |row| row.get(0),
    )
}

/// An upload's temporary file, removed when it goes out of use: also when the device
/// disconnects and the request ends halfway. Once renamed there is nothing left to remove.
pub(crate) struct Temp(PathBuf);

impl Temp {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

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
        "This collection already donated in the last week.",
    )
}

fn of_user(conn: &Connection, user: &str) -> rusqlite::Result<Vec<Donation>> {
    conn.prepare(
        "select device, reviews, disclosure, bytes, received_at from donations
         where user = ?1 order by received_at, device",
    )?
    .query_map(params![user], |row| {
        Ok(Donation {
            id: row.get(0)?,
            owner: mark(user),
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

/// One account's running upload. Dropping it lets the account's next one start.
struct Turn {
    app: Arc<App>,
    user: String,
}

impl Turn {
    fn take(app: &Arc<App>, user: &str) -> Option<Self> {
        let mut uploading = app.donation_traffic.accounts.lock().unwrap();
        uploading.insert(user.to_owned()).then(|| Self {
            app: app.clone(),
            user: user.to_owned(),
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut uploading = self.app.donation_traffic.accounts.lock().unwrap();
        uploading.remove(&self.user);
    }
}

async fn upload(
    State(app): State<Arc<App>>,
    UrlPath((user, id)): UrlPath<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    store(app, Owner::Account(user), id, headers, body, None).await
}

async fn upload_with_code(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(owner) = Owner::of_code(&headers) else {
        return no_code();
    };
    if !without_account(&app.config) {
        return unavailable();
    }
    let client = access::client_ip(&app.config, &headers, peer);
    let slot = match Slot::take(&app, client) {
        Ok(slot) => slot,
        Err(StatusCode::TOO_MANY_REQUESTS) => return too_many(),
        Err(status) => {
            return refuse(
                status,
                "Too many donations are arriving. Please try again later.",
            );
        }
    };
    if !admit(&app, client) {
        return too_many();
    }
    store(app, owner, id, headers, body, Some(slot)).await
}

fn admit(app: &App, client: IpAddr) -> bool {
    app.donation_traffic
        .hourly
        .admit(client, now_ms(), CODE_REQUESTS_PER_HOUR)
}

/// Verify the owner's collection before reading, during a stall and at commit.
async fn store(
    app: Arc<App>,
    owner: Owner,
    id: String,
    headers: HeaderMap,
    body: Body,
    slot: Option<Slot>,
) -> Response {
    {
        let store = app.store.lock().unwrap();
        if let Err(status) = check_upload(&store.conn, &app, &headers, &owner, &id) {
            return upload_error(status);
        }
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
    // Retain the wire format. Only rows in the merged history determine the count.
    if number(&headers, REVIEWS_HEADER).is_none() {
        return refuse(
            StatusCode::BAD_REQUEST,
            &format!("Send the number of reviews in the export in the {REVIEWS_HEADER} header."),
        );
    }
    // Asked again when it is stored, as another upload may finish meanwhile; here it saves
    // receiving a file that would be refused.
    let donated = donated_recently(&app.store.lock().unwrap().conn, owner.key(), &id, now_ms());
    match donated {
        Ok(false) => {}
        Ok(true) => return donated_already(),
        Err(error) => {
            log_error!("reading a collection's donations failed: {error}");
            return not_stored();
        }
    }

    let turn = match &owner {
        Owner::Account(user) => {
            let Some(turn) = Turn::take(&app, user) else {
                return refuse(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Another donation from this account is still uploading. Please try again later.",
                );
            };
            Some(turn)
        }
        Owner::Code(_) => None,
    };
    if let Some(socket) = app.config.donation_store.clone() {
        let _running = (turn, slot);
        return remote(&app, &owner, &id, &headers, body, &socket).await;
    }
    let received =
        tokio::time::timeout(owner.transfer(), receive(&app, &headers, &owner, &id, body))
            .await
            .unwrap_or(Err(StatusCode::REQUEST_TIMEOUT));
    let (temp, space) = match received {
        Ok(received) => received,
        Err(StatusCode::REQUEST_TIMEOUT) => {
            return refuse(
                StatusCode::REQUEST_TIMEOUT,
                "The upload took too long. Please try again.",
            );
        }
        Err(StatusCode::BAD_REQUEST) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "The upload could not be read. Please try again.",
            );
        }
        Err(StatusCode::INSUFFICIENT_STORAGE) => return storage_full(),
        Err(StatusCode::PAYLOAD_TOO_LARGE) => {
            return staging_error(StorageError::PayloadTooLarge, &owner);
        }
        Err(status) => return upload_error(status),
    };
    crate::app::spawn_blocking(move || {
        // Keep the reservations, the turn and the slot if the HTTP task is cancelled mid-stage.
        let _reservation = (space, turn, slot);
        commit(&app, &owner, &headers, &id, &temp)
            .unwrap_or_else(|error| staging_error(error, &owner))
    })
    .await
    .unwrap_or_else(|_| not_stored())
}

fn staging_error(error: StorageError, owner: &Owner) -> Response {
    match error {
        StorageError::PayloadTooLarge => refuse(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!(
                "The archive must fit in {} MiB and its unpacked database in {} MiB.",
                owner.archive_bytes() / 1024 / 1024,
                MAX_BYTES / 1024 / 1024
            ),
        ),
        StorageError::InsufficientSpace => storage_full(),
        StorageError::InvalidExport => {
            refuse(StatusCode::BAD_REQUEST, "Check the donation export.")
        }
        StorageError::NoConsent | StorageError::Stale => expired(),
        StorageError::TooSoon => donated_already(),
        StorageError::Storage | StorageError::CleanupPending => not_stored(),
    }
}

fn storage_full() -> Response {
    refuse(
        StatusCode::INSUFFICIENT_STORAGE,
        "The donation storage limit has been reached. Please try again later.",
    )
}

pub(crate) fn write_error(error: std::io::Error) -> StatusCode {
    if error.kind() == std::io::ErrorKind::StorageFull {
        StatusCode::INSUFFICIENT_STORAGE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Count all files, including uncommitted uploads and old files without database rows.
pub(crate) fn storage_bytes(dir: &Path) -> std::io::Result<u64> {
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

/// The archive can shrink after receipt. The worker's separate reservation
/// lives through commit. Concurrent scans also charge any partial output,
/// conservatively refusing work until an almost-full directory settles.
fn reserve_upload(app: &App, owner: &Owner) -> Result<(Temp, Temp, std::fs::File), StatusCode> {
    let dir = app.config.state_dir.join("donations");
    let store = app.store.lock().unwrap();
    std::fs::create_dir_all(&dir).map_err(write_error)?;
    finish_swaps(&store.conn, &dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let used = storage_bytes(&dir).map_err(write_error)?;
    if used.saturating_add(RESERVATION) > app.config.donation_storage_limit_bytes {
        return Err(StatusCode::INSUFFICIENT_STORAGE);
    }
    // Donations without an account share a part of that limit, so they cannot crowd out
    // the accounts. Each running upload counts as the largest file it can leave.
    if matches!(owner, Owner::Code(_)) {
        let stored: i64 = store
            .conn
            .query_row(
                "select coalesce(sum(bytes), 0) from donations where user glob ?1 || '*'",
                [CODE_PREFIX],
                |row| row.get(0),
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let running = app.donation_traffic.uploading.lock().unwrap().len() as u64;
        let needed = (stored as u64).saturating_add(running * BUDGET.output);
        if needed > app.config.donations_without_account_limit_bytes {
            return Err(StatusCode::INSUFFICIENT_STORAGE);
        }
    }
    let (space, file) = reserve(&dir, BUDGET.snapshot + BUDGET.output)?;
    drop(file);
    let (archive, file) = reserve(&dir, BUDGET.archive)?;
    Ok((archive, space, file))
}

pub(crate) fn reserve(dir: &Path, bytes: u64) -> Result<(Temp, std::fs::File), StatusCode> {
    let random = random_bytes("upload randomness unavailable")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = dir.join(format!(".tmp-{}", hex(&random)));
    let mut options = std::fs::File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(write_error)?;
    let temp = Temp(path);
    if let Err(error) = file.set_len(bytes) {
        drop(file);
        return Err(write_error(error));
    }
    Ok((temp, file))
}

/// Stream without holding the store lock. A short upload releases the unused
/// input capacity. Neither worker allowance is released before commit.
async fn receive(
    app: &App,
    headers: &HeaderMap,
    owner: &Owner,
    id: &str,
    body: Body,
) -> Result<(Temp, Temp), StatusCode> {
    let (temp, space, file) = reserve_upload(app, owner)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut bytes = 0i64;
    let mut stream = body.into_data_stream();
    let mut check = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        let chunk = tokio::select! {
            biased;
            _ = check.tick() => {
                let store = app.store.lock().unwrap();
                check_upload(&store.conn, app, headers, owner, id)?;
                continue;
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        bytes += chunk.len() as i64;
        if bytes > owner.archive_bytes() {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        file.write_all(&chunk).await.map_err(write_error)?;
    }
    // Only a flush reports the last write's error.
    file.flush().await.map_err(write_error)?;
    file.set_len(bytes as u64).await.map_err(write_error)?;
    file.sync_all().await.map_err(write_error)?;
    Ok((temp, space))
}

pub(crate) fn stage(
    plan: UploadPlan,
    dir: &Path,
    archive: &Path,
    _id: &str,
) -> Result<StagedUpload, StorageError> {
    // The test double synthesizes known rows and never opens a request as SQLite.
    #[cfg(test)]
    if let Some(snapshot) = tests::fixture_snapshot(archive, _id)? {
        return plan.stage(dir, &snapshot.0, BUDGET.output);
    }
    #[cfg(target_os = "linux")]
    if let Some(socket) = std::env::var_os("ANKIQUEST_DONATION_SOCKET") {
        return plan.stage_socket(dir, archive, Path::new(&socket));
    }
    let executable = std::env::current_exe()?.with_file_name("ankiquest-donation-worker");
    plan.stage_isolated(dir, archive, BUDGET, &ArchiveWorker::new(executable))
}

fn commit(
    app: &App,
    owner: &Owner,
    headers: &HeaderMap,
    id: &str,
    temp: &Temp,
) -> Result<Response, StorageError> {
    let dir = temp.0.parent().ok_or(StorageError::Storage)?;
    let plan = {
        let store = app.store.lock().unwrap();
        if let Err(status) = check_upload(&store.conn, app, headers, owner, id) {
            return Ok(upload_error(status));
        }
        finish_swaps(&store.conn, dir)?;
        UploadPlan::read(&store.conn, owner.key(), id, DISCLOSURE)?
    };
    let staged = stage(plan, dir, &temp.0, id)?;
    let mut store = app.store.lock().unwrap();
    if let Err(status) = check_upload(&store.conn, app, headers, owner, id) {
        return Ok(upload_error(status));
    }
    finish_swaps(&store.conn, dir)?;
    let received_at = now_ms();
    let stored = staged.commit(&mut store.conn, received_at)?;
    let donation = Donation {
        id: id.to_owned(),
        owner: mark(owner.key()),
        reviews: stored.reviews,
        disclosure: DISCLOSURE,
        bytes: stored.bytes,
        received_at,
    };
    Ok(reply(
        StatusCode::OK,
        serde_json::json!({ "donation": donation }),
    ))
}

/// Why the server stopped streaming an upload to the store.
#[derive(Clone, Copy)]
enum Cut {
    TooLarge,
    Consent(StatusCode),
}

/// `store` with a donation store: streams the upload there, checking size and consent on
/// the way, then records the file's row here.
async fn remote(
    app: &Arc<App>,
    owner: &Owner,
    id: &str,
    headers: &HeaderMap,
    body: Body,
    socket: &Path,
) -> Response {
    use crate::donation_store::client::{self, Answer};
    let cut: Arc<Mutex<Option<Cut>>> = Arc::default();
    let limit = owner.archive_bytes();
    let checked = (
        app.clone(),
        owner.clone(),
        id.to_owned(),
        headers.clone(),
        cut.clone(),
    );
    let mut last = std::time::Instant::now();
    let stream = body.into_data_stream().scan(0i64, move |seen, chunk| {
        let (app, owner, id, headers, cut) = &checked;
        let next = match chunk {
            Ok(chunk) => {
                *seen += chunk.len() as i64;
                if *seen > limit {
                    *cut.lock().unwrap() = Some(Cut::TooLarge);
                    None
                } else if last.elapsed() >= std::time::Duration::from_secs(1) {
                    last = std::time::Instant::now();
                    let store = app.store.lock().unwrap();
                    match check_upload(&store.conn, app, headers, owner, id) {
                        Ok(()) => Some(Ok(chunk)),
                        Err(status) => {
                            *cut.lock().unwrap() = Some(Cut::Consent(status));
                            None
                        }
                    }
                } else {
                    Some(Ok(chunk))
                }
            }
            Err(error) => Some(Err(error)),
        };
        // Ending the stream early makes the store see a broken upload and keep nothing.
        futures_util::future::ready(
            next.map(|item| item.map_err(|_| std::io::Error::other("the upload broke off"))),
        )
    });
    let received_at = now_ms();
    let sent = tokio::time::timeout(
        owner.transfer(),
        client::keep(
            socket,
            owner.key(),
            id,
            DISCLOSURE,
            received_at,
            Body::from_stream(stream),
        ),
    )
    .await;
    if let Some(cut) = *cut.lock().unwrap() {
        return match cut {
            Cut::TooLarge => staging_error(StorageError::PayloadTooLarge, owner),
            Cut::Consent(status) => upload_error(status),
        };
    }
    let stored = match sent {
        Err(_) => {
            return refuse(
                StatusCode::REQUEST_TIMEOUT,
                "The upload took too long. Please try again.",
            );
        }
        Ok(Answer::Done(stored)) => stored,
        Ok(Answer::Offline) => return store_offline(),
        Ok(Answer::Refused(status)) => {
            return match status {
                StatusCode::TOO_MANY_REQUESTS => donated_already(),
                StatusCode::PAYLOAD_TOO_LARGE => {
                    staging_error(StorageError::PayloadTooLarge, owner)
                }
                StatusCode::UNPROCESSABLE_ENTITY => {
                    staging_error(StorageError::InvalidExport, owner)
                }
                StatusCode::INSUFFICIENT_STORAGE => storage_full(),
                StatusCode::CONFLICT => expired(),
                _ => not_stored(),
            };
        }
    };
    let store = app.store.lock().unwrap();
    let recorded = (|| -> rusqlite::Result<Result<(), StatusCode>> {
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
        if let Err(status) = check_upload(&tx, app, headers, owner, id) {
            // Consent ended while the store merged: its file goes again.
            tx.execute(
                "insert or ignore into donation_store_deletions (id) values (?1)",
                [id],
            )?;
            tx.commit()?;
            return Ok(Err(status));
        }
        tx.execute(
            "delete from donations where user = ?1 and device = ?2",
            params![owner.key(), id],
        )?;
        tx.execute(
            "insert into donations (user, device, reviews, disclosure, bytes, received_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                owner.key(),
                id,
                stored.reviews,
                DISCLOSURE,
                stored.bytes,
                received_at
            ],
        )?;
        tx.commit()?;
        Ok(Ok(()))
    })();
    match recorded {
        Ok(Ok(())) => {}
        Ok(Err(status)) => return upload_error(status),
        Err(error) => {
            log_error!("recording a stored donation failed: {error}");
            return not_stored();
        }
    }
    let donation = Donation {
        id: id.to_owned(),
        owner: mark(owner.key()),
        reviews: stored.reviews,
        disclosure: DISCLOSURE,
        bytes: stored.bytes,
        received_at,
    };
    reply(StatusCode::OK, serde_json::json!({ "donation": donation }))
}

/// How long a device waits before it tries again while the store is offline.
const STORE_RETRY_SECONDS: u64 = 60 * 60;

fn store_offline() -> Response {
    let mut response = refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "Donations can't be stored right now. Your device tries again later.",
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        header::HeaderValue::from(STORE_RETRY_SECONDS),
    );
    response
}

/// How often the server deletes what the store still holds for retracted collections, and
/// compares the store's files with its own rows.
const DRAIN_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const CHECK_EVERY: u32 = 60;

/// Runs while the server does. Without a store there is nothing to delete elsewhere, so
/// the queue is only emptied.
pub(crate) async fn drain(app: Arc<App>) {
    let mut rounds = 0u32;
    loop {
        if let Err(error) = drain_once(&app, rounds.is_multiple_of(CHECK_EVERY)).await {
            log_error!("cleaning up the donation store failed: {error}");
        }
        rounds = rounds.wrapping_add(1);
        tokio::time::sleep(DRAIN_EVERY).await;
    }
}

pub(crate) async fn drain_once(app: &App, check: bool) -> Result<(), Error> {
    use crate::donation_store::client::{self, Answer};
    let Some(socket) = &app.config.donation_store else {
        app.store
            .lock()
            .unwrap()
            .conn
            .execute("delete from donation_store_deletions", [])?;
        return Ok(());
    };
    let pending: Vec<String> = {
        let store = app.store.lock().unwrap();
        store
            .conn
            .prepare("select id from donation_store_deletions order by id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    for id in pending {
        match client::delete(socket, &id).await {
            Answer::Done(()) => {
                // A new upload may have been recorded since; only then does a row remain.
                app.store.lock().unwrap().conn.execute(
                    "delete from donation_store_deletions where id = ?1
                     and not exists (select 1 from donations where device = ?1)",
                    [&id],
                )?;
            }
            Answer::Offline => return Ok(()),
            Answer::Refused(status) => return Err(format!("the store answered {status}").into()),
        }
    }
    if !check {
        return Ok(());
    }
    let Answer::Done(listed) = client::list(socket).await else {
        return Ok(());
    };
    let store = app.store.lock().unwrap();
    for file in listed {
        let state: Option<String> = store
            .conn
            .query_row(
                "select server from donation_collections where id = ?1",
                [&file.id],
                |row| row.get(0),
            )
            .optional()?;
        if state.as_deref() != Some("active") {
            store.conn.execute(
                "insert or ignore into donation_store_deletions (id) values (?1)",
                [&file.id],
            )?;
        }
    }
    Ok(())
}

/// Only the serving process may sweep expired reservations at startup.
/// During service a concurrent worker may still own every temporary file.
pub(crate) fn recover(conn: &Connection, state_dir: &Path) -> Result<(), Error> {
    let dir = state_dir.join("donations");
    if !dir.try_exists()? {
        return Ok(());
    }
    recover_uploads(conn, &dir).map_err(|_| "cannot recover donation storage")?;
    sweep_reservations(&dir)
}

/// Removes the reservations a stopped process left. Only at exclusive startup.
pub(crate) fn sweep_reservations(dir: &Path) -> Result<(), Error> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix(".tmp-")) else {
            continue;
        };
        if suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            if !entry.file_type()?.is_file() {
                return Err("invalid donation reservation".into());
            }
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Consent is attached to a synced collection. A retry never restores a retracted recipient.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    disclosure: i64,
}

fn unavailable() -> Response {
    refuse(StatusCode::NOT_FOUND, "Donation not found.")
}

fn expired() -> Response {
    refuse(
        StatusCode::CONFLICT,
        "Check the collection's consent again.",
    )
}

fn record(row: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    let disclosure: i64 = row.get(1)?;
    let choice = |state: String| {
        if state == "active" {
            serde_json::json!({"kind": "enrolled", "disclosure": disclosure})
        } else {
            serde_json::json!({"kind": "opted_out"})
        }
    };
    let mut record = serde_json::json!({
        "id": row.get::<_, String>(0)?,
        "consent": {"server": choice(row.get(2)?), "campaign": choice(row.get(3)?)}
    });
    if let Some(owner) = mark(&row.get::<_, String>(4)?) {
        record["owner"] = owner;
    }
    Ok(record)
}

fn consent(conn: &Connection, user: &str, id: &str) -> rusqlite::Result<Response> {
    let state = conn
        .query_row(
            "select id, disclosure, server, campaign, user from donation_collections
             where user = ?1 and id = ?2",
            params![user, id],
            record,
        )
        .optional()?;
    Ok(match state {
        Some(state) => reply(StatusCode::OK, state),
        None => unavailable(),
    })
}

fn signed_in(app: &App, user: &str, headers: &HeaderMap) -> bool {
    bearer(headers).is_some() && access::authorized(app, user, headers)
}

fn unauthorized() -> Response {
    refuse(StatusCode::UNAUTHORIZED, "Sign in first.")
}

fn no_code() -> Response {
    refuse(StatusCode::UNAUTHORIZED, "Send the retraction code.")
}

async fn inspect(
    State(app): State<Arc<App>>,
    UrlPath((user, id)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    show(&app, &Owner::Account(user), &id, &headers)
}

async fn inspect_with_code(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    match Owner::of_code(&headers) {
        Some(owner) => show(&app, &owner, &id, &headers),
        None => no_code(),
    }
}

fn show(app: &App, owner: &Owner, id: &str, headers: &HeaderMap) -> Response {
    let store = app.store.lock().unwrap();
    if !owner.authorized(app, headers) {
        return unauthorized();
    }
    if !valid_campaign_id(id) {
        return unavailable();
    }
    // Inspection alone can offer enrollment. Neither a failed request nor
    // an absent record on the account is sufficient evidence of a fresh ID.
    let fresh = store.conn.query_row(
        "select not exists(select 1 from donation_collections where id = ?1)
            and not exists(select 1 from donation_withdrawals where campaign_id = ?1)
            and not exists(select 1 from account_removals where user = ?2)",
        params![id, owner.key()],
        |row| row.get::<_, bool>(0),
    );
    match fresh {
        Ok(true) if matches!(owner, Owner::Code(_)) && !without_account(&app.config) => {
            unavailable()
        }
        Ok(true) => {
            let undecided = serde_json::json!({"kind": "undecided"});
            reply(
                StatusCode::OK,
                serde_json::json!({
                    "id": id,
                    "consent": {"server": undecided, "campaign": undecided}
                }),
            )
        }
        Ok(false) => consent(&store.conn, owner.key(), id).unwrap_or_else(|_| not_stored()),
        Err(_) => not_stored(),
    }
}

async fn enroll(
    State(app): State<Arc<App>>,
    UrlPath((user, id)): UrlPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    register(&app, &Owner::Account(user), &id, &headers, &body)
}

async fn enroll_with_code(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(owner) = Owner::of_code(&headers) else {
        return no_code();
    };
    if !without_account(&app.config) {
        return unavailable();
    }
    if !admit(&app, access::client_ip(&app.config, &headers, peer)) {
        return too_many();
    }
    register(&app, &owner, &id, &headers, &body)
}

/// Whether `user` can't donate one more collection to this server.
fn account_full(conn: &Connection, user: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "select count(*) >= ?2 from donation_collections
         where user = ?1 and server != 'retracted'",
        params![user, ACCOUNT_COLLECTIONS],
        |row| row.get(0),
    )
}

fn too_many_collections() -> Response {
    refuse(
        StatusCode::FORBIDDEN,
        &format!("This account already donates {ACCOUNT_COLLECTIONS} collections."),
    )
}

fn register(app: &App, owner: &Owner, id: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let store = app.store.lock().unwrap();
    if !owner.authorized(app, headers) {
        return unauthorized();
    }
    if !valid_campaign_id(id)
        || !serde_json::from_slice::<Enrollment>(body).is_ok_and(|e| e.disclosure == DISCLOSURE)
    {
        return refuse(StatusCode::BAD_REQUEST, "Check the ID and disclosure.");
    }
    let conn = &store.conn;
    let full = || -> rusqlite::Result<bool> {
        let known: bool = conn.query_row(
            "select exists(select 1 from donation_collections where id = ?1)",
            [id],
            |row| row.get(0),
        )?;
        if known {
            return Ok(false);
        }
        match owner {
            Owner::Account(user) => account_full(conn, user),
            Owner::Code(_) => conn.query_row(
                "select count(*) >= ?2 from donation_collections where user glob ?1 || '*'",
                params![CODE_PREFIX, CODE_COLLECTIONS],
                |row| row.get(0),
            ),
        }
    };
    match (full(), owner) {
        (Ok(false), _) => {}
        (Ok(true), Owner::Account(_)) => return too_many_collections(),
        (Ok(true), Owner::Code(_)) => return storage_full(),
        (Err(_), _) => return not_stored(),
    }
    // IDs in the public feed remain retired even after the private account is gone.
    match conn.execute(
        "insert into donation_collections (id, user, disclosure, server, campaign)
         select ?1, ?2, ?3, 'active', 'active'
         where not exists (select 1 from donation_withdrawals where campaign_id = ?1)
           and not exists (select 1 from account_removals where user = ?2)
         on conflict(id) do update set disclosure = excluded.disclosure
         where user = ?2 and server = 'active' and campaign = 'active'",
        params![id, owner.key(), DISCLOSURE],
    ) {
        Ok(0) => expired(),
        Ok(_) => consent(conn, owner.key(), id).unwrap_or_else(|_| not_stored()),
        Err(_) => not_stored(),
    }
}

/// Moves a donation made without an account to the account signed in now, whatever its
/// consent. The code stops working, and an upload it still has running fails. An account at
/// its limit is refused, and the donation stays with the code.
async fn claim(
    State(app): State<Arc<App>>,
    UrlPath((user, id)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let store = app.store.lock().unwrap();
    if !signed_in(&app, &user, &headers) {
        return unauthorized();
    }
    let Some(owner) = Owner::of_code(&headers) else {
        return no_code();
    };
    let conn = &store.conn;
    let transfer = || -> rusqlite::Result<Response> {
        let tx = conn.unchecked_transaction()?;
        let leaving: bool = tx.query_row(
            "select exists(select 1 from account_removals where user = ?1)",
            [&user],
            |row| row.get(0),
        )?;
        if leaving {
            return Ok(expired());
        }
        // Without this row there is nothing to move: a repeated claim, or somebody else's ID.
        let adds: bool = tx.query_row(
            "select exists(select 1 from donation_collections
                 where id = ?1 and user = ?2 and server != 'retracted')",
            params![id, owner.key()],
            |row| row.get(0),
        )?;
        if adds && account_full(&tx, &user)? {
            return Ok(too_many_collections());
        }
        let moved = params![user, id, owner.key()];
        tx.execute(
            "update donation_collections set user = ?1 where id = ?2 and user = ?3",
            moved,
        )?;
        tx.execute(
            "update donations set user = ?1 where device = ?2 and user = ?3",
            moved,
        )?;
        tx.commit()?;
        consent(conn, &user, &id)
    };
    transfer().unwrap_or_else(|_| not_stored())
}

async fn list(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let store = app.store.lock().unwrap();
    if !signed_in(&app, &user, &headers) {
        return unauthorized();
    }
    let conn = &store.conn;
    let read = || -> rusqlite::Result<Response> {
        let collections = conn
            .prepare(
                "select id, disclosure, server, campaign, user from donation_collections
                 where user = ?1 order by id",
            )?
            .query_map([&user], record)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let donations = of_user(conn, &user)?;
        Ok(reply(
            StatusCode::OK,
            serde_json::json!({"collections": collections, "donations": donations}),
        ))
    };
    read().unwrap_or_else(|_| not_stored())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Recipient {
    Server,
    Campaign,
}

async fn withdraw(
    State(app): State<Arc<App>>,
    UrlPath((user, id, recipient)): UrlPath<(String, String, Recipient)>,
    headers: HeaderMap,
) -> Response {
    withdraw_as(app, Owner::Account(user), id, recipient, headers).await
}

async fn withdraw_with_code(
    State(app): State<Arc<App>>,
    UrlPath((id, recipient)): UrlPath<(String, Recipient)>,
    headers: HeaderMap,
) -> Response {
    match Owner::of_code(&headers) {
        Some(owner) => withdraw_as(app, owner, id, recipient, headers).await,
        None => no_code(),
    }
}

async fn withdraw_as(
    app: Arc<App>,
    owner: Owner,
    id: String,
    recipient: Recipient,
    headers: HeaderMap,
) -> Response {
    let result =
        crate::app::spawn_blocking(move || retract_as(&app, &headers, &owner, &id, recipient))
            .await;
    match result {
        Ok(Ok(response)) => response,
        _ => not_stored(),
    }
}

fn retract_as(
    app: &App,
    headers: &HeaderMap,
    owner: &Owner,
    id: &str,
    recipient: Recipient,
) -> Result<Response, Error> {
    let store = app.store.lock().unwrap();
    if !owner.authorized(app, headers) {
        return Ok(unauthorized());
    }
    let key = owner.key();
    retract_one(&store.conn, &app.config.state_dir, key, id, recipient)
}

fn retract_one(
    conn: &Connection,
    state_dir: &Path,
    key: &str,
    id: &str,
    recipient: Recipient,
) -> Result<Response, Error> {
    match recipient {
        Recipient::Campaign => retire(conn, key, id)?,
        Recipient::Server => {
            if revoke(conn, key, id)? {
                reconcile(conn, state_dir)?;
                erase(conn, state_dir, key, id)?;
            }
        }
    }
    Ok(consent(conn, key, id)?)
}

/// Lists the ID in the public feed, for the campaign to delete.
fn retire(conn: &Connection, key: &str, id: &str) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    let owned = tx.execute(
        "update donation_collections set campaign = 'retracted' where user = ?1 and id = ?2",
        params![key, id],
    )?;
    if owned == 1 {
        tx.execute(
            "insert or ignore into donation_withdrawals (campaign_id, withdrawn_at)
             values (?1, ?2)",
            params![id, now_ms()],
        )?;
    }
    tx.commit()
}

/// Ends consent before anything is deleted. False when there is nothing left to delete.
fn revoke(conn: &Connection, key: &str, id: &str) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "update donation_collections set server = 'retracting'
         where user = ?1 and id = ?2 and server != 'retracted'",
        params![key, id],
    )?;
    Ok(changed == 1)
}

/// Deletes a revoked collection's files, then its rows. If unlinking fails, the rows still
/// name the files for a retry. The write transaction keeps another process from committing
/// an upload meanwhile.
fn erase(conn: &Connection, state_dir: &Path, key: &str, id: &str) -> Result<(), Error> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    reconcile(&tx, state_dir)?;
    // Also when no row names a file here: an upload may have reached the store meanwhile.
    tx.execute(
        "insert or ignore into donation_store_deletions (id) values (?1)",
        [id],
    )?;
    remove_files(&tx, state_dir, key, Some(id))?;
    tx.execute(
        "delete from donations where user = ?1 and device = ?2",
        params![key, id],
    )?;
    tx.execute(
        "update donation_collections set server = 'retracted' where user = ?1 and id = ?2",
        params![key, id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Retracts everything donated under a retraction code, for a donor who asks the operator,
/// also while the service runs. Returns how many collections the code owns.
pub(crate) fn retract_by_code(
    conn: &Connection,
    state_dir: &Path,
    code: &str,
    recipients: &[Recipient],
) -> Result<usize, Error> {
    let owner = Owner::hash(code).ok_or("a retraction code is 32 characters, 0-9 and a-f")?;
    let key = owner.key();
    let ids: Vec<String> = conn
        .prepare("select id from donation_collections where user = ?1")?
        .query_map([key], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in &ids {
        if recipients.contains(&Recipient::Campaign) {
            retire(conn, key, id)?;
        }
        if recipients.contains(&Recipient::Server) && revoke(conn, key, id)? {
            erase(conn, state_dir, key, id)?;
        }
    }
    Ok(ids.len())
}

fn check_upload(
    conn: &Connection,
    app: &App,
    headers: &HeaderMap,
    owner: &Owner,
    id: &str,
) -> Result<(), StatusCode> {
    if !owner.authorized(app, headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let active = conn.query_row(
        "select server = 'active' and disclosure = ?3
           and not exists (select 1 from account_removals where user = ?1)
         from donation_collections where user = ?1 and id = ?2",
        params![owner.key(), id, DISCLOSURE],
        |row| row.get::<_, bool>(0),
    );
    match active.optional() {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) => Err(StatusCode::CONFLICT),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn upload_error(status: StatusCode) -> Response {
    match status {
        StatusCode::UNAUTHORIZED => unauthorized(),
        StatusCode::NOT_FOUND => unavailable(),
        StatusCode::CONFLICT => expired(),
        _ => not_stored(),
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

fn selected_files(conn: &Connection, user: &str, id: Option<&str>) -> rusqlite::Result<Vec<i64>> {
    conn.prepare(
        "select id from donations where user = ?1 and (?2 is null or device = ?2) order by id",
    )?
    .query_map(params![user, id], |row| row.get(0))?
    .collect()
}

pub(crate) fn forget_files(conn: &Connection, state_dir: &Path, user: &str) -> Result<(), Error> {
    reconcile(conn, state_dir)?;
    remove_files(conn, state_dir, user, None)
}

fn reconcile(conn: &Connection, state_dir: &Path) -> Result<(), Error> {
    let dir = state_dir.join("donations");
    if !dir.try_exists()? {
        return Ok(());
    }
    if conn.is_autocommit() {
        finish_swaps(conn, &dir).map_err(|_| "pending donation cleanup")?;
    } else {
        // The admin command already holds a write transaction. Only the
        // committed index can decide which side of a swap should survive.
        for entry in std::fs::read_dir(&dir)? {
            let name = entry?.file_name();
            if name.to_string_lossy().starts_with(".pending-donation-") {
                return Err("pending donation cleanup".into());
            }
        }
    }
    Ok(())
}

fn remove_files(
    conn: &Connection,
    state_dir: &Path,
    user: &str,
    id: Option<&str>,
) -> Result<(), Error> {
    // A donation store deletes its copy once it can be reached; see [`drain`].
    conn.execute(
        "insert or ignore into donation_store_deletions (id)
         select distinct device from donations
         where user = ?1 and (?2 is null or device = ?2)",
        params![user, id],
    )?;
    let dir = state_dir.join("donations");
    for id in selected_files(conn, user, id)? {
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

/// The privacy page's donation items: what is stored, why, and how to withdraw.
pub(crate) fn privacy_section(config: &crate::config::Config, language: &str) -> String {
    let t = |text: &str| crate::i18n::text(text, language);
    let without_account = if without_account(config) {
        format!(
            "<li><strong>{}</strong>: {} {} {}</li>",
            t("Donations without an account"),
            t(
                "You can also donate without an account. Your device then makes a secret \
                 retraction code. We store its hash with the data above and mark the donation as \
                 made without an account, until you withdraw. This is not anonymous: the times of \
                 your reviews could identify you."
            ),
            t(
                "Whoever has the code can withdraw the donation, on the device or by writing to \
                 the contact above. Without it we cannot tell which donation is yours."
            ),
            t(
                "We never store your IP address with the donation. The server keeps the address in \
                 memory for up to an hour to limit uploads. The web server may record the address, \
                 the time and the collection ID in its access log, which is deleted after 7 days."
            ),
        )
    } else {
        String::new()
    };
    format!(
        "<li><strong>{}</strong>: {} {} {} {} {} {} {} {}</li>{without_account}",
        t("Donated review data"),
        t(
            "If you agree, all devices signed in to your account with this collection can \
             donate to AnkiQuest and Jonathan Schoreels’ RWKV campaign."
        ),
        t(
            "We store the collection ID, your choices for each recipient, the disclosure \
             version and the selected review data. File records include size, arrival time and \
             review count."
        ),
        t(
            "AnkiQuest keeps its own copy to improve scheduling and does not publish it; that \
             would need a separate question and your Yes to it. The RWKV campaign uses its copy \
             to train models, which it releases under the MIT licence. It does not publish the \
             data unless you also allow that in the app."
        ),
        t(
            "If you allow it, the campaign may publish your review history and scheduling data, \
             without card text, in a public dataset under the MIT licence. Review times could \
             identify you, and published copies cannot be recalled. Your answer applies to new \
             uploads from the device where you gave it. Changing it does not affect earlier \
             uploads: to withdraw those, message @SoundJona on Discord with your collection ID."
        ),
        t(
            "The campaign logs each upload for 90 days: the collection ID, the country, the \
             network and a hashed IP address, never the address itself. It keeps your answer \
             about publication for each upload without a time limit."
        ),
        t(
            "You can withdraw from either recipient separately. Withdrawing from AnkiQuest \
             deletes the collection’s donations here."
        ),
        t(
            "If you withdraw from the campaign or delete your account, the collection ID stays on \
             a public list of withdrawals."
        ),
        t(
            "We process donated data only because you agreed (Art. 6(1)(a) GDPR). You can withdraw \
             your consent at any time in the AnkiQuest settings. That does not affect what was \
             lawfully done with the data before."
        )
    )
}

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/donations/{user}/{id}", get(inspect).put(upload))
        .route("/api/donations/{user}", get(list))
        .route(
            "/api/donations/{user}/{id}/enrollment",
            put(enroll).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/donations/{user}/{id}/retraction/{recipient}",
            put(withdraw),
        )
        .route("/api/donations/{user}/{id}/claim", put(claim))
        .route(
            "/api/accountless-donations/{id}",
            get(inspect_with_code).put(upload_with_code),
        )
        .route(
            "/api/accountless-donations/{id}/enrollment",
            put(enroll_with_code).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/accountless-donations/{id}/retraction/{recipient}",
            put(withdraw_with_code),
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

    async fn registered(app: &Arc<App>, user: &str, token: &str, id: &str) -> String {
        let (status, record) = enroll(app, user, token, id).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        id.to_string()
    }

    // Exercise the HTTP, quota, commit and recovery paths without requiring
    // a system sandbox. No bytes from the body reach SQL.
    pub(super) fn fixture_snapshot(path: &Path, id: &str) -> Result<Option<Temp>, StorageError> {
        if path.metadata()?.len() > 64 {
            return Ok(None);
        }
        let (start, end, ease) = match std::fs::read(path)?.as_slice() {
            b"full export" => (1, 100, 3),
            b"restored backup" => (51, 100, 3),
            b"restored backup, studied on" => (51, 110, 3),
            b"newer full export" => (1, 120, 3),
            b"same count, different rows" => (121, 240, 3),
            b"conflicting id" => (1, 1, 4),
            b"an export as it comes"
            | b"example-export"
            | b"export"
            | b"first"
            | b"new"
            | b"other"
            | b"more"
            | b"hi"
            | b"hill's"
            | b"next day"
            | b"keep"
            | b"test"
            | b"one"
            | b"two" => (1, 7, 3),
            _ => return Ok(None),
        };
        let snapshot = Temp(path.with_extension("fixture"));
        let db = Connection::open(&snapshot.0)?;
        db.execute_batch(
            "create table revlog (
                 id integer primary key,
                 cid integer not null,
                 usn integer not null,
                 ease integer not null,
                 ivl integer not null,
                 lastIvl integer not null,
                 factor integer not null,
                 time integer not null,
                 type integer not null
             );
             create table col(crt);
             insert into col values (1234);
             create table notes(id, mid, flds, sfld);
             create table cards(id, nid, did, ord, type, queue, due, ivl, factor,
                                reps, lapses, left, odue, odid, flags, data);
             create table fields(ntid, ord, name text, config,
                                 primary key(ntid,ord)) without rowid;
             create table templates(ntid, ord, name, config);
             create table notetypes(id, name, config);
             create table decks(id, name, common, kind);
             create table deck_config(id, name, config);
             create table config (
                 key text not null primary key, usn integer not null,
                 mtime_secs integer not null, val blob not null
             ) without rowid;",
        )?;
        db.execute(
            "insert into config values
             ('donationCampaignCollectionId',0,0,cast(json_quote(?1) as blob))",
            [id],
        )?;
        db.execute(
            "with recursive ids(i) as (
                 select ?1 union all select i+1 from ids where i < ?2
             ) insert into revlog select i, 2, 1, ?3, 5, 3, 2500, 1000, 1 from ids",
            params![start, end, ease],
        )?;
        Ok(Some(snapshot))
    }

    fn stored_reviews(app: &Arc<App>, user: &str) -> i64 {
        let items = files(app, user);
        assert_eq!(items.len(), 1);
        let path = app.config.state_dir.join("donations").join(&items[0].0);
        let conn = Connection::open(path).unwrap();
        conn.query_row("select count(*) from reviews", [], |row| row.get(0))
            .unwrap()
    }

    /// The disclosure and review count every upload carries.
    const HEADERS: [(&str, &str); 2] = [
        ("x-ankiquest-disclosure", "1"),
        ("x-ankiquest-reviews", "7"),
    ];

    /// Uploads a synthetic export for a collection.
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
        let ids = selected_files(&app.store.lock().unwrap().conn, user, None).unwrap();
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
        let device = FIRST.to_string();
        let token = "cerro-secret";
        assert_eq!(
            enroll(&app, "cerro", token, FIRST).await.0,
            StatusCode::NOT_FOUND
        );
        let (status, _) = retract(&app, "cerro", token, FIRST, "campaign").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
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
        assert!(
            privacy_page(&app, "en")
                .await
                .contains("Nobody else receives your data.</p>")
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_donation_lists_only_the_reconciled_file_in_the_receipt_and_download() {
        let _clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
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
        assert_eq!(stored["id"], device);
        assert_eq!(stored["reviews"], 7);
        assert_eq!(stored["disclosure"], 1);
        assert_eq!(stored["received_at"], STUDY_TIME);

        // The receipt describes the merged database.
        let files = files(&app, "cerro");
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(stored["bytes"], files[0].1.len());
        assert_ne!(files[0].1, b"an export as it comes");
        assert_eq!(stored_reviews(&app, "cerro"), 7);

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
        assert_eq!(download["donations"][0]["id"], device);
        assert!(!download.to_string().contains("an export as it comes"));

        let page = privacy_page(&app, "en").await;
        assert!(
            page.contains("Donated review data"),
            "the privacy page names it"
        );
        assert!(
            page.contains("Nobody else receives your data, except the RWKV campaign"),
            "the campaign is a recipient too"
        );
        assert!(!page.contains("{{"), "every placeholder is filled");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_wrong_version_token_or_collection_is_refused_and_stores_nothing() {
        let (app, path) = donation_server();
        let cerro = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let hill = registered(&app, "hill", "hill-secret", SECOND).await;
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
        // Another player's token, another account's collection, and no token at all.
        let (status, _) = donate(&app, "cerro", "hill-secret", &cerro, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &hill, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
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
        let (app, path) = donation_server_with_limit(RESERVATION);
        let (reservation, space, file) =
            reserve_upload(&app, &Owner::Account("ana".into())).unwrap();
        let other = registered(&app, "hill", "hill-secret", SECOND).await;
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"other", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        drop(file);
        drop(reservation);
        drop(space);
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"other", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let own = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(&app, "cerro", "cerro-secret", &own, b"more", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(stored_reviews(&app, "hill"), 7);
        assert!(files(&app, "cerro").is_empty());
        let dir = app.config.state_dir.join("donations");
        let bytes = files(&app, "hill")[0].1.len() as u64;
        assert_eq!(storage_bytes(&dir).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Withdrawal releases only that account's bytes; the rejected upload can retry.
        let (status, _) = retract(&app, "hill", "hill-secret", SECOND, "server").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage_bytes(&dir).unwrap(), 0);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &own, b"more", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stored_reviews(&app, "cerro"), 7);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn replacing_a_donation_releases_capacity_for_another_account() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server_with_limit(RESERVATION + 57_344);
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"first", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let dir = app.config.state_dir.join("donations");
        let stored = storage_bytes(&dir).unwrap();
        assert_eq!(stored, 57_344);
        clock.set(STUDY_TIME + WEEK_MS);
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage_bytes(&dir).unwrap(), stored);
        assert_eq!(files(&app, "cerro").len(), 1);
        assert_eq!(stored_reviews(&app, "cerro"), 7);

        let other = registered(&app, "hill", "hill-secret", SECOND).await;
        let (status, _) = donate(&app, "hill", "hill-secret", &other, b"hi", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage_bytes(&dir).unwrap(), 2 * stored);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn quota_counts_orphaned_files_and_can_pause_all_uploads() {
        let (app, path) = donation_server_with_limit(RESERVATION);
        let dir = app.config.state_dir.join("donations");
        std::fs::create_dir_all(&dir).unwrap();
        let orphan = dir.join(".tmp-interrupted");
        std::fs::write(&orphan, b"orphan").unwrap();
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(std::fs::read(&orphan).unwrap(), b"orphan");
        cleanup(app, path);

        let (app, path) = donation_server_with_limit(0);
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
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
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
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
            answer["error"].as_str().unwrap().contains("150 MiB"),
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
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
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
    async fn one_upload_per_collection_is_accepted_per_week() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let cerro = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let hill = registered(&app, "hill", "hill-secret", SECOND).await;
        let (status, _) = donate(&app, "cerro", "cerro-secret", &cerro, b"first", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let (status, answer) =
            donate(&app, "cerro", "cerro-secret", &cerro, b"second", &HEADERS).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
        // Another player's device still uploads today.
        let (status, _) = donate(&app, "hill", "hill-secret", &hill, b"hill's", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        clock.set(STUDY_TIME + WEEK_MS);
        let (status, _) =
            donate(&app, "cerro", "cerro-secret", &cerro, b"next day", &HEADERS).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a week later the collection uploads again"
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
    async fn a_smaller_or_equal_export_cannot_erase_another_devices_history() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let token = "cerro-secret";
        registered(&app, "cerro", token, FIRST).await;
        for (week, (data, expected)) in [
            (&b"full export"[..], 100),
            (b"restored backup", 100),
            (b"restored backup, studied on", 110),
            (b"newer full export", 120),
            (b"same count, different rows", 240),
            (b"conflicting id", 241),
            (b"conflicting id", 241),
        ]
        .into_iter()
        .enumerate()
        {
            clock.set(STUDY_TIME + week as i64 * WEEK_MS);
            // The client claims seven reviews every time.
            let (status, answer) = donate(&app, "cerro", token, FIRST, data, &HEADERS).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["donation"]["reviews"], expected);
            assert_eq!(stored_reviews(&app, "cerro"), expected);
            let dir = app.config.state_dir.join("donations");
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn startup_reclaims_only_owned_reservations_and_abandoned_swaps() {
        let (app, path) = donation_server();
        let (input, space, file) = reserve_upload(&app, &Owner::Account("ana".into())).unwrap();
        drop(file);
        let dir = app.config.state_dir.join("donations");
        std::fs::write(dir.join(".tmp-interrupted"), b"unrelated").unwrap();
        std::fs::write(dir.join(".pending-donation-93"), b"").unwrap();
        std::fs::write(dir.join("93"), b"uncommitted").unwrap();
        recover(&app.store.lock().unwrap().conn, &app.config.state_dir).unwrap();
        assert!(!input.0.exists());
        assert!(!space.0.exists());
        assert!(!dir.join("93").exists());
        assert!(dir.join(".tmp-interrupted").exists());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn retraction_removes_the_collection_and_retries_are_idempotent() {
        let (app, path) = donation_server();
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        donate(&app, "cerro", "cerro-secret", &device, b"export", &HEADERS).await;
        for bad in [
            "not%20a%20uuid",
            "d4519c4e-8c1a-5d3b-9f2e-1a2b3c4d5e6f",
            "d4519c4e8c1a4d3b9f2e1a2b3c4d5e6f",
            "D4519C4E-8C1A-4D3B-9F2E-1A2B3C4D5E6F",
        ] {
            let (status, _) = enroll(&app, "cerro", "cerro-secret", bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let id = FIRST;
        let token = "cerro-secret";
        let (status, _) = retract(&app, "cerro", token, id, "server").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = retract(&app, "cerro", token, id, "campaign").await;
        assert_eq!(status, StatusCode::OK);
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
        let (status, _) = retract(&app, "cerro", token, id, "server").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = retract(&app, "cerro", token, id, "campaign").await;
        assert_eq!(status, StatusCode::OK);
        let (_, feed) = call(&app, "GET", WITHDRAWALS_PATH, "", serde_json::Value::Null).await;
        assert_eq!(feed["withdrawn"], serde_json::json!([id]));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn renaming_an_account_keeps_donation_files_with_the_rows() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = registered(&app, "ana", &ana, FIRST).await;
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let original = files(&app, "ana");
        let dir = app.config.state_dir.join("donations");
        let stable_path = dir.join(&original[0].0);
        assert_eq!(std::fs::read(&stable_path).unwrap(), original[0].1);

        let other = registered(&app, "hill", "hill-secret", SECOND).await;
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
        assert_eq!(std::fs::read(&stable_path).unwrap(), original[0].1);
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
        assert_eq!(listed["collections"][0]["id"], FIRST);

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
            selected_files(&app.store.lock().unwrap().conn, "zoe", None)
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
        let device = registered(&app, "hill", "hill-secret", SECOND).await;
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

        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"new", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(std::fs::read(dir.join(&id)).unwrap(), b"lost");
        assert_eq!(files(&app, "cerro")[0].0, id);
        assert_eq!(stored_reviews(&app, "cerro"), 7);
        assert_eq!(files(&app, "hill"), other_files);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn signing_a_device_out_deletes_nothing() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = registered(&app, "ana", &ana, FIRST).await;
        let (status, _) = donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &app,
            "POST",
            "/api/devices/ana",
            &ana,
            serde_json::json!({
                "action": "sign_out",
                "id": crate::accounts::device_id(&crate::accounts::token_hash(&ana))
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {ana}").parse().unwrap(),
        );
        let stale = retract_as(
            &app,
            &headers,
            &Owner::Account("ana".into()),
            &device,
            Recipient::Server,
        )
        .unwrap();
        assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);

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
        assert_eq!(list["donations"][0]["id"], device);
        assert_eq!(files(&app, "ana").len(), 1);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn deleting_the_account_deletes_its_donations_and_the_withdrawal_stays_listed() {
        let (app, path) = donation_server();
        let ana = crate::test_support::sign_up(&app, "ana").await;
        let device = registered(&app, "ana", &ana, FIRST).await;
        donate(&app, "ana", &ana, &device, b"export", &HEADERS).await;
        let id = FIRST;
        let (status, _) = retract(&app, "ana", &ana, id, "campaign").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = enroll(&app, "ana", &ana, SECOND).await;
        assert_eq!(status, StatusCode::OK);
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
            serde_json::json!([SECOND, id]),
            "deletion retires every ID and preserves the earlier withdrawal"
        );
        let (status, _) = enroll(&app, "hill", "hill-secret", SECOND).await;
        assert_eq!(status, StatusCode::CONFLICT);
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

        let id = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = retract(&app, "cerro", "cerro-secret", &id, "campaign").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = feed(Some(&etag)).await;
        assert_eq!(status, StatusCode::OK, "a changed feed has a new etag");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_privacy_page_translates_the_donation_notice() {
        let (app, path) = donation_server();
        let english = privacy_page(&app, "en").await;
        assert!(english.contains("Donated review data"));
        for text in [
            "does not publish it; that would need a separate question",
            "The RWKV campaign uses its copy to train models",
            "It does not publish the data unless you also allow that in the app.",
            "Review times could identify you, and published copies cannot be recalled.",
            "Changing it does not affect earlier uploads",
            "It keeps your answer about publication for each upload",
            "The campaign logs each upload for 90 days",
            "only because you agreed (Art. 6(1)(a) GDPR)",
            "except donated review data, to provide the service",
            "stays on a public list of withdrawals",
        ] {
            assert!(english.contains(text), "{text}: {english}");
        }
        for (language, translated) in [
            (
                "de",
                [
                    "Gespendete Wiederholungsdaten",
                    "nur, wenn du das in der App zusätzlich erlaubst",
                    "könnten dich identifizieren, und veröffentlichte Kopien",
                    "betrifft frühere Uploads nicht",
                    "Die Kampagne protokolliert jeden Upload 90 Tage lang",
                    "veröffentlicht sie nicht; dafür wären eine eigene Frage",
                    "nur, weil du eingewilligt hast",
                    "auf einer öffentlichen Liste der Widerrufe",
                ],
            ),
            (
                "es",
                [
                    "Datos de repaso donados",
                    "Solo publica los datos si además lo permites",
                    "podrían identificarte y las copias publicadas",
                    "Cambiarla no afecta a las anteriores",
                    "La campaña registra cada subida durante 90 días",
                    "no la publica; para eso harían falta una pregunta aparte",
                    "solo porque diste tu consentimiento",
                    "en una lista pública de retiradas",
                ],
            ),
            (
                "fr",
                [
                    "Données de révisions offertes",
                    "que si tu l’autorises aussi dans l’application",
                    "pourraient t’identifier, et les copies publiées",
                    "ne modifie pas les envois précédents",
                    "La campagne journalise chaque envoi pendant 90 jours",
                    "ne la publie pas ; il faudrait pour cela une question séparée",
                    "que parce que tu as donné ton consentement",
                    "sur une liste publique des retraits",
                ],
            ),
            (
                "pt",
                [
                    "Dados de revisões doados",
                    "Só publica os dados se também o permitires",
                    "podem identificar-te e as cópias publicadas",
                    "não afeta os envios anteriores",
                    "A campanha regista cada envio durante 90 dias",
                    "não a publica; para isso seriam precisos uma pergunta à parte",
                    "porque deste o teu consentimento",
                    "numa lista pública de retiradas",
                ],
            ),
        ] {
            let page = privacy_page(&app, language).await;
            for text in translated {
                assert!(page.contains(text), "{language}: {text}: {page}");
            }
            // The English page introduction also starts with "AnkiQuest keeps".
            let notice = privacy_section(&app.config, language);
            assert!(page.contains(&notice));
            for text in [
                "Donated review data",
                "The campaign",
                "AnkiQuest keeps",
                "We process donated",
                "public list",
            ] {
                assert!(!notice.contains(text), "{language} leaves English: {text}");
            }
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_failed_cleanup_blocks_uploads_and_retains_the_other_collection() {
        let (app, path) = donation_server();
        let token = "cerro-secret";
        for id in [FIRST, SECOND] {
            let (status, _) = enroll(&app, "cerro", token, id).await;
            assert_eq!(status, StatusCode::OK);
            let (status, _) = donate(&app, "cerro", token, id, b"test", &HEADERS).await;
            assert_eq!(status, StatusCode::OK);
        }
        let dir = app.config.state_dir.join("donations");
        let file = dir.join(&files(&app, "cerro")[0].0);
        let held = dir.join(".held");
        std::fs::rename(&file, &held).unwrap();
        std::fs::create_dir(&file).unwrap();
        let (status, _) = retract(&app, "cerro", token, FIRST, "server").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let (status, _) = donate(&app, "cerro", token, FIRST, b"late", &HEADERS).await;
        assert_eq!(status, StatusCode::CONFLICT);
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&held, &file).unwrap();
        let (status, _) = retract(&app, "cerro", token, FIRST, "server").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!file.exists());
        let current = of_user(&app.store.lock().unwrap().conn, "cerro").unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, SECOND);
        assert_eq!(stored_reviews(&app, "cerro"), 7);
        cleanup(app, path);
    }

    #[test]
    fn legacy_device_rows_are_preserved_for_an_explicit_migration() {
        let conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        conn.execute_batch(
            "insert into donations (user, device, reviews, disclosure, bytes, received_at)
             values ('ana', 'legacy', 1, 1, 9, 0);",
        )
        .unwrap();
        assert!(initialize(&conn).is_err());
        assert_eq!(of_user(&conn, "ana").unwrap()[0].id, "legacy");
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
    async fn an_in_flight_upload_cannot_survive_withdrawal() {
        let (app, path) = donation_server();
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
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
            .body(Body::from_stream(body))
            .unwrap();
        let uploader = app.clone();
        let upload =
            tokio::spawn(async move { crate::test_support::route(&uploader, request).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
            .await
            .unwrap()
            .unwrap();
        let (status, _) = retract(&app, "cerro", "cerro-secret", FIRST, "server").await;
        assert_eq!(status, StatusCode::OK);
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

    /// A client that starts an upload and never finishes it.
    fn stalled(user: &str, token: &str, id: &str) -> axum::http::Request<Body> {
        let halfway = futures_util::stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"ex"))])
            .chain(futures_util::stream::pending());
        axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/api/donations/{user}/{id}"))
            .header("authorization", format!("Bearer {token}"))
            .header("x-ankiquest-disclosure", "1")
            .header("x-ankiquest-reviews", "1")
            .body(Body::from_stream(halfway))
            .unwrap()
    }

    #[tokio::test]
    async fn an_account_uploads_one_collection_at_a_time() {
        let (app, path) = donation_server();
        for id in [FIRST, SECOND] {
            registered(&app, "cerro", "cerro-secret", id).await;
        }
        let uploader = app.clone();
        let request = stalled("cerro", "cerro-secret", FIRST);
        let upload =
            tokio::spawn(async move { crate::test_support::route(&uploader, request).await });
        let dir = app.config.state_dir.join("donations");
        while !dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none() {
            assert!(!upload.is_finished());
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Each running upload reserves space that other players then can't use.
        let second = || donate(&app, "cerro", "cerro-secret", SECOND, b"first", &HEADERS);
        let (status, answer) = second().await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
        upload.abort();
        assert!(upload.await.unwrap_err().is_cancelled());
        let (status, answer) = second().await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_stalled_upload_ends_and_frees_its_reservation() {
        let (app, path) = donation_server();
        registered(&app, "cerro", "cerro-secret", FIRST).await;
        tokio::time::pause();
        let request = stalled("cerro", "cerro-secret", FIRST);
        let limit = std::time::Duration::from_secs(2 * 60 * 60);
        let response = tokio::time::timeout(limit, crate::test_support::route(&app, request))
            .await
            .expect("the upload was still running");
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        let dir = app.config.state_dir.join("donations");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_account_donates_a_limited_number_of_collections() {
        let (app, path) = donation_server();
        let id = |index: i64| format!("d4519c4e-8c1a-4d3b-9f2e-{index:012x}");
        for index in 0..20 {
            registered(&app, "cerro", "cerro-secret", &id(index)).await;
        }
        let (status, answer) = enroll(&app, "cerro", "cerro-secret", &id(20)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
        // An enrolled collection still renews, and other accounts aren't affected.
        registered(&app, "cerro", "cerro-secret", &id(0)).await;
        registered(&app, "hill", "hill-secret", &id(20)).await;
        // A collection that no longer donates here makes room.
        let (status, _) = retract(&app, "cerro", "cerro-secret", &id(0), "server").await;
        assert_eq!(status, StatusCode::OK);
        registered(&app, "cerro", "cerro-secret", &id(21)).await;
        cleanup(app, path);
    }

    #[tokio::test]
    async fn inspection_only_offers_enrollment_for_a_fresh_id() {
        let (app, path) = donation_server();
        let token = "cerro-secret";
        let endpoint = format!("/api/donations/cerro/{FIRST}");
        let get = || call(&app, "GET", &endpoint, token, serde_json::Value::Null);
        let (status, state) = get().await;
        assert_eq!(status, StatusCode::OK);
        let fresh = serde_json::json!({"kind": "undecided"});
        assert_eq!(
            state,
            serde_json::json!({
                "id": FIRST,
                "consent": {"server": fresh, "campaign": fresh}
            })
        );
        let (status, _) = donate(&app, "cerro", token, FIRST, b"one", &HEADERS).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        registered(&app, "hill", "hill-secret", FIRST).await;
        let denied = get().await;
        assert_eq!(denied.0, StatusCode::NOT_FOUND);
        assert_eq!(
            enroll(&app, "cerro", token, FIRST).await.0,
            StatusCode::CONFLICT
        );
        let (status, _) = retract(&app, "hill", "hill-secret", FIRST, "campaign").await;
        assert_eq!(status, StatusCode::OK);
        app.store
            .lock()
            .unwrap()
            .conn
            .execute("delete from donation_collections where id = ?1", [FIRST])
            .unwrap();
        assert_eq!(get().await, denied);
        assert_eq!(
            enroll(&app, "cerro", token, FIRST).await.0,
            StatusCode::CONFLICT
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_bad_archive_or_missing_worker_leaves_the_previous_file_and_week_available() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = donation_server();
        let token = "cerro-secret";
        registered(&app, "cerro", token, FIRST).await;
        let (status, _) = donate(&app, "cerro", token, FIRST, b"one", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        let before = files(&app, "cerro");
        clock.set(STUDY_TIME + WEEK_MS);
        // No fixture matches this body. The real worker path must fail closed
        // both where the sandbox is available and where it is missing.
        let (status, _) = donate(&app, "cerro", token, FIRST, b"invalid archive", &HEADERS).await;
        assert!(matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert_eq!(files(&app, "cerro"), before);
        let dir = app.config.state_dir.join("donations");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
        let (status, _) = donate(&app, "cerro", token, FIRST, b"two", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        cleanup(app, path);
    }

    #[test]
    fn oversized_snapshots_need_a_smaller_export_not_a_retry() {
        let response = staging_error(StorageError::PayloadTooLarge, &Owner::Account("ana".into()));
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let response = staging_error(
            StorageError::InsufficientSpace,
            &Owner::Account("ana".into()),
        );
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
    }

    #[tokio::test]
    async fn the_quota_covers_both_worker_files_and_the_upload() {
        let (app, path) = donation_server_with_limit(3 * MAX_BYTES as u64 - 1);
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(&app, "cerro", "cerro-secret", &device, b"one", &HEADERS).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert!(files(&app, "cerro").is_empty());
        cleanup(app, path);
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
        assert_eq!(
            retract(&app, "hill", other, SECOND, "campaign").await,
            denied
        );
        assert_eq!(
            enroll(&app, "hill", other, FIRST).await.0,
            StatusCode::CONFLICT
        );
        assert!(
            withdrawn(&app.store.lock().unwrap().conn)
                .unwrap()
                .is_empty()
        );

        let (status, record) = retract(&app, "cerro", token, FIRST, "campaign").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["consent"]["campaign"]["kind"], "opted_out");
        assert_eq!(record["consent"]["server"]["kind"], "enrolled");
        assert_eq!(
            enroll(&app, "cerro", token, FIRST).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(enroll(&app, "cerro", token, SECOND).await.0, StatusCode::OK);
        assert_eq!(
            retract(&app, "cerro", token, FIRST, "campaign").await.1,
            record
        );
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
        assert!(
            withdrawn(&app.store.lock().unwrap().conn)
                .unwrap()
                .is_empty()
        );
        cleanup(app, path);
    }

    const CODE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_CODE: &str = "fedcba9876543210fedcba9876543210";

    /// A server that also takes donations without an account.
    fn open_server(limit: u64) -> (Arc<App>, PathBuf) {
        crate::test_support::app_with(serde_json::json!({
            "donations": true,
            "donations_without_account": true,
            "donations_without_account_limit_bytes": limit,
            "configured_tokens": "enabled",
            "users": {"cerro": {"token": "cerro-secret"}, "hill": {"token": "hill-secret"}}
        }))
    }

    const ROOM: u64 = 2 * 1024 * 1024 * 1024;

    /// A request without an account, from `ip`.
    async fn by_code(
        app: &Arc<App>,
        method: &str,
        path: &str,
        code: &str,
        body: &[u8],
        ip: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(format!("{WITHOUT_ACCOUNT_PATH}{path}"))
            .header(CODE_HEADER, code);
        for (name, value) in HEADERS {
            request = request.header(name, value);
        }
        let request = request.body(Body::from(body.to_vec())).unwrap();
        let peer = format!("{ip}:40000");
        json_response(crate::test_support::route_from(app, request, &peer).await).await
    }

    const HOME: &str = "192.0.2.1";

    async fn code_enroll(app: &Arc<App>, id: &str, code: &str) -> (StatusCode, serde_json::Value) {
        let body = br#"{"disclosure":1}"#;
        by_code(app, "PUT", &format!("{id}/enrollment"), code, body, HOME).await
    }

    async fn claim_as(
        app: &Arc<App>,
        user: &str,
        code: &str,
        id: &str,
    ) -> (StatusCode, serde_json::Value) {
        claim_with_token(app, user, &format!("{user}-secret"), code, id).await
    }

    async fn claim_with_token(
        app: &Arc<App>,
        user: &str,
        token: &str,
        code: &str,
        id: &str,
    ) -> (StatusCode, serde_json::Value) {
        let request = axum::http::Request::put(format!("/api/donations/{user}/{id}/claim"))
            .header("authorization", format!("Bearer {token}"))
            .header(CODE_HEADER, code)
            .body(Body::empty())
            .unwrap();
        json_response(crate::test_support::route(app, request).await).await
    }

    #[tokio::test]
    async fn a_code_donates_and_retracts_each_recipient() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = open_server(ROOM);
        let (status, fresh) = by_code(&app, "GET", FIRST, CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fresh["consent"]["server"]["kind"], "undecided");
        let (status, record) = code_enroll(&app, FIRST, CODE).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["owner"]["kind"], "code");
        assert_eq!(record["consent"]["campaign"]["kind"], "enrolled");
        assert_eq!(code_enroll(&app, FIRST, CODE).await.1, record);

        let (status, stored) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::OK, "{stored}");
        assert_eq!(stored["donation"]["owner"]["kind"], "code");
        assert_eq!(stored["donation"]["reviews"], 7);
        // A replayed upload is refused for a week, then replaces the file.
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        clock.set(STUDY_TIME + WEEK_MS);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"newer full export", HOME).await;
        assert_eq!(status, StatusCode::OK);
        let owner = Owner::hash(CODE).unwrap();
        assert_eq!(stored_reviews(&app, owner.key()), 120);

        let retraction = |recipient: &str| format!("{FIRST}/retraction/{recipient}");
        let (status, record) = by_code(&app, "PUT", &retraction("campaign"), CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["consent"]["campaign"]["kind"], "opted_out");
        assert_eq!(record["consent"]["server"]["kind"], "enrolled");
        assert_eq!(files(&app, owner.key()).len(), 1);
        let (status, record) = by_code(&app, "PUT", &retraction("server"), CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["consent"]["server"]["kind"], "opted_out");
        assert!(files(&app, owner.key()).is_empty());
        assert_eq!(
            std::fs::read_dir(path.join("donations")).unwrap().count(),
            0
        );
        assert_eq!(
            by_code(&app, "PUT", &retraction("server"), CODE, b"", HOME)
                .await
                .1,
            record
        );
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::CONFLICT);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_wrong_code_or_the_public_id_authorizes_nothing() {
        let (app, path) = open_server(ROOM);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::OK);
        let campaign = format!("{FIRST}/retraction/campaign");
        let server = format!("{FIRST}/retraction/server");
        for (method, path) in [
            ("GET", FIRST),
            ("PUT", FIRST),
            ("PUT", campaign.as_str()),
            ("PUT", server.as_str()),
        ] {
            let (status, _) = by_code(&app, method, path, OTHER_CODE, b"two", HOME).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
            for bad in ["", "ABCDEF0123456789ABCDEF0123456789", FIRST, "0123"] {
                let (status, _) = by_code(&app, method, path, bad, b"two", HOME).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} {bad}");
            }
        }
        assert_eq!(
            code_enroll(&app, FIRST, OTHER_CODE).await.0,
            StatusCode::CONFLICT
        );
        // An account can neither take the ID nor sign in with a code's hash.
        let token = "cerro-secret";
        let taken = enroll(&app, "cerro", token, FIRST).await;
        assert_eq!(taken.0, StatusCode::CONFLICT);
        let key = Owner::hash(CODE).unwrap().key().to_string();
        let (status, _) = retract(&app, &key, token, FIRST, "server").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(files(&app, &key).len(), 1);
        // And a code reaches nothing an account owns.
        assert_eq!(enroll(&app, "cerro", token, SECOND).await.0, StatusCode::OK);
        let (status, _) = by_code(&app, "GET", SECOND, CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_code_is_stored_only_as_a_hash_and_the_address_not_at_all() {
        let (app, path) = open_server(ROOM);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::OK);
        {
            let store = app.store.lock().unwrap();
            store
                .conn
                .execute_batch("pragma wal_checkpoint(truncate)")
                .unwrap();
            let known = std::collections::BTreeSet::from(["cerro".into(), "hill".into()]);
            let unknown = crate::privacy::unknown_players(&store.conn, &known).unwrap();
            assert!(unknown.is_empty(), "{unknown:?}");
        }
        let mut dirs = vec![path.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap().path();
                if entry.is_dir() {
                    dirs.push(entry);
                    continue;
                }
                let bytes = std::fs::read(&entry).unwrap();
                for secret in [CODE, HOME] {
                    let found = bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
                    assert!(!found, "{} has {secret}", entry.display());
                }
            }
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn switching_it_off_stops_new_donations_but_not_retraction() {
        for (donations, without) in [(true, false), (false, true)] {
            let (app, path) = crate::test_support::app_with(serde_json::json!({
                "donations": donations, "donations_without_account": without,
            }));
            let key = Owner::hash(CODE).unwrap().key().to_string();
            app.store
                .lock()
                .unwrap()
                .conn
                .execute(
                    "insert into donation_collections values (?1, ?2, 1, 'active', 'active')",
                    params![SECOND, key],
                )
                .unwrap();
            assert_eq!(
                code_enroll(&app, FIRST, CODE).await.0,
                StatusCode::NOT_FOUND
            );
            for (method, id) in [("PUT", SECOND), ("GET", FIRST)] {
                let (status, _) = by_code(&app, method, id, CODE, b"one", HOME).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
            }
            let path_of = format!("{SECOND}/retraction/server");
            let (status, _) = by_code(&app, "PUT", &path_of, CODE, b"", HOME).await;
            let expected = if donations {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(status, expected);
            let (_, listed) = call(
                &app,
                "GET",
                crate::capabilities::PATH,
                "",
                serde_json::Value::Null,
            )
            .await;
            assert!(!listed.to_string().contains(WITHOUT_ACCOUNT_FEATURE));
            assert!(
                !privacy_page(&app, "en")
                    .await
                    .contains("without an account")
            );
            cleanup(app, path);
        }
    }

    #[tokio::test]
    async fn a_private_site_takes_donations_without_an_account() {
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "private_site": true, "donations": true, "donations_without_account": true,
        }));
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let (_, listed) = call(
            &app,
            "GET",
            crate::capabilities::PATH,
            "",
            serde_json::Value::Null,
        )
        .await;
        assert!(listed.to_string().contains(WITHOUT_ACCOUNT_FEATURE));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn each_address_gets_ten_requests_an_hour() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = open_server(ROOM);
        for _ in 0..CODE_REQUESTS_PER_HOUR {
            assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        }
        let refused = StatusCode::TOO_MANY_REQUESTS;
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, refused);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, refused);
        // Retracting is never limited, and other addresses are unaffected.
        let retraction = format!("{FIRST}/retraction/campaign");
        let (status, _) = by_code(&app, "PUT", &retraction, CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", "192.0.2.2").await;
        assert_eq!(status, StatusCode::OK);
        clock.set(STUDY_TIME + 60 * 60 * 1000);
        assert_eq!(code_enroll(&app, SECOND, CODE).await.0, StatusCode::OK);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn uploads_without_an_account_share_two_places() {
        let (app, path) = open_server(ROOM);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let first = Slot::take(&app, HOME.parse().unwrap()).ok().unwrap();
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let second = Slot::take(&app, "192.0.2.2".parse().unwrap()).ok().unwrap();
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", "192.0.2.3").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        drop((first, second));
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::OK);
        assert!(app.donation_traffic.uploading.lock().unwrap().is_empty());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn donations_without_an_account_have_their_own_limits() {
        let (app, path) = open_server(BUDGET.output - 1);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        // Accounts still have room.
        let token = "cerro-secret";
        assert_eq!(enroll(&app, "cerro", token, SECOND).await.0, StatusCode::OK);
        let (status, _) = donate(&app, "cerro", token, SECOND, b"one", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        app.store
            .lock()
            .unwrap()
            .conn
            .execute(
                "with recursive n(i) as (select 1 union all select i+1 from n where i < ?1)
                 insert into donation_collections
                 select 'filler-' || i, ?2 || i, 1, 'retracted', 'retracted' from n",
                params![CODE_COLLECTIONS - 1, CODE_PREFIX],
            )
            .unwrap();
        let third = "8af9e62a-e9ba-4943-8547-0948fc9a72fe";
        let full = StatusCode::INSUFFICIENT_STORAGE;
        assert_eq!(code_enroll(&app, third, CODE).await.0, full);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        assert_eq!(enroll(&app, "cerro", token, third).await.0, StatusCode::OK);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_archive_without_an_account_is_limited_to_50_mib() {
        let (app, path) = open_server(ROOM);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let body = vec![0; CODE_ARCHIVE_BYTES as usize + 1];
        let (status, answer) = by_code(&app, "PUT", FIRST, CODE, &body, HOME).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(answer.to_string().contains("50 MiB"));
        assert_eq!(
            std::fs::read_dir(path.join("donations")).unwrap().count(),
            0
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn signing_in_later_moves_the_donation_instead_of_doubling_it() {
        let clock = FixedClock::at(STUDY_TIME);
        let (app, path) = open_server(ROOM);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::OK);
        let missing = StatusCode::NOT_FOUND;
        // Until the claim, reading the ID tells the account it isn't fresh.
        let endpoint = format!("/api/donations/cerro/{FIRST}");
        let body = serde_json::Value::Null;
        let (status, _) = call(&app, "GET", &endpoint, "cerro-secret", body).await;
        assert_eq!(status, missing);
        assert_eq!(claim_as(&app, "cerro", OTHER_CODE, FIRST).await.0, missing);
        let unproven = claim_as(&app, "cerro", "", FIRST).await;
        assert_eq!(unproven.0, StatusCode::UNAUTHORIZED);

        let (status, record) = claim_as(&app, "cerro", CODE, FIRST).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert!(record.get("owner").is_none());
        assert_eq!(record["consent"]["server"]["kind"], "enrolled");
        assert_eq!(claim_as(&app, "cerro", CODE, FIRST).await.1, record);
        assert_eq!(claim_as(&app, "hill", CODE, FIRST).await.0, missing);

        // The code is dead, and the account has the file and its week.
        let (status, _) = by_code(&app, "GET", FIRST, CODE, b"", HOME).await;
        assert_eq!(status, missing);
        assert_eq!(stored_reviews(&app, "cerro"), 7);
        let token = "cerro-secret";
        let (status, _) = donate(&app, "cerro", token, FIRST, b"two", &HEADERS).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        clock.set(STUDY_TIME + WEEK_MS);
        let (status, _) = donate(&app, "cerro", token, FIRST, b"two", &HEADERS).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(files(&app, "cerro").len(), 1);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_claim_and_late_enrollment_preserve_each_withdrawal() {
        for (off, on) in [("server", "campaign"), ("campaign", "server")] {
            let (app, path) = crate::test_support::app_with(serde_json::json!({
                "registration": true,
                "donations": true,
                "donations_without_account": true,
                "donations_without_account_limit_bytes": ROOM
            }));
            let phone = crate::test_support::sign_up(&app, "ana").await;
            let tablet = app.issue_token("ana", "Tablet").unwrap();
            assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
            let route = format!("{FIRST}/retraction/{off}");
            let (status, before) = by_code(&app, "PUT", &route, CODE, b"", HOME).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(before["consent"][off]["kind"], "opted_out");
            assert_eq!(before["consent"][on]["kind"], "enrolled");

            let (status, claimed) = claim_with_token(&app, "ana", &phone, CODE, FIRST).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(claimed["consent"], before["consent"]);

            // Neither the old code nor a delayed approval on the tablet can undo it.
            let (status, _) = code_enroll(&app, FIRST, CODE).await;
            assert_eq!(status, StatusCode::CONFLICT);
            let (status, _) = enroll(&app, "ana", &tablet, FIRST).await;
            assert_eq!(status, StatusCode::CONFLICT);
            let (status, _) = by_code(&app, "PUT", FIRST, CODE, b"one", HOME).await;
            assert_eq!(status, StatusCode::NOT_FOUND);

            let endpoint = format!("/api/donations/ana/{FIRST}");
            let body = serde_json::Value::Null;
            let (status, state) = call(&app, "GET", &endpoint, &tablet, body).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(state, claimed);
            let (status, _) = donate(&app, "ana", &tablet, FIRST, b"one", &HEADERS).await;
            let feed = withdrawn(&app.store.lock().unwrap().conn).unwrap();
            if off == "server" {
                assert_eq!(status, StatusCode::CONFLICT);
                assert!(files(&app, "ana").is_empty());
                assert!(feed.is_empty());
            } else {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(files(&app, "ana").len(), 1);
                assert_eq!(feed, [FIRST]);
            }
            cleanup(app, path);
        }
    }

    #[tokio::test]
    async fn a_claim_keeps_the_accounts_limit() {
        let (app, path) = open_server(ROOM);
        let token = "cerro-secret";
        let id = |index: i64| format!("d4519c4e-8c1a-4d3b-9f2e-{index:012x}");
        for index in 0..19 {
            registered(&app, "cerro", token, &id(index)).await;
        }
        for claimed in [FIRST, SECOND] {
            assert_eq!(code_enroll(&app, claimed, CODE).await.0, StatusCode::OK);
        }
        let (status, _) = by_code(&app, "PUT", SECOND, CODE, b"one", HOME).await;
        assert_eq!(status, StatusCode::OK);

        // The 20th collection fits, also when its claim is repeated.
        let (status, record) = claim_as(&app, "cerro", CODE, FIRST).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(claim_as(&app, "cerro", CODE, FIRST).await.1, record);

        // The next one is refused like an enrollment, and stays with its code.
        let refused = claim_as(&app, "cerro", CODE, SECOND).await;
        assert_eq!(refused.0, StatusCode::FORBIDDEN, "{}", refused.1);
        assert_eq!(refused, enroll(&app, "cerro", token, &id(20)).await);
        let missing = claim_as(&app, "cerro", OTHER_CODE, SECOND).await;
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
        let (status, record) = by_code(&app, "GET", SECOND, CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["consent"]["server"]["kind"], "enrolled");
        let owner = Owner::hash(CODE).unwrap();
        assert_eq!(files(&app, owner.key()).len(), 1);
        assert!(files(&app, "cerro").is_empty());

        // The code still withdraws it. A retracted collection takes no place.
        let retraction = format!("{SECOND}/retraction/server");
        let (status, _) = by_code(&app, "PUT", &retraction, CODE, b"", HOME).await;
        assert_eq!(status, StatusCode::OK);
        assert!(files(&app, owner.key()).is_empty());
        let (status, record) = claim_as(&app, "cerro", CODE, SECOND).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["consent"]["server"]["kind"], "opted_out");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_claim_ends_an_upload_the_code_still_has_running() {
        let (app, path) = open_server(ROOM);
        assert_eq!(code_enroll(&app, FIRST, CODE).await.0, StatusCode::OK);
        let owner = Owner::hash(CODE).unwrap();
        let headers = HeaderMap::new();
        let received = receive(&app, &headers, &owner, FIRST, Body::from("one")).await;
        let (temp, _space) = received.unwrap();
        assert_eq!(claim_as(&app, "cerro", CODE, FIRST).await.0, StatusCode::OK);
        let answer = commit(&app, &owner, &headers, FIRST, &temp).unwrap();
        assert_eq!(answer.status(), StatusCode::NOT_FOUND);
        assert!(files(&app, "cerro").is_empty());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_operator_retracts_by_code() {
        let (app, path) = open_server(ROOM);
        let owner = Owner::hash(CODE).unwrap();
        for id in [FIRST, SECOND] {
            assert_eq!(code_enroll(&app, id, CODE).await.0, StatusCode::OK);
            let (status, _) = by_code(&app, "PUT", id, CODE, b"one", HOME).await;
            assert_eq!(status, StatusCode::OK);
        }
        let store = app.store.lock().unwrap();
        let run = |code: &str, recipients: &[Recipient]| {
            retract_by_code(&store.conn, &path, code, recipients)
        };
        assert_eq!(run(OTHER_CODE, &[Recipient::Server]).unwrap(), 0);
        assert!(run(FIRST, &[Recipient::Server]).is_err());
        assert_eq!(run(CODE, &[Recipient::Campaign]).unwrap(), 2);
        assert_eq!(withdrawn(&store.conn).unwrap(), [SECOND, FIRST]);
        assert_eq!(of_user(&store.conn, owner.key()).unwrap().len(), 2);
        // An upload the service hasn't finished blocks the files, not the revocation.
        let marker = path.join("donations").join(".pending-donation-1");
        std::fs::write(&marker, b"").unwrap();
        assert!(run(CODE, &[Recipient::Server]).is_err());
        assert_eq!(of_user(&store.conn, owner.key()).unwrap().len(), 2);
        std::fs::remove_file(marker).unwrap();
        assert_eq!(run(CODE, &[Recipient::Server]).unwrap(), 2);
        assert!(of_user(&store.conn, owner.key()).unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(path.join("donations")).unwrap().count(),
            0
        );
        drop(store);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_privacy_page_explains_donations_without_an_account() {
        let (app, path) = open_server(ROOM);
        let heading = "Donations without an account";
        let english = privacy_page(&app, "en").await;
        assert!(english.contains(heading) && english.contains("not anonymous"));
        for language in ["de", "es", "fr", "pt"] {
            let page = privacy_page(&app, language).await;
            for text in [
                heading,
                "Whoever has the code",
                "We never store",
                "You can also donate",
            ] {
                assert!(!page.contains(text), "{language}: {text}");
            }
        }
        cleanup(app, path);
    }

    /// A new directory with a short path: a Unix socket's path must fit in about 100 bytes,
    /// and the temporary directory of a build sandbox is long.
    #[cfg(unix)]
    fn short_dir() -> PathBuf {
        PathBuf::from(format!(
            "/tmp/aqs-{}",
            &hex(&random_bytes("test").unwrap())[..12]
        ))
    }

    /// A donation server whose files go to a store on a Unix socket, and the store's state
    /// directory. The store isn't started: see [`start_store`].
    #[cfg(unix)]
    fn server_with_store() -> (Arc<App>, PathBuf, PathBuf) {
        let store_dir = short_dir();
        std::fs::create_dir_all(&store_dir).unwrap();
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "donations": true,
            "donation_store": store_dir.join("store.sock"),
            "configured_tokens": "enabled",
            "users": {"cerro": {"token": "cerro-secret"}}
        }));
        (app, path, store_dir)
    }

    #[cfg(unix)]
    fn start_store(dir: &Path) -> tokio::task::JoinHandle<()> {
        let router = crate::donation_store::router(dir, 10 * 1024 * 1024 * 1024).unwrap();
        let socket = dir.join("store.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        })
    }

    #[cfg(unix)]
    async fn stored_at(dir: &Path) -> Vec<crate::donation_store::Listed> {
        match crate::donation_store::client::list(&dir.join("store.sock")).await {
            crate::donation_store::client::Answer::Done(listed) => listed,
            other => panic!("the store answered {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn with_a_store_the_file_goes_there_and_the_row_stays_here() {
        let (app, path, store_dir) = server_with_store();
        let store = start_store(&store_dir);
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, body) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"full export",
            &HEADERS,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["donation"]["reviews"], 100);

        assert!(!path.join("donations").exists(), "no file on the server");
        let listed = stored_at(&store_dir).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].owner.as_str(), listed[0].id.as_str()),
            ("cerro", FIRST)
        );
        assert_eq!(listed[0].reviews, 100);
        let rows = of_user(&app.store.lock().unwrap().conn, "cerro").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].bytes, listed[0].bytes);

        // The weekly limit holds as without a store.
        let (status, _) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"newer full export",
            &HEADERS,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        store.abort();
        cleanup(app, path);
        std::fs::remove_dir_all(store_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_offline_store_asks_the_device_to_retry_later() {
        let (app, path, store_dir) = server_with_store();
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let mut request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/api/donations/cerro/{device}"))
            .header("authorization", "Bearer cerro-secret");
        for (name, value) in HEADERS {
            request = request.header(name, value);
        }
        let response = crate::test_support::route(
            &app,
            request.body(Body::from(b"full export".to_vec())).unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()[header::RETRY_AFTER],
            STORE_RETRY_SECONDS.to_string()
        );
        assert!(
            of_user(&app.store.lock().unwrap().conn, "cerro")
                .unwrap()
                .is_empty()
        );
        cleanup(app, path);
        std::fs::remove_dir_all(store_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_retraction_reaches_the_store_once_it_is_back() {
        let (app, path, store_dir) = server_with_store();
        let store = start_store(&store_dir);
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"full export",
            &HEADERS,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // The store goes offline; the retraction still ends consent here at once.
        store.abort();
        let _ = store.await;
        std::fs::remove_file(store_dir.join("store.sock")).unwrap();
        let (status, _) = retract(&app, "cerro", "cerro-secret", FIRST, "server").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            of_user(&app.store.lock().unwrap().conn, "cerro")
                .unwrap()
                .is_empty()
        );
        drain_once(&app, true).await.unwrap();
        let queued: i64 = app
            .store
            .lock()
            .unwrap()
            .conn
            .query_row("select count(*) from donation_store_deletions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(queued, 1, "kept for when the store is back");

        let store = start_store(&store_dir);
        assert_eq!(stored_at(&store_dir).await.len(), 1);
        drain_once(&app, false).await.unwrap();
        assert!(stored_at(&store_dir).await.is_empty());
        let queued: i64 = app
            .store
            .lock()
            .unwrap()
            .conn
            .query_row("select count(*) from donation_store_deletions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(queued, 0);

        store.abort();
        cleanup(app, path);
        std::fs::remove_dir_all(store_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_check_deletes_store_files_no_consent_covers() {
        let (app, path, store_dir) = server_with_store();
        let store = start_store(&store_dir);
        let device = registered(&app, "cerro", "cerro-secret", FIRST).await;
        let (status, _) = donate(
            &app,
            "cerro",
            "cerro-secret",
            &device,
            b"full export",
            &HEADERS,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // A file the server lost track of, as after restoring an older database.
        app.store
            .lock()
            .unwrap()
            .conn
            .execute("delete from donation_collections", [])
            .unwrap();
        drain_once(&app, true).await.unwrap();
        drain_once(&app, false).await.unwrap();
        assert!(stored_at(&store_dir).await.is_empty());
        store.abort();
        cleanup(app, path);
        std::fs::remove_dir_all(store_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_store_refuses_a_second_upload_in_a_week_before_reading_it() {
        use crate::donation_store::client::{Answer, keep};
        let dir = short_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let store = start_store(&dir);
        let socket = dir.join("store.sock");
        let first = keep(
            &socket,
            "cerro",
            FIRST,
            DISCLOSURE,
            STUDY_TIME,
            Body::from("full export"),
        )
        .await;
        assert!(matches!(first, Answer::Done(_)), "{first:?}");
        // Not an export: a merge would fail on it, so 429 means no merge ran.
        let again = keep(
            &socket,
            "cerro",
            FIRST,
            DISCLOSURE,
            STUDY_TIME + DAY_MS,
            Body::from("x"),
        )
        .await;
        assert_eq!(again, Answer::Refused(StatusCode::TOO_MANY_REQUESTS));
        let later = keep(
            &socket,
            "cerro",
            FIRST,
            DISCLOSURE,
            STUDY_TIME + WEEK_MS + 1,
            Body::from("newer full export"),
        )
        .await;
        assert!(matches!(later, Answer::Done(_)), "{later:?}");
        // The server moved the collection to another owner: the store follows.
        let moved = keep(
            &socket,
            "hill",
            FIRST,
            DISCLOSURE,
            STUDY_TIME + 3 * WEEK_MS,
            Body::from("full export"),
        )
        .await;
        assert!(matches!(moved, Answer::Done(_)), "{moved:?}");
        let listed = stored_at(&dir).await;
        assert_eq!((listed.len(), listed[0].owner.as_str()), (1, "hill"));
        assert_eq!(
            crate::donation_store::client::delete(&socket, FIRST).await,
            Answer::Done(())
        );
        assert!(stored_at(&dir).await.is_empty());
        store.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
