---
title: 数据库与迁移
description: HamLogPost 的 SQLite 表结构、索引、自动迁移、Outbox 状态机与本地数据错误语义。
---

# 数据库与迁移

本地数据保存在运行目录的 `hamlogpost.db` 中，由 `crates/ham-storage` 封装。

## 连接设置

```sql
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
```

- 写操作使用短事务，保证通联记录与统计表一致。
- 旧版本数据库在启动时自动执行向前迁移，不需要用户手工操作。
- 数据库文件、WAL / SHM / journal 文件、`*.sqlite*` 和 `*.hlpconfig` 都在导出 / 恢复路径中被列为受保护目标。

## 表结构

### `qsos`：通联记录

| 字段 | 说明 |
| :--- | :--- |
| `id` | 本地自增主键 |
| `dedup_key` | 规范化业务指纹（台站、呼号、波段、模式、UTC 时间桶） |
| `source_uid` | 来源软件记录 ID（如 N1MM `<ID>`） |
| `station_callsign` / `operator` / `my_gridsquare` | 本台呼号、操作员、本台网格 |
| `callsign` | 对方呼号 |
| `qso_date_utc` / `time_on_utc` | 开始日期（`YYYYMMDD`）与时间（`HHMMSS`，UTC） |
| `qso_date_off_utc` / `time_off_utc` | 结束日期与时间 |
| `band` / `freq_mhz` | ADIF 波段与频率（MHz） |
| `mode` / `submode` | ADIF 模式与子模式（如 `MFSK` + `FT4`） |
| `rst_sent` / `rst_rcvd` / `tx_pwr` | 信号报告与发射功率 |
| `gridsquare` / `contest_name` / `stx` / `srx` / `comment` | 对方网格、比赛名、交换序号、备注 |
| `extra_adif_json` | 扩展 ADIF 字段 JSON，用于“保留比赛与卫星扩展字段”导出 |
| `source_app` | 来源：`n1mm`、`jtdx`、`adif_udp` 等 |
| `revision` | 记录修订号，每次有效更新递增，用于 Outbox 版本校验 |
| `is_deleted` | 软删除标记 |
| `raw_payload` | 脱敏后的原始报文快照 |
| `created_at_ms` / `updated_at_ms` | 创建 / 更新时间 |
| `qcs_identity` | QCS 客户端记录 UUID 的持久化派生输入，仅向 QCS 插件传递 |

索引与约束：

- 普通索引：`(qso_date_utc, time_on_utc)`、`(callsign)`、`(dedup_key)`，以及未删除记录的 `(contest_name)` 部分索引
- 唯一索引：`(source_app, source_uid) WHERE source_uid IS NOT NULL`，保证同来源记录 ID 唯一
- `dedup_key` **不再**有全局 `UNIQUE` 约束，避免不同可信 `source_uid` 在同一分钟碰撞时被覆盖

### `ingest_dedup_frames`：报文级去重

| 字段 | 说明 |
| :--- | :--- |
| `payload_hash` | `sha256(listener_id + raw_bytes)`，主键 |
| `listener_id` | 监听器 ID |
| `seen_at_ms` | 首次收到时间 |
| `qso_id` / `qso_revision` | 该报文关联的通联与修订号（用于识别后续重放） |

默认去重窗口为 10 秒，记录保留 10 分钟后清理。

### `udp_listeners`：监听配置

保存用户生效的端口与开关：`id`、`preset_id`、`display_name`、`bind_ip`、`port`、`default_port`、`reuse_addr`、`decoder_mode`（`auto` / `n1mm_xml` / `wsjtx_udp` / `adif_udp`）、`enabled`、`updated_at_ms`。

### `plugins`：插件与推送开关

| 字段 | 说明 |
| :--- | :--- |
| `plugin_id` | 主键（如 `qcs-pat`、`webhook-builtin`） |
| `version` | 插件版本 |
| `enabled` | 站点总开关 |
| `auto_push` | 单站自动推送开关 |
| `proxy_mode` | 代理模式，默认 `inherit` |
| `supports_delete` | 插件声明的远端删除能力，默认 1，内置插件写入 0 |
| `last_health_ok` / `last_error` | 最近一次健康检查与错误摘要 |
| `updated_at_ms` | 更新时间 |

### `sync_outbox`：推送队列

| 字段 | 说明 |
| :--- | :--- |
| `id` | 任务 ID，也是回执匹配的 `task_id` |
| `qso_id` / `plugin_id` | 关联通联与站点；`UNIQUE (qso_id, plugin_id)` |
| `event_type` | `upsert` 或 `delete` |
| `target_revision` / `synced_revision` | 待推送与已成功推送的记录修订号 |
| `status` | `pending` / `inflight` / `retry` / `synced` / `dead_letter` |
| `attempts` / `next_retry_ms` | 重试次数与下次可调度时间 |
| `manual` | 是否为用户手动触发，用于全局自动推送关闭时区分处理 |
| `last_http_status` / `last_error` / `remote_ref_id` | 最近结果与远端记录 ID |
| `payload_json` / `synced_payload_json` | 入队或领取时的记录快照、已同步快照，防止后续编辑混入历史任务 |
| `claim_event` / `claim_revision` / `claim_payload_json` | 领取任务时的载荷与版本信息 |
| `deferred_revision` / `deferred_payload_json` | 推送期间记录发生修订时暂存的最新版本 |
| `updated_at_ms` | 更新时间 |

索引：`idx_outbox_dispatch (status, next_retry_ms, id)`。

### `stats_daily_band_mode`：统计汇总

主键 `(qso_date_utc, band, mode)`，字段 `qso_count`。通联新增、修改、删除或恢复时在同一事务内增量维护，避免 UI 全表聚合。

### `app_settings`：应用设置

键值表：`key`、`value_json`、`updated_at_ms`，保存全局自动推送开关、WebDAV 配置等非敏感设置。敏感凭据不在此表中，而是存入系统密钥环。

## Outbox 状态机

```text
pending ──领取──▶ inflight ──成功──▶ synced
                     │
                     ├─ 429 / 5xx / 超时 ──▶ retry ──到期──▶ pending
                     ├─ 鉴权失败 / 永久错误 / 超限 ──▶ dead_letter
                     └─ 推送期间记录修订 ──▶ 保留最新版本继续推送
```

- **成功回写**：校验任务 ID 与版本，并保存 `synced_payload_json`；若记录在推送期间被修订，则保留最新待推版本。
- **启动自愈**：启动时将异常退出残留的 `inflight` 重置为待处理，避免任务永久卡死。
- **手动推送**：使用 `INSERT ... ON CONFLICT(qso_id, plugin_id) DO UPDATE` 生成或重置任务，并冻结入队时的 `payload_json`。
- **删除事件**：遵守 `plugins.supports_delete`；不支持远端删除的插件收到删除事件时转为永久错误。
- **回执匹配**：`ham-sync-engine` 优先按 `task_id`、其次按请求内唯一的 `dedup_key` 匹配回执；缺失或含糊的回执不会标记为成功。

## 错误语义

| 错误 | 含义 |
| :--- | :--- |
| `AmbiguousQso` | 匹配到多条通联，需要核对来源记录 ID 与开始时间 |
| `ConflictingQso` | 实时通联字段与已有记录冲突，已保留原值 |
| `StaleOutbox` | Outbox 载荷版本过期，拒绝写入 |
| `Backup` | 配置包 / WebDAV 备份格式或恢复错误 |

## 数据导出与导入

- **ADIF 导出选项**（`AdifExportOptions`）：`date_from`、`date_to`（UTC `YYYYMMDD`）、`source_app`、`contest_name`、`only_unsynced`、`include_extra_fields`。
- **ADIF 批量导入报告**（`BatchImportReport`）：`inserted`、`merged`、`unchanged`、`conflicts`、`enqueued`。
- 导入入队只针对开启自动推送的站点，并受全局自动推送总开关约束。

## 加密配置包格式

`.hlpconfig` 的结构由 `crates/ham-storage/src/backup.rs` 定义，Schema 版本为 `1`：

- **明文头 JSON**：`device_name`、`exported_at_ms`、`salt_b64`、`nonce_b64`、`ciphertext_b64`
- **密钥派生**：用户口令经 Argon2（`Argon2::default()`）派生 32 字节密钥，随机 16 字节盐值
- **加密算法**：AES-256-GCM，12 字节随机 nonce，认证标签随密文保存
- **负载（ConfigBundle）**：`app_settings`、`udp_listeners`、`plugins`、`credentials`
- **恢复模式**：`Replace` / `Merge`；`Replace` 保留 Outbox 历史，并对本地缺少支撑的插件做停用
- **不包含**：`qsos` 通联日志、外部 `.wasm` 插件文件

WebDAV 客户端仅允许 `http` / `https`，超时 30 秒，禁用重定向，使用 Basic 认证，单个备份包最大 16 MiB。

::: tip 设计基线文档
更早期的设计基线见仓库 [`docs/02-database-schema.md`](https://github.com/BG7ZAG/ham-logpost/blob/develop/docs/02-database-schema.md)。当设计与当前实现不一致时，以 `crates/ham-storage` 中的迁移代码和本页说明为准。
:::
