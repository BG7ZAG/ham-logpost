use ham_plugin_api::{PushBatchRequest, PushOutcome, QsoDto, SyncEventType as PluginEventType};
use ham_plugin_host::{PluginRegistry, QCS_PLUGIN_ID};
use ham_storage::{OutboxTask, Storage};
use std::collections::{HashMap, HashSet};
use thiserror::Error;
use tracing::warn;

#[derive(Debug, Error)]
pub enum SyncEngineError {
    #[error("storage error: {0}")]
    Storage(#[from] ham_storage::StorageError),
    #[error("plugin host error: {0}")]
    PluginHost(#[from] ham_plugin_host::PluginHostError),
}

/// 指数退避延迟计算（单位：毫秒，上限 1 小时）
pub fn next_backoff_ms(attempts: u32) -> u64 {
    let base_ms: u64 = 5_000;
    let max_ms: u64 = 3_600_000;
    let shift = attempts.min(10);
    base_ms.saturating_mul(1u64 << shift).min(max_ms)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DispatchReport {
    pub synced: usize,
    pub retried: usize,
    pub dead_lettered: usize,
}

/// 针对单个插件执行一轮 Outbox 调度与按条结果回写
/// - 自动按 Upsert / Delete 事件类型分组推送，避免混批导致语义错乱
/// - 对插件漏回写的记录自动转为 retry，防止任务永久卡死在 inflight
pub async fn dispatch_plugin_once(
    storage: &mut Storage,
    registry: &PluginRegistry,
    plugin_id: &str,
    credentials_json: &str,
    now_ms: i64,
) -> Result<DispatchReport, SyncEngineError> {
    let plugin = registry.get(plugin_id)?;
    let max_batch = plugin.manifest().capabilities.max_batch_size.max(1);
    let tasks = storage.claim_due_outbox(plugin_id, now_ms, max_batch)?;
    let outcomes =
        dispatch_claimed_tasks_network(registry, plugin_id, tasks, credentials_json).await;
    apply_dispatch_outcomes(storage, plugin_id, outcomes, now_ms)
}

fn task_to_dto(task: &OutboxTask) -> QsoDto {
    QsoDto {
        task_id: Some(task.id),
        dedup_key: task.dedup_key.clone(),
        qcs_identity: (task.plugin_id == QCS_PLUGIN_ID).then(|| task.qcs_identity.clone()),
        station_callsign: task.station_callsign.clone(),
        operator: task.operator.clone(),
        my_gridsquare: task.my_gridsquare.clone(),
        callsign: task.callsign.clone(),
        qso_date_utc: task.qso_date_utc.clone(),
        time_on_utc: task.time_on_utc.clone(),
        band: task.band.clone(),
        freq_mhz: task.freq_mhz,
        mode: task.mode.clone(),
        submode: task.submode.clone(),
        rst_sent: task.rst_sent.clone(),
        rst_rcvd: task.rst_rcvd.clone(),
        gridsquare: task.gridsquare.clone(),
        contest_name: task.contest_name.clone(),
        comment: task.comment.clone(),
        extra_adif_json: task.extra_adif_json.clone(),
        remote_ref_id: task.remote_ref_id.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ham_core::{QsoRecord, SyncEventType};
    use ham_plugin_api::{
        HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities,
        PluginManifest, PluginPermissions, PushBatchResponse, RecordPushOutcome, SyncPlugin,
    };
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    struct MockSitePlugin {
        manifest: PluginManifest,
        omit_second: bool,
        seen_events: Arc<Mutex<Vec<(String, usize)>>>,
    }

    impl MockSitePlugin {
        fn new(id: &str, omit_second: bool) -> Self {
            Self {
                manifest: PluginManifest {
                    id: id.into(),
                    name: "Mock Site".into(),
                    version: "0.1.0".into(),
                    api_version: PLUGIN_API_VERSION.into(),
                    capabilities: PluginCapabilities {
                        supports_upsert: true,
                        supports_delete: true,
                        supports_batch: true,
                        max_batch_size: 20,
                    },
                    permissions: PluginPermissions {
                        allowed_hosts: vec!["example.com".into()],
                        timeout_ms: 5000,
                        max_rps: 5.0,
                    },
                },
                omit_second,
                seen_events: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait::async_trait]
    impl SyncPlugin for MockSitePlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn health_check(&self, _req: HealthCheckRequest) -> HealthCheckOutcome {
            HealthCheckOutcome::Ok { detail: None }
        }

        async fn push_batch(&self, req: PushBatchRequest) -> PushBatchResponse {
            let ev = match req.event_type {
                PluginEventType::Upsert => "upsert",
                PluginEventType::Delete => "delete",
            };
            self.seen_events
                .lock()
                .unwrap()
                .push((ev.into(), req.records.len()));

            let take_n = if self.omit_second && req.records.len() > 1 {
                1
            } else {
                req.records.len()
            };
            let results = req
                .records
                .into_iter()
                .take(take_n)
                .filter(|r| r.time_on_utc != "091559")
                .map(|r| RecordPushOutcome {
                    task_id: r.task_id,
                    dedup_key: r.dedup_key,
                    outcome: PushOutcome::Synced {
                        remote_ref_id: Some("remote-1".into()),
                    },
                })
                .collect();
            PushBatchResponse { results }
        }
    }

    fn sample_qso(call: &str) -> QsoRecord {
        QsoRecord {
            source_uid: None,
            station_callsign: Some("BG7ZA".into()),
            operator: None,
            my_gridsquare: None,
            callsign: call.into(),
            qso_date_utc: "20261218".into(),
            time_on_utc: "091500".into(),
            qso_date_off_utc: None,
            time_off_utc: None,
            band: "20M".into(),
            freq_mhz: Some(14.074),
            mode: "FT8".into(),
            submode: None,
            rst_sent: Some("-10".into()),
            rst_rcvd: Some("-08".into()),
            tx_pwr: None,
            gridsquare: None,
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
    fn backoff_scales_and_caps() {
        assert_eq!(next_backoff_ms(0), 5_000);
        assert_eq!(next_backoff_ms(1), 10_000);
        assert_eq!(next_backoff_ms(20), 3_600_000);
    }

    #[tokio::test]
    async fn respects_auto_push_switch_and_supports_manual_push() {
        let mut storage = Storage::open_in_memory().unwrap();
        let registry = PluginRegistry::new();
        registry.register(Arc::new(MockSitePlugin::new("mock-site", false)));

        // 启用网站，但关闭自动推送 -> 仅落库不入队
        storage
            .upsert_plugin_config("mock-site", "0.1.0", true, false, 1000)
            .unwrap();
        let (_, enqueued) = storage
            .upsert_qso_and_enqueue(&sample_qso("JA1ABC"), SyncEventType::Upsert, 1000)
            .unwrap();
        assert_eq!(enqueued, 0);

        // 用户触发手动推送 -> 批量入队并成功同步
        let manual_count = storage
            .enqueue_manual_push(Some("mock-site"), 2000)
            .unwrap();
        assert_eq!(manual_count, 1);

        let report = dispatch_plugin_once(&mut storage, &registry, "mock-site", "{}", 2000)
            .await
            .unwrap();
        assert_eq!(
            report,
            DispatchReport {
                synced: 1,
                retried: 0,
                dead_lettered: 0
            }
        );

        // 再次手动推送不应重复推送已同步的最新版本
        let second_manual = storage
            .enqueue_manual_push(Some("mock-site"), 3000)
            .unwrap();
        assert_eq!(second_manual, 0);
    }

    #[test]
    fn passes_the_persisted_identity_only_to_qcs() {
        let mut storage = Storage::open_in_memory().unwrap();
        for plugin_id in [QCS_PLUGIN_ID, "mock-site"] {
            storage
                .upsert_plugin_config(plugin_id, "1", true, true, 1)
                .unwrap();
        }
        storage
            .upsert_qso_and_enqueue(&sample_qso("JA1ABC"), SyncEventType::Upsert, 2)
            .unwrap();

        let qcs = storage.claim_due_outbox(QCS_PLUGIN_ID, 3, 1).unwrap();
        let qcs_dto = task_to_dto(&qcs[0]);
        assert_eq!(
            qcs_dto.qcs_identity.as_deref(),
            Some(qcs[0].qcs_identity.as_str())
        );
        assert!(!qcs[0].qcs_identity.is_empty());

        let other = storage.claim_due_outbox("mock-site", 3, 1).unwrap();
        assert_eq!(task_to_dto(&other[0]).qcs_identity, None);
    }

    #[tokio::test]
    async fn matching_minute_keys_cannot_share_a_successful_receipt() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_plugin_config("mock-site", "1", true, true, 1)
            .unwrap();
        let registry = PluginRegistry::new();
        let plugin = Arc::new(MockSitePlugin::new("mock-site", false));
        let seen = plugin.seen_events.clone();
        registry.register(plugin);
        let mut record = sample_qso("JA1ABC");
        record.source_uid = Some("first".into());
        storage
            .upsert_qso_and_enqueue(&record, SyncEventType::Upsert, 2)
            .unwrap();
        record.source_uid = Some("second".into());
        record.time_on_utc = "091559".into();
        storage
            .upsert_qso_and_enqueue(&record, SyncEventType::Upsert, 3)
            .unwrap();

        let report = dispatch_plugin_once(&mut storage, &registry, "mock-site", "{}", 4)
            .await
            .unwrap();
        assert_eq!((report.synced, report.retried), (1, 1));
        assert_eq!(
            *seen.lock().unwrap(),
            [("upsert".into(), 1), ("upsert".into(), 1)]
        );
        let remaining = storage.claim_due_outbox("mock-site", 100_000, 2).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].time_on_utc, "091559");
        assert!(remaining[0].remote_ref_id.is_none());
    }

    #[tokio::test]
    async fn splits_mixed_upsert_delete_and_recovers_omitted_outcomes() {
        let mut storage = Storage::open_in_memory().unwrap();
        let plugin = Arc::new(MockSitePlugin::new("mock-site", true));
        let seen = plugin.seen_events.clone();
        let registry = PluginRegistry::new();
        registry.register(plugin);

        storage
            .upsert_plugin_config("mock-site", "0.1.0", true, true, 1000)
            .unwrap();

        // 先同步 3 条基线记录，随后插入 2 条新记录并删除已同步的 JA1CCC，
        // 使 Outbox 同时含 2 条 Upsert 和 1 条 Delete。
        for call in ["JA1AAA", "JA1BBB", "JA1CCC"] {
            storage
                .upsert_qso_and_enqueue(&sample_qso(call), SyncEventType::Upsert, 1000)
                .unwrap();
        }
        let baseline_registry = PluginRegistry::new();
        baseline_registry.register(Arc::new(MockSitePlugin::new("mock-site", false)));
        let _ = dispatch_plugin_once(&mut storage, &baseline_registry, "mock-site", "{}", 1100)
            .await
            .unwrap();
        seen.lock().unwrap().clear();
        storage
            .upsert_qso_and_enqueue(&sample_qso("JA1DDD"), SyncEventType::Upsert, 1200)
            .unwrap();
        storage
            .upsert_qso_and_enqueue(&sample_qso("JA1EEE"), SyncEventType::Upsert, 1200)
            .unwrap();
        storage
            .upsert_qso_and_enqueue(&sample_qso("JA1CCC"), SyncEventType::Delete, 1500)
            .unwrap();

        let report = dispatch_plugin_once(&mut storage, &registry, "mock-site", "{}", 2000)
            .await
            .unwrap();

        // Upsert(2条，插件故意漏回写第2条 -> 1 synced + 1 retried) + Delete(1条 -> 1 synced)
        assert_eq!(
            report,
            DispatchReport {
                synced: 2,
                retried: 1,
                dead_lettered: 0
            },
            "events={:?} failed={:?}",
            seen.lock().unwrap(),
            storage.list_failed_outbox(10).unwrap()
        );
        let events = seen.lock().unwrap().clone();
        assert_eq!(events, vec![("upsert".into(), 2), ("delete".into(), 1)]);
        // 漏回写的记录必须进入 retry 而非永久卡在 inflight
        assert_eq!(storage.list_failed_outbox(10).unwrap().len(), 1);
    }
}

/// 对已领取的任务执行网络推送，不持有数据库连接。
pub async fn dispatch_claimed_tasks_network(
    registry: &PluginRegistry,
    plugin_id: &str,
    tasks: Vec<OutboxTask>,
    credentials_json: &str,
) -> Vec<(i64, i64, i64, i64, PushOutcome)> {
    let mut outcomes = Vec::with_capacity(tasks.len());
    let Ok(plugin) = registry.get(plugin_id) else {
        return tasks
            .iter()
            .map(|task| dispatch_result(task, retry_unconfirmed("plugin not loaded")))
            .collect();
    };
    let (upserts, deletes): (Vec<_>, Vec<_>) = tasks
        .iter()
        .partition(|task| task.event_type == ham_core::SyncEventType::Upsert);
    let caps = &plugin.manifest().capabilities;
    for (event, supported, group) in [
        (PluginEventType::Upsert, caps.supports_upsert, upserts),
        (PluginEventType::Delete, caps.supports_delete, deletes),
    ] {
        if !supported {
            outcomes.extend(group.into_iter().map(|task| {
                dispatch_result(
                    task,
                    PushOutcome::PermanentError {
                        reason: "plugin does not support this event".into(),
                    },
                )
            }));
            continue;
        }
        // Split before sending so older plugins can match a key unambiguously and no task is sent twice.
        let limit = if caps.supports_batch {
            caps.max_batch_size.max(1)
        } else {
            1
        };
        let mut batch = Vec::new();
        let mut keys = HashSet::new();
        for task in group {
            if batch.len() == limit || keys.contains(task.dedup_key.as_str()) {
                push_batch(
                    plugin.as_ref(),
                    event.clone(),
                    &batch,
                    credentials_json,
                    &mut outcomes,
                )
                .await;
                batch.clear();
                keys.clear();
            }
            keys.insert(task.dedup_key.as_str());
            batch.push(task);
        }
        if !batch.is_empty() {
            push_batch(
                plugin.as_ref(),
                event,
                &batch,
                credentials_json,
                &mut outcomes,
            )
            .await;
        }
    }
    outcomes
}

async fn push_batch(
    plugin: &dyn ham_plugin_api::SyncPlugin,
    event_type: PluginEventType,
    tasks: &[&OutboxTask],
    credentials_json: &str,
    outcomes: &mut Vec<(i64, i64, i64, i64, PushOutcome)>,
) {
    let response = plugin
        .push_batch(PushBatchRequest {
            event_type,
            records: tasks.iter().map(|task| task_to_dto(task)).collect(),
            credentials_json: credentials_json.to_owned(),
        })
        .await;
    let by_key: HashMap<_, _> = tasks
        .iter()
        .map(|task| (task.dedup_key.as_str(), task.id))
        .collect();
    let mut receipts = HashMap::new();
    for item in response.results {
        let id = by_key.get(item.dedup_key.as_str()).copied();
        let Some(id) = id.filter(|id| item.task_id.is_none_or(|task_id| task_id == *id)) else {
            warn!(plugin_id = %plugin.manifest().id, "plugin returned an unmatched push receipt");
            continue;
        };
        receipts
            .entry(id)
            .and_modify(|outcome| {
                *outcome = retry_unconfirmed("plugin returned repeated receipts for one task");
            })
            .or_insert(item.outcome);
    }
    outcomes.extend(tasks.iter().map(|task| {
        let outcome = receipts.remove(&task.id).unwrap_or_else(|| {
            retry_unconfirmed("plugin omitted outcome for record in batch response")
        });
        dispatch_result(task, outcome)
    }));
}

fn retry_unconfirmed(reason: &str) -> PushOutcome {
    PushOutcome::RetryAfter {
        delay_ms: 5000,
        reason: reason.into(),
    }
}

fn dispatch_result(task: &OutboxTask, outcome: PushOutcome) -> (i64, i64, i64, i64, PushOutcome) {
    (
        task.id,
        task.target_revision,
        i64::from(task.attempts),
        task.qso_id,
        outcome,
    )
}

/// 将后台并发推送结果串行回写到主数据库连接。
pub fn apply_dispatch_outcomes(
    storage: &mut Storage,
    _plugin_id: &str,
    outcomes: Vec<(i64, i64, i64, i64, PushOutcome)>,
    now_ms: i64,
) -> Result<DispatchReport, SyncEngineError> {
    let mut report = DispatchReport::default();
    for (id, target_revision, attempts, _, outcome) in outcomes {
        match outcome {
            PushOutcome::Synced { remote_ref_id } => {
                storage.mark_outbox_synced(
                    id,
                    target_revision,
                    remote_ref_id.as_deref(),
                    now_ms,
                )?;
                report.synced += 1;
            }
            PushOutcome::RetryAfter { delay_ms, reason } => {
                let delay = delay_ms.max(next_backoff_ms(attempts as u32));
                let next = now_ms.saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
                storage.mark_outbox_retry(id, next, &reason, now_ms)?;
                report.retried += 1;
            }
            PushOutcome::AuthError { reason } => {
                storage.mark_outbox_auth_error(id, &reason, now_ms)?;
                report.dead_lettered += 1;
            }
            PushOutcome::PermanentError { reason } => {
                storage.mark_outbox_dead_letter(id, &reason, now_ms)?;
                report.dead_lettered += 1;
            }
        }
    }
    Ok(report)
}
