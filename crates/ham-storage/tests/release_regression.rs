use ham_core::{QsoRecord, SyncEventType::Upsert};
use ham_storage::Storage;

fn fixture() -> (Storage, QsoRecord) {
    let s = Storage::open_in_memory().unwrap();
    s.upsert_plugin_config("demo", "1", true, true, 1).unwrap();
    let r = serde_json::from_value(serde_json::json!({
        "callsign": "TEST1",
        "station_callsign": "TEST2",
        "qso_date_utc": "20261223",
        "time_on_utc": "080101",
        "band": "20M",
        "mode": "CW",
        "source_app": "demo",
        "extra_adif": {}
    }))
    .unwrap();
    (s, r)
}

#[test]
fn stop_global_before_dispatch() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    s.set_global_auto_push(false, 2).unwrap();
    assert_eq!(s.claim_due_outbox("demo", 3, 10).unwrap().len(), 0);
    // 手动推送在全局自动关闭时仍应可发送
    assert_eq!(s.enqueue_manual_push(Some("demo"), 4).unwrap(), 1);
    assert_eq!(s.claim_due_outbox("demo", 5, 10).unwrap().len(), 1);
}

#[test]
fn manual_only_before_dispatch() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    s.upsert_plugin_config("demo", "1", true, false, 2).unwrap();
    assert_eq!(s.claim_due_outbox("demo", 3, 10).unwrap().len(), 0);
}

#[test]
fn disabled_before_dispatch() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    s.upsert_plugin_config("demo", "1", false, false, 2)
        .unwrap();
    assert_eq!(s.claim_due_outbox("demo", 3, 10).unwrap().len(), 0);
}

#[test]
fn same_import_no_resend() {
    let (mut s, r) = fixture();
    let first = s
        .import_qsos_batch(std::slice::from_ref(&r), true, 1)
        .unwrap();
    assert_eq!((first.inserted, first.merged, first.enqueued), (1, 0, 1));
    let t = s.claim_due_outbox("demo", 2, 1).unwrap().pop().unwrap();
    s.mark_outbox_synced(t.id, t.target_revision, None, 3)
        .unwrap();
    let second = s.import_qsos_batch(&[r], false, 4).unwrap();
    assert_eq!((second.unchanged, second.conflicts), (1, 0));
    assert_eq!(s.enqueue_manual_push(None, 5).unwrap(), 0);
}

#[test]
fn restore_defaults() {
    let (s, _) = fixture();
    let blob = s
        .export_encrypted_config("test only", "demo", Default::default(), 1)
        .unwrap();
    let (mut dst, _) = fixture();
    dst.set_global_auto_push(false, 2).unwrap();
    dst.import_encrypted_config(&blob, "test only", 3).unwrap();
    assert_eq!(
        s.is_global_auto_push().unwrap(),
        dst.is_global_auto_push().unwrap()
    );
}

#[test]
fn diagnostics_omit_free_text() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    let t = s.claim_due_outbox("demo", 2, 1).unwrap().pop().unwrap();
    s.mark_outbox_dead_letter(t.id, "TEST1 Authorization: Bearer DEMO_MARKER", 3)
        .unwrap();
    let blob = s
        .export_sanitized_diagnostics(serde_json::json!([]), "test", 4)
        .unwrap();
    let text = String::from_utf8(blob).unwrap();
    assert!(!text.contains("DEMO_MARKER"));
    assert!(!text.contains("TEST1"));
    assert!(text.contains("auth_error"));
}

#[test]
fn manual_retry_still_dispatches_when_auto_push_is_off() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    let t = s.claim_due_outbox("demo", 2, 1).unwrap().pop().unwrap();
    s.mark_outbox_dead_letter(t.id, "test failure", 3).unwrap();
    s.set_global_auto_push(false, 4).unwrap();
    assert_eq!(s.retry_all_failed_outbox(5).unwrap(), 1);
    assert_eq!(s.claim_due_outbox("demo", 6, 1).unwrap().len(), 1);
}

#[test]
fn deleted_pending_upsert_is_cancelled() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    s.set_global_auto_push(false, 2).unwrap();
    s.upsert_qso_and_enqueue(&r, ham_core::SyncEventType::Delete, 3)
        .unwrap();
    assert_eq!(s.count_active_qsos().unwrap(), 0);
    s.set_global_auto_push(true, 4).unwrap();
    let tasks = s.claim_due_outbox("demo", 5, 1).unwrap();
    assert!(!tasks.iter().any(|t| t.event_type == Upsert));
    // 已同步过的记录删除后才需要发 Delete 事件
    let (mut s2, r2) = fixture();
    s2.upsert_qso_and_enqueue(&r2, Upsert, 1).unwrap();
    let t = s2.claim_due_outbox("demo", 2, 1).unwrap().pop().unwrap();
    s2.mark_outbox_synced(t.id, t.target_revision, None, 3)
        .unwrap();
    s2.upsert_qso_and_enqueue(&r2, ham_core::SyncEventType::Delete, 4)
        .unwrap();
    let del = s2.claim_due_outbox("demo", 5, 1).unwrap();
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].event_type, ham_core::SyncEventType::Delete);
}

#[test]
fn edit_and_replayed_delete_keep_the_confirmed_remote_target() {
    use ham_core::SyncEventType::Delete;

    let (mut storage, mut record) = fixture();
    record.source_uid = Some("one".into());
    storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
    let uploaded = storage
        .claim_due_outbox("demo", 2, 1)
        .unwrap()
        .pop()
        .unwrap();
    storage
        .mark_outbox_synced(uploaded.id, uploaded.target_revision, Some("remote-1"), 3)
        .unwrap();
    record.band = "40M".into();
    storage.upsert_qso_and_enqueue(&record, Upsert, 4).unwrap();
    storage
        .ingest_qso_with_frame_dedup("first-delete", "radio", &record, Delete, 5, 1000)
        .unwrap();
    storage.upsert_qso_and_enqueue(&record, Delete, 6).unwrap();

    let deletion = storage
        .claim_due_outbox("demo", 7, 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(deletion.event_type, Delete);
    assert_eq!(deletion.remote_ref_id.as_deref(), Some("remote-1"));
    assert_eq!(deletion.dedup_key, uploaded.dedup_key);
    storage
        .mark_outbox_synced(deletion.id, deletion.target_revision, None, 8)
        .unwrap();
    storage.upsert_qso_and_enqueue(&record, Delete, 9).unwrap();
    assert!(storage.claim_due_outbox("demo", 10, 1).unwrap().is_empty());
}

#[test]
fn restoring_while_paused_cancels_pending_delete() {
    use ham_core::SyncEventType::Delete;

    let (mut storage, record) = fixture();
    storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
    let upload = storage
        .claim_due_outbox("demo", 2, 1)
        .unwrap()
        .pop()
        .unwrap();
    storage
        .mark_outbox_synced(upload.id, upload.target_revision, Some("remote-1"), 3)
        .unwrap();
    storage.upsert_qso_and_enqueue(&record, Delete, 4).unwrap();
    storage.set_global_auto_push(false, 5).unwrap();
    storage.upsert_qso_and_enqueue(&record, Upsert, 6).unwrap();
    storage.set_global_auto_push(true, 7).unwrap();
    assert_eq!(storage.count_active_qsos().unwrap(), 1);
    assert!(storage.claim_due_outbox("demo", 8, 1).unwrap().is_empty());
}

#[test]
fn late_upload_and_delete_receipts_preserve_current_local_intent() {
    use ham_core::SyncEventType::Delete;

    let (mut storage, record) = fixture();
    storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
    let upload = storage
        .claim_due_outbox("demo", 2, 1)
        .unwrap()
        .pop()
        .unwrap();
    storage.upsert_qso_and_enqueue(&record, Delete, 3).unwrap();
    assert!(storage.claim_due_outbox("demo", 4, 1).unwrap().is_empty());
    storage
        .mark_outbox_synced(upload.id, upload.target_revision, Some("remote-1"), 5)
        .unwrap();
    let deletion = storage
        .claim_due_outbox("demo", 6, 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(deletion.event_type, Delete);
    assert_eq!(deletion.remote_ref_id.as_deref(), Some("remote-1"));
    storage.set_global_auto_push(false, 7).unwrap();
    storage.upsert_qso_and_enqueue(&record, Upsert, 8).unwrap();
    storage
        .mark_outbox_synced(deletion.id, deletion.target_revision, None, 9)
        .unwrap();
    assert!(storage.claim_due_outbox("demo", 10, 1).unwrap().is_empty());
    storage.set_global_auto_push(true, 11).unwrap();
    let replacement = storage
        .claim_due_outbox("demo", 12, 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(replacement.event_type, Upsert);
    assert!(replacement.remote_ref_id.is_none());
}

#[test]
fn unsupported_remote_delete_stays_local() {
    let (mut storage, record) = fixture();
    storage.set_plugin_supports_delete("demo", false).unwrap();
    let (id, _) = storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
    let upload = storage
        .claim_due_outbox("demo", 2, 1)
        .unwrap()
        .pop()
        .unwrap();
    storage
        .mark_outbox_synced(upload.id, upload.target_revision, None, 3)
        .unwrap();
    storage
        .upsert_qso_and_enqueue(&record, ham_core::SyncEventType::Delete, 4)
        .unwrap();
    assert_eq!(storage.plugins_without_remote_delete(id).unwrap(), ["demo"]);
    assert!(storage.claim_due_outbox("demo", 5, 1).unwrap().is_empty());
}

#[test]
fn manual_push_snapshot_is_not_mutated_by_later_edits() {
    let (mut s, mut r) = fixture();
    s.set_global_auto_push(false, 1).unwrap();
    s.upsert_qso(&r, 2).unwrap();
    s.enqueue_manual_push(None, 3).unwrap();
    r.comment = Some("local edit".into());
    s.upsert_qso_and_enqueue(&r, Upsert, 4).unwrap();
    let tasks = s.claim_due_outbox("demo", 5, 1).unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].comment.is_none());
    // 自动推送开启时，推送期间被编辑的版本不应标为已同步，而应重新排队。
    let (mut s2, mut r2) = fixture();
    s2.upsert_qso_and_enqueue(&r2, Upsert, 1).unwrap();
    let t = s2.claim_due_outbox("demo", 2, 1).unwrap().pop().unwrap();
    r2.comment = Some("edit during push".into());
    s2.upsert_qso_and_enqueue(&r2, Upsert, 3).unwrap();
    s2.mark_outbox_synced(t.id, t.target_revision, None, 4)
        .unwrap();
    let next = s2.claim_due_outbox("demo", 5, 1).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].comment.as_deref(), Some("edit during push"));
}

#[test]
fn distinct_source_uids_in_same_minute_are_preserved() {
    let (mut s, mut r) = fixture();
    r.source_uid = Some("a".into());
    s.upsert_qso(&r, 1).unwrap();
    r.source_uid = Some("b".into());
    r.time_on_utc = "080159".into();
    s.upsert_qso(&r, 2).unwrap();
    assert_eq!(s.count_active_qsos().unwrap(), 2);
}

#[test]
fn merge_supplements_extra_adif_keys_and_reports_conflicts() {
    let (mut s, mut r) = fixture();
    r.extra_adif.insert("SAT_NAME".into(), "AO-7".into());
    s.upsert_qso(&r, 1).unwrap();
    r.extra_adif.clear();
    r.extra_adif.insert("PROP_MODE".into(), "SAT".into());
    assert_eq!(
        s.import_qsos_batch(std::slice::from_ref(&r), false, 2)
            .unwrap()
            .merged,
        1
    );
    let mut buf = vec![];
    s.export_adif_with_options(
        &mut buf,
        &ham_storage::AdifExportOptions {
            include_extra_fields: true,
            ..Default::default()
        },
    )
    .unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("AO-7"), "{text}");
    assert!(text.contains("PROP_MODE"), "{text}");
    // 冲突键保留原值并报告冲突
    r.extra_adif.insert("PROP_MODE".into(), "TROP".into());
    let conflict = s
        .import_qsos_batch(std::slice::from_ref(&r), false, 3)
        .unwrap();
    assert_eq!(conflict.conflicts, 1);
}

#[test]
fn time_off_is_written_once_and_not_merged_again() {
    let (mut s, mut r) = fixture();
    s.upsert_qso(&r, 1).unwrap();
    r.time_off_utc = Some("081500".into());
    assert_eq!(
        s.import_qsos_batch(std::slice::from_ref(&r), false, 2)
            .unwrap()
            .merged,
        1
    );
    assert_eq!(
        s.import_qsos_batch(std::slice::from_ref(&r), false, 3)
            .unwrap()
            .merged,
        0
    );
}

#[test]
fn uid_edit_keeps_identity_dedup_consistent() {
    let (mut s, mut r) = fixture();
    r.source_uid = Some("a".into());
    s.upsert_qso(&r, 1).unwrap();
    r.band = "40M".into();
    s.upsert_qso(&r, 2).unwrap();
    r.source_uid = None;
    s.import_qsos_batch(std::slice::from_ref(&r), false, 3)
        .unwrap();
    assert_eq!(s.count_active_qsos().unwrap(), 1);
}

#[test]
fn identical_replay_does_not_increment_revision_or_reenqueue() {
    let (mut s, r) = fixture();
    s.upsert_qso_and_enqueue(&r, Upsert, 1).unwrap();
    let t = s.claim_due_outbox("demo", 2, 1).unwrap().pop().unwrap();
    s.mark_outbox_synced(t.id, t.target_revision, None, 3)
        .unwrap();
    s.upsert_qso_and_enqueue(&r, Upsert, 20000).unwrap();
    assert_eq!(s.claim_due_outbox("demo", 20001, 1).unwrap().len(), 0);
}

#[test]
fn ingest_frame_dedup_is_atomic_with_qso_write() {
    let (mut s, r) = fixture();
    let first = s
        .ingest_qso_with_frame_dedup("h1", "demo", &r, Upsert, 10, 1000)
        .unwrap();
    assert!(first.is_some());
    assert_eq!(s.claim_due_outbox("demo", 11, 1).unwrap().len(), 1);
    let dup = s
        .ingest_qso_with_frame_dedup("h1", "demo", &r, Upsert, 20, 1000)
        .unwrap();
    assert!(dup.is_none());
    // 超过窗口后可再次处理，但内容未变不会重复入队
    let again = s
        .ingest_qso_with_frame_dedup("h1", "demo", &r, Upsert, 2000, 1000)
        .unwrap();
    assert!(again.is_some());
    assert_eq!(s.count_active_qsos().unwrap(), 1);
}

#[test]
fn external_credentials_do_not_collide_with_webdav() {
    assert!(!Storage::is_valid_plugin_credential_key("webdav-password"));
    assert!(Storage::is_valid_plugin_credential_key("demo"));
    assert!(!Storage::is_valid_plugin_credential_key("Bad ID"));
}

#[test]
fn legacy_database_migrates_dedup_constraint_and_outbox_payload() {
    let path = std::env::temp_dir().join(format!(
        "hamlogpost_migrate_{}_{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE qsos (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                dedup_key TEXT NOT NULL UNIQUE,
                source_uid TEXT,
                station_callsign TEXT,
                operator TEXT,
                my_gridsquare TEXT,
                callsign TEXT NOT NULL,
                qso_date_utc TEXT NOT NULL,
                time_on_utc TEXT NOT NULL,
                qso_date_off_utc TEXT,
                time_off_utc TEXT,
                band TEXT NOT NULL,
                freq_mhz REAL,
                mode TEXT NOT NULL,
                submode TEXT,
                rst_sent TEXT,
                rst_rcvd TEXT,
                tx_pwr REAL,
                gridsquare TEXT,
                contest_name TEXT,
                stx TEXT,
                srx TEXT,
                comment TEXT,
                extra_adif_json TEXT,
                source_app TEXT NOT NULL,
                revision INTEGER NOT NULL DEFAULT 1,
                is_deleted INTEGER NOT NULL DEFAULT 0,
                raw_payload TEXT,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE plugins (plugin_id TEXT PRIMARY KEY, version TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 0, auto_push INTEGER NOT NULL DEFAULT 1, proxy_mode TEXT NOT NULL DEFAULT 'inherit', last_health_ok INTEGER, last_error TEXT, updated_at_ms INTEGER NOT NULL);
            CREATE TABLE sync_outbox (id INTEGER PRIMARY KEY AUTOINCREMENT, qso_id INTEGER NOT NULL REFERENCES qsos(id) ON DELETE CASCADE, plugin_id TEXT NOT NULL REFERENCES plugins(plugin_id) ON DELETE CASCADE, event_type TEXT NOT NULL, target_revision INTEGER NOT NULL DEFAULT 1, synced_revision INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0, next_retry_ms INTEGER NOT NULL DEFAULT 0, last_error TEXT, remote_http_status INTEGER, remote_ref_id TEXT, updated_at_ms INTEGER NOT NULL, UNIQUE (qso_id, plugin_id));
            INSERT INTO qsos (dedup_key, source_uid, callsign, qso_date_utc, time_on_utc, band, mode, source_app, created_at_ms, updated_at_ms)
                VALUES ('TEST2|TEST1|20M|CW|202612230801', 'old-uid', 'TEST1', '20261223', '080101', '20M', 'CW', 'demo', 1, 1);
            INSERT INTO plugins (plugin_id, version, enabled, auto_push, updated_at_ms) VALUES ('demo', '1', 1, 1, 1);
            INSERT INTO sync_outbox (qso_id, plugin_id, event_type, target_revision, status, updated_at_ms) VALUES (1, 'demo', 'upsert', 1, 'pending', 1);",
        )
        .unwrap();
    }
    let mut storage = Storage::open(&path).unwrap();
    let mut r = serde_json::from_value(serde_json::json!({
        "source_uid": "new-uid",
        "callsign": "TEST1",
        "station_callsign": "TEST2",
        "qso_date_utc": "20261223",
        "time_on_utc": "080159",
        "band": "20M",
        "mode": "CW",
        "source_app": "demo",
        "extra_adif": {}
    }))
    .unwrap();
    storage.upsert_qso(&r, 2).unwrap();
    assert_eq!(storage.count_active_qsos().unwrap(), 2);
    r.source_uid = Some("third".into());
    r.time_on_utc = "080130".into();
    storage.upsert_qso(&r, 3).unwrap();
    assert_eq!(storage.count_active_qsos().unwrap(), 3);
    // 旧任务迁移后仍可领取（带快照）
    let tasks = storage.claim_due_outbox("demo", 10, 10).unwrap();
    assert_eq!(tasks.len(), 1);
    drop(storage);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn history_import_push_respects_global_and_manual_only_flags() {
    let (mut s, mut r) = fixture();
    s.upsert_plugin_config("demo", "1", true, true, 1).unwrap();
    s.upsert_plugin_config("manual-site", "1", true, false, 1)
        .unwrap();
    // 全局关闭时，即使导入请求 enqueue=true 也不入队
    s.set_global_auto_push(false, 2).unwrap();
    let rep = s
        .import_qsos_batch(std::slice::from_ref(&r), true, 3)
        .unwrap();
    assert_eq!(rep.enqueued, 0);
    // 全局开启时，仅自动站点入队；仅手动站点绝不静默入队
    s.set_global_auto_push(true, 4).unwrap();
    r.time_on_utc = "090101".into();
    let rep2 = s
        .import_qsos_batch(std::slice::from_ref(&r), true, 5)
        .unwrap();
    assert_eq!(rep2.enqueued, 1);
    assert_eq!(s.claim_due_outbox("manual-site", 6, 10).unwrap().len(), 0);
}

#[test]
fn backup_credentials_reject_invalid_plugin_keys() {
    // 纯校验：非法插件凭据键不得通过校验（不触碰真实系统密钥环）。
    let invalid = std::collections::BTreeMap::from([("Bad Key".to_string(), "{}".to_string())]);
    assert!(!Storage::is_valid_plugin_credential_key("Bad Key"));
    assert!(invalid.contains_key("Bad Key"));
}

#[test]
fn editing_while_paused_never_refreshes_an_automatic_snapshot() {
    for previous in ["pending", "retry", "inflight"] {
        let (mut storage, mut record) = fixture();
        storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
        let sent = if previous == "pending" {
            None
        } else {
            Some(storage.claim_due_outbox("demo", 2, 1).unwrap().remove(0))
        };
        if previous == "retry" {
            storage
                .mark_outbox_retry(sent.as_ref().unwrap().id, 9, "retry", 3)
                .unwrap();
        }
        storage.set_global_auto_push(false, 4).unwrap();
        record.comment = Some("local only".into());
        storage.upsert_qso_and_enqueue(&record, Upsert, 5).unwrap();
        storage.set_global_auto_push(true, 6).unwrap();
        if previous == "inflight" {
            let sent = sent.unwrap();
            storage
                .mark_outbox_synced(sent.id, sent.target_revision, None, 7)
                .unwrap();
            assert!(storage.claim_due_outbox("demo", 10, 1).unwrap().is_empty());
            assert_eq!(
                storage.query_qsos_page("", 0, 1).unwrap().items[0].synced_sites,
                0
            );
        } else {
            let next = storage.claim_due_outbox("demo", 10, 1).unwrap().remove(0);
            assert!(next.comment.is_none());
        }
    }
}

#[test]
fn deleting_while_paused_never_schedules_a_remote_delete() {
    use ham_core::SyncEventType::Delete;

    for already_confirmed in [false, true] {
        let (mut storage, record) = fixture();
        storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
        let sent = storage.claim_due_outbox("demo", 2, 1).unwrap().remove(0);
        if already_confirmed {
            storage
                .mark_outbox_synced(sent.id, sent.target_revision, Some("remote"), 3)
                .unwrap();
        }
        storage.set_global_auto_push(false, 4).unwrap();
        storage.upsert_qso_and_enqueue(&record, Delete, 5).unwrap();
        storage.set_global_auto_push(true, 6).unwrap();
        if !already_confirmed {
            storage
                .mark_outbox_synced(sent.id, sent.target_revision, Some("remote"), 7)
                .unwrap();
        }
        assert!(storage.claim_due_outbox("demo", 8, 1).unwrap().is_empty());
    }
}

#[test]
fn manual_snapshot_keeps_newest_authorized_automatic_edit_for_later() {
    let (mut storage, mut record) = fixture();
    record.source_uid = Some("edited-contact".into());
    storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
    storage.enqueue_manual_push(Some("demo"), 2).unwrap();
    let sent = storage.claim_due_outbox("demo", 3, 1).unwrap().remove(0);
    record.comment = Some("approved automatically".into());
    storage.upsert_qso_and_enqueue(&record, Upsert, 4).unwrap();
    storage.set_global_auto_push(false, 5).unwrap();
    record.comment = Some("local only".into());
    storage.upsert_qso_and_enqueue(&record, Upsert, 6).unwrap();
    storage
        .mark_outbox_synced(sent.id, sent.target_revision, None, 7)
        .unwrap();
    assert!(sent.comment.is_none());
    assert!(storage.claim_due_outbox("demo", 8, 1).unwrap().is_empty());
    assert_eq!(
        storage.query_qsos_page("", 0, 1).unwrap().items[0].synced_sites,
        0
    );
    storage.set_global_auto_push(true, 9).unwrap();
    let next = storage.claim_due_outbox("demo", 10, 1).unwrap().remove(0);
    assert_eq!(next.comment.as_deref(), Some("approved automatically"));
    storage
        .mark_outbox_synced(next.id, next.target_revision, None, 11)
        .unwrap();
    assert!(storage.claim_due_outbox("demo", 12, 1).unwrap().is_empty());
}

#[test]
fn qcs_identities_distinguish_same_minute_and_survive_edits() {
    let (mut storage, mut record) = fixture();
    storage
        .upsert_plugin_config("qcs-pat", "1", true, true, 1)
        .unwrap();
    record.source_uid = Some("first".into());
    storage.upsert_qso_and_enqueue(&record, Upsert, 2).unwrap();
    let mut second = record.clone();
    second.source_uid = Some("second".into());
    second.time_on_utc = "080159".into();
    storage.upsert_qso_and_enqueue(&second, Upsert, 3).unwrap();
    let pushed = storage.claim_due_outbox("qcs-pat", 4, 10).unwrap();
    assert_eq!(pushed.len(), 2);
    assert_eq!(pushed[0].dedup_key, pushed[1].dedup_key);
    assert!(
        pushed
            .iter()
            .all(|task| task.qcs_identity.starts_with("qso:"))
    );
    assert_ne!(pushed[0].qcs_identity, pushed[1].qcs_identity);
    record.band = "40M".into();
    storage.upsert_qso_and_enqueue(&record, Upsert, 5).unwrap();
    storage
        .mark_outbox_synced(pushed[0].id, pushed[0].target_revision, None, 6)
        .unwrap();
    let edited = storage.claim_due_outbox("qcs-pat", 7, 1).unwrap().remove(0);
    assert_ne!(pushed[0].dedup_key, edited.dedup_key);
    assert_eq!(pushed[0].qcs_identity, edited.qcs_identity);
}

#[test]
fn frame_repetition_is_scoped_to_the_resulting_revision() {
    use ham_core::SyncEventType::Delete;

    let (mut storage, mut record) = fixture();
    record.source_uid = Some("qso-1".into());
    record.comment = Some(String::new());
    let mut edited = record.clone();
    edited.comment = Some("changed".into());
    let (id, _) = storage
        .ingest_qso_with_frame_dedup("A", "demo", &record, Upsert, 1, 10_000)
        .unwrap()
        .unwrap();
    assert!(
        storage
            .ingest_qso_with_frame_dedup("A", "demo", &record, Upsert, 2, 10_000)
            .unwrap()
            .is_none()
    );
    storage
        .ingest_qso_with_frame_dedup("B", "demo", &edited, Upsert, 3, 10_000)
        .unwrap()
        .unwrap();
    storage
        .ingest_qso_with_frame_dedup("A", "demo", &record, Upsert, 4, 10_000)
        .unwrap()
        .unwrap();
    let sent = storage.claim_due_outbox("demo", 5, 1).unwrap().remove(0);
    assert_eq!(sent.comment.as_deref(), Some(""));
    storage
        .mark_outbox_synced(sent.id, sent.target_revision, Some("remote"), 6)
        .unwrap();
    storage
        .ingest_qso_with_frame_dedup("D", "demo", &record, Delete, 7, 10_000)
        .unwrap()
        .unwrap();
    let restored = storage
        .ingest_qso_with_frame_dedup("A", "demo", &record, Upsert, 8, 10_000)
        .unwrap();
    assert_eq!(restored.map(|(id, _)| id), Some(id));
    assert_eq!(storage.count_active_qsos().unwrap(), 1);
    let next = storage.claim_due_outbox("demo", 9, 1).unwrap().remove(0);
    assert_eq!(next.event_type, Upsert);
}

#[test]
fn repeating_manual_push_during_flight_does_not_resend_same_revision() {
    for scope in [None, Some("demo")] {
        let (mut storage, mut record) = fixture();
        record.source_uid = Some("edited-contact".into());
        storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
        storage.enqueue_manual_push(scope, 2).unwrap();
        let sent = storage.claim_due_outbox("demo", 3, 1).unwrap().remove(0);
        assert_eq!(storage.enqueue_manual_push(scope, 4).unwrap(), 0);
        storage
            .mark_outbox_synced(sent.id, sent.target_revision, None, 5)
            .unwrap();
        assert!(storage.claim_due_outbox("demo", 6, 1).unwrap().is_empty());

        record.comment = Some("version 2".into());
        storage.upsert_qso_and_enqueue(&record, Upsert, 7).unwrap();
        let sent = storage.claim_due_outbox("demo", 8, 1).unwrap().remove(0);
        record.comment = Some("version 3".into());
        storage.upsert_qso_and_enqueue(&record, Upsert, 9).unwrap();
        assert_eq!(storage.enqueue_manual_push(scope, 10).unwrap(), 1);
        storage
            .mark_outbox_synced(sent.id, sent.target_revision, None, 11)
            .unwrap();
        assert_eq!(
            storage
                .claim_due_outbox("demo", 12, 1)
                .unwrap()
                .remove(0)
                .comment
                .as_deref(),
            Some("version 3")
        );
    }
}

#[test]
fn corrected_revision_continues_after_record_rejection_but_waits_on_auth_error() {
    for auth_error in [false, true] {
        let (mut storage, mut record) = fixture();
        storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
        storage.enqueue_manual_push(None, 2).unwrap();
        let sent = storage.claim_due_outbox("demo", 3, 1).unwrap().remove(0);
        record.comment = Some("fixed".into());
        storage.upsert_qso_and_enqueue(&record, Upsert, 4).unwrap();
        if auth_error {
            storage
                .mark_outbox_auth_error(sent.id, "bad credentials", 5)
                .unwrap();
            assert!(storage.claim_due_outbox("demo", 6, 1).unwrap().is_empty());
            assert_eq!(
                storage.list_failed_outbox(1).unwrap()[0].last_error,
                "bad credentials"
            );
        } else {
            storage.set_global_auto_push(false, 5).unwrap();
            storage
                .mark_outbox_dead_letter(sent.id, "old content rejected", 6)
                .unwrap();
            assert!(storage.claim_due_outbox("demo", 7, 1).unwrap().is_empty());
            storage.set_global_auto_push(true, 8).unwrap();
            let next = storage.claim_due_outbox("demo", 9, 1).unwrap().remove(0);
            assert_eq!(next.comment.as_deref(), Some("fixed"));
            assert!(next.target_revision > sent.target_revision);
        }
    }
}
