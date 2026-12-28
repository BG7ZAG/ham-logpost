use crate::adif::qso_dto_to_adif;
use async_trait::async_trait;
use ham_plugin_api::{
    HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities, PluginManifest,
    PluginPermissions, PushBatchRequest, PushBatchResponse, PushOutcome, RecordPushOutcome,
    SyncEventType, SyncPlugin,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

pub const QRZ_PLUGIN_ID: &str = "qrz-logbook";
const QRZ_API_URL: &str = "https://logbook.qrz.com/api";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QrzCredentials {
    pub api_key: String,
}

/// QRZ.com Logbook 实时推送插件（官方 Logbook API）
pub struct QrzPlugin {
    manifest: PluginManifest,
    http: reqwest::Client,
}

impl QrzPlugin {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("HamLogPost/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        Self {
            manifest: PluginManifest {
                id: QRZ_PLUGIN_ID.into(),
                name: "QRZ Logbook".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: PLUGIN_API_VERSION.into(),
                capabilities: PluginCapabilities {
                    supports_upsert: true,
                    supports_delete: false,
                    supports_batch: false,
                    max_batch_size: 10,
                },
                permissions: PluginPermissions {
                    allowed_hosts: vec!["logbook.qrz.com".into()],
                    timeout_ms: 15_000,
                    max_rps: 2.0,
                },
            },
            http,
        }
    }
}

impl Default for QrzPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SyncPlugin for QrzPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome {
        let creds = match serde_json::from_str::<QrzCredentials>(&req.credentials_json) {
            Ok(c) if !c.api_key.trim().is_empty() => c,
            _ => {
                return HealthCheckOutcome::AuthError {
                    reason: "请先填写 QRZ Logbook API Key".into(),
                };
            }
        };

        let form = [("KEY", creds.api_key.trim()), ("ACTION", "STATUS")];
        let body = match self.http.post(QRZ_API_URL).form(&form).send().await {
            Ok(resp) if resp.status().is_success() => resp.text().await.unwrap_or_default(),
            Ok(resp) => {
                return HealthCheckOutcome::Unreachable {
                    reason: format!("QRZ 返回 HTTP {}", resp.status()),
                };
            }
            Err(e) => {
                return HealthCheckOutcome::Unreachable {
                    reason: format!("连接 QRZ 失败: {e}"),
                };
            }
        };

        let kv = parse_qrz_kv(&body);
        match kv.get("RESULT").map(String::as_str) {
            Some("OK") => {
                let count = kv.get("COUNT").map(String::as_str).unwrap_or("0");
                let confirmed = kv.get("CONFIRMED").map(String::as_str).unwrap_or("0");
                HealthCheckOutcome::Ok {
                    detail: Some(format!(
                        "日志簿已连通（共 {count} 条通联，{confirmed} 条确认）"
                    )),
                }
            }
            Some("AUTH") => HealthCheckOutcome::AuthError {
                reason: kv
                    .get("REASON")
                    .cloned()
                    .unwrap_or_else(|| "API Key 无效或订阅未开启 API 权限".into()),
            },
            _ => HealthCheckOutcome::Unreachable {
                reason: kv
                    .get("REASON")
                    .cloned()
                    .unwrap_or_else(|| format!("QRZ 返回异常: {body}")),
            },
        }
    }

    async fn push_batch(&self, req: PushBatchRequest) -> PushBatchResponse {
        if matches!(req.event_type, SyncEventType::Delete) {
            return PushBatchResponse {
                results: req
                    .records
                    .into_iter()
                    .map(|r| RecordPushOutcome {
                        task_id: r.task_id,
                        dedup_key: r.dedup_key,
                        outcome: PushOutcome::PermanentError {
                            reason: "QRZ Logbook 插件暂不支持远端删除".into(),
                        },
                    })
                    .collect(),
            };
        }

        let creds = match serde_json::from_str::<QrzCredentials>(&req.credentials_json) {
            Ok(c) if !c.api_key.trim().is_empty() => c,
            _ => {
                return PushBatchResponse {
                    results: req
                        .records
                        .into_iter()
                        .map(|r| RecordPushOutcome {
                            task_id: r.task_id,
                            dedup_key: r.dedup_key,
                            outcome: PushOutcome::AuthError {
                                reason: "缺少 QRZ Logbook API Key".into(),
                            },
                        })
                        .collect(),
                };
            }
        };

        let mut results = Vec::with_capacity(req.records.len());
        for record in crate::station_records(req.records, None, &mut results) {
            let adif = qso_dto_to_adif(&record);
            let form = [
                ("KEY", creds.api_key.trim()),
                ("ACTION", "INSERT"),
                ("OPTION", "REPLACE"),
                ("ADIF", adif.as_str()),
            ];

            let outcome = match self.http.post(QRZ_API_URL).form(&form).send().await {
                Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => PushOutcome::AuthError {
                    reason: format!("QRZ 鉴权失败: HTTP {}", resp.status()),
                },
                Ok(resp) if resp.status().as_u16() == 429 || resp.status().is_server_error() => {
                    PushOutcome::RetryAfter {
                        delay_ms: 15_000,
                        reason: format!("QRZ 临时不可用: HTTP {}", resp.status()),
                    }
                }
                Ok(resp) if resp.status().is_success() => {
                    let text = resp.text().await.unwrap_or_default();
                    classify_qrz_push(&text)
                }
                Ok(resp) => PushOutcome::PermanentError {
                    reason: format!("QRZ 返回 HTTP {}", resp.status()),
                },
                Err(e) => PushOutcome::RetryAfter {
                    delay_ms: 15_000,
                    reason: format!("请求 QRZ 网络失败: {e}"),
                },
            };

            results.push(RecordPushOutcome {
                task_id: record.task_id,
                dedup_key: record.dedup_key,
                outcome,
            });
        }

        PushBatchResponse { results }
    }
}

fn classify_qrz_push(body: &str) -> PushOutcome {
    let fields = parse_qrz_kv(body);
    let reason = fields.get("REASON");
    match fields.get("RESULT").map(String::as_str) {
        Some("OK" | "REPLACE") => PushOutcome::Synced {
            remote_ref_id: fields.get("LOGID").cloned(),
        },
        Some("AUTH") => PushOutcome::AuthError {
            reason: reason
                .cloned()
                .unwrap_or_else(|| "QRZ API Key 鉴权失败".into()),
        },
        Some("FAIL")
            if reason.is_some_and(|text| {
                matches!(
                    text.to_ascii_lowercase().as_str(),
                    "duplicate" | "duplicate qso" | "qso already exists"
                )
            }) =>
        {
            PushOutcome::Synced {
                remote_ref_id: fields.get("LOGID").cloned(),
            }
        }
        Some("FAIL") => PushOutcome::PermanentError {
            reason: reason.cloned().unwrap_or_else(|| "QRZ 拒绝写入 QSO".into()),
        },
        _ => PushOutcome::RetryAfter {
            delay_ms: 15_000,
            reason: "QRZ 响应无法确认该通联已写入".into(),
        },
    }
}

/// 解析 QRZ Logbook 响应（形如 `RESULT=OK&LOGID=12345&COUNT=1`）
pub(crate) fn parse_qrz_kv(body: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in body.trim().split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_requires_confirmed_success_or_an_explicit_duplicate() {
        assert!(matches!(
            classify_qrz_push("RESULT=FAIL&REASON=Could not check for duplicates"),
            PushOutcome::PermanentError { .. }
        ));
        assert!(matches!(
            classify_qrz_push("<html>duplicate maintenance</html>"),
            PushOutcome::RetryAfter { .. }
        ));
        assert!(matches!(
            classify_qrz_push("RESULT=FAIL&REASON=Duplicate QSO"),
            PushOutcome::Synced { .. }
        ));
        assert!(
            matches!(classify_qrz_push("RESULT=OK&LOGID=12345"), PushOutcome::Synced { remote_ref_id: Some(id) } if id == "12345")
        );
    }

    #[test]
    fn parses_qrz_api_key_value_response() {
        let kv = parse_qrz_kv("RESULT=OK&LOGID=987654&COUNT=1\r\n");
        assert_eq!(kv.get("RESULT").map(String::as_str), Some("OK"));
        assert_eq!(kv.get("LOGID").map(String::as_str), Some("987654"));
    }
}
