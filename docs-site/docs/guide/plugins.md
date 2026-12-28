---
title: 推送与插件
description: 内置 QCS、QRZ Logbook、Club Log、Wavelog、Webhook 站点配置，Outbox 队列、回执匹配与 Wasm 插件沙箱。
---

# 推送与插件

HamLogPost 将“本地记录”和“远端推送”解耦：日志软件通过 UDP 写入本地数据库后，再按你的设置自动或手动推送到各个日志站点。网络抖动、站点限流或凭据失效都不会影响本地接收和 ADIF 导出。

## 全局与站点推送模式

- **全局自动推送总开关**：位于站点插件页顶部。关闭后，新通联只进入本地数据库，不自动加入任何站点的推送队列。
- **单站开关**：每个站点可设为 **关闭**、**仅手动推送** 或 **自动推送**。
- **手动任务**：即使全局自动推送关闭，手动点击“立即推送”产生的任务仍会独立处理。
- **自动任务积压**：关闭自动推送后，之前积压的自动任务会暂停，不会继续消耗站点配额；重新开启后恢复。

## 内置站点插件

| 插件 | ID | 主要配置 | 批量 | 自动批量上限 | 远端删除 |
| :--- | :--- | :--- | :---: | :---: | :---: |
| QCS（QSL 认证系统） | `qcs-pat` | API 地址、PAT、台站 ID / 呼号（可拉取台站列表） | 支持 | 50 | 暂不支持 |
| QRZ Logbook | `qrz-logbook` | Logbook API Key | 不支持 | 10 | 暂不支持 |
| Club Log | `clublog` | 邮箱、密码 / 应用密码、呼号、API Key | 不支持 | — | 暂不支持 |
| Wavelog / Cloudlog | `wavelog` | 站点根地址、API Key、Station Profile ID | 不支持 | 20 | 暂不支持 |
| 通用 HTTP Webhook | `webhook-builtin` | Webhook URL、可选 Bearer Token | 支持 | 20 | 暂不支持 |

> 当前所有内置站点插件均未声明远端删除能力。已上传到站点的记录如需撤回，请前往对应站点删除。删除事件遇到不支持远端删除的插件时会被标记为永久错误，不会反复重试。

### 本台呼号与操作员

本台呼号是通联时实际使用的完整呼号。操作员可以与本台不同，例如操作员 `BG7ZAG` 使用移动台 `BG7ZAG/M`。操作员字段单独保留，不用于补填本台呼号。

- QCS 和 Club Log 在日志缺少本台呼号时使用站点配置的呼号。两者都有值时，忽略首尾空格及大小写后必须一致，前后缀也要匹配。推送时的补填不会改写本地日志。
- QRZ Logbook、Wavelog 和 Webhook 需要日志提供本台呼号。程序无法从 API Key、Station Profile ID 或 Webhook 地址推断呼号。
- 缺少本台呼号或呼号冲突时，该条记录仍保存在本地，对应站点任务进入死信，其他正常记录继续推送。请核对来源日志和站点配置，修正后重新推送。

### QCS（`qcs-pat`）

- 默认 API 地址：`https://api.qcslog.cn/qcs/api`
- 需要填写：API 地址、PAT（个人访问令牌）、台站 ID、台站呼号
- 可在配置窗口拉取该 PAT 名下的台站列表并选择
- 仅允许访问 `api.qcslog.cn`
- 推送时将 QSO 打包为 `SM4-CBC`（PKCS#7 填充）数据发送到 `push_qso_by_token` 接口
- 每条通联使用持久化的 `qcs_identity` 生成 `client_record_id`（UUID v5）：同一条通联在编辑、重试和重新入队后保持同一标识；同一分钟的不同来源记录使用独立标识。该字段不会发送给其他插件

### QRZ Logbook（`qrz-logbook`）

- 接口地址：`https://logbook.qrz.com/api`
- 仅允许访问 `logbook.qrz.com`
- 需要填写 Logbook API Key
- 逐条推送（不走批量）；连通性测试通过 `ACTION=STATUS` 检查 API Key

### Club Log（`clublog`）

- 接口地址：`https://clublog.org/realtime.php`
- 仅允许访问 `clublog.org`
- 需要填写邮箱、密码（或应用专用密码）、呼号，以及可选的 API Key
- 逐条推送；连通性测试会发送空 ADIF 头验证账号

### Wavelog / Cloudlog（`wavelog`）

- 需要填写站点根地址（`base_url`）、API Key、Station Profile ID
- 允许访问任意主机（`*`），请确认填写的站点地址可信
- 以 JSON 格式推送（`key`、`station_profile_id`、`type`、`string`）；逐条推送，单次最多 20 条

### 通用 HTTP Webhook（`webhook-builtin`）

- 需要填写 Webhook URL 和可选的 Bearer Token
- 允许访问任意主机（`*`），超时 10 秒
- 批量推送，单次最多 20 条
- 连通性测试发送 `HEAD` 请求：`405` 等响应视为可达，`401 / 403` 视为鉴权失败
- 请求体只包含推送事件，不包含删除事件类型，因此不支持远端删除

## 配置站点

1. 打开 **站点插件** 页，在对应站点卡片点击配置。
2. 填写凭据后保存，点击 **“测试连通”** 检查网络与认证。
3. 选择 **“仅手动推送”** 或 **“自动推送”**。
4. 如需立即补推历史记录，点击 **“立即推送”**。

::: tip 凭据存储
API Key、PAT、密码等敏感信息保存在操作系统密钥环中，不会写入原始报文快照、审计日志或脱敏诊断包。配置导出时凭据只会进入口令加密的 `.hlpconfig` 文件。
:::

## Outbox 推送队列

所有推送任务由 Outbox 队列统一管理：

| 状态 | 含义 |
| :--- | :--- |
| `pending` | 等待推送 |
| `inflight` | 正在推送（启动时会把异常退出残留的任务自愈为待处理） |
| `synced` | 已成功推送，并记录目标版本与远端记录 ID |
| `retry` | 暂时失败（如 429、5xx、网络超时），按指数退避 + 抖动重试 |
| `dead_letter` | 鉴权失败、永久错误或超过重试上限，需要修正配置后人工重推 |

可靠性要点：

- **任务快照**：手动入队时保存当时的记录快照，之后再编辑记录不会混入已选定的批量任务。
- **版本防竞态**：推送回写时校验 `target_revision`；推送期间记录发生修订时，继续推送最新版本。
- **回执精确匹配**：逐条回执按任务 ID 与 `dedup_key` 匹配，避免同一分钟内的不同通联共用结果；含糊或缺失的回执不会被当成成功。
- **鉴权隔离**：鉴权失败（如 401 / 403）不会无休止重试，错误会展示在站点状态和日志中。
- **删除能力协商**：删除事件遵守插件声明的 `supports_delete` 能力。

## 外部 Wasm 插件

第三方开发者可以把编译好的 `.wasm` 插件放入程序同级 `plugins/` 目录，在 **站点插件** 页点击右上角 **“扫描 plugins/ 目录”** 加载。

- 插件运行在 Wasmtime 隔离沙箱中，**没有文件系统与原生 Socket 权限**。
- 所有出站 HTTP 请求必须通过宿主提供的 `env::host_http_request`。
- 外部插件受以下约束：
  - 域名白名单：必须显式列出的允许域名，**不得使用通配符 `*`**
  - 请求超时：限制在 1000–60000 毫秒之间
  - 令牌桶限流：按 `max_rps` 控制请求速率
  - 禁用 HTTP 重定向
  - 插件线性内存上限 32 MiB，默认 CPU Fuel 50M
  - 单次响应输出上限 256 KiB
- 插件 ID 仅允许小写字母、数字、`-` 和 `_`，长度 1–64；不能覆盖内置插件 ID（如 `qcs-pat`、`qrz-logbook`、`clublog`、`wavelog`、`webhook-builtin`），也不能使用保留 ID `webdav-password`。
- 插件的 `api_version` 主版本必须与宿主 `PLUGIN_API_VERSION`（当前 `1.0.0`）一致。

外部插件的配置界面使用 JSON 填写凭据。参考实现见 [`plugins/webhook-example`](https://github.com/BG7ZAG/ham-logpost/tree/develop/plugins/webhook-example)，完整接口与 ABI 见 [插件 API](/reference/plugin-api)。

## 常见问题

**测试连通成功，但推送失败？**

- 检查单站模式是否为“关闭”，以及全局自动推送总开关是否关闭。
- 打开最近通联详情查看各站点的推送状态与 `last_error`。
- 429 / 5xx 会进入退避重试；401 / 403 等鉴权错误需要重新核对凭据并保存。

**凭据填错了怎么办？**

修正并保存凭据后，可在对应站点卡片重新点击“立即推送”补推进入死信或未同步的记录。
