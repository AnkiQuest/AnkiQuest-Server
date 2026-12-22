//! Replay a study day's effect on the streak and freeze bank, without a clock or storage.
//! The caller decides which days count and when the quests were completed.

pub const MAX_FREEZES: u32 = 3;

/// The legacy rule gave one freeze for every this many streak days, up to its own cap.
const LEGACY_REWARD_DAYS: u64 = 7;
const LEGACY_MAX_FREEZES: u32 = 2;

/// The old seven-day reward, its one-day cutover, or the current quest reward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum HistoryPhase {
    Legacy,
    Cutover,
    Current,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StreakBank {
    pub streak: u64,
    pub freezes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayDay {
    pub phase: HistoryPhase,
    /// Exact time met the minimum, or the day has observed answers.
    pub counts: bool,
    /// False for today: a short day does not spend a freeze or break the streak yet.
    pub ended: bool,
    pub clock_skipped: bool,
    pub rest_day: bool,
    pub protection: bool,
}

/// Why the streak did or did not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum HistoryCoverage {
    Counted,
    Open,
    ClockSkipped,
    Rested,
    FreezeSpent,
    Broken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HistoryStep {
    pub bank: StreakBank,
    pub coverage: HistoryCoverage,
}

/// Apply one study day in chronological order, before its quest reward.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn advance_history_day(mut bank: StreakBank, day: ReplayDay) -> HistoryStep {
    // At the migration boundary, keep the streak but discard unspent legacy stock.
    if day.phase == HistoryPhase::Cutover {
        bank.freezes = 0;
    }

    let coverage = if day.counts {
        bank.streak = bank.streak.saturating_add(1);
        // Keep the historical automatic rule; the new quest rule is separate.
        if day.phase == HistoryPhase::Legacy
            && bank.streak.is_multiple_of(LEGACY_REWARD_DAYS)
            && bank.freezes < LEGACY_MAX_FREEZES
        {
            bank.freezes += 1;
        }
        HistoryCoverage::Counted
    } else if !day.ended {
        HistoryCoverage::Open
    } else if day.clock_skipped {
        HistoryCoverage::ClockSkipped
    } else if bank.streak > 0 && day.rest_day {
        HistoryCoverage::Rested
    } else if bank.streak > 0 && bank.freezes > 0 && day.protection {
        bank.freezes -= 1;
        HistoryCoverage::FreezeSpent
    } else {
        bank.streak = 0;
        HistoryCoverage::Broken
    };

    HistoryStep { bank, coverage }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct QuestFreezeDay {
    pub phase: HistoryPhase,
    pub protection: bool,
    /// Every quest was completed, with the first completion at or before now.
    pub completed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct QuestFreezeAward {
    pub freezes: u32,
    pub earned: bool,
}

/// Apply the first quest completion for a day, after its streak step. Call once per day.
#[cfg_attr(feature = "ffi", uniffi::export)]
pub fn award_quest_freeze(freezes: u32, day: QuestFreezeDay) -> QuestFreezeAward {
    let earned = day.phase != HistoryPhase::Legacy
        && day.protection
        && day.completed
        && freezes < MAX_FREEZES;
    QuestFreezeAward {
        freezes: freezes + u32::from(earned),
        earned,
    }
}
