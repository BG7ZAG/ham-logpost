use crate::{Storage, StorageError};
use ham_core::{QsoRecord, SyncEventType};
use rusqlite::params;

#[derive(Debug, Clone)]
pub struct PluginRow {
    pub plugin_id: String,
    pub version: String,
    pub enabled: bool,
    pub auto_push: bool,
}

#[derive(Debug, Clone)]
pub struct OutboxTask {
    pub id: i64,
    pub qso_id: i64,
    pub plugin_id: String,
    pub event_type: SyncEventType,
    pub target_revision: i64,
    pub attempts: u32,
    pub remote_ref_id: Option<String>,
    pub dedup_key: String,
    pub callsign: String,
    pub qso_date_utc: String,
    pub time_on_utc: String,
    pub band: String,
    pub freq_mhz: Option<f64>,
    pub mode: String,
    pub submode: Option<String>,
    pub station_callsign: Option<String>,
    pub operator: Option<String>,
    pub my_gridsquare: Option<String>,
    pub rst_sent: Option<String>,
    pub rst_rcvd: Option<String>,
    pub gridsquare: Option<String>,
    pub contest_name: Option<String>,
    pub comment: Option<String>,
    pub extra_adif_json: Option<String>,
}

impl Storage {
    /// 设置全局自动推送开关（默认 true）
    pub fn set_global_auto_push(&self, enabled: bool, now_ms: i64) -> Result<(), StorageError> {
        let val = if enabled { "true" } else { "false" };
        self.conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at_ms)
             VALUES ('global_auto_push', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
            params![val, now_ms],
        )?;
        Ok(())
    }

    pub fn is_global_auto_push(&self) -> Result<bool, StorageError> {
        let res: Result<String, _> = self.conn.query_row(
            "SELECT value_json FROM app_settings WHERE key = 'global_auto_push'",
            [],
            |row| row.get(0),
        );
        match res {
            Ok(v) => Ok(v.trim() != "false"),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// 注册或更新插件的开关配置
    pub fn upsert_plugin_config(
        &self,
        plugin_id: &str,
        version: &str,
        enabled: bool,
        auto_push: bool,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO plugins (plugin_id, version, enabled, auto_push, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(plugin_id) DO UPDATE SET
                version = excluded.version,
                enabled = excluded.enabled,
                auto_push = excluded.auto_push,
                updated_at_ms = excluded.updated_at_ms",
            params![plugin_id, version, enabled as i64, auto_push as i64, now_ms],
        )?;
        Ok(())
    }

    /// 落库 QSO，并在全局与插件自动推送开关均开启时写入 sync_outbox
    pub fn upsert_qso_and_enqueue(
        &mut self,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
    ) -> Result<(i64, usize), StorageError> {
        let qso_id = self.upsert_qso(record, now_ms)?;
        if !self.is_global_auto_push()? {
            return Ok((qso_id, 0));
        }

        let revision: i64 = self.conn.query_row(
            "SELECT revision FROM qsos WHERE id = ?1",
            params![qso_id],
            |row| row.get(0),
        )?;
        let ev_str = match event_type {
            SyncEventType::Upsert => "upsert",
            SyncEventType::Delete => "delete",
        };

        let enqueued = self.conn.execute(
            "INSERT INTO sync_outbox (qso_id, plugin_id, event_type, target_revision, status, updated_at_ms)
             SELECT ?1, plugin_id, ?2, ?3, 'pending', ?4
             FROM plugins
             WHERE enabled = 1 AND auto_push = 1
             ON CONFLICT(qso_id, plugin_id) DO UPDATE SET
                event_type = excluded.event_type,
                target_revision = excluded.target_revision,
                status = 'pending',
                next_retry_ms = 0,
                updated_at_ms = excluded.updated_at_ms",
            params![qso_id, ev_str, revision, now_ms],
        )?;
        Ok((qso_id, enqueued))
    }

    /// 手动推送：将指定（或全部已启用）插件尚未同步的本地 QSO 批量加入 Outbox
    pub fn enqueue_manual_push(
        &self,
        plugin_id: Option<&str>,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        let count = if let Some(pid) = plugin_id {
            self.conn.execute(
                "INSERT INTO sync_outbox (qso_id, plugin_id, event_type, target_revision, status, updated_at_ms)
                 SELECT q.id, p.plugin_id, 'upsert', q.revision, 'pending', ?2
                 FROM qsos q
                 JOIN plugins p ON p.plugin_id = ?1 AND p.enabled = 1
                 LEFT JOIN sync_outbox o ON o.qso_id = q.id AND o.plugin_id = p.plugin_id
                 WHERE q.is_deleted = 0
                   AND (o.id IS NULL OR o.synced_revision < q.revision OR o.status = 'dead_letter')
                 ON CONFLICT(qso_id, plugin_id) DO UPDATE SET
                    event_type = 'upsert',
                    target_revision = excluded.target_revision,
                    status = 'pending',
                    next_retry_ms = 0,
                    updated_at_ms = excluded.updated_at_ms",
                params![pid, now_ms],
            )?
        } else {
            self.conn.execute(
                "INSERT INTO sync_outbox (qso_id, plugin_id, event_type, target_revision, status, updated_at_ms)
                 SELECT q.id, p.plugin_id, 'upsert', q.revision, 'pending', ?1
                 FROM qsos q
                 JOIN plugins p ON p.enabled = 1
                 LEFT JOIN sync_outbox o ON o.qso_id = q.id AND o.plugin_id = p.plugin_id
                 WHERE q.is_deleted = 0
                   AND (o.id IS NULL OR o.synced_revision < q.revision OR o.status = 'dead_letter')
                 ON CONFLICT(qso_id, plugin_id) DO UPDATE SET
                    event_type = 'upsert',
                    target_revision = excluded.target_revision,
                    status = 'pending',
                    next_retry_ms = 0,
                    updated_at_ms = excluded.updated_at_ms",
                params![now_ms],
            )?
        };
        Ok(count)
    }

    /// 拉取某插件到期可推送的任务并置为 inflight
    pub fn claim_due_outbox(
        &mut self,
        plugin_id: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<OutboxTask>, StorageError> {
        let tx = self.conn.transaction()?;
        let mut stmt = tx.prepare(
            "SELECT o.id, o.qso_id, o.plugin_id, o.event_type, o.target_revision, o.attempts, o.remote_ref_id,
                    q.dedup_key, q.callsign, q.qso_date_utc, q.time_on_utc, q.band, q.freq_mhz,
                    q.mode, q.submode, q.station_callsign, q.operator, q.my_gridsquare,
                    q.rst_sent, q.rst_rcvd, q.gridsquare, q.contest_name, q.comment, q.extra_adif_json
             FROM sync_outbox o
             JOIN qsos q ON q.id = o.qso_id
             JOIN plugins p ON p.plugin_id = o.plugin_id AND p.enabled = 1
             WHERE o.plugin_id = ?1
               AND o.status IN ('pending', 'retry')
               AND o.next_retry_ms <= ?2
             ORDER BY o.id ASC
             LIMIT ?3",
        )?;

        let rows = stmt.query_map(params![plugin_id, now_ms, limit as i64], |row| {
            let ev_str: String = row.get(3)?;
            let event_type = if ev_str == "delete" {
                SyncEventType::Delete
            } else {
                SyncEventType::Upsert
            };
            Ok(OutboxTask {
                id: row.get(0)?,
                qso_id: row.get(1)?,
                plugin_id: row.get(2)?,
                event_type,
                target_revision: row.get(4)?,
                attempts: row.get::<_, i64>(5)? as u32,
                remote_ref_id: row.get(6)?,
                dedup_key: row.get(7)?,
                callsign: row.get(8)?,
                qso_date_utc: row.get(9)?,
                time_on_utc: row.get(10)?,
                band: row.get(11)?,
                freq_mhz: row.get(12)?,
                mode: row.get(13)?,
                submode: row.get(14)?,
                station_callsign: row.get(15)?,
                operator: row.get(16)?,
                my_gridsquare: row.get(17)?,
                rst_sent: row.get(18)?,
                rst_rcvd: row.get(19)?,
                gridsquare: row.get(20)?,
                contest_name: row.get(21)?,
                comment: row.get(22)?,
                extra_adif_json: row.get(23)?,
            })
        })?;

        let mut tasks = Vec::new();
        for r in rows {
            tasks.push(r?);
        }
        drop(stmt);

        for task in &tasks {
            tx.execute(
                "UPDATE sync_outbox SET status = 'inflight', attempts = attempts + 1, updated_at_ms = ?1 WHERE id = ?2",
                params![now_ms, task.id],
            )?;
        }
        tx.commit()?;
        Ok(tasks)
    }

    /// 条件回写 synced：仅当 target_revision 未在推送期间被修订递增时才置为 synced
    pub fn mark_outbox_synced(
        &self,
        outbox_id: i64,
        pushed_revision: i64,
        remote_ref_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE sync_outbox
             SET status = CASE WHEN target_revision = ?2 THEN 'synced' ELSE 'pending' END,
                 synced_revision = MAX(synced_revision, ?2),
                 remote_ref_id = COALESCE(?3, remote_ref_id),
                 last_error = NULL,
                 updated_at_ms = ?4
             WHERE id = ?1",
            params![outbox_id, pushed_revision, remote_ref_id, now_ms],
        )?;
        Ok(())
    }

    pub fn mark_outbox_retry(
        &self,
        outbox_id: i64,
        next_retry_ms: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE sync_outbox
             SET status = 'retry', next_retry_ms = ?2, last_error = ?3, updated_at_ms = ?4
             WHERE id = ?1",
            params![outbox_id, next_retry_ms, reason, now_ms],
        )?;
        Ok(())
    }

    pub fn mark_outbox_dead_letter(
        &self,
        outbox_id: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.conn.execute(
            "UPDATE sync_outbox
             SET status = 'dead_letter', last_error = ?2, updated_at_ms = ?3
             WHERE id = ?1",
            params![outbox_id, reason, now_ms],
        )?;
        Ok(())
    }
}
