use crate::adif::qso_dto_to_adif;
use async_trait::async_trait;
use ham_plugin_api::{
    HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities, PluginManifest,
    PluginPermissions, PushBatchRequest, PushBatchResponse, PushOutcome, RecordPushOutcome,
    SyncEventType, SyncPlugin,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const WAVELOG_PLUGIN_ID: &str = "wavelog";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WavelogCredentials {
    /// 自建 Wavelog / Cloudlog 站点根地址，如 https://log.example.com
    pub base_url: String,
    pub api_key: String,
    pub station_profile_id: String,
}

#[derive(Debug, Serialize)]
struct WavelogQsoReq<'a> {
    key: &'a str,
    station_profile_id: i64,
    #[serde(rename = "type")]
    payload_type: &'a str,
    string: &'a str,
}

/// Wavelog / Cloudlog 自建日志站实时推送插件
pub struct WavelogPlugin {
    manifest: PluginManifest,
    http: reqwest::Client,
}

impl WavelogPlugin {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("HamLogPost/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        Self {
            manifest: PluginManifest {
                id: WAVELOG_PLUGIN_ID.into(),
                name: "Wavelog / Cloudlog".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: PLUGIN_API_VERSION.into(),
                capabilities: PluginCapabilities {
                    supports_upsert: true,
                    supports_delete: false,
                    supports_batch: false,
                    max_batch_size: 20,
                },
                permissions: PluginPermissions {
                    allowed_hosts: vec!["*".into()],
                    timeout_ms: 15_000,
                    max_rps: 5.0,
                },
            },
            http,
        }
    }
}

impl Default for WavelogPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SyncPlugin for WavelogPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome {
        let creds = match serde_json::from_str::<WavelogCredentials>(&req.credentials_json) {
            Ok(c) if !c.base_url.trim().is_empty() && !c.api_key.trim().is_empty() => c,
            _ => {
                return HealthCheckOutcome::AuthError {
                    reason: "请填写 Wavelog / Cloudlog 站点地址与 API Key".into(),
                };
            }
        };

        let base = creds.base_url.trim().trim_end_matches('/');
        // Wavelog/Cloudlog 的鉴权接口要求 POST 表单体，避免把 API Key 写入 URL。
        let auth_url = format!("{base}/index.php/api/auth");
        let form = [("key", creds.api_key.trim())];
        match self.http.post(&auth_url).form(&form).send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                match classify_wavelog_auth(&text) {
                    AuthProbe::Ok => HealthCheckOutcome::Ok {
                        detail: Some("API Key 校验通过，站点连通正常".into()),
                    },
                    AuthProbe::AuthError => HealthCheckOutcome::AuthError {
                        reason: "Wavelog API Key 校验失败".into(),
                    },
                    AuthProbe::Unclear => HealthCheckOutcome::Unreachable {
                        reason: "Wavelog 鉴权响应格式无法识别（请确认站点版本与 API 已启用）"
                            .into(),
                    },
                }
            }
            Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                HealthCheckOutcome::AuthError {
                    reason: format!("Wavelog 鉴权失败（HTTP {}）", resp.status()),
                }
            }
            Ok(resp) => HealthCheckOutcome::Unreachable {
                reason: format!("Wavelog 返回 HTTP {}", resp.status()),
            },
            Err(e) => HealthCheckOutcome::Unreachable {
                reason: format!("连接 Wavelog 失败: {e}"),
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
                            reason: "Wavelog / Cloudlog API 暂不支持远端删除".into(),
                        },
                    })
                    .collect(),
            };
        }

        let creds = match serde_json::from_str::<WavelogCredentials>(&req.credentials_json) {
            Ok(c)
                if !c.base_url.trim().is_empty()
                    && !c.api_key.trim().is_empty()
                    && !c.station_profile_id.trim().is_empty() =>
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
                                reason:
                                    "请完整填写 Wavelog 站点地址、API Key 和 Station Profile ID"
                                        .into(),
                            },
                        })
                        .collect(),
                };
            }
        };

        let base = creds.base_url.trim().trim_end_matches('/');
        let qso_url = format!("{base}/index.php/api/qso");
        let station_profile_id: i64 = creds.station_profile_id.trim().parse().unwrap_or(0);
        if station_profile_id <= 0 {
            let results = req
                .records
                .into_iter()
                .map(|r| RecordPushOutcome {
                    task_id: r.task_id,
                    dedup_key: r.dedup_key,
                    outcome: PushOutcome::PermanentError {
                        reason: "Station Profile ID 必须为正整数".into(),
                    },
                })
                .collect();
            return PushBatchResponse { results };
        }

        let mut results = Vec::with_capacity(req.records.len());
        for record in crate::station_records(req.records, None, &mut results) {
            let adif = qso_dto_to_adif(&record);
            let payload = WavelogQsoReq {
                key: creds.api_key.trim(),
                station_profile_id,
                payload_type: "adif",
                string: &adif,
            };

            let outcome = match self.http.post(&qso_url).json(&payload).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let body = resp.text().await.unwrap_or_default();
                    match classify_wavelog_push(&body) {
                        PushProbe::Synced => PushOutcome::Synced {
                            remote_ref_id: None,
                        },
                        PushProbe::Duplicate => PushOutcome::Synced {
                            remote_ref_id: None,
                        },
                        PushProbe::AuthError => PushOutcome::AuthError {
                            reason: "Wavelog API Key 无效或已失去写入权限".into(),
                        },
                        PushProbe::Rejected => PushOutcome::PermanentError {
                            reason: "Wavelog 拒绝写入该条 QSO（请检查 Station Profile ID）".into(),
                        },
                        PushProbe::Unclear => PushOutcome::RetryAfter {
                            delay_ms: 15_000,
                            reason: "Wavelog 响应无法识别（空正文或非预期页面），稍后重试".into(),
                        },
                    }
                }
                Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                    PushOutcome::AuthError {
                        reason: format!("Wavelog 鉴权失败（HTTP {}）", resp.status()),
                    }
                }
                Ok(resp) if resp.status().as_u16() == 429 || resp.status().is_server_error() => {
                    PushOutcome::RetryAfter {
                        delay_ms: 15_000,
                        reason: format!("Wavelog 临时不可用（HTTP {}）", resp.status()),
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    PushOutcome::PermanentError {
                        reason: format!("Wavelog 返回 HTTP {status}: {body}"),
                    }
                }
                Err(e) => PushOutcome::RetryAfter {
                    delay_ms: 15_000,
                    reason: format!("请求 Wavelog 网络失败: {e}"),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthProbe {
    Ok,
    AuthError,
    Unclear,
}

fn classify_wavelog_auth(body: &str) -> AuthProbe {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return AuthProbe::Unclear;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let status = v
            .get("status")
            .and_then(|x| x.as_str())
            .map(|s| s.to_ascii_lowercase());
        let message = v
            .get("message")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let auth_failure = message.contains("invalid")
            || message.contains("incorrect")
            || message.contains("unauthorized")
            || message.contains("forbidden")
            || message.contains("denied");
        return match status.as_deref() {
            Some("success") | Some("ok") if !auth_failure => AuthProbe::Ok,
            Some("error") | Some("failed") | Some("fail") => {
                if auth_failure || message.contains("key") || message.contains("auth") {
                    AuthProbe::AuthError
                } else {
                    AuthProbe::Unclear
                }
            }
            _ if auth_failure => AuthProbe::AuthError,
            _ => AuthProbe::Unclear,
        };
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "valid" || lower == "valid api key" || lower == "ok" {
        AuthProbe::Ok
    } else if lower.contains("invalid")
        || lower.contains("incorrect")
        || lower.contains("unauthorized")
        || lower.contains("denied")
    {
        AuthProbe::AuthError
    } else {
        AuthProbe::Unclear
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushProbe {
    Synced,
    Duplicate,
    AuthError,
    Rejected,
    Unclear,
}

fn classify_wavelog_push(body: &str) -> PushProbe {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return PushProbe::Unclear;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let status = v
            .get("status")
            .and_then(|x| x.as_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let message = v
            .get("message")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if lower.contains("incorrect api key")
            || lower.contains("invalid api key")
            || message.contains("unauthorized")
            || message.contains("forbidden")
            || message.contains("permission denied")
        {
            return PushProbe::AuthError;
        }
        if status == "duplicate"
            || matches!(
                message.trim(),
                "duplicate" | "duplicate qso" | "qso already exists"
            )
        {
            return PushProbe::Duplicate;
        }
        if matches!(status.as_str(), "failed" | "error") {
            return PushProbe::Rejected;
        }
        if message.trim() == "valid api key" {
            return PushProbe::Unclear;
        }
        if matches!(status.as_str(), "success" | "created" | "updated" | "ok") {
            return PushProbe::Synced;
        }
        return PushProbe::Unclear;
    }
    if lower == "ok" || lower == "success" {
        return PushProbe::Synced;
    }
    if lower == "duplicate" {
        return PushProbe::Duplicate;
    }
    if lower.contains("incorrect api key") || lower.contains("invalid api key") {
        return PushProbe::AuthError;
    }
    PushProbe::Unclear
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_probe_parses_json_and_rejects_sloppy_substrings() {
        assert_eq!(
            classify_wavelog_auth(r#"{"status":"success","message":"Valid API Key"}"#),
            AuthProbe::Ok
        );
        assert_eq!(
            classify_wavelog_auth(r#"{"status":"error","message":"Invalid API Key"}"#),
            AuthProbe::AuthError
        );
        assert_eq!(
            classify_wavelog_auth("Invalid API Key"),
            AuthProbe::AuthError
        );
        assert_eq!(
            classify_wavelog_auth(r#"{"message":"Invalid API Key"}"#),
            AuthProbe::AuthError
        );
        assert_eq!(classify_wavelog_auth(""), AuthProbe::Unclear);
        assert_eq!(
            classify_wavelog_auth("this server mentions rw in unrelated text"),
            AuthProbe::Unclear
        );
    }

    #[test]
    fn push_probe_detects_duplicate_and_auth_failures() {
        assert_eq!(
            classify_wavelog_push(r#"{"status":"duplicate","message":"QSO already exists"}"#),
            PushProbe::Duplicate
        );
        assert_eq!(
            classify_wavelog_push(r#"{"status":"failed","message":"Incorrect API Key"}"#),
            PushProbe::AuthError
        );
        assert_eq!(
            classify_wavelog_push(r#"{"status":"created","message":"QSO Created"}"#),
            PushProbe::Synced
        );
        // HTML 登录页/错误页不能误判为同步成功
        assert_eq!(
            classify_wavelog_push("<html><body>Login required</body></html>"),
            PushProbe::Unclear
        );
        assert_eq!(classify_wavelog_push(""), PushProbe::Unclear);
        assert_eq!(
            classify_wavelog_push("Invalid API Key"),
            PushProbe::AuthError
        );
        for body in [
            "Valid API Key",
            r#"{"status":"ok","message":"Valid API Key"}"#,
        ] {
            assert_eq!(classify_wavelog_push(body), PushProbe::Unclear);
        }
        for body in [
            r#"{"status":"error","message":"Could not check for duplicates"}"#,
            r#"{"status":"error","message":"Invalid QSO"}"#,
        ] {
            assert_eq!(classify_wavelog_push(body), PushProbe::Rejected);
        }
        assert_eq!(classify_wavelog_push("ok"), PushProbe::Synced);
        assert_eq!(
            classify_wavelog_push("some unknown body"),
            PushProbe::Unclear
        );
    }

    #[tokio::test]
    async fn mock_http_auth_and_push_only_synced_on_explicit_success() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = Arc::new(Mutex::new("ok".to_string()));
        let body_srv = body.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let current = body_srv.lock().unwrap().clone();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    current.len(),
                    current
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        let plugin = WavelogPlugin::new();
        let creds = serde_json::json!({"base_url": format!("http://{addr}"), "api_key": "k", "station_profile_id": "1"}).to_string();
        let check = plugin
            .health_check(HealthCheckRequest {
                credentials_json: creds.clone(),
            })
            .await;
        assert!(matches!(check, HealthCheckOutcome::Ok { .. }));
        *body.lock().unwrap() = "Invalid API Key".into();
        let check = plugin
            .health_check(HealthCheckRequest {
                credentials_json: creds.clone(),
            })
            .await;
        assert!(matches!(check, HealthCheckOutcome::AuthError { .. }));
        *body.lock().unwrap() = "".into();
        let req = PushBatchRequest {
            event_type: SyncEventType::Upsert,
            records: vec![ham_plugin_api::QsoDto {
                task_id: None,
                dedup_key: "k1".into(),
                qcs_identity: None,
                station_callsign: Some("BG7ZA".into()),
                operator: None,
                my_gridsquare: None,
                callsign: "JA1ABC".into(),
                qso_date_utc: "20261218".into(),
                time_on_utc: "081530".into(),
                band: "20M".into(),
                freq_mhz: Some(14.074),
                mode: "FT8".into(),
                submode: None,
                rst_sent: Some("59".into()),
                rst_rcvd: Some("59".into()),
                gridsquare: None,
                contest_name: None,
                comment: None,
                extra_adif_json: None,
                remote_ref_id: None,
            }],
            credentials_json: creds.clone(),
        };
        let resp = plugin.push_batch(req.clone()).await;
        assert!(matches!(
            resp.results[0].outcome,
            PushOutcome::RetryAfter { .. }
        ));
        *body.lock().unwrap() = r#"{"status":"created","message":"QSO Created"}"#.into();
        let resp = plugin.push_batch(req).await;
        assert!(matches!(
            resp.results[0].outcome,
            PushOutcome::Synced { .. }
        ));
    }
}
