use crate::i18n::{english, phrase};
use ankiquest_rules::{
    HistoryCoverage, HistoryDay, HistoryPhase, QuestFreezeDay, StreakBank, advance_history_day,
    award_quest_freeze,
};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(test)]
mod fixtures;
mod observed;
mod streak;
mod week;
mod xp;

use observed::Source;
pub use observed::{
    Baseline, CardState, Change, Observed, ObservedAnswer, Timing, XpSource, XpSources, merge,
    observe,
};
use streak::streak_milestone;
pub use streak::{
    DayState, FreezePolicy, MAX_FREEZES, Protection, RestDays, StreakRule, StreakState,
    set_streak_rule, streak_minutes_for, streak_rule_version,
};
pub(crate) use week::monday_of;
#[cfg(test)]
pub(crate) use week::weekly_fixture;
pub use week::{ClosingWeek, NextWeek, OwnWeek, Week};
use week::{is_weekend, iso_weekday};
#[cfg(test)]
pub use xp::fix_review_weighting;
use xp::review_base_xp_with;
pub use xp::{ReviewWeighting, level_for, review_weighting, set_review_weighting};

pub(crate) const SESSION_GAP_MS: i64 = 300_000;
/// Milliseconds in an hour.
pub const HOUR_MS: i64 = 3_600_000;
/// Milliseconds in a UTC day.
pub const DAY_MS: i64 = 86_400_000;
const MATURE_IVL: i64 = 21;
/// The revlog `ease` of the Again button.
const AGAIN: u8 = 1;
const QUEST_XP: u64 = 50;
const ALL_QUESTS_XP: u64 = 100;
const RECENT_DAYS: usize = 14;
/// Under diminishing weighting, each further answer of the same card on the same
/// day is worth this much of the last one, so repeating a card you keep failing
/// cannot out-earn learning it once.
const REPEAT_DECAY: f64 = 0.5;
/// How close something has to be before a nudge mentions it, in XP.
const WITHIN_REACH: u64 = 150;
const NUDGE_FROM_HOUR: i64 = 9;
const NUDGE_UNTIL_HOUR: i64 = 22;
const CHEERS: [&str; 5] = [
    "Keep going",
    "You're doing great",
    "Almost there",
    "Nearly there",
    "One more push",
];
const HEATMAP_DAYS: i64 = 182;

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub struct Review {
    pub id: i64,
    pub cid: i64,
    pub last_ivl: i64,
    /// The interval the answer gave the card: days, or negative seconds for a
    /// learning step. Clients that predate it leave it out.
    #[serde(default)]
    pub ivl: Option<i64>,
    pub time_ms: i64,
    pub kind: u8,
    /// The button pressed, from the revlog: 1 Again, 2 Hard, 3 Good, 4 Easy.
    /// Clients that predate it leave it out.
    #[serde(default)]
    pub ease: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub struct Clock {
    pub offset_west_min: i64,
    pub rollover_hour: i64,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            offset_west_min: 0,
            rollover_hour: 4,
        }
    }
}

impl Clock {
    fn local_secs(&self, ms: i64) -> i64 {
        ms.div_euclid(1000) - self.offset_west_min * 60
    }

    pub fn day(&self, ms: i64) -> i64 {
        (self.local_secs(ms) - self.rollover_hour * 3600).div_euclid(86400)
    }

    pub fn hour(&self, ms: i64) -> i64 {
        self.local_secs(ms).rem_euclid(86400) / 3600
    }

    pub(crate) fn day_start_ms(&self, day: i64) -> i64 {
        (day * 86400 + self.rollover_hour * 3600 + self.offset_west_min * 60) * 1000
    }
}

/// A clock the player kept from `effective_from_ms` until the next change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockChange {
    pub effective_from_ms: i64,
    pub clock: Clock,
}

/// A player's clocks over time. A review belongs to the day it belonged to when
/// it happened, so moving time zone or a daylight-saving shift cannot relabel
/// days the player has already lived through.
#[derive(Clone, Debug, PartialEq)]
pub struct ClockHistory {
    /// Never empty, ordered by instant, the first entry reaching back forever.
    changes: Vec<ClockChange>,
}

impl Default for ClockHistory {
    fn default() -> Self {
        Self::single(Clock::default())
    }
}

impl From<Clock> for ClockHistory {
    fn from(clock: Clock) -> Self {
        Self::single(clock)
    }
}

impl ClockHistory {
    /// One clock for all of time: how a player with no recorded changes reads.
    pub fn single(clock: Clock) -> Self {
        Self {
            changes: vec![ClockChange {
                effective_from_ms: i64::MIN,
                clock,
            }],
        }
    }

    /// Orders the changes and reaches the earliest one back to the beginning of
    /// time, so that every instant resolves to exactly one clock.
    pub fn new(mut changes: Vec<ClockChange>) -> Self {
        if changes.is_empty() {
            return Self::default();
        }
        changes.sort_by_key(|change| change.effective_from_ms);
        changes.dedup_by_key(|change| change.effective_from_ms);
        changes[0].effective_from_ms = i64::MIN;
        Self { changes }
    }

    /// The clock the player keeps now, which is the one a new review arrives on.
    pub fn current(&self) -> Clock {
        self.changes.last().expect("never empty").clock
    }

    /// The clock in force at `ms`.
    pub fn at(&self, ms: i64) -> Clock {
        let index = self
            .changes
            .partition_point(|change| change.effective_from_ms <= ms)
            .saturating_sub(1);
        self.changes[index].clock
    }

    pub fn day(&self, ms: i64) -> i64 {
        self.at(ms).day(ms)
    }

    pub fn hour(&self, ms: i64) -> i64 {
        self.at(ms).hour(ms)
    }

    /// When a day began. Days are numbered by the clock that was in force during
    /// them, so the inverse has to find the change that owns the number.
    pub fn day_start_ms(&self, day: i64) -> i64 {
        for change in self.changes.iter().rev() {
            let start = change.clock.day_start_ms(day);
            if start >= change.effective_from_ms {
                return start;
            }
        }
        self.changes[0].clock.day_start_ms(day)
    }

    /// Day numbers no instant falls in. Moving the clock east loses hours, which
    /// can step the numbering over a day the player never got to study in; such
    /// a day is not a day they missed.
    pub fn skipped_days(&self) -> BTreeSet<i64> {
        let mut skipped = BTreeSet::new();
        for pair in self.changes.windows(2) {
            let at = pair[1].effective_from_ms;
            let before = pair[0].clock.day(at.saturating_sub(1));
            let after = pair[1].clock.day(at);
            skipped.extend((before + 1)..after);
        }
        skipped
    }
}

/// Numbers the days of timestamps read in ascending order, never going
/// backwards. Moving the clock west gains hours, which can otherwise place a
/// later review in an earlier day than the review before it; a streak reads
/// days as a sequence, so the long day counts once.
struct DayWalk<'a> {
    clock: &'a ClockHistory,
    floor: i64,
}

impl<'a> DayWalk<'a> {
    fn new(clock: &'a ClockHistory) -> Self {
        Self {
            clock,
            floor: i64::MIN,
        }
    }

    fn day(&mut self, ms: i64) -> i64 {
        let day = self.peek(ms);
        self.floor = day;
        day
    }

    /// The day `ms` falls in, without advancing the walk.
    fn peek(&self, ms: i64) -> i64 {
        self.clock.day(ms).max(self.floor)
    }
}

#[derive(Clone, Default, Debug)]
struct DayStats {
    reviews: u64,
    new_cards: u64,
    mature: u64,
    time_ms: i64,
    max_combo: u64,
    sessions: u64,
    before_noon: u64,
    early: bool,
    late: bool,
    review_xp: f64,
    relearns: u64,
    max_ivl: i64,
    first_seen: u64,
    longest_session_ms: i64,
    quests_completed_at: Option<i64>,
    /// Answers whose duration is not known: observed by a client without the review log.
    observed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuestKind {
    Reviews,
    Minutes,
    Combo,
    Mature,
    NewCards,
    Sessions,
    BeforeNoon,
}

#[derive(Clone, Copy, Debug)]
struct Quest {
    kind: QuestKind,
    target: u64,
}

impl Quest {
    fn progress(&self, s: &DayStats) -> u64 {
        match self.kind {
            QuestKind::Reviews => s.reviews,
            QuestKind::Minutes => (s.time_ms / 60_000) as u64,
            QuestKind::Combo => s.max_combo,
            QuestKind::Mature => s.mature,
            QuestKind::NewCards => s.new_cards,
            QuestKind::Sessions => s.sessions,
            QuestKind::BeforeNoon => s.before_noon,
        }
    }

    fn title(&self) -> String {
        let n = self.target;
        match self.kind {
            QuestKind::Reviews => format!("Review {n} cards"),
            QuestKind::Minutes => format!("Study for {n} minutes"),
            QuestKind::Combo => format!("Reach a {n} card combo"),
            QuestKind::Mature => format!("Review {n} mature cards"),
            QuestKind::NewCards => format!("Learn {n} new cards"),
            QuestKind::Sessions => format!("Study in {n} separate sessions"),
            QuestKind::BeforeNoon => format!("Review {n} cards before noon"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Metric {
    Reviews,
    Streak,
    DayReviews,
    Combo,
    Hours,
    Mature,
    NewCards,
    Quests,
    PerfectDays,
    EarlyDays,
    LateDays,
    DaysActive,
    Relearns,
    MaxInterval,
    DistinctCards,
    LongestSession,
    MaxSessions,
    BestMonth,
    WeekendDays,
    Comebacks,
    FreezesUsed,
    FastDays,
    NewYearDays,
    Anniversaries,
    Years,
}

struct Def {
    metric: Metric,
    threshold: u64,
    title: &'static str,
}

const fn def(metric: Metric, threshold: u64, title: &'static str) -> Def {
    Def {
        metric,
        threshold,
        title,
    }
}

const ACHIEVEMENTS: &[Def] = &[
    def(Metric::Reviews, 100, "First Hundred"),
    def(Metric::Reviews, 1_000, "Thousand Flips"),
    def(Metric::Reviews, 5_000, "Card Shark"),
    def(Metric::Reviews, 10_000, "Ten Thousand Hours, Sort Of"),
    def(Metric::Reviews, 25_000, "Memory Palace"),
    def(Metric::Reviews, 50_000, "Living Library"),
    def(Metric::Reviews, 100_000, "Mnemosyne"),
    def(Metric::Reviews, 250_000, "Quarter Million"),
    def(Metric::Reviews, 500_000, "Half a Million"),
    def(Metric::Reviews, 1_000_000, "The Millionaire"),
    def(Metric::Streak, 3, "Warming Up"),
    def(Metric::Streak, 7, "Full Week"),
    def(Metric::Streak, 14, "Fortnight"),
    def(Metric::Streak, 30, "Month of Mondays"),
    def(Metric::Streak, 60, "Habit Formed"),
    def(Metric::Streak, 100, "Centurion"),
    def(Metric::Streak, 200, "Unbreakable"),
    def(Metric::Streak, 365, "Orbit Complete"),
    def(Metric::Streak, 500, "Five Hundred Sunrises"),
    def(Metric::Streak, 730, "Two Orbits"),
    def(Metric::Streak, 1_000, "Thousand Days"),
    def(Metric::Streak, 1_500, "Unstoppable"),
    def(Metric::Streak, 2_000, "Perennial"),
    def(Metric::DayReviews, 100, "Busy Day"),
    def(Metric::DayReviews, 250, "Marathon"),
    def(Metric::DayReviews, 500, "Ultramarathon"),
    def(Metric::DayReviews, 750, "Iron Lung"),
    def(Metric::DayReviews, 1_000, "Thousand in a Day"),
    def(Metric::DayReviews, 1_500, "Grinder"),
    def(Metric::DayReviews, 2_000, "Madness"),
    def(Metric::Combo, 50, "In the Zone"),
    def(Metric::Combo, 100, "Flow State"),
    def(Metric::Combo, 250, "Trance"),
    def(Metric::Combo, 500, "Zen"),
    def(Metric::Combo, 1_000, "Nirvana"),
    def(Metric::Hours, 10, "Ten Hours In"),
    def(Metric::Hours, 50, "Fifty Hours In"),
    def(Metric::Hours, 100, "Hundred Hours In"),
    def(Metric::Hours, 500, "Scholar"),
    def(Metric::Hours, 1_000, "Thousand Hours"),
    def(Metric::Hours, 2_000, "Two Thousand Hours"),
    def(Metric::Hours, 5_000, "Lifer"),
    def(Metric::Mature, 100, "Long Term"),
    def(Metric::Mature, 1_000, "Deep Roots"),
    def(Metric::Mature, 10_000, "Old Growth"),
    def(Metric::Mature, 25_000, "Ancient Forest"),
    def(Metric::Mature, 50_000, "Redwood"),
    def(Metric::Mature, 100_000, "Bedrock"),
    def(Metric::NewCards, 100, "Collector"),
    def(Metric::NewCards, 1_000, "Curator"),
    def(Metric::NewCards, 5_000, "Archivist"),
    def(Metric::NewCards, 10_000, "Encyclopedist"),
    def(Metric::NewCards, 25_000, "Lexicographer"),
    def(Metric::NewCards, 50_000, "Polymath"),
    def(Metric::Quests, 10, "Adventurer"),
    def(Metric::Quests, 50, "Quest Hound"),
    def(Metric::Quests, 200, "Completionist"),
    def(Metric::Quests, 500, "Quest Master"),
    def(Metric::Quests, 1_000, "Legend"),
    def(Metric::Quests, 2_500, "Mythic"),
    def(Metric::PerfectDays, 7, "Perfect Week"),
    def(Metric::PerfectDays, 30, "Perfect Month"),
    def(Metric::PerfectDays, 100, "Perfectionist"),
    def(Metric::PerfectDays, 365, "Flawless Year"),
    def(Metric::EarlyDays, 5, "Early Bird"),
    def(Metric::EarlyDays, 30, "Dawn Patrol"),
    def(Metric::EarlyDays, 100, "Sunrise Scholar"),
    def(Metric::LateDays, 5, "Night Owl"),
    def(Metric::LateDays, 30, "Nocturnal"),
    def(Metric::LateDays, 100, "Creature of the Night"),
    def(Metric::DaysActive, 30, "Regular"),
    def(Metric::DaysActive, 100, "Hundred Days"),
    def(Metric::DaysActive, 365, "A Year of Days"),
    def(Metric::DaysActive, 730, "Two Years of Days"),
    def(Metric::DaysActive, 1_000, "Thousand Days Studied"),
    def(Metric::DaysActive, 2_000, "Two Thousand Days Studied"),
    def(Metric::Relearns, 100, "Second Chance"),
    def(Metric::Relearns, 1_000, "Persistence"),
    def(Metric::Relearns, 10_000, "Never Give Up"),
    def(Metric::Relearns, 50_000, "Sisyphus"),
    def(Metric::MaxInterval, 180, "Half-Year Memory"),
    def(Metric::MaxInterval, 365, "Year-Old Memory"),
    def(Metric::MaxInterval, 1_825, "Five-Year Memory"),
    def(Metric::MaxInterval, 3_650, "Decade Memory"),
    def(Metric::DistinctCards, 1_000, "Wide Net"),
    def(Metric::DistinctCards, 5_000, "Big Deck"),
    def(Metric::DistinctCards, 20_000, "Vast Library"),
    def(Metric::DistinctCards, 50_000, "Everything Everywhere"),
    def(Metric::LongestSession, 60, "Deep Work"),
    def(Metric::LongestSession, 120, "Two-Hour Sitting"),
    def(Metric::LongestSession, 240, "Iron Chair"),
    def(Metric::MaxSessions, 5, "Snacker"),
    def(Metric::MaxSessions, 10, "Grazer"),
    def(Metric::MaxSessions, 20, "Can't Stop"),
    def(Metric::BestMonth, 1_000, "Busy Month"),
    def(Metric::BestMonth, 3_000, "Big Month"),
    def(Metric::BestMonth, 10_000, "Monster Month"),
    def(Metric::BestMonth, 20_000, "Month of Madness"),
    def(Metric::WeekendDays, 10, "Weekend Warrior"),
    def(Metric::WeekendDays, 52, "Weekend Regular"),
    def(Metric::WeekendDays, 200, "No Days Off"),
    def(Metric::Comebacks, 1, "Comeback"),
    def(Metric::Comebacks, 3, "Phoenix"),
    def(Metric::FreezesUsed, 1, "Saved by the Ice"),
    def(Metric::FreezesUsed, 10, "Glacier"),
    def(Metric::FreezesUsed, 50, "Ice Age"),
    def(Metric::FastDays, 1, "Speed Demon"),
    def(Metric::FastDays, 10, "Lightning"),
    def(Metric::FastDays, 50, "Quicksilver"),
    def(Metric::NewYearDays, 1, "New Year, Same Me"),
    def(Metric::NewYearDays, 3, "Tradition"),
    def(Metric::Anniversaries, 1, "Anniversary"),
    def(Metric::Anniversaries, 5, "Old Friends"),
    def(Metric::Anniversaries, 10, "Lifelong"),
    def(Metric::Years, 1, "One Year In"),
    def(Metric::Years, 3, "Three Years In"),
    def(Metric::Years, 5, "Veteran"),
    def(Metric::Years, 10, "Decade of Anki"),
];

#[derive(Default)]
struct Totals {
    reviews: u64,
    best_streak: u64,
    best_day: u64,
    best_combo: u64,
    time_ms: i64,
    mature: u64,
    new_cards: u64,
    quests: u64,
    perfect_days: u64,
    early_days: u64,
    late_days: u64,
    days_active: u64,
    relearns: u64,
    max_ivl: u64,
    distinct_cards: u64,
    longest_session_ms: i64,
    max_sessions: u64,
    best_month: u64,
    weekend_days: u64,
    comebacks: u64,
    freezes_used: u64,
    fast_days: u64,
    new_year_days: u64,
    anniversaries: u64,
    years: u64,
}

impl Totals {
    fn value(&self, metric: Metric) -> u64 {
        match metric {
            Metric::Reviews => self.reviews,
            Metric::Streak => self.best_streak,
            Metric::DayReviews => self.best_day,
            Metric::Combo => self.best_combo,
            Metric::Hours => (self.time_ms / 3_600_000) as u64,
            Metric::Mature => self.mature,
            Metric::NewCards => self.new_cards,
            Metric::Quests => self.quests,
            Metric::PerfectDays => self.perfect_days,
            Metric::EarlyDays => self.early_days,
            Metric::LateDays => self.late_days,
            Metric::DaysActive => self.days_active,
            Metric::Relearns => self.relearns,
            Metric::MaxInterval => self.max_ivl,
            Metric::DistinctCards => self.distinct_cards,
            Metric::LongestSession => (self.longest_session_ms / 60_000) as u64,
            Metric::MaxSessions => self.max_sessions,
            Metric::BestMonth => self.best_month,
            Metric::WeekendDays => self.weekend_days,
            Metric::Comebacks => self.comebacks,
            Metric::FreezesUsed => self.freezes_used,
            Metric::FastDays => self.fast_days,
            Metric::NewYearDays => self.new_year_days,
            Metric::Anniversaries => self.anniversaries,
            Metric::Years => self.years,
        }
    }
}

/// Every quest, achievement and record text the server writes, for the translation tests.
#[cfg(test)]
pub(crate) fn written_texts() -> Vec<String> {
    use QuestKind::*;
    let mut texts: Vec<String> = [
        Reviews, Minutes, Combo, Mature, NewCards, Sessions, BeforeNoon,
    ]
    .into_iter()
    .map(|kind| Quest { kind, target: 12 }.title())
    .collect();
    for def in ACHIEVEMENTS {
        texts.push(def.title.into());
        texts.push(describe(def.metric, def.threshold));
    }
    texts.extend(Records::TITLES.map(String::from));
    texts.extend(
        Records::SPANS.map(|span| format!("120 XP in {span}, beating your old best of 90 XP.")),
    );
    texts.extend(
        Records::SPANS.map(|span| format!("120 XP in {span}, beating my old best of 90 XP.")),
    );
    texts.extend(ACHIEVEMENTS.iter().filter_map(|def| achieved(def.title)));
    texts
}

#[cfg(test)]
pub(crate) fn achievement_titles() -> impl Iterator<Item = &'static str> {
    ACHIEVEMENTS.iter().map(|def| def.title)
}

/// What unlocking the achievement titled `title` says when its player shares it.
pub(crate) fn achieved(title: &str) -> Option<String> {
    let def = ACHIEVEMENTS.iter().find(|def| def.title == title)?;
    let once = def.threshold == 1;
    let template = match def.metric {
        Metric::Reviews => phrase("I have reviewed {0} cards in total."),
        Metric::Streak => phrase("I reached a {0} day streak."),
        Metric::DayReviews => phrase("I reviewed {0} cards in one day."),
        Metric::Combo => phrase("I reached a {0} card combo."),
        Metric::Hours => phrase("I have studied for {0} hours in total."),
        Metric::Mature => phrase("I have reviewed {0} mature cards."),
        Metric::NewCards => phrase("I have learned {0} new cards."),
        Metric::Quests => phrase("I have completed {0} quests."),
        Metric::PerfectDays => phrase("I completed every quest on {0} days."),
        Metric::EarlyDays => phrase("I studied before 7am on {0} days."),
        Metric::LateDays => phrase("I studied after 11pm on {0} days."),
        Metric::DaysActive => phrase("I have studied on {0} different days."),
        Metric::Relearns => phrase("I relearned {0} forgotten cards."),
        Metric::MaxInterval => phrase("I recalled a card last seen {0} days before."),
        Metric::DistinctCards => phrase("I have reviewed {0} different cards."),
        Metric::LongestSession => phrase("I studied {0} minutes in one sitting."),
        Metric::MaxSessions => phrase("I studied in {0} separate sessions in one day."),
        Metric::BestMonth => phrase("I reviewed {0} cards in one calendar month."),
        Metric::WeekendDays => phrase("I studied on {0} Saturdays or Sundays."),
        Metric::Comebacks if once => phrase("I came back after a month away."),
        Metric::Comebacks => phrase("I came back after a month away {0} times."),
        Metric::FreezesUsed if once => phrase("A streak freeze saved me once."),
        Metric::FreezesUsed => phrase("A streak freeze saved me {0} times."),
        Metric::FastDays if once => {
            phrase("I reviewed 100+ cards in a day averaging under 5 seconds.")
        }
        Metric::FastDays => {
            phrase("I reviewed 100+ cards in a day averaging under 5 seconds, {0} times.")
        }
        Metric::NewYearDays if once => phrase("I studied on New Year's Day."),
        Metric::NewYearDays => phrase("I studied on New Year's Day {0} times."),
        Metric::Anniversaries if once => phrase("I studied on the anniversary of my first review."),
        Metric::Anniversaries => {
            phrase("I studied on the anniversary of my first review {0} times.")
        }
        Metric::Years if once => phrase("I have kept going for a year since my first review."),
        Metric::Years => phrase("I have kept going for {0} years since my first review."),
    };
    Some(english(template, &[&def.threshold.to_string()]))
}

fn describe(metric: Metric, n: u64) -> String {
    match metric {
        Metric::Reviews => format!("Review {n} cards in total"),
        Metric::Streak => format!("Reach a {n} day streak"),
        Metric::DayReviews => format!("Review {n} cards in one day"),
        Metric::Combo => format!("Reach a {n} card combo"),
        Metric::Hours => format!("Study for {n} hours in total"),
        Metric::Mature => format!("Review {n} mature cards"),
        Metric::NewCards => format!("Learn {n} new cards"),
        Metric::Quests => format!("Complete {n} quests"),
        Metric::PerfectDays => format!("Complete every quest on {n} days"),
        Metric::EarlyDays => format!("Study before 7am on {n} days"),
        Metric::LateDays => format!("Study after 11pm on {n} days"),
        Metric::DaysActive => format!("Study on {n} different days"),
        Metric::Relearns => format!("Relearn {n} forgotten cards"),
        Metric::MaxInterval => format!("Recall a card last seen {n} days before"),
        Metric::DistinctCards => format!("Review {n} different cards"),
        Metric::LongestSession => format!("Study {n} minutes in one sitting"),
        Metric::MaxSessions => format!("Study in {n} separate sessions in one day"),
        Metric::BestMonth => format!("Review {n} cards in one calendar month"),
        Metric::WeekendDays => format!("Study on {n} Saturdays or Sundays"),
        Metric::Comebacks => match n {
            1 => "Come back after a month away".into(),
            _ => format!("Come back after a month away {n} times"),
        },
        Metric::FreezesUsed => format!("Have a streak freeze save you {n} times"),
        Metric::FastDays => {
            format!("Review 100+ cards in a day averaging under 5 seconds, {n} times")
        }
        Metric::NewYearDays => format!("Study on New Year's Day {n} times"),
        Metric::Anniversaries => format!("Study on the anniversary of your first review {n} times"),
        Metric::Years => format!("Keep going for {n} years since your first review"),
    }
}

fn achievement_xp(metric: Metric, threshold: u64) -> u64 {
    let tier = ACHIEVEMENTS
        .iter()
        .filter(|d| d.metric as u8 == metric as u8 && d.threshold <= threshold)
        .count() as u64;
    100 * tier
}

#[derive(Serialize, Clone, Debug)]
pub struct QuestView {
    pub title: String,
    pub progress: u64,
    pub target: u64,
    pub done: bool,
    pub reward: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct AchievementView {
    pub id: String,
    pub title: String,
    pub description: String,
    pub reward: u64,
    pub progress: u64,
    pub target: u64,
    pub unlocked: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct HeatCell {
    pub date: String,
    pub reviews: u64,
    /// Of `reviews`, those observed without the review log, whose duration is not known.
    pub observed: u64,
    /// Review minutes that day, rounded down, as the streak minimum counts them.
    pub minutes: u64,
    /// The minutes the day needed to count toward the streak; 0 when any review counted.
    pub streak_minutes: u64,
    pub xp: u64,
    /// A freeze or a clock change kept the streak through the day.
    pub frozen: bool,
    pub state: DayState,
}

/// One encouraging message, with the key that keeps it to once a day.
#[derive(Debug, Clone, PartialEq)]
pub struct Nudge {
    pub key: String,
    pub title: String,
    pub body: String,
}

/// What is within reach right now: a place on the board, a personal best, a level.
/// Silent outside waking hours and on days without a single review, so nothing
/// here ever tells someone to start studying.
pub fn nudges(profile: &Profile, ahead: Option<(&str, u64)>) -> Vec<Nudge> {
    if profile.today.reviews == 0
        || profile.local_hour < NUDGE_FROM_HOUR
        || profile.local_hour >= NUDGE_UNTIL_HOUR
    {
        return Vec::new();
    }
    let cheer = |offset: usize| {
        CHEERS[(seed_of(&profile.user) as usize + profile.day as usize + offset) % CHEERS.len()]
    };
    let per_review = (profile.today.xp as f64 / profile.today.reviews as f64).max(1.0);
    let reviews_for = |xp: u64| (xp as f64 / per_review).ceil() as u64;
    let mut nudges = Vec::new();

    if let Some((who, their_xp)) = ahead {
        let gap = their_xp.saturating_sub(profile.week_xp);
        if (1..=WITHIN_REACH).contains(&gap) {
            nudges.push(Nudge {
                key: format!("nudge:place:{}", profile.day),
                title: cheer(0).into(),
                body: format!(
                    "{gap} XP behind {who} this week, about {} more {}.",
                    reviews_for(gap),
                    plural(reviews_for(gap), "review", "reviews")
                ),
            });
        }
    }

    let best = profile.records.day.xp;
    let short_of_best = best.saturating_sub(profile.today.xp);
    if (1..=WITHIN_REACH).contains(&short_of_best) {
        nudges.push(Nudge {
            key: format!("nudge:record:{}", profile.day),
            title: cheer(1).into(),
            body: format!(
                "{short_of_best} XP from your best 24 hours ({best} XP), about {} more {}.",
                reviews_for(short_of_best),
                plural(reviews_for(short_of_best), "review", "reviews")
            ),
        });
    }

    let to_level = profile.xp_for_next.saturating_sub(profile.xp_into_level);
    if (1..=WITHIN_REACH).contains(&to_level) {
        nudges.push(Nudge {
            key: format!("nudge:level:{}", profile.day),
            title: cheer(2).into(),
            body: format!("Level {} is {to_level} XP away.", profile.level + 1),
        });
    }
    nudges
}

fn plural(count: u64, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

/// The best a player has ever managed within one window: from its first to its last review.
#[derive(Serialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Record {
    pub xp: u64,
    pub reviews: u64,
    pub at: i64,
    pub until: i64,
}

/// Personal bests over rolling windows: 1 hour, 24 hours, 7, 30 and 365 days.
#[derive(Serialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Records {
    pub hour: Record,
    pub day: Record,
    pub week: Record,
    pub month: Record,
    pub year: Record,
}

impl Records {
    pub const NAMES: [&'static str; 5] = ["hour", "day", "week", "month", "year"];
    pub const WINDOWS_MS: [i64; 5] = [3_600_000, DAY_MS, 7 * DAY_MS, 30 * DAY_MS, 365 * DAY_MS];
    pub const TITLES: [&'static str; 5] = [
        "New best hour!",
        "New best 24 hours!",
        "New best 7 days!",
        "New best 30 days!",
        "New best 365 days!",
    ];
    pub const SPANS: [&'static str; 5] = ["one hour", "24 hours", "7 days", "30 days", "365 days"];

    pub fn get(&self, window: &str) -> Record {
        match window {
            "hour" => self.hour,
            "week" => self.week,
            "month" => self.month,
            "year" => self.year,
            _ => self.day,
        }
    }
}

/// The best rolling window of `window_ms` over time-ordered `(at, xp, reviews)` entries.
fn best_window(entries: &[(i64, f64, u64)], window_ms: i64) -> Record {
    let mut best = Record::default();
    let mut xp = 0.0;
    let mut reviews = 0;
    let mut start = 0;
    for (at, gained, count) in entries {
        xp += gained;
        reviews += count;
        while entries[start].0 <= at - window_ms {
            xp -= entries[start].1;
            reviews -= entries[start].2;
            start += 1;
        }
        let rounded = xp.round() as u64;
        if rounded > best.xp {
            best = Record {
                xp: rounded,
                reviews,
                at: entries[start].0,
                until: *at,
            };
        }
    }
    best
}

/// Reviews as they were earned, plus each day's bonus XP (quests, achievements,
/// streak) at that day's last review, so rolling windows add up to the days they cover.
fn timeline(
    earned: &[(i64, f64)],
    day_xp: &BTreeMap<i64, u64>,
    clock: &ClockHistory,
) -> Vec<(i64, f64, u64)> {
    let mut entries = Vec::with_capacity(earned.len() + day_xp.len());
    let mut index = 0;
    let mut walk = DayWalk::new(clock);
    while index < earned.len() {
        let day = walk.day(earned[index].0);
        let mut reviewed = 0.0;
        while index < earned.len() && walk.peek(earned[index].0) == day {
            entries.push((earned[index].0, earned[index].1, 1));
            reviewed += earned[index].1;
            index += 1;
        }
        let bonus = day_xp.get(&day).map_or(0.0, |xp| *xp as f64) - reviewed.round();
        if bonus > 0.0 {
            entries.push((earned[index - 1].0, bonus, 0));
        }
    }
    entries
}

/// XP earned in each leaderboard period. The hour counts review XP only, without
/// the quest, achievement and streak bonuses that land on a whole Anki day.
#[derive(Serialize, Clone, Debug, Default)]
pub struct Periods {
    pub hour: u64,
    pub day: u64,
    pub week: u64,
    pub month: u64,
    pub year: u64,
    pub all: u64,
}

impl Periods {
    pub const NAMES: [&'static str; 6] = ["hour", "day", "week", "month", "year", "all"];

    pub fn get(&self, period: &str) -> u64 {
        match period {
            "hour" => self.hour,
            "day" => self.day,
            "month" => self.month,
            "year" => self.year,
            "all" => self.all,
            _ => self.week,
        }
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Today {
    /// When today began (ms): reviews from then until `day_ends_at` count toward today.
    pub starts_at: i64,
    pub reviews: u64,
    /// Of `reviews`, those observed without the review log, whose duration is not known.
    pub observed: u64,
    /// Review time today, exact, which `minutes` rounds down. Clients add reviews that
    /// are not uploaded yet to it before comparing with `streak_minutes`.
    pub time_ms: i64,
    pub minutes: u64,
    /// Review minutes today needs to count toward the streak; 0 when any review counts.
    pub streak_minutes: u64,
    pub xp: u64,
    pub max_combo: u64,
    pub current_combo: u64,
    pub new_cards: u64,
}

impl Today {
    /// Whether today already counts toward the streak.
    pub fn counts(&self) -> bool {
        self.reviews > 0 && (self.minutes >= self.streak_minutes || self.observed > 0)
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Lifetime {
    pub reviews: u64,
    pub hours: u64,
    pub days_active: u64,
    pub best_streak: u64,
    /// When the longest streak ran out, and the first day ever studied.
    pub best_streak_at: i64,
    pub first_day_at: i64,
    pub best_day: u64,
    pub best_combo: u64,
    pub quests: u64,
    /// Hard cards learned at last; see [`conquests`].
    pub conquered: u64,
    /// Leeches among them, each card once; see [`leeches_tamed`]. Unlocks Leech-kun.
    #[serde(skip)]
    pub leeches_tamed: u64,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub key: String,
    pub title: String,
    pub body: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct HistoryDay {
    /// UTC start of the player's Anki day.
    pub at: i64,
    /// The day's date on the player's own clock; competition periods credit it to this date.
    pub date: String,
    pub xp: u64,
    pub reviews: u64,
    /// Of `reviews`, those observed without the review log, whose duration is not known.
    pub observed: u64,
    pub time_ms: i64,
    pub new_cards: u64,
    pub streak: u64,
    pub frozen: bool,
    /// The minutes the day needed to count toward the streak; 0 when any review counted.
    pub streak_minutes: u64,
    pub state: DayState,
}

#[derive(Serialize, Clone, Debug)]
pub struct Profile {
    pub user: String,
    pub display: String,
    pub level: u64,
    pub xp_total: u64,
    pub xp_into_level: u64,
    pub xp_for_next: u64,
    pub week_xp: u64,
    pub periods: Periods,
    /// Whether each period's XP includes observed answers.
    pub xp_sources: XpSources,
    pub records: Records,
    pub streak: u64,
    pub streak_state: StreakState,
    pub freezes: u32,
    pub stored_freezes: u32,
    pub freezes_enabled: bool,
    pub freeze_earned_today: bool,
    pub at_risk: bool,
    /// Whether today is one of the player's rest days, for the server's reminders.
    #[serde(skip)]
    pub rest_day: bool,
    pub day_ends_at: i64,
    pub streak_warning: Option<crate::feedback::Notice>,
    pub local_hour: i64,
    pub today: Today,
    pub lifetime: Lifetime,
    pub quests: Vec<QuestView>,
    pub achievements: Vec<AchievementView>,
    pub heatmap: Vec<HeatCell>,
    /// The latest hard cards learned at last, newest first.
    pub conquests: Vec<Conquest>,
    pub last_review_id: i64,
    #[serde(skip)]
    pub day: i64,
    #[serde(skip)]
    pub events: Vec<Event>,
    #[serde(skip)]
    pub history: Vec<HistoryDay>,
    /// The daily goal and today's progress, in the owner's view only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<crate::goals::GoalView>,
    /// The week the player's current day counts toward when it is not the one the board
    /// shows; left out while it is. See [`OwnWeek`].
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub own_week: Option<OwnWeek>,
}

impl Profile {
    /// XP of the week the player's current day counts toward, today's included.
    pub fn own_week_xp(&self) -> u64 {
        match self.own_week {
            None => self.week_xp,
            Some(OwnWeek::Closing(closing)) => closing.xp,
            Some(OwnWeek::Next(next)) => next.xp,
        }
    }
}

pub fn date_string(day: i64) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil(day: i64) -> (i64, i64, i64) {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn seed_of(user: &str) -> u64 {
    user.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn round_to(x: f64, step: u64) -> u64 {
    ((x / step as f64).round() as u64) * step
}

fn gen_quests(seed: u64, day: i64, recent: &VecDeque<DayStats>) -> Vec<Quest> {
    let n = recent.len().max(1) as f64;
    let avg = |f: fn(&DayStats) -> f64| recent.iter().map(f).sum::<f64>() / n;
    let reviews = avg(|s| s.reviews as f64).max(20.0);
    let minutes = avg(|s| s.time_ms as f64 / 60_000.0).max(5.0);
    let mature = avg(|s| s.mature as f64);
    let new_cards = avg(|s| s.new_cards as f64);

    let mut rng = mix(seed ^ day as u64);
    let mut next = move || {
        rng = mix(rng);
        rng
    };
    let factor = [0.8, 1.0, 1.2][(next() % 3) as usize];
    let review_target = round_to(reviews * factor, 5).max(10);

    let mut pool = vec![
        Quest {
            kind: QuestKind::Minutes,
            target: (minutes * factor).round().max(5.0) as u64,
        },
        Quest {
            kind: QuestKind::Combo,
            target: [20, 30, 50][(next() % 3) as usize].min(review_target),
        },
        Quest {
            kind: QuestKind::Sessions,
            target: 2,
        },
        Quest {
            kind: QuestKind::BeforeNoon,
            target: round_to(reviews * 0.3, 5).max(5),
        },
    ];
    if mature >= 5.0 {
        pool.push(Quest {
            kind: QuestKind::Mature,
            target: round_to(mature * 0.8, 5).max(5),
        });
    }
    if new_cards >= 1.0 {
        pool.push(Quest {
            kind: QuestKind::NewCards,
            target: (new_cards.round() as u64).max(3),
        });
    }

    let mut quests = vec![Quest {
        kind: QuestKind::Reviews,
        target: review_target,
    }];
    for _ in 0..2 {
        let i = (next() % pool.len() as u64) as usize;
        quests.push(pool.swap_remove(i));
    }
    quests
}

#[cfg(test)]
fn collect_days(
    reviews: &[Review],
    clock: &Clock,
) -> (BTreeMap<i64, DayStats>, u64, Vec<(i64, f64)>) {
    collect_days_weighted(
        exact(reviews),
        &ClockHistory::single(*clock),
        0,
        ReviewWeighting::Flat,
    )
}

/// Review log rows as answers the game counts.
fn exact(reviews: &[Review]) -> impl Iterator<Item = (&Review, Source)> {
    reviews.iter().map(|review| (review, Source::Exact))
}

fn collect_days_with_quests<'a>(
    answers: impl Iterator<Item = (&'a Review, Source)>,
    clock: &ClockHistory,
    seed: u64,
) -> (BTreeMap<i64, DayStats>, u64, Vec<(i64, f64)>) {
    collect_days_weighted(answers, clock, seed, review_weighting())
}

/// Each day's stats, the combo at the last answer, and the XP of every answer. Only exact
/// answers have a duration and spacing, so only they make sessions and combos; an answer whose
/// time of day is not known counts toward no quest or achievement about the time of day.
fn collect_days_weighted<'a>(
    study: impl Iterator<Item = (&'a Review, Source)>,
    clock: &ClockHistory,
    seed: u64,
    weighting: ReviewWeighting,
) -> (BTreeMap<i64, DayStats>, u64, Vec<(i64, f64)>) {
    let mut days: BTreeMap<i64, DayStats> = BTreeMap::new();
    let mut earned: Vec<(i64, f64)> = Vec::new();
    let mut seen = HashSet::new();
    let mut combo = 0u64;
    let mut session_ms = 0i64;
    let mut prev: Option<(i64, i64)> = None;
    let mut counted_day = None;
    let mut recent = VecDeque::new();
    let mut quests = Vec::new();
    let mut answers: HashMap<i64, i32> = HashMap::new();
    let mut walk = DayWalk::new(clock);
    for (r, source) in study {
        let day = walk.day(r.id);
        let hour = clock.hour(r.id);
        if counted_day != Some(day) {
            answers.clear();
            if let Some(previous) = counted_day.and_then(|d| days.get(&d)) {
                recent.push_back(previous.clone());
                if recent.len() > RECENT_DAYS {
                    recent.pop_front();
                }
            }
            quests = gen_quests(seed, day, &recent);
            counted_day = Some(day);
        }
        let s = days.entry(day).or_default();
        s.reviews += 1;
        let answer_combo = if source == Source::Exact {
            let continues = prev.is_some_and(|(d, id)| d == day && r.id - id < SESSION_GAP_MS);
            if continues {
                combo += 1;
                session_ms += r.time_ms;
            } else {
                combo = 1;
                session_ms = r.time_ms;
                s.sessions += 1;
            }
            prev = Some((day, r.id));
            s.time_ms += r.time_ms;
            s.max_combo = s.max_combo.max(combo);
            s.longest_session_ms = s.longest_session_ms.max(session_ms);
            combo
        } else {
            s.observed += 1;
            0
        };
        s.max_ivl = s.max_ivl.max(r.last_ivl);
        if r.kind == 2 {
            s.relearns += 1;
        }
        if source != Source::Counted && seen.insert(r.cid) {
            s.first_seen += 1;
            if r.kind == 0 {
                s.new_cards += 1;
            }
        }
        if r.last_ivl >= MATURE_IVL {
            s.mature += 1;
        }
        let morning = hour >= clock.at(r.id).rollover_hour;
        if source.timed() && morning && hour < 12 {
            s.before_noon += 1;
        }
        if source.timed() && morning && hour < 7 {
            s.early = true;
        }
        if source.timed() && (hour >= 23 || !morning) {
            s.late = true;
        }
        let decay = match weighting {
            ReviewWeighting::Flat => 1.0,
            ReviewWeighting::Diminishing if source == Source::Counted => 1.0,
            ReviewWeighting::Diminishing => {
                let again = answers.entry(r.cid).or_insert(0);
                *again += 1;
                REPEAT_DECAY.powi(*again - 1)
            }
        };
        let xp = review_base_xp_with(r, weighting)
            * decay
            * (1.0 + answer_combo.min(100) as f64 / 200.0);
        s.review_xp += xp;
        earned.push((r.id, xp));
        if s.quests_completed_at.is_none() && quests.iter().all(|q| q.progress(s) >= q.target) {
            s.quests_completed_at = Some(r.id);
        }
    }
    (days, combo, earned)
}

#[cfg(test)]
pub fn compute(
    user: &str,
    display: &str,
    reviews: &[Review],
    clock: &Clock,
    week: &Week,
    now_ms: i64,
) -> Profile {
    compute_with_freezes(
        user,
        display,
        reviews,
        clock,
        week,
        now_ms,
        &FreezePolicy::default(),
    )
}

/// A profile read against one clock held for all of time. Production reads a
/// player's [`ClockHistory`] through [`compute_observed`]; this is the
/// single-clock shorthand the tests are written against.
#[cfg(test)]
pub fn compute_with_freezes(
    user: &str,
    display: &str,
    reviews: &[Review],
    clock: &Clock,
    week: &Week,
    now_ms: i64,
    freeze_policy: &FreezePolicy,
) -> Profile {
    compute_with_history(
        user,
        display,
        reviews,
        &ClockHistory::single(*clock),
        week,
        now_ms,
        freeze_policy,
    )
}

/// [`compute_observed`] without observed study: the review rows only, for tests.
#[cfg(test)]
pub fn compute_with_history(
    user: &str,
    display: &str,
    reviews: &[Review],
    clock: &ClockHistory,
    week: &Week,
    now_ms: i64,
    freeze_policy: &FreezePolicy,
) -> Profile {
    compute_observed(
        user,
        display,
        reviews,
        &Observed::default(),
        clock,
        week,
        now_ms,
        freeze_policy,
    )
}

/// A player's profile from their review rows and the study a client observed without the
/// review log.
#[allow(clippy::too_many_arguments)]
pub fn compute_observed(
    user: &str,
    display: &str,
    reviews: &[Review],
    observed: &Observed,
    clock: &ClockHistory,
    week: &Week,
    now_ms: i64,
    freeze_policy: &FreezePolicy,
) -> Profile {
    compute_with_rules(
        user,
        display,
        reviews,
        observed,
        clock,
        week,
        now_ms,
        freeze_policy,
        streak_minutes_for(user),
    )
}

/// [`compute_observed`] with an explicit streak rule instead of the server's.
#[allow(clippy::too_many_arguments)]
pub fn compute_with_rules(
    user: &str,
    display: &str,
    reviews: &[Review],
    observed: &Observed,
    clock: &ClockHistory,
    week: &Week,
    now_ms: i64,
    freeze_policy: &FreezePolicy,
    streak_minutes: u32,
) -> Profile {
    // Observed study joins the review log rows it does not duplicate. Players without any
    // keep their rows as they are, without a copy.
    let merged = (!observed.is_empty()).then(|| merge(reviews, observed, clock));
    let (days, last_combo, earned) = match &merged {
        Some(merged) => collect_days_with_quests(
            merged.iter().map(|answer| (&answer.review, answer.source)),
            clock,
            seed_of(user),
        ),
        None => collect_days_with_quests(exact(reviews), clock, seed_of(user)),
    };
    let today = clock.day(now_ms);
    let legacy_until = freeze_policy.legacy_until.map(|at| clock.day(at));
    let seed = seed_of(user);
    let first = days.keys().next().copied().unwrap_or(today);
    let skipped = clock.skipped_days();

    let mut totals = Totals::default();
    let mut streak = 0u64;
    let mut best_streak_day = first;
    let mut freezes = 0u32;
    let mut freeze_earned_today = false;
    let mut frozen = BTreeSet::new();
    let mut rested = skipped.clone();
    let mut recent: VecDeque<DayStats> = VecDeque::new();
    let mut unlocked: Vec<Option<i64>> = vec![None; ACHIEVEMENTS.len()];
    let mut day_xp: BTreeMap<i64, u64> = BTreeMap::new();
    let mut xp_total = 0u64;
    let mut today_quests = Vec::new();
    let mut events = Vec::new();
    let mut history = Vec::new();
    let empty = DayStats::default();
    let (first_year, first_month, first_date) = civil(first);
    let mut month = (first_year, first_month);
    let mut month_reviews = 0u64;
    let mut last_active: Option<i64> = None;

    let needed_ms = i64::from(streak_minutes) * ankiquest_rules::MINUTE_MS;
    for day in first..=today {
        let phase = if legacy_until.is_some_and(|cutoff| day < cutoff) {
            HistoryPhase::Legacy
        } else if legacy_until == Some(day) {
            HistoryPhase::Cutover
        } else {
            HistoryPhase::Current
        };
        let stats = days.get(&day);
        // A day with observed answers counts: their duration is not known.
        let counts = stats.is_some_and(|s| {
            ankiquest_rules::meets_minimum(s.reviews, s.time_ms, needed_ms) || s.observed > 0
        });
        let (year, month_of_year, date) = civil(day);
        if (year, month_of_year) != month {
            month = (year, month_of_year);
            month_reviews = 0;
        }
        totals.years = ((day - first) / 365) as u64;
        if let Some(s) = stats {
            month_reviews += s.reviews;
            totals.best_month = totals.best_month.max(month_reviews);
            totals.relearns += s.relearns;
            totals.max_ivl = totals.max_ivl.max(s.max_ivl.max(0) as u64);
            totals.distinct_cards += s.first_seen;
            totals.longest_session_ms = totals.longest_session_ms.max(s.longest_session_ms);
            totals.max_sessions = totals.max_sessions.max(s.sessions);
            totals.weekend_days += u64::from(is_weekend(day));
            totals.fast_days += u64::from(s.reviews >= 100 && s.time_ms < s.reviews as i64 * 5_000);
            totals.new_year_days += u64::from(month_of_year == 1 && date == 1);
            totals.anniversaries +=
                u64::from(year > first_year && month_of_year == first_month && date == first_date);
            if last_active.is_some_and(|last| day - last >= 30) {
                totals.comebacks += 1;
            }
            last_active = Some(day);
        }
        let step = advance_history_day(
            StreakBank { streak, freezes },
            HistoryDay {
                phase,
                counts,
                ended: day != today,
                clock_skipped: skipped.contains(&day),
                rest_day: freeze_policy.rest_days.include(day),
                protection: freeze_policy.on(),
            },
        );
        streak = step.bank.streak;
        freezes = step.bank.freezes;
        match step.coverage {
            HistoryCoverage::Counted => {
                if streak > totals.best_streak {
                    totals.best_streak = streak;
                    best_streak_day = day;
                }
            }
            HistoryCoverage::ClockSkipped => {
                frozen.insert(day);
            }
            HistoryCoverage::Rested => {
                frozen.insert(day);
                rested.insert(day);
            }
            HistoryCoverage::FreezeSpent => {
                frozen.insert(day);
                totals.freezes_used += 1;
            }
            HistoryCoverage::Open | HistoryCoverage::Broken => {}
        }

        let quests = gen_quests(seed, day, &recent);
        let mut xp = 0u64;
        if let Some(s) = stats {
            xp += (s.review_xp * (1.0 + streak.min(30) as f64 / 100.0)).round() as u64;
            let done = quests.iter().filter(|q| q.progress(s) >= q.target).count() as u64;
            xp += done * QUEST_XP;
            totals.quests += done;
            if done == quests.len() as u64 {
                xp += ALL_QUESTS_XP;
                totals.perfect_days += 1;
                // The first completion is the only earning opportunity that day,
                // including when protection is off or the bank is already full.
                let award = award_quest_freeze(
                    freezes,
                    QuestFreezeDay {
                        phase,
                        protection: freeze_policy.on(),
                        completed: s.quests_completed_at.is_some_and(|at| at <= now_ms),
                    },
                );
                freezes = award.freezes;
                if award.earned {
                    freeze_earned_today = day == today;
                }
            }
            totals.reviews += s.reviews;
            totals.time_ms += s.time_ms;
            totals.mature += s.mature;
            totals.new_cards += s.new_cards;
            totals.best_day = totals.best_day.max(s.reviews);
            totals.best_combo = totals.best_combo.max(s.max_combo);
            totals.early_days += u64::from(s.early);
            totals.late_days += u64::from(s.late);
            totals.days_active += 1;
            recent.push_back(s.clone());
            if recent.len() > RECENT_DAYS {
                recent.pop_front();
            }
        }
        for (i, d) in ACHIEVEMENTS.iter().enumerate() {
            if unlocked[i].is_none() && totals.value(d.metric) >= d.threshold {
                unlocked[i] = Some(day);
                xp += achievement_xp(d.metric, d.threshold);
            }
        }
        if day == today {
            let s = stats.unwrap_or(&empty);
            for (i, q) in quests.iter().enumerate() {
                let progress = q.progress(s);
                let view = QuestView {
                    title: q.title(),
                    progress: progress.min(q.target),
                    target: q.target,
                    done: progress >= q.target,
                    reward: QUEST_XP,
                };
                if view.done {
                    events.push(Event {
                        key: format!("quest:{day}:{i}"),
                        title: english("Quest complete", &[]),
                        body: format!("{} (+{QUEST_XP} XP)", view.title),
                    });
                }
                today_quests.push(view);
            }
        }
        xp_total += xp;
        let s = stats.unwrap_or(&empty);
        history.push(HistoryDay {
            at: clock.day_start_ms(day),
            date: date_string(day),
            xp,
            reviews: s.reviews,
            observed: s.observed,
            time_ms: s.time_ms,
            new_cards: s.new_cards,
            streak,
            frozen: frozen.contains(&day),
            streak_minutes: u64::from(streak_minutes),
            state: DayState::of(
                s.reviews,
                s.time_ms,
                needed_ms,
                s.observed,
                frozen.contains(&day),
                rested.contains(&day),
            ),
        });
        if xp > 0 {
            day_xp.insert(day, xp);
        }
    }

    let (level, xp_into_level, xp_for_next) = level_for(xp_total);
    if level > 1 {
        events.push(Event {
            key: format!("level:{level}"),
            title: english("Level {0}", &[&level.to_string()]),
            body: english(
                "You reached level {0} with {1} XP.",
                &[&level.to_string(), &xp_total.to_string()],
            ),
        });
    }

    let achievements = ACHIEVEMENTS
        .iter()
        .zip(&unlocked)
        .map(|(d, at)| {
            let id = format!("{:?}-{}", d.metric, d.threshold).to_lowercase();
            let reward = achievement_xp(d.metric, d.threshold);
            if at.is_some() {
                events.push(Event {
                    key: format!("achievement:{id}"),
                    title: format!("Achievement: {}", d.title),
                    body: format!("{} (+{reward} XP)", describe(d.metric, d.threshold)),
                });
            }
            AchievementView {
                id,
                title: d.title.into(),
                description: describe(d.metric, d.threshold),
                reward,
                progress: totals.value(d.metric).min(d.threshold),
                target: d.threshold,
                unlocked: at.map(date_string),
            }
        })
        .collect();

    let heatmap = (today - HEATMAP_DAYS + 1..=today)
        .map(|day| {
            let (reviews, time_ms, observed) = days
                .get(&day)
                .map_or((0, 0, 0), |s| (s.reviews, s.time_ms, s.observed));
            HeatCell {
                date: date_string(day),
                reviews,
                observed,
                minutes: (time_ms.max(0) / 60_000) as u64,
                streak_minutes: u64::from(streak_minutes),
                xp: day_xp.get(&day).copied().unwrap_or(0),
                frozen: frozen.contains(&day),
                state: DayState::of(
                    reviews,
                    time_ms,
                    needed_ms,
                    observed,
                    frozen.contains(&day),
                    rested.contains(&day),
                ),
            }
        })
        .collect();

    // A day counts toward the week, month and year of its own date. The week is the one
    // the board shows; month and year are the player's own current ones.
    let board_monday = week.monday(now_ms);
    let own_monday = monday_of(today);
    let (this_year, this_month, _) = civil(today);
    let in_period = |days_back: i64, matches: &dyn Fn(i64) -> bool| -> u64 {
        day_xp
            .range(today - days_back..=today)
            .filter(|(d, _)| matches(**d))
            .map(|(_, xp)| xp)
            .sum()
    };
    let week_xp = in_period(9, &|day| monday_of(day) == board_monday);
    let periods = Periods {
        hour: earned
            .iter()
            .filter(|(at, _)| *at > now_ms - 3_600_000 && *at <= now_ms)
            .map(|(_, xp)| xp)
            .sum::<f64>()
            .round() as u64,
        day: day_xp.get(&today).copied().unwrap_or(0),
        week: week_xp,
        month: in_period(40, &|day| {
            let (year, month, _) = civil(day);
            (year, month) == (this_year, this_month)
        }),
        year: in_period(400, &|day| civil(day).0 == this_year),
        all: xp_total,
    };

    // Which periods' XP includes observed answers, so boards can mark it.
    let observed_days: BTreeSet<i64> = days
        .iter()
        .filter(|(_, s)| s.observed > 0)
        .map(|(day, _)| *day)
        .collect();
    let observed_in = |days_back: i64, matches: &dyn Fn(i64) -> bool| -> XpSource {
        if observed_days
            .range(today - days_back..=today)
            .any(|day| matches(*day))
        {
            XpSource::Observed
        } else {
            XpSource::Exact
        }
    };
    let observed_hour = merged.iter().flatten().any(|answer| {
        answer.source != Source::Exact
            && answer.review.id > now_ms - 3_600_000
            && answer.review.id <= now_ms
    });
    let xp_sources = XpSources {
        hour: if observed_hour {
            XpSource::Observed
        } else {
            XpSource::Exact
        },
        day: observed_in(0, &|_| true),
        week: observed_in(9, &|day| monday_of(day) == board_monday),
        month: observed_in(40, &|day| {
            let (year, month, _) = civil(day);
            (year, month) == (this_year, this_month)
        }),
        year: observed_in(400, &|day| civil(day).0 == this_year),
        all: if observed_days.is_empty() {
            XpSource::Exact
        } else {
            XpSource::Observed
        },
    };

    // The hour counts reviews only: a day's bonus would land in it as one lump.
    let reviewed: Vec<(i64, f64, u64)> = earned.iter().map(|(at, xp)| (*at, *xp, 1)).collect();
    let everything = timeline(&earned, &day_xp, clock);
    let best = |window: usize, entries: &[(i64, f64, u64)]| {
        best_window(entries, Records::WINDOWS_MS[window])
    };
    let records = Records {
        hour: best(0, &reviewed),
        day: best(1, &everything),
        week: best(2, &everything),
        month: best(3, &everything),
        year: best(4, &everything),
    };
    let today_start = clock.day_start_ms(today);
    let studied_today = days.contains_key(&today);
    let streak_minutes = u64::from(streak_minutes);
    let today_met = days
        .get(&today)
        .is_some_and(|s| ankiquest_rules::meets_minimum(s.reviews, s.time_ms, needed_ms));
    let today_counts = today_met || days.get(&today).is_some_and(|s| s.observed > 0);
    for window in 0..Records::NAMES.len() {
        let entries = if window == 0 { &reviewed } else { &everything };
        let history_long_enough = entries
            .first()
            .is_some_and(|(at, _, _)| *at <= now_ms - Records::WINDOWS_MS[window]);
        if !studied_today || !history_long_enough {
            continue;
        }
        let before = best(
            window,
            &entries[..entries.partition_point(|(at, _, _)| *at < today_start)],
        );
        let now = records.get(Records::NAMES[window]);
        if before.xp > 0 && now.xp > before.xp && now.until >= today_start {
            events.push(Event {
                key: format!("record:{}:{today}", Records::NAMES[window]),
                title: Records::TITLES[window].into(),
                body: format!(
                    "{} XP in {}, beating your old best of {} XP.",
                    now.xp,
                    Records::SPANS[window],
                    before.xp
                ),
            });
        }
    }
    if today_counts
        && streak_milestone(streak)
        && !ACHIEVEMENTS
            .iter()
            .any(|d| matches!(d.metric, Metric::Streak) && d.threshold == streak)
    {
        events.push(Event {
            key: format!("streak:{}:{streak}", today - streak as i64 + 1),
            title: english("{0}-day streak!", &[&streak.to_string()]),
            body: english(
                "You have studied {0} days in a row.",
                &[&streak.to_string()],
            ),
        });
    }
    if today_counts {
        events.push(Event {
            key: format!("secured:{today}"),
            title: english("Streak secured!", &[]),
            body: english(
                "Today counts toward your {0}-day streak.",
                &[&streak.to_string()],
            ),
        });
    }

    let all_conquests = conquests(reviews, now_ms);
    events.extend(
        all_conquests
            .iter()
            .filter(|c| now_ms - c.at <= ANNOUNCE_CONQUESTS_MS)
            .map(conquest_event),
    );
    let conquered = all_conquests.len() as u64;
    let tamed = leeches_tamed(&all_conquests);
    let recent_conquests: Vec<Conquest> = all_conquests
        .into_iter()
        .rev()
        .take(RECENT_CONQUESTS)
        .collect();

    let now = days.get(&today).unwrap_or(&empty);
    let rest_day = freeze_policy.rest_days.include(today);
    let at_risk = streak > 0 && !today_counts && !rest_day;
    let day_ends_at = clock.day_start_ms(today + 1);
    let effective_freezes = if freeze_policy.on() { freezes } else { 0 };
    // Around the board's switch the current day can count toward a week the board does not
    // show: the one it has just left, or the one it has yet to reach.
    let own_xp = in_period(9, &|day| monday_of(day) == own_monday);
    let own_week = match own_monday.cmp(&board_monday) {
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Less => Some(OwnWeek::Closing(ClosingWeek {
            xp: own_xp,
            ends_at: clock.day_start_ms(own_monday + 7),
        })),
        std::cmp::Ordering::Greater => Some(OwnWeek::Next(NextWeek {
            xp: own_xp,
            starts_at: week.end_after(now_ms),
        })),
    };
    let streak_state = if today_met {
        StreakState::Studied
    } else if today_counts {
        StreakState::Unverified
    } else if frozen.contains(&(today - 1)) && !freeze_policy.rest_days.include(today - 1) {
        // Freezes cover ended days. Today's unstudied day is still open.
        StreakState::Protected
    } else {
        StreakState::Pending
    };
    Profile {
        user: user.into(),
        display: display.into(),
        level,
        xp_total,
        xp_into_level,
        xp_for_next,
        week_xp,
        periods,
        xp_sources,
        records,
        streak,
        streak_state,
        freezes: effective_freezes,
        stored_freezes: freezes,
        freezes_enabled: freeze_policy.on(),
        freeze_earned_today,
        at_risk,
        rest_day,
        day_ends_at,
        streak_warning: at_risk.then(|| {
            crate::feedback::streak_warning(
                streak,
                effective_freezes,
                day_ends_at,
                now_ms,
                (streak_minutes > 0).then_some(((now.time_ms / 60_000) as u64, streak_minutes)),
            )
        }),
        local_hour: clock.hour(now_ms),
        today: Today {
            starts_at: today_start,
            reviews: now.reviews,
            observed: now.observed,
            time_ms: now.time_ms,
            minutes: (now.time_ms / 60_000) as u64,
            streak_minutes,
            xp: day_xp.get(&today).copied().unwrap_or(0),
            max_combo: now.max_combo,
            current_combo: if reviews.last().is_some_and(|r| clock.day(r.id) == today) {
                last_combo
            } else {
                0
            },
            new_cards: now.new_cards,
        },
        lifetime: Lifetime {
            reviews: totals.reviews,
            hours: (totals.time_ms / 3_600_000) as u64,
            days_active: totals.days_active,
            best_streak_at: clock.day_start_ms(best_streak_day),
            first_day_at: clock.day_start_ms(first),
            best_streak: totals.best_streak,
            best_day: totals.best_day,
            best_combo: totals.best_combo,
            quests: totals.quests,
            conquered,
            leeches_tamed: tamed,
        },
        quests: today_quests,
        achievements,
        heatmap,
        conquests: recent_conquests,
        last_review_id: reviews.last().map_or(0, |r| r.id),
        day: today,
        events,
        history,
        goal: None,
        own_week,
    }
}

/// The moment the daily goal is reached, with today's reviews and minutes.
pub fn goal_event(day: i64, reviews: u64, minutes: u64) -> Event {
    Event {
        key: format!("goal:{day}"),
        title: english("Daily goal reached!", &[]),
        body: english(
            match (reviews == 1, minutes == 1) {
                (true, true) => phrase("{0} card today in {1} minute."),
                (true, false) => phrase("{0} card today in {1} minutes."),
                (false, true) => phrase("{0} cards today in {1} minute."),
                (false, false) => phrase("{0} cards today in {1} minutes."),
            },
            &[&reviews.to_string(), &minutes.to_string()],
        ),
    }
}

/// Lapses before a card counts as hard to learn, and before Anki calls it a leech by default.
pub const HARD_LAPSES: u32 = 4;
pub const LEECH_LAPSES: u32 = 8;
const RECENT_CONQUESTS: usize = 12;
/// Older conquests are listed but not announced, so resending a history that now
/// carries intervals does not celebrate cards learned long ago.
const ANNOUNCE_CONQUESTS_MS: i64 = 2 * DAY_MS;
/// Without the new interval, a pass is trusted once no relearning step followed it for this long.
const UNCONFIRMED_PASS_MS: i64 = DAY_MS;

/// A card that lapsed at least [`HARD_LAPSES`] times and has since earned a mature interval.
/// It carries no card id or content: only what can be shared.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Conquest {
    /// The answer that earned the mature interval. It also names the conquest in links.
    pub at: i64,
    pub lapses: u32,
    /// Answers of the card up to and including this one.
    pub answers: u32,
    /// The card's first answer in the retained history.
    pub since: i64,
    pub leech: bool,
}

/// Hard cards learned at last, oldest first.
///
/// A lapse is a review answered Again. From clients that do not send the button, it is a
/// review answered into relearning: a negative new interval, or, from clients that do not
/// send that either, a relearning step right after the review. A card is
/// conquered when an answer gives it a mature interval after its latest lapse; without
/// the new interval, when a review finds it after a mature interval and it is not failed.
/// Without the button, lapses without relearning steps cannot be told from a pass, so they
/// go uncounted, and forks that log intraday review intervals count their passes as lapses.
pub fn conquests(reviews: &[Review], now_ms: i64) -> Vec<Conquest> {
    let mut cards: HashMap<i64, Vec<&Review>> = HashMap::new();
    for r in reviews {
        cards.entry(r.cid).or_default().push(r);
    }
    let mut found = Vec::new();
    for rows in cards.values() {
        let mut lapses = 0u32;
        let mut conquered_at = None;
        for (i, r) in rows.iter().enumerate() {
            let next = rows.get(i + 1);
            let failed = r.kind == 1
                && match (r.ease, r.ivl) {
                    (Some(ease), _) => ease == AGAIN,
                    (None, Some(ivl)) => ivl < 0,
                    (None, None) => next.is_some_and(|n| n.kind == 2),
                };
            if failed {
                lapses += 1;
                continue;
            }
            if lapses < HARD_LAPSES || conquered_at == Some(lapses) {
                continue;
            }
            let mature = match r.ivl {
                Some(ivl) => r.kind <= 2 && ivl >= MATURE_IVL,
                None => {
                    r.kind == 1
                        && r.last_ivl >= MATURE_IVL
                        && (next.is_some() || now_ms - r.id >= UNCONFIRMED_PASS_MS)
                }
            };
            if mature {
                conquered_at = Some(lapses);
                found.push(Conquest {
                    at: r.id,
                    lapses,
                    answers: i as u32 + 1,
                    since: rows[0].id,
                    leech: lapses >= LEECH_LAPSES,
                });
            }
        }
    }
    found.sort_by_key(|c| c.at);
    found
}

/// How many cards were tamed as leeches. A leech that lapses again can be tamed again; it
/// counts once. A card's first answer in the history is a review id, so it names the card.
fn leeches_tamed(conquests: &[Conquest]) -> u64 {
    let cards: HashSet<i64> = conquests
        .iter()
        .filter(|c| c.leech)
        .map(|c| c.since)
        .collect();
    cards.len() as u64
}

pub(crate) fn conquest_event(c: &Conquest) -> Event {
    Event {
        key: format!("conquered:{}", c.at),
        title: if c.leech {
            english("Leech tamed", &[])
        } else {
            english("Card conquered", &[])
        },
        body: english(
            "A card you forgot {0} times now stays with you for weeks.",
            &[&c.lapses.to_string()],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn a_card_forgotten_four_times_is_conquered_when_it_earns_a_mature_interval() {
        let mut answers = vec![(0, 0, Some(1))];
        for _ in 0..4 {
            answers.extend(lapse(3, Some(1)));
        }
        answers.extend([(1, 1, Some(8)), (1, 8, Some(25)), (1, 25, Some(60))]);
        let reviews = card(7, &answers);
        let found = conquests(&reviews, i64::MAX / 2);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].lapses, 4);
        assert!(!found[0].leech);
        assert_eq!(found[0].at, reviews[10].id, "the answer that gave 25 days");
        assert_eq!(found[0].answers, 11);
        assert_eq!(found[0].since, reviews[0].id);

        let three: Vec<_> = card(
            8,
            &[lapse(3, Some(1)), lapse(3, Some(1)), lapse(3, Some(1))].concat(),
        )
        .into_iter()
        .chain(card(8, &[(1, 8, Some(25))]).into_iter().map(|r| Review {
            id: r.id + 99 * DAY_MS,
            ..r
        }))
        .collect();
        assert!(
            conquests(&three, i64::MAX / 2).is_empty(),
            "three lapses are not hard enough"
        );
    }

    #[test]
    fn observed_answers_never_conquer_a_card() {
        let mut answers = vec![(0, 0, Some(1))];
        for _ in 0..4 {
            answers.extend(lapse(3, Some(1)));
        }
        answers.push((1, 1, Some(8)));
        let exact = card(7, &answers);
        let at = exact.last().unwrap().id + DAY_MS;
        let mature = ObservedAnswer {
            cid: 7,
            at,
            kind: 1,
            last_ivl: 8,
            ivl: Some(25),
            timing: Timing::Known,
        };

        // As a review row, the answer conquers the card.
        let mut logged = exact.clone();
        logged.push(Review {
            id: at,
            cid: 7,
            last_ivl: 8,
            ivl: Some(25),
            time_ms: 5000,
            kind: 1,
            ease: None,
        });
        assert_eq!(conquests(&logged, at + DAY_MS).len(), 1);

        // Observed, it counts as study but has no ease, so the card stays unconquered.
        let observed = Observed {
            answers: vec![mature],
            days: BTreeMap::new(),
        };
        let profile = compute_observed(
            "p",
            "p",
            &exact,
            &observed,
            &ClockHistory::default(),
            &Week::BOARD,
            at + DAY_MS,
            &FreezePolicy::default(),
        );
        assert!(profile.conquests.is_empty(), "{:?}", profile.conquests);
        assert_eq!(profile.lifetime.reviews, exact.len() as u64 + 1);
    }

    #[test]
    fn a_leech_is_tamed_and_lapsing_again_lets_it_be_conquered_again() {
        let mut answers = Vec::new();
        for _ in 0..8 {
            answers.extend(lapse(5, Some(1)));
        }
        answers.push((1, 10, Some(30)));
        answers.push((1, 30, Some(70)));
        answers.extend(lapse(70, Some(1)));
        answers.push((1, 10, Some(28)));
        let found = conquests(&card(3, &answers), i64::MAX / 2);
        assert_eq!(
            found
                .iter()
                .map(|c| (c.lapses, c.leech))
                .collect::<Vec<_>>(),
            [(8, true), (9, true)]
        );
    }

    #[test]
    fn each_tamed_leech_counts_once_and_hard_cards_not_at_all() {
        // A leech tamed twice, at 8 and 9 lapses.
        let mut leech = Vec::new();
        for _ in 0..8 {
            leech.extend(lapse(5, Some(1)));
        }
        leech.push((1, 10, Some(30)));
        leech.extend(lapse(30, Some(1)));
        leech.push((1, 10, Some(28)));

        // A hard card conquered at 4 lapses is no leech.
        let mut hard = Vec::new();
        for _ in 0..4 {
            hard.extend(lapse(3, Some(1)));
        }
        hard.push((1, 1, Some(25)));

        let mut reviews = [card(3, &leech), card(4, &hard)].concat();
        reviews.sort_by_key(|r| r.id);
        let at = reviews.last().unwrap().id;
        let profile = compute(
            "hill",
            "hill",
            &reviews,
            &Clock::default(),
            &Week::default(),
            at,
        );
        assert_eq!(profile.lifetime.conquered, 3);
        assert_eq!(profile.lifetime.leeches_tamed, 1);
    }

    #[test]
    fn older_clients_are_judged_by_relearning_steps_and_the_next_review() {
        let mut answers = Vec::new();
        for _ in 0..4 {
            answers.extend(lapse(3, None));
        }
        // The review that finds a mature interval: unconfirmed until something follows it.
        answers.push((1, 21, None));
        let reviews = card(5, &answers);
        let last = reviews.last().unwrap().id;
        assert!(conquests(&reviews, last + 3_600_000).is_empty());
        assert_eq!(conquests(&reviews, last + DAY_MS).len(), 1);

        // Failed again: the relearning step that follows shows it was not learned.
        let mut failed = answers.clone();
        failed.push((2, -600, None));
        assert!(conquests(&card(5, &failed), i64::MAX / 2).is_empty());
    }

    #[test]
    fn the_button_decides_a_lapse_when_the_client_sends_it() {
        // Rows as a client uploads them, one card answered a day apart:
        // (kind, last_ivl, ivl, ease), where ease 0 means the client left it out.
        let upload = |cid: i64, answers: &[(u8, i64, i64, u8)]| -> Vec<Review> {
            answers
                .iter()
                .enumerate()
                .map(|(i, &(kind, last_ivl, ivl, ease))| {
                    let mut row = serde_json::json!({
                        "id": (cid * 1000 + i as i64) * DAY_MS,
                        "cid": cid,
                        "last_ivl": last_ivl,
                        "ivl": ivl,
                        "time_ms": 5000,
                        "kind": kind,
                    });
                    if ease > 0 {
                        row["ease"] = ease.into();
                    }
                    serde_json::from_value(row).unwrap()
                })
                .collect()
        };
        let now = i64::MAX / 2;

        // Forks with intraday review intervals log a pass under 12 hours as negative
        // seconds. Eight such passes, then a mature interval: no lapse, so no leech.
        let mut passes = vec![(0, 0, 1, 3)];
        passes.extend([(1, 1, -3600, 3); 8]);
        passes.push((1, 1, 25, 3));
        let intraday = upload(1, &passes);
        assert!(conquests(&intraday, now).is_empty(), "passes are no lapses");
        let at = intraday.last().unwrap().id;
        let profile = compute("hill", "hill", &intraday, &utc(), &Week::default(), at);
        assert_eq!(profile.lifetime.conquered, 0);
        assert_eq!(profile.lifetime.leeches_tamed, 0);

        // Again is a lapse, also without relearning steps, where the new interval is days.
        let mut again = vec![(0, 0, 1, 3)];
        again.extend([(1, 3, 1, 1); 4]);
        again.push((1, 1, 25, 3));
        let found = conquests(&upload(2, &again), now);
        assert_eq!(found.iter().map(|c| c.lapses).collect::<Vec<_>>(), [4]);

        // Rows without the button keep the interval rule.
        let mut older = vec![(0, 0, 1, 0)];
        older.extend([(1, 1, -3600, 0); 4]);
        older.push((1, 1, 25, 0));
        let found = conquests(&upload(3, &older), now);
        assert_eq!(found.iter().map(|c| c.lapses).collect::<Vec<_>>(), [4]);
    }

    #[test]
    fn recent_conquests_are_announced_and_listed_newest_first() {
        let mut answers = vec![(0, 0, Some(1))];
        for _ in 0..4 {
            answers.extend(lapse(3, Some(1)));
        }
        answers.push((1, 1, Some(30)));
        let reviews = card(9, &answers);
        let at = reviews.last().unwrap().id;
        let clock = Clock::default();
        let week = Week::default();
        let profile = compute("hill", "hill", &reviews, &clock, &week, at + 60_000);
        assert_eq!(profile.conquests.len(), 1);
        assert_eq!(profile.lifetime.conquered, 1);
        assert!(
            profile
                .events
                .iter()
                .any(|e| e.key == format!("conquered:{at}"))
        );
        let later = compute("hill", "hill", &reviews, &clock, &week, at + 3 * DAY_MS);
        assert!(
            !later.events.iter().any(|e| e.key.starts_with("conquered:")),
            "old conquests are listed, not announced"
        );
        assert_eq!(later.conquests.len(), 1);
    }

    #[test]
    fn day_respects_rollover_and_offset() {
        let clock = Clock {
            offset_west_min: -120,
            rollover_hour: 4,
        };
        let one_am_utc = 100 * DAY_MS + 3_600_000;
        assert_eq!(clock.hour(one_am_utc), 3);
        assert_eq!(clock.day(one_am_utc), 99);
        assert_eq!(clock.day(one_am_utc + 2 * 3_600_000), 100);
    }

    #[test]
    fn dates() {
        assert_eq!(date_string(0), "1970-01-01");
        assert_eq!(date_string(20_714), "2026-09-18");
        assert_eq!(date_string(19_782), "2024-02-29");
    }

    #[test]
    fn periods_narrow_from_lifetime_down_to_the_hour() {
        let day = 20_022i64;
        let now = day * DAY_MS + 12 * 3_600_000;
        let review = |ms: i64| Review {
            id: ms,
            cid: ms,
            last_ivl: 0,
            ivl: None,
            ease: None,
            time_ms: 5_000,
            kind: 1,
        };
        let reviews = vec![
            review((day - 200) * DAY_MS + 12 * 3_600_000),
            review((day - 10) * DAY_MS + 12 * 3_600_000),
            review(now - 2 * 3_600_000),
            review(now - 30 * 60_000),
        ];
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), now);
        assert!(
            p.periods.hour > 0,
            "the last review counts towards this hour"
        );
        assert!(p.periods.day > p.periods.hour);
        assert!(p.periods.week >= p.periods.day);
        assert!(p.periods.month > p.periods.week);
        assert!(p.periods.year > p.periods.month);
        assert_eq!(p.periods.all, p.xp_total);
        assert_eq!(p.periods.week, p.week_xp);
        for name in Periods::NAMES {
            assert!(p.periods.get(name) > 0, "{name} should have XP");
        }
        let quiet = compute(
            "a",
            "a",
            &reviews,
            &utc(),
            &Week::default(),
            now + 5 * 3_600_000,
        );
        assert_eq!(
            quiet.periods.hour, 0,
            "an hour without reviews earns nothing"
        );
        assert_eq!(quiet.periods.day, p.periods.day);
    }

    #[test]
    fn combo_breaks_on_gap() {
        let mut reviews = reviews_on(5, 10, 0);
        let mut later = reviews_on(5, 4, 100);
        for r in &mut later {
            r.id += 3_600_000;
        }
        reviews.extend(later);
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(5));
        assert_eq!(p.today.max_combo, 10);
        assert_eq!(p.today.current_combo, 4);
        assert_eq!(p.today.reviews, 14);
    }

    #[test]
    fn records_keep_the_best_hour_day_week_month_and_year() {
        let mut reviews = reviews_on(1, 5, 100);
        reviews.extend(reviews_on(40, 30, 200));
        reviews.extend(reviews_on(41, 5, 300));
        reviews.extend(reviews_on(400, 5, 400));
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(400));

        assert_eq!(
            p.records.day.reviews, 30,
            "the busiest 24 hours is the record"
        );
        assert!((40 * DAY_MS + NOON..41 * DAY_MS).contains(&p.records.day.at));
        assert!(p.records.day.until > p.records.day.at);
        assert!(p.records.day.xp >= p.periods.day);
        assert_eq!(
            p.records.week.reviews, 35,
            "day 40 and 41 are within 7 days"
        );
        assert!(p.records.week.xp > p.records.day.xp);
        assert_eq!(p.records.month.reviews, 35);
        assert_eq!(
            p.records.year.reviews, 40,
            "any 365 days hold three of the four days"
        );
        assert_eq!(p.records.hour.reviews, 30, "one sitting, one hour");
        assert!(p.records.hour.xp > 0 && p.records.hour.xp <= p.records.day.xp);
    }

    #[test]
    fn a_rolling_day_spans_the_anki_rollover() {
        let at_hour = |day: i64, hour: i64, count: i64, cid: i64| -> Vec<Review> {
            (0..count)
                .map(|i| Review {
                    id: day * DAY_MS + hour * 3_600_000 + i * 10_000,
                    cid: cid + i,
                    last_ivl: 0,
                    ivl: None,
                    ease: None,
                    time_ms: 5_000,
                    kind: 1,
                })
                .collect()
        };
        let mut reviews = at_hour(5, 2, 10, 100);
        reviews.extend(at_hour(5, 6, 10, 200));
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(6));
        assert_ne!(utc().day(reviews[0].id), utc().day(reviews[19].id));
        assert_eq!(p.records.day.reviews, 20, "two Anki days, one 24 hours");
    }

    #[test]
    fn beating_a_personal_best_is_celebrated_with_the_old_best() {
        let mut reviews = reviews_on(1, 5, 100);
        reviews.extend(reviews_on(3, 20, 200));
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(3));
        let records: Vec<&Event> = p
            .events
            .iter()
            .filter(|e| e.key.starts_with("record:"))
            .collect();
        assert_eq!(
            records.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
            ["record:hour:3", "record:day:3"],
            "7 days of history are needed before a best week counts"
        );
        assert_eq!(records[1].title, "New best 24 hours!");
        assert!(
            records[1].body.contains("beating your old best of"),
            "{}",
            records[1].body
        );

        let mut slower = reviews_on(1, 20, 100);
        slower.extend(reviews_on(3, 5, 200));
        let p = compute("a", "a", &slower, &utc(), &Week::default(), at(3));
        assert!(!p.events.iter().any(|e| e.key.starts_with("record:")));

        let first_day = compute(
            "a",
            "a",
            &reviews_on(3, 20, 200),
            &utc(),
            &Week::default(),
            at(3),
        );
        assert!(
            !first_day
                .events
                .iter()
                .any(|e| e.key.starts_with("record:")),
            "a first day beats nothing"
        );
    }

    #[test]
    fn the_best_hour_is_any_sixty_minutes_not_a_clock_hour() {
        let spread = |minutes: &[i64]| -> Vec<Review> {
            minutes
                .iter()
                .enumerate()
                .map(|(index, minute)| Review {
                    id: DAY_MS + NOON + minute * 60_000,
                    cid: 500 + index as i64,
                    last_ivl: 0,
                    ivl: None,
                    ease: None,
                    time_ms: 5_000,
                    kind: 1,
                })
                .collect()
        };
        let reviews = spread(&[0, 50, 55, 58, 59, 200]);
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(2));
        assert_eq!(
            p.records.hour.reviews, 5,
            "a window that straddles the clock hour still counts"
        );
        assert_eq!(p.records.hour.at, DAY_MS + NOON);

        let alone = compute("a", "a", &spread(&[0]), &utc(), &Week::default(), at(2));
        assert_eq!(alone.records.hour.reviews, 1);
        let none = compute("a", "a", &[], &utc(), &Week::default(), at(2));
        assert_eq!(none.records, Records::default());
    }

    #[test]
    fn a_nudge_only_speaks_when_something_is_within_reach() {
        let reviews = reviews_on(1, 12, 900);
        let mut profile = compute("a", "Ana", &reviews, &utc(), &Week::default(), at(1));
        profile.local_hour = 12;
        let bodies = |profile: &Profile, ahead: Option<(&str, u64)>| {
            nudges(profile, ahead)
                .into_iter()
                .map(|n| n.body)
                .collect::<Vec<_>>()
        };

        let just_ahead = profile.week_xp + 60;
        let said = bodies(&profile, Some(("Cerro", just_ahead)));
        assert!(
            said.iter().any(|body| body.contains("60 XP behind Cerro")),
            "{said:?}"
        );
        assert!(
            said.iter().any(|body| body.contains("more reviews")),
            "the gap is also told in reviews: {said:?}"
        );
        assert!(bodies(&profile, Some(("Cerro", profile.week_xp + 5_000))).is_empty());
        assert!(
            bodies(&profile, Some(("Cerro", 0))).is_empty(),
            "nobody chases from the front"
        );

        profile.xp_into_level = profile.xp_for_next - 40;
        let climbing = bodies(&profile, None);
        assert_eq!(climbing.len(), 1);
        assert!(climbing[0].contains("40 XP away"), "{climbing:?}");

        profile.records.day.xp = profile.today.xp + 30;
        let all_three = nudges(&profile, Some(("Cerro", just_ahead)));
        assert_eq!(all_three.len(), 3, "each rule may speak once a day");
        let keys: Vec<&str> = all_three.iter().map(|n| n.key.as_str()).collect();
        assert!(
            keys.iter()
                .all(|key| key.ends_with(&profile.day.to_string()))
        );
        assert_eq!(
            all_three
                .iter()
                .map(|n| n.key.clone())
                .collect::<HashSet<_>>()
                .len(),
            3
        );
    }

    #[test]
    fn a_nudge_stays_quiet_at_night_and_on_a_day_without_studying() {
        let reviews = reviews_on(1, 12, 900);
        let mut profile = compute("a", "Ana", &reviews, &utc(), &Week::default(), at(1));
        profile.xp_into_level = profile.xp_for_next - 40;
        profile.local_hour = 12;
        assert_eq!(nudges(&profile, None).len(), 1);

        for hour in [0, 3, 8, 22, 23] {
            profile.local_hour = hour;
            assert!(nudges(&profile, None).is_empty(), "nothing at {hour}:00");
        }
        profile.local_hour = 12;
        profile.today.reviews = 0;
        assert!(
            nudges(&profile, None).is_empty(),
            "a nudge cheers studying on, it does not ask for it"
        );
    }

    #[test]
    fn quests_are_deterministic_and_distinct() {
        let reviews = history(&[1, 2, 3]);
        let a = compute("a", "a", &reviews, &utc(), &Week::default(), at(3));
        let b = compute("a", "a", &reviews, &utc(), &Week::default(), at(3));
        assert_eq!(a.quests.len(), 3);
        let titles = |p: &Profile| p.quests.iter().map(|q| q.title.clone()).collect::<Vec<_>>();
        assert_eq!(titles(&a), titles(&b));
        let unique: HashSet<_> = titles(&a).into_iter().collect();
        assert_eq!(unique.len(), 3);
    }

    #[test]
    fn achievements_unlock_with_events() {
        let reviews: Vec<Review> = reviews_on(1, 120, 0);
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(1));
        let first = p
            .achievements
            .iter()
            .find(|a| a.id == "reviews-100")
            .unwrap();
        assert_eq!(first.unlocked.as_deref(), Some("1970-01-02"));
        assert!(p.events.iter().any(|e| e.key == "achievement:reviews-100"));
        assert!(
            p.events
                .iter()
                .any(|e| e.key == "achievement:dayreviews-100")
        );
    }

    #[test]
    fn calendar_and_memory_achievements() {
        let mut reviews = reviews_on(0, 5, 0);
        reviews.extend(reviews_on(2, 5, 100));
        reviews.extend(reviews_on(40, 5, 200));
        let mut fast = reviews_on(365, 120, 1000);
        for r in &mut fast {
            r.time_ms = 3_000;
        }
        fast[0].last_ivl = 400;
        reviews.extend(fast);
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(365));
        let unlocked = |id: &str| {
            p.achievements
                .iter()
                .find(|a| a.id == id)
                .unwrap_or_else(|| panic!("no achievement {id}"))
                .unlocked
                .is_some()
        };
        for id in [
            "comebacks-1",
            "anniversaries-1",
            "years-1",
            "newyeardays-1",
            "maxinterval-365",
            "fastdays-1",
            "dayreviews-100",
        ] {
            assert!(unlocked(id), "{id} should be unlocked");
        }
        assert!(!unlocked("comebacks-3"));
        assert!(!unlocked("maxinterval-1825"));
        let weekend = p
            .achievements
            .iter()
            .find(|a| a.id == "weekenddays-10")
            .unwrap();
        assert_eq!(weekend.progress, 1);
    }

    #[test]
    fn achievement_ids_are_unique() {
        let p = compute("a", "a", &[], &utc(), &Week::default(), at(1));
        let ids: HashSet<_> = p.achievements.iter().map(|a| a.id.clone()).collect();
        assert_eq!(ids.len(), p.achievements.len());
    }

    #[test]
    fn empty_history() {
        let p = compute("a", "a", &[], &utc(), &Week::default(), at(50));
        assert_eq!(p.level, 1);
        assert_eq!(p.streak, 0);
        assert_eq!(p.quests.len(), 3);
        assert_eq!(p.heatmap.len(), HEATMAP_DAYS as usize);
    }

    #[test]
    fn moving_west_keeps_earlier_days_on_the_clock_they_were_studied_under() {
        // Four mornings studied in Berlin, then two afternoons in California.
        // Read on one California clock, the Berlin mornings each slide back a
        // day and 3 October empties out although it was studied.
        let moved_at = 1_791_115_200_000; // 2026-10-04 12:00 UTC, first sync from California
        let now = 1_791_241_200_000; // 2026-10-05 23:00 UTC
        let reviews = moments(&[
            1_790_751_600_000, // 30 Sep 09:00 Berlin
            1_790_838_000_000, // 1 Oct 09:00
            1_790_924_400_000, // 2 Oct 09:00
            1_791_010_800_000, // 3 Oct 09:00
            1_791_151_200_000, // 4 Oct 15:00 California
            1_791_237_600_000, // 5 Oct 15:00
        ]);

        let one_clock = compute("a", "a", &reviews, &CALIFORNIA, &Week::default(), now);
        assert_eq!(
            one_clock.streak, 2,
            "one clock for all of time invents a day the player missed"
        );

        let history = ClockHistory::new(vec![
            ClockChange {
                effective_from_ms: i64::MIN,
                clock: BERLIN,
            },
            ClockChange {
                effective_from_ms: moved_at,
                clock: CALIFORNIA,
            },
        ]);
        let profile = kept(&history, &reviews, now);
        assert_eq!(
            profile.streak, 6,
            "every day studied counts, on the clock it was studied under"
        );
        assert_eq!(profile.lifetime.days_active, 6);
    }

    #[test]
    fn moving_west_never_numbers_a_later_review_into_an_earlier_day() {
        // The hours between 03:00 and 04:00 come round twice on the way west.
        // The second pass is still the same day: a streak reads days in order.
        let history = ClockHistory::new(vec![
            ClockChange {
                effective_from_ms: i64::MIN,
                clock: BERLIN,
            },
            ClockChange {
                effective_from_ms: 1_791_082_800_000, // 4 Oct 03:00 UTC
                clock: CALIFORNIA,
            },
        ]);
        let reviews = moments(&[
            1_791_081_000_000, // 4 Oct 04:30 Berlin
            1_791_108_000_000, // 4 Oct 03:00 California, numbered a day earlier on its own
        ]);
        assert_eq!(
            history.day(reviews[1].id),
            history.day(reviews[0].id) - 1,
            "the later review does fall in an earlier California day"
        );
        let profile = kept(&history, &reviews, 1_791_144_000_000);
        assert_eq!(
            profile.lifetime.days_active, 1,
            "the long day is one day, not a day and the day before it"
        );
        assert_eq!(profile.streak, 1);
    }

    #[test]
    fn moving_east_does_not_count_a_stepped_over_day_as_missed() {
        // Crossing the date line from UTC-12 to UTC+14 steps the numbering over
        // a day entirely. There were no hours in it to study.
        let before = Clock {
            offset_west_min: 720,
            rollover_hour: 4,
        };
        let after = Clock {
            offset_west_min: -840,
            rollover_hour: 4,
        };
        let crossed_at = 1_791_644_400_000; // 10 Oct 15:00 UTC
        let history = ClockHistory::new(vec![
            ClockChange {
                effective_from_ms: i64::MIN,
                clock: before,
            },
            ClockChange {
                effective_from_ms: crossed_at,
                clock: after,
            },
        ]);
        let stepped_over = history.skipped_days();
        assert_eq!(
            stepped_over.len(),
            1,
            "the date line steps over exactly one day number"
        );

        let reviews = moments(&[
            1_791_471_600_000, // three days running before the crossing
            1_791_558_000_000,
            1_791_640_800_000,
            1_791_648_000_000, // and three after it
            1_791_734_400_000,
            1_791_820_800_000,
        ]);
        let now = 1_791_824_400_000;
        let profile = kept(&history, &reviews, now);
        assert_eq!(
            profile.streak, 6,
            "a day that never happened neither breaks the streak nor costs a freeze"
        );
        assert_eq!(profile.freezes, 0, "and it is not paid for out of the bank");
        let missing = *stepped_over.iter().next().unwrap();
        assert!(
            profile
                .history
                .iter()
                .any(|day| day.date == date_string(missing) && day.frozen),
            "it reads as protected rather than missed"
        );
    }

    #[test]
    fn clients_share_the_study_day_and_review_format() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/clients.json")).unwrap();
        for case in fixtures["study_day"].as_array().unwrap() {
            let clock = Clock {
                offset_west_min: case["offset_west_min"].as_i64().unwrap(),
                rollover_hour: case["rollover_hour"].as_i64().unwrap(),
            };
            assert_eq!(
                clock.day(case["now_ms"].as_i64().unwrap()),
                case["day"].as_i64().unwrap(),
                "{case}"
            );
        }
        for case in fixtures["review_row"].as_array().unwrap() {
            let review: Review = serde_json::from_value(case["review"].clone()).unwrap();
            let row: Vec<i64> = serde_json::from_value(case["row"].clone()).unwrap();
            assert_eq!(
                (
                    review.id,
                    review.cid,
                    review.last_ivl,
                    review.ivl,
                    review.time_ms,
                    i64::from(review.kind),
                    review.ease.map(i64::from)
                ),
                (
                    row[0],
                    row[1],
                    row[2],
                    Some(row[3]),
                    row[4],
                    row[5],
                    Some(row[6])
                )
            );
        }
    }
}
