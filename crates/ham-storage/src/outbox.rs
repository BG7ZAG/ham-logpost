use crate::{Storage, StorageError, payload_json_for_qso};
use ham_core::{QsoRecord, SyncEventType};
use rusqlite::{OptionalExtension, params};

#[derive(Debug, Clone)]
pub struct PluginRow {
    pub plugin_id: String,
    pub version: String,
    pub enabled: bool,
    pub auto_push: bool,
}

#[derive(Debug, Clone)]
pub struct FailedOutboxItem {
    pub outbox_id: i64,
    pub plugin_id: String,
    pub callsign: String,
    pub band: String,
    pub mode: String,
    pub status: String,
    pub attempts: u32,
    pub last_error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginSyncSummary {
    pub plugin_id: String,
    pub pending_count: usize,
    pub failed_count: usize,
    pub synced_count: usize,
    pub last_synced_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct OutboxTask {
    pub id: i64,
    pub qso_id: i64,
    pub qcs_identity: String,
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
        Self::global_auto_push_enabled(&self.conn)
    }

    pub(crate) fn global_auto_push_enabled(
        conn: &rusqlite::Connection,
    ) -> Result<bool, StorageError> {
        let value: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = 'global_auto_push'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.is_none_or(|value| !matches!(value.trim(), "false" | "\"false\"")))
    }

    /// 读取已持久化的所有插件开关状态
    pub fn load_plugin_configs(&self) -> Result<Vec<PluginRow>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT plugin_id, version, enabled, auto_push FROM plugins ORDER BY plugin_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PluginRow {
                plugin_id: r.get(0)?,
                version: r.get(1)?,
                enabled: r.get::<_, i64>(2)? != 0,
                auto_push: r.get::<_, i64>(3)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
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

    /// 单独设置某个已启用站点的自动推送开关，保持站点启用状态不变；返回是否命中已启用站点
    pub fn set_plugin_auto_push(
        &self,
        plugin_id: &str,
        auto_push: bool,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let changed = self.conn.execute(
            "UPDATE plugins SET auto_push = ?2, updated_at_ms = ?3
             WHERE plugin_id = ?1 AND enabled = 1",
            params![plugin_id, auto_push as i64, now_ms],
        )?;
        Ok(changed > 0)
    }

    /// 去重标记、通联与队列在同一个事务内提交。
    pub fn ingest_qso_with_frame_dedup(
        &mut self,
        frame_hash: &str,
        listener_id: &str,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
        window_ms: i64,
    ) -> Result<Option<(i64, usize)>, StorageError> {
        let tx = self.conn.transaction()?;
        let seen_at: Option<i64> = tx
            .query_row(
                "SELECT f.seen_at_ms FROM ingest_dedup_frames f
                 JOIN qsos q ON q.id = f.qso_id AND q.revision = f.qso_revision
                 WHERE f.payload_hash = ?1 AND f.listener_id = ?2",
                params![frame_hash, listener_id],
                |row| row.get(0),
            )
            .optional()?;
        if seen_at.is_some_and(|prev| now_ms.saturating_sub(prev) <= window_ms) {
            return Ok(None);
        }
        // A frame can represent a new edit after another event changed this QSO.
        let result = Self::apply_event_and_enqueue(&tx, record, event_type, now_ms)?;
        tx.execute(
            "INSERT INTO ingest_dedup_frames (payload_hash, listener_id, seen_at_ms, qso_id, qso_revision)
             VALUES (?1, ?2, ?3, NULLIF(?4, 0), (SELECT revision FROM qsos WHERE id = ?4))
             ON CONFLICT(payload_hash) DO UPDATE SET listener_id = excluded.listener_id,
                 seen_at_ms = excluded.seen_at_ms, qso_id = excluded.qso_id,
                 qso_revision = excluded.qso_revision",
            params![frame_hash, listener_id, now_ms, result.0],
        )?;
        tx.commit()?;
        Ok(Some(result))
    }

    pub fn upsert_qso_and_enqueue(
        &mut self,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
    ) -> Result<(i64, usize), StorageError> {
        let tx = self.conn.transaction()?;
        let result = Self::apply_event_and_enqueue(&tx, record, event_type, now_ms)?;
        tx.commit()?;
        Ok(result)
    }

    fn apply_event_and_enqueue(
        tx: &rusqlite::Transaction<'_>,
        record: &QsoRecord,
        event_type: SyncEventType,
        now_ms: i64,
    ) -> Result<(i64, usize), StorageError> {
        let extra = (!record.extra_adif.is_empty())
            .then(|| serde_json::to_string(&record.extra_adif))
            .transpose()?;
        let Some((id, changed)) = Self::apply_qso_event_in_tx(
            tx,
            record,
            event_type,
            now_ms,
            &record.dedup_key(),
            extra.as_deref(),
        )?
        else {
            return Ok((0, 0));
        };
        if !changed {
            return Ok((id, 0));
        }
        let revision: i64 = tx.query_row("SELECT revision FROM qsos WHERE id = ?1", [id], |r| {
            r.get(0)
        })?;
        let global_auto = Self::global_auto_push_enabled(tx)?;

        if event_type == SyncEventType::Delete {
            let queued = if global_auto {
                let payload = payload_json_for_qso(tx, id)?;
                tx.execute(
                    "UPDATE sync_outbox
                     SET event_type = 'delete', target_revision = ?2, manual = 0,
                         status = 'pending', payload_json = CASE WHEN json_type(synced_payload_json) = 'object'
                             THEN synced_payload_json ELSE ?3 END,
                         deferred_revision = NULL, deferred_payload_json = NULL,
                         next_retry_ms = 0, last_error = NULL, updated_at_ms = ?4
                     WHERE qso_id = ?1 AND (synced_revision > 0 OR claim_event = 'upsert')
                       AND plugin_id IN (SELECT plugin_id FROM plugins
                                         WHERE enabled = 1 AND supports_delete = 1 AND auto_push = 1)",
                    params![id, revision, payload, now_ms],
                )?
            } else {
                0
            };
            tx.execute(
                "UPDATE sync_outbox SET status = 'cancelled', payload_json = NULL,
                     deferred_revision = NULL, deferred_payload_json = NULL,
                     last_error = NULL, updated_at_ms = ?2
                 WHERE qso_id = ?1 AND event_type = 'upsert'",
                params![id, now_ms],
            )?;
            return Ok((id, queued));
        }

        let queued = if global_auto {
            Self::enqueue_auto_upsert(tx, id, revision, now_ms)?
        } else {
            0
        };
        Ok((id, queued))
    }

    pub(crate) fn enqueue_auto_upsert(
        tx: &rusqlite::Transaction<'_>,
        id: i64,
        revision: i64,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        let payload = payload_json_for_qso(tx, id)?;
        let deferred = tx.execute(
            "UPDATE sync_outbox SET deferred_revision = ?2, deferred_payload_json = ?3
             WHERE qso_id = ?1 AND manual = 1 AND event_type = 'upsert'
               AND status IN ('pending', 'retry', 'inflight')
               AND plugin_id IN (SELECT plugin_id FROM plugins WHERE enabled = 1 AND auto_push = 1)",
            params![id, revision, payload],
        )?;
        let ready = tx.execute(
            "INSERT INTO sync_outbox
                (qso_id, plugin_id, event_type, target_revision, manual, status, payload_json, updated_at_ms)
             SELECT ?1, plugin_id, 'upsert', ?2, 0, 'pending', ?3, ?4
             FROM plugins WHERE enabled = 1 AND auto_push = 1
             ON CONFLICT(qso_id, plugin_id) DO UPDATE SET
                event_type = 'upsert', target_revision = excluded.target_revision,
                manual = 0, status = 'pending', payload_json = excluded.payload_json,
                deferred_revision = NULL, deferred_payload_json = NULL,
                next_retry_ms = 0, last_error = NULL, updated_at_ms = excluded.updated_at_ms
             WHERE sync_outbox.manual = 0 OR sync_outbox.event_type = 'delete'
                OR sync_outbox.status NOT IN ('pending', 'retry', 'inflight')",
            params![id, revision, payload, now_ms],
        )?;
        Ok(ready + deferred)
    }

    /// 撤销尚未发出的远端删除。已发出的删除需要在结果返回后补传通联。
    pub(crate) fn cancel_delete_on_restore(
        tx: &rusqlite::Transaction<'_>,
        id: i64,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let payload = payload_json_for_qso(tx, id)?;
        tx.execute(
            "WITH snapshots AS (
                 SELECT id, COALESCE(
                     CASE WHEN json_type(synced_payload_json) = 'object' THEN synced_payload_json END,
                     CASE WHEN json_type(claim_payload_json) = 'object' THEN claim_payload_json END,
                     CASE WHEN json_type(payload_json) = 'object' THEN payload_json END
                 ) AS saved
                 FROM sync_outbox WHERE qso_id = ?1 AND event_type = 'delete'
             )
             UPDATE sync_outbox SET event_type = 'upsert', manual = 0,
                 status = CASE WHEN claim_event = 'delete' THEN 'pending' ELSE 'cancelled' END,
                 target_revision = CASE WHEN claim_event = 'delete' AND saved IS NOT NULL
                                        THEN synced_revision ELSE (SELECT revision FROM qsos WHERE id = ?1) END,
                 payload_json = CASE WHEN claim_event = 'delete' THEN COALESCE(saved, ?2) ELSE ?2 END,
                 next_retry_ms = 0, last_error = NULL, updated_at_ms = ?3
             FROM snapshots WHERE sync_outbox.id = snapshots.id",
            params![id, payload, now_ms],
        )?;
        Ok(())
    }

    pub fn set_plugin_supports_delete(
        &self,
        plugin_id: &str,
        supports_delete: bool,
    ) -> Result<(), StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE plugins SET supports_delete = ?2 WHERE plugin_id = ?1",
            params![plugin_id, supports_delete],
        )?;
        if !supports_delete {
            tx.execute(
                "UPDATE sync_outbox SET status = 'cancelled', last_error = NULL
                 WHERE plugin_id = ?1 AND event_type = 'delete' AND status != 'synced'",
                [plugin_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn recover_plugin_inflight_outbox(
        &self,
        plugin_id: &str,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        Ok(self.conn.execute(
            "UPDATE sync_outbox SET status = CASE WHEN status = 'inflight' THEN 'retry'
                    WHEN event_type = 'delete' AND synced_revision = 0 THEN 'cancelled' ELSE status END,
                 claim_event = NULL, claim_revision = NULL, claim_payload_json = NULL,
                 next_retry_ms = ?2 + 5000, updated_at_ms = ?2
             WHERE plugin_id = ?1 AND (status = 'inflight' OR claim_revision IS NOT NULL)",
            params![plugin_id, now_ms],
        )?)
    }

    /// 手动推送：将指定（或全部已启用）插件尚未同步的本地 QSO 批量加入 Outbox
    pub fn enqueue_manual_push(
        &self,
        plugin_id: Option<&str>,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        let count = if let Some(pid) = plugin_id {
            self.conn.execute(
                "INSERT INTO sync_outbox
                    (qso_id, plugin_id, event_type, target_revision, manual, status, payload_json, updated_at_ms)
                 SELECT q.id, p.plugin_id, 'upsert', q.revision, 1, 'pending',
                        json_object(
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
                        ), ?2
                 FROM qsos q
                 JOIN plugins p ON p.plugin_id = ?1 AND p.enabled = 1
                 LEFT JOIN sync_outbox o ON o.qso_id = q.id AND o.plugin_id = p.plugin_id
                 WHERE q.is_deleted = 0
                   AND (o.id IS NULL OR o.synced_revision < q.revision OR o.status IN ('dead_letter', 'retry'))
                 ON CONFLICT(qso_id, plugin_id) DO UPDATE SET
                    event_type = 'upsert',
                    target_revision = excluded.target_revision,
                    manual = 1,
                    deferred_revision = NULL, deferred_payload_json = NULL,
                    status = CASE WHEN sync_outbox.claim_event = 'upsert'
                                       AND sync_outbox.claim_revision = excluded.target_revision
                                  THEN 'inflight' ELSE 'pending' END,
                    payload_json = excluded.payload_json,
                    next_retry_ms = 0,
                    updated_at_ms = excluded.updated_at_ms
                 WHERE sync_outbox.event_type != 'upsert' OR sync_outbox.manual = 0
                    OR sync_outbox.target_revision != excluded.target_revision
                    OR sync_outbox.status NOT IN ('pending', 'inflight')",
                params![pid, now_ms],
            )?
        } else {
            self.conn.execute(
                "INSERT INTO sync_outbox
                    (qso_id, plugin_id, event_type, target_revision, manual, status, payload_json, updated_at_ms)
                 SELECT q.id, p.plugin_id, 'upsert', q.revision, 1, 'pending',
                        json_object(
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
                        ), ?1
                 FROM qsos q
                 JOIN plugins p ON p.enabled = 1
                 LEFT JOIN sync_outbox o ON o.qso_id = q.id AND o.plugin_id = p.plugin_id
                 WHERE q.is_deleted = 0
                   AND (o.id IS NULL OR o.synced_revision < q.revision OR o.status IN ('dead_letter', 'retry'))
                 ON CONFLICT(qso_id, plugin_id) DO UPDATE SET
                    event_type = 'upsert',
                    target_revision = excluded.target_revision,
                    manual = 1,
                    deferred_revision = NULL, deferred_payload_json = NULL,
                    status = CASE WHEN sync_outbox.claim_event = 'upsert'
                                       AND sync_outbox.claim_revision = excluded.target_revision
                                  THEN 'inflight' ELSE 'pending' END,
                    payload_json = excluded.payload_json,
                    next_retry_ms = 0,
                    updated_at_ms = excluded.updated_at_ms
                 WHERE sync_outbox.event_type != 'upsert' OR sync_outbox.manual = 0
                    OR sync_outbox.target_revision != excluded.target_revision
                    OR sync_outbox.status NOT IN ('pending', 'inflight')",
                params![now_ms],
            )?
        };
        Ok(count)
    }
    /// 列出处于 retry 或 dead_letter 状态的失败推送项（供 UI 告警与手动重推）
    pub fn list_failed_outbox(&self, limit: usize) -> Result<Vec<FailedOutboxItem>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT o.id, o.plugin_id, q.callsign, q.band, q.mode, o.status, o.attempts, COALESCE(o.last_error, '')
             FROM sync_outbox o
             JOIN qsos q ON q.id = o.qso_id
             WHERE o.status IN ('retry', 'dead_letter')
             ORDER BY o.updated_at_ms DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(FailedOutboxItem {
                outbox_id: r.get(0)?,
                plugin_id: r.get(1)?,
                callsign: r.get(2)?,
                band: r.get(3)?,
                mode: r.get(4)?,
                status: r.get(5)?,
                attempts: r.get::<_, i64>(6)? as u32,
                last_error: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 单条失败/死信记录立即重推。重推前刷新为当前最新快照，
    /// 已删除通的 upsert 任务直接取消（返回 0）。
    pub fn retry_outbox_item(&self, outbox_id: i64, now_ms: i64) -> Result<usize, StorageError> {
        let is_upsert_deleted: Option<bool> = self
            .conn
            .query_row(
                "SELECT CASE WHEN o.event_type = 'delete' THEN 0
                             WHEN q.id IS NOT NULL AND q.is_deleted = 0 THEN 0
                             ELSE 1 END
                 FROM sync_outbox o
                 LEFT JOIN qsos q ON q.id = o.qso_id
                 WHERE o.id = ?1",
                params![outbox_id],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()?;
        if is_upsert_deleted == Some(true) {
            self.conn.execute(
                "UPDATE sync_outbox
                 SET status = 'cancelled', payload_json = NULL, updated_at_ms = ?2
                 WHERE id = ?1 AND status IN ('retry', 'dead_letter')",
                params![outbox_id, now_ms],
            )?;
            return Ok(0);
        }
        let affected = self.conn.execute(
            "UPDATE sync_outbox
             SET status = 'pending', manual = 1, deferred_revision = NULL, deferred_payload_json = NULL, next_retry_ms = 0, updated_at_ms = ?2,
                 target_revision = CASE WHEN event_type = 'delete' THEN target_revision
                                        ELSE (SELECT revision FROM qsos WHERE id = sync_outbox.qso_id) END,
                 payload_json = CASE WHEN event_type = 'delete' THEN payload_json
                                     ELSE (SELECT json_object(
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
                                     ) FROM qsos WHERE id = sync_outbox.qso_id) END
             WHERE id = ?1 AND status IN ('retry', 'dead_letter')",
            params![outbox_id, now_ms],
        )?;
        Ok(affected)
    }

    /// 全部失败/死信记录一键重推（用户显式操作，标记 manual 以允许在自动推送关闭时补推）
    pub fn retry_all_failed_outbox(&self, now_ms: i64) -> Result<usize, StorageError> {
        // 已删除的 upsert 与取消状态的任务不重推；其余重推前刷新为最新快照。
        self.conn.execute(
            "UPDATE sync_outbox
             SET status = 'cancelled', payload_json = NULL, updated_at_ms = ?1
             WHERE status IN ('retry', 'dead_letter')
               AND event_type != 'delete'
               AND NOT EXISTS (SELECT 1 FROM qsos q WHERE q.id = qso_id AND q.is_deleted = 0)",
            params![now_ms],
        )?;
        let affected = self.conn.execute(
            "UPDATE sync_outbox
             SET status = 'pending', manual = 1, deferred_revision = NULL, deferred_payload_json = NULL, next_retry_ms = 0, updated_at_ms = ?1,
                 target_revision = CASE WHEN event_type = 'delete' THEN target_revision
                                        ELSE (SELECT revision FROM qsos WHERE id = sync_outbox.qso_id) END,
                 payload_json = CASE WHEN event_type = 'delete' THEN payload_json
                                     ELSE (SELECT json_object(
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
                                     ) FROM qsos WHERE id = sync_outbox.qso_id) END
             WHERE status IN ('retry', 'dead_letter')
               AND (event_type = 'delete'
                    OR EXISTS (SELECT 1 FROM qsos q WHERE q.id = qso_id AND q.is_deleted = 0))",
            params![now_ms],
        )?;
        Ok(affected)
    }

    /// 按插件汇总推送队列状态与最近一次成功时间（供站点卡片展示）
    pub fn load_plugin_sync_summaries(&self) -> Result<Vec<PluginSyncSummary>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT plugin_id,
                    SUM(CASE WHEN status IN ('pending', 'inflight') THEN 1 ELSE 0 END) AS pending_cnt,
                    SUM(CASE WHEN status IN ('retry', 'dead_letter') THEN 1 ELSE 0 END) AS failed_cnt,
                    SUM(CASE WHEN status = 'synced' THEN 1 ELSE 0 END) AS synced_cnt,
                    MAX(CASE WHEN status = 'synced' THEN updated_at_ms ELSE NULL END) AS last_synced
             FROM sync_outbox
             GROUP BY plugin_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PluginSyncSummary {
                plugin_id: r.get(0)?,
                pending_count: r.get::<_, i64>(1)? as usize,
                failed_count: r.get::<_, i64>(2)? as usize,
                synced_count: r.get::<_, i64>(3)? as usize,
                last_synced_at_ms: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 拉取某插件到期可推送的任务并置为 inflight
    pub fn claim_due_outbox(
        &mut self,
        plugin_id: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<OutboxTask>, StorageError> {
        let tx = self.conn.transaction()?;
        let global_auto = Self::global_auto_push_enabled(&tx)?;
        let mut stmt = tx.prepare(
            "WITH snapshots AS (SELECT *, CASE WHEN json_type(payload_json) = 'object' THEN payload_json END AS snapshot FROM sync_outbox)
             SELECT o.id, o.qso_id, o.plugin_id, o.event_type, o.target_revision, o.attempts, o.remote_ref_id,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.dedup_key') ELSE q.dedup_key END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.callsign') ELSE q.callsign END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.qso_date_utc') ELSE q.qso_date_utc END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.time_on_utc') ELSE q.time_on_utc END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.band') ELSE q.band END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.freq_mhz') ELSE q.freq_mhz END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.mode') ELSE q.mode END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.submode') ELSE q.submode END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.station_callsign') ELSE q.station_callsign END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.operator') ELSE q.operator END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.my_gridsquare') ELSE q.my_gridsquare END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.rst_sent') ELSE q.rst_sent END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.rst_rcvd') ELSE q.rst_rcvd END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.gridsquare') ELSE q.gridsquare END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.contest_name') ELSE q.contest_name END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.comment') ELSE q.comment END,
                    CASE WHEN o.snapshot IS NOT NULL THEN json_extract(o.snapshot, '$.extra_adif_json') ELSE q.extra_adif_json END, COALESCE(q.qcs_identity, ''), o.snapshot IS NULL
             FROM snapshots o
             JOIN qsos q ON q.id = o.qso_id
             JOIN plugins p ON p.plugin_id = o.plugin_id AND p.enabled = 1
             WHERE o.plugin_id = ?1
               AND o.status IN ('pending', 'retry')
               AND o.next_retry_ms <= ?2
               AND o.claim_revision IS NULL
               AND ((o.event_type = 'delete' AND q.is_deleted = 1 AND o.target_revision = q.revision
                     AND p.supports_delete = 1 AND o.synced_revision > 0)
                    OR (o.event_type = 'upsert' AND q.is_deleted = 0))
               AND (o.event_type = 'delete' OR o.snapshot IS NOT NULL)
               AND (o.manual = 1 OR (p.auto_push = 1 AND ?4))
             ORDER BY o.id ASC
             LIMIT ?3",
        )?;

        let rows = stmt.query_map(
            params![plugin_id, now_ms, limit as i64, global_auto],
            |row| {
                let ev_str: String = row.get(3)?;
                let event_type = if ev_str == "delete" {
                    SyncEventType::Delete
                } else {
                    SyncEventType::Upsert
                };
                Ok((
                    OutboxTask {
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
                        qcs_identity: row.get(24)?,
                    },
                    row.get::<_, bool>(25)?,
                ))
            },
        )?;

        let mut claims = Vec::new();
        for r in rows {
            claims.push(r?);
        }
        drop(stmt);

        let mut tasks = Vec::with_capacity(claims.len());
        for (mut task, missing_snapshot) in claims {
            if plugin_id == "qcs-pat" && task.qcs_identity.is_empty() {
                task.qcs_identity = tx.query_row(
                    "UPDATE qsos SET qcs_identity = 'qso:' || lower(hex(randomblob(16)))
                     WHERE id = ?1 RETURNING qcs_identity",
                    [task.qso_id],
                    |row| row.get(0),
                )?;
            }
            let fallback = missing_snapshot
                .then(|| payload_json_for_qso(&tx, task.qso_id))
                .transpose()?;
            task.attempts += 1;
            tx.execute(
                "UPDATE sync_outbox SET status = 'inflight', attempts = attempts + 1, updated_at_ms = ?1,
                     claim_event = event_type, claim_revision = target_revision, claim_payload_json = COALESCE(?3, payload_json)
                 WHERE id = ?2",
                params![now_ms, task.id, fallback],
            )?;
            tasks.push(task);
        }
        tx.commit()?;
        Ok(tasks)
    }

    /// 回执更新远端确认状态，同时让已被替换的本地任务继续等待派发。
    pub fn mark_outbox_synced(
        &self,
        outbox_id: i64,
        pushed_revision: i64,
        remote_ref_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        let affected = tx.execute(
            "UPDATE sync_outbox
             SET status = CASE
                    WHEN event_type = 'delete' AND claim_event = 'delete' AND status = 'pending' THEN 'synced'
                    WHEN status = 'inflight' AND target_revision = claim_revision
                         AND event_type = claim_event THEN 'synced'
                    WHEN status = 'inflight' THEN 'pending' ELSE status END,
                 synced_revision = CASE WHEN claim_event = 'delete' THEN 0 ELSE claim_revision END,
                 synced_payload_json = CASE WHEN claim_event = 'delete' THEN NULL ELSE claim_payload_json END,
                 remote_ref_id = CASE WHEN claim_event = 'delete' THEN NULL ELSE COALESCE(?3, remote_ref_id) END,
                 payload_json = CASE WHEN event_type = 'delete' AND claim_event = 'upsert'
                                     THEN claim_payload_json ELSE payload_json END,
                 last_error = CASE WHEN status = 'inflight' THEN NULL ELSE last_error END,
                 updated_at_ms = ?4, claim_event = NULL, claim_revision = NULL, claim_payload_json = NULL
             WHERE id = ?1 AND claim_revision = ?2",
            params![outbox_id, pushed_revision, remote_ref_id, now_ms],
        )?;
        if affected == 0 {
            return Ok(());
        }
        Self::promote_deferred_upsert(&tx, outbox_id, "synced")?;
        tx.commit()?;
        Ok(())
    }

    fn promote_deferred_upsert(
        tx: &rusqlite::Transaction<'_>,
        outbox_id: i64,
        previous_status: &str,
    ) -> Result<(), StorageError> {
        tx.execute(
            "UPDATE sync_outbox
             SET status = 'pending', manual = 0, target_revision = deferred_revision,
                 payload_json = deferred_payload_json, next_retry_ms = 0, last_error = NULL,
                 deferred_revision = NULL, deferred_payload_json = NULL
             WHERE id = ?1 AND event_type = 'upsert' AND status = ?2
               AND deferred_revision > target_revision",
            params![outbox_id, previous_status],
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
        self.finish_outbox_failure(outbox_id, "retry", next_retry_ms, reason, now_ms, false)?;
        Ok(())
    }

    pub fn mark_outbox_dead_letter(
        &self,
        outbox_id: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        let affected =
            self.finish_outbox_failure(outbox_id, "dead_letter", 0, reason, now_ms, false)?;
        if affected != 0 {
            Self::promote_deferred_upsert(&tx, outbox_id, "dead_letter")?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Authentication failures apply to the site and also block the next revision.
    pub fn mark_outbox_auth_error(
        &self,
        outbox_id: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.finish_outbox_failure(outbox_id, "dead_letter", 0, reason, now_ms, true)?;
        Ok(())
    }

    fn finish_outbox_failure(
        &self,
        id: i64,
        status: &str,
        next_retry_ms: i64,
        reason: &str,
        now_ms: i64,
        block_pending: bool,
    ) -> Result<usize, StorageError> {
        Ok(self.conn.execute(
            "WITH current_task AS (
                 SELECT id, status = 'inflight' OR (?6 AND status = 'pending'
                        AND (event_type = 'upsert' OR synced_revision > 0)) AS apply_failure
                 FROM sync_outbox WHERE id = ?1 AND claim_revision IS NOT NULL
             )
             UPDATE sync_outbox SET status = CASE WHEN apply_failure THEN ?2
                    WHEN event_type = 'delete' AND synced_revision = 0 THEN 'cancelled' ELSE status END,
                 next_retry_ms = CASE WHEN apply_failure THEN ?3 ELSE next_retry_ms END,
                 last_error = CASE WHEN apply_failure THEN ?4 ELSE last_error END,
                 updated_at_ms = ?5, claim_event = NULL, claim_revision = NULL, claim_payload_json = NULL
             FROM current_task WHERE sync_outbox.id = current_task.id",
            params![id, status, next_retry_ms, reason, now_ms, block_pending],
        )?)
    }

    pub fn plugins_without_remote_delete(&self, qso_id: i64) -> Result<Vec<String>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT p.plugin_id FROM plugins p JOIN sync_outbox o ON p.plugin_id = o.plugin_id
             WHERE o.qso_id = ?1 AND o.synced_revision > 0 AND p.supports_delete = 0
             ORDER BY p.plugin_id",
        )?;
        Ok(stmt
            .query_map([qso_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SyncEventType::{Delete, Upsert};

    const SITE: &str = "test-site";

    fn fixture() -> (Storage, QsoRecord) {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_plugin_config(SITE, "1", true, true, 0)
            .unwrap();
        let record = serde_json::from_str(
            r#"{"source_uid":"contact-1","callsign":"K1ABC","qso_date_utc":"20261218",
                "time_on_utc":"091500","band":"20M","mode":"FT8","extra_adif":{},
                "source_app":"test"}"#,
        )
        .unwrap();
        (storage, record)
    }

    #[test]
    fn legacy_delete_claim_replays_a_snapshot_after_restore() {
        for missing in [None, Some(" null ")] {
            for has_claim_snapshot in [false, true] {
                let (mut storage, mut record) = fixture();
                record.comment = Some("original".into());
                storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
                let upsert = storage.claim_due_outbox(SITE, 2, 1).unwrap().remove(0);
                storage
                    .mark_outbox_synced(upsert.id, upsert.target_revision, Some("remote"), 3)
                    .unwrap();
                storage.upsert_qso_and_enqueue(&record, Delete, 4).unwrap();
                storage.conn.execute(
                    "UPDATE sync_outbox SET payload_json = ?1, synced_payload_json = ?1 WHERE id = ?2",
                    params![missing, upsert.id],
                ).unwrap();
                let delete = storage.claim_due_outbox(SITE, 5, 1).unwrap().remove(0);
                assert_eq!(delete.comment.as_deref(), Some("original"));
                if !has_claim_snapshot {
                    storage
                        .conn
                        .execute(
                            "UPDATE sync_outbox SET claim_payload_json = ?1 WHERE id = ?2",
                            params![missing, delete.id],
                        )
                        .unwrap();
                }

                storage.set_global_auto_push(false, 6).unwrap();
                record.comment = Some("restored".into());
                storage.upsert_qso_and_enqueue(&record, Upsert, 7).unwrap();
                storage
                    .mark_outbox_synced(delete.id, delete.target_revision, None, 8)
                    .unwrap();
                assert!(storage.claim_due_outbox(SITE, 9, 1).unwrap().is_empty());

                storage.set_global_auto_push(true, 10).unwrap();
                let replay = storage.claim_due_outbox(SITE, 11, 1).unwrap().remove(0);
                assert_eq!(replay.event_type, Upsert);
                assert!(replay.remote_ref_id.is_none());
                if has_claim_snapshot {
                    assert_eq!(replay.comment.as_deref(), Some("original"));
                    assert_eq!(replay.target_revision, upsert.target_revision);
                } else {
                    assert_eq!(replay.comment.as_deref(), Some("restored"));
                    assert_eq!(replay.target_revision, delete.target_revision + 1);
                }
            }
        }
    }

    #[test]
    fn legacy_global_switch_consistently_pauses_automatic_outbox_work() {
        for value in [" \tfalse\n", " \t\"false\"\n"] {
            let (mut storage, mut record) = fixture();
            storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
            storage.set_global_auto_push(false, 2).unwrap();
            storage
                .conn
                .execute(
                    "UPDATE app_settings SET value_json = ?1 WHERE key = 'global_auto_push'",
                    [value],
                )
                .unwrap();
            assert!(!storage.is_global_auto_push().unwrap());

            record.comment = Some("local edit".into());
            assert_eq!(
                storage
                    .upsert_qso_and_enqueue(&record, Upsert, 3)
                    .unwrap()
                    .1,
                0
            );
            assert!(storage.claim_due_outbox(SITE, 4, 1).unwrap().is_empty());
            assert_eq!(storage.enqueue_manual_push(Some(SITE), 5).unwrap(), 1);
            let manual = storage.claim_due_outbox(SITE, 6, 1).unwrap().remove(0);
            assert_eq!(manual.comment.as_deref(), Some("local edit"));
        }
    }

    #[test]
    fn per_site_auto_push_switch_only_touches_enabled_site() {
        let (mut storage, mut record) = fixture();
        storage
            .upsert_plugin_config(SITE, "1", true, true, 1)
            .unwrap();
        storage
            .upsert_plugin_config("disabled-site", "1", false, true, 1)
            .unwrap();

        assert!(storage.set_plugin_auto_push(SITE, false, 2).unwrap());
        let site = storage
            .load_plugin_configs()
            .unwrap()
            .into_iter()
            .find(|p| p.plugin_id == SITE)
            .unwrap();
        assert!(site.enabled);
        assert!(!site.auto_push);

        assert!(
            !storage
                .set_plugin_auto_push("disabled-site", false, 3)
                .unwrap()
        );
        assert!(!storage.set_plugin_auto_push("missing", false, 3).unwrap());

        storage.upsert_qso_and_enqueue(&record, Upsert, 4).unwrap();
        record.comment = Some("edit after disabling site auto push".into());
        assert_eq!(
            storage
                .upsert_qso_and_enqueue(&record, Upsert, 5)
                .unwrap()
                .1,
            0
        );
        assert_eq!(storage.enqueue_manual_push(Some(SITE), 6).unwrap(), 1);
        assert!(storage.set_plugin_auto_push(SITE, true, 7).unwrap());
        record.comment = Some("edit after re-enabling site auto push".into());
        assert_eq!(
            storage
                .upsert_qso_and_enqueue(&record, Upsert, 8)
                .unwrap()
                .1,
            1
        );
    }

    #[test]
    fn auth_failure_blocks_a_superseding_automatic_revision_until_retry() {
        let (mut storage, mut record) = fixture();
        storage.upsert_qso_and_enqueue(&record, Upsert, 1).unwrap();
        let sent = storage.claim_due_outbox(SITE, 2, 1).unwrap().remove(0);
        record.comment = Some("newer version".into());
        storage.upsert_qso_and_enqueue(&record, Upsert, 3).unwrap();
        storage
            .mark_outbox_auth_error(sent.id, "bad credentials", 4)
            .unwrap();
        assert!(storage.claim_due_outbox(SITE, 5, 1).unwrap().is_empty());
        let failed = storage.list_failed_outbox(1).unwrap().remove(0);
        assert_eq!(failed.status, "dead_letter");
        assert_eq!(failed.last_error, "bad credentials");

        storage.set_global_auto_push(false, 6).unwrap();
        assert_eq!(storage.retry_outbox_item(sent.id, 7).unwrap(), 1);
        let retried = storage.claim_due_outbox(SITE, 8, 1).unwrap().remove(0);
        assert!(retried.target_revision > sent.target_revision);
        assert_eq!(retried.comment.as_deref(), Some("newer version"));
    }
}
