//! Public, embedded mascot art. Only these fixed assets are served before sign-in.
use crate::app::App;
use axum::{
    Router,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use std::sync::Arc;

// Every companion picture, by the path it is served at: masters as they are, face icons and
// Anki-tan's pictures made smaller. build.rs finds each through the art submodule's manifest.
include!(concat!(env!("OUT_DIR"), "/art/pictures.rs"));

pub(crate) fn public_asset(path: &str) -> bool {
    PICTURES.iter().any(|(served, _)| *served == path)
}

async fn asset(uri: Uri) -> Response {
    let Some((_, bytes)) = PICTURES.iter().find(|(served, _)| *served == uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        *bytes,
    )
        .into_response()
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/aki/{name}", get(asset))
        .route("/ankilope/{name}", get(asset))
        .route("/anki-tan/{name}", get(asset))
        .route("/bluma/{name}", get(asset))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(path: &str) -> Response {
        asset(path.parse().unwrap()).await
    }

    #[tokio::test]
    async fn only_named_images_are_public_and_have_png_content() {
        for name in [
            "welcome",
            "review",
            "celebrate",
            "streak",
            "freeze",
            "winner",
            "face",
            "face-192",
            "face-32",
        ] {
            let path = format!("/aki/{name}.png");
            assert!(public_asset(&path));
            let response = get(&path).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
            let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        }
        for name in ["config.json", "..%2Fconfig.json", "FACE.png", "unknown.png"] {
            let path = format!("/aki/{name}");
            assert!(!public_asset(&path));
            assert_eq!(get(&path).await.status(), StatusCode::NOT_FOUND);
        }
        for name in ["welcome", "study", "celebrate", "face", "face-192"] {
            let path = format!("/ankilope/{name}.png");
            assert!(public_asset(&path));
            let response = get(&path).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        }
        // #61: Anki-tan's pictures are available at their existing public paths.
        for name in ["welcome", "review", "happy", "streak", "frozen", "face-192"] {
            let path = format!("/anki-tan/{name}.png");
            assert!(public_asset(&path), "{path}");
            let response = get(&path).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let bytes = |path: &str| {
            PICTURES
                .iter()
                .find(|(served, _)| *served == path)
                .unwrap()
                .1
        };
        let masters = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(ankiquest_art::MASTERS);
        let manifest = ankiquest_art::Manifest::read(&masters).unwrap();
        for (id, folder) in [
            ("aki", "aki"),
            ("ankilope", "ankilope"),
            ("bluma", "bluma"),
            ("anki_tan", "anki-tan"),
        ] {
            let face = manifest.master(id, "face").unwrap();
            for size in [32, 192] {
                let path = format!("/{folder}/face-{size}.png");
                let expected = ankiquest_art::fit(
                    ankiquest_art::load(&masters.join(&face.file)).unwrap(),
                    size,
                );
                assert_eq!(
                    bytes(&path),
                    ankiquest_art::encode(&expected).unwrap().as_slice(),
                    "{path}"
                );
            }
        }
        const WEB_SIZE: u32 = 320;
        for (name, pose) in [
            ("welcome", "welcome"),
            ("review", "review"),
            ("celebrate", "happy"),
            ("streak", "streak"),
            ("freeze", "freeze"),
            ("winner", "winner"),
        ] {
            let path = format!("/bluma/{name}.png");
            let picture = manifest.master("bluma", pose).unwrap();
            let expected = ankiquest_art::fit(
                ankiquest_art::load(&masters.join(&picture.file)).unwrap(),
                WEB_SIZE,
            );
            assert_eq!(
                bytes(&path),
                ankiquest_art::encode(&expected).unwrap().as_slice(),
                "{path}"
            );
            assert_eq!(get(&path).await.status(), StatusCode::OK);
        }
        for pose in ["happy", "streak"] {
            // The fallback chain comes from the fixture, as the card art's does (src/cards.rs).
            let shown = crate::cards::poses()
                .resolve(pose, |pose| manifest.has("anki_tan", pose))
                .unwrap();
            let master = manifest.master("anki_tan", shown).unwrap();
            let image = ankiquest_art::load(&masters.join(&master.file)).unwrap();
            let png = ankiquest_art::encode(&ankiquest_art::fit(image, WEB_SIZE)).unwrap();
            assert!(
                bytes(&format!("/anki-tan/{pose}.png")) == png.as_slice(),
                "{pose} must show the staged {} picture",
                master.pose
            );
        }
        assert_ne!(bytes("/anki-tan/happy.png"), bytes("/anki-tan/frozen.png"));
        assert!(!public_asset("/ankilope/config.json"));
        assert!(!public_asset("/ankilope/winner.png"));
        assert_eq!(
            get("/ankilope/unknown.png").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn masters_are_served_as_they_are() {
        // `celebrate` keeps the name wins store and shows the happy master, byte for byte.
        let response = get("/aki/celebrate.png").await;
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let masters = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(ankiquest_art::MASTERS);
        let master = std::fs::read(masters.join("aki/happy.png")).unwrap();
        assert_eq!(bytes.as_ref(), master.as_slice());
    }
}
