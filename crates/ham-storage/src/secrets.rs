use crate::StorageError;
use keyring::{Entry, Error};
use std::collections::BTreeMap;

const SERVICE_NAME: &str = "HamLogPost";

/// 使用操作系统密钥环持久化敏感凭据（Windows Credential Manager / macOS Keychain / Linux Secret Service）
pub fn save_secret(account: &str, value: &str) -> Result<(), String> {
    let entry = Entry::new(SERVICE_NAME, account).map_err(|e| e.to_string())?;
    if value.is_empty() {
        match entry.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    } else {
        entry.set_password(value).map_err(|e| e.to_string())
    }
}

pub(crate) fn with_restored_secrets(
    updates: &BTreeMap<String, String>,
    commit: impl FnOnce() -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    restore_secrets(
        updates,
        |account| match Entry::new(SERVICE_NAME, account)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(Error::NoEntry) => Ok(None),
            Err(error) => Err(error),
        },
        save_secret,
        commit,
    )
}

fn restore_secrets<E: std::fmt::Display>(
    updates: &BTreeMap<String, String>,
    read: impl Fn(&str) -> Result<Option<String>, E>,
    write: impl Fn(&str, &str) -> Result<(), String>,
    commit: impl FnOnce() -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut changes = Vec::new();
    for (account, value) in updates {
        let original = read(account).map_err(|error| {
            StorageError::Backup(format!("读取系统密钥环凭据 {account} 失败：{error}"))
        })?;
        if original.as_deref().unwrap_or_default() != value.as_str() {
            changes.push((account, value, original));
        }
    }

    let mut applied = 0;
    let result = (|| {
        for (account, value, _) in &changes {
            write(account, value).map_err(|error| {
                StorageError::Backup(format!("写入系统密钥环凭据 {account} 失败：{error}"))
            })?;
            applied += 1;
        }
        commit()
    })();

    if let Err(error) = result {
        let mut rollback_failure = None;
        for (account, _, original) in changes[..applied].iter().rev() {
            if let Err(failure) = write(account, original.as_deref().unwrap_or_default()) {
                rollback_failure = Some(format!("{account}: {failure}"));
            }
        }
        return match rollback_failure {
            Some(failure) => Err(StorageError::Backup(format!(
                "{error}；部分密钥环凭据回滚失败（{failure}），请检查系统密钥环"
            ))),
            None => Err(error),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn restore_reverts_keyring_writes_if_a_later_operation_fails() {
        for fail_keyring in [false, true] {
            let original = BTreeMap::from([
                ("alpha".to_string(), "old credential".to_string()),
                ("bravo".to_string(), "removed credential".to_string()),
            ]);
            let stored = RefCell::new(original.clone());
            let updates = BTreeMap::from([
                ("alpha".into(), "replacement".into()),
                ("bravo".into(), String::new()),
                ("charlie".into(), "new credential".into()),
            ]);
            let result = restore_secrets(
                &updates,
                |account| Ok::<_, String>(stored.borrow().get(account).cloned()),
                |account, value| {
                    if fail_keyring && account == "charlie" {
                        return Err("keyring unavailable".into());
                    }
                    if value.is_empty() {
                        stored.borrow_mut().remove(account);
                    } else {
                        stored.borrow_mut().insert(account.into(), value.into());
                    }
                    Ok(())
                },
                || {
                    assert!(
                        !fail_keyring,
                        "commit must follow successful keyring writes"
                    );
                    Err(StorageError::Backup("database commit failed".into()))
                },
            );
            assert!(result.is_err());
            assert_eq!(stored.into_inner(), original);
        }
    }
}

pub fn load_secret(account: &str) -> Option<String> {
    let entry = Entry::new(SERVICE_NAME, account).ok()?;
    entry.get_password().ok().filter(|s| !s.is_empty())
}

/// 批量读取指定账户列表的凭据（用于启动恢复与加密配置包导出）
pub fn load_secrets(accounts: &[&str]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for acc in accounts {
        if let Some(val) = load_secret(acc) {
            map.insert((*acc).to_string(), val);
        }
    }
    map
}

/// 批量将导入解密后的凭据写回系统密钥环
pub fn save_secrets(map: &BTreeMap<String, String>) -> Vec<String> {
    let mut errors = Vec::new();
    for (k, v) in map {
        if let Err(e) = save_secret(k, v) {
            errors.push(format!("{k}: {e}"));
        }
    }
    errors
}

/// 将密钥环同步为恰好包含 `map` 中的凭据：不在 map 中的已知旧键会被删除，
/// 防止恢复配置后已移除的旧凭据在重启时重新出现。
pub fn replace_secrets(known_accounts: &[String], map: &BTreeMap<String, String>) -> Vec<String> {
    let mut errors = Vec::new();
    for (k, v) in map {
        if let Err(e) = save_secret(k, v) {
            errors.push(format!("{k}: {e}"));
        }
    }
    for account in known_accounts {
        if !map.contains_key(account) {
            if let Err(e) = save_secret(account, "") {
                errors.push(format!("{account}: {e}"));
            }
        }
    }
    errors
}
