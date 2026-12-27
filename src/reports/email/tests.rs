use super::*;
use crate::config::Config;
use crate::test_support::{app_from, cleanup, temporary_store};
use std::io::{Read, Write};

const HOUR: i64 = HOUR_MS;
/// 08:00 UTC on some day.
const MORNING: i64 = 20_000 * DAY_MS + 8 * HOUR;

fn report(conn: &Connection, receipt: &str, resolved: Option<i64>) {
    conn.execute(
        "insert into abuse_reports
         (receipt, reporter, target, kind, source, reason, evidence, submitted, resolved, expires)
         values (?1, 'hill', 'spammer-' || ?1, 'profile', 0, 'spam', 'Buy now', 1, ?2, ?3)",
        params![receipt, resolved, i64::MAX],
    )
    .unwrap();
}

#[test]
fn the_check_runs_once_a_day_after_the_hour_and_counts_each_report_once() {
    let (store, dir) = temporary_store();
    let conn = &store.conn;
    assert_eq!(due(conn, 8, MORNING - 1).unwrap(), None, "before the hour");

    let quiet = due(conn, 8, MORNING).unwrap().unwrap();
    assert_eq!(quiet.count, 0);
    record(conn, &quiet).unwrap();

    report(conn, "a", None);
    report(conn, "b", None);
    report(conn, "c", Some(MORNING));
    assert_eq!(due(conn, 8, MORNING + HOUR).unwrap(), None, "once a day");

    let next = due(conn, 8, MORNING + DAY_MS).unwrap().unwrap();
    assert_eq!(next.count, 2, "resolved reports are not new");
    record(conn, &next).unwrap();

    conn.execute("delete from abuse_reports where receipt = 'a'", [])
        .unwrap();
    report(conn, "d", None);
    let after = due(conn, 8, MORNING + 2 * DAY_MS).unwrap().unwrap();
    assert_eq!(after.count, 1, "only reports since the last email");
    cleanup(store, dir);
}

#[test]
fn a_deferred_check_waits_an_hour_and_keeps_its_reports() {
    let (store, dir) = temporary_store();
    let conn = &store.conn;
    report(conn, "a", None);
    defer(conn, MORNING).unwrap();
    assert_eq!(due(conn, 8, MORNING + HOUR - 1).unwrap(), None);
    assert_eq!(due(conn, 8, MORNING + HOUR).unwrap().unwrap().count, 1);
    cleanup(store, dir);
}

#[test]
fn the_message_has_the_count_and_the_command_only() {
    let (subject, text) = message(1);
    assert_eq!(subject, "AnkiQuest: 1 new player report");
    assert!(
        text.starts_with("1 new player report has come in"),
        "{text}"
    );
    assert!(text.contains("ankiquest-admin reports"));
    let (subject, text) = message(3);
    assert_eq!(subject, "AnkiQuest: 3 new player reports");
    assert!(
        text.starts_with("3 new player reports have come in"),
        "{text}"
    );
}

/// Answers one request with `status` and `body`, and hands back the request it got.
fn local_api(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 2048];
        loop {
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0, "the request ended early");
            request.extend_from_slice(&buffer[..count]);
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        write!(
            stream,
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8(request).unwrap()
    });
    (address, server)
}

const SENT: &str =
    r#"{"success":true,"errors":[],"messages":[],"result":{"delivered":["a@example.org"]}}"#;

#[test]
fn the_email_goes_to_the_account_with_the_token_and_no_report_content() {
    let (api, server) = local_api(200, SENT);
    let settings = Settings::for_test(&["a@example.org", "b@example.org"]);
    send(&settings, &api, 2).unwrap();
    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /accounts/0123abcd/email/sending/send HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request
            .to_lowercase()
            .contains("\r\nauthorization: bearer test-token\r\n"),
        "{request}"
    );
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["to"], json!(["a@example.org", "b@example.org"]));
    assert_eq!(body["from"]["address"], "reports@example.org");
    assert_eq!(body["subject"], "AnkiQuest: 2 new player reports");
    for secret in ["spammer", "Buy now", "hill"] {
        assert!(!request.contains(secret), "{secret} leaked");
    }
}

#[test]
fn a_refused_email_is_an_error_with_cloudflares_reason() {
    let (api, server) = local_api(
        403,
        r#"{"success":false,"errors":[{"code":10204,"message":"email.sending.error.sender_not_configured"}],"result":null}"#,
    );
    let error = send(&Settings::for_test(&["a@example.org"]), &api, 1)
        .unwrap_err()
        .to_string();
    server.join().unwrap();
    assert!(error.contains("403"), "{error}");
    assert!(error.contains("10204"), "{error}");
    assert!(!error.contains("test-token"), "{error}");
}

#[test]
fn a_200_without_success_is_an_error() {
    let (api, server) = local_api(200, r#"{"success":false,"errors":[]}"#);
    assert!(send(&Settings::for_test(&["a@example.org"]), &api, 1).is_err());
    server.join().unwrap();
}

fn app_sending_to(to: &[&str]) -> (crate::app::App, PathBuf) {
    let (store, dir) = temporary_store();
    let mut config: Config = serde_json::from_str("{}").unwrap();
    config.report_email = Some(Settings::for_test(to));
    (app_from(store, config), dir)
}

#[test]
fn a_failed_send_tries_again_an_hour_later_and_then_counts_as_done() {
    let (app, dir) = app_sending_to(&["a@example.org"]);
    report(&app.store.lock().unwrap().conn, "a", None);

    let (api, server) = local_api(500, r#"{"success":false,"errors":[]}"#);
    assert!(run(&app, &api, MORNING).is_err());
    server.join().unwrap();
    // Nothing listens here: a send in the next hour would fail the test with an error.
    run(&app, "http://127.0.0.1:9", MORNING + HOUR - 1).unwrap();

    let (api, server) = local_api(200, SENT);
    run(&app, &api, MORNING + HOUR).unwrap();
    assert!(server.join().unwrap().contains("1 new player report"));
    run(&app, "http://127.0.0.1:9", MORNING + 2 * HOUR).unwrap();
    // The next day has nothing new, so nothing is sent.
    run(&app, "http://127.0.0.1:9", MORNING + DAY_MS).unwrap();
    cleanup(app, dir);
}

#[test]
fn without_settings_nothing_runs() {
    let (store, dir) = temporary_store();
    report(&store.conn, "a", None);
    let config: Config = serde_json::from_str("{}").unwrap();
    assert!(config.report_email.is_none(), "off by default");
    let app = app_from(store, config);
    run(&app, "http://127.0.0.1:9", MORNING).unwrap();
    let rows: i64 = app
        .store
        .lock()
        .unwrap()
        .conn
        .query_row("select count(*) from report_email", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    cleanup(app, dir);
}

fn loaded(settings: Value, token: &str) -> Result<(), String> {
    let (store, dir) = temporary_store();
    let file = dir.join("token");
    std::fs::write(&file, token).unwrap();
    let mut settings = settings;
    settings["token_file"] = json!(file);
    let result = serde_json::from_value::<Settings>(settings)
        .map_err(|e| e.to_string())
        .and_then(|mut settings| {
            settings.load().map_err(|e| e.to_string())?;
            assert_eq!(settings.token, "secret");
            Ok(())
        });
    cleanup(store, dir);
    result
}

#[test]
fn settings_are_checked_at_startup() {
    let good = json!({"to": ["a@example.org"], "from": "r@example.org", "account_id": "0123abcd"});
    loaded(good.clone(), "secret\n").unwrap();
    let error = loaded(good.clone(), " \n").unwrap_err();
    assert!(error.contains("empty"), "{error}");
    for (key, value) in [
        ("to", json!([])),
        ("to", json!(["a@example.org\r\nBcc: x@example.org"])),
        ("to", json!(["Name <a@example.org>"])),
        ("from", json!("nobody")),
        ("account_id", json!("../zones")),
        ("hour_utc", json!(24)),
    ] {
        let mut settings = good.clone();
        settings[key] = value.clone();
        assert!(loaded(settings, "secret").is_err(), "{key} = {value}");
    }
    let mut unknown = good;
    unknown["token"] = json!("inline");
    assert!(
        loaded(unknown, "secret").is_err(),
        "tokens only come from a file"
    );
}
