use ham_core::QsoRecord;
use ham_ingest::{parse_adif_file, parse_adif_record};
use ham_storage::{BatchImportReport, Storage};

fn contact(time: &str, comment: &str) -> QsoRecord {
    parse_adif_record(
        &format!(
            "<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:{}>{time}<BAND:3>20M<MODE:2>CW<COMMENT:{}>{comment}<EOR>",
            time.len(),
            comment.len(),
        ),
        "adif_import",
    )
    .unwrap()
}

#[test]
fn exported_contacts_in_the_same_minute_round_trip_and_reimport_unchanged() {
    let mut source = Storage::open_in_memory().unwrap();
    let mut first = contact("081510", "first");
    first.source_uid = Some("1".into());
    let mut second = contact("081530", "second");
    second.source_uid = Some("2".into());
    assert_eq!(first.dedup_key(), second.dedup_key());
    source.upsert_qso(&first, 1).unwrap();
    source.upsert_qso(&second, 2).unwrap();

    let mut adif = Vec::new();
    assert_eq!(source.export_adif(&mut adif).unwrap(), 2);
    let parsed = parse_adif_file(std::str::from_utf8(&adif).unwrap(), "adif_import");
    assert_eq!(parsed.skipped, 0);
    assert_eq!(parsed.records.len(), 2);

    let mut target = Storage::open_in_memory().unwrap();
    assert_eq!(
        target.import_qsos_batch(&parsed.records, false, 3).unwrap(),
        BatchImportReport {
            inserted: 2,
            ..Default::default()
        }
    );
    assert_eq!(target.count_active_qsos().unwrap(), 2);
    assert_eq!(target.load_band_mode_stats(1).unwrap()[0].count, 2);
    let mut reexport = Vec::new();
    assert_eq!(target.export_adif(&mut reexport).unwrap(), 2);
    assert_eq!(reexport, adif);
    assert_eq!(
        target.import_qsos_batch(&parsed.records, false, 4).unwrap(),
        BatchImportReport {
            unchanged: 2,
            ..Default::default()
        }
    );

    let conflict = contact("081530", "edit");
    assert_eq!(
        target.import_qsos_batch(&[conflict], false, 5).unwrap(),
        BatchImportReport {
            conflicts: 1,
            ..Default::default()
        }
    );
}

#[test]
fn minute_only_time_matches_explicit_zero_seconds() {
    let mut target = Storage::open_in_memory().unwrap();
    let mut legacy = contact("0815", "same");
    assert_eq!(legacy.time_on_utc, "081500");
    legacy.time_on_utc = "0815".into();
    target.upsert_qso(&legacy, 1).unwrap();

    let incoming = contact("081500", "same");
    assert_eq!(
        target.import_qsos_batch(&[incoming], false, 2).unwrap(),
        BatchImportReport {
            unchanged: 1,
            ..Default::default()
        }
    );
    assert_eq!(target.count_active_qsos().unwrap(), 1);
}

#[test]
fn repeated_source_id_within_the_minute_reports_a_conflict() {
    let mut target = Storage::open_in_memory().unwrap();
    let mut original = contact("081510", "original");
    original.source_uid = Some("same-id".into());
    target.upsert_qso(&original, 1).unwrap();

    let mut repeated = original;
    repeated.time_on_utc = "081530".into();
    let independent = contact("081545", "independent");
    assert_eq!(
        target
            .import_qsos_batch(&[repeated, independent], false, 2)
            .unwrap(),
        BatchImportReport {
            inserted: 1,
            conflicts: 1,
            ..Default::default()
        }
    );
    assert_eq!(target.count_active_qsos().unwrap(), 2);
}
