# HamLogPost v0.1.0-beta.3 发布说明

**发布日期**：2026-12-28

## 本台呼号与操作员

- N1MM Logger+ 接收优先读取 `mycall`，为空时使用 `stationprefix`，保留 `/M`、`/P` 等后缀。操作员呼号单独保存。
- QCS 和 Club Log 在日志缺少本台呼号时使用站点配置的呼号。两者都有值时会核对完整呼号，忽略大小写和首尾空格。推送时补填的呼号不会改写本地记录。
- QRZ Logbook、Wavelog 和 Webhook 需要日志提供本台呼号。升级前请确认日志软件已设置台站信息，尤其是只填写了操作员的用户。
- 本台呼号缺失或冲突时，对应站点的该条任务进入死信队列。其他正常记录继续上传。核对日志和站点配置后可重新推送。

## 升级与验证

升级前建议导出 ADIF、备份配置和本地数据库。此版本沿用现有数据库结构。

已补充 N1MM 移动台呼号、台站冲突和 Webhook 混批上传回归测试。Beta 版本请保留原始日志。

## 下载

Windows x64 提供 ZIP，Linux x64 提供 tar.gz、deb、rpm 和 AppImage，macOS 提供 Intel 和 Apple Silicon 两种 tar.gz。下载后可用 SHA256SUMS.txt 校验。

[查看 GitHub Releases](https://github.com/BG7ZAG/ham-logpost/releases) · [使用文档](https://bg7zag.github.io/ham-logpost/)
