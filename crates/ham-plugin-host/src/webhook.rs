use async_trait::async_trait;
use ham_plugin_api::{
    HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities, PluginManifest,
    PluginPermissions, PushBatchRequest, PushBatchResponse, PushOutcome, RecordPushOutcome,
    SyncPlugin,
};
use serde::Deserialize;
use std::time::Duration;

#[derive(Debug, Deserialize)]
struct WebhookCredentials {
    url: String,
    #[serde(default)]
    bearer_token: Option<String>,
}

/// 通用 HTTP/Webhook 推送插件（支持任意自定义日志接收端或自建服务）
pub struct WebhookPlugin {
    manifest: PluginManifest,
    http: reqwest::Client,
}

impl WebhookPlugin {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        Self {
            manifest: PluginManifest {
                id: "webhook-builtin".into(),
                name: "通用 HTTP Webhook".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: PLUGIN_API_VERSION.into(),
                capabilities: PluginCapabilities {
                    supports_upsert: true,
                    // 当前请求体仅包含记录数组，无事件类型字段；先禁用删除能力，
                    // 避免接收端把删除误当写入。后续引入明确事件标头后再启用。
                    supports_delete: false,
                    supports_batch: true,
                    max_batch_size: 20,
                },
                permissions: PluginPermissions {
                    allowed_hosts: vec!["*".into()],
                    timeout_ms: 10_000,
                    max_rps: 5.0,
                },
            },
            http,
        }
    }
}

impl Default for WebhookPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SyncPlugin for WebhookPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome {
        let creds = match serde_json::from_str::<WebhookCredentials>(&req.credentials_json) {
            Ok(c) if !c.url.trim().is_empty() => c,
            _ => {
                return HealthCheckOutcome::AuthError {
                    reason: "请先配置有效的 Webhook URL".into(),
                };
            }
        };

        let mut builder = self.http.head(&creds.url);
        if let Some(token) = creds.bearer_token.filter(|t| !t.trim().is_empty()) {
            builder = builder.bearer_auth(token);
        }

        match builder.send().await {
            Ok(resp) if resp.status().is_success() || resp.status().as_u16() == 405 => {
                HealthCheckOutcome::Ok {
                    detail: Some(format!("HTTP {}", resp.status())),
                }
            }
            Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                HealthCheckOutcome::AuthError {
                    reason: format!("鉴权失败: HTTP {}", resp.status()),
                }
            }
            Ok(resp) => HealthCheckOutcome::Unreachable {
                reason: format!("服务返回异常状态: HTTP {}", resp.status()),
            },
            Err(e) => HealthCheckOutcome::Unreachable {
                reason: format!("网络不可达: {e}"),
            },
        }
    }

    async fn push_batch(&self, req: PushBatchRequest) -> PushBatchResponse {
        if matches!(req.event_type, ham_plugin_api::SyncEventType::Delete) {
            return PushBatchResponse {
                results: req
                    .records
                    .into_iter()
                    .map(|r| RecordPushOutcome {
                        task_id: r.task_id,
                        dedup_key: r.dedup_key,
                        outcome: PushOutcome::PermanentError {
                            reason: "Webhook 当前请求体不含事件类型，暂不支持删除事件".into(),
                        },
                    })
                    .collect(),
            };
        }
        let creds = match serde_json::from_str::<WebhookCredentials>(&req.credentials_json) {
            Ok(c) if !c.url.trim().is_empty() => c,
            _ => {
                let results = req
                    .records
                    .into_iter()
                    .map(|r| RecordPushOutcome {
                        task_id: r.task_id,
                        dedup_key: r.dedup_key,
                        outcome: PushOutcome::AuthError {
                            reason: "缺少有效的 Webhook URL".into(),
                        },
                    })
                    .collect();
                return PushBatchResponse { results };
            }
        };

        let mut results = Vec::with_capacity(req.records.len());
        let records = crate::station_records(req.records, None, &mut results);
        if records.is_empty() {
            return PushBatchResponse { results };
        }
        let body = match serde_json::to_vec(&records) {
            Ok(b) => b,
            Err(e) => {
                results.extend(records.into_iter().map(|r| RecordPushOutcome {
                    task_id: r.task_id,
                    dedup_key: r.dedup_key,
                    outcome: PushOutcome::PermanentError {
                        reason: format!("serialize error: {e}"),
                    },
                }));
                return PushBatchResponse { results };
            }
        };

        let mut builder = self
            .http
            .post(&creds.url)
            .header("Content-Type", "application/json")
            .body(body);
        if let Some(token) = creds.bearer_token.filter(|t| !t.trim().is_empty()) {
            builder = builder.bearer_auth(token);
        }

        let outcome = match builder.send().await {
            Ok(resp) if resp.status().is_success() => PushOutcome::Synced {
                remote_ref_id: None,
            },
            Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                PushOutcome::AuthError {
                    reason: format!("HTTP {}", resp.status()),
                }
            }
            Ok(resp) if resp.status().as_u16() == 429 || resp.status().is_server_error() => {
                PushOutcome::RetryAfter {
                    delay_ms: 10_000,
                    reason: format!("HTTP {}", resp.status()),
                }
            }
            Ok(resp) => PushOutcome::PermanentError {
                reason: format!("HTTP {}", resp.status()),
            },
            Err(e) => PushOutcome::RetryAfter {
                delay_ms: 10_000,
                reason: format!("network error: {e}"),
            },
        };

        results.extend(records.into_iter().map(|r| RecordPushOutcome {
            task_id: r.task_id,
            dedup_key: r.dedup_key,
            outcome: outcome.clone(),
        }));

        PushBatchResponse { results }
    }
}
