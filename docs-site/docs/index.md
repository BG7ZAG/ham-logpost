---
layout: home
hero:
  name: HamLogPost
  text: 日志驿站
  tagline: 面向业余无线电爱好者的本机 UDP 日志汇聚、去重、导出与插件化实时推送工具
  image:
    src: /logo.png
    alt: HamLogPost Logo
  actions:
    - theme: brand
      text: 快速开始
      link: /guide/getting-started
    - theme: alt
      text: 查看发布说明
      link: /release-notes/v0.1.0-beta.5
    - theme: alt
      text: GitHub
      link: https://github.com/BG7ZAG/ham-logpost
    - theme: alt
      text: 国内镜像（GitCode，源码）
      link: https://gitcode.com/BG7ZAG/ham-logpost
features:
  - title: 多源 UDP 接入
    details: 支持 N1MM Logger+ XML、JTDX / WSJT-X 二进制报文和通用 ADIF UDP，默认仅绑定本机回环。
    icon: 📡
  - title: 本地数据可靠
    details: SQLite WAL 持久化，两级去重、秒级匹配与数字化子模式归并，保留原始日志与统计。
    icon: 🗄️
  - title: 可控推送
    details: 内置 QCS、QRZ、Club Log、Wavelog、Webhook 与 Wasm 沙箱；支持自动、手动补推、重试与死信处理。
    icon: 🚀
  - title: 导出与备份
    details: 支持 ADIF 流式导出、加密配置包和 WebDAV 备份恢复，默认不将凭据写入普通配置。
    icon: 💾
---

## 当前状态

当前公开测试版本为 **`v0.1.0-beta.5`**。Beta 版本适合尝鲜和小范围测试，请保留原始通联日志，并避免将其作为唯一日志存储工具。

## 支持的本机端口

| 日志软件 | 默认地址 | 说明 |
| --- | --- | --- |
| N1MM Logger+ | `127.0.0.1:12060` | `contactinfo`、`contactreplace`、`contactdelete` 及遥测报文 |
| JTDX / WSJT-X | `127.0.0.1:2237` | `Type 5` QSO Logged 与 `Type 12` Logged ADIF |
| 通用 ADIF UDP | `127.0.0.1:2238` | 以 `<EOR>` 结束的 ADIF 文本 |

## 设计文档

- [系统架构设计](/reference/architecture)
- [数据库结构与迁移](/reference/database)
- [插件 API 与沙箱](/reference/plugin-api)
- [仓库 README](https://github.com/BG7ZAG/ham-logpost/blob/develop/README.md)
- [国内镜像仓库（GitCode，仅源码）](https://gitcode.com/BG7ZAG/ham-logpost)
