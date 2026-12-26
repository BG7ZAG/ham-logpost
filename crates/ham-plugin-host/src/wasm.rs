use async_trait::async_trait;
use ham_plugin_api::{
    HealthCheckOutcome, HealthCheckRequest, HostHttpRequest, HostHttpResponse, PluginManifest,
    PushBatchRequest, PushBatchResponse, PushOutcome, RecordPushOutcome, SyncPlugin,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use url::Url;
use wasmtime::{Caller, Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};

const MAX_PLUGIN_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_FUEL_LIMIT: u64 = 50_000_000;
const OUT_BUFFER_CAP: usize = 512 * 1024;
const MAX_HTTP_RESPONSE_BYTES: usize = 256 * 1024;

struct RateLimiter {
    min_interval: Duration,
    last_call: Option<Instant>,
}

impl RateLimiter {
    fn new(max_rps: f64) -> Self {
        let min_interval = if max_rps > 0.0 && max_rps.is_finite() {
            Duration::from_secs_f64((1.0 / max_rps).min(60.0))
        } else {
            Duration::ZERO
        };
        Self {
            min_interval,
            last_call: None,
        }
    }

    fn acquire(&mut self) -> Duration {
        let now = Instant::now();
        if let Some(prev) = self.last_call {
            let elapsed = now.saturating_duration_since(prev);
            if elapsed < self.min_interval {
                let wait = self.min_interval - elapsed;
                self.last_call = Some(now + wait);
                return wait;
            }
        }
        self.last_call = Some(now);
        Duration::ZERO
    }
}

struct SandboxState {
    limits: StoreLimits,
    allowed_hosts: Vec<String>,
    http: reqwest::Client,
    limiter: Arc<Mutex<RateLimiter>>,
    rt_handle: Option<Handle>,
}

/// 外部 WebAssembly (.wasm) 推送插件封装
///
/// 沙箱安全边界：
/// - 无文件系统 / 无原生 Socket 权限
/// - 强制内存上限（32 MiB）与 CPU Fuel 限制（防死循环）
/// - 唯一出站网络出口 `env::host_http_request`，强制校验 `allowed_hosts` 域名白名单、超时与 `max_rps` 限流
pub struct WasmPlugin {
    engine: Engine,
    module: Module,
    manifest: PluginManifest,
    source_path: PathBuf,
    http: reqwest::Client,
    limiter: Arc<Mutex<RateLimiter>>,
}

impl WasmPlugin {
    /// 从本地 `.wasm` 文件加载并解析插件清单
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        let bytes = std::fs::read(&path_buf)
            .map_err(|e| format!("读取插件文件 `{}` 失败: {e}", path_buf.display()))?;
        Self::from_bytes(path_buf, &bytes)
    }

    /// 从 Wasm 字节码加载并校验清单（便于单元测试与校验）
    pub fn from_bytes(source_path: PathBuf, wasm_bytes: &[u8]) -> Result<Self, String> {
        let mut cfg = Config::new();
        cfg.consume_fuel(true);
        let engine = Engine::new(&cfg).map_err(|e| format!("初始化 Wasmtime 引擎失败: {e}"))?;
        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| format!("编译 Wasm 模块 `{}` 失败: {e}", source_path.display()))?;

        // 探测阶段不允许发起任何网络请求，只读取 ham_manifest
        let probe_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| e.to_string())?;
        let manifest_bytes = invoke_wasm_no_input(
            &engine,
            &module,
            "ham_manifest",
            Vec::new(),
            probe_http,
            Arc::new(Mutex::new(RateLimiter::new(10.0))),
            None,
        )?;
        let manifest: PluginManifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| format!("解析插件清单 JSON 失败: {e}"))?;

        if manifest.id.trim().is_empty() {
            return Err("插件清单缺少有效的 id".into());
        }

        let timeout_ms = manifest.permissions.timeout_ms.clamp(1_000, 60_000);
        // 禁止自动跟随 HTTP 重定向，防止恶意插件借助 302 跳转内网/非白名单域名（SSRF）
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("初始化插件 HTTP 客户端失败: {e}"))?;
        let limiter = Arc::new(Mutex::new(RateLimiter::new(manifest.permissions.max_rps)));

        Ok(Self {
            engine,
            module,
            manifest,
            source_path,
            http,
            limiter,
        })
    }

    pub fn source_path(&self) -> &Path {
        &self.source_path
    }
}

#[async_trait]
impl SyncPlugin for WasmPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn health_check(&self, req: HealthCheckRequest) -> HealthCheckOutcome {
        let input = match serde_json::to_vec(&req) {
            Ok(v) => v,
            Err(e) => {
                return HealthCheckOutcome::Unreachable {
                    reason: format!("序列化健康检查请求失败: {e}"),
                };
            }
        };

        let engine = self.engine.clone();
        let module = self.module.clone();
        let allowed = self.manifest.permissions.allowed_hosts.clone();
        let http = self.http.clone();
        let limiter = self.limiter.clone();
        let rt_handle = Handle::current();

        let res = tokio::task::spawn_blocking(move || {
            invoke_wasm_with_input(
                &engine,
                &module,
                "ham_health_check",
                &input,
                allowed,
                http,
                limiter,
                Some(rt_handle),
            )
        })
        .await;

        match res {
            Ok(Ok(bytes)) => {
                serde_json::from_slice(&bytes).unwrap_or_else(|e| HealthCheckOutcome::Unreachable {
                    reason: format!("解析插件健康检查响应失败: {e}"),
                })
            }
            Ok(Err(reason)) => HealthCheckOutcome::Unreachable { reason },
            Err(e) => HealthCheckOutcome::Unreachable {
                reason: format!("沙箱执行异常: {e}"),
            },
        }
    }

    async fn push_batch(&self, req: PushBatchRequest) -> PushBatchResponse {
        let targets: Vec<(Option<i64>, String)> = req
            .records
            .iter()
            .map(|r| (r.task_id, r.dedup_key.clone()))
            .collect();
        let input = match serde_json::to_vec(&req) {
            Ok(v) => v,
            Err(e) => {
                return fail_all(
                    targets,
                    PushOutcome::PermanentError {
                        reason: format!("序列化推送请求失败: {e}"),
                    },
                );
            }
        };

        let engine = self.engine.clone();
        let module = self.module.clone();
        let allowed = self.manifest.permissions.allowed_hosts.clone();
        let http = self.http.clone();
        let limiter = self.limiter.clone();
        let rt_handle = Handle::current();

        let res = tokio::task::spawn_blocking(move || {
            invoke_wasm_with_input(
                &engine,
                &module,
                "ham_push_batch",
                &input,
                allowed,
                http,
                limiter,
                Some(rt_handle),
            )
        })
        .await;

        match res {
            Ok(Ok(bytes)) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                fail_all(
                    targets,
                    PushOutcome::PermanentError {
                        reason: format!("解析 Wasm 插件返回结果失败: {e}"),
                    },
                )
            }),
            Ok(Err(reason)) => fail_all(
                targets,
                PushOutcome::RetryAfter {
                    delay_ms: 15_000,
                    reason,
                },
            ),
            Err(e) => fail_all(
                targets,
                PushOutcome::RetryAfter {
                    delay_ms: 15_000,
                    reason: format!("Wasm 沙箱执行中断: {e}"),
                },
            ),
        }
    }
}

fn fail_all(targets: Vec<(Option<i64>, String)>, outcome: PushOutcome) -> PushBatchResponse {
    PushBatchResponse {
        results: targets
            .into_iter()
            .map(|(task_id, dedup_key)| RecordPushOutcome {
                task_id,
                dedup_key,
                outcome: outcome.clone(),
            })
            .collect(),
    }
}

/// 严格校验目标 URL 是否符合插件声明的 `allowed_hosts` 域名白名单
pub fn is_url_allowed(raw_url: &str, allowed_hosts: &[String]) -> Result<Url, String> {
    let url = Url::parse(raw_url).map_err(|e| format!("无效 URL: {e}"))?;
    match url.scheme() {
        "https" | "http" => {}
        other => return Err(format!("禁止使用非 HTTP(S) 协议: {other}")),
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL 缺少主机名".to_string())?
        .to_ascii_lowercase();

    let allowed = allowed_hosts.iter().any(|rule| {
        let r = rule.trim().to_ascii_lowercase();
        if r.is_empty() {
            return false;
        }
        if r == "*" {
            return true;
        }
        if let Some(suffix) = r.strip_prefix("*.") {
            host == suffix || host.ends_with(&format!(".{suffix}"))
        } else {
            host == r
        }
    });

    if !allowed {
        return Err(format!("域名 `{host}` 未在插件白名单 allowed_hosts 中声明"));
    }
    Ok(url)
}

fn build_linker(engine: &Engine) -> Result<Linker<SandboxState>, String> {
    let mut linker: Linker<SandboxState> = Linker::new(engine);
    linker
        .func_wrap(
            "env",
            "host_http_request",
            |mut caller: Caller<'_, SandboxState>,
             req_ptr: i32,
             req_len: i32,
             resp_ptr: i32,
             resp_cap: i32|
             -> i32 {
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return -1;
                };
                if req_ptr < 0 || req_len < 0 || resp_ptr < 0 || resp_cap <= 0 {
                    return -2;
                }
                let mut req_buf = vec![0u8; req_len as usize];
                if mem.read(&caller, req_ptr as usize, &mut req_buf).is_err() {
                    return -3;
                }

                let response = match serde_json::from_slice::<HostHttpRequest>(&req_buf) {
                    Ok(http_req) => execute_host_http(caller.data(), http_req),
                    Err(e) => HostHttpResponse {
                        status: 0,
                        body: String::new(),
                        error: Some(format!("invalid HostHttpRequest JSON: {e}")),
                    },
                };

                let encoded = serde_json::to_vec(&response).unwrap_or_default();
                if encoded.len() > resp_cap as usize {
                    return -4;
                }
                if mem.write(&mut caller, resp_ptr as usize, &encoded).is_err() {
                    return -5;
                }
                encoded.len() as i32
            },
        )
        .map_err(|e| format!("注册宿主 host_http_request 回调失败: {e}"))?;
    Ok(linker)
}

fn execute_host_http(state: &SandboxState, req: HostHttpRequest) -> HostHttpResponse {
    let url = match is_url_allowed(&req.url, &state.allowed_hosts) {
        Ok(u) => u,
        Err(err) => {
            return HostHttpResponse {
                status: 0,
                body: String::new(),
                error: Some(err),
            };
        }
    };

    let wait = state
        .limiter
        .lock()
        .map(|mut l| l.acquire())
        .unwrap_or(Duration::ZERO);
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }

    let Some(rt) = &state.rt_handle else {
        return HostHttpResponse {
            status: 0,
            body: String::new(),
            error: Some("当前阶段禁止发起网络请求".into()),
        };
    };

    let http = state.http.clone();
    rt.block_on(async move {
        let method = reqwest::Method::from_bytes(req.method.trim().to_ascii_uppercase().as_bytes())
            .unwrap_or(reqwest::Method::POST);
        let mut builder = http.request(method, url);
        for (k, v) in req.headers {
            builder = builder.header(k, v);
        }
        if let Some(body) = req.body {
            builder = builder.body(body);
        }
        match builder.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if let Some(len) = resp.content_length()
                    && len as usize > MAX_HTTP_RESPONSE_BYTES
                {
                    return HostHttpResponse {
                        status,
                        body: String::new(),
                        error: Some(format!(
                            "response body too large (limit {MAX_HTTP_RESPONSE_BYTES} bytes)"
                        )),
                    };
                }
                match resp.bytes().await {
                    Ok(raw) if raw.len() > MAX_HTTP_RESPONSE_BYTES => HostHttpResponse {
                        status,
                        body: String::new(),
                        error: Some(format!(
                            "response body too large (limit {MAX_HTTP_RESPONSE_BYTES} bytes)"
                        )),
                    },
                    Ok(raw) => HostHttpResponse {
                        status,
                        body: String::from_utf8_lossy(&raw).into_owned(),
                        error: None,
                    },
                    Err(e) => HostHttpResponse {
                        status,
                        body: String::new(),
                        error: Some(e.to_string()),
                    },
                }
            }
            Err(e) => HostHttpResponse {
                status: 0,
                body: String::new(),
                error: Some(e.to_string()),
            },
        }
    })
}

fn create_store(
    engine: &Engine,
    allowed_hosts: Vec<String>,
    http: reqwest::Client,
    limiter: Arc<Mutex<RateLimiter>>,
    rt_handle: Option<Handle>,
) -> Result<Store<SandboxState>, String> {
    let limits = StoreLimitsBuilder::new()
        .memory_size(MAX_PLUGIN_MEMORY_BYTES)
        .build();
    let mut store = Store::new(
        engine,
        SandboxState {
            limits,
            allowed_hosts,
            http,
            limiter,
            rt_handle,
        },
    );
    store.limiter(|s| &mut s.limits);
    store
        .set_fuel(DEFAULT_FUEL_LIMIT)
        .map_err(|e| format!("设置沙箱 Fuel 限制失败: {e}"))?;
    Ok(store)
}

fn invoke_wasm_no_input(
    engine: &Engine,
    module: &Module,
    export_name: &str,
    allowed_hosts: Vec<String>,
    http: reqwest::Client,
    limiter: Arc<Mutex<RateLimiter>>,
    rt_handle: Option<Handle>,
) -> Result<Vec<u8>, String> {
    let linker = build_linker(engine)?;
    let mut store = create_store(engine, allowed_hosts, http, limiter, rt_handle)?;
    let instance = linker
        .instantiate(&mut store, module)
        .map_err(|e| format!("实例化 Wasm 插件失败: {e}"))?;

    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| "插件未导出线性内存 `memory`".to_string())?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&mut store, "ham_alloc")
        .map_err(|e| format!("插件未导出 `ham_alloc`: {e}"))?;
    let func = instance
        .get_typed_func::<(i32, i32), i32>(&mut store, export_name)
        .map_err(|e| format!("插件未导出 `{export_name}`: {e}"))?;

    let out_ptr = alloc
        .call(&mut store, OUT_BUFFER_CAP as i32)
        .map_err(|e| format!("调用 ham_alloc 失败: {e}"))?;
    let written = func
        .call(&mut store, (out_ptr, OUT_BUFFER_CAP as i32))
        .map_err(|e| format!("调用 `{export_name}` 失败: {e}"))?;
    if written < 0 || written as usize > OUT_BUFFER_CAP {
        return Err(format!("`{export_name}` 返回无效长度: {written}"));
    }

    let mut out = vec![0u8; written as usize];
    memory
        .read(&store, out_ptr as usize, &mut out)
        .map_err(|e| format!("读取插件输出内存失败: {e}"))?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn invoke_wasm_with_input(
    engine: &Engine,
    module: &Module,
    export_name: &str,
    input: &[u8],
    allowed_hosts: Vec<String>,
    http: reqwest::Client,
    limiter: Arc<Mutex<RateLimiter>>,
    rt_handle: Option<Handle>,
) -> Result<Vec<u8>, String> {
    let linker = build_linker(engine)?;
    let mut store = create_store(engine, allowed_hosts, http, limiter, rt_handle)?;
    let instance = linker
        .instantiate(&mut store, module)
        .map_err(|e| format!("实例化 Wasm 插件失败: {e}"))?;

    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| "插件未导出线性内存 `memory`".to_string())?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&mut store, "ham_alloc")
        .map_err(|e| format!("插件未导出 `ham_alloc`: {e}"))?;
    let func = instance
        .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, export_name)
        .map_err(|e| format!("插件未导出 `{export_name}`: {e}"))?;

    let in_ptr = alloc
        .call(&mut store, input.len() as i32)
        .map_err(|e| format!("调用 ham_alloc(in) 失败: {e}"))?;
    memory
        .write(&mut store, in_ptr as usize, input)
        .map_err(|e| format!("写入插件输入内存失败: {e}"))?;

    let out_ptr = alloc
        .call(&mut store, OUT_BUFFER_CAP as i32)
        .map_err(|e| format!("调用 ham_alloc(out) 失败: {e}"))?;

    let written = func
        .call(
            &mut store,
            (in_ptr, input.len() as i32, out_ptr, OUT_BUFFER_CAP as i32),
        )
        .map_err(|e| format!("调用 `{export_name}` 失败: {e}"))?;
    if written < 0 || written as usize > OUT_BUFFER_CAP {
        return Err(format!("`{export_name}` 返回无效长度: {written}"));
    }

    let mut out = vec![0u8; written as usize];
    memory
        .read(&store, out_ptr as usize, &mut out)
        .map_err(|e| format!("读取插件输出内存失败: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_allowed_hosts_whitelist_and_scheme() {
        let rules = vec!["api.qcslog.cn".to_string(), "*.clublog.org".to_string()];
        assert!(is_url_allowed("https://api.qcslog.cn/qcs/api", &rules).is_ok());
        assert!(is_url_allowed("https://sub.clublog.org/realtime.php", &rules).is_ok());
        assert!(is_url_allowed("https://evil.example.com/steal", &rules).is_err());
        assert!(is_url_allowed("file:///etc/passwd", &rules).is_err());
        assert!(is_url_allowed("http://127.0.0.1:8080/internal", &rules).is_err());
    }
}
