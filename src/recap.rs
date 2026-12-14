//! The week that just closed, for the weekly recap and the top-three win. It reads the same
//! profiles as the live boards, so every player has one, with or without an account; the
//! archive in [`crate::competition`] holds only the original community.

use crate::app::App;
use crate::competition::{GRACE_MS, monday};
use crate::game::{Profile, Week};
use crate::store::{Error, Store};
use crate::{boards, social};
use chrono::Duration;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct WeeklyRecap {
    pub week_start: i64,
    pub week_end: i64,
    /// End of the following week.
    pub valid_until: i64,
    /// Whether the time for late syncs is over.
    pub final_result: bool,
    pub days_studied: u64,
    pub xp: u64,
    pub reviews: u64,
    pub minutes: u64,
    /// Days on which nobody on the global board earned more XP.
    pub daily_wins: u64,
    /// The place on the global board; absent without reviews and while the player may not
    /// see others' study (see [`crate::reciprocity`]).
    pub rank: Option<u64>,
    /// How many players were ranked, for "place 2 of 5".
    pub ranked: u64,
    pub improvement_xp: i64,
    /// The date of the player's best day by XP, with that XP.
    pub best_day: Option<(String, u64)>,
    /// The player's place among their friends and group mates who studied that week,
    /// and how many of them there were, counting the player; absent when none of them did.
    pub circle_place: Option<(u64, u64)>,
}

/// One player's closed week.
#[derive(Default)]
struct Score {
    xp: u64,
    previous_xp: u64,
    reviews: u64,
    time_ms: i64,
    /// XP of each day with reviews, by date.
    days: BTreeMap<String, u64>,
}

impl Score {
    /// Adds up the days dated in the week from `start` to `end`, as the weekly board does.
    fn of(profile: &Profile, previous: &str, start: &str, end: &str) -> Self {
        let mut score = Self::default();
        for day in &profile.history {
            let date = day.date.as_str();
            if (previous..start).contains(&date) {
                score.previous_xp += day.xp;
            } else if (start..end).contains(&date) {
                score.xp += day.xp;
                score.reviews += day.reviews;
                score.time_ms += day.time_ms;
                if day.reviews > 0 {
                    score.days.insert(day.date.clone(), day.xp);
                }
            }
        }
        score
    }
}

/// Whom a recap ranks its player among.
enum Others<'a> {
    /// The player may not see others' study; see [`crate::reciprocity`].
    Withheld,
    Shown {
        muted: &'a BTreeSet<String>,
        global_circle: &'a BTreeSet<String>,
        circle: &'a BTreeSet<String>,
    },
}

/// Everyone's closed week, worked out once for all recaps of a worker tick.
pub(crate) struct LastWeek {
    start: i64,
    end: i64,
    valid_until: i64,
    final_result: bool,
    scores: HashMap<String, Score>,
    /// An explicit opt-out applies even when a viewer includes their circle.
    opted_out: BTreeSet<String>,
    /// Players listed independently of the viewer's circle.
    listed: BTreeSet<String>,
}

impl LastWeek {
    pub(crate) fn new(
        app: &App,
        store: &Store,
        profiles: &HashMap<&str, Arc<Profile>>,
        now_ms: i64,
    ) -> Result<Self, Error> {
        let mut listed = app.global(&store.conn)?;
        listed.extend(boards::opted_in(app, store)?);
        let opted_out = social::global_opt_outs(&store.conn)?;
        Ok(Self::of(profiles, listed, opted_out, &app.week, now_ms))
    }

    fn of(
        profiles: &HashMap<&str, Arc<Profile>>,
        listed: BTreeSet<String>,
        opted_out: BTreeSet<String>,
        week: &Week,
        now_ms: i64,
    ) -> Self {
        let end = monday(week.competition_date(now_ms));
        let start = end - Duration::days(7);
        let previous = start - Duration::days(7);
        let dates = [previous, start, end].map(|date| date.to_string());
        let closed = week.boundary_ms(end);
        Self {
            start: week.boundary_ms(start),
            end: closed,
            valid_until: week.boundary_ms(end + Duration::days(7)),
            final_result: now_ms >= closed + GRACE_MS,
            scores: profiles
                .iter()
                .map(|(user, profile)| {
                    let score = Score::of(profile, &dates[0], &dates[1], &dates[2]);
                    (user.to_string(), score)
                })
                .collect(),
            listed,
            opted_out,
        }
    }

    pub(crate) fn recap(
        &self,
        app: &App,
        store: &Store,
        user: &str,
    ) -> Result<Option<WeeklyRecap>, Error> {
        if app.member_lock(user).is_some() {
            return Ok(self.recap_among(user, Others::Withheld));
        }
        let muted = boards::muted(&store.conn, user)?;
        let mut circle = social::friends(&store.conn, user)?;
        circle.extend(social::group_mates(&store.conn, user)?);
        // Legacy players also share a board with the original community. Keep their
        // separate friends-and-groups placing limited to actual social connections.
        let global_circle = if store.circle_on_global(user)?.shown() {
            if app.legacy(user) {
                app.circle(&store.conn, user)?
            } else {
                circle.clone()
            }
        } else {
            BTreeSet::new()
        };
        Ok(self.recap_among(
            user,
            Others::Shown {
                muted: &muted,
                global_circle: &global_circle,
                circle: &circle,
            },
        ))
    }

    fn recap_among(&self, user: &str, others: Others) -> Option<WeeklyRecap> {
        let score = self.scores.get(user)?;
        let mut recap = WeeklyRecap {
            week_start: self.start,
            week_end: self.end,
            valid_until: self.valid_until,
            final_result: self.final_result,
            days_studied: score.days.len() as u64,
            xp: score.xp,
            reviews: score.reviews,
            minutes: (score.time_ms.max(0) as u64 + 30_000) / 60_000,
            improvement_xp: score.xp as i64 - score.previous_xp as i64,
            best_day: score
                .days
                .iter()
                .filter(|(_, xp)| **xp > 0)
                .rev()
                .max_by_key(|(_, xp)| **xp)
                .map(|(date, xp)| (date.clone(), *xp)),
            ..WeeklyRecap::default()
        };
        let Others::Shown {
            muted,
            global_circle,
            circle,
        } = others
        else {
            return Some(recap);
        };
        if score.reviews == 0 {
            return Some(recap);
        }

        // The others who studied, on the global board as this player sees it and in their circle.
        let studied = |other: &(&String, &Score)| other.0 != user && other.1.reviews > 0;
        let board: Vec<&Score> = self
            .scores
            .iter()
            .filter(studied)
            .filter(|(other, _)| {
                (self.listed.contains(*other) || global_circle.contains(*other))
                    && !muted.contains(*other)
                    && !self.opted_out.contains(*other)
            })
            .map(|(_, score)| score)
            .collect();
        let friends: Vec<&Score> = self
            .scores
            .iter()
            .filter(studied)
            .filter(|(other, _)| circle.contains(*other))
            .map(|(_, score)| score)
            .collect();
        let place = |among: &[&Score]| {
            let ahead = among.iter().filter(|other| other.xp > score.xp).count();
            (ahead as u64 + 1, among.len() as u64 + 1)
        };

        let (rank, ranked) = place(&board);
        recap.rank = Some(rank);
        recap.ranked = ranked;
        recap.circle_place = (!friends.is_empty()).then(|| place(&friends));
        recap.daily_wins = score
            .days
            .iter()
            .filter(|(date, xp)| {
                let best = board.iter().filter_map(|other| other.days.get(*date)).max();
                best.is_none_or(|best| best <= *xp)
            })
            .count() as u64;
        Some(recap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::DAY_MS;
    use crate::test_support::*;

    /// Monday 26 October 2026, 10:30 UTC, hours after the week of 19 October closed.
    const MONDAY: i64 = STUDY_TIME - 2 * DAY_MS;

    /// Days before [`MONDAY`] and the reviews on each.
    fn studied(app: &App, user: &str, days: &[(i64, i64)]) {
        with_reviews(app, user, 0);
        let reviews = days
            .iter()
            .flat_map(|(ago, count)| reviews_at(MONDAY - ago * DAY_MS, *count))
            .collect();
        let mut players = app.players.write().unwrap();
        let player = players.get_mut(user).unwrap();
        player.reviews = Arc::new(reviews);
        player.revision = next_revision();
    }

    fn recap(app: &App, user: &str) -> WeeklyRecap {
        let users: Vec<String> = app.players.read().unwrap().keys().cloned().collect();
        let profiles = users
            .iter()
            .filter_map(|user| Some((user.as_str(), app.standing(user)?)))
            .collect();
        let store = app.store.lock().unwrap();
        LastWeek::new(app, &store, &profiles, now_ms())
            .unwrap()
            .recap(app, &store, user)
            .unwrap()
            .unwrap()
    }

    async fn accounts(public: &[&str], private: &[&str]) -> (Arc<App>, PathBuf) {
        let (app, path) = app_with(serde_json::json!({"registration": true}));
        for user in public {
            sign_up_public(&app, user).await;
        }
        for user in private {
            sign_up(&app, user).await;
        }
        (app, path)
    }

    #[tokio::test]
    async fn the_place_is_the_one_on_the_global_board() {
        let _clock = FixedClock::at(MONDAY);
        let (app, path) = accounts(&["ana", "bobby"], &["secret"]).await;
        studied(&app, "ana", &[(6, 2)]);
        studied(&app, "bobby", &[(6, 10)]);
        studied(&app, "secret", &[(6, 40)]);

        // A private player has a place, but takes none from the others.
        let ana = recap(&app, "ana");
        assert_eq!((ana.rank, ana.ranked), (Some(2), 2));
        assert_eq!(ana.daily_wins, 0);
        assert_eq!(recap(&app, "bobby").daily_wins, 1);
        let secret = recap(&app, "secret");
        assert_eq!((secret.rank, secret.ranked), (Some(1), 3));
        assert_eq!(ana.circle_place, None);

        // A friend counts in the circle, with a private profile too.
        app.store
            .lock()
            .unwrap()
            .conn
            .execute_batch(
                "insert into friendships (a, b, accepted, requested_by, created_at)
                 values ('ana', 'secret', 1, 'ana', 0);
                 insert into muted_people (recipient, sender, created_at)
                 values ('ana', 'bobby', 0);",
            )
            .unwrap();
        let ana = recap(&app, "ana");
        assert_eq!(ana.circle_place, Some((2, 2)));
        assert_eq!(
            (ana.rank, ana.ranked),
            (Some(2), 2),
            "only the friend remains"
        );
        assert_eq!(ana.daily_wins, 0);
        app.store
            .lock()
            .unwrap()
            .set_circle_on_global("ana", crate::decks::CircleOnGlobal::Hidden)
            .unwrap();
        let alone = recap(&app, "ana");
        assert_eq!(
            (alone.rank, alone.ranked, alone.daily_wins),
            (Some(1), 1, 1)
        );
        assert_eq!(alone.circle_place, Some((2, 2)));
        {
            let mut store = app.store.lock().unwrap();
            store
                .set_circle_on_global("ana", crate::decks::CircleOnGlobal::Shown)
                .unwrap();
            store.set_global_leaderboard("secret", false).unwrap();
        }
        let opted_out = recap(&app, "ana");
        assert_eq!((opted_out.rank, opted_out.ranked), (Some(1), 1));
        assert_eq!(opted_out.circle_place, Some((2, 2)));
        cleanup(app, path);
    }

    #[tokio::test]
    async fn the_numbers_hold_until_the_next_week_closes() {
        let clock = FixedClock::at(MONDAY);
        let (app, path) = accounts(&["ana"], &[]).await;
        // Two weeks ago, last week's Monday and Sunday, and this Monday.
        studied(&app, "ana", &[(14, 1), (7, 3), (1, 4), (0, 50)]);

        let first = recap(&app, "ana");
        assert_eq!((first.reviews, first.days_studied), (7, 2));
        assert!(first.improvement_xp > 0 && first.improvement_xp < first.xp as i64);
        assert!(!first.final_result);

        clock.set(first.valid_until - 1);
        let last = recap(&app, "ana");
        assert!(last.final_result);
        assert_eq!(
            (last.reviews, last.xp, last.improvement_xp),
            (first.reviews, first.xp, first.improvement_xp)
        );
        cleanup(app, path);
    }

    /// The deployed week, which switches on Monday 12:00 UTC, with players at both ends.
    #[tokio::test]
    async fn a_day_counts_toward_the_week_of_its_own_date() {
        const HOUR_MS: i64 = 3_600_000;
        let closes = MONDAY + 3 * HOUR_MS / 2;
        let clock = FixedClock::at(closes - 1);
        let (mut app, path) = accounts(&["west", "eastern"], &[]).await;
        Arc::get_mut(&mut app).unwrap().week = Week::BOARD;
        for (user, offset_west_min) in [("west", 12 * 60), ("eastern", -14 * 60)] {
            // Two weeks ago, last week, then Sunday 20:00 UTC: Sunday in UTC-12, but already
            // Monday in UTC+14.
            studied(&app, user, &[(13, 1), (5, 2)]);
            let mut players = app.players.write().unwrap();
            let player = players.get_mut(user).unwrap();
            player.clock = Clock {
                offset_west_min,
                rollover_hour: 4,
            };
            player.clock_history = ClockHistory::single(player.clock);
            let mut reviews = player.reviews.to_vec();
            reviews.extend(reviews_at(closes - 16 * HOUR_MS, 4));
            player.reviews = Arc::new(reviews);
            player.revision = next_revision();
        }
        let board = ["west", "eastern"].map(|user| app.standing(user).unwrap().week_xp);

        for now in [closes, closes + 7 * DAY_MS - 1] {
            clock.set(now);
            let [west, eastern] = ["west", "eastern"].map(|user| recap(&app, user));
            assert_eq!(west.week_end, closes);
            assert_eq!([west.xp, eastern.xp], board, "as the board showed it");
            assert_eq!((west.reviews, eastern.reviews), (6, 2));
            for recap in [west, eastern] {
                assert!(
                    recap.improvement_xp < recap.xp as i64,
                    "two weeks ago counts"
                );
            }
        }
        cleanup(app, path);
    }

    #[tokio::test]
    async fn a_player_who_may_not_see_others_gets_no_place() {
        let _clock = FixedClock::at(MONDAY);
        let (app, path) = accounts(&["ana", "bobby"], &[]).await;
        studied(&app, "ana", &[(6, 2)]);
        studied(&app, "bobby", &[]);
        app.players
            .write()
            .unwrap()
            .get_mut("bobby")
            .unwrap()
            .observed = Arc::new(game::Observed {
            answers: Vec::new(),
            days: [(Clock::default().day(MONDAY - 6 * DAY_MS), 9)].into(),
        });
        let bobby = recap(&app, "bobby");
        assert_eq!(bobby.reviews, 9);
        assert_eq!((bobby.rank, bobby.circle_place), (None, None));
        assert_eq!(recap(&app, "ana").ranked, 2);
        cleanup(app, path);
    }
}
