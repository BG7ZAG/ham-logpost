pub mod backup;
pub mod outbox;
pub mod secrets;

pub use backup::{
    BACKUP_SCHEMA_VERSION, ConfigBundle, EncryptedBackupEnvelope, ListenerBackupRow,
    PluginBackupRow, RestoreMode, WebDavClient, inspect_backup_header,
};
pub use outbox::{FailedOutboxItem, OutboxTask, PluginRow, PluginSyncSummary};

use ham_core::{QsoRecord, SyncEventType};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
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
    #[error("stale outbox payload: {0}")]
    StaleOutbox(String),
    #[error("匹配到多条通联，请在来源软件中核对记录 ID 与开始时间")]
    AmbiguousQso,
    #[error("实时通联字段与已有记录冲突，已保留原值；请核对来源软件中的记录")]
    ConflictingQso,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsoSummaryRow {
    pub id: i64,
    pub callsign: String,
    pub qso_date_utc: String,
    pub time_on_utc: String,
    pub band: String,
    pub mode: String,
    pub source_app: String,
    pub synced_sites: usize,
    pub failed_sites: usize,
}

#[derive(Debug, Clone, Default)]
pub struct QsoPageResult {
    pub total: usize,
    pub page: usize,
    pub page_size: usize,
    pub items: Vec<QsoSummaryRow>,
}

/// 日志仓库列表筛选条件
#[derive(Debug, Clone, Default)]
pub struct QsoFilter {
    pub query: String,
    pub band: Option<String>,
    pub mode: Option<String>,
    pub source_app: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub only_unsynced: bool,
    /// 仅显示在该毫秒时间戳之后写入数据库的通联（用于“本次运行接收”）
    pub since_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct QsoSiteSyncStatus {
    pub outbox_id: i64,
    pub plugin_id: String,
    pub status: String,
    pub attempts: u32,
    pub remote_ref_id: Option<String>,
    pub last_error: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct QsoDetailView {
    pub id: i64,
    pub callsign: String,
    pub station_callsign: Option<String>,
    pub operator: Option<String>,
    pub my_gridsquare: Option<String>,
    pub qso_date_utc: String,
    pub time_on_utc: String,
    pub band: String,
    pub freq_mhz: Option<f64>,
    pub mode: String,
    pub submode: Option<String>,
    pub rst_sent: Option<String>,
    pub rst_rcvd: Option<String>,
    pub tx_pwr: Option<f64>,
    pub gridsquare: Option<String>,
    pub contest_name: Option<String>,
    pub comment: Option<String>,
    pub source_app: String,
    pub revision: i64,
    pub site_statuses: Vec<QsoSiteSyncStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandModeStat {
    pub band: String,
    pub mode: String,
    pub count: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchImportReport {
    pub inserted: usize,
    pub merged: usize,
    pub unchanged: usize,
    pub conflicts: usize,
    pub enqueued: usize,
}

#[derive(Debug, Clone, Default)]
pub struct AdifExportOptions {
    /// 起始日期 YYYYMMDD（含）
    pub date_from: Option<String>,
    /// 结束日期 YYYYMMDD（含）
    pub date_to: Option<String>,
    /// 来源软件过滤（n1mm / jtdx / adif_udp）
    pub source_app: Option<String>,
    /// 竞赛名过滤（包含匹配）
    pub contest_name: Option<String>,
    /// 波段过滤（如 20M）
    pub band: Option<String>,
    /// 模式过滤（如 FT8）
    pub mode: Option<String>,
    /// 关键词过滤（呼号 / 网格 / 比赛 / 备注 / 波段 / 模式 / 来源）
    pub query: Option<String>,
    /// true = 仅导出尚未同步或无同步成功记录的 QSO
    pub only_unsynced: bool,
    /// false = 严格基础模式；true = 保留扩展字段模式（含 extra_adif_json）
    pub include_extra_fields: bool,
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS qsos (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key         TEXT NOT NULL,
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
CREATE INDEX IF NOT EXISTS idx_qsos_dedup ON qsos (dedup_key);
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
    manual            INTEGER NOT NULL DEFAULT 0,
    last_http_status  INTEGER,
    last_error        TEXT,
    remote_ref_id     TEXT,
    payload_json      TEXT,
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
        // 旧库升级：移除 dedup_key 全局 UNIQUE 约束，避免不同可信 source_uid
        // 在同一分钟碰撞时被静默覆盖或插入失败。
        let needs_dedup_rebuild: bool = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'qsos'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .map(|sql| {
                let normalized = sql
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
                normalized.contains("dedup_key text not null unique")
            })
            .unwrap_or(false);
        if needs_dedup_rebuild {
            conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE qsos_new (
                    id                INTEGER PRIMARY KEY AUTOINCREMENT,
                    dedup_key         TEXT NOT NULL,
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
                 INSERT INTO qsos_new (
                    id, dedup_key, source_uid, station_callsign, operator, my_gridsquare,
                    callsign, qso_date_utc, time_on_utc, qso_date_off_utc, time_off_utc,
                    band, freq_mhz, mode, submode, rst_sent, rst_rcvd, tx_pwr,
                    gridsquare, contest_name, stx, srx, comment, extra_adif_json,
                    source_app, revision, is_deleted, raw_payload, created_at_ms, updated_at_ms
                 ) SELECT
                    id, dedup_key, source_uid, station_callsign, operator, my_gridsquare,
                    callsign, qso_date_utc, time_on_utc, qso_date_off_utc, time_off_utc,
                    band, freq_mhz, mode, submode, rst_sent, rst_rcvd, tx_pwr,
                    gridsquare, contest_name, stx, srx, comment, extra_adif_json,
                    source_app, revision, is_deleted, raw_payload, created_at_ms, updated_at_ms
                 FROM qsos;
                 DROP TABLE qsos;
                 ALTER TABLE qsos_new RENAME TO qsos;
                 CREATE INDEX IF NOT EXISTS idx_qsos_time ON qsos (qso_date_utc, time_on_utc);
                 CREATE INDEX IF NOT EXISTS idx_qsos_callsign ON qsos (callsign);
                 CREATE INDEX IF NOT EXISTS idx_qsos_contest ON qsos (contest_name) WHERE is_deleted = 0;
                 CREATE INDEX IF NOT EXISTS idx_qsos_dedup ON qsos (dedup_key);
                 CREATE UNIQUE INDEX IF NOT EXISTS idx_qsos_source_uid ON qsos (source_app, source_uid) WHERE source_uid IS NOT NULL;
                 COMMIT;",
            )?;
            conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        }
        // 旧库升级：为手动队列保存入队时的记录快照，防止后续编辑混入已选定任务。
        let has_payload: bool = conn
            .prepare("PRAGMA table_info(sync_outbox)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == "payload_json");
        if !has_payload {
            conn.execute("ALTER TABLE sync_outbox ADD COLUMN payload_json TEXT", [])?;
            // 旧任务升级：用当前记录生成快照，并同步目标版本，避免历史任务永远无法领取。
            conn.execute(
                "UPDATE sync_outbox
                 SET payload_json = (SELECT json_object(
                        'dedup_key', q.dedup_key,
                        'station_callsign', q.station_callsign,
                        'operator', q.operator,
                        'my_gridsquare', q.my_gridsquare,
                        'callsign', q.callsign,
                        'qso_date_utc', q.qso_date_utc,
                        'time_on_utc', q.time_on_utc,
                        'band', q.band,
                        'freq_mhz', q.freq_mhz,
                        'mode', q.mode,
                        'submode', q.submode,
                        'rst_sent', q.rst_sent,
                        'rst_rcvd', q.rst_rcvd,
                        'gridsquare', q.gridsquare,
                        'contest_name', q.contest_name,
                        'comment', q.comment,
                        'extra_adif_json', q.extra_adif_json
                     ) FROM qsos q WHERE q.id = sync_outbox.qso_id),
                     target_revision = (SELECT q.revision FROM qsos q WHERE q.id = sync_outbox.qso_id)
                 WHERE status IN ('pending', 'retry', 'inflight') AND event_type != 'delete'",
                [],
            )?;
        }
        // 旧库升级：区分用户手动触发与自动触发任务，以便关闭自动推送时暂停历史积压任务
        let has_manual: bool = conn
            .prepare("PRAGMA table_info(sync_outbox)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == "manual");
        if !has_manual {
            conn.execute(
                "ALTER TABLE sync_outbox ADD COLUMN manual INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let tx = conn.unchecked_transaction()?;
        for (table, name, definition) in [
            ("plugins", "supports_delete", "INTEGER NOT NULL DEFAULT 1"),
            ("sync_outbox", "synced_payload_json", "TEXT"),
            ("sync_outbox", "claim_event", "TEXT"),
            ("sync_outbox", "claim_revision", "INTEGER"),
            ("sync_outbox", "claim_payload_json", "TEXT"),
            ("sync_outbox", "deferred_revision", "INTEGER"),
            ("sync_outbox", "deferred_payload_json", "TEXT"),
            ("ingest_dedup_frames", "qso_id", "INTEGER"),
            ("ingest_dedup_frames", "qso_revision", "INTEGER"),
        ] {
            let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
            let columns = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            if !columns.iter().any(|column| column == name) {
                tx.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN {name} {definition}"),
                    [],
                )?;
                if name == "synced_payload_json" {
                    tx.execute_batch(
                        "UPDATE sync_outbox SET synced_revision = 0, remote_ref_id = NULL
                         WHERE event_type = 'delete' AND status = 'synced';
                         UPDATE sync_outbox SET synced_payload_json = payload_json
                         WHERE event_type = 'upsert' AND synced_revision = target_revision
                            AND synced_revision > 0;",
                    )?;
                }
            }
        }
        let has_qcs_identity = {
            let mut stmt = tx.prepare("PRAGMA table_info(qsos)")?;
            let columns = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            columns.iter().any(|name| name == "qcs_identity")
        };
        if !has_qcs_identity {
            tx.execute_batch(
                "ALTER TABLE qsos ADD COLUMN qcs_identity TEXT;
                 WITH candidates AS (
                    SELECT q.id, COALESCE(json_extract(o.synced_payload_json, '$.dedup_key'),
                        json_extract(o.claim_payload_json, '$.dedup_key'),
                        json_extract(o.payload_json, '$.dedup_key'), q.dedup_key) AS old_key,
                        o.synced_revision > 0 AS confirmed
                    FROM qsos q JOIN sync_outbox o ON o.qso_id = q.id
                    WHERE o.plugin_id = 'qcs-pat' AND (o.attempts > 0 OR o.synced_revision > 0)
                 ), ranked AS (
                    SELECT id, old_key, ROW_NUMBER() OVER (PARTITION BY old_key ORDER BY confirmed DESC, id) AS owner
                    FROM candidates
                 )
                 UPDATE qsos SET qcs_identity = (
                    SELECT old_key FROM ranked WHERE ranked.id = qsos.id AND owner = 1
                 ) WHERE id IN (SELECT id FROM ranked WHERE owner = 1);",
            )?;
        }
        let blank_ids = {
            let mut stmt =
                tx.prepare("SELECT id, source_uid FROM qsos WHERE source_uid IS NOT NULL")?;
            let mut rows = stmt.query([])?;
            let mut ids = Vec::new();
            while let Some(row) = rows.next()? {
                if row
                    .get_ref(1)?
                    .as_str()
                    .is_ok_and(|uid| uid.trim().is_empty())
                {
                    ids.push(row.get::<_, i64>(0)?);
                }
            }
            ids
        };
        for id in blank_ids {
            tx.execute("UPDATE qsos SET source_uid = NULL WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(Self { conn })
    }

    /// 通用非敏感设置读写（如 WebDAV URL/账号等）
    pub fn set_setting(&self, key: &str, value: &str, now_ms: i64) -> Result<(), StorageError> {
        let json = serde_json::to_string(value)?;
        self.conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
            params![key, json, now_ms],
        )?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(serde_json::from_str::<String>(&s).ok().or(Some(s))),
            None => Ok(None),
        }
    }

    /// 仅在输入未变化时原子保存所有配置键；任何一条失败则回滚，
    /// 避免 WebDAV URL/用户名/自动开关与密码出现半更新状态。
    pub fn set_settings_atomic(
        &mut self,
        entries: &[(&str, &str)],
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        for (key, value) in entries {
            let json = serde_json::to_string(value)?;
            tx.execute(
                "INSERT INTO app_settings (key, value_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
                params![key, json, now_ms],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 将解密后的备份配置应用到本机：完整替换时清除未出现在备份中的旧凭据，
    /// 并校验插件 ID 合法性，防止备份注入保留服务 ID。
    pub fn apply_backup_credentials(
        &self,
        known_accounts: &[String],
        restored: &BTreeMap<String, String>,
        replace_all: bool,
    ) -> Vec<String> {
        for key in restored.keys() {
            if key == "webdav-password" {
                continue;
            }
            if !Self::is_valid_plugin_credential_key(key) {
                return vec![format!("{key}: 备份包含非法凭据键，已拒绝写入")];
            }
        }
        let filtered: BTreeMap<String, String> = restored
            .iter()
            .filter(|(k, _)| {
                k.as_str() != "webdav-password"
                    || known_accounts
                        .iter()
                        .any(|known| known == "webdav-password")
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if replace_all {
            crate::secrets::replace_secrets(known_accounts, &filtered)
        } else {
            crate::secrets::save_secrets(&filtered)
        }
    }

    /// 仅保留允许的插件凭据键，拒绝覆盖宿主服务命名空间。
    pub fn is_valid_plugin_credential_key(key: &str) -> bool {
        let k = key.trim();
        !k.is_empty()
            && k.len() <= 64
            && k.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            && !matches!(k, "webdav-password")
    }

    /// 从插件配置中删除任意非法的外部/旧凭据条目（返回被删除的键）
    pub fn purge_invalid_plugin_configs(&self) -> Result<Vec<String>, StorageError> {
        let mut invalid = Vec::new();
        for row in self.load_plugin_configs()? {
            if !Self::is_valid_plugin_credential_key(&row.plugin_id) {
                invalid.push(row.plugin_id);
            }
        }
        for id in &invalid {
            self.conn.execute(
                "UPDATE plugins SET enabled = 0, auto_push = 0 WHERE plugin_id = ?1",
                params![id],
            )?;
        }
        Ok(invalid)
    }

    /// 当密钥环保存失败时，自动备份开关会被持久化为暂停状态，避免混用新旧凭据。
    pub fn pause_webdav_auto_backup(&self, now_ms: i64) -> Result<(), StorageError> {
        self.set_setting("webdav.auto_backup", "false", now_ms)
    }

    /// 持久化用户 UDP 监听端口配置
    pub fn save_listener_config(
        &self,
        row: &ListenerBackupRow,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO udp_listeners
                (id, preset_id, display_name, bind_ip, port, default_port, reuse_addr, decoder_mode, enabled, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                preset_id = excluded.preset_id,
                display_name = excluded.display_name,
                bind_ip = excluded.bind_ip,
                port = excluded.port,
                default_port = excluded.default_port,
                reuse_addr = excluded.reuse_addr,
                decoder_mode = excluded.decoder_mode,
                enabled = excluded.enabled,
                updated_at_ms = excluded.updated_at_ms",
            params![
                row.id,
                row.preset_id,
                row.display_name,
                row.bind_ip,
                row.port as i64,
                row.default_port as i64,
                row.reuse_addr as i64,
                row.decoder_mode,
                row.enabled as i64,
                now_ms
            ],
        )?;
        Ok(())
    }

    pub fn load_listener_configs(&self) -> Result<Vec<ListenerBackupRow>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, preset_id, display_name, bind_ip, port, default_port, reuse_addr, decoder_mode, enabled
             FROM udp_listeners ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ListenerBackupRow {
                id: r.get(0)?,
                preset_id: r.get(1)?,
                display_name: r.get(2)?,
                bind_ip: r.get(3)?,
                port: r.get::<_, i64>(4)? as u16,
                default_port: r.get::<_, i64>(5)? as u16,
                reuse_addr: r.get::<_, i64>(6)? != 0,
                decoder_mode: r.get(7)?,
                enabled: r.get::<_, i64>(8)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 报文级短窗口去重：若在 window_ms 内已见过相同哈希，返回 true（应丢弃）；否则记录并返回 false
    pub fn check_and_record_frame_dedup(
        &self,
        payload_hash: &str,
        listener_id: &str,
        now_ms: i64,
        window_ms: i64,
    ) -> Result<bool, StorageError> {
        let seen_at: Option<i64> = self
            .conn
            .query_row(
                "SELECT seen_at_ms FROM ingest_dedup_frames WHERE payload_hash = ?1",
                params![payload_hash],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(prev) = seen_at
            && now_ms.saturating_sub(prev) <= window_ms
        {
            return Ok(true);
        }

        self.conn.execute(
            "INSERT INTO ingest_dedup_frames (payload_hash, listener_id, seen_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(payload_hash) DO UPDATE SET listener_id = excluded.listener_id,
                 seen_at_ms = excluded.seen_at_ms, qso_id = NULL, qso_revision = NULL",
            params![payload_hash, listener_id, now_ms],
        )?;
        Ok(false)
    }

    /// 定期清理过期的短窗口报文去重记录
    pub fn purge_expired_dedup_frames(&self, cutoff_ms: i64) -> Result<usize, StorageError> {
        let affected = self.conn.execute(
            "DELETE FROM ingest_dedup_frames WHERE seen_at_ms < ?1",
            params![cutoff_ms],
        )?;
        Ok(affected)
    }

    /// 写入、修改或软删除 QSO，并在同一事务内精准维护 `stats_daily_band_mode`。
    /// 返回 (qso_id, 是否发生实际状态/内容变化)。相同内容重复提交不会递增 revision。
    pub fn apply_qso_event_change(
        &mut self,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
    ) -> Result<Option<(i64, bool)>, StorageError> {
        let dedup_key = record.dedup_key();
        let extra_json = if record.extra_adif.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&record.extra_adif)?)
        };

        let tx = self.conn.transaction()?;
        let result = Self::apply_qso_event_in_tx(
            &tx,
            record,
            event_type,
            now_ms,
            &dedup_key,
            extra_json.as_deref(),
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn apply_qso_event_in_tx(
        tx: &rusqlite::Transaction<'_>,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
        dedup_key: &str,
        extra_json: Option<&str>,
    ) -> Result<Option<(i64, bool)>, StorageError> {
        let existing = find_qso_id(tx, record, dedup_key)?
            .map(|id| {
                tx.query_row(
                    "SELECT id, qso_date_utc, band, mode, is_deleted FROM qsos WHERE id = ?1",
                    [id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
            })
            .transpose()?;
        let existing: Option<(i64, String, String, String, i64)> = existing;

        match event_type {
            SyncEventType::Delete => {
                let Some((id, old_date, old_band, old_mode, was_deleted)) = existing else {
                    return Ok(None);
                };
                if was_deleted == 0 {
                    tx.execute(
                        "UPDATE qsos SET is_deleted = 1, revision = revision + 1, updated_at_ms = ?1 WHERE id = ?2",
                        params![now_ms, id],
                    )?;
                    adjust_stat(tx, &old_date, &old_band, &old_mode, -1)?;
                    Ok(Some((id, true)))
                } else {
                    Ok(Some((id, false)))
                }
            }
            SyncEventType::Upsert => {
                let (qso_id, changed) = if let Some((
                    id,
                    old_date,
                    old_band,
                    old_mode,
                    was_deleted,
                )) = existing
                {
                    let (current, original_source): (ExistingImportRow, String) = tx.query_row(
                        "SELECT station_callsign, operator, my_gridsquare, callsign, qso_date_utc,
                                time_on_utc, qso_date_off_utc, time_off_utc, band, freq_mhz,
                                mode, submode, rst_sent, rst_rcvd, tx_pwr, gridsquare,
                                contest_name, stx, srx, comment, extra_adif_json, revision, source_app
                         FROM qsos WHERE id = ?1",
                        params![id],
                        |r| {
                            Ok((ExistingImportRow {
                                id,
                                station_callsign: r.get(0)?,
                                operator: r.get(1)?,
                                my_gridsquare: r.get(2)?,
                                callsign: r.get(3)?,
                                qso_date_utc: r.get(4)?,
                                time_on_utc: r.get(5)?,
                                qso_date_off_utc: r.get(6)?,
                                time_off_utc: r.get(7)?,
                                band: r.get(8)?,
                                freq_mhz: r.get(9)?,
                                mode: r.get(10)?,
                                submode: r.get(11)?,
                                rst_sent: r.get(12)?,
                                rst_rcvd: r.get(13)?,
                                tx_pwr: r.get(14)?,
                                gridsquare: r.get(15)?,
                                contest_name: r.get(16)?,
                                stx: r.get(17)?,
                                srx: r.get(18)?,
                                comment: r.get(19)?,
                                extra_adif_json: r.get(20)?,
                                is_deleted: was_deleted,
                                revision: r.get(21)?,
                            }, r.get(22)?))
                        },
                    )?;
                    if record.valid_source_uid().is_none()
                        || (original_source != record.source_app && record.source_app != "n1mm")
                    {
                        let (changed, conflict, merged_extra) =
                            compare_import_row(&current, record, extra_json);
                        if conflict {
                            return Err(StorageError::ConflictingQso);
                        }
                        if changed {
                            Self::supplement_qso(
                                tx,
                                &current,
                                record,
                                merged_extra.as_deref(),
                                now_ms,
                            )?;
                        }
                        return Ok(Some((id, changed)));
                    }

                    let edited_extra = if record.extra_adif.is_empty() {
                        current.extra_adif_json.clone()
                    } else {
                        let mut fields = current
                            .extra_adif_json
                            .as_deref()
                            .map(serde_json::from_str::<BTreeMap<String, String>>)
                            .transpose()?
                            .unwrap_or_default();
                        fields.extend(record.extra_adif.clone());
                        Some(serde_json::to_string(&fields)?)
                    };
                    let identical =
                        current.callsign == record.callsign
                            && current.qso_date_utc == record.qso_date_utc
                            && same_qso_second(&current.time_on_utc, &record.time_on_utc)
                            && current.band == record.band
                            && current.mode == record.mode
                            && was_deleted == 0
                            && record.station_callsign.as_ref().is_none_or(|value| {
                                current.station_callsign.as_ref() == Some(value)
                            })
                            && record
                                .operator
                                .as_ref()
                                .is_none_or(|value| current.operator.as_ref() == Some(value))
                            && record
                                .my_gridsquare
                                .as_ref()
                                .is_none_or(|value| current.my_gridsquare.as_ref() == Some(value))
                            && record.qso_date_off_utc.as_ref().is_none_or(|value| {
                                current.qso_date_off_utc.as_ref() == Some(value)
                            })
                            && record
                                .time_off_utc
                                .as_ref()
                                .is_none_or(|value| current.time_off_utc.as_ref() == Some(value))
                            && record
                                .freq_mhz
                                .as_ref()
                                .is_none_or(|value| current.freq_mhz.as_ref() == Some(value))
                            && record
                                .submode
                                .as_ref()
                                .is_none_or(|value| current.submode.as_ref() == Some(value))
                            && record
                                .rst_sent
                                .as_ref()
                                .is_none_or(|value| current.rst_sent.as_ref() == Some(value))
                            && record
                                .rst_rcvd
                                .as_ref()
                                .is_none_or(|value| current.rst_rcvd.as_ref() == Some(value))
                            && record
                                .tx_pwr
                                .as_ref()
                                .is_none_or(|value| current.tx_pwr.as_ref() == Some(value))
                            && record
                                .gridsquare
                                .as_ref()
                                .is_none_or(|value| current.gridsquare.as_ref() == Some(value))
                            && record
                                .contest_name
                                .as_ref()
                                .is_none_or(|value| current.contest_name.as_ref() == Some(value))
                            && record
                                .stx
                                .as_ref()
                                .is_none_or(|value| current.stx.as_ref() == Some(value))
                            && record
                                .srx
                                .as_ref()
                                .is_none_or(|value| current.srx.as_ref() == Some(value))
                            && record
                                .comment
                                .as_ref()
                                .is_none_or(|value| current.comment.as_ref() == Some(value))
                            && current.extra_adif_json.as_deref() == edited_extra.as_deref();
                    if identical {
                        return Ok(Some((id, false)));
                    }
                    tx.execute(
                            "UPDATE qsos SET
                            station_callsign = COALESCE(?1, station_callsign), operator = COALESCE(?2, operator), my_gridsquare = COALESCE(?3, my_gridsquare),
                            callsign = ?4, qso_date_utc = ?5, time_on_utc = ?6,
                            qso_date_off_utc = COALESCE(?7, qso_date_off_utc), time_off_utc = COALESCE(?8, time_off_utc),
                            band = ?9, freq_mhz = COALESCE(?10, freq_mhz), mode = ?11, submode = COALESCE(?12, submode),
                            rst_sent = COALESCE(?13, rst_sent), rst_rcvd = COALESCE(?14, rst_rcvd), tx_pwr = COALESCE(?15, tx_pwr), gridsquare = COALESCE(?16, gridsquare),
                            contest_name = COALESCE(?17, contest_name), stx = COALESCE(?18, stx), srx = COALESCE(?19, srx), comment = COALESCE(?20, comment),
                            extra_adif_json = ?21, source_uid = COALESCE(?22, source_uid),
                            dedup_key = ?23, revision = revision + 1, is_deleted = 0,
                            updated_at_ms = ?24
                         WHERE id = ?25",
                            params![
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
                                edited_extra,
                                record.valid_source_uid(),
                                dedup_key,
                                now_ms,
                                id,
                            ],
                        )?;
                    if was_deleted != 0 {
                        Self::cancel_delete_on_restore(tx, id, now_ms)?;
                        adjust_stat(tx, &record.qso_date_utc, &record.band, &record.mode, 1)?;
                    } else if old_date != record.qso_date_utc
                        || old_band != record.band
                        || old_mode != record.mode
                    {
                        adjust_stat(tx, &old_date, &old_band, &old_mode, -1)?;
                        adjust_stat(tx, &record.qso_date_utc, &record.band, &record.mode, 1)?;
                    }
                    (id, true)
                } else {
                    Self::insert_new_qso_in_tx(tx, record, dedup_key, extra_json, now_ms)?
                };
                Ok(Some((qso_id, changed)))
            }
        }
    }

    fn insert_new_qso_in_tx(
        tx: &rusqlite::Transaction<'_>,
        record: &QsoRecord,
        dedup_key: &str,
        extra_json: Option<&str>,
        now_ms: i64,
    ) -> Result<(i64, bool), StorageError> {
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
                record.valid_source_uid(),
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
        adjust_stat(tx, &record.qso_date_utc, &record.band, &record.mode, 1)?;
        Ok((id, true))
    }
    /// 兼容调用：写入、修改或软删除 QSO（相同内容不递增版本）
    pub fn apply_qso_event(
        &mut self,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
    ) -> Result<Option<i64>, StorageError> {
        Ok(self
            .apply_qso_event_change(record, event_type, now_ms)?
            .map(|(id, _)| id))
    }

    /// 兼容原有调用：直接 Upsert QSO
    pub fn upsert_qso(&mut self, record: &QsoRecord, now_ms: i64) -> Result<i64, StorageError> {
        Ok(self
            .apply_qso_event(record, SyncEventType::Upsert, now_ms)?
            .expect("upsert always yields id"))
    }

    /// 历史日志批量事务导入（高效处理成百上千条 ADIF 记录，自动去重、维护统计并可选入队推送）
    pub fn import_qsos_batch(
        &mut self,
        records: &[QsoRecord],
        enqueue_enabled_plugins: bool,
        now_ms: i64,
    ) -> Result<BatchImportReport, StorageError> {
        let mut report = BatchImportReport::default();
        if records.is_empty() {
            return Ok(report);
        }

        let tx = self.conn.transaction()?;
        for record in records {
            let dedup_key = record.dedup_key();
            let extra_json = if record.extra_adif.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&record.extra_adif)?)
            };

            let existing_id = match find_qso_id(&tx, record, &dedup_key) {
                Ok(id) => id,
                Err(StorageError::AmbiguousQso) => {
                    report.conflicts += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let existing = existing_id
                .map(|id| {
                    tx.query_row(
                    "SELECT id, station_callsign, operator, my_gridsquare, callsign, qso_date_utc,
                            time_on_utc, qso_date_off_utc, time_off_utc, band, freq_mhz,
                            mode, submode, rst_sent, rst_rcvd, tx_pwr, gridsquare,
                            contest_name, stx, srx, comment, extra_adif_json,
                            is_deleted, revision
                     FROM qsos WHERE id = ?1",
                    [id],
                    |r| {
                        Ok(ExistingImportRow {
                            id: r.get(0)?,
                            station_callsign: r.get(1)?,
                            operator: r.get(2)?,
                            my_gridsquare: r.get(3)?,
                            callsign: r.get(4)?,
                            qso_date_utc: r.get(5)?,
                            time_on_utc: r.get(6)?,
                            qso_date_off_utc: r.get(7)?,
                            time_off_utc: r.get(8)?,
                            band: r.get(9)?,
                            freq_mhz: r.get(10)?,
                            mode: r.get(11)?,
                            submode: r.get(12)?,
                            rst_sent: r.get(13)?,
                            rst_rcvd: r.get(14)?,
                            tx_pwr: r.get(15)?,
                            gridsquare: r.get(16)?,
                            contest_name: r.get(17)?,
                            stx: r.get(18)?,
                            srx: r.get(19)?,
                            comment: r.get(20)?,
                            extra_adif_json: r.get(21)?,
                            is_deleted: r.get(22)?,
                            revision: r.get(23)?,
                        })
                    },
                    )
                })
                .transpose()?;

            let (qso_id, revision) = if let Some(old) = existing {
                let (changed, conflict, merged_extra) =
                    compare_import_row(&old, record, extra_json.as_deref());
                if conflict {
                    report.conflicts += 1;
                    continue;
                }
                if !changed && old.is_deleted == 0 {
                    report.unchanged += 1;
                    continue;
                }
                let id = old.id;
                let new_rev =
                    Self::supplement_qso(&tx, &old, record, merged_extra.as_deref(), now_ms)?;
                report.merged += 1;
                (id, new_rev)
            } else {
                let (id, _) = Self::insert_new_qso_in_tx(
                    &tx,
                    record,
                    &dedup_key,
                    extra_json.as_deref(),
                    now_ms,
                )?;
                report.inserted += 1;
                (id, 1)
            };

            if enqueue_enabled_plugins && Self::global_auto_push_enabled(&tx)? {
                report.enqueued += Self::enqueue_auto_upsert(&tx, qso_id, revision, now_ms)?;
            }
        }
        tx.commit()?;
        Ok(report)
    }

    fn supplement_qso(
        tx: &rusqlite::Transaction<'_>,
        old: &ExistingImportRow,
        record: &QsoRecord,
        merged_extra: Option<&str>,
        now_ms: i64,
    ) -> Result<i64, StorageError> {
        let id = old.id;
        let new_rev = old.revision + 1;
        tx.execute(
            "UPDATE qsos SET
                station_callsign = COALESCE(?1, station_callsign),
                operator = COALESCE(?2, operator),
                my_gridsquare = COALESCE(?3, my_gridsquare),
                qso_date_off_utc = COALESCE(?4, qso_date_off_utc),
                time_off_utc = COALESCE(?5, time_off_utc),
                freq_mhz = COALESCE(?6, freq_mhz),
                submode = COALESCE(?7, submode),
                rst_sent = COALESCE(?8, rst_sent),
                rst_rcvd = COALESCE(?9, rst_rcvd),
                tx_pwr = COALESCE(?10, tx_pwr),
                gridsquare = COALESCE(?11, gridsquare),
                contest_name = COALESCE(?12, contest_name),
                stx = COALESCE(?13, stx),
                srx = COALESCE(?14, srx),
                comment = COALESCE(?15, comment),
                extra_adif_json = ?16,
                revision = ?17,
                is_deleted = 0,
                updated_at_ms = ?18
             WHERE id = ?19",
            params![
                supplement_text(
                    old.station_callsign.as_deref(),
                    record.station_callsign.as_deref()
                ),
                supplement_text(old.operator.as_deref(), record.operator.as_deref()),
                supplement_text(
                    old.my_gridsquare.as_deref(),
                    record.my_gridsquare.as_deref()
                ),
                supplement_text(
                    old.qso_date_off_utc.as_deref(),
                    record.qso_date_off_utc.as_deref()
                ),
                supplement_text(old.time_off_utc.as_deref(), record.time_off_utc.as_deref()),
                old.freq_mhz.or(record.freq_mhz),
                supplement_text(old.submode.as_deref(), record.submode.as_deref()),
                supplement_text(old.rst_sent.as_deref(), record.rst_sent.as_deref()),
                supplement_text(old.rst_rcvd.as_deref(), record.rst_rcvd.as_deref()),
                old.tx_pwr.or(record.tx_pwr),
                supplement_text(old.gridsquare.as_deref(), record.gridsquare.as_deref()),
                supplement_text(old.contest_name.as_deref(), record.contest_name.as_deref()),
                supplement_text(old.stx.as_deref(), record.stx.as_deref()),
                supplement_text(old.srx.as_deref(), record.srx.as_deref()),
                supplement_text(old.comment.as_deref(), record.comment.as_deref()),
                merged_extra,
                new_rev,
                now_ms,
                id,
            ],
        )?;
        if old.is_deleted != 0 {
            Self::cancel_delete_on_restore(tx, id, now_ms)?;
            adjust_stat(tx, &old.qso_date_utc, &old.band, &old.mode, 1)?;
        }
        Ok(new_rev)
    }

    /// 一键全量重建统计表（兜底自愈）
    pub fn rebuild_stats(&mut self) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM stats_daily_band_mode", [])?;
        tx.execute(
            "INSERT INTO stats_daily_band_mode (qso_date_utc, band, mode, qso_count)
             SELECT qso_date_utc, band, mode, COUNT(*)
             FROM qsos
             WHERE is_deleted = 0
             GROUP BY qso_date_utc, band, mode",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 查询最近有效通联记录（用于启动回显）
    pub fn load_recent_qsos(&self, limit: usize) -> Result<Vec<QsoSummaryRow>, StorageError> {
        Ok(self.query_qsos_page("", 0, limit)?.items)
    }

    /// 全量数据库搜索 + 分页查询（按呼号 / 波段 / 模式 / 竞赛名 / 来源软件匹配）
    pub fn query_qsos_page(
        &self,
        query: &str,
        page: usize,
        page_size: usize,
    ) -> Result<QsoPageResult, StorageError> {
        self.query_qsos_filtered(
            &QsoFilter {
                query: query.to_string(),
                ..Default::default()
            },
            page,
            page_size,
        )
    }

    /// 按筛选条件查询本地通联日志（分页）
    pub fn query_qsos_filtered(
        &self,
        filter: &QsoFilter,
        page: usize,
        page_size: usize,
    ) -> Result<QsoPageResult, StorageError> {
        let page_size = page_size.clamp(1, 200);
        let q = filter.query.trim();
        let pat = if q.is_empty() {
            None
        } else {
            Some(format!("%{q}%"))
        };
        let band = filter
            .band
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mode = filter
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let source = filter
            .source_app
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let date_from = filter
            .date_from
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let date_to = filter
            .date_to
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let since_ms = filter.since_ms;
        let only_unsynced = filter.only_unsynced;

        const WHERE_SQL: &str = "WHERE q.is_deleted = 0
               AND (?1 IS NULL
                    OR q.callsign LIKE ?1 COLLATE NOCASE
                    OR q.band LIKE ?1 COLLATE NOCASE
                    OR q.mode LIKE ?1 COLLATE NOCASE
                    OR COALESCE(q.gridsquare, '') LIKE ?1 COLLATE NOCASE
                    OR COALESCE(q.station_callsign, '') LIKE ?1 COLLATE NOCASE
                    OR COALESCE(q.contest_name, '') LIKE ?1 COLLATE NOCASE
                    OR COALESCE(q.comment, '') LIKE ?1 COLLATE NOCASE
                    OR q.source_app LIKE ?1 COLLATE NOCASE)
               AND (?2 IS NULL OR q.band = ?2 COLLATE NOCASE)
               AND (?3 IS NULL OR q.mode = ?3 COLLATE NOCASE)
               AND (?4 IS NULL OR q.source_app = ?4 COLLATE NOCASE)
               AND (?5 IS NULL OR q.qso_date_utc >= ?5)
               AND (?6 IS NULL OR q.qso_date_utc <= ?6)
               AND (?7 IS NULL OR q.created_at_ms >= ?7)
               AND (?8 = 0
                    OR NOT EXISTS (SELECT 1 FROM sync_outbox o
                                   WHERE o.qso_id = q.id AND o.synced_revision = q.revision))";

        let count_sql = format!("SELECT COUNT(*) FROM qsos q {WHERE_SQL}");
        let total: i64 = self.conn.query_row(
            &count_sql,
            params![
                pat,
                band,
                mode,
                source,
                date_from,
                date_to,
                since_ms,
                only_unsynced as i64
            ],
            |r| r.get(0),
        )?;

        let total_usize = total.max(0) as usize;
        let max_page = total_usize.saturating_sub(1) / page_size;
        let safe_page = if total_usize == 0 {
            0
        } else {
            page.min(max_page)
        };
        let offset = (safe_page * page_size) as i64;

        let list_sql = format!(
            "SELECT q.id, q.callsign, q.qso_date_utc, q.time_on_utc, q.band, q.mode, q.source_app,
                    (SELECT COUNT(*) FROM sync_outbox o WHERE o.qso_id = q.id AND o.synced_revision = q.revision) AS synced_cnt,
                    (SELECT COUNT(*) FROM sync_outbox o WHERE o.qso_id = q.id AND o.status IN ('retry', 'dead_letter')) AS failed_cnt
             FROM qsos q
             {WHERE_SQL}
             ORDER BY q.qso_date_utc DESC, q.time_on_utc DESC, q.id DESC
             LIMIT ?9 OFFSET ?10"
        );
        let mut stmt = self.conn.prepare(&list_sql)?;

        let rows = stmt.query_map(
            params![
                pat,
                band,
                mode,
                source,
                date_from,
                date_to,
                since_ms,
                only_unsynced as i64,
                page_size as i64,
                offset
            ],
            |r| {
                Ok(QsoSummaryRow {
                    id: r.get(0)?,
                    callsign: r.get(1)?,
                    qso_date_utc: r.get(2)?,
                    time_on_utc: r.get(3)?,
                    band: r.get(4)?,
                    mode: r.get(5)?,
                    source_app: r.get(6)?,
                    synced_sites: r.get::<_, i64>(7)? as usize,
                    failed_sites: r.get::<_, i64>(8)? as usize,
                })
            },
        )?;
        let mut items = Vec::new();
        for r in rows {
            items.push(r?);
        }

        Ok(QsoPageResult {
            total: total_usize,
            page: safe_page,
            page_size,
            items,
        })
    }

    /// 本地日志中出现过的波段列表（升序）
    pub fn distinct_qso_bands(&self) -> Result<Vec<String>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT band FROM qsos WHERE is_deleted = 0 AND band <> '' ORDER BY band ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 本地日志中出现过的模式列表（升序）
    pub fn distinct_qso_modes(&self) -> Result<Vec<String>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT mode FROM qsos WHERE is_deleted = 0 AND mode <> '' ORDER BY mode ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 查询单条通联的完整信息以及在各站点的推送状态明细
    pub fn load_qso_detail(&self, qso_id: i64) -> Result<Option<QsoDetailView>, StorageError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, callsign, station_callsign, operator, my_gridsquare,
                        qso_date_utc, time_on_utc, band, freq_mhz, mode, submode,
                        rst_sent, rst_rcvd, tx_pwr, gridsquare, contest_name,
                        comment, source_app, revision
                 FROM qsos
                 WHERE id = ?1 AND is_deleted = 0",
                params![qso_id],
                |r| {
                    Ok(QsoDetailView {
                        id: r.get(0)?,
                        callsign: r.get(1)?,
                        station_callsign: r.get(2)?,
                        operator: r.get(3)?,
                        my_gridsquare: r.get(4)?,
                        qso_date_utc: r.get(5)?,
                        time_on_utc: r.get(6)?,
                        band: r.get(7)?,
                        freq_mhz: r.get(8)?,
                        mode: r.get(9)?,
                        submode: r.get(10)?,
                        rst_sent: r.get(11)?,
                        rst_rcvd: r.get(12)?,
                        tx_pwr: r.get(13)?,
                        gridsquare: r.get(14)?,
                        contest_name: r.get(15)?,
                        comment: r.get(16)?,
                        source_app: r.get(17)?,
                        revision: r.get(18)?,
                        site_statuses: Vec::new(),
                    })
                },
            )
            .optional()?;

        let Some(mut detail) = row else {
            return Ok(None);
        };

        let mut stmt = self.conn.prepare(
            "SELECT o.id, o.plugin_id,
                    CASE WHEN o.status = 'synced' AND o.synced_revision != q.revision
                         THEN 'unsynced' ELSE o.status END,
                    o.attempts, o.remote_ref_id, o.last_error, o.updated_at_ms
             FROM sync_outbox o JOIN qsos q ON q.id = o.qso_id
             WHERE o.qso_id = ?1
             ORDER BY o.plugin_id ASC",
        )?;
        let rows = stmt.query_map(params![qso_id], |r| {
            Ok(QsoSiteSyncStatus {
                outbox_id: r.get(0)?,
                plugin_id: r.get(1)?,
                status: r.get(2)?,
                attempts: r.get::<_, i64>(3)? as u32,
                remote_ref_id: r.get(4)?,
                last_error: r.get(5)?,
                updated_at_ms: r.get(6)?,
            })
        })?;
        for r in rows {
            detail.site_statuses.push(r?);
        }
        Ok(Some(detail))
    }

    /// 导出脱敏诊断包（JSON）：绝不含密钥环凭据、PAT、API Key、密码或原始通联报文
    pub fn export_sanitized_diagnostics(
        &self,
        listeners_runtime: serde_json::Value,
        app_version: &str,
        now_ms: i64,
    ) -> Result<Vec<u8>, StorageError> {
        let total_qsos = self.count_active_qsos()?;
        let synced_outbox = self.count_synced_outbox()?;
        let pending_outbox: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sync_outbox WHERE status IN ('pending', 'inflight')",
            [],
            |r| r.get(0),
        )?;
        let failed_items = self.list_failed_outbox(50)?;
        let plugins: Vec<serde_json::Value> = self
            .load_plugin_configs()?
            .into_iter()
            .map(|p| {
                serde_json::json!({
                    "plugin_id": p.plugin_id,
                    "version": p.version,
                    "enabled": p.enabled,
                    "auto_push": p.auto_push,
                })
            })
            .collect();
        let listener_cfgs: Vec<serde_json::Value> = self
            .load_listener_configs()?
            .into_iter()
            .map(|l| {
                serde_json::json!({
                    "id": l.id,
                    "preset_id": l.preset_id,
                    "bind_ip": l.bind_ip,
                    "port": l.port,
                    "default_port": l.default_port,
                    "enabled": l.enabled,
                })
            })
            .collect();
        let band_stats: Vec<serde_json::Value> = self
            .load_band_mode_stats(30)?
            .into_iter()
            .map(|s| {
                serde_json::json!({
                    "band": s.band,
                    "mode": s.mode,
                    "count": s.count,
                })
            })
            .collect();
        let sanitized_failures: Vec<serde_json::Value> = failed_items
            .into_iter()
            .map(|f| {
                serde_json::json!({
                    "plugin_id": f.plugin_id,
                    "band": f.band,
                    "mode": f.mode,
                    "status": f.status,
                    "attempts": f.attempts,
                    "error_category": classify_error_category(&f.last_error),
                    "http_status": extract_http_status(&f.last_error),
                })
            })
            .collect();
        let safe_listener_runtime = sanitize_listener_runtime(&listeners_runtime);

        let report = serde_json::json!({
            "schema_version": 1,
            "generated_at_ms": now_ms,
            "app_version": app_version,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "privacy_note": "Sanitized diagnostics: no credentials, tokens, passwords, callsigns, or raw UDP payloads included.",
            "global_auto_push": self.is_global_auto_push().unwrap_or(true),
            "counts": {
                "active_qsos": total_qsos,
                "synced_outbox": synced_outbox,
                "pending_outbox": pending_outbox,
                "failed_outbox": sanitized_failures.len(),
            },
            "listeners_config": listener_cfgs,
            "listeners_runtime": safe_listener_runtime,
            "plugins": plugins,
            "band_mode_stats": band_stats,
            "recent_failures": sanitized_failures,
        });
        Ok(serde_json::to_vec_pretty(&report)?)
    }

    pub fn count_active_qsos(&self) -> Result<usize, StorageError> {
        let n: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM qsos WHERE is_deleted = 0", [], |r| {
                    r.get(0)
                })?;
        Ok(n as usize)
    }

    pub fn count_synced_outbox(&self) -> Result<usize, StorageError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sync_outbox WHERE status = 'synced'",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// 查询按波段 + 模式汇总的统计排行（来自增量统计表）
    pub fn load_band_mode_stats(&self, limit: usize) -> Result<Vec<BandModeStat>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT band, mode, SUM(qso_count) AS total
             FROM stats_daily_band_mode
             WHERE qso_count > 0
             GROUP BY band, mode
             ORDER BY total DESC, band ASC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(BandModeStat {
                band: r.get(0)?,
                mode: r.get(1)?,
                count: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 启动自愈：将异常退出残留的 inflight 重置为 pending
    pub fn recover_inflight_outbox(&self, now_ms: i64) -> Result<usize, StorageError> {
        let affected = self.conn.execute(
            "UPDATE sync_outbox SET status = CASE WHEN status = 'inflight' THEN 'pending'
                    WHEN event_type = 'delete' AND synced_revision = 0 THEN 'cancelled' ELSE status END,
                 claim_event = NULL, claim_revision = NULL, claim_payload_json = NULL, updated_at_ms = ?1
             WHERE status = 'inflight' OR claim_revision IS NOT NULL",
            params![now_ms],
        )?;
        Ok(affected)
    }

    /// 流式导出标准 ADIF (.adi)（全量基础导出，兼容原有接口）
    pub fn export_adif<W: Write>(&self, writer: W) -> Result<usize, StorageError> {
        self.export_adif_with_options(writer, &AdifExportOptions::default())
    }

    /// 按筛选条件与“严格/扩展模式”流式导出标准 ADIF (.adi)
    pub fn export_adif_with_options<W: Write>(
        &self,
        mut writer: W,
        opts: &AdifExportOptions,
    ) -> Result<usize, StorageError> {
        writeln!(
            writer,
            "Generated by HamLogPost\r\n<ADIF_VER:5>3.1.4<PROGRAMID:10>HamLogPost<EOH>"
        )?;

        let date_from = opts
            .date_from
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let date_to = opts
            .date_to
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let source_app = opts
            .source_app
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let contest_pat = opts
            .contest_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));
        let band = opts
            .band
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mode = opts
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let query_pat = opts
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));
        let only_unsynced = opts.only_unsynced;

        let sql = "SELECT q.callsign, q.qso_date_utc, q.time_on_utc, q.band, q.mode,
                    q.station_callsign, q.rst_sent, q.rst_rcvd, q.gridsquare, q.freq_mhz, q.comment,
                    q.submode, q.operator, q.my_gridsquare, q.qso_date_off_utc, q.time_off_utc,
                    q.tx_pwr, q.contest_name, q.stx, q.srx, q.extra_adif_json
             FROM qsos q
             WHERE q.is_deleted = 0
               AND (?1 IS NULL OR q.qso_date_utc >= ?1)
               AND (?2 IS NULL OR q.qso_date_utc <= ?2)
               AND (?3 IS NULL OR LOWER(q.source_app) = LOWER(?3))
               AND (?4 IS NULL OR COALESCE(q.contest_name, '') LIKE ?4)
               AND (?5 IS NULL OR q.band = ?5 COLLATE NOCASE)
               AND (?6 IS NULL OR q.mode = ?6 COLLATE NOCASE)
               AND (?7 IS NULL
                    OR q.callsign LIKE ?7 COLLATE NOCASE
                    OR q.band LIKE ?7 COLLATE NOCASE
                    OR q.mode LIKE ?7 COLLATE NOCASE
                    OR COALESCE(q.gridsquare, '') LIKE ?7 COLLATE NOCASE
                    OR COALESCE(q.station_callsign, '') LIKE ?7 COLLATE NOCASE
                    OR COALESCE(q.contest_name, '') LIKE ?7 COLLATE NOCASE
                    OR COALESCE(q.comment, '') LIKE ?7 COLLATE NOCASE
                    OR q.source_app LIKE ?7 COLLATE NOCASE)
               AND (?8 = 0
                    OR NOT EXISTS (
                        SELECT 1 FROM sync_outbox o
                        WHERE o.qso_id = q.id AND o.synced_revision = q.revision
                    ))
             ORDER BY q.qso_date_utc ASC, q.time_on_utc ASC, q.id ASC";

        let mut stmt = self.conn.prepare(sql)?;
        let mut count = 0usize;
        let mut rows = stmt.query(params![
            date_from,
            date_to,
            source_app,
            contest_pat,
            band,
            mode,
            query_pat,
            only_unsynced as i64
        ])?;

        while let Some(row) = rows.next()? {
            let call: String = row.get(0)?;
            let date: String = row.get(1)?;
            let time: String = row.get(2)?;
            let band: String = row.get(3)?;
            let mode: String = row.get(4)?;
            let station: Option<String> = row.get(5)?;
            let rst_s: Option<String> = row.get(6)?;
            let rst_r: Option<String> = row.get(7)?;
            let grid: Option<String> = row.get(8)?;
            let freq: Option<f64> = row.get(9)?;
            let comment: Option<String> = row.get(10)?;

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

            if opts.include_extra_fields {
                if let Some(v) = row.get::<_, Option<String>>(11)? {
                    write_adif_field(&mut writer, "SUBMODE", &v)?;
                }
                if let Some(v) = row.get::<_, Option<String>>(12)? {
                    write_adif_field(&mut writer, "OPERATOR", &v)?;
                }
                if let Some(v) = row.get::<_, Option<String>>(13)? {
                    write_adif_field(&mut writer, "MY_GRIDSQUARE", &v)?;
                }
                if let Some(v) = row.get::<_, Option<String>>(14)? {
                    write_adif_field(&mut writer, "QSO_DATE_OFF", &v)?;
                }
                if let Some(v) = row.get::<_, Option<String>>(15)? {
                    write_adif_field(&mut writer, "TIME_OFF", &v)?;
                }
                if let Some(v) = row.get::<_, Option<f64>>(16)? {
                    write_adif_field(&mut writer, "TX_PWR", &format!("{v}"))?;
                }
                if let Some(v) = row.get::<_, Option<String>>(17)? {
                    write_adif_field(&mut writer, "CONTEST_ID", &v)?;
                }
                if let Some(v) = row.get::<_, Option<String>>(18)? {
                    write_adif_field(&mut writer, "STX", &v)?;
                }
                if let Some(v) = row.get::<_, Option<String>>(19)? {
                    write_adif_field(&mut writer, "SRX", &v)?;
                }
                if let Some(extra_json) = row.get::<_, Option<String>>(20)?
                    && let Ok(map) = serde_json::from_str::<
                        std::collections::BTreeMap<String, String>,
                    >(&extra_json)
                {
                    for (k, v) in map {
                        if !k.trim().is_empty() && !v.is_empty() {
                            write_adif_field(&mut writer, &k.to_ascii_uppercase(), &v)?;
                        }
                    }
                }
            }

            writeln!(writer, "<EOR>")?;
            count += 1;
        }
        Ok(count)
    }
}

/// A source ID identifies a record through edits; a fallback match must be unique to the second.
fn find_qso_id(
    tx: &rusqlite::Transaction<'_>,
    record: &QsoRecord,
    minute_key: &str,
) -> Result<Option<i64>, StorageError> {
    if let Some(uid) = record.valid_source_uid() {
        if matches!(
            record.source_app.as_str(),
            "n1mm" | "adif_udp" | "adif_import" | "jtdx"
        ) {
            // The ADIF decoders carry APP_N1MM_ID. The transport name is not part of that ID.
            let mut stmt = tx.prepare_cached(
                "SELECT id FROM qsos WHERE source_uid = ?1
                 AND source_app IN ('n1mm', 'adif_udp', 'adif_import', 'jtdx') LIMIT 2",
            )?;
            let mut rows = stmt.query([uid])?;
            let id = rows.next()?.map(|row| row.get(0)).transpose()?;
            if rows.next()?.is_some() {
                return Err(StorageError::AmbiguousQso);
            }
            return Ok(id);
        }
        return Ok(tx
            .query_row(
                "SELECT id FROM qsos WHERE source_app = ?1 AND source_uid = ?2",
                params![record.source_app, uid],
                |row| row.get(0),
            )
            .optional()?);
    }

    let mut stmt = tx.prepare_cached(
        "SELECT id, time_on_utc, mode, submode FROM qsos WHERE dedup_key IN (?1, ?2)",
    )?;
    let legacy_key = record.legacy_digital_dedup_key();
    let mode_key = ham_core::contact_mode_key(&record.mode, record.submode.as_deref());
    let mut rows = stmt.query(params![minute_key, legacy_key])?;
    let mut matched = None;
    while let Some(row) = rows.next()? {
        let time: String = row.get(1)?;
        let mode: String = row.get(2)?;
        let submode: Option<String> = row.get(3)?;
        if same_qso_second(&time, &record.time_on_utc)
            && ham_core::contact_mode_key(&mode, submode.as_deref()) == mode_key
        {
            if matched.is_some() {
                return Err(StorageError::AmbiguousQso);
            }
            matched = Some(row.get(0)?);
        }
    }
    Ok(matched)
}

fn same_qso_second(left: &str, right: &str) -> bool {
    left == right
        || (left.len() == 4 && right.strip_suffix("00") == Some(left))
        || (right.len() == 4 && left.strip_suffix("00") == Some(right))
}

fn adjust_stat(
    tx: &rusqlite::Transaction<'_>,
    date: &str,
    band: &str,
    mode: &str,
    delta: i64,
) -> Result<(), rusqlite::Error> {
    if delta > 0 {
        tx.execute(
            "INSERT INTO stats_daily_band_mode (qso_date_utc, band, mode, qso_count)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(qso_date_utc, band, mode)
             DO UPDATE SET qso_count = qso_count + ?4",
            params![date, band, mode, delta],
        )?;
    } else if delta < 0 {
        tx.execute(
            "UPDATE stats_daily_band_mode
             SET qso_count = MAX(0, qso_count + ?4)
             WHERE qso_date_utc = ?1 AND band = ?2 AND mode = ?3",
            params![date, band, mode, delta],
        )?;
    }
    Ok(())
}

fn write_adif_field<W: Write>(writer: &mut W, tag: &str, value: &str) -> std::io::Result<()> {
    write!(writer, "<{tag}:{}>{value}", value.len())
}

#[derive(Debug)]
struct ExistingImportRow {
    id: i64,
    station_callsign: Option<String>,
    operator: Option<String>,
    my_gridsquare: Option<String>,
    qso_date_utc: String,
    time_on_utc: String,
    qso_date_off_utc: Option<String>,
    time_off_utc: Option<String>,
    band: String,
    freq_mhz: Option<f64>,
    mode: String,
    submode: Option<String>,
    rst_sent: Option<String>,
    rst_rcvd: Option<String>,
    tx_pwr: Option<f64>,
    gridsquare: Option<String>,
    contest_name: Option<String>,
    stx: Option<String>,
    srx: Option<String>,
    comment: Option<String>,
    extra_adif_json: Option<String>,
    is_deleted: i64,
    revision: i64,
    callsign: String,
}

fn nonblank_text(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.trim().is_empty())
}

fn supplement_text<'a>(existing: Option<&str>, incoming: Option<&'a str>) -> Option<&'a str> {
    if nonblank_text(existing).is_some() {
        None
    } else {
        nonblank_text(incoming)
    }
}

fn text_merge(existing: &Option<String>, incoming: &Option<String>) -> (bool, bool) {
    let incoming = incoming.as_deref().map(str::trim).filter(|v| !v.is_empty());
    let Some(incoming) = incoming else {
        return (false, false);
    };
    match existing.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        None => (true, false),
        Some(old) if old == incoming => (false, false),
        Some(_) => (false, true),
    }
}

fn num_merge(existing: Option<f64>, incoming: Option<f64>, eps: f64) -> (bool, bool) {
    let Some(incoming) = incoming else {
        return (false, false);
    };
    match existing {
        None => (true, false),
        Some(old) if (old - incoming).abs() <= eps => (false, false),
        Some(_) => (false, true),
    }
}

/// 返回 (是否有需要补充的新字段, 是否与已有字段冲突, 合并后的 extra_adif_json)
fn compare_import_row(
    old: &ExistingImportRow,
    record: &QsoRecord,
    incoming_extra: Option<&str>,
) -> (bool, bool, Option<String>) {
    let mut changed = old.is_deleted != 0;
    let mut conflict = false;
    for (c, x) in [
        text_merge(&old.station_callsign, &record.station_callsign),
        text_merge(&old.operator, &record.operator),
        text_merge(&old.my_gridsquare, &record.my_gridsquare),
        text_merge(&old.qso_date_off_utc, &record.qso_date_off_utc),
        text_merge(&old.time_off_utc, &record.time_off_utc),
        text_merge(&old.submode, &record.submode),
        text_merge(&old.rst_sent, &record.rst_sent),
        text_merge(&old.rst_rcvd, &record.rst_rcvd),
        text_merge(&old.gridsquare, &record.gridsquare),
        text_merge(&old.contest_name, &record.contest_name),
        text_merge(&old.stx, &record.stx),
        text_merge(&old.srx, &record.srx),
        text_merge(&old.comment, &record.comment),
    ] {
        changed |= c;
        conflict |= x;
    }
    for (c, x) in [
        num_merge(old.freq_mhz, record.freq_mhz, 0.000_000_5),
        num_merge(old.tx_pwr, record.tx_pwr, 0.001),
    ] {
        changed |= c;
        conflict |= x;
    }
    // 核心身份字段若与同指纹已有记录不同，视为冲突而不覆盖旧日志
    if old.qso_date_utc != record.qso_date_utc
        || old.band != record.band
        || ham_core::contact_mode_key(&old.mode, old.submode.as_deref())
            != ham_core::contact_mode_key(&record.mode, record.submode.as_deref())
        || !old.callsign.eq_ignore_ascii_case(&record.callsign)
        || !same_qso_second(&old.time_on_utc, &record.time_on_utc)
    {
        conflict = true;
    }

    let mut old_extra = old
        .extra_adif_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<std::collections::BTreeMap<String, String>>(s).ok())
        .unwrap_or_default();
    let new_extra = incoming_extra
        .and_then(|s| serde_json::from_str::<std::collections::BTreeMap<String, String>>(s).ok())
        .unwrap_or_default();
    for (k, v) in new_extra {
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match old_extra
            .get(&k)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            None => {
                old_extra.insert(k, v.to_string());
                changed = true;
            }
            Some(existing) if existing == v => {}
            Some(_) => conflict = true,
        }
    }
    let merged_extra = if old_extra.is_empty() {
        None
    } else {
        serde_json::to_string(&old_extra).ok()
    };
    (changed && !conflict, conflict, merged_extra)
}

fn payload_json_for_qso(
    tx: &rusqlite::Transaction<'_>,
    qso_id: i64,
) -> Result<Option<String>, StorageError> {
    let payload: Option<String> = tx
        .query_row(
            "SELECT json_object(
                'dedup_key', dedup_key,
                'station_callsign', station_callsign,
                'operator', operator,
                'my_gridsquare', my_gridsquare,
                'callsign', callsign,
                'qso_date_utc', qso_date_utc,
                'time_on_utc', time_on_utc,
                'band', band,
                'freq_mhz', freq_mhz,
                'mode', mode,
                'submode', submode,
                'rst_sent', rst_sent,
                'rst_rcvd', rst_rcvd,
                'gridsquare', gridsquare,
                'contest_name', contest_name,
                'comment', comment,
                'extra_adif_json', extra_adif_json
             ) FROM qsos WHERE id = ?1",
            params![qso_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(payload)
}

fn sanitize_listener_runtime(raw: &serde_json::Value) -> serde_json::Value {
    let Some(items) = raw.as_array() else {
        return serde_json::json!([]);
    };
    let sanitized: Vec<serde_json::Value> = items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let state_kind = obj.get("state")?.as_object()?.keys().next()?.clone();
            Some(serde_json::json!({
                "listener_id": obj.get("listener_id").and_then(|v| v.as_str()),
                "state_kind": state_kind,
                "total_packets": obj.get("total_packets").and_then(|v| v.as_u64()),
                "qso_packets": obj.get("qso_packets").and_then(|v| v.as_u64()),
                "telemetry_packets": obj.get("telemetry_packets").and_then(|v| v.as_u64()),
                "decode_errors": obj.get("decode_errors").and_then(|v| v.as_u64()),
            }))
        })
        .collect();
    serde_json::Value::Array(sanitized)
}

fn extract_http_status(raw: &str) -> Option<u16> {
    let lower = raw.to_ascii_lowercase();
    let idx = lower.find("http ")?;
    let digits: String = lower[idx + 5..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits
        .parse::<u16>()
        .ok()
        .filter(|s| (100..600).contains(s))
}

fn classify_error_category(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if let Some(code) = extract_http_status(raw) {
        return match code {
            401 | 403 => "auth_error",
            429 => "rate_limited",
            500..=599 => "server_error",
            _ => "http_error",
        };
    }
    if lower.contains("timeout") || lower.contains("timed out") {
        "timeout"
    } else if lower.contains("auth") || lower.contains("token") || lower.contains("password") {
        "auth_error"
    } else if lower.contains("network") || lower.contains("connect") || lower.contains("dns") {
        "network_error"
    } else if lower.contains("crypto") || lower.contains("decrypt") || lower.contains("encrypt") {
        "crypto_error"
    } else if lower.contains("unknown dedup") || lower.contains("omitted") {
        "plugin_protocol_error"
    } else {
        "other_error"
    }
}

/// 对错误字符串执行敏感片段脱敏（过滤 URL 查询参数及疑似 Bearer / Token / Password / Key 值）
pub fn sanitize_error_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for token in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let lower = token.to_ascii_lowercase();
        if lower.contains("token=")
            || lower.contains("password=")
            || lower.contains("api=")
            || lower.contains("key=")
            || lower.contains("authorization")
            || lower.starts_with("bearer")
        {
            out.push_str("[REDACTED]");
        } else if let Some(q_idx) = token.find('?') {
            out.push_str(&token[..q_idx]);
            out.push_str("?[REDACTED]");
        } else {
            out.push_str(token);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_qso(call: &str, band: &str) -> QsoRecord {
        QsoRecord {
            source_uid: Some("uid-1".into()),
            station_callsign: Some("BG7ZA".into()),
            operator: None,
            my_gridsquare: None,
            callsign: call.into(),
            qso_date_utc: "20261218".into(),
            time_on_utc: "081530".into(),
            qso_date_off_utc: None,
            time_off_utc: None,
            band: band.into(),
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
        }
    }

    #[test]
    fn filtered_query_supports_band_mode_source_date_and_since() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut first = sample_qso("JA1ABC", "20M");
        first.source_uid = Some("uid-a".into());
        let mut second = sample_qso("BG7ZAG", "40M");
        second.source_uid = Some("uid-b".into());
        second.mode = "SSB".into();
        second.qso_date_utc = "20261219".into();
        second.source_app = "n1mm".into();
        let first_id = storage.upsert_qso(&first, 100).unwrap();
        let second_id = storage.upsert_qso(&second, 200).unwrap();

        let page = storage
            .query_qsos_filtered(
                &QsoFilter {
                    band: Some("20m".into()),
                    ..Default::default()
                },
                0,
                10,
            )
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, first_id);

        let page = storage
            .query_qsos_filtered(
                &QsoFilter {
                    mode: Some("SSB".into()),
                    source_app: Some("n1mm".into()),
                    date_from: Some("20261219".into()),
                    date_to: Some("20261219".into()),
                    ..Default::default()
                },
                0,
                10,
            )
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, second_id);

        let page = storage
            .query_qsos_filtered(
                &QsoFilter {
                    query: "zag".into(),
                    ..Default::default()
                },
                0,
                10,
            )
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, second_id);

        let page = storage
            .query_qsos_filtered(
                &QsoFilter {
                    since_ms: Some(150),
                    ..Default::default()
                },
                0,
                10,
            )
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, second_id);

        assert_eq!(
            storage.distinct_qso_bands().unwrap(),
            vec!["20M".to_string(), "40M".to_string()]
        );
        assert_eq!(
            storage.distinct_qso_modes().unwrap(),
            vec!["FT8".to_string(), "SSB".to_string()]
        );
    }

    #[test]
    fn legacy_mfsk_key_matches_only_the_equivalent_digital_submode() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut record = sample_qso("JA1ABC", "20M");
        record.source_uid = None;
        record.mode = "MFSK".into();
        record.submode = Some("FT4".into());
        let id = storage.upsert_qso(&record, 1).unwrap();
        storage
            .conn
            .execute(
                "UPDATE qsos SET dedup_key = ?1 WHERE id = ?2",
                params![record.legacy_digital_dedup_key().unwrap(), id],
            )
            .unwrap();
        let mut plain = record.clone();
        plain.submode = None;
        let plain_id = storage.upsert_qso(&plain, 2).unwrap();
        assert_ne!(id, plain_id);
        let native = QsoRecord {
            mode: "FT4".into(),
            submode: None,
            ..record
        };
        assert_eq!(storage.upsert_qso(&native, 3).unwrap(), id);
        assert_eq!(storage.upsert_qso(&plain, 4).unwrap(), plain_id);
        assert_eq!(storage.count_active_qsos().unwrap(), 2);
    }

    #[test]
    fn legacy_blank_source_ids_are_removed_without_changing_record_identity() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut first = sample_qso("JA1ABC", "20M");
        first.source_uid = Some(" \t\u{3000} ".into());
        let first_id = storage.upsert_qso(&first, 1).unwrap();
        storage
            .conn
            .execute(
                "UPDATE qsos SET source_uid = ?1 WHERE id = ?2",
                params![first.source_uid, first_id],
            )
            .unwrap();
        let valid_id = storage
            .upsert_qso(
                &QsoRecord {
                    source_uid: Some("valid".into()),
                    ..sample_qso("JA1XYZ", "20M")
                },
                2,
            )
            .unwrap();
        let mut storage = Storage::init(storage.conn).unwrap();
        let id_for = |id| {
            storage
                .conn
                .query_row("SELECT source_uid FROM qsos WHERE id = ?1", [id], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .unwrap()
        };
        assert_eq!(id_for(first_id), None);
        assert_eq!(id_for(valid_id).as_deref(), Some("valid"));
        assert_eq!(storage.upsert_qso(&first, 3).unwrap(), first_id);
        assert_eq!(storage.count_active_qsos().unwrap(), 2);
    }

    #[test]
    fn qcs_migration_keeps_one_confirmed_owner_of_a_legacy_key() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_plugin_config("qcs-pat", "1", true, true, 1)
            .unwrap();
        let mut record = sample_qso("JA1ABC", "20M");
        record.source_uid = Some("first".into());
        let (first, _) = storage
            .upsert_qso_and_enqueue(&record, SyncEventType::Upsert, 2)
            .unwrap();
        record.source_uid = Some("second".into());
        let (second, _) = storage
            .upsert_qso_and_enqueue(&record, SyncEventType::Upsert, 3)
            .unwrap();
        let tasks = storage.claim_due_outbox("qcs-pat", 4, 2).unwrap();
        storage
            .mark_outbox_synced(tasks[1].id, tasks[1].target_revision, None, 5)
            .unwrap();
        let legacy_key = record.dedup_key();
        storage
            .conn
            .execute_batch("ALTER TABLE qsos DROP COLUMN qcs_identity;")
            .unwrap();
        let mut storage = Storage::init(storage.conn).unwrap();
        storage.recover_inflight_outbox(6).unwrap();
        let pending = storage.claim_due_outbox("qcs-pat", 7, 1).unwrap().remove(0);
        assert_eq!(pending.qso_id, first);
        assert!(pending.qcs_identity.starts_with("qso:"));
        let preserved: String = storage
            .conn
            .query_row(
                "SELECT qcs_identity FROM qsos WHERE id = ?1",
                [second],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, legacy_key);
    }

    #[test]
    fn upsert_deduplicates_and_exports_adif() {
        let mut storage = Storage::open_in_memory().expect("in-memory db");
        let qso = sample_qso("JA1ABC", "20M");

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

    #[test]
    fn band_change_and_soft_delete_maintain_stats_accurately() {
        let mut storage = Storage::open_in_memory().unwrap();
        let qso_20m = sample_qso("JA1ABC", "20M");
        storage
            .apply_qso_event(&qso_20m, SyncEventType::Upsert, 1000)
            .unwrap();
        assert_eq!(storage.count_active_qsos().unwrap(), 1);
        assert_eq!(storage.load_band_mode_stats(10).unwrap()[0].band, "20M");

        // 同源修改波段 20M -> 40M，旧波段 -1、新波段 +1
        let qso_40m = sample_qso("JA1ABC", "40M");
        storage
            .apply_qso_event(&qso_40m, SyncEventType::Upsert, 2000)
            .unwrap();
        let stats = storage.load_band_mode_stats(10).unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].band, "40M");
        assert_eq!(stats[0].count, 1);

        // 软删除 -> 活跃数归 0，统计归 0
        storage
            .apply_qso_event(&qso_40m, SyncEventType::Delete, 3000)
            .unwrap();
        assert_eq!(storage.count_active_qsos().unwrap(), 0);
        assert!(storage.load_band_mode_stats(10).unwrap().is_empty());
    }

    #[test]
    fn frame_dedup_drops_duplicates_within_window_and_purges_old() {
        let storage = Storage::open_in_memory().unwrap();
        assert!(
            !storage
                .check_and_record_frame_dedup("h1", "n1mm", 1000, 5000)
                .unwrap()
        );
        assert!(
            storage
                .check_and_record_frame_dedup("h1", "n1mm", 3000, 5000)
                .unwrap()
        );
        // 超出窗口后重新放行
        assert!(
            !storage
                .check_and_record_frame_dedup("h1", "n1mm", 9000, 5000)
                .unwrap()
        );
        assert_eq!(storage.purge_expired_dedup_frames(10_000).unwrap(), 1);
    }

    #[test]
    fn adif_export_filters_and_outputs_extended_fields() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut q1 = sample_qso("JA1ABC", "20M");
        q1.source_app = "n1mm".into();
        q1.contest_name = Some("CQWWCW".into());
        q1.extra_adif.insert("SAT_NAME".into(), "AO-7".into());
        storage.upsert_qso(&q1, 1000).unwrap();

        let mut q2 = sample_qso("BH1XYZ", "40M");
        q2.source_uid = Some("uid-2".into());
        q2.source_app = "jtdx".into();
        q2.qso_date_utc = "20261219".into();
        storage.upsert_qso(&q2, 2000).unwrap();

        let mut buf = Vec::new();
        let n = storage
            .export_adif_with_options(
                &mut buf,
                &AdifExportOptions {
                    source_app: Some("n1mm".into()),
                    include_extra_fields: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(n, 1);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("<CALL:6>JA1ABC"));
        assert!(text.contains("<CONTEST_ID:6>CQWWCW"));
        assert!(text.contains("<SAT_NAME:4>AO-7"));
        assert!(!text.contains("BH1XYZ"));
    }

    #[test]
    fn batch_import_deduplicates_and_optionally_enqueues() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_plugin_config("qcs-pat", "0.1.0", true, true, 1000)
            .unwrap();

        let q1 = sample_qso("JA1ABC", "20M");
        let mut q2 = sample_qso("BH1XYZ", "40M");
        q2.source_uid = None;

        let r1 = storage
            .import_qsos_batch(&[q1.clone(), q2], true, 2000)
            .unwrap();
        assert_eq!(
            r1,
            BatchImportReport {
                inserted: 2,
                merged: 0,
                unchanged: 0,
                conflicts: 0,
                enqueued: 2
            }
        );

        let r2 = storage.import_qsos_batch(&[q1], false, 3000).unwrap();
        assert_eq!(
            r2,
            BatchImportReport {
                inserted: 0,
                merged: 0,
                unchanged: 1,
                conflicts: 0,
                enqueued: 0
            }
        );
        assert_eq!(storage.count_active_qsos().unwrap(), 2);
    }

    #[test]
    fn batch_import_merges_missing_fields_and_skips_conflicts() {
        let mut storage = Storage::open_in_memory().unwrap();
        let mut original = sample_qso("JA1ABC", "20M");
        original.comment = None;
        original.gridsquare = None;
        storage.upsert_qso(&original, 1000).unwrap();

        // 补充缺失字段 -> 合并
        let mut richer = original.clone();
        richer.comment = Some("first contact".into());
        richer.gridsquare = Some("PM95".into());
        let merged = storage
            .import_qsos_batch(std::slice::from_ref(&richer), false, 2000)
            .unwrap();
        assert_eq!(merged.merged, 1);
        assert_eq!(merged.unchanged, 0);
        assert_eq!(merged.conflicts, 0);

        // 再次导入相同内容 -> unchanged
        let same_rich = storage
            .import_qsos_batch(&[richer.clone()], false, 3000)
            .unwrap();
        assert_eq!(same_rich.unchanged, 1);
        // 缺少字段的旧记录不覆盖、不冲突
        let sparse = storage
            .import_qsos_batch(&[original.clone()], false, 3500)
            .unwrap();
        assert_eq!((sparse.merged, sparse.conflicts), (0, 0));

        // 与现有字段冲突 -> 跳过且保留旧值
        let mut conflict = original;
        conflict.comment = Some("different comment".into());
        let conflicted = storage.import_qsos_batch(&[conflict], false, 4000).unwrap();
        assert_eq!(conflicted.conflicts, 1);
        assert_eq!(conflicted.merged, 0);
        let detail = storage.query_qsos_page("JA1ABC", 0, 10).unwrap();
        assert_eq!(detail.total, 1);
    }

    #[test]
    fn paging_search_detail_and_sanitized_diagnostics_work() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_plugin_config("qcs-pat", "0.1.0", true, true, 1000)
            .unwrap();

        let mut q1 = sample_qso("JA1AAA", "20M");
        q1.source_uid = Some("u1".into());
        let (id1, _) = storage
            .upsert_qso_and_enqueue(&q1, SyncEventType::Upsert, 1000)
            .unwrap();

        let mut q2 = sample_qso("BH1BBB", "40M");
        q2.source_uid = Some("u2".into());
        q2.qso_date_utc = "20261223".into();
        let (id2, _) = storage
            .upsert_qso_and_enqueue(&q2, SyncEventType::Upsert, 2000)
            .unwrap();

        // 模拟一条带敏感参数报错的死信记录，验证诊断包脱敏
        let tasks = storage.claim_due_outbox("qcs-pat", 2000, 10).unwrap();
        assert_eq!(tasks.len(), 2);
        storage
            .mark_outbox_synced(tasks[0].id, 1, Some("qcs-99"), 2500)
            .unwrap();
        storage
            .mark_outbox_dead_letter(
                tasks[1].id,
                "failed https://clublog.org/api?password={{SECRET_7c82w4c3}}&api=MYKEY token=XYZ",
                2500,
            )
            .unwrap();

        // 全库搜索 + 分页
        let page = storage.query_qsos_page("BH1", 0, 10).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, id2);
        assert_eq!(page.items[0].failed_sites, 1);

        // 单条详情含各站点推送明细
        let detail = storage.load_qso_detail(id1).unwrap().expect("detail");
        assert_eq!(detail.callsign, "JA1AAA");
        assert_eq!(detail.site_statuses.len(), 1);
        assert_eq!(detail.site_statuses[0].status, "synced");
        assert_eq!(
            detail.site_statuses[0].remote_ref_id.as_deref(),
            Some("qcs-99")
        );

        // 脱敏诊断包绝不含敏感值与呼号
        let diag = storage
            .export_sanitized_diagnostics(serde_json::json!([]), "0.1.0", 3000)
            .unwrap();
        let diag_str = String::from_utf8(diag).unwrap();
        assert!(!diag_str.contains("{{SECRET_7c82w4c3}}"));
        assert!(!diag_str.contains("MYKEY"));
        assert!(!diag_str.contains("XYZ"));
        assert!(!diag_str.contains("BH1BBB"));
        assert!(!diag_str.contains("failed https://"));
        assert!(diag_str.contains("\"error_category\""));
    }
}
