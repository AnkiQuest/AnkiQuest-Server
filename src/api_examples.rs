//! Keeps `docs/api/examples` equal to what the real handlers answer. Run with
//! `UPDATE_API_EXAMPLES=1` to rewrite the files instead of comparing.
//!
//! The clock is pinned to [`STUDY_TIME`]. Random values are replaced before comparing,
//! numbered in the order they appear: device tokens by `example-token-N`, win link tokens by
//! `example-link-N`, device ids by `example-device-N`, group invite codes by
//! `example-invite-N`, app sign-in tickets by `example-ticket-N`, two-factor secrets by `example-secret-N` and
//! recovery codes by `example-recovery-N`.

use crate::app::App;
use crate::game::{Clock, Event};
use crate::test_support::{FixedClock, STUDY_TIME};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const PASSWORD: &str = "long enough pw";

/// The header a client sends to name the companions it draws.
const ART: &str = "x-ankiquest-companion-art";

/// What current clients name in [`ART`].
const DRAWS: &str = "aki, ankilope, bluma";

struct Fixture {
    clock: FixedClock,
    app: Arc<App>,
    path: PathBuf,
    secrets: Vec<(String, String)>,
}

impl Fixture {
    fn new() -> Self {
        Self::build(false)
    }

    /// A server with review data donations and terms of use switched on, for their examples.
    fn switched_on() -> Self {
        Self::build(true)
    }

    fn build(optional: bool) -> Self {
        let (store, path) = crate::test_support::temporary_store();
        let config = serde_json::from_value(json!({
            "registration": true,
            "public_url": "https://anki.example.test",
            "oauth": {
                "google": {"client_id": "example-google", "client_secret": "example"},
                "github": {"client_id": "example-github", "client_secret": "example"}
            },
            "configured_tokens": "enabled",
            "donations": optional,
            "donations_without_account": optional,
            "terms": optional,
            "state_dir": path,
            "users": {
                "hill": {"display": "hill", "token": "hill-secret"},
                "cerro": {"display": "Cerro", "token": "cerro-secret"},
                "friend": {"display": "Friend", "token": "friend-secret"}
            }
        }))
        .unwrap();
        let clock = FixedClock::at(STUDY_TIME);
        let app = Arc::new(crate::test_support::app_from(store, config));
        // Players who have used the app, so the deck recipient picker offers them.
        crate::test_support::used_app(&app, &["cerro", "friend"]);
        Self {
            clock,
            app,
            path,
            secrets: Vec::new(),
        }
    }

    async fn call(&self, method: &str, uri: &str, token: Option<&str>, body: Value) -> Value {
        self.call_with(method, uri, token, body, &[]).await
    }

    /// [`Self::call`] with extra request `headers`.
    async fn call_with(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Value,
        headers: &[(&str, &str)],
    ) -> Value {
        let (status, answer) = self.answer_with(method, uri, token, body, headers).await;
        assert!(status.is_success(), "{method} {uri}: {status} {answer}");
        answer
    }

    /// The status and JSON of a call that may be refused.
    async fn answer(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        self.answer_with(method, uri, token, body, &[]).await
    }

    /// [`Self::answer`] with extra request `headers`.
    async fn answer_with(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (axum::http::StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("accept-language", "en");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        let response = crate::test_support::route(&self.app, request.body(body).unwrap()).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// [`Self::call`] with a raw request body, for an endpoint that takes a file.
    async fn call_raw(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Value {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/octet-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response =
            crate::test_support::route(&self.app, request.body(Body::from(body.to_vec())).unwrap())
                .await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let answer = serde_json::from_slice(&bytes).unwrap();
        assert!(status.is_success(), "{method} {uri}: {status} {answer}");
        answer
    }

    fn reviews(&self, count: i64) -> Value {
        let day = Clock::default().day(STUDY_TIME);
        let first = STUDY_TIME - 20 * 60_000;
        let reviews: Vec<Value> = (0..count)
            .map(|index| {
                json!({
                    "id": first + index * 1_000,
                    "cid": 1_000 + index,
                    "last_ivl": 1,
                    "ivl": 3,
                    "time_ms": 8_000,
                    "kind": 1,
                    "ease": 3
                })
            })
            .collect();
        json!({
            "reviews": reviews,
            "clock": {"offset_west_min": 0, "rollover_hour": 4},
            "decks": [
                {"id": "1", "name": "Spanish", "remaining": 12, "reviewed_today": count, "day": day},
                {"id": "2", "name": "Spanish::Verbs", "remaining": 0, "reviewed_today": 0, "day": day}
            ]
        })
    }

    fn celebrate(&self, user: &str, key: &str, title: &str, body: &str) -> i64 {
        let mut store = self.app.store.lock().unwrap();
        store.mark_seen(user, "examples:first-run").unwrap();
        store
            .queue_moments(
                user,
                &[Event {
                    key: key.into(),
                    title: title.into(),
                    body: body.into(),
                }],
                Clock::default().day(STUDY_TIME),
                STUDY_TIME,
                false,
                true,
                &json!({"streak": 1, "level": 2, "reviews_today": 5, "minutes_today": 1}),
            )
            .unwrap()[0]
    }

    fn notification(&self, user: &str, kind: &str) -> i64 {
        self.app
            .store
            .lock()
            .unwrap()
            .notifications(user, STUDY_TIME)
            .unwrap()
            .into_iter()
            .find(|notice| notice.kind == kind)
            .unwrap()
            .id
    }

    fn remember_links(&mut self) {
        let store = self.app.store.lock().unwrap();
        let mut stmt = store
            .conn
            // Number links in the order they were made; the unique index would
            // otherwise return them sorted by their random tokens.
            .prepare("select link_token from wins where link_token is not null order by id")
            .unwrap();
        let tokens: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        drop(stmt);
        drop(store);
        // Links made since the last call get the next numbers.
        for token in tokens {
            if !self.secrets.iter().any(|(secret, _)| *secret == token) {
                self.keep_secret(&Value::from(token), "example-link");
            }
        }
    }

    fn stable(&self, value: Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, value)| (key, self.stable(value)))
                    .collect(),
            ),
            Value::Array(items) => {
                Value::Array(items.into_iter().map(|item| self.stable(item)).collect())
            }
            Value::String(mut text) => {
                for (secret, placeholder) in &self.secrets {
                    text = text.replace(secret.as_str(), placeholder);
                }
                Value::String(text)
            }
            other => other,
        }
    }

    fn keep_secret(&mut self, secret: &Value, kind: &str) {
        let count = self
            .secrets
            .iter()
            .filter(|(_, p)| p.starts_with(kind))
            .count();
        self.secrets.push((
            secret.as_str().unwrap().to_string(),
            format!("{kind}-{}", count + 1),
        ));
    }
}

fn examples_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/api/examples")
}

#[tokio::test]
async fn examples_match_the_handlers() {
    let mut f = Fixture::new();
    let mut examples: Vec<(&str, Value)> = Vec::new();

    examples.push((
        "capabilities",
        f.call("GET", "/api/capabilities", None, Value::Null).await,
    ));

    let signed_up = f
        .call(
            "POST",
            "/api/accounts",
            None,
            json!({"user": "ana", "password": PASSWORD, "display": "Ana", "device": "Pixel 8", "public": true}),
        )
        .await;
    let signed_in = f
        .call(
            "POST",
            "/api/accounts/tokens",
            None,
            json!({"user": "ana", "password": PASSWORD, "device": "Pixel 9"}),
        )
        .await;
    let ana = signed_in["token"].as_str().unwrap().to_string();
    f.keep_secret(&signed_up["token"], "example-token");
    f.keep_secret(&signed_in["token"], "example-token");
    examples.push(("sign_up", signed_up));
    examples.push(("sign_in", signed_in));
    let devices = f
        .call("GET", "/api/devices/ana", Some(&ana), Value::Null)
        .await;
    for device in devices["devices"].as_array().unwrap() {
        f.keep_secret(&device["id"], "example-device");
    }
    examples.push(("devices", devices));

    let upload = f
        .call(
            "POST",
            "/api/reviews/hill",
            Some("hill-secret"),
            f.reviews(5),
        )
        .await;
    examples.push(("upload", upload));
    f.call(
        "POST",
        "/api/reviews/cerro",
        Some("cerro-secret"),
        f.reviews(3),
    )
    .await;

    // Synced settings: one change sent a minute ago, with a key this server does not know,
    // which it keeps for newer clients.
    examples.push((
        "settings_save",
        f.call(
            "PUT",
            "/api/settings/hill",
            Some("hill-secret"),
            json!({"settings": {
                "notify_rank": {"value": false, "updated_at": STUDY_TIME - 60_000},
                "streak_warning_hours": {"value": 4, "updated_at": STUDY_TIME - 60_000},
                "future_setting": {"value": true, "updated_at": STUDY_TIME - 60_000}
            }}),
        )
        .await,
    ));

    // A countdown list, synced as one value: an exam with a deck to finish and an event without.
    examples.push((
        "settings_countdowns",
        f.call(
            "PUT",
            "/api/settings/hill",
            Some("hill-secret"),
            json!({"settings": {
                "countdowns": {"value": [
                    {"name": "Spanish exam", "date": "2026-11-09", "deck": "Spanish::A1"},
                    {"name": "Driving theory", "date": "2026-12-01", "deck": null}
                ], "updated_at": STUDY_TIME - 60_000}
            }}),
        )
        .await,
    ));

    // The optimize reminder snoozed for a week on one device, so every device waits until then.
    let snoozed_at = STUDY_TIME - 60_000;
    let snooze_ms = i64::from(ankiquest_rules::OPTIMIZE_SNOOZE_DAYS) * ankiquest_rules::DAY_MS;
    examples.push((
        "settings_optimize_reminder",
        f.call(
            "PUT",
            "/api/settings/hill",
            Some("hill-secret"),
            json!({"settings": {
                "optimize_reminder": {
                    "value": {"kind": "snoozed", "until_ms": snoozed_at + snooze_ms},
                    "updated_at": snoozed_at
                }
            }}),
        )
        .await,
    ));

    f.call(
        "PUT",
        "/api/goal/hill",
        Some("hill-secret"),
        json!({"mode": "backlog", "value": 14}),
    )
    .await;

    let goal_key = format!("goal:{}", Clock::default().day(STUDY_TIME));
    let hill_win = f.celebrate(
        "hill",
        &goal_key,
        "Daily goal reached!",
        "5 cards today in 0 minutes.",
    );
    let cerro_win = f.celebrate("cerro", "streak:1:7", "7 day streak!", "A week in a row.");
    examples.push((
        "share_to_friends",
        f.call(
            "POST",
            "/api/share/hill",
            Some("hill-secret"),
            json!({"win": hill_win, "to": "friends"}),
        )
        .await,
    ));
    examples.push((
        "share_to_link",
        f.call(
            "POST",
            "/api/share/hill",
            Some("hill-secret"),
            json!({"win": hill_win, "to": "link"}),
        )
        .await,
    ));
    f.call(
        "POST",
        "/api/share/cerro",
        Some("cerro-secret"),
        json!({"win": cerro_win, "to": "friends"}),
    )
    .await;
    let cerro_share = f.notification("hill", "share");
    examples.push((
        "react",
        f.call(
            "POST",
            "/api/react/hill",
            Some("hill-secret"),
            json!({"notification": cerro_share}),
        )
        .await,
    ));
    let hill_share = f.notification("cerro", "share");
    f.call(
        "POST",
        "/api/react/cerro",
        Some("cerro-secret"),
        json!({"notification": hill_share}),
    )
    .await;
    // A celebration that speaks to the player, so the inbox shows its first-person share words.
    f.celebrate(
        "hill",
        "level:3",
        "Level 3",
        "You reached level 3 with 400 XP.",
    );
    f.remember_links();

    for (name, method, uri, body) in [
        ("profile", "GET", "/api/profile/hill", Value::Null),
        ("leaderboard", "GET", "/api/leaderboard", Value::Null),
        (
            "leaderboard_day",
            "GET",
            "/api/leaderboard?period=day",
            Value::Null,
        ),
        ("week", "GET", "/api/week", Value::Null),
        // Another player's profile, as the leaderboard opens it: no `goal`.
        ("player_profile", "GET", "/api/profile/cerro", Value::Null),
        (
            "rank",
            "POST",
            "/api/rank/hill",
            json!({"previous": ["cerro", "hill"], "week": 1_792_987_200_000_i64}),
        ),
        (
            "notifications",
            "GET",
            "/api/notifications/hill",
            Value::Null,
        ),
        ("goal", "GET", "/api/goal/hill", Value::Null),
        ("sharing", "GET", "/api/sharing/hill", Value::Null),
        ("wins", "GET", "/api/wins/hill", Value::Null),
        ("decks", "GET", "/api/decks/hill", Value::Null),
        ("companion", "GET", "/api/companion/hill", Value::Null),
        ("settings", "GET", "/api/settings/hill", Value::Null),
        (
            "streak_freezes",
            "GET",
            "/api/streak-freezes/hill",
            Value::Null,
        ),
        // Last, so cerro is not muted for the examples above.
        (
            "mute",
            "POST",
            "/api/social/hill",
            json!({"action": "mute", "user": "cerro"}),
        ),
    ] {
        examples.push((name, f.call(method, uri, Some("hill-secret"), body).await));
    }

    // Friend goals come last, so their invitations change no example above. They start an hour
    // ago, so the reviews uploaded above count: one goal in progress, one reached, one ended early
    // and one invitation waiting for hill.
    f.clock.set(STUDY_TIME - 60 * 60_000);
    let goal = |title: &str, kind: &str, cooperative: bool, target: u64, to: &[&str], key: &str| {
        json!({
            "title": title,
            "kind": kind,
            "cooperative": cooperative,
            "target": target,
            "duration_days": 7,
            "recipients": to,
            "request_id": key
        })
    };
    let ids = |list: &Value| -> Vec<i64> {
        list["challenges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|challenge| challenge["id"].as_i64().unwrap())
            .collect()
    };
    let created = f
        .call(
            "POST",
            "/api/community/challenges/hill",
            Some("hill-secret"),
            goal(
                "Three study days together",
                "study_days",
                false,
                3,
                &["cerro", "friend"],
                "example-request-1",
            ),
        )
        .await;
    let mine = ids(&created)[0];
    examples.push(("challenge_create", created));
    let together = f
        .call(
            "POST",
            "/api/community/challenges/cerro",
            Some("cerro-secret"),
            goal(
                "Spanish sprint",
                "reviews",
                true,
                5,
                &["hill"],
                "example-request-2",
            ),
        )
        .await;
    let sprint = ids(&together).into_iter().max().unwrap();
    f.call(
        "POST",
        &format!("/api/community/challenges/cerro/{mine}"),
        Some("cerro-secret"),
        json!({"action": "accept"}),
    )
    .await;
    f.call(
        "POST",
        &format!("/api/community/challenges/hill/{sprint}"),
        Some("hill-secret"),
        json!({"action": "accept"}),
    )
    .await;
    let early = f
        .call(
            "POST",
            "/api/community/challenges/hill",
            Some("hill-secret"),
            goal(
                "Weekend reviews",
                "reviews",
                false,
                40,
                &["cerro"],
                "example-request-3",
            ),
        )
        .await;
    let early = ids(&early).into_iter().max().unwrap();
    f.call(
        "POST",
        &format!("/api/community/challenges/hill/{early}"),
        Some("hill-secret"),
        json!({"action": "cancel"}),
    )
    .await;
    let invited = f
        .call(
            "POST",
            "/api/community/challenges/friend",
            Some("friend-secret"),
            goal(
                "Fifty reviews each",
                "reviews",
                false,
                50,
                &["hill"],
                "example-request-4",
            ),
        )
        .await;
    let invited = ids(&invited).into_iter().max().unwrap();
    f.clock.set(STUDY_TIME);
    examples.push((
        "challenges",
        f.call(
            "GET",
            "/api/community/challenges/hill",
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));
    // Activity pages share counts and retain invitations beyond the current page.
    let activity = f
        .call(
            "GET",
            "/api/activity/hill?limit=2",
            Some("hill-secret"),
            Value::Null,
        )
        .await;
    let before = activity["next_before"].as_i64().unwrap();
    examples.push(("activity", activity));
    examples.push((
        "activity_older",
        f.call(
            "GET",
            &format!("/api/activity/hill?limit=2&before={before}"),
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));
    examples.push((
        "challenge_action",
        f.call(
            "POST",
            &format!("/api/community/challenges/hill/{invited}"),
            Some("hill-secret"),
            json!({"action": "accept"}),
        )
        .await,
    ));

    // Keep the historical row in this fixture; saving a new deck win would shift later ids.
    {
        let mut store = f.app.store.lock().unwrap();
        let day = store.clock("hill").unwrap().day(STUDY_TIME);
        store
            .send_once(
                &crate::notifications::Outgoing {
                    to: "cerro",
                    from: "hill",
                    title: "Deck complete",
                    body: "hill has finished their Spanish studies for today.",
                    kind: "completion",
                },
                &format!("deck-share:hill:1:{day}"),
                day,
                STUDY_TIME,
                false,
            )
            .unwrap();
    }

    // Records and study history come last: hill's earlier study days, uploaded here, change no
    // example above. Two and three days ago, so the history has more than today.
    let earlier: Vec<Value> = [(3, 4), (2, 6)]
        .iter()
        .flat_map(|&(days_ago, count)| {
            let first = STUDY_TIME - days_ago * 86_400_000 - 60 * 60_000;
            (0..count).map(move |index| {
                json!({
                    "id": first + index * 1_000,
                    "cid": 2_000 + days_ago * 100 + index,
                    "last_ivl": 1,
                    "ivl": 3,
                    "time_ms": 9_000,
                    "kind": 1,
                    "ease": 3
                })
            })
        })
        .collect();
    f.call(
        "POST",
        "/api/reviews/hill",
        Some("hill-secret"),
        json!({"reviews": earlier, "clock": {"offset_west_min": 0, "rollover_hour": 4}}),
    )
    .await;
    examples.push((
        "records",
        f.call("GET", "/api/records", Some("hill-secret"), Value::Null)
            .await,
    ));
    examples.push((
        "study",
        f.call("GET", "/api/study/hill", Some("hill-secret"), Value::Null)
            .await,
    ));
    // Account settings come after the examples above, since they change how Ana signs in. Ana linked GitHub.
    f.app
        .store
        .lock()
        .unwrap()
        .conn
        .execute(
            "insert into sign_in_links (provider, subject, user, created_at) values ('github', 'example-subject', 'ana', ?1)",
            [STUDY_TIME],
        )
        .unwrap();
    examples.push((
        "sign_in_methods",
        f.call("GET", "/api/sign-in/ana", Some(&ana), Value::Null)
            .await,
    ));
    examples.push((
        "account",
        f.call("GET", "/api/accounts/ana", Some(&ana), Value::Null)
            .await,
    ));
    examples.push((
        "password_change",
        f.call(
            "POST",
            "/api/sign-in/ana",
            Some(&ana),
            json!({"action": "password", "current": PASSWORD, "password": "an even longer pw", "sign_out_others": false}),
        )
        .await,
    ));
    examples.push((
        "devices_sign_out",
        f.call(
            "POST",
            "/api/devices/ana",
            Some(&ana),
            json!({"action": "sign_out_others"}),
        )
        .await,
    ));

    let browser = f
        .call(
            "POST",
            "/api/sign-in/ana",
            Some(&ana),
            json!({"action": "browser", "provider": "github", "purpose": "reauth"}),
        )
        .await;
    let ticket = browser["url"].as_str().unwrap().split("ticket=").nth(1);
    f.keep_secret(&Value::from(ticket.unwrap()), "example-ticket");
    examples.push(("sign_in_browser", browser));

    // Ana turns two-factor on, signs in with a code, then turns it off with a recovery code.
    examples.push((
        "two_factor",
        f.call("GET", "/api/two-factor/ana", Some(&ana), Value::Null)
            .await,
    ));
    let begun = f
        .call(
            "POST",
            "/api/two-factor/ana",
            Some(&ana),
            json!({"action": "begin"}),
        )
        .await;
    let secret = begun["secret"].as_str().unwrap().to_string();
    f.keep_secret(&begun["secret"], "example-secret");
    examples.push(("two_factor_begin", begun));
    let enabled = f
        .call(
            "POST",
            "/api/two-factor/ana",
            Some(&ana),
            json!({"action": "enable", "password": "an even longer pw", "code": crate::two_factor::code_at(&secret, STUDY_TIME)}),
        )
        .await;
    for code in enabled["recovery_codes"].as_array().unwrap() {
        f.keep_secret(code, "example-recovery");
    }
    let recovery = enabled["recovery_codes"][0].as_str().unwrap().to_string();
    examples.push(("two_factor_enable", enabled));
    let (status, asked) = f
        .answer(
            "POST",
            "/api/accounts/tokens",
            None,
            json!({"user": "ana", "password": "an even longer pw", "device": "Pixel 9"}),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{asked}");
    examples.push(("sign_in_second_factor", asked));
    examples.push((
        "two_factor_disable",
        f.call(
            "POST",
            "/api/two-factor/ana",
            Some(&ana),
            json!({"action": "disable", "password": "an even longer pw", "code": recovery}),
        )
        .await,
    ));

    // Community reminders, the competition calendar and a conquered card, which the app's own
    // screens read. hill keeps the defaults until saving his choice.
    examples.push((
        "reminders",
        f.call(
            "GET",
            "/api/community/reminders/hill",
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));
    examples.push((
        "reminders_save",
        f.call(
            "POST",
            "/api/community/reminders/hill",
            Some("hill-secret"),
            json!({
                "gentle_daily": true,
                "urgent_streak": true,
                "freeze_used": false,
                "freeze_refill": false,
                "milestone": true,
                "weekly_closing": false,
                "weekly_recap": true,
                "reminder_hour": 19,
                "quiet_start": 22,
                "quiet_end": 8,
                "daily_limit": 2
            }),
        )
        .await,
    ));
    // hill unlocked Bluma before it was earned by study and keeps it; asking for it again
    // answers the list, with the progress toward Ankilope.
    f.app
        .store
        .lock()
        .unwrap()
        .add_unlock("hill", crate::companions::Unlock::Bluma, STUDY_TIME)
        .unwrap();
    examples.push((
        "unlocks_save",
        f.call_with(
            "POST",
            "/api/unlocks/hill",
            Some("hill-secret"),
            json!({"unlock": "bluma"}),
            &[(ART, DRAWS)],
        )
        .await,
    ));
    // Released clients know Bluma as `cow` and name no `bluma` in the header: the server
    // reads and answers her old id for them.
    examples.push((
        "unlocks_save_released",
        f.call(
            "POST",
            "/api/unlocks/hill",
            Some("hill-secret"),
            json!({"unlock": "cow"}),
        )
        .await,
    ));
    examples.push((
        "unlocks",
        f.call_with(
            "GET",
            "/api/unlocks/hill",
            Some("hill-secret"),
            Value::Null,
            &[(ART, DRAWS)],
        )
        .await,
    ));
    examples.push((
        "community",
        f.call(
            "GET",
            "/api/community?year=2026&month=10",
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));
    // One card hill forgot four times over the past weeks before it earned a 25-day interval
    // yesterday: a review failed into relearning, then the relearning step, four times. He says
    // what the card was. Rows: (kind, last_ivl, ivl, ease), ease 1 being Again.
    let answers: Vec<(i64, i64, i64, i64)> = std::iter::once((0, 0, 1, 3))
        .chain((0..4).flat_map(|_| [(1, 3, -600, 1), (2, -600, 1, 3)]))
        .chain([(1, 1, 8, 3), (1, 8, 25, 3)])
        .collect();
    let first = STUDY_TIME - answers.len() as i64 * 86_400_000;
    let card: Vec<Value> = answers
        .iter()
        .enumerate()
        .map(|(index, &(kind, last_ivl, ivl, ease))| {
            json!({
                "id": first + index as i64 * 86_400_000,
                "cid": 9_000,
                "last_ivl": last_ivl,
                "ivl": ivl,
                "time_ms": 7_000,
                "kind": kind,
                "ease": ease
            })
        })
        .collect();
    let conquered = first + (answers.len() as i64 - 1) * 86_400_000;
    f.call(
        "POST",
        "/api/reviews/hill",
        Some("hill-secret"),
        json!({"reviews": card, "clock": {"offset_west_min": 0, "rollover_hour": 4}}),
    )
    .await;
    f.app
        .store
        .lock()
        .unwrap()
        .conn
        .execute(
            "insert into conquest_labels (user, at, label) values ('hill', ?1, 'el murciélago')",
            [conquered],
        )
        .unwrap();
    // The worker keeps the conquest as a win, whose card the owner can share.
    crate::wins::create(
        &f.app.store.lock().unwrap().conn,
        "hill",
        &format!("conquered:{conquered}"),
        Clock::default().day(STUDY_TIME),
        STUDY_TIME,
        "Card conquered",
        "A card you forgot 4 times now stays with you for weeks.",
        &json!({}),
    )
    .unwrap();
    examples.push((
        "conquest",
        f.call(
            "GET",
            &format!("/api/conquests/hill/{conquered}"),
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));
    examples.push((
        "conquest_tell",
        f.call(
            "POST",
            &format!("/api/conquests/hill/{conquered}/tell"),
            Some("hill-secret"),
            json!({}),
        )
        .await,
    ));
    // Within a day, and until a friend cheers it, telling friends can be taken back.
    examples.push((
        "conquest_untell",
        f.call(
            "DELETE",
            &format!("/api/conquests/hill/{conquered}/tell"),
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));

    // Any moment can go to chosen friends with a note, and be taken back for a day.
    let note = "Took me a month!";
    let shared = f
        .call(
            "POST",
            "/api/share/hill",
            Some("hill-secret"),
            json!({
                "moment": {"conquest": conquered},
                "to": {"friends": ["cerro"]},
                "note": note
            }),
        )
        .await;
    let shared_win = shared["win"].as_i64().unwrap();
    examples.push(("share_moment", shared));
    let activity = f
        .call(
            "GET",
            "/api/activity/cerro?limit=1",
            Some("cerro-secret"),
            Value::Null,
        )
        .await;
    assert_eq!(activity["items"][0]["win"], shared_win);
    assert_eq!(activity["items"][0]["note"], note);
    examples.push(("activity_share_note", activity));
    examples.push((
        "share_undo",
        f.call(
            "DELETE",
            &format!("/api/share/hill/{shared_win}"),
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));

    // The global leaderboard: Ana ticked "Public profile" at sign-up, but now makes hers
    // private. With no friends yet she sees public standings and her own full row, which nobody
    // else sees until she turns the global leaderboard on. Then hill sees her there as a
    // stranger: name, level, XP and streak only.
    f.call("POST", "/api/reviews/ana", Some(&ana), f.reviews(2))
        .await;
    f.call(
        "POST",
        "/api/social/ana",
        Some(&ana),
        json!({"action": "visibility", "public": false}),
    )
    .await;
    examples.push((
        "leaderboard_global_hidden",
        f.call(
            "GET",
            "/api/leaderboard?scope=global",
            Some(&ana),
            Value::Null,
        )
        .await,
    ));
    examples.push((
        "global_leaderboard_on",
        f.call(
            "POST",
            "/api/decks/ana",
            Some(&ana),
            json!({"decks": [], "global_leaderboard": true}),
        )
        .await,
    ));
    examples.push((
        "leaderboard_global",
        f.call(
            "GET",
            "/api/leaderboard?scope=global&period=day",
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));
    // Hiding a stranger keeps their place in the ranking and changes only hill's view.
    examples.push((
        "leaderboard_hide",
        f.call(
            "POST",
            "/api/leaderboard/hidden/hill",
            Some("hill-secret"),
            json!({"action": "hide", "user": "ana"}),
        )
        .await,
    ));

    // Friends and groups come after everything above, whose circles they would otherwise change.
    // hill is friends with Friend, waits for Cerro, has a request from Ana, owns a group Ana joined
    // and belongs to one of Friend's.
    let befriend = |user: &str| json!({"action": "befriend", "user": user});
    for (user, token, other) in [
        ("hill", "hill-secret", "friend"),
        ("friend", "friend-secret", "hill"),
        ("hill", "hill-secret", "cerro"),
        ("ana", ana.as_str(), "hill"),
    ] {
        f.call(
            "POST",
            &format!("/api/social/{user}"),
            Some(token),
            befriend(other),
        )
        .await;
    }
    let created = f
        .call(
            "POST",
            "/api/social/hill",
            Some("hill-secret"),
            json!({"action": "create_group", "name": "Spanish club"}),
        )
        .await;
    let invite = created["groups"][0]["invite"].clone();
    f.keep_secret(&invite, "example-invite");
    let invite = invite.as_str().unwrap().to_string();
    let club = created["groups"][0]["id"].clone();
    examples.push(("group_create", created));
    f.call(
        "POST",
        "/api/social/ana",
        Some(&ana),
        json!({"action": "join", "invite": invite}),
    )
    .await;
    let owls = f
        .call(
            "POST",
            "/api/social/friend",
            Some("friend-secret"),
            json!({"action": "create_group", "name": "Night owls"}),
        )
        .await;
    f.call(
        "POST",
        "/api/social/hill",
        Some("hill-secret"),
        json!({"action": "join", "invite": owls["groups"][0]["invite"]}),
    )
    .await;
    examples.push((
        "social",
        f.call("GET", "/api/social/hill", Some("hill-secret"), Value::Null)
            .await,
    ));
    examples.push((
        "invite",
        f.call("GET", &format!("/api/invites/{invite}"), None, Value::Null)
            .await,
    ));
    examples.push((
        "social_change",
        f.call(
            "POST",
            "/api/social/hill",
            Some("hill-secret"),
            befriend("ana"),
        )
        .await,
    ));

    // A group's members, here Ana, get a moment named by its event key.
    examples.push((
        "share_moment_group",
        f.call(
            "POST",
            "/api/share/hill",
            Some("hill-secret"),
            json!({"moment": {"key": "level:3"}, "to": {"groups": [club]}}),
        )
        .await,
    ));

    // Undo after a second send, a minute later, takes back that send alone: Friend's row
    // goes, Ana's stays.
    f.clock.set(STUDY_TIME + 60_000);
    let to_friend = f
        .call(
            "POST",
            "/api/share/hill",
            Some("hill-secret"),
            json!({"moment": {"key": "level:3"}, "to": {"friends": ["friend"]}}),
        )
        .await;
    let undo_send = format!(
        "/api/share/hill/{}?until={}",
        to_friend["win"], to_friend["undo_until"]
    );
    examples.push((
        "share_undo_send",
        f.call("DELETE", &undo_send, Some("hill-secret"), Value::Null)
            .await,
    ));
    f.clock.set(STUDY_TIME);
    f.remember_links();

    // Cerro passes 10 hours of study; the worker's moment for Bluma reaches the inbox.
    f.call(
        "POST",
        "/api/reviews/cerro",
        Some("cerro-secret"),
        json!({
            "reviews": [{"id": STUDY_TIME - 60_000, "cid": 9_000, "last_ivl": 1, "ivl": 3, "time_ms": 36_000_000, "kind": 1, "ease": 3}],
            "clock": {"offset_west_min": 0, "rollover_hour": 4}
        }),
    )
    .await;
    {
        let profile = f.app.profile("cerro").unwrap();
        let mut store = f.app.store.lock().unwrap();
        let joined = crate::companions::moments(&store, "cerro", &profile).unwrap();
        store
            .queue_moments(
                "cerro",
                &joined,
                profile.day,
                STUDY_TIME,
                false,
                true,
                &crate::wins::stats(&profile),
            )
            .unwrap();
    }
    examples.push((
        "notifications_companion",
        // Only a client that names Bluma among the companions it draws is told she joined.
        f.call_with(
            "GET",
            "/api/notifications/cerro",
            Some("cerro-secret"),
            Value::Null,
            &[(ART, DRAWS)],
        )
        .await,
    ));

    // A new account with no review uploaded yet sees no one else, not even a friend who
    // studies; see crate::reciprocity. Last, so no other example sees this account.
    let newcomer = f
        .call(
            "POST",
            "/api/accounts",
            None,
            json!({"user": "newcomer", "password": PASSWORD, "device": "Pixel 7"}),
        )
        .await;
    f.keep_secret(&newcomer["token"], "example-token");
    let newcomer = newcomer["token"].as_str().unwrap().to_string();
    for (user, token, other) in [
        ("newcomer", newcomer.as_str(), "hill"),
        ("hill", "hill-secret", "newcomer"),
    ] {
        f.call(
            "POST",
            &format!("/api/social/{user}"),
            Some(token),
            json!({"action": "befriend", "user": other}),
        )
        .await;
    }
    examples.push((
        "leaderboard_locked",
        f.call("GET", "/api/leaderboard", Some(&newcomer), Value::Null)
            .await,
    ));
    examples.push((
        "activity_locked",
        f.call(
            "GET",
            "/api/activity/newcomer?limit=2",
            Some(&newcomer),
            Value::Null,
        )
        .await,
    ));

    // Isolate the new reference so earlier examples keep their ids and link numbering.
    let mut place = Fixture::new();
    crate::test_support::with_reviews(&place.app, "hill", 5);
    let shared = place.call(
        "POST",
        "/api/share/hill",
        Some("hill-secret"),
        json!({"moment": {"place": 1}, "to": {"friends": ["cerro"]}, "note": "A good study week"}),
    ).await;
    place.remember_links();
    examples.push(("share_place", place.stable(shared)));
    drop(place.app);
    std::fs::remove_dir_all(&place.path).unwrap();

    // Each new reference starts at win 1; no existing example changes its saved ids.
    enum ExampleMoment {
        Notification,
        Deck,
    }
    for kind in [ExampleMoment::Notification, ExampleMoment::Deck] {
        let mut extra = Fixture::new();
        let (name, moment) = match kind {
            ExampleMoment::Notification => {
                let store = extra.app.store.lock().unwrap();
                let at = STUDY_TIME - 10 * crate::game::DAY_MS;
                let id = crate::notifications::insert_notification(
                    &store.conn,
                    &crate::notifications::Outgoing {
                        to: "hill",
                        from: "",
                        title: "Your weekly study recap",
                        body: "You have studied 30 days in a row.",
                        kind: "reminder_weekly_recap",
                    },
                    store.clock("hill").unwrap().day(at),
                    at,
                    false,
                )
                .unwrap();
                ("share_notification", json!({"notification": id}))
            }
            ExampleMoment::Deck => (
                "share_deck_moment",
                json!({"deck": {"id": "7", "name": "My Japanese"}}),
            ),
        };
        let shared = extra
            .call(
                "POST",
                "/api/share/hill",
                Some("hill-secret"),
                json!({"moment": moment, "to": {"friends": ["cerro"]}, "note": "Proud of this"}),
            )
            .await;
        extra.remember_links();
        examples.push((name, extra.stable(shared)));
        drop(extra.app);
        std::fs::remove_dir_all(&extra.path).unwrap();
    }

    // Invitations to a group and messages between friends, in their own server so no
    // earlier example changes. hill and Cerro are friends; hill owns Spanish club.
    let mut social = Fixture::new();
    for user in ["hill", "cerro"] {
        crate::test_support::with_reviews(&social.app, user, 5);
    }
    for (user, token, other) in [
        ("hill", "hill-secret", "cerro"),
        ("cerro", "cerro-secret", "hill"),
    ] {
        social
            .call(
                "POST",
                &format!("/api/social/{user}"),
                Some(token),
                json!({"action": "befriend", "user": other}),
            )
            .await;
    }
    let created = social
        .call(
            "POST",
            "/api/social/hill",
            Some("hill-secret"),
            json!({"action": "create_group", "name": "Spanish club"}),
        )
        .await;
    social.keep_secret(&created["groups"][0]["invite"], "example-invite");
    let club = created["groups"][0]["id"].clone();
    let invited = social
        .call(
            "POST",
            "/api/social/hill",
            Some("hill-secret"),
            json!({"action": "invite", "group": club, "user": "cerro"}),
        )
        .await;
    examples.push(("group_invite", social.stable(invited)));
    let invitations = social
        .call(
            "GET",
            "/api/social/cerro",
            Some("cerro-secret"),
            Value::Null,
        )
        .await;
    examples.push(("social_invitation", social.stable(invitations)));
    let sent = social
        .call(
            "POST",
            "/api/messages/hill",
            Some("hill-secret"),
            json!({"to": "cerro", "message": "Want to do the verbs together?"}),
        )
        .await;
    examples.push(("message", social.stable(sent)));
    let inbox = social
        .call(
            "GET",
            "/api/activity/cerro?category=messages",
            Some("cerro-secret"),
            Value::Null,
        )
        .await;
    examples.push(("activity_messages", social.stable(inbox)));
    let accepted = social
        .call(
            "POST",
            "/api/social/cerro",
            Some("cerro-secret"),
            json!({"action": "accept_invite", "group": club}),
        )
        .await;
    examples.push(("group_invite_accept", social.stable(accepted)));
    drop(social.app);
    std::fs::remove_dir_all(&social.path).unwrap();

    // Cerro, from the configuration, signs in only with his token until he sets a password.
    // On a server of its own, so the examples above keep him configured.
    let converted = Fixture::new();
    examples.push((
        "sign_in_methods_token_only",
        converted
            .call(
                "GET",
                "/api/sign-in/cerro",
                Some("cerro-secret"),
                Value::Null,
            )
            .await,
    ));
    examples.push((
        "password_set_token_only",
        converted
            .call(
                "POST",
                "/api/sign-in/cerro",
                Some("cerro-secret"),
                json!({"action": "password", "password": PASSWORD, "sign_out_others": false}),
            )
            .await,
    ));
    drop(converted.app);
    std::fs::remove_dir_all(&converted.path).unwrap();

    // Friend uploads a companion pack and shows it to friends; hill, a friend, sees it. The
    // hash depends on libwebp's output, so it is replaced like a secret.
    let request = Request::builder()
        .method("POST")
        .uri("/api/packs/friend")
        .header("authorization", "Bearer friend-secret")
        .body(Body::from(crate::packs::sample_pack("mochi", 40)))
        .unwrap();
    let response = crate::test_support::route(&f.app, request).await;
    assert!(response.status().is_success());
    let uploaded: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    let sha = uploaded["sha256"].as_str().unwrap().to_string();
    f.keep_secret(&uploaded["sha256"], "example-pack");
    examples.push(("pack_upload", uploaded));
    examples.push((
        "pack_visibility",
        f.call(
            "PUT",
            &format!("/api/packs/friend/{sha}"),
            Some("friend-secret"),
            json!({"visibility": "friends"}),
        )
        .await,
    ));
    examples.push((
        "packs",
        f.call(
            "GET",
            "/api/packs/friend",
            Some("friend-secret"),
            Value::Null,
        )
        .await,
    ));
    examples.push((
        "packs_friends",
        f.call(
            "GET",
            "/api/packs/hill/friends",
            Some("hill-secret"),
            Value::Null,
        )
        .await,
    ));

    // A player on AnkiQuest Lite, which reads stock AnkiDroid: two answered cards, one of them
    // seen before, and a day's count with a card no state covers. On a server of its own, so the
    // examples above keep only exact review rows.
    let lite = Fixture::new();
    let secs = |ms: i64| ms / 1000;
    let clock = json!({"offset_west_min": 0, "rollover_hour": 4});
    let today = Clock::default().day(STUDY_TIME);
    lite.call(
        "POST",
        "/api/observations/cerro",
        Some("cerro-secret"),
        json!({"clock": clock, "read_at_ms": STUDY_TIME - 900_000, "cards": [
            {"cid": 1_700_000_000_001i64, "reps": 4, "type": 2, "interval": 9,
             "last_review_time_secs": secs(STUDY_TIME - 9 * 86_400_000)}
        ]}),
    )
    .await;
    examples.push((
        "observations",
        lite.call(
            "POST",
            "/api/observations/cerro",
            Some("cerro-secret"),
            json!({"clock": clock, "read_at_ms": STUDY_TIME - 60_000, "cards": [
                {"cid": 1_700_000_000_001i64, "reps": 5, "type": 2, "interval": 21,
                 "last_review_time_secs": secs(STUDY_TIME - 300_000)},
                {"cid": 1_700_000_000_002i64, "reps": 2, "type": 1, "interval": 0,
                 "last_review_time_secs": secs(STUDY_TIME - 240_000)}
            ], "days": [{"day": today, "cards": 3}]}),
        )
        .await,
    ));
    examples.push((
        "leaderboard_observed",
        lite.call("GET", "/api/leaderboard", Some("cerro-secret"), Value::Null)
            .await,
    ));
    drop(lite.app);
    std::fs::remove_dir_all(&lite.path).unwrap();

    // Review data donations, on a server of their own so the capabilities example keeps
    // listing the default server's features. Ana's signed-in device uploads its export,
    // the account lists it, then she withdraws and the feed names her campaign id.
    let donations = Fixture::switched_on();
    donations
        .call(
            "POST",
            "/api/accounts",
            None,
            json!({"user": "ana", "password": PASSWORD, "device": "Pixel 8"}),
        )
        .await;
    let signed_in = donations
        .call(
            "POST",
            "/api/accounts/tokens",
            None,
            json!({"user": "ana", "password": PASSWORD, "device": "Pixel 9"}),
        )
        .await;
    let token = signed_in["token"].as_str().unwrap().to_string();
    let id = "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f";
    donations
        .call(
            "PUT",
            &format!("/api/donations/ana/{id}/enrollment"),
            Some(&token),
            json!({"disclosure": 1}),
        )
        .await;
    let stored = donations
        .call_raw(
            "PUT",
            &format!("/api/donations/ana/{id}"),
            Some(&token),
            b"example-export",
            &[
                ("x-ankiquest-disclosure", "1"),
                ("x-ankiquest-reviews", "7"),
            ],
        )
        .await;
    examples.push(("donation_upload", stored));
    let listed = donations
        .call("GET", "/api/donations/ana", Some(&token), Value::Null)
        .await;
    examples.push(("donations", listed));
    donations
        .call(
            "PUT",
            &format!("/api/donations/ana/{id}/retraction/campaign"),
            Some(&token),
            Value::Null,
        )
        .await;
    examples.push((
        "campaign_withdrawals",
        donations
            .call("GET", "/api/campaign/withdrawals", None, Value::Null)
            .await,
    ));
    // Another collection donates without an account.
    let id = "8af9e62a-e9ba-4943-8547-0948fc9a72fd";
    let endpoint = format!("/api/accountless-donations/{id}");
    let code = (
        "x-ankiquest-retraction-code",
        "0123456789abcdef0123456789abcdef",
    );
    let enrolled = donations
        .call_raw(
            "PUT",
            &format!("{endpoint}/enrollment"),
            None,
            br#"{"disclosure":1}"#,
            &[code],
        )
        .await;
    examples.push(("donation_without_account", enrolled));
    let stored = donations
        .call_raw(
            "PUT",
            &endpoint,
            None,
            b"example-export",
            &[
                code,
                ("x-ankiquest-disclosure", "1"),
                ("x-ankiquest-reviews", "7"),
            ],
        )
        .await;
    examples.push(("donation_without_account_upload", stored));
    let refused = donations
        .answer("POST", "/api/messages/ana", Some(&token), json!({}))
        .await;
    assert_eq!(refused.0, axum::http::StatusCode::FORBIDDEN);
    examples.push(("terms_required", refused.1));
    for (name, method, body) in [
        ("terms", "GET", Value::Null),
        (
            "terms_accept",
            "POST",
            json!({"version": crate::terms::VERSION}),
        ),
    ] {
        let answer = donations
            .call(method, "/api/terms/ana", Some(&token), body)
            .await;
        examples.push((name, answer));
    }
    drop(donations.app);
    std::fs::remove_dir_all(&donations.path).unwrap();

    let update = std::env::var_os("UPDATE_API_EXAMPLES").is_some_and(|v| v == "1");
    let dir = examples_dir();
    let mut stale = Vec::new();
    for (name, value) in examples {
        let file = dir.join(format!("{name}.json"));
        let text = serde_json::to_string_pretty(&f.stable(value)).unwrap() + "\n";
        if update {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&file, text).unwrap();
        } else if std::fs::read_to_string(&file)
            .map(|saved| saved.replace("\r\n", "\n"))
            .ok()
            != Some(text)
        {
            stale.push(format!("docs/api/examples/{name}.json"));
        }
    }
    drop(f.app);
    std::fs::remove_dir_all(&f.path).unwrap();
    assert!(
        stale.is_empty(),
        "{} no longer match the handlers. If the change is intended, regenerate them with \
         `UPDATE_API_EXAMPLES=1 cargo test api_examples` and commit the result.",
        stale.join(", ")
    );
}
