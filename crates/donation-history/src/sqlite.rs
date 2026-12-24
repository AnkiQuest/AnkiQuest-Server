//! Review histories and current selections from already extracted SQLite
//! databases. Run untrusted archive parsing and SQLite reads in a restricted
//! worker with resource limits before connecting this to the server's routes.

use std::fmt;
use std::path::Path;

use rusqlite::types::ToSqlOutput;
use rusqlite::{Connection, ErrorCode, OpenFlags, Row, params};
use tempfile::NamedTempFile;

use crate::{MergeError, MergeSummary, Review, merge_review_histories};

mod selection;

pub(super) const STAGE: &str = ".stage-donation-";

const ANKI_COLUMNS: [(&str, i64); 9] = [
    ("id", 1),
    ("cid", 0),
    ("usn", 0),
    ("ease", 0),
    ("ivl", 0),
    ("lastIvl", 0),
    ("factor", 0),
    ("time", 0),
    ("type", 0),
];

const HISTORY_COLUMNS: [(&str, i64); 8] = [
    ("id", 1),
    ("card_id", 2),
    ("ease", 3),
    ("interval", 4),
    ("previous_interval", 5),
    ("factor", 6),
    ("duration_ms", 7),
    ("kind", 8),
];

const CREATE_HISTORY: &str = "create table reviews (
    id integer not null,
    card_id integer not null,
    ease integer not null,
    interval integer not null,
    previous_interval integer not null,
    factor integer not null,
    duration_ms integer not null,
    kind integer not null,
    primary key (id, card_id, ease, interval, previous_interval, factor, duration_ms, kind)
) without rowid, strict;";

/// The expected table layout is chosen by the trusted caller, not an uploaded
/// filename or a value from the input database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryFormat {
    AnkiSnapshot,
    Reconciled,
}

impl HistoryFormat {
    fn table(self) -> &'static str {
        match self {
            Self::AnkiSnapshot => "revlog",
            Self::Reconciled => "reviews",
        }
    }

    fn columns(self) -> &'static [(&'static str, i64)] {
        match self {
            Self::AnkiSnapshot => &ANKI_COLUMNS,
            Self::Reconciled => &HISTORY_COLUMNS,
        }
    }

    fn query(self) -> &'static str {
        match self {
            Self::AnkiSnapshot => {
                "select id, cid, ease, ivl, lastIvl, factor, time, type
                 from main.revlog order by id"
            }
            Self::Reconciled => {
                "select id, card_id, ease, interval, previous_interval, factor, duration_ms, kind
                 from main.reviews
                 order by id, card_id, ease, interval, previous_interval, factor, duration_ms, kind"
            }
        }
    }
}

/// A file already staged in the worker's private directory. Never pass an
/// untrusted request path or an unopened .colpkg archive here.
#[derive(Clone, Copy, Debug)]
pub struct HistoryInput<'a> {
    pub path: &'a Path,
    pub format: HistoryFormat,
}

#[derive(Debug)]
pub enum SqliteHistoryError {
    Io(std::io::Error),
    Sql(rusqlite::Error),
    InvalidSchema,
    CollectionMismatch,
    InsufficientSpace,
    Merge(MergeError<rusqlite::Error>),
}

impl fmt::Display for SqliteHistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never leak donor paths or database contents via the display message.
        match self {
            Self::Io(_) => f.write_str("history file operation failed"),
            Self::Sql(_) => f.write_str("history database operation failed"),
            Self::InvalidSchema => f.write_str("invalid review-history schema"),
            Self::CollectionMismatch => f.write_str("campaign collection mismatch"),
            Self::InsufficientSpace => f.write_str("insufficient space for donation"),
            Self::Merge(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for SqliteHistoryError {}

impl From<std::io::Error> for SqliteHistoryError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for SqliteHistoryError {
    fn from(error: rusqlite::Error) -> Self {
        if error.sqlite_error_code() == Some(ErrorCode::DiskFull) {
            return Self::InsufficientSpace;
        }
        Self::Sql(error)
    }
}

impl From<MergeError<rusqlite::Error>> for SqliteHistoryError {
    fn from(error: MergeError<rusqlite::Error>) -> Self {
        match error {
            MergeError::Write(e) if e.sqlite_error_code() == Some(ErrorCode::DiskFull) => {
                Self::InsufficientSpace
            }
            other => Self::Merge(other),
        }
    }
}

/// Refuse views, virtual tables, missing/unexpected/generated columns, or
/// a different primary key. Do not query arbitrary schema objects as review
/// data. Row reads below also reject non-integer stored values.
fn validate_schema(conn: &Connection, format: HistoryFormat) -> Result<(), SqliteHistoryError> {
    let table = format.table();
    let regular: bool = conn.query_row(
        "select count(*)=1 from pragma_table_list
         where schema='main' and name=?1 and type='table'",
        [table],
        |row| row.get(0),
    )?;
    if !regular {
        return Err(SqliteHistoryError::InvalidSchema);
    }

    let mut statement = conn.prepare(
        "select name, type, pk, hidden from pragma_table_xinfo(?1, 'main') order by cid",
    )?;
    let mut columns = statement.query([table])?;
    for &(expected_name, expected_pk) in format.columns() {
        let row = columns.next()?.ok_or(SqliteHistoryError::InvalidSchema)?;
        let name: String = row.get(0)?;
        let declared_type: String = row.get(1)?;
        let pk: i64 = row.get(2)?;
        let hidden: i64 = row.get(3)?;
        if name != expected_name
            || !declared_type.eq_ignore_ascii_case("integer")
            || pk != expected_pk
            || hidden != 0
        {
            return Err(SqliteHistoryError::InvalidSchema);
        }
    }
    if columns.next()?.is_some() {
        return Err(SqliteHistoryError::InvalidSchema);
    }
    Ok(())
}

fn open_input(input: HistoryInput<'_>) -> Result<Connection, SqliteHistoryError> {
    let conn = Connection::open_with_flags(
        input.path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("pragma trusted_schema=off; pragma query_only=on;")?;
    validate_schema(&conn, input.format)?;
    Ok(conn)
}

fn read_review(row: &Row<'_>) -> rusqlite::Result<Review> {
    Ok(Review {
        id: row.get(0)?,
        card_id: row.get(1)?,
        ease: row.get(2)?,
        interval: row.get(3)?,
        previous_interval: row.get(4)?,
        factor: row.get(5)?,
        duration_ms: row.get(6)?,
        kind: row.get(7)?,
    })
}

// Only these columns come from the newest validated Core export. Never
// import source pages, schema SQL, caches, tags, or unrelated config.
// The previous file is opened only through HistoryFormat::Reconciled.
const SELECTION: &[(&str, &str, &str)] = &[
    (
        "col",
        "select crt from main.col",
        "create table col (crt integer not null) strict",
    ),
    (
        "config",
        "select key, val from main.config where key collate binary='creationOffset'",
        "create table config (key text primary key, val blob not null) strict",
    ),
    (
        "cards",
        "select id, nid, did, ord, type, queue, due, ivl, factor, reps,
                lapses, left, odue, odid, flags, data from main.cards",
        "create table cards (
         id integer primary key, nid integer not null, did integer not null,
         ord integer not null, type integer not null, queue integer not null,
         due integer not null, ivl integer not null, factor integer not null,
         reps integer not null, lapses integer not null, left integer not null,
         odue integer not null, odid integer not null, flags integer not null,
         data text not null) strict",
    ),
    (
        "notes",
        "select id, mid, flds from main.notes",
        "create table notes (
         id integer primary key, mid integer not null, flds text not null) strict",
    ),
    (
        "fields",
        "select ntid, ord, name, config from main.fields not indexed",
        "create table fields (
         ntid integer not null, ord integer not null, name text not null,
         config blob not null, primary key (ntid, ord)) strict",
    ),
    (
        "templates",
        "select ntid, ord, name, config from main.templates not indexed",
        "create table templates (
         ntid integer not null, ord integer not null, name text not null,
         config blob not null, primary key (ntid, ord)) strict",
    ),
    (
        "notetypes",
        "select id, name, config from main.notetypes not indexed",
        "create table notetypes (
         id integer primary key, name text not null, config blob not null) strict",
    ),
    (
        "decks",
        "select id, name, common, kind from main.decks not indexed",
        "create table decks (
         id integer primary key, name text not null, common blob not null,
         kind blob not null) strict",
    ),
    (
        "deck_config",
        "select id, name, config from main.deck_config not indexed",
        "create table deck_config (
         id integer primary key, name text not null, config blob not null) strict",
    ),
];

fn copy_selection(
    source: &Connection,
    out: &Connection,
    mode: &Projection,
) -> Result<(), SqliteHistoryError> {
    out.execute_batch("pragma user_version=1")?;
    for &(table, query, schema) in SELECTION {
        let regular: bool = source.query_row(
            "select count(*)=1 from pragma_table_list
             where schema='main' and name=?1 and type='table'",
            [table],
            |row| row.get(0),
        )?;
        if !regular {
            return Err(SqliteHistoryError::InvalidSchema);
        }
        // Notes precede their fields and templates. Cards precede decks,
        // which in turn determine the preset IDs. The ID is the first column.
        let needed = match (mode, table) {
            (Projection::Worker(_), "fields" | "templates") => Some(selection::type_ids(out)?),
            (Projection::Worker(_), "decks") => Some(selection::deck_ids(source, out)?),
            (Projection::Worker(_), "deck_config") => Some(selection::preset_ids(out)?),
            _ => None,
        };
        let mut missing = needed.clone().unwrap_or_default();
        let mut read = source.prepare(query)?;
        let width = read.column_count();
        let slots = vec!["?"; width].join(",");
        out.execute_batch(schema)?;
        let mut write = out.prepare(&format!("insert into {table} values ({slots})"))?;
        let mut rows = read.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(ids) = &needed {
                let id = row.get::<_, i64>(0)?;
                if !ids.contains(&id) {
                    continue;
                }
                missing.remove(&id);
            }
            let values = (0..width)
                .map(|index| row.get_ref(index).map(ToSqlOutput::Borrowed))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            write.execute(rusqlite::params_from_iter(values))?;
        }
        if !missing.is_empty() {
            return Err(SqliteHistoryError::InvalidSchema);
        }
    }
    Ok(())
}

/// Stage one file with current selections and all donated reviews. The caller
/// supplies a validated, registered UUID and the prior history for that ID.
/// Only pass a private, prevalidated, sanitized Core export. This does not
/// validate selected text, templates, or protobuf settings. The byte limit
/// bounds the staged file, not archive extraction or temporary storage.
/// Recheck ownership and consent under the store lock before publication.
pub fn stage_upload(
    previous: Option<&Path>,
    incoming: &Path,
    registered_id: &str,
    output_dir: &Path,
    max_bytes: u64,
) -> Result<(NamedTempFile, MergeSummary), SqliteHistoryError> {
    let input = HistoryInput {
        path: incoming,
        format: HistoryFormat::AnkiSnapshot,
    };
    let conn = open_input(input)?;
    verify_collection(&conn, registered_id)?;
    let previous = previous.map(|path| HistoryInput {
        path,
        format: HistoryFormat::Reconciled,
    });
    merge_open(previous, input.format, conn, output_dir, Some(max_bytes))
}

fn verify_collection(conn: &Connection, registered_id: &str) -> Result<(), SqliteHistoryError> {
    // Core's WITHOUT ROWID tables declare this collation. Full scans never
    // compare names or use a name index.
    conn.create_collation("unicase", str::cmp)?;
    // Read the ID and the revlog from the same SQLite snapshot. Core stores
    // the ID as a JSON string in a BLOB in the modern config table.
    conn.execute_batch("begin")?;
    let regular: bool = conn.query_row(
        "select count(*)=1 from pragma_table_list
         where schema='main' and name='config' and type='table' and ncol=4 and wr=1
           and (select count(*) from pragma_table_xinfo('config','main')
                where hidden=0 and ((lower(name)='key' and lower(type)='text' and pk=1)
                 or (name='val' and lower(type)='blob' and pk=0)))=2",
        [],
        |row| row.get(0),
    )?;
    if !regular || registered_id.len() != 36 {
        return Err(SqliteHistoryError::InvalidSchema);
    }
    let matches: bool = conn.query_row(
        "select count(*)=1 and count(*) filter (
             where typeof(val)='blob' and val=cast(json_quote(?1) as blob)
         )=1 from main.config where key collate binary='donationCampaignCollectionId'",
        [registered_id],
        |row| row.get(0),
    )?;
    if !matches {
        return Err(SqliteHistoryError::CollectionMismatch);
    }
    Ok(())
}

// The campaign request stays on the client. We can check Core's format,
// not prove that the player chose an individual field or layout. Join every
// incoming review to its card, note, type and home deck. Left joins turn
// broken references into errors instead of silently losing reviews.
const NUMERIC: &str = "select r.id, r.cid, r.ease, r.ivl, r.lastIvl, r.factor, r.time, r.type,
    c.id is not null and n.id is not null and t.id is not null and d.id is not null
    and typeof(c.nid)='integer' and typeof(n.mid)='integer'
    and typeof(c.did)='integer' and typeof(c.odid)='integer'
    and n.guid collate binary=cast(n.id as text) and n.tags collate binary=''
    from main.revlog as r not indexed
    left join main.cards as c not indexed on c.id=r.cid
    left join main.notes as n not indexed on n.id=c.nid
    left join main.notetypes as t not indexed on t.id=n.mid
    left join main.decks as d not indexed on d.id=case when c.odid!=0 then c.odid else c.did end
    order by r.id";

fn read_numeric(row: &Row<'_>) -> rusqlite::Result<Review> {
    let review = read_review(row)?;
    // Core's RevlogEntry. Manual entries can have ease zero and negative
    // intervals denote seconds. Sync metadata is never part of the output.
    if !row.get::<_, bool>(8)?
        || !(0..=4).contains(&review.ease)
        || !(0..=5).contains(&review.kind)
        || i32::try_from(review.interval).is_err()
        || i32::try_from(review.previous_interval).is_err()
        || u32::try_from(review.factor).is_err()
        || u32::try_from(review.duration_ms).is_err()
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(review)
}

pub(crate) fn stage_campaign(
    previous: Option<&Path>,
    incoming: &Path,
    registered_id: &str,
    output: &Path,
    budget: u64,
) -> Result<MergeSummary, SqliteHistoryError> {
    let format = HistoryFormat::AnkiSnapshot;
    let conn = open_input(HistoryInput {
        path: incoming,
        format,
    })?;
    verify_collection(&conn, registered_id)?;
    for &(table, _, _) in SELECTION {
        let regular: bool = conn.query_row(
            "select count(*)=1 from pragma_table_list
             where schema='main' and name=?1 and type='table'
             and (select sum(hidden)=0 and case ?1
                 when 'config' then sum(lower(name)='key' and pk=1)=1
                 when 'fields' then sum(name='ntid' and pk=1)+sum(name='ord' and pk=2)=2
                 when 'templates' then sum(name='ntid' and pk=1)+sum(name='ord' and pk=2)=2
                 else sum(name='id' and lower(type)='integer' and pk=1)=1 and sum(pk)=1
                 end from pragma_table_xinfo(?1,'main'))",
            [table],
            |row| row.get(0),
        )?;
        if !regular {
            return Err(SqliteHistoryError::InvalidSchema);
        }
    }

    let prior = previous.map(|path| HistoryInput {
        path,
        format: HistoryFormat::Reconciled,
    });
    merge_into(prior, format, &conn, output, Projection::Worker(budget))
}

enum Projection {
    History,
    Validated(u64),
    Worker(u64),
}

/// Reconcile staged databases into an exclusively created temporary SQLite
/// file. The transaction copies only typed review rows into a new schema;
/// no source pages, note text, names, collection/donor IDs or sync state.
/// A returned file is not anonymous: review times and IDs may still identify
/// a player. Do not retain or release it without the appropriate consent and
/// privacy review. It is not yet a production storage/withdrawal operation.
pub fn merge_sqlite_histories(
    previous: Option<HistoryInput<'_>>,
    incoming: HistoryInput<'_>,
    output_dir: &Path,
) -> Result<(NamedTempFile, MergeSummary), SqliteHistoryError> {
    merge_open(
        previous,
        incoming.format,
        open_input(incoming)?,
        output_dir,
        None,
    )
}

fn merge_open(
    previous: Option<HistoryInput<'_>>,
    format: HistoryFormat,
    incoming_conn: Connection,
    output_dir: &Path,
    selection_budget: Option<u64>,
) -> Result<(NamedTempFile, MergeSummary), SqliteHistoryError> {
    // The random path is new and kept private; on any failure the connection
    // and transaction drop before the temporary file removes itself.
    let file = tempfile::Builder::new()
        .prefix(STAGE)
        .tempfile_in(output_dir)?;
    let mode = selection_budget.map_or(Projection::History, Projection::Validated);
    let summary = merge_into(previous, format, &incoming_conn, file.path(), mode)?;
    Ok((file, summary))
}

fn merge_into(
    previous: Option<HistoryInput<'_>>,
    format: HistoryFormat,
    incoming_conn: &Connection,
    output: &Path,
    mode: Projection,
) -> Result<MergeSummary, SqliteHistoryError> {
    let previous_conn = previous.map(open_input).transpose()?;
    let mut previous_statement = match (&previous_conn, previous) {
        (Some(conn), Some(input)) => Some(conn.prepare(input.format.query())?),
        _ => None,
    };
    let previous_rows = previous_statement
        .as_mut()
        .map(|statement| statement.query_map([], read_review))
        .transpose()?;
    let mut conn = Connection::open_with_flags(output, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let query = match mode {
        Projection::Worker(_) => {
            // Only the empty output inode is writable on the host. A failed
            // transaction discards the whole file, including its RAM journal.
            conn.execute_batch("pragma journal_mode=memory; pragma temp_store=memory;")?;
            NUMERIC
        }
        _ => {
            conn.execute_batch("pragma journal_mode=delete; pragma synchronous=full;")?;
            format.query()
        }
    };

    let mut incoming_statement = incoming_conn.prepare(query)?;
    let incoming_rows = incoming_statement.query_map([], |row| match mode {
        Projection::Worker(_) => read_numeric(row),
        _ => read_review(row),
    })?;

    if let Projection::Validated(bytes) | Projection::Worker(bytes) = mode {
        let page_size: u32 = conn.query_row("pragma page_size", [], |row| row.get(0))?;
        let pages = bytes
            .checked_div(u64::from(page_size))
            .ok_or(SqliteHistoryError::InsufficientSpace)?;
        if pages == 0 {
            return Err(SqliteHistoryError::InsufficientSpace);
        }
        let pragma = format!("pragma max_page_count={pages}");
        let limit: u32 = conn.query_row(&pragma, [], |row| row.get(0))?;
        if u64::from(limit) > pages {
            return Err(SqliteHistoryError::InsufficientSpace);
        }
    }
    let transaction = conn.transaction()?;
    transaction.execute_batch(CREATE_HISTORY)?;
    let summary = {
        let mut insert =
            transaction.prepare("insert into reviews values (?1,?2,?3,?4,?5,?6,?7,?8)")?;
        merge_review_histories(
            previous_rows.into_iter().flatten(),
            incoming_rows,
            |review| {
                insert.execute(params![
                    review.id,
                    review.card_id,
                    review.ease,
                    review.interval,
                    review.previous_interval,
                    review.factor,
                    review.duration_ms,
                    review.kind,
                ])?;
                Ok(())
            },
        )?
    };
    if !matches!(mode, Projection::History) {
        copy_selection(incoming_conn, &transaction, &mode)?;
    }
    if matches!(mode, Projection::Worker(_)) {
        selection::validate(incoming_conn, &transaction)?;
    }
    transaction.commit()?;
    conn.close().map_err(|(_, error)| error)?;
    Ok(summary)
}
