use super::*;
use crate::oauth::tests::{
    FORM, ORIGIN, cookie, fixture, json, location, param, provider, send, sign_up, text,
};
use crate::oauth::{COOKIE, SIGNUP_PATH};
use crate::test_support::cleanup;

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const LOOPBACK_REDIRECT: &str = "http://127.0.0.1:53682/callback";
const APP_REDIRECT: &str = "org.ankiquest.ankidroid:/oauth";

fn start_uri(provider: &str, redirect: &str) -> String {
    format!(
        "/auth/oauth/{provider}/app?redirect_uri={}&state=app-state.1&code_challenge={}&code_challenge_method=S256&device=Pixel%209",
        access::encoded_next(redirect),
        challenge(VERIFIER)
    )
}

/// Opens the app's sign-in and comes back from the provider with `code`.
async fn from_provider(app: &Arc<App>, provider: &str, redirect: &str) -> Response {
    let started = send(app, "GET", &start_uri(provider, redirect), &[], "").await;
    assert_eq!(started.status(), StatusCode::SEE_OTHER);
    let state = param(&location(&started), "state");
    let flow = cookie(&started, COOKIE).unwrap();
    send(
        app,
        "GET",
        &format!("/auth/oauth/{provider}/callback?code=good-code&state={state}"),
        &[("cookie", &flow)],
        "",
    )
    .await
}

/// Presses Continue on the confirmation page `page`.
async fn confirm_page(app: &Arc<App>, provider: &str, page: Response, origin: &str) -> Response {
    assert_eq!(page.status(), StatusCode::OK);
    confirm_with_code(app, provider, page, origin, "").await
}

/// Presses Continue on the confirmation page `page` with `code` in its two-factor field.
async fn confirm_with_code(
    app: &Arc<App>,
    provider: &str,
    page: Response,
    origin: &str,
    code: &str,
) -> Response {
    let flow = cookie(&page, COOKIE).unwrap();
    let html = text(page).await;
    let nonce = html
        .split(r#"name="nonce" value=""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    send(
        app,
        "POST",
        &format!("/auth/oauth/{provider}/app"),
        &[
            ("cookie", &flow),
            ("content-type", FORM),
            ("origin", origin),
        ],
        &format!("nonce={nonce}&code={code}"),
    )
    .await
}

async fn exchange_code(app: &Arc<App>, code: &str, verifier: &str, redirect: &str) -> Response {
    send(
        app,
        "POST",
        TOKEN_PATH,
        &[("content-type", "application/json")],
        &serde_json::json!({"code": code, "code_verifier": verifier, "redirect_uri": redirect})
            .to_string(),
    )
    .await
}

/// The code in the address the browser is sent back to, after checking the rest of it.
fn code_in(response: &Response, redirect: &str) -> String {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let back = location(response);
    assert!(back.starts_with(&format!("{redirect}?code=")), "{back}");
    assert_eq!(param(&back, "state"), "app-state.1");
    param(&back, "code")
}

#[test]
fn loopback_and_any_reverse_domain_scheme_are_redirect_addresses() {
    for allowed in [
        LOOPBACK_REDIRECT,
        "http://[::1]:8080/",
        APP_REDIRECT,
        "org.ankiquest.ankidroid.debug:/oauth",
        "org.ankiquest.ankidroid.custom:/oauth",
        "com.example.fork:/oauth",
        "io.github.someone.anki-quest2:/",
    ] {
        assert!(redirect_allowed(allowed), "{allowed}");
    }
    for refused in [
        "",
        "http://localhost:8080/callback",
        "https://127.0.0.1:8080/callback",
        "http://127.0.0.1/callback",
        "http://127.0.0.1:0/callback",
        "http://127.0.0.1:99999/callback",
        "http://127.0.0.1:80",
        "http://127.0.0.1:80/cb?next=1",
        "http://127.0.0.1:80/cb#x",
        "http://127.0.0.1.evil.test:80/cb",
        "http://127.0.0.1:80@evil.test/cb",
        "https://evil.test/cb",
        "org.ankiquest.:/oauth",
        "org.ankiquest.app://evil.test/oauth",
        "org.ankiquest.App:/oauth",
        "org.ankiquest.ankidroid.debug://oauth",
        "org..ankiquest:/oauth",
        "1org.ankiquest:/oauth",
        "org.ankiquest_x:/oauth",
        "org.ankiquest+x:/oauth",
        "ankiquest:/oauth",
        "javascript:alert(1)",
        "data:text/html,x",
    ] {
        assert!(!redirect_allowed(refused), "{refused}");
    }
    assert!(!redirect_allowed(&format!(
        "{LOOPBACK_REDIRECT}/{}",
        "a".repeat(MAX_REDIRECT)
    )));
}

#[tokio::test]
async fn a_linked_player_signs_in_to_an_app_after_confirming() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    sign_up(&app, "ana").await;

    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    assert!(
        cookie(&page, "ankiquest_session").is_none(),
        "the browser gets no session"
    );
    let body = text(page).await;
    for shown in [
        "Sign in to the app?",
        "ana",
        "GitLab",
        "Returns to:",
        "The app on this device that opens</span> <code>org.ankiquest.ankidroid:</code>",
        "Device, as the app names itself:",
        "Pixel 9",
    ] {
        assert!(body.contains(shown), "{shown}: {body}");
    }
    assert!(!body.contains(r#"name="code""#), "no two-factor, no code");

    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let confirmed = confirm_page(&app, "gitlab", page, ORIGIN).await;
    let code = code_in(&confirmed, APP_REDIRECT);

    let traded = exchange_code(&app, &code, VERIFIER, APP_REDIRECT).await;
    assert_eq!(traded.status(), StatusCode::OK);
    let answer = json(traded).await;
    assert_eq!(answer["user"], "ana");
    let token = answer["token"].as_str().unwrap();
    assert_eq!(app.accounts.token_owner(token).as_deref(), Some("ana"));
    let device: String = app
        .store
        .lock()
        .unwrap()
        .conn
        .query_row(
            "select device from account_tokens where token_hash = ?1",
            [crate::accounts::token_hash(token)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(device, "Pixel 9");

    let again = exchange_code(&app, &code, VERIFIER, APP_REDIRECT).await;
    assert_eq!(again.status(), StatusCode::BAD_REQUEST, "a code works once");
    cleanup(app, path);
}

#[tokio::test]
async fn only_the_verifier_and_redirect_of_the_app_that_started_trade_the_code() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    sign_up(&app, "ana").await;
    let other = "x".repeat(VERIFIER.len());
    for (verifier, redirect) in [
        (other.as_str(), LOOPBACK_REDIRECT),
        (VERIFIER, "http://127.0.0.1:53683/callback"),
        ("short", LOOPBACK_REDIRECT),
    ] {
        let page = from_provider(&app, "gitlab", LOOPBACK_REDIRECT).await;
        let code = code_in(
            &confirm_page(&app, "gitlab", page, ORIGIN).await,
            LOOPBACK_REDIRECT,
        );
        let refused = exchange_code(&app, &code, verifier, redirect).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{verifier}");
        let used = exchange_code(&app, &code, VERIFIER, LOOPBACK_REDIRECT).await;
        assert_eq!(
            used.status(),
            StatusCode::BAD_REQUEST,
            "a refused code is used up"
        );
    }
    cleanup(app, path);
}

#[tokio::test]
async fn the_confirmation_must_be_posted_from_this_site_in_the_same_browser() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    sign_up(&app, "ana").await;
    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let refused = confirm_page(&app, "gitlab", page, "https://evil.test").await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let opaque = confirm_page(&app, "gitlab", page, "null").await;
    assert_eq!(opaque.status(), StatusCode::FORBIDDEN, "an opaque origin");

    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let html = text(page).await;
    let nonce = html
        .split(r#"name="nonce" value=""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let other_browser = send(
        &app,
        "POST",
        "/auth/oauth/gitlab/app",
        &[("content-type", FORM), ("origin", ORIGIN)],
        &format!("nonce={nonce}"),
    )
    .await;
    assert_eq!(other_browser.status(), StatusCode::BAD_REQUEST);
    assert!(other_browser.headers().get(header::LOCATION).is_none());
    cleanup(app, path);
}

#[tokio::test]
async fn a_new_player_signs_up_from_the_app_with_the_same_form_as_the_website() {
    let (base, _mock) = provider().await;
    let (mut app, path) = fixture(true, &base);
    Arc::get_mut(&mut app).unwrap().config.terms = true;
    let callback = from_provider(&app, "gitlab", LOOPBACK_REDIRECT).await;
    assert_eq!(location(&callback), SIGNUP_PATH);
    let pending = cookie(&callback, COOKIE).unwrap();
    let form = text(send(&app, "GET", SIGNUP_PATH, &[("cookie", &pending)], "").await).await;
    for shown in [
        "The new account then signs in to the app below.",
        "A program on this computer, at port</span> (53682)",
        "Pixel 9",
    ] {
        assert!(form.contains(shown), "{shown}: {form}");
    }
    let headers = [
        ("cookie", pending.as_str()),
        ("content-type", FORM),
        ("origin", ORIGIN),
    ];
    let refused = send(&app, "POST", SIGNUP_PATH, &headers, "user=bea").await;
    assert_eq!(
        refused.status(),
        StatusCode::BAD_REQUEST,
        "the terms are needed"
    );
    let created = send(&app, "POST", SIGNUP_PATH, &headers, "user=bea&terms=1").await;
    assert!(
        cookie(&created, "ankiquest_session").is_none(),
        "the browser gets no session"
    );
    let code = code_in(&created, LOOPBACK_REDIRECT);
    let traded = exchange_code(&app, &code, VERIFIER, LOOPBACK_REDIRECT).await;
    assert_eq!(traded.status(), StatusCode::OK);
    let answer = json(traded).await;
    assert_eq!(answer["user"], "bea");
    assert_eq!(
        app.accounts
            .token_owner(answer["token"].as_str().unwrap())
            .as_deref(),
        Some("bea")
    );
    let accepted: i64 = app
        .store
        .lock()
        .unwrap()
        .conn
        .query_row(
            "select count(*) from accepted_terms where user = 'bea'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(accepted, 1);
    cleanup(app, path);
}

#[tokio::test]
async fn closed_servers_and_stale_links_get_no_app_sign_in() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(false, &base);
    let closed = from_provider(&app, "gitlab", APP_REDIRECT).await;
    assert_eq!(closed.status(), StatusCode::FORBIDDEN);
    assert!(text(closed).await.contains("go back to the app"));

    // A link naming a player who has no account signs nobody in.
    app.store
        .lock()
        .unwrap()
        .conn
        .execute(
            "insert into sign_in_links (provider, subject, user, created_at) values ('gitlab', '1001', 'ghost', 0)",
            [],
        )
        .unwrap();
    let stale = from_provider(&app, "gitlab", APP_REDIRECT).await;
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    let page = text(stale).await;
    assert!(page.contains("No player is linked"), "{page}");
    cleanup(app, path);
}

#[tokio::test]
async fn unchecked_addresses_never_reach_the_provider() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    for uri in [
        start_uri("gitlab", "https://evil.test/cb"),
        start_uri("gitlab", APP_REDIRECT).replace("S256", "plain"),
        start_uri("gitlab", APP_REDIRECT).replace("state=app-state.1&", ""),
        start_uri("gitlab", APP_REDIRECT).replace("app-state.1", "a%20b"),
    ] {
        let refused = send(&app, "GET", &uri, &[], "").await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{uri}");
    }
    let unknown = send(&app, "GET", &start_uri("google", APP_REDIRECT), &[], "").await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    cleanup(app, path);
}

#[tokio::test]
async fn a_deleted_account_cannot_trade_a_code_it_was_given() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    sign_up(&app, "ana").await;
    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let code = code_in(
        &confirm_page(&app, "gitlab", page, ORIGIN).await,
        APP_REDIRECT,
    );
    app.access.oauth.forget("ana");
    let refused = exchange_code(&app, &code, VERIFIER, APP_REDIRECT).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    cleanup(app, path);
}

#[tokio::test]
async fn servers_with_a_provider_say_so_in_their_capabilities() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    let answer = json(send(&app, "GET", crate::capabilities::PATH, &[], "").await).await;
    let features = answer["features"].as_array().unwrap();
    assert!(features.contains(&FEATURE.into()), "{answer}");
    assert_eq!(
        answer["sign_in_providers"],
        serde_json::json!(["github", "gitlab"])
    );
    cleanup(app, path);
}

#[tokio::test]
async fn an_account_with_two_factor_gives_its_code_before_an_app_gets_a_token() {
    let (base, _mock) = provider().await;
    let (app, path) = fixture(true, &base);
    sign_up(&app, "ana").await;
    let secret = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
    app.store
        .lock()
        .unwrap()
        .conn
        .execute(
            "insert into two_factor (user, secret, state, updated_at) values ('ana', ?1, 'on', 0)",
            [secret],
        )
        .unwrap();

    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let missing = confirm_page(&app, "gitlab", page, ORIGIN).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    assert!(missing.headers().get(header::LOCATION).is_none());
    let again = text(missing).await;
    assert!(again.contains(two_factor::ENTER_CODE) && again.contains(r#"name="code""#));

    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let wrong = confirm_with_code(&app, "gitlab", page, ORIGIN, "000000").await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    // The page comes back with a new nonce, so the person can try again without starting over.
    let code = two_factor::code_at(secret, now_ms());
    let right = confirm_with_code(&app, "gitlab", wrong, ORIGIN, &code).await;
    let granted = code_in(&right, APP_REDIRECT);
    let traded = exchange_code(&app, &granted, VERIFIER, APP_REDIRECT).await;
    assert_eq!(traded.status(), StatusCode::OK);

    let page = from_provider(&app, "gitlab", APP_REDIRECT).await;
    let reused = confirm_with_code(&app, "gitlab", page, ORIGIN, &code).await;
    assert_eq!(
        reused.status(),
        StatusCode::BAD_REQUEST,
        "a code works once"
    );
    cleanup(app, path);
}
