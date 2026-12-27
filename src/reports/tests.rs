use super::*;
use crate::admin::{self, Command};
use crate::notifications::{Outgoing, WITHHELD};
use crate::test_support::{
    FixedClock, app_with, call, cleanup, json_response, route, sign_up, with_reviews,
};
use axum::body::Body;
use axum::http::{Request, header};
use std::path::PathBuf;
use tower::ServiceExt;

const START: i64 = 1_800_000_000_123;
const ALICE: &str = "/api/reports/alice";

fn fixture() -> (Arc<App>, PathBuf) {
    app_with(json!({
        "private_site": true,
        "public_url": "https://anki.example.test",
        "configured_tokens": "enabled",
        "users": {
            "alice": {"token": "alice-token"},
            "bob": {"token": "bob-token"},
            "carol": {"token": "carol-token"}
        }
    }))
}

fn message(app: &App, now: i64) -> i64 {
    let item = Outgoing {
        to: "alice",
        from: "bob",
        title: "Not part of the evidence",
        body: "Synthetic message",
        kind: "message",
    };
    app.store.lock().unwrap().send(&item, 0, now).unwrap()
}

fn payload(id: i64) -> Value {
    json!({"source": {"notification": id}, "reason": "spam"})
}

fn count(app: &App) -> i64 {
    let store = app.store.lock().unwrap();
    let sql = "select count(*) from abuse_reports";
    store.conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

async fn request(app: &Arc<App>, req: Request<Body>) -> (StatusCode, Value) {
    let router = crate::router(app.clone());
    json_response(router.oneshot(req).await.unwrap()).await
}

async fn send(
    app: &Arc<App>,
    method: &str,
    path: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request(app, req).await
}

async fn report(app: &Arc<App>, id: i64) -> Value {
    let (status, body) = send(app, "POST", ALICE, "alice-token", payload(id)).await;
    assert_eq!(status, StatusCode::OK);
    let receipt = body["receipt"].as_str().unwrap();
    assert_eq!(body, json!({"receipt": receipt}));
    body
}

#[tokio::test]
async fn apps_and_operators_find_reports() {
    let (app, path) = fixture();
    let (_, caps) = call(&app, "GET", "/api/capabilities", "", Value::Null).await;
    let features = caps["features"].as_array().unwrap();
    assert!(features.contains(&json!("reports")));
    let words = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
    assert_eq!(admin::parse(&words("reports")).unwrap(), Command::Reports);
    assert_eq!(
        admin::parse(&words("resolve-report 1")).unwrap(),
        Command::ResolveReport(1)
    );
    cleanup(app, path);
}

/// Whether the database or its log still holds `text`.
fn on_disk(dir: &std::path::Path, text: &str) -> bool {
    ["ankiquest.db", "ankiquest.db-wal"].iter().any(|name| {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    })
}

#[tokio::test]
async fn a_withdrawn_report_leaves_no_copy_on_disk() {
    let (app, path) = fixture();
    let id = message(&app, now_ms());
    let first = report(&app, id).await;
    let receipt = first["receipt"].as_str().unwrap();
    // Only the report holds the text now.
    {
        let store = app.store.lock().unwrap();
        store.conn.execute("delete from notifications", []).unwrap();
        assert!(clear_log(&store.conn).unwrap());
    }
    for text in ["Synthetic message", receipt] {
        assert!(on_disk(&path, text), "{text}");
    }
    let url = format!("{ALICE}/{receipt}");
    let (status, _) = send(&app, "DELETE", &url, "alice-token", Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for text in ["Synthetic message", receipt] {
        assert!(!on_disk(&path, text), "{text}");
    }
    cleanup(app, path);
}

#[tokio::test]
async fn receipts_are_private() {
    let clock = FixedClock::at(START);
    let (app, path) = fixture();
    let first = report(&app, message(&app, START)).await;
    clock.set(START + 1);
    let second = report(&app, message(&app, START + 1)).await;

    let bob = "bob-token";
    let other = send(&app, "GET", ALICE, bob, Value::Null).await;
    assert_eq!(other.0, StatusCode::UNAUTHORIZED);
    let empty = send(&app, "GET", "/api/reports/bob", bob, Value::Null).await;
    assert_eq!(empty, (StatusCode::OK, json!({"reports": []})));

    let request = Request::get(ALICE)
        .header("authorization", "Bearer alice-token")
        .body(Body::empty())
        .unwrap();
    let router = crate::router(app.clone());
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let (status, mine) = json_response(response).await;
    assert_eq!(status, StatusCode::OK);
    let rows = json!({"reports": [
        {"receipt": second["receipt"], "submitted": START + 1},
        {"receipt": first["receipt"], "submitted": START}
    ]});
    assert_eq!(mine, rows);

    // A settings screen opened later can withdraw even after the message is gone.
    {
        let store = app.store.lock().unwrap();
        store.conn.execute("delete from notifications", []).unwrap();
    }
    let token = "alice-token";
    let url = format!("{ALICE}/{}", second["receipt"].as_str().unwrap());
    let result = send(&app, "DELETE", &url, token, Value::Null).await;
    assert_eq!(result.0, StatusCode::NO_CONTENT);
    let remaining = send(&app, "GET", ALICE, token, Value::Null).await;
    assert_eq!(remaining.1, json!({"reports": [rows["reports"][1]]}));

    // The deadline applies even when the background purge has not run yet.
    clock.set(START + MAX_AGE);
    let expired = send(&app, "GET", ALICE, token, Value::Null).await;
    assert_eq!(expired, empty);
    cleanup(app, path);
}

#[tokio::test]
async fn only_the_recipient_can_report() {
    let (app, path) = fixture();
    let id = message(&app, now_ms());
    let other = "carol-token";
    let (status, _) = send(&app, "POST", ALICE, other, payload(id)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let url = "/api/reports/carol";
    let missing = send(&app, "POST", url, other, payload(i64::MAX)).await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "POST", url, other, payload(id)).await, missing);

    let token = "alice-token";
    let mut forged = payload(id);
    forged["target"] = json!("carol");
    let (status, _) = send(&app, "POST", ALICE, token, forged).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for hidden in [1, WITHHELD] {
        let sql = "update notifications set push_only = ?1 where id = ?2";
        {
            let store = app.store.lock().unwrap();
            store.conn.execute(sql, [hidden, id]).unwrap();
        }
        assert_eq!(send(&app, "POST", ALICE, token, payload(id)).await, missing);
    }
    let old = message(&app, now_ms() - ACTIVITY_AGE_MS - 1);
    assert_eq!(
        send(&app, "POST", ALICE, token, payload(old)).await,
        missing
    );
    assert_eq!(count(&app), 0);
    cleanup(app, path);
}

#[tokio::test]
async fn browser_needs_origin_and_csrf() {
    let (app, path) = fixture();
    let id = message(&app, now_ms());
    let login = Request::post("/auth/session")
        .header("authorization", "Bearer alice-token")
        .body(Body::empty())
        .unwrap();
    let session = route(&app, login).await;
    let cookie = session.headers()[header::SET_COOKIE].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap();
    let origin = "https://anki.example.test";
    let wrong = "https://other.example.test";
    for (site, csrf, expected) in [
        (origin, "0", StatusCode::FORBIDDEN),
        (wrong, "1", StatusCode::FORBIDDEN),
        (origin, "1", StatusCode::OK),
    ] {
        let req = Request::post(ALICE)
            .header("content-type", "application/json")
            .header("origin", site)
            .header("cookie", cookie)
            .header("x-ankiquest-csrf", csrf)
            .body(Body::from(payload(id).to_string()))
            .unwrap();
        assert_eq!(request(&app, req).await.0, expected);
    }
    assert_eq!(count(&app), 1);
    cleanup(app, path);
}

#[tokio::test]
async fn deadlines_hide_then_purge() {
    let _clock = FixedClock::at(START);
    for (resolved, days) in [(None, 90), (Some(5), 35), (Some(60), 90), (Some(89), 90)] {
        let (app, path) = fixture();
        let id = message(&app, START);
        report(&app, id).await;
        {
            let store = app.store.lock().unwrap();
            let conn = &store.conn;
            if let Some(day) = resolved {
                let first = START + day * DAY_MS;
                assert!(resolve(conn, 1, first).unwrap());
                assert!(!resolve(conn, 1, first + DAY_MS).unwrap());
            }
            let deadline = START + days * DAY_MS;
            prune(conn, deadline - 1).unwrap();
            assert!(queue(conn, deadline - 1).unwrap().contains("Synthetic"));
            assert!(queue(conn, deadline).unwrap().is_empty());
            assert!(receipts(conn, "alice", deadline).unwrap().is_empty());
            assert!(!resolve(conn, 1, deadline).unwrap());
        }
        assert_eq!(count(&app), 1);
        for _ in 0..2 {
            prune(&app.store.lock().unwrap().conn, START + days * DAY_MS).unwrap();
            assert_eq!(count(&app), 0);
        }
        cleanup(app, path);
    }
}

#[tokio::test]
async fn retry_keeps_the_first_snapshot() {
    let clock = FixedClock::at(START);
    let (app, path) = fixture();
    let id = message(&app, START);
    let first = report(&app, id).await;
    {
        let store = app.store.lock().unwrap();
        let sql = "update notifications set body = 'changed', reply_to_body = 'other'";
        store.conn.execute(sql, []).unwrap();
    }
    let run = |cmd, at| admin::run(&path, app.config.settings(), cmd, at).unwrap();
    assert_eq!(run(Command::ResolveReport(1), START + DAY_MS), "resolved\n");
    clock.set(START + 20 * DAY_MS);
    assert_eq!(report(&app, id).await, first);
    run(Command::ResolveReport(1), now_ms());
    let output = run(Command::Reports, now_ms());
    let row: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(row["target"], "bob");
    assert_eq!(row["evidence"], "Synthetic message");
    assert_eq!(row["resolved"], START + DAY_MS);
    assert!(!output.contains("alice"));
    assert!(!output.contains("other"));
    assert!(!output.contains("Not part"));
    assert!(run(Command::Reports, START + 31 * DAY_MS).is_empty());
    assert_eq!(count(&app), 1);
    cleanup(app, path);
}

#[tokio::test]
async fn withdrawal_is_private() {
    let (app, path) = fixture();
    let id = message(&app, now_ms());
    let first = report(&app, id).await;
    let receipt = first["receipt"].as_str().unwrap();
    {
        let store = app.store.lock().unwrap();
        assert!(resolve(&store.conn, 1, now_ms()).unwrap());
    }
    for name in ["bob", "carol", "alice", "alice"] {
        let url = format!("/api/reports/{name}/{receipt}");
        let token = format!("{name}-token");
        let (status, _) = send(&app, "DELETE", &url, &token, Value::Null).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(count(&app), i64::from(name != "alice"));
    }
    cleanup(app, path);
}

#[tokio::test]
async fn rename_export_and_delete() {
    for name in ["alice", "bob"] {
        let (app, path) = app_with(json!({"registration": true}));
        let alice = sign_up(&app, "alice").await;
        let bob = sign_up(&app, "bob").await;
        let id = message(&app, now_ms());
        let (status, first) = send(&app, "POST", ALICE, &alice, payload(id)).await;
        assert_eq!(status, StatusCode::OK);
        let receipt = first["receipt"].as_str().unwrap();
        let password = "long enough pw";
        let change = json!({"user": "renamed", "password": password});
        let url = format!("/api/username/{name}");
        let token = if name == "alice" { &alice } else { &bob };
        let (status, _) = call(&app, "POST", &url, token, change).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(count(&app), 1);
        let owner = if name == "alice" { "renamed" } else { "alice" };
        let target = if name == "bob" { "renamed" } else { "bob" };
        let url = format!("/api/export/{owner}");
        let (_, mine) = call(&app, "GET", &url, &alice, Value::Null).await;
        let row = &mine["report_receipts"][0];
        assert_eq!(row["receipt"], receipt);
        assert!(row["submitted"].is_i64());
        assert_eq!(row.as_object().unwrap().len(), 2);
        let url = format!("/api/export/{target}");
        let (status, theirs) = call(&app, "GET", &url, &bob, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(theirs.get("report_receipts").is_none());
        assert!(!theirs.to_string().contains(receipt));
        let body = json!({"password": password});
        let url = "/api/accounts/renamed";
        let (status, _) = call(&app, "DELETE", url, token, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(count(&app), 0);
        cleanup(app, path);
    }
}

#[tokio::test]
async fn limits_survive_withdrawal() {
    let clock = FixedClock::at(START);
    let (app, path) = fixture();
    let id = message(&app, START);
    let first = report(&app, id).await;
    for _ in 1..DAILY_LIMIT {
        report(&app, message(&app, START)).await;
    }
    assert_eq!(report(&app, id).await, first);
    let url = format!("{ALICE}/{}", first["receipt"].as_str().unwrap());
    let token = "alice-token";
    send(&app, "DELETE", &url, token, Value::Null).await;
    let next = message(&app, START);
    let (status, _) = send(&app, "POST", ALICE, token, payload(next)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    clock.set(START + DAY_MS);
    report(&app, next).await;
    assert_eq!(count(&app), DAILY_LIMIT);
    cleanup(app, path);
}

#[tokio::test]
async fn only_visible_names_are_copied() {
    let (app, path) = app_with(json!({"registration": true}));
    let token = sign_up(&app, "alice").await;
    sign_up(&app, "bob").await;
    with_reviews(&app, "alice", 1);

    let profile = json!({"source": {"profile": "bob"}, "reason": "harassment"});
    let group = json!({"source": {"group": 1}, "reason": "other"});
    {
        let store = app.store.lock().unwrap();
        let sql = "insert into groups values (1, 'Name only', 'private-code', 'bob', 1);
                   insert into group_members values (1, 'bob', 1, 1);";
        store.conn.execute_batch(sql).unwrap();
    }
    for body in [&profile, &group] {
        let reply = send(&app, "POST", ALICE, &token, body.clone()).await;
        assert_eq!(reply.0, StatusCode::NOT_FOUND);
    }

    {
        let store = app.store.lock().unwrap();
        let sql = "insert into group_members values (1, 'alice', 0, 2)";
        store.conn.execute(sql, []).unwrap();
    }
    for body in [profile, group.clone()] {
        let reply = send(&app, "POST", ALICE, &token, body).await;
        assert_eq!(reply.0, StatusCode::OK);
    }
    {
        let store = app.store.lock().unwrap();
        store.conn.execute("delete from groups", []).unwrap();
        let output = queue(&store.conn, now_ms()).unwrap();
        assert!(output.contains("Name only"));
        assert!(!output.contains("private-code"));
    }
    let reply = send(&app, "POST", ALICE, &token, group).await;
    assert_eq!(reply.0, StatusCode::NOT_FOUND);
    assert_eq!(count(&app), 2);
    cleanup(app, path);
}

#[tokio::test]
async fn invitation_requires_live_row() {
    let _clock = FixedClock::at(START);
    let (app, path) = fixture();
    let id = message(&app, START);
    let token = "alice-token";
    {
        let store = app.store.lock().unwrap();
        let sql = "insert into groups values (1, 'Name', 'secret', 'bob', 1);
                   update notifications set kind = 'group_invite', group_id = 1;";
        store.conn.execute_batch(sql).unwrap();
    }
    let missing = send(&app, "POST", ALICE, token, payload(id)).await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    {
        let store = app.store.lock().unwrap();
        let sql = "insert into group_invitations
                   (group_id, user, invited_by, created_at, notification)
                   values (1, 'alice', 'bob', ?1, ?2)";
        store.conn.execute(sql, [START, id]).unwrap();
        let mute = "insert into muted_people values ('alice', 'bob', ?1)";
        store.conn.execute(mute, [START]).unwrap();
    }
    assert_eq!(send(&app, "POST", ALICE, token, payload(id)).await, missing);
    {
        let store = app.store.lock().unwrap();
        store.conn.execute("delete from muted_people", []).unwrap();
    }
    report(&app, id).await;
    {
        let store = app.store.lock().unwrap();
        let sql = "update group_invitations set state = 'declined'";
        store.conn.execute(sql, []).unwrap();
    }
    assert_eq!(send(&app, "POST", ALICE, token, payload(id)).await, missing);
    assert_eq!(count(&app), 1);
    cleanup(app, path);
}

#[tokio::test]
async fn failed_write_charges_nothing() {
    let (app, path) = fixture();
    let id = message(&app, now_ms());
    {
        let store = app.store.lock().unwrap();
        let sql = "create trigger fail_insert before insert on abuse_reports
                   begin select raise(abort, 'synthetic write failure'); end;";
        store.conn.execute_batch(sql).unwrap();
    }
    let result = send(&app, "POST", ALICE, "alice-token", payload(id)).await;
    assert_eq!(result.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(count(&app), 0);
    {
        let store = app.store.lock().unwrap();
        let sql = "select count(*) from report_limits";
        let charges: i64 = store.conn.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(charges, 0);
        store.conn.execute("drop trigger fail_insert", []).unwrap();
    }
    report(&app, id).await;
    assert_eq!(count(&app), 1);
    cleanup(app, path);
}

#[tokio::test]
async fn a_blocked_player_can_still_be_reported_by_who_blocked_them() {
    let (app, path) = fixture();
    let sql = "insert into blocked_people values ('alice', 'bob', 1)";
    app.store.lock().unwrap().conn.execute(sql, []).unwrap();
    let about = |user: &str| json!({"source": {"profile": user}, "reason": "harassment"});
    let sent = send(&app, "POST", ALICE, "alice-token", about("bob")).await;
    assert_eq!(sent.0, StatusCode::OK);
    let bob = "/api/reports/bob";
    let hidden = send(&app, "POST", bob, "bob-token", about("alice")).await;
    assert_eq!(hidden.0, StatusCode::NOT_FOUND);
    cleanup(app, path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rehearsal_over_loopback() {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::{Duration, Instant};

    fn hit(a: SocketAddr, key: &str, verb: &str, url: &str, body: Value, want: u16) -> Value {
        let data = body.to_string();
        let size = data.len();
        let timeout = Duration::from_secs(30);
        let mut sock = TcpStream::connect_timeout(&a, timeout).unwrap();
        sock.set_read_timeout(Some(timeout)).unwrap();
        sock.set_write_timeout(Some(timeout)).unwrap();
        let head = format!("{verb} {url} HTTP/1.0\r\nHost: localhost\r\n");
        let auth = format!("Authorization: Bearer {key}\r\n");
        let mime = "Content-Type: application/json\r\n";
        let tail = format!("Connection: close\r\nContent-Length: {size}\r\n\r\n");
        write!(sock, "{head}{auth}{mime}{tail}{data}").unwrap();
        let mut reply = String::new();
        sock.read_to_string(&mut reply).unwrap();
        let (headers, text) = reply.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap();
        assert_eq!(status, want.to_string(), "{verb} {url}");
        if text.is_empty() {
            return Value::Null;
        }
        serde_json::from_str(text).unwrap()
    }

    let (app, path) = app_with(json!({
        "private_site": true,
        "registration": true,
        "terms": true,
        "privacy": {"operator": "Test", "contact": "contact@example.org"}
    }));
    let alice = sign_up(&app, "alice").await;
    let bob = sign_up(&app, "bob").await;
    with_reviews(&app, "alice", 500);
    with_reviews(&app, "bob", 500);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = crate::router(app.clone());
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, service);
    let task = tokio::spawn(async move { server.await.unwrap() });
    let social = "/api/social/alice";
    let terms = "/api/terms/alice";
    let profile = "/api/profile/alice";
    let group = json!({"action": "create_group", "name": "Club"});
    let block = json!({"action": "block", "user": "bob"});
    let issue = json!({"source": {"profile": "bob"}, "reason": "harassment"});
    let version = json!({"version": crate::terms::VERSION});
    hit(addr, &alice, "POST", social, group.clone(), 403);
    hit(addr, &alice, "POST", social, block, 200);
    let sent = hit(addr, &alice, "POST", ALICE, issue.clone(), 200);
    let receipt = sent["receipt"].as_str().unwrap();
    let mine = hit(addr, &alice, "GET", ALICE, Value::Null, 200);
    assert_eq!(mine["reports"][0]["receipt"], receipt);
    let other = hit(addr, &bob, "GET", "/api/reports/bob", Value::Null, 200);
    assert_eq!(other["reports"], json!([]));
    let url = format!("{ALICE}/{receipt}");
    hit(addr, &alice, "DELETE", &url, Value::Null, 204);
    assert_eq!(count(&app), 0);
    let people = hit(addr, &alice, "GET", social, Value::Null, 200);
    assert_eq!(people["blocked"][0]["user"], "bob");
    let accept = hit(addr, &alice, "POST", terms, version, 200);
    assert_eq!(accept["accepted"], true);
    hit(addr, &alice, "POST", social, group, 200);

    let mut times = Vec::new();
    let start = Instant::now();
    for _ in 0..6 {
        let workers = (0..4).map(|_| {
            let key = alice.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                hit(addr, &key, "GET", profile, Value::Null, 200);
                t.elapsed().as_micros()
            })
        });
        let handles: Vec<_> = workers.collect();
        for handle in handles {
            times.push(handle.join().unwrap());
        }
    }
    times.sort_unstable();
    let elapsed = start.elapsed().as_millis();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status.lines().find(|line| line.starts_with("VmHWM:"));
    let summary = format!("24 profile reads in {elapsed}ms, 4 workers, process peak {peak:?}");
    let median = (times[11] + times[12]) / 2;
    let p95 = times[22];
    let mut log = std::io::stderr();
    writeln!(log, "{summary}, median {median}us, p95 {p95}us").unwrap();
    hit(addr, &alice, "POST", ALICE, issue, 200);
    assert_eq!(count(&app), 1);
    let delete = json!({"password": "long enough pw"});
    hit(addr, &alice, "DELETE", "/api/accounts/alice", delete, 204);
    assert_eq!(count(&app), 0);
    task.abort();
    let _ = task.await;
    cleanup(app, path);
}
