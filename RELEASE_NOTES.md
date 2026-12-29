# HamLogPost v0.1.0-beta.4 发布说明

**发布日期**：2026-12-29

## 界面与交互

- 自绘顶部标题栏：品牌标识、监听状态、UTC 实时时钟与窗口控制按钮，替代系统默认标题栏。
- 首页新增「实时数据流」视图，用流动虚线与数据包图标展示 RX 来源 → 本机 → 推送站点的实时传输。
- 首页自动推送总开关下提供各站点独立开关；仅手动模式的站点可直接点击「推送」。
- 首页「本次运行日志」仅展示本次启动后接收的通联，历史日志统一在新增的「日志仓库」页查询，支持关键词、波段、模式、来源、日期和未同步筛选，并可按筛选结果导出 ADIF。
- 取消首页顶部全局导出与手动推送按钮，改为在日志仓库导出、按站点单独推送。

## QCS 与推送正确性

- 拉取 QCS 台站时对齐 qsl-services 的 `status` 与 `disabled` 字段，自动过滤未通过审核或已禁用的台站，仅显示有效台站。
- 站点开关保存失败时自动回滚界面状态；单站点推送反馈改为对应站点文案。

## 升级与验证

升级前建议导出 ADIF、备份配置和本地数据库。此版本沿用现有数据库结构。

[查看 GitHub Releases](https://github.com/BG7ZAG/ham-logpost/releases) · [使用文档](https://bg7zag.github.io/ham-logpost/)

---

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
