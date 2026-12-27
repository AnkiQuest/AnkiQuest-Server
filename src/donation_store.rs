//! A donation store keeps the donated files on another machine than the server. The
//! server keeps accounts, consent and one row for each stored file; the store keeps the
//! files and merges each upload with the collection's previous one, as the server does
//! when it keeps them itself.
//!
//! The two talk HTTP over a Unix socket, which may reach the store through a tunnel:
//!
//! - `PUT /collections/{owner}/{id}` with an export, `x-ankiquest-disclosure` and
//!   `x-ankiquest-received-at`: merge and store it. Answers `{"reviews", "bytes"}`.
//! - `DELETE /collections/{id}`: delete the collection's file, whoever owns it. Deleting
//!   what isn't there succeeds.
//! - `GET /collections`: every stored file's owner, collection, reviews, bytes and time,
//!   never its contents.

use crate::donations::{self, BUDGET, MAX_BYTES, RESERVATION, Temp};
use crate::store::Error;
use crate::web_util::refuse;
use ankiquest_donation_history::{StorageError, UploadPlan, finish_swaps, recover_uploads};
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

/// The header with the time the server received the upload, in epoch milliseconds.
pub(crate) const RECEIVED_HEADER: &str = "x-ankiquest-received-at";
/// The header with the disclosure version the donor agreed to.
pub(crate) const DISCLOSURE_HEADER: &str = "x-ankiquest-disclosure";

pub(crate) const USAGE: &str =
    "usage: ankiquest donation-store <state directory> <socket> <storage limit in bytes>";

/// The store's own database and files.
struct Store {
    conn: Mutex<Connection>,
    dir: PathBuf,
    limit: u64,
}

/// What the store answers for a stored upload.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Stored {
    pub(crate) reviews: i64,
    pub(crate) bytes: i64,
}

/// One stored file, as `GET /collections` lists it.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(crate) owner: String,
    pub(crate) id: String,
    pub(crate) reviews: i64,
    pub(crate) bytes: i64,
    pub(crate) received_at: i64,
}

/// `ankiquest donation-store <state directory> <socket> <limit>`: serves until stopped.
pub(crate) async fn run(args: &[String]) -> Result<(), Error> {
    let [state_dir, socket, limit] = args else {
        return Err(USAGE.into());
    };
    let limit: u64 = limit.parse().map_err(|_| USAGE)?;
    let router = router(Path::new(state_dir), limit)?;
    let socket = Path::new(socket);
    match std::fs::remove_file(socket) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    {
        let listener = tokio::net::UnixListener::bind(socket)?;
        println!("ankiquest donation store listening on {}", socket.display());
        axum::serve(listener, router).await?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = router;
        Err("the donation store needs Unix sockets".into())
    }
}

/// Opens the store in `state_dir`, finishing what a stopped process left behind.
pub(crate) fn router(state_dir: &Path, limit: u64) -> Result<Router, Error> {
    let dir = state_dir.join("donations");
    std::fs::create_dir_all(&dir)?;
    let conn = Connection::open(state_dir.join("donation-store.db"))?;
    conn.pragma_update(None, "journal_mode", "wal")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    donations::initialize(&conn)?;
    recover_uploads(&conn, &dir).map_err(|_| "cannot recover donation storage")?;
    donations::sweep_reservations(&dir)?;
    let store = Arc::new(Store {
        conn: Mutex::new(conn),
        dir,
        limit,
    });
    Ok(Router::new()
        .route("/collections", get(list))
        .route("/collections/{owner}/{id}", put(keep))
        .route("/collections/{id}", axum::routing::delete(delete))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(store))
}

fn header_number(headers: &HeaderMap, name: &str) -> Option<i64> {
    headers.get(name)?.to_str().ok()?.parse().ok()
}

async fn keep(
    State(store): State<Arc<Store>>,
    UrlPath((owner, id)): UrlPath<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (Some(disclosure), Some(received_at)) = (
        header_number(&headers, DISCLOSURE_HEADER),
        header_number(&headers, RECEIVED_HEADER),
    ) else {
        return refuse(StatusCode::BAD_REQUEST, "Missing disclosure or time.");
    };
    if let Err(status) = consent(&store, &owner, &id, disclosure) {
        return status.into_response();
    }
    // The weekly limit, before the worker spends time on a merge it would refuse.
    match donations::donated_recently(&store.conn.lock().unwrap(), &owner, &id, received_at) {
        Ok(false) => {}
        Ok(true) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
    let (temp, space) = match receive(&store, body).await {
        Ok(received) => received,
        Err(status) => return status.into_response(),
    };
    let blocking = store.clone();
    tokio::task::spawn_blocking(move || {
        let _space = space;
        merge(&blocking, &owner, &id, disclosure, received_at, &temp)
    })
    .await
    .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
    .map_or_else(IntoResponse::into_response, |stored| {
        Json(stored).into_response()
    })
}

/// The store's own copy of the consent the server checked. The server decides who owns a
/// collection and may move it (a claimed code, a renamed account), so the store follows.
fn consent(store: &Store, owner: &str, id: &str, disclosure: i64) -> Result<(), StatusCode> {
    let conn = store.conn.lock().unwrap();
    let run = || -> rusqlite::Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "insert into donation_collections (id, user, disclosure, server, campaign)
             values (?1, ?2, ?3, 'active', 'active')
             on conflict (id) do update set user = excluded.user, disclosure = excluded.disclosure",
            params![id, owner, disclosure],
        )?;
        tx.execute(
            "update donations set user = ?1 where device = ?2",
            params![owner, id],
        )?;
        tx.commit()
    };
    run().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn receive(store: &Store, body: Body) -> Result<(Temp, Temp), StatusCode> {
    let (archive, space, file) = {
        let _conn = store.conn.lock().unwrap();
        let used = donations::storage_bytes(&store.dir).map_err(donations::write_error)?;
        if used.saturating_add(RESERVATION) > store.limit {
            return Err(StatusCode::INSUFFICIENT_STORAGE);
        }
        let (space, file) = donations::reserve(&store.dir, BUDGET.snapshot + BUDGET.output)?;
        drop(file);
        let (archive, file) = donations::reserve(&store.dir, BUDGET.archive)?;
        (archive, space, file)
    };
    let mut file = tokio::fs::File::from_std(file);
    let mut bytes = 0i64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        bytes += chunk.len() as i64;
        if bytes > MAX_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        file.write_all(&chunk)
            .await
            .map_err(donations::write_error)?;
    }
    file.flush().await.map_err(donations::write_error)?;
    file.set_len(bytes as u64)
        .await
        .map_err(donations::write_error)?;
    file.sync_all().await.map_err(donations::write_error)?;
    Ok((archive, space))
}

fn merge(
    store: &Store,
    owner: &str,
    id: &str,
    disclosure: i64,
    received_at: i64,
    archive: &Temp,
) -> Result<Stored, StatusCode> {
    let plan = {
        let conn = store.conn.lock().unwrap();
        finish_swaps(&conn, &store.dir).map_err(status)?;
        UploadPlan::read(&conn, owner, id, disclosure).map_err(status)?
    };
    let staged = donations::stage(plan, &store.dir, archive.path(), id).map_err(status)?;
    let mut conn = store.conn.lock().unwrap();
    finish_swaps(&conn, &store.dir).map_err(status)?;
    let stored = staged.commit(&mut conn, received_at).map_err(status)?;
    Ok(Stored {
        reviews: stored.reviews,
        bytes: stored.bytes,
    })
}

/// The answer the server turns back into its own refusal.
fn status(error: StorageError) -> StatusCode {
    match error {
        StorageError::NoConsent | StorageError::Stale => StatusCode::CONFLICT,
        StorageError::TooSoon => StatusCode::TOO_MANY_REQUESTS,
        StorageError::InsufficientSpace => StatusCode::INSUFFICIENT_STORAGE,
        StorageError::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        StorageError::InvalidExport => StatusCode::UNPROCESSABLE_ENTITY,
        StorageError::Storage | StorageError::CleanupPending => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn delete(State(store): State<Arc<Store>>, UrlPath(id): UrlPath<String>) -> StatusCode {
    tokio::task::spawn_blocking(move || erase(&store, &id))
        .await
        .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
        .map_or_else(|status| status, |()| StatusCode::NO_CONTENT)
}

/// Deletes the files, then the rows. A failed unlink keeps the rows for a retry.
/// The collection ID decides, not the owner: the server moves collections between owners
/// (a claimed code, a renamed account), and only it keeps track.
fn erase(store: &Store, id: &str) -> Result<(), StatusCode> {
    let conn = store.conn.lock().unwrap();
    finish_swaps(&conn, &store.dir).map_err(status)?;
    let run = || -> Result<(), Error> {
        let tx = rusqlite::Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let files: Vec<i64> = tx
            .prepare("select id from donations where device = ?1")?
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for file in files {
            match std::fs::remove_file(store.dir.join(file.to_string())) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        tx.execute("delete from donations where device = ?1", [id])?;
        tx.execute("delete from donation_collections where id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    };
    run().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn list(State(store): State<Arc<Store>>) -> Response {
    let conn = store.conn.lock().unwrap();
    let rows = conn
        .prepare(
            "select user, device, reviews, bytes, received_at from donations
             order by user, device",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok(Listed {
                        owner: row.get(0)?,
                        id: row.get(1)?,
                        reviews: row.get(2)?,
                        bytes: row.get(3)?,
                        received_at: row.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
    match rows {
        Ok(rows) => Json(rows).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The server's side of the protocol.
pub(crate) mod client {
    use super::{DISCLOSURE_HEADER, Listed, RECEIVED_HEADER, Stored};
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use std::path::Path;

    /// What became of a request to the store.
    #[derive(Debug, PartialEq, Eq)]
    #[cfg_attr(not(unix), allow(dead_code, reason = "only Unix reaches a store"))]
    pub(crate) enum Answer<T> {
        Done(T),
        /// The store answered with this refusal.
        Refused(StatusCode),
        /// The store couldn't be reached, or the connection broke.
        Offline,
    }

    async fn send(socket: &Path, request: Request<Body>) -> Answer<(StatusCode, Vec<u8>)> {
        #[cfg(not(unix))]
        {
            let _ = (socket, request);
            Answer::Offline
        }
        #[cfg(unix)]
        {
            send_unix(socket, request).await
        }
    }

    #[cfg(unix)]
    async fn send_unix(socket: &Path, request: Request<Body>) -> Answer<(StatusCode, Vec<u8>)> {
        use http_body_util::BodyExt;
        use hyper_util::rt::TokioIo;
        let Ok(stream) = tokio::net::UnixStream::connect(socket).await else {
            return Answer::Offline;
        };
        let Ok((mut sender, connection)) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
        else {
            return Answer::Offline;
        };
        tokio::spawn(connection);
        let Ok(response) = sender.send_request(request).await else {
            return Answer::Offline;
        };
        let status = response.status();
        match response.into_body().collect().await {
            Ok(body) => Answer::Done((status, body.to_bytes().to_vec())),
            Err(_) => Answer::Offline,
        }
    }

    fn path(owner: &str, id: &str) -> String {
        // Owners are usernames or `code:` and a hex hash, and IDs are UUIDs: nothing to
        // escape in a path segment.
        format!("/collections/{owner}/{id}")
    }

    fn done<T: serde::de::DeserializeOwned>(answer: Answer<(StatusCode, Vec<u8>)>) -> Answer<T> {
        match answer {
            Answer::Done((StatusCode::OK, body)) => serde_json::from_slice(&body)
                .map_or(Answer::Refused(StatusCode::BAD_GATEWAY), Answer::Done),
            Answer::Done((status, _)) | Answer::Refused(status) => Answer::Refused(status),
            Answer::Offline => Answer::Offline,
        }
    }

    /// Streams one upload to the store.
    pub(crate) async fn keep(
        socket: &Path,
        owner: &str,
        id: &str,
        disclosure: i64,
        received_at: i64,
        body: Body,
    ) -> Answer<Stored> {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(path(owner, id))
            .header("host", "donation-store")
            .header(DISCLOSURE_HEADER, disclosure)
            .header(RECEIVED_HEADER, received_at)
            .body(body)
            .expect("a request from known parts");
        done(send(socket, request).await)
    }

    /// Deletes one collection's file at the store.
    pub(crate) async fn delete(socket: &Path, id: &str) -> Answer<()> {
        let request = Request::builder()
            .method(Method::DELETE)
            .uri(format!("/collections/{id}"))
            .header("host", "donation-store")
            .body(Body::empty())
            .expect("a request from known parts");
        match send(socket, request).await {
            Answer::Done((StatusCode::NO_CONTENT, _)) => Answer::Done(()),
            Answer::Done((status, _)) | Answer::Refused(status) => Answer::Refused(status),
            Answer::Offline => Answer::Offline,
        }
    }

    /// Everything the store holds.
    pub(crate) async fn list(socket: &Path) -> Answer<Vec<Listed>> {
        let request = Request::builder()
            .uri("/collections")
            .header("host", "donation-store")
            .body(Body::empty())
            .expect("a request from known parts");
        done(send(socket, request).await)
    }
}
