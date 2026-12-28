use crate::adif::qso_dto_to_adif;
use async_trait::async_trait;
use ham_plugin_api::{
    HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities, PluginManifest,
    PluginPermissions, PushBatchRequest, PushBatchResponse, PushOutcome, RecordPushOutcome,
    SyncEventType, SyncPlugin,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const CLUBLOG_PLUGIN_ID: &str = "clublog";
const CLUBLOG_REALTIME_URL: &str = "https://clublog.org/realtime.php";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClubLogCredentials {
    pub email: String,
    /// ClubLog 个人账户密码或 Application Password
    pub password: String,
    pub callsign: String,
    pub api_key: String,
}

/// ClubLog 实时单条推送插件（https://clublog.org/realtime.php）
pub struct ClubLogPlugin {
    manifest: PluginManifest,
    http: reqwest::Client,
}

impl ClubLogPlugin {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("HamLogPost/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        Self {
            manifest: PluginManifest {
                id: CLUBLOG_PLUGIN_ID.into(),
                name: "Club Log".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: PLUGIN_API_VERSION.into(),
                capabilities: PluginCapabilities {
                    supports_upsert: true,
                    supports_delete: false,
                    supports_batch: false,
                    max_batch_size: 10,
                },
                permissions: PluginPermissions {
                    allowed_hosts: vec!["clublog.org".into()],
                    timeout_ms: 15_000,
                    max_rps: 2.0,
                },
            },
            http,
        }
    }
}

impl Default for ClubLogPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SyncPlugin for ClubLogPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome {
        let creds = match serde_json::from_str::<ClubLogCredentials>(&req.credentials_json) {
            Ok(c)
                if !c.email.trim().is_empty()
                    && !c.password.trim().is_empty()
                    && !c.callsign.trim().is_empty()
                    && !c.api_key.trim().is_empty() =>
            {
                c
            }
            _ => {
                return HealthCheckOutcome::AuthError {
                    reason: "请完整填写 ClubLog 邮箱、应用密码、呼号与 API Key".into(),
                };
            }
        };

        // 使用实时接口上传空 ADIF 头完成鉴权探测：不会写入任何 QSO，
        // 且凭据仅通过 POST 表单体发送，避免泄露到 URL/代理访问日志。
        let call_upper = creds.callsign.trim().to_ascii_uppercase();
        let form = [
            ("email", creds.email.trim()),
            ("password", creds.password.trim()),
            ("callsign", call_upper.as_str()),
            ("api", creds.api_key.trim()),
            ("adif", "<adif_ver:5>3.1.0<eoh>"),
        ];
        match self
            .http
            .post(CLUBLOG_REALTIME_URL)
            .form(&form)
            .send()
            .await
        {
            Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                HealthCheckOutcome::AuthError {
                    reason: format!("ClubLog 鉴权失败（HTTP {}）", resp.status()),
                }
            }
            Ok(resp) if resp.status().is_success() => {
                let body = resp.text().await.unwrap_or_default();
                match classify_clublog_response(&body) {
                    ClubLogResponse::ProbeAccepted => HealthCheckOutcome::Ok {
                        detail: Some(format!("已连通 Club Log（呼号 {}）", creds.callsign.trim())),
                    },
                    ClubLogResponse::AuthError => HealthCheckOutcome::AuthError {
                        reason: "ClubLog 凭据或 API Key 校验未通过".into(),
                    },
                    ClubLogResponse::RateLimited => HealthCheckOutcome::Unreachable {
                        reason: "ClubLog 当前限流，请稍后再测试".into(),
                    },
                    ClubLogResponse::Rejected => HealthCheckOutcome::Unreachable {
                        reason: "ClubLog 拒绝探测请求（请检查接口参数）".into(),
                    },
                    ClubLogResponse::Uploaded | ClubLogResponse::Duplicate => {
                        HealthCheckOutcome::Unreachable {
                            reason: "ClubLog 对空 ADIF 探测返回了意外的通联记录状态".into(),
                        }
                    }
                    ClubLogResponse::Unclear => HealthCheckOutcome::Unreachable {
                        reason: "ClubLog 响应无法识别（空正文或未知页面），请确认站点接口".into(),
                    },
                }
            }
            Ok(resp) => HealthCheckOutcome::Unreachable {
                reason: format!("ClubLog 返回 HTTP {}", resp.status()),
            },
            Err(e) => HealthCheckOutcome::Unreachable {
                reason: format!("连接 ClubLog 失败: {e}"),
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
                            reason: "Club Log 插件暂不支持自动删除远端记录".into(),
                        },
                    })
                    .collect(),
            };
        }

        let creds = match serde_json::from_str::<ClubLogCredentials>(&req.credentials_json) {
            Ok(c)
                if !c.email.trim().is_empty()
                    && !c.password.trim().is_empty()
                    && !c.callsign.trim().is_empty()
                    && !c.api_key.trim().is_empty() =>
            {
                c
            }
            _ => {
                return PushBatchResponse {
                    results: req
                        .records
                        .into_iter()
                        .map(|r| RecordPushOutcome {
                            task_id: r.task_id,
                            dedup_key: r.dedup_key,
                            outcome: PushOutcome::AuthError {
                                reason: "ClubLog 凭据不完整".into(),
                            },
                        })
                        .collect(),
                };
            }
        };

        let call = creds.callsign.trim().to_ascii_uppercase();
        let mut results = Vec::with_capacity(req.records.len());
        for record in crate::station_records(req.records, Some(&call), &mut results) {
            let adif = qso_dto_to_adif(&record);
            let form = [
                ("email", creds.email.trim()),
                ("password", creds.password.trim()),
                ("callsign", call.as_str()),
                ("api", creds.api_key.trim()),
                ("adif", adif.as_str()),
            ];

            let outcome = match self
                .http
                .post(CLUBLOG_REALTIME_URL)
                .form(&form)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    // ClubLog realtime.php 即使鉴权失败也可能返回 HTTP 200，需要按响应体区分
                    let body = resp.text().await.unwrap_or_default();
                    classify_clublog_push(&body)
                }
                Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                    PushOutcome::AuthError {
                        reason: format!("ClubLog 拒绝访问: HTTP {}", resp.status()),
                    }
                }
                Ok(resp) if resp.status().as_u16() == 429 || resp.status().is_server_error() => {
                    PushOutcome::RetryAfter {
                        delay_ms: 15_000,
                        reason: format!("ClubLog 临时不可用: HTTP {}", resp.status()),
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    PushOutcome::PermanentError {
                        reason: format!("ClubLog 返回 HTTP {status}: {body}"),
                    }
                }
                Err(e) => PushOutcome::RetryAfter {
                    delay_ms: 15_000,
                    reason: format!("请求 ClubLog 网络失败: {e}"),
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

#[derive(Debug, PartialEq, Eq)]
enum ClubLogResponse {
    ProbeAccepted,
    Uploaded,
    Duplicate,
    AuthError,
    Unclear,
    RateLimited,
    Rejected,
}

fn classify_clublog_response(body: &str) -> ClubLogResponse {
    let lower = body.trim().to_ascii_lowercase();
    if lower.contains("invalid login")
        || lower.contains("invalid email")
        || lower.contains("invalid password")
        || lower.contains("invalid api")
        || lower.contains("api key not found")
        || lower.contains("not authorized")
        || lower.contains("callsign mismatch")
        || lower.contains("authentication failed")
        || lower.contains("access denied")
    {
        return ClubLogResponse::AuthError;
    }
    if lower.contains("too many") || lower.contains("rate limit") || lower.contains("slow down") {
        return ClubLogResponse::RateLimited;
    }
    if lower.contains("invalid adif")
        || lower.contains("adif error")
        || lower.contains("invalid qso")
        || lower.contains("rejected")
        || lower.contains("qso not added")
    {
        return ClubLogResponse::Rejected;
    }
    match lower.as_str() {
        "ok" | "success" | "accepted" | "0 qsos uploaded" | "0 qso uploaded" => {
            ClubLogResponse::ProbeAccepted
        }
        "qso added"
        | "qso uploaded"
        | "uploaded successfully"
        | "1 qso uploaded"
        | "1 qsos uploaded" => ClubLogResponse::Uploaded,
        "duplicate" | "duplicate qso" | "qso already exists" => ClubLogResponse::Duplicate,
        _ => ClubLogResponse::Unclear,
    }
}

fn classify_clublog_push(body: &str) -> PushOutcome {
    match classify_clublog_response(body) {
        ClubLogResponse::Uploaded | ClubLogResponse::Duplicate => PushOutcome::Synced {
            remote_ref_id: None,
        },
        ClubLogResponse::AuthError => PushOutcome::AuthError {
            reason: "ClubLog 鉴权失败或呼号不匹配".into(),
        },
        ClubLogResponse::RateLimited => PushOutcome::RetryAfter {
            delay_ms: 30_000,
            reason: "ClubLog 限流，稍后自动重试".into(),
        },
        ClubLogResponse::Rejected => PushOutcome::PermanentError {
            reason: "ClubLog 拒绝该通联记录（ADIF 校验失败）".into(),
        },
        ClubLogResponse::ProbeAccepted => PushOutcome::RetryAfter {
            delay_ms: 15_000,
            reason: "ClubLog 未确认该通联记录已上传，稍后重试".into(),
        },
        ClubLogResponse::Unclear => PushOutcome::RetryAfter {
            delay_ms: 15_000,
            reason: "ClubLog 响应无法识别（空正文或未知页面），稍后重试".into(),
        },
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_acknowledgments_do_not_confirm_uploads() {
        for body in ["OK", "Success", "Accepted", " 0 QSOs uploaded\r\n"] {
            assert_eq!(
                classify_clublog_response(body),
                ClubLogResponse::ProbeAccepted
            );
            assert!(matches!(
                classify_clublog_push(body),
                PushOutcome::RetryAfter { .. }
            ));
        }
    }

    #[test]
    fn push_requires_an_explicit_upload_or_duplicate_status() {
        for body in [
            "1 QSO uploaded",
            "QSO added",
            "Uploaded successfully",
            "Duplicate QSO",
        ] {
            assert!(matches!(
                classify_clublog_push(body),
                PushOutcome::Synced { .. }
            ));
        }
        for body in [
            "",
            "<html>QSO added</html>",
            "No QSO added",
            "Status: not uploaded successfully",
            "Could not check for duplicates",
        ] {
            assert!(matches!(
                classify_clublog_push(body),
                PushOutcome::RetryAfter { .. }
            ));
        }
    }

    #[test]
    fn response_classification_preserves_errors() {
        assert_eq!(
            classify_clublog_response("Invalid login"),
            ClubLogResponse::AuthError
        );
        assert!(matches!(
            classify_clublog_push("Invalid API key"),
            PushOutcome::AuthError { .. }
        ));
        assert!(matches!(
            classify_clublog_push("Too many requests"),
            PushOutcome::RetryAfter {
                delay_ms: 30_000,
                ..
            }
        ));
        assert!(matches!(
            classify_clublog_push("Invalid ADIF"),
            PushOutcome::PermanentError { .. }
        ));
    }
}
