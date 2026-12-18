# HamLogPost（日志驿站）插件 API 与沙箱规范

- **所属模块**：`crates/ham-plugin-api`、`crates/ham-plugin-host`
- **默认运行时**：WebAssembly 组件模型（如 Wasmtime）
- **核心目标**：强隔离、跨平台一致、宿主统一托管网络与凭据。

---

## 1. 契约定义（Rust DTO）

```rust
use serde::{Deserialize, Serialize};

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
    /// 宿主按域名白名单放行出站请求，插件不直接碰 raw socket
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
    pub dedup_key: String,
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
    /// 敏感字段由宿主从安全存储注入，禁止写入日志与快照
    pub credentials_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordPushOutcome {
    pub dedup_key: String,
    pub outcome: PushOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushBatchResponse {
    /// 与请求中的 records 按 dedup_key 一一对应，支持部分成功与逐条回写 remote_ref_id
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
```

---

## 2. 安全边界与宿主约束

1. **网络隔离**：插件不得直接创建 Socket；所有 HTTP 请求通过宿主暴露的 `host_http_request` 发起，自动受域名白名单、超时限制及代理/TUN 策略管控。
2. **凭据脱敏**：`credentials_json` 由宿主在调用前注入，严禁进入审计日志、错误堆栈或 UI 快照。
3. **限流与熔断**：宿主侧按 `max_rps` 与并发上限执行令牌桶限流，连续失败触发熔断，避免手动批量补推或网络恢复时触发目标网站封禁。
