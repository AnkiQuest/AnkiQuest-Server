use crate::access::require_owner;
use crate::notifications::Outgoing;
use crate::store::{Error, Store};
use crate::{app::App, app::now_ms, web_util::store_error};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct Friend {
    user: String,
    display: String,
    enabled: bool,
    sent_today: bool,
    muted_by_me: bool,
}

#[derive(Debug, Serialize)]
struct Settings {
    receiving: bool,
    automatic_receiving: bool,
    friends: Vec<Friend>,
}

fn key(sender: &str, day: i64) -> String {
    format!("friend-nudge:{day}:{sender}")
}

fn sent(store: &Store, sender: &str, recipient: &str, day: i64) -> Result<bool, Error> {
    store.is_seen(recipient, &key(sender, day))
}

// Each selects players among the friends that `among` appends, with the other bound value
// as ?1. Every one is a primary key lookup per friend: the store lock is held meanwhile.
const RECEIVING: &str = "select user from player_settings where friend_nudges = ?1 and user in";
const BLOCKING: &str =
    "select recipient from friend_nudge_muted_senders where sender = ?1 and recipient in";
const MUTING: &str = "select recipient from silenced where sender = ?1 and recipient in";
const MUTED: &str =
    "select sender from friend_nudge_muted_senders where recipient = ?1 and sender in";
const SENT: &str = "select user from seen where key = ?1 and user in";

/// `query` with a placeholder for each of `friends`.
fn among(query: &str, friends: &[String]) -> String {
    let placeholders = vec!["?"; friends.len()].join(", ");
    format!("{query} ({placeholders})")
}

/// Friends bound per statement: SQLite's oldest default limit of 999 variables, less the
/// bound value. A circle has no maximum size.
const FRIENDS_PER_QUERY: usize = 998;

/// The `friends` that `query` selects for `value`, in batches that fit SQLite's variable limit.
fn selected(
    store: &Store,
    query: &str,
    value: &dyn rusqlite::ToSql,
    friends: &[String],
) -> Result<HashSet<String>, Error> {
    let mut found = HashSet::new();
    for batch in friends.chunks(FRIENDS_PER_QUERY) {
        let params = std::iter::once(value).chain(batch.iter().map(|f| f as &dyn rusqlite::ToSql));
        let mut statement = store.conn.prepare(&among(query, batch))?;
        for friend in statement.query_map(rusqlite::params_from_iter(params), |row| row.get(0))? {
            found.insert(friend?);
        }
    }
    Ok(found)
}

/// The three nudge choices for each of `friends`, in order — whether they are enabled to nudge
/// `sender`, whether `sender` nudged them this `day`, and whether `sender` muted them — read
/// with one bounded statement per table instead of one per friend.
fn settings_for(
    store: &Store,
    sender: &str,
    friends: &[String],
    day: i64,
) -> Result<Vec<(bool, bool, bool)>, Error> {
    if friends.is_empty() {
        return Ok(Vec::new());
    }
    let receiving = selected(store, RECEIVING, &true, friends)?;
    let blocking = selected(store, BLOCKING, &sender, friends)?;
    let muting = selected(store, MUTING, &sender, friends)?;
    let muted_by_me = selected(store, MUTED, &sender, friends)?;
    let sent_today = selected(store, SENT, &key(sender, day), friends)?;
    Ok(friends
        .iter()
        .map(|friend| {
            (
                receiving.contains(friend)
                    && !blocking.contains(friend)
                    && !muting.contains(friend),
                sent_today.contains(friend),
                muted_by_me.contains(friend),
            )
        })
        .collect())
}

fn send(
    store: &mut Store,
    sender: &str,
    display: &str,
    recipient: &str,
    now: i64,
) -> Result<StatusCode, Error> {
    if !store.friend_nudges_enabled(recipient, sender)? {
        return Ok(StatusCode::FORBIDDEN);
    }
    let day = store.clock(sender)?.day(now);
    if sent(store, sender, recipient, day)? {
        return Ok(StatusCode::CONFLICT);
    }
    // Called under the App store lock; the limit and delivery commit together.
    store.send_once(
        &Outgoing {
            to: recipient,
            from: sender,
            title: "Time for Anki?",
            body: &format!("{display} is cheering you on. Make a little time for Anki today!"),
            kind: "nudge",
        },
        &key(sender, day),
        day,
        now,
        false,
    )?;
    Ok(StatusCode::OK)
}

async fn settings(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Settings>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let store = app.store.lock().unwrap();
    let day = store.clock(&user).map_err(store_error)?.day(now_ms());
    let recipients = crate::shares::friends(&app, &store.conn, &user).map_err(store_error)?;
    let choices = settings_for(&store, &user, &recipients, day).map_err(store_error)?;
    let mut friends = Vec::new();
    for (recipient, (enabled, sent_today, muted_by_me)) in recipients.iter().zip(choices) {
        friends.push(Friend {
            display: app.display(recipient),
            enabled,
            sent_today,
            muted_by_me,
            user: recipient.clone(),
        });
    }
    friends.sort_by(|a, b| a.display.cmp(&b.display).then(a.user.cmp(&b.user)));
    Ok(Json(Settings {
        receiving: store.friend_nudges_receiving(&user).map_err(store_error)?,
        automatic_receiving: store.nudges_enabled(&user).map_err(store_error)?,
        friends,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    recipient: String,
}

async fn nudge(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<StatusCode, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let mut store = app.store.lock().unwrap();
    if request.recipient == user
        || !app.is_user(&request.recipient)
        || !app
            .connected(&store.conn, &user, &request.recipient)
            .map_err(store_error)?
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let result = send(
        &mut store,
        &user,
        &app.display(&user),
        &request.recipient,
        now_ms(),
    )
    .map_err(store_error)?;
    if result != StatusCode::OK {
        return Err(result);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receiving {
    enabled: bool,
}

async fn receiving(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Receiving>,
) -> Result<StatusCode, StatusCode> {
    require_owner(&app, &user, &headers)?;
    app.store
        .lock()
        .unwrap()
        .set_friend_nudges(&user, request.enabled)
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn automatic_receiving(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Receiving>,
) -> Result<StatusCode, StatusCode> {
    require_owner(&app, &user, &headers)?;
    app.store
        .lock()
        .unwrap()
        .set_nudges(&user, request.enabled)
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sender_receiving(
    State(app): State<Arc<App>>,
    Path((user, sender)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<Receiving>,
) -> Result<StatusCode, StatusCode> {
    require_owner(&app, &user, &headers)?;
    if sender == user || !app.is_user(&sender) {
        return Err(StatusCode::BAD_REQUEST);
    }
    app.store
        .lock()
        .unwrap()
        .set_friend_nudge_muted(&user, &sender, !request.enabled)
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/friend-nudges/{user}", get(settings).post(nudge))
        .route("/api/friend-nudges/{user}/receiving", post(receiving))
        .route(
            "/api/friend-nudges/{user}/automatic",
            post(automatic_receiving),
        )
        .route(
            "/api/friend-nudges/{user}/senders/{sender}",
            post(sender_receiving),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::cleanup;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;

    use tower::ServiceExt;

    #[tokio::test]
    async fn sender_routes_require_owner_auth_and_reject_self_or_unknown_recipients() {
        let (app, path) =
            crate::test_support::app_with(serde_json::json!({"configured_tokens": "enabled",
                "users": {
                "cerro":{"token":"cerro-secret"},"hill":{"token":"hill-secret"}
            }}));
        for (owner, token, recipient, expected) in [
            ("cerro", "", "hill", StatusCode::UNAUTHORIZED),
            ("cerro", "hill-secret", "hill", StatusCode::UNAUTHORIZED),
            ("cerro", "cerro-secret", "cerro", StatusCode::BAD_REQUEST),
            ("cerro", "cerro-secret", "missing", StatusCode::BAD_REQUEST),
            ("cerro", "cerro-secret", "hill", StatusCode::FORBIDDEN),
        ] {
            let response = routes()
                .with_state(app.clone())
                .oneshot(
                    HttpRequest::post(format!("/api/friend-nudges/{owner}"))
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(
                            serde_json::json!({"recipient":recipient}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        app.store
            .lock()
            .unwrap()
            .set_friend_nudges("hill", true)
            .unwrap();
        for expected in [StatusCode::NO_CONTENT, StatusCode::CONFLICT] {
            let response = routes()
                .with_state(app.clone())
                .oneshot(
                    HttpRequest::post("/api/friend-nudges/cerro")
                        .header("Authorization", "Bearer cerro-secret")
                        .header("Content-Type", "application/json")
                        .body(Body::from(r#"{"recipient":"hill"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn changing_friend_nudges_does_not_disable_automatic_progress_nudges() {
        let (mut store, path) = crate::test_support::temporary_store();
        store.set_nudges("hill", true).unwrap();
        let config = serde_json::from_value(serde_json::json!({"configured_tokens": "enabled",
            "users": {
            "cerro":{"token":"cerro-secret"},"hill":{"token":"hill-secret"}
        }}))
        .unwrap();
        let app = Arc::new(crate::test_support::app_from(store, config));
        let response = routes()
            .with_state(app.clone())
            .oneshot(
                HttpRequest::post("/api/friend-nudges/hill/receiving")
                    .header("Authorization", "Bearer hill-secret")
                    .header("Content-Type", "application/json")
                    .body(Body::from(r#"{"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            app.store.lock().unwrap().nudges_enabled("hill").unwrap(),
            "automatic progress reminders remain on when friend nudges are disabled"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn only_the_recipient_can_change_a_specific_friend_nudge_choice() {
        let (app, path) =
            crate::test_support::app_with(serde_json::json!({"configured_tokens": "enabled",
                "users": {
                "cerro":{"token":"cerro-secret"},"hill":{"token":"hill-secret"}
            }}));
        for (owner, sender, token, expected) in [
            ("hill", "cerro", "cerro-secret", StatusCode::UNAUTHORIZED),
            ("hill", "hill", "hill-secret", StatusCode::BAD_REQUEST),
            ("hill", "missing", "hill-secret", StatusCode::BAD_REQUEST),
            ("hill", "cerro", "hill-secret", StatusCode::NO_CONTENT),
        ] {
            let response = routes()
                .with_state(app.clone())
                .oneshot(
                    HttpRequest::post(format!("/api/friend-nudges/{owner}/senders/{sender}"))
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(r#"{"enabled":false}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        assert!(
            app.store
                .lock()
                .unwrap()
                .friend_nudge_muted("hill", "cerro")
                .unwrap()
        );
        cleanup(app, path);
    }

    #[test]
    fn nudges_require_opt_in_and_limit_each_friend_until_the_next_anki_day() {
        let (mut store, path) = crate::test_support::temporary_store();
        let now = 1_800_000_000_000;
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now).unwrap(),
            StatusCode::FORBIDDEN
        );
        assert!(
            !sent(
                &store,
                "cerro",
                "hill",
                store.clock("cerro").unwrap().day(now)
            )
            .unwrap()
        );
        store.set_friend_nudges("hill", true).unwrap();
        store.set_friend_nudges("friend", true).unwrap();
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now).unwrap(),
            StatusCode::OK
        );
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now + 1000).unwrap(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "friend", now).unwrap(),
            StatusCode::OK
        );
        assert_eq!(
            send(&mut store, "friend", "Friend", "hill", now).unwrap(),
            StatusCode::OK
        );
        let inbox = store.notifications("hill", now).unwrap();
        assert_eq!(inbox.len(), 2);
        assert_eq!(inbox[0].kind, "nudge");
        assert!(!inbox[0].sender.is_empty());
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now).unwrap(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now + 86_400_000).unwrap(),
            StatusCode::OK
        );
        cleanup(store, path);
    }

    #[test]
    fn muting_one_friend_preserves_other_friends_and_automatic_nudges() {
        let (mut store, path) = crate::test_support::temporary_store();
        let now = 1_800_000_000_000;
        store.set_nudges("hill", true).unwrap();
        store.set_friend_nudges("hill", true).unwrap();
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now).unwrap(),
            StatusCode::OK
        );
        let pending: i64 = store.conn.query_row(
            "select id from notifications where recipient = 'hill' and sender = 'cerro' and kind = 'nudge'",
            [],
            |row| row.get(0),
        ).unwrap();
        store.set_friend_nudge_muted("hill", "cerro", true).unwrap();
        assert!(!store.begin_push(pending, now).unwrap());
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now + 86_400_000).unwrap(),
            StatusCode::FORBIDDEN,
        );
        assert_eq!(
            send(&mut store, "friend", "Friend", "hill", now).unwrap(),
            StatusCode::OK
        );
        assert!(store.nudges_enabled("hill").unwrap());
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert!(store.friend_nudge_muted("hill", "cerro").unwrap());
        store
            .set_friend_nudge_muted("hill", "cerro", false)
            .unwrap();
        assert_eq!(
            send(&mut store, "cerro", "Cerro", "hill", now + 86_400_000).unwrap(),
            StatusCode::OK,
        );
        cleanup(store, path);
    }

    #[test]
    fn nudges_for_friends_answers_what_the_single_queries_do() {
        let (mut store, path) = crate::test_support::temporary_store();
        let day = 20_000;
        store.set_friend_nudges("ana", true).unwrap();
        store.set_friend_nudges("bobby", false).unwrap();
        store.set_friend_nudges("cerro", true).unwrap();
        store.set_friend_nudges("dora", true).unwrap();
        store.set_friend_nudges("hill", true).unwrap();
        // Each friend has one reason of their own to refuse hill's nudges: bobby receives
        // none, cerro muted hill's nudges, dora muted hill. hill muted bobby.
        store.set_friend_nudge_muted("cerro", "hill", true).unwrap();
        store.set_friend_nudge_muted("hill", "bobby", true).unwrap();
        store
            .conn
            .execute(
                "insert or ignore into muted_people (recipient, sender, created_at) values (?1, ?2, ?3)",
                rusqlite::params!["dora", "hill", 0],
            )
            .unwrap();
        store.mark_seen("ana", &key("hill", day)).unwrap();

        let friends = ["ana", "bobby", "cerro", "dora"].map(String::from);
        let batched = settings_for(&store, "hill", &friends, day).unwrap();
        assert_eq!(
            batched,
            [
                (true, true, false),
                (false, false, true),
                (false, false, false),
                (false, false, false),
            ]
        );
        for (friend, batched) in friends.iter().zip(batched) {
            let single = (
                store.friend_nudges_enabled(friend, "hill").unwrap(),
                sent(&store, "hill", friend, day).unwrap(),
                store.friend_nudge_muted("hill", friend).unwrap(),
            );
            assert_eq!(batched, single, "{friend}");
        }
        assert!(
            settings_for(&store, "hill", &[], day).unwrap().is_empty(),
            "no friends answers nothing"
        );
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({})).unwrap();
        cleanup(crate::test_support::app_from(store, config), path);
    }

    #[test]
    fn a_circle_larger_than_sqlites_variable_limit_keeps_each_friends_choices() {
        let (mut store, path) = crate::test_support::temporary_store();
        let day = 20_000;
        // One variable per friend plus the bound value is one more than SQLite's
        // default limit of 32,766. Neither friendships nor a circle has a maximum size.
        let friends: Vec<String> = (0..32_766).map(|i| format!("friend-{i:05}")).collect();
        let (first, last) = (&friends[0], &friends[friends.len() - 1]);
        store.set_friend_nudges(first, true).unwrap();
        store.mark_seen(first, &key("hill", day)).unwrap();
        store.set_friend_nudge_muted("hill", last, true).unwrap();

        let choices = settings_for(&store, "hill", &friends, day).unwrap();
        assert_eq!(choices.len(), friends.len());
        assert_eq!(choices[0], (true, true, false), "{first}");
        assert_eq!(choices[friends.len() - 1], (false, false, true), "{last}");
        assert!(
            choices[1..friends.len() - 1]
                .iter()
                .all(|choice| *choice == (false, false, false)),
            "the others have no choices"
        );
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({})).unwrap();
        cleanup(crate::test_support::app_from(store, config), path);
    }

    #[test]
    fn nudge_choices_are_looked_up_without_scanning_other_players() {
        let (store, path) = crate::test_support::temporary_store();
        let friends = ["ana", "bobby"].map(String::from);
        for query in [RECEIVING, BLOCKING, MUTING, MUTED, SENT] {
            let plan: Vec<String> = store
                .conn
                .prepare(&format!("explain query plan {}", among(query, &friends)))
                .unwrap()
                .query_map(["hill", "ana", "bobby"], |row| row.get("detail"))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                !plan.iter().any(|step| step.starts_with("SCAN")),
                "{query}: {plan:?}"
            );
            // `silenced` joins several tables, each with its own search.
            let searches: Vec<&String> = plan
                .iter()
                .filter(|step| step.starts_with("SEARCH"))
                .collect();
            assert!(!searches.is_empty(), "{query}: {plan:?}");
            // Both halves of a two-column key are used, not only its first column.
            let bound = if query == RECEIVING { 1 } else { 2 };
            assert!(
                searches
                    .iter()
                    .all(|step| step.matches("=?").count() == bound),
                "{query}: {plan:?}"
            );
        }
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({})).unwrap();
        cleanup(crate::test_support::app_from(store, config), path);
    }
}
