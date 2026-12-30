---
title: 发布说明
description: HamLogPost（日志驿站）各版本发布说明与更新记录。
---

# 发布说明

HamLogPost（日志驿站）采用语义化版本号；Beta 版本号包含预发布标识（如 `-beta.1`）。GitHub Releases 与发布页同步提供各平台便携包、`SHA256SUMS.txt` 与中文版本说明。

## 当前版本

### [v0.1.0-beta.5](/release-notes/v0.1.0-beta.5)

2026-12-30 · 公开 Beta

自绘标题栏、首页实时数据流、日志仓库和系统设置；站点独立开关与单站推送；QCS 过滤禁用台站；新增一键自动更新与最近更新日志。

- [查看完整发布说明](/release-notes/v0.1.0-beta.5)
- [下载发布包](https://github.com/BG7ZAG/ham-logpost/releases)

## 历史版本

### [v0.1.0-beta.4](/release-notes/v0.1.0-beta.4)

2026-12-29 · 公开 Beta

自绘标题栏与首页实时数据流；新增日志仓库筛选与按条件导出 ADIF；站点独立自动推送与单站手动推送；QCS 过滤已禁用台站。

- [查看完整发布说明](/release-notes/v0.1.0-beta.4)
- [下载发布包](https://github.com/BG7ZAG/ham-logpost/releases)

### [v0.1.0-beta.3](/release-notes/v0.1.0-beta.3)

2026-12-28 · 公开 Beta

修正 N1MM 本台呼号回退。五个内置插件分别处理本台与操作员呼号，发现呼号缺失或冲突时单独隔离对应推送任务。

- [查看完整发布说明](/release-notes/v0.1.0-beta.3)
- [下载发布包](https://github.com/BG7ZAG/ham-logpost/releases)

### [v0.1.0-beta.2](/release-notes/v0.1.0-beta.2)

**发布日期**：2026-12-28 · **状态**：公开 Beta

Linux x64 新增 `.deb`、`.rpm`、`.AppImage` 发布包格式，并补充 N1MM Logger+ 真实 UDP 报文回归测试与文档说明。

- [查看完整发布说明](/release-notes/v0.1.0-beta.2)
- [下载发布包](https://github.com/BG7ZAG/ham-logpost/releases)

### [v0.1.0-beta.1](/release-notes/v0.1.0-beta.1)

**发布日期**：2026-12-26 · **状态**：公开 Beta

首个公开测试版本，包含本机 UDP 多源日志接入、SQLite 本地存储与去重、内置 5 个站点插件、Outbox 可靠推送、ADIF 导入导出、加密配置包、WebDAV 备份、Wasm 插件沙箱与三平台桌面端。

- [查看完整发布说明](/release-notes/v0.1.0-beta.1)
- [下载便携包](https://github.com/BG7ZAG/ham-logpost/releases)

## 版本支持说明

- Beta 版本面向尝鲜和反馈测试，不建议作为唯一的通联日志存储工具。
- 升级前建议导出 ADIF 和加密配置包（`.hlpconfig`），并保留同目录的 `hamlogpost.db`。
- 详细兼容范围、验证情况与反馈方式见 [Beta 测试须知](/guide/beta-testing)。
