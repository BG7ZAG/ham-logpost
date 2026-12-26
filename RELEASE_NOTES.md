# HamLogPost v0.1.0-beta.1 发布说明

**发布日期**：2026-12-26

> Beta 版本面向尝鲜和反馈测试，不建议将本版本作为唯一的通联日志存储工具。请始终保留原始日志或定期导出 ADIF。

## 主要更新

### 本机 UDP 接收与日志入库

- 内置本机回环监听预设：N1MM Logger+ `127.0.0.1:12060`、JTDX / WSJT-X `127.0.0.1:2237`、通用 ADIF UDP `127.0.0.1:2238`。
- 接收状态实时反馈，支持自定义端口、多实例、端口冲突提示和安全热重载。
- 区分通联报文与遥测报文，`RadioInfo`、`LookupInfo`、`AppInfo`、`Heartbeat` 等不会污染日志统计。
- SQLite（WAL）本地落库，自动维护按日期、波段、模式汇总的统计。

### 传输协议兼容性

- N1MM Logger+ XML：支持 `<contactinfo>`、`<contactreplace>`、`<contactdelete>`、`<LookupInfo>` 等消息；兼容 `3.5` / `3,5` 波段写法和文档中的时间格式。
- JTDX / WSJT-X：支持 UDP `Type 5`（QSO Logged）与 `Type 12`（Logged ADIF）。
- 数字模式去重：同一条 FT4 / FST4 / Q65 通联的不同报文表示可归并为一条本地记录，兼容旧版 `MFSK` 子模式数据。
- 支持重复发送、删除后替换、最终删除以及跨来源精简重放的合并规则。

### 推送与同步队列

- 内置 QCS、QRZ Logbook、Club Log、Wavelog 和通用 HTTP Webhook 站点。
- 支持每站启用开关、全局/分站自动推送开关与手动补推；关闭自动推送时可本地接收日志，随后手动推送。
- Outbox 队列支持暂停、指数退避、鉴权失败隔离、死信重推和版本化快照。
- 推送回执按任务关联 ID 匹配，避免同一分钟内的不同通联共用结果；含糊或缺失的响应不会被误判为成功。
- 删除记录时使用正确的远端记录标识，并遵守站点删除能力声明。

### 导出、备份与插件

- 支持按日期、来源、竞赛、推送状态与扩展字段导出 ADIF；导出采用完整写入后替换，并保护本地数据库和配置文件。
- 支持口令加密配置文件（`.hlpconfig`）导入导出，以及 WebDAV 配置备份与恢复。
- 配置恢复和凭据写入增加失败回滚与状态提示，导出和恢复路径都会避开受保护文件。
- 外部 Wasm 插件通过隔离沙箱运行，网络访问受域名白名单、超时和限速约束。

## 下载与运行

- Windows x64：`hamlogpost-windows-x86_64.zip`
- Linux x64：`hamlogpost-linux-x86_64.tar.gz`
- macOS x64：`hamlogpost-macos-x86_64.tar.gz`
- macOS Apple Silicon：`hamlogpost-macos-aarch64.tar.gz`（构建依赖 GitHub macOS ARM64 Runner；如构建资源暂时不足，请等待重跑完成）

解压后直接运行可执行文件。本地数据库 `hamlogpost.db` 保存在运行目录，凭据保存在操作系统密钥环中。详细说明请见 [在线文档](https://bg7zag.github.io/ham-logpost/) 与仓库 `README.md`。

## 验证情况与已知限制

- 自动化测试已覆盖入库、去重、旧库迁移、Outbox、ADIF、配置备份、插件回执和 UDP 回环场景。
- N1MM、JTDX、WSJT-X 相关测试使用官方协议样例进行本机 UDP 回环验证；真实软件和真实日志网站的完整联调仍在持续进行。
- macOS Apple Silicon 的 GitHub Actions 构建依赖 Runner 资源，首次构建可能因 Runner 获取失败而需要重跑。
- Beta 阶段仍可能存在不同日志软件版本、网络环境或站点接口变化导致的兼容性问题，欢迎反馈日志格式和复现步骤。

## 反馈

请通过 GitHub Issues 提交问题，并附上脱敏后的诊断包、软件版本和操作步骤。请勿上传未脱敏的通联日志、口令、API Key 或 PAT。

**开源协议**：MIT OR Apache-2.0
