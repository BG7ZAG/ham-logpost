# HamLogPost（日志驿站）SQLite 数据库结构设计

- **所属模块**：`crates/ham-storage`
- **默认配置**：`PRAGMA journal_mode = WAL;`、`PRAGMA foreign_keys = ON;`、`PRAGMA busy_timeout = 5000;`
- **安全原则**：含凭据的插件配置优先走系统密钥环（Keychain / Credential Manager / Secret Service），避免明文落盘。

---

## 1. 核心表结构（DDL）

```sql
-- 1. 规范化通联记录（QSO）
CREATE TABLE IF NOT EXISTS qsos (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key         TEXT NOT NULL UNIQUE,          -- 业务指纹: station|call|band|mode|utc_bucket
    source_uid        TEXT,                          -- 来源软件自带唯一 ID（如 N1MM <ID>），便于同源精确更新
    station_callsign  TEXT,                          -- 本台呼号（区分个人台/集体台/便携台）
    operator          TEXT,                          -- 操作员呼号
    my_gridsquare     TEXT,                          -- 本台梅登黑德网格
    callsign          TEXT NOT NULL,
    qso_date_utc      TEXT NOT NULL,                 -- YYYYMMDD
    time_on_utc       TEXT NOT NULL,                 -- HHMMSS
    qso_date_off_utc  TEXT,                          -- YYYYMMDD
    time_off_utc      TEXT,                          -- HHMMSS
    band              TEXT NOT NULL,                 -- 20M, 40M, 2M ...
    freq_mhz          REAL,
    mode              TEXT NOT NULL,                 -- SSB, CW, FT8, MFSK ...
    submode           TEXT,                          -- ADIF 3.x 子模式，如 FT4
    rst_sent          TEXT,
    rst_rcvd          TEXT,
    tx_pwr            REAL,                          -- 发射功率 (W)
    gridsquare        TEXT,
    contest_name      TEXT,
    stx               TEXT,
    srx               TEXT,
    comment           TEXT,
    extra_adif_json   TEXT,                          -- 扩展 ADIF 字段 JSON，支持“保留扩展字段模式”导出
    source_app        TEXT NOT NULL,                 -- n1mm / jtdx / adif_udp / manual
    revision          INTEGER NOT NULL DEFAULT 1,    -- 支持通联修改/覆盖
    is_deleted        INTEGER NOT NULL DEFAULT 0,    -- 支持撤回/删除语义
    raw_payload       TEXT,                          -- 脱敏后的原始报文快照
    created_at_ms     INTEGER NOT NULL,
    updated_at_ms     INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_qsos_time ON qsos (qso_date_utc, time_on_utc);
CREATE INDEX IF NOT EXISTS idx_qsos_callsign ON qsos (callsign);
CREATE INDEX IF NOT EXISTS idx_qsos_contest ON qsos (contest_name) WHERE is_deleted = 0;
CREATE UNIQUE INDEX IF NOT EXISTS idx_qsos_source_uid ON qsos (source_app, source_uid) WHERE source_uid IS NOT NULL;

-- 2. 短窗口报文去重表（防同源重发/转发回环）
CREATE TABLE IF NOT EXISTS ingest_dedup_frames (
    payload_hash      TEXT PRIMARY KEY,              -- sha256(source_listener_id + raw_bytes)
    listener_id       TEXT NOT NULL,
    seen_at_ms        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_dedup_seen_at ON ingest_dedup_frames (seen_at_ms);

-- 3. 监听配置（内置预设由代码提供，这里存用户生效与自定义端口）
CREATE TABLE IF NOT EXISTS udp_listeners (
    id                TEXT PRIMARY KEY,                -- 如 "n1mm-main"
    preset_id         TEXT NOT NULL,                 -- n1mm / jtdx / adif_udp
    display_name      TEXT NOT NULL,
    bind_ip           TEXT NOT NULL DEFAULT '127.0.0.1',
    port              INTEGER NOT NULL,
    default_port      INTEGER NOT NULL,
    reuse_addr        INTEGER NOT NULL DEFAULT 0,
    decoder_mode      TEXT NOT NULL DEFAULT 'auto',  -- auto / n1mm_xml / wsjtx_udp / adif_udp
    enabled           INTEGER NOT NULL DEFAULT 1,
    updated_at_ms     INTEGER NOT NULL
);

-- 4. 插件注册与开关状态
CREATE TABLE IF NOT EXISTS plugins (
    plugin_id         TEXT PRIMARY KEY,                -- 如 "clublog-wasm"
    version           TEXT NOT NULL,
    enabled           INTEGER NOT NULL DEFAULT 0,      -- 网站总开关：0=关闭（仅本地记录）
    auto_push         INTEGER NOT NULL DEFAULT 1,      -- 单站自动推送开关：0=仅手动推送
    proxy_mode        TEXT NOT NULL DEFAULT 'inherit', -- inherit / direct / custom
    last_health_ok    INTEGER,
    last_error        TEXT,
    updated_at_ms     INTEGER NOT NULL
);

-- 5. 可靠推送 Outbox 队列（与 UDP 接收和 ADI 导出解耦）
CREATE TABLE IF NOT EXISTS sync_outbox (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    qso_id            INTEGER NOT NULL REFERENCES qsos(id) ON DELETE CASCADE,
    plugin_id         TEXT NOT NULL REFERENCES plugins(plugin_id) ON DELETE CASCADE,
    event_type        TEXT NOT NULL,                   -- upsert / delete
    target_revision   INTEGER NOT NULL DEFAULT 1,      -- 待推送的 QSO 版本号，防修订竞态
    synced_revision   INTEGER NOT NULL DEFAULT 0,      -- 已成功推送到远端的版本号
    status            TEXT NOT NULL DEFAULT 'pending', -- pending / inflight / retry / synced / dead_letter
    attempts          INTEGER NOT NULL DEFAULT 0,
    next_retry_ms     INTEGER NOT NULL DEFAULT 0,
    last_http_status  INTEGER,
    last_error        TEXT,
    remote_ref_id     TEXT,                            -- 远端返回的记录 ID（便于后续更新/撤回）
    updated_at_ms     INTEGER NOT NULL,
    UNIQUE (qso_id, plugin_id)
);

CREATE INDEX IF NOT EXISTS idx_outbox_dispatch
    ON sync_outbox (status, next_retry_ms, id);

-- 6. 增量统计汇总（按日 + 波段 + 模式，避免 UI 全表聚合）
CREATE TABLE IF NOT EXISTS stats_daily_band_mode (
    qso_date_utc      TEXT NOT NULL,
    band              TEXT NOT NULL,
    mode              TEXT NOT NULL,
    qso_count         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (qso_date_utc, band, mode)
);

-- 7. 应用全局设置（非敏感配置，如全局自动推送开关、WebDAV 端点与路径等）
CREATE TABLE IF NOT EXISTS app_settings (
    key               TEXT PRIMARY KEY,                -- 如 "global_auto_push", "webdav.url", "webdav.remote_path"
    value_json        TEXT NOT NULL,
    updated_at_ms     INTEGER NOT NULL
);
```

---

## 2. Outbox 状态机与手动推送

- `pending` -> `inflight` -> `synced`（回写时校验 `WHERE id = ? AND target_revision = ?`，并更新 `synced_revision = target_revision`；若推送期间 QSO 发生修订使 `target_revision` 递增，则保持 `pending` 继续推送最新版本）
- `inflight` -> `retry`（429 / 5xx / 网络超时，按指数退避 + 抖动计算 `next_retry_ms`）
- `inflight` -> `dead_letter`（鉴权失败、永久错误或超过重试上限，支持修正配置后人工重推）
- **启动自愈**：`ham-sync-engine` 启动时将异常退出残留的 `inflight` 记录重置为 `pending`，避免任务永久卡死。
- **手动推送**：对选定范围（如“全部未同步日志”或按时间/来源筛选）与目标已启用插件，执行 `INSERT ... ON CONFLICT(qso_id, plugin_id) DO UPDATE` 将对应记录置为 `pending`、`target_revision = qsos.revision`，由 `ham-sync-engine` 立即调度推送。

---

## 3. 维护、导出与配置备份要点

- **定期清理与统计重建**：后台定时清理 `ingest_dedup_frames` 中超过保留窗口（如 10 分钟）的旧记录；QSO 修改波段/模式/日期或软删除时在事务内同步调整 `stats_daily_band_mode`，并提供一键全量重建统计表的兜底命令。
- **ADI 流式导出**：使用游标分批写出 `<EOH>` 与 `<EOR>`，支持时间范围、来源软件、竞赛名、推送状态过滤，强制输出 UTC 时间并提供“严格模式 / 保留扩展字段模式（结合 `extra_adif_json`）”切换。
- **加密配置导入导出 & WebDAV 备份**：
  - 导出范围：`app_settings`、`udp_listeners`、`plugins` 以及系统密钥环中的插件凭据与 WebDAV 凭据（不含海量 `qsos` 日志表，也不含外部 `.wasm` 插件二进制）。导入时若本地缺少某插件文件，保留其配置并在运行时标记为 `MissingBinary` 提示用户安装。
  - 加密格式：用户口令经 `Argon2id` 派生密钥，使用 `AES-256-GCM` 或 `XChaCha20-Poly1305` 加密 JSON 负载，外层附带 `schema_version`、`exported_at_ms`、`device_name`、`salt`、`nonce` 明文头，保存为 `.hlpconfig`。
  - WebDAV 备份：复用同一加密配置包格式，支持手动立即备份/拉取恢复及可选的配置变更自动备份；拉取恢复前先自动保存本地回滚快照，并展示远端备份时间供用户确认覆盖；WebDAV 账号密码同样存入系统密钥环。
