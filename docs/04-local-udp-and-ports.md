# HamLogPost（日志驿站）本机 UDP 接入与端口管理规范

- **所属模块**：`crates/ham-ingest`、`apps/desktop-cpui`
- **默认监听范围**：本机回环（`127.0.0.1` / `::1`），不默认绑定 `0.0.0.0`。

---

## 1. 预设与用户覆盖模型

内置预设（只读，随版本更新）与用户生效配置分离，确保升级不覆盖用户自定义的端口。

```toml
# 内置预设
[presets.n1mm]
display_name = "N1MM Logger+"
default_bind = "127.0.0.1"
default_port = 12060
decoder = "n1mm_xml"

[presets.jtdx]
display_name = "JTDX / WSJT-X"
default_bind = "127.0.0.1"
default_port = 2237
decoder = "wsjtx_udp"

[presets.adif_udp]
display_name = "ADIF UDP Broadcast"
default_bind = "127.0.0.1"
default_port = 2238
decoder = "adif_udp"

# 用户生效配置
[[listeners]]
id = "n1mm-main"
preset = "n1mm"
enabled = true
bind_ip = "127.0.0.1"
port = 12060          # 用户可修改；点“恢复默认”时回填 preset.default_port
reuse_addr = false
decoder_override = "auto"
```

---

## 2. 监听状态机与热重载

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerState {
    Stopped,
    Listening { addr: String },
    PortInUse { addr: String, reuse_addr: bool },
    BindFailed { addr: String, reason: String },
}
```

### 安全热重载步骤
1. 使用新配置尝试 `bind` 新的 `UdpSocket`。
2. 若返回 `AddrInUse` 且 `reuse_addr == false`：**保留旧 Socket 继续工作**，状态置为 `PortInUse`，提示用户换端口或显式开启复用（并提示跨 OS 下可能存在分流行为）。
3. 绑定成功后：替换活跃句柄、取消旧任务并优雅关闭旧 Socket，避免瞬间丢包。

---

## 3. 实时接收状态监听与 UI 交互规范

### 3.1 接收状态展示模型（面向用户）
为了方便用户确认 N1MM / JTDX 等软件的 UDP 端口是否已正确连通，每个启用中的监听器除了底层绑定状态外，还维护实时收包健康状态：

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveActivityState {
    /// 已绑定端口，但尚未收到任何 UDP 报文（展示“等待数据”）
    WaitingForData,
    /// 已收到合法报文（含心跳/遥测或 QSO 包，展示绿点“接收正常”）
    Receiving { last_packet_at_ms: i64 },
    /// 收到数据但持续无法按当前解码器解析（展示黄点“格式不匹配”，提示检查解码器或端口）
    DecodeWarning { last_packet_at_ms: i64, reason: String },
}
```

- **界面展示**：每个监听器卡片显示状态灯（`接收正常` / `等待数据` / `端口冲突` / `格式不匹配`）、最近收包时间（如“3 秒前”），以及轻量的实时计数（总收包数 / 成交通联数 / 遥测心跳数 / 解析失败数）。
- 即使只收到 N1MM 的 `RadioInfo` 或 JTDX 的 `Heartbeat` 遥测包，也立即点亮“接收正常”，让用户在还没通联第一个台站前就能确认配置无误。

### 3.2 端口输入与校验规则
- 端口输入范围限制为 `1..=65535`；Linux/macOS 下 `< 1024` 给出特权端口提示。
- 应用内查重：同一 `bind_ip` 下禁止两条启用规则绑定相同端口（除非显式开启复用）。
- 当 `port != preset.default_port` 时显示“已自定义”徽标并提供“恢复默认”按钮；修改后提醒用户同步修改 N1MM / JTDX 等软件里的目标端口。
