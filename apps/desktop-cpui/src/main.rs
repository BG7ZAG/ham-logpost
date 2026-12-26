#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adif_export;
mod sync_jobs;
mod tray;

use adif_export::{WriteMode, validate_target, write_adif_atomically, write_bytes_atomically};
use cpui::{
    App, AppControl, Appearance, BaseColor, Bitmap, Color, FileDialog, IconName, Locale, Options,
    Rect, Sizing, Style, Theme, Ui, Waker, Window,
};
use ham_core::{SyncEventType, frame_payload_hash};
use ham_ingest::{
    ActiveListener, BUILTIN_PRESETS, DecoderMode, IngestError, IngestPacket, ListenerConfig,
    ListenerState, ListenerStatusSnapshot, ReceiveActivityState, ReceivedEvent, parse_adif_file,
};
use ham_plugin_api::{HealthCheckOutcome, HealthCheckRequest, PluginManifest};
use ham_plugin_host::{
    CLUBLOG_PLUGIN_ID, ClubLogCredentials, ClubLogPlugin, PluginRegistry, QCS_DEFAULT_API_BASE,
    QCS_PLUGIN_ID, QRZ_PLUGIN_ID, QcsCredentials, QcsPlugin, QcsStationItem, QrzCredentials,
    QrzPlugin, WAVELOG_PLUGIN_ID, WavelogCredentials, WavelogPlugin, WebhookPlugin,
};
use ham_storage::secrets;
use ham_storage::{
    AdifExportOptions, BandModeStat, FailedOutboxItem, ListenerBackupRow, PluginSyncSummary,
    QsoDetailView, Storage, WebDavClient, inspect_backup_header,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use sync_jobs::SyncJobs;
use time::{Duration, OffsetDateTime};
use tokio::sync::{mpsc, watch};
use tray::{TrayAction, TrayController};

const LOGO_PNG_BYTES: &[u8] = include_bytes!("../assets/logo.png");
const WEBHOOK_PLUGIN_ID: &str = "webhook-builtin";
const WEBDAV_SECRET_KEY: &str = "webdav-password";
const FRAME_DEDUP_WINDOW_MS: i64 = 10_000;
const FRAME_DEDUP_RETENTION_MS: i64 = 600_000;

const DLG_QCS: &str = "plugin-dialog-qcs";
const DLG_QRZ: &str = "plugin-dialog-qrz";
const DLG_CLUBLOG: &str = "plugin-dialog-clublog";
const DLG_WAVELOG: &str = "plugin-dialog-wavelog";
const DLG_WEBHOOK: &str = "plugin-dialog-webhook";
const DLG_WASM_CFG: &str = "plugin-dialog-wasm";
const DLG_ADIF_SAVE: &str = "adif-save-dialog";
const DLG_ADIF_IMPORT: &str = "adif-import-dialog";
const DLG_CFG_EXPORT: &str = "cfg-export-dialog";
const DLG_CFG_IMPORT: &str = "cfg-import-dialog";
const DLG_DIAG_EXPORT: &str = "diag-export-dialog";
const DLG_QSO_DETAIL: &str = "qso-detail-dialog";
const DLG_CONFIRM_ADIF_OVERWRITE: &str = "confirm-adif-overwrite-dialog";
const WASM_PLUGINS_DIR: &str = "plugins";
const QSO_PAGE_SIZE: usize = 15;

/// 按明暗模式自适应的业余无线电控制台语义色板
#[derive(Debug, Clone, Copy)]
struct Palette {
    green: Color,
    cyan: Color,
    amber: Color,
    red: Color,
    slate: Color,
    pill_bg_alpha: f32,
    pill_border_alpha: f32,
}

impl Palette {
    fn from_theme(t: Theme) -> Self {
        if t.is_dark() {
            Self {
                green: Color::hex(0x22C55E),
                cyan: Color::hex(0x22D3EE),
                amber: Color::hex(0xF59E0B),
                red: Color::hex(0xEF4444),
                slate: Color::hex(0x94A3B8),
                pill_bg_alpha: 0.12,
                pill_border_alpha: 0.34,
            }
        } else {
            Self {
                green: Color::hex(0x15803D),
                cyan: Color::hex(0x0369A1),
                amber: Color::hex(0xB45309),
                red: Color::hex(0xDC2626),
                slate: Color::hex(0x64748B),
                pill_bg_alpha: 0.08,
                pill_border_alpha: 0.28,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontPreset {
    Standard,
    Comfortable,
    ExtraLarge,
}

impl FontPreset {
    fn font_size(self) -> f32 {
        match self {
            Self::Standard => 15.0,
            Self::Comfortable => 16.5,
            Self::ExtraLarge => 18.5,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Standard => "标准",
            Self::Comfortable => "舒适大字",
            Self::ExtraLarge => "特大护眼",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Standard => "A 常规",
            Self::Comfortable => "A+ 舒适",
            Self::ExtraLarge => "A++ 护眼",
        }
    }

    fn as_key(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Comfortable => "comfortable",
            Self::ExtraLarge => "extra_large",
        }
    }

    fn from_key(s: &str) -> Self {
        match s {
            "standard" => Self::Standard,
            "extra_large" => Self::ExtraLarge,
            _ => Self::Comfortable,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Standard => Self::Comfortable,
            Self::Comfortable => Self::ExtraLarge,
            Self::ExtraLarge => Self::Standard,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SitePushMode {
    Disabled,
    ManualOnly,
    Auto,
}

impl SitePushMode {
    fn from_flags(enabled: bool, auto_push: bool) -> Self {
        if !enabled {
            Self::Disabled
        } else if auto_push {
            Self::Auto
        } else {
            Self::ManualOnly
        }
    }

    fn to_flags(self) -> (bool, bool) {
        match self {
            Self::Disabled => (false, false),
            Self::ManualOnly => (true, false),
            Self::Auto => (true, true),
        }
    }
}

fn build_themes(preset: FontPreset) -> (Theme, Theme) {
    let size = preset.font_size();
    let spacing = if size >= 18.0 { 11.0 } else { 10.0 };

    let mut light = Theme::light()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x0369A1))
        .with_font_size(size)
        .with_radius(10.0);
    light.accent_foreground = Color::hex(0xFFFFFF);
    light.switch_thumb_off = Color::hex(0xFFFFFF);
    light.spacing = spacing;

    let mut dark = Theme::dark()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x0284C7))
        .with_font_size(size)
        .with_radius(10.0);
    dark.accent_foreground = Color::hex(0xFFFFFF);
    dark.spacing = spacing;

    (light, dark)
}

#[derive(Debug, Clone)]
struct UiQsoItem {
    id: i64,
    callsign: String,
    band: String,
    mode: String,
    utc: String,
    source_app: String,
    synced_sites: usize,
    failed_sites: usize,
}

#[derive(Debug, Clone)]
struct PendingWebDavRestore {
    device_name: String,
    exported_at_ms: i64,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogAction {
    Test,
    Push,
    Cancel,
    Save,
}

#[derive(Debug, Clone)]
struct QcsDraft {
    mode: SitePushMode,
    api_base: String,
    pat_token: String,
    station_id_text: String,
    station_callsign: String,
}

#[derive(Debug, Clone)]
struct QrzDraft {
    mode: SitePushMode,
    api_key: String,
}

#[derive(Debug, Clone)]
struct ClubLogDraft {
    mode: SitePushMode,
    email: String,
    password: String,
    callsign: String,
    api_key: String,
}

#[derive(Debug, Clone)]
struct WavelogDraft {
    mode: SitePushMode,
    base_url: String,
    api_key: String,
    station_id: String,
}

#[derive(Debug, Clone)]
struct WebhookDraft {
    mode: SitePushMode,
    url: String,
    token: String,
}

#[derive(Debug, Clone)]
struct RestoredUiState {
    global_auto_push: bool,
    listener_ports: BTreeMap<String, u16>,
    qcs_mode: SitePushMode,
    qcs_api_base: String,
    qcs_pat_token: String,
    qcs_station_id_text: String,
    qcs_station_callsign: String,
    qrz_mode: SitePushMode,
    qrz_api_key: String,
    clublog_mode: SitePushMode,
    clublog_email: String,
    clublog_password: String,
    clublog_callsign: String,
    clublog_api_key: String,
    wavelog_mode: SitePushMode,
    wavelog_base_url: String,
    wavelog_api_key: String,
    wavelog_station_id: String,
    webhook_mode: SitePushMode,
    webhook_url: String,
    webhook_token: String,
    webdav_url: String,
    webdav_user: String,
    webdav_pass: String,
    webdav_auto_backup: bool,
}

#[derive(Debug, Clone, Default)]
struct AppSnapshot {
    listeners: Vec<ListenerStatusSnapshot>,
    recent_qsos: Vec<UiQsoItem>,
    qso_page: usize,
    qso_page_total: usize,
    selected_qso_detail: Option<QsoDetailView>,
    band_mode_stats: Vec<BandModeStat>,
    failed_outbox: Vec<FailedOutboxItem>,
    plugin_summaries: Vec<PluginSyncSummary>,
    external_plugins: Vec<PluginManifest>,
    missing_binaries: Vec<String>,
    qcs_stations: Vec<QcsStationItem>,
    pending_webdav_restore: Option<PendingWebDavRestore>,
    restored_seq: u64,
    restored_ui: Option<RestoredUiState>,
    storage_degraded: bool,
    storage_error: Option<String>,
    total_qso_count: usize,
    total_synced_count: usize,
    toast_seq: u64,
    toast_msg: String,
    toast_is_error: bool,
    persist_alert: Option<String>,
}

impl AppSnapshot {
    fn push_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        self.toast_msg = msg.into();
        self.toast_is_error = is_error;
    }
}

enum BackendCmd {
    SetFontPreset(FontPreset),
    SetDarkMode(bool),
    SetBackupPassphrase(String),
    ReloadPort {
        listener_id: String,
        port: u16,
    },
    SetGlobalAutoPush(bool),
    UpdateQcsPlugin {
        enabled: bool,
        auto_push: bool,
        api_base: String,
        pat_token: String,
        station_id: i64,
        station_callsign: String,
    },
    FetchQcsStations {
        api_base: String,
        pat_token: String,
    },
    TestQcs {
        api_base: String,
        pat_token: String,
        station_id: i64,
        station_callsign: String,
    },
    ManualPushPlugin(Option<String>),
    RetryOutboxItem(i64),
    RetryAllFailed,
    RebuildStats,
    QueryQsos {
        query: String,
        page: usize,
    },
    LoadQsoDetail(i64),
    ExportDiagnostics {
        path: String,
    },
    UpdateWebhookPlugin {
        enabled: bool,
        auto_push: bool,
        url: String,
        token: String,
    },
    TestWebhook {
        url: String,
        token: String,
    },
    UpdateQrzPlugin {
        enabled: bool,
        auto_push: bool,
        api_key: String,
    },
    TestQrz {
        api_key: String,
    },
    UpdateClubLogPlugin {
        enabled: bool,
        auto_push: bool,
        email: String,
        password: String,
        callsign: String,
        api_key: String,
    },
    TestClubLog {
        email: String,
        password: String,
        callsign: String,
        api_key: String,
    },
    UpdateWavelogPlugin {
        enabled: bool,
        auto_push: bool,
        base_url: String,
        api_key: String,
        station_profile_id: String,
    },
    TestWavelog {
        base_url: String,
        api_key: String,
        station_profile_id: String,
    },
    RescanWasmPlugins,
    UpdateExternalPlugin {
        plugin_id: String,
        version: String,
        enabled: bool,
        auto_push: bool,
        credentials_json: String,
    },
    TestExternalPlugin {
        plugin_id: String,
        credentials_json: String,
    },
    ExportAdif {
        target: PathBuf,
        options: AdifExportOptions,
        mode: WriteMode,
    },
    ImportAdifFiles {
        paths: Vec<String>,
        auto_enqueue: bool,
    },
    ExportEncryptedConfig {
        path: String,
        passphrase: String,
    },
    ImportEncryptedConfig {
        path: String,
        passphrase: String,
    },
    SetWebDavAutoBackup(bool),
    WebDavUpload {
        url: String,
        username: String,
        password: String,
        passphrase: String,
    },
    WebDavInspect {
        url: String,
        username: String,
        password: String,
    },
    WebDavConfirmRestore {
        passphrase: String,
    },
}

struct ActiveListenerEntry {
    id: String,
    preset_id: &'static str,
    display_name: &'static str,
    default_port: u16,
    decoder: DecoderMode,
    bind_ip: String,
    listener: Option<ActiveListener>,
    rx: Option<watch::Receiver<ListenerStatusSnapshot>>,
    status: ListenerStatusSnapshot,
}

fn failed_listener_status(
    id: &str,
    bind_ip: &str,
    port: u16,
    err: &IngestError,
) -> ListenerStatusSnapshot {
    let addr = format!("{bind_ip}:{port}");
    let state = match err {
        IngestError::BindFailed { source, .. }
            if source.kind() == std::io::ErrorKind::AddrInUse =>
        {
            ListenerState::PortInUse {
                addr,
                reuse_addr: false,
            }
        }
        _ => ListenerState::BindFailed {
            addr,
            reason: err.to_string(),
        },
    };
    ListenerStatusSnapshot {
        listener_id: id.to_string(),
        state,
        activity: ReceiveActivityState::WaitingForData,
        total_packets: 0,
        qso_packets: 0,
        telemetry_packets: 0,
        decode_errors: 0,
    }
}

impl ActiveListenerEntry {
    fn sync_status(&mut self) {
        if let Some(rx) = &self.rx {
            self.status = rx.borrow().clone();
        }
    }

    /// 热切换端口；若启动阶段绑定失败（listener=None），则在此重试创建 listener。
    async fn apply_port(
        &mut self,
        port: u16,
        evt_tx: &mpsc::Sender<ReceivedEvent>,
    ) -> Result<(), String> {
        let cfg = ListenerConfig {
            id: self.id.clone(),
            bind_ip: self.bind_ip.clone(),
            port,
            reuse_addr: false,
            decoder_mode: self.decoder,
        };
        if let Some(listener) = self.listener.as_mut() {
            match listener.reload(cfg, evt_tx.clone()).await {
                Ok(()) => {
                    self.sync_status();
                    Ok(())
                }
                Err(e) => {
                    self.sync_status();
                    Err(e.to_string())
                }
            }
        } else {
            match ActiveListener::start(cfg, evt_tx.clone()).await {
                Ok((listener, rx)) => {
                    self.listener = Some(listener);
                    self.rx = Some(rx);
                    self.sync_status();
                    Ok(())
                }
                Err(e) => {
                    self.status = failed_listener_status(&self.id, &self.bind_ip, port, &e);
                    Err(e.to_string())
                }
            }
        }
    }
}

fn decoder_mode_key(mode: DecoderMode) -> &'static str {
    match mode {
        DecoderMode::Auto => "auto",
        DecoderMode::N1mmXml => "n1mm_xml",
        DecoderMode::WsjtxUdp => "wsjtx_udp",
        DecoderMode::AdifUdp => "adif_udp",
    }
}

struct PortInputState {
    id: String,
    short_name: String,
    display_name: String,
    default_port: u16,
    port_text: String,
    setup_guide: &'static str,
    guide_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavPage {
    Dashboard,
    Listeners,
    Plugins,
    Backup,
}

struct HamLogPostApp {
    page: NavPage,
    dark_mode: bool,
    font_preset: FontPreset,
    logo: Option<Bitmap>,
    tray: Option<TrayController>,
    hide_requested: Option<Window>,
    force_quit: bool,
    waker_slot: Arc<OnceLock<Waker>>,
    shared: Arc<Mutex<AppSnapshot>>,
    cmd_tx: mpsc::UnboundedSender<BackendCmd>,
    last_toast_seq: u64,
    last_restored_seq: u64,
    qso_search_query: String,
    global_auto_push: bool,
    port_inputs: Vec<PortInputState>,
    // QCS（QSL 认证系统）插件状态
    qcs_mode: SitePushMode,
    qcs_api_base: String,
    qcs_pat_token: String,
    qcs_station_id_text: String,
    qcs_station_callsign: String,
    // QRZ Logbook 插件状态
    qrz_mode: SitePushMode,
    qrz_api_key: String,
    // Club Log 插件状态
    clublog_mode: SitePushMode,
    clublog_email: String,
    clublog_password: String,
    clublog_callsign: String,
    clublog_api_key: String,
    // Wavelog / Cloudlog 插件状态
    wavelog_mode: SitePushMode,
    wavelog_base_url: String,
    wavelog_api_key: String,
    wavelog_station_id: String,
    // 内置 Webhook 插件配置状态
    webhook_mode: SitePushMode,
    webhook_url: String,
    webhook_token: String,
    // 弹窗草稿（取消时丢弃，避免未保存修改污染正式配置）
    qcs_draft: Option<QcsDraft>,
    qrz_draft: Option<QrzDraft>,
    clublog_draft: Option<ClubLogDraft>,
    wavelog_draft: Option<WavelogDraft>,
    webhook_draft: Option<WebhookDraft>,
    // 外部 Wasm 插件配置状态
    external_modes: BTreeMap<String, SitePushMode>,
    editing_wasm_id: String,
    editing_wasm_name: String,
    editing_wasm_version: String,
    editing_wasm_creds_json: String,
    editing_wasm_mode: SitePushMode,
    // 导出与备份表单状态
    backup_passphrase: String,
    webdav_url: String,
    webdav_user: String,
    webdav_pass: String,
    webdav_auto_backup: bool,
    adif_path: String,
    pending_adif_overwrite: Option<(PathBuf, AdifExportOptions)>,
    adif_date_from: String,
    adif_date_to: String,
    adif_source_app: String,
    adif_contest_name: String,
    adif_only_unsynced: bool,
    adif_include_extra: bool,
    adif_import_auto_enqueue: bool,
}

impl HamLogPostApp {
    fn new(logo: Option<Bitmap>, font_preset: FontPreset, dark_mode: bool) -> Self {
        let (storage, storage_error) = match Storage::open("hamlogpost.db") {
            Ok(s) => (s, None),
            Err(err) => (
                Storage::open_in_memory().expect("fallback in-memory db"),
                Some(err.to_string()),
            ),
        };
        let storage_degraded = storage_error.is_some();

        let global_auto_push = storage.is_global_auto_push().unwrap_or(true);
        let saved_listeners = storage.load_listener_configs().unwrap_or_default();
        let saved_plugins = storage.load_plugin_configs().unwrap_or_default();

        let port_inputs: Vec<PortInputState> = BUILTIN_PRESETS
            .iter()
            .map(|p| {
                let id = format!("{}-main", p.preset_id);
                let saved_port = saved_listeners
                    .iter()
                    .find(|l| l.id == id)
                    .map(|l| l.port)
                    .unwrap_or(p.default_port);
                let (short_name, setup_guide) = match p.preset_id {
                    "n1mm" => (
                        "N1MM+",
                        "打开 N1MM Logger+ → Config → Configure Ports... → Broadcast Data → 勾选 Contacts 和 Radio，目标地址填 127.0.0.1:12060（如修改端口请保持一致）。",
                    ),
                    "jtdx" => (
                        "JTDX / WSJT-X",
                        "打开 JTDX / WSJT-X → 设置（Settings）→ 报告（Reporting）→ 勾选“UDP 服务器”及“接受 UDP 请求”，地址填 127.0.0.1，端口填 2237。",
                    ),
                    "adif_udp" => (
                        "ADIF UDP",
                        "适用于 Log4OM、MSHV、GridTracker 等支持标准 ADIF UDP 广播的软件：在软件的 UDP 日志推送设置中填入 127.0.0.1，端口 2238。",
                    ),
                    other => (other, "将对应软件的 UDP 日志转发目标指向 127.0.0.1 及此处设置的端口。"),
                };
                PortInputState {
                    id,
                    short_name: short_name.into(),
                    display_name: p.display_name.to_string(),
                    default_port: p.default_port,
                    port_text: saved_port.to_string(),
                    setup_guide,
                    guide_open: false,
                }
            })
            .collect();

        let qcs_mode = saved_plugins
            .iter()
            .find(|p| p.plugin_id == QCS_PLUGIN_ID)
            .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
            .unwrap_or(SitePushMode::Disabled);

        let qrz_mode = saved_plugins
            .iter()
            .find(|p| p.plugin_id == QRZ_PLUGIN_ID)
            .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
            .unwrap_or(SitePushMode::Disabled);

        let clublog_mode = saved_plugins
            .iter()
            .find(|p| p.plugin_id == CLUBLOG_PLUGIN_ID)
            .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
            .unwrap_or(SitePushMode::Disabled);

        let wavelog_mode = saved_plugins
            .iter()
            .find(|p| p.plugin_id == WAVELOG_PLUGIN_ID)
            .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
            .unwrap_or(SitePushMode::Disabled);

        let webhook_mode = saved_plugins
            .iter()
            .find(|p| p.plugin_id == WEBHOOK_PLUGIN_ID)
            .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
            .unwrap_or(SitePushMode::Disabled);

        let qrz_api_key = secrets::load_secret(QRZ_PLUGIN_ID)
            .and_then(|s| serde_json::from_str::<QrzCredentials>(&s).ok())
            .map(|c| c.api_key)
            .unwrap_or_default();

        let (clublog_email, clublog_password, clublog_callsign, clublog_api_key) =
            secrets::load_secret(CLUBLOG_PLUGIN_ID)
                .and_then(|s| serde_json::from_str::<ClubLogCredentials>(&s).ok())
                .map(|c| (c.email, c.password, c.callsign, c.api_key))
                .unwrap_or_default();

        let (wavelog_base_url, wavelog_api_key, wavelog_station_id) =
            secrets::load_secret(WAVELOG_PLUGIN_ID)
                .and_then(|s| serde_json::from_str::<WavelogCredentials>(&s).ok())
                .map(|c| (c.base_url, c.api_key, c.station_profile_id))
                .unwrap_or_default();

        let qcs_creds = secrets::load_secret(QCS_PLUGIN_ID)
            .and_then(|s| serde_json::from_str::<QcsCredentials>(&s).ok());
        let qcs_api_base = qcs_creds
            .as_ref()
            .map(|c| c.api_base.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| QCS_DEFAULT_API_BASE.to_string());
        let qcs_pat_token = qcs_creds
            .as_ref()
            .map(|c| c.pat_token.clone())
            .unwrap_or_default();
        let qcs_station_id_text = qcs_creds
            .as_ref()
            .filter(|c| c.station_id > 0)
            .map(|c| c.station_id.to_string())
            .unwrap_or_default();
        let qcs_station_callsign = qcs_creds
            .as_ref()
            .and_then(|c| c.station_callsign.clone())
            .unwrap_or_default();

        let (webhook_url, webhook_token) = secrets::load_secret(WEBHOOK_PLUGIN_ID)
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .map(|v| {
                let u = v
                    .get("url")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let t = v
                    .get("bearer_token")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                (u, t)
            })
            .unwrap_or_default();

        let webdav_url = storage
            .get_setting("webdav.url")
            .ok()
            .flatten()
            .unwrap_or_default();
        let webdav_user = storage
            .get_setting("webdav.user")
            .ok()
            .flatten()
            .unwrap_or_default();
        let webdav_auto_backup = storage
            .get_setting("webdav.auto_backup")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false);
        let webdav_pass = secrets::load_secret(WEBDAV_SECRET_KEY).unwrap_or_default();

        let mut init_snap = AppSnapshot {
            storage_degraded,
            storage_error,
            ..Default::default()
        };
        if storage_degraded {
            init_snap.push_toast(
                "数据库打开失败：当前为临时内存模式，接收到的日志不会持久化，且已暂停推送",
                true,
            );
        }
        refresh_db_snapshot(&storage, &mut init_snap, "", 0);
        drop(storage);

        let mut external_modes = BTreeMap::new();
        for p in &saved_plugins {
            if !matches!(
                p.plugin_id.as_str(),
                QCS_PLUGIN_ID
                    | QRZ_PLUGIN_ID
                    | CLUBLOG_PLUGIN_ID
                    | WAVELOG_PLUGIN_ID
                    | WEBHOOK_PLUGIN_ID
            ) {
                external_modes.insert(
                    p.plugin_id.clone(),
                    SitePushMode::from_flags(p.enabled, p.auto_push),
                );
            }
        }

        let shared = Arc::new(Mutex::new(init_snap));
        let waker_slot = Arc::new(OnceLock::new());
        let tray = TrayController::try_new(logo.as_ref(), waker_slot.clone());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let known_secret_accounts: Vec<String> = vec![
            QCS_PLUGIN_ID.into(),
            QRZ_PLUGIN_ID.into(),
            CLUBLOG_PLUGIN_ID.into(),
            WAVELOG_PLUGIN_ID.into(),
            WEBHOOK_PLUGIN_ID.into(),
            WEBDAV_SECRET_KEY.into(),
        ];
        spawn_backend(
            shared.clone(),
            waker_slot.clone(),
            cmd_rx,
            known_secret_accounts,
        );

        Self {
            page: NavPage::Dashboard,
            dark_mode,
            font_preset,
            logo,
            tray,
            hide_requested: None,
            force_quit: false,
            waker_slot,
            shared,
            cmd_tx,
            last_toast_seq: 0,
            last_restored_seq: 0,
            qso_search_query: String::new(),
            global_auto_push,
            port_inputs,
            qcs_mode,
            qcs_api_base,
            qcs_pat_token,
            qcs_station_id_text,
            qcs_station_callsign,
            qrz_mode,
            qrz_api_key,
            clublog_mode,
            clublog_email,
            clublog_password,
            clublog_callsign,
            clublog_api_key,
            wavelog_mode,
            wavelog_base_url,
            wavelog_api_key,
            wavelog_station_id,
            webhook_mode,
            webhook_url,
            webhook_token,
            qcs_draft: None,
            qrz_draft: None,
            clublog_draft: None,
            wavelog_draft: None,
            webhook_draft: None,
            external_modes,
            editing_wasm_id: String::new(),
            editing_wasm_name: String::new(),
            editing_wasm_version: String::new(),
            editing_wasm_creds_json: String::new(),
            editing_wasm_mode: SitePushMode::Disabled,
            backup_passphrase: String::new(),
            webdav_url,
            webdav_user,
            webdav_pass,
            webdav_auto_backup,
            adif_path: "hamlogpost_export.adi".into(),
            pending_adif_overwrite: None,
            adif_date_from: String::new(),
            adif_date_to: String::new(),
            adif_source_app: String::new(),
            adif_contest_name: String::new(),
            adif_only_unsynced: false,
            adif_include_extra: true,
            adif_import_auto_enqueue: false,
        }
    }

    fn is_qcs_configured(&self) -> bool {
        !self.qcs_pat_token.trim().is_empty()
            && self.qcs_station_id_text.trim().parse::<i64>().unwrap_or(0) > 0
    }

    fn is_qrz_configured(&self) -> bool {
        !self.qrz_api_key.trim().is_empty()
    }

    fn is_clublog_configured(&self) -> bool {
        !self.clublog_email.trim().is_empty()
            && !self.clublog_password.trim().is_empty()
            && !self.clublog_callsign.trim().is_empty()
            && !self.clublog_api_key.trim().is_empty()
    }

    fn is_wavelog_configured(&self) -> bool {
        !self.wavelog_base_url.trim().is_empty()
            && !self.wavelog_api_key.trim().is_empty()
            && !self.wavelog_station_id.trim().is_empty()
    }

    fn is_webhook_configured(&self) -> bool {
        !self.webhook_url.trim().is_empty()
    }

    fn configured_site_count(&self) -> usize {
        usize::from(self.is_qcs_configured())
            + usize::from(self.is_qrz_configured())
            + usize::from(self.is_clublog_configured())
            + usize::from(self.is_wavelog_configured())
            + usize::from(self.is_webhook_configured())
    }

    fn send_qrz_update(&self) {
        let (enabled, auto_push) = self.qrz_mode.to_flags();
        let _ = self.cmd_tx.send(BackendCmd::UpdateQrzPlugin {
            enabled,
            auto_push,
            api_key: self.qrz_api_key.clone(),
        });
    }

    fn send_clublog_update(&self) {
        let (enabled, auto_push) = self.clublog_mode.to_flags();
        let _ = self.cmd_tx.send(BackendCmd::UpdateClubLogPlugin {
            enabled,
            auto_push,
            email: self.clublog_email.clone(),
            password: self.clublog_password.clone(),
            callsign: self.clublog_callsign.clone(),
            api_key: self.clublog_api_key.clone(),
        });
    }

    fn send_wavelog_update(&self) {
        let (enabled, auto_push) = self.wavelog_mode.to_flags();
        let _ = self.cmd_tx.send(BackendCmd::UpdateWavelogPlugin {
            enabled,
            auto_push,
            base_url: self.wavelog_base_url.clone(),
            api_key: self.wavelog_api_key.clone(),
            station_profile_id: self.wavelog_station_id.clone(),
        });
    }

    fn send_qcs_update(&self) {
        let station_id = self.qcs_station_id_text.trim().parse::<i64>().unwrap_or(0);
        let (enabled, auto_push) = self.qcs_mode.to_flags();
        let _ = self.cmd_tx.send(BackendCmd::UpdateQcsPlugin {
            enabled,
            auto_push,
            api_base: self.qcs_api_base.clone(),
            pat_token: self.qcs_pat_token.clone(),
            station_id,
            station_callsign: self.qcs_station_callsign.clone(),
        });
    }

    fn send_webhook_update(&self) {
        let (enabled, auto_push) = self.webhook_mode.to_flags();
        let _ = self.cmd_tx.send(BackendCmd::UpdateWebhookPlugin {
            enabled,
            auto_push,
            url: self.webhook_url.clone(),
            token: self.webhook_token.clone(),
        });
    }

    fn begin_qcs_dialog(&mut self) {
        self.qcs_draft = Some(QcsDraft {
            mode: self.qcs_mode,
            api_base: self.qcs_api_base.clone(),
            pat_token: self.qcs_pat_token.clone(),
            station_id_text: self.qcs_station_id_text.clone(),
            station_callsign: self.qcs_station_callsign.clone(),
        });
    }

    fn begin_qrz_dialog(&mut self) {
        self.qrz_draft = Some(QrzDraft {
            mode: self.qrz_mode,
            api_key: self.qrz_api_key.clone(),
        });
    }

    fn begin_clublog_dialog(&mut self) {
        self.clublog_draft = Some(ClubLogDraft {
            mode: self.clublog_mode,
            email: self.clublog_email.clone(),
            password: self.clublog_password.clone(),
            callsign: self.clublog_callsign.clone(),
            api_key: self.clublog_api_key.clone(),
        });
    }

    fn begin_wavelog_dialog(&mut self) {
        self.wavelog_draft = Some(WavelogDraft {
            mode: self.wavelog_mode,
            base_url: self.wavelog_base_url.clone(),
            api_key: self.wavelog_api_key.clone(),
            station_id: self.wavelog_station_id.clone(),
        });
    }

    fn begin_webhook_dialog(&mut self) {
        self.webhook_draft = Some(WebhookDraft {
            mode: self.webhook_mode,
            url: self.webhook_url.clone(),
            token: self.webhook_token.clone(),
        });
    }

    fn render_sidebar(&mut self, ui: &mut Ui<'_>, snap: &AppSnapshot) {
        let t = ui.theme();
        let pal = Palette::from_theme(t);
        let active_cnt = snap
            .listeners
            .iter()
            .filter(|l| matches!(l.state, ListenerState::Listening { .. }))
            .count();
        let receiving_any = snap
            .listeners
            .iter()
            .any(|l| matches!(l.activity, ReceiveActivityState::Receiving { .. }));
        let failed_cnt = snap.failed_outbox.len();
        let configured_sites = self.configured_site_count();

        ui.column().w(248).h_fill().p(18).gap(16).children(|ui| {
            // 品牌 Logo 区（单行精简，避免折行）
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                if let Some(bmp) = &self.logo {
                    ui.image(bmp).size(42, 42);
                }
                ui.column().gap(2).children(|ui| {
                    ui.text("HamLogPost").font_semibold().letter_spacing(0.6);
                    ui.text("日志驿站").text_sm().letter_spacing(1.2).muted();
                });
            });

            // 轻巧电台 RF 频谱信号条
            draw_rf_spectrum_bar(ui, pal, receiving_any, snap.total_qso_count);

            ui.container(Style::default().w_fill().h(1).bg(t.border));

            // 导航菜单
            ui.column().w_fill().gap(6).children(|ui| {
                let dash_label = if failed_cnt > 0 {
                    format!("电台总览 (!{failed_cnt})")
                } else {
                    "电台总览".to_string()
                };
                ui.sidebar_item(&mut self.page, NavPage::Dashboard, dash_label)
                    .icon(IconName::List);
                ui.sidebar_item(
                    &mut self.page,
                    NavPage::Listeners,
                    format_args!("监听端口 ({active_cnt}/3)"),
                )
                .icon(IconName::Wifi);
                ui.sidebar_item(
                    &mut self.page,
                    NavPage::Plugins,
                    format_args!("站点插件 ({configured_sites}/5)"),
                )
                .icon(IconName::Globe);
                ui.sidebar_item(&mut self.page, NavPage::Backup, "导出与备份")
                    .icon(IconName::Cloud);
            });

            ui.spacer();

            if snap.storage_degraded {
                ui.container(
                    Style::column()
                        .w_fill()
                        .p(10)
                        .rounded(t.radius)
                        .bg(pal.red.alpha(0.12))
                        .border(1, pal.red.alpha(0.65)),
                )
                .children(|ui| {
                    ui.text("存储异常 · 已暂停写入与推送")
                        .text_sm()
                        .font_semibold()
                        .text_color(pal.red);
                });
            }

            // 左下角紧凑并排一行：字号切换 + 深浅模式切换（操作反馈走 Toast）
            ui.container(Style::default().w_fill().h(1).bg(t.border));
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .button(self.font_preset.short_label())
                    .outline()
                    .small()
                    .w_fill()
                    .tooltip("点击循环切换字体大小（标准 / 舒适大字 / 特大护眼）")
                    .clicked()
                {
                    self.font_preset = self.font_preset.next();
                    let (light, dark) = build_themes(self.font_preset);
                    ui.set_themes(light, dark);
                    let _ = self
                        .cmd_tx
                        .send(BackendCmd::SetFontPreset(self.font_preset));
                }

                let theme_btn = if self.dark_mode {
                    ui.button("浅色")
                        .icon(IconName::Sun)
                        .icon_only()
                        .outline()
                        .small()
                        .tooltip("切换到浅色主题")
                } else {
                    ui.button("暗黑")
                        .icon(IconName::Moon)
                        .icon_only()
                        .outline()
                        .small()
                        .tooltip("切换到电台暗黑主题")
                };
                if theme_btn.clicked() {
                    self.dark_mode = !self.dark_mode;
                    ui.set_appearance(if self.dark_mode {
                        Appearance::Dark
                    } else {
                        Appearance::Light
                    });
                    let _ = self.cmd_tx.send(BackendCmd::SetDarkMode(self.dark_mode));
                }
            });
        });
    }

    /// 首页实时状态栏：RX 监听软件绿/青/黄/红状态灯 + 仅显示已配置站点的 TX 状态
    fn render_home_status_bar(&mut self, ui: &mut Ui<'_>, snap: &AppSnapshot) {
        let t = ui.theme();
        let pal = Palette::from_theme(t);
        let qcs_configured = self.is_qcs_configured();
        let qrz_configured = self.is_qrz_configured();
        let clublog_configured = self.is_clublog_configured();
        let wavelog_configured = self.is_wavelog_configured();
        let webhook_configured = self.is_webhook_configured();
        let any_site_configured = qcs_configured
            || qrz_configured
            || clublog_configured
            || wavelog_configured
            || webhook_configured;
        let now = now_ms();

        let bar_style = Style::column()
            .w_fill()
            .p(16)
            .gap(12)
            .rounded(t.radius)
            .bg(t.surface)
            .border(1, pal.cyan.alpha(0.28));

        ui.container(bar_style).children(|ui| {
            // 第一行：监听软件实时状态
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.flow().gap(10).items_center().children(|ui| {
                        ui.text("RX 监听状态")
                            .text_sm()
                            .mono()
                            .font_semibold()
                            .letter_spacing(0.8)
                            .text_color(pal.cyan);
                        for item in &self.port_inputs {
                            let status = snap.listeners.iter().find(|l| l.listener_id == item.id);
                            let (led_color, state_txt, pulse) = match status {
                                Some(s) => match (&s.state, &s.activity) {
                                    (
                                        ListenerState::Listening { .. },
                                        ReceiveActivityState::Receiving { last_packet_at_ms },
                                    ) => {
                                        let recent =
                                            now.saturating_sub(*last_packet_at_ms) < 15_000;
                                        (
                                            pal.green,
                                            if recent {
                                                "刚收到数据"
                                            } else {
                                                "接收正常"
                                            },
                                            recent,
                                        )
                                    }
                                    (
                                        ListenerState::Listening { .. },
                                        ReceiveActivityState::WaitingForData,
                                    ) => (pal.cyan, "监听中", false),
                                    (
                                        ListenerState::Listening { .. },
                                        ReceiveActivityState::DecodeWarning { .. },
                                    ) => (pal.amber, "格式异常", false),
                                    (ListenerState::PortInUse { .. }, _) => {
                                        (pal.red, "端口被占用", false)
                                    }
                                    (ListenerState::BindFailed { .. }, _) => {
                                        (pal.red, "绑定失败", false)
                                    }
                                    (ListenerState::Stopped, _) => (pal.slate, "未启用", false),
                                },
                                None => (pal.red, "未启动", false),
                            };
                            status_pill(
                                ui,
                                pal,
                                led_color,
                                &format!("{} :{}", item.short_name, item.port_text),
                                state_txt,
                                pulse,
                            );
                        }
                    });

                    if ui.button("端口设置").ghost().small().clicked() {
                        self.page = NavPage::Listeners;
                    }
                });

            ui.container(Style::default().w_fill().h(1).bg(t.border));

            // 第二行：仅显示已配置的站点状态
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.flow().gap(10).items_center().children(|ui| {
                        ui.text("TX 站点状态")
                            .text_sm()
                            .mono()
                            .font_semibold()
                            .letter_spacing(0.8)
                            .text_color(pal.amber);

                        if !any_site_configured {
                            ui.text("暂未连接日志网站（当前仅本地保存）")
                                .text_sm()
                                .letter_spacing(0.4)
                                .muted();
                        } else {
                            if qcs_configured {
                                let qcs_err = snap
                                    .failed_outbox
                                    .iter()
                                    .any(|f| f.plugin_id == QCS_PLUGIN_ID);
                                let (led, txt) = site_mode_led(
                                    pal,
                                    self.qcs_mode,
                                    self.global_auto_push,
                                    qcs_err,
                                );
                                let name = if self.qcs_station_callsign.trim().is_empty() {
                                    "QCS".to_string()
                                } else {
                                    format!("QCS · {}", self.qcs_station_callsign.trim())
                                };
                                status_pill(ui, pal, led, &name, txt, false);
                            }

                            if qrz_configured {
                                let err = snap
                                    .failed_outbox
                                    .iter()
                                    .any(|f| f.plugin_id == QRZ_PLUGIN_ID);
                                let (led, txt) =
                                    site_mode_led(pal, self.qrz_mode, self.global_auto_push, err);
                                status_pill(ui, pal, led, "QRZ Logbook", txt, false);
                            }

                            if clublog_configured {
                                let err = snap
                                    .failed_outbox
                                    .iter()
                                    .any(|f| f.plugin_id == CLUBLOG_PLUGIN_ID);
                                let (led, txt) = site_mode_led(
                                    pal,
                                    self.clublog_mode,
                                    self.global_auto_push,
                                    err,
                                );
                                status_pill(ui, pal, led, "Club Log", txt, false);
                            }

                            if wavelog_configured {
                                let err = snap
                                    .failed_outbox
                                    .iter()
                                    .any(|f| f.plugin_id == WAVELOG_PLUGIN_ID);
                                let (led, txt) = site_mode_led(
                                    pal,
                                    self.wavelog_mode,
                                    self.global_auto_push,
                                    err,
                                );
                                status_pill(ui, pal, led, "Wavelog", txt, false);
                            }

                            if webhook_configured {
                                let wh_err = snap
                                    .failed_outbox
                                    .iter()
                                    .any(|f| f.plugin_id == WEBHOOK_PLUGIN_ID);
                                let (led, txt) = site_mode_led(
                                    pal,
                                    self.webhook_mode,
                                    self.global_auto_push,
                                    wh_err,
                                );
                                status_pill(ui, pal, led, "自定义 Webhook", txt, false);
                            }
                        }
                    });

                    if ui.button("管理站点").ghost().small().clicked() {
                        self.page = NavPage::Plugins;
                    }
                });
        });
    }

    fn render_dashboard(&mut self, ui: &mut Ui<'_>, snap: &AppSnapshot) {
        let t = ui.theme();
        let pal = Palette::from_theme(t);
        let total_rx_pkts: u64 = snap.listeners.iter().map(|l| l.total_packets).sum();
        let active_listeners_cnt = snap
            .listeners
            .iter()
            .filter(|l| matches!(l.state, ListenerState::Listening { .. }))
            .count();
        let has_any_site = self.configured_site_count() > 0;

        ui.column().w_fill().gap(18).children(|ui| {
            // 顶部标题 + 实时 UTC 时钟 + 主副操作按钮
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(4).children(|ui| {
                        ui.row().gap(12).items_center().children(|ui| {
                            ui.heading("电台实时日志总览").letter_spacing(0.8);
                            utc_clock_badge(ui, pal);
                        });
                        ui.text("自动接收 N1MM / JTDX 通联记录，本地留存并同步到日志网站")
                            .text_sm()
                            .letter_spacing(0.45)
                            .muted();
                    });

                    ui.row().gap(8).items_center().children(|ui| {
                        if ui
                            .button("导出 ADIF")
                            .outline()
                            .icon(IconName::Download)
                            .clicked()
                        {
                            self.request_adif_export(ui, AdifExportOptions {
                                include_extra_fields: self.adif_include_extra,
                                ..Default::default()
                            });
                        }

                        // 未配置站点时弱化“立即手动推送”按钮，点击引导去配置站点
                        let push_btn = if has_any_site {
                            ui.button("立即手动推送").primary().icon(IconName::Send)
                        } else {
                            ui.button("立即手动推送")
                                .outline()
                                .icon(IconName::Send)
                                .tooltip("请先连接至少一个日志网站")
                        };
                        if push_btn.clicked() {
                            if has_any_site {
                                let _ = self.cmd_tx.send(BackendCmd::ManualPushPlugin(None));
                            } else {
                                self.page = NavPage::Plugins;
                                ui.toast("请先配置并启用一个日志网站").primary();
                            }
                        }
                    });
                });

            // 首页实时状态栏（RX 监听灯 + 仅已配置站点 TX 灯）
            self.render_home_status_bar(ui, snap);

            // 3 个去术语化的中文 KPI 仪表卡
            ui.row().w_fill().gap(12).children(|ui| {
                kpi_card(
                    ui,
                    "本地通联数",
                    &snap.total_qso_count.to_string(),
                    "本地已保存的通联记录",
                    pal.cyan,
                );
                kpi_card(
                    ui,
                    "已推送站点",
                    &snap.total_synced_count.to_string(),
                    "已成功同步到网站",
                    pal.green,
                );
                kpi_card(
                    ui,
                    "收到数据包",
                    &total_rx_pkts.to_string(),
                    "收到的全部 UDP 包（含心跳状态）",
                    pal.amber,
                );
            });

            // 推送失败提醒队列（有异常时显示）
            if !snap.failed_outbox.is_empty() {
                let err_box = Style::column()
                    .w_fill()
                    .p(16)
                    .gap(10)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(1, pal.red.alpha(0.5));
                ui.container(err_box).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, pal.red, 9.0, false);
                                ui.text(format_args!(
                                    "有 {} 条通联推送失败，等待重推",
                                    snap.failed_outbox.len()
                                ))
                                .font_medium()
                                .text_color(pal.red);
                            });
                            if ui.button("全部立即重推").outline().small().clicked() {
                                let _ = self.cmd_tx.send(BackendCmd::RetryAllFailed);
                            }
                        });
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                    for item in snap.failed_outbox.iter().take(8) {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(3)
                            .children(|ui| {
                                ui.row().gap(10).items_center().children(|ui| {
                                    ui.badge(friendly_plugin_name(&item.plugin_id));
                                    ui.text(&item.callsign)
                                        .font_semibold()
                                        .mono()
                                        .letter_spacing(1.0)
                                        .text_color(pal.amber);
                                    ui.text(format_args!("{}/{}", item.band, item.mode))
                                        .text_sm()
                                        .mono()
                                        .muted();
                                    ui.text(format_args!(
                                        "已尝试 {} 次 · {}",
                                        item.attempts, item.last_error
                                    ))
                                    .text_sm()
                                    .text_color(pal.red);
                                });
                                if ui.button("重推").outline().small().clicked() {
                                    let _ = self
                                        .cmd_tx
                                        .send(BackendCmd::RetryOutboxItem(item.outbox_id));
                                }
                            });
                    }
                });
            }

            // 全局推送开关 + 波段分布
            ui.card().w_fill().p(16).gap(12).children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        ui.column().gap(3).children(|ui| {
                            ui.text("自动推送总开关").font_medium().letter_spacing(0.5);
                            ui.text("关闭后只存本地日志，比赛结束后再一键手动补推")
                                .text_sm()
                                .letter_spacing(0.4)
                                .muted();
                        });
                        let prev = self.global_auto_push;
                        ui.switch(&mut self.global_auto_push, "");
                        if self.global_auto_push != prev {
                            let _ = self
                                .cmd_tx
                                .send(BackendCmd::SetGlobalAutoPush(self.global_auto_push));
                        }
                    });

                if !snap.band_mode_stats.is_empty() {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.flow().gap(8).items_center().children(|ui| {
                                ui.text("波段 / 模式统计").text_sm().muted();
                                for st in snap.band_mode_stats.iter().take(6) {
                                    ui.badge(format_args!("{} {} · {}", st.band, st.mode, st.count));
                                }
                            });
                            if ui.button("刷新统计").ghost().small().clicked() {
                                let _ = self.cmd_tx.send(BackendCmd::RebuildStats);
                            }
                        });
                }
            });

            // 实时通联日志流（支持全库搜索 + 分页翻页 + 单条详情弹窗）
            ui.card().w_fill().p(18).gap(12).children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(12)
                    .children(|ui| {
                        ui.text("通联日志记录").font_medium().letter_spacing(0.5);
                        if snap.total_qso_count > 0 {
                            ui.row().gap(8).items_center().children(|ui| {
                                if ui
                                    .text_input(&mut self.qso_search_query)
                                    .placeholder("全库搜索呼号 / 波段 / 模式 / 比赛...")
                                    .w(280)
                                    .changed()
                                {
                                    let _ = self.cmd_tx.send(BackendCmd::QueryQsos {
                                        query: self.qso_search_query.clone(),
                                        page: 0,
                                    });
                                }
                                if !self.qso_search_query.is_empty()
                                    && ui.button("清空").ghost().small().clicked()
                                {
                                    self.qso_search_query.clear();
                                    let _ = self.cmd_tx.send(BackendCmd::QueryQsos {
                                        query: String::new(),
                                        page: 0,
                                    });
                                }
                            });
                        } else {
                            ui.text("UTC 时间 · 呼号 · 波段 · 模式 · 来源")
                                .text_sm()
                                .letter_spacing(0.5)
                                .muted();
                        }
                    });
                ui.container(Style::default().w_fill().h(1).bg(t.border));

                if snap.total_qso_count == 0 && !has_any_site {
                    // 空状态“两步上手”引导卡片
                    ui.column().w_fill().py(10).gap(14).children(|ui| {
                        ui.text("欢迎使用日志驿站，只需两步即可开始自动同步：")
                            .font_medium()
                            .letter_spacing(0.5);

                        ui.row().w_fill().gap(14).children(|ui| {
                            let step_style = Style::column()
                                .w_fill()
                                .p(16)
                                .gap(10)
                                .rounded(t.radius)
                                .bg(t.muted)
                                .border(1, t.border);

                            ui.container(step_style).children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.badge("第 1 步");
                                    ui.text(format_args!(
                                        "确认监听端口（已开启 {} 个）",
                                        active_listeners_cnt
                                    ))
                                    .font_medium();
                                });
                                ui.text("在 N1MM+ 或 JTDX 中开启 UDP 广播，指向本机 127.0.0.1 对应端口。")
                                    .text_sm()
                                    .letter_spacing(0.4)
                                    .muted();
                                if ui
                                    .button("查看 N1MM / JTDX 配置说明")
                                    .outline()
                                    .small()
                                    .clicked()
                                {
                                    for item in &mut self.port_inputs {
                                        item.guide_open = true;
                                    }
                                    self.page = NavPage::Listeners;
                                }
                            });

                            ui.container(step_style).children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.badge("第 2 步");
                                    ui.text("连接一个日志网站").font_medium();
                                });
                                ui.text("配置 QCS 个人令牌、QRZ / Club Log 或自定义 Webhook，即可自动上传。")
                                    .text_sm()
                                    .letter_spacing(0.4)
                                    .muted();
                                if ui.button("去配置站点").primary().small().clicked() {
                                    self.page = NavPage::Plugins;
                                }
                            });
                        });
                    });
                } else if snap.total_qso_count == 0 {
                    ui.column().w_fill().py(28).items_center().gap(6).children(|ui| {
                        ui.text("正在等待电台通联记录...").font_medium();
                        ui.text("当 N1MM+ 或 JTDX 完成一次通联后，记录会立即出现在这里")
                            .text_sm()
                            .letter_spacing(0.4)
                            .muted();
                    });
                } else if snap.recent_qsos.is_empty() {
                    ui.column().w_fill().py(20).items_center().children(|ui| {
                        ui.text("没有找到匹配的通联记录").text_sm().muted();
                    });
                } else {
                    for (idx, q) in snap.recent_qsos.iter().enumerate() {
                        if idx > 0 {
                            ui.container(
                                Style::default().w_fill().h(1).bg(t.border.alpha(0.45)),
                            );
                        }
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(7)
                            .children(|ui| {
                                ui.row().gap(16).items_center().children(|ui| {
                                    ui.text(&q.utc)
                                        .text_sm()
                                        .mono()
                                        .letter_spacing(0.7)
                                        .tabular_nums(true)
                                        .muted();
                                    ui.text(&q.callsign)
                                        .font_semibold()
                                        .mono()
                                        .letter_spacing(1.1)
                                        .text_color(pal.amber);
                                    ui.badge(&q.band);
                                    ui.badge(&q.mode);
                                });
                                ui.row().gap(10).items_center().children(|ui| {
                                    if q.failed_sites > 0 {
                                        ui.text(format_args!("{} 站失败", q.failed_sites))
                                            .text_sm()
                                            .text_color(pal.red);
                                    } else if q.synced_sites > 0 {
                                        ui.text(format_args!("已推 {} 站", q.synced_sites))
                                            .text_sm()
                                            .text_color(pal.green);
                                    }
                                    ui.text(&q.source_app)
                                        .text_sm()
                                        .mono()
                                        .letter_spacing(0.5)
                                        .muted();
                                    if ui.button("详情").ghost().small().clicked() {
                                        let _ = self.cmd_tx.send(BackendCmd::LoadQsoDetail(q.id));
                                        ui.open_dialog(DLG_QSO_DETAIL);
                                    }
                                });
                            });
                    }

                    // 全库分页栏（多于一页或搜索命中时展示）
                    let total_pages = snap.qso_page_total.div_ceil(QSO_PAGE_SIZE).max(1);
                    if snap.qso_page_total > QSO_PAGE_SIZE || !self.qso_search_query.trim().is_empty()
                    {
                        ui.container(Style::default().w_fill().h(1).bg(t.border));
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .pt(4)
                            .children(|ui| {
                                ui.text(format_args!(
                                    "共 {} 条匹配 · 第 {} / {} 页",
                                    snap.qso_page_total,
                                    snap.qso_page + 1,
                                    total_pages
                                ))
                                .text_sm()
                                .tabular_nums(true)
                                .muted();
                                ui.row().gap(8).children(|ui| {
                                    if ui
                                        .button("上一页")
                                        .outline()
                                        .small()
                                        .disabled(snap.qso_page == 0)
                                        .clicked()
                                    {
                                        let _ = self.cmd_tx.send(BackendCmd::QueryQsos {
                                            query: self.qso_search_query.clone(),
                                            page: snap.qso_page.saturating_sub(1),
                                        });
                                    }
                                    if ui
                                        .button("下一页")
                                        .outline()
                                        .small()
                                        .disabled(snap.qso_page + 1 >= total_pages)
                                        .clicked()
                                    {
                                        let _ = self.cmd_tx.send(BackendCmd::QueryQsos {
                                            query: self.qso_search_query.clone(),
                                            page: snap.qso_page + 1,
                                        });
                                    }
                                });
                            });
                    }
                }
            });
        });

        // 单条通联详情 & 各站点推送状态弹窗
        ui.dialog(DLG_QSO_DETAIL)
            .title("通联记录详情与站点推送状态")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    if let Some(d) = &snap.selected_qso_detail {
                        ui.row().gap(12).items_center().children(|ui| {
                            ui.heading(&d.callsign)
                                .mono()
                                .letter_spacing(1.2)
                                .text_color(pal.amber);
                            ui.badge(&d.band);
                            ui.badge(&d.mode);
                            if let Some(sub) = &d.submode {
                                ui.badge(sub);
                            }
                        });

                        let freq_str = d
                            .freq_mhz
                            .map(|f| format!("{f:.6} MHz"))
                            .unwrap_or_else(|| "-".into());
                        let rst_str = format!(
                            "发出 {} / 收到 {}",
                            d.rst_sent.as_deref().unwrap_or("-"),
                            d.rst_rcvd.as_deref().unwrap_or("-")
                        );
                        ui.text(format_args!(
                            "UTC 时间：{} {}   ·   频率：{freq_str}",
                            d.qso_date_utc, d.time_on_utc
                        ))
                        .text_sm()
                        .mono()
                        .tabular_nums(true);
                        ui.text(format_args!(
                            "信号报告：{rst_str}   ·   对方网格：{}",
                            d.gridsquare.as_deref().unwrap_or("-")
                        ))
                        .text_sm()
                        .muted();
                        ui.text(format_args!(
                            "本台呼号：{}   ·   来源：{}   ·   修订版本 v{}",
                            d.station_callsign.as_deref().unwrap_or("-"),
                            d.source_app,
                            d.revision
                        ))
                        .text_sm()
                        .muted();
                        if let Some(contest) = &d.contest_name {
                            ui.text(format_args!("比赛名称：{contest}"))
                                .text_sm()
                                .muted();
                        }
                        if let Some(comment) = &d.comment {
                            ui.text(format_args!("备注：{comment}")).text_sm().muted();
                        }

                        ui.container(Style::default().w_fill().h(1).bg(t.border));
                        ui.text("各站点推送状态").font_medium();

                        if d.site_statuses.is_empty() {
                            ui.text("该条通联尚未加入任何站点推送队列（仅保存在本地）")
                                .text_sm()
                                .muted();
                        } else {
                            for st in &d.site_statuses {
                                let (led, label) = match st.status.as_str() {
                                    "synced" => (pal.green, "推送成功"),
                                    "unsynced" => (pal.slate, "当前版本未推送"),
                                    "pending" | "inflight" => (pal.cyan, "排队推送中"),
                                    "retry" => (pal.amber, "等待重试"),
                                    "dead_letter" => (pal.red, "推送失败"),
                                    _ => (pal.slate, st.status.as_str()),
                                };
                                ui.row()
                                    .w_fill()
                                    .justify_between()
                                    .items_center()
                                    .py(3)
                                    .children(|ui| {
                                        ui.column().gap(2).children(|ui| {
                                            ui.row().gap(8).items_center().children(|ui| {
                                                draw_led(ui, led, 8.0, false);
                                                ui.text(friendly_plugin_name(&st.plugin_id))
                                                    .font_medium();
                                                ui.text(label).text_sm().text_color(led);
                                                if let Some(rref) = &st.remote_ref_id {
                                                    ui.text(format_args!("#{rref}"))
                                                        .text_sm()
                                                        .mono()
                                                        .muted();
                                                }
                                            });
                                            if let Some(err) =
                                                st.last_error.as_deref().filter(|s| !s.is_empty())
                                            {
                                                ui.text(format_args!(
                                                    "尝试 {} 次 · {err}",
                                                    st.attempts
                                                ))
                                                .text_sm()
                                                .text_color(pal.red);
                                            }
                                        });
                                        if matches!(st.status.as_str(), "retry" | "dead_letter")
                                            && ui.button("重推").outline().small().clicked()
                                        {
                                            let _ = self
                                                .cmd_tx
                                                .send(BackendCmd::RetryOutboxItem(st.outbox_id));
                                            let _ =
                                                self.cmd_tx.send(BackendCmd::LoadQsoDetail(d.id));
                                        }
                                    });
                            }
                        }
                    } else {
                        ui.text("正在加载通联详情...").text_sm().muted();
                    }

                    ui.row().w_fill().justify_end().children(|ui| {
                        if ui.button("关闭").outline().small().clicked() {
                            ui.close_dialog(DLG_QSO_DETAIL);
                        }
                    });
                });
            });
    }

    fn render_listeners(&mut self, ui: &mut Ui<'_>, snap: &AppSnapshot) {
        let t = ui.theme();
        let pal = Palette::from_theme(t);
        ui.column().w_fill().gap(16).children(|ui| {
            ui.column().gap(4).children(|ui| {
                ui.heading("本机 UDP 监听端口").letter_spacing(0.8);
                ui.text("仅监听本机 127.0.0.1，修改端口后不断流平滑切换；点开每张卡片可查看对应软件的设置步骤")
                    .text_sm()
                    .letter_spacing(0.45)
                    .muted();
            });

            for item in &mut self.port_inputs {
                let status = snap.listeners.iter().find(|l| l.listener_id == item.id);
                let is_conflict = matches!(
                    status.map(|s| &s.state),
                    Some(ListenerState::PortInUse { .. } | ListenerState::BindFailed { .. })
                );

                let (badge_text, badge_color, stats_text, conflict_hint) = match status {
                    Some(s) => {
                        let (label, color, hint) = match (&s.state, &s.activity) {
                            (ListenerState::PortInUse { .. }, _) => {
                                let suggest = item.default_port.saturating_add(1);
                                (
                                    "端口被占用",
                                    pal.red,
                                    Some(format!(
                                        "当前端口已被其他软件占用，建议改为 {suggest} 后点击应用（旧通道已保留）"
                                    )),
                                )
                            }
                            (ListenerState::BindFailed { reason, .. }, _) => (
                                "绑定失败",
                                pal.red,
                                Some(format!("绑定失败：{reason}，请更换其他空闲端口")),
                            ),
                            (ListenerState::Stopped, _) => ("已停止", pal.slate, None),
                            (
                                ListenerState::Listening { .. },
                                ReceiveActivityState::WaitingForData,
                            ) => ("监听中 · 等待数据", pal.cyan, None),
                            (
                                ListenerState::Listening { .. },
                                ReceiveActivityState::Receiving { .. },
                            ) => ("接收正常", pal.green, None),
                            (
                                ListenerState::Listening { .. },
                                ReceiveActivityState::DecodeWarning { .. },
                            ) => (
                                "格式不匹配",
                                pal.amber,
                                Some("收到数据但无法识别，请确认来源软件的端口与协议未配反".into()),
                            ),
                        };
                        let stats = format!(
                            "共收包 {}   ·   通联记录 {}   ·   心跳状态 {}   ·   无法识别 {}",
                            s.total_packets, s.qso_packets, s.telemetry_packets, s.decode_errors
                        );
                        (label, color, stats, hint)
                    }
                    None => ("启动中", pal.slate, "正在打开本机端口...".into(), None),
                };

                let is_custom = item.port_text.trim().parse::<u16>().ok() != Some(item.default_port);

                let card_style = Style::column()
                    .w_fill()
                    .p(18)
                    .gap(12)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(
                        1,
                        if is_conflict {
                            pal.red.alpha(0.75)
                        } else {
                            t.border
                        },
                    );

                ui.container(card_style).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(10).items_center().children(|ui| {
                                draw_led(ui, badge_color, 10.0, false);
                                ui.text(&item.display_name)
                                    .font_semibold()
                                    .letter_spacing(0.5);
                                if is_custom {
                                    ui.badge("已自定义");
                                }
                            });
                            ui.text(badge_text)
                                .text_sm()
                                .font_medium()
                                .text_color(badge_color);
                        });

                    if let Some(hint) = conflict_hint {
                        ui.text(hint)
                            .text_sm()
                            .letter_spacing(0.4)
                            .text_color(pal.amber);
                    }

                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.text("127.0.0.1 :")
                            .text_sm()
                            .mono()
                            .tabular_nums(true)
                            .muted();
                        ui.text_input(&mut item.port_text)
                            .placeholder("端口")
                            .w(116);
                        if ui.button("应用").primary().small().clicked() {
                            if let Ok(port) = item.port_text.trim().parse::<u16>() {
                                let _ = self.cmd_tx.send(BackendCmd::ReloadPort {
                                    listener_id: item.id.clone(),
                                    port,
                                });
                            } else {
                                ui.toast("请输入 1 ~ 65535 之间的有效端口号").danger();
                            }
                        }
                        if ui
                            .button("恢复默认")
                            .ghost()
                            .small()
                            .disabled(!is_custom)
                            .clicked()
                        {
                            item.port_text = item.default_port.to_string();
                            let _ = self.cmd_tx.send(BackendCmd::ReloadPort {
                                listener_id: item.id.clone(),
                                port: item.default_port,
                            });
                        }
                        ui.text("不断流切换").text_sm().muted();
                    });

                    ui.text(stats_text)
                        .text_sm()
                        .mono()
                        .tabular_nums(true)
                        .muted();

                    ui.collapsible("如何配置软件？")
                        .open(&mut item.guide_open)
                        .children(|ui| {
                            ui.text(item.setup_guide)
                                .text_sm()
                                .letter_spacing(0.45)
                                .line_height(24.0)
                                .muted();
                        });
                });
            }
        });
    }

    /// 站点插件页：清爽站点卡片（未配置前隐藏开关，已配置后统一用三段式选择器）+ 弹窗配置
    fn render_plugins(&mut self, ui: &mut Ui<'_>, snap: &AppSnapshot) {
        let t = ui.theme();
        let pal = Palette::from_theme(t);
        let qcs_configured = self.is_qcs_configured();
        let qrz_configured = self.is_qrz_configured();
        let clublog_configured = self.is_clublog_configured();
        let wavelog_configured = self.is_wavelog_configured();
        let webhook_configured = self.is_webhook_configured();
        let any_site_configured = qcs_configured
            || qrz_configured
            || clublog_configured
            || wavelog_configured
            || webhook_configured;
        let now = now_ms();

        let qcs_summary = snap
            .plugin_summaries
            .iter()
            .find(|s| s.plugin_id == QCS_PLUGIN_ID);
        let qrz_summary = snap
            .plugin_summaries
            .iter()
            .find(|s| s.plugin_id == QRZ_PLUGIN_ID);
        let clublog_summary = snap
            .plugin_summaries
            .iter()
            .find(|s| s.plugin_id == CLUBLOG_PLUGIN_ID);
        let wavelog_summary = snap
            .plugin_summaries
            .iter()
            .find(|s| s.plugin_id == WAVELOG_PLUGIN_ID);
        let wh_summary = snap
            .plugin_summaries
            .iter()
            .find(|s| s.plugin_id == WEBHOOK_PLUGIN_ID);
        let _ = any_site_configured;

        ui.column().w_fill().gap(18).children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(4).children(|ui| {
                        ui.heading("日志站点插件").letter_spacing(0.8);
                        ui.text("内置常用站点，并支持将第三方 .wasm 插件放入 plugins/ 目录安全沙箱运行")
                            .text_sm()
                            .letter_spacing(0.45)
                            .muted();
                    });
                    if ui
                        .button("扫描 plugins/ 目录")
                        .outline()
                        .small()
                        .icon(IconName::Refresh)
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(BackendCmd::RescanWasmPlugins);
                    }
                });

            // 若导入配置后本地缺少外部 .wasm 文件，展示 MissingBinary 提醒卡片
            if !snap.missing_binaries.is_empty() {
                let warn_style = Style::column()
                    .w_fill()
                    .p(16)
                    .gap(8)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(1, pal.amber.alpha(0.65));
                ui.container(warn_style).children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        draw_led(ui, pal.amber, 9.0, false);
                        ui.text(format_args!(
                            "以下 {} 个已配置插件缺少本地 .wasm 文件（已保留配置与凭据）",
                            snap.missing_binaries.len()
                        ))
                        .font_medium()
                        .text_color(pal.amber);
                    });
                    ui.flow().gap(8).children(|ui| {
                        for id in &snap.missing_binaries {
                            ui.badge(format_args!("{id} · 缺失文件"));
                        }
                    });
                    ui.text("请将对应的 .wasm 文件放入程序同级 plugins/ 目录后，点击右上角“扫描 plugins/ 目录”。")
                        .text_sm()
                        .muted();
                });
            }

            // 站点卡片双列网格
            ui.row().w_fill().gap(16).items_start().children(|ui| {
                // 卡片 1：QCS（QSL 认证系统）
                let qcs_err = qcs_summary.map(|s| s.failed_count > 0).unwrap_or(false);
                let (qcs_led, qcs_status_text) = if !qcs_configured {
                    (pal.slate, "未配置")
                } else {
                    site_mode_led(pal, self.qcs_mode, self.global_auto_push, qcs_err)
                };

                let qcs_card_style = Style::column()
                    .w_fill()
                    .p(20)
                    .gap(14)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(
                        1,
                        if qcs_configured && self.qcs_mode != SitePushMode::Disabled {
                            pal.cyan.alpha(0.55)
                        } else {
                            t.border
                        },
                    );

                ui.container(qcs_card_style).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, qcs_led, 10.0, false);
                                ui.text("QCS · QSL 认证系统")
                                    .font_semibold()
                                    .letter_spacing(0.5);
                            });
                            ui.text(qcs_status_text)
                                .text_sm()
                                .font_medium()
                                .text_color(qcs_led);
                        });

                    ui.text("自动同步通联日志到 QCS 平台，支持拉取已审核台站与重复保护。")
                        .text_sm()
                        .letter_spacing(0.4)
                        .line_height(24.0)
                        .muted();

                    if qcs_configured {
                        let sid = self.qcs_station_id_text.trim();
                        let call = if self.qcs_station_callsign.trim().is_empty() {
                            "-".to_string()
                        } else {
                            self.qcs_station_callsign.trim().to_string()
                        };
                        ui.text(format_args!("绑定台站：#{sid}  ·  本台呼号 {call}"))
                            .text_sm()
                            .mono()
                            .letter_spacing(0.5)
                            .tabular_nums(true)
                            .muted();
                        ui.text(format_sync_summary(qcs_summary, now))
                            .text_sm()
                            .letter_spacing(0.4)
                            .muted();
                    } else {
                        ui.text("填写个人访问令牌并选择台站后即可启用同步。")
                            .text_sm()
                            .muted();
                    }

                    ui.container(Style::default().w_fill().h(1).bg(t.border));

                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(10)
                        .children(|ui| {
                            if qcs_configured {
                                let prev = self.qcs_mode;
                                ui.segmented(&mut self.qcs_mode).small().children(|g| {
                                    g.item(SitePushMode::Disabled, "停用");
                                    g.item(SitePushMode::ManualOnly, "仅手动");
                                    g.item(SitePushMode::Auto, "自动推送");
                                });
                                if self.qcs_mode != prev {
                                    self.send_qcs_update();
                                }
                                if ui
                                    .button("配置")
                                    .outline()
                                    .small()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_qcs_dialog();
                                    ui.open_dialog(DLG_QCS);
                                }
                            } else {
                                ui.spacer();
                                if ui
                                    .button("配置站点")
                                    .primary()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_qcs_dialog();
                                    ui.open_dialog(DLG_QCS);
                                }
                            }
                        });
                });

                // 卡片 2：通用 HTTP Webhook
                let wh_err = wh_summary.map(|s| s.failed_count > 0).unwrap_or(false);
                let (wh_led, wh_status_text) = if !webhook_configured {
                    (pal.slate, "未配置")
                } else {
                    site_mode_led(pal, self.webhook_mode, self.global_auto_push, wh_err)
                };

                let wh_card_style = Style::column()
                    .w_fill()
                    .p(20)
                    .gap(14)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(
                        1,
                        if webhook_configured && self.webhook_mode != SitePushMode::Disabled {
                            pal.cyan.alpha(0.55)
                        } else {
                            t.border
                        },
                    );

                ui.container(wh_card_style).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, wh_led, 10.0, false);
                                ui.text("自定义 HTTP Webhook")
                                    .font_semibold()
                                    .letter_spacing(0.5);
                            });
                            ui.text(wh_status_text)
                                .text_sm()
                                .font_medium()
                                .text_color(wh_led);
                        });

                    ui.text("将通联记录实时推送到自建日志网站或自定义接收接口。")
                        .text_sm()
                        .letter_spacing(0.4)
                        .line_height(24.0)
                        .muted();

                    if webhook_configured {
                        ui.text(format_args!("接收地址：{}", self.webhook_url.trim()))
                            .text_sm()
                            .mono()
                            .truncate()
                            .muted();
                        ui.text(format_sync_summary(wh_summary, now))
                            .text_sm()
                            .letter_spacing(0.4)
                            .muted();
                    } else {
                        ui.text("填写接收接口地址后即可启用推送。")
                            .text_sm()
                            .muted();
                    }

                    ui.container(Style::default().w_fill().h(1).bg(t.border));

                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(10)
                        .children(|ui| {
                            if webhook_configured {
                                let prev = self.webhook_mode;
                                ui.segmented(&mut self.webhook_mode).small().children(|g| {
                                    g.item(SitePushMode::Disabled, "停用");
                                    g.item(SitePushMode::ManualOnly, "仅手动");
                                    g.item(SitePushMode::Auto, "自动推送");
                                });
                                if self.webhook_mode != prev {
                                    self.send_webhook_update();
                                }
                                if ui
                                    .button("配置")
                                    .outline()
                                    .small()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_webhook_dialog();
                                    ui.open_dialog(DLG_WEBHOOK);
                                }
                            } else {
                                ui.spacer();
                                if ui
                                    .button("配置站点")
                                    .primary()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_webhook_dialog();
                                    ui.open_dialog(DLG_WEBHOOK);
                                }
                            }
                        });
                });
            });

            // 第二排卡片：QRZ Logbook + Club Log
            ui.row().w_fill().gap(16).items_start().children(|ui| {
                // 卡片 3：QRZ Logbook
                let qrz_err = qrz_summary.map(|s| s.failed_count > 0).unwrap_or(false);
                let (qrz_led, qrz_status) = if !qrz_configured {
                    (pal.slate, "未配置")
                } else {
                    site_mode_led(pal, self.qrz_mode, self.global_auto_push, qrz_err)
                };
                let qrz_card_style = Style::column()
                    .w_fill()
                    .p(20)
                    .gap(14)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(
                        1,
                        if qrz_configured && self.qrz_mode != SitePushMode::Disabled {
                            pal.cyan.alpha(0.55)
                        } else {
                            t.border
                        },
                    );
                ui.container(qrz_card_style).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, qrz_led, 10.0, false);
                                ui.text("QRZ Logbook").font_semibold().letter_spacing(0.5);
                            });
                            ui.text(qrz_status)
                                .text_sm()
                                .font_medium()
                                .text_color(qrz_led);
                        });
                    ui.text("使用 QRZ 官方日志簿 API 实时上传标准 ADIF 通联记录。")
                        .text_sm()
                        .letter_spacing(0.4)
                        .line_height(24.0)
                        .muted();
                    if qrz_configured {
                        ui.text(format_sync_summary(qrz_summary, now))
                            .text_sm()
                            .letter_spacing(0.4)
                            .muted();
                    } else {
                        ui.text("在 QRZ Logbook 设置页获取 API Key 后即可启用。")
                            .text_sm()
                            .muted();
                    }
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(10)
                        .children(|ui| {
                            if qrz_configured {
                                let prev = self.qrz_mode;
                                ui.segmented(&mut self.qrz_mode).small().children(|g| {
                                    g.item(SitePushMode::Disabled, "停用");
                                    g.item(SitePushMode::ManualOnly, "仅手动");
                                    g.item(SitePushMode::Auto, "自动推送");
                                });
                                if self.qrz_mode != prev {
                                    self.send_qrz_update();
                                }
                                if ui
                                    .button("配置")
                                    .outline()
                                    .small()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_qrz_dialog();
                                    ui.open_dialog(DLG_QRZ);
                                }
                            } else {
                                ui.spacer();
                                if ui
                                    .button("配置站点")
                                    .primary()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_qrz_dialog();
                                    ui.open_dialog(DLG_QRZ);
                                }
                            }
                        });
                });

                // 卡片 4：Club Log
                let cl_err = clublog_summary.map(|s| s.failed_count > 0).unwrap_or(false);
                let (cl_led, cl_status) = if !clublog_configured {
                    (pal.slate, "未配置")
                } else {
                    site_mode_led(pal, self.clublog_mode, self.global_auto_push, cl_err)
                };
                let cl_card_style = Style::column()
                    .w_fill()
                    .p(20)
                    .gap(14)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(
                        1,
                        if clublog_configured && self.clublog_mode != SitePushMode::Disabled {
                            pal.cyan.alpha(0.55)
                        } else {
                            t.border
                        },
                    );
                ui.container(cl_card_style).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, cl_led, 10.0, false);
                                ui.text("Club Log").font_semibold().letter_spacing(0.5);
                            });
                            ui.text(cl_status)
                                .text_sm()
                                .font_medium()
                                .text_color(cl_led);
                        });
                    ui.text("通过 Club Log 实时接口上报 DXCC 通联记录与竞赛日志。")
                        .text_sm()
                        .letter_spacing(0.4)
                        .line_height(24.0)
                        .muted();
                    if clublog_configured {
                        ui.text(format_args!(
                            "绑定呼号：{}  ·  {}",
                            self.clublog_callsign.trim(),
                            format_sync_summary(clublog_summary, now)
                        ))
                        .text_sm()
                        .letter_spacing(0.4)
                        .muted();
                    } else {
                        ui.text("填写 Club Log 邮箱、应用密码、呼号及 API Key 后启用。")
                            .text_sm()
                            .muted();
                    }
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(10)
                        .children(|ui| {
                            if clublog_configured {
                                let prev = self.clublog_mode;
                                ui.segmented(&mut self.clublog_mode).small().children(|g| {
                                    g.item(SitePushMode::Disabled, "停用");
                                    g.item(SitePushMode::ManualOnly, "仅手动");
                                    g.item(SitePushMode::Auto, "自动推送");
                                });
                                if self.clublog_mode != prev {
                                    self.send_clublog_update();
                                }
                                if ui
                                    .button("配置")
                                    .outline()
                                    .small()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_clublog_dialog();
                                    ui.open_dialog(DLG_CLUBLOG);
                                }
                            } else {
                                ui.spacer();
                                if ui
                                    .button("配置站点")
                                    .primary()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_clublog_dialog();
                                    ui.open_dialog(DLG_CLUBLOG);
                                }
                            }
                        });
                });
            });

            // 第三排卡片：Wavelog / Cloudlog
            ui.row().w_fill().gap(16).items_start().children(|ui| {
                let wl_err = wavelog_summary.map(|s| s.failed_count > 0).unwrap_or(false);
                let (wl_led, wl_status) = if !wavelog_configured {
                    (pal.slate, "未配置")
                } else {
                    site_mode_led(pal, self.wavelog_mode, self.global_auto_push, wl_err)
                };
                let wl_card_style = Style::column()
                    .w_fill()
                    .p(20)
                    .gap(14)
                    .rounded(t.radius)
                    .bg(t.surface)
                    .border(
                        1,
                        if wavelog_configured && self.wavelog_mode != SitePushMode::Disabled {
                            pal.cyan.alpha(0.55)
                        } else {
                            t.border
                        },
                    );
                ui.container(wl_card_style).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, wl_led, 10.0, false);
                                ui.text("Wavelog / Cloudlog")
                                    .font_semibold()
                                    .letter_spacing(0.5);
                            });
                            ui.text(wl_status)
                                .text_sm()
                                .font_medium()
                                .text_color(wl_led);
                        });
                    ui.text("连接自建 Wavelog 或 Cloudlog 个人开源日志站，支持指定台站 Profile。")
                        .text_sm()
                        .letter_spacing(0.4)
                        .line_height(24.0)
                        .muted();
                    if wavelog_configured {
                        ui.text(format_args!(
                            "站点：{}  ·  Profile #{}",
                            self.wavelog_base_url.trim(),
                            self.wavelog_station_id.trim()
                        ))
                        .text_sm()
                        .mono()
                        .truncate()
                        .muted();
                        ui.text(format_sync_summary(wavelog_summary, now))
                            .text_sm()
                            .muted();
                    } else {
                        ui.text("填入自建站点 URL、读写 API Key 及 Station Profile ID 即可同步。")
                            .text_sm()
                            .muted();
                    }
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(10)
                        .children(|ui| {
                            if wavelog_configured {
                                let prev = self.wavelog_mode;
                                ui.segmented(&mut self.wavelog_mode).small().children(|g| {
                                    g.item(SitePushMode::Disabled, "停用");
                                    g.item(SitePushMode::ManualOnly, "仅手动");
                                    g.item(SitePushMode::Auto, "自动推送");
                                });
                                if self.wavelog_mode != prev {
                                    self.send_wavelog_update();
                                }
                                if ui
                                    .button("配置")
                                    .outline()
                                    .small()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_wavelog_dialog();
                                    ui.open_dialog(DLG_WAVELOG);
                                }
                            } else {
                                ui.spacer();
                                if ui
                                    .button("配置站点")
                                    .primary()
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    self.begin_wavelog_dialog();
                                    ui.open_dialog(DLG_WAVELOG);
                                }
                            }
                        });
                });

                ui.column().w_fill().children(|_| {});
            });

            // 外部 Wasm 插件卡片区（从 plugins/*.wasm 自动扫描加载）
            if !snap.external_plugins.is_empty() {
                ui.column().w_fill().gap(12).children(|ui| {
                    ui.text(format_args!(
                        "外部 Wasm 沙箱插件（已加载 {} 个）",
                        snap.external_plugins.len()
                    ))
                    .font_medium()
                    .letter_spacing(0.5);

                    for m in &snap.external_plugins {
                        let pid = m.id.clone();
                        let mode = self
                            .external_modes
                            .get(&pid)
                            .copied()
                            .unwrap_or(SitePushMode::Disabled);
                        let summary = snap.plugin_summaries.iter().find(|s| s.plugin_id == pid);
                        let has_err = summary.map(|s| s.failed_count > 0).unwrap_or(false);
                        let (led, status_txt) =
                            site_mode_led(pal, mode, self.global_auto_push, has_err);

                        ui.card().w_fill().p(18).gap(10).children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        draw_led(ui, led, 10.0, false);
                                        ui.text(&m.name).font_semibold();
                                        ui.badge("Wasm 沙箱");
                                        ui.badge(format_args!("v{}", m.version));
                                    });
                                    ui.text(status_txt).text_sm().font_medium().text_color(led);
                                });

                            let hosts = if m.permissions.allowed_hosts.is_empty() {
                                "无网络出口".to_string()
                            } else {
                                m.permissions.allowed_hosts.join(", ")
                            };
                            ui.text(format_args!(
                                "插件 ID：{}  ·  域名白名单：{}  ·  限速 {:.1} 次/秒",
                                m.id, hosts, m.permissions.max_rps
                            ))
                            .text_sm()
                            .mono()
                            .muted();
                            ui.text(format_sync_summary(summary, now))
                                .text_sm()
                                .muted();

                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    let entry = self
                                        .external_modes
                                        .entry(pid.clone())
                                        .or_insert(SitePushMode::Disabled);
                                    let prev = *entry;
                                    ui.segmented(entry).small().children(|g| {
                                        g.item(SitePushMode::Disabled, "停用");
                                        g.item(SitePushMode::ManualOnly, "仅手动");
                                        g.item(SitePushMode::Auto, "自动推送");
                                    });
                                    let new_mode = *entry;
                                    if new_mode != prev {
                                        let (en, ap) = new_mode.to_flags();
                                        let saved_cred = secrets::load_secret(&pid)
                                            .unwrap_or_else(|| "{}".into());
                                        let _ = self.cmd_tx.send(BackendCmd::UpdateExternalPlugin {
                                            plugin_id: pid.clone(),
                                            version: m.version.clone(),
                                            enabled: en,
                                            auto_push: ap,
                                            credentials_json: saved_cred,
                                        });
                                    }

                                    if ui
                                        .button("配置凭据")
                                        .outline()
                                        .small()
                                        .icon(IconName::Settings)
                                        .clicked()
                                    {
                                        self.editing_wasm_id = pid.clone();
                                        self.editing_wasm_name = m.name.clone();
                                        self.editing_wasm_version = m.version.clone();
                                        self.editing_wasm_mode = new_mode;
                                        self.editing_wasm_creds_json = secrets::load_secret(&pid)
                                            .unwrap_or_else(|| "{}".into());
                                        ui.open_dialog(DLG_WASM_CFG);
                                    }
                                });
                        });
                    }
                });
            }
        });

        // 弹窗 3：外部 Wasm 插件凭据配置弹窗
        ui.dialog(DLG_WASM_CFG)
            .title(format!("配置 Wasm 插件：{}", self.editing_wasm_name))
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.field("推送模式").children(|ui| {
                        ui.segmented(&mut self.editing_wasm_mode)
                            .small()
                            .children(|g| {
                                g.item(SitePushMode::Disabled, "停用");
                                g.item(SitePushMode::ManualOnly, "仅手动推送");
                                g.item(SitePushMode::Auto, "自动推送");
                            });
                    });
                    ui.field("插件凭据（JSON 格式，存入系统密钥环）")
                        .children(|ui| {
                            ui.textarea(&mut self.editing_wasm_creds_json)
                                .placeholder(r#"{"api_key":"..."}"#)
                                .w_fill();
                        });
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            if ui.button("测试连通").outline().small().clicked() {
                                let _ = self.cmd_tx.send(BackendCmd::TestExternalPlugin {
                                    plugin_id: self.editing_wasm_id.clone(),
                                    credentials_json: self.editing_wasm_creds_json.clone(),
                                });
                            }
                            ui.row().gap(8).children(|ui| {
                                if ui.button("取消").ghost().small().clicked() {
                                    ui.close_dialog(DLG_WASM_CFG);
                                }
                                if ui.button("保存并生效").primary().small().clicked() {
                                    let (en, ap) = self.editing_wasm_mode.to_flags();
                                    self.external_modes.insert(
                                        self.editing_wasm_id.clone(),
                                        self.editing_wasm_mode,
                                    );
                                    let _ = self.cmd_tx.send(BackendCmd::UpdateExternalPlugin {
                                        plugin_id: self.editing_wasm_id.clone(),
                                        version: self.editing_wasm_version.clone(),
                                        enabled: en,
                                        auto_push: ap,
                                        credentials_json: self.editing_wasm_creds_json.clone(),
                                    });
                                    ui.close_dialog(DLG_WASM_CFG);
                                }
                            });
                        });
                });
            });

        // 弹窗 1：QCS 详细配置弹窗（使用独立草稿，取消/关闭不污染正式配置）
        let mut qcs_action = None;
        let mut qcs_draft = self.qcs_draft.clone().unwrap_or_else(|| QcsDraft {
            mode: self.qcs_mode,
            api_base: self.qcs_api_base.clone(),
            pat_token: self.qcs_pat_token.clone(),
            station_id_text: self.qcs_station_id_text.clone(),
            station_callsign: self.qcs_station_callsign.clone(),
        });
        ui.dialog(DLG_QCS)
            .title("配置 QCS（QSL 认证系统）")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.field("推送模式").children(|ui| {
                        ui.segmented(&mut qcs_draft.mode).small().children(|g| {
                            g.item(SitePushMode::Disabled, "停用");
                            g.item(SitePushMode::ManualOnly, "仅手动推送");
                            g.item(SitePushMode::Auto, "自动推送");
                        });
                    });

                    ui.field("QCS 服务地址").children(|ui| {
                        ui.text_input(&mut qcs_draft.api_base)
                            .placeholder(QCS_DEFAULT_API_BASE)
                            .w_fill();
                    });

                    ui.field("个人访问令牌（PAT）").children(|ui| {
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text_input(&mut qcs_draft.pat_token)
                                .placeholder("在 QCS 个人中心创建令牌后粘贴到此处")
                                .w_fill();
                            if ui.button("拉取台站").outline().clicked() {
                                let _ = self.cmd_tx.send(BackendCmd::FetchQcsStations {
                                    api_base: qcs_draft.api_base.clone(),
                                    pat_token: qcs_draft.pat_token.clone(),
                                });
                            }
                        });
                    });

                    if !snap.qcs_stations.is_empty() {
                        ui.column().w_fill().gap(6).children(|ui| {
                            ui.text("已获取台站（点击选中）：").text_sm().muted();
                            ui.flow().gap(8).children(|ui| {
                                for st in &snap.qcs_stations {
                                    let label = format!("#{} {} ({})", st.id, st.callsign, st.grid);
                                    let selected = qcs_draft.station_id_text.trim() == st.id.to_string();
                                    let btn = if selected {
                                        ui.button(label).primary().small()
                                    } else {
                                        ui.button(label).outline().small()
                                    };
                                    if btn.clicked() {
                                        qcs_draft.station_id_text = st.id.to_string();
                                        qcs_draft.station_callsign = st.callsign.clone();
                                    }
                                }
                            });
                        });
                    }

                    ui.row().w_fill().gap(12).children(|ui| {
                        ui.column().w_fill().children(|ui| {
                            ui.field("目标台站编号").children(|ui| {
                                ui.text_input(&mut qcs_draft.station_id_text)
                                    .placeholder("如 1")
                                    .w_fill();
                            });
                        });
                        ui.column().w_fill().children(|ui| {
                            ui.field("本台呼号").children(|ui| {
                                ui.text_input(&mut qcs_draft.station_callsign)
                                    .placeholder("如 BG7ZAG")
                                    .w_fill();
                            });
                        });
                    });

                    ui.collapsible("安全与传输说明").children(|ui| {
                        ui.text("传输过程自动使用国密 SM4-CBC 加密，并为每条通联生成稳定 UUIDv5 防重复上传，令牌仅存放在系统密钥环中。")
                            .text_sm()
                            .line_height(22.0)
                            .muted();
                    });

                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.row().gap(8).children(|ui| {
                                if ui.button("测试连通").outline().small().clicked() {
                                    qcs_action = Some(DialogAction::Test);
                                }
                                if ui.button("立即推送").outline().small().clicked() {
                                    qcs_action = Some(DialogAction::Push);
                                }
                            });
                            ui.row().gap(8).children(|ui| {
                                if ui.button("取消").ghost().small().clicked() {
                                    qcs_action = Some(DialogAction::Cancel);
                                }
                                if ui.button("保存并生效").primary().small().clicked() {
                                    qcs_action = Some(DialogAction::Save);
                                }
                            });
                        });
                });
            });
        if ui.dialog_dismissed(DLG_QCS) {
            self.qcs_draft = None;
        } else if ui.is_dialog_open(DLG_QCS) {
            self.qcs_draft = Some(qcs_draft.clone());
        }
        match qcs_action {
            Some(DialogAction::Test) => {
                let station_id = qcs_draft.station_id_text.trim().parse::<i64>().unwrap_or(0);
                let _ = self.cmd_tx.send(BackendCmd::TestQcs {
                    api_base: qcs_draft.api_base.clone(),
                    pat_token: qcs_draft.pat_token.clone(),
                    station_id,
                    station_callsign: qcs_draft.station_callsign.clone(),
                });
                self.qcs_draft = Some(qcs_draft);
            }
            Some(DialogAction::Push) => {
                if qcs_draft.mode == SitePushMode::Disabled {
                    qcs_draft.mode = SitePushMode::ManualOnly;
                }
                self.qcs_mode = qcs_draft.mode;
                self.qcs_api_base = qcs_draft.api_base.clone();
                self.qcs_pat_token = qcs_draft.pat_token.clone();
                self.qcs_station_id_text = qcs_draft.station_id_text.clone();
                self.qcs_station_callsign = qcs_draft.station_callsign.clone();
                self.send_qcs_update();
                let _ = self
                    .cmd_tx
                    .send(BackendCmd::ManualPushPlugin(Some(QCS_PLUGIN_ID.into())));
                self.qcs_draft = Some(qcs_draft);
            }
            Some(DialogAction::Save) => {
                self.qcs_mode = qcs_draft.mode;
                self.qcs_api_base = qcs_draft.api_base.clone();
                self.qcs_pat_token = qcs_draft.pat_token.clone();
                self.qcs_station_id_text = qcs_draft.station_id_text.clone();
                self.qcs_station_callsign = qcs_draft.station_callsign.clone();
                self.send_qcs_update();
                self.qcs_draft = None;
                ui.close_dialog(DLG_QCS);
            }
            Some(DialogAction::Cancel) => {
                self.qcs_draft = None;
                ui.close_dialog(DLG_QCS);
            }
            None => {}
        }

        // 弹窗 2：自定义 HTTP Webhook 详细配置弹窗（独立草稿）
        let mut wh_action = None;
        let mut wh_draft = self.webhook_draft.clone().unwrap_or_else(|| WebhookDraft {
            mode: self.webhook_mode,
            url: self.webhook_url.clone(),
            token: self.webhook_token.clone(),
        });
        ui.dialog(DLG_WEBHOOK)
            .title("配置自定义 HTTP Webhook")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.field("推送模式").children(|ui| {
                        ui.segmented(&mut wh_draft.mode).small().children(|g| {
                            g.item(SitePushMode::Disabled, "停用");
                            g.item(SitePushMode::ManualOnly, "仅手动推送");
                            g.item(SitePushMode::Auto, "自动推送");
                        });
                    });

                    ui.field("接收地址（URL）").children(|ui| {
                        ui.text_input(&mut wh_draft.url)
                            .placeholder("https://your-server.example/api/qso")
                            .w_fill();
                    });

                    ui.field("访问令牌（Bearer Token，可选）").children(|ui| {
                        ui.text_input(&mut wh_draft.token)
                            .placeholder("无需鉴权可留空")
                            .w_fill();
                    });

                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            if ui.button("测试连通").outline().small().clicked() {
                                wh_action = Some(DialogAction::Test);
                            }
                            ui.row().gap(8).children(|ui| {
                                if ui.button("取消").ghost().small().clicked() {
                                    wh_action = Some(DialogAction::Cancel);
                                }
                                if ui.button("保存并生效").primary().small().clicked() {
                                    wh_action = Some(DialogAction::Save);
                                }
                            });
                        });
                });
            });
        if ui.dialog_dismissed(DLG_WEBHOOK) {
            self.webhook_draft = None;
        } else if ui.is_dialog_open(DLG_WEBHOOK) {
            self.webhook_draft = Some(wh_draft.clone());
        }
        match wh_action {
            Some(DialogAction::Test) => {
                let _ = self.cmd_tx.send(BackendCmd::TestWebhook {
                    url: wh_draft.url.clone(),
                    token: wh_draft.token.clone(),
                });
                self.webhook_draft = Some(wh_draft);
            }
            Some(DialogAction::Save) => {
                self.webhook_mode = wh_draft.mode;
                self.webhook_url = wh_draft.url.clone();
                self.webhook_token = wh_draft.token.clone();
                self.send_webhook_update();
                self.webhook_draft = None;
                ui.close_dialog(DLG_WEBHOOK);
            }
            Some(DialogAction::Cancel) => {
                self.webhook_draft = None;
                ui.close_dialog(DLG_WEBHOOK);
            }
            _ => {}
        }

        // 弹窗 4：QRZ Logbook 配置弹窗（独立草稿）
        let mut qrz_action = None;
        let mut qrz_draft = self.qrz_draft.clone().unwrap_or_else(|| QrzDraft {
            mode: self.qrz_mode,
            api_key: self.qrz_api_key.clone(),
        });
        ui.dialog(DLG_QRZ).title("配置 QRZ Logbook").children(|ui| {
            ui.column().w_fill().gap(14).children(|ui| {
                ui.field("推送模式").children(|ui| {
                    ui.segmented(&mut qrz_draft.mode).small().children(|g| {
                        g.item(SitePushMode::Disabled, "停用");
                        g.item(SitePushMode::ManualOnly, "仅手动推送");
                        g.item(SitePushMode::Auto, "自动推送");
                    });
                });
                ui.field("QRZ Logbook API Key").children(|ui| {
                    ui.text_input(&mut qrz_draft.api_key)
                        .placeholder("在 QRZ Logbook Settings 中查看 API Key")
                        .w_fill();
                });
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        if ui.button("测试连通").outline().small().clicked() {
                            qrz_action = Some(DialogAction::Test);
                        }
                        ui.row().gap(8).children(|ui| {
                            if ui.button("取消").ghost().small().clicked() {
                                qrz_action = Some(DialogAction::Cancel);
                            }
                            if ui.button("保存并生效").primary().small().clicked() {
                                qrz_action = Some(DialogAction::Save);
                            }
                        });
                    });
            });
        });
        if ui.dialog_dismissed(DLG_QRZ) {
            self.qrz_draft = None;
        } else if ui.is_dialog_open(DLG_QRZ) {
            self.qrz_draft = Some(qrz_draft.clone());
        }
        match qrz_action {
            Some(DialogAction::Test) => {
                let _ = self.cmd_tx.send(BackendCmd::TestQrz {
                    api_key: qrz_draft.api_key.clone(),
                });
                self.qrz_draft = Some(qrz_draft);
            }
            Some(DialogAction::Save) => {
                self.qrz_mode = qrz_draft.mode;
                self.qrz_api_key = qrz_draft.api_key.clone();
                self.send_qrz_update();
                self.qrz_draft = None;
                ui.close_dialog(DLG_QRZ);
            }
            Some(DialogAction::Cancel) => {
                self.qrz_draft = None;
                ui.close_dialog(DLG_QRZ);
            }
            _ => {}
        }

        // 弹窗 5：Club Log 配置弹窗（独立草稿）
        let mut cl_action = None;
        let mut cl_draft = self.clublog_draft.clone().unwrap_or_else(|| ClubLogDraft {
            mode: self.clublog_mode,
            email: self.clublog_email.clone(),
            password: self.clublog_password.clone(),
            callsign: self.clublog_callsign.clone(),
            api_key: self.clublog_api_key.clone(),
        });
        ui.dialog(DLG_CLUBLOG)
            .title("配置 Club Log")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.field("推送模式").children(|ui| {
                        ui.segmented(&mut cl_draft.mode).small().children(|g| {
                            g.item(SitePushMode::Disabled, "停用");
                            g.item(SitePushMode::ManualOnly, "仅手动推送");
                            g.item(SitePushMode::Auto, "自动推送");
                        });
                    });
                    ui.row().w_fill().gap(12).children(|ui| {
                        ui.column().w_fill().children(|ui| {
                            ui.field("注册邮箱").children(|ui| {
                                ui.text_input(&mut cl_draft.email)
                                    .placeholder("name@example.com")
                                    .w_fill();
                            });
                        });
                        ui.column().w_fill().children(|ui| {
                            ui.field("本台呼号").children(|ui| {
                                ui.text_input(&mut cl_draft.callsign)
                                    .placeholder("如 BG7ZAG")
                                    .w_fill();
                            });
                        });
                    });
                    ui.field("应用密码（Application Password）").children(|ui| {
                        ui.text_input(&mut cl_draft.password)
                            .placeholder("建议在 Club Log 账户安全中创建应用专用密码")
                            .w_fill();
                    });
                    ui.field("API Key").children(|ui| {
                        ui.text_input(&mut cl_draft.api_key)
                            .placeholder("Club Log API Key")
                            .w_fill();
                    });
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            if ui.button("测试连通").outline().small().clicked() {
                                cl_action = Some(DialogAction::Test);
                            }
                            ui.row().gap(8).children(|ui| {
                                if ui.button("取消").ghost().small().clicked() {
                                    cl_action = Some(DialogAction::Cancel);
                                }
                                if ui.button("保存并生效").primary().small().clicked() {
                                    cl_action = Some(DialogAction::Save);
                                }
                            });
                        });
                });
            });
        if ui.dialog_dismissed(DLG_CLUBLOG) {
            self.clublog_draft = None;
        } else if ui.is_dialog_open(DLG_CLUBLOG) {
            self.clublog_draft = Some(cl_draft.clone());
        }
        match cl_action {
            Some(DialogAction::Test) => {
                let _ = self.cmd_tx.send(BackendCmd::TestClubLog {
                    email: cl_draft.email.clone(),
                    password: cl_draft.password.clone(),
                    callsign: cl_draft.callsign.clone(),
                    api_key: cl_draft.api_key.clone(),
                });
                self.clublog_draft = Some(cl_draft);
            }
            Some(DialogAction::Save) => {
                self.clublog_mode = cl_draft.mode;
                self.clublog_email = cl_draft.email.clone();
                self.clublog_password = cl_draft.password.clone();
                self.clublog_callsign = cl_draft.callsign.clone();
                self.clublog_api_key = cl_draft.api_key.clone();
                self.send_clublog_update();
                self.clublog_draft = None;
                ui.close_dialog(DLG_CLUBLOG);
            }
            Some(DialogAction::Cancel) => {
                self.clublog_draft = None;
                ui.close_dialog(DLG_CLUBLOG);
            }
            _ => {}
        }

        // 弹窗 6：Wavelog / Cloudlog 配置弹窗（独立草稿）
        let mut wl_action = None;
        let mut wl_draft = self.wavelog_draft.clone().unwrap_or_else(|| WavelogDraft {
            mode: self.wavelog_mode,
            base_url: self.wavelog_base_url.clone(),
            api_key: self.wavelog_api_key.clone(),
            station_id: self.wavelog_station_id.clone(),
        });
        ui.dialog(DLG_WAVELOG)
            .title("配置 Wavelog / Cloudlog")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.field("推送模式").children(|ui| {
                        ui.segmented(&mut wl_draft.mode).small().children(|g| {
                            g.item(SitePushMode::Disabled, "停用");
                            g.item(SitePushMode::ManualOnly, "仅手动推送");
                            g.item(SitePushMode::Auto, "自动推送");
                        });
                    });
                    ui.field("站点根地址（Base URL）").children(|ui| {
                        ui.text_input(&mut wl_draft.base_url)
                            .placeholder("https://log.example.com")
                            .w_fill();
                    });
                    ui.row().w_fill().gap(12).children(|ui| {
                        ui.column().w_fill().children(|ui| {
                            ui.field("读写 API Key").children(|ui| {
                                ui.text_input(&mut wl_draft.api_key)
                                    .placeholder("Wavelog API Key (RW)")
                                    .w_fill();
                            });
                        });
                        ui.column().w_fill().children(|ui| {
                            ui.field("Station Profile ID").children(|ui| {
                                ui.text_input(&mut wl_draft.station_id)
                                    .placeholder("如 1")
                                    .w_fill();
                            });
                        });
                    });
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            if ui.button("测试连通").outline().small().clicked() {
                                wl_action = Some(DialogAction::Test);
                            }
                            ui.row().gap(8).children(|ui| {
                                if ui.button("取消").ghost().small().clicked() {
                                    wl_action = Some(DialogAction::Cancel);
                                }
                                if ui.button("保存并生效").primary().small().clicked() {
                                    wl_action = Some(DialogAction::Save);
                                }
                            });
                        });
                });
            });
        if ui.dialog_dismissed(DLG_WAVELOG) {
            self.wavelog_draft = None;
        } else if ui.is_dialog_open(DLG_WAVELOG) {
            self.wavelog_draft = Some(wl_draft.clone());
        }
        match wl_action {
            Some(DialogAction::Test) => {
                let _ = self.cmd_tx.send(BackendCmd::TestWavelog {
                    base_url: wl_draft.base_url.clone(),
                    api_key: wl_draft.api_key.clone(),
                    station_profile_id: wl_draft.station_id.clone(),
                });
                self.wavelog_draft = Some(wl_draft);
            }
            Some(DialogAction::Save) => {
                self.wavelog_mode = wl_draft.mode;
                self.wavelog_base_url = wl_draft.base_url.clone();
                self.wavelog_api_key = wl_draft.api_key.clone();
                self.wavelog_station_id = wl_draft.station_id.clone();
                self.send_wavelog_update();
                self.wavelog_draft = None;
                ui.close_dialog(DLG_WAVELOG);
            }
            Some(DialogAction::Cancel) => {
                self.wavelog_draft = None;
                ui.close_dialog(DLG_WAVELOG);
            }
            _ => {}
        }
    }

    fn render_backup(&mut self, ui: &mut Ui<'_>, snap: &AppSnapshot) {
        let pal = Palette::from_theme(ui.theme());

        // 处理系统原生文件选择结果（ADIF 导入 / 导出 / 配置文件导出与导入）
        if let Some(paths) = ui.file_dialog_result(DLG_ADIF_IMPORT)
            && !paths.is_empty()
        {
            let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            let _ = self.cmd_tx.send(BackendCmd::ImportAdifFiles {
                paths: list,
                auto_enqueue: self.adif_import_auto_enqueue,
            });
        }
        if let Some(paths) = ui.file_dialog_result(DLG_ADIF_SAVE)
            && let Some(path) = paths.first()
        {
            self.adif_path = path.display().to_string();
        }
        if let Some(paths) = ui.file_dialog_result(DLG_CFG_EXPORT)
            && let Some(path) = paths.first()
        {
            let _ = self.cmd_tx.send(BackendCmd::ExportEncryptedConfig {
                path: path.display().to_string(),
                passphrase: self.backup_passphrase.clone(),
            });
        }
        if let Some(paths) = ui.file_dialog_result(DLG_CFG_IMPORT)
            && let Some(path) = paths.first()
        {
            let _ = self.cmd_tx.send(BackendCmd::ImportEncryptedConfig {
                path: path.display().to_string(),
                passphrase: self.backup_passphrase.clone(),
            });
        }
        if let Some(paths) = ui.file_dialog_result(DLG_DIAG_EXPORT)
            && let Some(path) = paths.first()
        {
            let _ = self.cmd_tx.send(BackendCmd::ExportDiagnostics {
                path: path.display().to_string(),
            });
        }

        ui.column().w_fill().gap(16).children(|ui| {
            ui.column().gap(4).children(|ui| {
                ui.heading("导入导出日志与配置备份").letter_spacing(0.8);
                ui.text("支持导入历史 .adi / .adif 日志合并去重，以及按需导出与配置云端同步")
                    .text_sm()
                    .letter_spacing(0.45)
                    .muted();
            });

            // 0. 导入历史 ADIF 日志卡片
            ui.card().w_fill().p(20).gap(12).children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(12)
                    .children(|ui| {
                        ui.column().gap(3).children(|ui| {
                            ui.text("导入历史 ADIF 日志（.adi / .adif）")
                                .font_semibold()
                                .letter_spacing(0.5);
                            ui.text("支持一次选择多个历史日志文件，自动按呼号、波段、模式与时间去重合并")
                                .text_sm()
                                .letter_spacing(0.4)
                                .muted();
                        });
                        if ui
                            .button("选择日志文件导入...")
                            .primary()
                            .icon(IconName::Upload)
                            .clicked()
                        {
                            let dlg = FileDialog::open_files()
                                .title("选择要导入的 ADIF 日志文件")
                                .filter("ADIF 日志文件", &["adi", "adif"]);
                            ui.show_file_dialog(DLG_ADIF_IMPORT, dlg);
                        }
                    });

                ui.switch(
                    &mut self.adif_import_auto_enqueue,
                    "导入后按自动推送设置加入队列（仅自动站点；全局关闭时不入队）",
                );
            });

            // 1. 导出 ADIF（最高频，默认展开）
            ui.card().w_fill().p(20).gap(14).children(|ui| {
                ui.text("导出 ADIF (.adi) 日志文件")
                    .font_semibold()
                    .letter_spacing(0.5);

                // 快捷日期范围标签
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("快速选择日期：").text_sm().muted();
                    let today = OffsetDateTime::now_utc().date();
                    if ui.button("今天").outline().small().clicked() {
                        let d = fmt_yyyymmdd(today);
                        self.adif_date_from = d.clone();
                        self.adif_date_to = d;
                    }
                    if ui.button("最近 7 天").outline().small().clicked() {
                        let start = (OffsetDateTime::now_utc() - Duration::days(6)).date();
                        self.adif_date_from = fmt_yyyymmdd(start);
                        self.adif_date_to = fmt_yyyymmdd(today);
                    }
                    if ui.button("本月").outline().small().clicked() {
                        self.adif_date_from =
                            format!("{:04}{:02}01", today.year(), today.month() as u8);
                        self.adif_date_to = fmt_yyyymmdd(today);
                    }
                    if ui.button("全部").outline().small().clicked() {
                        self.adif_date_from.clear();
                        self.adif_date_to.clear();
                    }
                });

                ui.row().w_fill().gap(12).children(|ui| {
                    ui.column().w_fill().children(|ui| {
                        ui.field("开始日期（UTC，YYYYMMDD）").children(|ui| {
                            ui.text_input(&mut self.adif_date_from)
                                .placeholder("留空表示不限")
                                .w_fill();
                        });
                    });
                    ui.column().w_fill().children(|ui| {
                        ui.field("结束日期（UTC，YYYYMMDD）").children(|ui| {
                            ui.text_input(&mut self.adif_date_to)
                                .placeholder("留空表示不限")
                                .w_fill();
                        });
                    });
                });

                ui.row().w_fill().gap(12).children(|ui| {
                    ui.column().w_fill().children(|ui| {
                        ui.field("来源软件（可选）").children(|ui| {
                            ui.text_input(&mut self.adif_source_app)
                                .placeholder("如 n1mm / jtdx")
                                .w_fill();
                        });
                    });
                    ui.column().w_fill().children(|ui| {
                        ui.field("比赛名称（可选）").children(|ui| {
                            ui.text_input(&mut self.adif_contest_name)
                                .placeholder("如 CQWWCW")
                                .w_fill();
                        });
                    });
                });

                ui.field("保存位置").children(|ui| {
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.text_input(&mut self.adif_path)
                            .placeholder("hamlogpost_export.adi")
                            .w_fill();
                        if ui.button("选择位置...").outline().clicked() {
                            let dlg = FileDialog::save_file()
                                .title("选择 ADIF 导出位置")
                                .file_name("hamlogpost_export.adi")
                                .filter("ADIF 日志文件", &["adi", "adif"]);
                            ui.show_file_dialog(DLG_ADIF_SAVE, dlg);
                        }
                    });
                });

                ui.flow().gap(18).items_center().children(|ui| {
                    ui.switch(&mut self.adif_include_extra, "保留比赛与卫星扩展字段");
                    ui.switch(&mut self.adif_only_unsynced, "仅导出尚未同步的记录");
                });

                if ui
                    .button("导出 ADIF 文件")
                    .primary()
                    .icon(IconName::Download)
                    .clicked()
                {
                    let options = AdifExportOptions {
                        date_from: Some(self.adif_date_from.clone()),
                        date_to: Some(self.adif_date_to.clone()),
                        source_app: Some(self.adif_source_app.clone()),
                        contest_name: Some(self.adif_contest_name.clone()),
                        only_unsynced: self.adif_only_unsynced,
                        include_extra_fields: self.adif_include_extra,
                    };
                    self.request_adif_export(ui, options);
                }
            });

            // 2. 本地加密配置包（低频，默认折叠降噪）
            ui.card().w_fill().p(18).children(|ui| {
                ui.collapsible("本地加密配置包（换机迁移用）").children(|ui| {
                    ui.column().w_fill().gap(12).pt(8).children(|ui| {
                        ui.text("将端口设置、站点开关与令牌打包为加密文件（.hlpconfig），便于换新电脑一键恢复。")
                            .text_sm()
                            .muted();
                        ui.field("加密 / 解密口令").children(|ui| {
                            if ui
                                .text_input(&mut self.backup_passphrase)
                                .placeholder("请设置口令（导出与导入需保持一致）")
                                .w_fill()
                                .changed()
                            {
                                let _ = self.cmd_tx.send(BackendCmd::SetBackupPassphrase(
                                    self.backup_passphrase.clone(),
                                ));
                            }
                        });
                        ui.row().gap(8).children(|ui| {
                            if ui.button("导出配置文件...").primary().small().clicked() {
                                if self.backup_passphrase.trim().is_empty() {
                                    ui.toast("请先填写加密口令").danger();
                                } else {
                                    let dlg = FileDialog::save_file()
                                        .title("导出加密配置文件")
                                        .file_name("hamlogpost.hlpconfig")
                                        .filter("HamLogPost 加密配置", &["hlpconfig"]);
                                    ui.show_file_dialog(DLG_CFG_EXPORT, dlg);
                                }
                            }
                            if ui.button("从本地导入恢复...").outline().small().clicked() {
                                if self.backup_passphrase.trim().is_empty() {
                                    ui.toast("请先填写解密口令").danger();
                                } else {
                                    let dlg = FileDialog::open_file()
                                        .title("选择要恢复的加密配置文件")
                                        .filter("HamLogPost 加密配置", &["hlpconfig"]);
                                    ui.show_file_dialog(DLG_CFG_IMPORT, dlg);
                                }
                            }
                        });
                        ui.collapsible("安全说明").children(|ui| {
                            ui.text("配置包采用 Argon2id 派生密钥并经 AES-256-GCM 认证加密，不含海量本地 QSO 日志。")
                                .text_sm()
                                .muted();
                        });
                    });
                });
            });

            // 3. WebDAV 云端备份（低频，默认折叠降噪）
            ui.card().w_fill().p(18).children(|ui| {
                ui.collapsible("WebDAV 云端配置备份与恢复").children(|ui| {
                    ui.column().w_fill().gap(12).pt(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .children(|ui| {
                                ui.text("与本地加密配置共用上方口令，支持坚果云、Nextcloud 等标准 WebDAV。")
                                    .text_sm()
                                    .muted();
                                let prev = self.webdav_auto_backup;
                                ui.switch(&mut self.webdav_auto_backup, "变更自动备份");
                                if self.webdav_auto_backup != prev {
                                    let _ = self.cmd_tx.send(BackendCmd::SetWebDavAutoBackup(
                                        self.webdav_auto_backup,
                                    ));
                                }
                            });

                        ui.field("加密口令").children(|ui| {
                            if ui
                                .text_input(&mut self.backup_passphrase)
                                .placeholder("用于加密上传与解密恢复的口令")
                                .w_fill()
                                .changed()
                            {
                                let _ = self.cmd_tx.send(BackendCmd::SetBackupPassphrase(
                                    self.backup_passphrase.clone(),
                                ));
                            }
                        });

                        ui.field("WebDAV 文件地址").children(|ui| {
                            ui.text_input(&mut self.webdav_url)
                                .placeholder("https://dav.example.com/hamlogpost/config.hlpconfig")
                                .w_fill();
                        });

                        ui.row().w_fill().gap(12).children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                ui.field("账号").children(|ui| {
                                    ui.text_input(&mut self.webdav_user)
                                        .placeholder("用户名")
                                        .w_fill();
                                });
                            });
                            ui.column().w_fill().children(|ui| {
                                ui.field("密码 / 应用专用密码").children(|ui| {
                                    ui.text_input(&mut self.webdav_pass)
                                        .placeholder("密码")
                                        .w_fill();
                                });
                            });
                        });

                        ui.row().gap(8).children(|ui| {
                            if ui.button("立即备份到云端").primary().small().clicked() {
                                let _ = self.cmd_tx.send(BackendCmd::WebDavUpload {
                                    url: self.webdav_url.clone(),
                                    username: self.webdav_user.clone(),
                                    password: self.webdav_pass.clone(),
                                    passphrase: self.backup_passphrase.clone(),
                                });
                            }
                            if ui.button("检查云端备份并恢复").outline().small().clicked() {
                                let _ = self.cmd_tx.send(BackendCmd::WebDavInspect {
                                    url: self.webdav_url.clone(),
                                    username: self.webdav_user.clone(),
                                    password: self.webdav_pass.clone(),
                                });
                            }
                        });

                        if let Some(pending) = &snap.pending_webdav_restore {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .py(6)
                                .children(|ui| {
                                    ui.text(format_args!(
                                        "发现云端备份：来源设备 `{}` · 时间 {}（覆盖前将自动备份本地快照）",
                                        pending.device_name,
                                        fmt_relative_time(pending.exported_at_ms, now_ms())
                                    ))
                                    .text_sm()
                                    .text_color(pal.amber);
                                    if ui.button("确认覆盖恢复").primary().small().clicked() {
                                        let _ = self.cmd_tx.send(BackendCmd::WebDavConfirmRestore {
                                            passphrase: self.backup_passphrase.clone(),
                                        });
                                    }
                                });
                        }
                    });
                });
            });

            // 4. 一键脱敏诊断包（排障反馈用）
            ui.card().w_fill().p(18).children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(12)
                    .children(|ui| {
                        ui.column().gap(3).children(|ui| {
                            ui.text("故障排查 · 脱敏诊断包").font_medium();
                            ui.text("导出运行环境、监听计数与脱敏错误摘要（绝不含令牌、密码、呼号与原始报文）")
                                .text_sm()
                                .muted();
                        });
                        if ui.button("导出诊断包...").outline().small().clicked() {
                            let dlg = FileDialog::save_file()
                                .title("保存脱敏诊断包")
                                .file_name("hamlogpost_diagnostics.json")
                                .filter("JSON 诊断报告", &["json"]);
                            ui.show_file_dialog(DLG_DIAG_EXPORT, dlg);
                        }
                    });
            });
        });
    }

    fn request_adif_export(&mut self, ui: &mut Ui<'_>, options: AdifExportOptions) {
        self.pending_adif_overwrite = None;
        let destination = match self.adif_path.trim() {
            "" => "hamlogpost_export.adi",
            path => path,
        };
        match validate_target(Path::new(destination)) {
            Err(reason) => {
                ui.toast(reason).danger();
            }
            Ok((target, true)) => {
                self.pending_adif_overwrite = Some((target, options));
                ui.open_dialog(DLG_CONFIRM_ADIF_OVERWRITE);
            }
            Ok((target, false)) => {
                let _ = self.cmd_tx.send(BackendCmd::ExportAdif {
                    target,
                    options,
                    mode: WriteMode::CreateNew,
                });
            }
        }
    }

    fn render_adif_overwrite_dialog(&mut self, ui: &mut Ui<'_>) {
        ui.dialog(DLG_CONFIRM_ADIF_OVERWRITE)
            .title("确认覆盖已有文件")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    if let Some((target, _)) = &self.pending_adif_overwrite {
                        ui.text(format_args!("目标文件已存在：{}", target.display()))
                            .text_sm();
                    }
                    ui.row().gap(8).justify_end().children(|ui| {
                        if ui.button("取消").ghost().small().clicked() {
                            self.pending_adif_overwrite = None;
                            ui.close_dialog(DLG_CONFIRM_ADIF_OVERWRITE);
                        }
                        if ui.button("确认覆盖导出").primary().small().clicked() {
                            if let Some((target, options)) = self.pending_adif_overwrite.take() {
                                let _ = self.cmd_tx.send(BackendCmd::ExportAdif {
                                    target,
                                    options,
                                    mode: WriteMode::ReplaceConfirmed,
                                });
                            }
                            ui.close_dialog(DLG_CONFIRM_ADIF_OVERWRITE);
                        }
                    });
                });
            });
    }
}

/// 右上角常驻 UTC 实时时钟徽章（等宽数字，贴合 HAM 通联习惯）
fn utc_clock_badge(ui: &mut Ui<'_>, pal: Palette) {
    let now = OffsetDateTime::now_utc();
    let clock = format!(
        "UTC {:02}:{:02}:{:02}",
        now.hour(),
        now.minute(),
        now.second()
    );
    let style = Style::row()
        .px(10)
        .py(4)
        .gap(6)
        .items_center()
        .rounded(999.0)
        .bg(pal.cyan.alpha(pal.pill_bg_alpha))
        .border(1, pal.cyan.alpha(pal.pill_border_alpha));
    ui.container(style).children(|ui| {
        draw_led(ui, pal.cyan, 7.0, false);
        ui.text(clock)
            .text_sm()
            .mono()
            .font_semibold()
            .letter_spacing(0.8)
            .tabular_nums(true)
            .text_color(pal.cyan);
    });
}

/// 发光 LED 指示灯（pulse = true 时外圈更亮，表示刚收到新数据）
fn draw_led(ui: &mut Ui<'_>, color: Color, size: f32, pulse: bool) {
    let outer_alpha = if pulse { 0.45 } else { 0.24 };
    ui.canvas(size + 4.0, size + 4.0).paint(move |p| {
        let (w, h) = p.size();
        let outer = size + 4.0;
        p.rounded(
            Rect::new(0.0, 0.0, w, h),
            outer / 2.0,
            color.alpha(outer_alpha),
        );
        p.rounded(Rect::new(2.0, 2.0, size, size), size / 2.0, color);
    });
}

/// 状态栏药丸标签（LED 灯 + 名称 + 状态文本）
fn status_pill(
    ui: &mut Ui<'_>,
    pal: Palette,
    led_color: Color,
    label: &str,
    state_txt: &str,
    pulse: bool,
) {
    let t = ui.theme();
    let style = Style::row()
        .px(12)
        .py(6)
        .gap(8)
        .items_center()
        .rounded(999.0)
        .bg(led_color.alpha(pal.pill_bg_alpha))
        .border(1, led_color.alpha(pal.pill_border_alpha));
    ui.container(style).children(|ui| {
        draw_led(ui, led_color, 9.0, pulse);
        ui.text(label)
            .text_sm()
            .mono()
            .font_medium()
            .letter_spacing(0.6)
            .tabular_nums(true)
            .text_color(t.foreground);
        ui.text(state_txt)
            .text_sm()
            .letter_spacing(0.45)
            .text_color(led_color);
    });
}

/// 侧边栏电台 RF 频谱信号条装饰
fn draw_rf_spectrum_bar(ui: &mut Ui<'_>, pal: Palette, active: bool, seed: usize) {
    ui.canvas(Sizing::FILL, 24).paint(move |p| {
        let (w, h) = p.size();
        let accent = if active { pal.green } else { pal.cyan };
        p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, accent.alpha(0.09));
        let bars = 24usize;
        let step = (w - 16.0) / bars as f32;
        for i in 0..bars {
            let phase = ((i * 37 + seed * 13) % 100) as f32 / 100.0;
            let env = 1.0 - ((i as f32 / (bars as f32 - 1.0)) * 2.0 - 1.0).abs() * 0.55;
            let level = (0.22 + phase * 0.72) * env;
            let bh = (level * (h - 8.0)).max(3.0);
            let x = 8.0 + i as f32 * step;
            let bar_color = if active && i % 5 == 0 {
                pal.amber
            } else {
                accent.alpha(0.45 + level * 0.55)
            };
            p.rounded(
                Rect::new(x, (h - bh) / 2.0, (step - 2.0).max(2.0), bh),
                1.5,
                bar_color,
            );
        }
    });
}

fn site_mode_led(
    pal: Palette,
    mode: SitePushMode,
    global_auto: bool,
    has_error: bool,
) -> (Color, &'static str) {
    match mode {
        SitePushMode::Disabled => (pal.slate, "已停用"),
        _ if has_error => (pal.red, "推送异常"),
        SitePushMode::Auto if global_auto => (pal.green, "自动推送"),
        SitePushMode::Auto => (pal.cyan, "已暂停自动"),
        SitePushMode::ManualOnly => (pal.cyan, "仅手动"),
    }
}

fn friendly_plugin_name(id: &str) -> &str {
    match id {
        QCS_PLUGIN_ID => "QCS",
        QRZ_PLUGIN_ID => "QRZ Logbook",
        CLUBLOG_PLUGIN_ID => "Club Log",
        WAVELOG_PLUGIN_ID => "Wavelog",
        WEBHOOK_PLUGIN_ID => "Webhook",
        other => other,
    }
}

fn format_sync_summary(summary: Option<&PluginSyncSummary>, now_ms: i64) -> String {
    let Some(s) = summary else {
        return "最近推送：暂无推送记录".to_string();
    };
    let mut parts = Vec::new();
    if let Some(ts) = s.last_synced_at_ms {
        parts.push(format!("上次成功：{}", fmt_relative_time(ts, now_ms)));
    } else {
        parts.push("尚未推送过记录".to_string());
    }
    if s.pending_count > 0 {
        parts.push(format!("队列中：{} 条待补推", s.pending_count));
    }
    if s.failed_count > 0 {
        parts.push(format!("失败：{} 条", s.failed_count));
    }
    parts.join("  ·  ")
}

fn fmt_relative_time(ts_ms: i64, now_ms: i64) -> String {
    let diff_secs = now_ms.saturating_sub(ts_ms) / 1000;
    if diff_secs < 10 {
        "刚刚".to_string()
    } else if diff_secs < 60 {
        format!("{diff_secs} 秒前")
    } else if diff_secs < 3600 {
        format!("{} 分钟前", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{} 小时前", diff_secs / 3600)
    } else {
        format!("{} 天前", diff_secs / 86_400)
    }
}

fn fmt_yyyymmdd(date: time::Date) -> String {
    format!(
        "{:04}{:02}{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    )
}

fn kpi_card(ui: &mut Ui<'_>, title: &str, value: &str, sub: &str, accent: Color) {
    let t = ui.theme();
    let style = Style::column()
        .w_fill()
        .p(18)
        .gap(8)
        .rounded(t.radius)
        .bg(t.surface)
        .border(1, t.border);
    ui.container(style).children(|ui| {
        ui.row().gap(7).items_center().children(|ui| {
            draw_led(ui, accent, 8.0, false);
            ui.text(title)
                .text_sm()
                .font_medium()
                .letter_spacing(0.6)
                .text_color(accent);
        });
        ui.title(value).letter_spacing(0.8).tabular_nums(true);
        ui.text(sub).text_sm().letter_spacing(0.4).muted();
    });
}

impl App for HamLogPostApp {
    fn close_requested(&mut self, window: Window) -> bool {
        if self.force_quit || self.tray.is_none() {
            true
        } else {
            // 有系统托盘时拦截关闭：隐藏到托盘继续在后台监听 UDP 并推送日志
            self.hide_requested = Some(window);
            if let Some(w) = self.waker_slot.get() {
                w.wake();
            }
            false
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        let _ = self.waker_slot.set(app.waker());

        if let Some(win) = self.hide_requested.take() {
            app.hide_window(win);
        }

        if let Some(tray) = &self.tray {
            for act in tray.poll_actions() {
                match act {
                    TrayAction::ShowWindow => {
                        if let Some(&win) = app.windows().first() {
                            app.show_window(win);
                            app.focus_window(win);
                        }
                    }
                    TrayAction::ManualPush => {
                        let _ = self.cmd_tx.send(BackendCmd::ManualPushPlugin(None));
                    }
                    TrayAction::Quit => {
                        self.force_quit = true;
                        app.quit();
                        return;
                    }
                }
            }
        }

        if app.windows().is_empty() {
            app.quit();
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let snap = self.shared.lock().map(|g| g.clone()).unwrap_or_default();

        // 消费配置恢复事件，立即刷新界面表单状态（免重启）
        if snap.restored_seq != self.last_restored_seq {
            self.last_restored_seq = snap.restored_seq;
            if let Some(r) = &snap.restored_ui {
                self.global_auto_push = r.global_auto_push;
                for item in &mut self.port_inputs {
                    if let Some(&port) = r.listener_ports.get(&item.id) {
                        item.port_text = port.to_string();
                    }
                }
                self.qcs_mode = r.qcs_mode;
                self.qcs_api_base = r.qcs_api_base.clone();
                self.qcs_pat_token = r.qcs_pat_token.clone();
                self.qcs_station_id_text = r.qcs_station_id_text.clone();
                self.qcs_station_callsign = r.qcs_station_callsign.clone();
                self.qrz_mode = r.qrz_mode;
                self.qrz_api_key = r.qrz_api_key.clone();
                self.clublog_mode = r.clublog_mode;
                self.clublog_email = r.clublog_email.clone();
                self.clublog_password = r.clublog_password.clone();
                self.clublog_callsign = r.clublog_callsign.clone();
                self.clublog_api_key = r.clublog_api_key.clone();
                self.wavelog_mode = r.wavelog_mode;
                self.wavelog_base_url = r.wavelog_base_url.clone();
                self.wavelog_api_key = r.wavelog_api_key.clone();
                self.wavelog_station_id = r.wavelog_station_id.clone();
                self.webhook_mode = r.webhook_mode;
                self.webhook_url = r.webhook_url.clone();
                self.webhook_token = r.webhook_token.clone();
                self.webdav_url = r.webdav_url.clone();
                self.webdav_user = r.webdav_user.clone();
                self.webdav_pass = r.webdav_pass.clone();
                self.webdav_auto_backup = r.webdav_auto_backup;
            }
        }

        // 消费后台新产生的反馈消息，弹出自动消失的 Toast 提示
        if snap.toast_seq != self.last_toast_seq && !snap.toast_msg.is_empty() {
            self.last_toast_seq = snap.toast_seq;
            if snap.toast_is_error {
                ui.toast(&snap.toast_msg).danger();
            } else {
                ui.toast(&snap.toast_msg).success();
            }
        }

        ui.row().fill().children(|ui| {
            self.render_sidebar(ui, &snap);
            ui.container(Style::default().w(1).h_fill().bg(t.border));
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().p(24).children(|ui| {
                    if let Some(alert) = &snap.persist_alert {
                        let banner = Style::column()
                            .w_fill()
                            .p(14)
                            .gap(4)
                            .rounded(t.radius)
                            .bg(t.surface)
                            .border(1, Palette::from_theme(t).red.alpha(0.8));
                        ui.container(banner).children(|ui| {
                            ui.text("实时日志持久化告警")
                                .font_semibold()
                                .text_color(Palette::from_theme(t).red);
                            ui.text(alert).text_sm().text_color(Palette::from_theme(t).amber);
                        });
                    }
                    if snap.storage_degraded {
                        let reason = snap.storage_error.as_deref().unwrap_or("未知数据库错误");
                        let banner = Style::column()
                            .w_fill()
                            .p(16)
                            .gap(6)
                            .rounded(t.radius)
                            .bg(t.surface)
                            .border(1, Palette::from_theme(t).red.alpha(0.8));
                        ui.container(banner).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                draw_led(ui, Palette::from_theme(t).red, 10.0, false);
                                ui.text("数据库不可用 · 临时内存模式")
                                    .font_semibold()
                                    .text_color(Palette::from_theme(t).red);
                            });
                            ui.text("当前接收到的日志不会写入磁盘，已暂停 UDP 监听、自动推送与导入/恢复，避免静默丢数据。")
                                .text_sm()
                                .line_height(22.0)
                                .text_color(Palette::from_theme(t).amber);
                            ui.text(format_args!("原因：{reason}"))
                                .text_sm()
                                .mono()
                                .muted();
                        });
                    }
                    match self.page {
                        NavPage::Dashboard => self.render_dashboard(ui, &snap),
                        NavPage::Listeners => self.render_listeners(ui, &snap),
                        NavPage::Plugins => self.render_plugins(ui, &snap),
                        NavPage::Backup => self.render_backup(ui, &snap),
                    }
                });
            });
        });
        self.render_adif_overwrite_dialog(ui);
    }
}

fn wake_ui(waker_slot: &OnceLock<Waker>) {
    if let Some(w) = waker_slot.get() {
        w.wake();
    }
}

fn refresh_db_snapshot(
    storage: &Storage,
    snap: &mut AppSnapshot,
    qso_query: &str,
    qso_page: usize,
) {
    if let Ok(total) = storage.count_active_qsos() {
        snap.total_qso_count = total;
    }
    if let Ok(synced) = storage.count_synced_outbox() {
        snap.total_synced_count = synced;
    }
    if let Ok(page_res) = storage.query_qsos_page(qso_query, qso_page, QSO_PAGE_SIZE) {
        snap.qso_page = page_res.page;
        snap.qso_page_total = page_res.total;
        snap.recent_qsos = page_res
            .items
            .into_iter()
            .map(|r| UiQsoItem {
                id: r.id,
                callsign: r.callsign,
                band: r.band,
                mode: r.mode,
                utc: format!("{} {}", r.qso_date_utc, r.time_on_utc),
                source_app: r.source_app,
                synced_sites: r.synced_sites,
                failed_sites: r.failed_sites,
            })
            .collect();
    }
    if let Ok(stats) = storage.load_band_mode_stats(10) {
        snap.band_mode_stats = stats;
    }
    if let Ok(failed) = storage.list_failed_outbox(20) {
        snap.failed_outbox = failed;
    }
    if let Ok(summaries) = storage.load_plugin_sync_summaries() {
        snap.plugin_summaries = summaries;
    }
}

fn spawn_backend(
    shared: Arc<Mutex<AppSnapshot>>,
    waker_slot: Arc<OnceLock<Waker>>,
    mut cmd_rx: mpsc::UnboundedReceiver<BackendCmd>,
    known_secret_accounts: Vec<String>,
) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async move {
            let (mut storage, storage_error) = match Storage::open("hamlogpost.db") {
                Ok(s) => (s, None),
                Err(err) => (
                    Storage::open_in_memory().expect("fallback in-memory db"),
                    Some(err.to_string()),
                ),
            };
            let storage_degraded = storage_error.is_some();
            if let Ok(mut g) = shared.lock() {
                g.storage_degraded = storage_degraded;
                g.storage_error = storage_error;
            }
            if let Err(error) = storage.recover_inflight_outbox(now_ms()) {
                tracing::warn!(%error, "Could not recover sync claims at startup");
            }

            let qcs_plugin = Arc::new(QcsPlugin::new());
            let mut registry = PluginRegistry::new();
            registry.register(qcs_plugin.clone());
            registry.register(Arc::new(QrzPlugin::new()));
            registry.register(Arc::new(ClubLogPlugin::new()));
            registry.register(Arc::new(WavelogPlugin::new()));
            registry.register(Arc::new(WebhookPlugin::new()));
            let wasm_report = registry.load_wasm_dir(WASM_PLUGINS_DIR);

            let existing_plugins = storage.load_plugin_configs().unwrap_or_default();
            for pid in [
                QCS_PLUGIN_ID,
                QRZ_PLUGIN_ID,
                CLUBLOG_PLUGIN_ID,
                WAVELOG_PLUGIN_ID,
                WEBHOOK_PLUGIN_ID,
            ] {
                if !existing_plugins.iter().any(|p| p.plugin_id == pid) {
                    let _ = storage.upsert_plugin_config(pid, env!("CARGO_PKG_VERSION"), false, true, now_ms());
                }
            }
            for m in &wasm_report.loaded {
                if !existing_plugins.iter().any(|p| p.plugin_id == m.id) {
                    let _ = storage.upsert_plugin_config(&m.id, &m.version, false, false, now_ms());
                }
            }

            let _ = storage.purge_invalid_plugin_configs();
            let mut secret_keys: Vec<String> = known_secret_accounts.clone();
            for m in &wasm_report.loaded {
                if ham_storage::Storage::is_valid_plugin_credential_key(&m.id) {
                    secret_keys.push(m.id.clone());
                }
            }
            let key_refs: Vec<&str> = secret_keys.iter().map(String::as_str).collect();
            let mut credentials: BTreeMap<String, String> = secrets::load_secrets(&key_refs);
            let known_secret_accounts = secret_keys.clone();
            let mut backup_passphrase = String::new();
            let mut qso_query = String::new();
            let mut qso_page = 0usize;

            sync_plugin_inventory(&storage, &registry, &shared);

            let saved_listeners = storage.load_listener_configs().unwrap_or_default();
            let (evt_tx, mut evt_rx) = mpsc::channel::<ReceivedEvent>(256);
            let mut active_listeners: Vec<ActiveListenerEntry> = Vec::new();

            for preset in BUILTIN_PRESETS {
                let id = format!("{}-main", preset.preset_id);
                let port = saved_listeners
                    .iter()
                    .find(|l| l.id == id)
                    .map(|l| l.port)
                    .unwrap_or(preset.default_port);
                let mut entry = ActiveListenerEntry {
                    id: id.clone(),
                    preset_id: preset.preset_id,
                    display_name: preset.display_name,
                    default_port: preset.default_port,
                    decoder: preset.decoder,
                    bind_ip: preset.default_bind.to_string(),
                    listener: None,
                    rx: None,
                    status: ListenerStatusSnapshot {
                        listener_id: id.clone(),
                        state: ListenerState::Stopped,
                        activity: ReceiveActivityState::WaitingForData,
                        total_packets: 0,
                        qso_packets: 0,
                        telemetry_packets: 0,
                        decode_errors: 0,
                    },
                };
                if storage_degraded {
                    entry.status = ListenerStatusSnapshot {
                        listener_id: id,
                        state: ListenerState::BindFailed {
                            addr: format!("{}:{}", preset.default_bind, port),
                            reason: "数据库不可用，已暂停监听以避免静默丢数据".into(),
                        },
                        activity: ReceiveActivityState::WaitingForData,
                        total_packets: 0,
                        qso_packets: 0,
                        telemetry_packets: 0,
                        decode_errors: 0,
                    };
                } else {
                    let _ = entry.apply_port(port, &evt_tx).await;
                }
                active_listeners.push(entry);
            }

            let mut clock_tick = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut sync_tick = tokio::time::interval(std::time::Duration::from_secs(2));
            let mut purge_tick = tokio::time::interval(std::time::Duration::from_secs(300));
            let mut sync_jobs = SyncJobs::default();

            loop {
                tokio::select! {
                    // 每秒同步一次监听状态并唤醒 UTC 实时时钟跳秒
                    _ = clock_tick.tick() => {
                        let snaps: Vec<ListenerStatusSnapshot> = active_listeners
                            .iter_mut()
                            .map(|entry| {
                                entry.sync_status();
                                entry.status.clone()
                            })
                            .collect();
                        if let Ok(mut g) = shared.lock() {
                            g.listeners = snaps;
                        }
                        wake_ui(&waker_slot);
                    }
                    _ = purge_tick.tick() => {
                        let cutoff = now_ms().saturating_sub(FRAME_DEDUP_RETENTION_MS);
                        let _ = storage.purge_expired_dedup_frames(cutoff);
                    }
                    _ = sync_tick.tick(), if !storage_degraded => {
                        sync_jobs.start_due(&mut storage, &registry, &credentials, now_ms());
                    }
                    Some((pid, outcomes)) = sync_jobs.next() => {
                        let name = friendly_plugin_name(&pid);
                        let (message, is_err) = match sync_jobs.complete(
                            &mut storage, &pid, outcomes, now_ms(),
                        ) {
                            Ok(report) if report.dead_lettered > 0 => (
                                format!(
                                    "[{name}] 同步完成：成功 {}，失败 {} 条（请在总览页重推）",
                                    report.synced, report.dead_lettered
                                ),
                                true,
                            ),
                            Ok(report) if report.synced > 0 => (
                                format!("[{name}] 已成功推送 {} 条通联记录", report.synced),
                                false,
                            ),
                            Ok(report) if report.retried > 0 => (
                                format!("[{name}] 网络波动，{} 条稍后自动重试", report.retried),
                                false,
                            ),
                            Ok(_) => continue,
                            Err(reason) => (format!("[{name}] {reason}，未完成任务将自动重试"), true),
                        };
                        if let Ok(mut g) = shared.lock() {
                            g.push_toast(message, is_err);
                            refresh_db_snapshot(&storage, &mut g, &qso_query, qso_page);
                        }
                        wake_ui(&waker_slot);
                    }
                    Some(evt) = evt_rx.recv() => {
                        if storage_degraded {
                            continue;
                        }
                        if let IngestPacket::Qso { event_type, record } = evt.packet {
                            let ts = now_ms();
                            let frame_hash = frame_payload_hash(&evt.listener_id, &evt.raw_bytes);
                            match storage.ingest_qso_with_frame_dedup(
                                &frame_hash,
                                &evt.listener_id,
                                &record,
                                event_type,
                                ts,
                                FRAME_DEDUP_WINDOW_MS,
                            ) {
                                Ok(Some((qso_id, _))) => {
                                    if let Ok(mut g) = shared.lock() {
                                        if event_type == SyncEventType::Delete && qso_id > 0 {
                                            match storage.plugins_without_remote_delete(qso_id) {
                                                Ok(plugins) if !plugins.is_empty() => {
                                                    let names = plugins.iter()
                                                        .map(|id| friendly_plugin_name(id))
                                                        .collect::<Vec<_>>()
                                                        .join("、");
                                                    g.push_toast(format!("通联已从本地删除。{names} 不支持远端删除，站点记录仍保留。"), false);
                                                }
                                                Ok(_) => {}
                                                Err(error) => tracing::warn!(%error, "Could not check remote delete capabilities"),
                                            }
                                        }
                                        g.persist_alert = None;
                                        refresh_db_snapshot(&storage, &mut g, &qso_query, qso_page);
                                    }
                                    wake_ui(&waker_slot);
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    if let Ok(mut g) = shared.lock() {
                                        g.persist_alert = Some(format!(
                                            "实时通联未写入，原有日志保持不变：{e}"
                                        ));
                                        g.push_toast(format!("实时通联写入失败：{e}"), true);
                                    }
                                    wake_ui(&waker_slot);
                                }
                            }
                        } else {
                            wake_ui(&waker_slot);
                        }
                    }
                    Some(cmd) = cmd_rx.recv() => {
                        let (msg, is_err, config_changed) = handle_cmd(
                            cmd,
                            &shared,
                            &mut storage,
                            &mut registry,
                            &qcs_plugin,
                            &mut credentials,
                            &mut backup_passphrase,
                            &mut qso_query,
                            &mut qso_page,
                            &mut active_listeners,
                            &evt_tx,
                            storage_degraded,
                            &known_secret_accounts,
                        )
                        .await;
                        let final_msg = if config_changed && !is_err {
                            match maybe_auto_backup_webdav(&storage, &credentials, &backup_passphrase).await {
                                Some(Ok(())) => format!("{msg}（已自动备份到云端）"),
                                Some(Err(e)) => format!("{msg}（自动云端备份失败：{e}）"),
                                None => msg,
                            }
                        } else {
                            msg
                        };
                        if let Ok(mut g) = shared.lock() {
                            refresh_db_snapshot(&storage, &mut g, &qso_query, qso_page);
                            if !final_msg.is_empty() {
                                g.push_toast(final_msg, is_err);
                            }
                        }
                        wake_ui(&waker_slot);
                    }
                }
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_cmd(
    cmd: BackendCmd,
    shared: &Arc<Mutex<AppSnapshot>>,
    storage: &mut Storage,
    registry: &mut PluginRegistry,
    qcs_plugin: &Arc<QcsPlugin>,
    credentials: &mut BTreeMap<String, String>,
    backup_passphrase: &mut String,
    qso_query: &mut String,
    qso_page: &mut usize,
    active_listeners: &mut [ActiveListenerEntry],
    evt_tx: &mpsc::Sender<ReceivedEvent>,
    storage_degraded: bool,
    known_secret_accounts: &[String],
) -> (String, bool, bool) {
    if storage_degraded
        && matches!(
            &cmd,
            BackendCmd::ReloadPort { .. }
                | BackendCmd::SetGlobalAutoPush(_)
                | BackendCmd::UpdateQcsPlugin { .. }
                | BackendCmd::UpdateWebhookPlugin { .. }
                | BackendCmd::UpdateQrzPlugin { .. }
                | BackendCmd::UpdateClubLogPlugin { .. }
                | BackendCmd::UpdateWavelogPlugin { .. }
                | BackendCmd::UpdateExternalPlugin { .. }
                | BackendCmd::ManualPushPlugin(_)
                | BackendCmd::RetryOutboxItem(_)
                | BackendCmd::RetryAllFailed
                | BackendCmd::RebuildStats
                | BackendCmd::ExportAdif { .. }
                | BackendCmd::ImportAdifFiles { .. }
                | BackendCmd::ExportEncryptedConfig { .. }
                | BackendCmd::ImportEncryptedConfig { .. }
                | BackendCmd::SetWebDavAutoBackup(_)
                | BackendCmd::WebDavUpload { .. }
                | BackendCmd::WebDavInspect { .. }
                | BackendCmd::WebDavConfirmRestore { .. }
        )
    {
        return (
            "数据库不可用（当前为临时内存模式），配置/导入/导出/推送操作已取消；请修复数据库文件权限或占用后重启".into(),
            true,
            false,
        );
    }
    match cmd {
        BackendCmd::SetFontPreset(preset) => {
            let _ = storage.set_setting("ui.font_preset", preset.as_key(), now_ms());
            (
                format!(
                    "已切换字号：{}（{:.1}px）",
                    preset.label(),
                    preset.font_size()
                ),
                false,
                false,
            )
        }
        BackendCmd::SetDarkMode(dark) => {
            let _ = storage.set_setting(
                "ui.appearance",
                if dark { "dark" } else { "light" },
                now_ms(),
            );
            (
                if dark {
                    "已切换至电台暗黑模式".into()
                } else {
                    "已切换至明亮模式".into()
                },
                false,
                false,
            )
        }
        BackendCmd::SetBackupPassphrase(pass) => {
            *backup_passphrase = pass;
            (String::new(), false, false)
        }
        BackendCmd::ReloadPort { listener_id, port } => {
            if storage_degraded {
                return (
                    "数据库降级模式下已暂停监听，无法切换端口".into(),
                    true,
                    false,
                );
            }
            if let Some(entry) = active_listeners
                .iter_mut()
                .find(|entry| entry.id == listener_id)
            {
                let display_name = entry.display_name;
                let preset_id = entry.preset_id;
                let default_port = entry.default_port;
                let decoder = entry.decoder;
                match entry.apply_port(port, evt_tx).await {
                    Ok(()) => {
                        let _ = storage.save_listener_config(
                            &ListenerBackupRow {
                                id: listener_id.clone(),
                                preset_id: preset_id.into(),
                                display_name: display_name.into(),
                                bind_ip: entry.bind_ip.clone(),
                                port,
                                default_port,
                                reuse_addr: false,
                                decoder_mode: decoder_mode_key(decoder).into(),
                                enabled: true,
                            },
                            now_ms(),
                        );
                        (format!("{display_name} 端口已切换为 {port}"), false, true)
                    }
                    Err(e) => (
                        format!("{display_name} 切换端口 {port} 失败（已保留原端口）：{e}"),
                        true,
                        false,
                    ),
                }
            } else {
                (format!("未找到监听器 {listener_id}"), true, false)
            }
        }
        BackendCmd::SetGlobalAutoPush(enabled) => {
            if storage_degraded {
                return ("数据库降级模式下自动推送已强制暂停".into(), true, false);
            }
            match storage.set_global_auto_push(enabled, now_ms()) {
                Ok(()) => (
                    if enabled {
                        "已开启自动推送".into()
                    } else {
                        "已关闭自动推送（仅本地记录日志）".into()
                    },
                    false,
                    true,
                ),
                Err(e) => {
                    if let Ok(mut g) = shared.lock() {
                        if let Ok(actual) = storage.is_global_auto_push() {
                            if let Some(ui_state) = g.restored_ui.as_mut() {
                                ui_state.global_auto_push = actual;
                            }
                            g.restored_seq = g.restored_seq.wrapping_add(1);
                        }
                    }
                    (
                        format!("切换自动推送失败，设置未持久化，后台推送状态保持不变：{e}"),
                        true,
                        false,
                    )
                }
            }
        }
        BackendCmd::UpdateQcsPlugin {
            enabled,
            auto_push,
            api_base,
            pat_token,
            station_id,
            station_callsign,
        } => {
            let creds = QcsCredentials {
                api_base: api_base.trim().to_string(),
                pat_token: pat_token.trim().to_string(),
                station_id,
                station_callsign: if station_callsign.trim().is_empty() {
                    None
                } else {
                    Some(station_callsign.trim().to_ascii_uppercase())
                },
                station_location_version: None,
                station_location_unknown: false,
            };
            let mut keyring_note = "";
            if let Ok(json) = serde_json::to_string(&creds) {
                if secrets::save_secret(QCS_PLUGIN_ID, &json).is_err() {
                    keyring_note = "（密钥环写入失败，仅本次有效）";
                }
                credentials.insert(QCS_PLUGIN_ID.into(), json);
            }
            match storage.upsert_plugin_config(
                QCS_PLUGIN_ID,
                env!("CARGO_PKG_VERSION"),
                enabled,
                auto_push,
                now_ms(),
            ) {
                Ok(()) => (format!("QCS 配置已保存并生效{keyring_note}"), false, true),
                Err(e) => (format!("保存 QCS 配置失败：{e}"), true, false),
            }
        }
        BackendCmd::FetchQcsStations {
            api_base,
            pat_token,
        } => match qcs_plugin.fetch_station_list(&api_base, &pat_token).await {
            Ok(stations) => {
                let cnt = stations.len();
                if let Ok(mut g) = shared.lock() {
                    g.qcs_stations = stations;
                }
                (
                    format!("已获取 {cnt} 个 QCS 已审核台站，请点选目标台站"),
                    false,
                    false,
                )
            }
            Err(e) => (format!("拉取 QCS 台站失败：{e}"), true, false),
        },
        BackendCmd::TestQcs {
            api_base,
            pat_token,
            station_id,
            station_callsign,
        } => {
            let creds = QcsCredentials {
                api_base: api_base.trim().to_string(),
                pat_token: pat_token.trim().to_string(),
                station_id,
                station_callsign: if station_callsign.trim().is_empty() {
                    None
                } else {
                    Some(station_callsign.trim().to_ascii_uppercase())
                },
                station_location_version: None,
                station_location_unknown: false,
            };
            let cred_json = serde_json::to_string(&creds).unwrap_or_default();
            match registry.get(QCS_PLUGIN_ID) {
                Ok(plugin) => match plugin
                    .health_check(HealthCheckRequest {
                        credentials_json: cred_json,
                    })
                    .await
                {
                    HealthCheckOutcome::Ok { detail } => (
                        format!("QCS 连接正常：{}", detail.unwrap_or_default()),
                        false,
                        false,
                    ),
                    HealthCheckOutcome::AuthError { reason } => {
                        (format!("QCS 令牌校验失败：{reason}"), true, false)
                    }
                    HealthCheckOutcome::Unreachable { reason } => {
                        (format!("QCS 连接失败：{reason}"), true, false)
                    }
                },
                Err(e) => (format!("插件未加载：{e}"), true, false),
            }
        }
        BackendCmd::ManualPushPlugin(plugin_id) => {
            if storage_degraded {
                return (
                    "数据库降级模式下已暂停推送，避免丢失任务状态；请检查数据库文件权限或占用后重启".into(),
                    true,
                    false,
                );
            }
            match storage.enqueue_manual_push(plugin_id.as_deref(), now_ms()) {
                Ok(0) => (
                    "所有已启用站点的日志均为最新，无需补推".into(),
                    false,
                    false,
                ),
                Ok(n) => (format!("已提交 {n} 条通联记录，正在后台推送"), false, false),
                Err(e) => (format!("手动推送失败：{e}"), true, false),
            }
        }
        BackendCmd::RetryOutboxItem(outbox_id) => {
            match storage.retry_outbox_item(outbox_id, now_ms()) {
                Ok(_) => ("已重新加入推送队列".into(), false, false),
                Err(e) => (format!("重推失败：{e}"), true, false),
            }
        }
        BackendCmd::RetryAllFailed => match storage.retry_all_failed_outbox(now_ms()) {
            Ok(n) => (format!("已将 {n} 条失败记录重新加入队列"), false, false),
            Err(e) => (format!("批量重推失败：{e}"), true, false),
        },
        BackendCmd::RebuildStats => match storage.rebuild_stats() {
            Ok(()) => ("波段与模式统计已刷新".into(), false, false),
            Err(e) => (format!("刷新统计失败：{e}"), true, false),
        },
        BackendCmd::QueryQsos { query, page } => {
            *qso_query = query;
            *qso_page = page;
            (String::new(), false, false)
        }
        BackendCmd::LoadQsoDetail(qso_id) => match storage.load_qso_detail(qso_id) {
            Ok(detail) => {
                if let Ok(mut g) = shared.lock() {
                    g.selected_qso_detail = detail;
                }
                (String::new(), false, false)
            }
            Err(e) => (format!("读取通联详情失败：{e}"), true, false),
        },
        BackendCmd::ExportDiagnostics { path } => {
            let listeners_json = shared
                .lock()
                .ok()
                .and_then(|g| serde_json::to_value(&g.listeners).ok())
                .unwrap_or_else(|| serde_json::json!([]));
            match storage.export_sanitized_diagnostics(
                listeners_json,
                env!("CARGO_PKG_VERSION"),
                now_ms(),
            ) {
                Ok(bytes) => match write_bytes_atomically(
                    Path::new(&path),
                    &bytes,
                    WriteMode::ReplaceConfirmed,
                    false,
                ) {
                    Ok(()) => (format!("已导出脱敏诊断包至 {path}"), false, false),
                    Err(e) => (format!("写入诊断包失败：{e}"), true, false),
                },
                Err(e) => (format!("生成诊断包失败：{e}"), true, false),
            }
        }
        BackendCmd::UpdateWebhookPlugin {
            enabled,
            auto_push,
            url,
            token,
        } => {
            let cred_json = serde_json::json!({
                "url": url.trim(),
                "bearer_token": if token.trim().is_empty() { None } else { Some(token.trim()) }
            })
            .to_string();
            let mut keyring_note = "";
            if secrets::save_secret(WEBHOOK_PLUGIN_ID, &cred_json).is_err() {
                keyring_note = "（密钥环写入失败，仅本次有效）";
            }
            credentials.insert(WEBHOOK_PLUGIN_ID.into(), cred_json);
            match storage.upsert_plugin_config(
                WEBHOOK_PLUGIN_ID,
                env!("CARGO_PKG_VERSION"),
                enabled,
                auto_push,
                now_ms(),
            ) {
                Ok(()) => (
                    format!("自定义 Webhook 配置已保存并生效{keyring_note}"),
                    false,
                    true,
                ),
                Err(e) => (format!("保存配置失败：{e}"), true, false),
            }
        }
        BackendCmd::TestWebhook { url, token } => {
            let cred_json = serde_json::json!({
                "url": url.trim(),
                "bearer_token": if token.trim().is_empty() { None } else { Some(token.trim()) }
            })
            .to_string();
            match registry.get(WEBHOOK_PLUGIN_ID) {
                Ok(plugin) => match plugin
                    .health_check(HealthCheckRequest {
                        credentials_json: cred_json,
                    })
                    .await
                {
                    HealthCheckOutcome::Ok { detail } => (
                        format!("Webhook 连接正常（{}）", detail.unwrap_or_default()),
                        false,
                        false,
                    ),
                    HealthCheckOutcome::AuthError { reason } => {
                        (format!("鉴权失败：{reason}"), true, false)
                    }
                    HealthCheckOutcome::Unreachable { reason } => {
                        (format!("连接失败：{reason}"), true, false)
                    }
                },
                Err(e) => (format!("插件未加载：{e}"), true, false),
            }
        }
        BackendCmd::UpdateQrzPlugin {
            enabled,
            auto_push,
            api_key,
        } => {
            let cred_json = serde_json::to_string(&QrzCredentials {
                api_key: api_key.trim().to_string(),
            })
            .unwrap_or_default();
            let mut keyring_note = "";
            if secrets::save_secret(QRZ_PLUGIN_ID, &cred_json).is_err() {
                keyring_note = "（密钥环写入失败，仅本次有效）";
            }
            credentials.insert(QRZ_PLUGIN_ID.into(), cred_json);
            match storage.upsert_plugin_config(
                QRZ_PLUGIN_ID,
                env!("CARGO_PKG_VERSION"),
                enabled,
                auto_push,
                now_ms(),
            ) {
                Ok(()) => (
                    format!("QRZ Logbook 配置已保存并生效{keyring_note}"),
                    false,
                    true,
                ),
                Err(e) => (format!("保存 QRZ 配置失败：{e}"), true, false),
            }
        }
        BackendCmd::TestQrz { api_key } => {
            let cred_json = serde_json::to_string(&QrzCredentials {
                api_key: api_key.trim().to_string(),
            })
            .unwrap_or_default();
            match registry.get(QRZ_PLUGIN_ID) {
                Ok(plugin) => match plugin
                    .health_check(HealthCheckRequest {
                        credentials_json: cred_json,
                    })
                    .await
                {
                    HealthCheckOutcome::Ok { detail } => (
                        format!("QRZ 连接正常：{}", detail.unwrap_or_default()),
                        false,
                        false,
                    ),
                    HealthCheckOutcome::AuthError { reason } => {
                        (format!("QRZ 鉴权失败：{reason}"), true, false)
                    }
                    HealthCheckOutcome::Unreachable { reason } => {
                        (format!("QRZ 连接失败：{reason}"), true, false)
                    }
                },
                Err(e) => (format!("插件未加载：{e}"), true, false),
            }
        }
        BackendCmd::UpdateClubLogPlugin {
            enabled,
            auto_push,
            email,
            password,
            callsign,
            api_key,
        } => {
            let cred_json = serde_json::to_string(&ClubLogCredentials {
                email: email.trim().to_string(),
                password: password.trim().to_string(),
                callsign: callsign.trim().to_ascii_uppercase(),
                api_key: api_key.trim().to_string(),
            })
            .unwrap_or_default();
            let mut keyring_note = "";
            if secrets::save_secret(CLUBLOG_PLUGIN_ID, &cred_json).is_err() {
                keyring_note = "（密钥环写入失败，仅本次有效）";
            }
            credentials.insert(CLUBLOG_PLUGIN_ID.into(), cred_json);
            match storage.upsert_plugin_config(
                CLUBLOG_PLUGIN_ID,
                env!("CARGO_PKG_VERSION"),
                enabled,
                auto_push,
                now_ms(),
            ) {
                Ok(()) => (
                    format!("Club Log 配置已保存并生效{keyring_note}"),
                    false,
                    true,
                ),
                Err(e) => (format!("保存 Club Log 配置失败：{e}"), true, false),
            }
        }
        BackendCmd::TestClubLog {
            email,
            password,
            callsign,
            api_key,
        } => {
            let cred_json = serde_json::to_string(&ClubLogCredentials {
                email: email.trim().to_string(),
                password: password.trim().to_string(),
                callsign: callsign.trim().to_ascii_uppercase(),
                api_key: api_key.trim().to_string(),
            })
            .unwrap_or_default();
            match registry.get(CLUBLOG_PLUGIN_ID) {
                Ok(plugin) => match plugin
                    .health_check(HealthCheckRequest {
                        credentials_json: cred_json,
                    })
                    .await
                {
                    HealthCheckOutcome::Ok { detail } => (
                        format!("Club Log 连接正常：{}", detail.unwrap_or_default()),
                        false,
                        false,
                    ),
                    HealthCheckOutcome::AuthError { reason } => {
                        (format!("Club Log 鉴权失败：{reason}"), true, false)
                    }
                    HealthCheckOutcome::Unreachable { reason } => {
                        (format!("Club Log 连接失败：{reason}"), true, false)
                    }
                },
                Err(e) => (format!("插件未加载：{e}"), true, false),
            }
        }
        BackendCmd::UpdateWavelogPlugin {
            enabled,
            auto_push,
            base_url,
            api_key,
            station_profile_id,
        } => {
            let cred_json = serde_json::to_string(&WavelogCredentials {
                base_url: base_url.trim().to_string(),
                api_key: api_key.trim().to_string(),
                station_profile_id: station_profile_id.trim().to_string(),
            })
            .unwrap_or_default();
            let mut keyring_note = "";
            if secrets::save_secret(WAVELOG_PLUGIN_ID, &cred_json).is_err() {
                keyring_note = "（密钥环写入失败，仅本次有效）";
            }
            credentials.insert(WAVELOG_PLUGIN_ID.into(), cred_json);
            match storage.upsert_plugin_config(
                WAVELOG_PLUGIN_ID,
                env!("CARGO_PKG_VERSION"),
                enabled,
                auto_push,
                now_ms(),
            ) {
                Ok(()) => (
                    format!("Wavelog / Cloudlog 配置已保存并生效{keyring_note}"),
                    false,
                    true,
                ),
                Err(e) => (format!("保存 Wavelog 配置失败：{e}"), true, false),
            }
        }
        BackendCmd::TestWavelog {
            base_url,
            api_key,
            station_profile_id,
        } => {
            let cred_json = serde_json::to_string(&WavelogCredentials {
                base_url: base_url.trim().to_string(),
                api_key: api_key.trim().to_string(),
                station_profile_id: station_profile_id.trim().to_string(),
            })
            .unwrap_or_default();
            match registry.get(WAVELOG_PLUGIN_ID) {
                Ok(plugin) => match plugin
                    .health_check(HealthCheckRequest {
                        credentials_json: cred_json,
                    })
                    .await
                {
                    HealthCheckOutcome::Ok { detail } => (
                        format!("Wavelog 连接正常：{}", detail.unwrap_or_default()),
                        false,
                        false,
                    ),
                    HealthCheckOutcome::AuthError { reason } => {
                        (format!("Wavelog 鉴权失败：{reason}"), true, false)
                    }
                    HealthCheckOutcome::Unreachable { reason } => {
                        (format!("Wavelog 连接失败：{reason}"), true, false)
                    }
                },
                Err(e) => (format!("插件未加载：{e}"), true, false),
            }
        }
        BackendCmd::RescanWasmPlugins => {
            let _ = fs::create_dir_all(WASM_PLUGINS_DIR);
            let report = registry.load_wasm_dir(WASM_PLUGINS_DIR);
            let existing = storage.load_plugin_configs().unwrap_or_default();
            for m in &report.loaded {
                if !existing.iter().any(|p| p.plugin_id == m.id) {
                    let _ = storage.upsert_plugin_config(&m.id, &m.version, false, false, now_ms());
                }
                if let Some(sec) = secrets::load_secret(&m.id) {
                    credentials.insert(m.id.clone(), sec);
                }
            }
            sync_plugin_inventory(storage, registry, shared);
            if report.errors.is_empty() {
                (
                    format!("扫描完成：已加载 {} 个外部 Wasm 插件", report.loaded.len()),
                    false,
                    false,
                )
            } else {
                (
                    format!(
                        "已加载 {} 个插件，{} 个加载失败（{}）",
                        report.loaded.len(),
                        report.errors.len(),
                        report.errors[0]
                    ),
                    true,
                    false,
                )
            }
        }
        BackendCmd::UpdateExternalPlugin {
            plugin_id,
            version,
            enabled,
            auto_push,
            credentials_json,
        } => {
            let mut keyring_note = "";
            if secrets::save_secret(&plugin_id, &credentials_json).is_err() {
                keyring_note = "（密钥环写入失败，仅本次有效）";
            }
            credentials.insert(plugin_id.clone(), credentials_json);
            match storage.upsert_plugin_config(&plugin_id, &version, enabled, auto_push, now_ms()) {
                Ok(()) => (
                    format!("Wasm 插件 `{plugin_id}` 配置已保存{keyring_note}"),
                    false,
                    true,
                ),
                Err(e) => (format!("保存 Wasm 插件配置失败：{e}"), true, false),
            }
        }
        BackendCmd::TestExternalPlugin {
            plugin_id,
            credentials_json,
        } => match registry.get(&plugin_id) {
            Ok(plugin) => match plugin
                .health_check(HealthCheckRequest { credentials_json })
                .await
            {
                HealthCheckOutcome::Ok { detail } => (
                    format!(
                        "插件 `{plugin_id}` 连接正常{}",
                        detail.map(|d| format!("：{d}")).unwrap_or_default()
                    ),
                    false,
                    false,
                ),
                HealthCheckOutcome::AuthError { reason } => {
                    (format!("插件鉴权失败：{reason}"), true, false)
                }
                HealthCheckOutcome::Unreachable { reason } => {
                    (format!("插件测试失败：{reason}"), true, false)
                }
            },
            Err(e) => (format!("插件未加载：{e}"), true, false),
        },
        BackendCmd::ExportAdif {
            target,
            options,
            mode,
        } => match write_adif_atomically(storage, &target, &options, mode) {
            Ok(n) => (
                format!("已导出 {n} 条通联至 {}", target.display()),
                false,
                false,
            ),
            Err(error) => (format!("导出 ADIF 失败：{error}"), true, false),
        },
        BackendCmd::ImportAdifFiles {
            paths,
            auto_enqueue,
        } => {
            if storage_degraded {
                return (
                    "数据库降级模式下无法导入历史日志（不会写入磁盘）".into(),
                    true,
                    false,
                );
            }
            let ts = now_ms();
            // 历史日志解析可能较大，先异步读取与解析再回到单线程事务写入。
            let mut parsed_files = Vec::new();
            let mut total_skipped = 0usize;
            let mut read_errors = Vec::new();
            for path in &paths {
                match tokio::task::spawn_blocking({
                    let path = path.clone();
                    move || {
                        fs::read(&path).map(|raw| {
                            let text = String::from_utf8_lossy(&raw);
                            parse_adif_file(&text, "adif_import")
                        })
                    }
                })
                .await
                {
                    Ok(Ok(parsed)) => {
                        total_skipped += parsed.skipped;
                        parsed_files.push((path.clone(), parsed.records));
                    }
                    Ok(Err(e)) => read_errors.push(format!("{path}: {e}")),
                    Err(e) => read_errors.push(format!("{path}: {e}")),
                }
            }
            let mut total_inserted = 0usize;
            let mut total_merged = 0usize;
            let mut total_unchanged = 0usize;
            let mut total_conflicts = 0usize;
            let mut total_enqueued = 0usize;

            // 历史导入默认只写本地。用户勾选推送时，仍受全局自动推送与站点
            // “仅手动”设置约束，绝不把手动站点静默加入队列。
            let push_scope_note = if auto_enqueue {
                match storage.is_global_auto_push() {
                    Ok(false) => "；全局自动推送已关闭，本次未加入推送队列".to_string(),
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            for (path, records) in &parsed_files {
                match storage.import_qsos_batch(records, auto_enqueue, ts) {
                    Ok(rep) => {
                        total_inserted += rep.inserted;
                        total_merged += rep.merged;
                        total_unchanged += rep.unchanged;
                        total_conflicts += rep.conflicts;
                        total_enqueued += rep.enqueued;
                    }
                    Err(e) => read_errors.push(format!("{path}: {e}")),
                }
            }

            if !read_errors.is_empty()
                && total_inserted == 0
                && total_merged == 0
                && total_unchanged == 0
                && total_conflicts == 0
            {
                (format!("导入历史日志失败：{}", read_errors[0]), true, false)
            } else {
                let mut msg = format!(
                    "已导入 {} 个文件：新增 {} 条，补充合并 {} 条，未变化 {} 条",
                    paths.len(),
                    total_inserted,
                    total_merged,
                    total_unchanged
                );
                if total_conflicts > 0 {
                    msg.push_str(&format!(
                        "，字段冲突已跳过 {total_conflicts} 条（保留本地原值）"
                    ));
                }
                if total_skipped > 0 {
                    msg.push_str(&format!("，跳过无效 {total_skipped} 条"));
                }
                if total_enqueued > 0 {
                    msg.push_str(&format!("（已加入推送队列 {total_enqueued} 条）"));
                }
                msg.push_str(&push_scope_note);
                if !read_errors.is_empty() {
                    msg.push_str(&format!("；另有 {} 个文件读取失败", read_errors.len()));
                }
                let is_err = total_conflicts > 0 || !read_errors.is_empty();
                (msg, is_err, false)
            }
        }
        BackendCmd::ExportEncryptedConfig { path, passphrase } => {
            let target = if path.trim().is_empty() {
                "hamlogpost.hlpconfig"
            } else {
                path.trim()
            };
            match storage.export_encrypted_config(
                &passphrase,
                "HamLogPost-Desktop",
                credentials.clone(),
                now_ms(),
            ) {
                Ok(bytes) => match write_bytes_atomically(
                    Path::new(target),
                    &bytes,
                    WriteMode::ReplaceConfirmed,
                    true,
                ) {
                    Ok(()) => {
                        *backup_passphrase = passphrase;
                        (format!("已导出加密配置文件 {target}"), false, false)
                    }
                    Err(e) => (format!("写入配置文件失败：{e}"), true, false),
                },
                Err(e) => (format!("导出失败：{e}"), true, false),
            }
        }
        BackendCmd::ImportEncryptedConfig { path, passphrase } => {
            if storage_degraded {
                return (
                    "数据库降级模式下无法恢复配置（不会写入磁盘）".into(),
                    true,
                    false,
                );
            }
            match fs::read(&path) {
                Ok(bytes) => match storage.restore_encrypted_config_with_keyring(
                    &bytes,
                    &passphrase,
                    now_ms(),
                    &known_secret_accounts,
                ) {
                    Ok(restored) => {
                        *backup_passphrase = passphrase;
                        *credentials = restored;
                        let listener_errors = apply_restored_config_live(
                            storage,
                            registry,
                            credentials,
                            shared,
                            active_listeners,
                            evt_tx,
                        )
                        .await;
                        let mut msg = String::from("已恢复配置与令牌并实时生效");
                        let mut is_err = false;
                        if !listener_errors.is_empty() {
                            is_err = true;
                            msg.push_str(&format!(
                                "；{} 个监听端口重载失败（{}）",
                                listener_errors.len(),
                                listener_errors[0]
                            ));
                        }
                        (msg, is_err, false)
                    }
                    Err(e) => (format!("导入失败：{e}"), true, false),
                },
                Err(e) => (format!("读取配置文件失败：{e}"), true, false),
            }
        }
        BackendCmd::SetWebDavAutoBackup(enabled) => {
            if storage_degraded {
                return ("数据库降级模式下无法保存自动备份设置".into(), true, false);
            }
            if let Err(e) = storage.set_setting(
                "webdav.auto_backup",
                if enabled { "true" } else { "false" },
                now_ms(),
            ) {
                return (format!("保存自动备份设置失败：{e}"), true, false);
            }
            (
                if enabled {
                    "已开启配置变更自动备份".into()
                } else {
                    "已关闭配置变更自动备份".into()
                },
                false,
                false,
            )
        }
        BackendCmd::WebDavUpload {
            url,
            username,
            password,
            passphrase,
        } => {
            if storage_degraded {
                return (
                    "数据库降级模式下配置无法持久化，已拒绝上传".into(),
                    true,
                    false,
                );
            }
            *backup_passphrase = passphrase.clone();
            let ts = now_ms();
            // 先验证整套目标与口令，并持久化密码；失败时保持旧配置不变并暂停自动备份，
            // 避免后续自动备份把新地址与旧密码混用。
            let previous_url = storage
                .get_setting("webdav.url")
                .ok()
                .flatten()
                .unwrap_or_default();
            let previous_user = storage
                .get_setting("webdav.user")
                .ok()
                .flatten()
                .unwrap_or_default();
            let previous_auto = storage
                .get_setting("webdav.auto_backup")
                .ok()
                .flatten()
                .unwrap_or_else(|| "false".into());
            if let Err(e) = storage.set_settings_atomic(
                &[
                    ("webdav.url", url.trim()),
                    ("webdav.user", username.trim()),
                    ("webdav.auto_backup", "false"),
                ],
                ts,
            ) {
                return (
                    format!("保存 WebDAV 目标配置失败，已保留旧配置：{e}"),
                    true,
                    false,
                );
            }
            if secrets::save_secret(WEBDAV_SECRET_KEY, &password).is_err() {
                let _ = storage.set_settings_atomic(
                    &[
                        ("webdav.url", &previous_url),
                        ("webdav.user", &previous_user),
                        ("webdav.auto_backup", &previous_auto),
                    ],
                    ts,
                );
                let _ = storage.pause_webdav_auto_backup(ts);
                return (
                    "WebDAV 密码写入系统密钥环失败，已回滚目标配置并暂停自动备份，未执行云端备份"
                        .into(),
                    true,
                    false,
                );
            }
            credentials.insert(WEBDAV_SECRET_KEY.into(), password.clone());
            if previous_auto == "true" {
                let _ = storage.set_settings_atomic(&[("webdav.auto_backup", "true")], ts);
            }

            let bytes = match storage.export_encrypted_config(
                &passphrase,
                "HamLogPost-Desktop",
                credentials.clone(),
                ts,
            ) {
                Ok(b) => b,
                Err(e) => return (format!("打包配置失败：{e}"), true, false),
            };
            match WebDavClient::new(url, username, password) {
                Ok(client) => match client.upload_backup(bytes).await {
                    Ok(()) => ("已成功备份配置到云端 WebDAV".into(), false, false),
                    Err(e) => (format!("云端上传失败：{e}"), true, false),
                },
                Err(e) => (format!("WebDAV 初始化失败：{e}"), true, false),
            }
        }
        BackendCmd::WebDavInspect {
            url,
            username,
            password,
        } => match WebDavClient::new(url, username, password) {
            Ok(client) => match client.download_backup().await {
                Ok(bytes) => match inspect_backup_header(&bytes) {
                    Ok(header) => {
                        if storage_degraded {
                            return (
                                "数据库降级模式下无法恢复配置，仅完成云端备份检查".into(),
                                true,
                                false,
                            );
                        }
                        let summary = format!(
                            "已获取来自 `{}` 的云端备份，请核对后点击“确认覆盖恢复”",
                            header.device_name
                        );
                        if let Ok(mut g) = shared.lock() {
                            g.pending_webdav_restore = Some(PendingWebDavRestore {
                                device_name: header.device_name,
                                exported_at_ms: header.exported_at_ms,
                                bytes,
                            });
                        }
                        (summary, false, false)
                    }
                    Err(e) => (format!("云端备份解析失败：{e}"), true, false),
                },
                Err(e) => (format!("拉取云端备份失败：{e}"), true, false),
            },
            Err(e) => (format!("WebDAV 初始化失败：{e}"), true, false),
        },
        BackendCmd::WebDavConfirmRestore { passphrase } => {
            if storage_degraded {
                return (
                    "数据库降级模式下无法恢复配置（不会写入磁盘）".into(),
                    true,
                    false,
                );
            }
            let pending = shared
                .lock()
                .ok()
                .and_then(|mut g| g.pending_webdav_restore.take());
            let Some(pending) = pending else {
                return ("请先点击“检查云端备份并恢复”".into(), true, false);
            };

            let ts = now_ms();
            let snapshot_name = format!("hamlogpost.pre_restore.{ts}.hlpconfig");
            let mut snapshot_note = String::new();
            if !passphrase.trim().is_empty() {
                let local_blob = match storage.export_encrypted_config(
                    &passphrase,
                    "HamLogPost-PreRestore-Snapshot",
                    credentials.clone(),
                    ts,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        return (
                            format!("生成恢复前本地快照失败，已中止覆盖恢复：{e}"),
                            true,
                            false,
                        );
                    }
                };
                if let Err(e) = write_bytes_atomically(
                    Path::new(&snapshot_name),
                    &local_blob,
                    WriteMode::CreateNew,
                    true,
                ) {
                    return (
                        format!("写入恢复前本地快照失败，已中止覆盖恢复：{e}"),
                        true,
                        false,
                    );
                }
                snapshot_note = format!("，已自动生成回滚快照 {snapshot_name}");
            }

            match storage.restore_encrypted_config_with_keyring(
                &pending.bytes,
                &passphrase,
                ts,
                &known_secret_accounts,
            ) {
                Ok(restored) => {
                    *backup_passphrase = passphrase;
                    *credentials = restored;
                    let listener_errors = apply_restored_config_live(
                        storage,
                        registry,
                        credentials,
                        shared,
                        active_listeners,
                        evt_tx,
                    )
                    .await;
                    let mut msg = format!(
                        "已从云端（{}）恢复配置并实时生效{snapshot_note}",
                        pending.device_name
                    );
                    let mut is_err = false;
                    if !listener_errors.is_empty() {
                        is_err = true;
                        msg.push_str(&format!(
                            "；{} 个监听端口重载失败（{}）",
                            listener_errors.len(),
                            listener_errors[0]
                        ));
                    }
                    (msg, is_err, false)
                }
                Err(e) => (format!("恢复失败：{e}"), true, false),
            }
        }
    }
}

/// 若已开启 WebDAV 自动备份且配置与口令齐备，则在配置变更后静默上传加密备份
async fn maybe_auto_backup_webdav(
    storage: &Storage,
    credentials: &BTreeMap<String, String>,
    passphrase: &str,
) -> Option<Result<(), String>> {
    let enabled = storage
        .get_setting("webdav.auto_backup")
        .ok()
        .flatten()
        .map(|v| v == "true")
        .unwrap_or(false);
    if !enabled || passphrase.trim().is_empty() {
        return None;
    }
    let url = storage.get_setting("webdav.url").ok().flatten()?;
    let user = storage
        .get_setting("webdav.user")
        .ok()
        .flatten()
        .unwrap_or_default();
    let pass = credentials
        .get(WEBDAV_SECRET_KEY)
        .cloned()
        .or_else(|| secrets::load_secret(WEBDAV_SECRET_KEY))
        .unwrap_or_default();
    if url.trim().is_empty() || pass.is_empty() {
        return None;
    }

    let blob = match storage.export_encrypted_config(
        passphrase,
        "HamLogPost-Desktop",
        credentials.clone(),
        now_ms(),
    ) {
        Ok(b) => b,
        Err(e) => return Some(Err(e.to_string())),
    };
    let client = match WebDavClient::new(url, user, pass) {
        Ok(c) => c,
        Err(e) => return Some(Err(e.to_string())),
    };
    Some(client.upload_backup(blob).await.map_err(|e| e.to_string()))
}

/// 同步外部 Wasm 插件清单与缺失二进制（MissingBinary）状态到 UI 快照
fn sync_plugin_inventory(
    storage: &Storage,
    registry: &PluginRegistry,
    shared: &Arc<Mutex<AppSnapshot>>,
) {
    for manifest in registry.list_manifests() {
        if let Err(error) =
            storage.set_plugin_supports_delete(&manifest.id, manifest.capabilities.supports_delete)
        {
            tracing::warn!(plugin_id = %manifest.id, %error, "Could not save plugin delete capability");
        }
    }
    let configured_ids: Vec<String> = storage
        .load_plugin_configs()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.plugin_id)
        .collect();
    let missing = registry.detect_missing_binaries(&configured_ids);
    let external = registry.list_external_manifests();
    if let Ok(mut g) = shared.lock() {
        g.external_plugins = external;
        g.missing_binaries = missing;
    }
}

/// 导入或云端恢复配置后：自动热重载 UDP 端口，并将最新配置回填到 UI 表单（免重启）
async fn apply_restored_config_live(
    storage: &Storage,
    registry: &PluginRegistry,
    credentials: &BTreeMap<String, String>,
    shared: &Arc<Mutex<AppSnapshot>>,
    active_listeners: &mut [ActiveListenerEntry],
    evt_tx: &mpsc::Sender<ReceivedEvent>,
) -> Vec<String> {
    sync_plugin_inventory(storage, registry, shared);
    let saved_listeners = storage.load_listener_configs().unwrap_or_default();
    let mut listener_ports = BTreeMap::new();
    let mut listener_errors = Vec::new();

    for entry in active_listeners.iter_mut() {
        // 完整恢复后若备份缺少某监听器记录，必须回到默认端口，不能沿用旧自定义端口。
        let cfg_row = saved_listeners.iter().find(|l| l.id == entry.id);
        let target_port = cfg_row.map(|l| l.port).unwrap_or(entry.default_port);
        let target_bind = cfg_row
            .map(|l| l.bind_ip.clone())
            .unwrap_or_else(|| entry.bind_ip.clone());
        listener_ports.insert(entry.id.clone(), target_port);
        let target_addr = format!("{target_bind}:{target_port}");
        let is_target_listening = matches!(
            &entry.status.state,
            ListenerState::Listening { addr } if addr == &target_addr
        );
        if !is_target_listening && let Err(e) = entry.apply_port(target_port, evt_tx).await {
            listener_errors.push(format!("{}: {e}", entry.display_name));
        }
    }

    let plugins = storage.load_plugin_configs().unwrap_or_default();
    let qcs_mode = plugins
        .iter()
        .find(|p| p.plugin_id == QCS_PLUGIN_ID)
        .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
        .unwrap_or(SitePushMode::Disabled);
    let qrz_mode = plugins
        .iter()
        .find(|p| p.plugin_id == QRZ_PLUGIN_ID)
        .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
        .unwrap_or(SitePushMode::Disabled);
    let clublog_mode = plugins
        .iter()
        .find(|p| p.plugin_id == CLUBLOG_PLUGIN_ID)
        .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
        .unwrap_or(SitePushMode::Disabled);
    let wavelog_mode = plugins
        .iter()
        .find(|p| p.plugin_id == WAVELOG_PLUGIN_ID)
        .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
        .unwrap_or(SitePushMode::Disabled);
    let webhook_mode = plugins
        .iter()
        .find(|p| p.plugin_id == WEBHOOK_PLUGIN_ID)
        .map(|p| SitePushMode::from_flags(p.enabled, p.auto_push))
        .unwrap_or(SitePushMode::Disabled);

    let qrz_api_key = credentials
        .get(QRZ_PLUGIN_ID)
        .and_then(|s| serde_json::from_str::<QrzCredentials>(s).ok())
        .map(|c| c.api_key)
        .unwrap_or_default();
    let (clublog_email, clublog_password, clublog_callsign, clublog_api_key) = credentials
        .get(CLUBLOG_PLUGIN_ID)
        .and_then(|s| serde_json::from_str::<ClubLogCredentials>(s).ok())
        .map(|c| (c.email, c.password, c.callsign, c.api_key))
        .unwrap_or_default();
    let (wavelog_base_url, wavelog_api_key, wavelog_station_id) = credentials
        .get(WAVELOG_PLUGIN_ID)
        .and_then(|s| serde_json::from_str::<WavelogCredentials>(s).ok())
        .map(|c| (c.base_url, c.api_key, c.station_profile_id))
        .unwrap_or_default();

    let qcs_creds = credentials
        .get(QCS_PLUGIN_ID)
        .and_then(|s| serde_json::from_str::<QcsCredentials>(s).ok());
    let qcs_api_base = qcs_creds
        .as_ref()
        .map(|c| c.api_base.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| QCS_DEFAULT_API_BASE.to_string());
    let qcs_pat_token = qcs_creds
        .as_ref()
        .map(|c| c.pat_token.clone())
        .unwrap_or_default();
    let qcs_station_id_text = qcs_creds
        .as_ref()
        .filter(|c| c.station_id > 0)
        .map(|c| c.station_id.to_string())
        .unwrap_or_default();
    let qcs_station_callsign = qcs_creds
        .as_ref()
        .and_then(|c| c.station_callsign.clone())
        .unwrap_or_default();

    let (webhook_url, webhook_token) = credentials
        .get(WEBHOOK_PLUGIN_ID)
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .map(|v| {
            let u = v
                .get("url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let t = v
                .get("bearer_token")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            (u, t)
        })
        .unwrap_or_default();

    let ui_state = RestoredUiState {
        global_auto_push: storage.is_global_auto_push().unwrap_or(true),
        listener_ports,
        qcs_mode,
        qcs_api_base,
        qcs_pat_token,
        qcs_station_id_text,
        qcs_station_callsign,
        qrz_mode,
        qrz_api_key,
        clublog_mode,
        clublog_email,
        clublog_password,
        clublog_callsign,
        clublog_api_key,
        wavelog_mode,
        wavelog_base_url,
        wavelog_api_key,
        wavelog_station_id,
        webhook_mode,
        webhook_url,
        webhook_token,
        webdav_url: storage
            .get_setting("webdav.url")
            .ok()
            .flatten()
            .unwrap_or_default(),
        webdav_user: storage
            .get_setting("webdav.user")
            .ok()
            .flatten()
            .unwrap_or_default(),
        webdav_pass: credentials
            .get(WEBDAV_SECRET_KEY)
            .cloned()
            .unwrap_or_default(),
        webdav_auto_backup: storage
            .get_setting("webdav.auto_backup")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false),
    };

    if let Ok(mut g) = shared.lock() {
        g.restored_seq = g.restored_seq.wrapping_add(1);
        g.restored_ui = Some(ui_state);
    }
    listener_errors
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn main() -> Result<(), cpui::Error> {
    let logo = Bitmap::from_png(LOGO_PNG_BYTES).ok();

    let (saved_preset, saved_dark) = Storage::open("hamlogpost.db")
        .ok()
        .map(|s| {
            let preset = s
                .get_setting("ui.font_preset")
                .ok()
                .flatten()
                .map(|k| FontPreset::from_key(&k))
                .unwrap_or(FontPreset::Comfortable);
            let dark = s
                .get_setting("ui.appearance")
                .ok()
                .flatten()
                .map(|v| v != "light")
                .unwrap_or(true);
            (preset, dark)
        })
        .unwrap_or((FontPreset::Comfortable, true));

    let (light_theme, dark_theme) = build_themes(saved_preset);

    let mut options = Options::new("HamLogPost · 日志驿站")
        .size(1260, 820)
        .min_size(960, 660)
        .locale(Locale::zh_cn())
        .appearance(if saved_dark {
            Appearance::Dark
        } else {
            Appearance::Light
        })
        .themes(light_theme, dark_theme);

    if let Some(icon) = logo.clone() {
        options = options.icon(icon);
    }

    cpui::run(options, HamLogPostApp::new(logo, saved_preset, saved_dark))
}
