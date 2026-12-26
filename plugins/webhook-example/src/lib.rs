//! HamLogPost 外部 WebAssembly 插件参考实现（ABI v1）
//!
//! 编译方式：
//!   rustup target add wasm32-unknown-unknown
//!   cargo build --release --target wasm32-unknown-unknown
//!
//! 编译完成后将 `target/wasm32-unknown-unknown/release/webhook_example.wasm`
//! 复制到 HamLogPost 同级 `plugins/` 目录，在桌面端点击“扫描 plugins/ 目录”即可加载。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::slice;

unsafe extern "C" {
    /// 宿主唯一网络出口（强制域名白名单、超时与限速管控）
    fn host_http_request(req_ptr: i32, req_len: i32, resp_ptr: i32, resp_cap: i32) -> i32;
}

#[derive(Serialize)]
struct PluginManifest {
    id: &'static str,
    name: &'static str,
    version: &'static str,
    api_version: &'static str,
    capabilities: PluginCapabilities,
    permissions: PluginPermissions,
}

#[derive(Serialize)]
struct PluginCapabilities {
    supports_upsert: bool,
    supports_delete: bool,
    supports_batch: bool,
    max_batch_size: usize,
}

#[derive(Serialize)]
struct PluginPermissions {
    allowed_hosts: Vec<&'static str>,
    timeout_ms: u64,
    max_rps: f64,
}

#[derive(Deserialize)]
struct Credentials {
    url: String,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Deserialize)]
struct HealthCheckRequest {
    credentials_json: String,
}

#[derive(Serialize)]
enum HealthCheckOutcome {
    Ok { detail: Option<String> },
    AuthError { reason: String },
    Unreachable { reason: String },
}

#[derive(Deserialize)]
struct PushBatchRequest {
    records: Vec<serde_json::Value>,
    credentials_json: String,
}

#[derive(Serialize)]
struct PushBatchResponse {
    results: Vec<RecordPushOutcome>,
}

#[derive(Serialize)]
struct RecordPushOutcome {
    task_id: Option<i64>,
    dedup_key: String,
    outcome: PushOutcome,
}

#[derive(Serialize, Clone)]
enum PushOutcome {
    Synced { remote_ref_id: Option<String> },
    RetryAfter { delay_ms: u64, reason: String },
    AuthError { reason: String },
    PermanentError { reason: String },
}

#[derive(Serialize)]
struct HostHttpRequest {
    method: String,
    url: String,
    headers: BTreeMap<String, String>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct HostHttpResponse {
    status: u16,
    #[serde(default)]
    body: String,
    #[serde(default)]
    error: Option<String>,
}

#[unsafe(no_mangle)]
pub extern "C" fn ham_alloc(len: i32) -> i32 {
    if len <= 0 {
        return 0;
    }
    let mut buf = Vec::<u8>::with_capacity(len as usize);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn ham_manifest(out_ptr: i32, out_cap: i32) -> i32 {
    let manifest = PluginManifest {
        id: "webhook-wasm-example",
        name: "Wasm Webhook 示例插件",
        version: env!("CARGO_PKG_VERSION"),
        api_version: "1.0.0",
        capabilities: PluginCapabilities {
            supports_upsert: true,
            supports_delete: false,
            supports_batch: true,
            max_batch_size: 20,
        },
        permissions: PluginPermissions {
            // 生产插件请收窄为具体目标域名，如 vec!["api.example.com"]
            allowed_hosts: vec!["httpbin.org", "example.com"],
            timeout_ms: 10_000,
            max_rps: 2.0,
        },
    };
    write_json(&manifest, out_ptr, out_cap)
}

#[unsafe(no_mangle)]
pub extern "C" fn ham_health_check(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32 {
    let input = read_slice(req_ptr, req_len);
    let outcome = match serde_json::from_slice::<HealthCheckRequest>(input)
        .ok()
        .and_then(|r| serde_json::from_str::<Credentials>(&r.credentials_json).ok())
        .filter(|c| !c.url.trim().is_empty())
    {
        None => HealthCheckOutcome::AuthError {
            reason: r#"请提供凭据 JSON，例如 {"url":"https://httpbin.org/post"}"#.into(),
        },
        Some(creds) => {
            let mut headers = BTreeMap::new();
            if let Some(tok) = creds.token.filter(|t| !t.trim().is_empty()) {
                headers.insert("Authorization".into(), format!("Bearer {tok}"));
            }
            match call_host_http(&HostHttpRequest {
                method: "GET".into(),
                url: creds.url,
                headers,
                body: None,
            }) {
                Ok(resp) if (200..300).contains(&resp.status) || resp.status == 405 => {
                    HealthCheckOutcome::Ok {
                        detail: Some(format!("HTTP {}", resp.status)),
                    }
                }
                Ok(resp) if resp.status == 401 || resp.status == 403 => {
                    HealthCheckOutcome::AuthError {
                        reason: format!("鉴权失败 HTTP {}", resp.status),
                    }
                }
                Ok(resp) => HealthCheckOutcome::Unreachable {
                    reason: resp
                        .error
                        .unwrap_or_else(|| format!("HTTP {} {}", resp.status, resp.body)),
                },
                Err(reason) => HealthCheckOutcome::Unreachable { reason },
            }
        }
    };
    write_json(&outcome, out_ptr, out_cap)
}

#[unsafe(no_mangle)]
pub extern "C" fn ham_push_batch(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32 {
    let input = read_slice(req_ptr, req_len);
    let Ok(req) = serde_json::from_slice::<PushBatchRequest>(input) else {
        return -1;
    };

    let targets: Vec<(Option<i64>, String)> = req
        .records
        .iter()
        .map(|r| {
            (
                r.get("task_id").and_then(|v| v.as_i64()),
                r.get("dedup_key")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();

    let outcome = match serde_json::from_str::<Credentials>(&req.credentials_json) {
        Ok(creds) if !creds.url.trim().is_empty() => {
            let mut headers = BTreeMap::new();
            headers.insert("Content-Type".into(), "application/json".into());
            if let Some(tok) = creds.token.filter(|t| !t.trim().is_empty()) {
                headers.insert("Authorization".into(), format!("Bearer {tok}"));
            }
            let body = serde_json::to_string(&req.records).unwrap_or_else(|_| "[]".into());
            match call_host_http(&HostHttpRequest {
                method: "POST".into(),
                url: creds.url,
                headers,
                body: Some(body),
            }) {
                Ok(resp) if (200..300).contains(&resp.status) => PushOutcome::Synced {
                    remote_ref_id: None,
                },
                Ok(resp) if resp.status == 401 || resp.status == 403 => PushOutcome::AuthError {
                    reason: format!("HTTP {}", resp.status),
                },
                Ok(resp) if resp.status == 429 || resp.status >= 500 || resp.status == 0 => {
                    PushOutcome::RetryAfter {
                        delay_ms: 10_000,
                        reason: resp
                            .error
                            .unwrap_or_else(|| format!("HTTP {}", resp.status)),
                    }
                }
                Ok(resp) => PushOutcome::PermanentError {
                    reason: format!("HTTP {}", resp.status),
                },
                Err(reason) => PushOutcome::RetryAfter {
                    delay_ms: 10_000,
                    reason,
                },
            }
        }
        _ => PushOutcome::AuthError {
            reason: "缺少有效的 url 凭据".into(),
        },
    };

    let response = PushBatchResponse {
        results: targets
            .into_iter()
            .map(|(task_id, dedup_key)| RecordPushOutcome {
                task_id,
                dedup_key,
                outcome: outcome.clone(),
            })
            .collect(),
    };
    write_json(&response, out_ptr, out_cap)
}

fn call_host_http(req: &HostHttpRequest) -> Result<HostHttpResponse, String> {
    let req_bytes = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    let mut resp_buf = vec![0u8; 64 * 1024];
    let n = unsafe {
        host_http_request(
            req_bytes.as_ptr() as i32,
            req_bytes.len() as i32,
            resp_buf.as_mut_ptr() as i32,
            resp_buf.len() as i32,
        )
    };
    if n < 0 {
        return Err(format!("host_http_request returned error code {n}"));
    }
    serde_json::from_slice(&resp_buf[..n as usize]).map_err(|e| e.to_string())
}

fn read_slice<'a>(ptr: i32, len: i32) -> &'a [u8] {
    if ptr <= 0 || len <= 0 {
        return &[];
    }
    unsafe { slice::from_raw_parts(ptr as *const u8, len as usize) }
}

fn write_json<T: Serialize>(value: &T, out_ptr: i32, out_cap: i32) -> i32 {
    let Ok(bytes) = serde_json::to_vec(value) else {
        return -1;
    };
    if out_ptr <= 0 || out_cap < bytes.len() as i32 {
        return -2;
    }
    unsafe {
        let dst = slice::from_raw_parts_mut(out_ptr as *mut u8, bytes.len());
        dst.copy_from_slice(&bytes);
    }
    bytes.len() as i32
}
