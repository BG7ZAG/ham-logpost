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
    #[serde(default)]
    pub task_id: Option<i64>,
    pub dedup_key: String,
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
    /// 敏感字段由宿主从安全存储注入，禁止写入日志与快照
    pub credentials_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordPushOutcome {
    #[serde(default)]
    pub task_id: Option<i64>,
    pub dedup_key: String,
    pub outcome: PushOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushBatchResponse {
    /// 每个回执对应一条请求记录。请原样回传 task_id 和 dedup_key，可按任意顺序返回。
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

内置 QCS 插件使用持久化的 `qcs_identity` 派生 PAT 导入接口的 `client_record_id`。同一条通联在编辑、重试和重新入队后沿用同一标识。同一分钟的不同来源记录可使用独立标识。其他插件的请求不包含 `qcs_identity`。

对于可能已投递的旧记录，迁移根据现存快照保留旧版 UUID 输入。若多条记录共用一个旧 UUID，优先由已确认同步的记录保留，其次按最小本地通联 ID 选择。其余记录在后续领取 QCS 任务时分配新标识。已有的远端冲突需要在 QCS 端核对。

---

## 2. 安全边界与宿主约束

1. **网络隔离**：插件不得直接创建 Socket；所有 HTTP 请求通过宿主暴露的 `host_http_request` 发起，自动受域名白名单、超时限制及代理/TUN 策略管控。外部 `.wasm` 插件不得声明通配符域名白名单 `*`，必须显式列出允许访问的域名。
2. **凭据脱敏**：`credentials_json` 由宿主在调用前注入，严禁进入审计日志、错误堆栈或 UI 快照。
3. **插件标识与版本**：外部 `.wasm` 插件 ID 仅允许小写字母、数字、`-` 与 `_`，长度 1~64；禁止使用内置插件 ID（如 `qcs-pat`、`qrz-logbook`、`clublog`、`wavelog`、`webhook-builtin`）覆盖内置实现；`api_version` 主版本必须与宿主 `PLUGIN_API_VERSION` 一致。
4. **限流与熔断**：宿主侧按 `max_rps` 与并发上限执行令牌桶限流，连续失败触发熔断，避免手动批量补推或网络恢复时触发目标网站封禁。

---

## 3. Wasm 插件二进制 ABI v1（`crates/ham-plugin-host/src/wasm.rs`）

第三方开发者可使用 Rust / Go / Zig 等任意支持 WebAssembly 的语言编译 `.wasm` 插件，放入程序同级 `plugins/` 目录即可被宿主自动发现加载。

### 3.1 宿主导入函数（`env` 模块）
```text
env::host_http_request(req_ptr: i32, req_len: i32, resp_ptr: i32, resp_cap: i32) -> i32
```
- 输入内存为 `HostHttpRequest` JSON；输出写入 `HostHttpResponse` JSON，返回写入字节数（负数表示错误）。
- 宿主在执行前强制校验 `url` 属于 `PluginPermissions.allowed_hosts` 白名单，并施加 `timeout_ms` 超时与 `max_rps` 速率限制。

### 3.2 插件导出函数
- `memory`：标准线性内存（宿主限制最大 32 MiB，且每次调用限制 50M CPU Fuel 防死循环）。
- `ham_alloc(len: i32) -> i32`：在插件线性内存中分配缓冲区并返回起始偏移。
- `ham_manifest(out_ptr: i32, out_cap: i32) -> i32`：写入 `PluginManifest` JSON。
- `ham_health_check(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32`：接收 `HealthCheckRequest` JSON，写入 `HealthCheckOutcome` JSON。
- `ham_push_batch(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32`：接收 `PushBatchRequest` JSON，写入 `PushBatchResponse` JSON。
