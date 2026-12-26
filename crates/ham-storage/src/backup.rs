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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    /// 完整恢复：本机配置切换为备份中的配置
    Replace,
    /// 合并恢复：保留备份中未包含的本地配置
    Merge,
}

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

    /// 解密并导入 `.hlpconfig`（默认完整恢复，使本机配置与备份一致），返回解密后的凭据映射
    pub fn import_encrypted_config(
        &mut self,
        encrypted_bytes: &[u8],
        passphrase: &str,
        now_ms: i64,
    ) -> Result<BTreeMap<String, String>, StorageError> {
        self.import_encrypted_config_with_mode(
            encrypted_bytes,
            passphrase,
            now_ms,
            RestoreMode::Replace,
        )
    }

    pub fn import_encrypted_config_with_mode(
        &mut self,
        encrypted_bytes: &[u8],
        passphrase: &str,
        now_ms: i64,
        mode: RestoreMode,
    ) -> Result<BTreeMap<String, String>, StorageError> {
        let bundle = decrypt_config_bundle(encrypted_bytes, passphrase)?;
        self.apply_config_bundle(&bundle, now_ms, mode)?.commit()?;
        Ok(bundle.credentials)
    }

    /// Restore desktop settings and their keyring credentials together.
    pub fn restore_encrypted_config_with_keyring(
        &mut self,
        encrypted_bytes: &[u8],
        passphrase: &str,
        now_ms: i64,
        known_accounts: &[String],
    ) -> Result<BTreeMap<String, String>, StorageError> {
        const WEBDAV_ACCOUNT: &str = "webdav-password";
        let mut bundle = decrypt_config_bundle(encrypted_bytes, passphrase)?;
        if !known_accounts
            .iter()
            .any(|account| account == WEBDAV_ACCOUNT)
        {
            bundle.credentials.remove(WEBDAV_ACCOUNT);
        }
        let mut updates = bundle.credentials.clone();
        bundle.credentials.retain(|_, value| !value.is_empty());
        for account in known_accounts {
            updates.entry(account.clone()).or_default();
        }

        let tx = self.apply_config_bundle(&bundle, now_ms, RestoreMode::Replace)?;
        crate::secrets::with_restored_secrets(&updates, || {
            tx.commit()?;
            Ok(())
        })?;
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
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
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

    fn apply_config_bundle(
        &mut self,
        bundle: &ConfigBundle,
        now_ms: i64,
        mode: RestoreMode,
    ) -> Result<rusqlite::Transaction<'_>, StorageError> {
        let tx = self.conn.transaction()?;
        if mode == RestoreMode::Replace {
            tx.execute("DELETE FROM app_settings", [])?;
            tx.execute("DELETE FROM udp_listeners", [])?;
            // plugins 被 sync_outbox 外键级联引用，不能删除插件行；改为全部停用，
            // 再由备份中的插件配置覆盖恢复，从而保留历史 Outbox 记录。
            tx.execute("UPDATE plugins SET enabled = 0, auto_push = 0", [])?;
        }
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
        Ok(tx)
    }
}

fn decrypt_config_bundle(
    encrypted_bytes: &[u8],
    passphrase: &str,
) -> Result<ConfigBundle, StorageError> {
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
    if salt.len() < 8 {
        return Err(StorageError::Backup(format!(
            "invalid salt length: expected >= 8 bytes, got {}",
            salt.len()
        )));
    }
    let nonce_bytes = B64
        .decode(&envelope.nonce_b64)
        .map_err(|e| StorageError::Backup(format!("invalid nonce: {e}")))?;
    if nonce_bytes.len() != 12 {
        return Err(StorageError::Backup(format!(
            "invalid nonce length: expected 12 bytes, got {}",
            nonce_bytes.len()
        )));
    }
    let ciphertext = B64
        .decode(&envelope.ciphertext_b64)
        .map_err(|e| StorageError::Backup(format!("invalid ciphertext: {e}")))?;

    let key = derive_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| StorageError::Backup(format!("cipher init failed: {e}")))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let plaintext = cipher.decrypt(nonce, ciphertext.as_ref()).map_err(|_| {
        StorageError::Backup("decryption failed: wrong passphrase or corrupted file".into())
    })?;

    let bundle: ConfigBundle = serde_json::from_slice(&plaintext)?;
    if bundle.credentials.keys().any(|key| {
        key != "webdav-password"
            && (key != key.trim() || !Storage::is_valid_plugin_credential_key(key))
    }) {
        return Err(StorageError::Backup("备份包含非法凭据键".into()));
    }
    Ok(bundle)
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

const MAX_WEBDAV_BACKUP_BYTES: usize = 16 * 1024 * 1024;

impl WebDavClient {
    pub fn new(
        target_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, StorageError> {
        let target_url = target_url.into();
        let trimmed = target_url.trim();
        if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
            return Err(StorageError::Backup(
                "WebDAV URL 必须以 https:// 或 http:// 开头".into(),
            ));
        }
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| StorageError::Backup(format!("http client init failed: {e}")))?;
        Ok(Self {
            http,
            target_url: trimmed.to_string(),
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

    /// 从 WebDAV 拉取加密配置包（GET，带体积上限防 OOM）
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
        if let Some(len) = resp.content_length()
            && len as usize > MAX_WEBDAV_BACKUP_BYTES
        {
            return Err(StorageError::Backup(format!(
                "webdav backup exceeds max allowed size ({MAX_WEBDAV_BACKUP_BYTES} bytes)"
            )));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| StorageError::Backup(format!("webdav read body failed: {e}")))?;
        if bytes.len() > MAX_WEBDAV_BACKUP_BYTES {
            return Err(StorageError::Backup(format!(
                "webdav backup exceeds max allowed size ({MAX_WEBDAV_BACKUP_BYTES} bytes)"
            )));
        }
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
        assert!(
            dst.import_encrypted_config(&blob, "wrong-pass", 3000)
                .is_err()
        );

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

    #[test]
    fn invalid_credential_key_leaves_local_settings_unchanged() {
        let source = Storage::open_in_memory().unwrap();
        let backup = source
            .export_encrypted_config(
                "test-passphrase",
                "test-device",
                BTreeMap::from([(" webdav-password ".into(), "new value".into())]),
                1000,
            )
            .unwrap();
        let mut destination = Storage::open_in_memory().unwrap();
        destination
            .set_setting("local.only", "keep-me", 1000)
            .unwrap();

        let result = destination.restore_encrypted_config_with_keyring(
            &backup,
            "test-passphrase",
            2000,
            &[],
        );
        assert!(
            matches!(result, Err(StorageError::Backup(message)) if message.contains("非法凭据键"))
        );
        assert_eq!(
            destination.get_setting("local.only").unwrap().as_deref(),
            Some("keep-me")
        );
    }

    #[test]
    fn replace_restore_keeps_outbox_history_and_disables_unbacked_plugins() {
        let src = Storage::open_in_memory().unwrap();
        let blob = src
            .export_encrypted_config("backup-pass", "PC-A", BTreeMap::new(), 1000)
            .unwrap();

        let mut dst = Storage::open_in_memory().unwrap();
        dst.upsert_plugin_config("local-only", "1.0.0", true, true, 1000)
            .unwrap();
        let qso: ham_core::QsoRecord = serde_json::from_value(serde_json::json!({
            "callsign": "TEST1",
            "station_callsign": "TEST2",
            "qso_date_utc": "20261223",
            "time_on_utc": "080101",
            "band": "20M",
            "mode": "CW",
            "source_app": "test",
            "extra_adif": {}
        }))
        .unwrap();
        dst.upsert_qso_and_enqueue(&qso, ham_core::SyncEventType::Upsert, 1000)
            .unwrap();
        dst.set_global_auto_push(false, 1100).unwrap();

        // 完整覆盖恢复：设置回到备份默认值，但推送历史/队列不能被外键级联清空
        dst.import_encrypted_config_with_mode(&blob, "backup-pass", 2000, RestoreMode::Replace)
            .unwrap();
        assert!(dst.is_global_auto_push().unwrap());
        let outbox_rows: i64 = dst
            .conn
            .query_row("SELECT COUNT(*) FROM sync_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outbox_rows, 1);
        let (enabled, auto_push): (i64, i64) = dst
            .conn
            .query_row(
                "SELECT enabled, auto_push FROM plugins WHERE plugin_id = 'local-only'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((enabled, auto_push), (0, 0));
    }

    #[test]
    fn merge_restore_preserves_local_settings_and_plugins() {
        let src = Storage::open_in_memory().unwrap();
        src.set_global_auto_push(false, 1000).unwrap();
        src.upsert_plugin_config("shared", "1.0.0", true, false, 1000)
            .unwrap();
        let blob = src
            .export_encrypted_config("merge-pass", "PC-A", BTreeMap::new(), 1000)
            .unwrap();

        let mut dst = Storage::open_in_memory().unwrap();
        dst.set_global_auto_push(true, 1000).unwrap();
        dst.set_setting("local.only", "keep-me", 1000).unwrap();
        dst.upsert_plugin_config("local-only", "1.0.0", true, true, 1000)
            .unwrap();

        dst.import_encrypted_config_with_mode(&blob, "merge-pass", 2000, RestoreMode::Merge)
            .unwrap();
        // 备份包含的键被覆盖
        assert!(!dst.is_global_auto_push().unwrap());
        // 本地独有键与插件保留
        assert_eq!(
            dst.get_setting("local.only").unwrap().as_deref(),
            Some("keep-me")
        );
        let plugins = dst.load_plugin_configs().unwrap();
        assert!(
            plugins
                .iter()
                .any(|p| p.plugin_id == "local-only" && p.enabled)
        );
    }

    #[test]
    fn malformed_nonce_and_salt_return_error_without_panic() {
        let mut dst = Storage::open_in_memory().unwrap();
        let bad_nonce = serde_json::to_vec(&EncryptedBackupEnvelope {
            schema_version: BACKUP_SCHEMA_VERSION,
            exported_at_ms: 1000,
            device_name: "evil".into(),
            salt_b64: B64.encode([1u8; 16]),
            nonce_b64: B64.encode([2u8; 4]), // 非 12 字节，修复前会直接 panic
            ciphertext_b64: B64.encode([3u8; 32]),
        })
        .unwrap();
        assert!(
            dst.import_encrypted_config(&bad_nonce, "pass", 2000)
                .is_err()
        );

        let short_salt = serde_json::to_vec(&EncryptedBackupEnvelope {
            schema_version: BACKUP_SCHEMA_VERSION,
            exported_at_ms: 1000,
            device_name: "evil".into(),
            salt_b64: B64.encode([1u8; 2]),
            nonce_b64: B64.encode([2u8; 12]),
            ciphertext_b64: B64.encode([3u8; 32]),
        })
        .unwrap();
        assert!(
            dst.import_encrypted_config(&short_salt, "pass", 2000)
                .is_err()
        );
        assert!(WebDavClient::new("file:///etc/passwd", "u", "p").is_err());
    }
}
