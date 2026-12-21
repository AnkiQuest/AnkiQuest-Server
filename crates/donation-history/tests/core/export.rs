
// Compiled only in the CI job's disposable, pinned AnkiQuest-Anki checkout.
// Use Core's own test helpers and campaign writer without opening a profile.
#[cfg(test)]
mod server_fixture {
    use std::fs::File;
    use std::path::PathBuf;

    use anki_proto::import_export::CampaignNotetypeSelection;
    use zip::ZipArchive;

    use super::*;
    use crate::revlog::RevlogEntry;

    #[test]
    fn export_nondefault() -> Result<()> {
        let path = PathBuf::from(std::env::var_os("CORE_DONATION_FIXTURE").unwrap());
        let mut source = Collection::new();
        let deck = DeckAdder::new("private-core-deck")
            .with_config(|config| {
                config.name = "private-core-preset".into();
                config.inner.new_per_day = 7;
            })
            .add(&mut source);
        let preset = deck.config_id().unwrap();
        assert_ne!(deck.id.0, 1);
        assert_ne!(preset.0, 1);
        let nt = source.basic_notetype();
        let note = NoteAdder::new(&nt)
            .fields(&["private-core-front", "shared answer"])
            .deck(deck.id)
            .add(&mut source);
        let card = source.storage.all_cards_of_note(note.id)?.remove(0);
        let review = RevlogEntry {
            id: RevlogId(123456),
            cid: card.id,
            button_chosen: 3,
            ..Default::default()
        };
        source.storage.add_revlog_entry(&review, false)?;
        let field = &nt.fields[1];
        source.write_campaign_package(ExportCampaignPackageRequest {
            out_path: path.to_str().unwrap().into(),
            collection_id: "3a3b97bd-5dc9-4da9-bea1-1531d0f29000".into(),
            home_deck_ids: vec![deck.id.0],
            selections: vec![CampaignNotetypeSelection {
                notetype_id: nt.id.0,
                fields: vec![sharing_key(field.config.id, &field.name)],
                ..Default::default()
            }],
        })?;

        // Demonstrate that this package actually exercises the extra rows.
        // Leave the original archive intact for the server worker.
        let mut archive = ZipArchive::new(File::open(path)?).unwrap();
        let member = archive.by_name("collection.anki21b").unwrap();
        let snapshot = tempfile::NamedTempFile::new()?;
        std::fs::write(snapshot.path(), zstd::decode_all(member)?)?;
        let conn = rusqlite::Connection::open(snapshot.path())?;
        conn.create_collation("unicase", str::cmp)?;
        let both: bool = conn.query_row(
            "select (select count(*) from decks where id in (1,?1))=2
             and (select count(*) from deck_config where id in (1,?2))=2",
            [deck.id.0, preset.0],
            |row| row.get(0),
        )?;
        assert!(both);
        Ok(())
    }
}
