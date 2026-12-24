use std::fs;
use std::path::Path;

use ankiquest_donation_history::{
    HistoryFormat, HistoryInput, SqliteHistoryError, StorageError, UploadPlan,
    merge_sqlite_histories, recover_uploads, stage_upload,
};
use rusqlite::{Connection, params};

const REVLOG: &str = "create table revlog (
    id integer primary key,
    cid integer not null,
    usn integer not null,
    ease integer not null,
    ivl integer not null,
    lastIvl integer not null,
    factor integer not null,
    time integer not null,
    type integer not null
);";

const PRIVATE: &str = "private-user-donor-field-7359";

fn snapshot(path: &Path, rows: &[(i64, i64, i64)]) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(REVLOG).unwrap();
    conn.execute_batch("create table notes (text blob); create table config (identity blob);")
        .unwrap();
    conn.execute("insert into notes values (?1)", [PRIVATE])
        .unwrap();
    conn.execute("insert into config values (?1)", [PRIVATE])
        .unwrap();

    // USN is sync metadata, not part of the donated scheduling history.
    for &(id, ease, usn) in rows {
        conn.execute(
            "insert into revlog values (?1, 2, ?2, ?3, 5, 3, 2500, 1000, 1)",
            params![id, usn, ease],
        )
        .unwrap();
    }
}

fn anki(path: &Path) -> HistoryInput<'_> {
    HistoryInput {
        path,
        format: HistoryFormat::AnkiSnapshot,
    }
}

fn reconciled(path: &Path) -> HistoryInput<'_> {
    HistoryInput {
        path,
        format: HistoryFormat::Reconciled,
    }
}

fn reviews(path: &Path) -> Vec<(i64, i64)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("select id, ease from reviews order by id, ease")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn fresh_history_contains_only_merged_scheduling_rows() {
    let dir = tempfile::tempdir().unwrap();
    let previous = dir.path().join("previous.anki2");
    let incoming = dir.path().join("incoming.anki2");
    snapshot(&previous, &[(10, 3, 7), (20, 2, 1), (30, 3, 1)]);
    snapshot(&incoming, &[(10, 3, 9), (20, 4, 2), (40, 4, 1)]);
    let previous_bytes = fs::read(&previous).unwrap();
    let incoming_bytes = fs::read(&incoming).unwrap();

    let (output, summary) =
        merge_sqlite_histories(Some(anki(&previous)), anki(&incoming), dir.path()).unwrap();
    assert_eq!(
        reviews(output.path()),
        [(10, 3), (20, 2), (20, 4), (30, 3), (40, 4)]
    );
    assert_eq!(summary.shared, 1);
    assert_eq!(summary.previous_only, 2);
    assert_eq!(summary.incoming_only, 2);
    assert_eq!(summary.conflicting_ids, 1);
    assert!(!summary.covers_previous());

    // A brand new DB contains exactly the review table and numeric scheduling
    // columns, not even a copy of the input's pages, sync state, or schema.
    let conn = Connection::open(output.path()).unwrap();
    let tables: Vec<String> = conn
        .prepare("select name from sqlite_schema where type='table' order by name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tables, ["reviews"]);
    let columns: Vec<String> = conn
        .prepare("select name from pragma_table_xinfo('reviews') order by cid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        columns,
        [
            "id",
            "card_id",
            "ease",
            "interval",
            "previous_interval",
            "factor",
            "duration_ms",
            "kind",
        ]
    );
    drop(conn);
    let bytes = fs::read(output.path()).unwrap();
    assert!(
        !bytes
            .windows(PRIVATE.len())
            .any(|window| window == PRIVATE.as_bytes())
    );
    assert_eq!(fs::read(&previous).unwrap(), previous_bytes);
    assert_eq!(fs::read(&incoming).unwrap(), incoming_bytes);

    // Prior merged variants remain present when a later snapshot arrives.
    let (again, _) =
        merge_sqlite_histories(Some(reconciled(output.path())), anki(&incoming), dir.path())
            .unwrap();
    assert_eq!(reviews(again.path()), reviews(output.path()));
}

#[test]
fn first_snapshot_can_be_content_stripped_without_previous_history() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.anki2");
    snapshot(&source, &[(1, 3, 1)]);
    let (file, summary) = merge_sqlite_histories(None, anki(&source), dir.path()).unwrap();
    assert_eq!(reviews(file.path()), [(1, 3)]);
    assert_eq!(summary.incoming_only, 1);
    assert!(summary.covers_previous());
    let bytes = fs::read(file.path()).unwrap();
    assert!(
        !bytes
            .windows(PRIVATE.len())
            .any(|window| window == PRIVATE.as_bytes())
    );
}

#[test]
fn does_not_treat_views_or_wrong_primary_keys_as_review_logs() {
    let dir = tempfile::tempdir().unwrap();
    for (index, schema) in [
        "create view revlog as select 1 as id, 2 as cid;",
        "create table revlog(id integer, cid integer);",
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("invalid-{index}.anki2"));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(schema).unwrap();
        drop(conn);
        let before = fs::read_dir(dir.path()).unwrap().count();
        let result = merge_sqlite_histories(None, anki(&path), dir.path());
        assert!(matches!(result, Err(SqliteHistoryError::InvalidSchema)));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), before);
    }
}

#[test]
fn integer_affinity_is_not_proof_of_numeric_review_data() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("invalid-row.anki2");
    snapshot(&source, &[(1, 3, 1), (2, 4, 1)]);
    let conn = Connection::open(&source).unwrap();
    conn.execute("update revlog set ease=?1 where id=2", [PRIVATE])
        .unwrap();
    drop(conn);
    let before = fs::read_dir(dir.path()).unwrap().count();
    let result = merge_sqlite_histories(None, anki(&source), dir.path());
    assert!(matches!(result, Err(SqliteHistoryError::Merge(_))));
    // No half-merged output should survive an invalid row.
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), before);
}

#[test]
fn three_devices_converge() {
    let dir = tempfile::tempdir().unwrap();
    let phone = dir.path().join("phone.anki2");
    let laptop = dir.path().join("laptop.anki2");
    let tablet = dir.path().join("tablet.anki2");

    // Same first review with different sync metadata. The second has
    // three variants. Each device also has a review missing on the others.
    snapshot(&phone, &[(10, 3, 1), (20, 1, 1), (30, 2, 1)]);
    snapshot(&laptop, &[(10, 3, 2), (20, 2, 2), (40, 4, 2)]);
    snapshot(&tablet, &[(10, 3, 3), (20, 3, 3), (50, 1, 3)]);
    let expected = [
        (10, 3),
        (20, 1),
        (20, 2),
        (20, 3),
        (30, 2),
        (40, 4),
        (50, 1),
    ];

    for [first, second, third] in [
        [&phone, &laptop, &tablet],
        [&phone, &tablet, &laptop],
        [&laptop, &phone, &tablet],
        [&laptop, &tablet, &phone],
        [&tablet, &phone, &laptop],
        [&tablet, &laptop, &phone],
    ] {
        let (pair, _) =
            merge_sqlite_histories(Some(anki(first)), anki(second), dir.path()).unwrap();
        let (all, summary) =
            merge_sqlite_histories(Some(reconciled(pair.path())), anki(third), dir.path()).unwrap();
        assert_eq!(reviews(all.path()), expected);
        assert_eq!(summary.shared, 1);
        assert_eq!(summary.previous_only, 4);
        assert_eq!(summary.incoming_only, 2);
        assert_eq!(summary.conflicting_ids, 1);

        // A retry from the oldest device must neither grow nor replace the union.
        let (retry, summary) =
            merge_sqlite_histories(Some(reconciled(all.path())), anki(first), dir.path()).unwrap();
        assert_eq!(reviews(retry.path()), expected);
        assert_eq!(summary.incoming_only, 0);
        assert_eq!(summary.shared, 3);
        assert_eq!(summary.previous_only, 4);
        assert_eq!(summary.conflicting_ids, 1);
        assert!(!summary.covers_previous());
    }
}

const BUDGET: u64 = 1 << 20;
const REGISTERED: &str = "3a3b97bd-5dc9-4da9-bea1-1531d0f29000";

fn selection(conn: &Connection) {
    conn.create_collation("unicase", str::cmp).unwrap();
    conn.execute_batch(
        "drop table notes;
         create table col(crt);
         insert into col values (1234);
         create table notes(id, mid, flds, sfld);
         create table cards(id, nid, did, ord, type, queue, due, ivl, factor,
                            reps, lapses, left, odue, odid, flags, data);
         create table fields(ntid, ord, name text collate unicase, config,
                             primary key(ntid,ord)) without rowid;
         create table templates(ntid, ord, name, config);
         create table notetypes(id, name, config);
         create table decks(id, name, common, kind);
         create table deck_config(id, name, config);
         drop table config;
         create table config (
             key text not null primary key, usn integer not null,
             mtime_secs integer not null, val blob not null
         ) without rowid;",
    )
    .unwrap();
}

fn register(conn: &Connection) {
    conn.execute(
        "insert into config values
         ('donationCampaignCollectionId',0,0,cast(json_quote(?1) as blob))",
        [REGISTERED],
    )
    .unwrap();
}

#[test]
fn latest_selection_replaces_text_but_preserves_reviews() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let incoming = path.join("collection.anki2");
    snapshot(&incoming, &[(10, 3, 1), (20, 2, 1)]);
    let conn = Connection::open(&incoming).unwrap();
    selection(&conn);
    register(&conn);
    conn.execute("insert into notes values (1,1,?1,'')", [PRIVATE])
        .unwrap();
    conn.execute_batch(
        "insert into cards values (2,1,1,0,2,2,1,5,2500,2,0,0,0,0,0,'');
         insert into fields values (1,0,'Field 0',x'22');
         insert into templates values (1,0,'Template 0',x'12');
         insert into deck_config values (1,'Preset 1',x'34');
         insert into config values ('creationOffset',0,0,x'30');",
    )
    .unwrap();
    let (prior, _) = stage_upload(None, &incoming, REGISTERED, path, BUDGET).unwrap();
    let original = fs::read(prior.path()).unwrap();
    let contains =
        |bytes: &[u8], text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(contains(&original, PRIVATE));

    // The local sort cache and unrelated settings must not be copied.
    conn.execute("update notes set flds='current', sfld=?1", [PRIVATE])
        .unwrap();
    conn.execute(
        "insert into config values ('unrelated',0,0,cast(?1 as blob))",
        [PRIVATE],
    )
    .unwrap();
    conn.execute_batch(
        "delete from revlog where id=20;
         update revlog set ease=4;
         delete from cards;
         update templates set config=x'56';",
    )
    .unwrap();
    let count = fs::read_dir(path).unwrap().count();
    let stage = |limit| stage_upload(Some(prior.path()), &incoming, REGISTERED, path, limit);
    let (file, summary) = stage(BUDGET).unwrap();
    assert_eq!(reviews(file.path()), [(10, 3), (10, 4), (20, 2)]);
    assert_eq!(summary.conflicting_ids, 1);
    let bytes = fs::read(file.path()).unwrap();
    for marker in [PRIVATE, REGISTERED] {
        assert!(!contains(&bytes, marker));
    }
    let out = Connection::open(file.path()).unwrap();
    let current: bool = out
        .query_row(
            "select (select flds from notes)='current' and not exists(select 1 from cards)
              and (select config from fields)=x'22' and (select config from templates)=x'56'
              and (select config from deck_config)=x'34'
              and (select val from config where key='creationOffset')=x'30'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(current);
    drop(out);
    drop(file);
    let limit = bytes.len() as u64;
    let (retry, _) = stage(limit).unwrap();
    assert_eq!(fs::read(retry.path()).unwrap(), bytes);
    drop(retry);
    assert!(matches!(
        stage(limit - 1),
        Err(SqliteHistoryError::InsufficientSpace)
    ));
    conn.execute_batch("drop table notes; create view notes as select 1 as id;")
        .unwrap();
    assert!(stage(BUDGET).is_err());
    assert_eq!(fs::read(prior.path()).unwrap(), original);
    assert_eq!(fs::read_dir(path).unwrap().count(), count);
}

#[test]
fn upload_must_match_the_registered_collection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let incoming = path.join("collection.anki2");
    let registered = REGISTERED;
    let stale = "3a3b97bd-5dc9-4da9-bea1-1531d0f29001";
    snapshot(&incoming, &[(10, 3, 1)]);
    let conn = Connection::open(&incoming).unwrap();
    selection(&conn);
    assert!(stage_upload(None, &incoming, registered, path, BUDGET).is_err());
    register(&conn);
    let (prior, _) = stage_upload(None, &incoming, registered, path, BUDGET).unwrap();
    let original = fs::read(prior.path()).unwrap();
    let count = fs::read_dir(path).unwrap().count();
    conn.execute("update revlog set ease=4", []).unwrap();
    let stage = |id| stage_upload(Some(prior.path()), &incoming, id, path, BUDGET);
    assert!(stage(stale).is_err());
    let (combined, stats) = stage(registered).unwrap();
    assert_eq!(reviews(combined.path()), [(10, 3), (10, 4)]);
    assert_eq!(stats.conflicting_ids, 1);
    drop(combined);

    conn.execute("update config set val=json_quote(?1)", [registered])
        .unwrap();
    assert!(stage(registered).is_err());
    conn.execute_batch("drop table config; create view config as select 1 as val;")
        .unwrap();
    assert!(stage(registered).is_err());
    assert_eq!(fs::read(prior.path()).unwrap(), original);
    assert_eq!(fs::read_dir(path).unwrap().count(), count);
}

#[test]
fn quota_can_run_out_while_merging_reviews() {
    let dir = tempfile::tempdir().unwrap();
    let incoming = dir.path().join("collection.anki2");
    snapshot(&incoming, &[]);
    let conn = Connection::open(&incoming).unwrap();
    selection(&conn);
    register(&conn);
    conn.execute_batch(
        "with recursive ids(i) as (
             values(1) union all select i+1 from ids where i<10000
         ) insert into revlog select i,2,1,3,5,3,2500,1000,1 from ids",
    )
    .unwrap();

    // Two pages can create the history table but cannot hold its rows.
    let page: u32 = conn
        .query_row("pragma page_size", [], |row| row.get(0))
        .unwrap();
    let count = fs::read_dir(dir.path()).unwrap().count();
    assert!(matches!(
        stage_upload(None, &incoming, REGISTERED, dir.path(), 2 * u64::from(page)),
        Err(SqliteHistoryError::InsufficientSpace)
    ));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), count);
}

const USER: &str = "donor";
const DISCLOSURE: i64 = 1;
const WEEK: i64 = 7 * 24 * 60 * 60 * 1000;

fn upload_store() -> Connection {
    let store = Connection::open_in_memory().unwrap();
    store
        .execute_batch(
            "create table donations (
                 id integer primary key autoincrement,
                 user text not null, device text not null, reviews integer not null,
                 disclosure integer not null, bytes integer not null, received_at integer not null
             );
             create table donation_collections (
                 id text primary key, user text, disclosure integer,
                 server text, campaign text
             );",
        )
        .unwrap();
    store
        .execute(
            "insert into donation_collections values (?1,?2,?3,'active','retracted')",
            params![REGISTERED, USER, DISCLOSURE],
        )
        .unwrap();
    store
}

fn prepare_export(path: &Path) -> Connection {
    snapshot(path, &[(10, 3, 1), (20, 2, 1)]);
    let conn = Connection::open(path).unwrap();
    selection(&conn);
    register(&conn);
    conn
}

fn plan(store: &Connection) -> UploadPlan {
    UploadPlan::read(store, USER, REGISTERED, DISCLOSURE).unwrap()
}

#[test]
fn commit_rechecks_consent_and_the_prior_version() {
    let mut store = upload_store();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let incoming = path.join("validated.sqlite");
    let source = prepare_export(&incoming);
    let stage = |db: &Connection| plan(db).stage(path, &incoming, BUDGET).unwrap();

    for (user, disclosure) in [("other", DISCLOSURE), (USER, DISCLOSURE + 1)] {
        assert_eq!(
            UploadPlan::read(&store, user, REGISTERED, disclosure),
            Err(StorageError::NoConsent)
        );
    }
    let pending = stage(&store);
    let first = stage(&store).commit(&mut store, 0).unwrap();
    let prior = path.join(first.id.to_string());
    let saved = fs::read(&prior).unwrap();
    assert_eq!(first.reviews, 2);
    assert_eq!(first.bytes, saved.len() as i64);

    // A racing device may have checked the same weekly deadline before
    // the winner committed. It must start again from the winner's file.
    assert_eq!(pending.commit(&mut store, WEEK), Err(StorageError::Stale));
    assert_eq!(
        stage(&store).commit(&mut store, WEEK - 1),
        Err(StorageError::TooSoon)
    );
    let budget = saved.len() as u64 - 1;
    assert!(matches!(
        plan(&store).stage(path, &incoming, budget),
        Err(StorageError::InsufficientSpace)
    ));
    assert_eq!(fs::read(&prior).unwrap(), saved);

    // A prior file that no longer accounts for its recorded reviews
    // must not be used to replace the last known good metadata.
    store.execute("update donations set reviews=3", []).unwrap();
    assert!(matches!(
        plan(&store).stage(path, &incoming, BUDGET),
        Err(StorageError::Storage)
    ));
    store.execute("update donations set reviews=2", []).unwrap();
    source
        .execute_batch("delete from revlog where id=20; update revlog set ease=4;")
        .unwrap();
    let second = stage(&store).commit(&mut store, WEEK).unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(second.reviews, 3);
    assert!(!prior.exists());
    let current = path.join(second.id.to_string());
    assert_eq!(reviews(&current), [(10, 3), (10, 4), (20, 2)]);

    let pending = stage(&store);
    store
        .execute("update donation_collections set server='retracting'", [])
        .unwrap();
    assert_eq!(
        pending.commit(&mut store, 2 * WEEK),
        Err(StorageError::NoConsent)
    );
    assert_eq!(fs::read_dir(path).unwrap().count(), 2);
    assert!(current.exists());
}

#[test]
fn interrupted_replacement_keeps_the_committed_version() {
    let mut store = upload_store();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let incoming = path.join("validated.sqlite");
    let _source = prepare_export(&incoming);
    let stage = |db: &Connection| plan(db).stage(path, &incoming, BUDGET).unwrap();
    let old = stage(&store).commit(&mut store, 0).unwrap();
    let prior = path.join(old.id.to_string());
    let saved = fs::read(&prior).unwrap();

    // A deferred constraint fails after the candidate has been renamed.
    store
        .execute_batch(
            "pragma foreign_keys=on;
             create table keep(id integer references donations(id) deferrable initially deferred);
             insert into keep select id from donations;",
        )
        .unwrap();
    assert_eq!(
        stage(&store).commit(&mut store, WEEK),
        Err(StorageError::Storage)
    );
    assert_eq!(fs::read(&prior).unwrap(), saved);
    assert_eq!(fs::read_dir(path).unwrap().count(), 2);
    store.execute("delete from keep", []).unwrap();

    // Simulate process loss with both files and both markers present.
    let candidate = path.join("2");
    let markers = || {
        for id in [1, 2] {
            fs::write(path.join(format!(".pending-donation-{id}")), []).unwrap();
        }
    };
    fs::copy(&prior, &candidate).unwrap();
    fs::write(path.join(".stage-donation-interrupted"), b"temporary").unwrap();
    markers();
    ankiquest_donation_history::finish_swaps(&store, path).unwrap();
    assert!(path.join(".stage-donation-interrupted").exists());
    assert!(!candidate.exists());
    recover_uploads(&store, path).unwrap();
    assert!(!candidate.exists());
    assert_eq!(fs::read(&prior).unwrap(), saved);

    let new = stage(&store).commit(&mut store, WEEK).unwrap();
    assert_eq!(new.id, 2);
    fs::write(&prior, saved).unwrap();
    markers();
    for _ in 0..2 {
        recover_uploads(&store, path).unwrap();
        assert!(!prior.exists());
        assert_eq!(reviews(&candidate), [(10, 3), (20, 2)]);
        assert_eq!(fs::read_dir(path).unwrap().count(), 2);
    }
}

// Match Core's actual writer: four stored members, a modern zstd stream,
// a dummy older collection and a zstd-compressed empty protobuf media list.
fn package(snapshot: &[u8], meta: &[u8], media: &[u8]) -> Vec<u8> {
    use std::io::{Cursor, Write};

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let list = zstd::stream::encode_all(media, 0).unwrap();
    let dummy = b"ignored legacy data";
    for (name, data) in [
        ("meta", meta),
        ("collection.anki21b", snapshot),
        ("collection.anki2", dummy.as_slice()),
        ("media", list.as_slice()),
    ] {
        zip.start_file(name, stored).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn modern_export_to_committed_collection() {
    use ankiquest_donation_history::UploadBudget;

    let mut store = upload_store();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let incoming = path.join("validated.sqlite");
    let archive = path.join("upload.colpkg");
    let source = prepare_export(&incoming);
    let encode = || {
        let bytes = fs::read(&incoming).unwrap();
        zstd::stream::encode_all(bytes.as_slice(), 0).unwrap()
    };
    let latest = [8, 3];
    let compressed = encode();
    let valid = package(&compressed, &latest, &[]);
    fs::write(&archive, &valid).unwrap();
    let budget = UploadBudget {
        archive: valid.len() as u64,
        snapshot: fs::metadata(&incoming).unwrap().len(),
        output: BUDGET,
    };
    let check = |file: &Path| {
        assert_eq!(fs::read(file).unwrap(), fs::read(&incoming).unwrap());
        Ok(())
    };
    let first = plan(&store)
        .stage_archive(path, &archive, budget, check)
        .unwrap()
        .commit(&mut store, 0)
        .unwrap();
    let prior = path.join(first.id.to_string());
    let saved = fs::read(&prior).unwrap();
    let entries = fs::read_dir(path).unwrap().count();
    for limited in [
        UploadBudget {
            archive: budget.archive - 1,
            ..budget
        },
        UploadBudget {
            snapshot: budget.snapshot - 1,
            ..budget
        },
    ] {
        assert!(matches!(
            plan(&store).stage_archive(path, &archive, limited, check),
            Err(StorageError::PayloadTooLarge)
        ));
    }
    let limited = UploadBudget {
        output: first.bytes as u64 - 1,
        ..budget
    };
    assert!(matches!(
        plan(&store).stage_archive(path, &archive, limited, check),
        Err(StorageError::InsufficientSpace)
    ));
    let reject = |_: &Path| Err(StorageError::InvalidExport);
    assert!(matches!(
        plan(&store).stage_archive(path, &archive, budget, reject),
        Err(StorageError::InvalidExport)
    ));

    // The local filename and directory must agree. Neither bad metadata
    // nor a broken modern stream may cause a fallback to the dummy.
    let mut renamed = valid.clone();
    renamed[30] ^= 1;
    let mut count = valid.clone();
    let i = count.len() - 12;
    count[i] = 5;
    // Rename the central media entry to meta and leave a one-byte comment.
    let mut duplicate = valid.clone();
    let last = duplicate.len() - 22 - 5;
    duplicate[last..last + 4].copy_from_slice(b"meta");
    duplicate[last - 18..last - 16].copy_from_slice(&4u16.to_le_bytes());
    duplicate[last - 14..last - 12].copy_from_slice(&1u16.to_le_bytes());
    let mut bad_crc = valid.clone();
    bad_crc[14] ^= 1;
    let extra = [compressed.as_slice(), compressed.as_slice()].concat();
    let roomy = UploadBudget {
        archive: BUDGET,
        ..budget
    };
    for bad in [
        renamed,
        count,
        duplicate,
        bad_crc,
        package(&compressed, &[8, 2], &[]),
        package(&compressed, &latest, b"photo"),
        package(&compressed[..compressed.len() - 1], &latest, &[]),
        package(&extra, &latest, &[]),
        valid[..valid.len() - 1].to_vec(),
    ] {
        fs::write(&archive, bad).unwrap();
        assert!(matches!(
            plan(&store).stage_archive(path, &archive, roomy, |_| panic!("unexpected payload")),
            Err(StorageError::InvalidExport)
        ));
        assert_eq!(fs::read(&prior).unwrap(), saved);
        assert_eq!(fs::read_dir(path).unwrap().count(), entries);
    }
    source
        .execute_batch("delete from revlog where id=20; update revlog set ease=4;")
        .unwrap();
    fs::write(&archive, package(&encode(), &latest, &[])).unwrap();
    let new = plan(&store)
        .stage_archive(path, &archive, roomy, check)
        .unwrap()
        .commit(&mut store, WEEK)
        .unwrap();
    let file = path.join(new.id.to_string());
    assert_eq!(reviews(&file), [(10, 3), (10, 4), (20, 2)]);
    assert!(!prior.exists());
    assert_eq!(fs::read_dir(path).unwrap().count(), entries);
}

// Invoke only with synthetic local inputs. Production starts this binary
// through stage_isolated, inside private namespaces with fixed file mounts.
fn run_export(dir: &Path, id: &str, prior: &str, bytes: u64) -> std::process::Output {
    run_limited(dir, id, prior, [BUDGET, BUDGET, bytes])
}

fn run_limited(dir: &Path, id: &str, prior: &str, limits: [u64; 3]) -> std::process::Output {
    use std::io::Write;
    use std::process::{Command, Stdio};

    fs::write(dir.join("result"), []).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ankiquest-donation-worker"))
        .current_dir(dir)
        .args(limits.map(|n| n.to_string()))
        .arg(prior)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(id.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn export_source(dir: &Path) -> Connection {
    fs::create_dir(dir.join("scratch")).unwrap();
    let source = dir.join("source");
    snapshot(&source, &[(10, 3, 1), (20, 2, 1)]);
    let conn = Connection::open(source).unwrap();
    conn.create_collation("unicase", str::cmp).unwrap();
    // Core schema 11 plus upgrades 14 and 15. Use only synthetic values.
    conn.execute_batch(
        "drop table notes;
         drop table config;
         create table col(id integer primary key, crt integer);
         create table config(key text primary key, usn integer, mtime_secs integer,
                             val blob) without rowid;
         create table notes(id integer primary key, guid text, mid integer, mod integer,
                            usn integer, tags text, flds text, sfld integer, csum integer,
                            flags integer, data text);
         create table cards(id integer primary key, nid integer, did integer, ord integer,
                            mod integer, usn integer, type integer, queue integer, due integer,
                            ivl integer, factor integer, reps integer, lapses integer,
                            left integer, odue integer, odid integer, flags integer, data text);
         create table notetypes(id integer primary key, name text collate unicase,
                                mtime_secs integer, usn integer, config blob);
         create table fields(ntid integer, ord integer, name text collate unicase,
                             config blob, primary key(ntid,ord)) without rowid;
         create table templates(ntid integer, ord integer, name text collate unicase,
                                mtime_secs integer, usn integer, config blob,
                                primary key(ntid,ord)) without rowid;
         create table decks(id integer primary key, name text collate unicase,
                            mtime_secs integer, usn integer, common blob, kind blob);
         create table deck_config(id integer primary key, name text collate unicase,
                                  mtime_secs integer, usn integer, config blob);
         insert into col values(1,1234);
         insert into config values('creationOffset',0,0,x'3630');
         insert into cards values(2,1,7,0,0,0,2,2,1,5,2500,2,0,0,0,3,0,'{\"s\":4.5}');
         insert into cards select 8,nid,did,ord,mod,usn,type,queue,due,ivl,factor,reps,
                                  lapses,left,odue,odid,flags,data from cards;
         insert into decks values (3,'Deck 3',0,0,x'',x'0a020801');
         insert into decks values (7,'Deck 7',0,0,x'',x'1200');
         insert into notes values (1,'1',4,0,0,'','chosen field','',0,0,'');
         insert into notetypes values (4,'Note type 4',0,0,x'1a03435353');
         insert into fields values (4,0,'Field 0',x'');
         insert into templates values (4,0,'Template 0',0,0,x'0a066c61796f7574');
         insert into deck_config values (1,'Preset 1',0,0,x'4814');
         update revlog set type=5, ease=0, ivl=-15, cid=8 where id=20;",
    )
    .unwrap();
    register(&conn);
    conn.execute("update notes set sfld=?1", [PRIVATE]).unwrap();
    conn.execute(
        "insert into config values('unrelated',0,0,cast(?1 as blob))",
        [PRIVATE],
    )
    .unwrap();
    conn
}

fn write_package(dir: &Path) {
    let source = fs::read(dir.join("source")).unwrap();
    let compressed = zstd::stream::encode_all(source.as_slice(), 0).unwrap();
    fs::write(dir.join("archive"), package(&compressed, &[8, 3], &[])).unwrap();
}

#[test]
fn worker_replaces_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let source = export_source(path);
    write_package(path);
    let output = run_export(path, REGISTERED, "-", BUDGET);
    assert!(output.status.success());
    assert_eq!(output.stdout, 2_i64.to_le_bytes());
    let result = path.join("result");
    assert_eq!(reviews(&result), [(10, 3), (20, 0)]);
    let saved = fs::read(&result).unwrap();
    for secret in [PRIVATE, REGISTERED, "unrelated"] {
        assert!(!saved.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
    let db = Connection::open(&result).unwrap();
    let selected: bool = db
        .query_row(
            "select (select count(*) from cards)=2
             and (select data from cards where id=2)='{\"s\":4.5}'
             and (select flds from notes)='chosen field'
             and (select name from fields)='Field 0'
             and (select config from templates)=x'0a066c61796f7574'
             and (select config from notetypes)=x'1a03435353'
             and (select kind from decks where id=3)=x'0a020801'
             and (select kind from decks where id=7)=x'1200'
             and (select config from deck_config)=x'4814'
             and (select crt from col)=1234
             and (select val from config)=x'3630'
             and (select user_version from pragma_user_version)=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(selected);
    drop(db);

    let size = saved.len() as u64;
    for limits in [[1, BUDGET, BUDGET], [BUDGET, 1, BUDGET]] {
        let over = run_limited(path, REGISTERED, "-", limits);
        assert_eq!(over.status.code(), Some(22));
        assert!(over.stdout.is_empty());
    }
    let small = run_export(path, REGISTERED, "-", size - 1);
    assert_eq!(small.status.code(), Some(21));
    assert!(small.stdout.is_empty());
    assert!(run_export(path, REGISTERED, "-", size).status.success());

    // A replacement retains the conflicting review and the old-only row.
    fs::rename(&result, path.join("previous")).unwrap();
    source
        .execute_batch(
            "delete from revlog where id=20;
             delete from cards where id=8;
             update revlog set ease=4;
             update notes set flds='';
             update templates set config=x'';
             update notetypes set config=x'';
             update deck_config set config=x'4815';",
        )
        .unwrap();
    write_package(path);
    let stale = run_export(path, REGISTERED, "1", BUDGET);
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    let next = run_export(path, REGISTERED, "2", BUDGET);
    assert!(next.status.success());
    assert_eq!(next.stdout, 3_i64.to_le_bytes());
    assert_eq!(reviews(&result), [(10, 3), (10, 4), (20, 0)]);
    assert_eq!(fs::read(path.join("previous")).unwrap(), saved);
    let bytes = fs::read(&result).unwrap();
    for old in ["chosen field", "CSS", "layout", PRIVATE] {
        assert!(!bytes.windows(old.len()).any(|w| w == old.as_bytes()));
    }
    let latest: bool = Connection::open(&result)
        .unwrap()
        .query_row(
            "select (select count(*) from cards where id=8)=0
             and (select count(*) from reviews where card_id=8)=1
             and (select config from deck_config)=x'4815'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(latest);
}

#[test]
fn worker_checks_core_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let _source = export_source(path);
    write_package(path);
    let other = "3a3b97bd-5dc9-4da9-bea1-1531d0f29001";
    let mismatch = run_export(path, other, "-", BUDGET);
    assert_eq!(mismatch.status.code(), Some(20));

    for change in [
        "update revlog set ease=5",
        "update revlog set type=6",
        "update revlog set time=-1",
        "update revlog set factor=4294967296",
        "update revlog set ivl=2147483648",
        "update revlog set lastIvl=-2147483649",
        "update revlog set cid=77",
        "update revlog set time='private'",
        "update cards set nid=77",
        "update cards set odid=7",
        "update notes set mid=77",
        "update notes set tags='private'",
        "update notes set guid='private'",
        "alter table cards rename to raw; create view cards as select * from raw",
        "update cards set data='{\"cd\":\"private\"}'",
        "update cards set data='{\"s\":\"private\"}'",
        "update templates set name='private'",
        "update templates set config=x'320178'",
        "update fields set config=x'1a0178'",
        "update fields set config=x'2a0178'",
        "update notetypes set config=x'fa0f0178'",
        "update decks set name='private'",
        "delete from decks where id=7",
        "delete from deck_config",
        "update decks set kind=x'0a00' where id=3",
        "update decks set kind=x'0a03220178'",
        "update decks set kind=x'120512030a0178'",
        "update deck_config set name='private'",
        "update deck_config set config=x'ea020178'",
        "update deck_config set config=x'fa0f027b'",
        "update config set val=x'22' where key='creationOffset'",
        "insert into notes select 99,'99',mid,mod,usn,tags,flds,sfld,csum,flags,data from notes",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let source = export_source(path);
        source.execute_batch(change).unwrap();
        write_package(path);
        let invalid = run_export(path, REGISTERED, "-", BUDGET);
        assert_eq!(invalid.status.code(), Some(20), "{change}");
        assert!(invalid.stdout.is_empty());
        assert_eq!(fs::read_dir(path.join("scratch")).unwrap().count(), 0);
    }
}

#[test]
fn worker_rejects_nonfinite_json() {
    // Core reads these numbers as f32. SQLite accepts any JSON number and
    // reads an integer beyond i64 as REAL.
    let values = [
        ("0".to_owned(), true, true),
        ("1.25".to_owned(), true, false),
        ("-1.25".to_owned(), true, false),
        ("3.4028235e38".to_owned(), true, false),
        ("-3.4028235e38".to_owned(), true, false),
        ("99999999999999999999".to_owned(), true, false),
        ("3.4028236e38".to_owned(), false, false),
        ("1e39".to_owned(), false, false),
        ("-1e300".to_owned(), false, false),
        ("1e309".to_owned(), false, false),
        ("-1e309".to_owned(), false, false),
        ("1e9999".to_owned(), false, false),
        ("-9e999".to_owned(), false, false),
        ("9".repeat(310), false, false),
        (format!("-{}", "9".repeat(310)), false, false),
    ];
    for (number, valid, valid_integer) in values {
        for surface in ["card", "fsrs array", "fsrs scalar", "deck options", "rwkv"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path();
            let source = export_source(path);
            if surface == "card" {
                let data = format!(r#"{{"s":{number}}}"#);
                source.execute("update cards set data=?1", [data]).unwrap();
            } else {
                let (namespace, key) = match surface {
                    "fsrs array" => ("jschoreels.fsrs", "fsrs_params_7"),
                    "fsrs scalar" => ("jschoreels.fsrs", "review_fuzz_base"),
                    "deck options" => ("jschoreels.deckoptions", "intraday_learning_mix"),
                    "rwkv" => ("jschoreels.rwkv", "rwkv_review_batch_size"),
                    _ => unreachable!(),
                };
                let value = if surface == "fsrs array" {
                    format!("[{number}]")
                } else {
                    number.clone()
                };
                let json = format!(r#"{{"{namespace}":{{"{key}":{value}}}}}"#);
                // Keep fixture field 9 and append its canonical field 255
                // (length-delimited 'other' JSON), including a varint length.
                let mut config = vec![0x48, 0x14, 0xfa, 0x0f];
                let mut len = json.len();
                while len >= 128 {
                    config.push((len as u8 & 127) | 128);
                    len >>= 7;
                }
                config.push(len as u8);
                config.extend_from_slice(json.as_bytes());
                source
                    .execute("update deck_config set config=?1", [config])
                    .unwrap();
            }
            write_package(path);
            let output = run_export(path, REGISTERED, "-", BUDGET);
            let expected = if surface == "rwkv" {
                valid_integer
            } else {
                valid
            };
            if expected {
                assert!(output.status.success(), "{surface}: {number}");
                assert_eq!(output.stdout, 2_i64.to_le_bytes());
            } else {
                assert_eq!(output.status.code(), Some(20), "{surface}: {number}");
                assert!(output.stdout.is_empty());
            }
            assert_eq!(fs::read_dir(path.join("scratch")).unwrap().count(), 0);
        }
    }
}

#[test]
fn worker_has_no_fallback() {
    use ankiquest_donation_history::{ArchiveWorker, UploadBudget};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let _source = export_source(path);
    write_package(path);
    let store = upload_store();
    let budget = UploadBudget {
        archive: BUDGET,
        snapshot: BUDGET,
        output: BUDGET,
    };
    let worker = ArchiveWorker::new(path.join("missing"));
    let entries = fs::read_dir(path).unwrap().count();
    let staged = plan(&store).stage_isolated(path, &path.join("archive"), budget, &worker);
    assert!(matches!(staged, Err(StorageError::Storage)));
    assert_eq!(fs::read_dir(path).unwrap().count(), entries);
}

#[test]
fn worker_unselected_defaults() {
    // Core creates deck and preset 1 before inserting the selected data.
    // Neither row is selected when a separate deck uses a different preset.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let source = export_source(path);
    source
        .execute_batch(
            "update cards set did=3, odid=0;
             delete from decks where id=7;
             update decks set kind=x'0a020805';
             update deck_config set id=5, name='Preset 5';
             insert into decks values(1,'Default',0,0,x'',x'0a020801');
             insert into deck_config values(1,'Default',0,0,x'4814');",
        )
        .unwrap();
    write_package(path);
    check_nondefault(path, 2);

    // Skip unreferenced data before insertion, regardless of its language.
    // Core also deletes its built-in note types but leaves their fields and
    // templates.
    // Deleting rows after copying can leave private bytes on SQLite pages.
    source
        .execute_batch(
            "update decks set name='Standard' where id=1;
             update deck_config set name='Standard' where id=1;
             insert into decks values(77,'private-unused',0,0,x'',x'0a02084d');
             insert into deck_config values(77,'private-unused',0,0,x'');
             insert into fields values(99,0,'private-unused',x'');
             insert into fields values(99,1,'private-unused 1',x'');
             insert into templates values(99,0,'private-unused',0,0,x'');",
        )
        .unwrap();
    write_package(path);
    check_nondefault(path, 2);

    // The pinned Core job builds this package from an empty collection.
    if let Some(package) = std::env::var_os("CORE_DONATION_FIXTURE") {
        fs::copy(package, path.join("archive")).unwrap();
        check_nondefault(path, 1);
    }
}

fn check_nondefault(path: &Path, count: i64) {
    let output = run_export(path, REGISTERED, "-", BUDGET);
    let code = output.status.code();
    assert!(output.status.success(), "worker exit: {code:?}");
    assert_eq!(output.stdout, count.to_le_bytes());
    let file = path.join("result");
    let bytes = fs::read(&file).unwrap();
    for marker in ["Default", "Standard", "private-unused", "private-core"] {
        assert!(!bytes.windows(marker.len()).any(|w| w == marker.as_bytes()));
    }
    let db = Connection::open(file).unwrap();
    let kept: bool = db
        .query_row(
            "select (select count(*) from decks)=1
             and (select count(*) from deck_config)=1
             and (select id from decks)!=1
             and (select id from deck_config)!=1
             and (select count(*) from reviews)=?1
             and exists(select 1 from cards c join decks d on d.id=c.did)",
            [count],
            |row| row.get(0),
        )
        .unwrap();
    assert!(kept);
}

#[test]
fn worker_keeps_selected_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let source = export_source(path);
    source
        .execute_batch(
            "insert into decks values(1,'Deck 1',0,0,x'',x'0a020801');
             update decks set name='Deck 1'||char(31)||'Deck 3' where id=3;",
        )
        .unwrap();
    write_package(path);
    assert!(run_export(path, REGISTERED, "-", BUDGET).status.success());
    let db = Connection::open(path.join("result")).unwrap();
    let kept: bool = db
        .query_row(
            "select (select count(*) from decks)=3
             and (select name from decks where id=1)='Deck 1'
             and (select name from deck_config where id=1)='Preset 1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(kept);
    drop(db);
    source
        .execute("update decks set name='Default' where id=1", [])
        .unwrap();
    write_package(path);
    let invalid = run_export(path, REGISTERED, "-", BUDGET);
    assert_eq!(invalid.status.code(), Some(20));
}

#[cfg(target_os = "linux")]
#[test]
fn separate_worker_accepts_only_one_job_per_connection() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let source = export_source(path);
    let mut store = upload_store();
    let archive = path.join("archive");
    let socket = path.join("worker.sock");
    write_package(path);
    assert!(matches!(
        plan(&store).stage_socket(path, &archive, &socket),
        Err(StorageError::Storage)
    ));

    let listener = UnixListener::bind(&socket).unwrap();
    let run = |store: &Connection| {
        let listener = listener.try_clone().unwrap();
        let child = std::thread::spawn(move || {
            let scratch = tempfile::tempdir().unwrap();
            let (stream, _) = listener.accept().unwrap();
            Command::new(env!("CARGO_BIN_EXE_ankiquest-donation-worker"))
                .current_dir(scratch.path())
                .arg("--socket")
                .stdin(OwnedFd::from(stream.try_clone().unwrap()))
                .stdout(OwnedFd::from(stream))
                .status()
                .unwrap()
        });
        let result = plan(store).stage_socket(path, &archive, &socket);
        assert!(child.join().unwrap().success());
        result
    };
    let first = run(&store).unwrap().commit(&mut store, 0).unwrap();
    assert_eq!(first.reviews, 2);
    let saved = fs::read(path.join(first.id.to_string())).unwrap();
    fs::write(&archive, b"invalid").unwrap();
    assert!(matches!(run(&store), Err(StorageError::InvalidExport)));
    assert_eq!(fs::read(path.join(first.id.to_string())).unwrap(), saved);

    source
        .execute_batch("delete from revlog where id=20")
        .unwrap();
    write_package(path);
    let next = run(&store).unwrap().commit(&mut store, WEEK).unwrap();
    assert_eq!(reviews(&path.join(next.id.to_string())), [(10, 3), (20, 0)]);
}

#[test]
fn worker_checks_each_decks_missing_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let source = export_source(path);
    // Core substitutes each deck's own id at the missing first level.
    source
        .execute_batch(
            "insert into decks values(5,'Deck 5-0'||char(31)||'Deck 5',0,0,x'',x'0a020801');
             update decks set name='Deck 3-0'||char(31)||'Deck 5'||char(31)||'Deck 3' where id=3;",
        )
        .unwrap();
    write_package(path);
    assert!(run_export(path, REGISTERED, "-", BUDGET).status.success());
    let saved = Connection::open(path.join("result")).unwrap();
    let count: i64 = saved
        .query_row("select count(*) from decks where id=5", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    drop(saved);

    for bad in ["Deck 3-0", "Deck 5-1", "Deck 55-0", "Deck 7", PRIVATE] {
        source
            .execute(
                "update decks set name=?1||char(31)||'Deck 5' where id=5",
                [bad],
            )
            .unwrap();
        write_package(path);
        let invalid = run_export(path, REGISTERED, "-", BUDGET);
        assert_eq!(invalid.status.code(), Some(20), "{bad}");
    }
}
