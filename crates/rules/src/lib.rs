//! The rules AnkiQuest's server and clients compute alike, written once.
//!
//! Pure functions and plain types: no IO, no async, no server code. The server uses the crate
//! directly; the Android app and the desktop add-on use it through the UniFFI bindings (the `ffi`
//! feature), and the add-on's web views through the WebAssembly module (`crates/rules-wasm`). `tests/fixtures/*.json` holds the cases every implementation is tested against; see
//! `docs/shared-rules.md`.

mod day;
mod donation;
mod goal;
mod heatmap;
mod history;
mod optimize;
mod xp;

pub use day::{
    DayLabel, DayVerdict, MINUTE_MS, PendingReview, ServerDay, ServerToday, StreakState,
    TodayVerdict, meets_minimum, today_verdict,
};
pub use donation::{
    DONATION_ASK_AGAIN_DAYS, DONATION_DISCLOSURE, DonationAnswer, DonationConsent, DonationEvent,
    DonationExport, DonationInputs, DonationMoment, DonationPrompt, DonationRecipient,
    DonationStep, DonationVerdict, RecipientConsent, donation_moment_answer,
    donation_moment_verdict, donation_next, donation_uploads, donation_verdict,
};
pub use goal::{GoalCard, GoalCardKind, GoalCards, goal_cards};
pub use heatmap::heatmap_intensity;
pub use history::{
    HistoryCoverage, HistoryPhase, HistoryStep, MAX_FREEZES, QuestFreezeAward, QuestFreezeDay,
    ReplayDay, StreakBank, advance_history_day, award_quest_freeze,
};
pub use optimize::{
    DAY_MS, LAST_ANSWER_TYPE, OPTIMIZE_DAYS, OPTIMIZE_REVIEWS, OPTIMIZE_SNOOZE_DAYS, OptimizeEvent,
    OptimizeInputs, OptimizeSince, OptimizeState, OptimizeVerdict, OptimizeWording, PresetFlags,
    PresetScheduler, is_answer, optimize_next, optimize_verdict, optimized_at_ms, preset_scheduler,
};
pub use xp::{LevelProgress, MATURE_IVL, ReviewWeighting, day_review_xp, level_for, review_xp};

#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!();
