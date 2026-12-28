//! The public page on deleting an account, or only some of its data. App stores link to it,
//! so it needs no sign-in, also on a private site.

use crate::app::App;
use axum::Router;
use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use std::sync::Arc;

pub(crate) const PATH: &str = "/delete-account";

/// A part of the page about a feature the operator can switch off, between
/// `<!--name-->` and `<!--/name-->`.
#[derive(Clone, Copy)]
enum Block {
    Donations,
    Reports,
}

impl Block {
    const ALL: [Self; 2] = [Self::Donations, Self::Reports];

    fn name(self) -> &'static str {
        match self {
            Self::Donations => "donations",
            Self::Reports => "reports",
        }
    }

    fn on(self, app: &App) -> bool {
        match self {
            Self::Donations => app.config.donations,
            Self::Reports => crate::reports::ENABLED,
        }
    }
}

/// Keeps the block's text and drops its markers.
fn reveal(page: &str, block: Block) -> String {
    let name = block.name();
    page.replace(&format!("<!--{name}-->"), "")
        .replace(&format!("<!--/{name}-->"), "")
}

/// Drops every copy of the block, markers included.
fn strip(page: &str, block: Block) -> String {
    let name = block.name();
    let (start, end) = (format!("<!--{name}-->"), format!("<!--/{name}-->"));
    let mut rest = page;
    let mut kept = String::with_capacity(page.len());
    while let Some(from) = rest.find(&start) {
        let Some(to) = rest[from..].find(&end) else {
            break;
        };
        kept.push_str(&rest[..from]);
        rest = &rest[from + to + end.len()..];
    }
    kept.push_str(rest);
    kept
}

async fn page(State(app): State<Arc<App>>) -> Html<String> {
    let notice = &app.config.privacy;
    let mut page = web!("delete-account.html")
        .replace("{{operator}}", &notice.operator())
        .replace("{{contact}}", &notice.contact())
        .replace("{{imprint}}", &notice.imprint());

    // Steps for a switched-off feature would point at settings nobody sees.
    for block in Block::ALL {
        page = if block.on(&app) {
            reveal(&page, block)
        } else {
            strip(&page, block)
        };
    }
    Html(page)
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new().route(PATH, get(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{app_with, cleanup, route};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use std::path::PathBuf;

    fn fixture(donations: bool) -> (Arc<App>, PathBuf) {
        app_with(json!({
            "registration": true,
            "private_site": true,
            "donations": donations,
            "privacy": {"operator": "Ada <Operator>", "contact": "contact@example.org"}
        }))
    }

    async fn fetch(app: &Arc<App>, path: &str) -> (StatusCode, String) {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = route(app, request).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn the_page_is_public_and_names_the_operator() {
        let (app, path) = fixture(false);
        let (status, page) = fetch(&app, PATH).await;
        assert_eq!(status, StatusCode::OK, "no sign-in, even on a private site");
        assert!(page.contains("Delete your AnkiQuest account"));
        assert!(page.contains("Ada &lt;Operator&gt;"));
        assert!(page.contains("mailto:contact@example.org"));
        assert!(page.contains(r#"href="/settings""#));
        assert!(page.contains(r#"href="/privacy""#));
        assert!(page.contains(r#"id="data""#), "stores link to #data");
        assert!(!page.contains("{{"), "every placeholder is filled");
        assert!(!page.contains("<!--"), "no block markers are left");
        cleanup(app, path);
    }

    #[tokio::test]
    async fn donations_show_only_while_switched_on() {
        let (app, path) = fixture(false);
        let (_, page) = fetch(&app, PATH).await;
        assert!(!page.contains("RWKV"));
        cleanup(app, path);

        let (app, path) = fixture(true);
        let (_, page) = fetch(&app, PATH).await;
        assert!(page.contains("RWKV"));
        assert!(page.contains("Stop a donation with a code"));
        assert!(!page.contains("<!--"));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn reports_follow_the_reporting_switch() {
        let (app, path) = fixture(false);
        let (_, page) = fetch(&app, PATH).await;
        assert_eq!(page.contains("Withdraw report"), crate::reports::ENABLED);
        cleanup(app, path);
    }

    #[tokio::test]
    async fn without_a_contact_the_page_names_only_the_operator() {
        let (app, path) = app_with(json!({}));
        let (status, page) = fetch(&app, PATH).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("the person who runs this AnkiQuest server"));
        assert!(!page.contains("mailto:"));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_privacy_page_links_here() {
        let (app, path) = fixture(false);
        let (_, page) = fetch(&app, "/privacy").await;
        assert!(page.contains(&format!(r#"href="{PATH}""#)));
        cleanup(app, path);
    }

    #[test]
    fn strip_drops_every_copy_and_reveal_keeps_the_text() {
        let page = "a<!--reports-->b<!--/reports-->c<!--reports-->d<!--/reports-->e";
        assert_eq!(strip(page, Block::Reports), "ace");
        assert_eq!(reveal(page, Block::Reports), "abcde");
        assert_eq!(strip(page, Block::Donations), page);
    }
}
