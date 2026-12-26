---
title: 插件 API
description: HamLogPost 插件契约、QSO DTO、回执匹配、Wasm ABI v1 与沙箱安全约束。
---

# 插件 API

HamLogPost 的推送插件分为两类：随程序内置的原生站点插件，以及由第三方编译、放入 `plugins/` 目录的 Wasm 插件。两类插件共享同一套能力声明、DTO 与回执语义。

- 契约定义：`crates/ham-plugin-api/src/lib.rs`
- 插件宿主与 Wasm 运行时：`crates/ham-plugin-host`
- 参考实现：[`plugins/webhook-example`](https://github.com/BG7ZAG/ham-logpost/tree/develop/plugins/webhook-example)

## 契约版本

```rust
pub const PLUGIN_API_VERSION: &str = "1.0.0";
```

外部插件的 `api_version` 主版本必须与宿主版本一致。插件 ID 仅允许小写字母、数字、`-` 和 `_`，长度 1–64；不能覆盖内置插件 ID，也不能使用保留 ID `webdav-password`。

## 清单与能力

```rust
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: String,
    pub capabilities: PluginCapabilities,
    pub permissions: PluginPermissions,
}

pub struct PluginCapabilities {
    pub supports_upsert: bool,
    pub supports_delete: bool,
    pub supports_batch: bool,
    pub max_batch_size: usize,
}

pub struct PluginPermissions {
    /// 宿主按域名白名单放行出站请求，插件不直接访问 Socket
    pub allowed_hosts: Vec<String>,
    pub timeout_ms: u64,
    pub max_rps: f64,
}
```

- 外部 Wasm 插件的 `allowed_hosts` 不得使用通配符 `*`，必须显式列出域名。
- 宿主会按 `max_rps` 执行令牌桶限流，并把超时限制在 1000–60000 毫秒。
- 当前内置插件均声明 `supports_delete = false`。

## 数据 DTO

```rust
pub enum SyncEventType {
    Upsert,
    Delete,
}

pub struct QsoDto {
    /// 本次推送的关联 ID；旧版插件可省略
    #[serde(default)]
    pub task_id: Option<i64>,
    pub dedup_key: String,
    /// QCS 客户端记录 UUID 的持久化输入；仅向 QCS 插件传递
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

pub struct PushBatchRequest {
    pub event_type: SyncEventType,
    pub records: Vec<QsoDto>,
    /// 敏感字段由宿主从密钥环注入，禁止写入日志或快照
    pub credentials_json: String,
}
```

## 回执与健康检查

```rust
pub struct PushBatchResponse {
    pub results: Vec<RecordPushOutcome>,
}

pub struct RecordPushOutcome {
    /// 原样回传请求记录的 task_id；宿主优先按它精确匹配
    #[serde(default)]
    pub task_id: Option<i64>,
    pub dedup_key: String,
    pub outcome: PushOutcome,
}

pub enum PushOutcome {
    Synced { remote_ref_id: Option<String> },
    RetryAfter { delay_ms: u64, reason: String },
    AuthError { reason: String },
    PermanentError { reason: String },
}

pub struct HealthCheckRequest {
    pub credentials_json: String,
}

pub enum HealthCheckOutcome {
    Ok { detail: Option<String> },
    AuthError { reason: String },
    Unreachable { reason: String },
}
```

回执约定：

- 每条请求记录都必须有对应结果，可以按任意顺序返回。
- 插件应原样回传 `task_id` 与 `dedup_key`；宿主优先按 `task_id` 匹配，其次在当前请求内按唯一的 `dedup_key` 匹配。
- 结果缺失、重复或无法唯一匹配时，不会被当成成功。
- `AuthError` 会触发鉴权隔离；`RetryAfter` 按 `delay_ms` 与退避策略重试；`PermanentError` 进入死信。
- `qcs_identity` 只会在调用 QCS 插件时填充，其他插件应忽略该字段。

## Wasm 插件 ABI v1

第三方插件可使用 Rust、Go、Zig 等支持 WebAssembly 的语言编译为 `.wasm` 文件。宿主使用 Wasmtime 运行，禁用文件系统与原生 Socket。

### 宿主导入函数（`env` 模块）

```text
env::host_http_request(req_ptr: i32, req_len: i32, resp_ptr: i32, resp_cap: i32) -> i32
```

- 输入：`HostHttpRequest` JSON，写入插件线性内存
- 输出：宿主将 `HostHttpResponse` JSON 写入 `resp_ptr`，返回写入字节数；负数表示错误
- 宿主强制校验 `url` 属于 `allowed_hosts`，并施加超时、限速与禁用重定向

```rust
pub struct HostHttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
}

pub struct HostHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub error: Option<String>,
}
```

### 插件导出函数

| 导出 | 说明 |
| :--- | :--- |
| `memory` | 标准线性内存，宿主限制最大 32 MiB |
| `ham_alloc(len: i32) -> i32` | 在插件线性内存中分配缓冲区并返回偏移 |
| `ham_manifest(out_ptr: i32, out_cap: i32) -> i32` | 写入 `PluginManifest` JSON |
| `ham_health_check(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32` | 接收 `HealthCheckRequest` JSON，写入 `HealthCheckOutcome` JSON |
| `ham_push_batch(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32` | 接收 `PushBatchRequest` JSON，写入 `PushBatchResponse` JSON |

### 资源限制

| 限制项 | 默认值 / 规则 |
| :--- | :--- |
| 线性内存 | 32 MiB |
| CPU Fuel | 每次调用默认 50M |
| 输出缓冲区 | 512 KiB（`out_cap`） |
| HTTP 响应体 | 最大 256 KiB |
| 网络超时 | 限制在 1000–60000 毫秒 |
| 请求速率 | 按 `permissions.max_rps` 令牌桶限流 |
| HTTP 重定向 | 禁止 |
| 网络白名单 | 外部插件必须显式列出，不允许 `*` |

## 安全约束

1. **网络隔离**：插件不得直接创建 Socket，只能通过 `env::host_http_request` 发起请求。
2. **凭据脱敏**：`credentials_json` 由宿主从系统密钥环注入，严禁写入审计日志、错误堆栈、UI 快照或诊断包。
3. **身份约束**：外部插件不能覆盖内置插件 ID，也不得使用保留 ID；`api_version` 主版本必须匹配宿主。
4. **失败隔离**：插件崩溃、超时或返回非法 JSON 只会影响对应任务，不会拖垮主程序；连续失败的任务进入重试或死信。

## 开发与安装示例

以参考插件 `webhook-example` 为例：

```bash
# 安装 Wasm 编译目标
rustup target add wasm32-unknown-unknown

# 编译示例插件
cd plugins/webhook-example
cargo build --release --target wasm32-unknown-unknown
```

产物位于 `target/wasm32-unknown-unknown/release/webhook_example.wasm`。将其复制到 HamLogPost 程序同级的 `plugins/` 目录：

1. 打开 HamLogPost → **站点插件** → 点击右上角 **“扫描 plugins/ 目录”**。
2. 在外部插件卡片点击配置，填写 JSON 凭据，例如：
   ```json
   {"url": "https://httpbin.org/post"}
   ```
3. 点击 **“测试连通”**，或把推送模式切换为 **“自动推送”**。

如果外部插件缺少对应的 `.wasm` 文件，界面会提示：

> 请将对应的 .wasm 文件放入程序同级 plugins/ 目录后，点击右上角“扫描 plugins/ 目录”。

::: tip 设计基线文档
早期设计说明见仓库 [`docs/03-plugin-api-spec.md`](https://github.com/BG7ZAG/ham-logpost/blob/develop/docs/03-plugin-api-spec.md)。实际字段、限制与行为以当前代码和本页为准。
:::
