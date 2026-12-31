<p align="center">
  <img src="apps/desktop-cpui/assets/logo.png" alt="HamLogPost Logo" width="120">
</p>

<h1 align="center">HamLogPost（日志驿站）</h1>

<p align="center">面向业余无线电（HAM）爱好者的跨平台<strong>本机 UDP 日志汇聚与插件化实时推送工具</strong></p>

<p align="center">
  <a href="https://bg7zag.github.io/ham-logpost/">在线文档</a> ·
  <a href="https://gitcode.com/BG7ZAG/ham-logpost">国内镜像（GitCode，仅源码）</a> ·
  <a href="https://github.com/BG7ZAG/ham-logpost/releases">下载 Beta</a> ·
  <a href="RELEASE_NOTES.md">v0.1.0-beta.5 发布说明</a> ·
  <a href="https://github.com/BG7ZAG/ham-logpost/issues">问题反馈</a>
</p>

> **当前版本：`v0.1.0-beta.5`（2026-12-30）**
> Beta 版本面向尝鲜与反馈测试，不建议作为唯一的通联日志存储工具。请始终保留原始日志，并定期导出 ADIF 备份。

- **中文名称**：日志驿站
- **日常简称**：LogPost
- **技术栈**：Rust Workspace + CPUI（[DEEIX-AI/cpui](https://github.com/DEEIX-AI/cpui) 桌面端）+ SQLite（WAL）+ Wasm 插件沙箱
- **支持平台**：Windows x64、Linux x64、macOS（Intel / Apple Silicon）
- **开源协议**：MIT OR Apache-2.0

---

## 核心功能

### 多源本机 UDP 接入

| 日志软件 | 默认监听地址 | 支持的报文 |
| :--- | :--- | :--- |
| N1MM Logger+ | `127.0.0.1:12060` | `contactinfo`、`contactreplace`、`contactdelete`、`LookupInfo`、`RadioInfo`、`AppInfo` 等 XML 报文 |
| JTDX / WSJT-X | `127.0.0.1:2237` | UDP `Type 5`（QSO Logged）、`Type 12`（Logged ADIF）及心跳等遥测报文 |
| 通用 ADIF UDP | `127.0.0.1:2238` | 以 `<EOR>` 结束的标准 ADIF 文本，可用于 Log4OM、MSHV、GridTracker 等支持 ADIF UDP 广播的软件 |

- 默认仅绑定本机回环（`127.0.0.1`），不默认暴露到局域网。
- 支持自定义端口、一键恢复默认、端口冲突提示和安全热重载：先绑定新端口，成功后再释放旧 Socket，改错不断流。
- 实时显示接收状态、最近收包时间以及收包 / 成交通联 / 遥测 / 解析失败计数。即使只收到 `RadioInfo` 或 `Heartbeat` 遥测包也会点亮“接收正常”，便于在首次通联前确认链路可用。
- 严格区分通联报文与遥测报文，避免遥测数据污染日志和统计。

### 去重、修改与删除

- **报文级去重**：短时间窗口内的重复原报文直接忽略。
- **通联级去重**：优先按来源软件记录 ID 匹配，其次按规范化业务标识合并；匹配到多条或字段冲突时保留原值并提示核对。
- **N1MM 修改语义**：支持编辑时常见的 `contactdelete` + `contactreplace` 组合，以及最终的 `contactdelete`。
- **数字模式别名归并**：FT4 / FST4 / Q65 按 ADIF 规范归一化为 `MFSK` + `SUBMODE`；Type 5 与 Type 12 同时到达时只保留一条本地记录，并兼容旧版 `MFSK` 子模式数据。
- **本地持久化**：SQLite（WAL）落库，事务内同步维护按日期、波段、模式汇总的统计表。

### 插件化推送与可靠性

内置 5 个站点插件：

| 插件 | ID | 主要配置 | 远端删除 |
| :--- | :--- | :--- | :--- |
| QCS（QSL 认证系统） | `qcs-pat` | API 地址、PAT、台站 ID / 呼号（可拉取台站列表） | 暂不支持 |
| QRZ Logbook | `qrz-logbook` | Logbook API Key | 暂不支持 |
| Club Log | `clublog` | 邮箱、密码 / 应用密码、呼号、API Key | 暂不支持 |
| Wavelog / Cloudlog | `wavelog` | 站点根地址、API Key、Station Profile ID | 暂不支持 |
| 通用 HTTP Webhook | `webhook-builtin` | Webhook URL、可选 Bearer Token | 暂不支持 |

- **推送模式**：每个站点支持“关闭 / 仅手动推送 / 自动推送”；另有全局“自动推送总开关”。关闭自动推送时日志仍会正常本地入库，可稍后手动补推或按条件加入队列。
- **Outbox 队列**：支持指数退避重试、鉴权失败隔离、死信重推和任务快照；关闭自动推送后会暂停自动积压任务，手动任务独立处理。
- **回执匹配**：按任务关联 ID 精确匹配逐条结果，避免同一分钟内的不同通联共用结果；含糊或缺失的回执不会被误判为成功。
- **删除语义**：删除事件遵守插件的能力声明；当前内置站点均未声明远端删除能力，已上传到站点的记录如需撤回，请到对应站点删除。
- **外部 Wasm 插件**：将 `.wasm` 文件放入程序同级 `plugins/` 目录，在“站点插件”页点击“扫描 plugins/ 目录”即可加载。插件在 Wasm 沙箱内运行，无文件系统与原生 Socket 权限，出站请求只能通过宿主 `env::host_http_request`，并受域名白名单、超时、限速、32 MiB 内存和 CPU Fuel 限制。
- **凭据保护**：API Key、PAT、密码等敏感信息保存在系统密钥环（Windows Credential Manager / macOS Keychain / Linux Secret Service），不写入原始报文快照、审计日志或脱敏诊断包。

### 导出、导入与配置备份

- **ADIF 导出**：支持按 UTC 开始 / 结束日期、来源软件、比赛名称、仅未同步记录过滤，并可切换“保留比赛与卫星扩展字段”。写入采用临时文件完整生成后替换，覆盖前需要确认，并拒绝写入本地数据库或配置文件。
- **ADIF 文件导入**：支持批量导入 `.adi` / `.adif` 文件并合并去重，可选“导入后按自动推送设置加入队列”（受全局自动推送总开关约束）。
- **加密配置包**：将端口设置、站点开关与凭据导出为口令加密的 `.hlpconfig`（Argon2 派生密钥 + AES-GCM 256 位认证加密），适合换机迁移；不包含 QSO 日志与外部 `.wasm` 插件二进制。恢复时会校验并回滚失败的凭据写入。
- **WebDAV 备份**：支持坚果云、Nextcloud 等标准 WebDAV，手动上传 / 检查远端备份时间后确认覆盖恢复，以及可选的“变更自动备份”；恢复前自动保存本地回滚快照。
- **脱敏诊断包**：一键导出运行环境、监听计数与脱敏错误摘要，用于问题反馈。

---

## 下载与运行

从 [GitHub Releases](https://github.com/BG7ZAG/ham-logpost/releases) 下载与当前版本对应的便携包。国内用户可通过 [GitCode 镜像仓库](https://gitcode.com/BG7ZAG/ham-logpost) 浏览源码（该镜像仅同步源码，不提供自动构建的发布包，下载安装包请以 GitHub Releases 为准）：

| 平台 | 文件 |
| :--- | :--- |
| Windows x64 | `hamlogpost-windows-x86_64.zip` |
| Linux x64（便携） | `hamlogpost-linux-x86_64.tar.gz` |
| Linux x64（Debian / Ubuntu） | `hamlogpost-linux-x86_64.deb` |
| Linux x64（Fedora / RHEL） | `hamlogpost-linux-x86_64.rpm` |
| Linux x64（AppImage） | `hamlogpost-linux-x86_64.AppImage` |
| macOS Intel | `hamlogpost-macos-x86_64.tar.gz` |
| macOS Apple Silicon | `hamlogpost-macos-aarch64.tar.gz` |

便携包解压后直接运行可执行文件（Windows 为 `HamLogPost.exe`，Linux / macOS 为 `HamLogPost`）。Linux 还提供系统包格式，任选一种安装或运行即可：

```bash
sudo apt install ./hamlogpost-linux-x86_64.deb      # Debian / Ubuntu
sudo dnf install ./hamlogpost-linux-x86_64.rpm      # Fedora / RHEL
chmod +x hamlogpost-linux-x86_64.AppImage && ./hamlogpost-linux-x86_64.AppImage
```

deb / rpm 会安装 `/usr/bin/HamLogPost`、桌面菜单项和图标，并声明 GTK 3 与 AppIndicator 依赖；AppImage 依赖系统已安装的 GTK 3 与 AppIndicator 运行库。发布页同时提供 `SHA256SUMS.txt` 用于校验下载文件。

- **便携数据**：SQLite 数据库 `hamlogpost.db` 与扩展插件目录 `plugins/` 位于启动时的工作目录（在解压目录内直接运行时即为该目录；deb / rpm 从应用菜单启动时通常创建在当前用户主目录）。升级或卸载前请先导出 ADIF 备份。
- **后台运行**：关闭主窗口后会最小化到系统托盘继续监听；右键托盘图标可“显示主窗口”“立即手动推送”或“退出日志驿站”。
- **首次使用**：启动后确认“监听端口”页三个内置预设均处于监听状态；按界面里的配置指引在 N1MM、JTDX/WSJT-X 或其他日志软件中填入对应地址和端口；收到心跳或遥测包即表示链路已通。
- macOS Beta 包未做安装器注册和公证，首次打开如被系统拦截，请按系统安全设置确认来源后运行。

更多配置步骤与协议细节见 [在线文档](https://bg7zag.github.io/ham-logpost/)：

- [快速开始](https://bg7zag.github.io/ham-logpost/guide/getting-started.html)
- [UDP 接入与端口](https://bg7zag.github.io/ham-logpost/guide/udp.html)
- [推送与插件](https://bg7zag.github.io/ham-logpost/guide/plugins.html)
- [导入导出与备份](https://bg7zag.github.io/ham-logpost/guide/export-backup.html)
- [Beta 测试须知](https://bg7zag.github.io/ham-logpost/guide/beta-testing.html)

---

## 从源码构建

环境要求：Rust **1.97+**；Linux 构建桌面端还需安装 GTK / 托盘依赖：

```bash
# Debian / Ubuntu 构建依赖
sudo apt-get update
sudo apt-get install -y \
  libdbus-1-dev libgtk-3-dev libayatana-appindicator3-dev \
  libxkbcommon-dev pkg-config
```

```bash
# 运行全工作区测试（含 UDP 协议回归与本地模拟推送）
cargo test --workspace --locked

# 运行桌面端（调试构建）
cargo run -p desktop-cpui

# 构建单文件便携 Release 版本
cargo build --release --locked -p desktop-cpui
```

本机回放工具 `udp-replay` 可用于在没有日志软件时验证监听链路：

```bash
# 发送默认 ADIF UDP 样例到 127.0.0.1:2238
cargo run -p udp-replay

# 回放 N1MM contactinfo / RadioInfo 样例
cargo run -p udp-replay -- -t 127.0.0.1:12060 -f fixtures/n1mm_contactinfo.xml
cargo run -p udp-replay -- -t 127.0.0.1:12060 -f fixtures/n1mm_radioinfo.xml

# 发送 JTDX / WSJT-X 心跳包到 127.0.0.1:2237
cargo run -p udp-replay -- --wsjtx-heartbeat
```

---

## 文档站开发与部署

中文在线文档站位于 [`docs-site/`](docs-site/)，基于 **VitePress 1.6.4**，部署到 GitHub Pages：

- 访问地址：<https://bg7zag.github.io/ham-logpost/>
- 构建产物：`docs-site/docs/.vitepress/dist`
- 自动部署工作流：[`.github/workflows/docs.yml`](.github/workflows/docs.yml)，仅在合并或推送到 `main` 且修改 `docs-site/` 时自动构建并发布，也可在 Actions 页手动触发。
- 首次启用：在仓库 **Settings → Pages → Build and deployment** 将 **Source** 设为 **GitHub Actions**（若工作流已自动启用则无需重复设置）。
- 分支保护：仓库默认分支为 `develop`，而文档工作流仅在 `main` 上部署；需在 **Settings → Environments → `github-pages` → Deployment branches and tags** 中放行 `main`（或把默认分支改为 `main`），否则部署会被拒绝并提示 `Branch "main" is not allowed to deploy to github-pages due to environment protection rules`。

本地预览需要 Node.js 20+：

```bash
cd docs-site
npm install
npm run docs:dev       # 本地开发预览
npm run docs:build     # 生产构建
npm run docs:preview   # 预览构建产物
```

文档站的 `base` 默认是 `/ham-logpost/`，与 GitHub Pages 项目站点路径一致；如使用自定义域名或其他仓库名，可在构建时设置 `DOCS_BASE` 环境变量（例如 `DOCS_BASE=/ npm run docs:build`）。

发布说明以仓库根目录的 [`RELEASE_NOTES.md`](RELEASE_NOTES.md) 为准，GitHub Release 工作流在打 `v*` 标签时使用该文件作为中文发布正文。

---

## 仓库结构

```text
hamlogpost/
├── Cargo.toml
├── README.md
├── RELEASE_NOTES.md            # 中文版发布说明
├── crates/
│   ├── ham-core/               # 领域模型、去重指纹、模式归一化、事件语义
│   ├── ham-ingest/             # UDP 监听、热重载、N1MM / WSJT-X / ADIF 解码器
│   ├── ham-storage/            # SQLite、迁移、统计、ADIF 导出、加密配置备份与 WebDAV
│   ├── ham-plugin-api/         # 插件契约、DTO 与权限声明
│   ├── ham-plugin-host/        # 内置站点插件、Wasm 宿主沙箱与限流
│   └── ham-sync-engine/        # Outbox 队列、退避重试、鉴权隔离与死信处理
├── plugins/
│   └── webhook-example/        # 外部 Wasm 插件参考实现
├── tools/
│   └── udp-replay/             # CLI 本机 UDP 回放器
├── fixtures/                   # 脱敏 N1MM XML 与 ADIF 样例
├── apps/
│   └── desktop-cpui/           # Windows / Linux / macOS 桌面端
├── docs/                       # 架构、数据库、插件 API 与端口设计基线文档
├── docs-site/                  # VitePress 中文在线文档站
└── .github/workflows/          # CI 跨平台构建、Release 与 GitHub Pages 部署
```

---

## 兼容性验证与已知限制

- 自动化测试覆盖入库、两级去重、旧库迁移、Outbox 状态机、ADIF 导入导出、加密配置、WebDAV 客户端、插件回执及 N1MM / JTDX / WSJT-X 官方样例的本机 UDP 回环场景。
- N1MM、JTDX、WSJT-X 的协议测试基于官方文档样例与本机回环；真实软件版本和真实日志网站的完整联调仍在持续进行。
- 当前内置站点插件均只支持写入 / 更新，不声明远端删除能力。
- macOS Apple Silicon 版本在 `macos-15-intel` Runner 上交叉编译生成，不依赖 GitHub Actions 的 ARM64 Runner；测试在宿主 x86_64 环境运行，发布产物为目标架构 `aarch64-apple-darwin`。
- Beta 阶段可能仍存在日志软件版本差异、网络环境或站点接口变化导致的兼容性问题，欢迎按 [Beta 测试须知](https://bg7zag.github.io/ham-logpost/guide/beta-testing.html) 反馈复现信息。

---

## 合规与隐私说明

- 所有插件仅用于用户授权账号与公开 / 合规接口，不内置绕过验证码或风控逻辑。
- 参加业余无线电竞赛前，请确认竞赛规则对“赛中实时上传”的限制；必要时关闭**自动推送总开关**，仅本地记录日志，赛后手动补推。
- 请勿在 Issues 中上传未脱敏的通联日志、口令、API Key、PAT 或 WebDAV 凭据；反馈前可使用内置“导出诊断包”生成脱敏报告。
- 请定期导出 ADIF 并保留原始日志软件的数据，Beta 版本不建议作为唯一日志存储。

---

## 设计文档索引

- [系统架构设计](docs/01-architecture-design.md)（[在线版](https://bg7zag.github.io/ham-logpost/reference/architecture.html)）
- [数据库结构与迁移](docs/02-database-schema.md)（[在线版](https://bg7zag.github.io/ham-logpost/reference/database.html)）
- [插件 API 与沙箱规范](docs/03-plugin-api-spec.md)（[在线版](https://bg7zag.github.io/ham-logpost/reference/plugin-api.html)）
- [本机 UDP 接入与端口管理规范](docs/04-local-udp-and-ports.md)

---

## 开源协议

本项目采用 `MIT OR Apache-2.0` 双协议开源，详见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。
