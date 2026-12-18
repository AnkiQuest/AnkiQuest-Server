//! Device-selected language, with English fallback and shared interface catalogs.
use crate::access::require_owner;
use crate::{
    App,
    store::{Error, Store},
};
pub use ankiquest_i18n::{normalize, substitute, text};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub fn initialize(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "create table if not exists languages (user text primary key, language text not null);",
    )?;
    Ok(())
}

impl Store {
    pub fn language(&self, user: &str) -> Result<String, Error> {
        Ok(self
            .conn
            .query_row(
                "select language from languages where user=?1",
                [user],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "en".into()))
    }

    pub fn set_language(&self, user: &str, language: &str) -> Result<(), Error> {
        self.conn.execute("insert into languages (user,language) values (?1,?2) on conflict(user) do update set language=excluded.language", params![user, normalize(language)])?;
        Ok(())
    }
}

pub fn selected(headers: &HeaderMap, store: &Store, user: &str) -> Result<String, Error> {
    if let Some(value) = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
    {
        return Ok(normalize(value.split([',', ';']).next().unwrap_or("en").trim()).into());
    }
    store.language(user)
}

/// Call only after authenticating the owner. Public profile views never change preferences.
pub fn owned(headers: &HeaderMap, store: &Store, user: &str) -> Result<String, Error> {
    let language = selected(headers, store, user)?;
    if headers.contains_key(header::ACCEPT_LANGUAGE) {
        store.set_language(user, &language)?;
    }
    Ok(language)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Preference {
    pub language: String,
}

pub async fn get(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Preference>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    Ok(Json(Preference {
        language: app
            .store
            .lock()
            .unwrap()
            .language(&user)
            .map_err(crate::store_error)?,
    }))
}

pub async fn set(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    Json(preference): Json<Preference>,
) -> Result<Json<Preference>, StatusCode> {
    require_owner(&app, &user, &headers)?;
    if preference.language.is_empty()
        || preference.language.len() > 64
        || !preference
            .language
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let language = normalize(&preference.language).to_string();
    app.store
        .lock()
        .unwrap()
        .set_language(&user, &language)
        .map_err(crate::store_error)?;
    Ok(Json(Preference { language }))
}

/// The catalog entry for `key` in `language`, or `key` itself. Unlike [`text`], this never
/// matches `key` against other templates.
pub fn template<'a>(key: &'a str, language: &str) -> &'a str {
    ankiquest_i18n::catalog(language)
        .and_then(|catalog| catalog.get(key))
        .unwrap_or(key)
}

/// Marks a catalog key that is stored or sent as it is, and translated when it is read.
pub const fn phrase(key: &'static str) -> &'static str {
    key
}

/// A catalog key written in English with its values. Texts stored before anyone reads them
/// are written this way, so each reader's catalog has the template that matches them.
pub fn english(key: &str, values: &[&str]) -> String {
    substitute(key, values)
}

pub fn notice(notice: &mut crate::feedback::Notice, language: &str) {
    notice.localize(language);
}

/// A server-written title or body in `language`.
pub(crate) fn system_text(value: &str, language: &str) -> String {
    let language = normalize(language);
    if language == "en" {
        return value.into();
    }
    // Stored achievement events: the title inside is translated on its own.
    if let Some(title) = value.strip_prefix("Achievement: ") {
        return substitute(
            template("Achievement: {0}", language),
            &[&text(title, language)],
        );
    }
    // Stored quest and achievement bodies: the description inside is translated on its own.
    if let Some((description, xp)) = value.rsplit_once(" (+") {
        return format!("{} (+{xp}", text(description, language));
    }
    text(value, language)
}

pub fn community(value: &mut serde_json::Value, language: &str) {
    fn titles(items: &mut serde_json::Value, language: &str) {
        if let Some(items) = items.as_array_mut() {
            for item in items {
                if let Some(title) = item["title"].as_str() {
                    item["title"] = text(title, language).into();
                }
            }
        }
    }
    titles(&mut value["awards"], language);
    if let Some(players) = value["players"].as_array_mut() {
        for player in players {
            titles(&mut player["trophies"], language);
        }
    }
    if let Some(note) = value["meta"]["scoring_note"].as_str() {
        value["meta"]["scoring_note"] = text(note, language).into();
    }
}

pub fn feedback(feedback: &mut crate::feedback::Feedback, language: &str) {
    feedback.localize(language);
}

pub fn profile(profile: &mut crate::game::Profile, language: &str) {
    for quest in &mut profile.quests {
        quest.title = text(&quest.title, language);
    }
    for achievement in &mut profile.achievements {
        achievement.title = text(&achievement.title, language);
        achievement.description = text(&achievement.description, language);
    }
    if let Some(warning) = &mut profile.streak_warning {
        warning.localize(language);
    }
}

pub fn notification(
    notice: &mut crate::notifications::Notification,
    language: &str,
    sender_display: &str,
) {
    let language = normalize(language);
    if matches!(notice.kind.as_str(), "message" | "reply") || language == "en" {
        return;
    }
    if notice.kind == "completion" {
        // Remove the exact sender prefix rather than parsing arbitrary names as prose.
        if let Some(deck) = notice
            .body
            .strip_prefix(&format!("{sender_display} has finished their "))
            .and_then(|body| body.strip_suffix(" studies for today."))
        {
            notice.body = substitute(
                &text("{0} has finished their {1} studies for today.", language),
                &[sender_display, deck],
            );
        } else {
            notice.body = text(&notice.body, language);
        }
    } else {
        notice.body = if matches!(notice.kind.as_str(), "event" | "celebration")
            && notice.title.ends_with(" new unlocks")
        {
            notice
                .body
                .split(", ")
                .map(|title| text(title, language))
                .collect::<Vec<_>>()
                .join(", ")
        } else if notice.kind == "reminder_weekly_recap" && notice.body.contains('\n') {
            // A recap is written a sentence a line, each its own catalog entry.
            notice
                .body
                .lines()
                .map(|line| system_text(line, language))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            system_text(&notice.body, language)
        };
    }
    notice.title = system_text(&notice.title, language);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n;
    use crate::study::{profile, upload};
    use crate::test_support::*;

    /// The calls whose first argument is a catalog key the server writes.
    const MARKERS: [&str; 5] = ["english(", "phrase(", "say(", "template(", "i18n::text("];

    /// Every literal key passed to one of [`MARKERS`] outside the tests, with its file.
    fn server_keys() -> std::collections::BTreeSet<(String, String)> {
        let mut keys = std::collections::BTreeSet::new();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            let code = source.split("\n#[cfg(test)]\nmod tests").next().unwrap();
            let file = path.file_name().unwrap().to_string_lossy().to_string();
            for marker in MARKERS {
                for (at, _) in code.match_indices(marker) {
                    let before = code[..at].chars().next_back();
                    if marker != "i18n::text("
                        && before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                    {
                        continue;
                    }
                    if let Some(key) = literal(code[at + marker.len()..].trim_start()) {
                        keys.insert((file.clone(), key));
                    }
                }
            }
        }
        keys
    }

    /// The string a Rust literal at the start of `code` spells, if one starts there.
    fn literal(code: &str) -> Option<String> {
        let mut chars = code.strip_prefix('"')?.chars();
        let mut out = String::new();
        loop {
            match chars.next()? {
                '"' => return Some(out),
                '\\' => out.push(match chars.next()? {
                    'n' => '\n',
                    other => other,
                }),
                other => out.push(other),
            }
        }
    }

    fn placeholders(text: &str) -> Vec<&str> {
        let mut found: Vec<&str> = text
            .match_indices('{')
            .filter_map(|(at, _)| Some(&text[at..at + text[at..].find('}')? + 1]))
            .collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn every_server_text_is_translated() {
        let keys = server_keys();
        assert!(keys.iter().any(|(file, _)| file == "feedback.rs"));
        assert!(keys.iter().any(|(file, _)| file == "shares.rs"));
        let mut missing = Vec::new();
        for language in ["es", "de", "fr", "pt"] {
            let catalog = ankiquest_i18n::catalog(language).unwrap();
            for (file, key) in &keys {
                match catalog.get(key) {
                    Some(target) if placeholders(target) == placeholders(key) => {}
                    Some(target) => {
                        missing.push(format!("{language} {file}: {key:?} → {target:?}"))
                    }
                    None => missing.push(format!("{language} {file}: {key:?}")),
                }
            }
            for written in crate::game::written_texts() {
                if !ankiquest_i18n::translates(&written, language) {
                    missing.push(format!("{language} game.rs: {written:?}"));
                }
            }
        }
        assert!(missing.is_empty(), "untranslated:\n{}", missing.join("\n"));
    }
    #[test]
    fn celebrations_speak_spanish() {
        let mut notice = crate::notifications::Notification {
            id: 1,
            title: "New best 24 hours!".into(),
            body: "1200 XP in 24 hours, beating your old best of 900 XP.".into(),
            day: 0,
            created_at: 0,
            sender: String::new(),
            replied: false,
            kind: "celebration".into(),
            read_at: None,
            challenge_id: None,
            route: None,
            action_required: false,
            reply_to: None,
            topic: None,
            win: None,
            image: None,
            reacted: false,
            link_token: None,
            quiet: false,
            share_title: None,
            share_body: None,
            moment: None,
            note: None,
            group: None,
        };
        notification(&mut notice, "es", "");
        assert_eq!(notice.title, "¡Nuevo récord en 24 horas!");
        assert_eq!(
            notice.body,
            "1200 XP en 24 horas: has superado tu récord anterior de 900 XP."
        );
        assert_eq!(text("50-day streak!", "es"), "¡Racha de 50 días!");
    }

    #[test]
    fn stored_moment_texts_translate_with_their_numbers() {
        assert_eq!(
            system_text("Today counts toward your 12-day streak.", "de"),
            "Heute zählt für deine Lernserie von 12 Tagen."
        );
        assert_eq!(
            system_text("120 cards today in 35 minutes.", "fr"),
            "120 cartes aujourd’hui en 35 minutes."
        );
        assert_eq!(
            system_text("1 card today in 1 minute.", "es"),
            "1 tarjeta hoy en 1 minuto."
        );
        assert_eq!(
            system_text("Achievement: Card Shark", "pt"),
            substitute(
                template("Achievement: {0}", "pt"),
                &[&text("Card Shark", "pt")]
            )
        );
        assert_eq!(
            system_text("Review 15 cards (+50 XP)", "es"),
            "Repasa 15 tarjetas (+50 XP)"
        );
    }

    #[test]
    fn freeze_reminder_translates_its_wording() {
        assert_eq!(
            text("A freeze covered yesterday", "es"),
            "Un protector cubrió ayer"
        );
        assert_eq!(
            system_text("A freeze covered 2026-12-14", "es"),
            "Un protector cubrió el 2026-12-14"
        );
        assert_eq!(
            system_text("You have 2 freezes left.", "es"),
            "Te quedan 2 protectores."
        );
        assert_eq!(
            system_text(
                "You have 1 freeze left in storage; streak protection is now off.",
                "de"
            ),
            "Du hast noch 1 Serienschutz übrig; der Schutz ist jetzt ausgeschaltet."
        );
    }

    #[test]
    fn additional_anki_languages_translate_authored_text() {
        assert_eq!(normalize("fr-FR"), "fr");
        assert_eq!(normalize("de-DE"), "de");
        assert_eq!(normalize("pt-BR"), "pt");
        assert_eq!(text("Friends", "fr"), "Amis");
        assert_eq!(text("Friends", "de"), "Freunde");
        assert_eq!(text("Friends", "pt"), "Amigos");
    }

    #[test]
    fn completion_notifications_keep_names_and_deck_titles_verbatim() {
        for (language, title, body) in [
            (
                "es",
                "Mazo completado",
                "Aldana ha terminado su estudio de Spanish::{0} por hoy.",
            ),
            (
                "fr",
                "Paquet terminé",
                "Aldana a terminé ses révisions du paquet Spanish::{0} pour aujourd’hui.",
            ),
            (
                "de",
                "Stapel abgeschlossen",
                "Aldana hat heute mit Spanish::{0} fertig gelernt.",
            ),
            (
                "pt",
                "Baralho concluído",
                "Aldana terminou de estudar Spanish::{0} por hoje.",
            ),
        ] {
            let mut notice = crate::notifications::Notification {
                id: 1,
                title: "Deck complete".into(),
                body: "Aldana has finished their Spanish::{0} studies for today.".into(),
                day: 0,
                created_at: 0,
                sender: "Aldana".into(),
                replied: false,
                kind: "completion".into(),
                read_at: None,
                challenge_id: None,
                route: None,
                action_required: false,
                reply_to: None,
                topic: None,
                win: None,
                image: None,
                reacted: false,
                link_token: None,
                quiet: false,
                share_title: None,
                share_body: None,
                moment: None,
                note: None,
                group: None,
            };
            notification(&mut notice, language, "Aldana");
            assert_eq!(notice.title, title);
            assert_eq!(notice.body, body);
        }
    }

    #[test]
    fn language_tags_templates_and_fallback() {
        assert_eq!(normalize("es_MX"), "es");
        assert_eq!(normalize("ES-es"), "es");
        assert_eq!(normalize("fr"), "fr");
        assert_eq!(text("Review 15 cards", "es"), "Repasa 15 tarjetas");
        assert_eq!(
            text("Study for 10 minutes", "es-ES"),
            "Estudia durante 10 minutos"
        );
        assert_eq!(text("Review 15 cards", "de"), "Wiederhole 15 Karten");
        assert_eq!(
            text("Unknown future wording", "es"),
            "Unknown future wording"
        );
        assert_eq!(
            substitute("{1} / {0}", &["{1}", "Spanish"]),
            "Spanish / {1}"
        );
    }
    #[test]
    fn specific_achievement_templates_translate_the_metric_not_just_the_card_count() {
        assert_eq!(
            text("Review 100 mature cards", "es"),
            "Repasa 100 tarjetas maduras"
        );
        assert_eq!(
            text("Review 1000 different cards", "es"),
            "Repasa 1000 tarjetas distintas"
        );
    }
    #[test]
    fn saved_language_is_per_owner_and_persists() {
        let (store, path) = crate::test_support::temporary_store();
        assert_eq!(store.language("hill").unwrap(), "en");
        store.set_language("hill", "es-MX").unwrap();
        assert_eq!(store.language("friend").unwrap(), "en");
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.language("hill").unwrap(), "es");
    }

    #[test]
    fn streak_minimum_texts_are_translated() {
        let mut warning = crate::feedback::streak_warning(12, 0, 4 * 3_600_000, 0, Some((6, 10)));
        notice(&mut warning, "es");
        assert_eq!(
            warning.title,
            "🔥 Tu racha de 12 días termina en 4h · 6 de 10 minutos hoy"
        );
        assert_eq!(
            text(
                "Your 5-day streak ends in 2 hours at your 04:00 Anki cutoff, with 6 of 10 minutes done. No freezes available.",
                "es"
            ),
            "Tu racha de 5 días termina en 2 horas, a las 04:00 según el cierre de tu día de Anki, con 6 de 10 minutos hechos. No hay protectores disponibles."
        );
        assert_eq!(
            text(
                "6 of 10 minutes today. Your 5-day streak is still waiting.",
                "de"
            ),
            "6 von 10 Minuten heute. Deine Lernserie von 5 Tagen wartet noch."
        );
    }

    #[tokio::test]
    async fn languages_require_owner_auth_and_public_views_do_not_change_preferences() {
        let (app, _path) = fixture();
        let preference = || {
            Json(i18n::Preference {
                language: "es-AR".into(),
            })
        };
        assert_eq!(
            i18n::set(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("hill"),
                preference()
            )
            .await
            .err()
            .unwrap(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            i18n::get(
                State(app.clone()),
                UrlPath("cerro".into()),
                HeaderMap::new()
            )
            .await
            .err()
            .unwrap(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            i18n::set(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                preference()
            )
            .await
            .unwrap()
            .0
            .language,
            "es"
        );
        assert_eq!(
            i18n::set(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(i18n::Preference {
                    language: "es\r\nx".into()
                })
            )
            .await
            .err()
            .unwrap(),
            StatusCode::BAD_REQUEST
        );
        let _ = upload(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(sample_upload(2, false)),
        )
        .await
        .unwrap();
        // hill, who has studied, looks at Cerro's profile in English.
        with_reviews(&app, "hill", 1);
        let mut public = headers("hill");
        public.insert(header::ACCEPT_LANGUAGE, "en-US".parse().unwrap());
        let viewed = profile(State(app.clone()), UrlPath("cerro".into()), public)
            .await
            .unwrap()
            .0;
        assert!(
            viewed
                .quests
                .iter()
                .any(|quest| quest.title.contains("Review"))
        );
        assert_eq!(app.store.lock().unwrap().language("cerro").unwrap(), "es");
        let mut owner = headers("cerro");
        owner.insert(header::ACCEPT_LANGUAGE, "en-US".parse().unwrap());
        let _ = profile(State(app.clone()), UrlPath("cerro".into()), owner)
            .await
            .unwrap();
        assert_eq!(app.store.lock().unwrap().language("cerro").unwrap(), "en");
        assert_eq!(app.store.lock().unwrap().language("hill").unwrap(), "en");
    }
}
