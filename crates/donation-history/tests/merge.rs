use ankiquest_donation_history::{
    HistorySource, MergeError, MergeSummary, Review, merge_review_histories,
};

fn row(id: i64, ease: i64) -> Review {
    Review {
        id,
        card_id: 7,
        ease,
        interval: 3,
        previous_interval: 2,
        factor: 2500,
        duration_ms: 500,
        kind: 1,
    }
}

fn merge(previous: &[Review], incoming: &[Review]) -> (Vec<Review>, MergeSummary) {
    let mut output = Vec::new();
    let result = merge_review_histories(
        previous.iter().copied().map(Ok::<_, ()>),
        incoming.iter().copied().map(Ok::<_, ()>),
        |review| {
            output.push(review);
            Ok(())
        },
    )
    .unwrap();
    (output, result)
}

#[test]
fn same_count_is_not_containment() {
    let previous = [row(1, 3), row(3, 3)];
    let incoming = [row(2, 3), row(4, 3)];
    let (merged, summary) = merge(&previous, &incoming);
    assert_eq!(merged, [row(1, 3), row(2, 3), row(3, 3), row(4, 3)]);
    assert_eq!(summary.previous_only, 2);
    assert_eq!(summary.incoming_only, 2);
    assert_eq!(summary.shared, 0);
    assert!(!summary.covers_previous());
}

#[test]
fn restored_backup_keeps_missing_reviews() {
    let previous = [row(1, 3), row(2, 3), row(3, 3)];
    let incoming = [row(1, 3), row(3, 3)];
    let (merged, summary) = merge(&previous, &incoming);
    assert_eq!(merged, previous);
    assert_eq!(summary.previous_only, 1);
    assert_eq!(summary.shared, 2);
    assert!(!summary.covers_previous());
}

#[test]
fn identical_rows_collapse_by_full_record() {
    let previous = [row(1, 3), row(2, 3)];
    let incoming = [row(1, 3), row(2, 3), row(3, 4)];
    let (merged, summary) = merge(&previous, &incoming);
    assert_eq!(merged, incoming);
    assert_eq!(summary.previous_only, 0);
    assert_eq!(summary.incoming_only, 1);
    assert_eq!(summary.shared, 2);
    assert!(summary.covers_previous());
}

#[test]
fn conflicting_review_ids_are_never_discarded() {
    let previous = [row(1, 2), row(1, 3), row(2, 3)];
    let incoming = [row(1, 3), row(1, 4), row(2, 3)];
    let (merged, summary) = merge(&previous, &incoming);
    assert_eq!(merged, [row(1, 2), row(1, 3), row(1, 4), row(2, 3)]);
    assert_eq!(summary.previous_only, 1);
    assert_eq!(summary.incoming_only, 1);
    assert_eq!(summary.shared, 2);
    assert_eq!(summary.conflicting_ids, 1);
    assert!(!summary.covers_previous());

    // Merging a previously reconciled history again retains every variant,
    // and does not add another copy of a previously seen record.
    let (again, again_summary) = merge(&merged, &incoming);
    assert_eq!(again, merged);
    assert_eq!(again_summary.incoming_only, 0);
    assert_eq!(again_summary.conflicting_ids, 1);
}

#[test]
fn scheduling_data_conflicts_are_distinct() {
    let first = row(10, 3);
    let mut changed = first;
    changed.interval = 9;
    let (merged, summary) = merge(&[first], &[changed]);
    assert_eq!(merged, [first, changed]);
    assert_eq!(summary.conflicting_ids, 1);
    assert!(!summary.covers_previous());
}

#[test]
fn duplicate_rows_within_sources_collapse() {
    let previous = [row(1, 3), row(1, 3), row(2, 3)];
    let incoming = [row(1, 3), row(2, 3), row(2, 3)];
    let (merged, summary) = merge(&previous, &incoming);
    assert_eq!(merged, [row(1, 3), row(2, 3)]);
    assert_eq!(summary.shared, 2);
    assert_eq!(summary.conflicting_ids, 0);
    assert!(summary.covers_previous());
}

#[test]
fn unsorted_sources_do_not_claim_coverage() {
    for source in [HistorySource::Previous, HistorySource::Incoming] {
        let sorted = [row(1, 3), row(2, 3)];
        let unsorted = [row(2, 3), row(1, 3)];
        let (previous, incoming) = match source {
            HistorySource::Previous => (unsorted, sorted),
            HistorySource::Incoming => (sorted, unsorted),
        };
        let result = merge_review_histories(
            previous.into_iter().map(Ok::<_, ()>),
            incoming.into_iter().map(Ok::<_, ()>),
            |_| Ok(()),
        );
        assert_eq!(result, Err(MergeError::Unsorted { source }));
    }

    // Even variants with one ID must be in full record order.
    let result = merge_review_histories(
        [row(1, 4), row(1, 2)].into_iter().map(Ok::<_, ()>),
        [].into_iter().map(Ok::<_, ()>),
        |_| Ok(()),
    );
    assert_eq!(
        result,
        Err(MergeError::Unsorted {
            source: HistorySource::Previous,
        })
    );
}

#[test]
fn failed_read_or_write_never_claims_coverage() {
    let read = merge_review_histories(
        [Ok(row(1, 3)), Err("read failed")],
        [Ok(row(1, 3))],
        |_| Ok(()),
    );
    assert_eq!(
        read,
        Err(MergeError::Read {
            source: HistorySource::Previous,
            error: "read failed",
        })
    );

    let write = merge_review_histories(
        [Ok(row(1, 3))],
        [Ok(row(1, 3))],
        |_| Err("write failed"),
    );
    assert_eq!(write, Err(MergeError::Write("write failed")));
}

#[test]
fn empty_valid_histories_merge_without_fabricating_reviews() {
    let (merged, summary) = merge(&[], &[]);
    assert!(merged.is_empty());
    assert_eq!(summary, MergeSummary::default());
    assert!(summary.covers_previous());
}

#[test]
fn streaming_merge_does_not_need_to_buffer_a_history() {
    let previous = (0..20_000).step_by(2).map(|id| Ok::<_, ()>(row(id, 3)));
    let incoming = (1..20_000).step_by(2).map(|id| Ok::<_, ()>(row(id, 3)));
    let mut expected = 0;
    let summary = merge_review_histories(previous, incoming, |review| {
        assert_eq!(review.id, expected);
        expected += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(expected, 20_000);
    assert_eq!(summary.previous_only, 10_000);
    assert_eq!(summary.incoming_only, 10_000);
    assert_eq!(summary.shared, 0);
}
