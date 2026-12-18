pub mod backup;
pub mod outbox;
pub use backup::{
    BACKUP_SCHEMA_VERSION, ConfigBundle, EncryptedBackupEnvelope, ListenerBackupRow,
    PluginBackupRow, WebDavClient, inspect_backup_header,
};
pub use outbox::{OutboxTask, PluginRow};

use ham_core::QsoRecord;
use rusqlite::{Connection, params};
use std::io::Write;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("backup error: {0}")]
    Backup(String),
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS qsos (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key         TEXT NOT NULL UNIQUE,
    source_uid        TEXT,
    station_callsign  TEXT,
    operator          TEXT,
    my_gridsquare     TEXT,
    callsign          TEXT NOT NULL,
    qso_date_utc      TEXT NOT NULL,
    time_on_utc       TEXT NOT NULL,
    qso_date_off_utc  TEXT,
    time_off_utc      TEXT,
    band              TEXT NOT NULL,
    freq_mhz          REAL,
    mode              TEXT NOT NULL,
    submode           TEXT,
    rst_sent          TEXT,
    rst_rcvd          TEXT,
    tx_pwr            REAL,
    gridsquare        TEXT,
    contest_name      TEXT,
    stx               TEXT,
    srx               TEXT,
    comment           TEXT,
    extra_adif_json   TEXT,
    source_app        TEXT NOT NULL,
    revision          INTEGER NOT NULL DEFAULT 1,
    is_deleted        INTEGER NOT NULL DEFAULT 0,
    raw_payload       TEXT,
    created_at_ms     INTEGER NOT NULL,
    updated_at_ms     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_qsos_time ON qsos (qso_date_utc, time_on_utc);
CREATE INDEX IF NOT EXISTS idx_qsos_callsign ON qsos (callsign);
CREATE INDEX IF NOT EXISTS idx_qsos_contest ON qsos (contest_name) WHERE is_deleted = 0;
CREATE UNIQUE INDEX IF NOT EXISTS idx_qsos_source_uid ON qsos (source_app, source_uid) WHERE source_uid IS NOT NULL;

CREATE TABLE IF NOT EXISTS ingest_dedup_frames (
    payload_hash      TEXT PRIMARY KEY,
    listener_id       TEXT NOT NULL,
    seen_at_ms        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_dedup_seen_at ON ingest_dedup_frames (seen_at_ms);

CREATE TABLE IF NOT EXISTS udp_listeners (
    id                TEXT PRIMARY KEY,
    preset_id         TEXT NOT NULL,
    display_name      TEXT NOT NULL,
    bind_ip           TEXT NOT NULL DEFAULT '127.0.0.1',
    port              INTEGER NOT NULL,
    default_port      INTEGER NOT NULL,
    reuse_addr        INTEGER NOT NULL DEFAULT 0,
    decoder_mode      TEXT NOT NULL DEFAULT 'auto',
    enabled           INTEGER NOT NULL DEFAULT 1,
    updated_at_ms     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS plugins (
    plugin_id         TEXT PRIMARY KEY,
    version           TEXT NOT NULL,
    enabled           INTEGER NOT NULL DEFAULT 0,
    auto_push         INTEGER NOT NULL DEFAULT 1,
    proxy_mode        TEXT NOT NULL DEFAULT 'inherit',
    last_health_ok    INTEGER,
    last_error        TEXT,
    updated_at_ms     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_outbox (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    qso_id            INTEGER NOT NULL REFERENCES qsos(id) ON DELETE CASCADE,
    plugin_id         TEXT NOT NULL REFERENCES plugins(plugin_id) ON DELETE CASCADE,
    event_type        TEXT NOT NULL,
    target_revision   INTEGER NOT NULL DEFAULT 1,
    synced_revision   INTEGER NOT NULL DEFAULT 0,
    status            TEXT NOT NULL DEFAULT 'pending',
    attempts          INTEGER NOT NULL DEFAULT 0,
    next_retry_ms     INTEGER NOT NULL DEFAULT 0,
    last_http_status  INTEGER,
    last_error        TEXT,
    remote_ref_id     TEXT,
    updated_at_ms     INTEGER NOT NULL,
    UNIQUE (qso_id, plugin_id)
);
CREATE INDEX IF NOT EXISTS idx_outbox_dispatch ON sync_outbox (status, next_retry_ms, id);

CREATE TABLE IF NOT EXISTS stats_daily_band_mode (
    qso_date_utc      TEXT NOT NULL,
    band              TEXT NOT NULL,
    mode              TEXT NOT NULL,
    qso_count         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (qso_date_utc, band, mode)
);

CREATE TABLE IF NOT EXISTS app_settings (
    key               TEXT PRIMARY KEY,
    value_json        TEXT NOT NULL,
    updated_at_ms     INTEGER NOT NULL
);
"#;

pub struct Storage {
    conn: Connection,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StorageError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self { conn })
    }

    /// 写入或合并 QSO，并维护增量统计表
    pub fn upsert_qso(&mut self, record: &QsoRecord, now_ms: i64) -> Result<i64, StorageError> {
        let dedup_key = record.dedup_key();
        let extra_json = if record.extra_adif.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&record.extra_adif)?)
        };

        let tx = self.conn.transaction()?;
        let existing_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM qsos WHERE dedup_key = ?1",
                params![dedup_key],
                |row| row.get(0),
            )
            .ok();

        let qso_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE qsos SET
                    station_callsign = ?1, operator = ?2, my_gridsquare = ?3,
                    freq_mhz = ?4, submode = ?5, rst_sent = ?6, rst_rcvd = ?7,
                    tx_pwr = ?8, gridsquare = ?9, contest_name = ?10,
                    stx = ?11, srx = ?12, comment = ?13, extra_adif_json = ?14,
                    revision = revision + 1, is_deleted = 0, updated_at_ms = ?15
                 WHERE id = ?16",
                params![
                    record.station_callsign,
                    record.operator,
                    record.my_gridsquare,
                    record.freq_mhz,
                    record.submode,
                    record.rst_sent,
                    record.rst_rcvd,
                    record.tx_pwr,
                    record.gridsquare,
                    record.contest_name,
                    record.stx,
                    record.srx,
                    record.comment,
                    extra_json,
                    now_ms,
                    id,
                ],
            )?;
            id
        } else {
            tx.execute(
                "INSERT INTO qsos (
                    dedup_key, source_uid, station_callsign, operator, my_gridsquare,
                    callsign, qso_date_utc, time_on_utc, qso_date_off_utc, time_off_utc,
                    band, freq_mhz, mode, submode, rst_sent, rst_rcvd, tx_pwr,
                    gridsquare, contest_name, stx, srx, comment, extra_adif_json,
                    source_app, raw_payload, created_at_ms, updated_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9, ?10,
                    ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                    ?18, ?19, ?20, ?21, ?22, ?23,
                    ?24, ?25, ?26, ?26
                 )",
                params![
                    dedup_key,
                    record.source_uid,
                    record.station_callsign,
                    record.operator,
                    record.my_gridsquare,
                    record.callsign,
                    record.qso_date_utc,
                    record.time_on_utc,
                    record.qso_date_off_utc,
                    record.time_off_utc,
                    record.band,
                    record.freq_mhz,
                    record.mode,
                    record.submode,
                    record.rst_sent,
                    record.rst_rcvd,
                    record.tx_pwr,
                    record.gridsquare,
                    record.contest_name,
                    record.stx,
                    record.srx,
                    record.comment,
                    extra_json,
                    record.source_app,
                    record.raw_payload,
                    now_ms,
                ],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO stats_daily_band_mode (qso_date_utc, band, mode, qso_count)
                 VALUES (?1, ?2, ?3, 1)
                 ON CONFLICT(qso_date_utc, band, mode)
                 DO UPDATE SET qso_count = qso_count + 1",
                params![record.qso_date_utc, record.band, record.mode],
            )?;
            id
        };

        tx.commit()?;
        Ok(qso_id)
    }

    /// 启动自愈：将异常退出残留的 inflight 重置为 pending
    pub fn recover_inflight_outbox(&self, now_ms: i64) -> Result<usize, StorageError> {
        let affected = self.conn.execute(
            "UPDATE sync_outbox SET status = 'pending', updated_at_ms = ?1 WHERE status = 'inflight'",
            params![now_ms],
        )?;
        Ok(affected)
    }

    /// 流式导出标准 ADIF (.adi)
    pub fn export_adif<W: Write>(&self, mut writer: W) -> Result<usize, StorageError> {
        writeln!(writer, "Generated by HamLogPost\r\n<ADIF_VER:5>3.1.4<PROGRAMID:10>HamLogPost<EOH>")?;
        let mut stmt = self.conn.prepare(
            "SELECT callsign, qso_date_utc, time_on_utc, band, mode,
                    station_callsign, rst_sent, rst_rcvd, gridsquare, freq_mhz, comment
             FROM qsos
             WHERE is_deleted = 0
             ORDER BY qso_date_utc ASC, time_on_utc ASC, id ASC",
        )?;

        let mut count = 0usize;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<f64>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })?;

        for row in rows {
            let (call, date, time, band, mode, station, rst_s, rst_r, grid, freq, comment) = row?;
            write_adif_field(&mut writer, "CALL", &call)?;
            write_adif_field(&mut writer, "QSO_DATE", &date)?;
            write_adif_field(&mut writer, "TIME_ON", &time)?;
            write_adif_field(&mut writer, "BAND", &band)?;
            write_adif_field(&mut writer, "MODE", &mode)?;
            if let Some(v) = station {
                write_adif_field(&mut writer, "STATION_CALLSIGN", &v)?;
            }
            if let Some(v) = rst_s {
                write_adif_field(&mut writer, "RST_SENT", &v)?;
            }
            if let Some(v) = rst_r {
                write_adif_field(&mut writer, "RST_RCVD", &v)?;
            }
            if let Some(v) = grid {
                write_adif_field(&mut writer, "GRIDSQUARE", &v)?;
            }
            if let Some(v) = freq {
                write_adif_field(&mut writer, "FREQ", &format!("{v:.6}"))?;
            }
            if let Some(v) = comment {
                write_adif_field(&mut writer, "COMMENT", &v)?;
            }
            writeln!(writer, "<EOR>")?;
            count += 1;
        }
        Ok(count)
    }
}

fn write_adif_field<W: Write>(writer: &mut W, tag: &str, value: &str) -> std::io::Result<()> {
    write!(writer, "<{tag}:{}>{value}", value.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn upsert_deduplicates_and_exports_adif() {
        let mut storage = Storage::open_in_memory().expect("in-memory db");
        let qso = QsoRecord {
            source_uid: None,
            station_callsign: Some("BG7ZA".into()),
            operator: None,
            my_gridsquare: None,
            callsign: "JA1ABC".into(),
            qso_date_utc: "20261218".into(),
            time_on_utc: "081530".into(),
            qso_date_off_utc: None,
            time_off_utc: None,
            band: "20M".into(),
            freq_mhz: Some(14.074),
            mode: "FT8".into(),
            submode: None,
            rst_sent: Some("-10".into()),
            rst_rcvd: Some("-08".into()),
            tx_pwr: None,
            gridsquare: Some("PM95".into()),
            contest_name: None,
            stx: None,
            srx: None,
            comment: None,
            extra_adif: BTreeMap::new(),
            source_app: "jtdx".into(),
            raw_payload: None,
        };

        let id1 = storage.upsert_qso(&qso, 1000).unwrap();
        let id2 = storage.upsert_qso(&qso, 2000).unwrap();
        assert_eq!(id1, id2);

        let mut buf = Vec::new();
        let exported = storage.export_adif(&mut buf).unwrap();
        assert_eq!(exported, 1);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("<CALL:6>JA1ABC"));
        assert!(text.contains("<EOR>"));
    }
}
