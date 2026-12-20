//! Streaks: the review minutes a day needs, freezes, and the verdict on each day.

use super::*;

pub const MAX_FREEZES: u32 = 3;

/// Whether a player's streak freezes protect them. The choice covers their whole history:
/// opting out removes every freeze they earned or spent, and opting back in restores them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Protection {
    /// Freezes are earned and spent. Every player starts here.
    #[default]
    On,
    /// The player opted out: no freeze is earned, saved or spent, on any day.
    Off,
}

impl Protection {
    /// The protection a settings request's `enabled` asks for.
    pub fn of(enabled: bool) -> Protection {
        if enabled {
            Protection::On
        } else {
            Protection::Off
        }
    }
}

/// The review minutes a day needs to keep the streak. It covers the whole history, so a
/// change rewrites every past day. 0 lets any review count.
///
/// `players` holds an admin's per-player minimums, which replace the server's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreakRule {
    pub minutes: u32,
    pub players: BTreeMap<String, u32>,
}

impl StreakRule {
    pub fn for_player(&self, user: &str) -> u32 {
        self.players.get(user).copied().unwrap_or(self.minutes)
    }
}

static STREAK_RULE: RwLock<StreakRule> = RwLock::new(StreakRule {
    minutes: 0,
    players: BTreeMap::new(),
});

static STREAK_RULE_VERSION: AtomicU64 = AtomicU64::new(0);

/// Sets the server's streak rule. Profiles are computed on demand, so they all
/// follow it from the next request on.
pub fn set_streak_rule(rule: StreakRule) {
    let mut current = STREAK_RULE.write().unwrap_or_else(|e| e.into_inner());
    if *current != rule {
        *current = rule;
        STREAK_RULE_VERSION.fetch_add(1, Ordering::Relaxed);
    }
}

/// The review minutes `user`'s days need.
pub fn streak_minutes_for(user: &str) -> u32 {
    STREAK_RULE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .for_player(user)
}

/// Changes whenever [`set_streak_rule`] changes the rule, so cached profiles know they are stale.
pub fn streak_rule_version() -> u64 {
    STREAK_RULE_VERSION.load(Ordering::Relaxed)
}

/// The weekdays a player rests on, 1 for Monday to 7 for Sunday. A missed rest day keeps the
/// streak without a freeze. Like the choice on freezes, they cover the whole history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestDays(BTreeSet<u8>);

impl RestDays {
    pub const MAX: usize = 2;

    /// `None` for a day that is not a weekday or for more than [`Self::MAX`] of them.
    pub fn new(weekdays: impl IntoIterator<Item = u8>) -> Option<Self> {
        let weekdays: BTreeSet<u8> = weekdays.into_iter().collect();
        (weekdays.len() <= Self::MAX && weekdays.iter().all(|day| (1..=7).contains(day)))
            .then_some(Self(weekdays))
    }

    pub fn weekdays(&self) -> impl Iterator<Item = u8> {
        self.0.iter().copied()
    }

    pub fn include(&self, day: i64) -> bool {
        self.0.contains(&iso_weekday(day))
    }
}

#[derive(Clone, Debug, Default)]
pub struct FreezePolicy {
    /// First migration time for an existing database; earlier Anki days retain
    /// their old automatic protection. New databases have no legacy period.
    pub legacy_until: Option<i64>,
    pub protection: Protection,
    pub rest_days: RestDays,
}

impl FreezePolicy {
    /// Whether freezes protect this player, on every day of their history.
    pub fn on(&self) -> bool {
        self.protection == Protection::On
    }
}

/// The server's verdict on one Anki day. Clients colour and word days by it instead of
/// judging the reviews themselves, so every screen says the same of a day.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DayState {
    /// The day reached the streak minimum and counts toward the streak.
    Met,
    /// Reviews short of the minimum, some of them observed without the review log, so their
    /// duration is not known. The day counts toward the streak.
    Unverified,
    /// Reviews short of the minimum. Today stays short until it is met or ends.
    Short,
    /// A freeze or a clock change kept the streak through the day, reviewed or not.
    Frozen,
    /// The player's rest day, or a day that moving the clock east stepped over. It keeps the
    /// streak like a frozen day, without a freeze.
    Skipped,
    /// No reviews, and nothing kept the streak.
    None,
}

impl DayState {
    /// The verdict on a day with `reviews` taking `time_ms`, `observed` of them without a known
    /// duration, which needed `needed_ms` to count, and was `frozen` (or `skipped`) after it
    /// ended. A covered day reads as covered even with reviews: it did not count on its own.
    pub fn of(
        reviews: u64,
        time_ms: i64,
        needed_ms: i64,
        observed: u64,
        frozen: bool,
        skipped: bool,
    ) -> Self {
        if ankiquest_rules::meets_minimum(reviews, time_ms, needed_ms) {
            DayState::Met
        } else if observed > 0 {
            DayState::Unverified
        } else if skipped && frozen {
            DayState::Skipped
        } else if frozen {
            DayState::Frozen
        } else if reviews > 0 {
            DayState::Short
        } else {
            DayState::None
        }
    }
}

/// Streak lengths worth a message of their own, beyond any streak achievement.
pub(super) fn streak_milestone(streak: u64) -> bool {
    matches!(streak, 7 | 30 | 50 | 100 | 200 | 365 | 500)
        || (streak > 365 && streak.is_multiple_of(365))
}

/// Today's verdict, shared with the clients through crates/rules.
pub use ankiquest_rules::StreakState;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::fixtures::*;

    #[test]
    fn streak_status_separates_today_reviews_from_previous_day_protection() {
        let reviews = perfect_day(&[], 1, &utc());
        let studied = protected(&reviews, at(1), Protection::On);
        let pending = protected(&reviews, at(2), Protection::On);
        let frozen = protected(&reviews, at(3), Protection::On);
        for (profile, expected) in [
            (&studied, "studied"),
            (&pending, "pending"),
            (&frozen, "protected"),
        ] {
            assert_eq!(
                serde_json::to_value(profile).unwrap()["streak_state"],
                expected
            );
        }
        assert_eq!(frozen.today.reviews, 0);
        assert_eq!(frozen.streak, pending.streak);
        let mut resumed = reviews;
        resumed.extend(reviews_on(3, 1, 30_000));
        let resumed = protected(&resumed, at(3), Protection::On);
        assert_eq!(
            serde_json::to_value(resumed).unwrap()["streak_state"],
            "studied"
        );
    }

    #[test]
    fn streak_status_changes_at_the_players_anki_cutoff() {
        let reviews = reviews_on(1, 1, 1000);
        let before = protected(&reviews, at(1), Protection::On);
        let after = protected(&reviews, before.day_ends_at, Protection::On);
        assert_eq!(
            serde_json::to_value(&before).unwrap()["streak_state"],
            "studied"
        );
        assert_eq!(
            serde_json::to_value(&after).unwrap()["streak_state"],
            "pending"
        );
        assert_eq!(after.streak, before.streak);
    }

    #[test]
    fn streak_counts_consecutive_days() {
        let p = compute(
            "a",
            "a",
            &history(&[10, 11, 12]),
            &utc(),
            &Week::default(),
            at(12),
        );
        assert_eq!(p.streak, 3);
        assert!(!p.at_risk);
    }

    #[test]
    fn today_without_reviews_is_at_risk_not_broken() {
        let p = compute(
            "a",
            "a",
            &history(&[10, 11, 12]),
            &utc(),
            &Week::default(),
            at(13),
        );
        assert_eq!(p.streak, 3);
        assert!(p.at_risk);
    }

    #[test]
    fn missed_day_without_freeze_resets() {
        let p = compute(
            "a",
            "a",
            &history(&[10, 11, 13]),
            &utc(),
            &Week::default(),
            at(13),
        );
        assert_eq!(p.streak, 1);
        assert_eq!(p.lifetime.best_streak, 2);
    }

    #[test]
    fn freezes_default_on_and_earn_from_quests_without_a_settings_change() {
        let empty = protected(&[], at(1), Protection::On);
        assert!(empty.freezes_enabled);
        assert_eq!(empty.stored_freezes, 0);
        let reviews = perfect_history(&[1]);
        let earned = protected(&reviews, at(1), Protection::On);
        assert!(earned.freezes_enabled);
        assert_eq!(earned.freezes, 1);
        assert!(earned.freeze_earned_today);
        let off = protected(&reviews, at(1), Protection::Off);
        assert!(!off.freezes_enabled);
        assert_eq!((off.stored_freezes, off.freezes), (0, 0));
        assert!(!off.freeze_earned_today);
        let covered = protected(&reviews, at(3), Protection::On);
        assert_eq!(covered.streak, 1);
        assert_eq!(covered.heatmap.iter().filter(|cell| cell.frozen).count(), 1);
    }

    #[test]
    fn opting_out_removes_protection_from_the_whole_history() {
        let reviews = perfect_history(&[1, 2, 3, 4, 5, 6, 7]);
        let on = protected(&reviews, at(9), Protection::On);
        assert_eq!(on.streak, 7);
        assert!(
            on.heatmap
                .iter()
                .any(|c| c.date == date_string(8) && c.frozen)
        );
        let off = protected(&reviews, at(9), Protection::Off);
        assert!(!off.freezes_enabled);
        assert_eq!((off.stored_freezes, off.freezes, off.streak), (0, 0, 0));
        assert!(off.heatmap.iter().all(|c| !c.frozen));
        assert_eq!(off.lifetime.best_streak, 7);
        let ordinary = protected(&history(&[1, 2, 3, 4, 5, 6, 7]), at(7), Protection::On);
        assert_eq!(
            ordinary.freezes, 0,
            "a seven-day streak alone earns nothing"
        )
    }

    #[test]
    fn migration_preserves_previously_protected_days_and_streak() {
        let reviews = history(&[1, 2, 3, 4, 5, 6, 7, 9]);
        let policy = FreezePolicy {
            legacy_until: Some(at(10)),
            ..FreezePolicy::default()
        };
        let p = compute_with_freezes(
            "a",
            "a",
            &reviews,
            &utc(),
            &Week::default(),
            at(10),
            &policy,
        );
        assert_eq!(
            p.streak, 8,
            "upgrading must not erase the freeze that covered day8"
        );
        assert_eq!(p.lifetime.best_streak, 8);
        assert!(
            p.heatmap
                .iter()
                .any(|c| c.date == date_string(8) && c.frozen)
        );
        assert_eq!(p.freezes, 0);
        assert_eq!(p.stored_freezes, 0);
        assert!(p.freezes_enabled);
        let before_cutover = compute_with_freezes(
            "a",
            "a",
            &reviews,
            &utc(),
            &Week::default(),
            at(9),
            &FreezePolicy {
                legacy_until: Some(at(10)),
                ..FreezePolicy::default()
            },
        );
        assert_eq!(p.xp_total, before_cutover.xp_total);
        assert_eq!(p.lifetime.quests, before_cutover.lifetime.quests);
        for cell in before_cutover
            .heatmap
            .iter()
            .filter(|c| c.reviews > 0 || c.frozen)
        {
            let after = p.heatmap.iter().find(|c| c.date == cell.date).unwrap();
            assert_eq!(
                (after.reviews, after.xp, after.frozen),
                (cell.reviews, cell.xp, cell.frozen)
            );
        }
    }

    #[test]
    fn migration_clears_unspent_legacy_stock_and_new_quests_use_the_new_rules() {
        let mut reviews = history(&(1..=14).collect::<Vec<_>>());
        let policy = FreezePolicy {
            legacy_until: Some(utc().day_start_ms(15)),
            ..FreezePolicy::default()
        };
        let run = |reviews: &[Review], day| {
            compute_with_freezes(
                "a",
                "a",
                reviews,
                &utc(),
                &Week::default(),
                at(day),
                &policy,
            )
        };
        let old = run(&reviews, 14);
        assert_eq!(old.stored_freezes, 2);
        let upgraded = run(&reviews, 15);
        assert_eq!(upgraded.stored_freezes, 0);
        assert_eq!(upgraded.streak, 14);
        assert_eq!(upgraded.xp_total, old.xp_total);
        assert_eq!(
            run(&reviews, 16).streak,
            0,
            "old stock cannot cover a new missed day"
        );
        reviews.extend(perfect_day(&reviews, 15, &utc()));
        let completed = run(&reviews, 15);
        assert_eq!(completed.freezes, 1);
        assert!(completed.freeze_earned_today);
        let covered = run(&reviews, 17);
        assert_eq!(covered.freezes, 0);
        assert_eq!(covered.streak, 15);
    }

    #[test]
    fn freeze_requires_all_quests_and_is_earned_only_once_per_day() {
        let mut reviews = perfect_history(&[1]);
        let completion = first_completion(&reviews, 1);
        let before: Vec<_> = reviews
            .iter()
            .copied()
            .filter(|r| r.id < completion)
            .collect();
        let p = protected(&before, completion - 1, Protection::On);
        assert!(p.quests.iter().any(|q| !q.done));
        assert_eq!(p.freezes, 0);

        let p = protected(&reviews, at(1), Protection::On);
        assert!(p.quests.iter().all(|q| q.done));
        assert!(p.freeze_earned_today);
        assert_eq!(p.freezes, 1);
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::to_value(protected(&reviews, at(1), Protection::On)).unwrap(),
            "repeated reads replay the same result"
        );
        reviews.extend(reviews_on(1, 5, 99));
        assert_eq!(protected(&reviews, at(1), Protection::On).freezes, 1);
    }

    #[test]
    fn freeze_reward_matches_visible_quest_completion_after_day_rollover() {
        let mut reviews = perfect_history(&[1]);
        let first_today = reviews.len();
        reviews.extend(perfect_day(&reviews, 2, &utc()));
        // Read the visible quest state independently of the collector's saved
        // completion timestamp, including the previous day's adaptive targets.
        let completed = (first_today..reviews.len())
            .find(|&i| {
                protected(&reviews[..=i], reviews[i].id, Protection::On)
                    .quests
                    .iter()
                    .all(|quest| quest.done)
            })
            .expect("the second day completes its displayed quests");
        let completion = reviews[completed].id;
        assert!(
            protected(&reviews[..completed], completion - 1, Protection::On)
                .quests
                .iter()
                .any(|quest| !quest.done)
        );
        assert!(
            protected(&reviews[..=completed], completion, Protection::On).freeze_earned_today,
            "the visible completion earns today's freeze"
        );
    }

    #[test]
    fn freezes_cap_at_three_and_can_be_earned_again_after_spending() {
        let reviews = perfect_history(&[1, 2, 3, 4]);
        let full = protected(&reviews, at(4), Protection::On);
        assert_eq!(MAX_FREEZES, 3);
        assert_eq!(full.freezes, MAX_FREEZES);
        assert!(
            !full.freeze_earned_today,
            "completing quests at capacity grants no extra charge"
        );
        let mut after_gap = reviews;
        after_gap.extend(perfect_day(&after_gap, 6, &utc()));
        let p = protected(&after_gap, at(6), Protection::On);
        assert_eq!(p.freezes, 3);
        assert!(p.freeze_earned_today);
        assert_eq!(
            p.streak, 5,
            "covered days preserve rather than increase the streak"
        );
        let frozen = p.heatmap.iter().find(|c| c.date == date_string(5)).unwrap();
        assert!(frozen.frozen);
        assert_eq!(frozen.reviews, 0);
        assert_eq!(frozen.xp, achievement_xp(Metric::FreezesUsed, 1));
    }

    #[test]
    fn ended_missed_days_spend_one_each_until_empty() {
        let reviews = perfect_history(&[1, 2, 3]);
        let today = protected(&reviews, at(4), Protection::On);
        assert_eq!(today.freezes, 3, "today has not ended yet");
        assert_eq!(today.streak, 3);
        let p = protected(&reviews, at(7), Protection::On);
        assert_eq!(p.freezes, 0);
        assert_eq!(p.streak, 3);
        assert_eq!(p.heatmap.iter().filter(|c| c.frozen).count(), 3);
        let broken = protected(&reviews, at(8), Protection::On);
        assert_eq!(broken.streak, 0);
        assert_eq!(broken.heatmap.iter().filter(|c| c.frozen).count(), 3);
    }

    #[test]
    fn opting_back_in_restores_past_coverage() {
        let reviews = perfect_history(&[1, 2, 3]);
        let off = protected(&reviews, at(6), Protection::Off);
        assert_eq!((off.stored_freezes, off.freezes, off.streak), (0, 0, 0));
        assert!(off.heatmap.iter().all(|c| !c.frozen));
        let on = protected(&reviews, at(6), Protection::On);
        assert_eq!(on.streak, 3);
        assert_eq!(on.freezes, 1);
        assert_eq!(on.heatmap.iter().filter(|c| c.frozen).count(), 2);
    }

    #[test]
    fn future_reviews_cannot_award_a_freeze_early() {
        let reviews = perfect_history(&[1]);
        let completion = first_completion(&reviews, 1);
        let before = protected(&reviews, completion - 1, Protection::On);
        assert_eq!(before.freezes, 0);
        assert!(!before.freeze_earned_today);
        assert_eq!(protected(&reviews, completion, Protection::On).freezes, 1);
    }

    #[test]
    fn streak_milestones_without_an_achievement_get_their_own_message() {
        let fifty: Vec<i64> = (1..=50).collect();
        let p = compute("a", "a", &history(&fifty), &utc(), &Week::default(), at(50));
        assert_eq!(p.streak, 50);
        assert!(
            p.events
                .iter()
                .any(|e| e.key == "streak:1:50" && e.title == "50-day streak!")
        );

        let week: Vec<i64> = (1..=7).collect();
        let p = compute("a", "a", &history(&week), &utc(), &Week::default(), at(7));
        assert!(
            !p.events.iter().any(|e| e.key.starts_with("streak:")),
            "the Full Week achievement already says it"
        );
        assert!(p.events.iter().any(|e| e.key == "achievement:streak-7"));
    }

    #[test]
    fn a_day_that_counts_secures_the_streak_once_per_day() {
        let reviews: Vec<Review> = reviews_on(1, 5, 0);
        let p = compute("a", "a", &reviews, &utc(), &Week::default(), at(1));
        let secured = p.events.iter().find(|e| e.key == "secured:1").unwrap();
        assert_eq!(secured.title, "Streak secured!");
        assert_eq!(secured.body, "Today counts toward your 1-day streak.");
        let later = compute("a", "a", &reviews, &utc(), &Week::default(), at(2));
        assert!(!later.events.iter().any(|e| e.key.starts_with("secured:")));
        let goal = goal_event(1, 1, 12);
        assert_eq!(
            (goal.key.as_str(), goal.body.as_str()),
            ("goal:1", "1 card today in 12 minutes.")
        );
    }

    #[test]
    fn a_players_own_minimum_replaces_the_servers() {
        let rule = StreakRule {
            minutes: 10,
            players: [("a".to_string(), 3)].into(),
        };
        assert_eq!((rule.for_player("a"), rule.for_player("b")), (3, 10));
    }

    #[test]
    fn a_day_under_the_minimum_does_not_count() {
        let reviews = study(&[(10, 12), (11, 3), (12, 10)]);
        let p = ruled(&reviews, at(12), 10);
        assert_eq!(p.streak, 1);
        assert_eq!(p.lifetime.best_streak, 1);
        assert_eq!(p.lifetime.days_active, 3, "short days are still study days");

        let reviews = study(&[(10, 12), (11, 12), (12, 6)]);
        let p = ruled(&reviews, at(12), 10);
        assert_eq!(p.streak, 2, "today is open, not broken");
        assert!(p.at_risk);
        assert!(!p.today.counts());
        assert_eq!(serde_json::to_value(&p).unwrap()["streak_state"], "pending");
        assert_eq!((p.today.minutes, p.today.streak_minutes), (6, 10));
        assert_eq!(
            p.streak_warning.unwrap().title,
            "🔥 Your 2 day streak ends in 15h · 6 of 10 minutes today"
        );

        let done = ruled(&study(&[(10, 12), (11, 12), (12, 10)]), at(12), 10);
        assert_eq!(done.streak, 3);
        assert!(!done.at_risk);
        assert!(done.today.counts());
        assert_eq!(
            serde_json::to_value(&done).unwrap()["streak_state"],
            "studied"
        );
    }

    #[test]
    fn a_changed_minimum_rewrites_past_days() {
        let reviews = study(&[(9, 12), (10, 3), (11, 12), (12, 3), (13, 3)]);
        let streaks = |minutes| {
            let p = ruled(&reviews, at(13), minutes);
            assert!(
                p.heatmap
                    .iter()
                    .all(|day| day.streak_minutes == u64::from(minutes))
            );
            p.history.iter().map(|day| day.streak).collect::<Vec<_>>()
        };
        assert_eq!(streaks(10), [1, 0, 1, 0, 0]);
        assert_eq!(streaks(2), [1, 2, 3, 4, 5]);
        assert_eq!(streaks(0), [1, 2, 3, 4, 5]);
<<<<<<< HEAD
    }

    #[test]
    fn a_missed_rest_day_keeps_the_streak_without_a_freeze() {
        // Day 3 is a Sunday, and so is day 10.
        let resting = |reviews: &[Review], now, weekdays: &[u8]| {
            let policy = FreezePolicy {
                rest_days: RestDays::new(weekdays.iter().copied()).unwrap(),
                ..FreezePolicy::default()
            };
            compute_with_freezes("a", "a", reviews, &utc(), &Week::default(), now, &policy)
        };
        let reviews = study(&[(1, 3), (2, 3), (4, 3), (5, 3)]);
        assert_eq!(resting(&reviews, at(5), &[]).streak, 2);
        assert_eq!(resting(&reviews, at(5), &[6]).streak, 2);
        let rested = resting(&reviews, at(5), &[7]);
        assert_eq!(rested.streak, 4, "the rest day itself adds nothing");
        assert_eq!(rested.history[2].state, DayState::Skipped);
        assert!(rested.history[2].frozen);

        assert_eq!(
            resting(&study(&[(2, 3)]), at(4), &[7]).streak_state,
            StreakState::Pending,
            "no freeze protected the rest day"
        );

        let studied = study(&[(1, 3), (2, 3), (3, 3), (4, 3)]);
        assert_eq!(resting(&studied, at(4), &[7]).streak, 4);

        // Nothing warns on a rest day, and the day before one is as open as any other.
        let sunday = resting(&study(&[(1, 3), (2, 3)]), at(3), &[7]);
        assert_eq!((sunday.streak, sunday.at_risk), (2, false));
        assert!(sunday.streak_warning.is_none());
        assert!(resting(&study(&[(1, 3)]), at(2), &[7]).at_risk);

        // A rest day keeps a streak but does not start one.
        let broken = resting(&study(&[(1, 3), (4, 3)]), at(12), &[7]);
        assert_eq!(broken.streak, 0);
        assert_eq!(broken.history[9].state, DayState::None);
    }

    #[test]
    fn rest_days_are_at_most_two_weekdays() {
        assert!(RestDays::new([6, 7, 7]).is_some());
        for refused in [vec![0], vec![8], vec![1, 2, 3]] {
            assert!(RestDays::new(refused.clone()).is_none(), "{refused:?}");
        }
=======
>>>>>>> origin/master
    }

    #[test]
    fn a_freeze_covers_a_day_under_the_minimum() {
        let mut reviews = perfect_history(&[1]);
        assert!(
            reviews.len() >= 3,
            "a perfect day takes at least three minutes"
        );
        reviews.extend(reviews_on(2, 1, 99_000));
        reviews.extend(minutes_on(3, 3));
        let p = ruled(&reviews, at(3), 2);
        assert_eq!(p.streak, 2);
        assert!(p.history.iter().any(|day| day.frozen && day.reviews == 1));
        let cell = |day: i64| {
            let cell = p
                .heatmap
                .iter()
                .find(|c| c.date == date_string(day))
                .unwrap();
            serde_json::to_value(cell).unwrap()
        };
        let frozen = cell(2);
        assert_eq!(
            (
                &frozen["state"],
                &frozen["reviews"],
                &frozen["streak_minutes"]
            ),
            (
                &serde_json::json!("frozen"),
                &serde_json::json!(1),
                &serde_json::json!(2)
            ),
            "a frozen day reads as frozen although it had a review"
        );
        assert_eq!(cell(1)["state"], "met");
        assert_eq!(cell(3)["state"], "met");
        assert_eq!(cell(0)["state"], "none");
    }

    #[test]
    fn heatmap_days_carry_the_servers_verdict() {
        // A short day without a freeze breaks the streak and stays short.
        let p = ruled(&study(&[(10, 12), (11, 3), (12, 4)]), at(12), 10);
        let state = |day: i64| {
            serde_json::to_value(
                p.heatmap
                    .iter()
                    .find(|c| c.date == date_string(day))
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(state(10)["state"], "met");
        assert_eq!(state(11)["state"], "short");
        assert_eq!(
            (&state(11)["minutes"], &state(11)["streak_minutes"]),
            (&serde_json::json!(3), &serde_json::json!(10))
        );
        assert_eq!(
            state(12)["state"],
            "short",
            "today is short until it is met"
        );
        assert_eq!(state(9)["state"], "none");
        let day = p
            .history
            .iter()
            .find(|d| d.date == date_string(11))
            .unwrap();
        assert_eq!(day.state, DayState::Short);
        assert_eq!(p.today.time_ms, 4 * 60_000);
        assert_eq!(p.today.starts_at, 12 * DAY_MS + 4 * 3_600_000);
        assert_eq!(
            DayState::of(2, 0, 0, 0, true, true),
            DayState::Met,
            "a day that counted is met even when the clock skipped over its number"
        );
        assert_eq!(DayState::of(0, 0, 0, 0, true, true), DayState::Skipped);

        // Observed answers whose duration is not known keep a short day counting.
        assert_eq!(
            DayState::of(3, 120_000, 600_000, 1, false, false),
            DayState::Unverified
        );
        assert_eq!(
            DayState::of(3, 600_000, 600_000, 1, false, false),
            DayState::Met,
            "exact minutes reaching the minimum make the day met"
        );
        assert_eq!(
            DayState::of(3, 120_000, 600_000, 0, false, false),
            DayState::Short
        );
    }

    #[test]
    fn streak_achievements_wait_for_the_minimum() {
        let days: Vec<(i64, i64)> = (1..=7).map(|day| (day, 10)).collect();
        let mut reviews = study(&days[..6]);
        reviews.extend(minutes_on(7, 4));
        let week = |p: &Profile| {
            p.achievements
                .iter()
                .find(|a| a.title == "Full Week")
                .unwrap()
                .unlocked
                .is_some()
        };
        assert!(!week(&ruled(&reviews, at(7), 10)));
        assert!(week(&ruled(&study(&days), at(7), 10)));
    }
}
