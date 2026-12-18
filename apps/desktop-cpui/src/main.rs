use cpui::{App, Options, Ui};
use ham_ingest::{
    ActiveListener, BUILTIN_PRESETS, DecoderMode, IngestPacket, ListenerConfig, ListenerState,
    ListenerStatusSnapshot, ReceiveActivityState, ReceivedEvent,
};
use ham_storage::Storage;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone)]
struct UiQsoItem {
    callsign: String,
    band: String,
    mode: String,
    utc: String,
    source_app: String,
}

#[derive(Debug, Clone, Default)]
struct AppSnapshot {
    listeners: Vec<ListenerStatusSnapshot>,
    recent_qsos: Vec<UiQsoItem>,
    total_qso_count: usize,
    last_message: String,
}

enum BackendCmd {
    ReloadPort { listener_id: String, port: u16 },
    SetGlobalAutoPush(bool),
    ManualPushAll,
    ExportAdif,
}

struct HamLogPostApp {
    shared: Arc<Mutex<AppSnapshot>>,
    cmd_tx: mpsc::UnboundedSender<BackendCmd>,
    global_auto_push: bool,
    port_inputs: Vec<(String, String, String)>, // (id, display_name, port_text)
}

impl HamLogPostApp {
    fn new() -> Self {
        let shared = Arc::new(Mutex::new(AppSnapshot {
            last_message: "就绪：本机 UDP 监听已启动".into(),
            ..Default::default()
        }));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        let port_inputs = BUILTIN_PRESETS
            .iter()
            .map(|p| {
                (
                    format!("{}-main", p.preset_id),
                    p.display_name.to_string(),
                    p.default_port.to_string(),
                )
            })
            .collect();

        spawn_backend(shared.clone(), cmd_rx);

        Self {
            shared,
            cmd_tx,
            global_auto_push: true,
            port_inputs,
        }
    }
}

impl App for HamLogPostApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let snap = self.shared.lock().map(|g| g.clone()).unwrap_or_default();

        ui.column().p(20).gap(16).children(|ui| {
            // 顶部标题与全局操作栏
            ui.row().gap(12).children(|ui| {
                ui.heading("HamLogPost（日志驿站）");
                if ui.button("手动推送未同步日志").primary().clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::ManualPushAll);
                }
                if ui.button("导出 ADIF (.adi)").clicked() {
                    let _ = self.cmd_tx.send(BackendCmd::ExportAdif);
                }
                let auto_label = if self.global_auto_push {
                    "自动推送：开"
                } else {
                    "自动推送：关（仅本地记录）"
                };
                if ui.button(auto_label).clicked() {
                    self.global_auto_push = !self.global_auto_push;
                    let _ = self
                        .cmd_tx
                        .send(BackendCmd::SetGlobalAutoPush(self.global_auto_push));
                }
            });

            if !snap.last_message.is_empty() {
                ui.text(format_args!("状态：{}", snap.last_message));
            }

            // 本机 UDP 监听配置与实时接收状态灯
            ui.heading("本机 UDP 监听（127.0.0.1）");
            for (id, name, port_str) in &mut self.port_inputs {
                let status = snap.listeners.iter().find(|l| &l.listener_id == id);
                let (state_label, counts_label) = match status {
                    Some(s) => {
                        let st = match (&s.state, &s.activity) {
                            (ListenerState::PortInUse { .. }, _) => "[冲突] 端口已被占用",
                            (ListenerState::BindFailed { .. }, _) => "[错误] 绑定失败",
                            (ListenerState::Stopped, _) => "[已停止]",
                            (ListenerState::Listening { .. }, ReceiveActivityState::WaitingForData) => {
                                "[等待数据]"
                            }
                            (ListenerState::Listening { .. }, ReceiveActivityState::Receiving { .. }) => {
                                "[接收正常]"
                            }
                            (ListenerState::Listening { .. }, ReceiveActivityState::DecodeWarning { .. }) => {
                                "[格式不匹配]"
                            }
                        };
                        let cnt = format!(
                            "总包: {} | 通联: {} | 遥测: {} | 错误: {}",
                            s.total_packets, s.qso_packets, s.telemetry_packets, s.decode_errors
                        );
                        (st, cnt)
                    }
                    None => ("[启动中]", "总包: 0".into()),
                };

                ui.row().gap(10).children(|ui| {
                    ui.text(format_args!("{name} {state_label}"));
                    ui.text_input(port_str).placeholder("端口");
                    if ui.button("应用端口").clicked() {
                        if let Ok(port) = port_str.trim().parse::<u16>() {
                            let _ = self.cmd_tx.send(BackendCmd::ReloadPort {
                                listener_id: id.clone(),
                                port,
                            });
                        }
                    }
                    ui.text(counts_label);
                });
            }

            // 实时通联日志流
            ui.heading(format_args!("最近通联日志（本地累计 {} 条）", snap.total_qso_count));
            if snap.recent_qsos.is_empty() {
                ui.text("暂无通联记录。请在 N1MM / JTDX 中将 UDP 目标端口指向本机对应端口。");
            } else {
                for q in snap.recent_qsos.iter().take(15) {
                    ui.text(format_args!(
                        "{}  |  {}  |  {}  |  {}  |  来源: {}",
                        q.utc, q.callsign, q.band, q.mode, q.source_app
                    ));
                }
            }
        });
    }
}

fn spawn_backend(
    shared: Arc<Mutex<AppSnapshot>>,
    mut cmd_rx: mpsc::UnboundedReceiver<BackendCmd>,
) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async move {
            let mut storage = Storage::open("hamlogpost.db").unwrap_or_else(|_| {
                Storage::open_in_memory().expect("fallback in-memory db")
            });
            let _ = storage.recover_inflight_outbox(now_ms());

            let (evt_tx, mut evt_rx) = mpsc::channel::<ReceivedEvent>(256);
            let mut active_listeners: Vec<(String, DecoderMode, ActiveListener, watch::Receiver<ListenerStatusSnapshot>)> =
                Vec::new();

            for preset in BUILTIN_PRESETS {
                let id = format!("{}-main", preset.preset_id);
                let cfg = ListenerConfig {
                    id: id.clone(),
                    bind_ip: preset.default_bind.into(),
                    port: preset.default_port,
                    reuse_addr: false,
                    decoder_mode: preset.decoder,
                };
                if let Ok((listener, rx)) = ActiveListener::start(cfg, evt_tx.clone()).await {
                    active_listeners.push((id, preset.decoder, listener, rx));
                }
            }

            let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        let snaps: Vec<ListenerStatusSnapshot> = active_listeners
                            .iter()
                            .map(|(_, _, _, rx)| rx.borrow().clone())
                            .collect();
                        if let Ok(mut g) = shared.lock() {
                            g.listeners = snaps;
                        }
                    }
                    Some(evt) = evt_rx.recv() => {
                        if let IngestPacket::Qso { event_type, record } = evt.packet {
                            let ts = now_ms();
                            if storage.upsert_qso_and_enqueue(&record, event_type, ts).is_ok() {
                                if let Ok(mut g) = shared.lock() {
                                    g.total_qso_count += 1;
                                    g.recent_qsos.insert(0, UiQsoItem {
                                        callsign: record.callsign,
                                        band: record.band,
                                        mode: record.mode,
                                        utc: format!("{} {}", record.qso_date_utc, record.time_on_utc),
                                        source_app: record.source_app,
                                    });
                                    g.recent_qsos.truncate(50);
                                }
                            }
                        }
                    }
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            BackendCmd::ReloadPort { listener_id, port } => {
                                if let Some((_, decoder, listener, _)) =
                                    active_listeners.iter_mut().find(|(id, _, _, _)| id == &listener_id)
                                {
                                    let new_cfg = ListenerConfig {
                                        id: listener_id.clone(),
                                        bind_ip: "127.0.0.1".into(),
                                        port,
                                        reuse_addr: false,
                                        decoder_mode: *decoder,
                                    };
                                    let msg = match listener.reload(new_cfg, evt_tx.clone()).await {
                                        Ok(()) => format!("{listener_id} 已热重载至端口 {port}"),
                                        Err(e) => format!("{listener_id} 切换端口 {port} 失败（已保留原端口）: {e}"),
                                    };
                                    if let Ok(mut g) = shared.lock() {
                                        g.last_message = msg;
                                    }
                                }
                            }
                            BackendCmd::SetGlobalAutoPush(enabled) => {
                                let _ = storage.set_global_auto_push(enabled, now_ms());
                                if let Ok(mut g) = shared.lock() {
                                    g.last_message = if enabled {
                                        "已开启全局自动推送".into()
                                    } else {
                                        "已关闭全局自动推送（仅本地记录日志）".into()
                                    };
                                }
                            }
                            BackendCmd::ManualPushAll => {
                                let msg = match storage.enqueue_manual_push(None, now_ms()) {
                                    Ok(n) => format!("已触发手动推送：{n} 条任务进入 Outbox 队列"),
                                    Err(e) => format!("手动推送失败: {e}"),
                                };
                                if let Ok(mut g) = shared.lock() {
                                    g.last_message = msg;
                                }
                            }
                            BackendCmd::ExportAdif => {
                                let msg = match File::create("hamlogpost_export.adi")
                                    .map_err(ham_storage::StorageError::from)
                                    .and_then(|f| storage.export_adif(f))
                                {
                                    Ok(n) => format!("已导出 {n} 条通联至 hamlogpost_export.adi"),
                                    Err(e) => format!("导出 ADIF 失败: {e}"),
                                };
                                if let Ok(mut g) = shared.lock() {
                                    g.last_message = msg;
                                }
                            }
                        }
                    }
                }
            }
        });
    });
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn main() -> Result<(), cpui::Error> {
    cpui::run(Options::default(), HamLogPostApp::new())
}
