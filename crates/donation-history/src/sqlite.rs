//! Content-stripped review snapshots, read from already extracted SQLite
//! databases. Run untrusted archive parsing and SQLite reads in a restricted
//! worker with resource limits before connecting this to the server's routes.

use std::fmt;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, Row, params};
use tempfile::NamedTempFile;

use crate::{MergeError, MergeSummary, Review, merge_review_histories};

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
        Self::Sql(error)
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

/// Stage an extracted campaign snapshot in the restricted worker. The caller
/// supplies a validated, registered UUID and the prior history for that ID.
/// Recheck ownership and consent under the store lock before publication.
pub fn stage_upload(
    previous: Option<&Path>,
    incoming: &Path,
    registered_id: &str,
    output_dir: &Path,
) -> Result<(NamedTempFile, MergeSummary), SqliteHistoryError> {
    let input = HistoryInput {
        path: incoming,
        format: HistoryFormat::AnkiSnapshot,
    };
    let conn = open_input(input)?;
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
    let previous = previous.map(|path| HistoryInput {
        path,
        format: HistoryFormat::Reconciled,
    });
    merge_open(previous, input.format, conn, output_dir)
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
    merge_open(previous, incoming.format, open_input(incoming)?, output_dir)
}

fn merge_open(
    previous: Option<HistoryInput<'_>>,
    format: HistoryFormat,
    incoming_conn: Connection,
    output_dir: &Path,
) -> Result<(NamedTempFile, MergeSummary), SqliteHistoryError> {
    let previous_conn = previous.map(open_input).transpose()?;
    let mut previous_statement = match (&previous_conn, previous) {
        (Some(conn), Some(input)) => Some(conn.prepare(input.format.query())?),
        _ => None,
    };
    let previous_rows = previous_statement
        .as_mut()
        .map(|statement| statement.query_map([], read_review))
        .transpose()?;
    let mut incoming_statement = incoming_conn.prepare(format.query())?;
    let incoming_rows = incoming_statement.query_map([], read_review)?;

    // The random path is new and kept private; on any failure the connection
    // and transaction drop before the temporary file removes itself.
    let file = NamedTempFile::new_in(output_dir)?;
    let mut conn = Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch("pragma journal_mode=delete; pragma synchronous=full;")?;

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
        )
        .map_err(SqliteHistoryError::Merge)?
    };
    transaction.commit()?;
    conn.close().map_err(|(_, error)| error)?;
    Ok((file, summary))
}
