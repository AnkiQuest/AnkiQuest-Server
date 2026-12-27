//! Private, opt-in challenges and cooperative goals. Reviews count only after joining.
use crate::access::authorized;
use crate::app::{App, now_ms};
use crate::competition::Participant;
use crate::game::DAY_MS;
use crate::i18n::{english, phrase};
use crate::store::Store;
use crate::web_util::store_error;
use crate::{competition, decks, weekly_challenges};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::types::{FromSql, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    /// Over a rate limit.
    TooMany(&'static str),
    Forbidden,
    NotFound,
    Storage(rusqlite::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(value)
    }
}

#[derive(Clone, Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    StudyDays,
    Reviews,
}

impl Kind {
    fn key(&self) -> &'static str {
        match self {
            Self::StudyDays => "study_days",
            Self::Reviews => "reviews",
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub title: String,
    pub kind: Kind,
    pub cooperative: bool,
    pub target: u64,
    pub duration_days: u32,
    pub recipients: Vec<String>,
    /// Keep the full goal duration until every invited member agrees.
    #[serde(default)]
    pub start_when_ready: bool,
    /// New clients keep the same key when retrying one deliberate creation.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub action: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemberAction {
    Accept,
    Decline,
    Leave,
    Cancel,
    Unknown,
}

impl From<&str> for MemberAction {
    fn from(value: &str) -> Self {
        match value {
            "accept" => Self::Accept,
            "decline" => Self::Decline,
            "leave" => Self::Leave,
            "cancel" => Self::Cancel,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum MemberStatus {
    Invited,
    Accepted,
    Declined,
    Left,
    Other(String),
}

impl FromSql for MemberStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Ok(match value.as_str()? {
            "invited" => Self::Invited,
            "accepted" => Self::Accepted,
            "declined" => Self::Declined,
            "left" => Self::Left,
            // Preserve the stored value if an older database has an unfamiliar status.
            value => Self::Other(value.to_owned()),
        })
    }
}

impl Serialize for MemberStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Invited => "invited",
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Left => "left",
            Self::Other(value) => value,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeState {
    Declined,
    Cancelled,
    Complete,
    Ended,
    Waiting,
    Upcoming,
    Active,
}

#[derive(Serialize, Debug)]
pub struct Member {
    pub user: String,
    pub display: String,
    pub status: MemberStatus,
    pub progress: u64,
}

#[derive(Serialize, Debug)]
pub struct Challenge {
    pub id: i64,
    pub title: String,
    pub kind: Kind,
    pub cooperative: bool,
    pub creator: String,
    pub start_at: i64,
    pub end_at: i64,
    pub target: u64,
    pub members: Vec<Member>,
    pub progress: u64,
    pub status: ChallengeState,
    pub weekly: bool,
    pub started: bool,
    pub start_when_ready: bool,
}

/// How many people one player can invite to challenges in any 24 hours. Cancelling a
/// challenge frees its open slot but not these, so invitations cannot be sent again and again.
pub const DAILY_INVITES: i64 = 60;

/// Invitations `user` sent in the 24 hours before `now`.
fn invites_sent(conn: &Connection, user: &str, now: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "select count(*) from notifications where sender=?1 and kind='challenge_invite' and created_at>?2",
        params![user, now - DAY_MS],
        |r| r.get(0),
    )
}

pub fn initialize(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "create table if not exists community_challenges (
           id integer primary key, creator text not null, title text not null,
           kind text not null, cooperative integer not null, target integer not null,
           start_at integer not null, end_at integer not null, cancelled integer not null default 0
         );
         create table if not exists community_members (
           challenge integer not null, user text not null, status text not null,
           joined_at integer, left_at integer,
           primary key (challenge, user),
           foreign key (challenge) references community_challenges(id)
         );
         create index if not exists community_members_user on community_members(user);
         create table if not exists community_requests (
           creator text not null, request_id text not null, challenge integer not null,
           payload text not null, primary key(creator,request_id)
         ) without rowid;
         create table if not exists community_deferred_goals (
           challenge integer primary key, duration_days integer not null,
           started integer not null default 0,
           foreign key (challenge) references community_challenges(id)
         );",
    )
}

pub fn create(
    store: &mut Store,
    user: &str,
    request: &Create,
    eligible: &BTreeSet<String>,
    now: i64,
) -> Result<i64, Error> {
    if request.request_id.as_ref().is_some_and(|key| {
        key.len() < 8
            || key.len() > 128
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) {
        return Err(Error::Invalid(
            "Use an 8–128 character request ID containing letters, numbers, hyphens or underscores.",
        ));
    }
    let title = request.title.trim();
    if !crate::web_util::valid_title(title, 80) {
        return Err(Error::Invalid("Use a title between 1 and 80 characters."));
    }
    if !(1..=31).contains(&request.duration_days) || !(1..=100_000).contains(&request.target) {
        return Err(Error::Invalid(
            "Choose 1–31 days and a target between 1 and 100,000.",
        ));
    }
    let recipients: BTreeSet<_> = request.recipients.iter().cloned().collect();
    if recipients.is_empty()
        || recipients.len() > 30
        || recipients.len() != request.recipients.len()
        || recipients.contains(user)
        || recipients.iter().any(|name| !eligible.contains(name))
    {
        return Err(Error::Invalid(
            "Select 1–30 different people from the available players.",
        ));
    }
    // A rolling duration may straddle an extra local day; targets still stay attainable
    // without relying on that partial day, or on reviews before acceptance.
    let max_days = u64::from(request.duration_days)
        * if request.cooperative {
            recipients.len() as u64 + 1
        } else {
            1
        };
    if request.kind == Kind::StudyDays && request.target > max_days {
        return Err(Error::Invalid(
            "The study-day target exceeds the available participant days.",
        ));
    }
    let mut payload = serde_json::json!({"title":title,"kind":request.kind,
        "cooperative":request.cooperative,"target":request.target,
        "duration_days":request.duration_days,"recipients":recipients});
    // Preserve old request IDs when an older client retries after an upgrade.
    if request.start_when_ready {
        payload["start_when_ready"] = true.into();
    }
    let payload = payload.to_string();
    if let Some(key) = &request.request_id {
        let previous: Option<(i64,String)> = store.conn.query_row(
            "select challenge,payload from community_requests where creator=?1 and request_id=?2",
            params![user,key], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((id, previous)) = previous {
            return if previous == payload {
                Ok(id)
            } else {
                Err(Error::Invalid(
                    "That request ID belongs to a different challenge.",
                ))
            };
        }
    }
    // Completed goals remain open until the creator closes them or their
    // original deadline passes; the UI permits closing a completed goal.
    let active: i64 = store.conn.query_row(
        "select count(*) from community_challenges where creator=?1 and end_at>?2 and cancelled=0",
        params![user, now],
        |row| row.get(0),
    )?;
    if active >= 10 {
        return Err(Error::Invalid(
            "You already have 10 open challenges. Close or cancel one first.",
        ));
    }
    if invites_sent(&store.conn, user, now)? + recipients.len() as i64 > DAILY_INVITES {
        return Err(Error::TooMany(
            "You sent a lot of invitations today. Try again tomorrow.",
        ));
    }
    let tx = store.conn.transaction()?;
    tx.execute(
        "insert into community_challenges (creator,title,kind,cooperative,target,start_at,end_at)
         values (?1,?2,?3,?4,?5,?6,?7)",
        params![
            user,
            title,
            request.kind.key(),
            request.cooperative,
            request.target as i64,
            now,
            if request.start_when_ready {
                i64::MAX
            } else {
                now + i64::from(request.duration_days) * DAY_MS
            }
        ],
    )?;
    let id = tx.last_insert_rowid();
    if request.start_when_ready {
        tx.execute(
            "insert into community_deferred_goals(challenge,duration_days) values(?1,?2)",
            params![id, request.duration_days],
        )?;
    }
    tx.execute(
        "insert into community_members (challenge,user,status,joined_at) values (?1,?2,'accepted',?3)",
        params![id, user, now],
    )?;
    for recipient in recipients {
        tx.execute(
            "insert into community_members (challenge,user,status) values (?1,?2,'invited')",
            params![id, recipient],
        )?;
        notice(&tx, &recipient, user, id, title, "challenge_invite", now)?;
    }
    if let Some(key) = &request.request_id {
        tx.execute("insert into community_requests(creator,request_id,challenge,payload) values(?1,?2,?3,?4)",
            params![user,key,id,payload])?;
    }
    tx.commit()?;
    Ok(id)
}

pub fn act(store: &mut Store, user: &str, id: i64, action: &str, now: i64) -> Result<(), Error> {
    let tx = store.conn.transaction()?;
    let row: Option<(String, String, i64, bool)> = tx
        .query_row(
            "select creator,title,end_at,cancelled from community_challenges where id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (creator, title, end, cancelled) = row.ok_or(Error::NotFound)?;
    let membership: Option<MemberStatus> = tx
        .query_row(
            "select status from community_members where challenge=?1 and user=?2",
            params![id, user],
            |r| r.get(0),
        )
        .optional()?;
    let status = membership.ok_or(Error::Forbidden)?;
    let action = MemberAction::from(action);
    if (action == MemberAction::Cancel && creator == user && cancelled)
        || (action == MemberAction::Accept && creator != user && status == MemberStatus::Accepted)
        || (action == MemberAction::Decline && status == MemberStatus::Declined)
        || (action == MemberAction::Leave && status == MemberStatus::Left)
    {
        return Ok(());
    }
    if cancelled || now >= end {
        return Err(Error::Invalid("This challenge has ended."));
    }
    let start = ChallengeStart::read(&tx, id)?;
    match action {
        MemberAction::Cancel if creator == user => {
            tx.execute(
                "update community_challenges set cancelled=1,end_at=min(end_at,?2) where id=?1",
                params![id, now],
            )?;
        }
        MemberAction::Accept if status == MemberStatus::Invited => {
            tx.execute(
                "update community_members set status='accepted',joined_at=?3 where challenge=?1 and user=?2 and status='invited'",
                params![id,user,now],
            )?;
            let all_accepted: bool = tx.query_row(
                "select not exists(select 1 from community_members where challenge=?1 and status='invited')",
                [id],
                |r| r.get(0),
            )?;
            if all_accepted {
                start.activate(&tx, id, now)?;
            }
            notice(&tx, &creator, user, id, &title, "challenge_accepted", now)?;
        }
        MemberAction::Decline if status == MemberStatus::Invited => {
            tx.execute(
                "update community_members set status='declined',left_at=?3 where challenge=?1 and user=?2",
                params![id,user,now],
            )?;
            if start.waiting() {
                tx.execute(
                    "update community_challenges set cancelled=1,end_at=min(end_at,?2) where id=?1",
                    params![id, now],
                )?;
            }
        }
        MemberAction::Leave if status == MemberStatus::Accepted && creator != user => {
            tx.execute(
                "update community_members set status='left',left_at=?3 where challenge=?1 and user=?2",
                params![id,user,now],
            )?;
        }
        MemberAction::Cancel => return Err(Error::Forbidden),
        _ => {
            return Err(Error::Invalid(
                "That action is not available for this invitation.",
            ));
        }
    }
    tx.execute(
        "update notifications set read_at=coalesce(read_at,?3)
        where recipient=?1 and challenge_id=?2 and kind='challenge_invite'",
        params![user, id, now],
    )?;
    cancel_stale_invites(&tx, now)?;
    tx.commit()?;
    Ok(())
}

/// Commit event identity and delivery in the same transaction as membership changes.
pub(crate) fn notice(
    conn: &Connection,
    to: &str,
    from: &str,
    id: i64,
    title: &str,
    kind: &str,
    now: i64,
) -> rusqlite::Result<Option<Sent>> {
    if kind == "challenge_invite" && crate::social::muted(conn, to, from)? {
        // The invitation still shows among their challenges, but nothing tells them.
        return Ok(None);
    }
    let key = format!("challenge:{id}:{kind}:{from}");
    if conn.execute(
        "insert or ignore into seen(user,key) values(?1,?2)",
        params![to, key],
    )? == 0
    {
        return Ok(None);
    }
    let (heading, body) = if crate::weekly_challenges::started(conn, id)?.is_some() {
        match kind {
            "challenge_invite" => (
                phrase("Weekly challenge invitation"),
                english(
                    "{0} invited you to a weekly goal: study on 3 days each.",
                    &[from],
                ),
            ),
            "challenge_accepted" => (
                phrase("Weekly challenge started"),
                english(
                    "{0} accepted your weekly goal. Your seven days start now.",
                    &[from],
                ),
            ),
            _ => (
                phrase("Weekly challenge complete"),
                english("You both finished your weekly goal. Well done!", &[]),
            ),
        }
    } else {
        match kind {
            "challenge_invite" => (
                phrase("Challenge invitation"),
                english("{0} invited you to {1}.", &[from, title]),
            ),
            "challenge_accepted" => (
                phrase("Invitation accepted"),
                english("{0} joined {1}.", &[from, title]),
            ),
            _ => (
                phrase("Challenge complete"),
                english("You reached the goal in {0}.", &[title]),
            ),
        }
    };
    conn.execute(
        "insert into notifications(recipient,sender,title,body,day,created_at,kind,challenge_id)
        values(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            to,
            from,
            heading,
            body,
            crate::store::clock_in(conn, to)?.day(now),
            now,
            kind,
            id
        ],
    )?;
    Ok(Some(Sent {
        id: conn.last_insert_rowid(),
        title: heading,
        body,
    }))
}

/// A notice [`notice`] just wrote.
pub(crate) struct Sent {
    pub(crate) id: i64,
    pub(crate) title: &'static str,
    pub(crate) body: String,
}

/// Keeps a finished challenge as `member`'s win, with how their study stood when it was noticed.
fn challenge_win(
    conn: &Connection,
    member: &str,
    challenge: i64,
    sent: &Sent,
    players: &[Participant],
    now: i64,
) -> rusqlite::Result<()> {
    let stats = players
        .iter()
        .find(|player| player.user == member)
        .map_or_else(
            || serde_json::json!({}),
            |player| crate::wins::stats(&player.profile(&crate::game::Week::BOARD, now)),
        );
    let day = crate::store::clock_in(conn, member)?.day(now);
    if let Some(win) = crate::wins::create(
        conn,
        member,
        &format!("challenge:{challenge}"),
        day,
        now,
        sent.title,
        &sent.body,
        &stats,
    )? {
        crate::wins::attach(conn, sent.id, win)?;
    }
    Ok(())
}

fn deferred_goal(conn: &Connection, id: i64) -> rusqlite::Result<Option<(bool, i64)>> {
    conn.query_row(
        "select started,duration_days from community_deferred_goals where challenge=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

#[derive(Clone, Copy)]
enum ChallengeStart {
    Immediate,
    WeeklyWaiting,
    WeeklyStarted,
    CustomWaiting(i64),
    CustomStarted,
}

impl ChallengeStart {
    /// Project both stored goal types into one start state.
    fn read(conn: &Connection, id: i64) -> rusqlite::Result<Self> {
        if let Some(started) = weekly_challenges::started(conn, id)? {
            return Ok(if started {
                Self::WeeklyStarted
            } else {
                Self::WeeklyWaiting
            });
        }
        Ok(match deferred_goal(conn, id)? {
            Some((false, days)) => Self::CustomWaiting(days),
            Some((true, _)) => Self::CustomStarted,
            None => Self::Immediate,
        })
    }

    fn waiting(self) -> bool {
        matches!(self, Self::WeeklyWaiting | Self::CustomWaiting(_))
    }

    /// Last acceptance -> shared start and end -> accepted members -> saved start.
    fn activate(self, tx: &Transaction<'_>, id: i64, now: i64) -> rusqlite::Result<()> {
        let (duration, mark_started) = match self {
            Self::WeeklyWaiting => (
                weekly_challenges::DURATION_MS,
                "update community_weekly_goals set started=1 where challenge=?1",
            ),
            Self::CustomWaiting(days) => (
                days * DAY_MS,
                "update community_deferred_goals set started=1 where challenge=?1",
            ),
            _ => return Ok(()),
        };
        tx.execute(
            "update community_challenges set start_at=?2,end_at=?3 where id=?1",
            params![id, now, now + duration],
        )?;
        tx.execute(
            "update community_members set joined_at=?2 where challenge=?1 and status='accepted'",
            params![id, now],
        )?;
        tx.execute(mark_started, [id])?;
        Ok(())
    }
}

/// Stops pushing invitations to challenges that were cancelled, ended, or already started.
pub fn cancel_stale_invites(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "update notifications set push_cancelled=1 where kind='challenge_invite'
         and challenge_id in (select c.id from community_challenges c
         left join community_weekly_goals w on w.challenge=c.id
         left join community_deferred_goals d on d.challenge=c.id
         where c.cancelled=1 or c.end_at<=?1 or w.started=1 or d.started=1)",
        [now],
    )?;
    Ok(())
}

/// Progress is derived from reviews, so completion events are reconciled after
/// review uploads/polls and before personal challenge or Activity reads.
pub fn refresh(store: &mut Store, players: &[Participant], now: i64) -> Result<(), crate::Error> {
    reconcile(store, players, now, None)
}

/// [`refresh`] for the challenges `member` belongs to: the only ones their upload can
/// complete. The worker's tick still reconciles every challenge.
pub fn refresh_member(
    store: &mut Store,
    players: &[Participant],
    now: i64,
    member: &str,
) -> Result<(), crate::Error> {
    reconcile(store, players, now, Some(member))
}

fn reconcile(
    store: &mut Store,
    players: &[Participant],
    now: i64,
    member: Option<&str>,
) -> Result<(), crate::Error> {
    cancel_stale_invites(&store.conn, now)?;
    let viewers = match member {
        Some(member) => vec![member.to_string()],
        None => store
            .conn
            .prepare(
                "select distinct creator from community_challenges
            where cancelled=0 and end_at>=?1",
            )?
            .query_map([now - 90 * DAY_MS], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?,
    };
    let mut complete = Vec::new();
    for viewer in viewers {
        complete.extend(
            list(store, &viewer, players, now)
                .map_err(|error| format!("challenge progress: {error:?}"))?
                .into_iter()
                .filter(|challenge| {
                    challenge.status == ChallengeState::Complete
                        && challenge.end_at >= now - 90 * DAY_MS
                }),
        );
    }
    let tx = store.conn.transaction()?;
    for challenge in complete {
        for member in challenge
            .members
            .iter()
            .filter(|member| member.status == MemberStatus::Accepted)
        {
            if let Some(sent) = notice(
                &tx,
                &member.user,
                "",
                challenge.id,
                &challenge.title,
                "challenge_complete",
                now,
            )? {
                challenge_win(&tx, &member.user, challenge.id, &sent, players, now)?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn list(
    store: &Store,
    user: &str,
    players: &[Participant],
    now: i64,
) -> Result<Vec<Challenge>, Error> {
    // Keep every open invitation actionable; only completed history is bounded.
    // Reached goals are still open until cancelled or their deadline passes.
    let mut query = store.conn.prepare(
        "select c.id,c.title,c.kind,c.cooperative,c.creator,c.start_at,c.end_at,c.target,c.cancelled
         from community_challenges c join community_members m on m.challenge=c.id
         where m.user=?1 and m.status in ('accepted','invited')
           and ((c.cancelled=0 and c.end_at>?2) or c.id in (
             select history.id from community_challenges history
             join community_members membership on membership.challenge=history.id
             where membership.user=?1 and membership.status in ('accepted','invited')
               and (history.cancelled<>0 or history.end_at<=?2)
             order by history.id desc limit 100
           ))
         order by c.id desc",
    )?;
    let rows = query
        .query_map(params![user, now], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                u64::from(r.get::<_, u32>(7)?),
                r.get::<_, bool>(8)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut challenges = Vec::new();
    for (id, title, kind, cooperative, creator, start_at, end_at, target, cancelled) in rows {
        let start = ChallengeStart::read(&store.conn, id)?;
        let weekly = matches!(
            start,
            ChallengeStart::WeeklyWaiting | ChallengeStart::WeeklyStarted
        );
        let start_when_ready = matches!(
            start,
            ChallengeStart::CustomWaiting(_) | ChallengeStart::CustomStarted
        );
        let started = !start.waiting();
        let kind = if kind == "study_days" {
            Kind::StudyDays
        } else {
            Kind::Reviews
        };
        let mut query = store.conn.prepare(
            "select user,status,joined_at from community_members where challenge=?1 order by user",
        )?;
        let members = query
            .query_map([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, MemberStatus>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let members: Vec<Member> = members
            .into_iter()
            .map(|(member, status, joined)| {
                let player = players.iter().find(|p| p.user == member);
                let mut count = 0;
                let mut days = BTreeSet::new();
                if started
                    && status == MemberStatus::Accepted
                    && let (Some(player), Some(joined)) = (player, joined)
                {
                    // Observed answers count as reviews, and their days as study days.
                    for at in player.answer_times() {
                        if at >= joined.max(start_at) && at < end_at && at <= now {
                            count += 1;
                            days.insert(player.clock_history.day(at));
                        }
                    }
                }
                Member {
                    display: player.map_or_else(|| member.clone(), |p| p.display.clone()),
                    user: member,
                    status,
                    progress: if kind == Kind::StudyDays {
                        days.len() as u64
                    } else {
                        count
                    },
                }
            })
            .collect();
        let progress = members.iter().map(|m| m.progress).sum();
        let complete = started
            && (!weekly || members.iter().all(|m| m.status == MemberStatus::Accepted))
            && if cooperative {
                progress >= target
            } else {
                !members.iter().any(|m| m.status == MemberStatus::Invited)
                    && members
                        .iter()
                        .filter(|m| m.status == MemberStatus::Accepted)
                        .all(|m| m.progress >= target)
            };
        let status = if cancelled
            && (weekly || start_when_ready)
            && !started
            && members.iter().any(|m| m.status == MemberStatus::Declined)
        {
            ChallengeState::Declined
        } else if cancelled {
            ChallengeState::Cancelled
        } else if complete {
            ChallengeState::Complete
        } else if now >= end_at {
            ChallengeState::Ended
        } else if !started {
            ChallengeState::Waiting
        } else if now < start_at {
            ChallengeState::Upcoming
        } else {
            ChallengeState::Active
        };
        challenges.push(Challenge {
            id,
            title,
            kind,
            cooperative,
            creator,
            start_at,
            end_at,
            target,
            members,
            progress,
            status,
            weekly,
            started,
            start_when_ready,
        });
    }
    Ok(challenges)
}

#[derive(Serialize)]
struct ChallengeList {
    challenges: Vec<Challenge>,
    recipients: Vec<decks::Recipient>,
    weekly_suggestion: Option<weekly_challenges::Suggestion>,
    /// Why other members' progress reads 0; see [`crate::reciprocity`].
    #[serde(skip_serializing_if = "Option::is_none")]
    locked: Option<crate::reciprocity::Lock>,
}

/// `challenges` as `user` may see them before their first review: their own progress only.
fn withhold_progress(challenges: &mut [Challenge], user: &str) {
    for challenge in challenges {
        for member in challenge.members.iter_mut().filter(|m| m.user != user) {
            member.progress = 0;
        }
        challenge.progress = challenge.members.iter().map(|m| m.progress).sum();
    }
}

/// The player and everyone they can challenge, with display names.
fn challenge_roster(
    app: &App,
    store: &Store,
    user: &str,
) -> rusqlite::Result<std::collections::BTreeMap<String, String>> {
    let mut roster = app.reachable(store, user)?;
    if app.members().contains(user) {
        roster.insert(user.to_string());
    }
    Ok(roster
        .into_iter()
        .map(|name| (name.clone(), app.display(&name)))
        .collect())
}

type ChallengeFailure = (StatusCode, Json<serde_json::Value>);

fn challenge_error(error: Error) -> ChallengeFailure {
    let (status, message) = match error {
        Error::Invalid(message) => (StatusCode::BAD_REQUEST, message),
        Error::TooMany(message) => (StatusCode::TOO_MANY_REQUESTS, message),
        Error::Forbidden => (StatusCode::FORBIDDEN, "This challenge is private."),
        Error::NotFound => (StatusCode::NOT_FOUND, "Challenge not found."),
        Error::Storage(error) => {
            log_error!("challenge storage failed: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The challenge could not be saved. Please try again.",
            )
        }
    };
    (status, Json(serde_json::json!({"error":message})))
}

fn require_owner(app: &App, user: &str, headers: &HeaderMap) -> Result<(), ChallengeFailure> {
    if authorized(app, user, headers) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error":"Check your player and token."})),
        ))
    }
}

fn refresh_failed(error: crate::Error) -> ChallengeFailure {
    (
        store_error(error),
        Json(serde_json::json!({"error":"Unable to refresh challenges."})),
    )
}

fn challenge_list(
    app: &App,
    store: &Store,
    user: &str,
    players: &[competition::Participant],
) -> Result<ChallengeList, Error> {
    let recipients = app.sorted_recipients(app.reachable(store, user)?);
    let mut challenges = list(store, user, players, now_ms())?;
    let locked = app.member_lock(user);
    if locked.is_some() {
        withhold_progress(&mut challenges, user);
    }
    Ok(ChallengeList {
        challenges,
        recipients,
        locked,
        weekly_suggestion: weekly_challenges::suggestion(
            store,
            user,
            &challenge_roster(app, store, user)?,
            &app.week,
            now_ms(),
        )?,
    })
}

async fn get_challenges(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
) -> Result<Json<ChallengeList>, ChallengeFailure> {
    require_owner(&app, &user, &headers)?;
    let mut store = app.store.lock().unwrap();
    let participants = app.participants();
    refresh(&mut store, &participants, now_ms()).map_err(refresh_failed)?;
    challenge_list(&app, &store, &user, &participants)
        .map(Json)
        .map_err(challenge_error)
}

async fn create_challenge(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    Json(request): Json<Create>,
) -> Result<Json<ChallengeList>, ChallengeFailure> {
    require_owner(&app, &user, &headers)?;
    let mut store = app.store.lock().unwrap();
    let eligible = app
        .reachable(&store, &user)
        .map_err(|error| challenge_error(error.into()))?;
    let participants = app.participants();
    create(&mut store, &user, &request, &eligible, now_ms()).map_err(challenge_error)?;
    challenge_list(&app, &store, &user, &participants)
        .map(Json)
        .map_err(challenge_error)
}

async fn act_on_challenge(
    State(app): State<Arc<App>>,
    UrlPath((user, id)): UrlPath<(String, i64)>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Result<Json<ChallengeList>, ChallengeFailure> {
    require_owner(&app, &user, &headers)?;
    let mut store = app.store.lock().unwrap();
    let participants = app.participants();
    act(&mut store, &user, id, &action.action, now_ms()).map_err(challenge_error)?;
    refresh(&mut store, &participants, now_ms()).map_err(refresh_failed)?;
    challenge_list(&app, &store, &user, &participants)
        .map(Json)
        .map_err(challenge_error)
}

async fn act_on_weekly_challenge(
    State(app): State<Arc<App>>,
    UrlPath(user): UrlPath<String>,
    headers: HeaderMap,
    Json(action): Json<weekly_challenges::Action>,
) -> Result<Json<ChallengeList>, ChallengeFailure> {
    require_owner(&app, &user, &headers)?;
    let mut store = app.store.lock().unwrap();
    let allowed = action.action != "invite"
        || crate::terms::may_post(&app, &store.conn, &user)
            .map_err(|error| challenge_error(error.into()))?;
    if !allowed {
        return Err((StatusCode::FORBIDDEN, Json(crate::terms::refusal())));
    }
    let participants = app.participants();
    let roster =
        challenge_roster(&app, &store, &user).map_err(|error| challenge_error(error.into()))?;
    weekly_challenges::act(&mut store, &user, &action, &roster, &app.week, now_ms())
        .map_err(challenge_error)?;
    challenge_list(&app, &store, &user, &participants)
        .map(Json)
        .map_err(challenge_error)
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route(
            "/api/community/challenges/{user}",
            get(get_challenges).post(create_challenge),
        )
        .route(
            "/api/community/challenges/{user}/{id}",
            post(act_on_challenge),
        )
        .route(
            "/api/community/challenges/{user}/weekly",
            post(act_on_weekly_challenge),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::{ClockHistory, FreezePolicy, Review};
    use crate::test_support::*;
    use crate::weekly_challenges;

    #[test]
    fn statuses_keep_wire_values() {
        let conn = Connection::open_in_memory().unwrap();
        for status in ["invited", "accepted", "declined", "left", "older-value"] {
            let member: MemberStatus = conn.query_row("select ?1", [status], |r| r.get(0)).unwrap();
            assert_eq!(serde_json::to_value(member).unwrap(), status);
        }
        for (state, status) in [
            (ChallengeState::Declined, "declined"),
            (ChallengeState::Cancelled, "cancelled"),
            (ChallengeState::Complete, "complete"),
            (ChallengeState::Ended, "ended"),
            (ChallengeState::Waiting, "waiting"),
            (ChallengeState::Upcoming, "upcoming"),
            (ChallengeState::Active, "active"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), status);
        }
    }

    #[test]
    fn challenge_events_are_private_transactional_and_retry_safe() {
        let (mut store, path) = crate::test_support::temporary_store();
        let eligible = BTreeSet::from(["friend".into(), "outsider".into()]);
        let mut request = request();
        request.request_id = Some("create-request-1".into());
        store.conn.execute_batch("create trigger fail_invite before insert on notifications when new.kind='challenge_invite' begin select raise(abort,'test'); end;").unwrap();
        assert!(create(&mut store, "owner", &request, &eligible, 100).is_err());
        for table in [
            "community_challenges",
            "community_members",
            "community_requests",
            "seen",
            "notifications",
        ] {
            assert_eq!(
                store
                    .conn
                    .query_row(&format!("select count(*) from {table}"), [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        store
            .conn
            .execute_batch("drop trigger fail_invite")
            .unwrap();
        let id = create(&mut store, "owner", &request, &eligible, 100).unwrap();
        assert_eq!(
            create(&mut store, "owner", &request, &eligible, 110).unwrap(),
            id
        );
        request.title = "Changed request".into();
        assert!(matches!(
            create(&mut store, "owner", &request, &eligible, 110),
            Err(Error::Invalid(_))
        ));
        let invite = store.activity("friend", 110, 90, None, 100).unwrap();
        assert_eq!(
            (invite.unread_count, invite.action_count, invite.items.len()),
            (1, 1, 1)
        );
        assert_eq!(invite.items[0].challenge_id, Some(id));
        assert_eq!(
            invite.items[0].route,
            Some(format!("/community#challenge-{id}"))
        );
        assert!(
            store
                .activity("outsider", 110, 90, None, 100)
                .unwrap()
                .items
                .is_empty()
        );
        assert!(
            store
                .activity("owner", 110, 90, None, 100)
                .unwrap()
                .items
                .is_empty()
        );
        assert!(matches!(
            act(&mut store, "outsider", id, "accept", 120),
            Err(Error::Forbidden)
        ));
        store
            .read_activity("friend", &[invite.items[0].id], 120)
            .unwrap();
        let read = store.activity("friend", 120, 90, None, 100).unwrap();
        assert_eq!(
            (read.unread_count, read.action_count),
            (0, 1),
            "reading does not accept an invitation"
        );
        store.conn.execute_batch("create trigger fail_accept before insert on notifications when new.kind='challenge_accepted' begin select raise(abort,'test'); end;").unwrap();
        assert!(act(&mut store, "friend", id, "accept", 150).is_err());
        assert_eq!(
            store
                .activity("friend", 150, 90, None, 100)
                .unwrap()
                .action_count,
            1
        );
        store
            .conn
            .execute_batch("drop trigger fail_accept")
            .unwrap();
        act(&mut store, "friend", id, "accept", 150).unwrap();
        act(&mut store, "friend", id, "accept", 170).unwrap();
        assert_eq!(store.notifications("owner", 170).unwrap().len(), 1);
        assert_eq!(
            store.notifications("owner", 170).unwrap()[0].kind,
            "challenge_accepted"
        );
        assert_eq!(
            store
                .activity("friend", 170, 90, None, 100)
                .unwrap()
                .action_count,
            0
        );
        let players = [player("owner", &[110]), player("friend", &[140, 160, 165])];
        assert_eq!(
            list(&store, "friend", &players, 180).unwrap()[0]
                .members
                .iter()
                .find(|m| m.user == "friend")
                .unwrap()
                .progress,
            2,
            "accept retry does not reset joined_at"
        );
        store.conn.execute_batch("create trigger fail_complete before insert on notifications when new.kind='challenge_complete' and new.recipient='friend' begin select raise(abort,'test'); end;").unwrap();
        assert!(refresh(&mut store, &players, 180).is_err());
        assert!(
            store
                .notifications("owner", 180)
                .unwrap()
                .iter()
                .all(|n| n.kind != "challenge_complete")
        );
        store
            .conn
            .execute_batch("drop trigger fail_complete")
            .unwrap();
        let completed = |store: &Store| {
            store
                .notifications("owner", 180)
                .unwrap()
                .iter()
                .any(|n| n.kind == "challenge_complete")
        };
        refresh_member(&mut store, &players, 180, "outsider").unwrap();
        assert!(
            !completed(&store),
            "only the uploader's challenges are checked"
        );
        refresh_member(&mut store, &players, 180, "friend").unwrap();
        assert!(
            completed(&store),
            "a member's upload completes the challenge for everyone in it"
        );
        refresh(&mut store, &players, 180).unwrap();
        refresh(&mut store, &players, 190).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        refresh(&mut store, &players, 200).unwrap();
        for user in ["owner", "friend"] {
            let complete: Vec<_> = store
                .notifications(user, 200)
                .unwrap()
                .into_iter()
                .filter(|n| n.kind == "challenge_complete")
                .collect();
            assert_eq!(complete.len(), 1);
            let win = crate::wins::win(&store.conn, user, complete[0].win.unwrap()).unwrap();
            assert_eq!(
                (win.kind.as_str(), win.key.clone()),
                ("challenge", format!("challenge:{id}"))
            );
            assert_eq!(win.title, complete[0].title);
            assert!(win.stats["level"].is_u64());
        }
        assert_eq!(
            store
                .conn
                .query_row("select count(*) from wins", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2,
            "one win per member, however often completion is reconciled"
        );
        assert!(store.notifications("outsider", 200).unwrap().is_empty());
        cleanup(store, path);
    }

    #[test]
    fn invitation_actions_and_completion_skip_declined_and_expired_members() {
        let (mut store, path) = crate::test_support::temporary_store();
        let eligible = BTreeSet::from(["friend".into(), "outsider".into()]);
        let mut request = request();
        request.recipients.push("outsider".into());
        let id = create(&mut store, "owner", &request, &eligible, 100).unwrap();
        act(&mut store, "friend", id, "decline", 120).unwrap();
        act(&mut store, "friend", id, "decline", 130).unwrap();
        assert_eq!(
            store
                .activity("friend", 130, 90, None, 100)
                .unwrap()
                .action_count,
            0
        );
        refresh(&mut store, &[player("owner", &[110, 120, 130])], 150).unwrap();
        for user in ["friend", "outsider"] {
            assert!(
                store
                    .notifications(user, 150)
                    .unwrap()
                    .iter()
                    .all(|n| n.kind != "challenge_complete")
            );
        }
        assert_eq!(
            store
                .activity("outsider", 100 + 7 * DAY_MS, 90, None, 100)
                .unwrap()
                .action_count,
            0
        );
        assert!(act(&mut store, "outsider", id, "accept", 100 + 7 * DAY_MS).is_err());
        act(&mut store, "owner", id, "cancel", 200).unwrap();
        act(&mut store, "owner", id, "cancel", 201).unwrap();
        assert_eq!(
            store
                .activity("outsider", 201, 90, None, 100)
                .unwrap()
                .action_count,
            0
        );
        cleanup(store, path);
    }

    fn player(user: &str, times: &[i64]) -> Participant {
        Participant {
            user: user.into(),
            display: user.into(),
            observed: Default::default(),
            clock_history: ClockHistory::default(),
            freeze_policy: FreezePolicy::default(),
            reviews: times
                .iter()
                .enumerate()
                .map(|(i, id)| Review {
                    id: *id,
                    cid: i as i64,
                    last_ivl: 1,
                    ivl: None,
                    ease: None,
                    time_ms: 5000,
                    kind: 1,
                })
                .collect::<Vec<_>>()
                .into(),
        }
    }

    fn request() -> Create {
        Create {
            request_id: None,
            title: "Study together".into(),
            kind: Kind::Reviews,
            cooperative: true,
            target: 3,
            duration_days: 7,
            recipients: vec!["friend".into()],
            start_when_ready: false,
        }
    }

    #[test]
    fn cancelling_does_not_refill_the_daily_invitations_and_a_mute_silences_them() {
        let (mut store, _) = crate::test_support::temporary_store();
        let people: Vec<String> = (0..30).map(|i| format!("p{i:02}")).collect();
        let eligible: BTreeSet<String> = people.iter().cloned().collect();
        let mut many = request();
        many.recipients = people.clone();
        let invites = |store: &Store, user: &str| -> i64 {
            store
                .conn
                .query_row(
                    "select count(*) from notifications where recipient=?1 and kind='challenge_invite'",
                    [user],
                    |r| r.get(0),
                )
                .unwrap()
        };
        for at in [100, 200] {
            let id = create(&mut store, "owner", &many, &eligible, at).unwrap();
            act(&mut store, "owner", id, "cancel", at + 1).unwrap();
        }
        assert_eq!(invites(&store, "p00"), 2);
        assert!(matches!(
            create(&mut store, "owner", &many, &eligible, 300),
            Err(Error::TooMany(_))
        ));
        let mut one = request();
        one.recipients = vec!["p00".into()];
        assert!(
            matches!(
                create(&mut store, "owner", &one, &eligible, 300),
                Err(Error::TooMany(_))
            ),
            "{DAILY_INVITES} a day, open or cancelled"
        );
        create(&mut store, "owner", &one, &eligible, 100 + DAY_MS).unwrap();
        assert_eq!(invites(&store, "p00"), 3, "the budget refills after a day");

        store
            .conn
            .execute(
                "insert into muted_people(recipient,sender,created_at) values('friend','owner',0)",
                [],
            )
            .unwrap();
        let eligible = BTreeSet::from(["friend".into()]);
        let id = create(&mut store, "owner", &request(), &eligible, 2 * DAY_MS).unwrap();
        assert_eq!(invites(&store, "friend"), 0, "a muted creator tells nobody");
        act(&mut store, "friend", id, "accept", 2 * DAY_MS + 1).unwrap();
    }

    #[test]
    fn custom_goal_can_wait_for_every_invitee_before_its_full_timer_starts() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let request: Create = serde_json::from_value(serde_json::json!({
            "title": "Study together", "kind": "reviews", "cooperative": true,
            "target": 3, "duration_days": 7, "recipients": ["friend", "other"],
            "start_when_ready": true
        }))
        .unwrap();
        let eligible = BTreeSet::from(["friend".into(), "other".into()]);
        let start = 100;
        let id = create(&mut store, "owner", &request, &eligible, start).unwrap();
        let players = [
            player("owner", &[101, 201, 302]),
            player("friend", &[250, 303]),
        ];
        let waiting = list(&store, "owner", &players, start + 8 * DAY_MS).unwrap();
        assert_eq!(waiting[0].status, ChallengeState::Waiting);
        assert_eq!(waiting[0].progress, 0);
        act(&mut store, "friend", id, "accept", start + 8 * DAY_MS).unwrap();
        assert_eq!(
            list(&store, "owner", &players, start + 8 * DAY_MS).unwrap()[0].status,
            ChallengeState::Waiting
        );
        let accepted_at = start + 10 * DAY_MS;
        act(&mut store, "other", id, "accept", accepted_at).unwrap();
        let running = list(&store, "owner", &players, accepted_at).unwrap();
        assert_eq!(running[0].status, ChallengeState::Active);
        assert_eq!(running[0].start_at, accepted_at);
        assert_eq!(running[0].end_at, accepted_at + 7 * DAY_MS);
        assert_eq!(
            running[0].progress, 0,
            "reviews before everyone agrees do not count"
        );
    }

    #[test]
    fn declining_a_waiting_custom_goal_ends_it_without_starting_the_timer() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let mut request = request();
        request.start_when_ready = true;
        let eligible = BTreeSet::from(["friend".into()]);
        let id = create(&mut store, "owner", &request, &eligible, 100).unwrap();
        act(&mut store, "friend", id, "decline", 100 + 9 * DAY_MS).unwrap();
        let goal = &list(&store, "owner", &[], 100 + 9 * DAY_MS).unwrap()[0];
        assert_eq!(goal.status, ChallengeState::Declined);
        assert!(!goal.started);
        assert!(matches!(
            act(&mut store, "friend", id, "accept", 100 + 9 * DAY_MS + 1),
            Err(Error::Invalid(_))
        ));
        let cancelled: bool = store.conn.query_row(
            "select push_cancelled from notifications where challenge_id=?1 and kind='challenge_invite'",
            [id],
            |r| r.get(0),
        ).unwrap();
        assert!(cancelled);
    }

    #[test]
    fn invitations_are_private_and_only_post_acceptance_reviews_count() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let eligible = BTreeSet::from(["friend".into(), "other".into()]);
        let id = create(&mut store, "owner", &request(), &eligible, 100).unwrap();
        let players = [
            player("owner", &[90, 101]),
            player("friend", &[110, 201, 202]),
        ];
        assert!(list(&store, "other", &players, 300).unwrap().is_empty());
        assert!(matches!(
            act(&mut store, "other", id, "accept", 150),
            Err(Error::Forbidden)
        ));
        assert_eq!(
            list(&store, "friend", &players, 150).unwrap()[0].progress,
            1
        );
        act(&mut store, "friend", id, "accept", 200).unwrap();
        let result = list(&store, "owner", &players, 300).unwrap();
        assert_eq!(result[0].progress, 3);
        assert_eq!(result[0].status, ChallengeState::Complete);
        act(&mut store, "friend", id, "accept", 250).unwrap();
        assert!(matches!(
            act(&mut store, "friend", id, "cancel", 250),
            Err(Error::Forbidden)
        ));
        act(&mut store, "friend", id, "leave", 250).unwrap();
        assert!(list(&store, "friend", &players, 300).unwrap().is_empty());
        assert_eq!(list(&store, "owner", &players, 300).unwrap()[0].progress, 1);
    }

    #[test]
    fn study_days_are_distinct_and_future_and_post_deadline_reviews_do_not_count() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let mut request = request();
        request.kind = Kind::StudyDays;
        request.target = 3;
        let eligible = BTreeSet::from(["friend".into()]);
        let start = DAY_MS + 12 * 3_600_000;
        let id = create(&mut store, "owner", &request, &eligible, start).unwrap();
        let players = [player(
            "owner",
            &[start, start + 100, start + DAY_MS, start + 8 * DAY_MS],
        )];
        assert_eq!(
            list(&store, "owner", &players, start + 1000).unwrap()[0].progress,
            1
        );
        assert_eq!(
            list(&store, "owner", &players, start + 9 * DAY_MS).unwrap()[0].progress,
            2
        );
        assert!(matches!(
            act(&mut store, "friend", id, "accept", start + 7 * DAY_MS),
            Err(Error::Invalid(_))
        ));
    }

    /// Observed study: answers as `(cid, at)` and day counts as `(day, cards)`.
    fn observed(answers: &[(i64, i64)], days: &[(i64, u64)]) -> Arc<crate::game::Observed> {
        let answers = answers
            .iter()
            .map(|&(cid, at)| crate::game::ObservedAnswer {
                cid,
                at,
                kind: 1,
                last_ivl: 1,
                ivl: None,
                timing: crate::game::Timing::Known,
            })
            .collect();
        Arc::new(crate::game::Observed {
            answers,
            days: days.iter().copied().collect(),
        })
    }

    #[test]
    fn a_reviews_goal_counts_observed_answers_without_counting_twice() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let mut request = request();
        request.target = 100;
        let eligible = BTreeSet::from(["friend".into()]);
        let start = DAY_MS + 12 * 3_600_000;
        create(&mut store, "owner", &request, &eligible, start).unwrap();
        let next_day = ClockHistory::default().day(start + DAY_MS);
        let now = start + 2 * DAY_MS;

        // Observed only: two answers today and a day count of three tomorrow.
        let mut lite = player("owner", &[]);
        lite.observed = observed(&[(1, start + 1000), (2, start + 2000)], &[(next_day, 3)]);
        assert_eq!(list(&store, "owner", &[lite], now).unwrap()[0].progress, 5);

        // Mixed: the review row for card 1 replaces its observed answer that day, and an
        // observed answer from before the goal does not count.
        let mut mixed = player("owner", &[start + 500]);
        mixed.observed = observed(
            &[(0, start + 1000), (2, start + 2000), (3, start - 1000)],
            &[],
        );
        assert_eq!(list(&store, "owner", &[mixed], now).unwrap()[0].progress, 2);
    }

    #[test]
    fn a_study_days_goal_counts_observed_days_once() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let mut request = request();
        request.kind = Kind::StudyDays;
        request.target = 5;
        let eligible = BTreeSet::from(["friend".into()]);
        let start = DAY_MS + 12 * 3_600_000;
        create(&mut store, "owner", &request, &eligible, start).unwrap();
        let clock = ClockHistory::default();
        let now = start + 4 * DAY_MS;

        // Observed only: answers on one day, a day count on another.
        let mut lite = player("owner", &[]);
        lite.observed = observed(
            &[(1, start + 1000), (2, start + 2000)],
            &[(clock.day(start + 2 * DAY_MS), 4)],
        );
        assert_eq!(list(&store, "owner", &[lite], now).unwrap()[0].progress, 2);

        // Mixed: a day with both review rows and observed answers counts once.
        let mut mixed = player("owner", &[start + 500, start + DAY_MS]);
        mixed.observed = observed(&[(9, start + 1000), (8, start + 3 * DAY_MS)], &[]);
        assert_eq!(list(&store, "owner", &[mixed], now).unwrap()[0].progress, 3);
    }

    #[test]
    fn cancelling_preserves_prior_progress_and_excludes_later_reviews() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let eligible = BTreeSet::from(["friend".into()]);
        let id = create(&mut store, "owner", &request(), &eligible, 100).unwrap();
        act(&mut store, "owner", id, "cancel", 200).unwrap();
        let players = [player("owner", &[101, 199, 200, 201, 500])];
        let result = list(&store, "owner", &players, 1000).unwrap();
        assert_eq!(result[0].status, ChallengeState::Cancelled);
        assert_eq!(result[0].end_at, 200);
        assert_eq!(
            result[0].progress, 2,
            "the cancellation instant is an exclusive cutoff"
        );
        assert!(matches!(
            act(&mut store, "friend", id, "accept", 250),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn creator_can_close_a_completed_goal_to_free_an_open_slot() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let eligible = BTreeSet::from(["friend".into()]);
        let mut ids = Vec::new();
        for _ in 0..10 {
            ids.push(create(&mut store, "owner", &request(), &eligible, 100).unwrap());
        }
        let players = [player("owner", &[101, 102, 103])];
        assert!(
            list(&store, "owner", &players, 150)
                .unwrap()
                .iter()
                .all(|goal| goal.status == ChallengeState::Complete)
        );
        assert!(matches!(
            create(&mut store, "owner", &request(), &eligible, 150),
            Err(Error::Invalid(_))
        ));
        act(&mut store, "owner", ids[0], "cancel", 200).unwrap();
        assert!(create(&mut store, "owner", &request(), &eligible, 201).is_ok());
    }

    #[test]
    fn validates_targets_people_and_creator_limit_before_writing() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let eligible = BTreeSet::from(["friend".into()]);
        let mut request = request();
        request.recipients = vec!["stranger".into()];
        assert!(matches!(
            create(&mut store, "owner", &request, &eligible, 100),
            Err(Error::Invalid(_))
        ));
        request.recipients = vec!["friend".into()];
        request.duration_days = 0;
        assert!(matches!(
            create(&mut store, "owner", &request, &eligible, 100),
            Err(Error::Invalid(_))
        ));
        request.duration_days = 7;
        for _ in 0..10 {
            create(&mut store, "owner", &request, &eligible, 100).unwrap();
        }
        assert!(matches!(
            create(&mut store, "owner", &request, &eligible, 100),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn recent_history_does_not_hide_an_older_open_invitation() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let eligible = BTreeSet::from(["friend".into()]);
        let open = create(&mut store, "owner", &request(), &eligible, 100).unwrap();
        // Spread out, so the daily invitation budget allows them.
        for index in 0..105 {
            let now = 101 + index * (DAY_MS / 50);
            let closed = create(&mut store, "owner", &request(), &eligible, now).unwrap();
            act(&mut store, "owner", closed, "cancel", now + 1).unwrap();
        }
        const LATER: i64 = 3 * DAY_MS;
        let invitations = list(&store, "friend", &[], LATER + 300).unwrap();
        assert_eq!(
            invitations.len(),
            101,
            "one open invitation plus 100 historical goals"
        );
        assert!(invitations.iter().any(|goal| goal.id == open));
        act(&mut store, "friend", open, "accept", LATER + 300).unwrap();
        assert!(
            list(&store, "friend", &[], LATER + 301)
                .unwrap()
                .iter()
                .any(|goal| {
                    goal.id == open
                        && goal.members.iter().any(|member| {
                            member.user == "friend" && member.status == MemberStatus::Accepted
                        })
                })
        );
        act(&mut store, "friend", open, "leave", LATER + 302).unwrap();
        assert_eq!(list(&store, "friend", &[], LATER + 303).unwrap().len(), 100);
        assert!(
            list(&store, "owner", &[], LATER + 303)
                .unwrap()
                .iter()
                .any(|goal| goal.id == open)
        );
        act(&mut store, "owner", open, "cancel", LATER + 304).unwrap();
        assert_eq!(list(&store, "owner", &[], LATER + 305).unwrap().len(), 100);
    }

    #[test]
    fn every_open_invitation_is_visible_even_above_the_history_limit() {
        let (mut store, _) = crate::test_support::temporary_store();
        initialize(&store.conn).unwrap();
        let eligible = BTreeSet::from(["friend".into()]);
        for index in 0..105 {
            create(
                &mut store,
                &format!("owner-{index}"),
                &request(),
                &eligible,
                100,
            )
            .unwrap();
        }
        let invitations = list(&store, "friend", &[], 200).unwrap();
        assert_eq!(invitations.len(), 105);
        assert!(
            invitations
                .iter()
                .all(|goal| goal.status == ChallengeState::Active)
        );
    }

    #[tokio::test]
    async fn weekly_suggestions_require_the_owner_and_cannot_choose_arbitrary_recipients() {
        let (app, path) = fixture();
        for auth in [headers("hill"), HeaderMap::new()] {
            assert_eq!(
                get_challenges(State(app.clone()), UrlPath("cerro".into()), auth.clone())
                    .await
                    .err()
                    .unwrap()
                    .0,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                act_on_weekly_challenge(
                    State(app.clone()),
                    UrlPath("cerro".into()),
                    auth,
                    Json(weekly_challenges::Action {
                        week_start: 0,
                        action: "invite".into()
                    })
                )
                .await
                .err()
                .unwrap()
                .0,
                StatusCode::UNAUTHORIZED
            );
        }
        let draft = get_challenges(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
        )
        .await
        .unwrap()
        .0
        .weekly_suggestion
        .unwrap();
        let action = || weekly_challenges::Action {
            week_start: draft.week_start,
            action: "invite".into(),
        };
        let goal = act_on_weekly_challenge(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(action()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(goal.challenges.len(), 1);
        assert_eq!(goal.challenges[0].status, ChallengeState::Waiting);
        assert!(
            goal.challenges[0]
                .members
                .iter()
                .any(|m| m.user == draft.friend.user && m.status == MemberStatus::Invited)
        );
        assert_eq!(
            act_on_weekly_challenge(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("cerro"),
                Json(action())
            )
            .await
            .unwrap()
            .0
            .challenges
            .len(),
            1
        );
        assert!(serde_json::from_value::<weekly_challenges::Action>(serde_json::json!({"week_start":draft.week_start,"action":"invite","recipient":"someone-else"})).is_err());
        cleanup(app, path);
    }

    #[tokio::test]
    async fn community_challenges_are_owner_authenticated_and_membership_is_opt_in() {
        let (app, path) = fixture();
        let request = || Create {
            request_id: None,
            title: "Five study days".into(),
            kind: Kind::StudyDays,
            cooperative: false,
            target: 5,
            duration_days: 7,
            recipients: vec!["hill".into()],
            start_when_ready: false,
        };
        assert_eq!(
            create_challenge(
                State(app.clone()),
                UrlPath("cerro".into()),
                headers("hill"),
                Json(request())
            )
            .await
            .err()
            .unwrap()
            .0,
            StatusCode::UNAUTHORIZED
        );
        let created = create_challenge(
            State(app.clone()),
            UrlPath("cerro".into()),
            headers("cerro"),
            Json(request()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(created.challenges.len(), 1);
        let id = created.challenges[0].id;
        assert_eq!(
            created.challenges[0]
                .members
                .iter()
                .find(|m| m.user == "hill")
                .unwrap()
                .status,
            MemberStatus::Invited
        );
        assert!(
            get_challenges(
                State(app.clone()),
                UrlPath("friend".into()),
                headers("friend")
            )
            .await
            .unwrap()
            .0
            .challenges
            .is_empty()
        );
        assert_eq!(
            act_on_challenge(
                State(app.clone()),
                UrlPath(("friend".into(), id)),
                headers("friend"),
                Json(Action {
                    action: "accept".into()
                })
            )
            .await
            .err()
            .unwrap()
            .0,
            StatusCode::FORBIDDEN
        );
        let accepted = act_on_challenge(
            State(app.clone()),
            UrlPath(("hill".into(), id)),
            headers("hill"),
            Json(Action {
                action: "accept".into(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(
            accepted.challenges[0]
                .members
                .iter()
                .find(|m| m.user == "hill")
                .unwrap()
                .status,
            MemberStatus::Accepted
        );
        assert_eq!(
            act_on_challenge(
                State(app.clone()),
                UrlPath(("hill".into(), id)),
                headers("hill"),
                Json(Action {
                    action: "cancel".into()
                })
            )
            .await
            .err()
            .unwrap()
            .0,
            StatusCode::FORBIDDEN
        );
        let cancelled = act_on_challenge(
            State(app.clone()),
            UrlPath(("cerro".into(), id)),
            headers("cerro"),
            Json(Action {
                action: "cancel".into(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(cancelled.challenges[0].status, ChallengeState::Cancelled);
        cleanup(app, path);
    }
}
