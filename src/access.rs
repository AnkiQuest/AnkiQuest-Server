//! Private site access is deliberately separate from each player's write permission.
//! A master session unlocks shared pages; a member session owns exactly one player.
//! Browser mutations also pass the same-origin/custom-header CSRF gate.
use crate::config::Config;
use crate::web_util::{
    bearer, hex, hex_cookie, json_error, normalize_user, random_bytes, set_cookie,
};
use crate::{Error, app::App, app::now_ms};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

const COOKIE: &str = "ankiquest_session";
const SESSION_SECONDS: i64 = 7 * 24 * 60 * 60;
const MAX_SESSIONS: usize = 4096;
const FAILURE_WINDOW_MS: i64 = 60_000;
pub(crate) const MAX_FAILURES: u32 = 30;
const MAX_FAILURE_CLIENTS: usize = 4096;
/// How long a fresh sign-in with a provider lets a passwordless account make changes
/// that need proof of who is at the keyboard.
pub(crate) const REAUTH_MS: i64 = 10 * 60 * 1000;

#[derive(Default)]
struct Sessions {
    expires: HashMap<String, Session>,
    failures: HashMap<IpAddr, Attempts>,
    /// Device tokens, by hash, whose member last signed in with a provider again in a browser
    /// the device opened for it: the member and when.
    tokens: HashMap<String, (String, i64)>,
}

#[derive(Clone)]
struct Session {
    created: i64,
    expires: i64,
    member: Option<String>,
    /// The hash of the account token this session was opened with, if any.
    token: Option<String>,
    /// When its member last signed in with a provider again from it, or 0.
    reauthenticated: i64,
}

/// A browser session a member opened on the website, without a device token.
pub(crate) struct BrowserSession {
    pub(crate) key: String,
    pub(crate) created: i64,
}

/// What a request signed in with: the hash of an account token, a browser session, or both
/// when that session was opened with a token.
#[derive(Default)]
pub(crate) struct Credential {
    pub(crate) token: Option<String>,
    pub(crate) session: Option<String>,
}

struct Attempts {
    started: i64,
    failures: u32,
}

#[derive(Default)]
pub(crate) struct Access {
    password: Option<String>,
    sessions: Mutex<Sessions>,
    pub(crate) oauth: crate::oauth::Flows,
    /// Recent wrong two-factor codes per account.
    pub(crate) two_factor: crate::two_factor::Attempts,
}

impl Access {
    pub(crate) fn from_config(config: &Config) -> Result<Self, Error> {
        let password = config
            .site_password_file
            .as_ref()
            .map(|path| {
                let password = std::fs::read_to_string(path)
                    .map_err(|e| format!("cannot read site_password_file: {e}"))?;
                let password = password.trim().to_string();
                if password.is_empty() {
                    return Err(Error::from("site_password_file must not be empty"));
                }
                Ok(password)
            })
            .transpose()?;
        if config.private_site
            && password.is_none()
            && !config.registration
            && !config.tokens().any(|(_, token)| !token.trim().is_empty())
        {
            return Err(
                "private_site needs a nonempty site_password_file or at least one player token"
                    .into(),
            );
        }
        Ok(Self {
            password,
            sessions: Mutex::new(Sessions::default()),
            oauth: Default::default(),
            two_factor: Default::default(),
        })
    }

    fn authenticated(&self, headers: &HeaderMap, now: i64) -> bool {
        session_cookie(headers).is_some_and(|cookie| {
            let mut sessions = self.sessions.lock().unwrap();
            match sessions.expires.get(cookie) {
                Some(session) if session.expires > now => true,
                _ => {
                    sessions.expires.remove(cookie);
                    false
                }
            }
        })
    }

    fn member(&self, headers: &HeaderMap, now: i64) -> Option<String> {
        let cookie = session_cookie(headers)?;
        let sessions = self.sessions.lock().unwrap();
        let session = sessions.expires.get(cookie)?;
        (session.expires > now)
            .then(|| session.member.clone())
            .flatten()
    }

    /// Ends every session signed in as `user`, so a later account with the same name starts signed out.
    pub(crate) fn revoke_member(&self, user: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions
            .expires
            .retain(|_, session| session.member.as_deref() != Some(user));
        sessions.tokens.retain(|_, (member, _)| member != user);
        drop(sessions);
        self.oauth.forget(user);
    }

    /// Preserve sign-ins and consume the confirmation used for a rename.
    pub(crate) fn rename_member(&self, old: &str, new: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        for session in sessions.expires.values_mut() {
            if session.member.as_deref() == Some(old) {
                session.member = Some(new.to_owned());
                session.reauthenticated = 0;
            }
        }
        sessions.tokens.retain(|_, (member, _)| member != old);
        drop(sessions);
        self.oauth.forget(old);
    }

    /// The live sessions `user` opened by signing in on the website rather than with a device token.
    pub(crate) fn browser_sessions(&self, user: &str, now: i64) -> Vec<BrowserSession> {
        self.sessions
            .lock()
            .unwrap()
            .expires
            .iter()
            .filter(|(_, session)| {
                session.expires > now
                    && session.token.is_none()
                    && session.member.as_deref() == Some(user)
            })
            .map(|(key, session)| BrowserSession {
                key: key.clone(),
                created: session.created,
            })
            .collect()
    }

    /// Records on the browser session behind `headers` that `user` just signed in with a
    /// provider again. False when that is not a live session of theirs.
    pub(crate) fn reauthenticate(&self, headers: &HeaderMap, user: &str, now: i64) -> bool {
        let Some(cookie) = session_cookie(headers) else {
            return false;
        };
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.expires.get_mut(cookie) {
            Some(session) if session.expires > now && session.member.as_deref() == Some(user) => {
                session.reauthenticated = now;
                true
            }
            _ => false,
        }
    }

    /// Records that `user` just signed in with a provider again in a browser that the device
    /// holding the token hashed as `token` opened for it (see `oauth`, app sign-ins).
    /// False when too many are recorded to keep another.
    pub(crate) fn reauthenticate_token(&self, token: &str, user: &str, now: i64) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.tokens.retain(|_, (_, at)| *at + REAUTH_MS > now);
        if sessions.tokens.len() >= MAX_SESSIONS && !sessions.tokens.contains_key(token) {
            return false;
        }
        sessions
            .tokens
            .insert(token.to_string(), (user.to_string(), now));
        true
    }

    /// Until when the browser session behind `headers`, or the device token it carries, counts
    /// as freshly signed in as `user`. A token counts only after its member signed in with a
    /// provider again in a browser it opened, never on its own.
    pub(crate) fn reauthenticated_until(
        &self,
        headers: &HeaderMap,
        user: &str,
        now: i64,
    ) -> Option<i64> {
        if headers.contains_key(header::AUTHORIZATION) {
            let token = crate::accounts::token_hash(bearer(headers)?);
            let sessions = self.sessions.lock().unwrap();
            let (member, at) = sessions.tokens.get(&token)?;
            let until = at + REAUTH_MS;
            return (member == user && until > now).then_some(until);
        }
        let sessions = self.sessions.lock().unwrap();
        let session = sessions.expires.get(session_cookie(headers)?)?;
        let until = session.reauthenticated + REAUTH_MS;
        (session.expires > now
            && session.reauthenticated > 0
            && until > now
            && session.member.as_deref() == Some(user))
        .then_some(until)
    }

    /// Ends the sessions of `user` for which `ends(key, token hash)` holds, and says how many.
    pub(crate) fn end_sessions(
        &self,
        user: &str,
        mut ends: impl FnMut(&str, Option<&str>) -> bool,
    ) -> usize {
        let mut sessions = self.sessions.lock().unwrap();
        let before = sessions.expires.len();
        sessions.expires.retain(|key, session| {
            session.member.as_deref() != Some(user) || !ends(key, session.token.as_deref())
        });
        before - sessions.expires.len()
    }

    pub(crate) fn throttled(&self, client: IpAddr, now: i64) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.failures.retain(|_, attempts| {
            now >= attempts.started && now - attempts.started < FAILURE_WINDOW_MS
        });
        sessions
            .failures
            .get(&client)
            .is_some_and(|attempts| attempts.failures >= MAX_FAILURES)
    }

    pub(crate) fn failure(&self, client: IpAddr, now: i64) {
        let mut sessions = self.sessions.lock().unwrap();
        if !sessions.failures.contains_key(&client)
            && sessions.failures.len() >= MAX_FAILURE_CLIENTS
            && let Some(oldest) = sessions
                .failures
                .iter()
                .min_by_key(|(_, attempts)| attempts.started)
                .map(|(ip, _)| *ip)
        {
            sessions.failures.remove(&oldest);
        }
        let attempts = sessions.failures.entry(client).or_insert(Attempts {
            started: now,
            failures: 0,
        });
        attempts.failures = attempts.failures.saturating_add(1);
    }

    fn create_session(
        &self,
        headers: &HeaderMap,
        member: Option<String>,
        opened_with: Option<String>,
        now: i64,
    ) -> Result<String, Error> {
        let token = hex(&random_bytes("session randomness unavailable")?);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.expires.retain(|_, session| session.expires > now);
        // Rotate an existing browser session when signing in again.
        if let Some(old) = session_cookie(headers) {
            sessions.expires.remove(old);
        }
        if sessions.expires.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .expires
                .iter()
                .min_by_key(|(_, session)| session.expires)
                .map(|(key, _)| key.clone())
        {
            sessions.expires.remove(&oldest);
        }
        sessions.expires.insert(
            token.clone(),
            Session {
                created: now,
                expires: now + SESSION_SECONDS * 1000,
                member,
                token: opened_with,
                reauthenticated: 0,
            },
        );
        Ok(token)
    }
}

/// The refusal for a passwordless account that has to sign in with its provider again first.
pub(crate) fn reauth_first() -> Response {
    crate::web_util::reply(
        StatusCode::FORBIDDEN,
        serde_json::json!({"error": "Sign in with your provider again first.", "reauth": true}),
    )
}

/// Compares digests, so neither the contents nor the length of a secret leak through timing.
fn constant_eq(expected: &str, given: &str) -> bool {
    use sha2::{Digest, Sha256};
    !expected.is_empty()
        && Sha256::digest(expected)
            .iter()
            .zip(Sha256::digest(given).iter())
            .fold(0, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn member_token(app: &App, given: &str) -> bool {
    app.config.tokens().fold(false, |matched, (_, expected)| {
        constant_eq(expected, given) | matched
    }) || app.accounts.token_owner(given).is_some()
}

// A duplicated configured token cannot select a member identity implicitly.
fn token_owner(app: &App, given: &str) -> Option<String> {
    let matches: Vec<_> = app
        .config
        .tokens()
        .filter(|(_, expected)| constant_eq(expected, given))
        .map(|(name, _)| name.to_string())
        .collect();
    match matches.len() {
        1 => Some(matches[0].clone()),
        0 => app.accounts.token_owner(given),
        _ => None,
    }
}

/// Who the device token hashed as `hash` signs in as: an account's token, or a configured
/// player's.
pub(crate) fn token_hash_owner(app: &App, hash: &str) -> Option<String> {
    app.accounts.hash_owner(hash).or_else(|| {
        let matches: Vec<_> = app
            .config
            .tokens()
            .filter(|(_, token)| constant_eq(&crate::accounts::token_hash(token), hash))
            .map(|(name, _)| name.to_string())
            .collect();
        (matches.len() == 1).then(|| matches[0].clone())
    })
}

/// The hash of `given` when it is an account's device token for `owner`.
fn account_token(app: &App, given: &str, owner: Option<&str>) -> Option<String> {
    owner
        .filter(|owner| app.accounts.token_owner(given).as_deref() == Some(*owner))
        .map(|_| crate::accounts::token_hash(given))
}

/// The token or browser session a request signed in with.
pub(crate) fn credential(app: &App, headers: &HeaderMap) -> Credential {
    if headers.contains_key(header::AUTHORIZATION) {
        return Credential {
            token: bearer(headers).map(crate::accounts::token_hash),
            session: None,
        };
    }
    let Some(key) = session_cookie(headers) else {
        return Credential::default();
    };
    let sessions = app.access.sessions.lock().unwrap();
    match sessions.expires.get(key) {
        Some(session) if session.expires > now_ms() => Credential {
            token: session.token.clone(),
            session: Some(key.to_string()),
        },
        _ => Credential::default(),
    }
}

/// The signed-in member behind a request.
pub(crate) fn member(app: &App, headers: &HeaderMap) -> Option<String> {
    if headers.contains_key(header::AUTHORIZATION) {
        return bearer(headers).and_then(|given| token_owner(app, given));
    }
    app.access
        .member(headers, now_ms())
        .filter(|owner| app.can_sign_in(owner))
}

/// The signed-in member, or the shared community password, behind a request.
pub(crate) fn viewer(app: &App, headers: &HeaderMap) -> crate::social::Viewer {
    let member = member(app, headers);
    let community = member.is_none()
        && !headers.contains_key(header::AUTHORIZATION)
        && app.access.authenticated(headers, now_ms());
    crate::social::Viewer { member, community }
}

pub(crate) fn authorized(app: &App, user: &str, headers: &HeaderMap) -> bool {
    member(app, headers).as_deref() == Some(user)
}

/// [`authorized`] as a handler's first step: 401 unless `headers` belong to `user`.
pub(crate) fn require_owner(app: &App, user: &str, headers: &HeaderMap) -> Result<(), StatusCode> {
    if authorized(app, user, headers) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn authenticated(app: &App, headers: &HeaderMap) -> bool {
    bearer(headers).is_some_and(|given| member_token(app, given))
        || app.access.authenticated(headers, now_ms())
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    hex_cookie(headers, COOKIE)
}

fn public_path(path: &str) -> bool {
    crate::aki::public_asset(path)
        || matches!(
            path,
            "/login"
                | "/site.css"
                | "/site.js"
                | "/i18n.wasm"
                | "/icon.svg"
                | "/manifest.webmanifest"
                | "/auth/status"
                | "/auth/session"
                | "/auth/logout"
                | "/api/accounts"
                | "/api/accounts/tokens"
                | "/privacy"
                | crate::privacy::LEGAL_NOTICE
                | crate::delete_account::PATH
                | crate::terms::PATH
                | "/api/health"
        )
        || path == crate::capabilities::PATH
        || path == crate::oauth::APP_TOKEN_PATH
        || path == crate::crash_reports::PATH
        || path == crate::donations::WITHDRAWALS_PATH
        || path == crate::robots::PATH
        || path.starts_with(crate::donations::WITHOUT_ACCOUNT_PATH)
        || path.starts_with("/api/invites/")
        || path.starts_with("/auth/oauth/")
        // The pages' own scripts and styles, which the login page needs before the first sign-in.
        || path.starts_with("/pages/")
        || shared_win(path)
}

/// A win's public page or card, which sets its own caching.
fn shared_win(path: &str) -> bool {
    path.starts_with("/w/")
}

/// A response that sets its own caching instead of `no-store`.
fn own_caching(path: &str) -> bool {
    shared_win(path)
        || path == crate::capabilities::PATH
        || path == crate::donations::WITHDRAWALS_PATH
        || path == crate::robots::PATH
}

pub(crate) fn encoded_next(path: &str) -> String {
    path.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

const ROBOTS_TAG: &str = "x-robots-tag";

/// What a page may load: this site's own files. `'wasm-unsafe-eval'` compiles `/i18n.wasm`,
/// `style-src-attr` is for the widths and colours the pages write on their bars and avatars, and
/// `blob:` for the card pictures they draw. There is no `form-action`: confirming a sign-in posts
/// here and is redirected to the provider, which Chrome counts as the form's target.
pub(crate) const CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; \
    style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' blob:; connect-src 'self'; \
    manifest-src 'self'; base-uri 'none'; frame-ancestors 'none'";

pub(crate) async fn gate(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let own_cache = own_caching(path);
    let mut response = if app.config.private_site
        && !public_path(path)
        && !authenticated(&app, request.headers())
    {
        if path.starts_with("/api/") || !matches!(*request.method(), Method::GET | Method::HEAD) {
            json_error(
                StatusCode::UNAUTHORIZED,
                "Sign in to access this private community.",
            )
        } else {
            let destination = request
                .uri()
                .path_and_query()
                .map_or("/", |path| path.as_str());
            Redirect::to(&format!("/login?next={}", encoded_next(destination))).into_response()
        }
    } else if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) && path != crate::oauth::SIGNUP_PATH
        && !crate::oauth::confirm_path(path)
        && app.access.authenticated(request.headers(), now_ms())
        && !bearer(request.headers()).is_some_and(|given| member_token(&app, given))
        && (!csrf(request.headers()) || !same_origin(&app, request.headers()))
    {
        json_error(
            StatusCode::FORBIDDEN,
            "Send changes from this site with the request header.",
        )
    } else {
        next.run(request).await
    };
    // Data and authentication responses must never survive logout in a shared cache.
    let headers = response.headers_mut();
    if !own_cache || !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    // Other sites get no referrer. Not `no-referrer`: under it, browsers send `Origin: null`
    // on this site's own form posts, and the sign-up and sign-in confirmation forms, which
    // check the origin, would refuse every player.
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static(REFERRER));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Nothing frames the site: the apps and the add-on open it as a top-level page. Refusing
    // frames keeps a confirmation button, such as an app sign-in's, from being clicked unseen.
    // A response that named its own policy keeps it.
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        );
    }
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // Pages and answers name players and their study: keep every one out of search indexes.
    headers.insert(ROBOTS_TAG, HeaderValue::from_static("noindex"));
    response
}

pub(crate) fn origin(value: &str) -> Option<String> {
    let uri: Uri = value.parse().ok()?;
    let scheme = uri.scheme_str()?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = uri.authority()?.as_str();
    if authority.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// What `Referer` other sites get: nothing. Same-origin requests keep it, so form posts
/// carry this site's `Origin` rather than `null`.
const REFERRER: &str = "same-origin";

pub(crate) fn same_origin(app: &App, headers: &HeaderMap) -> bool {
    let Some(given) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(given) = given.to_str() else {
        return false;
    };
    let expected = app
        .config
        .public_url
        .as_deref()
        .and_then(origin)
        .or_else(|| {
            let host = headers.get(header::HOST)?.to_str().ok()?;
            origin(&format!("http://{host}"))
        });
    expected.as_deref() == Some(given)
}

fn csrf(headers: &HeaderMap) -> bool {
    headers
        .get("x-ankiquest-csrf")
        .is_some_and(|value| value == "1")
}

/// Whether a request comes from this site's own pages: same origin, with the CSRF header.
pub(crate) fn from_site(app: &App, headers: &HeaderMap) -> bool {
    csrf(headers) && same_origin(app, headers)
}

fn cookie(app: &App, value: &str, max_age: i64) -> HeaderValue {
    set_cookie(app, COOKIE, "/", value, max_age)
}

/// A new browser session for `user`, the one a password sign-in sets, as its cookie.
pub(crate) fn member_session(
    app: &App,
    headers: &HeaderMap,
    user: &str,
) -> Result<HeaderValue, Error> {
    let token = app
        .access
        .create_session(headers, Some(user.to_string()), None, now_ms())?;
    Ok(cookie(app, &token, SESSION_SECONDS))
}

pub(crate) async fn status(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    let member = member(&app, &headers);
    let mut status = serde_json::json!({"private_site": app.config.private_site, "registration": app.config.registration, "authenticated": authenticated(&app, &headers),
        "member": member.as_ref().map(|user| serde_json::json!({"display":app.display(user),"user":user}))});
    if member
        .as_ref()
        .is_some_and(|user| app.config.devs.contains(user))
    {
        status["dev"] = true.into();
    }
    if let Some(version) = crate::terms::offered(&app) {
        status["terms"] = version.into();
        if let Some(user) = &member {
            let accepted = crate::terms::accepted(&app.store.lock().unwrap().conn, user);
            match accepted {
                Ok(accepted) => status["terms_accepted"] = accepted.into(),
                Err(error) => log_error!(user: user, "reading {user}'s terms failed: {error}"),
            }
        }
    }
    let providers = app.config.oauth.providers();
    if !providers.is_empty() {
        status["oauth"] = providers.iter().map(|p| p.key()).collect();
    }
    Json(status)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    password: String,
    /// Present when an account signs in with its own password.
    #[serde(default)]
    user: Option<String>,
    /// The second factor, sent once the server has answered `"second_factor": true`.
    #[serde(default)]
    code: Option<String>,
}

// A reverse proxy may identify the original client only when explicitly trusted
// and reached over a loopback connection. Ignore spoofed or ambiguous headers.
pub(crate) fn client_ip(config: &Config, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    if config.site_trust_proxy && peer.ip().is_loopback() {
        let mut values = headers.get_all("x-ankiquest-client-ip").iter();
        if let Some(value) = values.next()
            && values.next().is_none()
            && let Some(ip) = value.to_str().ok().and_then(|value| value.parse().ok())
        {
            return ip;
        }
    }
    peer.ip()
}
pub(crate) async fn session(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !same_origin(&app, &headers) {
        return json_error(StatusCode::FORBIDDEN, "Sign in from this site.");
    }
    let valid_token = bearer(&headers).is_some_and(|given| member_token(&app, given));
    let mut owner = bearer(&headers).and_then(|given| token_owner(&app, given));
    let mut opened_with =
        bearer(&headers).and_then(|given| account_token(&app, given, owner.as_deref()));
    if bearer(&headers).is_some() && !valid_token {
        return json_error(StatusCode::UNAUTHORIZED, "Token not recognized.");
    }
    // A password attacker cannot lock configured apps out of session bootstrap.
    if !valid_token {
        if !csrf(&headers) {
            return json_error(StatusCode::FORBIDDEN, "Missing sign-in request header.");
        }
        let now = now_ms();
        let client = client_ip(&app.config, &headers, peer);
        if app.access.throttled(client, now) {
            let mut response = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again in one minute.",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            return response;
        }
        let credential = serde_json::from_slice::<Password>(&body).ok();
        if let Some(Password {
            password,
            user: Some(user),
            code,
        }) = &credential
        {
            let user = normalize_user(user);
            let step = crate::two_factor::sign_in(&app, &user, password, code.as_deref()).await;
            if step != crate::two_factor::SignInStep::SignedIn {
                if step.failed() {
                    app.access.failure(client, now);
                }
                return step.refusal();
            }
            return open_session(&app, &headers, Some(user), None);
        }
        let valid = credential.as_ref().is_some_and(|credential| {
            credential.password.len() <= 1024
                && (member_token(&app, &credential.password)
                    || app
                        .access
                        .password
                        .as_deref()
                        .is_some_and(|expected| constant_eq(expected, &credential.password)))
        });
        if !valid {
            app.access.failure(client, now);
            return json_error(
                StatusCode::UNAUTHORIZED,
                "Password or token not recognized.",
            );
        }
        // The shared password is always read-only, even if a deployment reused it
        // as a token. Explicit bearer clients retain their established behavior.
        let credential = credential.unwrap();
        if !app
            .access
            .password
            .as_deref()
            .is_some_and(|expected| constant_eq(expected, &credential.password))
        {
            owner = token_owner(&app, &credential.password);
            opened_with = account_token(&app, &credential.password, owner.as_deref());
        }
    }
    open_session(&app, &headers, owner, opened_with)
}

/// 204 with the new session's cookie.
fn open_session(
    app: &App,
    headers: &HeaderMap,
    owner: Option<String>,
    opened_with: Option<String>,
) -> Response {
    match app
        .access
        .create_session(headers, owner, opened_with, now_ms())
    {
        Ok(token) => (
            StatusCode::NO_CONTENT,
            [(header::SET_COOKIE, cookie(app, &token, SESSION_SECONDS))],
        )
            .into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to create a session.",
        ),
    }
}

pub(crate) async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !csrf(&headers) || !same_origin(&app, &headers) {
        return json_error(StatusCode::FORBIDDEN, "Sign out from this site.");
    }
    if let Some(session) = session_cookie(&headers) {
        app.access.sessions.lock().unwrap().expires.remove(session);
    }
    (
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, cookie(&app, "", 0))],
    )
        .into_response()
}

pub(crate) async fn login() -> Html<&'static str> {
    Html(web!("login.html"))
}
pub(crate) async fn site_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../static/site.css"),
    )
}
pub(crate) async fn personal_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../static/personal.css"),
    )
}
pub(crate) async fn personal_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        web!("personal.js"),
    )
}
pub(crate) async fn site_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        web!("site.js"),
    )
}

/// A page's own script or style, served as a file so the policy ([`CSP`]) allows no
/// inline script or style: the compiled entry build.rs bundles from `web/`, or the style a
/// page in `static/` links. The public win page's style is here too.
const PAGE_ASSETS: [(&str, &str); 13] = [
    ("index.js", web!("pages/index.js")),
    ("community.js", web!("pages/community.js")),
    ("login.js", web!("pages/login.js")),
    ("conquered.js", web!("pages/conquered.js")),
    ("dev.js", web!("pages/dev.js")),
    ("terms.js", web!("pages/terms.js")),
    ("index.css", include_str!("../static/index.css")),
    ("login.css", include_str!("../static/login.css")),
    ("oauth.css", include_str!("../static/oauth.css")),
    ("privacy.css", include_str!("../static/privacy.css")),
    ("conquered.css", include_str!("../static/conquered.css")),
    ("dev.css", include_str!("../static/dev.css")),
    ("win.css", include_str!("../static/win.css")),
];

pub(crate) async fn page_asset(Path(file): Path<String>) -> Response {
    let Some((_, body)) = PAGE_ASSETS.iter().find(|(name, _)| *name == file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let kind = if file.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else {
        "text/css; charset=utf-8"
    };
    ([(header::CONTENT_TYPE, kind)], *body).into_response()
}

/// The translation catalogs and lookup, shared with the server.
pub(crate) async fn i18n_wasm() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/wasm")],
        include_bytes!(concat!(env!("OUT_DIR"), "/web/i18n.wasm")).as_slice(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decks::{get_decks, set_decks};
    use crate::inbox::{ReplyRequest, get_notifications, reply};
    use crate::study::upload;
    use crate::subscriptions::get_incoming_preferences;
    use crate::test_support::cleanup;
    use crate::test_support::*;

    #[test]
    fn signing_in_again_counts_briefly_for_its_own_session_only() {
        let access = Access::default();
        let ana = access
            .create_session(&HeaderMap::new(), Some("ana".into()), None, 0)
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("{COOKIE}={ana}").parse().unwrap());
        assert_eq!(access.reauthenticated_until(&headers, "ana", 1), None);
        assert!(
            !access.reauthenticate(&headers, "bo", 1000),
            "not bo's session"
        );
        assert!(access.reauthenticate(&headers, "ana", 1000));
        assert_eq!(
            access.reauthenticated_until(&headers, "ana", 2000),
            Some(1000 + REAUTH_MS)
        );
        assert_eq!(access.reauthenticated_until(&headers, "bo", 2000), None);
        assert_eq!(
            access.reauthenticated_until(&headers, "ana", 1000 + REAUTH_MS),
            None,
            "it runs out"
        );
        let mut bearer = headers.clone();
        bearer.insert(header::AUTHORIZATION, "Bearer x".parse().unwrap());
        assert_eq!(access.reauthenticated_until(&bearer, "ana", 2000), None);
        assert!(!access.reauthenticate(&HeaderMap::new(), "ana", 1000));
    }

    #[test]
    fn a_token_counts_only_after_a_browser_it_opened_signed_in_again() {
        let access = Access::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer x".parse().unwrap());
        assert_eq!(access.reauthenticated_until(&headers, "ana", 1), None);
        assert!(access.reauthenticate_token(&crate::accounts::token_hash("x"), "ana", 1000));
        assert_eq!(
            access.reauthenticated_until(&headers, "ana", 2000),
            Some(1000 + REAUTH_MS)
        );
        assert_eq!(access.reauthenticated_until(&headers, "bo", 2000), None);
        assert_eq!(
            access.reauthenticated_until(&headers, "ana", 1000 + REAUTH_MS),
            None,
            "it runs out"
        );
        let mut other = HeaderMap::new();
        other.insert(header::AUTHORIZATION, "Bearer y".parse().unwrap());
        assert_eq!(access.reauthenticated_until(&other, "ana", 2000), None);
    }

    #[test]
    fn revoking_a_member_ends_only_their_sessions() {
        let access = Access::default();
        let headers = HeaderMap::new();
        let ana = access
            .create_session(&headers, Some("ana".into()), None, 0)
            .unwrap();
        let bo = access
            .create_session(&headers, Some("bo".into()), None, 0)
            .unwrap();
        access.revoke_member("ana");
        let sessions = access.sessions.lock().unwrap();
        assert!(!sessions.expires.contains_key(&ana));
        assert!(sessions.expires.contains_key(&bo));
    }

    #[test]
    fn secrets_of_different_lengths_never_match() {
        assert!(constant_eq("secret", "secret"));
        assert!(!constant_eq("secret", "secre"));
        assert!(!constant_eq("", ""));
    }
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use std::path::PathBuf;

    fn fixture(private_site: bool) -> (Arc<App>, PathBuf) {
        let (store, path) = crate::test_support::temporary_store();
        let config = serde_json::from_value(serde_json::json!({
            "private_site": private_site,
            "public_url": "https://anki.example.test",
            "configured_tokens": "enabled",
            "users": {"alice": {"token": "alice-token"}, "bob": {"token": "bob-token"}}
        }))
        .unwrap();
        let mut app = crate::test_support::app_from(store, config);
        app.access.password = Some("shared-master".into());
        (Arc::new(app), path)
    }

    async fn request(
        app: &Arc<App>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Response {
        request_from(
            app,
            method,
            path,
            headers,
            body,
            "192.0.2.1:40000".parse().unwrap(),
        )
        .await
    }

    async fn request_from(
        app: &Arc<App>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
        peer: SocketAddr,
    ) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .extension(ConnectInfo(peer))
            .header("host", "anki.example.test");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        crate::test_support::route(app, request.body(Body::from(body.to_string())).unwrap()).await
    }

    async fn sign_in(app: &Arc<App>, password: &str) -> Response {
        request(
            app,
            "POST",
            "/auth/session",
            &[
                ("x-ankiquest-csrf", "1"),
                ("origin", "https://anki.example.test"),
                ("content-type", "application/json"),
            ],
            &serde_json::json!({"password": password}).to_string(),
        )
        .await
    }

    fn session_header(response: &Response) -> String {
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn health_is_public_on_a_private_site_and_names_no_one() {
        let (app, path) = fixture(true);
        let response = request(&app, "GET", "/api/health", &[], "").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body.as_object().unwrap().len(), 2);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn weekly_actions_route_to_the_owner_and_require_cookie_csrf() {
        let (app, path) = fixture(false);
        let response = request(
            &app,
            "GET",
            "/api/community/challenges/alice",
            &[("authorization", "Bearer alice-token")],
            "",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let data: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let body=serde_json::json!({"week_start":data["weekly_suggestion"]["week_start"],"action":"invite"}).to_string();
        for token in ["Bearer bob-token", "Bearer shared-master"] {
            assert_eq!(
                request(
                    &app,
                    "POST",
                    "/api/community/challenges/alice/weekly",
                    &[
                        ("authorization", token),
                        ("content-type", "application/json")
                    ],
                    &body
                )
                .await
                .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let cookie = session_header(
            &request(
                &app,
                "POST",
                "/auth/session",
                &[("authorization", "Bearer alice-token")],
                "",
            )
            .await,
        );
        assert_eq!(
            request(
                &app,
                "POST",
                "/api/community/challenges/alice/weekly",
                &[("cookie", &cookie), ("content-type", "application/json")],
                &body
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        let response = request(
            &app,
            "POST",
            "/api/community/challenges/alice/weekly",
            &[
                ("cookie", &cookie),
                ("x-ankiquest-csrf", "1"),
                ("content-type", "application/json"),
            ],
            &body,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let data: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(data["challenges"][0]["status"], "waiting");
        let response = request(
            &app,
            "POST",
            "/api/community/challenges/alice/weekly",
            &[
                ("authorization", "Bearer alice-token"),
                ("content-type", "application/json"),
            ],
            &body,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn native_member_bootstrap_rotates_owner_and_never_falls_back_from_a_bad_bearer() {
        // Member-cookie CSRF is enforced in public mode too.
        let (app, path) = fixture(false);
        let first = request(
            &app,
            "POST",
            "/auth/session",
            &[("authorization", "Bearer alice-token")],
            "",
        )
        .await;
        let alice = session_header(&first);
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/activity/alice",
                &[("cookie", &alice)],
                ""
            )
            .await
            .status(),
            StatusCode::OK
        );
        let second = request(
            &app,
            "POST",
            "/auth/session",
            &[("authorization", "Bearer bob-token"), ("cookie", &alice)],
            "",
        )
        .await;
        let bob = session_header(&second);
        assert_ne!(alice, bob);
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/activity/alice",
                &[("cookie", &alice)],
                ""
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(&app, "GET", "/api/activity/bob", &[("cookie", &bob)], "")
                .await
                .status(),
            StatusCode::OK
        );
        for authorization in ["Bearer alice-token", "Bearer wrong", "Basic anything"] {
            assert_eq!(
                request(
                    &app,
                    "GET",
                    "/api/activity/bob",
                    &[("cookie", &bob), ("authorization", authorization)],
                    ""
                )
                .await
                .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            request(
                &app,
                "POST",
                "/api/activity/bob/read",
                &[("cookie", &bob), ("content-type", "application/json")],
                r#"{"ids":[]}"#
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(
                &app,
                "POST",
                "/api/activity/bob/read",
                &[
                    ("cookie", &bob),
                    ("x-ankiquest-csrf", "1"),
                    ("content-type", "application/json")
                ],
                r#"{"ids":[]}"#
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            request(
                &app,
                "POST",
                "/auth/logout",
                &[("cookie", &bob), ("x-ankiquest-csrf", "1")],
                ""
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        let status = request(&app, "GET", "/auth/status", &[("cookie", &bob)], "").await;
        let status: serde_json::Value =
            serde_json::from_slice(&to_bytes(status.into_body(), 4096).await.unwrap()).unwrap();
        assert!(status["member"].is_null());
        assert_eq!(status["authenticated"], false);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn shared_password_keeps_full_default_board_rows() {
        let (app, path) = fixture(true);
        crate::test_support::with_reviews(&app, "alice", 2);
        let cookie = session_header(&sign_in(&app, "shared-master").await);
        let response = request(&app, "GET", "/api/leaderboard", &[("cookie", &cookie)], "").await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let board: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(board[0]["user"], "alice");
        assert!(board[0]["today_reviews"].is_u64(), "{board}");
        assert!(board[0].get("rank").is_none(), "{board}");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn master_secret_and_ambiguous_tokens_never_select_an_owner() {
        let (mut app, path) = fixture(true);
        Arc::get_mut(&mut app)
            .unwrap()
            .config
            .set_token("alice", "shared-master");
        let master = session_header(&sign_in(&app, "shared-master").await);
        assert!(!authorized(
            &app,
            "alice",
            &HeaderMap::from_iter([(header::COOKIE, master.parse().unwrap())])
        ));
        Arc::get_mut(&mut app)
            .unwrap()
            .config
            .set_token("alice", "bob-token");
        let ambiguous = session_header(&sign_in(&app, "bob-token").await);
        let headers = HeaderMap::from_iter([(header::COOKIE, ambiguous.parse().unwrap())]);
        assert!(member(&app, &headers).is_none());
        assert!(!authorized(&app, "alice", &headers));
        assert!(!authorized(&app, "bob", &headers));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn activity_api_is_owner_scoped_and_old_notification_array_stays_compatible() {
        let (app, path) = fixture(true);
        let (alice, bob) = {
            let mut store = app.store.lock().unwrap();
            let mut send = |to| {
                store
                    .send(
                        &crate::notifications::Outgoing {
                            to,
                            from: "",
                            title: "Hello",
                            body: "Inbox",
                            kind: "message",
                        },
                        0,
                        now_ms(),
                    )
                    .unwrap()
            };
            (send("alice"), send("bob"))
        };
        let headers = [
            ("authorization", "Bearer alice-token"),
            ("content-type", "application/json"),
        ];
        let response = request(&app, "GET", "/api/activity/alice", &headers, "").await;
        let activity: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(activity["unread_count"], 1);
        assert_eq!(activity["window_days"], 90);
        assert_eq!(activity["items"][0]["id"], alice);
        assert!(activity["items"][0]["read_at"].is_null());
        let fetched_at = |id: &serde_json::Value| -> Option<i64> {
            app.store
                .lock()
                .unwrap()
                .conn
                .query_row(
                    "select fetched_at from notifications where id = ?1",
                    [id.as_i64().unwrap()],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let first_fetch = fetched_at(&serde_json::json!(alice)).unwrap();
        assert_eq!(fetched_at(&serde_json::json!(bob)), None);
        for _ in 0..2 {
            assert_eq!(
                request(
                    &app,
                    "POST",
                    "/api/activity/alice/read",
                    &headers,
                    &serde_json::json!({"ids":[alice,bob,alice]}).to_string()
                )
                .await
                .status(),
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(
            request(
                &app,
                "POST",
                "/api/activity/bob/read",
                &headers,
                &serde_json::json!({"ids":[bob]}).to_string()
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        let legacy = request(&app, "GET", "/api/notifications/alice", &headers, "").await;
        let legacy: serde_json::Value =
            serde_json::from_slice(&to_bytes(legacy.into_body(), 4096).await.unwrap()).unwrap();
        assert!(legacy.is_array());
        assert_eq!(legacy[0]["id"], alice);
        assert!(legacy[0]["read_at"].is_i64());
        // Fetching again keeps the first time the inbox returned it.
        assert_eq!(fetched_at(&serde_json::json!(alice)), Some(first_fetch));
        assert_eq!(fetched_at(&serde_json::json!(bob)), None);
        assert_eq!(
            app.store
                .lock()
                .unwrap()
                .activity("bob", now_ms(), 90, None, 100)
                .unwrap()
                .unread_count,
            1
        );
        for query in ["days=7", "days=91", "limit=0", "limit=201", "before=0"] {
            assert_eq!(
                request(
                    &app,
                    "GET",
                    &format!("/api/activity/alice?{query}"),
                    &headers,
                    ""
                )
                .await
                .status(),
                StatusCode::BAD_REQUEST
            );
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn reply_requires_the_recipient_of_a_live_row() {
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "private_site": true,
            "public_url": "https://anki.example.test",
            "configured_tokens": "enabled",
            "users": {
                "alice": {"token": "alice-token"},
                "bob": {"token": "bob-token"},
                "carol": {"token": "carol-token"}
            }
        }));
        let id = app
            .store
            .lock()
            .unwrap()
            .send(
                &crate::notifications::Outgoing {
                    to: "alice",
                    from: "bob",
                    title: "Message",
                    body: "Synthetic evidence",
                    kind: "message",
                },
                0,
                now_ms(),
            )
            .unwrap();
        let other = [
            ("authorization", "Bearer carol-token"),
            ("content-type", "application/json"),
        ];
        let reply_body = |id| {
            let payload = serde_json::json!({"notification": id, "message": "Answer"});
            payload.to_string()
        };

        // Even while the row is replyable, an authenticated wrong recipient sees
        // exactly the same response for it as for a nonexistent row.
        let guessed = request(&app, "POST", "/api/reply/carol", &other, &reply_body(id)).await;
        let absent = request(
            &app,
            "POST",
            "/api/reply/carol",
            &other,
            &reply_body(i64::MAX),
        )
        .await;
        assert_eq!(guessed.status(), StatusCode::NOT_FOUND);
        assert_eq!(guessed.status(), absent.status());
        assert_eq!(
            to_bytes(guessed.into_body(), 4096).await.unwrap(),
            to_bytes(absent.into_body(), 4096).await.unwrap()
        );
        assert_eq!(
            request(&app, "POST", "/api/reply/alice", &other, &reply_body(id))
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );

        // A valid browser session does not exempt the recipient from CSRF.
        let session = request(
            &app,
            "POST",
            "/auth/session",
            &[("authorization", "Bearer alice-token")],
            "",
        )
        .await;
        assert_eq!(session.status(), StatusCode::NO_CONTENT);
        let cookie = session_header(&session);
        assert_eq!(
            request(
                &app,
                "POST",
                "/api/reply/alice",
                &[("cookie", &cookie), ("content-type", "application/json")],
                &reply_body(id)
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );

        assert_eq!(
            request(
                &app,
                "POST",
                "/api/reply/alice",
                &[
                    ("cookie", &cookie),
                    ("x-ankiquest-csrf", "1"),
                    ("origin", "https://other.example.test"),
                    ("content-type", "application/json"),
                ],
                &reply_body(id)
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );

        // The rejected requests consumed nothing. The actual recipient can
        // answer exactly once.
        let headers = [
            ("cookie", cookie.as_str()),
            ("x-ankiquest-csrf", "1"),
            ("origin", "https://anki.example.test"),
            ("content-type", "application/json"),
        ];
        for expected in [StatusCode::OK, StatusCode::NOT_FOUND] {
            assert_eq!(
                request(&app, "POST", "/api/reply/alice", &headers, &reply_body(id))
                    .await
                    .status(),
                expected
            );
        }
        let sent = app
            .store
            .lock()
            .unwrap()
            .sent("alice", now_ms(), None, 20)
            .unwrap();
        assert_eq!(sent.items.len(), 1);
        assert_eq!(sent.items[0].recipient, "bob");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn read_all_and_sent_are_owner_scoped() {
        let (app, path) = fixture(true);
        let (first, reply) = {
            let mut store = app.store.lock().unwrap();
            let mut send = |to, from, kind| {
                store
                    .send(
                        &crate::notifications::Outgoing {
                            to,
                            from,
                            title: "Hello",
                            body: "Inbox",
                            kind,
                        },
                        0,
                        now_ms(),
                    )
                    .unwrap()
            };
            let first = send("alice", "", "message");
            let reply = send("alice", "bob", "reply");
            send("alice", "", "message");
            (first, reply)
        };
        let alice = [
            ("authorization", "Bearer alice-token"),
            ("content-type", "application/json"),
        ];
        let bob = [
            ("authorization", "Bearer bob-token"),
            ("content-type", "application/json"),
        ];
        let json = |response: axum::response::Response| async move {
            serde_json::from_slice::<serde_json::Value>(
                &to_bytes(response.into_body(), 65536).await.unwrap(),
            )
            .unwrap()
        };
        for body in [
            serde_json::json!({"through": 0}),
            serde_json::json!({"through": first, "ids": [first]}),
        ] {
            assert_eq!(
                request(
                    &app,
                    "POST",
                    "/api/activity/alice/read",
                    &alice,
                    &body.to_string()
                )
                .await
                .status(),
                StatusCode::BAD_REQUEST
            );
        }
        let through = serde_json::json!({"through": reply}).to_string();
        assert_eq!(
            request(&app, "POST", "/api/activity/alice/read", &bob, &through)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let sent = json(request(&app, "GET", "/api/activity/bob/sent", &bob, "").await).await;
        assert_eq!(sent["items"][0]["id"], reply);
        assert_eq!(sent["items"][0]["recipient"], "alice");
        assert!(sent["items"][0]["read_at"].is_null());
        assert_eq!(
            request(&app, "POST", "/api/activity/alice/read", &alice, &through)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let activity = json(request(&app, "GET", "/api/activity/alice", &alice, "").await).await;
        assert_eq!(activity["unread_count"], 1);
        let sent = json(request(&app, "GET", "/api/activity/bob/sent", &bob, "").await).await;
        assert!(sent["items"][0]["read_at"].is_i64());
        assert_eq!(
            request(&app, "GET", "/api/activity/bob/sent", &alice, "")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        for query in ["limit=0", "limit=201", "before=0"] {
            assert_eq!(
                request(
                    &app,
                    "GET",
                    &format!("/api/activity/bob/sent?{query}"),
                    &bob,
                    ""
                )
                .await
                .status(),
                StatusCode::BAD_REQUEST
            );
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn private_router_closes_every_data_route_but_keeps_login_assets_public() {
        let (app, path) = fixture(true);
        for endpoint in [
            "/api/leaderboard",
            "/api/records",
            "/api/winners",
            "/api/community",
            "/api/week",
            "/api/profile/alice",
            "/api/companion/alice",
            "/api/notifications/alice",
            "/api/decks/alice",
            "/api/community/reminders/alice",
            "/api/community/challenges/alice",
            "/api/streak-freezes/alice",
        ] {
            let response = request(&app, "GET", endpoint, &[], "").await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{endpoint}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            assert!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"].is_string()
            );
        }
        for endpoint in [
            "/api/reviews/alice",
            "/api/preview/alice",
            "/api/reply/alice",
        ] {
            assert_eq!(
                request(&app, "POST", endpoint, &[], "{}").await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
        for endpoint in ["/", "/records", "/community", "/week", "/month"] {
            let response = request(&app, "GET", endpoint, &[], "").await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{endpoint}");
            assert!(
                response.headers()[header::LOCATION]
                    .to_str()
                    .unwrap()
                    .starts_with("/login?next=")
            );
        }
        for endpoint in [
            "/login",
            "/site.css",
            "/site.js",
            "/i18n.wasm",
            "/icon.svg",
            "/manifest.webmanifest",
            "/auth/status",
            "/aki/face.png",
            "/aki/welcome.png",
            "/aki/review.png",
            "/aki/celebrate.png",
            "/aki/streak.png",
            "/aki/freeze.png",
            "/aki/winner.png",
            "/ankilope/face.png",
            "/ankilope/welcome.png",
            "/ankilope/study.png",
            "/ankilope/celebrate.png",
            "/bluma/celebrate.png",
            "/bluma/face-32.png",
            "/bluma/face-192.png",
            "/anki-tan/happy.png",
            "/anki-tan/face-192.png",
        ] {
            assert_eq!(
                request(&app, "GET", endpoint, &[], "").await.status(),
                StatusCode::OK,
                "{endpoint}"
            );
        }
        for endpoint in ["/aki/config.json", "/aki/unknown.png"] {
            assert_eq!(
                request(&app, "GET", endpoint, &[], "").await.status(),
                StatusCode::SEE_OTHER,
            );
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn master_is_readonly_and_member_sessions_own_only_their_personal_endpoints() {
        let (app, path) = fixture(true);
        for password in ["shared-master", "alice-token"] {
            let response = sign_in(&app, password).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let raw = response.headers()[header::SET_COOKIE].to_str().unwrap();
            for attribute in [
                "HttpOnly",
                "SameSite=Lax",
                "Secure",
                "Path=/",
                "Max-Age=604800",
            ] {
                assert!(raw.contains(attribute));
            }
            let cookie = session_header(&response);
            assert_eq!(
                request(&app, "GET", "/api/leaderboard", &[("cookie", &cookie)], "")
                    .await
                    .status(),
                StatusCode::OK
            );
            for endpoint in [
                "/api/notifications/alice",
                "/api/community/reminders/alice",
                "/api/decks/alice",
                "/api/activity/alice",
                "/api/community/challenges/alice",
            ] {
                assert_eq!(
                    request(&app, "GET", endpoint, &[("cookie", &cookie)], "")
                        .await
                        .status(),
                    if password == "alice-token" {
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                );
            }
            assert_eq!(
                request(&app, "GET", "/api/activity/bob", &[("cookie", &cookie)], "")
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            let status = request(&app, "GET", "/auth/status", &[("cookie", &cookie)], "").await;
            let status: serde_json::Value =
                serde_json::from_slice(&to_bytes(status.into_body(), 4096).await.unwrap()).unwrap();
            if password == "alice-token" {
                assert_eq!(status["member"]["user"], "alice");
            } else {
                assert!(status["member"].is_null());
            }
            assert_eq!(
                request(
                    &app,
                    "POST",
                    "/api/streak-freezes/alice",
                    &[("cookie", &cookie), ("content-type", "application/json")],
                    r#"{"enabled":true}"#
                )
                .await
                .status(),
                StatusCode::FORBIDDEN
            );
            for origin in ["https://anki.example.test", "https://evil.example"] {
                let response = request(
                    &app,
                    "POST",
                    "/api/activity/alice/read",
                    &[
                        ("cookie", &cookie),
                        ("content-type", "application/json"),
                        ("x-ankiquest-csrf", "1"),
                        ("origin", origin),
                    ],
                    r#"{"ids":[]}"#,
                )
                .await;
                assert_eq!(
                    response.status(),
                    if origin.contains("evil") {
                        StatusCode::FORBIDDEN
                    } else if password == "alice-token" {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                );
            }
        }
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/leaderboard",
                &[("authorization", "Bearer shared-master")],
                ""
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/decks/alice",
                &[("authorization", "Bearer bob-token")],
                ""
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/decks/alice",
                &[("authorization", "Bearer alice-token")],
                ""
            )
            .await
            .status(),
            StatusCode::OK
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn sessions_reject_cross_origin_requests_expire_and_are_revoked_at_logout() {
        let (app, path) = fixture(true);
        assert_eq!(
            request(
                &app,
                "POST",
                "/auth/session",
                &[
                    ("x-ankiquest-csrf", "1"),
                    ("origin", "https://evil.example")
                ],
                r#"{"password":"shared-master"}"#
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(
                &app,
                "POST",
                "/auth/session",
                &[],
                r#"{"password":"shared-master"}"#
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        let response = sign_in(&app, "shared-master").await;
        let cookie = session_header(&response);
        let duplicate = format!("{cookie}; {cookie}");
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/leaderboard",
                &[("cookie", &duplicate)],
                ""
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(&app, "POST", "/auth/logout", &[("cookie", &cookie)], "")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let logout = request(
            &app,
            "POST",
            "/auth/logout",
            &[
                ("cookie", &cookie),
                ("x-ankiquest-csrf", "1"),
                ("origin", "https://anki.example.test"),
            ],
            "",
        )
        .await;
        assert_eq!(logout.status(), StatusCode::NO_CONTENT);
        assert!(
            logout.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("Max-Age=0")
        );
        assert_eq!(
            request(&app, "GET", "/api/leaderboard", &[("cookie", &cookie)], "")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = sign_in(&app, "alice-token").await;
        let cookie = session_header(&response);
        app.access
            .sessions
            .lock()
            .unwrap()
            .expires
            .values_mut()
            .for_each(|session| session.expires = now_ms() - 1);
        assert_eq!(
            request(&app, "GET", "/api/leaderboard", &[("cookie", &cookie)], "")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn password_attempts_are_limited_while_native_bearer_bootstrap_keeps_working() {
        let (app, path) = fixture(true);
        for _ in 0..MAX_FAILURES {
            assert_eq!(
                sign_in(&app, "wrong").await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            sign_in(&app, "wrong").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let response = request(
            &app,
            "POST",
            "/auth/session",
            &[("authorization", "Bearer alice-token")],
            "",
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookie = session_header(&response);
        assert_eq!(
            request(&app, "GET", "/api/leaderboard", &[("cookie", &cookie)], "")
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            request(
                &app,
                "GET",
                "/api/leaderboard",
                &[("authorization", "Bearer bob-token")],
                ""
            )
            .await
            .status(),
            StatusCode::OK
        );
        app.access
            .sessions
            .lock()
            .unwrap()
            .failures
            .values_mut()
            .for_each(|attempts| attempts.started -= FAILURE_WINDOW_MS);
        assert_eq!(
            sign_in(&app, "shared-master").await.status(),
            StatusCode::NO_CONTENT
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn password_throttling_is_per_client_and_ignores_untrusted_forwarded_headers() {
        let (app, path) = fixture(true);
        for _ in 0..MAX_FAILURES {
            assert_eq!(
                sign_in(&app, "wrong").await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let headers = [
            ("x-ankiquest-csrf", "1"),
            ("x-ankiquest-client-ip", "198.51.100.9"),
        ];
        let body = r#"{"password":"shared-master"}"#;
        // An attacker cannot rotate a request header to escape their own limit.
        assert_eq!(
            request(&app, "POST", "/auth/session", &headers, body)
                .await
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        // A separate member still signs in while the first client is blocked.
        assert_eq!(
            request_from(
                &app,
                "POST",
                "/auth/session",
                &headers,
                body,
                "192.0.2.2:40000".parse().unwrap()
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn trusted_loopback_proxy_keeps_browser_failure_buckets_separate() {
        let (mut app, path) = fixture(true);
        Arc::get_mut(&mut app).unwrap().config.site_trust_proxy = true;
        let peer = "127.0.0.1:40000".parse().unwrap();
        let attacker = [
            ("x-ankiquest-csrf", "1"),
            ("x-ankiquest-client-ip", "198.51.100.1"),
        ];
        for _ in 0..MAX_FAILURES {
            assert_eq!(
                request_from(
                    &app,
                    "POST",
                    "/auth/session",
                    &attacker,
                    r#"{"password":"wrong"}"#,
                    peer
                )
                .await
                .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            request_from(
                &app,
                "POST",
                "/auth/session",
                &attacker,
                r#"{"password":"wrong"}"#,
                peer
            )
            .await
            .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let member = [
            ("x-ankiquest-csrf", "1"),
            ("x-ankiquest-client-ip", "198.51.100.2"),
        ];
        assert_eq!(
            request_from(
                &app,
                "POST",
                "/auth/session",
                &member,
                r#"{"password":"shared-master"}"#,
                peer
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        cleanup(app, path);
    }

    #[test]
    fn proxy_identity_requires_opt_in_loopback_and_one_valid_ip() {
        let (app, path) = fixture(true);
        let mut config = app.config.clone();
        let mut headers = HeaderMap::new();
        headers.insert("x-ankiquest-client-ip", "198.51.100.1".parse().unwrap());
        let local: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let remote: SocketAddr = "192.0.2.1:40000".parse().unwrap();
        assert_eq!(client_ip(&config, &headers, local), local.ip());
        config.site_trust_proxy = true;
        assert_eq!(
            client_ip(&config, &headers, local),
            "198.51.100.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(client_ip(&config, &headers, remote), remote.ip());
        headers.append("x-ankiquest-client-ip", "198.51.100.2".parse().unwrap());
        assert_eq!(client_ip(&config, &headers, local), local.ip());
        headers.insert(
            "x-ankiquest-client-ip",
            "198.51.100.1, 198.51.100.2".parse().unwrap(),
        );
        assert_eq!(client_ip(&config, &headers, local), local.ip());
        cleanup(app, path);
    }

    #[test]
    fn password_failure_buckets_expire_and_have_a_fixed_memory_bound() {
        let access = Access::default();
        for client in 0..=MAX_FAILURE_CLIENTS {
            access.failure(IpAddr::V4(std::net::Ipv4Addr::from(client as u32)), 1000);
        }
        assert_eq!(
            access.sessions.lock().unwrap().failures.len(),
            MAX_FAILURE_CLIENTS
        );
        assert!(!access.throttled("192.0.2.1".parse().unwrap(), 1000 + FAILURE_WINDOW_MS));
        assert!(access.sessions.lock().unwrap().failures.is_empty());
    }
    #[tokio::test]
    async fn public_mode_remains_compatible_and_can_bootstrap_a_future_private_session() {
        let (app, path) = fixture(false);
        assert_eq!(
            request(&app, "GET", "/api/leaderboard", &[], "")
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            request(
                &app,
                "POST",
                "/auth/session",
                &[("authorization", "Bearer alice-token")],
                ""
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        cleanup(app, path);
    }

    #[test]
    fn configured_tokens_sign_in_only_with_the_opt_in() {
        let bearer =
            HeaderMap::from_iter([(header::AUTHORIZATION, "Bearer alice-token".parse().unwrap())]);

        // Off by default: the configured token signs nobody in.
        let users = serde_json::json!({"alice": {"token": "alice-token"}});
        let (app, path) = crate::test_support::app_with(serde_json::json!({"users": users}));
        assert!(!authorized(&app, "alice", &bearer));
        assert!(!app.can_sign_in("alice"));
        assert!(app.members().is_empty());
        cleanup(app, path);

        // Opted in, it signs Alice in.
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "configured_tokens": "enabled",
            "users": users
        }));
        assert!(authorized(&app, "alice", &bearer));
        assert!(app.can_sign_in("alice"));
        cleanup(app, path);
    }

    #[test]
    fn private_configuration_requires_real_credentials_and_rejects_empty_password_files() {
        let empty: Config =
            serde_json::from_value(serde_json::json!({"private_site": true})).unwrap();
        assert!(Access::from_config(&empty).is_err());
        let empty_token: Config = serde_json::from_value(
            serde_json::json!({"private_site": true, "configured_tokens": "enabled",
            "users": {"alice": {"token": ""}}}),
        )
        .unwrap();
        assert!(Access::from_config(&empty_token).is_err());
        let token: Config = serde_json::from_value(
            serde_json::json!({"private_site": true, "configured_tokens": "enabled",
            "users": {"alice": {"token": "secret"}}}),
        )
        .unwrap();
        assert!(Access::from_config(&token).is_ok());
        let (store, path) = crate::test_support::temporary_store();
        let password_file = path.join("password");
        std::fs::write(&password_file, "  \n").unwrap();
        let mut config = token;
        config.site_password_file = Some(password_file.clone());
        assert!(Access::from_config(&config).is_err());
        std::fs::write(&password_file, "shared-master\n").unwrap();
        assert!(Access::from_config(&config).is_ok());
        cleanup(store, path);
    }

    #[test]
    fn empty_configured_token_never_authorizes_private_data() {
        let (mut app, path) = crate::test_support::fixture();
        Arc::get_mut(&mut app)
            .unwrap()
            .config
            .set_token("cerro", "");
        assert!(!authorized(&app, "cerro", &HeaderMap::new()));
        let mut empty_bearer = HeaderMap::new();
        empty_bearer.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(!authorized(&app, "cerro", &empty_bearer));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn all_private_handlers_reject_missing_and_other_users_tokens() {
        let (app, path) = crate::test_support::fixture();
        for auth in [HeaderMap::new(), headers("hill")] {
            assert_eq!(
                get_incoming_preferences(State(app.clone()), UrlPath("cerro".into()), auth.clone())
                    .await
                    .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                get_decks(State(app.clone()), UrlPath("cerro".into()), auth.clone())
                    .await
                    .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                set_decks(
                    State(app.clone()),
                    UrlPath("cerro".into()),
                    auth.clone(),
                    Json(preferences(&["hill"]))
                )
                .await
                .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                get_notifications(State(app.clone()), UrlPath("cerro".into()), auth.clone())
                    .await
                    .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                reply(
                    State(app.clone()),
                    UrlPath("cerro".into()),
                    auth.clone(),
                    Json(ReplyRequest {
                        notification: 1,
                        message: "Good job!".into()
                    })
                )
                .await
                .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                upload(
                    State(app.clone()),
                    UrlPath("cerro".into()),
                    auth,
                    Json(sample_upload(0, false))
                )
                .await
                .unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert!(app.store.lock().unwrap().decks("cerro").unwrap().is_empty());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn pages_let_their_own_forms_name_this_site() {
        let (app, path) = fixture(false);
        for page in ["/", "/login", "/api/capabilities"] {
            let response = request(&app, "GET", page, &[], "").await;
            assert_eq!(
                response.headers()[header::REFERRER_POLICY],
                "same-origin",
                "{page}"
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(
            !same_origin(&app, &headers),
            "an opaque origin is not this site"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn pages_allow_no_load_but_this_site() {
        let (app, path) = fixture(false);
        for page in ["/", "/login", "/pages/index.js", "/pages/login.css"] {
            let response = request(&app, "GET", page, &[], "").await;
            assert_eq!(response.status(), StatusCode::OK, "{page}");
            assert_eq!(
                response.headers()[header::CONTENT_SECURITY_POLICY],
                CSP,
                "{page}"
            );
        }
        cleanup(app, path);
    }

    #[test]
    fn static_pages_have_no_inline_script_or_style() {
        // The policy above allows no inline script or style, so a page that gains one
        // renders broken in every browser: fail here first. A page's scripts load from
        // files; the empty `data-entry` placeholders are what build.rs points at them.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
        let mut pages = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let page = entry.unwrap().path();
            if page.extension().is_none_or(|extension| extension != "html") {
                continue;
            }
            pages += 1;
            let name = page.file_name().unwrap().to_str().unwrap();
            let source = std::fs::read_to_string(&page).unwrap();
            assert!(!source.contains("<style"), "{name} has an inline style");
            let mut rest = source.as_str();
            while let Some(start) = rest.find("<script") {
                let after = &rest[start..];
                let tag_end = after.find('>').unwrap() + 1;
                let close = after[tag_end..].find("</script>").unwrap() + tag_end;
                let (tag, body) = (&after[..tag_end], &after[tag_end..close]);
                assert!(
                    tag.contains("src=") || body.trim().is_empty(),
                    "{name} has an inline script"
                );
                rest = &after[close + "</script>".len()..];
            }
        }
        assert!(pages > 0, "no pages found in static/");
    }
}
