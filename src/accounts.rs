//! Self-service accounts: a username and password, and a token per device.
//! Configured users keep working; accounts only exist when registration is on.

use crate::access::Credential;
use crate::game::{DAY_MS, HOUR_MS};
use crate::social::Visibility;
use crate::web_util::{bearer, hex, normalize_user, random_bytes};
use crate::web_util::{refuse, reply};
use crate::{Error, app::App, app::now_ms};
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};

mod username;
pub(crate) use username::change_username;

pub const MIN_PASSWORD: usize = 10;
pub const MAX_PASSWORD: usize = 256;
const MAX_DISPLAY: usize = 40;
const MAX_DEVICE: usize = 60;
const SIGNUPS_PER_HOUR: usize = 5;
const RESERVED: &[&str] = &[
    "admin",
    "administrator",
    "aki",
    "ankilope",
    "ankiquest",
    "api",
    "auth",
    "help",
    "login",
    "me",
    "moderator",
    "null",
    "root",
    "signup",
    "static",
    "support",
    "system",
    "tokens",
    "undefined",
];

pub fn initialize(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "create table if not exists accounts (
             user text primary key,
             display text not null,
             password_hash text not null,
             created_at integer not null
         ) without rowid;
         create table if not exists username_changes (
             user text primary key,
             changed_at integer not null
         ) without rowid;
         create table if not exists retired_usernames (
             digest blob primary key
         ) without rowid;
         create table if not exists account_tokens (
             token_hash text primary key,
             user text not null references accounts (user) on delete cascade,
             device text not null,
             created_at integer not null
         ) without rowid;
         create index if not exists account_tokens_user on account_tokens (user);
         create table if not exists account_token_uses (
             token_hash text primary key,
             last_used_at integer not null
         ) without rowid;
         create table if not exists account_removals (
             user text primary key,
             requested_at integer not null
         ) without rowid;",
    )?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub display: String,
}

/// What every request needs without touching the store lock: who exists, and whose token is whose.
#[derive(Default)]
pub struct Directory {
    accounts: RwLock<HashMap<String, Account>>,
    tokens: RwLock<HashMap<String, String>>,
    signups: Mutex<HashMap<IpAddr, Vec<i64>>>,
    /// When each token was last used, to the hour, and which of those are not saved yet.
    uses: Mutex<Uses>,
}

#[derive(Default)]
struct Uses {
    last: HashMap<String, i64>,
    unsaved: HashMap<String, i64>,
}

impl Directory {
    pub fn load(conn: &Connection) -> Result<Self, Error> {
        let accounts = conn
            .prepare("select user, display from accounts")?
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, Account { display: r.get(1)? }))
            })?
            .collect::<Result<HashMap<_, _>, _>>()?;
        let tokens = conn
            .prepare("select token_hash, user from account_tokens")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<HashMap<_, _>, _>>()?;
        let last = conn
            .prepare("select token_hash, last_used_at from account_token_uses")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<Result<HashMap<_, _>, _>>()?;
        Ok(Self {
            accounts: RwLock::new(accounts),
            tokens: RwLock::new(tokens),
            signups: Mutex::default(),
            uses: Mutex::new(Uses {
                last,
                unsaved: HashMap::new(),
            }),
        })
    }

    pub fn account(&self, user: &str) -> Option<Account> {
        self.accounts.read().unwrap().get(user).cloned()
    }

    pub fn contains(&self, user: &str) -> bool {
        self.accounts.read().unwrap().contains_key(user)
    }

    pub fn users(&self) -> Vec<String> {
        self.accounts.read().unwrap().keys().cloned().collect()
    }

    /// Forgets an account and every device token it signed in with.
    pub fn remove(&self, user: &str) {
        self.accounts.write().unwrap().remove(user);
        self.tokens
            .write()
            .unwrap()
            .retain(|_, owner| owner != user);
    }

    pub(crate) fn insert(&self, user: &str, display: &str) {
        self.accounts.write().unwrap().insert(
            user.to_string(),
            Account {
                display: display.to_string(),
            },
        );
    }

    /// Forgets the tokens of `user` for which `ends(token hash)` holds.
    fn forget_tokens(&self, user: &str, mut ends: impl FnMut(&str) -> bool) {
        self.tokens
            .write()
            .unwrap()
            .retain(|hash, owner| owner != user || !ends(hash));
    }

    /// Who the token with this hash belongs to, without counting it as used.
    pub(crate) fn hash_owner(&self, hash: &str) -> Option<String> {
        self.tokens.read().unwrap().get(hash).cloned()
    }

    pub fn token_owner(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let hash = token_hash(token);
        // Keep sign_out_idle from removing the token between lookup and use.
        let tokens = self.tokens.read().unwrap();
        let owner = tokens.get(&hash).cloned()?;
        self.used(hash, now_ms());
        Some(owner)
    }

    /// Notes that the token with this hash was used, at most once an hour, for [`Self::save_uses`].
    fn used(&self, hash: String, now: i64) {
        let mut uses = self.uses.lock().unwrap();
        if uses.last.get(&hash).is_none_or(|at| now - at >= HOUR_MS) {
            uses.last.insert(hash.clone(), now);
            uses.unsaved.insert(hash, now);
        }
    }

    /// Players who have used one of their current device tokens at least once.
    pub(crate) fn token_users(&self) -> HashSet<String> {
        let tokens = self.tokens.read().unwrap();
        let uses = self.uses.lock().unwrap();
        tokens
            .iter()
            .filter(|(hash, _)| uses.last.contains_key(*hash))
            .map(|(_, owner)| owner.clone())
            .collect()
    }

    /// When the token with this hash was last used, to within an hour.
    fn last_used(&self, hash: &str) -> Option<i64> {
        self.uses.lock().unwrap().last.get(hash).copied()
    }

    /// Writes the use times noted since the last call, and forgets those of signed-out tokens.
    pub(crate) fn save_uses(&self, conn: &Connection) -> Result<(), Error> {
        let unsaved = std::mem::take(&mut self.uses.lock().unwrap().unsaved);
        if unsaved.is_empty() {
            return Ok(());
        }
        let transaction = conn.unchecked_transaction()?;
        for (hash, at) in &unsaved {
            transaction.execute(
                "insert into account_token_uses (token_hash, last_used_at)
                 select ?1, ?2 where exists (select 1 from account_tokens where token_hash = ?1)
                 on conflict (token_hash) do update set last_used_at = excluded.last_used_at",
                params![hash, at],
            )?;
        }
        transaction.execute(
            "delete from account_token_uses
             where token_hash not in (select token_hash from account_tokens)",
            [],
        )?;
        transaction.commit()?;
        let tokens = self.tokens.read().unwrap();
        self.uses
            .lock()
            .unwrap()
            .last
            .retain(|hash, _| tokens.contains_key(hash));
        Ok(())
    }

    pub(crate) fn signup_allowed(&self, client: IpAddr, now: i64) -> bool {
        let mut signups = self.signups.lock().unwrap();
        signups.retain(|_, times| {
            times.retain(|at| now - at < HOUR_MS);
            !times.is_empty()
        });
        let times = signups.entry(client).or_default();
        if times.len() >= SIGNUPS_PER_HOUR {
            return false;
        }
        times.push(now);
        true
    }
}

pub fn valid_username(user: &str) -> bool {
    let mut chars = user.chars();
    (3..=32).contains(&user.len())
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && !RESERVED.contains(&user)
}

pub(crate) fn clean_display(display: Option<&str>, user: &str) -> Option<String> {
    let display = display
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(user);
    (display.chars().count() <= MAX_DISPLAY && !display.chars().any(char::is_control))
        .then(|| display.to_string())
}

pub(crate) fn clean_device(device: Option<&str>) -> String {
    let device = device
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or("device");
    device
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DEVICE)
        .collect()
}

/// Hashes a password with a salt of argon2's own choosing.
///
/// This used to draw sixteen bytes itself and encode them as a `SaltString`.
/// password-hash 0.6 takes the salt out of the caller's hands: `hash_password`
/// generates a large one from the system CSPRNG, and `SaltString` is gone.
/// Hashes written by the old code still verify, because the salt and the
/// parameters are read back out of the PHC string rather than supplied.
pub fn hash_password(password: &str) -> Result<String, Error> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|e| e.to_string())?
        .to_string())
}

pub fn verify_password(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
}

pub fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn new_token() -> Result<String, Error> {
    Ok(hex(&random_bytes("token randomness unavailable")?))
}

/// What a device token moved over from the server configuration is called in the device list.
pub(crate) const ADOPTED_DEVICE: &str = "Earlier sign-in";

/// Saves a new account; an empty `hash` means it has no password and signs in another way.
pub(crate) fn create(
    conn: &Connection,
    user: &str,
    display: &str,
    hash: &str,
    now: i64,
) -> Result<bool, Error> {
    if username::retired(conn, user)? {
        return Ok(false);
    }
    Ok(conn.execute(
        "insert or ignore into accounts (user, display, password_hash, created_at) values (?1, ?2, ?3, ?4)",
        params![user, display, hash, now],
    )? == 1)
}

/// [`create`] and the profile the player starts with, together or not at all. The profile is
/// stored even when it is the default, because until the account is in memory a player without
/// a row counts as one from before accounts, whose profile is public.
fn create_with_profile(
    conn: &Connection,
    user: &str,
    display: &str,
    hash: &str,
    visibility: Visibility,
    terms: Terms,
) -> Result<bool, Error> {
    let tx = conn.unchecked_transaction()?;
    if !create(&tx, user, display, hash, now_ms())? {
        return Ok(false);
    }
    crate::social::choose_visibility(&tx, user, visibility.is_public())?;
    terms.save(&tx, user)?;
    tx.commit()?;
    Ok(true)
}

fn stored_hash(conn: &Connection, user: &str) -> Result<Option<String>, Error> {
    Ok(conn
        .query_row(
            "select password_hash from accounts where user = ?1",
            [user],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether the account can sign in with a password.
pub(crate) fn has_password(conn: &Connection, user: &str) -> Result<bool, Error> {
    Ok(stored_hash(conn, user)?.is_some_and(|hash| !hash.is_empty()))
}

/// How a player can sign in again on a new device, as `sign_in` in `GET /api/sign-in/{user}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SignIn {
    /// With their password, and maybe a provider too.
    Password,
    /// With a linked provider the server offers; no password.
    Provider,
    /// Only with a device token: a player from the server configuration, who loses it when
    /// the configuration drops them, or an account with neither a password nor a linked
    /// provider the server offers.
    TokenOnly,
}

/// Whether a player has an account, and whether that account has a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountKind {
    /// No account: a player from the server configuration.
    None,
    /// An account without a password.
    NoPassword,
    /// An account with a password.
    Password,
}

impl SignIn {
    /// `providers` counts the linked providers the server offers.
    pub(crate) fn of(account: AccountKind, providers: usize) -> Self {
        match account {
            AccountKind::None => Self::TokenOnly,
            AccountKind::Password => Self::Password,
            AccountKind::NoPassword if providers > 0 => Self::Provider,
            AccountKind::NoPassword => Self::TokenOnly,
        }
    }
}

/// Makes the configured player `user` an account with the same name, display name and token,
/// so devices signed in with that token stay signed in once the configuration drops them.
/// `hash` is the password's, or empty for none. False when `user` already has an account.
/// Callers run it in a transaction.
pub(crate) fn adopt(
    conn: &Connection,
    user: &str,
    display: &str,
    token: &str,
    hash: &str,
    now: i64,
) -> Result<bool, Error> {
    if !create(conn, user, display, hash, now)? {
        return Ok(false);
    }
    // A configured player's profile was public unless they chose otherwise; an account
    // without a row would be private, so the profile is written down as it was.
    conn.execute(
        "insert or ignore into visibility (user, public, old_default) values (?1, 1, 0)",
        [user],
    )?;
    conn.execute(
        "insert or ignore into account_tokens (token_hash, user, device, created_at) values (?1, ?2, ?3, ?4)",
        params![token_hash(token), user, ADOPTED_DEVICE, now],
    )?;
    Ok(true)
}

impl App {
    /// Whether a new account may not take this name.
    pub(crate) fn name_taken(&self, user: &str) -> bool {
        self.config.users.contains_key(user)
            || self.config.devs.iter().any(|dev| dev == user)
            || self.accounts.contains(user)
    }

    /// Makes the configured player `user` an account with the password hashed as `hash`,
    /// keeping their name, display name and configured token.
    fn become_account(&self, user: &str, hash: &str) -> Result<(), Error> {
        let token = self
            .config
            .token(user)
            .ok_or("the configuration gives this player no token")?;
        let display = self.display(user);

        // The account and its token are saved together, or neither is.
        let store = self.store.lock().unwrap();
        let transaction = store.conn.unchecked_transaction()?;
        if !adopt(&transaction, user, &display, token, hash, now_ms())? {
            transaction.execute(
                "update accounts set password_hash = ?2 where user = ?1",
                params![user, hash],
            )?;
        }
        transaction.commit()?;
        drop(store);

        self.accounts.insert(user, &display);
        self.accounts
            .tokens
            .write()
            .unwrap()
            .insert(token_hash(token), user.to_string());
        Ok(())
    }

    /// A new device token for an existing account, saved before it is handed out.
    pub(crate) fn issue_token(&self, user: &str, device: &str) -> Result<String, Error> {
        let token = new_token()?;
        let hash = token_hash(&token);
        // Publish the token before a rename can move the database row.
        let store = self.store.lock().unwrap();
        store.conn.execute(
            "insert into account_tokens (token_hash, user, device, created_at) values (?1, ?2, ?3, ?4)",
            params![hash, user, device, now_ms()],
        )?;
        self.accounts
            .tokens
            .write()
            .unwrap()
            .insert(hash, user.to_string());
        Ok(token)
    }
}

fn internal(error: Error) -> Response {
    log_error!("accounts: {error}");
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The account could not be saved. Please try again.",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signup {
    user: String,
    password: String,
    #[serde(default)]
    display: Option<String>,
    #[serde(default)]
    device: Option<String>,
    /// Whether the profile is public, as the player answered at sign-up. Without an answer it
    /// is private ([`crate::social::Visibility`]).
    #[serde(default)]
    public: Option<bool>,
    /// The version of the terms of use the player accepted. Released apps don't send it, so a
    /// server with terms also takes sign-ups without it; those players are asked later.
    #[serde(default)]
    terms: Option<u32>,
}

/// Whether the player accepted the terms of use at sign-up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Terms {
    Accepted,
    NotAsked,
}

impl Terms {
    /// Stores an acceptance in the transaction that creates the account.
    pub(crate) fn save(self, conn: &Connection, user: &str) -> rusqlite::Result<()> {
        match self {
            Terms::Accepted => crate::terms::accept(conn, user, now_ms()),
            Terms::NotAsked => Ok(()),
        }
    }
}

pub async fn signup(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !app.config.registration {
        return refuse(StatusCode::FORBIDDEN, "Sign-ups are closed on this server.");
    }
    let Ok(request) = serde_json::from_slice::<Signup>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "Send a username and a password.");
    };
    let user = normalize_user(&request.user);
    if !valid_username(&user) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Usernames are 3 to 32 lowercase letters, digits, - or _, starting with a letter or digit.",
        );
    }
    if !(MIN_PASSWORD..=MAX_PASSWORD).contains(&request.password.chars().count()) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Passwords need at least 10 characters.",
        );
    }
    let Some(display) = clean_display(request.display.as_deref(), &user) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Display names are at most 40 characters.",
        );
    };
    if app.name_taken(&user) {
        return refuse(StatusCode::CONFLICT, "That username is taken.");
    }
    let terms = match (crate::terms::offered(&app), request.terms) {
        (Some(version), Some(accepted)) if accepted != version => {
            return refuse(StatusCode::CONFLICT, crate::terms::CHANGED);
        }
        (Some(_), Some(_)) => Terms::Accepted,
        _ => Terms::NotAsked,
    };
    let client = crate::access::client_ip(&app.config, &headers, peer);
    if !app.accounts.signup_allowed(client, now_ms()) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many new accounts from here. Try again later.",
        );
    }
    let password = request.password;
    let Ok(Ok(hash)) = tokio::task::spawn_blocking(move || hash_password(&password)).await else {
        return internal("password hashing failed".into());
    };
    let visibility = if request.public.unwrap_or_default() {
        Visibility::Public
    } else {
        Visibility::Private
    };
    match create_with_profile(
        &app.store.lock().unwrap().conn,
        &user,
        &display,
        &hash,
        visibility,
        terms,
    ) {
        Ok(true) => {}
        Ok(false) => return refuse(StatusCode::CONFLICT, "That username is taken."),
        Err(error) => return internal(error),
    }
    app.accounts.insert(&user, &display);

    // The website signs the new player straight into a browser session; only apps get a token.
    if crate::access::from_site(&app, &headers) {
        return match crate::access::member_session(&app, &headers, &user) {
            Ok(cookie) => {
                let mut response = reply(
                    StatusCode::CREATED,
                    serde_json::json!({"user": user, "display": display}),
                );
                response
                    .headers_mut()
                    .insert(axum::http::header::SET_COOKIE, cookie);
                response
            }
            Err(error) => internal(error),
        };
    }
    match app.issue_token(&user, &clean_device(request.device.as_deref())) {
        Ok(token) => reply(
            StatusCode::CREATED,
            serde_json::json!({"user": user, "display": display, "token": token}),
        ),
        Err(error) => internal(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    user: String,
    password: String,
    #[serde(default)]
    device: Option<String>,
    /// The second factor, sent once the server has answered `"second_factor": true`.
    #[serde(default)]
    code: Option<String>,
}

/// Checks an account password off the async runtime; unknown users cost the same as wrong passwords.
pub async fn password_matches(app: &App, user: &str, password: &str) -> bool {
    if password.chars().count() > MAX_PASSWORD {
        return false;
    }
    let stored = stored_hash(&app.store.lock().unwrap().conn, user)
        .ok()
        .flatten()
        .filter(|hash| !hash.is_empty());
    let password = password.to_string();
    tokio::task::spawn_blocking(move || match stored {
        Some(hash) => verify_password(&hash, &password),
        None => {
            verify_password(dummy_hash(), &password);
            false
        }
    })
    .await
    .unwrap_or(false)
}

fn dummy_hash() -> &'static str {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| hash_password("not an account").unwrap_or_default())
}

/// Signs a client in: trades the account password, and the second factor if the account has
/// one, for a new device token.
pub async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(request) = serde_json::from_slice::<Login>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "Send your username and password.");
    };
    let now = now_ms();
    let client = crate::access::client_ip(&app.config, &headers, peer);
    if app.access.throttled(client, now) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in one minute.",
        );
    }
    let user = normalize_user(&request.user);
    let step =
        crate::two_factor::sign_in(&app, &user, &request.password, request.code.as_deref()).await;
    if step != crate::two_factor::SignInStep::SignedIn {
        if step.failed() {
            app.access.failure(client, now);
        }
        return step.refusal();
    }
    let display = app.display(&user);
    match app.issue_token(&user, &clean_device(request.device.as_deref())) {
        Ok(token) => reply(
            StatusCode::OK,
            serde_json::json!({"user": user, "display": display, "token": token}),
        ),
        Err(error) => internal(error),
    }
}

/// Signs this device out: forgets the token it presents.
pub async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let Some(token) = bearer(&headers) else {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "Send the device token to sign out.",
        );
    };
    let Some(owner) = app.accounts.token_owner(token) else {
        return refuse(StatusCode::UNAUTHORIZED, "Token not recognized.");
    };
    let hash = token_hash(token);
    if let Err(error) = app
        .store
        .lock()
        .unwrap()
        .conn
        .execute("delete from account_tokens where token_hash = ?1", [&hash])
    {
        return internal(error.into());
    }
    app.accounts.tokens.write().unwrap().remove(&hash);
    app.access
        .end_sessions(&owner, |_, token| token == Some(hash.as_str()));
    StatusCode::NO_CONTENT.into_response()
}

/// A signed-in device: an app holding a device token, or a website session.
#[derive(Serialize)]
struct Device {
    id: String,
    kind: &'static str,
    name: Option<String>,
    created_at: i64,
    /// When a device token was last used, to within an hour; null for browsers and for
    /// tokens not used since this was recorded.
    last_used_at: Option<i64>,
    current: bool,
}

/// A device's public name: the start of its secret's digest, never the secret.
pub(crate) fn device_id(digest: &str) -> String {
    digest[..16].to_string()
}

fn devices(app: &App, user: &str, credential: &Credential) -> Result<Vec<Device>, Error> {
    let mut devices = app
        .store
        .lock()
        .unwrap()
        .conn
        .prepare("select token_hash, device, created_at from account_tokens where user = ?1")?
        .query_map([user], |r| {
            let hash: String = r.get(0)?;
            Ok(Device {
                id: device_id(&hash),
                kind: "app",
                name: Some(r.get(1)?),
                created_at: r.get(2)?,
                last_used_at: app.accounts.last_used(&hash),
                current: credential.token.as_deref() == Some(hash.as_str()),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    devices.extend(
        app.access
            .browser_sessions(user, now_ms())
            .into_iter()
            .map(|session| Device {
                id: device_id(&token_hash(&session.key)),
                kind: "web",
                name: None,
                created_at: session.created,
                last_used_at: None,
                current: credential.session.as_deref() == Some(session.key.as_str()),
            }),
    );
    devices.sort_by_key(|device| (!device.current, std::cmp::Reverse(device.created_at)));
    Ok(devices)
}

/// Signs one device out, whichever kind it is. False when no device has that id.
fn sign_out(app: &App, user: &str, id: &str) -> Result<bool, Error> {
    let store = app.store.lock().unwrap();
    let hash = store
        .conn
        .prepare("select token_hash from account_tokens where user = ?1")?
        .query_map([user], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|hash| device_id(hash) == id);
    if let Some(hash) = hash {
        store
            .conn
            .execute("delete from account_tokens where token_hash = ?1", [&hash])?;
        drop(store);
        app.accounts.forget_tokens(user, |other| other == hash);
        app.access
            .end_sessions(user, |_, token| token == Some(hash.as_str()));
        return Ok(true);
    }
    drop(store);
    Ok(app.access.end_sessions(user, |key, token| {
        token.is_none() && device_id(&token_hash(key)) == id
    }) > 0)
}

/// Signs out the devices not used for the configured `device_idle_days`. One never used counts
/// from its sign-in. Call it after [`Directory::save_uses`], whose times it reads.
pub(crate) fn sign_out_idle(app: &App, conn: &Connection, now: i64) -> Result<(), Error> {
    let days = i64::from(app.config.device_idle_days);
    if days == 0 {
        return Ok(());
    }
    let cutoff = now - days * DAY_MS;
    let mut idle = conn
        .prepare(
            "select user, token_hash from account_tokens where coalesce(
                 (select last_used_at from account_token_uses u
                  where u.token_hash = account_tokens.token_hash),
                 created_at
             ) < ?1",
        )?
        .query_map([cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if idle.is_empty() {
        return Ok(());
    }

    // The store lock protects the database, but token_owner records new
    // uses without it. Always lock tokens before uses. Block new lookups
    // from the recheck until the committed deletions reach the directory.
    let mut tokens = app.accounts.tokens.write().unwrap();
    {
        let uses = app.accounts.uses.lock().unwrap();
        idle.retain(|(_, hash)| uses.last.get(hash).is_none_or(|&at| at < cutoff));
    }
    if idle.is_empty() {
        return Ok(());
    }
    let transaction = conn.unchecked_transaction()?;
    {
        let mut delete = transaction.prepare("delete from account_tokens where token_hash = ?1")?;
        for (_, hash) in &idle {
            delete.execute([hash])?;
        }
    }
    transaction.commit()?;
    for (_, hash) in &idle {
        tokens.remove(hash);
    }
    drop(tokens);
    for (user, hash) in idle {
        app.access
            .end_sessions(&user, |_, token| token == Some(hash.as_str()));
    }
    Ok(())
}

/// Signs out every device of `user` except the one `credential` belongs to.
fn sign_out_others(app: &App, user: &str, credential: &Credential) -> Result<(), Error> {
    let keep = credential.token.as_deref().unwrap_or_default();
    app.store.lock().unwrap().conn.execute(
        "delete from account_tokens where user = ?1 and token_hash != ?2",
        params![user, keep],
    )?;
    app.accounts.forget_tokens(user, |hash| hash != keep);
    app.access.end_sessions(user, |key, token| {
        credential.session.as_deref() != Some(key) && (keep.is_empty() || token != Some(keep))
    });
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceChange {
    action: String,
    #[serde(default)]
    id: Option<String>,
}

fn device_list(app: &App, user: &str, headers: &HeaderMap) -> Response {
    match devices(app, user, &crate::access::credential(app, headers)) {
        Ok(devices) => reply(StatusCode::OK, serde_json::json!({"devices": devices})),
        Err(error) => internal(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayChange {
    display: String,
}

/// Change the public label without changing the account key or its credentials.
pub(crate) async fn change_display(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !crate::access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    let Ok(change) = serde_json::from_slice::<DisplayChange>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "Send a display name.");
    };
    let Some(display) = clean_display(Some(&change.display), &user) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Display names are at most 40 characters.",
        );
    };

    // Keep the database and directory updates in the same order across devices.
    {
        let store = app.store.lock().unwrap();
        match store.conn.execute(
            "update accounts set display = ?1 where user = ?2",
            params![display, user],
        ) {
            Ok(0) => {
                return refuse(
                    StatusCode::NOT_FOUND,
                    "This player is not a self-service account.",
                );
            }
            Err(error) => return internal(error.into()),
            Ok(_) => app.accounts.insert(&user, &display),
        }
    }

    // Wait for any profile computed with the old name to finish entering the caches.
    let _players = app.players.write().unwrap();
    app.forget_standing(&user);
    reply(StatusCode::OK, serde_json::json!({"display": display}))
}

/// The apps and browsers signed in as the player, the requesting one first.
pub async fn list_devices(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !crate::access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    device_list(&app, &user, &headers)
}

/// `{"action": "sign_out", "id": "…"}` signs one device out;
/// `{"action": "sign_out_others"}` signs out every device but the one asking.
pub async fn change_devices(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !crate::access::authorized(&app, &user, &headers) {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in first.");
    }
    let Ok(change) = serde_json::from_slice::<DeviceChange>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "Send an action.");
    };
    let done = match (change.action.as_str(), change.id.as_deref()) {
        ("sign_out", Some(id)) => match sign_out(&app, &user, id) {
            Ok(true) => Ok(()),
            Ok(false) => {
                return refuse(StatusCode::NOT_FOUND, "That device is already signed out.");
            }
            Err(error) => Err(error),
        },
        ("sign_out_others", None) => {
            sign_out_others(&app, &user, &crate::access::credential(&app, &headers))
        }
        _ => return refuse(StatusCode::BAD_REQUEST, "Unknown action."),
    };
    match done {
        Ok(()) => device_list(&app, &user, &headers),
        Err(error) => internal(error),
    }
}

/// Sets a new password. One the account already has must be given as `current`;
/// an account that signs in with a provider sets its first one after signing in with it
/// again, and a player who signs in only with a device token sets it with that token,
/// becoming an account if the configuration made them.
/// `others` also signs out every other device. Returns the refusal, if the password was not saved.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn change_password(
    app: &App,
    user: &str,
    headers: &HeaderMap,
    client: IpAddr,
    sign_in: SignIn,
    current: Option<&str>,
    password: &str,
    others: bool,
) -> Option<Response> {
    if !(MIN_PASSWORD..=MAX_PASSWORD).contains(&password.chars().count()) {
        return Some(refuse(
            StatusCode::BAD_REQUEST,
            "Passwords need at least 10 characters.",
        ));
    }
    let now = now_ms();
    if app.access.throttled(client, now) {
        return Some(refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in one minute.",
        ));
    }

    // What proves the request comes from the player depends on how they sign in.
    match sign_in {
        SignIn::Password => {
            let Some(current) = current else {
                return Some(refuse(
                    StatusCode::BAD_REQUEST,
                    "Enter your current password.",
                ));
            };
            if !password_matches(app, user, current).await {
                app.access.failure(client, now);
                return Some(refuse(StatusCode::FORBIDDEN, "That password is not right."));
            }
        }
        SignIn::Provider => {
            // A first password would let whoever holds a signed-in device delete the account.
            if app
                .access
                .reauthenticated_until(headers, user, now)
                .is_none()
            {
                return Some(crate::access::reauth_first());
            }
        }
        // The device token is the only proof there is of who the player is.
        SignIn::TokenOnly => {}
    }

    let password = password.to_string();
    let Ok(Ok(hash)) = tokio::task::spawn_blocking(move || hash_password(&password)).await else {
        return Some(internal("password hashing failed".into()));
    };
    let saved = if app.accounts.contains(user) {
        app.store
            .lock()
            .unwrap()
            .conn
            .execute(
                "update accounts set password_hash = ?2 where user = ?1",
                params![user, hash],
            )
            .map(|_| ())
            .map_err(Error::from)
    } else {
        app.become_account(user, &hash)
    };
    if let Err(error) = saved {
        return Some(internal(error));
    }
    if others {
        return sign_out_others(app, user, &crate::access::credential(app, headers))
            .err()
            .map(internal);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cleanup, json_response, route_from};
    use axum::body::Body;
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::Request;
    use axum::http::header;
    use std::path::PathBuf;
    use tower::ServiceExt;

    #[test]
    fn sign_in_follows_the_account() {
        assert_eq!(SignIn::of(AccountKind::None, 1), SignIn::TokenOnly);
        assert_eq!(SignIn::of(AccountKind::Password, 0), SignIn::Password);
        assert_eq!(SignIn::of(AccountKind::Password, 1), SignIn::Password);
        assert_eq!(SignIn::of(AccountKind::NoPassword, 1), SignIn::Provider);
        assert_eq!(SignIn::of(AccountKind::NoPassword, 0), SignIn::TokenOnly);
    }

    fn fixture(registration: bool) -> (Arc<App>, PathBuf) {
        crate::test_support::app_with(serde_json::json!({
            "registration": registration,
            "configured_tokens": "enabled",
            "users": {"alice": {"token": "alice-token"}}
        }))
    }

    async fn call(
        app: &Arc<App>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
        ip: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        json_response(route_from(app, request, &format!("{ip}:40000")).await).await
    }

    fn json_headers() -> [(&'static str, &'static str); 1] {
        [("content-type", "application/json")]
    }

    #[test]
    fn usernames_passwords_and_tokens() {
        assert!(valid_username("hill") && valid_username("ana-2") && valid_username("9lives"));
        for bad in ["ab", "Aldana", "-hill", "hill!", "admin", &"a".repeat(33)] {
            assert!(!valid_username(bad), "{bad}");
        }
        let hash = hash_password("correct horse").unwrap();
        assert!(verify_password(&hash, "correct horse"));
        assert!(!verify_password(&hash, "wrong horse"));
        assert!(
            PasswordHash::new(dummy_hash()).is_ok(),
            "unknown users still pay for a real verification"
        );
        assert_eq!(token_hash("abc").len(), 64);
        assert_ne!(new_token().unwrap(), new_token().unwrap());
    }

    #[tokio::test]
    async fn sign_ups_are_closed_unless_registration_is_on() {
        let (app, path) = fixture(false);
        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            r#"{"user":"ana","password":"long enough pw"}"#,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_account_signs_up_signs_in_and_signs_out() {
        let (app, path) = fixture(true);
        let body =
            r#"{"user":"Ana","password":"long enough pw","display":"Ana R.","device":"Pixel"}"#;
        let (status, created) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            body,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["user"], "ana");
        assert_eq!(app.display("ana"), "Ana R.");
        let token = created["token"].as_str().unwrap().to_string();
        assert_eq!(app.accounts.token_owner(&token).as_deref(), Some("ana"));
        let bearer = format!("Bearer {token}");
        let (status, _) = call(
            &app,
            "GET",
            "/api/activity/ana",
            &[("authorization", &bearer)],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the device token works like a configured token"
        );

        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            body,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "usernames are unique");
        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            r#"{"user":"alice","password":"long enough pw"}"#,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "configured users are taken");
        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            r#"{"user":"bo","password":"short"}"#,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts/tokens",
            &json_headers(),
            r#"{"user":"ana","password":"wrong password"}"#,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, second) = call(
            &app,
            "POST",
            "/api/accounts/tokens",
            &json_headers(),
            r#"{"user":"ana","password":"long enough pw","device":"Laptop"}"#,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let second = second["token"].as_str().unwrap().to_string();
        assert_ne!(second, token);

        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/tokens",
            &[("authorization", &bearer)],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            app.accounts.token_owner(&token).is_none(),
            "signing out forgets only that device"
        );
        assert_eq!(app.accounts.token_owner(&second).as_deref(), Some("ana"));

        let reloaded = Directory::load(&app.store.lock().unwrap().conn).unwrap();
        assert_eq!(
            reloaded.token_owner(&second).as_deref(),
            Some("ana"),
            "tokens survive a restart"
        );
        assert!(reloaded.token_owner(&token).is_none());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_website_signs_an_account_in_with_its_password() {
        let (app, path) = fixture(true);
        let body = r#"{"user":"ana","password":"long enough pw"}"#;
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/accounts",
                &json_headers(),
                body,
                "192.0.2.1"
            )
            .await
            .0,
            StatusCode::CREATED
        );
        let sign_in = |password: &str| {
            Request::builder()
                .method("POST")
                .uri("/auth/session")
                .header("content-type", "application/json")
                .header("x-ankiquest-csrf", "1")
                .body(Body::from(
                    serde_json::json!({"user": "ana", "password": password}).to_string(),
                ))
                .unwrap()
        };
        let router = || {
            crate::router(app.clone()).layer(MockConnectInfo(
                "192.0.2.1:40000".parse::<SocketAddr>().unwrap(),
            ))
        };
        assert_eq!(
            router()
                .oneshot(sign_in("wrong password"))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = router().oneshot(sign_in("long enough pw")).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let (status, _) = call(
            &app,
            "GET",
            "/api/activity/ana",
            &[("cookie", &cookie)],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the session belongs to the account");
        let (status, _) = call(
            &app,
            "GET",
            "/api/activity/alice",
            &[("cookie", &cookie)],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "and only to the account");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn one_address_can_only_create_a_few_accounts_an_hour() {
        let (app, path) = fixture(true);
        for n in 0..SIGNUPS_PER_HOUR {
            let body = format!(r#"{{"user":"user{n}","password":"long enough pw"}}"#);
            assert_eq!(
                call(
                    &app,
                    "POST",
                    "/api/accounts",
                    &json_headers(),
                    &body,
                    "192.0.2.7"
                )
                .await
                .0,
                StatusCode::CREATED
            );
        }
        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            r#"{"user":"oneMore","password":"long enough pw"}"#,
            "192.0.2.7",
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let (status, _) = call(
            &app,
            "POST",
            "/api/accounts",
            &json_headers(),
            r#"{"user":"elsewhere","password":"long enough pw"}"#,
            "192.0.2.8",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_website_signs_up_into_a_session_without_a_token() {
        let (app, path) = fixture(true);
        let request = Request::builder()
            .method("POST")
            .uri("/api/accounts")
            .header("content-type", "application/json")
            .header("x-ankiquest-csrf", "1")
            .body(Body::from(
                r#"{"user":"ana","password":"long enough pw","device":"Website"}"#,
            ))
            .unwrap();
        let response = route_from(&app, request, "192.0.2.1:40000").await;
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let (status, created) = json_response(response).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            created,
            serde_json::json!({"user": "ana", "display": "ana"})
        );

        // No device token was made: the device list has only this browser session.
        let (status, devices) = call(
            &app,
            "GET",
            "/api/devices/ana",
            &[("cookie", &cookie)],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the session belongs to the account");
        assert_eq!(devices["devices"].as_array().unwrap().len(), 1, "{devices}");
        assert_eq!(devices["devices"][0]["kind"], "web");
        cleanup(app, path);
    }

    async fn sign_up(app: &Arc<App>, user: &str, device: &str) -> String {
        let body =
            serde_json::json!({"user": user, "password": "long enough pw", "device": device});
        let (status, created) = call(
            app,
            "POST",
            "/api/accounts",
            &json_headers(),
            &body.to_string(),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created["token"].as_str().unwrap().to_string()
    }

    async fn sign_in(app: &Arc<App>, user: &str, password: &str, device: &str) -> Option<String> {
        let body = serde_json::json!({"user": user, "password": password, "device": device});
        let (status, signed_in) = call(
            app,
            "POST",
            "/api/accounts/tokens",
            &json_headers(),
            &body.to_string(),
            "192.0.2.1",
        )
        .await;
        (status == StatusCode::OK).then(|| signed_in["token"].as_str().unwrap().to_string())
    }

    /// A website session cookie, from a password or, with `token`, from a device token.
    async fn web_session(app: &Arc<App>, user: &str, token: Option<&str>) -> String {
        let mut request = Request::builder()
            .method("POST")
            .uri("/auth/session")
            .header("x-ankiquest-csrf", "1");
        let body = match token {
            Some(token) => {
                request = request.header("authorization", format!("Bearer {token}"));
                String::new()
            }
            None => {
                request = request.header("content-type", "application/json");
                serde_json::json!({"user": user, "password": "long enough pw"}).to_string()
            }
        };
        let response = crate::router(app.clone())
            .layer(MockConnectInfo(
                "192.0.2.1:40000".parse::<SocketAddr>().unwrap(),
            ))
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    fn with_token(token: &str) -> [(&'static str, String); 2] {
        [
            ("authorization", format!("Bearer {token}")),
            ("content-type", "application/json".into()),
        ]
    }

    fn with_cookie(cookie: &str) -> [(&'static str, String); 3] {
        [
            ("cookie", cookie.to_string()),
            ("x-ankiquest-csrf", "1".into()),
            ("content-type", "application/json".into()),
        ]
    }

    async fn post(
        app: &Arc<App>,
        path: &str,
        headers: &[(&'static str, String)],
        body: serde_json::Value,
        ip: &str,
    ) -> (StatusCode, serde_json::Value) {
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        call(app, "POST", path, &headers, &body.to_string(), ip).await
    }

    async fn list(
        app: &Arc<App>,
        user: &str,
        headers: &[(&'static str, String)],
    ) -> serde_json::Value {
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let (status, devices) = call(
            app,
            "GET",
            &format!("/api/devices/{user}"),
            &headers,
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{devices}");
        devices
    }

    async fn web_works(app: &Arc<App>, user: &str, cookie: &str) -> bool {
        call(
            app,
            "GET",
            &format!("/api/activity/{user}"),
            &[("cookie", cookie)],
            "",
            "192.0.2.1",
        )
        .await
        .0 == StatusCode::OK
    }

    #[tokio::test]
    async fn a_password_changes_with_the_current_one_and_keeps_devices_unless_asked() {
        let (app, path) = fixture(true);
        let phone = sign_up(&app, "ana", "AnkiDroid (Pixel)").await;
        let laptop = sign_in(&app, "ana", "long enough pw", "Anki desktop (Linux)")
            .await
            .unwrap();
        let browser = web_session(&app, "ana", None).await;
        let bo = sign_up(&app, "bea", "Phone").await;
        let change = |current: &str, password: &str, others: bool| serde_json::json!({"action": "password", "current": current, "password": password, "sign_out_others": others});

        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &[("content-type", "application/json".into())],
            change("long enough pw", "a new long password", false),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "signed out");
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&bo),
            change("long enough pw", "a new long password", false),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "another player");
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&phone),
            change("wrong password", "a new long password", false),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "wrong current password");
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&phone),
            serde_json::json!({"action": "password", "password": "a new long password"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "the current password is needed"
        );
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&phone),
            change("long enough pw", "too short", false),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            sign_in(&app, "ana", "long enough pw", "Check")
                .await
                .is_some()
        );

        let (status, methods) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&phone),
            change("long enough pw", "a new long password", false),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{methods}");
        assert_eq!(methods["password"], true);
        assert!(
            sign_in(&app, "ana", "long enough pw", "Old")
                .await
                .is_none()
        );
        assert!(
            sign_in(&app, "ana", "a new long password", "New")
                .await
                .is_some()
        );
        for token in [&phone, &laptop] {
            assert_eq!(app.accounts.token_owner(token).as_deref(), Some("ana"));
        }
        assert!(
            web_works(&app, "ana", &browser).await,
            "no one is signed out by default"
        );

        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&phone),
            change("a new long password", "a third long password", true),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(app.accounts.token_owner(&phone).as_deref(), Some("ana"));
        assert!(app.accounts.token_owner(&laptop).is_none());
        assert!(!web_works(&app, "ana", &browser).await);
        assert_eq!(
            list(&app, "ana", &with_token(&phone)).await["devices"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            app.accounts.token_owner(&bo).as_deref(),
            Some("bea"),
            "other players keep their devices"
        );
        let reloaded = Directory::load(&app.store.lock().unwrap().conn).unwrap();
        assert!(reloaded.token_owner(&laptop).is_none());
        assert_eq!(reloaded.token_owner(&phone).as_deref(), Some("ana"));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn wrong_current_passwords_are_throttled_like_sign_in() {
        let (app, path) = fixture(true);
        let token = sign_up(&app, "ana", "Phone").await;
        let client: IpAddr = "192.0.2.9".parse().unwrap();
        for _ in 1..crate::access::MAX_FAILURES {
            app.access.failure(client, now_ms());
        }
        let change = |current: &str| serde_json::json!({"action": "password", "current": current, "password": "a new long password"});
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&token),
            change("wrong password"),
            "192.0.2.9",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&token),
            change("long enough pw"),
            "192.0.2.9",
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(
            sign_in(&app, "ana", "long enough pw", "Check")
                .await
                .is_some(),
            "unchanged"
        );
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&token),
            change("long enough pw"),
            "192.0.2.10",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "only that address waits");
        cleanup(app, path);
    }

    #[test]
    fn account_label_wins() {
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "configured_tokens": "enabled",
            "users": {"alice": {"display": "Configured", "token": "alice-token"}}
        }));
        assert_eq!(app.display("alice"), "Configured");
        app.accounts.insert("alice", "Updated");
        assert_eq!(app.display("alice"), "Updated");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn display_name_follows_account() {
        let (app, path) = fixture(true);
        let ana = sign_up(&app, "ana", "Phone").await;
        let bea = sign_up(&app, "bea", "Desktop").await;
        let url = "/api/display-name/ana";
        let addr = "192.0.2.1";
        let name = serde_json::json!({"display": "  Ana María  "});
        let (status, _) = post(&app, url, &[], name.clone(), addr).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = post(
            &app,
            "/api/display-name/alice",
            &with_token("alice-token"),
            name.clone(),
            addr,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = post(&app, url, &with_token(&bea), name.clone(), addr).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let cookie = web_session(&app, "ana", None).await;
        let (status, _) = call(
            &app,
            "POST",
            url,
            &[("cookie", &cookie), ("content-type", "application/json")],
            &name.to_string(),
            addr,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        for invalid in [
            serde_json::json!({"display": "x".repeat(41)}),
            serde_json::json!({"display": "A\nB"}),
            serde_json::json!({"user": "bea", "display": "Ana"}),
        ] {
            let (status, _) = post(&app, url, &with_token(&ana), invalid, addr).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        crate::test_support::with_reviews(&app, "ana", 5);
        assert_eq!(app.standing("ana").unwrap().display, "ana");
        assert_eq!(app.cached_profile("ana").unwrap().display, "ana");
        let (status, result) = post(&app, url, &with_cookie(&cookie), name, addr).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["display"], "Ana María");
        assert_eq!(app.standing("ana").unwrap().display, "Ana María");
        assert_eq!(app.cached_profile("ana").unwrap().display, "Ana María");
        let directory = Directory::load(&app.store.lock().unwrap().conn).unwrap();
        assert_eq!(directory.account("ana").unwrap().display, "Ana María");
        let blank = serde_json::json!({"display": " "});
        let (status, _) = post(&app, url, &with_token(&ana), blank, addr).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(app.display("ana"), "ana");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn rename_keeps_devices_and_data() {
        let (app, path) = fixture(true);
        let token = sign_up(&app, "ana", "Phone").await;
        let desktop = sign_in(&app, "ana", "long enough pw", "Desktop")
            .await
            .unwrap();
        let other = sign_up(&app, "bea", "Tablet").await;
        let cookie = web_session(&app, "ana", None).await;
        let url = "/api/username/ana";
        let ip = "192.0.2.1";
        let body = serde_json::json!({"user":"zoe", "password":"long enough pw"});
        for (who, change, expected) in [
            (&other, body.clone(), StatusCode::UNAUTHORIZED),
            (
                &token,
                serde_json::json!({"user":"zoe","password":"wrong"}),
                StatusCode::FORBIDDEN,
            ),
            (
                &token,
                serde_json::json!({"user":"admin","password":"long enough pw"}),
                StatusCode::BAD_REQUEST,
            ),
            (
                &token,
                serde_json::json!({"user":"bea","password":"long enough pw"}),
                StatusCode::CONFLICT,
            ),
            (
                &token,
                serde_json::json!({"user":"alice","password":"long enough pw"}),
                StatusCode::CONFLICT,
            ),
        ] {
            assert_eq!(
                post(&app, url, &with_token(who), change, ip).await.0,
                expected
            );
        }
        let (status, _) = call(
            &app,
            "POST",
            url,
            &[("cookie", &cookie)],
            &body.to_string(),
            ip,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        app.store
            .lock()
            .unwrap()
            .conn
            .execute_batch(
                "insert into friendships values ('ana','bea','ana',1,1);
             insert into seen values ('bea','conquest:ana:12'), ('bea','friend-nudge:2:ana');
             insert into notifications (recipient,sender,title,body,day,created_at,kind)
             values ('bea','ana','ana','@ana /conquered/ana/12 banana',1,1,'conquest');",
            )
            .unwrap();
        // An unfinished anonymous request must not hold up the rename. Poll it first.
        let waiting = axum::Router::new()
            .route(
                "/api/accounts",
                axum::routing::post(std::future::pending::<()>),
            )
            .layer(axum::middleware::from_fn_with_state(
                app.clone(),
                crate::access::gate,
            ))
            .oneshot(Request::post("/api/accounts").body(Body::empty()).unwrap());
        let auth = with_token(&token);
        let (status, saved) = tokio::select! {
            biased;
            _ = waiting => panic!("the pending request unexpectedly completed"),
            result = post(&app, url, &auth, body, ip) => result,
        };
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["user"], "zoe");
        assert_eq!(app.display("zoe"), "zoe");
        for device in [token.clone(), desktop] {
            assert_eq!(app.accounts.token_owner(&device).as_deref(), Some("zoe"));
        }
        let (_, status) = call(&app, "GET", "/auth/status", &[("cookie", &cookie)], "", ip).await;
        assert_eq!(status["member"]["user"], "zoe");
        let change = serde_json::json!({"user":"amy","password":"long enough pw"});
        assert_eq!(
            post(&app, "/api/username/zoe", &with_token(&token), change, ip)
                .await
                .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        {
            let conn = &app.store.lock().unwrap().conn;
            assert!(!crate::privacy::mentioned(conn, "ana").unwrap());
            assert!(!create(conn, "ana", "Ana", "", 0).unwrap());
            assert!(
                conn.prepare(
                    "select 1 from friendships where a='bea' and b='zoe' and requested_by='zoe'"
                )
                .unwrap()
                .exists([])
                .unwrap()
            );
            assert!(conn.prepare("select 1 from notifications where sender='zoe' and title='zoe' and body='@zoe /conquered/zoe/12 banana'").unwrap().exists([]).unwrap());
            assert_eq!(conn.query_row("select count(*) from seen where key in ('conquest:zoe:12','friend-nudge:2:zoe')", [], |r| r.get::<_,i64>(0)).unwrap(), 2);
            let download = crate::privacy::export(conn, "zoe").unwrap();
            assert!(download["username_changes"][0]["changed_at"].is_number());
            crate::privacy::forget(conn, "zoe").unwrap();
            assert!(!crate::privacy::mentioned(conn, "zoe").unwrap());
            assert!(!create(conn, "ana", "Ana", "", 0).unwrap());
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn username_cooldown_and_reservation_survive_another_rename() {
        let start = crate::test_support::STUDY_TIME;
        let clock = crate::test_support::FixedClock::at(start);
        let (app, path) = fixture(true);
        let token = sign_up(&app, "ana", "Phone").await;
        let headers = with_token(&token);
        let ip = "192.0.2.1";
        let display = serde_json::json!({"display": "Ana María"});
        assert_eq!(
            post(&app, "/api/display-name/ana", &headers, display, ip)
                .await
                .0,
            StatusCode::OK
        );
        let change = |user: &str| serde_json::json!({"user": user, "password": "long enough pw"});
        let (status, renamed) = post(&app, "/api/username/ana", &headers, change("zoe"), ip).await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["display"], "Ana María");

        clock.set(start + 30 * DAY_MS - 1);
        assert_eq!(
            post(&app, "/api/username/zoe", &headers, change("amy"), ip)
                .await
                .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        clock.set(start + 30 * DAY_MS);
        let (status, renamed) = post(&app, "/api/username/zoe", &headers, change("amy"), ip).await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["display"], "Ana María");
        assert_eq!(app.display("amy"), "Ana María");
        assert_eq!(app.accounts.token_owner(&token).as_deref(), Some("amy"));

        {
            let conn = &app.store.lock().unwrap().conn;
            for old in ["ana", "zoe"] {
                assert!(!crate::privacy::mentioned(conn, old).unwrap());
                assert!(!create(conn, old, old, "", now_ms()).unwrap());
            }
            crate::privacy::forget(conn, "amy").unwrap();
            assert!(!crate::privacy::mentioned(conn, "amy").unwrap());
            for old in ["ana", "zoe"] {
                assert!(!create(conn, old, old, "", now_ms()).unwrap());
            }
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn username_change_requires_fresh_provider_sign_in_on_that_device() {
        let start = crate::test_support::STUDY_TIME;
        let clock = crate::test_support::FixedClock::at(start);
        let (app, path) = fixture_with_github();
        create(&app.store.lock().unwrap().conn, "ana", "Ana", "", now_ms()).unwrap();
        app.accounts.insert("ana", "Ana");
        link_github(&app, "ana");
        let phone = app.issue_token("ana", "Phone").unwrap();
        let laptop = app.issue_token("ana", "Laptop").unwrap();
        let headers = with_token(&phone);
        let phone_hash = token_hash(&phone);
        let change = serde_json::json!({"user": "zoe"});
        let url = "/api/username/ana";
        let ip = "192.0.2.1";

        let (status, refused) = post(&app, url, &headers, change.clone(), ip).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(refused["reauth"], true);
        assert!(app.access.reauthenticate_token(&phone_hash, "ana", start));
        clock.set(start + crate::access::REAUTH_MS);
        assert!(
            app.access
                .reauthenticate_token(&token_hash(&laptop), "ana", now_ms())
        );
        let (status, refused) = post(&app, url, &headers, change.clone(), ip).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "only the laptop is fresh");
        assert_eq!(refused["reauth"], true);
        assert!(
            app.access
                .reauthenticate_token(&phone_hash, "ana", now_ms())
        );
        let (status, renamed) = post(&app, url, &headers, change, ip).await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(app.accounts.token_owner(&phone).as_deref(), Some("zoe"));
        assert_eq!(app.accounts.token_owner(&laptop).as_deref(), Some("zoe"));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn devices_show_when_their_token_was_last_used_saved_at_most_hourly() {
        let (app, path) = fixture(true);
        let phone = sign_up(&app, "ana", "Phone").await;
        let laptop = app.issue_token("ana", "Laptop").unwrap();
        let (phone_hash, laptop_hash) = (token_hash(&phone), token_hash(&laptop));
        let saved = |hash: &str| -> Option<i64> {
            app.store
                .lock()
                .unwrap()
                .conn
                .query_row(
                    "select last_used_at from account_token_uses where token_hash = ?1",
                    [hash],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
        };
        let save = || {
            app.accounts
                .save_uses(&app.store.lock().unwrap().conn)
                .unwrap()
        };
        save();
        assert_eq!(saved(&laptop_hash), None, "never used");
        let listed = list(&app, "ana", &with_token(&phone)).await;
        let used = listed["devices"][0]["last_used_at"].as_i64().unwrap();
        assert!(used > now_ms() - 60_000, "{listed}");
        assert!(app.accounts.token_users().contains("ana"));
        assert_eq!(
            listed["devices"][1]["last_used_at"],
            serde_json::Value::Null
        );
        save();
        assert_eq!(saved(&phone_hash), Some(used));
        app.accounts.used(phone_hash.clone(), used + HOUR_MS - 1);
        save();
        assert_eq!(saved(&phone_hash), Some(used), "not again within the hour");
        app.accounts.used(phone_hash.clone(), used + HOUR_MS);
        save();
        assert_eq!(saved(&phone_hash), Some(used + HOUR_MS));

        let reloaded = Directory::load(&app.store.lock().unwrap().conn).unwrap();
        assert_eq!(
            reloaded.last_used(&phone_hash),
            Some(used + HOUR_MS),
            "it survives a restart"
        );
        let (status, _) = post(
            &app,
            "/api/devices/ana",
            &with_token(&laptop),
            serde_json::json!({"action": "sign_out_others"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        save();
        assert_eq!(
            saved(&phone_hash),
            None,
            "a signed-out token's time goes with it"
        );
        assert!(saved(&laptop_hash).is_some());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn idle_sign_out_respects_a_new_use_not_yet_saved() {
        let (app, path) = crate::test_support::app_with(serde_json::json!({
            "registration": true,
            "device_idle_days": 1,
        }));
        sign_up(&app, "ana", "Phone").await;
        let tablet = app.issue_token("ana", "Tablet").unwrap();
        let start = now_ms();
        let hash = token_hash(&tablet);
        app.accounts.used(hash.clone(), start);

        {
            let store = app.store.lock().unwrap();
            app.accounts.save_uses(&store.conn).unwrap();
            // The token is used again after the worker saves use times,
            // but before it checks whether devices are idle.
            let now = start + 2 * DAY_MS;
            app.accounts.used(hash.clone(), now);
            sign_out_idle(&app, &store.conn, now).unwrap();
            assert!(app.accounts.hash_owner(&hash).is_some());
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn devices_unused_for_the_configured_days_are_signed_out() {
        for days in [180, 0] {
            let (app, path) = crate::test_support::app_with(serde_json::json!({
                "registration": true,
                "device_idle_days": days,
            }));
            let phone = sign_up(&app, "ana", "Phone").await;
            let tablet = app.issue_token("ana", "Tablet").unwrap();
            let start = now_ms();
            let limit = 180 * DAY_MS;
            // The phone is used for the last time a day after the tablet's sign-in.
            app.accounts.used(token_hash(&phone), start + DAY_MS);
            let sign_out = |now| {
                let store = app.store.lock().unwrap();
                app.accounts.save_uses(&store.conn).unwrap();
                sign_out_idle(&app, &store.conn, now).unwrap();
            };
            let signed_in = |token: &str| app.accounts.hash_owner(&token_hash(token)).is_some();

            sign_out(start + limit - HOUR_MS);
            assert!(signed_in(&phone) && signed_in(&tablet), "{days}");
            sign_out(start + limit + HOUR_MS);
            assert!(signed_in(&phone), "{days}: used since");
            assert_eq!(signed_in(&tablet), days == 0, "{days}: never used");
            sign_out(start + limit + DAY_MS + HOUR_MS);
            assert_eq!(signed_in(&phone), days == 0, "{days}");
            let saved = Directory::load(&app.store.lock().unwrap().conn).unwrap();
            assert_eq!(
                saved.hash_owner(&token_hash(&phone)).is_some(),
                days == 0,
                "{days}: after a restart"
            );
            cleanup(app, path);
        }
    }

    #[tokio::test]
    async fn a_provider_account_signs_in_again_before_its_first_password() {
        let (app, path) = fixture_with_github();
        create(&app.store.lock().unwrap().conn, "ana", "Ana", "", now_ms()).unwrap();
        app.accounts.insert("ana", "Ana");
        link_github(&app, "ana");
        let token = app.issue_token("ana", "Phone").unwrap();
        assert_eq!(methods(&app, "ana", &token).await["sign_in"], "provider");
        assert!(
            sign_in(&app, "ana", "a new long password", "Check")
                .await
                .is_none()
        );
        let first = serde_json::json!({"action": "password", "password": "a new long password"});
        let (status, refused) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&token),
            first.clone(),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a device token alone cannot");
        assert_eq!(refused["reauth"], true);
        let browser = web_session(&app, "ana", Some(&token)).await;
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_cookie(&browser),
            first.clone(),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "nor its web view");
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, browser.parse().unwrap());
        assert!(app.access.reauthenticate(&headers, "ana", now_ms()));
        let (status, methods) = post(
            &app,
            "/api/sign-in/ana",
            &with_cookie(&browser),
            first,
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{methods}");
        assert_eq!(methods["password"], true);
        assert!(
            sign_in(&app, "ana", "a new long password", "Laptop")
                .await
                .is_some()
        );
        let (status, _) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&token),
            serde_json::json!({"action": "password", "password": "a third long password"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "now the current one is needed"
        );
        cleanup(app, path);
    }

    /// [`fixture`] with registration, Alice's display name and GitHub offered.
    fn fixture_with_github() -> (Arc<App>, PathBuf) {
        crate::test_support::app_with(serde_json::json!({
            "registration": true,
            "configured_tokens": "enabled",
            "users": {"alice": {"display": "Alice A.", "token": "alice-token"}},
            "oauth": {"github": {"client_id": "github-app", "client_secret": "github-secret"}}
        }))
    }

    fn link_github(app: &App, user: &str) {
        app.store
            .lock()
            .unwrap()
            .conn
            .execute(
                "insert into sign_in_links (provider, subject, user, created_at) values ('github', ?1, ?1, 0)",
                [user],
            )
            .unwrap();
    }

    /// `GET /api/sign-in/{user}` with `token`.
    async fn methods(app: &Arc<App>, user: &str, token: &str) -> serde_json::Value {
        let bearer = format!("Bearer {token}");
        let (status, methods) = call(
            app,
            "GET",
            &format!("/api/sign-in/{user}"),
            &[("authorization", bearer.as_str())],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{methods}");
        methods
    }

    #[tokio::test]
    async fn a_configured_player_sets_a_password_and_keeps_their_token() {
        let (app, path) = fixture_with_github();
        let before = methods(&app, "alice", "alice-token").await;
        assert_eq!(before["sign_in"], "token_only");
        assert_eq!(before["account"], false);

        // The first password needs no current one and no provider: the token is all she has.
        let first = serde_json::json!({"action": "password", "password": "a new long password"});
        let (status, after) = post(
            &app,
            "/api/sign-in/alice",
            &with_token("alice-token"),
            first.clone(),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after["account"], true);
        assert_eq!(after["password"], true);
        assert_eq!(after["sign_in"], "password");
        assert!(
            sign_in(&app, "alice", "a new long password", "Laptop")
                .await
                .is_some()
        );
        assert_eq!(
            app.visibility(&app.store.lock().unwrap().conn, "alice")
                .unwrap(),
            Visibility::Public,
            "her profile stays public as a configured player's was"
        );
        let listed = list(&app, "alice", &with_token("alice-token")).await;
        assert_eq!(listed["devices"][0]["name"], ADOPTED_DEVICE, "{listed}");
        assert_eq!(listed["devices"][0]["current"], true);
        let (status, _) = post(
            &app,
            "/api/sign-in/alice",
            &with_token("alice-token"),
            first,
            "192.0.2.1",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "now the current one is needed"
        );

        // Without her in the configuration, her token, name and display name still work.
        let config = serde_json::from_value(serde_json::json!({"registration": true})).unwrap();
        let later = Arc::new(crate::test_support::app_from(
            crate::store::Store::open(&path).unwrap(),
            config,
        ));
        assert_eq!(
            methods(&later, "alice", "alice-token").await["sign_in"],
            "password"
        );
        assert_eq!(later.display("alice"), "Alice A.");
        drop(later);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn an_account_with_only_a_token_sets_a_first_password_with_it() {
        let (app, path) = fixture_with_github();
        create(&app.store.lock().unwrap().conn, "ana", "Ana", "", now_ms()).unwrap();
        app.accounts.insert("ana", "Ana");
        let token = app.issue_token("ana", ADOPTED_DEVICE).unwrap();
        assert_eq!(methods(&app, "ana", &token).await["sign_in"], "token_only");
        let (status, after) = post(
            &app,
            "/api/sign-in/ana",
            &with_token(&token),
            serde_json::json!({"action": "password", "password": "a new long password"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after["sign_in"], "password");
        assert!(
            sign_in(&app, "ana", "a new long password", "Laptop")
                .await
                .is_some()
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn sign_in_methods_say_when_a_linked_provider_is_no_longer_offered() {
        let (app, path) = fixture(true);
        create(&app.store.lock().unwrap().conn, "ana", "Ana", "", now_ms()).unwrap();
        app.accounts.insert("ana", "Ana");
        let token = app.issue_token("ana", ADOPTED_DEVICE).unwrap();
        let bearer = format!("Bearer {token}");
        let methods = |app: Arc<App>| {
            let bearer = bearer.clone();
            async move {
                call(
                    &app,
                    "GET",
                    "/api/sign-in/ana",
                    &[("authorization", bearer.as_str())],
                    "",
                    "192.0.2.1",
                )
                .await
            }
        };
        let (status, never) = methods(app.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(never["password"], false);
        assert_eq!(
            never["linked_unavailable"], false,
            "an account moved over from the configuration never linked one"
        );
        app.store
            .lock()
            .unwrap()
            .conn
            .execute(
                "insert into sign_in_links (provider, subject, user, created_at) values ('github', '1', 'ana', 0)",
                [],
            )
            .unwrap();
        let (_, gone) = methods(app.clone()).await;
        assert_eq!(gone["providers"], serde_json::json!([]));
        assert_eq!(gone["linked_unavailable"], true);
        assert_eq!(
            gone["sign_in"], "token_only",
            "a provider the server no longer offers cannot sign in"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn devices_are_listed_and_signed_out_one_by_one_or_all_but_this_one() {
        let (app, path) = fixture(true);
        let phone = sign_up(&app, "ana", "AnkiDroid (Pixel)").await;
        let laptop = sign_in(&app, "ana", "long enough pw", "Anki desktop (Linux)")
            .await
            .unwrap();
        let phone_web = web_session(&app, "ana", Some(&phone)).await;
        let browser = web_session(&app, "ana", None).await;
        let bo = sign_up(&app, "bea", "Phone").await;
        let bo_web = web_session(&app, "bea", None).await;

        let (status, _) = call(&app, "GET", "/api/devices/ana", &[], "", "192.0.2.1").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = post(
            &app,
            "/api/devices/ana",
            &with_token(&bo),
            serde_json::json!({"action": "sign_out_others"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "another player");
        let (status, _) = call(
            &app,
            "POST",
            "/api/devices/ana",
            &[("cookie", &browser), ("content-type", "application/json")],
            r#"{"action":"sign_out_others"}"#,
            "192.0.2.1",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "cookie changes need the site header"
        );

        let listed = list(&app, "ana", &with_token(&phone)).await;
        let devices = listed["devices"].as_array().unwrap();
        assert_eq!(
            devices.len(),
            3,
            "the phone's web view is the phone: {listed}"
        );
        assert_eq!(devices[0]["name"], "AnkiDroid (Pixel)");
        assert_eq!(devices[0]["current"], true);
        assert_eq!(devices[0]["kind"], "app");
        assert!(devices[1..].iter().all(|device| device["current"] == false));
        let web = devices
            .iter()
            .find(|device| device["kind"] == "web")
            .unwrap();
        assert_eq!(web["name"], serde_json::Value::Null);
        let text = listed.to_string();
        for secret in [
            &phone,
            &laptop,
            &browser[browser.find('=').unwrap() + 1..].to_string(),
        ] {
            assert!(!text.contains(secret.as_str()), "no secrets in the list");
        }
        assert!(
            !text.contains(&token_hash(&phone)),
            "nor whole token digests"
        );
        assert_eq!(
            list(&app, "ana", &with_cookie(&phone_web)).await["devices"][0]["name"],
            "AnkiDroid (Pixel)",
            "the web view counts as its app"
        );
        let laptop_id = devices
            .iter()
            .find(|d| d["name"] == "Anki desktop (Linux)")
            .unwrap()["id"]
            .clone();

        let bo_id = list(&app, "bea", &with_token(&bo)).await["devices"][0]["id"].clone();
        let (status, _) = post(
            &app,
            "/api/devices/ana",
            &with_token(&phone),
            serde_json::json!({"action": "sign_out", "id": bo_id}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "another player's device");
        assert_eq!(app.accounts.token_owner(&bo).as_deref(), Some("bea"));

        let (status, after) = post(
            &app,
            "/api/devices/ana",
            &with_token(&phone),
            serde_json::json!({"action": "sign_out", "id": laptop_id}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(after["devices"].as_array().unwrap().len(), 2);
        assert!(app.accounts.token_owner(&laptop).is_none());
        let (status, _) = post(
            &app,
            "/api/devices/ana",
            &with_token(&phone),
            serde_json::json!({"action": "sign_out", "id": laptop_id}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = post(
            &app,
            "/api/devices/ana",
            &with_token(&phone),
            serde_json::json!({"action": "sign_out"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = post(
            &app,
            "/api/devices/ana",
            &with_cookie(&browser),
            serde_json::json!({"action": "sign_out", "id": web["id"]}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "a browser can sign itself out");
        assert!(!web_works(&app, "ana", &browser).await);

        let browser = web_session(&app, "ana", None).await;
        let (status, after) = post(
            &app,
            "/api/devices/ana",
            &with_cookie(&browser),
            serde_json::json!({"action": "sign_out_others"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(after["devices"].as_array().unwrap().len(), 1);
        assert_eq!(after["devices"][0]["kind"], "web");
        assert_eq!(after["devices"][0]["current"], true);
        assert!(web_works(&app, "ana", &browser).await);
        assert!(app.accounts.token_owner(&phone).is_none());
        assert!(
            !web_works(&app, "ana", &phone_web).await,
            "the phone's web view went with its token"
        );
        assert_eq!(app.accounts.token_owner(&bo).as_deref(), Some("bea"));
        assert!(
            web_works(&app, "bea", &bo_web).await,
            "other players stay signed in"
        );
        cleanup(app, path);
    }

    #[tokio::test]
    async fn signing_a_token_out_ends_the_web_view_it_opened() {
        let (app, path) = fixture(true);
        let phone = sign_up(&app, "ana", "Phone").await;
        let phone_web = web_session(&app, "ana", Some(&phone)).await;
        let browser = web_session(&app, "ana", None).await;
        assert!(web_works(&app, "ana", &phone_web).await);
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/accounts/tokens",
            &[("authorization", &format!("Bearer {phone}"))],
            "",
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!web_works(&app, "ana", &phone_web).await);
        assert!(web_works(&app, "ana", &browser).await);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn configured_players_see_and_end_their_browser_sessions() {
        let (app, path) = fixture(true);
        let first = web_session(&app, "alice", Some("alice-token")).await;
        let listed = list(&app, "alice", &with_token("alice-token")).await;
        assert_eq!(listed["devices"].as_array().unwrap().len(), 1, "{listed}");
        let (status, _) = post(
            &app,
            "/api/devices/alice",
            &with_token("alice-token"),
            serde_json::json!({"action": "sign_out_others"}),
            "192.0.2.1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!web_works(&app, "alice", &first).await);
        assert_eq!(
            call(
                &app,
                "GET",
                "/api/activity/alice",
                &[("authorization", "Bearer alice-token")],
                "",
                "192.0.2.1"
            )
            .await
            .0,
            StatusCode::OK,
            "the configured token keeps working"
        );
        cleanup(app, path);
    }
}
