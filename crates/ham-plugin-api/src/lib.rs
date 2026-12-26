use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PLUGIN_API_VERSION: &str = "1.0.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: String,
    pub capabilities: PluginCapabilities,
    pub permissions: PluginPermissions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginCapabilities {
    pub supports_upsert: bool,
    pub supports_delete: bool,
    pub supports_batch: bool,
    pub max_batch_size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginPermissions {
    pub allowed_hosts: Vec<String>,
    pub timeout_ms: u64,
    pub max_rps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncEventType {
    Upsert,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QsoDto {
    /// 本次推送的关联 ID。旧版插件可省略，宿主保证单个请求内的 dedup_key 唯一。
    #[serde(default)]
    pub task_id: Option<i64>,
    pub dedup_key: String,
    /// QCS 客户端记录 UUID 的持久化输入，重试和编辑时保持不变。仅向 QCS 插件传递。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qcs_identity: Option<String>,
    pub station_callsign: Option<String>,
    pub operator: Option<String>,
    pub my_gridsquare: Option<String>,
    pub callsign: String,
    pub qso_date_utc: String,
    pub time_on_utc: String,
    pub band: String,
    pub freq_mhz: Option<f64>,
    pub mode: String,
    pub submode: Option<String>,
    pub rst_sent: Option<String>,
    pub rst_rcvd: Option<String>,
    pub gridsquare: Option<String>,
    pub contest_name: Option<String>,
    pub comment: Option<String>,
    pub extra_adif_json: Option<String>,
    pub remote_ref_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushBatchRequest {
    pub event_type: SyncEventType,
    pub records: Vec<QsoDto>,
    pub credentials_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordPushOutcome {
    /// 原样回传请求记录的 task_id；宿主优先按它精确匹配回执
    #[serde(default)]
    pub task_id: Option<i64>,
    pub dedup_key: String,
    pub outcome: PushOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushBatchResponse {
    pub results: Vec<RecordPushOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PushOutcome {
    Synced { remote_ref_id: Option<String> },
    RetryAfter { delay_ms: u64, reason: String },
    AuthError { reason: String },
    PermanentError { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheckRequest {
    pub credentials_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HealthCheckOutcome {
    Ok { detail: Option<String> },
    AuthError { reason: String },
    Unreachable { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostHttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[async_trait]
pub trait SyncPlugin: Send + Sync {
    fn manifest(&self) -> &PluginManifest;
    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome;
    async fn push_batch(&self, req: PushBatchRequest) -> PushBatchResponse;
}
