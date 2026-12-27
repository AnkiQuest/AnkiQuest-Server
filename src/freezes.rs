use crate::access::require_owner;
use crate::app::{App, now_ms};
use crate::game;
use crate::game::{FreezePolicy, Protection, RestDays};
use crate::store::{Error, Store};
use crate::web_util::failed_for;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(crate) const OPT_OUTS_TABLE: &str = "create table if not exists freeze_opt_outs (
    user text primary key,
    at integer not null
);";

pub fn initialize(conn: &Connection) -> Result<(), Error> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(OPT_OUTS_TABLE)?;
    tx.execute_batch(
        "create table if not exists freeze_policy (
             id integer primary key check (id = 1),
             legacy_until integer
         );
         create table if not exists freeze_legacy_players (
             user text primary key
         );
         create table if not exists rest_days (
             user text not null,
             weekday integer not null check (weekday between 1 and 7),
             primary key (user, weekday)
         ) without rowid;",
    )?;
    // Existing review histories keep protection already applied by the old rule.
    // New databases never use that rule. This boundary is fixed across restarts.
    let initialized = tx.execute(
        "insert or ignore into freeze_policy (id, legacy_until)
         values (1, case when exists (select 1 from reviews) then ?1 else null end)",
        [crate::app::now_ms()],
    )?;
    if initialized > 0 {
        tx.execute(
            "insert into freeze_legacy_players (user) select distinct user from reviews",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

impl Store {
    pub fn freeze_policy(&self, user: &str) -> Result<FreezePolicy, Error> {
        Ok(FreezePolicy {
            legacy_until: self.conn.query_row(
                "select case when exists (select 1 from freeze_legacy_players where user = ?1)
                 then legacy_until else null end from freeze_policy where id = 1",
                [user],
                |r| r.get(0),
            )?,
            protection: self.freeze_protection(user)?,
            rest_days: self.rest_days(user)?,
        })
    }

    fn rest_days(&self, user: &str) -> Result<RestDays, Error> {
        let weekdays = self
            .conn
            .prepare("select weekday from rest_days where user = ?1")?
            .query_map([user], |r| r.get(0))?
            .collect::<Result<Vec<u8>, _>>()?;
        RestDays::new(weekdays).ok_or_else(|| "stored rest days are invalid".into())
    }

    /// Saves `user`'s rest days for their whole history.
    fn set_rest_days(&mut self, user: &str, rest_days: &RestDays) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute("delete from rest_days where user = ?1", [user])?;
        for weekday in rest_days.weekdays() {
            tx.execute(
                "insert into rest_days (user, weekday) values (?1, ?2)",
                params![user, weekday],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Whether `user`'s freezes protect them: on unless they opted out.
    pub fn freeze_protection(&self, user: &str) -> Result<Protection, Error> {
        let opted_out: bool = self.conn.query_row(
            "select exists (select 1 from freeze_opt_outs where user = ?1)",
            [user],
            |r| r.get(0),
        )?;
        Ok(if opted_out {
            Protection::Off
        } else {
            Protection::On
        })
    }

    /// Saves `user`'s choice. It covers their whole history: opting out removes every
    /// freeze they earned or spent, and opting back in restores them. Saving the same
    /// choice again changes nothing.
    pub fn set_freeze_protection(
        &mut self,
        user: &str,
        protection: Protection,
        at: i64,
    ) -> Result<(), Error> {
        match protection {
            Protection::On => {
                self.conn
                    .execute("delete from freeze_opt_outs where user = ?1", [user])?;
            }
            Protection::Off => {
                self.conn.execute(
                    "insert or ignore into freeze_opt_outs (user, at) values (?1, ?2)",
                    params![user, at],
                )?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct FreezeSettings {
    pub(crate) enabled: bool,
    pub(crate) freezes: u32,
    capacity: u32,
    /// Weekdays from 1 for Monday to 7 for Sunday.
    pub(crate) rest_days: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum FreezeUpdate {
    Protection { enabled: bool },
    RestDays { rest_days: Vec<u8> },
}

fn freeze_settings(app: &App, store: &Store, user: &str) -> Result<FreezeSettings, Error> {
    let policy = store.freeze_policy(user)?;
    let profile = app.profile(user);
    Ok(FreezeSettings {
        enabled: policy.on(),
        freezes: profile.map_or(0, |profile| profile.stored_freezes),
        capacity: game::MAX_FREEZES,
        rest_days: policy.rest_days.weekdays().collect(),
    })
}

async fn get_freezes(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
) -> Result<Json<FreezeSettings>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    freeze_settings(&app, &app.store.lock().unwrap(), &user)
        .map(Json)
        .map_err(failed_for("streak freeze settings for", &user))
}

pub(crate) async fn set_freezes(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    Json(update): Json<FreezeUpdate>,
) -> Result<Json<FreezeSettings>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    let store_error = failed_for("streak freeze settings for", &user);
    let mut store = app.store.lock().unwrap();
    match update {
        FreezeUpdate::Protection { enabled } => {
            store.set_freeze_protection(&user, Protection::of(enabled), now_ms())
        }
        FreezeUpdate::RestDays { rest_days } => {
            let rest_days = RestDays::new(rest_days).ok_or(StatusCode::BAD_REQUEST)?;
            store.set_rest_days(&user, &rest_days)
        }
    }
    .map_err(store_error)?;
    // The choice changes every past day, so the cached player is rebuilt: profile and
    // preview are read-only and are also called while uploads hold the database lock.
    let known = app.players.read().unwrap().contains_key(&user);
    if known {
        app.reload_player(&store, &user).map_err(store_error)?;
    }
    freeze_settings(&app, &store, &user)
        .map(Json)
        .map_err(store_error)
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new().route(
        "/api/streak-freezes/{user}",
        get(get_freezes).post(set_freezes),
    )
}

#[cfg(test)]
mod tests {
    use crate::app::load_player;
    use crate::freezes::{FreezeUpdate, get_freezes, set_freezes};
    use crate::game::Protection;
    use crate::study::{Pending, Upload, preview, upload};
    use crate::test_support::temporary_store;
    use crate::test_support::*;

    #[test]
    fn a_new_database_never_enables_legacy_rules_after_importing_reviews() {
        let (store, path) = temporary_store();
        store
            .conn
            .execute(
                "insert into reviews (user, id, cid, last_ivl, time_ms, kind)
             values ('cerro', 1000, 1, 0, 5000, 1)",
                [],
            )
            .unwrap();
        drop(store);
        let store = crate::store::Store::open(&path).unwrap();
        assert!(store.freeze_policy("cerro").unwrap().legacy_until.is_none());
        cleanup(store, path);
    }

    #[test]
    fn migration_preserves_an_existing_history_boundary_once() {
        let (store, path) = temporary_store();
        assert!(store.freeze_policy("cerro").unwrap().legacy_until.is_none());
        // Recreate the database shape before this feature, with a known player.
        store
            .conn
            .execute_batch(
                "drop table freeze_policy;
             drop table freeze_legacy_players;
             insert into reviews (user, id, cid, last_ivl, time_ms, kind)
             values ('cerro', 1000, 1, 0, 5000, 1);",
            )
            .unwrap();
        drop(store);
        let store = crate::store::Store::open(&path).unwrap();
        let boundary = store.freeze_policy("cerro").unwrap().legacy_until;
        assert!(boundary.is_some());
        assert!(
            store
                .freeze_policy("new-player")
                .unwrap()
                .legacy_until
                .is_none(),
            "players who join after the upgrade must never use the automatic legacy rule"
        );
        assert_eq!(store.freeze_protection("cerro").unwrap(), Protection::On);
        store
            .conn
            .execute(
                "insert into reviews (user, id, cid, last_ivl, time_ms, kind)
             values ('new-player', 2000, 2, 0, 5000, 1)",
                [],
            )
            .unwrap();
        drop(store);
        let store = crate::store::Store::open(&path).unwrap();
        assert_eq!(store.freeze_policy("cerro").unwrap().legacy_until, boundary);
        assert!(
            store
                .freeze_policy("new-player")
                .unwrap()
                .legacy_until
                .is_none()
        );
        cleanup(store, path);
    }

    #[test]
    fn an_opt_out_is_one_saved_choice_that_survives_restart() {
        let (mut store, path) = temporary_store();
        assert_eq!(store.freeze_protection("cerro").unwrap(), Protection::On);
        store
            .set_freeze_protection("cerro", Protection::Off, 10)
            .unwrap();
        store
            .set_freeze_protection("cerro", Protection::Off, 20)
            .unwrap();
        drop(store);
        let mut store = crate::store::Store::open(&path).unwrap();
        assert_eq!(store.freeze_protection("cerro").unwrap(), Protection::Off);
        assert_eq!(
            store.freeze_policy("cerro").unwrap().protection,
            Protection::Off
        );
        assert_eq!(store.freeze_protection("hill").unwrap(), Protection::On);
        let at: i64 = store
            .conn
            .query_row(
                "select at from freeze_opt_outs where user = 'cerro'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at, 10, "saving the same choice again changes nothing");
        store
            .set_freeze_protection("cerro", Protection::On, 30)
            .unwrap();
        assert_eq!(store.freeze_protection("cerro").unwrap(), Protection::On);
        cleanup(store, path);
    }

    #[tokio::test]
    async fn streak_freeze_settings_require_the_players_own_token() {
        let (app, path) = fixture();
        for headers in [HeaderMap::new(), headers("hill"), headers("unknown")] {
            assert_eq!(
                get_freezes(State(app.clone()), UrlPath("cerro".into()), headers.clone())
                    .await
                    .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                set_freezes(
                    State(app.clone()),
                    UrlPath("cerro".into()),
                    headers,
                    Json(FreezeUpdate::Protection { enabled: true }),
                )
                .await
                .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            app.store
                .lock()
                .unwrap()
                .freeze_protection("cerro")
                .unwrap(),
            Protection::On
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn streak_freezes_default_on_and_first_opt_out_survives_restart() {
        let (app, path) = fixture();
        let settings = get_freezes(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
        )
        .await
        .unwrap()
        .0;
        assert!(settings.enabled);
        assert_eq!((settings.freezes, settings.capacity), (0, 3));
        let disabled = set_freezes(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(FreezeUpdate::Protection { enabled: false }),
        )
        .await
        .unwrap()
        .0;
        assert!(!disabled.enabled);
        assert!(app.players.read().unwrap().is_empty());
        drop(app);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.freeze_protection("cerro").unwrap(), Protection::Off);
        cleanup(store, path);
    }

    #[tokio::test]
    async fn rest_days_are_saved_apart_from_the_choice_on_freezes() {
        let (app, path) = fixture();
        let save = |update| {
            set_freezes(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(update),
            )
        };
        let rest = |days: &[u8]| FreezeUpdate::RestDays {
            rest_days: days.to_vec(),
        };
        let saved = save(rest(&[7, 6])).await.unwrap().0;
        assert_eq!((saved.enabled, saved.rest_days), (true, vec![6, 7]));
        let off = FreezeUpdate::Protection { enabled: false };
        let saved = save(off).await.unwrap().0;
        assert_eq!((saved.enabled, saved.rest_days), (false, vec![6, 7]));
        for refused in [&[0][..], &[8], &[1, 2, 3]] {
            let status = save(rest(refused)).await.unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let saved = save(rest(&[])).await.unwrap().0;
        assert_eq!((saved.enabled, saved.rest_days), (false, vec![]));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn streak_freezes_start_empty_can_be_toggled_before_upload_and_reload() {
        let (app, path) = fixture();
        let settings = get_freezes(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
        )
        .await
        .unwrap()
        .0;
        assert!(settings.enabled);
        assert_eq!((settings.freezes, settings.capacity), (0, 3));
        for enabled in [true, true, false, true] {
            let settings = set_freezes(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(FreezeUpdate::Protection { enabled }),
            )
            .await
            .unwrap()
            .0;
            assert_eq!(settings.enabled, enabled);
            assert_eq!(settings.freezes, 0);
        }
        assert!(
            app.players.read().unwrap().is_empty(),
            "settings do not add an empty leaderboard entry"
        );
        let other = get_freezes(State(app.clone()), UrlPath("hill".into()), headers("hill"))
            .await
            .unwrap()
            .0;
        assert!(other.enabled);
        drop(app);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.freeze_protection("cerro").unwrap(), Protection::On);
        cleanup(store, path);
    }

    #[test]
    fn streak_freeze_updates_cannot_set_a_balance_or_omit_enabled() {
        for value in [
            serde_json::json!({}),
            serde_json::json!({"enabled": null}),
            serde_json::json!({"rest_days": null}),
            serde_json::json!({"enabled": "true"}),
            serde_json::json!({"enabled": true, "freezes": 3}),
        ] {
            assert!(serde_json::from_value::<FreezeUpdate>(value).is_err());
        }
    }

    #[tokio::test]
    async fn streak_freeze_previews_do_not_bank_rewards_and_uploads_only_earn_once() {
        let (app, path) = fixture();
        let clock = Clock::default();
        let day = clock.day(now_ms()) - 1;
        let start = day * 86_400_000;
        // Enough morning reviews, time, combo and two sessions for any initial quests.
        let reviews: Vec<Review> = (0..60)
            .map(|i| Review {
                id: start + 6 * 3_600_000 + i * 10_000 + if i >= 30 { 600_000 } else { 0 },
                cid: i,
                last_ivl: 30,
                ivl: None,
                ease: None,
                time_ms: 10_000,
                kind: 0,
            })
            .collect();
        {
            let mut store = app.store.lock().unwrap();
            store.upsert("cerro", &[], &[], clock).unwrap();
            app.players
                .write()
                .unwrap()
                .insert("cerro".into(), load_player(&store, "cerro").unwrap());
        }
        assert_eq!(app.profile("cerro").unwrap().freezes, 0);
        let projected = preview(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(Pending {
                reviews: reviews.clone(),
                seen_through: None,
            }),
        )
        .await
        .unwrap()
        .0
        .profile;
        assert_eq!(projected.freezes, 1);
        assert_eq!(
            app.profile("cerro").unwrap().freezes,
            0,
            "preview never saves reviews or a reward"
        );
        for _ in 0..2 {
            let response = upload(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(Upload {
                    reviews: reviews.clone(),
                    deleted: vec![],
                    review_actions: None,
                    clock,
                    silent: true,
                    decks: None,
                    catalog: false,
                    offsets: Vec::new(),
                }),
            )
            .await
            .unwrap()
            .0;
            assert_eq!(response.profile.freezes, 1);
            assert!(response.profile.freezes_enabled);
        }
        let paused = set_freezes(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(FreezeUpdate::Protection { enabled: false }),
        )
        .await
        .unwrap()
        .0;
        assert!(!paused.enabled);
        assert_eq!(paused.freezes, 0, "opting out removes the freeze it earned");
        assert!(
            !app.profile("cerro").unwrap().freezes_enabled,
            "cached profiles see the new setting immediately"
        );
        assert_eq!(app.profile("cerro").unwrap().freezes, 0);
        assert_eq!(app.profile("cerro").unwrap().stored_freezes, 0);
        let config = app.config.clone();
        drop(app);
        let store = Store::open(&path).unwrap();
        let player = load_player(&store, "cerro").unwrap();
        let reloaded = std::sync::Arc::new(app_from(store, config));
        reloaded
            .players
            .write()
            .unwrap()
            .insert("cerro".into(), player);
        assert_eq!(reloaded.profile("cerro").unwrap().freezes, 0);
        assert_eq!(reloaded.profile("cerro").unwrap().stored_freezes, 0);
        assert!(!reloaded.profile("cerro").unwrap().freezes_enabled);
        let restored = set_freezes(
            State(reloaded.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(FreezeUpdate::Protection { enabled: true }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(restored.freezes, 1, "opting back in restores it");
        cleanup(reloaded, path);
    }
}
