//! Lossless reconciliation of review-history rows.
//!
//! Inputs are already validated review records, not client-reported counts.
//! The caller supplies streams sorted by the full record, writes the result
//! transactionally, and discards all output on error. Archive decoding requires
//! a restricted worker. Merged histories still hold personal data.

mod archive;
mod sqlite;
mod storage;

pub use archive::UploadBudget;
pub use sqlite::{
    HistoryFormat, HistoryInput, SqliteHistoryError, merge_sqlite_histories, stage_upload,
};
pub use storage::{
    ArchiveWorker, StagedUpload, StorageError, StoredUpload, UploadPlan, finish_swaps,
    recover_uploads, run_worker,
};

use std::cmp::Ordering;
use std::fmt;

/// The scheduling history in Anki's revlog (excluding the sync-only USN).
/// IDs and times may still identify a player and must be treated as private.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Review {
    pub id: i64,
    pub card_id: i64,
    pub ease: i64,
    pub interval: i64,
    pub previous_interval: i64,
    pub factor: i64,
    pub duration_ms: i64,
    pub kind: i64,
}

/// Which input supplied an unreadable or unsorted row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistorySource {
    Previous,
    Incoming,
}

/// No coverage conclusion is valid if the merge returns an error.
#[derive(Debug, PartialEq, Eq)]
pub enum MergeError<E> {
    Read { source: HistorySource, error: E },
    Unsorted { source: HistorySource },
    Write(E),
}

impl<E> fmt::Display for MergeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Do not include review IDs, times or the input reader's error in logs.
        match self {
            Self::Read { source, .. } => write!(f, "reading {source:?} history failed"),
            Self::Unsorted { source } => write!(f, "{source:?} history is not ordered"),
            Self::Write(_) => f.write_str("writing merged history failed"),
        }
    }
}

impl<E: fmt::Debug> std::error::Error for MergeError<E> {}

/// Counts of distinct full records in a completed reconciliation. Conflicts
/// count distinct IDs that have more than one different record in the union.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MergeSummary {
    pub previous_only: u64,
    pub incoming_only: u64,
    pub shared: u64,
    pub conflicting_ids: u64,
}

impl MergeSummary {
    /// Every previous review record also exists in the incoming history.
    /// This does not imply full archive containment or authorize deletion:
    /// callers must first verify the input histories and commit the output.
    pub fn covers_previous(self) -> bool {
        self.previous_only == 0
    }
}

/// A checked stream, deduplicating only adjacent equal full records. All other
/// records must be ordered by Review's derived order, beginning with ID.
struct Checked<I> {
    input: I,
    source: HistorySource,
    last: Option<Review>,
}

impl<I> Checked<I> {
    fn new(input: I, source: HistorySource) -> Self {
        Self {
            input,
            source,
            last: None,
        }
    }

    fn next<E>(&mut self) -> Result<Option<Review>, MergeError<E>>
    where
        I: Iterator<Item = Result<Review, E>>,
    {
        for next in self.input.by_ref() {
            let review = next.map_err(|error| MergeError::Read {
                source: self.source,
                error,
            })?;
            match self.last {
                Some(last) if review < last => {
                    return Err(MergeError::Unsorted {
                        source: self.source,
                    });
                }
                Some(last) if review == last => continue,
                _ => {
                    self.last = Some(review);
                    return Ok(Some(review));
                }
            }
        }
        Ok(None)
    }
}

/// Stream the set union of both histories with constant working memory.
/// Identical complete rows collapse; distinct rows with the same review ID
/// all survive as conflicts. The output remains sorted and can be merged again.
/// This works for restored backups and histories with previously seen conflicts.
///
/// The destination must be temporary/transactional: an error can occur after
/// some rows were written. Commit the destination only on success. A summary
/// classifies actual review records, not declared counts or archive metadata.
pub fn merge_review_histories<E>(
    previous: impl IntoIterator<Item = Result<Review, E>>,
    incoming: impl IntoIterator<Item = Result<Review, E>>,
    mut write: impl FnMut(Review) -> Result<(), E>,
) -> Result<MergeSummary, MergeError<E>> {
    let mut previous = Checked::new(previous.into_iter(), HistorySource::Previous);
    let mut incoming = Checked::new(incoming.into_iter(), HistorySource::Incoming);
    let mut old = previous.next()?;
    let mut new = incoming.next()?;
    let mut summary = MergeSummary::default();
    let mut last_id = None;
    let mut last_conflict_id = None;

    // Merge the two checked ordered streams; only two lookahead rows are
    // retained. Equal IDs with unequal payloads are ordinary distinct rows.
    loop {
        let review = match (old, new) {
            (Some(p), Some(n)) => match p.cmp(&n) {
                Ordering::Less => {
                    old = previous.next()?;
                    summary.previous_only += 1;
                    p
                }
                Ordering::Greater => {
                    new = incoming.next()?;
                    summary.incoming_only += 1;
                    n
                }
                Ordering::Equal => {
                    old = previous.next()?;
                    new = incoming.next()?;
                    summary.shared += 1;
                    p
                }
            },
            (Some(p), None) => {
                old = previous.next()?;
                summary.previous_only += 1;
                p
            }
            (None, Some(n)) => {
                new = incoming.next()?;
                summary.incoming_only += 1;
                n
            }
            (None, None) => break,
        };

        // Consecutive distinct records under one ID count as a conflict once,
        // however many variants there are. Preserve every variant.
        if last_id == Some(review.id) && last_conflict_id != Some(review.id) {
            summary.conflicting_ids += 1;
            last_conflict_id = Some(review.id);
        }
        last_id = Some(review.id);
        write(review).map_err(MergeError::Write)?;
    }

    Ok(summary)
}
