//! Every case in `tests/fixtures/donation_prompt.json`, through the donation prompt rule, and the
//! `donation_prompt` row of `tests/fixtures/synced_settings.json`.

use ankiquest_rules::{
    DAY_MS, DONATION_ASK_AGAIN_DAYS, DONATION_DISCLOSURE, DonationConsent, DonationEvent,
    DonationExport, DonationInputs, DonationPrompt, DonationRecipient, DonationStep,
    DonationVerdict, RecipientConsent, donation_next, donation_uploads, donation_verdict,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::PathBuf;

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn prompt_fixture() -> Value {
    fixture("donation_prompt.json")
}

fn cases<'a>(fixture: &'a Value, section: &str) -> &'a Vec<Value> {
    let cases = fixture[section].as_array().unwrap();
    assert!(!cases.is_empty(), "{section}");
    cases
}

fn read<T: DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap()
}

fn disclosure(case: &Value) -> u32 {
    u32::try_from(case["disclosure"].as_u64().unwrap()).unwrap()
}

fn now(case: &Value) -> i64 {
    case["now_ms"].as_i64().unwrap()
}

#[test]
fn the_limits_are_the_fixtures() {
    let limits = &prompt_fixture()["limits"];
    assert_eq!(
        limits["ask_again_days"].as_i64(),
        Some(i64::from(DONATION_ASK_AGAIN_DAYS))
    );
    assert_eq!(DAY_MS, 86_400_000);
    assert!(
        RecipientConsent::Enrolled {
            disclosure: DONATION_DISCLOSURE,
            epoch: 0,
        }
        .valid()
    );
}

#[test]
fn verdicts_follow_the_cases() {
    let fixture = prompt_fixture();
    for case in cases(&fixture, "cases") {
        let inputs = DonationInputs {
            now_ms: now(case),
            export: read(&case["export"]),
            disclosure: disclosure(case),
            epoch: read(&case["epoch"]),
            prompt: read(&case["prompt"]),
            consent: read(&case["consent"]),
        };
        let found = donation_verdict(inputs);
        assert_eq!(json!(found), case["expected"], "{}", case["name"]);
    }
}

#[test]
fn transitions_follow_the_cases() {
    let fixture = prompt_fixture();
    for case in cases(&fixture, "transitions") {
        let found = donation_next(
            DonationStep {
                prompt: read(&case["prompt"]),
                consent: read(&case["consent"]),
            },
            read(&case["event"]),
            now(case),
            disclosure(case),
            read(&case["epoch"]),
            read(&case["export"]),
        );
        let found = json!({"prompt": found.prompt, "consent": found.consent});
        assert_eq!(found, case["expected"], "{}", case["name"]);
    }
}

#[test]
fn uploads_follow_the_cases() {
    let fixture = prompt_fixture();
    for case in cases(&fixture, "uploads") {
        let found = donation_uploads(
            read(&case["consent"]),
            read(&case["recipient"]),
            disclosure(case),
            read(&case["epoch"]),
            read(&case["export"]),
        );
        assert_eq!(json!(found), case["expected"], "{}", case["name"]);
    }
}

#[test]
fn invalid_consent_stays_inactive() {
    let invalid = RecipientConsent::Enrolled {
        disclosure: 0,
        epoch: 0,
    };
    let consent = DonationConsent {
        server: invalid,
        campaign: RecipientConsent::Undecided,
    };
    assert!(!invalid.valid());
    assert!(!donation_uploads(
        consent,
        DonationRecipient::Server,
        0,
        Some(0),
        DonationExport::Available,
    ));

    let inputs = DonationInputs {
        now_ms: 0,
        export: DonationExport::Available,
        disclosure: 0,
        epoch: Some(0),
        prompt: DonationPrompt::Unasked,
        consent,
    };
    assert_ne!(donation_verdict(inputs), DonationVerdict::Enrolled);

    // Old single-recipient data cannot authorize uploads under the new rule.
    assert!(
        serde_json::from_value::<DonationConsent>(json!({"kind": "enrolled", "disclosure": 1}))
            .is_err()
    );
}

#[test]
fn every_verdict_and_event_has_a_case() {
    let fixture = prompt_fixture();
    let verdicts: Vec<DonationVerdict> = cases(&fixture, "cases")
        .iter()
        .map(|case| read(&case["expected"]))
        .collect();
    for verdict in [
        DonationVerdict::NoExport,
        DonationVerdict::NoEpoch,
        DonationVerdict::NoDisclosure,
        DonationVerdict::Enrolled,
        DonationVerdict::OptedOut,
        DonationVerdict::NeverAsk,
        DonationVerdict::AskLater,
        DonationVerdict::Ask,
    ] {
        assert!(verdicts.contains(&verdict), "{verdict:?}");
    }

    let events: Vec<DonationEvent> = cases(&fixture, "transitions")
        .iter()
        .map(|case| read(&case["event"]))
        .collect();
    for event in [
        DonationEvent::Yes,
        DonationEvent::No,
        DonationEvent::DontAskAgain,
        DonationEvent::TurnOnServer,
        DonationEvent::TurnOffServer,
        DonationEvent::TurnOnCampaign,
        DonationEvent::TurnOffCampaign,
        DonationEvent::Withdraw,
    ] {
        assert!(events.contains(&event), "{event:?}");
    }
}

#[test]
fn the_wording_has_every_text() {
    let fixture = prompt_fixture();
    let wording = fixture["wording"].as_object().unwrap();
    let mut wanted = [
        "title",
        "yes",
        "no",
        "dont_ask_again",
        "setting",
        "setting_summary",
        "setting_unavailable",
    ];
    wanted.sort_unstable();
    let keys: Vec<&str> = wording.keys().map(String::as_str).collect();
    assert_eq!(keys, wanted);
    for (key, text) in wording {
        assert!(!text.as_str().unwrap().is_empty(), "{key}");
    }
}

#[test]
fn the_synced_setting_holds_the_prompt() {
    let settings = fixture("synced_settings.json");
    let row = settings["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == "donation_prompt")
        .unwrap();
    assert_eq!(row["type"], "donation_prompt");
    assert_eq!(
        read::<DonationPrompt>(&row["default"]),
        DonationPrompt::Unasked
    );

    // Every prompt state the cases name is one the setting stores, and reads back the same.
    let fixture = prompt_fixture();
    let named = cases(&fixture, "cases")
        .iter()
        .chain(cases(&fixture, "transitions"))
        .map(|case| &case["prompt"])
        .chain(
            cases(&fixture, "transitions")
                .iter()
                .map(|case| &case["expected"]["prompt"]),
        );
    for found in named {
        let prompt: DonationPrompt = read(found);
        assert!(prompt.valid(), "{found}");
        assert_eq!(&json!(prompt), found);
    }
}

#[test]
fn every_consent_round_trips() {
    let fixture = prompt_fixture();
    let named = cases(&fixture, "cases")
        .iter()
        .chain(cases(&fixture, "transitions"))
        .chain(cases(&fixture, "uploads"))
        .map(|case| &case["consent"]);
    for found in named {
        let consent: DonationConsent = read(found);
        // Malformed fixture enrollments must remain representable for negative tests;
        // the upload gate rejects them instead of normalizing them into consent.
        assert_eq!(&json!(consent), found);
    }
}

#[test]
fn a_stored_prompt_has_the_fixtures_shape() {
    let refused = [
        json!({"kind": "later"}),
        json!({"kind": "ask_later"}),
        json!({"kind": "ask_later", "until_ms": "3"}),
        json!({"kind": "ask_later", "until_ms": 3.5}),
        json!({"kind": "ask_later", "until_day": 437}),
        json!({"kind": "enrolled", "disclosure": 1}),
        json!({"until_ms": 3}),
        json!(true),
    ];
    for value in refused {
        assert!(
            serde_json::from_value::<DonationPrompt>(value.clone()).is_err(),
            "{value}"
        );
    }
    assert!(!read::<DonationPrompt>(&json!({"kind": "ask_later", "until_ms": -1})).valid());
    assert!(read::<DonationPrompt>(&json!({"kind": "ask_later", "until_ms": 0})).valid());
    assert!(
        !read::<RecipientConsent>(&json!({"kind": "enrolled", "disclosure": 0, "epoch": 0}))
            .valid()
    );
}

#[test]
fn the_export_has_two_states() {
    assert_eq!(
        read::<DonationExport>(&json!("available")),
        DonationExport::Available
    );
    assert_eq!(
        read::<DonationExport>(&json!("missing")),
        DonationExport::Missing
    );
}

#[test]
fn collection_states_round_trip() {
    let fixture = prompt_fixture();
    for case in cases(&fixture, "server_collection_states") {
        let consent: DonationConsent = read(&case["consent"]);
        assert_eq!(json!(consent), case["consent"], "{}", case["name"]);
    }
}

#[test]
fn one_enrollment_event() {
    let fixture = prompt_fixture();
    let events = &fixture["collection_events"];
    for event in events["allowed"].as_array().unwrap() {
        let parsed: DonationEvent = read(event);
        assert_eq!(&json!(parsed), event);
    }
    for event in events["refused"].as_array().unwrap() {
        assert!(serde_json::from_value::<DonationEvent>(event.clone()).is_err());
    }
}
