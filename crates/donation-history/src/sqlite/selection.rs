//! Validate the new Core selection before the worker commits its private file.
//! These are structural checks. Only the player and client know which field
//! names, note values and literal layout text were selected.

use std::collections::HashSet;

use rusqlite::{Connection, params};

use super::SqliteHistoryError;

/// Core reads JSON numbers as f32. Anything larger becomes infinite there.
/// This is how serde_json writes f32::MAX.
const CORE_MAX: f64 = 3.4028235e38;

// The projected tables have server-defined keys and no uploaded indexes.
// Reject unrelated notes and layouts, including those with no review yet.
const LINKED: &str = "select (select count(*) from col)=1
    and not exists(select 1 from cards c left join notes n on n.id=c.nid
        left join decks d on d.id=case when c.odid!=0 then c.odid else c.did end
        where n.id is null or d.id is null or (c.odid!=0 and c.odid=c.did))
    and not exists(select 1 from notes where id not in (select nid from cards)
        or mid not in (select id from notetypes))
    and not exists(select 1 from notetypes where id not in (select mid from notes)
        or id not in (select ntid from fields) or id not in (select ntid from templates))
    and not exists(select 1 from notes n
        where instr(flds,char(0))!=0 or length(flds)-length(replace(flds,char(31),''))+1
            !=(select count(*) from fields f where f.ntid=n.mid))
    and not exists(select 1 from fields where ntid not in (select id from notetypes))
    and not exists(select 1 from fields group by ntid having min(ord)!=0 or max(ord)!=count(*)-1)
    and not exists(select 1 from templates group by ntid having min(ord)!=0 or max(ord)!=count(*)-1)
    and not exists(select 1 from templates where ntid not in (select id from notetypes)
        or name!='Template '||ord)
    and not exists(select 1 from deck_config where name!='Preset '||id)
    and not exists(select 1 from config where key!='creationOffset'
        or not json_valid(cast(val as text))
        or json_type(cast(val as text))!='integer'
        or json_extract(cast(val as text),'$') not between -1440 and 1440)
    and not exists(select 1 from cards where json_type(data)!='object'
        or not json_valid(data) or exists(select 1 from json_each(data)
            where type not in ('integer','real')
            or (typeof(atom)='real' and abs(atom)>?1)
            or key not in ('pos','s','s_int','s_fast','d','dr','decay','lrt',
                            'review_step_secs','rwkv_reset_after')))";

pub(super) fn validate(source: &Connection, output: &Connection) -> Result<(), SqliteHistoryError> {
    let identity: bool = source.query_row(
        "select not exists(select 1 from main.notes not indexed
         where guid collate binary is not cast(id as text) or tags collate binary is not '')",
        [],
        |row| row.get(0),
    )?;
    let linked: bool = output.query_row(LINKED, [CORE_MAX], |row| row.get(0))?;
    if !identity || !linked {
        return Err(SqliteHistoryError::InvalidSchema);
    }

    for (table, kind) in [
        ("fields", Msg::Field),
        ("templates", Msg::Template),
        ("notetypes", Msg::NoteType),
        ("deck_config", Msg::Preset),
    ] {
        let mut stmt = output.prepare(&format!("select name, config from {table}"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let config: Vec<u8> = row.get(1)?;
            if name.is_empty() || name.contains('\0') || message(output, kind, &config).is_none() {
                return Err(SqliteHistoryError::InvalidSchema);
            }
        }
    }
    Ok(())
}

// Core starts with a minimal collection. Unselected built-ins can retain
// their original, localized names. Never exempt an ID or a spelling from
// validation. Filter before insertion so excluded bytes never reach a page.
const REFERENCED: &str = "select did from cards union select odid from cards where odid!=0";

pub(super) fn deck_ids(
    source: &Connection,
    output: &Connection,
) -> Result<HashSet<i64>, SqliteHistoryError> {
    let invalid = || SqliteHistoryError::InvalidSchema;
    let mut selected = HashSet::new();
    let mut roots = output.prepare(REFERENCED)?;
    let mut names = source.prepare("select name from main.decks not indexed where id=?1")?;
    for id in roots.query_map([], |row| row.get::<_, i64>(0))? {
        let id = id?;
        let name: String = names.query_row([id], |row| row.get(0))?;
        let mut parts = name.split('\x1f').enumerate().peekable();
        let mut prefix = String::new();
        while let Some((level, part)) = parts.next() {
            if level != 0 {
                prefix.push('\x1f');
            }
            prefix.push_str(part);
            if parts.peek().is_none() {
                if part != format!("Deck {id}") {
                    return Err(invalid());
                }
                selected.insert(id);
                break;
            }
            // campaign.rs uses an ordinal for a missing ancestor.
            if part == format!("Deck {id}-{level}") {
                continue;
            }
            let value = part.strip_prefix("Deck ").ok_or_else(invalid)?;
            let parent = value.parse::<i64>().map_err(|_| invalid())?;
            let actual: String = names.query_row([parent], |row| row.get(0))?;
            // A missing component uses the id of the deck being named.
            // Rebase only these checked markers. Real ancestors must match.
            let expected = prefix.replace(&format!("Deck {id}-"), &format!("Deck {parent}-"));
            if value != parent.to_string() || actual != expected {
                return Err(invalid());
            }
            selected.insert(parent);
        }
    }
    Ok(selected)
}

/// Core deletes its built-in note types from the snapshot but not their
/// fields and templates. Only the types of the donated notes count.
pub(super) fn type_ids(output: &Connection) -> Result<HashSet<i64>, SqliteHistoryError> {
    let mut types = output.prepare("select distinct mid from notes")?;
    let ids = types.query_map([], |row| row.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn preset_ids(output: &Connection) -> Result<HashSet<i64>, SqliteHistoryError> {
    let mut selected = HashSet::new();
    let mut decks = output.prepare("select common, kind from decks")?;
    let mut rows = decks.query([])?;
    while let Some(row) = rows.next()? {
        let common: Vec<u8> = row.get(0)?;
        let kind: Vec<u8> = row.get(1)?;
        if message(output, Msg::Common, &common).is_none()
            || message(output, Msg::Kind, &kind).is_none()
        {
            return Err(SqliteHistoryError::InvalidSchema);
        }
        // The wire checks above require one canonical KindContainer
        // alternative. Only Normal (1) carries a config_id (1, varint).
        if let Some(mut normal) = kind.strip_prefix(&[10]) {
            let invalid = || SqliteHistoryError::InvalidSchema;
            varint(&mut normal).ok_or_else(invalid)?;
            if varint(&mut normal) != Some(8) {
                return Err(invalid());
            }
            let id = varint(&mut normal).ok_or_else(invalid)?;
            selected.insert(i64::try_from(id).map_err(|_| invalid())?);
        }
    }
    Ok(selected)
}

// Core stores protobufs, not JSON, in the configuration columns. Accept
// only reviewed field numbers and wire types from proto/anki/{notetypes,
// decks,deck_config}.proto. The nesting below is acyclic and bounded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Msg {
    Field,
    Template,
    NoteType,
    Requirement,
    Kind,
    Common,
    Normal,
    DayLimit,
    Filtered,
    Term,
    Preset,
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..=63).step_by(7) {
        let (&head, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && head > 1 {
            return None;
        }
        n |= u64::from(head & 127) << shift;
        if head < 128 {
            return (shift == 0 || head != 0).then_some(n);
        }
    }
    None
}

fn finite(raw: &[u8]) -> Option<()> {
    let value = f32::from_le_bytes(raw.try_into().ok()?);
    value.is_finite().then_some(())
}

fn message(conn: &Connection, kind: Msg, mut bytes: &[u8]) -> Option<()> {
    use Msg::*;

    let mut last = 0;
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let field = tag >> 3;
        let wire = tag & 7;
        let repeated = matches!((kind, field), (NoteType, 8) | (Filtered, 2));
        if field < last || (field == last && !repeated) {
            return None;
        }
        last = field;
        match (kind, field, wire) {
            (Field, 1 | 2 | 4 | 6..=11, 0)
            | (Template, 5 | 7 | 8, 0)
            | (NoteType, 1 | 2 | 4 | 7 | 9 | 10, 0)
            | (Requirement | DayLimit, 1 | 2, 0)
            | (Common, 1..=7, 0)
            | (Normal, 1..=3 | 5..=7, 0)
            | (Filtered, 1 | 4..=7, 0)
            | (Term, 2 | 3, 0)
            | (Preset, 9 | 10 | 16..=36 | 38 | 43 | 44 | 53 | 66, 0) => {
                varint(&mut bytes)?;
            }
            (Normal, 10, 5) | (Preset, 11..=15 | 37 | 40..=42, 5) => {
                let (raw, rest) = bytes.split_at_checked(4)?;
                finite(raw)?;
                bytes = rest;
            }
            (_, _, 2) => {
                let len = usize::try_from(varint(&mut bytes)?).ok()?;
                let (value, rest) = bytes.split_at_checked(len)?;
                bytes = rest;
                match (kind, field) {
                    (Template, 1..=4) | (NoteType, 3 | 5 | 6) => {
                        std::str::from_utf8(value).ok()?;
                    }
                    (NoteType, 8) => message(conn, Requirement, value)?,
                    (Requirement, 3) => {
                        let mut packed = value;
                        while !packed.is_empty() {
                            u32::try_from(varint(&mut packed)?).ok()?;
                        }
                    }
                    (Kind, 1) if rest.is_empty() => message(conn, Normal, value)?,
                    (Kind, 2) if rest.is_empty() => message(conn, Filtered, value)?,
                    (Normal, 8 | 9) => message(conn, DayLimit, value)?,
                    (Filtered, 2) => message(conn, Term, value)?,
                    (Filtered, 3) | (Preset, 1..=6) => {
                        if !value.len().is_multiple_of(4) {
                            return None;
                        }
                        for raw in value.as_chunks::<4>().0 {
                            finite(raw)?;
                        }
                    }
                    (Common | Preset, 255) => options(conn, kind, value)?,
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    (kind != Kind || last != 0).then_some(())
}

// The fork moves scheduling fields to the protobuf's other JSON before
// storage. Only the keys emitted by campaign.rs and fork_fields.rs are
// permitted. No string value, add-on metadata or search text survives.
const COMMON: &str = "select json_valid(?1) and json_type(?1)='object'
    and not exists(select 1 from json_each(?1)
        where key!='jschoreels.rwkv.respect_subdeck_minimums' or type!='true')";

const PRESET: &str = r#"select json_valid(?1) and json_type(?1)='object'
    and not exists(select 1 from json_tree(?1)
        where parent is not null and not (
            (path='$' and type='object'
             and key in ('jschoreels.deckoptions','jschoreels.fsrs','jschoreels.rwkv'))
            or (path='$' and type in ('true','false')
             and key in ('fsrs7IncludeSameDayOptimize','fsrs7IncludeSameDayEvaluate',
                         'fsrs7EnableSchedulingPenalties'))
            or (path='$."jschoreels.deckoptions"' and type in ('integer','real','true','false')
             and key in ('intraday_learning_mix','intraday_learning_before_reviews',
                         'include_suspended_cards_in_learnable_pool','suspended_card_order'))
            or (path='$."jschoreels.rwkv"' and typeof(atom)='integer'
             and key in (
               'rwkv_review_enabled', 'rwkv_review_batch_size',
               'rwkv_review_refresh_interval', 'rwkv_review_refresh_on_exit',
               'rwkv_review_allow_same_day_review',
               'rwkv_review_min_intervening_reviews',
               'rwkv_review_min_elapsed_secs', 'rwkv_review_instant_order_enabled',
               'rwkv_review_dynamic_preset_replay',
               'rwkv_review_candidate_refresh_enabled',
               'rwkv_review_precompute_next_card',
               'rwkv_review_first_review_elapsed_from_card_creation',
               'rwkv_review_enforce_grade_order',
               'rwkv_review_minimum_reviews_per_day',
               'rwkv_review_new_cards_ignore_minimum_reviews'))
            or (path='$."jschoreels.fsrs"' and type in ('integer','real','true','false')
             and key in (
               'same_day_reviews_ignore_review_limit', 'fsrs_minimum_interval_secs',
               'fsrs_dynamic_desired_retention_enabled',
               'fsrs_dynamic_desired_retention_min',
               'fsrs_dynamic_desired_retention_max',
               'fsrs_dynamic_desired_retention_clamp', 'fsrs_version',
               'review_fuzz_base', 'review_fuzz_factor_short',
               'review_fuzz_factor_mid', 'review_fuzz_factor_long',
               'review_fuzz_enabled'))
            or (path='$."jschoreels.fsrs"' and type='array'
             and key in (
               'fsrs_params_7', 'fsrs_dynamic_desired_retention_params',
               'fsrs_dynamic_desired_retention_weights',
               'fsrs_dynamic_desired_retention_avg_drs',
               'fsrs_dynamic_desired_retention_fsrs_eq_weights',
               'fsrs_dynamic_desired_retention_fsrs_eq_drs',
               'fsrs_dynamic_desired_retention_fixed_target_weights',
               'fsrs_dynamic_desired_retention_fixed_target_drs'))
            or (typeof(key)='integer' and type in ('integer','real'))
        )
        or (typeof(atom)='real' and abs(atom)>?2))"#;

fn options(conn: &Connection, kind: Msg, raw: &[u8]) -> Option<()> {
    let json = std::str::from_utf8(raw).ok()?;
    let allowed: bool = if kind == Msg::Common {
        conn.query_row(COMMON, [json], |row| row.get(0))
    } else {
        conn.query_row(PRESET, params![json, CORE_MAX], |row| row.get(0))
    }
    .ok()?;
    allowed.then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_wire_fields() {
        let conn = Connection::open_in_memory().unwrap();
        for (kind, data) in [
            (Msg::Template, &[10, 1, b'Q'][..]),
            (Msg::NoteType, &[66, 4, 26, 2, 0, 1]),
            (Msg::Preset, &[10, 4, 0, 0, 128, 63, 72, 20]),
            (Msg::Kind, &[18, 4, 18, 2, 16, 5]),
        ] {
            assert!(message(&conn, kind, data).is_some());
        }
        for (kind, data) in [
            (Msg::Template, &[10, 2, b'Q'][..]),
            (Msg::Template, &[10, 1, 255]),
            (Msg::Field, &[8, 128, 0]),
            (Msg::Field, &[8, 1, 8, 1]),
            (Msg::Kind, &[10, 0, 18, 0]),
            (Msg::Kind, &[18, 5, 18, 3, 10, 1, b'x']),
            (Msg::Preset, &[10, 4, 0, 0, 128, 127]),
            (Msg::Preset, &[10, 3, 0, 0, 0]),
            (Msg::Preset, &[255; 11]),
        ] {
            assert!(message(&conn, kind, data).is_none());
        }
    }

    #[test]
    fn scheduling_options_only() {
        let conn = Connection::open_in_memory().unwrap();
        let data = br#"{"jschoreels.fsrs":{"fsrs_params_7":[1.25,2]}}"#;
        assert!(options(&conn, Msg::Preset, data).is_some());
        assert!(options(&conn, Msg::Common, data).is_none());
        let search = br#"{"jschoreels.deckoptions":{"new_card_gather_field":"private"}}"#;
        assert!(options(&conn, Msg::Preset, search).is_none());
        let extra = br#"{"jschoreels.fsrs":{"fsrs_params_7":["private"]}}"#;
        assert!(options(&conn, Msg::Preset, extra).is_none());
    }
}
