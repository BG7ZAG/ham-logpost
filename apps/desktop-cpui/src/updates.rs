use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const RELEASES_API: &str = "https://api.github.com/repos/BG7ZAG/ham-logpost/releases?per_page=15";
const SHA256SUMS_NAME: &str = "SHA256SUMS.txt";
const UPDATE_ARG: &str = "--apply-update";

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub tag: String,
    pub published_at: Option<String>,
    pub notes: String,
    pub html_url: String,
    pub asset_url: String,
    /// 从同一次 Release 的 SHA256SUMS.txt 中读取的校验值
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub enum NoteLine {
    Heading(String),
    Bullet(String),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    core: (u64, u64, u64),
    pre: Option<(u8, u64)>,
}

impl Version {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().trim_start_matches('v');
        let (core, pre) = s.split_once('-').unwrap_or((s, ""));
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        let pre = if pre.is_empty() {
            None
        } else {
            let (kind, num) = pre.rsplit_once('.')?;
            let rank = match kind {
                "alpha" => 0,
                "beta" => 1,
                "rc" => 2,
                _ => return None,
            };
            Some((rank, num.parse().ok()?))
        };
        Some(Self {
            core: (major, minor, patch),
            pre,
        })
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.core.0, self.core.1, self.core.2)?;
        if let Some((rank, num)) = self.pre {
            let kind = match rank {
                0 => "alpha",
                1 => "beta",
                _ => "rc",
            };
            write!(f, "-{kind}.{num}")?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn platform_asset_suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("hamlogpost-windows-x86_64.zip"),
        ("linux", "x86_64") => Some("hamlogpost-linux-x86_64.tar.gz"),
        ("macos", "aarch64") => Some("hamlogpost-macos-aarch64.tar.gz"),
        ("macos", "x86_64") => Some("hamlogpost-macos-x86_64.tar.gz"),
        _ => None,
    }
}

fn asset_field<'a>(asset: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    asset.get(key).and_then(serde_json::Value::as_str)
}

/// 查询 GitHub Releases，返回比当前版本更新的最高版本及对应平台资产
pub async fn fetch_latest_update(
    http: &reqwest::Client,
    current_version: &str,
) -> Result<Option<UpdateInfo>, String> {
    let current = Version::parse(current_version)
        .ok_or_else(|| format!("无法解析当前版本：{current_version}"))?;
    let releases = http
        .get(RELEASES_API)
        .header("User-Agent", "HamLogPost-UpdateChecker")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("请求 GitHub Releases 失败：{e}"))?;
    if !releases.status().is_success() {
        return Err(format!("GitHub Releases 返回 HTTP {}", releases.status()));
    }
    let list: Vec<serde_json::Value> = releases
        .json()
        .await
        .map_err(|e| format!("解析 Releases 响应失败：{e}"))?;
    let wanted =
        platform_asset_suffix().ok_or_else(|| "当前平台暂无对应的自动更新包".to_string())?;

    let mut best: Option<(Version, &serde_json::Value)> = None;
    for release in &list {
        if release
            .get("draft")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let tag = match asset_field(release, "tag_name") {
            Some(tag) => tag,
            None => continue,
        };
        let Some(version) = Version::parse(tag) else {
            continue;
        };
        if version <= current {
            continue;
        }
        if let Some((prev, _)) = &best
            && version <= *prev
        {
            continue;
        }
        let assets = match release.get("assets").and_then(serde_json::Value::as_array) {
            Some(assets) => assets,
            None => continue,
        };
        if !assets
            .iter()
            .any(|a| asset_field(a, "name") == Some(wanted))
        {
            continue;
        }
        best = Some((version, release));
    }

    let Some((version, release)) = best else {
        return Ok(None);
    };
    let assets = release
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let asset = assets
        .iter()
        .find(|a| asset_field(a, "name") == Some(wanted))
        .ok_or_else(|| "未找到平台更新包".to_string())?;
    let sums_asset = assets
        .iter()
        .find(|a| asset_field(a, "name") == Some(SHA256SUMS_NAME))
        .ok_or_else(|| "Release 缺少 SHA256SUMS.txt，已拒绝自动更新".to_string())?;
    let sums_url = asset_field(sums_asset, "browser_download_url")
        .ok_or_else(|| "SHA256SUMS.txt 下载地址缺失".to_string())?;
    let sums_text = http
        .get(sums_url)
        .header("User-Agent", "HamLogPost-UpdateChecker")
        .send()
        .await
        .map_err(|e| format!("下载校验文件失败：{e}"))?
        .error_for_status()
        .map_err(|e| format!("下载校验文件失败：{e}"))?
        .text()
        .await
        .map_err(|e| format!("读取校验文件失败：{e}"))?;
    let sha256 = parse_sha256_sums(&sums_text, wanted)
        .ok_or_else(|| "SHA256SUMS.txt 中未找到对应更新包的校验值".to_string())?;

    Ok(Some(UpdateInfo {
        tag: format!("v{version}"),
        published_at: asset_field(release, "published_at").map(str::to_string),
        notes: asset_field(release, "body")
            .unwrap_or("")
            .trim()
            .to_string(),
        html_url: asset_field(release, "html_url")
            .unwrap_or("https://github.com/BG7ZAG/ham-logpost/releases")
            .to_string(),
        asset_url: asset_field(asset, "browser_download_url")
            .ok_or_else(|| "更新包下载地址缺失".to_string())?
            .to_string(),
        sha256,
    }))
}

pub fn parse_sha256_sums(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let Some((hash, name)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let name = name.trim().trim_start_matches('*');
        if name == filename && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn parse_release_notes(body: &str) -> Vec<NoteLine> {
    let mut out = Vec::new();
    for raw in body.lines().take(160) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("---") {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            out.push(NoteLine::Heading(
                rest.trim_start_matches('#').trim().to_string(),
            ));
            continue;
        }
        if let Some(bullet) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            out.push(NoteLine::Bullet(clean_markdown(bullet)));
            continue;
        }
        out.push(NoteLine::Text(clean_markdown(line)));
    }
    out
}

fn clean_markdown(line: &str) -> String {
    let mut s = line.replace("**", "").replace('`', "");
    while let Some(start) = s.find('[') {
        let Some(rel_end) = s[start..].find("](") else {
            break;
        };
        let end = start + rel_end;
        let Some(url_end) = s[end + 2..].find(')') else {
            break;
        };
        let text = s[start + 1..end].to_string();
        let url = &s[end + 2..end + 2 + url_end];
        let replacement = if text.is_empty() {
            url.to_string()
        } else {
            format!("{text} ({url})")
        };
        s.replace_range(start..end + 2 + url_end + 1, &replacement);
    }
    s
}

pub fn open_in_browser(url: &str) -> Result<(), String> {
    let url = url.to_string();
    // 在后台线程启动浏览器，避免等待 shell 进程导致界面卡顿
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = Command::new("cmd")
                .args(["/C", "start", "", &url])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        #[cfg(target_os = "macos")]
        let _ = Command::new("open")
            .arg(&url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let _ = Command::new("xdg-open")
            .arg(&url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    });
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn extract_zip(bytes: &[u8], target_dir: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("解析更新包 ZIP 失败：{e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("读取更新包文件失败：{e}"))?;
        let rel = entry
            .enclosed_name()
            .ok_or("更新包包含非法路径")?
            .to_path_buf();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let dest = target_dir.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| format!("创建更新目录失败：{e}"))?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建更新目录失败：{e}"))?;
            }
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| format!("解压更新包失败：{e}"))?;
            fs::write(&dest, &buf).map_err(|e| format!("写入更新文件失败：{e}"))?;
        }
    }
    Ok(())
}

fn extract_tar_gz(bytes: &[u8], target_dir: &Path) -> Result<(), String> {
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| format!("解析更新包 tar.gz 失败：{e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("读取更新包条目失败：{e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("读取更新包路径失败：{e}"))?
            .to_path_buf();
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("更新包包含非法路径".into());
        }
        if path.as_os_str().is_empty() {
            continue;
        }
        let dest = target_dir.join(&path);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| format!("创建更新目录失败：{e}"))?;
        } else if entry_type.is_file() {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建更新目录失败：{e}"))?;
            }
            entry
                .unpack(&dest)
                .map_err(|e| format!("解压更新文件失败：{e}"))?;
        } else {
            return Err("更新包包含不支持的条目类型".into());
        }
    }
    Ok(())
}

fn extract_archive(bytes: &[u8], target_dir: &Path) -> Result<(), String> {
    if cfg!(windows) {
        extract_zip(bytes, target_dir)
    } else {
        extract_tar_gz(bytes, target_dir)
    }
}

/// tar.gz 发布包通常带一层顶层目录（如 hamlogpost-linux-x86_64/），定位真正的文件根目录
fn resolve_staged_root(staged_dir: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = match fs::read_dir(staged_dir) {
        Ok(iter) => iter.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(_) => return staged_dir.to_path_buf(),
    };
    if entries.len() == 1 && entries[0].is_dir() {
        entries[0].clone()
    } else {
        staged_dir.to_path_buf()
    }
}

/// 主程序入口调用：若命令行是临时更新器模式，则完成替换并重启主程序，返回 true
pub fn run_updater_if_requested() -> bool {
    let args: Vec<String> = std::env::args().collect();
    let Some(pos) = args.iter().position(|a| a == UPDATE_ARG) else {
        return false;
    };
    if args.len() < pos + 4 {
        eprintln!("updater: missing arguments");
        std::process::exit(1);
    }
    let target_dir = PathBuf::from(&args[pos + 1]);
    let staged_dir = PathBuf::from(&args[pos + 2]);
    let exe_name = &args[pos + 3];
    match apply_staged_update(&target_dir, &staged_dir, exe_name) {
        Ok(()) => {
            let target_exe = target_dir.join(exe_name);
            let _ = Command::new(&target_exe).current_dir(&target_dir).spawn();
        }
        Err(e) => eprintln!("updater: {e}"),
    }
    std::process::exit(0);
}

fn apply_staged_update(target_dir: &Path, staged_dir: &Path, exe_name: &str) -> Result<(), String> {
    let target_exe = target_dir.join(exe_name);
    let backup = target_dir.join(format!("{exe_name}.bak"));
    let _ = fs::remove_file(&backup);

    // 等待主程序退出并释放文件锁
    let mut renamed = false;
    for _ in 0..150 {
        if fs::rename(&target_exe, &backup).is_ok() {
            renamed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !renamed {
        return Err("等待主程序退出超时，未完成更新".into());
    }

    let staged_root = resolve_staged_root(staged_dir);
    let result = (|| -> Result<(), String> {
        copy_staged_files(&staged_root, target_dir, exe_name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&target_exe);
        let _ = fs::rename(&backup, &target_exe);
    } else {
        let _ = fs::remove_file(&backup);
        let _ = fs::remove_dir_all(staged_dir);
    }
    result
}

fn copy_staged_files(staged_dir: &Path, target_dir: &Path, exe_name: &str) -> Result<(), String> {
    for entry in fs::read_dir(staged_dir).map_err(|e| format!("读取解压目录失败：{e}"))? {
        let entry = entry.map_err(|e| format!("读取解压条目失败：{e}"))?;
        let src = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // 发布包中的 HamLogPost(.exe) 映射到当前实际运行的可执行文件名
        let is_exe = name_str.eq_ignore_ascii_case("HamLogPost.exe") || name_str == "HamLogPost";
        let dest_name = if is_exe {
            exe_name.to_string()
        } else {
            name_str.to_string()
        };
        let dest = target_dir.join(dest_name);
        if src.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| format!("创建目录失败：{e}"))?;
            copy_staged_files(&src, &dest, exe_name)?;
        } else {
            fs::copy(&src, &dest).map_err(|e| format!("覆盖文件 {} 失败：{e}", dest.display()))?;
            #[cfg(unix)]
            if is_exe {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
            }
        }
    }
    Ok(())
}

/// 下载、校验、解压并启动临时更新器；成功后当前进程会立即退出
pub async fn download_and_apply_update(
    http: &reqwest::Client,
    info: &UpdateInfo,
    on_progress: impl Fn(u32),
) -> Result<(), String> {
    on_progress(1);
    let current_exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败：{e}"))?;
    let target_dir = current_exe
        .parent()
        .ok_or_else(|| "无法确定安装目录".to_string())?
        .to_path_buf();
    let exe_name = current_exe
        .file_name()
        .ok_or_else(|| "无法确定可执行文件名".to_string())?
        .to_string_lossy()
        .to_string();
    // 检查安装目录是否可写（deb/rpm 系统目录或只读挂载时退回手动下载）
    let probe = target_dir.join(format!(".hamlogpost-update-probe-{}", std::process::id()));
    match fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
        }
        Err(_) => {
            return Err(
                "当前安装目录不可写（可能为系统包安装或只读挂载），请点击「手动下载」更新".into(),
            );
        }
    }
    let resp = http
        .get(&info.asset_url)
        .timeout(Duration::from_secs(300))
        .header("User-Agent", "HamLogPost-UpdateChecker")
        .send()
        .await
        .map_err(|e| format!("下载更新包失败：{e}"))?
        .error_for_status()
        .map_err(|e| format!("下载更新包失败：{e}"))?;
    let total = resp.content_length().unwrap_or(0);
    let mut bytes = Vec::with_capacity(total.min(64 * 1024 * 1024) as usize);
    let mut resp = resp;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("下载更新包中断：{e}"))?
    {
        bytes.extend_from_slice(&chunk);
        if let Some(total) = (total > 0).then_some(total) {
            let pct = (bytes.len() as u64 * 85)
                .checked_div(total)
                .unwrap_or(0)
                .min(85) as u32;
            on_progress(pct.max(1));
        }
    }
    on_progress(88);
    let actual = sha256_hex(&bytes);
    if actual != info.sha256 {
        return Err("更新包 SHA256 校验失败，已中止安装".into());
    }
    on_progress(92);

    let temp_base = std::env::temp_dir().join(format!("hamlogpost-update-{}", std::process::id()));
    let staged_dir = temp_base.join("staged");
    let _ = fs::remove_dir_all(&temp_base);
    fs::create_dir_all(&staged_dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    extract_archive(&bytes, &staged_dir)?;
    on_progress(96);

    let updater_path = temp_base.join(if cfg!(windows) {
        "hamlogpost-updater.exe"
    } else {
        "hamlogpost-updater"
    });
    fs::copy(&current_exe, &updater_path).map_err(|e| format!("创建临时更新器失败：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&updater_path, fs::Permissions::from_mode(0o755));
    }
    let status = Command::new(&updater_path)
        .args([
            UPDATE_ARG,
            &target_dir.to_string_lossy(),
            &staged_dir.to_string_lossy(),
            &exe_name,
        ])
        .current_dir(&target_dir)
        .spawn()
        .map_err(|e| format!("启动更新器失败：{e}"))?;
    let _ = status;
    on_progress(100);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_beta_prerelease() {
        let cur = Version::parse("0.1.0-beta.4").unwrap();
        assert!(Version::parse("v0.1.0-beta.5").unwrap() > cur);
        assert!(Version::parse("0.1.0-beta.10").unwrap() > cur);
        assert!(Version::parse("0.1.0").unwrap() > cur);
        assert!(Version::parse("0.1.0-beta.3").unwrap() < cur);
        assert!(Version::parse("0.0.9-beta.9").unwrap() < cur);
    }

    #[test]
    fn parses_sha256_sums_and_release_notes() {
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  hamlogpost-windows-x86_64.zip\nbbbb  other.zip\n";
        assert_eq!(
            parse_sha256_sums(sums, "hamlogpost-windows-x86_64.zip").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert!(parse_sha256_sums(sums, "missing.zip").is_none());

        let notes = parse_release_notes(
            "# HamLogPost v0.1.0-beta.4 发布说明\n\n## 界面\n- 自绘**标题栏**\n- [文档](https://example.com)\n",
        );
        assert_eq!(notes.len(), 4);
        assert!(matches!(notes[0], NoteLine::Heading(_)));
        assert!(matches!(notes[2], NoteLine::Bullet(_)));
    }
}
