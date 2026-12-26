use ham_core::{
    QsoRecord,
    SyncEventType::{Delete, Upsert},
};
use ham_storage::{Storage, StorageError};

fn contact(time: &str) -> QsoRecord {
    contact_with_fields("JA1ABC", time, "")
}

fn contact_with_fields(call: &str, time: &str, fields: &str) -> QsoRecord {
    ham_ingest::parse_adif_record(
        &format!(
            "<CALL:6>{call}<QSO_DATE:8>20261218<TIME_ON:{}>{time}<BAND:3>20M<MODE:2>CW{fields}<EOR>",
            time.len()
        ),
        "adif_udp",
    )
    .unwrap()
}

fn times(storage: &Storage) -> Vec<String> {
    let mut times: Vec<_> = storage
        .query_qsos_page("", 0, 10)
        .unwrap()
        .items
        .into_iter()
        .map(|qso| qso.time_on_utc)
        .collect();
    times.sort();
    times
}

#[test]
fn realtime_contacts_in_the_same_minute_are_stored_and_queued_separately() {
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .upsert_plugin_config("site", "1", true, true, 1)
        .unwrap();
    for (frame, time, received_at) in [("a", "081510", 1_000), ("b", "081530", 21_000)] {
        storage
            .ingest_qso_with_frame_dedup(
                frame,
                "radio",
                &contact(time),
                Upsert,
                received_at,
                10_000,
            )
            .unwrap();
    }
    assert_eq!(times(&storage), ["081510", "081530"]);
    assert_eq!(storage.load_band_mode_stats(1).unwrap()[0].count, 2);
    let tasks = storage.claim_due_outbox("site", 22_000, 10).unwrap();
    assert_eq!(tasks.len(), 2);
    assert_ne!(tasks[0].qso_id, tasks[1].qso_id);
    assert_eq!(
        (tasks[0].time_on_utc.as_str(), tasks[1].time_on_utc.as_str()),
        ("081510", "081530")
    );
}

#[test]
fn realtime_replay_matches_the_second_imported_contact_across_sources() {
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .upsert_plugin_config("site", "1", true, true, 1)
        .unwrap();
    let mut first = contact("081510");
    let mut second = contact("081530");
    first.source_app = "adif_import".into();
    second.source_app = "adif_import".into();
    assert_eq!(
        storage
            .import_qsos_batch(&[first, second], false, 2)
            .unwrap()
            .inserted,
        2
    );
    let before = storage.query_qsos_page("", 0, 10).unwrap();
    let replay = storage
        .ingest_qso_with_frame_dedup("b", "radio", &contact("081530"), Upsert, 3, 10_000)
        .unwrap();
    assert_eq!(replay, Some((before.items[0].id, 0)));
    assert_eq!(times(&storage), ["081510", "081530"]);
    assert_eq!(storage.load_band_mode_stats(1).unwrap()[0].count, 2);
    assert!(storage.claim_due_outbox("site", 4, 10).unwrap().is_empty());
}

#[test]
fn delete_matches_the_second_contact_and_uses_its_remote_reference() {
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .upsert_plugin_config("site", "1", true, true, 1)
        .unwrap();
    let second = contact("081530");
    storage
        .import_qsos_batch(&[contact("081510"), second.clone()], true, 2)
        .unwrap();
    let tasks = storage.claim_due_outbox("site", 3, 10).unwrap();
    for task in &tasks {
        storage
            .mark_outbox_synced(task.id, task.target_revision, Some(&task.time_on_utc), 4)
            .unwrap();
    }
    storage
        .ingest_qso_with_frame_dedup("del", "radio", &second, Delete, 5, 10_000)
        .unwrap();
    assert_eq!(times(&storage), ["081510"]);
    assert_eq!(storage.load_band_mode_stats(1).unwrap()[0].count, 1);
    let deletions = storage.claim_due_outbox("site", 6, 10).unwrap();
    assert_eq!(deletions.len(), 1);
    assert_eq!(deletions[0].event_type, Delete);
    assert_eq!(deletions[0].qso_id, tasks[1].qso_id);
    assert_eq!(deletions[0].remote_ref_id.as_deref(), Some("081530"));
}

#[test]
fn same_second_is_ambiguous_without_a_source_id() {
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .upsert_plugin_config("site", "1", true, true, 1)
        .unwrap();
    let anonymous = contact("081500");
    let mut first = anonymous.clone();
    first.time_on_utc = "0815".into();
    first.source_uid = Some("first".into());
    let mut second = anonymous.clone();
    second.source_uid = Some("second".into());
    assert_eq!(
        storage
            .import_qsos_batch(&[first, second.clone()], false, 1)
            .unwrap()
            .inserted,
        2
    );
    for event in [Upsert, Delete] {
        assert!(matches!(
            storage.ingest_qso_with_frame_dedup("ambiguous", "radio", &anonymous, event, 2, 10_000),
            Err(StorageError::AmbiguousQso)
        ));
    }
    let report = storage.import_qsos_batch(&[anonymous], true, 3).unwrap();
    assert_eq!(report.conflicts, 1);
    assert_eq!(times(&storage), ["0815", "081500"]);
    assert!(storage.claim_due_outbox("site", 4, 10).unwrap().is_empty());
    storage.upsert_qso_and_enqueue(&second, Delete, 5).unwrap();
    assert_eq!(times(&storage), ["0815"]);
}

#[test]
fn minute_only_matches_zero_seconds_but_not_another_second() {
    let mut storage = Storage::open_in_memory().unwrap();
    let mut original = contact("081500");
    original.time_on_utc = "0815".into();
    storage.upsert_qso(&original, 1).unwrap();
    storage
        .upsert_qso_and_enqueue(&contact("081500"), Upsert, 2)
        .unwrap();
    storage
        .upsert_qso_and_enqueue(&contact("081530"), Delete, 3)
        .unwrap();
    assert_eq!(times(&storage), ["0815"]);
}

#[test]
fn blank_source_ids_fall_back_to_contact_identity() {
    let mut storage = Storage::open_in_memory().unwrap();
    for (index, (call, time, id)) in [
        ("JA1ABC", "081510", "<APP_N1MM_ID:0>"),
        ("JA1XYZ", "091530", "<APP_N1MM_ID:1> "),
        ("JA1ABC", "081530", "<APP_N1MM_ID:2>  "),
    ]
    .into_iter()
    .enumerate()
    {
        let record = contact_with_fields(call, time, id);
        assert!(record.source_uid.is_none());
        storage
            .ingest_qso_with_frame_dedup(
                &index.to_string(),
                "radio",
                &record,
                Upsert,
                index as i64,
                10_000,
            )
            .unwrap();
    }
    assert_eq!(times(&storage), ["081510", "081530", "091530"]);
}

#[test]
fn sparse_replay_preserves_fields_and_only_adds_new_information() {
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .upsert_plugin_config("site", "1", true, true, 1)
        .unwrap();
    let mut original = contact_with_fields("JA1ABC", "081510", "<COMMENT:5>notes<SAT_NAME:4>AO-7");
    original.source_app = "adif_import".into();
    storage.import_qsos_batch(&[original], true, 2).unwrap();
    let first = storage.claim_due_outbox("site", 3, 1).unwrap().remove(0);
    storage
        .mark_outbox_synced(first.id, first.target_revision, None, 4)
        .unwrap();

    let sparse = contact("081510");
    assert_eq!(
        storage.upsert_qso_and_enqueue(&sparse, Upsert, 5).unwrap(),
        (first.qso_id, 0)
    );
    assert!(storage.claim_due_outbox("site", 6, 1).unwrap().is_empty());
    let supplement = contact_with_fields("JA1ABC", "081510", "<COMMENT:0><PROP_MODE:3>SAT");
    storage
        .upsert_qso_and_enqueue(&supplement, Upsert, 7)
        .unwrap();
    let updated = storage.claim_due_outbox("site", 8, 1).unwrap().remove(0);
    assert_eq!(updated.target_revision, first.target_revision + 1);
    assert_eq!(updated.comment.as_deref(), Some("notes"));
    let extra: serde_json::Value =
        serde_json::from_str(updated.extra_adif_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        extra,
        serde_json::json!({"PROP_MODE":"SAT", "SAT_NAME":"AO-7"})
    );
    storage
        .mark_outbox_synced(updated.id, updated.target_revision, None, 9)
        .unwrap();
    assert_eq!(
        storage
            .upsert_qso_and_enqueue(&supplement, Upsert, 10)
            .unwrap()
            .1,
        0
    );

    for fields in ["<COMMENT:5>wrong", "<SAT_NAME:4>AO-8"] {
        let conflict = contact_with_fields("JA1ABC", "081510", fields);
        assert!(matches!(
            storage.upsert_qso_and_enqueue(&conflict, Upsert, 11),
            Err(StorageError::ConflictingQso)
        ));
    }
    assert!(storage.claim_due_outbox("site", 12, 1).unwrap().is_empty());
    let detail = storage.load_qso_detail(first.qso_id).unwrap().unwrap();
    assert_eq!(detail.comment.as_deref(), Some("notes"));
}

#[test]
fn trusted_id_can_edit_present_fields_without_removing_omitted_fields() {
    let mut storage = Storage::open_in_memory().unwrap();
    let original = contact_with_fields(
        "JA1ABC",
        "081510",
        "<APP_N1MM_ID:3>one<COMMENT:5>notes<GRIDSQUARE:4>PM95<SAT_NAME:4>AO-7",
    );
    let id = storage.upsert_qso(&original, 1).unwrap();
    let edit = contact_with_fields(
        "JA1XYZ",
        "091530",
        "<APP_N1MM_ID:3>one<COMMENT:6>edited<PROP_MODE:3>SAT",
    );
    assert_eq!(storage.upsert_qso(&edit, 2).unwrap(), id);
    let detail = storage.load_qso_detail(id).unwrap().unwrap();
    assert_eq!(detail.callsign, "JA1XYZ");
    assert_eq!(detail.comment.as_deref(), Some("edited"));
    assert_eq!(detail.gridsquare.as_deref(), Some("PM95"));
    let mut clear = edit;
    clear.comment = Some(String::new());
    assert_eq!(storage.upsert_qso(&clear, 3).unwrap(), id);
    assert_eq!(
        storage
            .load_qso_detail(id)
            .unwrap()
            .unwrap()
            .comment
            .as_deref(),
        Some("")
    );
}

#[test]
fn n1mm_and_adif_share_the_exported_n1mm_identifier() {
    use ham_ingest::{IngestPacket, n1mm::parse_n1mm_xml, parse_adif_record};

    let xml = "<contactinfo><ID>one</ID><call>JA1ABC</call><timestamp>2026-12-18 08:15:10</timestamp><band>20</band><mode>CW</mode></contactinfo>";
    let IngestPacket::Qso { record: native, .. } = parse_n1mm_xml(xml).unwrap() else {
        panic!("expected native QSO");
    };
    let adif = parse_adif_record("<CALL:6>JA1ABC<QSO_DATE:8>20261218<TIME_ON:6>081510<BAND:3>20M<MODE:2>CW<APP_N1MM_ID:3>one<EOR>", "adif_import").unwrap();
    for import_first in [false, true] {
        let mut storage = Storage::open_in_memory().unwrap();
        if import_first {
            assert_eq!(
                storage
                    .import_qsos_batch(std::slice::from_ref(&adif), false, 1)
                    .unwrap()
                    .inserted,
                1
            );
        } else {
            storage.upsert_qso(&native, 1).unwrap();
        }
        let row_id = storage.query_qsos_page("", 0, 1).unwrap().items[0].id;
        assert_eq!(
            storage
                .import_qsos_batch(std::slice::from_ref(&adif), false, 2)
                .unwrap()
                .unchanged,
            1
        );
        let mut edit = (*native).clone();
        edit.time_on_utc = "081545".into();
        assert_eq!(storage.upsert_qso(&edit, 3).unwrap(), row_id);
        assert_eq!(times(&storage), ["081545"]);
        storage.upsert_qso_and_enqueue(&edit, Delete, 4).unwrap();
        assert_eq!(storage.count_active_qsos().unwrap(), 0);
    }
}
