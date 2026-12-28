---
title: UDP 接入与端口
description: N1MM Logger+、JTDX / WSJT-X 与通用 ADIF UDP 的监听配置、支持报文、去重与端口管理。
---

# UDP 接入与端口

HamLogPost 在本机回环地址上监听 UDP 报文，把不同日志软件的日志格式转换为统一的 QSO 记录。默认不绑定 `0.0.0.0`，不向局域网暴露端口。

## 内置监听预设

| 日志软件 | 默认地址 | 解码器 | 说明 |
| :--- | :--- | :--- | :--- |
| N1MM Logger+ | `127.0.0.1:12060` | `n1mm_xml`（自动识别） | N1MM XML 日志与遥测报文 |
| JTDX / WSJT-X | `127.0.0.1:2237` | `wsjtx_udp`（自动识别） | 二进制 UDP 协议，`Type 5` 与 `Type 12` |
| 通用 ADIF UDP | `127.0.0.1:2238` | `adif_udp`（自动识别） | 以 `<EOR>` 结束的 ADIF 文本 |

## 配置日志软件

### N1MM Logger+

1. 打开 N1MM Logger+ → **Config** → **Configure Ports...** → **Broadcast Data**。
2. 勾选 **Contacts** 和 **Radio**。
3. 目标地址填写 `127.0.0.1:12060`（如修改了 HamLogPost 的监听端口，请保持一致）。

界面原文指引：

> 打开 N1MM Logger+ → Config → Configure Ports... → Broadcast Data → 勾选 Contacts 和 Radio，目标地址填 127.0.0.1:12060（如修改端口请保持一致）。

**支持的报文类型：**

- 通联写入 / 更新：`contactinfo`、`contactreplace`
- 通联删除：`contactdelete`
- 遥测 / 状态（不写入日志）：`radioinfo`、`spot`、`lookup`、`lookupinfo`、`appinfo`、`dynamicresults`
- 其他未知根消息计入解析失败，不会污染日志

主要字段映射：

| N1MM 字段 | 说明 |
| :--- | :--- |
| `id` | 来源记录 ID，写入 `source_uid`，用于同一条通联的精确更新 |
| `call` | 对方呼号 |
| `timestamp` | `YYYY-MM-DD HH:MM:SS`（UTC） |
| `txfreq` / `rxfreq` | 单位为 10 Hz，转换为 MHz |
| `band` | 支持 MHz 波段标签，如 `3.5` / `3,5`、`7.0`、`14.0`、`28.0`、`144.0`、`430.0` 等，归一化为 ADIF 波段 |
| `mycall` / `stationprefix` | 优先读取 `mycall`，为空时使用 `stationprefix`，保留 `/M` 等后缀 |
| `operator` | 操作员呼号，单独保存，不作为本台呼号 |
| `snt` / `rcv` | 信号报告 |
| `sntnr` / `rcvnr` | 序号 |
| `contestname`、`gridsquare`、`comment`、`power` | 比赛名、网格、备注、功率 |

N1MM 来源通联的 `source_app` 标记为 `n1mm`，并保留原始报文快照。

### JTDX / WSJT-X

1. 打开 JTDX / WSJT-X → **设置（Settings）** → **报告（Reporting）**。
2. 勾选 **“UDP 服务器”** 和 **“接受 UDP 请求”**。
3. 地址填写 `127.0.0.1`，端口填写 `2237`。

界面原文指引：

> 打开 JTDX / WSJT-X → 设置（Settings）→ 报告（Reporting）→ 勾选“UDP 服务器”及“接受 UDP 请求”，地址填 127.0.0.1，端口填 2237。

**支持的协议报文：**

- 协议魔数 `0xadbccbda`，后接 schema 版本和消息类型（u32）
- `Type 5`：QSO Logged，写入或更新通联
- `Type 12`：Logged ADIF，解析 ADIF 文本后写入或更新通联
- `Type 0`（Heartbeat）、`Type 1`（Status）、`Type 2`（Decode）、`Type 3 / 6 / 10` 等遥测报文：只更新接收状态，不入库
- `Type 5` 的频率由 Hz 转换为 MHz；模式按 ADIF 规范归一化为 `MFSK` + 数字子模式；波段按业余无线电波段范围推断

JTDX / WSJT-X 来源通联的 `source_app` 标记为 `jtdx`。`Type 5` 与 `Type 12` 同时到达时，同一条通联只在本地保留一条记录。

### 通用 ADIF UDP

适用于 Log4OM、MSHV、GridTracker 等支持标准 ADIF UDP 广播的软件。在软件的 UDP 日志推送设置中填入：

- 地址：`127.0.0.1`
- 端口：`2238`

界面原文指引：

> 适用于 Log4OM、MSHV、GridTracker 等支持标准 ADIF UDP 广播的软件：在软件的 UDP 日志推送设置中填入 127.0.0.1，端口 2238。

发送内容应为以 `<EOR>` 结束的标准 ADIF 文本。来源通联的 `source_app` 标记为 `adif_udp`。

## 监听状态与实时计数

每个监听卡片会显示以下状态：

| 状态 | 含义 |
| :--- | :--- |
| **接收正常** | 已收到合法报文（包括心跳 / 遥测或通联） |
| **等待数据** | 已绑定端口，但尚未收到任何 UDP 报文 |
| **端口冲突** | 端口被其他程序占用，旧 Socket 仍在使用或绑定失败 |
| **格式不匹配** | 收到数据但无法按当前解码器解析 |

当出现 **格式不匹配** 时，界面会提示：

> 收到数据但无法识别，请确认来源软件的端口与协议未配反

同时卡片还会显示最近收包时间和四个计数：

- **收包**：总 UDP 报文数
- **成交通联**：成功解析并入库的通联报文数
- **遥测**：心跳、RadioInfo、Status 等遥测报文数
- **解析失败**：无法识别或字段不完整的报文数

## 去重、修改与删除

HamLogPost 采用两级去重，避免同一通联被重复记录：

1. **报文级去重**：同一监听器在 10 秒窗口内收到相同原始报文（如重发或广播回环）时直接忽略；去重记录默认保留 10 分钟后清理。
2. **通联级去重**：
   - 优先按 `(source_app, source_uid)` 匹配来源软件自带记录 ID（如 N1MM `<ID>`）。
   - 没有来源 ID 时，按规范化业务指纹（台站、呼号、波段、模式、UTC 时间桶）匹配。
   - 匹配到多条记录时返回“匹配到多条通联”错误，不会任意覆盖；字段冲突时保留原值并提示核对。

### 修改与删除语义

- **N1MM 编辑**：编辑通联时 N1MM 常发送 `contactdelete` + `contactreplace` 组合，HamLogPost 会按更新处理；最终删除由 `contactdelete` 完成。
- **数字模式别名归并**：FT4 / FST4 / Q65 按 ADIF 规范归一化为 `MFSK` + `SUBMODE`，并兼容旧版 `MFSK` 子模式数据。
- **逾期重复与精简重放**：重复发送、编辑、删除后替换及跨来源精简重放均按合并规则处理，不会产生重复日志。

## 端口管理

- **自定义端口**：每个监听器可修改端口，范围为 `1..=65535`；Linux / macOS 下使用 `< 1024` 端口会给出特权端口提示。
- **恢复默认**：当端口与预设不同时显示“已自定义”标记，可一键恢复默认端口。
- **防重**：同一 `bind_ip` 下不允许两条启用的监听规则绑定相同端口，除非显式开启地址复用（`reuse_addr`）。
- **安全热重载**：修改配置时先尝试绑定新端口，成功后再替换旧 Socket 并优雅关闭旧任务；新端口绑定失败时保留旧端口继续监听，避免改错端口导致断流。
- **端口冲突**：绑定失败时显示 **端口冲突**，请关闭占用端口的程序或改用其他端口，并同步修改日志软件中的目标端口。

## 本机回放工具

仓库自带 `tools/udp-replay`，可在没有日志软件时验证链路：

```bash
# 发送默认 ADIF 样例到 127.0.0.1:2238
cargo run -p udp-replay

# 指定目标地址与样例文件（N1MM contactinfo / RadioInfo）
cargo run -p udp-replay -- -t 127.0.0.1:12060 -f fixtures/n1mm_contactinfo.xml
cargo run -p udp-replay -- -t 127.0.0.1:12060 -f fixtures/n1mm_radioinfo.xml

# 发送 JTDX / WSJT-X 心跳包到 127.0.0.1:2237
cargo run -p udp-replay -- --wsjtx-heartbeat
```

常用参数：

| 参数 | 说明 |
| :--- | :--- |
| `-t, --target <地址>` | 目标 UDP 地址，默认 `127.0.0.1:2238` |
| `-f, --file <路径>` | 发送指定样例文件内容 |
| `--wsjtx-heartbeat` | 发送 JTDX / WSJT-X 心跳包，默认目标 `127.0.0.1:2237` |
