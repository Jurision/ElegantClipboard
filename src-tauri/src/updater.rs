//! 基于 GitHub Release 的更新检查与下载模块
//!
//! 检查最新版本、下载 NSIS 安装包并汇报进度。
//! 只接受个人仓库正式发布的、架构匹配且可核对 SHA256 的安装包。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::Emitter;
use tracing::{debug, info};

/// 下载取消标志
static DOWNLOAD_CANCELLED: AtomicBool = AtomicBool::new(false);

/// 取消正在进行的下载
pub fn cancel_download() {
    DOWNLOAD_CANCELLED.store(true, Ordering::SeqCst);
}

fn reset_cancel() {
    DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
}

const GITHUB_API_URL: &str =
    "https://api.github.com/repos/Jurision/ElegantClipboard/releases?per_page=30";

const RELEASE_ROOT: &str = "https://github.com/Jurision/ElegantClipboard/releases/download/";
static VERIFIED: parking_lot::Mutex<Option<(std::path::PathBuf, String)>> =
    parking_lot::Mutex::new(None);

/// 构建带系统代理的 reqwest 客户端
fn build_client() -> reqwest::blocking::Client {
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30));

    // 复用 proxy.rs 的系统代理检测逻辑
    if let Some(sys_proxy) = crate::proxy::get_windows_system_proxy() {
        debug!("Update proxy: using system proxy ({})", sys_proxy);
        if let Ok(proxy) = reqwest::Proxy::all(&sys_proxy) {
            builder = builder.proxy(proxy);
        }
    } else {
        debug!("Update proxy: direct connection");
    }

    match builder.build() {
        Ok(client) => client,
        Err(e) => {
            tracing::error!("Failed to build reqwest client for updater: {e}");
            // 降级：用默认配置重试
            reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(30))
                .build()
                .expect("Failed to build fallback reqwest client")
        }
    }
}

// ── GitHub API 响应类型 ──

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    draft: bool,
    prerelease: bool,
    tag_name: String,
    body: Option<String>,
    published_at: Option<String>,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

// ── 公共类型 ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub has_update: bool,
    pub latest_version: String,
    pub current_version: String,
    pub release_notes: String,
    pub download_url: String,
    pub file_name: String,
    pub file_size: u64,
    pub published_at: String,
}

// ── 公共 API ─────────────────────────────────────────────────────────────────────

fn fetch_releases() -> Result<Vec<GitHubRelease>, String> {
    let client = build_client();
    let req = client
        .get(GITHUB_API_URL)
        .header("Accept", "application/vnd.github.v3+json")
        .header("User-Agent", "ElegantClipboard");

    let resp = req.send().map_err(|e| {
        if e.is_timeout() {
            "网络连接超时，请检查网络后重试".into()
        } else if e.is_connect() {
            "网络连接失败，请检查网络后重试".into()
        } else {
            format!("网络请求失败: {e}")
        }
    })?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err("GitHub API 请求限额已用尽，请稍后再试".into());
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err("未找到发布版本".into());
    }
    if status.is_client_error() || status.is_server_error() {
        return Err(format!("GitHub API 返回错误: {status}"));
    }

    resp.json::<Vec<GitHubRelease>>()
        .map_err(|e| format!("解析响应失败: {e}"))
}

/// 检查 GitHub 最新版本并与当前版本比较。
/// 若有多个中间版本未更新，会合并所有新版本的更新日志。
pub fn check_update() -> Result<UpdateInfo, String> {
    let current_version = env!("CARGO_PKG_VERSION");
    info!("Checking for updates (current: v{})", current_version);

    select_release(fetch_releases()?, current_version)
}

fn select_release(
    mut releases: Vec<GitHubRelease>,
    current_version: &str,
) -> Result<UpdateInfo, String> {
    releases.retain(|r| !r.draft && !r.prerelease && version(&r.tag_name).is_some());
    releases.sort_by_key(|r| std::cmp::Reverse(version(&r.tag_name)));

    // 取所有比当前版本新的发布（列表已倒序，遇到不更新的即可停止）
    let newer_releases: Vec<&GitHubRelease> = releases
        .iter()
        .take_while(|r| is_newer(r.tag_name.trim_start_matches('v'), current_version))
        .collect();

    if newer_releases.is_empty() {
        let latest_version = releases.first().map_or_else(
            || current_version.to_string(),
            |r| r.tag_name.trim_start_matches('v').to_string(),
        );
        info!("Update check: already at latest v{}", latest_version);
        return Ok(UpdateInfo {
            has_update: false,
            latest_version,
            current_version: current_version.to_string(),
            release_notes: String::new(),
            download_url: String::new(),
            file_name: String::new(),
            file_size: 0,
            published_at: String::new(),
        });
    }

    let latest_release = newer_releases[0];
    let latest_version = latest_release.tag_name.trim_start_matches('v').to_string();

    let setup_asset = installer(latest_release)?;
    let (download_url, file_name, file_size) = (
        setup_asset.browser_download_url.clone(),
        setup_asset.name.clone(),
        setup_asset.size,
    );

    // 合并所有新版本的更新日志（最新在前）
    let release_notes = newer_releases
        .iter()
        .map(|r| {
            let ver = r.tag_name.trim_start_matches('v');
            let notes = r.body.as_deref().unwrap_or("").trim();
            if notes.is_empty() {
                format!("## v{ver}")
            } else {
                format!("## v{ver}\n{notes}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    info!(
        "Update check: latest=v{}, skipped {} version(s)",
        latest_version,
        newer_releases.len()
    );

    Ok(UpdateInfo {
        has_update: true,
        latest_version,
        current_version: current_version.to_string(),
        release_notes,
        download_url,
        file_name,
        file_size,
        published_at: latest_release.published_at.clone().unwrap_or_default(),
    })
}

/// 从 GitHub 下载更新安装包，并向前端发射下载进度事件。
/// 返回下载文件的本地路径。
pub fn download(app: &tauri::AppHandle, url: &str, file_name: &str) -> Result<String, String> {
    // Treat renderer parameters as a selection only. Reconfirm via the fixed repository.
    let releases = fetch_releases()?;
    let release = releases
        .iter()
        .find(|r| {
            !r.draft
                && !r.prerelease
                && is_newer(&r.tag_name, env!("CARGO_PKG_VERSION"))
                && installer(r).is_ok_and(|a| a.name == file_name && a.browser_download_url == url)
        })
        .ok_or("不是当前仓库的正式更新")?;
    let asset = installer(release)?;
    let digest = asset.digest.clone().ok_or("缺少安装包校验信息")?;
    info!("Downloading update: {}", file_name);
    reset_cancel();

    let client = build_client();
    let resp = client
        .get(url)
        .header("User-Agent", "ElegantClipboard")
        .send()
        .map_err(|e| {
            if e.is_timeout() {
                "网络连接超时，请检查网络后重试".into()
            } else {
                format!("网络连接失败: {e}")
            }
        })?;

    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        return Err(format!("下载服务器返回错误 (HTTP {status})"));
    }

    let total: u64 = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let temp_dir = std::env::temp_dir().join("ElegantClipboard");
    std::fs::create_dir_all(&temp_dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let file_path = temp_dir.join(file_name);
    let staged = temp_dir.join(format!("{}.part", uuid::Uuid::new_v4()));
    let _cleanup = crate::database::vault::Scratch(staged.clone());

    let mut file = std::fs::File::create_new(&staged).map_err(|e| format!("创建文件失败: {e}"))?;
    let mut reader = std::io::BufReader::new(resp);
    let mut buf = vec![0u8; 65536]; // 64 KB 读取缓冲
    let mut downloaded = 0u64;
    let mut last_emit = std::time::Instant::now();

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("读取数据失败: {e}"))?;
        if n == 0 {
            break;
        }
        if DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
            drop(file);
            return Err("下载已取消".into());
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("写入文件失败: {e}"))?;
        downloaded += n as u64;

        // 限流：约 10 次/秒发射进度事件
        if last_emit.elapsed() >= std::time::Duration::from_millis(100) || downloaded >= total {
            let _ = app.emit(
                "update-download-progress",
                serde_json::json!({
                    "downloaded": downloaded,
                    "total": total,
                }),
            );
            last_emit = std::time::Instant::now();
        }
    }

    file.sync_all().map_err(|_| "保存下载失败")?;
    drop(file);
    if downloaded != asset.size || !matches_digest(&staged, &digest)? {
        return Err("安装包校验失败".into());
    }
    std::fs::rename(staged, &file_path).map_err(|_| "无法保存已校验的安装包")?;
    let resolved = file_path.canonicalize().map_err(|_| "找不到安装包")?;
    *VERIFIED.lock() = Some((resolved, digest));
    info!("Download complete: {} bytes -> {:?}", downloaded, file_path);
    Ok(file_path.to_string_lossy().to_string())
}

/// 启动已下载的 NSIS 安装程序（应用内更新场景）。
///
/// 参数说明：
/// - `/P`：passive 模式，仅显示进度 UI，跳过欢迎页/许可页/完成页，无需用户点击下一步。
/// - `/R`：安装成功后自动重启已安装的应用，实现"点更新 → 自动换版启动"。
///
/// 完全静默可改用 `/S`；此处选 `/P` 是为了让用户能看到更新进度反馈。
pub fn install(installer_path: &str) -> Result<(), String> {
    let path = std::path::Path::new(installer_path);

    // 安全校验：只允许从 %TEMP%/ElegantClipboard/ 下的 setup.exe
    let temp_dir = std::env::temp_dir().join("ElegantClipboard");
    let canonical_temp = temp_dir.canonicalize().unwrap_or(temp_dir);
    let canonical_path = path
        .canonicalize()
        .map_err(|e| format!("安装包路径无效: {e}"))?;

    if !canonical_path.starts_with(&canonical_temp) {
        return Err("安装包路径不在允许的目录中".to_string());
    }

    let file_name = canonical_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if !file_name.ends_with("-setup.exe") && !file_name.ends_with("-update.exe") {
        return Err("安装包文件名不符合预期格式".to_string());
    }

    let (downloaded, digest) = VERIFIED.lock().take().ok_or("请重新检查更新并下载")?;
    if canonical_path != downloaded || !matches_digest(&canonical_path, &digest)? {
        return Err("安装包已改变，请重新下载".into());
    }
    info!(
        "Launching installer (passive + restart): {}",
        installer_path
    );

    std::process::Command::new(&canonical_path)
        .args(["/P", "/R"])
        .spawn()
        .map_err(|e| format!("启动安装程序失败: {e}"))?;

    Ok(())
}

// ── 辅助函数 ────────────────────────────────────────────────────────────────

// Stable release tags only. Never treat custom preview suffixes as a numeric version.
fn version(tag: &str) -> Option<[u32; 3]> {
    let raw = tag.strip_prefix('v').unwrap_or(tag);
    let mut t = raw.split('.');
    let mut number = || {
        let part = t.next()?;
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.starts_with('0') && part.len() > 1)
        {
            return None;
        }
        part.parse::<u32>().ok()
    };
    let v = [number()?, number()?, number()?];
    t.next().is_none().then_some(v)
}

fn is_newer(latest: &str, current: &str) -> bool {
    matches!((version(latest),version(current)),(Some(a),Some(b)) if a>b)
}
fn arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}
fn installer(r: &GitHubRelease) -> Result<&GitHubAsset, String> {
    let tag = &r.tag_name;
    let v = tag
        .strip_prefix('v')
        .filter(|v| version(v).is_some() && !v.starts_with('v'))
        .ok_or("无效发布版本")?;
    let name = format!("ElegantClipboard_{v}_{}-setup.exe", arch());
    let address = format!("{RELEASE_ROOT}{tag}/{name}");
    r.assets
        .iter()
        .find(|a| {
            a.size > 0
                && a.name == name
                && a.browser_download_url == address
                && a.digest
                    .as_deref()
                    .and_then(|s| s.strip_prefix("sha256:"))
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .ok_or_else(|| "未找到可验证的当前架构安装包".to_string())
}
fn matches_digest(path: &std::path::Path, digest: &str) -> Result<bool, String> {
    let mut file = std::fs::File::open(path).map_err(|_| "无法打开安装包")?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(|_| "无法读取安装包")?;
    Ok(format!("sha256:{:x}", hasher.finalize()).eq_ignore_ascii_case(digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn release(tag: &str) -> GitHubRelease {
        let name = format!(
            "ElegantClipboard_{}_{}-setup.exe",
            tag.trim_start_matches('v'),
            arch()
        );
        GitHubRelease {
            draft: false,
            prerelease: false,
            tag_name: tag.into(),
            body: None,
            published_at: None,
            assets: vec![GitHubAsset {
                browser_download_url: format!("{RELEASE_ROOT}{tag}/{name}"),
                name,
                size: 12,
                digest: Some(format!("sha256:{}", "a".repeat(64))),
            }],
        }
    }
    #[test]
    fn only_newer_stable_custom_builds() {
        let mut preview = release("v11.0.0");
        preview.prerelease = true;
        let mut draft = release("v12.0.0");
        draft.draft = true;
        let r = select_release(
            vec![
                preview,
                draft,
                release("v9.9.9-custom.1"),
                release("v9.9.8"),
                release("v10.0.0"),
                release("v9.10.0"),
            ],
            "9.9.9",
        )
        .unwrap();
        assert_eq!(r.latest_version, "10.0.0");
        assert!(r.download_url.starts_with(RELEASE_ROOT));
        assert!(
            !select_release(vec![release("v9.9.9-custom.1"), release("v9.9.9")], "9.9.9")
                .unwrap()
                .has_update
        );
    }
    #[test]
    fn reject_untrusted_or_unverified_installers() {
        let mut wrong = release("v10.0.0");
        wrong.assets[0].browser_download_url = wrong.assets[0]
            .browser_download_url
            .replace("Jurision", "another");
        assert!(installer(&wrong).is_err());
        let mut bad = release("v10.0.0");
        bad.assets[0].digest = None;
        assert!(installer(&bad).is_err());
        let mut path = release("v10.0.0");
        path.assets[0].name.insert_str(0, "../");
        assert!(installer(&path).is_err());
    }
    #[test]
    fn detect_changed_download() {
        let file = crate::database::vault::Scratch(
            std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
        );
        let data = b"fixture";
        let digest = format!("sha256:{:x}", Sha256::digest(data));
        std::fs::write(&file.0, data).unwrap();
        assert!(matches_digest(&file.0, &digest).unwrap());
        std::fs::write(&file.0, b"changed").unwrap();
        assert!(!matches_digest(&file.0, &digest).unwrap());
    }
}
