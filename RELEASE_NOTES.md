# HamLogPost v0.1.0-beta.2 发布说明

**发布日期**：2026-12-28

> Beta 版本面向尝鲜和反馈测试，不建议将本版本作为唯一的通联日志存储工具。请始终保留原始日志或定期导出 ADIF。

## 主要更新

### Linux 发布包新增系统格式

- Linux x64 在原有便携 `tar.gz` 基础上，新增三种格式：
  - `.deb`：适用于 Debian / Ubuntu，`sudo apt install ./hamlogpost-linux-x86_64.deb`
  - `.rpm`：适用于 Fedora / RHEL，`sudo dnf install ./hamlogpost-linux-x86_64.rpm`
  - `.AppImage`：通用便携运行，`chmod +x hamlogpost-linux-x86_64.AppImage && ./hamlogpost-linux-x86_64.AppImage`
- `.deb` / `.rpm` 会安装 `/usr/bin/HamLogPost`、桌面菜单项和图标，并声明 GTK 3 与 AppIndicator 运行依赖；AppImage 同样依赖系统已安装的 GTK 3 与 AppIndicator 运行库。
- 所有格式仍在推送 `v*` 标签时统一构建并随 GitHub Release 发布。

### 兼容性与测试

- 新增基于 N1MM Logger+ `1.0.11534` 实际 UDP 报文的回归测试，覆盖本台呼号为空时的新增、修改、删除和重复报文去重。
- 新增 QCS 插件本地开发环境联调测试（默认忽略，仅在显式配置开发地址与令牌时运行）。
- 同步更新 README、Beta 测试须知与架构文档中的 Linux 包说明。

## 下载与运行

- Windows x64：`hamlogpost-windows-x86_64.zip`
- Linux x64：`hamlogpost-linux-x86_64.tar.gz`、`hamlogpost-linux-x86_64.deb`、`hamlogpost-linux-x86_64.rpm`、`hamlogpost-linux-x86_64.AppImage`
- macOS x64：`hamlogpost-macos-x86_64.tar.gz`
- macOS Apple Silicon：`hamlogpost-macos-aarch64.tar.gz`（在 macOS Intel Runner 上交叉编译生成，无需等待 ARM64 Runner）

本地数据库 `hamlogpost.db` 与插件目录 `plugins/` 位于启动时的工作目录。详细说明请见 [在线文档](https://bg7zag.github.io/ham-logpost/) 与仓库 `README.md`。

## 验证情况与已知限制

- 自动化测试已覆盖入库、去重、旧库迁移、Outbox、ADIF、配置备份、插件回执和 UDP 回环场景。
- N1MM Logger+ 真实 UDP 报文（新增、修改、删除、重复）已在本机完成联调验证；JTDX / WSJT-X 与真实日志网站的完整联调仍在持续进行。
- 本次仅新增 Linux x64 包格式，暂未提供 Linux ARM 等其它架构的安装包。
- macOS Apple Silicon 版本在 macOS Intel Runner 上交叉编译生成，不需要额外等待 ARM64 Runner 资源。
- Beta 阶段仍可能存在不同日志软件版本、网络环境或站点接口变化导致的兼容性问题，欢迎反馈日志格式和复现步骤。

## 反馈

请通过 GitHub Issues 提交问题，并附上脱敏后的诊断包、软件版本和操作步骤。请勿上传未脱敏的通联日志、口令、API Key 或 PAT。

**开源协议**：MIT OR Apache-2.0
