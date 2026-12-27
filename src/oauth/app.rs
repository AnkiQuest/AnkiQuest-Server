//! Signing in to an app with Google, GitHub or GitLab, without a token to paste.
//!
//! The app opens `/auth/oauth/<provider>/app` in a browser with a PKCE challenge of its own
//! (RFC 7636) and an address to come back to (RFC 8252): a loopback address for the desktop
//! add-on, a private-use scheme under `org.ankiquest.` for the Android app. The server signs the
//! person in at the provider as it does for the website, has them confirm which player signs in
//! where (or pick a username, for a new account), and sends the browser back to the app with a
//! one-time code. Only the app's own verifier trades that code for a device token, at
//! [`TOKEN_PATH`], so an app that intercepts the address gets nothing.

use super::{Finish, Provider, TICKET_MS};
use super::{challenge, configured, flow_cookie, keep, message, page, random, see_other};
use super::{set_flow, to_provider, translated};
use crate::accounts::clean_device;
use crate::app::{App, now_ms};
use crate::web_util::{escape, hex, refuse, reply};
use crate::{Error, access};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// Where an app trades its one-time code for a device token.
pub(crate) const TOKEN_PATH: &str = "/api/app-sign-in";

/// The name in `/api/capabilities` of servers that sign apps in this way.
pub(crate) const FEATURE: &str = "provider_sign_in";

/// How long the code an app comes back with can be traded for a token.
const CODE_MS: i64 = 2 * 60 * 1000;

/// The prefix of the private-use schemes the apps come back on (RFC 8252, section 7.1).
const APP_SCHEME: &str = "org.ankiquest.";

/// The loopback hosts the add-on listens on (RFC 8252, section 7.3); not `localhost`, which
/// may resolve elsewhere.
const LOOPBACK: [&str; 2] = ["http://127.0.0.1:", "http://[::1]:"];

const MAX_REDIRECT: usize = 512;
const MAX_STATE: usize = 256;

/// The length of a base64url S256 challenge: 32 bytes, unpadded.
const CHALLENGE_LEN: usize = 43;

/// The lengths RFC 7636 allows for a code verifier.
const VERIFIER_LEN: std::ops::RangeInclusive<usize> = 43..=128;

/// What an app asked for when it opened the sign-in.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Request {
    redirect: String,
    state: String,
    challenge: String,
    device: String,
}

#[derive(Deserialize)]
pub(super) struct StartQuery {
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    device: Option<String>,
}

/// Characters RFC 3986 leaves unreserved; safe in a query without encoding.
fn unreserved(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~')
}

/// A path the apps use: `/` and unreserved characters, nothing to encode, no query or fragment.
fn plain_path(path: &str) -> bool {
    path.starts_with('/') && path.chars().all(|c| c == '/' || unreserved(c))
}

/// Whether the browser may be sent back to `uri`: a loopback address with a port, or a
/// private-use scheme of ours with a single-slash path.
pub(super) fn redirect_allowed(uri: &str) -> bool {
    if uri.len() > MAX_REDIRECT {
        return false;
    }
    for prefix in LOOPBACK {
        if let Some(rest) = uri.strip_prefix(prefix) {
            let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            return port.parse::<u16>().is_ok_and(|port| port > 0)
                && port.bytes().all(|b| b.is_ascii_digit())
                && plain_path(path);
        }
    }
    let Some((scheme, path)) = uri.split_once(':') else {
        return false;
    };
    scheme.starts_with(APP_SCHEME)
        && scheme.len() > APP_SCHEME.len()
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
        && !path.starts_with("//")
        && plain_path(path)
}

impl Request {
    fn parse(query: &StartQuery) -> Option<Self> {
        let valid = redirect_allowed(&query.redirect_uri)
            && (1..=MAX_STATE).contains(&query.state.len())
            && query.state.chars().all(unreserved)
            && query.code_challenge_method == "S256"
            && query.code_challenge.len() == CHALLENGE_LEN
            && query.code_challenge.chars().all(unreserved);
        valid.then(|| Self {
            redirect: query.redirect_uri.clone(),
            state: query.state.clone(),
            challenge: query.code_challenge.clone(),
            device: clean_device(query.device.as_deref()),
        })
    }
}

/// A player the provider named, waiting for the person to confirm signing them in to the app.
struct Handoff {
    provider: Provider,
    user: String,
    request: Request,
    expires: i64,
}

/// A one-time code the browser took back to the app.
struct Grant {
    user: String,
    request: Request,
    expires: i64,
}

/// App sign-ins after the provider answered: handoffs by the nonce of their confirmation form,
/// grants by their code.
#[derive(Default)]
pub(crate) struct Pending {
    handoffs: Mutex<HashMap<String, Handoff>>,
    grants: Mutex<HashMap<String, Grant>>,
}

impl Pending {
    fn add_handoff(&self, nonce: String, handoff: Handoff, now: i64) {
        keep(
            &mut self.handoffs.lock().unwrap(),
            nonce,
            handoff,
            now,
            |h| h.expires,
        );
    }

    fn take_handoff(&self, nonce: &str, now: i64) -> Option<Handoff> {
        self.handoffs
            .lock()
            .unwrap()
            .remove(nonce)
            .filter(|handoff| handoff.expires > now)
    }

    fn add_grant(&self, code: String, grant: Grant, now: i64) {
        keep(&mut self.grants.lock().unwrap(), code, grant, now, |g| {
            g.expires
        });
    }

    /// The grant behind a code, at most once: a wrong verifier uses it up too.
    fn take_grant(&self, code: &str, now: i64) -> Option<Grant> {
        self.grants
            .lock()
            .unwrap()
            .remove(code)
            .filter(|grant| grant.expires > now)
    }

    /// Drops the sign-ins in progress for `user`, as [`super::Flows::forget`] does.
    pub(super) fn forget(&self, user: &str) {
        self.handoffs
            .lock()
            .unwrap()
            .retain(|_, handoff| handoff.user != user);
        self.grants
            .lock()
            .unwrap()
            .retain(|_, grant| grant.user != user);
    }
}

const EXPIRED: &str = "This sign-in expired. Start it again in the app.";
const FAILED: &str = "Sign-in failed. Try again.";

fn not_offered() -> Response {
    refuse(
        StatusCode::NOT_FOUND,
        "This server does not offer that sign-in.",
    )
}

/// Sends the browser to the provider for an app that has no token yet.
pub(super) async fn start(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    Query(query): Query<StartQuery>,
) -> Response {
    let Some((provider, client)) = configured(&app, &key) else {
        return not_offered();
    };
    // Never send the browser on to an address that was not checked.
    let Some(request) = Request::parse(&query) else {
        return message(
            StatusCode::BAD_REQUEST,
            "This sign-in address is not valid. Start it again in the app.",
            "",
            &[],
        );
    };
    to_provider(
        &app,
        provider,
        client,
        None,
        false,
        None,
        Finish::App(request),
    )
}

/// The provider named an existing player: ask the person to confirm signing them in to the app.
pub(super) fn handoff(app: &App, provider: Provider, user: String, request: Request) -> Response {
    let clear = set_flow(app, "", 0);
    // A player from the configuration has a token of their own and no account to add one to.
    if !app.accounts.contains(&user) {
        return message(
            StatusCode::FORBIDDEN,
            "Players from the server configuration sign in with their token.",
            "",
            &[clear],
        );
    }
    let Ok(nonce) = random().map(|bytes| hex(&bytes)) else {
        return message(StatusCode::INTERNAL_SERVER_ERROR, FAILED, "", &[clear]);
    };
    let line = |text: String| format!(r#"<p class="oauth-message">{text}</p>"#);
    let mut body = line(translated("Sign in to the app?"));
    body += &line(format!(
        "{} <strong>{}</strong> ({})",
        translated("Player:"),
        escape(&app.display(&user)),
        escape(&user)
    ));
    body += &line(format!(
        "{} <strong>{}</strong>",
        translated("Device:"),
        escape(&request.device)
    ));
    body += &line(format!(
        "{} <strong>{}</strong>",
        translated("Sign in with:"),
        provider.name()
    ));
    body += &line(translated(
        "Continue only if you started this yourself in the app.",
    ));
    body += &format!(
        r#"<form method="post" action="/auth/oauth/{}/app"><input type="hidden" name="nonce" value="{nonce}"><button class="oauth-button" type="submit">{}</button></form>"#,
        provider.key(),
        translated("Continue")
    );
    let now = now_ms();
    app.access.oauth.apps.add_handoff(
        nonce.clone(),
        Handoff {
            provider,
            user,
            request,
            expires: now + TICKET_MS,
        },
        now,
    );
    page(
        StatusCode::OK,
        &body,
        &[set_flow(app, &nonce, TICKET_MS / 1000)],
    )
}

#[derive(Deserialize)]
pub(super) struct Confirmation {
    #[serde(default)]
    nonce: String,
}

/// The person confirmed on [`handoff`]'s page: back to the app with a code.
pub(super) async fn confirm(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Form(form): Form<Confirmation>,
) -> Response {
    let Some((provider, _)) = configured(&app, &key) else {
        return not_offered();
    };
    let clear = set_flow(&app, "", 0);
    // Browsers send Origin with every form POST; one without it did not come from the page.
    if !headers.contains_key(header::ORIGIN) || !access::same_origin(&app, &headers) {
        return message(StatusCode::FORBIDDEN, FAILED, "", &[clear]);
    }
    let handoff = flow_cookie(&headers)
        .filter(|cookie| !form.nonce.is_empty() && *cookie == form.nonce)
        .and_then(|nonce| app.access.oauth.apps.take_handoff(nonce, now_ms()))
        .filter(|handoff| handoff.provider == provider)
        .filter(|handoff| app.accounts.contains(&handoff.user));
    match handoff {
        Some(handoff) => send_back(&app, &handoff.user, &handoff.request, &[clear]),
        None => message(StatusCode::BAD_REQUEST, EXPIRED, "", &[clear]),
    }
}

/// Sends the browser back to the app with a new one-time code for `user`.
pub(super) fn send_back(
    app: &App,
    user: &str,
    request: &Request,
    cookies: &[HeaderValue],
) -> Response {
    let Ok(code) = random().map(|bytes| hex(&bytes)) else {
        return message(StatusCode::INTERNAL_SERVER_ERROR, FAILED, "", cookies);
    };
    // Both the redirect address and the state hold only characters that need no encoding.
    let location = format!("{}?code={code}&state={}", request.redirect, request.state);
    let now = now_ms();
    app.access.oauth.apps.add_grant(
        code,
        Grant {
            user: user.to_string(),
            request: request.clone(),
            expires: now + CODE_MS,
        },
        now,
    );
    see_other(&location, cookies)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Exchange {
    code: String,
    code_verifier: String,
    redirect_uri: String,
}

/// Whether `exchange` proves it is the app that opened the sign-in behind `grant`.
fn proves(grant: &Grant, exchange: &Exchange) -> bool {
    VERIFIER_LEN.contains(&exchange.code_verifier.len())
        && exchange.code_verifier.chars().all(unreserved)
        && exchange.redirect_uri == grant.request.redirect
        && challenge(&exchange.code_verifier) == grant.request.challenge
}

fn internal(error: Error) -> Response {
    log_error!("app sign-in: {error}");
    refuse(StatusCode::INTERNAL_SERVER_ERROR, FAILED)
}

/// Trades a code and its verifier for a device token, answering as a password sign-in does.
pub(super) async fn exchange(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(exchange) = serde_json::from_slice::<Exchange>(&body) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Send the code, its verifier and the redirect address.",
        );
    };
    let now = now_ms();
    let client = access::client_ip(&app.config, &headers, peer);
    if app.access.throttled(client, now) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in one minute.",
        );
    }
    let grant = app
        .access
        .oauth
        .apps
        .take_grant(&exchange.code, now)
        .filter(|grant| proves(grant, &exchange))
        .filter(|grant| app.accounts.contains(&grant.user));
    let Some(grant) = grant else {
        app.access.failure(client, now);
        return refuse(StatusCode::BAD_REQUEST, EXPIRED);
    };
    let display = app.display(&grant.user);
    match app.issue_token(&grant.user, &grant.request.device) {
        Ok(token) => reply(
            StatusCode::OK,
            serde_json::json!({"user": grant.user, "display": display, "token": token}),
        ),
        Err(error) => internal(error),
    }
}

#[cfg(test)]
mod tests;
