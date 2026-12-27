//! A player's own study: profile, history, previews, and uploading reviews.

use crate::access::authorized;
use crate::access::require_owner;
use crate::app::{App, Player, mark_events_seen, now_ms};
use crate::game::{Clock, Profile, Review};
use crate::store::{ReviewChanges, ReviewState, VersionConflict};
use crate::web_util::{failed_for, store_error};
use crate::{access, challenges, decks, feedback, game, goals, i18n};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

pub(crate) const MAX_PENDING: usize = 5000;

pub(crate) async fn profile(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
) -> Result<Json<Profile>, StatusCode> {
    let owner = authorized(&app, &user, &headers);
    let language = {
        let store = app.store.lock().unwrap();
        if owner {
            i18n::owned(&headers, &store, &user)
        } else {
            i18n::selected(&headers, &store, &user)
        }
    }
    .map_err(store_error)?;
    let viewer = access::viewer(&app, &headers);
    if !app
        .visible(&app.store.lock().unwrap().conn, &viewer, &user)
        .map_err(store_error)?
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut profile = app.profile(&user).ok_or(StatusCode::NOT_FOUND)?;
    if owner {
        profile.goal = Some(
            goals::view(&app.store.lock().unwrap().conn, &user, &profile).map_err(store_error)?,
        );
    }
    i18n::profile(&mut profile, &language);
    Ok(Json(profile))
}

#[derive(Deserialize, Default)]
struct StudyQuery {
    year: Option<i32>,
}

#[derive(Serialize)]
struct StudySession {
    started_at: i64,
    ended_at: i64,
    reviews: u64,
    time_ms: i64,
    new_cards: u64,
}

#[derive(Serialize)]
struct StudyHistory {
    year: i32,
    years: Vec<i32>,
    days: Vec<game::HistoryDay>,
    last_review_at: Option<i64>,
    last_received_at: Option<i64>,
    latest_session: Option<StudySession>,
}

fn latest_study_session(player: &Player) -> Option<StudySession> {
    let last = player.reviews.last()?;
    let day = player.clock_history.day(last.id);
    let mut session = StudySession {
        started_at: last.id,
        ended_at: last.id,
        reviews: 0,
        time_ms: 0,
        new_cards: 0,
    };
    let mut next_at = last.id;
    let mut new_cards = HashSet::new();
    for review in player.reviews.iter().rev() {
        if player.clock_history.day(review.id) != day
            || next_at.saturating_sub(review.id) >= game::SESSION_GAP_MS
        {
            break;
        }
        session.started_at = review.id;
        session.reviews += 1;
        session.time_ms = session.time_ms.saturating_add(review.time_ms.max(0));
        if review.kind == 0 && new_cards.insert(review.cid) {
            session.new_cards += 1;
        }
        next_at = review.id;
    }
    Some(session)
}

/// Years the history and community pages can show.
pub(crate) fn valid_year(year: i32) -> bool {
    (1970..=2100).contains(&year)
}

async fn study_history(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    Query(query): Query<StudyQuery>,
    headers: HeaderMap,
) -> Result<Json<StudyHistory>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let (current_year, latest_session) = {
        let players = app.players.read().unwrap();
        let player = players.get(&user);
        let day = player.map_or_else(
            || now_ms().div_euclid(game::DAY_MS),
            |player| player.clock.day(now_ms()),
        );
        let year = game::date_string(day)
            .get(..4)
            .and_then(|value| value.parse().ok())
            .unwrap_or(1970);
        (year, player.and_then(latest_study_session))
    };
    let year = query.year.unwrap_or(current_year);
    if !valid_year(year) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let profile = app.profile(&user);
    let (years, days) = profile.as_ref().map_or_else(
        || (Vec::new(), Vec::new()),
        |profile| {
            let years: BTreeSet<_> = profile
                .history
                .iter()
                .filter_map(|day| day.date.get(..4)?.parse::<i32>().ok())
                .collect();
            let days = profile
                .history
                .iter()
                .filter(|day| day.date.starts_with(&year.to_string()))
                .cloned()
                .collect();
            (years.into_iter().rev().collect(), days)
        },
    );
    let last_received_at = app
        .store
        .lock()
        .unwrap()
        .last_review_sync(&user)
        .map_err(store_error)?;
    Ok(Json(StudyHistory {
        year,
        years,
        days,
        last_review_at: profile
            .as_ref()
            .and_then(|p| (p.last_review_id > 0).then_some(p.last_review_id)),
        last_received_at,
        latest_session,
    }))
}

#[derive(Deserialize)]
pub(crate) struct Pending {
    pub(crate) reviews: Vec<Review>,
    /// The newest review the client already showed feedback for.
    pub(crate) seen_through: Option<i64>,
}

pub(crate) async fn preview(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    Json(pending): Json<Pending>,
) -> Result<Json<UploadResponse>, StatusCode> {
    if pending.reviews.len() > MAX_PENDING {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if !authorized(&app, &user, &headers)
        && !app
            .visible(
                &app.store.lock().unwrap().conn,
                &access::viewer(&app, &headers),
                &user,
            )
            .map_err(store_error)?
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut profile = app
        .preview(&user, &pending.reviews)
        .ok_or(StatusCode::NOT_FOUND)?;
    let before = pending.seen_through.and_then(|seen| {
        let shown: Vec<Review> = pending
            .reviews
            .iter()
            .filter(|review| review.id <= seen)
            .copied()
            .collect();
        app.preview(&user, &shown)
    });
    let mut feedback = feedback::feedback(before.as_ref(), &profile, &[]);
    let language =
        i18n::selected(&headers, &app.store.lock().unwrap(), &user).map_err(store_error)?;
    i18n::profile(&mut profile, &language);
    i18n::feedback(&mut feedback, &language);
    Ok(Json(UploadResponse {
        review_states: None,
        profile,
        announced: Vec::new(),
        feedback,
    }))
}

#[derive(Deserialize)]
#[serde(from = "RawUpload")]
pub(crate) struct Upload {
    pub(crate) reviews: Vec<Review>,
    /// `(review id, offset_west_min)` for the reviews the client stamped with the clock
    /// they were made on; see [`Store::upsert_stamped`](crate::store::Store::upsert_stamped).
    pub(crate) offsets: Vec<(i64, i64)>,
    #[serde(default)]
    pub(crate) deleted: Vec<i64>,
    /// Only explicit changes carry the last revision the player saw.
    pub(crate) review_actions: Option<BTreeMap<i64, String>>,
    pub(crate) clock: Clock,
    #[serde(default)]
    pub(crate) silent: bool,
    pub(crate) decks: Option<Vec<decks::Snapshot>>,
    #[serde(default)]
    pub(crate) catalog: bool,
}

/// A review row as uploaded: the row, and optionally the UTC offset (minutes west, like
/// `clock`) of the device when the review was made. Clients stamp a review only when they
/// saw it answered; a row synced in from another device is sent without one.
#[derive(Deserialize)]
struct UploadedReview {
    #[serde(flatten)]
    review: Review,
    #[serde(default)]
    offset_west_min: Option<i64>,
}

#[derive(Deserialize)]
struct RawUpload {
    review_actions: Option<BTreeMap<i64, String>>,
    reviews: Vec<UploadedReview>,
    #[serde(default)]
    deleted: Vec<i64>,
    clock: Clock,
    #[serde(default)]
    silent: bool,
    decks: Option<Vec<decks::Snapshot>>,
    #[serde(default)]
    catalog: bool,
}

impl From<RawUpload> for Upload {
    fn from(raw: RawUpload) -> Self {
        let offsets = raw
            .reviews
            .iter()
            // Excluded rows cannot date a different answer with the same timestamp.
            .filter(|row| row.review.kind < 4)
            .filter_map(|row| Some((row.review.id, row.offset_west_min?)))
            .collect();
        Self {
            review_actions: raw.review_actions,
            reviews: raw.reviews.into_iter().map(|row| row.review).collect(),
            offsets,
            deleted: raw.deleted,
            clock: raw.clock,
            silent: raw.silent,
            decks: raw.decks,
            catalog: raw.catalog,
        }
    }
}

/// The player's profile, plus any deck completion this upload just announced.
#[derive(Debug, Serialize)]
pub(crate) struct UploadResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) review_states: Option<BTreeMap<i64, ReviewState>>,
    #[serde(flatten)]
    pub(crate) profile: Profile,
    pub(crate) announced: Vec<decks::Announcement>,
    pub(crate) feedback: feedback::Feedback,
}

pub(crate) async fn upload(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    Json(upload): Json<Upload>,
) -> Result<Json<UploadResponse>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    if upload.reviews.len() > MAX_PENDING || upload.deleted.len() > MAX_PENDING {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if let Some(actions) = &upload.review_actions {
        if actions.len() > MAX_PENDING {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let mut sent = HashSet::new();
        if upload.reviews.iter().any(|r| !sent.insert(r.id)) {
            return Err(StatusCode::BAD_REQUEST);
        }
        sent.extend(upload.deleted.iter().copied());
        if actions.iter().any(|(id, rev)| {
            !sent.contains(id)
                || rev.len() != 32
                || !rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    if upload
        .decks
        .as_ref()
        .is_some_and(|decks| decks.len() > decks::MAX_DECKS)
    {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if !decks::valid_clock(upload.clock)
        || upload.offsets.iter().any(|(_, offset)| {
            !decks::valid_clock(Clock {
                offset_west_min: *offset,
                rollover_hour: upload.clock.rollover_hour,
            })
        })
        || upload
            .decks
            .as_ref()
            .is_some_and(|decks| !decks::valid_snapshots(decks))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Recording an upload locks the store and works out the player's profile, so it runs
    // on a blocking thread rather than on one of the runtime's workers.
    crate::app::spawn_blocking(move || record_upload(&app, &user, &headers, upload))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
}

fn record_upload(
    app: &App,
    user: &str,
    headers: &HeaderMap,
    upload: Upload,
) -> Result<UploadResponse, StatusCode> {
    let mut reviews: Vec<Review> = upload.reviews.into_iter().filter(|r| r.kind < 4).collect();
    let mut deleted = deletions(&reviews, upload.deleted);
    let store_error = failed_for("upload for", user);
    let known = app
        .store
        .lock()
        .unwrap()
        .is_known(user)
        .map_err(store_error)?;
    let silent = upload.silent || !known;
    // Profiles need only the cached players, so they are worked out without the store lock.
    let before = if silent { None } else { app.profile(user) };
    let (announced, changed, states) = {
        let mut store = app.store.lock().unwrap();
        // A blocking upload can outlive its request and race a rename.
        require_owner(app, user, headers)?;
        let changes = ReviewChanges {
            reviews: &reviews,
            offsets: &upload.offsets,
            deleted: &deleted,
            actions: upload.review_actions.as_ref(),
        };
        let decisions = store
            .upsert_stamped(user, changes, upload.clock)
            .map_err(|error| {
                if error.is::<VersionConflict>() {
                    StatusCode::CONFLICT
                } else {
                    store_error(error)
                }
            })?;
        // The player cache must see exactly the rows the transaction accepted.
        reviews.retain(|row| !decisions.skipped.contains(&row.id));
        deleted.retain(|id| !decisions.skipped.contains(id));
        if !deleted.is_empty() {
            log_info!(user: user, "an upload removed {} undone reviews", deleted.len());
        }
        let mut announced = Vec::new();
        if let Some(decks) = &upload.decks {
            // Until the player accepts the terms, friends hear of no finished deck, now or later.
            let quiet = silent
                || !crate::terms::may_post(app, &store.conn, user)
                    .map_err(|error| store_error(error.into()))?;
            announced = store
                .record_decks(
                    user,
                    &app.display(user),
                    decks,
                    upload.clock,
                    quiet,
                    now_ms(),
                )
                .map_err(store_error)?;
            if upload.catalog {
                store.prune_decks(user, decks).map_err(store_error)?;
            }
        }
        let changed = app
            .apply_upload(&store, user, &reviews, &deleted)
            .map_err(store_error)?;
        challenges::refresh_member(&mut store, &app.participants(), now_ms(), user)
            .map_err(store_error)?;
        (announced, changed, decisions.states)
    };
    let review_states = upload.review_actions.map(|_| states);
    let upload = Recorded {
        before,
        changed,
        silent,
        announced,
    };
    let mut response = answer_upload(app, user, headers, upload)?;
    response.review_states = review_states;
    Ok(response)
}

/// What recording an upload of study did, for [`answer_upload`].
pub(crate) struct Recorded {
    /// The profile before the upload; none for a silent one.
    pub(crate) before: Option<Profile>,
    /// Whether the player's study or clock changed.
    pub(crate) changed: bool,
    /// Whether the upload's events are taken as seen instead of announced.
    pub(crate) silent: bool,
    pub(crate) announced: Vec<decks::Announcement>,
}

/// The answer to an upload of study: the new profile with the feedback on what it changed.
pub(crate) fn answer_upload(
    app: &App,
    user: &str,
    headers: &HeaderMap,
    upload: Recorded,
) -> Result<UploadResponse, StatusCode> {
    let store_error = failed_for("upload for", user);
    let Recorded {
        before,
        changed,
        silent,
        announced,
    } = upload;

    // An upload that added nothing leaves the profile as it was, so it is worked out once.
    let mut profile = match &before {
        Some(before) if !changed => before.clone(),
        _ => app.profile(user).ok_or(StatusCode::NOT_FOUND)?,
    };
    let store = app.store.lock().unwrap();
    require_owner(app, user, headers)?;
    if silent {
        mark_events_seen(&store, user, &profile).map_err(store_error)?;
    }

    // Companions earned by this upload are granted now; the worker announces them.
    crate::companions::moments(&store, user, &profile).map_err(store_error)?;
    profile.goal =
        Some(goals::view(&store.conn, user, &profile).map_err(|e| store_error(e.into()))?);
    let mut feedback = feedback::feedback(before.as_ref(), &profile, &announced);
    let language = i18n::owned(headers, &store, user).map_err(store_error)?;
    drop(store);
    i18n::profile(&mut profile, &language);
    i18n::feedback(&mut feedback, &language);
    Ok(UploadResponse {
        review_states: None,
        profile,
        announced,
        feedback,
    })
}
/// The ids an upload asks to remove, less any review the same upload sends: a review the client
/// still has is never deleted, whatever its list of undone answers says.
fn deletions(reviews: &[Review], deleted: Vec<i64>) -> Vec<i64> {
    let sent: std::collections::HashSet<i64> = reviews.iter().map(|r| r.id).collect();
    deleted
        .into_iter()
        .filter(|id| !sent.contains(id))
        .collect()
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/profile/{user}", get(profile))
        .route("/api/study/{user}", get(study_history))
        .route("/api/preview/{user}", post(preview))
        .route("/api/reviews/{user}", post(upload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::load_player;
    use crate::decks::get_decks;
    use crate::decks::set_decks;
    use crate::inbox::get_notifications;
    use crate::test_support::*;

    #[test]
    fn stale_upload_cannot_write() {
        let (app, path) = fixture();
        let upload = plain_upload(reviews_at(now_ms() - 10_000, 1));
        let reply = record_upload(&app, "cerro", &headers("hill"), upload);
        assert!(matches!(reply, Err(StatusCode::UNAUTHORIZED)));
        assert!(
            app.store
                .lock()
                .unwrap()
                .reviews("cerro")
                .unwrap()
                .is_empty()
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn personal_history_requires_owner_and_uses_anki_days_and_review_gaps() {
        let (app, _path) = fixture();
        let at = |hour: &str| {
            chrono::DateTime::parse_from_rfc3339(&format!("2026-09-25T{hour}:00Z"))
                .unwrap()
                .timestamp_millis()
        };
        {
            let mut store = app.store.lock().unwrap();
            let reviews = [
                (at("03:59"), 1, 1),
                (at("04:01"), 2, 1),
                (at("04:10"), 3, 0),
                (at("04:12"), 3, 1),
            ]
            .map(|(id, cid, kind)| Review {
                id,
                cid,
                kind,
                last_ivl: 1,
                ivl: None,
                ease: None,
                time_ms: 30_000,
            });
            store
                .upsert("cerro", &reviews, &[], Clock::default())
                .unwrap();
            app.players
                .write()
                .unwrap()
                .insert("cerro".into(), load_player(&store, "cerro").unwrap());
        }
        assert_eq!(
            study_history(
                State(app.clone()),
                UrlPath("cerro".into()),
                Query(StudyQuery { year: Some(2026) }),
                headers("hill")
            )
            .await
            .err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            study_history(
                State(app.clone()),
                UrlPath("cerro".into()),
                Query(StudyQuery { year: Some(1800) }),
                headers("cerro")
            )
            .await
            .err(),
            Some(StatusCode::BAD_REQUEST)
        );
        let Json(history) = study_history(
            State(app),
            UrlPath("cerro".into()),
            Query(StudyQuery { year: Some(2026) }),
            headers("cerro"),
        )
        .await
        .unwrap();
        assert!(history.last_received_at.is_some());
        assert_eq!(history.last_review_at, Some(at("04:12")));
        assert_eq!(
            history
                .days
                .iter()
                .find(|day| day.date == "2026-09-24")
                .unwrap()
                .reviews,
            1
        );
        assert_eq!(
            history
                .days
                .iter()
                .find(|day| day.date == "2026-09-25")
                .unwrap()
                .reviews,
            3
        );
        let session = history.latest_session.unwrap();
        assert_eq!(
            (session.started_at, session.ended_at),
            (at("04:10"), at("04:12"))
        );
        assert_eq!(
            (session.reviews, session.time_ms, session.new_cards),
            (2, 60_000, 1)
        );
    }

    #[tokio::test]
    async fn the_upload_reports_what_it_just_announced() {
        let (app, path) = fixture();
        crate::test_support::used_app(&app, &["cerro", "hill", "friend"]);
        let send = |body: Upload| {
            let app = app.clone();
            async move {
                upload(
                    State(app),
                    UrlPath("cerro".into()),
                    headers("cerro"),
                    Json(body),
                )
                .await
                .unwrap()
                .0
            }
        };
        assert!(send(sample_upload(2, false)).await.announced.is_empty());
        let _ = set_decks(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(preferences(&["hill"])),
        )
        .await
        .unwrap();

        let announced = send(sample_upload(0, false)).await.announced;
        assert_eq!(announced.len(), 1);
        assert_eq!(announced[0].deck, "Spanish");
        assert_eq!(announced[0].recipients, 1);
        assert!(
            send(sample_upload(0, false)).await.announced.is_empty(),
            "a deck is only announced once a day"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn uploaded_reviews_can_say_which_clock_they_were_made_on() {
        let (app, path) = fixture();
        let now = crate::app::now_ms();
        let row = |id: i64, offset: Option<i64>| {
            let mut row = serde_json::json!({
                "id": id, "cid": 1, "last_ivl": 0, "ivl": 1, "time_ms": 5000, "kind": 1
            });
            if let Some(offset) = offset {
                row["offset_west_min"] = offset.into();
            }
            row
        };
        let body = |rows: Vec<serde_json::Value>| -> Upload {
            serde_json::from_value(serde_json::json!({
                "reviews": rows, "clock": {"offset_west_min": -60, "rollover_hour": 4}
            }))
            .unwrap()
        };
        let parsed = body(vec![row(now - 3_000, Some(180)), row(now - 2_000, None)]);
        assert!(parsed.review_actions.is_none());
        assert_eq!(parsed.reviews.len(), 2);
        assert_eq!(parsed.offsets, vec![(now - 3_000, 180)]);
        let rejected = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(body(vec![row(now - 1_000, Some(5_000))])),
        )
        .await;
        assert_eq!(rejected.err(), Some(StatusCode::BAD_REQUEST));
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(body(vec![
                row(now - 7_200_000, Some(180)),
                row(now - 3_600_000, Some(-60)),
            ])),
        )
        .await
        .unwrap();
        let history = app.store.lock().unwrap().clock_history("cerro").unwrap();
        assert_eq!(history.at(now - 7_200_000).offset_west_min, 180);
        assert_eq!(history.at(now - 3_600_000).offset_west_min, -60);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn legacy_and_silent_uploads_and_previews_do_not_publish_completion() {
        let (app, path) = fixture();
        crate::test_support::used_app(&app, &["cerro", "hill", "friend"]);
        let legacy: Upload = serde_json::from_value(serde_json::json!({
            "reviews": [], "clock": {"offset_west_min": 0, "rollover_hour": 4}
        }))
        .unwrap();
        assert!(legacy.decks.is_none());
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(legacy),
        )
        .await
        .unwrap();
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(sample_upload(2, false)),
        )
        .await
        .unwrap();
        let _ = set_decks(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(preferences(&["hill"])),
        )
        .await
        .unwrap();
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(sample_upload(0, true)),
        )
        .await
        .unwrap();
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(sample_upload(0, false)),
        )
        .await
        .unwrap();
        let _ = preview(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(Pending {
                reviews: vec![],
                seen_through: None,
            }),
        )
        .await
        .unwrap();
        assert!(
            get_notifications(State(app.clone()), UrlPath("hill".into()), headers("hill"))
                .await
                .unwrap()
                .0
                .is_empty()
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn finished_decks_are_announced_only_after_accepting_the_terms() {
        for (accepts, expected) in [(false, 0), (true, 1)] {
            let (mut app, path) = fixture();
            Arc::get_mut(&mut app).unwrap().config.terms = true;
            crate::test_support::used_app(&app, &["cerro", "hill", "friend"]);
            upload_as(&app, "cerro", sample_upload(2, false)).await;
            let _ = set_decks(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(preferences(&["hill"])),
            )
            .await
            .unwrap();
            if accepts {
                let store = app.store.lock().unwrap();
                crate::terms::accept(&store.conn, "cerro", now_ms()).unwrap();
            }
            upload_as(&app, "cerro", sample_upload(0, false)).await;
            let heard = app.store.lock().unwrap().notifications("hill", now_ms());
            assert_eq!(heard.unwrap().len(), expected, "accepts: {accepts}");
            cleanup(app, path);
        }
    }

    fn versioned(reviews: Vec<Review>) -> Upload {
        Upload {
            review_actions: Some(BTreeMap::new()),
            ..plain_upload(reviews)
        }
    }

    #[test]
    fn excluded_review_cannot_date_a_different_answer() {
        let body: Upload = serde_json::from_value(serde_json::json!({
            "reviews":[
                {"id":123,"cid":1,"last_ivl":0,"time_ms":0,"kind":4,"offset_west_min":180},
                {"id":123,"cid":1,"last_ivl":0,"time_ms":1000,"kind":1,"offset_west_min":-60}
            ],
            "clock":{"offset_west_min":0,"rollover_hour":4}
        }))
        .unwrap();
        assert_eq!(
            body.reviews.len(),
            2,
            "count all rows toward the request limit"
        );
        assert_eq!(body.offsets, [(123, -60)]);
    }

    #[tokio::test]
    async fn colliding_card_ids_roll_back_the_whole_batch() {
        let (app, path) = fixture();
        let id = now_ms() - 60_000;
        let rows = reviews_at(id, 2);
        upload_as(&app, "hill", plain_upload(vec![rows[0]])).await;
        let other = Review {
            cid: 99,
            ivl: Some(4),
            ease: Some(3),
            ..rows[0]
        };
        for mut batch in [
            plain_upload(vec![rows[1], other]),
            versioned(vec![rows[1], other]),
        ] {
            batch.offsets.push((id, 180));
            batch.deleted.push(id - 1);
            let reply = record_upload(&app, "hill", &headers("hill"), batch);
            assert!(matches!(reply, Err(StatusCode::CONFLICT)));
            let store = app.store.lock().unwrap();
            assert_eq!(store.reviews("hill").unwrap(), &rows[..1]);
            assert_eq!(
                app.players.read().unwrap()["hill"].reviews.as_slice(),
                &rows[..1]
            );
            for table in ["review_states", "review_offsets"] {
                let count: i64 = store
                    .conn
                    .query_row(
                        &format!("select count(*) from {table} where user = 'hill'"),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0);
            }
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_delayed_restore_cannot_enrich_a_newer_restore() {
        let (app, path) = fixture();
        let id = now_ms() - 60_000;
        let row = reviews_at(id, 1)[0];
        let full = Review {
            ivl: Some(7),
            ease: Some(3),
            ..row
        };
        let send = |batch| {
            record_upload(&app, "hill", &headers("hill"), batch)
                .unwrap()
                .review_states
                .unwrap()[&id]
                .revision
                .clone()
        };
        let action = |revision: &str| Some(BTreeMap::from([(id, revision.to_owned())]));
        let first = send(Upload {
            deleted: vec![id],
            ..versioned(vec![])
        });
        let restore = || Upload {
            review_actions: action(&first),
            offsets: vec![(id, 180)],
            ..plain_upload(vec![full])
        };
        let active = send(restore());
        let second = send(Upload {
            deleted: vec![id],
            review_actions: action(&active),
            ..plain_upload(vec![])
        });
        let latest = send(Upload {
            review_actions: action(&second),
            ..plain_upload(vec![row])
        });
        assert_eq!(send(restore()), latest);
        assert_eq!(app.store.lock().unwrap().reviews("hill").unwrap(), [row]);
        assert_eq!(
            app.players.read().unwrap()["hill"].reviews.as_slice(),
            [row]
        );
        let offset = || {
            app.store
                .lock()
                .unwrap()
                .conn
                .query_row(
                    "select max(offset_west_min) from review_offsets where user = 'hill'",
                    [],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .unwrap()
        };
        assert_eq!(offset(), None);
        assert_eq!(
            send(Upload {
                offsets: vec![(id, -60)],
                ..versioned(vec![full])
            }),
            latest
        );
        assert_eq!(offset(), Some(-60));
        assert_eq!(
            app.players.read().unwrap()["hill"].reviews.as_slice(),
            [full]
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn stale_retry_after_undo_does_not_restore_the_answer() {
        let (app, path) = fixture();
        let reviews = reviews_at(now_ms() - 60_000, 3);
        upload_as(&app, "hill", plain_upload(reviews.clone())).await;
        let mut undo = versioned(Vec::new());
        undo.deleted = vec![reviews[2].id];
        upload_as(&app, "hill", undo).await;
        let after_undo = app.store.lock().unwrap().reviews("hill").unwrap();
        upload_as(&app, "hill", versioned(reviews)).await;
        let after_retry = app.store.lock().unwrap().reviews("hill").unwrap();
        cleanup(app, path);
        assert_eq!(after_undo.len(), 2);
        assert_eq!(after_retry.len(), 2);
    }

    #[tokio::test]
    async fn legacy_clients_can_redo_an_answer() {
        let (app, path) = fixture();
        let id = now_ms() - 60_000;
        let send = |deleted: bool| {
            let rows = if deleted {
                vec![]
            } else {
                vec![serde_json::json!({"id":id, "cid":1, "last_ivl":0, "time_ms":1000, "kind":1})]
            };
            serde_json::from_value(serde_json::json!({
                "reviews": rows, "deleted": if deleted {vec![id]} else {vec![]},
                "clock": {"offset_west_min":0, "rollover_hour":4}
            }))
            .unwrap()
        };
        upload_as(&app, "hill", send(false)).await;
        upload_as(&app, "hill", send(true)).await;
        upload_as(&app, "hill", send(false)).await;
        assert_eq!(app.store.lock().unwrap().reviews("hill").unwrap().len(), 1);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_explicit_restore_reaches_the_cache_and_the_store() {
        let (app, path) = fixture();
        let reviews = reviews_at(now_ms() - 60_000, 3);
        let start = upload_as(&app, "hill", versioned(reviews.clone())).await;
        let id = reviews[2].id;
        let undo = || Upload {
            deleted: vec![id],
            ..versioned(vec![])
        };
        let removed = upload_as(&app, "hill", undo()).await;
        let retried = upload_as(&app, "hill", undo()).await;
        assert_eq!(removed.review_states, retried.review_states);
        let replay = upload_as(&app, "hill", versioned(reviews.clone())).await;
        assert_eq!(removed.profile.xp_total, replay.profile.xp_total);
        assert_eq!(removed.review_states, replay.review_states);
        let states = removed.review_states.unwrap();
        assert!(states[&id].undone);
        let restore = || Upload {
            review_actions: Some(BTreeMap::from([(id, states[&id].revision.clone())])),
            ..plain_upload(reviews.clone())
        };
        let restored = upload_as(&app, "hill", restore()).await;
        let retried = upload_as(&app, "hill", restore()).await;
        assert_eq!(restored.review_states, retried.review_states);
        assert_eq!(restored.profile.xp_total, start.profile.xp_total);
        assert_eq!(app.store.lock().unwrap().reviews("hill").unwrap(), reviews);
        // An older device retransmits its original deletion after a restore.
        let late = upload_as(&app, "hill", undo()).await;
        assert_eq!(late.review_states, restored.review_states);
        assert_eq!(late.profile.xp_total, start.profile.xp_total);
        assert_eq!(app.store.lock().unwrap().reviews("hill").unwrap(), reviews);
        let active = restored.review_states.unwrap();
        assert!(!active[&id].undone);
        let mut again = undo();
        again.review_actions = Some(BTreeMap::from([(id, active[&id].revision.clone())]));
        let second = upload_as(&app, "hill", again).await;
        let replay = upload_as(&app, "hill", restore()).await;
        assert_eq!(second.review_states, replay.review_states);
        assert_eq!(second.profile.xp_total, replay.profile.xp_total);
        assert_eq!(app.store.lock().unwrap().reviews("hill").unwrap().len(), 2);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn mixed_clients_cannot_silently_change_a_protected_review() {
        let (app, path) = fixture();
        let reviews = reviews_at(now_ms() - 60_000, 3);
        let id = reviews[1].id;
        upload_as(&app, "hill", plain_upload(reviews[..2].to_vec())).await;
        let request = serde_json::json!({
            "reviews":[], "deleted":[id], "review_actions":{},
            "clock":{"offset_west_min":0,"rollover_hour":4}
        });
        let reply = upload_as(&app, "hill", serde_json::from_value(request).unwrap()).await;
        let wire = serde_json::to_value(reply).unwrap();
        let revision = wire["review_states"][id.to_string()]["revision"]
            .as_str()
            .unwrap();
        let legacy = record_upload(
            &app,
            "hill",
            &headers("hill"),
            plain_upload(reviews.clone()),
        );
        assert!(matches!(legacy, Err(StatusCode::CONFLICT)));
        assert_eq!(
            app.store.lock().unwrap().reviews("hill").unwrap(),
            &reviews[..1]
        );
        let request = serde_json::json!({
            "reviews":[{"id":id,"cid":1,"last_ivl":0,"time_ms":1000,"kind":1}],
            "review_actions":{(id.to_string()):revision},
            "clock":{"offset_west_min":0,"rollover_hour":4}
        });
        let wrong = record_upload(
            &app,
            "cerro",
            &headers("cerro"),
            serde_json::from_value(request.clone()).unwrap(),
        );
        assert!(matches!(wrong, Err(StatusCode::CONFLICT)));
        assert!(
            app.store
                .lock()
                .unwrap()
                .reviews("cerro")
                .unwrap()
                .is_empty()
        );
        let restored = upload_as(&app, "hill", serde_json::from_value(request).unwrap()).await;
        assert!(!restored.review_states.unwrap()[&id].undone);
        assert_eq!(app.store.lock().unwrap().reviews("hill").unwrap().len(), 2);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_upload_never_deletes_a_review_it_also_sends() {
        let (app, path) = fixture();
        let start = now_ms() - 60_000;
        let reviews = reviews_at(start, 3);
        upload_as(&app, "hill", plain_upload(reviews.clone())).await;
        let mut both = plain_upload(reviews.clone());
        both.deleted = vec![reviews[0].id, reviews[1].id + 1, reviews[2].id];
        let after = upload_as(&app, "hill", both).await;
        assert_eq!(after.profile.today.reviews, 3);
        let stored = app.store.lock().unwrap().reviews("hill").unwrap();
        assert_eq!(stored.len(), 3, "the store keeps what was sent");

        let mut undo = plain_upload(Vec::new());
        undo.deleted = vec![reviews[2].id];
        let undone = upload_as(&app, "hill", undo).await;
        assert_eq!(
            undone.profile.today.reviews, 2,
            "a review only removed is still deleted"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn uploads_describe_what_they_changed() {
        let (app, path) = fixture();
        let start = now_ms() - 60_000;
        let first = upload_as(&app, "hill", plain_upload(reviews_at(start, 2))).await;
        assert_eq!(first.feedback, feedback::Feedback::default());
        let more = upload_as(&app, "hill", plain_upload(reviews_at(start, 4))).await;
        let status = more.feedback.status.unwrap().to_string();
        assert!(status.starts_with('+'), "{status}");
        assert!(status.contains("Lv "), "{status}");
        let again = upload_as(&app, "hill", plain_upload(reviews_at(start, 4))).await;
        assert_eq!(again.feedback.status, None);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn announcements_lead_the_upload_feedback() {
        let (app, path) = fixture();
        crate::test_support::used_app(&app, &["cerro", "hill", "friend"]);
        upload_as(&app, "cerro", sample_upload(2, false)).await;
        let _ = set_decks(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(preferences(&["hill"])),
        )
        .await
        .unwrap();
        let done = upload_as(&app, "cerro", sample_upload(0, false)).await;
        assert_eq!(done.feedback.headlines, vec!["📣 Spanish — told 1 friend"]);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn previews_describe_reviews_since_the_last_preview() {
        let (app, path) = fixture();
        let start = now_ms() - 60_000;
        upload_as(&app, "hill", plain_upload(reviews_at(start, 1))).await;
        let pending = reviews_at(start, 3);
        let ask = |seen_through| {
            let app = app.clone();
            let reviews = pending.clone();
            async move {
                preview(
                    State(app),
                    UrlPath("hill".into()),
                    headers("hill"),
                    Json(Pending {
                        reviews,
                        seen_through,
                    }),
                )
                .await
                .unwrap()
                .0
            }
        };
        assert_eq!(ask(None).await.feedback.status, None);
        let status = ask(Some(pending[1].id))
            .await
            .feedback
            .status
            .unwrap()
            .to_string();
        assert!(status.starts_with('+'), "{status}");
        assert_eq!(ask(Some(pending[2].id)).await.feedback.status, None);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn authenticated_upload_preferences_and_inbox_end_to_end() {
        let (app, path) = fixture();
        // Viewers of others' study have studied themselves; see crate::reciprocity.
        with_reviews(&app, "hill", 1);
        crate::test_support::used_app(&app, &["cerro", "hill", "friend"]);
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(sample_upload(2, false)),
        )
        .await
        .unwrap();
        let settings = get_decks(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
        )
        .await
        .unwrap()
        .0;
        assert!(!settings.decks[0].enabled);
        assert_eq!(settings.decks[0].name, "Spanish");
        assert_eq!(
            settings
                .recipients
                .iter()
                .map(|r| r.user.as_str())
                .collect::<Vec<_>>(),
            vec!["friend", "hill"]
        );
        assert_eq!(settings.recipients[1].display, "hill");
        let _ = set_decks(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(preferences(&["hill"])),
        )
        .await
        .unwrap();
        for _ in 0..2 {
            let _ = upload(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(sample_upload(0, false)),
            )
            .await
            .unwrap();
        }
        let inbox = get_notifications(State(app.clone()), UrlPath("hill".into()), headers("hill"))
            .await
            .unwrap()
            .0;
        assert_eq!(inbox.len(), 1);
        assert_eq!(
            inbox[0].body,
            "Cerro has finished their Spanish studies for today."
        );
        assert!(inbox[0].created_at <= now_ms() / 1000);
        assert!(
            get_notifications(
                State(app.clone()),
                UrlPath("friend".into()),
                headers("friend")
            )
            .await
            .unwrap()
            .0
            .is_empty()
        );
        assert!(
            get_decks(State(app.clone()), UrlPath("hill".into()), headers("hill"))
                .await
                .unwrap()
                .0
                .decks
                .is_empty()
        );
        cleanup(app, path);
    }
}
