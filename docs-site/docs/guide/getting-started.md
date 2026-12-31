---
title: 快速开始
description: 下载、启动 HamLogPost（日志驿站），并完成首次日志软件对接。
---

# 快速开始

HamLogPost（日志驿站）是一款面向业余无线电（HAM）爱好者的跨平台**本机 UDP 日志汇聚与插件化实时推送工具**。它在本机监听 N1MM Logger+、JTDX / WSJT-X 和通用 ADIF UDP 广播，把通联日志去重后落入本地 SQLite 数据库，并按你的设置自动或手动推送到 QCS、QRZ Logbook、Club Log、Wavelog、Webhook 或第三方 Wasm 插件站点。

::: warning Beta 版本提示
当前公开测试版本为 **`v0.1.0-beta.5`**。Beta 版本面向尝鲜和反馈测试，不建议作为唯一的通联日志存储工具。请始终保留原始日志，并定期导出 ADIF 备份。
:::

## 系统要求

- **操作系统**：Windows x64、Linux x64、macOS（Intel / Apple Silicon）
- **运行方式**：便携式可执行文件，无需安装器；解压后直接运行
- **数据存储**：本地 SQLite 数据库 `hamlogpost.db`（SQLite WAL 模式），保存在程序运行目录
- **凭据存储**：操作系统密钥环（Windows Credential Manager / macOS Keychain / Linux Secret Service）
- **网络**：UDP 监听默认只绑定本机回环 `127.0.0.1`；推送站点时需要访问外网 HTTPS

## 下载与校验

从 [GitHub Releases](https://github.com/BG7ZAG/ham-logpost/releases) 下载对应平台的便携包。国内用户可通过 [GitCode 镜像仓库](https://gitcode.com/BG7ZAG/ham-logpost) 浏览源码；该镜像仅同步源码，不提供自动构建的发布包，安装包请从 GitHub Releases 下载：

| 平台 | 文件名 |
| :--- | :--- |
| Windows x64 | `hamlogpost-windows-x86_64.zip` |
| Linux x64 | `hamlogpost-linux-x86_64.tar.gz` |
| macOS Intel | `hamlogpost-macos-x86_64.tar.gz` |
| macOS Apple Silicon | `hamlogpost-macos-aarch64.tar.gz` |

发布页提供 `SHA256SUMS.txt`，可在解压前校验文件完整性：

```bash
# Linux / macOS
sha256sum -c SHA256SUMS.txt

# Windows PowerShell
Get-FileHash .\hamlogpost-windows-x86_64.zip -Algorithm SHA256
```

解压后运行可执行文件：Windows 为 `HamLogPost.exe`，Linux / macOS 为 `HamLogPost`。便携包内同时包含 `README.md`、开源协议和 `fixtures/` 协议样例。

::: tip macOS 首次打开
macOS Beta 包未做安装器注册和公证。首次打开如被系统拦截，请在“系统设置 → 隐私与安全性”中确认来源后运行。
:::

## 首次启动

1. 将整个压缩包解压到一个可写目录（不要只单独复制可执行文件，`plugins/`、`fixtures/` 等目录与可执行文件同级）。
2. 启动 `HamLogPost`。程序会在运行目录创建 `hamlogpost.db`，并自动开始监听三个内置 UDP 预设端口。
3. 主窗口包含四个页面：
   - **电台总览**：查看最近通联、按日期/波段/模式的统计与推送状态。
   - **监听端口 ({active}/3)**：查看监听状态、实时收包计数，修改端口或恢复默认。
   - **站点插件 ({configured}/5)**：配置内置站点、外部 Wasm 插件、推送模式和连通性测试。
   - **导出与备份**：导出 / 导入 ADIF、导出加密配置包、WebDAV 配置备份和脱敏诊断包。
4. 关闭主窗口后程序会最小化到系统托盘并继续监听。右键托盘图标可以：
   - **显示主窗口**
   - **立即手动推送**
   - **退出日志驿站**

::: tip 界面与存储状态
- 程序支持深色模式与三种界面字号（`A 常规` / `A+ 舒适` / `A++ 护眼`）。
- 如果本地数据库不可用，顶部会出现 **“存储异常 · 已暂停写入与推送”** 提示，请先检查运行目录权限和磁盘空间。
:::

## 连接你的日志软件

在“监听端口”页，每个内置预设卡片都给出了对应软件的配置指引：

| 日志软件 | 默认监听地址 | 需要做的配置 |
| :--- | :--- | :--- |
| N1MM Logger+ | `127.0.0.1:12060` | Config → Configure Ports... → Broadcast Data → 勾选 Contacts 和 Radio |
| JTDX / WSJT-X | `127.0.0.1:2237` | 设置 → 报告 → 勾选“UDP 服务器”及“接受 UDP 请求” |
| 通用 ADIF UDP | `127.0.0.1:2238` | 在支持 ADIF UDP 广播的软件中填入 `127.0.0.1:2238` |

完整配置步骤、协议兼容范围和常见问题见 [UDP 接入与端口](/guide/udp)。

## 验证监听链路

即使还没有通联，也可以先确认端口是否连通：N1MM 的 `RadioInfo`、JTDX / WSJT-X 的 `Heartbeat` 等遥测报文不会写入日志，但会点亮 **“接收正常”** 状态。

如果暂时没有日志软件，可以使用仓库自带的 `udp-replay` 工具发送本机样例：

```bash
# 发送默认 ADIF UDP 样例到 127.0.0.1:2238
cargo run -p udp-replay

# 回放 N1MM 样例
cargo run -p udp-replay -- -t 127.0.0.1:12060 -f fixtures/n1mm_contactinfo.xml
cargo run -p udp-replay -- -t 127.0.0.1:12060 -f fixtures/n1mm_radioinfo.xml

# 发送 JTDX / WSJT-X 心跳包到 127.0.0.1:2237
cargo run -p udp-replay -- --wsjtx-heartbeat
```

收到数据后，监听卡片会显示状态灯、最近收包时间，以及 **收包 / 成交通联 / 遥测 / 解析失败** 计数。

## 配置推送站点

1. 进入 **站点插件** 页，选择要启用的站点并填写凭据。
2. 选择推送模式：
   - **关闭**：仅本地保存，不推送。
   - **仅手动推送**：本地正常记录；需要时点击“立即推送”补推。
   - **自动推送**：新入库或更新的通联自动进入推送队列。
3. 点击 **“测试连通”** 验证网络和凭据，再按需要点击 **“立即推送”**。
4. 注意顶部的**全局自动推送总开关**：关闭后，即使单站选择了自动推送也不会自动入队，适合比赛期间先本地记录、赛后再统一补推。

详见 [推送与插件](/guide/plugins)。

## 下一步

- [UDP 接入与端口](/guide/udp)：各软件配置步骤、报文格式与去重规则
- [推送与插件](/guide/plugins)：内置站点、Outbox 队列与 Wasm 插件
- [导入导出与备份](/guide/export-backup)：ADIF 导入导出、`.hlpconfig` 与 WebDAV
- [Beta 测试须知](/guide/beta-testing)：测试范围、问题反馈与已知限制
