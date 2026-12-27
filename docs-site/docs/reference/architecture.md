---
title: 系统架构
description: HamLogPost 的分层架构、工作区模块职责、数据流与关键设计决策。
---

# 系统架构

HamLogPost 采用 **Rust Workspace 多 Crate 分层**：业务内核与桌面 UI 解耦，本机 UDP 接入、本地存储、推送调度与插件执行分别由独立模块负责，桌面端只负责渲染快照与触发命令。

## 技术栈

| 层次 | 选择 |
| :--- | :--- |
| 语言 / 工具链 | Rust 1.97+，Edition 2024 |
| 桌面 UI | [CPUI](https://github.com/DEEIX-AI/cpui)（`cpui 0.4`）薄壳桌面端，系统托盘 |
| 本地存储 | SQLite（WAL 模式），`rusqlite` |
| 插件运行时 | 原生内置插件 Trait + Wasmtime 沙箱（`wasmtime 51`） |
| 配置加密 | Argon2 密钥派生 + AES-256-GCM 认证加密 |
| 异步运行时 | Tokio |

## 工作区模块

| Crate / 目录 | 职责 |
| :--- | :--- |
| `crates/ham-core` | 领域模型（`QsoRecord`）、事件语义（`Upsert` / `Delete`）、波段与模式归一化、去重指纹、错误码与脱敏约定；零 IO 依赖 |
| `crates/ham-ingest` | 本机 UDP Socket 生命周期、端口冲突检测、安全热重载、协议识别与解码器（N1MM XML、JTDX / WSJT-X 二进制、ADIF UDP）、遥测分流与帧去重 |
| `crates/ham-storage` | SQLite 连接与自动迁移、通联去重与合并、增量统计维护、ADIF 导出与批量导入、脱敏诊断、加密配置包（`.hlpconfig`）与 WebDAV 客户端 |
| `crates/ham-plugin-api` | 插件清单、能力声明、权限、QSO DTO、逐条回执与健康检查契约 |
| `crates/ham-plugin-host` | 内置站点插件实现（QCS、QRZ Logbook、Club Log、Wavelog、Webhook）、Wasm 宿主沙箱、域名白名单、超时与限速 |
| `crates/ham-sync-engine` | Outbox 队列消费、指数退避、鉴权隔离、手动补推、死信重推、任务快照与版本回写 |
| `tools/udp-replay` | 本机 UDP 回放 CLI，用于在没有日志软件时验证监听链路 |
| `apps/desktop-cpui` | Windows / Linux / macOS 桌面端：电台总览、监听端口、站点插件、导出与备份、托盘与诊断 |

## 端到端数据流

```text
[N1MM / JTDX / WSJT-X / ADIF UDP]
             │  本机 UDP（127.0.0.1）
             ▼
       ham-ingest  ── 遥测/心跳 ──▶ 实时接收状态（不写日志）
             │  成交通联 / 删除
             ▼
       帧级去重（10 秒窗口）
             │
             ▼
       ham-storage ── 通联级去重 / 合并 / 修订 ──▶ qsos + stats_daily_band_mode
             │                                          │
             │ 全局与单站自动推送开启                    │ 异步读取
             ▼                                          ▼
       sync_outbox ──▶ ham-sync-engine ──▶ ham-plugin-host
             ▲                              ├─ 内置插件（HTTPS）
             │ 手动补推 / 死信重推           └─ Wasmtime 沙箱插件（仅宿主代理 HTTP）
             │
       apps/desktop-cpui ◀── 只读快照 / 命令 ── 运行态
             │
             ├─▶ ADIF 导出 / 导入
             ├─▶ .hlpconfig 加密配置包
             └─▶ WebDAV 配置备份与恢复
```

### 关键处理规则

1. **接收与分流**：UDP 报文进入有界通道后由协议解码器识别。心跳、`RadioInfo`、`Status`、`Decode` 等遥测只更新接收状态，不进入日志管线；只有通联写入、更新或删除才进入存储。
2. **两级去重**：先按“监听器 ID + 原始报文”的哈希做短窗口去重；再做通联级匹配（来源记录 ID 优先，其次业务指纹），冲突或匹配多条时拒绝静默覆盖。
3. **本地落库与统计**：在同一个 SQLite 事务中写入 `qsos` 并维护 `stats_daily_band_mode`，保证日志与统计一致。
4. **推送解耦**：Outbox 任务由 `ham-sync-engine` 异步领取，使用入队或领取时的记录快照推送；远端结果按任务 ID / `dedup_key` 精确回写。网络异常不会阻塞本地接收和 ADIF 导出。
5. **配置与日志分离**：`.hlpconfig` 与 WebDAV 备份只包含设置、监听配置、站点开关和密钥环凭据，不包含 QSO 日志与外部 `.wasm` 文件；通联日志通过 ADIF 迁移。

## 关键设计决策

| 决策项 | 方案 | 理由与约束 |
| :--- | :--- | :--- |
| 工程结构 | Cargo Workspace 多 Crate | 内核与 UI 解耦，便于测试、CLI 回放与无头扩展；需维护跨 Crate DTO 契约 |
| 桌面 UI | Rust + CPUI 薄壳 | 低内存、无浏览器 / GPU 依赖；IO 不阻塞 UI 帧循环 |
| UDP 监听边界 | 默认仅回环 `127.0.0.1` | 降低局域网暴露与防火墙误报；默认不监听 `0.0.0.0` |
| 端口模型 | 内置只读预设 + 用户覆盖 | 开箱即用，升级不丢自定义端口；需要绑定状态机与安全热重载 |
| 插件沙箱 | Wasm 隔离 + 宿主代理网络 | 第三方插件崩溃或恶意行为不影响主程序；插件只能通过宿主发起受控 HTTP |
| 推送可靠性 | 独立站点开关 + Outbox 队列 | 站点关闭或断网时仍可本地记录；支持手动补推、退避重试与死信处理 |
| 配置迁移 | 口令加密配置包 + WebDAV | 跨设备迁移方便，凭据不裸奔；需维护配置包 Schema 版本 |
| 凭据存储 | 系统密钥环 | 令牌、PAT、密码不写入 SQLite 明文、日志、诊断包或原始报文 |

## 故障与降级语义

- **端口冲突**：新端口绑定失败时保留旧监听继续工作，并在界面标记“端口冲突”。
- **存储不可用**：数据库打开或写入失败时显示“存储异常 · 已暂停写入与推送”，避免静默丢失或重复。
- **站点故障**：429 / 5xx / 超时进入退避重试；鉴权失败隔离为需要人工处理；超过上限进入死信，可在修正配置后重推。
- **异常退出恢复**：启动时将残留的 `inflight` Outbox 任务恢复为待处理状态。
- **崩溃安全导出**：ADIF 导出与覆盖写入先写临时文件再原子替换，并保护数据库、配置包等受保护文件。

## 构建与发布

- GitHub Actions 工作流仅在推送 `v*` 标签时触发，矩阵构建 Windows x64、Linux x64（便携 `tar.gz`、`.deb`、`.rpm`、`.AppImage`）、macOS Intel 与 Apple Silicon 包并发布 GitHub Release；其中 macOS Apple Silicon 版本在 macOS Intel Runner 上交叉编译，避免等待 ARM64 Runner 资源。
- 每个平台在打包前运行 `cargo test --workspace --locked`，发布页生成 `SHA256SUMS.txt`。
- 中文文档站通过 `.github/workflows/docs.yml` 构建并部署到 GitHub Pages（合并或推送到 `main` 时自动触发，也支持手动触发）；若仓库默认分支不是 `main`，需在 GitHub 仓库的 `github-pages` Environment 中放行 `main` 分支，否则部署会受环境保护规则限制。

相关阅读：[数据库与迁移](/reference/database)、[插件 API](/reference/plugin-api)。
