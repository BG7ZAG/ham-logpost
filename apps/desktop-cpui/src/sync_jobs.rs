use ham_plugin_api::PushOutcome;
use ham_plugin_host::PluginRegistry;
use ham_storage::Storage;
use ham_sync_engine::{DispatchReport, apply_dispatch_outcomes, dispatch_claimed_tasks_network};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use tokio::task::{Id, JoinError, JoinSet};

type NetworkOutcomes = Vec<(i64, i64, i64, i64, PushOutcome)>;

#[derive(Default)]
pub(crate) struct SyncJobs {
    jobs: JoinSet<NetworkOutcomes>,
    plugins: HashMap<Id, String>,
    recovery_pending: BTreeSet<String>,
}

impl SyncJobs {
    pub(crate) fn start_due(
        &mut self,
        storage: &mut Storage,
        registry: &PluginRegistry,
        credentials: &BTreeMap<String, String>,
        now: i64,
    ) {
        // Keep failed recoveries separate from active workers so a retry can't clear a live claim.
        self.recovery_pending.retain(|plugin_id| {
            if let Err(error) = storage.recover_plugin_inflight_outbox(plugin_id, now) {
                tracing::warn!(%plugin_id, %error, "Could not recover plugin sync claims");
                true
            } else {
                false
            }
        });
        for manifest in registry.list_manifests() {
            let plugin_id = manifest.id;
            if self.recovery_pending.contains(&plugin_id)
                || self.plugins.values().any(|active| active == &plugin_id)
            {
                continue;
            }
            let max_batch = manifest.capabilities.max_batch_size.max(1);
            let tasks = match storage.claim_due_outbox(&plugin_id, now, max_batch) {
                Ok(tasks) if !tasks.is_empty() => tasks,
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(%plugin_id, %error, "Could not claim plugin sync work");
                    continue;
                }
            };
            let credentials_json = credentials
                .get(&plugin_id)
                .cloned()
                .unwrap_or_else(|| "{}".into());
            let registry = registry.clone();
            let worker_plugin_id = plugin_id.clone();
            self.spawn(plugin_id, async move {
                dispatch_claimed_tasks_network(
                    &registry,
                    &worker_plugin_id,
                    tasks,
                    &credentials_json,
                )
                .await
            });
        }
    }

    fn spawn(
        &mut self,
        plugin_id: String,
        worker: impl Future<Output = NetworkOutcomes> + Send + 'static,
    ) {
        let task = self.jobs.spawn(worker);
        self.plugins.insert(task.id(), plugin_id);
    }

    pub(crate) async fn next(&mut self) -> Option<(String, Result<NetworkOutcomes, JoinError>)> {
        let (task_id, outcomes) = match self.jobs.join_next_with_id().await? {
            Ok((task_id, outcomes)) => (task_id, Ok(outcomes)),
            Err(error) => (error.id(), Err(error)),
        };
        let plugin_id = self
            .plugins
            .remove(&task_id)
            .expect("sync job has a plugin ID");
        Some((plugin_id, outcomes))
    }

    pub(crate) fn complete(
        &mut self,
        storage: &mut Storage,
        plugin_id: &str,
        outcomes: Result<NetworkOutcomes, JoinError>,
        now: i64,
    ) -> Result<DispatchReport, &'static str> {
        let failure = match outcomes {
            Ok(outcomes) => match apply_dispatch_outcomes(storage, plugin_id, outcomes, now) {
                Ok(report) => return Ok(report),
                Err(error) => {
                    tracing::warn!(%plugin_id, %error, "Could not write plugin sync results");
                    "同步结果保存失败"
                }
            },
            Err(error) => {
                tracing::warn!(%plugin_id, %error, "Plugin sync task ended abnormally");
                "同步任务异常结束"
            }
        };
        if let Err(error) = storage.recover_plugin_inflight_outbox(plugin_id, now) {
            tracing::warn!(%plugin_id, %error, "Could not recover plugin sync claims");
            self.recovery_pending.insert(plugin_id.to_owned());
        }
        Err(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ham_core::SyncEventType;
    use ham_ingest::parse_adif_file;
    use ham_plugin_api::{
        HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities,
        PluginManifest, PluginPermissions, PushBatchRequest, PushBatchResponse, RecordPushOutcome,
        SyncPlugin,
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    const PLUGIN_ID: &str = "slow-site";

    struct SlowPlugin {
        manifest: PluginManifest,
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl SyncPlugin for SlowPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn health_check(&self, _: HealthCheckRequest) -> HealthCheckOutcome {
            HealthCheckOutcome::Ok { detail: None }
        }

        async fn push_batch(&self, request: PushBatchRequest) -> PushBatchResponse {
            self.entered.notify_one();
            self.release.notified().await;
            let results = request
                .records
                .into_iter()
                .map(|record| RecordPushOutcome {
                    task_id: record.task_id,
                    dedup_key: record.dedup_key,
                    outcome: PushOutcome::Synced {
                        remote_ref_id: None,
                    },
                })
                .collect();
            PushBatchResponse { results }
        }
    }

    fn insert_received_qso(storage: &mut Storage, call: &str, now: i64) {
        let text = format!(
            "<CALL:5>{call}<QSO_DATE:8>20261225<TIME_ON:6>141500<BAND:3>20M<MODE:3>FT8<EOR>"
        );
        let record = parse_adif_file(&text, "test").records.pop().unwrap();
        assert!(
            storage
                .ingest_qso_with_frame_dedup(
                    call,
                    "test",
                    &record,
                    SyncEventType::Upsert,
                    now,
                    1000,
                )
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn waiting_for_a_plugin_keeps_ingest_available_and_prevents_overlapping_claims() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_plugin_config(PLUGIN_ID, "0.1.0", true, true, 0)
            .unwrap();
        let registry = PluginRegistry::new();
        let plugin = Arc::new(SlowPlugin {
            manifest: PluginManifest {
                id: PLUGIN_ID.into(),
                name: "Slow test plugin".into(),
                version: "0.1.0".into(),
                api_version: PLUGIN_API_VERSION.into(),
                capabilities: PluginCapabilities {
                    supports_upsert: true,
                    supports_delete: false,
                    supports_batch: true,
                    max_batch_size: 10,
                },
                permissions: PluginPermissions {
                    allowed_hosts: Vec::new(),
                    timeout_ms: 5000,
                    max_rps: 1.0,
                },
            },
            entered: Notify::new(),
            release: Notify::new(),
        });
        registry.register(plugin.clone());
        insert_received_qso(&mut storage, "K1AAA", 1);

        let mut jobs = SyncJobs::default();
        let credentials = BTreeMap::new();
        jobs.start_due(&mut storage, &registry, &credentials, 2);
        tokio::time::timeout(Duration::from_secs(3), plugin.entered.notified())
            .await
            .unwrap();
        tokio::select! {
            _ = jobs.next() => panic!("the plugin is still blocked"),
            _ = std::future::ready(()) => insert_received_qso(&mut storage, "K1BBB", 3),
        }
        assert_eq!(storage.count_active_qsos().unwrap(), 2);
        assert_eq!(storage.count_synced_outbox().unwrap(), 0);
        jobs.start_due(&mut storage, &registry, &credentials, 4);
        assert_eq!(jobs.plugins.len(), 1);

        plugin.release.notify_one();
        let (id, outcomes) = tokio::time::timeout(Duration::from_secs(3), jobs.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, PLUGIN_ID);
        assert_eq!(
            jobs.complete(&mut storage, &id, outcomes, 5)
                .unwrap()
                .synced,
            1
        );
        assert_eq!(storage.claim_due_outbox(PLUGIN_ID, 6, 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_panicking_worker_releases_only_its_plugin_claims() {
        let mut storage = Storage::open_in_memory().unwrap();
        let peer = "peer-site";
        for plugin in [PLUGIN_ID, peer] {
            storage
                .upsert_plugin_config(plugin, "0.1.0", true, true, 0)
                .unwrap();
        }
        insert_received_qso(&mut storage, "K1AAA", 1);
        let claim = storage
            .claim_due_outbox(PLUGIN_ID, 2, 10)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(storage.claim_due_outbox(peer, 2, 10).unwrap().len(), 1);

        let mut jobs = SyncJobs::default();
        jobs.spawn(PLUGIN_ID.into(), async { panic!("test worker failure") });
        let (plugin, outcomes) = jobs.next().await.unwrap();
        assert_eq!(plugin, PLUGIN_ID);
        assert!(jobs.complete(&mut storage, &plugin, outcomes, 3).is_err());
        assert!(
            storage
                .claim_due_outbox(PLUGIN_ID, 4, 10)
                .unwrap()
                .is_empty()
        );
        let retry = storage.claim_due_outbox(PLUGIN_ID, 5_003, 10).unwrap();
        assert_eq!(
            retry.iter().map(|task| task.id).collect::<Vec<_>>(),
            [claim.id]
        );
        assert!(
            storage
                .claim_due_outbox(peer, 5_003, 10)
                .unwrap()
                .is_empty()
        );
    }
}
