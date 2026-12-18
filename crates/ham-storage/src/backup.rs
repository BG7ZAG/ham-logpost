use crate::{Storage, StorageError};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::Argon2;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rand::RngCore;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const BACKUP_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListenerBackupRow {
    pub id: String,
    pub preset_id: String,
    pub display_name: String,
    pub bind_ip: String,
    pub port: u16,
    pub default_port: u16,
    pub reuse_addr: bool,
    pub decoder_mode: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginBackupRow {
    pub plugin_id: String,
    pub version: String,
    pub enabled: bool,
    pub auto_push: bool,
    pub proxy_mode: String,
}

/// 加密前的全量配置载荷（不含海量 QSO 日志，也不含 .wasm 二进制）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigBundle {
    pub app_settings: BTreeMap<String, String>,
    pub udp_listeners: Vec<ListenerBackupRow>,
    pub plugins: Vec<PluginBackupRow>,
    /// 来自系统密钥环的敏感凭据（plugin_id / "webdav" -> JSON 字符串）
    pub credentials: BTreeMap<String, String>,
}

/// `.hlpconfig` 文件外层结构（明文头便于恢复前对比时间与设备名）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedBackupEnvelope {
    pub schema_version: u32,
    pub exported_at_ms: i64,
    pub device_name: String,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

impl Storage {
    /// 导出全部配置为口令加密的 `.hlpconfig` JSON 字节
    pub fn export_encrypted_config(
        &self,
        passphrase: &str,
        device_name: &str,
        credentials: BTreeMap<String, String>,
        now_ms: i64,
    ) -> Result<Vec<u8>, StorageError> {
        if passphrase.is_empty() {
            return Err(StorageError::Backup("passphrase cannot be empty".into()));
        }
        let bundle = self.collect_config_bundle(credentials)?;
        let plaintext = serde_json::to_vec(&bundle)?;

        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; 12];
        rand::rng().fill_bytes(&mut salt);
        rand::rng().fill_bytes(&mut nonce_bytes);

        let key = derive_key(passphrase, &salt)?;
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| StorageError::Backup(format!("cipher init failed: {e}")))?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_ref())
            .map_err(|e| StorageError::Backup(format!("encrypt failed: {e}")))?;

        let envelope = EncryptedBackupEnvelope {
            schema_version: BACKUP_SCHEMA_VERSION,
            exported_at_ms: now_ms,
            device_name: device_name.to_string(),
            salt_b64: B64.encode(salt),
            nonce_b64: B64.encode(nonce_bytes),
            ciphertext_b64: B64.encode(ciphertext),
        };
        Ok(serde_json::to_vec_pretty(&envelope)?)
    }

    /// 解密并导入 `.hlpconfig`，返回解密后的凭据映射（供调用方写入系统密钥环）
    pub fn import_encrypted_config(
        &mut self,
        encrypted_bytes: &[u8],
        passphrase: &str,
        now_ms: i64,
    ) -> Result<BTreeMap<String, String>, StorageError> {
        let envelope: EncryptedBackupEnvelope = serde_json::from_slice(encrypted_bytes)?;
        if envelope.schema_version != BACKUP_SCHEMA_VERSION {
            return Err(StorageError::Backup(format!(
                "unsupported backup schema version: {}",
                envelope.schema_version
            )));
        }

        let salt = B64
            .decode(&envelope.salt_b64)
            .map_err(|e| StorageError::Backup(format!("invalid salt: {e}")))?;
        let nonce_bytes = B64
            .decode(&envelope.nonce_b64)
            .map_err(|e| StorageError::Backup(format!("invalid nonce: {e}")))?;
        let ciphertext = B64
            .decode(&envelope.ciphertext_b64)
            .map_err(|e| StorageError::Backup(format!("invalid ciphertext: {e}")))?;

        let key = derive_key(passphrase, &salt)?;
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| StorageError::Backup(format!("cipher init failed: {e}")))?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = cipher
            .decrypt(nonce, ciphertext.as_ref())
            .map_err(|_| StorageError::Backup("decryption failed: wrong passphrase or corrupted file".into()))?;

        let bundle: ConfigBundle = serde_json::from_slice(&plaintext)?;
        self.apply_config_bundle(&bundle, now_ms)?;
        Ok(bundle.credentials)
    }

    fn collect_config_bundle(
        &self,
        credentials: BTreeMap<String, String>,
    ) -> Result<ConfigBundle, StorageError> {
        let mut app_settings = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT key, value_json FROM app_settings ORDER BY key ASC")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (k, v) = row?;
                app_settings.insert(k, v);
            }
        }

        let mut udp_listeners = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, preset_id, display_name, bind_ip, port, default_port, reuse_addr, decoder_mode, enabled
                 FROM udp_listeners ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(ListenerBackupRow {
                    id: r.get(0)?,
                    preset_id: r.get(1)?,
                    display_name: r.get(2)?,
                    bind_ip: r.get(3)?,
                    port: r.get::<_, i64>(4)? as u16,
                    default_port: r.get::<_, i64>(5)? as u16,
                    reuse_addr: r.get::<_, i64>(6)? != 0,
                    decoder_mode: r.get(7)?,
                    enabled: r.get::<_, i64>(8)? != 0,
                })
            })?;
            for row in rows {
                udp_listeners.push(row?);
            }
        }

        let mut plugins = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT plugin_id, version, enabled, auto_push, proxy_mode
                 FROM plugins ORDER BY plugin_id ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(PluginBackupRow {
                    plugin_id: r.get(0)?,
                    version: r.get(1)?,
                    enabled: r.get::<_, i64>(2)? != 0,
                    auto_push: r.get::<_, i64>(3)? != 0,
                    proxy_mode: r.get(4)?,
                })
            })?;
            for row in rows {
                plugins.push(row?);
            }
        }

        Ok(ConfigBundle {
            app_settings,
            udp_listeners,
            plugins,
            credentials,
        })
    }

    fn apply_config_bundle(&mut self, bundle: &ConfigBundle, now_ms: i64) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        for (k, v) in &bundle.app_settings {
            tx.execute(
                "INSERT INTO app_settings (key, value_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
                params![k, v, now_ms],
            )?;
        }
        for l in &bundle.udp_listeners {
            tx.execute(
                "INSERT INTO udp_listeners (id, preset_id, display_name, bind_ip, port, default_port, reuse_addr, decoder_mode, enabled, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                    preset_id = excluded.preset_id,
                    display_name = excluded.display_name,
                    bind_ip = excluded.bind_ip,
                    port = excluded.port,
                    default_port = excluded.default_port,
                    reuse_addr = excluded.reuse_addr,
                    decoder_mode = excluded.decoder_mode,
                    enabled = excluded.enabled,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    l.id,
                    l.preset_id,
                    l.display_name,
                    l.bind_ip,
                    l.port as i64,
                    l.default_port as i64,
                    l.reuse_addr as i64,
                    l.decoder_mode,
                    l.enabled as i64,
                    now_ms
                ],
            )?;
        }
        for p in &bundle.plugins {
            tx.execute(
                "INSERT INTO plugins (plugin_id, version, enabled, auto_push, proxy_mode, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(plugin_id) DO UPDATE SET
                    version = excluded.version,
                    enabled = excluded.enabled,
                    auto_push = excluded.auto_push,
                    proxy_mode = excluded.proxy_mode,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    p.plugin_id,
                    p.version,
                    p.enabled as i64,
                    p.auto_push as i64,
                    p.proxy_mode,
                    now_ms
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// 仅解析明文头（用于 WebDAV 恢复前向用户展示远端备份时间与设备名）
pub fn inspect_backup_header(bytes: &[u8]) -> Result<EncryptedBackupEnvelope, StorageError> {
    Ok(serde_json::from_slice(bytes)?)
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<[u8; 32], StorageError> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| StorageError::Backup(format!("argon2 key derivation failed: {e}")))?;
    Ok(key)
}

/// WebDAV 加密配置备份客户端
pub struct WebDavClient {
    http: reqwest::Client,
    target_url: String,
    username: String,
    password: String,
}

impl WebDavClient {
    pub fn new(
        target_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, StorageError> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| StorageError::Backup(format!("http client init failed: {e}")))?;
        Ok(Self {
            http,
            target_url: target_url.into(),
            username: username.into(),
            password: password.into(),
        })
    }

    /// 上传加密配置包到 WebDAV（PUT）
    pub async fn upload_backup(&self, encrypted_bytes: Vec<u8>) -> Result<(), StorageError> {
        let resp = self
            .http
            .put(&self.target_url)
            .basic_auth(&self.username, Some(&self.password))
            .header("Content-Type", "application/json")
            .body(encrypted_bytes)
            .send()
            .await
            .map_err(|e| StorageError::Backup(format!("webdav upload failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(StorageError::Backup(format!(
                "webdav upload returned HTTP {}",
                resp.status()
            )));
        }
        Ok(())
    }

    /// 从 WebDAV 拉取加密配置包（GET）
    pub async fn download_backup(&self) -> Result<Vec<u8>, StorageError> {
        let resp = self
            .http
            .get(&self.target_url)
            .basic_auth(&self.username, Some(&self.password))
            .send()
            .await
            .map_err(|e| StorageError::Backup(format!("webdav download failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(StorageError::Backup(format!(
                "webdav download returned HTTP {}",
                resp.status()
            )));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| StorageError::Backup(format!("webdav read body failed: {e}")))?;
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_config_roundtrip_and_wrong_passphrase_rejected() {
        let src = Storage::open_in_memory().unwrap();
        src.set_global_auto_push(false, 1000).unwrap();
        src.upsert_plugin_config("clublog", "1.0.0", true, false, 1000)
            .unwrap();

        let mut creds = BTreeMap::new();
        creds.insert("clublog".into(), r#"{"api_key":"secret-123"}"#.into());

        let blob = src
            .export_encrypted_config("my-strong-pass", "BG7ZA-PC", creds, 2000)
            .unwrap();

        // 明文头可直接读取元数据
        let header = inspect_backup_header(&blob).unwrap();
        assert_eq!(header.device_name, "BG7ZA-PC");
        assert_eq!(header.exported_at_ms, 2000);

        // 错误口令必须被拒绝
        let mut dst = Storage::open_in_memory().unwrap();
        assert!(dst.import_encrypted_config(&blob, "wrong-pass", 3000).is_err());

        // 正确口令成功恢复配置与凭据
        let restored_creds = dst
            .import_encrypted_config(&blob, "my-strong-pass", 3000)
            .unwrap();
        assert_eq!(
            restored_creds.get("clublog").map(String::as_str),
            Some(r#"{"api_key":"secret-123"}"#)
        );
        assert!(!dst.is_global_auto_push().unwrap());
    }
}
