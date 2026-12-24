//! The daily replay cases are shared by the generated Kotlin and Python bindings.
use ankiquest_rules::{
    HistoryStep, QuestFreezeAward, QuestFreezeDay, ReplayDay, StreakBank, advance_history_day,
    award_quest_freeze,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Cases {
    days: Vec<Day>,
    quests: Vec<Quest>,
}

#[derive(Deserialize)]
struct Day {
    name: String,
    bank: StreakBank,
    day: ReplayDay,
    expected: HistoryStep,
}

#[derive(Deserialize)]
struct Quest {
    name: String,
    freezes: u32,
    day: QuestFreezeDay,
    expected: QuestFreezeAward,
}

#[test]
fn shared_history_streak() {
    let text = include_str!("../../../tests/fixtures/history_streak.json");
    let cases: Cases = serde_json::from_str(text).unwrap();
    assert!(!cases.days.is_empty() && !cases.quests.is_empty());
    for row in cases.days {
        assert_eq!(
            advance_history_day(row.bank, row.day),
            row.expected,
            "{}",
            row.name
        );
    }
    for row in cases.quests {
        assert_eq!(
            award_quest_freeze(row.freezes, row.day),
            row.expected,
            "{}",
            row.name
        );
    }
}
