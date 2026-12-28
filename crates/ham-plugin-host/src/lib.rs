pub mod adif;
pub mod clublog;
pub mod qcs;
pub mod qrz;
pub mod wasm;
pub mod wavelog;
pub mod webhook;

pub use adif::qso_dto_to_adif;
pub use clublog::{CLUBLOG_PLUGIN_ID, ClubLogCredentials, ClubLogPlugin};
pub use qcs::{QCS_DEFAULT_API_BASE, QCS_PLUGIN_ID, QcsCredentials, QcsPlugin, QcsStationItem};
pub use qrz::{QRZ_PLUGIN_ID, QrzCredentials, QrzPlugin};
pub use wasm::{WasmPlugin, is_url_allowed};
pub use wavelog::{WAVELOG_PLUGIN_ID, WavelogCredentials, WavelogPlugin};
pub use webhook::WebhookPlugin;

use ham_plugin_api::{PluginManifest, PushOutcome, QsoDto, RecordPushOutcome, SyncPlugin};

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};
use thiserror::Error;
use tracing::warn;

/// 操作员可以使用其他台站。比较完整呼号（含前后缀），只补填推送副本。
fn station_call(record: &QsoDto, configured: Option<&str>) -> Result<String, String> {
    let logged = record
        .station_callsign
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let configured = configured.map(str::trim).filter(|s| !s.is_empty());
    match (logged, configured) {
        (Some(source), Some(target)) if !source.eq_ignore_ascii_case(target) => Err(format!(
            "日志本台呼号 {source} 与站点配置呼号 {target} 不一致，请核对台站后重推"
        )),
        (Some(call), _) | (None, Some(call)) => Ok(call.to_ascii_uppercase()),
        (None, None) => Err("缺少本台呼号，请在日志软件或支持台站配置的插件中补充后重推".into()),
    }
}

fn station_records(
    records: Vec<QsoDto>,
    configured: Option<&str>,
    results: &mut Vec<RecordPushOutcome>,
) -> Vec<QsoDto> {
    records
        .into_iter()
        .filter_map(|mut record| match station_call(&record, configured) {
            Ok(call) => {
                record.station_callsign = Some(call);
                Some(record)
            }
            Err(reason) => {
                results.push(RecordPushOutcome {
                    task_id: record.task_id,
                    dedup_key: record.dedup_key,
                    outcome: PushOutcome::PermanentError { reason },
                });
                None
            }
        })
        .collect()
}

#[derive(Debug, Error)]
pub enum PluginHostError {
    #[error("plugin `{0}` not found")]
    NotFound(String),
}

#[derive(Debug, Clone, Default)]
pub struct WasmLoadReport {
    pub loaded: Vec<PluginManifest>,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct RegistryInner {
    plugins: BTreeMap<String, Arc<dyn SyncPlugin>>,
    external_ids: HashSet<String>,
}

/// 线程安全的插件注册表句柄（可在 UI 主循环与后台同步任务间共享）
#[derive(Clone, Default)]
pub struct PluginRegistry {
    inner: Arc<RwLock<RegistryInner>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, plugin: Arc<dyn SyncPlugin>) {
        let mut g = self.inner.write().unwrap();
        let id = plugin.manifest().id.clone();
        g.plugins.insert(id, plugin);
    }

    /// 注册外部 Wasm 插件；禁止覆盖内置插件 ID，并校验插件清单安全性
    pub fn register_external(&self, plugin: Arc<dyn SyncPlugin>) -> Result<(), String> {
        let mut g = self.inner.write().unwrap();
        let manifest = plugin.manifest();
        validate_external_manifest(manifest, &g.plugins)?;
        let id = manifest.id.clone();
        g.external_ids.insert(id.clone());
        g.plugins.insert(id, plugin);
        Ok(())
    }

    /// 预留的宿主服务名称：外部插件不得使用，以免与 WebDAV 等宿主凭据命名空间冲突
    pub const RESERVED_EXTERNAL_IDS: &'static [&'static str] = &["webdav-password"];

    pub fn is_reserved_external_id(id: &str) -> bool {
        Self::RESERVED_EXTERNAL_IDS
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(id.trim()))
    }

    pub fn get(&self, plugin_id: &str) -> Result<Arc<dyn SyncPlugin>, PluginHostError> {
        self.inner
            .read()
            .unwrap()
            .plugins
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| PluginHostError::NotFound(plugin_id.to_string()))
    }

    pub fn contains(&self, plugin_id: &str) -> bool {
        self.inner.read().unwrap().plugins.contains_key(plugin_id)
    }

    pub fn is_external(&self, plugin_id: &str) -> bool {
        self.inner.read().unwrap().external_ids.contains(plugin_id)
    }

    pub fn list_manifests(&self) -> Vec<PluginManifest> {
        self.inner
            .read()
            .unwrap()
            .plugins
            .values()
            .map(|p| p.manifest().clone())
            .collect()
    }

    pub fn list_external_manifests(&self) -> Vec<PluginManifest> {
        let g = self.inner.read().unwrap();
        g.plugins
            .iter()
            .filter(|(id, _)| g.external_ids.contains(*id))
            .map(|(_, p)| p.manifest().clone())
            .collect()
    }

    /// 扫描指定目录下的所有 `.wasm` 插件并加载注册（单个插件损坏不会影响主程序）
    pub fn load_wasm_dir(&self, dir: impl AsRef<Path>) -> WasmLoadReport {
        let mut report = WasmLoadReport::default();
        let dir = dir.as_ref();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return report;
        };

        let mut paths: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wasm"))
            .collect();
        paths.sort();

        let mut seen_ids = HashSet::new();
        let mut loaded_plugins: Vec<Arc<dyn SyncPlugin>> = Vec::new();
        {
            let g = self.inner.read().unwrap();
            // 第一轮校验只针对内置插件；旧的已加载外部插件将在下方被替换
            let builtins: BTreeMap<String, Arc<dyn SyncPlugin>> = g
                .plugins
                .iter()
                .filter(|(id, _)| !g.external_ids.contains(*id))
                .map(|(id, p)| (id.clone(), p.clone()))
                .collect();
            for path in paths {
                match WasmPlugin::from_file(&path) {
                    Ok(plugin) => {
                        let manifest = plugin.manifest().clone();
                        if !seen_ids.insert(manifest.id.clone()) {
                            report.errors.push(format!(
                                "{}: 插件 ID `{}` 重复（已忽略后加载的副本）",
                                path.display(),
                                manifest.id
                            ));
                            continue;
                        }
                        if let Err(err) = validate_external_manifest(&manifest, &builtins) {
                            report.errors.push(format!("{}: {err}", path.display()));
                            continue;
                        }
                        loaded_plugins.push(Arc::new(plugin));
                    }
                    Err(err) => {
                        warn!("failed to load wasm plugin {}: {err}", path.display());
                        report.errors.push(format!("{}: {err}", path.display()));
                    }
                }
            }
        }

        // 重新扫描时先移除旧的已加载外部插件，避免删除文件后继续保留幽灵插件
        {
            let mut g = self.inner.write().unwrap();
            let old_external: Vec<String> = g.external_ids.iter().cloned().collect();
            for id in old_external {
                g.plugins.remove(&id);
            }
            g.external_ids.clear();
            for plugin in loaded_plugins {
                let manifest = plugin.manifest();
                if let Err(err) = validate_external_manifest(manifest, &g.plugins) {
                    report.errors.push(format!("插件 `{}`: {err}", manifest.id));
                    continue;
                }
                let manifest = manifest.clone();
                let id = manifest.id.clone();
                g.external_ids.insert(id.clone());
                g.plugins.insert(id, plugin);
                report.loaded.push(manifest);
            }
        }
        report
    }

    /// 识别数据库中已配置但本地缺少对应插件实现/二进制文件的插件 ID（MissingBinary）
    pub fn detect_missing_binaries(&self, configured_ids: &[String]) -> Vec<String> {
        let g = self.inner.read().unwrap();
        configured_ids
            .iter()
            .filter(|id| !g.plugins.contains_key(id.as_str()))
            .cloned()
            .collect()
    }
}

/// 校验外部 Wasm 插件清单：兼容 API 版本、ID 安全、白名单不能为通配符 `*`
fn validate_external_manifest(
    manifest: &PluginManifest,
    existing: &BTreeMap<String, Arc<dyn SyncPlugin>>,
) -> Result<(), String> {
    let id = manifest.id.trim();
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!(
            "非法插件 ID `{}`（仅允许小写字母、数字、- 与 _，长度 1~64）",
            manifest.id
        ));
    }
    if id != manifest.id {
        return Err("插件 ID 不能包含前后空白".into());
    }
    // 同一 API 主版本才允许加载，防止未来不兼容插件破坏宿主协议
    let expected_major = ham_plugin_api::PLUGIN_API_VERSION
        .split('.')
        .next()
        .unwrap_or("1");
    if manifest.api_version.trim().split('.').next() != Some(expected_major) {
        return Err(format!(
            "插件 API 版本不兼容：要求 {}.x，实际 {}",
            expected_major, manifest.api_version
        ));
    }
    if existing.contains_key(id) {
        return Err(format!("插件 ID `{id}` 与内置插件冲突（禁止覆盖内置插件）"));
    }
    if PluginRegistry::is_reserved_external_id(id) {
        return Err(format!(
            "插件 ID `{id}` 为宿主服务保留名称，禁止用于外部插件"
        ));
    }
    if manifest
        .permissions
        .allowed_hosts
        .iter()
        .any(|h| h.trim() == "*")
    {
        return Err("外部 Wasm 插件禁止声明通配符域名白名单 `*`，请显式列出允许访问的域名".into());
    }
    for host in &manifest.permissions.allowed_hosts {
        let h = host.trim().to_ascii_lowercase();
        if h.is_empty() || h.contains('/') || h.contains(':') || h.contains('@') {
            return Err(format!(
                "非法 allowed_hosts 规则 `{host}`（只允许域名或 *.domain）"
            ));
        }
    }
    if !manifest.permissions.max_rps.is_finite()
        || manifest.permissions.max_rps <= 0.0
        || manifest.permissions.max_rps > 100.0
    {
        return Err("插件 max_rps 必须在 (0, 100] 范围内".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ham_plugin_api::{
        HealthCheckOutcome, HealthCheckRequest, PluginCapabilities, PluginPermissions,
        PushBatchRequest, PushBatchResponse,
    };

    struct WithManifest(PluginManifest);

    #[async_trait]
    impl SyncPlugin for WithManifest {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }
        async fn health_check(&self, _: HealthCheckRequest) -> HealthCheckOutcome {
            HealthCheckOutcome::Ok { detail: None }
        }
        async fn push_batch(&self, _: PushBatchRequest) -> PushBatchResponse {
            PushBatchResponse {
                results: Vec::new(),
            }
        }
    }

    fn manifest(id: &str, api: &str, hosts: Vec<&str>) -> PluginManifest {
        PluginManifest {
            id: id.into(),
            name: "Dummy".into(),
            version: "1.0.0".into(),
            api_version: api.into(),
            capabilities: PluginCapabilities {
                supports_upsert: true,
                supports_delete: false,
                supports_batch: false,
                max_batch_size: 1,
            },
            permissions: PluginPermissions {
                allowed_hosts: hosts.into_iter().map(String::from).collect(),
                timeout_ms: 5000,
                max_rps: 2.0,
            },
        }
    }

    #[test]
    fn external_manifest_validation_blocks_reserved_ids_wildcard_and_wrong_api() {
        let empty = BTreeMap::new();
        assert!(
            validate_external_manifest(
                &manifest("my-plugin", "1.0.0", vec!["example.com"]),
                &empty
            )
            .is_ok()
        );
        assert!(
            validate_external_manifest(&manifest("qcs-pat", "1.0.0", vec!["example.com"]), &empty)
                .is_ok()
        );
        assert!(
            validate_external_manifest(&manifest("Bad ID", "1.0.0", vec!["example.com"]), &empty)
                .is_err()
        );
        assert!(
            validate_external_manifest(
                &manifest("webdav-password", "1.0.0", vec!["example.com"]),
                &empty
            )
            .is_err()
        );
        assert!(
            validate_external_manifest(&manifest("ok-id", "2.0.0", vec!["example.com"]), &empty)
                .is_err()
        );
        assert!(
            validate_external_manifest(&manifest("ok-id", "1.0.0", vec!["*"]), &empty).is_err()
        );
        assert!(
            validate_external_manifest(&manifest("ok-id", "1.0.0", vec!["bad/host"]), &empty)
                .is_err()
        );
    }

    #[test]
    fn registry_blocks_external_override_of_builtin() {
        let registry = PluginRegistry::new();
        registry.register(Arc::new(WithManifest(manifest(
            "qcs-pat",
            "1.0.0",
            vec!["api.qcslog.cn"],
        ))));
        assert!(
            registry
                .register_external(Arc::new(WithManifest(manifest(
                    "qcs-pat",
                    "1.0.0",
                    vec!["api.qcslog.cn"]
                ))))
                .is_err()
        );
        assert!(
            registry
                .register_external(Arc::new(WithManifest(manifest(
                    "third-party",
                    "1.0.0",
                    vec!["example.com"]
                ))))
                .is_ok()
        );
    }
}
