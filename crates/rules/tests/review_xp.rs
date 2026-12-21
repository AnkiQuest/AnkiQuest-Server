//! Run the same XP cases as the Kotlin and Python bindings.

use ankiquest_rules::{LevelProgress, ReviewWeighting, day_review_xp, level_for, review_xp};
use serde::Deserialize;

#[derive(Deserialize)]
struct Cases {
    reviews: Vec<Answer>,
    days: Vec<Day>,
    levels: Vec<Level>,
}

#[derive(Deserialize)]
struct Answer {
    name: String,
    kind: u8,
    last_ivl: i64,
    weighting: ReviewWeighting,
    prior: u32,
    combo: u64,
    expected: f64,
}

#[derive(Deserialize)]
struct Day {
    review_xp: f64,
    streak: u64,
    expected: u64,
}

#[derive(Deserialize)]
struct Level {
    xp: u64,
    level: u64,
    xp_into_level: u64,
    xp_for_next: u64,
}

#[test]
fn shared_review_xp() {
    let text = include_str!("../../../tests/fixtures/review_xp.json");
    let cases: Cases = serde_json::from_str(text).unwrap();
    assert!(!cases.reviews.is_empty() && !cases.days.is_empty() && !cases.levels.is_empty());
    for r in cases.reviews {
        let found = review_xp(r.kind, r.last_ivl, r.weighting, r.prior, r.combo);
        assert!((found - r.expected).abs() < 1e-9, "{}: {found}", r.name);
    }
    for day in cases.days {
        assert_eq!(day_review_xp(day.review_xp, day.streak), day.expected);
    }
    for case in cases.levels {
        let expected = LevelProgress {
            level: case.level,
            xp_into_level: case.xp_into_level,
            xp_for_next: case.xp_for_next,
        };
        assert_eq!(level_for(case.xp), expected);
    }
}
