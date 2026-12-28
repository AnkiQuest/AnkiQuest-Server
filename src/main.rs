/// A file built from `web/` and `static/` by build.rs.
macro_rules! web {
    ($name:literal) => {
        include_str!(concat!(env!("OUT_DIR"), "/web/", $name))
    };
}

#[macro_use]
mod admin;
mod access;
mod accounts;
mod aki;
#[cfg(test)]
mod api_examples;
mod app;
mod avatars;
mod boards;
mod capabilities;
mod cards;
mod challenges;
mod cli;
mod companions;
mod competition;
mod config;
mod conquests;
mod countdowns;
mod crash_reports;
mod crash_signature;
#[cfg(test)]
mod day_verdicts;
mod deck_copies;
mod decks;
mod delete_account;
mod dev;
mod donation_store;
mod donations;
mod feedback;
mod freezes;
mod friend_nudges;
mod game;
mod goals;
mod i18n;
mod inbox;
mod messages;
mod migrations;
mod notifications;
mod oauth;
mod observations;
mod packs;
mod privacy;
mod recap;
mod reciprocity;
mod reminders;
mod reports;
mod robots;
mod shares;
mod social;
mod store;
mod study;
#[cfg(test)]
mod study_time;
mod subscriptions;
mod synced_settings;
mod terms;
#[cfg(test)]
mod test_support;
mod two_factor;
mod web_util;
mod weekly_challenges;
mod wins;
mod worker;

use app::{App, load_player, now_ms};
use axum::Router;
use axum::extract::Path as UrlPath;
use axum::http::{Method, StatusCode, header};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use cli::parse_args;
use config::Config;
use game::Periods;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use store::{Error, Store};
use web_util::store_error;

/// What the log calls a request no route matches, whose path can be any text.
const UNMATCHED_ROUTE: &str = "unmatched route";
/// What the log calls a method HTTP does not define, which can be any text too.
const OTHER_METHOD: &str = "other method";

/// One log line for every request the server refuses or fails: a 4xx answer is a warning,
/// a 5xx an error, with the method and the route's pattern but never the path or the query,
/// which carry invitation codes, share tokens and sign-in secrets. What succeeded stays
/// silent, so the log shows what to look at: input the server rejected, store and invariant
/// failures, and bugs that answered 500. Tests keep the lines on their own thread, because
/// the suite shares one pending-entry buffer its rejections would otherwise fill.
async fn log_rejections(
    method: Method,
    matched: Option<axum::extract::MatchedPath>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let response = next.run(request).await;
    let route = matched.as_ref().map(axum::extract::MatchedPath::as_str);
    if let Some((level, message)) = rejection_line(&method, route, response.status().as_u16()) {
        #[cfg(not(test))]
        match level {
            "error" => log_error!("{message}"),
            _ => log_warning!("{message}"),
        }
        #[cfg(test)]
        rejection_log_tests::keep(level, message);
    }
    response
}

/// The level and line one answer records, or none when it served. The line holds
/// no text the client chose: it names a standard method and the pattern of the matched route.
fn rejection_line(
    method: &Method,
    route: Option<&str>,
    status: u16,
) -> Option<(&'static str, String)> {
    if status < 400 {
        return None;
    }
    let level = if status >= 500 { "error" } else { "warning" };
    let method = match *method {
        Method::GET
        | Method::HEAD
        | Method::POST
        | Method::PUT
        | Method::PATCH
        | Method::DELETE
        | Method::OPTIONS
        | Method::CONNECT
        | Method::TRACE => method.as_str(),
        _ => OTHER_METHOD,
    };
    let route = route.unwrap_or(UNMATCHED_ROUTE);
    Some((level, format!("{method} {route} answered {status}")))
}

async fn index() -> Html<&'static str> {
    Html(web!("index.html"))
}

async fn community_page() -> Html<&'static str> {
    Html(web!("community.html"))
}

async fn personal_page() -> Html<&'static str> {
    Html(web!("personal.html"))
}

/// The dashboard is one page; `/day`, `/month` and the rest pick a leaderboard period.
async fn period_page(UrlPath(period): UrlPath<String>) -> Result<Html<&'static str>, StatusCode> {
    if Periods::NAMES.contains(&period.as_str()) {
        Ok(index().await)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn manifest() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        include_str!("../static/manifest.webmanifest"),
    )
}

async fn icon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        include_str!("../static/icon.svg"),
    )
}

/// The listening socket systemd passes when a `.socket` unit starts the server.
/// The port then belongs to the socket unit, so the service's own address
/// rules can shut it out of loopback without refusing nginx.
#[cfg(unix)]
fn inherited_listener() -> Option<std::net::TcpListener> {
    use std::os::fd::FromRawFd;
    let pid: u32 = std::env::var("LISTEN_PID").ok()?.parse().ok()?;
    if pid != std::process::id() || std::env::var("LISTEN_FDS").ok()? != "1" {
        return None;
    }
    // SAFETY: systemd passes exactly one descriptor, at 3, and nothing else here owns it.
    Some(unsafe { std::net::TcpListener::from_raw_fd(3) })
}

#[cfg(not(unix))]
fn inherited_listener() -> Option<std::net::TcpListener> {
    None
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    // ureq comes without a bundled rustls provider (Cargo.toml); make ring the default.
    #[expect(
        deprecated,
        reason = "ring lacks post-quantum support but is the provider supported by our Nix build"
    )]
    let provider = rustls::crypto::ring::default_provider();
    provider
        .install_default()
        .expect("the rustls ring provider is installed only here, once");
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("donation-store") {
        return donation_store::run(&args[1..]).await;
    }
    let admin_at = args.iter().position(|a| a == "admin").filter(|&i| i <= 1);
    let given = match admin_at {
        Some(at) => args[..at].first().cloned(),
        None => parse_args(&args)?,
    };
    let path = given
        .or_else(|| std::env::var("ANKIQUEST_CONFIG").ok())
        .unwrap_or_else(|| "ankiquest.json".into());
    let mut config = Config::read(&path)?;

    if let Some(at) = admin_at {
        let command = match &args[at + 1..] {
            [] => None,
            [help] if matches!(help.as_str(), "help" | "--help" | "-h") => None,
            rest => Some(admin::parse(rest)),
        };
        let output = match command {
            None => Ok(format!("{}\n", admin::USAGE)),
            Some(Ok(admin::Command::AdoptPlayers)) => config.load_tokens().and_then(|()| {
                let players: Vec<admin::Configured> = config
                    .adoptable()
                    .map(|(user, display, token)| admin::Configured {
                        user: user.to_string(),
                        display: display.map(str::to_string),
                        token: Some(token.to_string()),
                    })
                    .collect();
                admin::adopt(&config.state_dir, &players, now_ms())
            }),
            Some(Ok(admin::Command::SignIns)) => admin::sign_ins(
                &config.state_dir,
                &config.token_players(),
                &config.oauth.named(),
            ),
            Some(Ok(command)) if command.is_about_people() => {
                let backups = admin::backup_dir(&config.state_dir);
                admin::people(
                    &admin::Setup {
                        state_dir: &config.state_dir,
                        backups: &backups,
                        configured: config.users.keys().cloned().collect(),
                        sync_base: config.sync_base.as_deref(),
                    },
                    command,
                    now_ms(),
                )
            }
            Some(command) => {
                command.and_then(|c| admin::run(&config.state_dir, config.settings(), c, now_ms()))
            }
        };
        match output {
            Ok(output) => print!("{output}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
        return Ok(());
    }

    game::set_review_weighting(config.review_weighting);

    config.check()?;
    config.refuse_configured_tokens()?;

    config.oauth.load_secrets(config.public_url.as_deref())?;
    if let Some(settings) = &mut config.report_email {
        settings.load()?;
    }
    let access = access::Access::from_config(&config)?;
    let store = Store::open(&config.state_dir)?;
    donations::recover(&store.conn, &config.state_dir)?;
    game::set_streak_rule(admin::streak_rule(
        &store.conn,
        config.settings().effective(&store.conn)?.streak_minutes,
    )?);
    let accounts = accounts::Directory::load(&store.conn)?;
    let mut players = HashMap::new();
    for user in store.users()? {
        players.insert(user.clone(), load_player(&store, &user)?);
    }
    let week = config.week()?;
    let app = Arc::new(App {
        week,
        config,
        access,
        accounts,
        players: RwLock::new(players),
        standings: Default::default(),
        profiles: Default::default(),
        heartbeat: Default::default(),
        rank_weeks: Default::default(),
        crash_reports: Default::default(),
        donation_traffic: Default::default(),
        store: Mutex::new(store),
    });

    privacy::warn_about_unknown_players(&app);
    worker::spawn(app.clone());
    if app.config.donations {
        tokio::spawn(donations::drain(app.clone()));
    }

    let router = router(app.clone());

    let listener = match inherited_listener() {
        Some(listener) => {
            listener.set_nonblocking(true)?;
            tokio::net::TcpListener::from_std(listener)?
        }
        None => tokio::net::TcpListener::bind(&app.config.addr).await?,
    };
    println!("ankiquest listening on http://{}", listener.local_addr()?);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

fn router(app: Arc<App>) -> Router {
    let extra = if reports::ENABLED {
        reports::routes()
    } else {
        Router::new()
    };
    router_with(app, extra)
}

fn router_with(app: Arc<App>, extra: Router<Arc<App>>) -> Router {
    let routes = extra
        .merge(aki::routes())
        .merge(avatars::routes())
        .merge(packs::routes())
        .merge(friend_nudges::routes())
        .merge(shares::routes())
        .merge(wins::routes())
        .merge(goals::routes())
        .merge(conquests::routes())
        .merge(social::routes())
        .merge(privacy::routes())
        .merge(delete_account::routes())
        .merge(two_factor::routes())
        .merge(dev::routes())
        .merge(oauth::routes())
        .merge(competition::routes())
        .merge(challenges::routes())
        .merge(reminders::routes())
        .merge(decks::routes())
        .merge(subscriptions::routes())
        .merge(deck_copies::routes())
        .merge(freezes::routes())
        .merge(inbox::routes())
        .merge(messages::routes())
        .merge(study::routes())
        .merge(observations::routes())
        .merge(boards::routes())
        .merge(cards::routes())
        .merge(capabilities::routes())
        .merge(synced_settings::routes())
        .merge(crash_reports::routes())
        .route("/api/health", get(worker::health))
        .route("/", get(index))
        .route("/records", get(index))
        .route("/community", get(community_page))
        .route("/today", get(personal_page))
        .route("/history", get(personal_page))
        .route("/settings", get(personal_page))
        .route("/friends", get(personal_page))
        .route("/join/{code}", get(personal_page))
        .route("/{period}", get(period_page))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon.svg", get(icon))
        .route("/site.css", get(access::site_css))
        .route("/site.js", get(access::site_js))
        .route("/pages/{file}", get(access::page_asset))
        .route("/i18n.wasm", get(access::i18n_wasm))
        .route("/personal.css", get(access::personal_css))
        .route("/personal.js", get(access::personal_js))
        .route("/login", get(access::login))
        .route("/auth/status", get(access::status))
        .route(
            "/auth/session",
            post(access::session).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route("/auth/logout", post(access::logout))
        .route(
            "/api/accounts",
            post(accounts::signup).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/accounts/tokens",
            post(accounts::login)
                .delete(accounts::logout)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/display-name/{user}",
            post(accounts::change_display).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/devices/{user}",
            get(accounts::list_devices)
                .post(accounts::change_devices)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/username/{user}",
            post(accounts::change_username).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/companion/{user}",
            get(companions::get).post(companions::set),
        )
        .route(
            "/api/unlocks/{user}",
            get(companions::get_unlocks)
                .post(companions::add_unlock)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route("/api/language/{user}", get(i18n::get).post(i18n::set))
        .route(robots::PATH, get(robots::robots));
    // Donation routes exist only while the operator switched them on; otherwise they
    // answer 404 and the capability stays out of /api/capabilities.
    let routes = if app.config.donations {
        routes.merge(donations::routes())
    } else {
        routes
    };
    let routes = if app.config.terms {
        routes
            .merge(terms::routes())
            .layer(axum::middleware::from_fn_with_state(
                app.clone(),
                terms::gate,
            ))
    } else {
        routes
    };
    routes
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            reciprocity::mark,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            access::gate,
        ))
        .layer(axum::middleware::from_fn(log_rejections))
        .with_state(app)
}

#[cfg(test)]
mod rejection_log_tests {
    use super::{OTHER_METHOD, UNMATCHED_ROUTE, rejection_line};
    use axum::http::Method;

    #[test]
    fn refusals_answer_one_line() {
        assert!(
            rejection_line(&Method::GET, Some("/login"), 200).is_none(),
            "served pages stay silent"
        );
        assert!(
            rejection_line(&Method::GET, Some("/login"), 302).is_none(),
            "redirects stay silent"
        );
        let (level, line) = rejection_line(&Method::GET, Some("/api/decks/{user}"), 401).unwrap();
        assert_eq!(level, "warning");
        assert_eq!(line, "GET /api/decks/{user} answered 401");
        let (level, line) = rejection_line(&Method::POST, Some("/api/study/{user}"), 500).unwrap();
        assert_eq!(level, "error");
        assert_eq!(line, "POST /api/study/{user} answered 500");
    }

    thread_local! {
        /// What [`super::log_rejections`] would have recorded on this test's thread.
        static LINES: std::cell::RefCell<Vec<(&'static str, String)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(super) fn keep(level: &'static str, message: String) {
        LINES.with_borrow_mut(|lines| lines.push((level, message)));
    }

    /// The lines one request through the whole router records.
    async fn lines(method: &str, uri: &str) -> Vec<(&'static str, String)> {
        let (app, path) = crate::test_support::fixture();
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        LINES.take();
        crate::test_support::route(&app, request).await;
        crate::test_support::cleanup(app, path);
        LINES.take()
    }

    #[tokio::test]
    async fn a_path_parameter_is_logged_as_its_pattern() {
        for (uri, line) in [
            (
                "/w/synthetic-value?q=synthetic-value",
                "GET /w/{token} answered 404",
            ),
            (
                "/api/decks/synthetic-value",
                "GET /api/decks/{user} answered 401",
            ),
            ("/synthetic-value", "GET /{period} answered 404"),
        ] {
            assert_eq!(lines("GET", uri).await, [("warning", line.into())], "{uri}");
        }
    }

    #[tokio::test]
    async fn an_unmatched_request_is_logged_under_a_fixed_label() {
        for uri in [
            "/no/such/synthetic-value",
            "/synthetic-value/x/y?q=synthetic-value",
        ] {
            assert_eq!(
                lines("GET", uri).await,
                [("warning", format!("GET {UNMATCHED_ROUTE} answered 404"))],
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn a_method_the_client_made_up_is_not_logged() {
        assert_eq!(
            lines("SYNTHETIC", "/api/health").await,
            [(
                "warning",
                format!("{OTHER_METHOD} /api/health answered 405")
            )]
        );
    }
}
