//! The terms of use for what players send and show each other: the page, and which version each
//! player accepted. All of it exists only while the operator has `terms` switched on.

use crate::access::require_owner;
use crate::app::{App, now_ms};
use crate::store::Error;
use crate::web_util::{refuse, reply, store_error};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const FEATURE: &str = "terms";
pub(crate) const PATH: &str = "/terms";

/// The version of `static/terms.html`. Raising it asks every player again.
pub(crate) const VERSION: u32 = 1;

pub(crate) const CHANGED: &str = "The terms changed. Read them again.";

pub(crate) fn initialize(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "create table if not exists accepted_terms (
             user text not null,
             version integer not null,
             accepted_at integer not null,
             primary key (user, version)
         ) without rowid;",
    )?;
    Ok(())
}

/// The version to accept at sign-up, or `None` while terms are off.
pub(crate) fn offered(app: &App) -> Option<u32> {
    app.config.terms.then_some(VERSION)
}

/// Records that `user` accepted the current version. The first time counts.
pub(crate) fn accept(conn: &Connection, user: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "insert or ignore into accepted_terms (user, version, accepted_at) values (?1, ?2, ?3)",
        params![user, VERSION, now],
    )?;
    Ok(())
}

fn state(conn: &Connection, user: &str) -> rusqlite::Result<Value> {
    let accepted = conn
        .prepare("select 1 from accepted_terms where user = ?1 and version = ?2")?
        .exists(params![user, VERSION])?;
    Ok(json!({"version": VERSION, "accepted": accepted}))
}

async fn read(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    state(&app.store.lock().unwrap().conn, &user)
        .map(Json)
        .map_err(store_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acceptance {
    /// The version the player read.
    version: u32,
}

async fn agree(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(acceptance): Json<Acceptance>,
) -> Result<Response, StatusCode> {
    require_owner(&app, &user, &headers)?;
    if acceptance.version != VERSION {
        return Ok(refuse(StatusCode::CONFLICT, CHANGED));
    }
    let store = app.store.lock().unwrap();
    accept(&store.conn, &user, now_ms()).map_err(store_error)?;
    let state = state(&store.conn, &user).map_err(store_error)?;
    Ok(reply(StatusCode::OK, state))
}

async fn page(State(app): State<Arc<App>>) -> impl IntoResponse {
    let notice = &app.config.privacy;
    let report = if crate::reports::ENABLED {
        "You can report a player, a group or a message in the app."
    } else {
        "To report a player or something they sent, write to the contact below."
    };
    Html(
        web!("terms.html")
            .replace(
                "{{report}}",
                &format!(r#"<p data-i18n="{report}">{report}</p>"#),
            )
            .replace("{{operator}}", &notice.operator())
            .replace("{{contact}}", &notice.contact())
            .replace("{{imprint}}", &notice.imprint()),
    )
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route(PATH, get(page))
        .route("/api/terms/{user}", get(read).post(agree))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{app_with, call, cleanup, route, sign_up};
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use std::path::PathBuf;

    fn fixture(terms: bool) -> (Arc<App>, PathBuf) {
        app_with(json!({
            "registration": true,
            "private_site": true,
            "terms": terms,
            "privacy": {"operator": "Ada <Operator>", "contact": "contact@example.org"}
        }))
    }

    async fn page(app: &Arc<App>) -> (StatusCode, String) {
        let request = Request::get(PATH).body(Body::empty()).unwrap();
        let response = route(app, request).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn join(app: &Arc<App>, user: &str, terms: Value) -> (StatusCode, Value) {
        let mut body = json!({"user": user, "password": "long enough pw"});
        body["terms"] = terms;
        call(app, "POST", "/api/accounts", "", body).await
    }

    #[tokio::test]
    async fn terms_are_absent_while_switched_off() {
        let (app, path) = fixture(false);
        let ana = sign_up(&app, "ana").await;
        let (_, caps) = call(&app, "GET", "/api/capabilities", "", Value::Null).await;
        assert!(
            !caps["features"]
                .as_array()
                .unwrap()
                .contains(&json!(FEATURE))
        );
        let (_, status) = call(&app, "GET", "/auth/status", "", Value::Null).await;
        assert!(status.get("terms").is_none());
        let (status, _) = call(&app, "GET", "/api/terms/ana", &ana, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_page_is_public_and_names_the_operator() {
        let (app, path) = fixture(true);
        let (status, page) = page(&app).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Ada &lt;Operator&gt;"));
        assert!(page.contains("mailto:contact@example.org"));
        assert!(!page.contains("{{"), "every placeholder is filled");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_existing_player_accepts_the_current_version_once() {
        let (app, path) = fixture(true);
        let (_, caps) = call(&app, "GET", "/api/capabilities", "", Value::Null).await;
        assert!(
            caps["features"]
                .as_array()
                .unwrap()
                .contains(&json!(FEATURE))
        );
        // Apps from before the terms keep signing up; they are asked later.
        let ana = sign_up(&app, "ana").await;
        let url = "/api/terms/ana";
        let waiting = json!({"version": VERSION, "accepted": false});
        let (_, state) = call(&app, "GET", url, &ana, Value::Null).await;
        assert_eq!(state, waiting);

        let old = json!({"version": VERSION + 1});
        let (status, _) = call(&app, "POST", url, &ana, old).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, state) = call(&app, "GET", url, &ana, Value::Null).await;
        assert_eq!(state, waiting, "another version is not accepted");

        let current = json!({"version": VERSION});
        for _ in 0..2 {
            let (status, state) = call(&app, "POST", url, &ana, current.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(state["accepted"], true);
        }
        let export = crate::privacy::export(&app.store.lock().unwrap().conn, "ana").unwrap();
        assert_eq!(export["accepted_terms"].as_array().unwrap().len(), 1);
        let (status, _) = call(&app, "POST", url, "", current).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_new_player_accepts_at_sign_up() {
        let (app, path) = fixture(true);
        let (status, _) = join(&app, "ana", json!(VERSION + 1)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, created) = join(&app, "ana", json!(VERSION)).await;
        assert_eq!(status, StatusCode::CREATED);
        let token = created["token"].as_str().unwrap();
        let (_, state) = call(&app, "GET", "/api/terms/ana", token, Value::Null).await;
        assert_eq!(state["accepted"], true);
        cleanup(app, path);
    }
}
