//! Signing in to an app with Google, GitHub or GitLab, without a token to paste.
//!
//! The app opens `/auth/oauth/<provider>/app` in a browser with a PKCE challenge of its own
//! (RFC 7636) and an address to come back to (RFC 8252): a loopback address for the desktop
//! add-on, a private-use scheme in reverse domain name form for the Android app and its forks. The server
//! signs the person in at the provider as it does for the website, has them confirm which player
//! signs in where, with the account's two-factor code when it has one (or pick a username, for
//! a new account), and sends the browser back to the app with a one-time code. Only the app's
//! own verifier trades that code for a device token, at [`TOKEN_PATH`], so an app that
//! intercepts the address gets nothing.
//!
//! Neither a scheme nor a loopback port proves which program asked, so the pages say where the
//! code goes and that the device name is the app's own.

use super::{Finish, Provider, TICKET_MS};
use super::{challenge, configured, flow_cookie, keep, message, page, random, see_other};
use super::{set_flow, to_provider, translated};
use crate::accounts::clean_device;
use crate::app::{App, now_ms};
use crate::two_factor::{self, SignInStep};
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

/// The longest private-use scheme taken; real ones are reverse domain names, far shorter.
const MAX_SCHEME: usize = 128;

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
    private_use_scheme(scheme) && !path.starts_with("//") && plain_path(path)
}

/// Whether `scheme` is a private-use scheme in reverse domain name form (RFC 8252, section 7.1),
/// such as `org.ankiquest.ankidroid`: lowercase labels of letters, digits and `-`, separated by
/// dots, at least two, the first starting with a letter. Any app may use one, forks included;
/// the confirmation page shows it, and PKCE keeps the code from any other app.
fn private_use_scheme(scheme: &str) -> bool {
    let mut labels = scheme.split('.');
    scheme.len() <= MAX_SCHEME
        && scheme.contains('.')
        && scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && labels.all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// Where the code goes, in words, as HTML lines: which app, or which port on this computer.
pub(super) fn destination(request: &Request) -> String {
    let line = |label: &str, value: String| {
        format!(
            r#"<p class="oauth-message">{} <strong>{value}</strong></p>"#,
            translated(label)
        )
    };
    let place = LOOPBACK
        .iter()
        .find_map(|prefix| request.redirect.strip_prefix(prefix))
        .map(|rest| {
            let port = rest.split('/').next().unwrap_or_default();
            format!(
                "{} ({port})",
                translated("A program on this computer, at port")
            )
        })
        .unwrap_or_else(|| {
            // The scheme as the app sent it: which app that is, the person can tell.
            let scheme = request.redirect.split(':').next().unwrap_or_default();
            format!(
                "{} <code>{}:</code>",
                translated("The app on this device that opens"),
                escape(scheme)
            )
        });
    line("Returns to:", place) + &line("Device, as the app names itself:", escape(&request.device))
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
    // A link left over from a player who is no longer an account signs nobody in.
    if !app.accounts.contains(&user) {
        return message(
            StatusCode::FORBIDDEN,
            "Sign-in failed. Try again.",
            "",
            &[set_flow(app, "", 0)],
        );
    }
    confirmation(
        app,
        Handoff {
            provider,
            user,
            request,
            expires: 0,
        },
        StatusCode::OK,
        None,
    )
}

/// Whether `user` must give a two-factor code before an app gets a token: the account has it
/// on, or the store cannot say.
fn needs_code(app: &App, user: &str) -> bool {
    let store = app.store.lock().unwrap();
    two_factor::enabled(&store.conn, user).unwrap_or(true)
}

/// The page that asks the person to confirm `handoff`, with a code field for an account with
/// two-factor on and `error` above the button. Each showing has its own nonce.
fn confirmation(
    app: &App,
    mut handoff: Handoff,
    status: StatusCode,
    error: Option<&str>,
) -> Response {
    let Ok(nonce) = random().map(|bytes| hex(&bytes)) else {
        return message(
            StatusCode::INTERNAL_SERVER_ERROR,
            FAILED,
            "",
            &[set_flow(app, "", 0)],
        );
    };
    let line = |text: String| format!(r#"<p class="oauth-message">{text}</p>"#);
    let mut body = line(translated("Sign in to the app?"));
    body += &line(format!(
        "{} <strong>{}</strong> ({})",
        translated("Player:"),
        escape(&app.display(&handoff.user)),
        escape(&handoff.user)
    ));
    body += &line(format!(
        "{} <strong>{}</strong>",
        translated("Sign in with:"),
        handoff.provider.name()
    ));
    body += &destination(&handoff.request);
    body += &line(translated(
        "Continue only if you started this yourself in the app.",
    ));
    let code = if needs_code(app, &handoff.user) {
        format!(
            r#"<label for="code">{}</label><input id="code" name="code" autocomplete="one-time-code" autocapitalize="none" spellcheck="false" required maxlength="32" autofocus>"#,
            translated("Authenticator code or recovery code")
        )
    } else {
        String::new()
    };
    let error = error.map(translated).unwrap_or_default();
    body += &format!(
        r#"<form method="post" action="/auth/oauth/{}/app"><input type="hidden" name="nonce" value="{nonce}">{code}<button class="oauth-button" type="submit">{}</button><p class="oauth-error" role="status">{error}</p></form>"#,
        handoff.provider.key(),
        translated("Continue")
    );
    let now = now_ms();
    handoff.expires = now + TICKET_MS;
    app.access
        .oauth
        .apps
        .add_handoff(nonce.clone(), handoff, now);
    page(status, &body, &[set_flow(app, &nonce, TICKET_MS / 1000)])
}

#[derive(Deserialize)]
pub(super) struct Confirmation {
    #[serde(default)]
    nonce: String,
    /// The two-factor code, for an account that has it on.
    #[serde(default)]
    code: Option<String>,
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
    let Some(handoff) = handoff else {
        return message(StatusCode::BAD_REQUEST, EXPIRED, "", &[clear]);
    };
    // A new device token needs the account's second factor, as with a password.
    let (status, error) = match two_factor::second_factor(&app, &handoff.user, form.code.as_deref())
    {
        SignInStep::SignedIn => {
            return send_back(&app, &handoff.user, &handoff.request, &[clear]);
        }
        SignInStep::SecondFactorLocked => {
            return message(
                StatusCode::TOO_MANY_REQUESTS,
                two_factor::TOO_MANY_CODES,
                "",
                &[clear],
            );
        }
        SignInStep::AwaitingSecondFactor => (StatusCode::BAD_REQUEST, two_factor::ENTER_CODE),
        SignInStep::SecondFactorRefused | SignInStep::PasswordRefused => {
            (StatusCode::BAD_REQUEST, two_factor::WRONG_CODE)
        }
    };
    confirmation(&app, handoff, status, Some(error))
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
