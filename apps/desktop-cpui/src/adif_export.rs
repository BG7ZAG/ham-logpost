use ham_storage::{AdifExportOptions, Storage};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(crate) enum WriteMode {
    CreateNew,
    ReplaceConfirmed,
}

pub(crate) fn validate_target(path: &Path) -> Result<(PathBuf, bool), String> {
    validate_export_target(path, false)
}

fn validate_export_target(path: &Path, allow_config: bool) -> Result<(PathBuf, bool), String> {
    let file_name = path
        .file_name()
        .ok_or_else(|| "导出路径缺少文件名".to_string())?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|e| format!("导出目录不存在或不可访问：{e}"))?;
    let target = parent.join(file_name);
    reject_protected_target(&target, allow_config)?;

    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_file() => {
            // Canonicalize the file as well to catch aliases such as Windows short names.
            let canonical =
                fs::canonicalize(&target).map_err(|e| format!("无法解析导出路径：{e}"))?;
            reject_protected_target(&canonical, allow_config)?;
            Ok((target, true))
        }
        Ok(_) => Err("导出目标必须是普通文件".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((target, false)),
        Err(e) => Err(format!("无法检查导出路径：{e}")),
    }
}

fn reject_protected_target(target: &Path, allow_config: bool) -> Result<(), String> {
    let file_name = target.file_name().unwrap_or_default().to_string_lossy();
    if cfg!(windows) && file_name.contains(':') {
        return Err("导出路径包含无效的文件名".into());
    }
    let lower = file_name.trim_end_matches([' ', '.']).to_ascii_lowercase();
    let protected_suffixes = [
        ".db",
        ".db-wal",
        ".db-shm",
        ".db-journal",
        ".sqlite",
        ".sqlite3",
    ];
    if lower == "hamlogpost.db"
        || lower.starts_with("hamlogpost.db-")
        || (!allow_config && lower.ends_with(".hlpconfig"))
        || protected_suffixes
            .iter()
            .any(|suffix| lower.ends_with(suffix))
    {
        return Err("为保护本地日志与配置，禁止导出到此文件或其别名".into());
    }
    Ok(())
}

pub(crate) fn write_adif_atomically(
    storage: &Storage,
    target: &Path,
    options: &AdifExportOptions,
    mode: WriteMode,
) -> Result<usize, String> {
    write_atomically(target, mode, false, |writer| {
        storage
            .export_adif_with_options(writer, options)
            .map_err(|e| format!("写入 ADIF 数据失败：{e}"))
    })
}

pub(crate) fn write_bytes_atomically(
    path: &Path,
    bytes: &[u8],
    mode: WriteMode,
    allow_config: bool,
) -> Result<(), String> {
    let (target, _) = validate_export_target(path, allow_config)?;
    write_atomically(&target, mode, allow_config, |writer| {
        writer
            .write_all(bytes)
            .map_err(|e| format!("写入导出数据失败：{e}"))
    })
}

fn write_atomically<T>(
    target: &Path,
    mode: WriteMode,
    allow_config: bool,
    write: impl FnOnce(&mut BufWriter<&mut fs::File>) -> Result<T, String>,
) -> Result<T, String> {
    let (resolved, _) = validate_export_target(target, allow_config)?;
    if resolved != target {
        return Err("导出路径已更改，请重新选择保存位置".into());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "导出路径缺少目录".to_string())?;
    let mut temp = tempfile::Builder::new()
        .prefix(".hamlogpost-export-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|e| format!("创建临时导出文件失败：{e}"))?;
    let result = {
        let mut writer = BufWriter::new(temp.as_file_mut());
        let result = write(&mut writer)?;
        writer
            .flush()
            .map_err(|e| format!("刷新临时导出文件失败：{e}"))?;
        result
    };
    let commit = match mode {
        WriteMode::CreateNew => temp.persist_noclobber(target),
        WriteMode::ReplaceConfirmed => {
            let (resolved, _) = validate_export_target(target, allow_config)?;
            if resolved != target {
                return Err("导出路径已更改，请重新选择保存位置".into());
            }
            temp.persist(target)
        }
    };
    commit.map_err(|e| {
        if e.error.kind() == io::ErrorKind::AlreadyExists {
            "目标文件已存在，请重新导出并确认是否覆盖".into()
        } else {
            format!("保存导出文件失败：{}", e.error)
        }
    })?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_content(writer: &mut impl Write) -> Result<usize, String> {
        writer.write_all(b"new ADIF").unwrap();
        Ok(1)
    }

    #[test]
    fn only_explicit_confirmation_replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.adi");
        fs::write(&path, b"original").unwrap();
        let (target, exists) = validate_target(&path).unwrap();
        assert!(exists);
        assert!(
            write_atomically(&target, WriteMode::CreateNew, false, |w| write_content(w)).is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"original");
        write_atomically(&target, WriteMode::ReplaceConfirmed, false, |w| {
            write_content(w)
        })
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"new ADIF");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn target_created_during_export_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.adi");
        let (target, exists) = validate_target(&path).unwrap();
        assert!(!exists);
        assert!(
            write_atomically(&target, WriteMode::CreateNew, false, |w| {
                fs::write(&path, b"created during export").unwrap();
                write_content(w)
            })
            .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), b"created during export");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn byte_exports_protect_database_and_config_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "HamLogPost.DB",
            "hamlogpost.db-wal",
            "hamlogpost.db-shm",
            "hamlogpost.db-journal",
        ] {
            let path = dir.path().join(name);
            fs::write(&path, b"database contents").unwrap();
            for allow_config in [false, true] {
                assert!(
                    write_bytes_atomically(
                        &path,
                        b"new",
                        WriteMode::ReplaceConfirmed,
                        allow_config
                    )
                    .is_err()
                );
                assert_eq!(fs::read(&path).unwrap(), b"database contents");
            }
        }
        let backup = dir.path().join("backup.hlpconfig");
        write_bytes_atomically(&backup, b"backup", WriteMode::CreateNew, true).unwrap();
        assert!(
            write_bytes_atomically(&backup, b"diagnostics", WriteMode::ReplaceConfirmed, false)
                .is_err()
        );
        assert!(write_bytes_atomically(&backup, b"snapshot", WriteMode::CreateNew, true).is_err());
        assert_eq!(fs::read(backup).unwrap(), b"backup");
    }

    #[test]
    fn existing_legacy_temporary_file_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let collision = dir
            .path()
            .join(format!(".contacts.adi.{}.tmp", std::process::id()));
        fs::write(&collision, b"unrelated contents").unwrap();
        let (target, _) = validate_target(&dir.path().join("contacts.adi")).unwrap();
        write_atomically(&target, WriteMode::CreateNew, false, |w| write_content(w)).unwrap();
        assert_eq!(fs::read(&collision).unwrap(), b"unrelated contents");
        assert_eq!(fs::read(target).unwrap(), b"new ADIF");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
