//! Commit a validated, staged export under the server's store lock.
//! The caller authenticates the token, reserves space for both input and
//! output, and only passes sanitized snapshots from the restricted worker.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, TransactionBehavior, params};
use tempfile::NamedTempFile;

use crate::sqlite::STAGE;
use crate::{SqliteHistoryError, stage_upload};

mod worker;

pub use worker::{ArchiveWorker, run_worker};

const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const MARKER: &str = ".pending-donation-";

#[derive(Debug, PartialEq, Eq)]
pub enum StorageError {
    NoConsent,
    Stale,
    TooSoon,
    InsufficientSpace,
    PayloadTooLarge,
    InvalidExport,
    Storage,
    /// Reconcile pending files before accepting another write or withdrawal.
    CleanupPending,
}

impl From<io::Error> for StorageError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull => Self::InsufficientSpace,
            _ => Self::Storage,
        }
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DiskFull) => Self::InsufficientSpace,
            _ => Self::Storage,
        }
    }
}

impl From<SqliteHistoryError> for StorageError {
    fn from(error: SqliteHistoryError) -> Self {
        match error {
            SqliteHistoryError::InsufficientSpace => Self::InsufficientSpace,
            SqliteHistoryError::Io(e) => e.into(),
            SqliteHistoryError::CollectionMismatch | SqliteHistoryError::InvalidSchema => {
                Self::InvalidExport
            }
            _ => Self::Storage,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Previous {
    id: i64,
    bytes: u64,
    reviews: u64,
    received_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct UploadPlan {
    user: String,
    collection: String,
    disclosure: i64,
    previous: Option<Previous>,
}

pub struct StagedUpload {
    plan: UploadPlan,
    dir: PathBuf,
    file: NamedTempFile,
    reviews: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StoredUpload {
    pub id: i64,
    pub reviews: i64,
    pub bytes: i64,
}

impl UploadPlan {
    /// Capture the last committed version while holding the store lock.
    /// The device column now stores the synced collection ID. Reject a
    /// legacy or ambiguous history instead of guessing which file to use.
    pub fn read(
        conn: &Connection,
        user: &str,
        collection: &str,
        disclosure: i64,
    ) -> Result<Self, StorageError> {
        let active: bool = conn.query_row(
            "select exists(select 1 from donation_collections
             where id=?1 and user=?2 and disclosure=?3 and server='active')",
            params![collection, user, disclosure],
            |row| row.get(0),
        )?;
        if !active {
            return Err(StorageError::NoConsent);
        }
        let mut statement = conn.prepare(
            "select id, bytes, received_at, reviews, user from donations
             where device=?1 limit 2",
        )?;
        let mut rows = statement.query([collection])?;
        let previous = if let Some(row) = rows.next()? {
            let bytes: i64 = row.get(1)?;
            let reviews: i64 = row.get(3)?;
            let item = Previous {
                id: row.get(0)?,
                bytes: u64::try_from(bytes).map_err(|_| StorageError::Storage)?,
                received_at: row.get(2)?,
                reviews: u64::try_from(reviews).map_err(|_| StorageError::Storage)?,
            };
            if item.id <= 0 || row.get::<_, String>(4)? != user || rows.next()?.is_some() {
                return Err(StorageError::Storage);
            }
            Some(item)
        } else {
            None
        };
        Ok(Self {
            user: user.to_owned(),
            collection: collection.to_owned(),
            disclosure,
            previous,
        })
    }

    fn previous_path(&self, dir: &Path) -> Result<Option<PathBuf>, StorageError> {
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(StorageError::Storage);
        }
        let previous = self
            .previous
            .as_ref()
            .map(|old| dir.join(old.id.to_string()));
        if let (Some(path), Some(old)) = (&previous, &self.previous) {
            let info = fs::symlink_metadata(path)?;
            if !info.is_file() || info.len() != old.bytes {
                return Err(StorageError::Storage);
            }
        }
        Ok(previous)
    }

    /// Run off-lock using a private, prevalidated Core export. A concurrent
    /// retraction or replacement can invalidate this work but cannot commit it.
    pub fn stage(
        self,
        dir: &Path,
        validated_export: &Path,
        max_bytes: u64,
    ) -> Result<StagedUpload, StorageError> {
        let previous = self.previous_path(dir)?;
        let (file, summary) = stage_upload(
            previous.as_deref(),
            validated_export,
            &self.collection,
            dir,
            max_bytes,
        )?;
        let carried = summary.previous_only + summary.shared;
        if carried != self.previous.as_ref().map_or(0, |old| old.reviews) {
            return Err(StorageError::Storage);
        }
        let total = carried + summary.incoming_only;
        let reviews = i64::try_from(total).map_err(|_| StorageError::Storage)?;
        file.as_file().sync_all()?;
        Ok(StagedUpload {
            plan: self,
            dir: dir.to_owned(),
            file,
            reviews,
        })
    }
}

impl StagedUpload {
    /// Call under the store lock after rechecking the token. Never trust a
    /// client review count, prior consent, or a stale view of the union.
    pub fn commit(
        self,
        conn: &mut Connection,
        received_at: i64,
    ) -> Result<StoredUpload, StorageError> {
        let Self {
            plan,
            dir,
            file,
            reviews,
        } = self;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if UploadPlan::read(&tx, &plan.user, &plan.collection, plan.disclosure)? != plan {
            return Err(StorageError::Stale);
        }
        if let Some(old) = &plan.previous {
            if received_at.saturating_sub(old.received_at) < WEEK_MS {
                return Err(StorageError::TooSoon);
            }
            tx.execute("delete from donations where id=?1", [old.id])?;
        }
        let size = file.as_file().metadata()?.len();
        let bytes = i64::try_from(size).map_err(|_| StorageError::Storage)?;
        tx.execute(
            "insert into donations (user, device, reviews, disclosure, bytes, received_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                plan.user,
                plan.collection,
                reviews,
                plan.disclosure,
                bytes,
                received_at
            ],
        )?;
        let id = tx.last_insert_rowid();
        if id <= 0 || plan.previous.as_ref().is_some_and(|old| old.id >= id) {
            return Err(StorageError::Storage);
        }

        // Each marker identifies a single file. SQLite decides which
        // version survives even if the process stops between rename and commit.
        let old_id = plan.previous.map(|old| old.id);
        let write = || -> Result<(), StorageError> {
            if let Some(old) = old_id {
                mark(&dir, old)?;
            }
            mark(&dir, id)?;
            sync_dir(&dir)?;
            let path = dir.join(id.to_string());
            file.persist(path).map_err(|e| e.error)?;
            sync_dir(&dir)?;
            tx.commit()?;
            Ok(())
        };
        let result = write();
        finish_swaps(conn, &dir).map_err(|_| StorageError::CleanupPending)?;
        result?;
        Ok(StoredUpload { id, reviews, bytes })
    }
}

fn mark(dir: &Path, id: i64) -> io::Result<()> {
    fs::File::create_new(dir.join(format!("{MARKER}{id}")))?.sync_all()
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Remove only journaled files that the index does not reference. A failed
/// cleanup leaves the marker in place so the same operation can be retried.
/// Under the store lock, finish interrupted swaps without touching live
/// off-lock stages. Run recover_uploads only at exclusive startup.
pub fn finish_swaps(conn: &Connection, dir: &Path) -> Result<(), StorageError> {
    if !fs::symlink_metadata(dir)?.is_dir() || !conn.is_autocommit() {
        return Err(StorageError::Storage);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix(MARKER)) else {
            continue;
        };
        let id = suffix.parse::<i64>().map_err(|_| StorageError::Storage)?;
        if id <= 0 || suffix != id.to_string() || !entry.file_type()?.is_file() {
            return Err(StorageError::Storage);
        }
        let live: bool = conn.query_row(
            "select exists(select 1 from donations where id=?1)",
            [id],
            |row| row.get(0),
        )?;
        if !live {
            match fs::remove_file(dir.join(suffix)) {
                Ok(()) => sync_dir(dir)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(StorageError::CleanupPending),
            }
        }
        fs::remove_file(entry.path())?;
    }
    sync_dir(dir)?;
    Ok(())
}

/// Run at startup while the store is exclusively held, before accepting any
/// requests. Interrupted merges leave only private, explicitly named files.
pub fn recover_uploads(conn: &Connection, dir: &Path) -> Result<(), StorageError> {
    finish_swaps(conn, dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let staged = name.to_str().is_some_and(|s| s.starts_with(STAGE));
        if staged {
            if !entry.file_type()?.is_file() {
                return Err(StorageError::Storage);
            }
            fs::remove_file(entry.path())?;
        }
    }
    sync_dir(dir)?;
    Ok(())
}
