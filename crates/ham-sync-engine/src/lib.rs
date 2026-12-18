use ham_plugin_api::{PushBatchRequest, PushOutcome, QsoDto, SyncEventType as PluginEventType};
use ham_plugin_host::PluginRegistry;
use ham_storage::{OutboxTask, Storage};
use std::collections::HashMap;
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
    if tasks.is_empty() {
        return Ok(DispatchReport::default());
    }

    let task_by_key: HashMap<String, &OutboxTask> =
        tasks.iter().map(|t| (t.dedup_key.clone(), t)).collect();

    let first_event = match tasks[0].event_type {
        ham_core::SyncEventType::Upsert => PluginEventType::Upsert,
        ham_core::SyncEventType::Delete => PluginEventType::Delete,
    };

    let records = tasks.iter().map(task_to_dto).collect();
    let resp = plugin
        .push_batch(PushBatchRequest {
            event_type: first_event,
            records,
            credentials_json: credentials_json.to_string(),
        })
        .await;

    let mut report = DispatchReport::default();
    for item in resp.results {
        let Some(task) = task_by_key.get(&item.dedup_key) else {
            warn!("plugin `{plugin_id}` returned unknown dedup_key `{}`", item.dedup_key);
            continue;
        };
        match item.outcome {
            PushOutcome::Synced { remote_ref_id } => {
                storage.mark_outbox_synced(
                    task.id,
                    task.target_revision,
                    remote_ref_id.as_deref(),
                    now_ms,
                )?;
                report.synced += 1;
            }
            PushOutcome::RetryAfter { delay_ms, reason } => {
                let delay = delay_ms.max(next_backoff_ms(task.attempts)) as i64;
                storage.mark_outbox_retry(task.id, now_ms + delay, &reason, now_ms)?;
                report.retried += 1;
            }
            PushOutcome::AuthError { reason } | PushOutcome::PermanentError { reason } => {
                storage.mark_outbox_dead_letter(task.id, &reason, now_ms)?;
                report.dead_lettered += 1;
            }
        }
    }

    Ok(report)
}

fn task_to_dto(task: &OutboxTask) -> QsoDto {
    QsoDto {
        dedup_key: task.dedup_key.clone(),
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
    use std::sync::Arc;

    struct MockSitePlugin {
        manifest: PluginManifest,
    }

    impl MockSitePlugin {
        fn new(id: &str) -> Self {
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
            let results = req
                .records
                .into_iter()
                .map(|r| RecordPushOutcome {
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
        let mut registry = PluginRegistry::new();
        registry.register(Arc::new(MockSitePlugin::new("mock-site")));

        // 启用网站，但关闭自动推送 -> 仅落库不入队
        storage
            .upsert_plugin_config("mock-site", "0.1.0", true, false, 1000)
            .unwrap();
        let (_, enqueued) = storage
            .upsert_qso_and_enqueue(&sample_qso("JA1ABC"), SyncEventType::Upsert, 1000)
            .unwrap();
        assert_eq!(enqueued, 0);

        // 用户触发手动推送 -> 批量入队并成功同步
        let manual_count = storage.enqueue_manual_push(Some("mock-site"), 2000).unwrap();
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
        let second_manual = storage.enqueue_manual_push(Some("mock-site"), 3000).unwrap();
        assert_eq!(second_manual, 0);
    }
}
