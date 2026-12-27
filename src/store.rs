use crate::game::{Clock, ClockChange, ClockHistory, Review};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The modification time (in nanoseconds) and size of a collection and its WAL file.
pub(crate) type Signature = Vec<Option<(i64, u64)>>;

pub(crate) struct ReviewChanges<'a> {
    pub reviews: &'a [Review],
    pub offsets: &'a [(i64, i64)],
    pub deleted: &'a [i64],
    pub actions: Option<&'a BTreeMap<i64, String>>,
}

#[derive(Debug, serde::Serialize, PartialEq, Eq)]
pub(crate) struct ReviewState {
    pub revision: String,
    pub undone: bool,
}

#[derive(Default)]
pub(crate) struct Decisions {
    pub states: BTreeMap<i64, ReviewState>,
    pub skipped: HashSet<i64>,
}

/// Fail the whole request if a revision is required or an ID belongs to another card.
#[derive(Debug)]
pub(crate) struct VersionConflict;

impl std::fmt::Display for VersionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("conflicting review identity or revision")
    }
}

impl std::error::Error for VersionConflict {}

/// Only an ID that has been undone with revision support needs extra state.
/// A repeated request returns the current decision, even if its reply was lost.
fn decide(
    tx: &rusqlite::Transaction,
    user: &str,
    changes: &ReviewChanges<'_>,
) -> Result<Decisions, Error> {
    let mut result = Decisions::default();
    let mut get =
        tx.prepare("select revision, undone from review_states where user = ?1 and id = ?2")?;
    let mut change = tx.prepare(
        "insert into review_states (user, id, revision, undone)
         values (?1, ?2, lower(hex(randomblob(16))), ?3)
         on conflict(user, id) do update set
             revision = excluded.revision, undone = excluded.undone
         returning revision, undone",
    )?;
    let read = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ReviewState> {
        Ok(ReviewState {
            revision: r.get(0)?,
            undone: r.get(1)?,
        })
    };
    let rows = changes.reviews.iter().map(|r| (r.id, false));
    let deletes = changes.deleted.iter().map(|id| (*id, true));
    for (id, undo) in rows.chain(deletes) {
        let current = get.query_row(params![user, id], read).optional()?;
        let Some(actions) = changes.actions else {
            if current.is_some_and(|s| s.undone != undo) {
                return Err(Box::new(VersionConflict));
            }
            continue;
        };
        let expected = actions.get(&id);
        let state = match current {
            None if expected.is_some() => return Err(Box::new(VersionConflict)),
            None if !undo => continue,
            Some(s) if s.undone == undo => {
                // A repeated restore acknowledges the current decision. It cannot
                // fill gaps in a different restore that happened in the meantime.
                if !undo && expected.is_some() {
                    result.skipped.insert(id);
                }
                s
            }
            Some(s) if Some(&s.revision) != expected => {
                result.skipped.insert(id);
                s
            }
            _ => change.query_row(params![user, id, undo], read)?,
        };
        result.states.insert(id, state);
    }
    Ok(result)
}

pub struct Store {
    pub(crate) conn: Connection,
    scratch: PathBuf,
}

fn signature(collection: &Path) -> Result<Signature, Error> {
    [collection.to_path_buf(), wal_of(collection)]
        .iter()
        .enumerate()
        .map(|(index, path)| match fs::metadata(path) {
            Ok(metadata) => Ok(Some((
                metadata.modified()?.duration_since(UNIX_EPOCH)?.as_nanos() as i64,
                metadata.len(),
            ))),
            Err(error) if index == 1 && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        })
        .collect()
}

/// A sync server collection read into memory, ready for [`Store::record_sync`].
pub(crate) struct Synced {
    signature: Signature,
    reviews: Vec<Review>,
    clock: Clock,
    updated_at: i64,
}

/// Reads `user`'s collection from the sync server unless its files still match `last`.
/// It needs nothing from the store, so the worker copies and reads collections without
/// holding the store lock. Imports into the same `scratch` must not run at the same time.
pub(crate) fn read_sync(
    scratch: &Path,
    sync_base: &Path,
    user: &str,
    last: Option<&Signature>,
) -> Result<Option<Synced>, Error> {
    let source = sync_base.join(user).join("collection.anki2");
    let before = signature(&source)?;
    if last == Some(&before) {
        return Ok(None);
    }

    let copy = scratch.join(format!("{user}.anki2"));
    let _ = fs::remove_file(wal_of(&copy));
    let _ = fs::remove_file(shm_of(&copy));
    fs::copy(&source, &copy)?;
    if before[1].is_some() {
        fs::copy(wal_of(&source), wal_of(&copy))?;
    }
    if signature(&source)? != before {
        return Err(format!("collection changed while importing {user}; retry required").into());
    }

    let (reviews, clock) = read_collection(&copy)?;
    let _ = fs::remove_file(wal_of(&copy));
    let _ = fs::remove_file(shm_of(&copy));
    let _ = fs::remove_file(&copy);

    let updated_at = before
        .iter()
        .flatten()
        .map(|(modified, _)| modified / 1_000_000)
        .max()
        .unwrap_or_default();
    Ok(Some(Synced {
        signature: before,
        reviews,
        clock,
        updated_at,
    }))
}

fn wal_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    name.into()
}

fn shm_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-shm");
    name.into()
}

fn config_number(conn: &Connection, key: &str) -> Option<i64> {
    let raw: Vec<u8> = conn
        .query_row("select val from config where key = ?1", [key], |r| r.get(0))
        .ok()?;
    serde_json::from_slice::<f64>(&raw).ok().map(|n| n as i64)
}

/// The player's current clock, or the default for someone who never uploaded.
pub fn clock_in(conn: &Connection, user: &str) -> rusqlite::Result<Clock> {
    let clock = conn
        .query_row(
            "select offset_west_min, rollover_hour from clocks where user = ?1",
            [user],
            |r| {
                Ok(Clock {
                    offset_west_min: r.get(0)?,
                    rollover_hour: r.get(1)?,
                })
            },
        )
        .optional()?;
    Ok(clock.unwrap_or_default())
}

impl Store {
    pub fn open(state_dir: &Path) -> Result<Self, Error> {
        fs::create_dir_all(state_dir)?;
        let scratch = state_dir.join("scratch");
        fs::create_dir_all(&scratch)?;
        let conn = Connection::open(state_dir.join("ankiquest.db"))?;
        #[cfg(test)]
        conn.execute_batch("pragma synchronous = off;")?;
        conn.execute_batch(
            "pragma journal_mode = wal;
             create table if not exists reviews (
                 user text not null,
                 id integer not null,
                 cid integer not null,
                 last_ivl integer not null,
                 ivl integer,
                 time_ms integer not null,
                 kind integer not null,
                 ease integer,
                 primary key (user, id)
             ) without rowid;
             create table if not exists review_states (
                 user text not null,
                 id integer not null,
                 revision text not null,
                 undone integer not null,
                 primary key (user, id)
             ) without rowid;
             create trigger if not exists reject_undone_review before insert on reviews
             when exists (select 1 from review_states where user = new.user and id = new.id and undone)
             begin
                 select raise(abort, 'review was undone');
             end;
             create table if not exists review_offsets (
                 user text not null,
                 id integer not null,
                 offset_west_min integer not null,
                 primary key (user, id)
             ) without rowid;
             create table if not exists clocks (
                 user text primary key,
                 offset_west_min integer not null,
                 rollover_hour integer not null
             );
             create table if not exists clock_history (
                 user text not null,
                 effective_from_ms integer not null,
                 offset_west_min integer not null,
                 rollover_hour integer not null,
                 primary key (user, effective_from_ms)
             ) without rowid;
             create table if not exists seen (
                 user text not null,
                 key text not null,
                 primary key (user, key)
             ) without rowid;
             create table if not exists review_syncs (
                 user text primary key,
                 received_at integer not null
             ) without rowid;",
        )?;
        crate::accounts::initialize(&conn)?;
        crate::two_factor::initialize(&conn)?;
        crate::terms::initialize(&conn)?;
        crate::oauth::initialize(&conn)?;
        crate::social::initialize(&conn)?;
        crate::avatars::initialize(&conn)?;
        crate::packs::initialize(&conn)?;
        crate::conquests::initialize(&conn)?;
        crate::i18n::initialize(&conn)?;
        crate::companions::initialize(&conn)?;
        crate::decks::initialize(&conn)?;
        crate::deck_copies::initialize(&conn)?;
        crate::subscriptions::initialize(&conn)?;
        crate::freezes::initialize(&conn)?;
        crate::competition::initialize(&conn)?;
        crate::reminders::initialize(&conn)?;
        crate::challenges::initialize(&conn)?;
        crate::weekly_challenges::initialize(&conn)?;
        crate::admin::initialize(&conn)?;
        crate::dev::initialize(&conn)?;
        crate::goals::initialize(&conn)?;
        crate::wins::initialize(&conn)?;
        crate::synced_settings::initialize(&conn)?;
        crate::crash_reports::initialize(&conn)?;
        crate::reports::initialize(&conn)?;
        crate::reports::email::initialize(&conn)?;
        // Expire overdue rows before the first request after downtime.
        crate::reports::prune(&conn, crate::app::now_ms())?;
        crate::observations::initialize(&conn)?;
        crate::donations::initialize(&conn)?;
        initialize_sync_signatures(&conn)?;
        crate::migrations::run(&conn)?;
        Ok(Self { conn, scratch })
    }

    pub fn users(&self) -> Result<Vec<String>, Error> {
        let mut stmt = self.conn.prepare("select user from clocks order by user")?;
        let users = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(users)
    }

    pub fn reviews(&self, user: &str) -> Result<Vec<Review>, Error> {
        let mut stmt = self.conn.prepare(
            "select id, cid, last_ivl, ivl, time_ms, kind, ease from reviews where user = ?1 order by id",
        )?;
        let reviews = stmt
            .query_map([user], |r| {
                Ok(Review {
                    id: r.get(0)?,
                    cid: r.get(1)?,
                    last_ivl: r.get(2)?,
                    ivl: r.get(3)?,
                    ease: r.get(6)?,
                    time_ms: r.get(4)?,
                    kind: r.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(reviews)
    }

    pub fn clock(&self, user: &str) -> Result<Clock, Error> {
        Ok(clock_in(&self.conn, user)?)
    }

    /// Every clock the player has kept, so each review reads against the one it
    /// was recorded under rather than the one they keep today.
    pub fn clock_history(&self, user: &str) -> Result<ClockHistory, Error> {
        let mut statement = self.conn.prepare(
            "select effective_from_ms, offset_west_min, rollover_hour from clock_history
             where user = ?1 order by effective_from_ms",
        )?;
        let changes = statement
            .query_map([user], |r| {
                Ok(ClockChange {
                    effective_from_ms: r.get(0)?,
                    clock: Clock {
                        offset_west_min: r.get(1)?,
                        rollover_hour: r.get(2)?,
                    },
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if changes.is_empty() {
            return Ok(ClockHistory::single(self.clock(user)?));
        }
        Ok(ClockHistory::new(changes))
    }

    pub fn is_known(&self, user: &str) -> Result<bool, Error> {
        Ok(self
            .conn
            .query_row("select 1 from clocks where user = ?1", [user], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Players whose client has sent at least one review upload.
    pub fn synced_users(&self) -> Result<std::collections::HashSet<String>, Error> {
        Ok(self
            .conn
            .prepare("select user from review_syncs")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn last_review_sync(&self, user: &str) -> Result<Option<i64>, Error> {
        self.conn
            .query_row(
                "select received_at from review_syncs where user = ?1",
                [user],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn mark_seen(&self, user: &str, key: &str) -> Result<bool, Error> {
        let changed = self.conn.execute(
            "insert or ignore into seen (user, key) values (?1, ?2)",
            [user, key],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn is_seen(&self, user: &str, key: &str) -> Result<bool, Error> {
        Ok(self.conn.query_row(
            "select exists (select 1 from seen where user = ?1 and key = ?2)",
            [user, key],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn scratch(&self) -> &Path {
        &self.scratch
    }

    /// The collection files the last import of `user` saw. They are kept in the database,
    /// so a restart does not import every collection again.
    pub(crate) fn sync_signature(&self, user: &str) -> Result<Option<Signature>, Error> {
        let files: Option<String> = self
            .conn
            .query_row(
                "select files from sync_signatures where user = ?1",
                [user],
                |r| r.get(0),
            )
            .optional()?;
        // An unreadable signature only costs one more import.
        Ok(files.and_then(|files| serde_json::from_str(&files).ok()))
    }

    /// Stores what [`read_sync`] read, dated from when the collection last changed.
    pub(crate) fn record_sync(&mut self, user: &str, synced: &Synced) -> Result<(), Error> {
        self.upsert_at(user, &synced.reviews, &[], synced.clock, synced.updated_at)?;
        self.conn.execute(
            "insert into sync_signatures (user, files) values (?1, ?2)
             on conflict (user) do update set files = excluded.files",
            params![user, serde_json::to_string(&synced.signature)?],
        )?;
        Ok(())
    }

    /// [`read_sync`] and [`Store::record_sync`] in one step, holding the store throughout.
    #[cfg(test)]
    pub fn ingest(&mut self, sync_base: &Path, user: &str) -> Result<bool, Error> {
        let last = self.sync_signature(user)?;
        match read_sync(&self.scratch, sync_base, user, last.as_ref())? {
            Some(synced) => {
                self.record_sync(user, &synced)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    #[cfg(test)]
    pub fn upsert(
        &mut self,
        user: &str,
        reviews: &[Review],
        deleted: &[i64],
        clock: Clock,
    ) -> Result<(), Error> {
        self.upsert_at(user, reviews, deleted, clock, crate::app::now_ms())
    }

    /// [`Store::upsert`] for an upload whose client stamped reviews with the UTC offset
    /// (`offset_west_min`) they were made on: `offsets` pairs a review id with its offset.
    /// The clock history then changes where the reviews say the player moved, not only
    /// when an upload first reports the new clock, so reviews made offline after a move,
    /// or queued over a daylight-saving change, land on the day they were made on.
    /// Return the same decisions for the in-memory player and the upload response.
    pub(crate) fn upsert_stamped(
        &mut self,
        user: &str,
        changes: ReviewChanges<'_>,
        clock: Clock,
    ) -> Result<Decisions, Error> {
        self.store_changes(user, changes, clock, crate::app::now_ms())
    }

    fn upsert_at(
        &mut self,
        user: &str,
        reviews: &[Review],
        deleted: &[i64],
        clock: Clock,
        received_at: i64,
    ) -> Result<(), Error> {
        self.upsert_stamped_at(user, reviews, &[], deleted, clock, received_at)
    }

    fn upsert_stamped_at(
        &mut self,
        user: &str,
        reviews: &[Review],
        offsets: &[(i64, i64)],
        deleted: &[i64],
        clock: Clock,
        received_at: i64,
    ) -> Result<(), Error> {
        let changes = ReviewChanges {
            reviews,
            offsets,
            deleted,
            // A collection import cannot deliberately restore a review.
            actions: Some(&BTreeMap::new()),
        };
        self.store_changes(user, changes, clock, received_at)?;
        Ok(())
    }

    fn store_changes(
        &mut self,
        user: &str,
        changes: ReviewChanges<'_>,
        clock: Clock,
        received_at: i64,
    ) -> Result<Decisions, Error> {
        let tx = self.conn.transaction()?;
        let decisions = decide(&tx, user, &changes)?;
        let ReviewChanges {
            reviews,
            offsets,
            deleted,
            ..
        } = changes;
        {
            let mut insert = tx.prepare(
                // A resend fills in the interval and button older uploads left out.
                "insert into reviews (user, id, cid, last_ivl, ivl, time_ms, kind, ease)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 on conflict (user, id) do update set
                     ivl = coalesce(reviews.ivl, excluded.ivl),
                     ease = coalesce(reviews.ease, excluded.ease)
                 where reviews.cid = excluded.cid",
            )?;
            for r in reviews {
                // Direct imports may supply both lists. A deleted row must never
                // reach the insert trigger, even temporarily.
                if decisions.skipped.contains(&r.id)
                    || decisions.states.get(&r.id).is_some_and(|s| s.undone)
                {
                    continue;
                }
                let written = insert.execute(params![
                    user, r.id, r.cid, r.last_ivl, r.ivl, r.time_ms, r.kind, r.ease
                ])?;
                if written == 0 {
                    return Err(Box::new(VersionConflict));
                }
            }
            let mut forget =
                tx.prepare("delete from review_offsets where user = ?1 and id = ?2")?;
            let mut delete = tx.prepare("delete from reviews where user = ?1 and id = ?2")?;
            for id in deleted {
                if decisions.skipped.contains(id) {
                    continue;
                }
                forget.execute(params![user, id])?;
                delete.execute(params![user, id])?;
            }
            record_stamps(
                &tx,
                user,
                offsets,
                &decisions.skipped,
                clock.rollover_hour,
                received_at,
            )?;
            // A clock that differs from the last one we saw starts a new entry,
            // dated from this upload: the reviews already here were kept under
            // the old one. The first entry a player gets reaches back forever,
            // since there is nothing before it to date the change against.
            // A clock read before the newest change is stale and leaves both alone.
            let latest = tx
                .query_row(
                    "select effective_from_ms, offset_west_min, rollover_hour from clock_history
                     where user = ?1 order by effective_from_ms desc limit 1",
                    params![user],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()?;
            let stale = latest.is_some_and(|(from, _, _)| received_at < from);
            if !stale {
                tx.execute(
                    "insert into clocks (user, offset_west_min, rollover_hour) values (?1, ?2, ?3)
                     on conflict (user) do update set
                         offset_west_min = excluded.offset_west_min,
                         rollover_hour = excluded.rollover_hour",
                    params![user, clock.offset_west_min, clock.rollover_hour],
                )?;
            }
            let moved = latest.is_none_or(|(_, offset_west_min, rollover_hour)| {
                offset_west_min != clock.offset_west_min || rollover_hour != clock.rollover_hour
            });
            if moved && !stale {
                let effective_from_ms = if latest.is_none() { 0 } else { received_at };
                tx.execute(
                    "insert into clock_history
                         (user, effective_from_ms, offset_west_min, rollover_hour)
                     values (?1, ?2, ?3, ?4)
                     on conflict (user, effective_from_ms) do update set
                         offset_west_min = excluded.offset_west_min,
                         rollover_hour = excluded.rollover_hour",
                    params![
                        user,
                        effective_from_ms,
                        clock.offset_west_min,
                        clock.rollover_hour
                    ],
                )?;
            }
            tx.execute(
                "insert into review_syncs (user, received_at) values (?1, ?2)
                 on conflict(user) do update set received_at = max(review_syncs.received_at, excluded.received_at)",
                params![user, received_at],
            )?;
        }
        tx.commit()?;
        Ok(decisions)
    }
}

/// Writes the offsets reviews were stamped with into the player's clock history: a review
/// whose offset differs from the clock in force when it was made starts a new entry at
/// that review, keeping the rollover hour of the entry it splits (a stamp says where the
/// player was, not their settings). Stamps from the future are ignored, as are those that
/// agree with the history already; entries that end up repeating the one before them
/// are folded into it. A player's first stamp reaches back forever, like a first clock.
fn record_stamps(
    tx: &rusqlite::Transaction,
    user: &str,
    offsets: &[(i64, i64)],
    skipped: &HashSet<i64>,
    rollover_hour: i64,
    received_at: i64,
) -> Result<(), Error> {
    if offsets.is_empty() {
        return Ok(());
    }
    // A later review may have agreed with the clock and left no change point. Keep the
    // exact offsets, then replay each insertion and its next known neighbour. This bounds
    // the effect of a late stamp without rereading the entire collection.
    let mut remember = tx.prepare(
        "insert or ignore into review_offsets (user, id, offset_west_min)
         select ?1, ?2, ?3 where exists (select 1 from reviews where user = ?1 and id = ?2)",
    )?;
    let mut nearby = tx.prepare(
        "select id, offset_west_min from review_offsets
         where user = ?1 and id >= ?2 order by id limit 2",
    )?;
    let mut stamps = std::collections::BTreeMap::new();
    for &(id, offset) in offsets {
        if skipped.contains(&id)
            || !(1..=received_at).contains(&id)
            || remember.execute(params![user, id, offset])? == 0
        {
            continue;
        }
        let mut rows = nearby.query(params![user, id])?;
        while let Some(row) = rows.next()? {
            stamps.insert(row.get::<_, i64>(0)?, row.get::<_, i64>(1)?);
        }
    }
    if stamps.is_empty() {
        return Ok(());
    }
    let before: Vec<(i64, i64, i64)> = tx
        .prepare(
            "select effective_from_ms, offset_west_min, rollover_hour from clock_history
             where user = ?1 order by effective_from_ms",
        )?
        .query_map([user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut history = before.clone();
    for (id, offset) in stamps {
        if history.is_empty() {
            history.push((0, offset, rollover_hour));
            continue;
        }
        let at = history
            .partition_point(|(from, _, _)| *from <= id)
            .saturating_sub(1);
        let (from, in_force, rollover) = history[at];
        if in_force == offset {
            continue;
        }
        if from == id {
            history[at].1 = offset;
        } else {
            history.insert(at + 1, (id, offset, rollover));
        }
    }
    history.dedup_by(|later, earlier| (later.1, later.2) == (earlier.1, earlier.2));
    if history != before {
        tx.execute("delete from clock_history where user = ?1", [user])?;
        let mut insert = tx.prepare(
            "insert into clock_history (user, effective_from_ms, offset_west_min, rollover_hour)
             values (?1, ?2, ?3, ?4)",
        )?;
        for (from, offset, rollover) in history {
            insert.execute(params![user, from, offset, rollover])?;
        }
    }
    Ok(())
}

fn initialize_sync_signatures(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "create table if not exists sync_signatures (
             user text primary key,
             files text not null
         ) without rowid;",
    )
}

fn read_collection(path: &Path) -> Result<(Vec<Review>, Clock), Error> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "select id, cid, lastIvl, ivl, time, type, ease from revlog where ease > 0 and type < 4 order by id",
    )?;
    let reviews = stmt
        .query_map([], |r| {
            Ok(Review {
                id: r.get(0)?,
                cid: r.get(1)?,
                last_ivl: r.get(2)?,
                ivl: Some(r.get(3)?),
                ease: Some(r.get(6)?),
                time_ms: r.get(4)?,
                kind: r.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let defaults = Clock::default();
    let clock = Clock {
        offset_west_min: config_number(&conn, "localOffset").unwrap_or(defaults.offset_west_min),
        rollover_hour: config_number(&conn, "rollover").unwrap_or(defaults.rollover_hour),
    };
    Ok((reviews, clock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::cleanup;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ankiquest-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_collection(base: &Path, user: &str) -> Connection {
        fs::create_dir_all(base.join(user)).unwrap();
        let conn = Connection::open(base.join(user).join("collection.anki2")).unwrap();
        conn.execute_batch(
            "create table revlog (id integer primary key, cid integer, usn integer, ease integer,
                 ivl integer, lastIvl integer, factor integer, time integer, type integer);
             create table config (KEY text primary key, usn integer, mtime_secs integer, val blob) without rowid;
             insert into config values ('rollover', 0, 0, cast('5' as blob)), ('localOffset', 0, 0, cast('-120' as blob));
             insert into revlog values (1000, 1, 0, 3, 1, 0, 2500, 4000, 0);
             insert into revlog values (2000, 2, 0, 1, 1, 30, 2500, 6000, 1);
             insert into revlog values (3000, 2, 0, 0, 1, 30, 2500, 0, 4);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn late_trip_stamp_preserves_a_known_return_day() {
        let dir = temp_dir("clock-late-trip");
        let mut store = Store::open(&dir).unwrap();
        let berlin = Clock {
            offset_west_min: -60,
            rollover_hour: 4,
        };
        let study = |id| Review {
            id,
            cid: id,
            last_ivl: 0,
            ivl: None,
            ease: None,
            time_ms: 5_000,
            kind: 1,
        };
        const HOUR: i64 = 3_600_000;
        let home = 1_792_987_200_000;
        let early = home - 72 * HOUR;
        let travel = home - 18 * HOUR;
        store
            .upsert_stamped_at(
                "hill",
                &[study(early), study(home)],
                &[(early, -60), (home, -60)],
                &[],
                berlin,
                home + 1_000,
            )
            .unwrap();
        let before = store.clock_history("hill").unwrap().day(home);
        store
            .upsert_stamped_at(
                "hill",
                &[study(travel)],
                &[(travel, 180)],
                &[],
                berlin,
                home + 2_000,
            )
            .unwrap();
        let history = store.clock_history("hill").unwrap();
        assert_eq!(history.at(travel).offset_west_min, 180);
        assert_eq!(history.day(home), before);
        assert_eq!(history.at(home), berlin);
    }

    #[test]
    fn stamps_survive_every_order_and_reconnect() {
        let dir = temp_dir("clock-offline-orders");
        let mut store = Store::open(&dir).unwrap();
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let routes = [
            [-60, 180, -60],
            [-60, -120, -120],
            [-120, -60, -60],
            [420, 480, 480],
            [480, 420, 420],
            [-330, -345, -330],
            [0, -840, 720],
            [180, -60, 180],
            [-60, -60, -60],
        ];
        let times = [1_792_728_000_000, 1_792_922_400_000, 1_792_987_200_000];
        for (i, offsets) in routes.into_iter().enumerate() {
            for (j, order) in orders.into_iter().enumerate() {
                let user = format!("traveler{i}x{j}");
                let clock = Clock {
                    offset_west_min: offsets[2],
                    rollover_hour: 4,
                };
                for (n, k) in order.into_iter().enumerate() {
                    let id = times[k];
                    let review = Review {
                        id,
                        cid: id,
                        last_ivl: 1,
                        ivl: Some(2),
                        ease: Some(3),
                        time_ms: 1_000,
                        kind: 1,
                    };
                    for _ in 0..2 {
                        store
                            .upsert_stamped_at(
                                &user,
                                &[review],
                                &[(id, offsets[k])],
                                &[],
                                clock,
                                times[2] + n as i64 + 1,
                            )
                            .unwrap();
                    }
                }
                let history = store.clock_history(&user).unwrap();
                for (id, offset) in times.into_iter().zip(offsets) {
                    let actual = Clock {
                        offset_west_min: offset,
                        ..clock
                    };
                    assert_eq!(history.at(id), actual, "{user} stamp {id}");
                    assert_eq!(history.day(id), actual.day(id), "{user} day {id}");
                }
            }
        }
        cleanup(store, dir);
    }

    #[test]
    fn stamped_reviews_date_a_move_from_where_they_were_made() {
        let dir = temp_dir("clock-stamps");
        let mut store = Store::open(&dir).unwrap();
        let buenos_aires = Clock {
            offset_west_min: 180,
            rollover_hour: 4,
        };
        let berlin = Clock {
            offset_west_min: -60,
            rollover_hour: 4,
        };
        let study = |id| Review {
            id,
            cid: id,
            last_ivl: 0,
            ivl: None,
            ease: None,
            time_ms: 5_000,
            kind: 1,
        };
        const HOUR: i64 = 3_600_000;
        // Saturday evening in Buenos Aires, uploaded there.
        let saturday = 1_791_331_200_000;
        store
            .upsert_stamped_at(
                "hill",
                &[study(saturday)],
                &[(saturday, 180)],
                &[],
                buenos_aires,
                saturday + 1_000,
            )
            .unwrap();
        // One more review at the airport, then two days offline, landing in Berlin.
        let airport = saturday + 3 * HOUR;
        let landed = saturday + 20 * HOUR;
        let next_day = landed + 24 * HOUR;
        let upload = next_day + HOUR;
        let reviews = [study(airport), study(landed), study(next_day)];
        let unstamped = {
            let dir = temp_dir("clock-unstamped");
            let mut store = Store::open(&dir).unwrap();
            store
                .upsert_at(
                    "hill",
                    &[study(saturday)],
                    &[],
                    buenos_aires,
                    saturday + 1_000,
                )
                .unwrap();
            store
                .upsert_at("hill", &reviews, &[], berlin, upload)
                .unwrap();
            store.clock_history("hill").unwrap()
        };
        assert_eq!(
            unstamped.at(landed),
            buenos_aires,
            "without stamps the move dates from the upload"
        );
        store
            .upsert_stamped_at(
                "hill",
                &reviews,
                &[(airport, 180), (landed, -60), (next_day, -60)],
                &[],
                berlin,
                upload,
            )
            .unwrap();
        let history = store.clock_history("hill").unwrap();
        assert_eq!(history.at(airport), buenos_aires);
        assert_eq!(
            history.at(landed),
            berlin,
            "the move dates from the first review made in Berlin"
        );
        assert_eq!(history.current(), berlin);
        let rows: i64 = store
            .conn
            .query_row(
                "select count(*) from clock_history where user = 'hill'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rows, 2,
            "the upload's own clock agrees with the stamps and adds nothing"
        );

        // Agreeing stamps, a stamp from the future and a resend change nothing.
        store
            .upsert_stamped_at(
                "hill",
                &reviews,
                &[(next_day, -60), (upload + 10 * HOUR, 180)],
                &[],
                berlin,
                upload + HOUR,
            )
            .unwrap();
        assert_eq!(store.clock_history("hill").unwrap(), history);

        // A phone that queued a review back in Buenos Aires, before the move, sets it right.
        let late = study(saturday + 2 * HOUR);
        store
            .upsert_stamped_at(
                "hill",
                &[late],
                &[(late.id, 180)],
                &[],
                berlin,
                upload + 2 * HOUR,
            )
            .unwrap();
        assert_eq!(store.clock_history("hill").unwrap(), history);
    }

    #[test]
    fn a_first_upload_can_carry_its_own_move() {
        let dir = temp_dir("clock-stamps-first");
        let mut store = Store::open(&dir).unwrap();
        let study = |id| Review {
            id,
            cid: id,
            last_ivl: 0,
            ivl: None,
            ease: None,
            time_ms: 5_000,
            kind: 1,
        };
        let (before, after) = (1_791_000_000_000, 1_791_100_000_000);
        let california = Clock {
            offset_west_min: 420,
            rollover_hour: 4,
        };
        store
            .upsert_stamped_at(
                "hill",
                &[study(before), study(after)],
                &[(before, -120), (after, 420)],
                &[],
                california,
                after + 1_000,
            )
            .unwrap();
        let history = store.clock_history("hill").unwrap();
        assert_eq!(
            history.at(i64::MIN).offset_west_min,
            -120,
            "the first stamp reaches back"
        );
        assert_eq!(history.at(after), california);
    }

    #[test]
    fn a_changed_clock_is_recorded_and_older_reviews_keep_the_old_one() {
        let dir = temp_dir("clock-history");
        let mut store = Store::open(&dir).unwrap();
        let berlin = Clock {
            offset_west_min: -120,
            rollover_hour: 4,
        };
        let california = Clock {
            offset_west_min: 420,
            rollover_hour: 4,
        };
        let study = |id| Review {
            id,
            cid: id,
            last_ivl: 0,
            ivl: None,
            ease: None,
            time_ms: 5_000,
            kind: 1,
        };
        let morning = study(1_791_010_800_000); // 3 Oct 09:00 Berlin
        let afternoon = study(1_791_151_200_000); // 4 Oct 15:00 California

        store
            .upsert_at("hill", &[morning], &[], berlin, 1_791_011_000_000)
            .unwrap();
        store
            .upsert_at("hill", &[], &[], berlin, 1_791_050_000_000)
            .unwrap();
        store
            .upsert_at("hill", &[afternoon], &[], california, 1_791_151_500_000)
            .unwrap();

        let history = store.clock_history("hill").unwrap();
        assert_eq!(history.current(), california);
        assert_eq!(
            history.at(morning.id),
            berlin,
            "the Berlin morning is still read on the clock it was studied under"
        );
        assert_eq!(
            history.day(morning.id) + 1,
            history.day(afternoon.id),
            "the two days run consecutively, with no empty day between them"
        );

        store
            .upsert_at("hill", &[], &[], california, 1_791_200_000_000)
            .unwrap();
        assert_eq!(
            store.clock_history("hill").unwrap(),
            history,
            "an unchanged clock does not record another move"
        );

        store
            .upsert_at("hill", &[], &[], berlin, 1_791_100_000_000)
            .unwrap();
        assert_eq!(
            store.clock_history("hill").unwrap(),
            history,
            "a clock read before the newest change is stale"
        );
        assert_eq!(store.clock("hill").unwrap(), california);
    }

    #[test]
    fn a_player_recorded_before_clocks_had_a_history_gets_one_reaching_back() {
        let dir = temp_dir("clock-history-migration");
        let berlin = Clock {
            offset_west_min: -120,
            rollover_hour: 4,
        };
        {
            let store = Store::open(&dir).unwrap();
            store
                .conn
                .execute(
                    "insert into clocks (user, offset_west_min, rollover_hour) values (?1, ?2, ?3)",
                    params!["hill", berlin.offset_west_min, berlin.rollover_hour],
                )
                .unwrap();
            store
                .conn
                .execute_batch("delete from clock_history; pragma user_version = 0;")
                .unwrap();
        }
        let store = Store::open(&dir).unwrap();
        let history = store.clock_history("hill").unwrap();
        assert_eq!(history.current(), berlin);
        assert_eq!(
            history.at(0),
            berlin,
            "the only clock we know about covers everything already uploaded"
        );
    }

    #[test]
    fn ingests_reviews_and_clock_once() {
        let dir = temp_dir("ingest");
        let base = dir.join("sync");
        let source = fake_collection(&base, "hill");
        let mut store = Store::open(&dir.join("state")).unwrap();

        assert!(store.ingest(&base, "hill").unwrap());
        assert!(!store.ingest(&base, "hill").unwrap());
        let first_import_at = store.last_review_sync("hill").unwrap();
        drop(store);
        let mut store = Store::open(&dir.join("state")).unwrap();
        assert!(
            !store.ingest(&base, "hill").unwrap(),
            "an unchanged collection is not imported again after a restart"
        );
        assert_eq!(store.last_review_sync("hill").unwrap(), first_import_at);
        let reviews = store.reviews("hill").unwrap();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[1].last_ivl, 30);
        assert_eq!(
            reviews.iter().map(|r| r.ease).collect::<Vec<_>>(),
            [Some(3), Some(1)],
            "the button comes from the revlog"
        );
        assert_eq!(
            store.clock("hill").unwrap(),
            Clock {
                offset_west_min: -120,
                rollover_hour: 5
            }
        );
        assert_eq!(store.users().unwrap(), vec!["hill".to_string()]);

        source
            .execute(
                "insert into revlog values (4000, 3, 0, 3, 1, 0, 2500, 4000, 0)",
                [],
            )
            .unwrap();
        drop(source);
        assert!(store.ingest(&base, "hill").unwrap());
        assert_eq!(store.reviews("hill").unwrap().len(), 3);

        assert!(store.mark_seen("hill", "level:2").unwrap());
        assert!(!store.mark_seen("hill", "level:2").unwrap());
        assert!(store.ingest(&base, "missing").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resend_fills_in_intervals_and_buttons_older_uploads_left_out() {
        let dir = temp_dir("intervals");
        let mut store = Store::open(&dir).unwrap();
        let review = |ivl, ease| Review {
            id: 1,
            cid: 1,
            last_ivl: 0,
            ivl,
            ease,
            time_ms: 5000,
            kind: 1,
        };
        let clock = Clock::default();
        store
            .upsert("hill", &[review(None, None)], &[], clock)
            .unwrap();
        assert_eq!(store.reviews("hill").unwrap()[0].ivl, None);
        assert_eq!(store.reviews("hill").unwrap()[0].ease, None);
        store
            .upsert("hill", &[review(Some(4), Some(3))], &[], clock)
            .unwrap();
        store
            .upsert("hill", &[review(Some(9), Some(1))], &[], clock)
            .unwrap();
        assert_eq!(
            store.reviews("hill").unwrap()[0].ivl,
            Some(4),
            "a known interval stays"
        );
        assert_eq!(
            store.reviews("hill").unwrap()[0].ease,
            Some(3),
            "a known button stays"
        );
        cleanup(store, dir);
    }

    #[test]
    fn undone_reviews_are_deleted() {
        let dir = temp_dir("undo");
        let mut store = Store::open(&dir).unwrap();
        let review = |id| Review {
            id,
            cid: 1,
            last_ivl: 0,
            ivl: None,
            ease: None,
            time_ms: 4000,
            kind: 1,
        };
        let clock = Clock::default();
        store
            .upsert("hill", &[review(1), review(2), review(3)], &[], clock)
            .unwrap();
        store
            .upsert("hill", &[review(4)], &[2, 3, 99], clock)
            .unwrap();
        let ids: Vec<i64> = store
            .reviews("hill")
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![1, 4]);
        drop(store);
        let mut reopened = Store::open(&dir).unwrap();
        reopened
            .upsert("hill", &[review(2), review(3)], &[], clock)
            .unwrap();
        assert_eq!(reopened.reviews("hill").unwrap(), [review(1), review(4)]);
        reopened.upsert("ana", &[review(2)], &[], clock).unwrap();
        assert_eq!(reopened.reviews("ana").unwrap(), [review(2)]);
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }
}
