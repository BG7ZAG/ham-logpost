use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use cbc::Encryptor;
use cipher::block_padding::Pkcs7;
use cipher::{BlockEncryptMut, KeyIvInit};
use ham_plugin_api::{
    HealthCheckOutcome, HealthCheckRequest, PLUGIN_API_VERSION, PluginCapabilities, PluginManifest,
    PluginPermissions, PushBatchRequest, PushBatchResponse, PushOutcome, QsoDto, RecordPushOutcome,
    SyncEventType, SyncPlugin,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sm4::Sm4;
use std::collections::BTreeMap;
use std::time::Duration;
use time::{Date, Month, PrimitiveDateTime, Time};
use uuid::Uuid;

pub const QCS_PLUGIN_ID: &str = "qcs-pat";
pub const QCS_DEFAULT_API_BASE: &str = "https://api.qcslog.cn/qcs/api";

/// 固定 UUIDv5 命名空间，使每条通联的持久化身份派生出稳定的 client_record_id。
const QCS_CLIENT_RECORD_NS: Uuid = Uuid::from_u128(0x6d3b_1f92_4c7a_4b2e_9f13_8a52_7e40_9c11);

type Sm4CbcEnc = Encryptor<Sm4>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QcsCredentials {
    #[serde(default = "default_api_base")]
    pub api_base: String,
    /// QCS 个人中心创建的 PAT 原文（16 字节 Base64 编码）
    pub pat_token: String,
    /// QCS 台站 ID
    pub station_id: i64,
    /// 选定台站的完整本台呼号（当本地 QSO 未填 station_callsign 时回退使用）
    #[serde(default)]
    pub station_callsign: Option<String>,
    /// 可选：本次通联使用的台址版本
    #[serde(default)]
    pub station_location_version: Option<i64>,
    /// 可选：历史台址未知时标记为 true
    #[serde(default)]
    pub station_location_unknown: bool,
}

fn default_api_base() -> String {
    QCS_DEFAULT_API_BASE.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QcsStationItem {
    pub id: i64,
    pub callsign: String,
    #[serde(default)]
    pub dxcc: String,
    #[serde(default)]
    pub grid: String,
    #[serde(default)]
    pub itu: String,
    #[serde(default)]
    pub cq: String,
    #[serde(default)]
    pub station_location: String,
    #[serde(default)]
    pub province_code: Option<String>,
    /// 审核状态（qsl-services: 1 = 已通过）
    #[serde(default)]
    pub status: Option<i16>,
    /// 是否被管理员禁用（qsl-services `station.disabled`）
    #[serde(default)]
    pub disabled: Option<bool>,
    /// 是否为历史呼号台站（仅允许历史 QSO 导入）
    #[serde(default)]
    pub historical_only: bool,
    /// 保留服务端返回的其余字段，兼容未来字段命名变化
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl QcsStationItem {
    /// 台站是否处于启用（有效）状态；对齐 qsl-services：disabled == true 或审核状态非已通过均视为无效。
    pub fn is_active(&self) -> bool {
        if self.disabled.unwrap_or(false) {
            return false;
        }
        if let Some(status) = self.status
            && status != 1
        {
            return false;
        }
        !station_looks_disabled(self)
    }
}

fn station_looks_disabled(station: &QcsStationItem) -> bool {
    station.extra.iter().any(|(key, value)| {
        let key = key.to_ascii_lowercase();
        match key.as_str() {
            // 正向开关字段：false / 0 表示已停用
            "enabled" | "is_enabled" | "enable" | "is_enable" | "active" | "is_active"
            | "valid" | "is_valid" | "available" | "is_available" => flag_is_false(value),
            // 反向开关字段：true / 1 表示已停用
            "disabled" | "is_disabled" | "disable" | "is_disable" | "deleted" | "is_deleted"
            | "banned" | "is_banned" => flag_is_true(value),
            // 状态字段：识别常见的禁用/停用取值
            "status" | "state" | "station_status" | "stationstate" | "audit_status"
            | "review_status" | "verify_status" => status_means_disabled(value),
            _ => false,
        }
    })
}

fn flag_is_false(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Bool(b) => !*b,
        serde_json::Value::Number(n) => n.as_i64() == Some(0),
        serde_json::Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | "disabled" | "inactive" | "禁用" | "停用" | "未启用"
        ),
        _ => false,
    }
}

fn flag_is_true(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_i64().is_some_and(|v| v != 0),
        serde_json::Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on" | "disabled" | "禁用" | "停用" | "已禁用" | "已停用"
        ),
        _ => false,
    }
}

fn status_means_disabled(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Bool(b) => !*b,
        serde_json::Value::Number(n) => n.as_i64() == Some(0),
        serde_json::Value::String(s) => {
            let v = s.trim().to_ascii_lowercase();
            if matches!(
                v.as_str(),
                "0" | "disabled"
                    | "inactive"
                    | "banned"
                    | "blocked"
                    | "deleted"
                    | "rejected"
                    | "停用"
                    | "禁用"
                    | "已停用"
                    | "已禁用"
                    | "无效"
                    | "已删除"
                    | "已驳回"
            ) {
                return true;
            }
            v.parse::<i64>().is_ok_and(|n| n == 0)
        }
        _ => false,
    }
}

fn filter_active_stations(stations: Vec<QcsStationItem>) -> Vec<QcsStationItem> {
    stations
        .into_iter()
        .filter(QcsStationItem::is_active)
        .collect()
}

#[derive(Debug, Deserialize)]
struct QcsApiResponse<T> {
    code: i64,
    #[serde(default)]
    msg: String,
    data: Option<T>,
}

#[derive(Debug, Serialize)]
struct GetStationListReq<'a> {
    token: &'a str,
}

#[derive(Debug, Serialize)]
struct PushQsoByTokenReq<'a> {
    token: &'a str,
    iv: &'a str,
    data: &'a str,
}

#[derive(Debug, Serialize)]
struct QcsImportPayload {
    station_id: i64,
    qso_list: Vec<QcsImportQsoItem>,
}

#[derive(Debug, Serialize)]
struct QcsImportQsoItem {
    callsign: String,
    worked: String,
    date: i64,
    mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    submode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    band: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    band_tx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    freq: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    freq_tx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rst_rcvd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rst_sent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    satellite: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    propagation: Option<String>,
    client_record_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    station_location_version: Option<i64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    station_location_unknown: bool,
    source_record_number: usize,
}

/// QCS（QSL Certification System）PAT 推送插件
/// 协议对齐 qsl-services:
/// - POST /oauth/personal_access_tokens/get_station_list
/// - POST /oauth/personal_access_tokens/push_qso_by_token (SM4-CBC + PKCS#7)
pub struct QcsPlugin {
    manifest: PluginManifest,
    http: reqwest::Client,
}

impl QcsPlugin {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        Self {
            manifest: PluginManifest {
                id: QCS_PLUGIN_ID.into(),
                name: "QCS（QSL 认证系统）".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: PLUGIN_API_VERSION.into(),
                capabilities: PluginCapabilities {
                    supports_upsert: true,
                    supports_delete: false,
                    supports_batch: true,
                    max_batch_size: 50,
                },
                permissions: PluginPermissions {
                    allowed_hosts: vec!["api.qcslog.cn".into()],
                    timeout_ms: 15_000,
                    max_rps: 2.0,
                },
            },
            http,
        }
    }

    /// 根据 PAT 拉取用户的已审核台站列表（供桌面端配置页一键选站与连通性测试）
    pub async fn fetch_station_list(
        &self,
        api_base: &str,
        pat_token: &str,
    ) -> Result<Vec<QcsStationItem>, String> {
        let token = pat_token.trim();
        if token.is_empty() {
            return Err("PAT 不能为空".into());
        }
        let base = normalize_api_base(api_base);
        let url = format!("{base}/oauth/personal_access_tokens/get_station_list");

        let resp = self
            .http
            .post(&url)
            .json(&GetStationListReq { token })
            .send()
            .await
            .map_err(|e| format!("请求 QCS 失败: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("QCS 返回 HTTP {}", resp.status()));
        }

        let body: QcsApiResponse<Vec<QcsStationItem>> = resp
            .json()
            .await
            .map_err(|e| format!("解析 QCS 台站响应失败: {e}"))?;

        if body.code != 200 {
            return Err(format!("QCS 错误 ({}): {}", body.code, body.msg));
        }

        // 过滤掉已禁用的台站，只返回有效台站供配置页选择
        Ok(filter_active_stations(body.data.unwrap_or_default()))
    }
}

impl Default for QcsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SyncPlugin for QcsPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome {
        let creds = match serde_json::from_str::<QcsCredentials>(&req.credentials_json) {
            Ok(c) if !c.pat_token.trim().is_empty() => c,
            _ => {
                return HealthCheckOutcome::AuthError {
                    reason: "请先填写有效的 QCS PAT 令牌".into(),
                };
            }
        };

        // 校验 PAT 是否为合法 16 字节 Base64（与服务端 SM4 密钥校验一致）
        if let Err(reason) = decode_sm4_16b(&creds.pat_token) {
            return HealthCheckOutcome::AuthError {
                reason: format!("PAT 格式异常（应为 16 字节 Base64）: {reason}"),
            };
        }

        match self
            .fetch_station_list(&creds.api_base, &creds.pat_token)
            .await
        {
            Ok(stations) => {
                let calls: Vec<&str> = stations.iter().map(|s| s.callsign.as_str()).collect();
                let summary = if calls.is_empty() {
                    "PAT 有效，但当前账号暂无已审核台站".to_string()
                } else {
                    format!(
                        "PAT 有效，共 {} 个台站：{}",
                        stations.len(),
                        calls.join(", ")
                    )
                };
                HealthCheckOutcome::Ok {
                    detail: Some(summary),
                }
            }
            Err(reason) if looks_like_auth_error(&reason) => {
                HealthCheckOutcome::AuthError { reason }
            }
            Err(reason) => HealthCheckOutcome::Unreachable { reason },
        }
    }

    async fn push_batch(&self, req: PushBatchRequest) -> PushBatchResponse {
        if matches!(req.event_type, SyncEventType::Delete) {
            return all_outcome(
                &req.records,
                PushOutcome::PermanentError {
                    reason: "QCS PAT 接口仅支持导入 QSO，暂不支持远端删除".into(),
                },
            );
        }

        let creds = match serde_json::from_str::<QcsCredentials>(&req.credentials_json) {
            Ok(c) if !c.pat_token.trim().is_empty() && c.station_id > 0 => c,
            Ok(_) => {
                return all_outcome(
                    &req.records,
                    PushOutcome::AuthError {
                        reason: "请配置有效的 QCS PAT 与目标台站 ID".into(),
                    },
                );
            }
            Err(e) => {
                return all_outcome(
                    &req.records,
                    PushOutcome::AuthError {
                        reason: format!("QCS 凭据配置格式错误: {e}"),
                    },
                );
            }
        };

        let mut valid_targets: Vec<(Option<i64>, String)> = Vec::with_capacity(req.records.len());
        let mut qso_list = Vec::with_capacity(req.records.len());
        let mut results = Vec::with_capacity(req.records.len());

        for (idx, dto) in req.records.iter().enumerate() {
            match dto_to_qcs_item(dto, &creds, idx + 1) {
                Ok(item) => {
                    valid_targets.push((dto.task_id, dto.dedup_key.clone()));
                    qso_list.push(item);
                }
                Err(reason) => {
                    results.push(RecordPushOutcome {
                        task_id: dto.task_id,
                        dedup_key: dto.dedup_key.clone(),
                        outcome: PushOutcome::PermanentError { reason },
                    });
                }
            }
        }

        if qso_list.is_empty() {
            return PushBatchResponse { results };
        }

        let payload = QcsImportPayload {
            station_id: creds.station_id,
            qso_list,
        };
        let plaintext = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(e) => {
                for (task_id, key) in &valid_targets {
                    results.push(RecordPushOutcome {
                        task_id: *task_id,
                        dedup_key: key.clone(),
                        outcome: PushOutcome::PermanentError {
                            reason: format!("序列化 QCS 明文失败: {e}"),
                        },
                    });
                }
                return PushBatchResponse { results };
            }
        };

        let mut iv_raw = [0u8; 16];
        rand::rng().fill_bytes(&mut iv_raw);
        let iv_b64 = B64.encode(iv_raw);

        let encrypted = match sm4_cbc_encrypt(creds.pat_token.trim(), &iv_b64, &plaintext) {
            Ok(ct) => ct,
            Err(e) => {
                for (task_id, key) in &valid_targets {
                    results.push(RecordPushOutcome {
                        task_id: *task_id,
                        dedup_key: key.clone(),
                        outcome: PushOutcome::AuthError {
                            reason: format!("SM4-CBC 加密失败（请检查 PAT）: {e}"),
                        },
                    });
                }
                return PushBatchResponse { results };
            }
        };

        let base = normalize_api_base(&creds.api_base);
        let url = format!("{base}/oauth/personal_access_tokens/push_qso_by_token");

        let batch_outcome = match self
            .http
            .post(&url)
            .json(&PushQsoByTokenReq {
                token: creds.pat_token.trim(),
                iv: &iv_b64,
                data: &encrypted,
            })
            .send()
            .await
        {
            Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                PushOutcome::AuthError {
                    reason: format!("QCS 鉴权失败: HTTP {}", resp.status()),
                }
            }
            Ok(resp) if resp.status().as_u16() == 429 || resp.status().is_server_error() => {
                PushOutcome::RetryAfter {
                    delay_ms: 15_000,
                    reason: format!("QCS 临时不可用: HTTP {}", resp.status()),
                }
            }
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<QcsApiResponse<serde_json::Value>>().await {
                    Ok(body) if body.code == 200 => PushOutcome::Synced {
                        remote_ref_id: None,
                    },
                    Ok(body) if body.code == 401 || looks_like_auth_error(&body.msg) => {
                        PushOutcome::AuthError {
                            reason: format!("QCS 鉴权失败 ({}): {}", body.code, body.msg),
                        }
                    }
                    Ok(body) if body.code >= 500 && body.msg.is_empty() => {
                        PushOutcome::RetryAfter {
                            delay_ms: 15_000,
                            reason: format!("QCS 服务异常 ({})", body.code),
                        }
                    }
                    Ok(body) => PushOutcome::PermanentError {
                        reason: format!("QCS 拒绝导入 ({}): {}", body.code, body.msg),
                    },
                    Err(e) => PushOutcome::RetryAfter {
                        delay_ms: 10_000,
                        reason: format!("解析 QCS 响应失败: {e}"),
                    },
                }
            }
            Ok(resp) => PushOutcome::PermanentError {
                reason: format!("QCS 返回 HTTP {}", resp.status()),
            },
            Err(e) => PushOutcome::RetryAfter {
                delay_ms: 15_000,
                reason: format!("请求 QCS 网络错误: {e}"),
            },
        };

        for (task_id, key) in &valid_targets {
            results.push(RecordPushOutcome {
                task_id: *task_id,
                dedup_key: key.clone(),
                outcome: batch_outcome.clone(),
            });
        }

        PushBatchResponse { results }
    }
}

fn dto_to_qcs_item(
    dto: &QsoDto,
    creds: &QcsCredentials,
    record_number: usize,
) -> Result<QcsImportQsoItem, String> {
    let identity = dto
        .qcs_identity
        .as_deref()
        .filter(|identity| !identity.trim().is_empty())
        .ok_or_else(|| "缺少持久化的 QCS 通联标识".to_string())?;
    let worked = crate::station_call(dto, creds.station_callsign.as_deref())?;

    let date_ms = parse_utc_to_unix_ms(&dto.qso_date_utc, &dto.time_on_utc)?;

    let extra: BTreeMap<String, String> = dto
        .extra_adif_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let band_tx = normalize_qcs_band(&dto.band);
    let band_rx = extra
        .get("BAND_RX")
        .and_then(|b| normalize_qcs_band(b))
        .or_else(|| band_tx.clone());

    let freq_tx = dto.freq_mhz.map(|f| format!("{f:.6}"));
    let freq_rx = extra
        .get("FREQ_RX")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let satellite = extra
        .get("SAT_NAME")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let propagation = extra
        .get("PROP_MODE")
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .or_else(|| satellite.as_ref().map(|_| "SAT".to_string()));

    let client_record_id = Uuid::new_v5(&QCS_CLIENT_RECORD_NS, identity.as_bytes()).to_string();

    Ok(QcsImportQsoItem {
        callsign: dto.callsign.trim().to_ascii_uppercase(),
        worked,
        date: date_ms,
        mode: dto.mode.trim().to_ascii_uppercase(),
        submode: dto
            .submode
            .as_deref()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty()),
        band: band_rx,
        band_tx,
        freq: freq_rx,
        freq_tx,
        rst_rcvd: dto.rst_rcvd.clone(),
        rst_sent: dto.rst_sent.clone(),
        satellite,
        propagation,
        client_record_id,
        station_location_version: if creds.station_location_unknown {
            None
        } else {
            creds.station_location_version
        },
        station_location_unknown: creds.station_location_unknown,
        source_record_number: record_number,
    })
}

fn normalize_api_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        QCS_DEFAULT_API_BASE.to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_qcs_band(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "unknown" {
        None
    } else {
        Some(lower)
    }
}

fn looks_like_auth_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("401")
        || msg.contains("过期")
        || msg.contains("未授权")
        || msg.contains("令牌")
}

fn all_outcome(records: &[QsoDto], outcome: PushOutcome) -> PushBatchResponse {
    let results = records
        .iter()
        .map(|r| RecordPushOutcome {
            task_id: r.task_id,
            dedup_key: r.dedup_key.clone(),
            outcome: outcome.clone(),
        })
        .collect();
    PushBatchResponse { results }
}

/// 解析 YYYYMMDD + HHMMSS(或 HHMM) 为 UTC Unix 毫秒时间戳
pub fn parse_utc_to_unix_ms(date_yyyymmdd: &str, time_hhmmss: &str) -> Result<i64, String> {
    if date_yyyymmdd.len() != 8 {
        return Err(format!("无效 UTC 日期 `{date_yyyymmdd}`"));
    }
    let year: i32 = date_yyyymmdd[0..4]
        .parse()
        .map_err(|_| format!("无效年份 `{date_yyyymmdd}`"))?;
    let month_num: u8 = date_yyyymmdd[4..6]
        .parse()
        .map_err(|_| format!("无效月份 `{date_yyyymmdd}`"))?;
    let day: u8 = date_yyyymmdd[6..8]
        .parse()
        .map_err(|_| format!("无效日期 `{date_yyyymmdd}`"))?;
    let month = Month::try_from(month_num).map_err(|_| format!("月份超界 `{month_num}`"))?;
    let date =
        Date::from_calendar_date(year, month, day).map_err(|e| format!("日期不合法: {e}"))?;

    if time_hhmmss.len() < 4 {
        return Err(format!("无效 UTC 时间 `{time_hhmmss}`"));
    }
    let hh: u8 = time_hhmmss[0..2]
        .parse()
        .map_err(|_| format!("无效小时 `{time_hhmmss}`"))?;
    let mm: u8 = time_hhmmss[2..4]
        .parse()
        .map_err(|_| format!("无效分钟 `{time_hhmmss}`"))?;
    let ss: u8 = if time_hhmmss.len() >= 6 {
        time_hhmmss[4..6]
            .parse()
            .map_err(|_| format!("无效秒数 `{time_hhmmss}`"))?
    } else {
        0
    };
    let time = Time::from_hms(hh, mm, ss).map_err(|e| format!("时间不合法: {e}"))?;
    let dt = PrimitiveDateTime::new(date, time).assume_utc();
    Ok((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn decode_sm4_16b(b64: &str) -> Result<[u8; 16], String> {
    let bytes = B64
        .decode(b64.trim())
        .map_err(|e| format!("Base64 解码失败: {e}"))?;
    if bytes.len() != 16 {
        return Err(format!("长度必须为 16 字节，实际 {} 字节", bytes.len()));
    }
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&bytes);
    Ok(arr)
}

/// 与 qsl-services `Sm4Utils::encrypt` 完全一致的 SM4-CBC + PKCS#7 加密
pub fn sm4_cbc_encrypt(key_b64: &str, iv_b64: &str, plaintext: &str) -> Result<String, String> {
    let key = decode_sm4_16b(key_b64)?;
    let iv = decode_sm4_16b(iv_b64)?;
    let cipher = Sm4CbcEnc::new_from_slices(&key, &iv).map_err(|e| e.to_string())?;
    let ct = cipher.encrypt_padded_vec_mut::<Pkcs7>(plaintext.as_bytes());
    Ok(B64.encode(ct))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::Decryptor;
    use cipher::BlockDecryptMut;

    #[test]
    fn sm4_cbc_roundtrip_matches_qcs_server_decrypt() {
        let key_b64 = B64.encode([0x11u8; 16]);
        let iv_b64 = B64.encode([0x22u8; 16]);
        let plain = r#"{"station_id":1,"qso_list":[{"callsign":"JA1ABC"}]}"#;

        let ct_b64 = sm4_cbc_encrypt(&key_b64, &iv_b64, plain).expect("encrypt");

        // 使用与 qsl-services 相同的 Decryptor<Sm4> + Pkcs7 验算还原
        let key = decode_sm4_16b(&key_b64).unwrap();
        let iv = decode_sm4_16b(&iv_b64).unwrap();
        let ct = B64.decode(ct_b64).unwrap();
        let dec = Decryptor::<Sm4>::new_from_slices(&key, &iv).unwrap();
        let pt = dec.decrypt_padded_vec_mut::<Pkcs7>(&ct).unwrap();
        assert_eq!(String::from_utf8(pt).unwrap(), plain);
    }

    fn sample_qcs_record() -> (QsoDto, QcsCredentials) {
        let dto = QsoDto {
            task_id: None,
            dedup_key: "BG7ZAG|JA1ABC|20M|FT8|202612180815".into(),
            qcs_identity: Some("qso:test-record-1".into()),
            station_callsign: Some("bg7zag".into()),
            operator: None,
            my_gridsquare: Some("OL50da".into()),
            callsign: "ja1abc".into(),
            qso_date_utc: "20261218".into(),
            time_on_utc: "081530".into(),
            band: "20M".into(),
            freq_mhz: Some(14.074),
            mode: "FT8".into(),
            submode: None,
            rst_sent: Some("-10".into()),
            rst_rcvd: Some("-08".into()),
            gridsquare: Some("PM95".into()),
            contest_name: None,
            comment: None,
            extra_adif_json: None,
            remote_ref_id: None,
        };
        let creds = QcsCredentials {
            api_base: QCS_DEFAULT_API_BASE.into(),
            pat_token: B64.encode([0u8; 16]),
            station_id: 42,
            station_callsign: Some("BG7ZAG".into()),
            station_location_version: None,
            station_location_unknown: false,
        };

        (dto, creds)
    }

    // Explicit opt-in only. Never load the desktop keyring or follow a redirect off localhost.
    #[tokio::test]
    #[ignore = "requires local qsl-services; QCS_DEV_PAT and QCS_DEV_STATION_ID enable a real test import"]
    async fn qcs_local_push() {
        let (mut dto, mut creds) = sample_qcs_record();
        creds.api_base = "http://127.0.0.1:8803/api".into();
        let mut plugin = QcsPlugin::new();
        plugin.http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let authenticated = match (
            std::env::var("QCS_DEV_PAT"),
            std::env::var("QCS_DEV_STATION_ID"),
        ) {
            (Ok(token), Ok(id)) => {
                creds.pat_token = token;
                creds.station_id = id.parse().expect("invalid QCS_DEV_STATION_ID");
                let station = plugin
                    .fetch_station_list(&creds.api_base, &creds.pat_token)
                    .await
                    .expect("local QCS station lookup failed")
                    .into_iter()
                    .find(|s| s.id == creds.station_id)
                    .expect("test station unavailable");
                dto.station_callsign = Some(station.callsign.clone());
                creds.station_callsign = Some(station.callsign);
                dto.my_gridsquare = None;
                dto.comment = Some("HamLogPost local integration test".into());
                true
            }
            (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => {
                creds.pat_token = B64.encode(rand::random::<[u8; 16]>());
                false
            }
            _ => panic!("set both QCS_DEV_PAT and QCS_DEV_STATION_ID or neither"),
        };
        let response = plugin
            .push_batch(PushBatchRequest {
                event_type: SyncEventType::Upsert,
                records: vec![dto],
                credentials_json: serde_json::to_string(&creds).unwrap(),
            })
            .await;
        assert_eq!(response.results.len(), 1);
        let outcome = &response.results[0].outcome;
        if authenticated {
            assert!(matches!(outcome, PushOutcome::Synced { .. }), "{outcome:?}");
        } else {
            assert!(
                matches!(outcome, PushOutcome::AuthError { .. }),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn qcs_resolves_station_independently_of_operator() {
        let (mut dto, mut creds) = sample_qcs_record();
        dto.operator = Some("BG7ZAG".into());
        creds.station_callsign = Some(" bg7zag/m ".into());
        assert!(
            dto_to_qcs_item(&dto, &creds, 1)
                .unwrap_err()
                .contains("不一致")
        );
        for logged in [None, Some("  "), Some("BG7ZAG/M")] {
            dto.station_callsign = logged.map(str::to_owned);
            assert_eq!(dto_to_qcs_item(&dto, &creds, 1).unwrap().worked, "BG7ZAG/M");
        }
        creds.station_callsign = None;
        assert_eq!(dto_to_qcs_item(&dto, &creds, 1).unwrap().worked, "BG7ZAG/M");
        dto.station_callsign = None;
        assert!(
            dto_to_qcs_item(&dto, &creds, 1)
                .unwrap_err()
                .contains("缺少本台呼号")
        );
    }

    #[test]
    fn converts_dto_to_qcs_payload_with_utc_ms() {
        let (dto, creds) = sample_qcs_record();
        let item = dto_to_qcs_item(&dto, &creds, 1).unwrap();
        assert_eq!(item.callsign, "JA1ABC");
        assert_eq!(item.worked, "BG7ZAG");
        assert_eq!(item.band.as_deref(), Some("20m"));
        assert_eq!(item.band_tx.as_deref(), Some("20m"));
        assert_eq!(item.freq_tx.as_deref(), Some("14.074000"));
        assert!(item.date > 1_700_000_000_000);
    }

    #[test]
    fn qcs_id_distinguishes_same_minute_qsos_and_survives_edits() {
        let (mut dto, creds) = sample_qcs_record();
        let first = dto_to_qcs_item(&dto, &creds, 1).unwrap();

        let mut same_minute = dto.clone();
        same_minute.qcs_identity = Some("qso:test-record-2".into());
        same_minute.time_on_utc = "081559".into();
        let second = dto_to_qcs_item(&same_minute, &creds, 1).unwrap();
        assert_ne!(first.client_record_id, second.client_record_id);

        dto.task_id = Some(42);
        dto.dedup_key = "BG7ZAG|JA1ABC|20M|FT8|202612180816".into();
        dto.time_on_utc = "081601".into();
        let edited = dto_to_qcs_item(&dto, &creds, 3).unwrap();
        assert_eq!(first.client_record_id, edited.client_record_id);
    }

    #[test]
    fn qcs_id_preserves_legacy_input_when_the_current_key_changes() {
        let (mut dto, creds) = sample_qcs_record();
        dto.qcs_identity = Some(dto.dedup_key.clone());
        dto.dedup_key = "changed-key".into();

        let item = dto_to_qcs_item(&dto, &creds, 1).unwrap();
        assert_eq!(
            item.client_record_id,
            "ab4cad3e-1d47-59ca-9246-9ed9b7921fc1"
        );
    }

    #[test]
    fn qcs_rejects_a_missing_persisted_identity() {
        let (mut dto, creds) = sample_qcs_record();
        dto.qcs_identity = None;
        assert!(dto_to_qcs_item(&dto, &creds, 1).is_err());
    }

    #[test]
    fn station_filter_hides_disabled_and_keeps_valid_ones() {
        let raw = serde_json::json!([
            { "id": 1, "callsign": "BG7ZAG", "status": 1, "disabled": null },
            { "id": 2, "callsign": "BG7ZA1", "status": 0, "disabled": null },
            { "id": 3, "callsign": "BG7ZA2", "status": 1, "disabled": true },
            { "id": 4, "callsign": "BG7ZA3", "status": 1, "disabled": false, "historical_only": true },
            { "id": 5, "callsign": "BG7ZA4", "status": 1 },
            { "id": 6, "callsign": "BG7ZA5", "is_enabled": false },
            { "id": 7, "callsign": "BG7ZA6", "is_disabled": 1 },
            { "id": 8, "callsign": "BG7ZA7" }
        ]);
        let stations: Vec<QcsStationItem> = serde_json::from_value(raw).unwrap();
        let active = filter_active_stations(stations);
        let ids: Vec<i64> = active.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![1, 4, 5, 8]);
    }
}
