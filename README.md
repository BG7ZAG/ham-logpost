# HamLogPost（日志驿站）

面向业余无线电（HAM）爱好者的跨平台 **本地 UDP 日志汇聚与插件化实时推送工具**。

- **中文名称**：日志驿站
- **日常简称**：LogPost
- **技术栈**：Rust Workspace + CPUI（[DEEIX-AI/cpui](https://github.com/DEEIX-AI/cpui) 桌面端）+ SQLite + Wasm 插件沙箱
- **目标平台**：Windows、Linux、macOS（远期预留鸿蒙 PC 评估，当前不建适配层）

---

## 核心特性

1. **多源本机 UDP 监听**
   - 默认仅绑定本机回环（`127.0.0.1` / `::1`），安全低干扰。
   - 内置常用软件默认端口预设（如 N1MM Logger+ `12060`、JTDX/WSJT-X `2237`、ADIF 广播 `2238`），支持用户自定义端口、多实例克隆及一键恢复默认。
   - 支持热重载（先绑定新端口，成功后再释放旧 Socket，避免改错断流）。

2. **两级去重与本地持久化**
   - 报文级短窗口哈希去重 + 通联级业务指纹合并（支持竞赛期修改/覆盖与删除语义）。
   - SQLite（WAL 模式）本地落库与增量统计汇总。
   - 严格区分遥测/状态包（如 `RadioInfo`、`Heartbeat`、`Decode`）与成交通联包，防止污染统计与推送。

3. **插件化出站推送与灵活开关**
   - 通过 **Wasm 沙箱** 隔离第三方网站推送插件，崩溃或异常不影响主程序，支持通过插件适配与新增各日志网站。
   - **分级推送控制**：支持每个网站独立启用/关闭开关、全局/分站**自动推送开关**（关闭后仅本地记录日志），以及随时触发的**手动推送**（按条件/全量补推与失败重推）。
   - 独立 Outbox 队列支持指数退避重试、限流与死信重推；宿主统一承载出站网络（域名白名单、代理/TUN 兼容、凭据安全注入）。

4. **本地流式 ADI 导出与加密配置备份**
   - 不依赖远端推送状态，支持按时间、来源软件、竞赛名、推送状态过滤导出标准 `.adi` 文件。
   - 支持将全部配置（UDP 端口、插件开关、加密凭据、推送设置等）导出/导入为**口令加密配置包**，并支持通过 **WebDAV** 进行云端备份与恢复。

---

## 仓库目录结构（规划）

```text
hamlogpost/
├── Cargo.toml
├── README.md
├── crates/
│   ├── ham-core/            # 领域模型(QSO)、去重指纹、事件语义、脱敏规则
│   ├── ham-ingest/          # 本机 UDP 监听、端口热重载、协议嗅探与解码器
│   ├── ham-storage/         # SQLite 持久化、迁移、增量统计、流式 ADI 导出、加密配置备份与 WebDAV 同步
│   ├── ham-plugin-api/      # 插件契约、DTO 与权限声明
│   ├── ham-plugin-host/     # Wasm 插件宿主与沙箱运行时
│   └── ham-sync-engine/     # Outbox 队列、退避重试、限流与熔断
├── plugins/
│   └── webhook-example/     # 参考插件（通用 HTTP/Webhook）
├── tools/
│   └── udp-replay/          # CLI 本机 UDP 回放器
├── fixtures/                # 脱敏 N1MM XML、JTDX/WSJT-X 二进制、ADI 样例
├── apps/
│   └── desktop-cpui/        # Windows / Linux / macOS 桌面端（CPUI + Tokio）
└── docs/                    # 系统设计与架构基线文档
```

---

## 快速开始

```bash
# 运行桌面端（关闭窗口自动最小化到系统托盘后台继续监听）
cargo run -p desktop-cpui

# 构建单文件便携 Release 版本
cargo build --release --locked -p desktop-cpui

# 模拟发送一条本机 ADIF UDP 通联日志测试
cargo run -p udp-replay

# 运行全工作区单元测试
cargo test --workspace --locked
```

- **绿色便携数据**：SQLite 数据库 `hamlogpost.db` 与配置文件保存在当前运行目录，卸载时直接删除目录即可清理；敏感令牌（QCS PAT、Webhook Token、WebDAV 密码）安全保存在操作系统密钥环中。
- **外部 Wasm 插件**：将第三方 `.wasm` 插件放入程序同级 `plugins/` 目录，在桌面端 **“站点插件”** 页点击 **“扫描 plugins/ 目录”** 即可自动加载并在沙箱中运行。

---

## 设计文档索引

- [01-architecture-design.md](docs/01-architecture-design.md)：总体系统架构、ADR 决策、数据流与里程碑规划
- [02-database-schema.md](docs/02-database-schema.md)：SQLite 表结构、状态机与 ADI 导出要点
- [03-plugin-api-spec.md](docs/03-plugin-api-spec.md)：Wasm 插件沙箱边界、Rust DTO 契约与权限模型
- [04-local-udp-and-ports.md](docs/04-local-udp-and-ports.md)：本机 UDP 预设与自定义端口配置、热重载状态机与交互规范

---

## 合规与隐私说明

- 所有插件仅用于用户授权账号与公开/合规接口，不内置绕过验证码或风控逻辑。
- 请在参与各类业余无线电竞赛前确认竞赛规则对“赛中实时上传”的限制，必要时关闭**自动推送开关**（仅本地落库，赛后手动推送）。
- 账号、Token 等敏感凭据不会写入原始报文快照、审计日志或脱敏诊断包。

## 开源协议

建议采用 `MIT OR Apache-2.0` 双协议开源。
