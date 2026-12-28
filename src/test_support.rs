//! Fixtures shared by the handler tests of several modules, and what those tests use.

pub(crate) use crate::app::{App, Player, next_revision, now_ms};
pub(crate) use crate::config::Config;
pub(crate) use crate::game::{self, Clock, ClockHistory, Review, Week};
pub(crate) use crate::store::Store;
use crate::study::{Upload, UploadResponse, upload};
pub(crate) use crate::{access, decks};
pub(crate) use axum::Json;
pub(crate) use axum::extract::{Path as UrlPath, State};
pub(crate) use axum::http::{HeaderMap, StatusCode, header};
pub(crate) use std::collections::HashMap;
pub(crate) use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Mutex, RwLock};

/// Wednesday 28 October 2026, 10:30 UTC: a time of day far from midnight, so a test's
/// reviews from the last hours fall on one study day.
pub(crate) const STUDY_TIME: i64 = 1_793_183_400_000;

/// Pins [`now_ms`] on the calling thread until dropped, then restores the pin it replaced,
/// so a nested clock leaves the outer one in place. Dropping also runs when a test panics,
/// so a failed test never leaves the clock pinned for the next one on its thread. The pin
/// is thread-local, so the guard is not `Send`: it cannot be dropped on another thread.
pub(crate) struct FixedClock {
    previous: Option<i64>,
    thread: std::marker::PhantomData<*const ()>,
}

impl FixedClock {
    pub(crate) fn at(now: i64) -> Self {
        Self {
            previous: crate::app::fix_now_ms(Some(now)),
            thread: std::marker::PhantomData,
        }
    }

    /// Moves the pinned clock to `now`.
    pub(crate) fn set(&self, now: i64) {
        crate::app::fix_now_ms(Some(now));
    }
}

impl Drop for FixedClock {
    fn drop(&mut self) {
        crate::app::fix_now_ms(self.previous);
    }
}

#[test]
fn fixed_clock_resets_when_a_test_panics() {
    let failed = std::panic::catch_unwind(|| {
        let _clock = FixedClock::at(STUDY_TIME);
        panic!("a failing test");
    });
    assert!(failed.is_err());
    assert_ne!(now_ms(), STUDY_TIME);
}

#[test]
fn a_nested_clock_restores_the_outer_one() {
    let _outer = FixedClock::at(STUDY_TIME);
    {
        let _inner = FixedClock::at(STUDY_TIME + 1);
        assert_eq!(now_ms(), STUDY_TIME + 1);
    }
    assert_eq!(now_ms(), STUDY_TIME);
}

/// A store in a new temporary directory; [`cleanup`] removes it.
pub(crate) fn temporary_store() -> (Store, PathBuf) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ankiquest-test-{}-{}-{}",
        std::process::id(),
        now_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    (Store::open(&path).unwrap(), path)
}

/// Drops whatever holds the store, then removes its directory.
pub(crate) fn cleanup<T>(owner: T, path: impl AsRef<Path>) {
    drop(owner);
    std::fs::remove_dir_all(path).unwrap();
}

/// An app over `store` with `config`: accounts loaded from the store, no players loaded.
/// Players `config` gives a token become accounts that keep it, as `adopt-players` makes
/// them, so a fixture can name its players and their device tokens in one place.
pub(crate) fn app_from(store: Store, mut config: Config) -> App {
    for (user, display, token) in config.adoptable() {
        crate::accounts::adopt(
            &store.conn,
            user,
            display.unwrap_or(user),
            token,
            "",
            now_ms(),
        )
        .unwrap();
    }
    config.forget_tokens();
    App {
        accounts: crate::accounts::Directory::load(&store.conn).unwrap(),
        config,
        access: access::Access::default(),
        week: Week::default(),
        store: Mutex::new(store),
        players: RwLock::new(HashMap::new()),
        standings: Default::default(),
        profiles: Default::default(),
        heartbeat: Default::default(),
        rank_weeks: Default::default(),
        crash_reports: Default::default(),
        donation_traffic: Default::default(),
    }
}

/// An app with the JSON `config` over a new temporary store.
pub(crate) fn app_with(config: serde_json::Value) -> (Arc<App>, PathBuf) {
    let (store, path) = temporary_store();
    let mut config: Config = serde_json::from_value(config).unwrap();
    config.state_dir = path.clone();
    (Arc::new(app_from(store, config)), path)
}

pub(crate) fn fixture() -> (Arc<App>, PathBuf) {
    app_with(serde_json::json!({
            "users": {
            "cerro": {"display": "Cerro", "token": "cerro-secret"},
            "hill": {"display": "hill", "token": "hill-secret"},
            "friend": {"token": "friend-secret"}
        }
    }))
}

/// `request` through the whole router, from `peer` unless it names its own `ConnectInfo`.
pub(crate) async fn route_from(
    app: &Arc<App>,
    request: axum::http::Request<axum::body::Body>,
    peer: &str,
) -> axum::response::Response {
    use tower::ServiceExt;
    crate::router(app.clone())
        .layer(axum::extract::connect_info::MockConnectInfo(
            peer.parse::<std::net::SocketAddr>().unwrap(),
        ))
        .oneshot(request)
        .await
        .unwrap()
}

pub(crate) async fn route(
    app: &Arc<App>,
    request: axum::http::Request<axum::body::Body>,
) -> axum::response::Response {
    route_from(app, request, "192.0.2.1:40000").await
}

/// A response's status and JSON body, or null when the body is not JSON.
pub(crate) async fn json_response(
    response: axum::response::Response,
) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// `method` on `path` through the whole router with `token`, and the JSON it answers.
pub(crate) async fn call(
    app: &Arc<App>,
    method: &str,
    path: &str,
    token: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(if method == "GET" {
            String::new()
        } else {
            body.to_string()
        }))
        .unwrap();
    json_response(route(app, request).await).await
}

/// Signs `user` up as an account, from an address of their own so sign-up limits stay out of
/// the way, and returns their token. The player does not answer "Public profile", so the
/// profile is private. Needs `"registration": true`.
pub(crate) async fn sign_up(app: &Arc<App>, user: &str) -> String {
    sign_up_with(app, user, serde_json::json!({})).await
}

/// [`sign_up`] for a player who ticked "Public profile".
pub(crate) async fn sign_up_public(app: &Arc<App>, user: &str) -> String {
    sign_up_with(app, user, serde_json::json!({"public": true})).await
}

async fn sign_up_with(app: &Arc<App>, user: &str, extra: serde_json::Value) -> String {
    let mut body = serde_json::json!({"user": user, "password": "long enough pw"});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/accounts")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let peer = format!("192.0.2.{}:40000", user.len());
    let (_, body) = json_response(route_from(app, request, &peer).await).await;
    body["token"].as_str().unwrap().to_string()
}

pub(crate) fn headers(user: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {user}-secret").parse().unwrap(),
    );
    headers
}

pub(crate) fn reviews_at(first: i64, count: i64) -> Vec<Review> {
    (0..count)
        .map(|index| Review {
            id: first + index * 1000,
            cid: 1_000 + index,
            last_ivl: 1,
            ivl: None,
            ease: None,
            time_ms: 8_000,
            kind: 1,
        })
        .collect()
}

pub(crate) fn with_reviews(app: &App, user: &str, count: i64) {
    app.players.write().unwrap().insert(
        user.into(),
        Player {
            reviews: Arc::new(reviews_at(now_ms() - 600_000, count)),
            observed: Default::default(),
            clock: Clock::default(),
            clock_history: ClockHistory::default(),
            freeze_policy: game::FreezePolicy::default(),
            revision: next_revision(),
        },
    );
}

pub(crate) fn sample_upload(remaining: u64, silent: bool) -> Upload {
    Upload {
        reviews: vec![],
        deleted: vec![],
        clock: Clock::default(),
        silent,
        catalog: false,
        offsets: Vec::new(),
        decks: Some(vec![decks::Snapshot {
            id: "1".into(),
            name: "Spanish".into(),
            remaining,
            reviewed_today: 3,
            day: Clock::default().day(now_ms()),
        }]),
    }
}

pub(crate) fn preferences(recipients: &[&str]) -> decks::SettingsUpdate {
    decks::SettingsUpdate {
        decks: vec![decks::Preference {
            id: "1".into(),
            enabled: true,
            recipients: recipients.iter().map(|r| (*r).into()).collect(),
        }],
        nudges: None,
        celebrations: None,
        global_leaderboard: None,
    }
}

pub(crate) fn plain_upload(reviews: Vec<Review>) -> Upload {
    Upload {
        reviews,
        deleted: vec![],
        clock: Clock::default(),
        silent: false,
        catalog: false,
        offsets: Vec::new(),
        decks: None,
    }
}

pub(crate) async fn upload_as(app: &Arc<App>, user: &str, body: Upload) -> UploadResponse {
    upload(
        State(app.clone()),
        UrlPath(user.into()),
        headers(user),
        Json(body),
    )
    .await
    .unwrap()
    .0
}

/// Records that `users` have used the app once, as their first upload would, so that
/// they can be picked as deck recipients.
pub(crate) fn used_app(app: &App, users: &[&str]) {
    let store = app.store.lock().unwrap();
    for user in users {
        store
            .conn
            .execute(
                "insert or ignore into review_syncs (user, received_at) values (?1, 0)",
                [user],
            )
            .unwrap();
    }
}
