//! Every case in `tests/fixtures/daily_goal_cards.json`, through [`goal_cards`].

use ankiquest_rules::{GoalCard, GoalCards, goal_cards};
use serde_json::Value;
use std::path::PathBuf;

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/daily_goal_cards.json");
    let text = std::fs::read_to_string(&path).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn every_daily_goal_case_matches() {
    let fixture = fixture();
    let today = i32::try_from(fixture["today"].as_i64().unwrap()).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let cards: Vec<GoalCard> = serde_json::from_value(case["cards"].clone()).unwrap();
        let expected = GoalCards {
            due_today: u32::try_from(case["due_today"].as_u64().unwrap()).unwrap(),
            backlog: u32::try_from(case["backlog"].as_u64().unwrap()).unwrap(),
        };
        assert_eq!(goal_cards(cards, today), expected, "{}", case["name"]);
    }
}
