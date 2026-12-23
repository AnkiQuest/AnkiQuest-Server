//! The running server's shared state: configuration, the store, and every player's reviews.

use crate::config::Config;
use crate::game::{self, Clock, ClockHistory, Profile, Review, Week};
use crate::store::{Error, Store};
use crate::{access, accounts, competition, decks, worker};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct Player {
    pub(crate) reviews: Arc<Vec<Review>>,
    /// Study a client observed without the review log; see [`game::Observed`].
    pub(crate) observed: Arc<game::Observed>,
    pub(crate) clock: Clock,
    /// Every clock they have kept, so old reviews keep the days they fell in.
    pub(crate) clock_history: ClockHistory,
    pub(crate) freeze_policy: game::FreezePolicy,
    /// Changes whenever anything above does, so cached standings know they are stale.
    pub(crate) revision: u64,
}

pub(crate) static REVISIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn next_revision() -> u64 {
    REVISIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Standings computed recently, so boards and the tick do not recompute every history on every read.
#[derive(Default)]
pub(crate) struct StandingCache(pub(crate) Mutex<HashMap<String, CachedStanding>>);

pub(crate) struct CachedStanding {
    pub(crate) key: (u64, game::ReviewWeighting, u64, i64, i64),
    pub(crate) computed_at: i64,
    pub(crate) recent: bool,
    pub(crate) profile: Arc<Profile>,
}

/// How long a standing stays fresh while its player has studied in the last hour,
/// because the rolling hour board moves with every minute.
const STANDING_TTL_MS: i64 = 60_000;
/// How much study history a cached standing keeps: enough for the weekly recap,
/// which compares the last two closed weeks until the current one ends.
const STANDING_HISTORY_DAYS: usize = 22;

pub(crate) struct App {
    pub(crate) config: Config,
    pub(crate) access: access::Access,
    pub(crate) accounts: accounts::Directory,
    pub(crate) week: Week,
    pub(crate) store: Mutex<Store>,
    pub(crate) players: RwLock<HashMap<String, Player>>,
    pub(crate) standings: StandingCache,
    /// Whole profiles, cached on the same keys as the standings: every poll asks for one.
    pub(crate) profiles: StandingCache,
    pub(crate) heartbeat: worker::Heartbeat,
    pub(crate) rank_weeks: crate::boards::RankWeeks,
    /// Crash reports each client address sent in the last hour.
    pub(crate) crash_reports: crate::crash_reports::Limiter,
    /// Donations without an account, by client address, in the last hour and running now.
    pub(crate) donation_traffic: crate::donations::Traffic,
}

impl App {
    /// Rereads `user`'s reviews and settings into the cached player.
    pub(crate) fn reload_player(&self, store: &Store, user: &str) -> Result<(), Error> {
        let player = load_player(store, user)?;
        self.players
            .write()
            .unwrap()
            .insert(user.to_string(), player);
        Ok(())
    }

    /// Brings the cached player up to date after [`Store::upsert`] recorded an upload, by
    /// merging the upload the way the database did instead of rereading every review.
    /// Returns whether the player's reviews or clock changed.
    pub(crate) fn apply_upload(
        &self,
        store: &Store,
        user: &str,
        reviews: &[Review],
        deleted: &[i64],
    ) -> Result<bool, Error> {
        let clock = store.clock(user)?;
        let clock_history = store.clock_history(user)?;
        let freeze_policy = store.freeze_policy(user)?;
        let mut players = self.players.write().unwrap();
        let Some(player) = players.get_mut(user) else {
            drop(players);
            self.reload_player(store, user)?;
            return Ok(true);
        };
        let merged = merge_upload(&player.reviews, reviews, deleted);
        let changed = merged.is_some() || clock_history != player.clock_history;
        if let Some(merged) = merged {
            player.reviews = Arc::new(merged);
        }
        player.clock = clock;
        player.clock_history = clock_history;
        player.freeze_policy = freeze_policy;
        if changed {
            player.revision = next_revision();
        }
        Ok(changed)
    }

    /// Rereads `user`'s observed study into the cached player after an observation upload.
    /// Returns whether it or the player's clock changed.
    pub(crate) fn apply_observed(&self, store: &Store, user: &str) -> Result<bool, Error> {
        let observed = crate::observations::load(&store.conn, user)?;
        let clock = store.clock(user)?;
        let clock_history = store.clock_history(user)?;
        let mut players = self.players.write().unwrap();
        let Some(player) = players.get_mut(user) else {
            drop(players);
            self.reload_player(store, user)?;
            return Ok(true);
        };
        let changed = *player.observed != observed || clock_history != player.clock_history;
        player.observed = Arc::new(observed);
        player.clock = clock;
        player.clock_history = clock_history;
        if changed {
            player.revision = next_revision();
        }
        Ok(changed)
    }

    pub(crate) fn recipient(&self, user: String) -> decks::Recipient {
        decks::Recipient {
            display: self.display(&user),
            user,
        }
    }

    /// `users` as recipients, ordered by display name and then user name.
    pub(crate) fn sorted_recipients(
        &self,
        users: impl IntoIterator<Item = String>,
    ) -> Vec<decks::Recipient> {
        let mut recipients: Vec<_> = users.into_iter().map(|user| self.recipient(user)).collect();
        recipients.sort_by(|a, b| a.display.cmp(&b.display).then_with(|| a.user.cmp(&b.user)));
        recipients
    }

    pub(crate) fn display(&self, user: &str) -> String {
        self.accounts
            .account(user)
            .map(|account| account.display)
            .or_else(|| self.config.users.get(user).and_then(|u| u.display.clone()))
            .unwrap_or_else(|| user.into())
    }

    /// Anyone this server knows: configured users and accounts.
    pub(crate) fn is_user(&self, user: &str) -> bool {
        self.config.users.contains_key(user) || self.accounts.contains(user)
    }

    /// Whether `user` can sign in: an account, or a configured user with a token.
    pub(crate) fn can_sign_in(&self, user: &str) -> bool {
        self.accounts.contains(user) || self.configured_with_token(user)
    }

    fn configured_with_token(&self, user: &str) -> bool {
        self.config.token(user).is_some()
    }

    /// Players who can sign in: configured users with a token, and every account.
    pub(crate) fn members(&self) -> BTreeSet<String> {
        self.config
            .users
            .keys()
            .filter(|user| self.configured_with_token(user))
            .cloned()
            .chain(self.accounts.users())
            .collect()
    }

    pub(crate) fn profile(&self, user: &str) -> Option<Profile> {
        self.cached_profile(user).map(|profile| (*profile).clone())
    }

    /// A player's whole profile — the standing plus the heatmap, achievements and full
    /// history — cached on the same keys as [`Self::standing`], because every poll asks
    /// for it and recomputing walks the player's whole review history.
    pub(crate) fn cached_profile(&self, user: &str) -> Option<Arc<Profile>> {
        self.cached(&self.profiles, user, |_| {})
    }

    /// The player's profile from `cache`, or computed, cut down by `trim` and cached.
    fn cached(
        &self,
        cache: &StandingCache,
        user: &str,
        trim: fn(&mut Profile),
    ) -> Option<Arc<Profile>> {
        let now = now_ms();
        let players = self.players.read().unwrap();
        let player = players.get(user)?;
        let key = (
            player.revision,
            game::review_weighting(),
            game::streak_rule_version(),
            player.clock_history.day(now),
            now.div_euclid(3_600_000),
        );
        if let Some(cached) = cache.0.lock().unwrap().get(user)
            && cached.key == key
            && (!cached.recent || now - cached.computed_at < STANDING_TTL_MS)
        {
            return Some(cached.profile.clone());
        }
        let recent = player
            .reviews
            .last()
            .is_some_and(|r| r.id > now - 3_600_000);
        let mut profile = game::compute_observed(
            user,
            &self.display(user),
            &player.reviews,
            &player.observed,
            &player.clock_history,
            &self.week,
            now,
            &player.freeze_policy,
        );
        trim(&mut profile);
        let profile = Arc::new(profile);
        // Deletion takes the write lock before it clears the caches, so inserting while the
        // read guard is held keeps a deleted player's profile out of them.
        #[cfg(test)]
        tests::before_cache_insert(self);
        cache.0.lock().unwrap().insert(
            user.to_string(),
            CachedStanding {
                key,
                computed_at: now,
                recent,
                profile: profile.clone(),
            },
        );
        drop(players);
        Some(profile)
    }

    pub(crate) fn preview(&self, user: &str, pending: &[Review]) -> Option<Profile> {
        let players = self.players.read().unwrap();
        let player = players.get(user)?;
        let last = player.reviews.last().map_or(0, |r| r.id);
        let mut fresh: Vec<Review> = pending.iter().filter(|r| r.id > last).copied().collect();
        fresh.sort_by_key(|r| r.id);
        fresh.dedup_by_key(|r| r.id);
        let merged = [player.reviews.as_slice(), &fresh].concat();
        Some(game::compute_observed(
            user,
            &self.display(user),
            &merged,
            &player.observed,
            &player.clock_history,
            &self.week,
            now_ms(),
            &player.freeze_policy,
        ))
    }

    /// A player's standing: their profile without the heatmap, achievements and older history.
    /// It is cached until the player uploads, their Anki day or the clock hour changes,
    /// or a minute passes while they have studied in the last hour.
    pub(crate) fn standing(&self, user: &str) -> Option<Arc<Profile>> {
        self.cached(&self.standings, user, |profile| {
            profile.heatmap = Vec::new();
            profile.achievements = Vec::new();
            let older = profile.history.len().saturating_sub(STANDING_HISTORY_DAYS);
            profile.history.drain(..older);
        })
    }

    pub(crate) fn forget_standing(&self, user: &str) {
        self.standings.0.lock().unwrap().remove(user);
        self.profiles.0.lock().unwrap().remove(user);
    }

    pub(crate) fn standings_among(&self, users: &BTreeSet<String>) -> Vec<Arc<Profile>> {
        let players: Vec<String> = self
            .players
            .read()
            .unwrap()
            .keys()
            .filter(|user| users.contains(*user))
            .cloned()
            .collect();
        players.iter().filter_map(|u| self.standing(u)).collect()
    }

    /// Players `user` can send things to: members of their circle other than themselves.
    pub(crate) fn reachable(
        &self,
        store: &Store,
        user: &str,
    ) -> rusqlite::Result<BTreeSet<String>> {
        let circle = self.circle(&store.conn, user)?;
        Ok(self
            .members()
            .into_iter()
            .filter(|other| other != user && circle.contains(other))
            .collect())
    }

    /// The monthly competition still covers the original community only.
    pub(crate) fn legacy_participants(&self) -> Vec<competition::Participant> {
        self.participants()
            .into_iter()
            .filter(|participant| self.legacy(&participant.user))
            .collect()
    }

    pub(crate) fn participants(&self) -> Vec<competition::Participant> {
        let users = self.known_users();
        let players = self.players.read().unwrap();
        users
            .into_iter()
            .map(|user| {
                let player = players.get(&user);
                competition::Participant {
                    display: self.display(&user),
                    reviews: player.map_or_else(Default::default, |p| p.reviews.clone()),
                    observed: player.map_or_else(Default::default, |p| p.observed.clone()),
                    clock_history: player
                        .map_or_else(ClockHistory::default, |p| p.clock_history.clone()),
                    freeze_policy: player
                        .map_or_else(game::FreezePolicy::default, |p| p.freeze_policy.clone()),
                    user,
                }
            })
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    static FIXED_NOW_MS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Pins [`now_ms`] on the calling thread, so a test answers the same on any day, and
/// returns the pin it replaces.
#[cfg(test)]
pub(crate) fn fix_now_ms(ms: Option<i64>) -> Option<i64> {
    FIXED_NOW_MS.replace(ms)
}

/// [`tokio::task::spawn_blocking`], keeping a test's pinned [`now_ms`] on the blocking thread.
pub(crate) fn spawn_blocking<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> tokio::task::JoinHandle<R> {
    #[cfg(test)]
    let fixed = FIXED_NOW_MS.get();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        FIXED_NOW_MS.set(fixed);
        work()
    })
}

pub(crate) fn now_ms() -> i64 {
    #[cfg(test)]
    if let Some(ms) = FIXED_NOW_MS.get() {
        return ms;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Marks every event `profile` shows as seen, so none of them is announced later.
pub(crate) fn mark_events_seen(store: &Store, user: &str, profile: &Profile) -> Result<(), Error> {
    for event in &profile.events {
        store.mark_seen(user, &event.key)?;
    }
    if let Some(goal) = crate::goals::event(&store.conn, user, profile)? {
        store.mark_seen(user, &goal.key)?;
    }

    // Companions earned by the history being recorded join without a moment.
    for moment in crate::companions::moments(store, user, profile)? {
        store.mark_seen(user, &moment.key)?;
    }
    Ok(())
}

/// `old` (sorted by id) with an upload applied as [`Store::upsert`] applies it: new reviews
/// are added, a resent review only fills in a missing interval and button, and deleted ids go.
/// `None` when nothing changes.
fn merge_upload(old: &[Review], new: &[Review], deleted: &[i64]) -> Option<Vec<Review>> {
    if new.is_empty() && deleted.is_empty() {
        return None;
    }
    let mut incoming = new.to_vec();
    incoming.sort_by_key(|r| r.id);
    incoming.dedup_by(|later, first| {
        let same = later.id == first.id;
        if same {
            first.ivl = first.ivl.or(later.ivl);
            first.ease = first.ease.or(later.ease);
        }
        same
    });
    let deleted: HashSet<i64> = deleted.iter().copied().collect();
    let mut merged = Vec::with_capacity(old.len() + incoming.len());
    let (mut kept, mut added) = (old.iter().peekable(), incoming.into_iter().peekable());
    loop {
        let next = match (kept.peek(), added.peek()) {
            (Some(a), Some(b)) if a.id == b.id => {
                let review = Review {
                    ivl: a.ivl.or(b.ivl),
                    ease: a.ease.or(b.ease),
                    ..**a
                };
                kept.next();
                added.next();
                review
            }
            (Some(a), Some(b)) if a.id < b.id => *kept.next().unwrap(),
            (Some(_), None) => *kept.next().unwrap(),
            (_, Some(_)) => added.next().unwrap(),
            (None, None) => break,
        };
        if !deleted.contains(&next.id) {
            merged.push(next);
        }
    }
    (merged != old).then_some(merged)
}

pub(crate) fn load_player(store: &Store, user: &str) -> Result<Player, Error> {
    Ok(Player {
        reviews: Arc::new(store.reviews(user)?),
        observed: Arc::new(crate::observations::load(&store.conn, user)?),
        clock: store.clock(user)?,
        clock_history: store.clock_history(user)?,
        freeze_policy: store.freeze_policy(user)?,
        revision: next_revision(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    #[test]
    fn an_upload_changes_the_cached_player_as_it_changes_the_database() {
        let (app, path) = fixture();
        let review = |id, ivl| Review {
            id,
            cid: id,
            last_ivl: 1,
            ivl,
            ease: None,
            time_ms: 4000,
            kind: 1,
        };
        let upload = |reviews: &[Review], deleted: &[i64]| {
            let mut store = app.store.lock().unwrap();
            store
                .upsert("cerro", reviews, deleted, Clock::default())
                .unwrap();
            let changed = app.apply_upload(&store, "cerro", reviews, deleted).unwrap();
            let cached = app.players.read().unwrap()["cerro"].reviews.clone();
            assert_eq!(*cached, store.reviews("cerro").unwrap());
            changed
        };
        assert!(upload(&[review(3, None), review(1, Some(2))], &[]));
        let revision = app.players.read().unwrap()["cerro"].revision;
        assert!(
            !upload(&[review(1, None), review(3, None)], &[]),
            "a resend of what is already there changes nothing"
        );
        assert_eq!(app.players.read().unwrap()["cerro"].revision, revision);
        assert!(upload(
            &[
                review(3, Some(5)),
                review(2, None),
                review(2, Some(7)),
                review(4, None)
            ],
            &[1, 4]
        ));
        assert!(upload(&[], &[3]));
        assert!(!upload(&[], &[9]));
        cleanup(app, path);
    }

    #[test]
    fn a_resend_fills_in_the_button_in_the_cached_player() {
        let (app, path) = fixture();
        let review = |id, ease| Review {
            id,
            cid: id,
            last_ivl: 1,
            ivl: Some(2),
            ease,
            time_ms: 4000,
            kind: 1,
        };
        let upload = |reviews: &[Review]| {
            let mut store = app.store.lock().unwrap();
            store
                .upsert("cerro", reviews, &[], Clock::default())
                .unwrap();
            app.apply_upload(&store, "cerro", reviews, &[]).unwrap();
            let cached = app.players.read().unwrap()["cerro"].reviews.clone();
            assert_eq!(*cached, store.reviews("cerro").unwrap());
            cached
        };

        // An older client's rows have no button; a newer client's resend fills it in.
        upload(&[review(1, None), review(2, Some(1))]);
        let cached = upload(&[review(1, Some(3)), review(2, Some(3))]);
        assert_eq!(cached[0].ease, Some(3), "a missing button is filled in");
        assert_eq!(cached[1].ease, Some(1), "a known button is kept");

        // The same row twice in one upload keeps the button either copy has.
        let cached = upload(&[review(4, None), review(4, Some(2))]);
        assert_eq!(cached[2].ease, Some(2));
        cleanup(app, path);
    }

    #[test]
    fn standings_are_cached_until_the_player_changes_and_stay_small() {
        // Keep the fixture's last ten minutes within one study day.
        let _clock = FixedClock::at(STUDY_TIME);

        let (app, path) = fixture();
        with_reviews(&app, "cerro", 5);
        let first = app.standing("cerro").unwrap();
        assert!(
            Arc::ptr_eq(&first, &app.standing("cerro").unwrap()),
            "a second read is served from the cache"
        );
        assert!(first.heatmap.is_empty() && first.achievements.is_empty());
        assert!(
            !app.profile("cerro").unwrap().heatmap.is_empty(),
            "the full profile keeps everything"
        );
        with_reviews(&app, "cerro", 9);
        let second = app.standing("cerro").unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "new reviews replace the cached standing"
        );
        assert!(second.today.reviews > first.today.reviews);
        cleanup(app, path);
    }

    #[test]
    fn profiles_are_cached_until_the_player_changes() {
        let _clock = FixedClock::at(STUDY_TIME);
        let (app, path) = fixture();
        with_reviews(&app, "cerro", 5);
        let first = app.cached_profile("cerro").unwrap();
        assert!(
            !first.heatmap.is_empty() && !first.achievements.is_empty(),
            "the cached profile keeps everything a poll answers with"
        );
        assert!(
            Arc::ptr_eq(&first, &app.cached_profile("cerro").unwrap()),
            "a second poll is served from the cache"
        );
        with_reviews(&app, "cerro", 9);
        let second = app.cached_profile("cerro").unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "new reviews recompute the profile"
        );
        assert!(second.today.reviews > first.today.reviews);
        cleanup(app, path);
    }

    thread_local! {
        /// Whether a deletion could have removed the player at each cache insertion
        /// of this thread.
        static REMOVABLE: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(super) fn before_cache_insert(app: &App) {
        let removable = app.players.try_write().is_ok();
        REMOVABLE.with_borrow_mut(|seen| seen.push(removable));
    }

    /// Deletion removes the player and then clears the caches, so a profile inserted after
    /// the player could be removed would stay in memory with the deleted history.
    #[test]
    fn a_player_cannot_be_removed_before_their_profile_is_cached() {
        let _clock = FixedClock::at(STUDY_TIME);
        let (app, path) = fixture();
        with_reviews(&app, "cerro", 5);
        REMOVABLE.take();

        app.cached_profile("cerro").unwrap();
        assert_eq!(REMOVABLE.take(), [false], "the whole profile");
        app.standing("cerro").unwrap();
        assert_eq!(REMOVABLE.take(), [false], "the standing");

        // The guard ends with the read, so the deletion that waited can go on.
        app.players.write().unwrap().remove("cerro");
        app.forget_standing("cerro");
        assert!(app.profiles.0.lock().unwrap().is_empty());
        assert!(app.standings.0.lock().unwrap().is_empty());
        cleanup(app, path);
    }
}
