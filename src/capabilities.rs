//! What this server supports, so clients can switch features on without waiting for a deploy.

use crate::app::App;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use std::sync::Arc;

pub(crate) const PATH: &str = "/api/capabilities";

/// Names of the features clients may need to detect. Names are never renamed, and are removed
/// once no supported client release checks them (docs/mobile-api.md); new ones are added as
/// features land.
pub(crate) const FEATURES: &[&str] = &[
    "activity",
    "app_sign_in",
    "block",
    crate::companions::ART_FEATURE,
    "companion_milestones",
    crate::packs::FEATURE,
    "companion_unlocks",
    "countdowns",
    "devices",
    "display_name",
    "global_leaderboard_hide",
    "group_invites",
    "known_leaderboard",
    "messages",
    "mute",
    crate::observations::FEATURE,
    "review_ease",
    "review_offsets",
    "settings_sync",
    "share_deck_moment",
    "share_moments",
    "share_notification",
    "share_place",
    "share_undo_send",
    crate::reciprocity::FEATURE,
    crate::two_factor::FEATURE,
    "username_change",
    "wins",
];

/// The features this server supports: the stable names, plus those the operator
/// switched on.
fn features(app: &App) -> Vec<&'static str> {
    let mut names = FEATURES.to_vec();
    let switched = [
        (app.config.donations, crate::donations::FEATURE),
        (app.config.terms, crate::terms::FEATURE),
        (
            !app.config.oauth.providers().is_empty(),
            crate::oauth::APP_FEATURE,
        ),
        (
            crate::donations::without_account(&app.config),
            crate::donations::WITHOUT_ACCOUNT_FEATURE,
        ),
    ];
    for (on, feature) in switched {
        if on {
            let at = names.partition_point(|name| *name < feature);
            names.insert(at, feature);
        }
    }
    names
}

/// The configured main address, trimmed and without a trailing slash, so clients that saved
/// another address for this server can move to it.
fn public_url(app: &App) -> Option<String> {
    let url = app
        .config
        .public_url
        .as_deref()?
        .trim()
        .trim_end_matches('/');
    (!url.is_empty()).then(|| url.to_string())
}

async fn capabilities(State(app): State<Arc<App>>) -> impl IntoResponse {
    let mut body = json!({"version": 1, "features": features(&app)});
    if let Some(url) = public_url(&app) {
        body["public_url"] = url.into();
    }
    // The providers an app can sign in with, in the order the website shows them.
    let providers = app.config.oauth.providers();
    if !providers.is_empty() {
        body["sign_in_providers"] = providers.iter().map(|p| p.key()).collect();
    }
    ([(header::CACHE_CONTROL, "max-age=300")], Json(body))
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new().route(PATH, get(capabilities))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::cleanup;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn capabilities_are_public_cached_and_list_stable_names() {
        let (app, path) = crate::test_support::app_with(json!({
            "private_site": true,
            "configured_tokens": "enabled",
            "users": {"alice": {"token": "alice-token"}}
        }));
        let response = crate::router(app.clone())
            .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "max-age=300");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["version"], 1);
        let names: Vec<&str> = body["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert_eq!(names, FEATURES);
        for name in ["devices", "wins"] {
            assert!(names.contains(&name), "{name}");
        }
        for name in names {
            assert!(
                name.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{name} is snake_case"
            );
        }
        assert!(body.get("public_url").is_none());
        cleanup(app, path);
    }

    async fn public_url_answer(config: serde_json::Value) -> serde_json::Value {
        let (app, path) = crate::test_support::app_with(config);
        let response = crate::router(app.clone())
            .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        cleanup(app, path);
        body.get("public_url").cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn the_configured_main_address_is_named_without_a_trailing_slash() {
        assert_eq!(
            public_url_answer(json!({"public_url": " https://anki.example.test/ "})).await,
            "https://anki.example.test"
        );
        assert_eq!(
            public_url_answer(json!({"public_url": "https://anki.example.test"})).await,
            "https://anki.example.test"
        );
        assert!(
            public_url_answer(json!({"public_url": "  "}))
                .await
                .is_null()
        );
        assert!(public_url_answer(json!({})).await.is_null());
    }
}
