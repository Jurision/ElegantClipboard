use crate::commands::AppState;
use crate::config::{self, AppConfig};
use crate::database;
use crate::utils::format_size;

fn chrono_timestamp() -> String {
    chrono::Local::now().format("%Y%m%d_%H%M%S").to_string()
}

#[path = "backup_media.rs"]
mod backup_media;
use sha2::{Digest, Sha256};

/// Reject archive paths outside the configured data root.
fn sanitize_zip_relative_path(name: &str) -> Option<std::path::PathBuf> {
    use std::path::{Component, Path, PathBuf};

    let raw = Path::new(name);
    if raw.is_absolute() {
        return None;
    }

    let mut clean = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            // 拒绝根/前缀/父目录防止路径穿越
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => return None,
        }
    }

    if clean.as_os_str().is_empty() {
        return None;
    }

    Some(clean)
}

#[tauri::command]
pub fn get_default_data_path() -> String {
    let config = AppConfig::load();
    config.get_data_dir().to_string_lossy().to_string()
}

#[tauri::command]
pub fn get_original_default_path() -> String {
    database::get_default_db_path()
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[tauri::command]
pub fn check_path_has_data(path: String) -> bool {
    let p = std::path::PathBuf::from(&path);
    p.join("clipboard.db").exists()
}

#[tauri::command]
pub fn cleanup_data_at_path(path: String) -> Result<(), String> {
    use std::fs;
    let p = std::path::PathBuf::from(&path);

    for ext in &["", "-wal", "-shm", ".dpapi"] {
        let db_file = p.join(format!("clipboard.db{ext}"));
        if db_file.exists() {
            fs::remove_file(&db_file).map_err(|e| format!("删除 {db_file:?} 失败: {e}"))?;
        }
    }

    let images_dir = p.join("images");
    if images_dir.exists() {
        fs::remove_dir_all(&images_dir).map_err(|e| format!("删除图片目录失败: {e}"))?;
    }

    let icons_dir = p.join("icons");
    if icons_dir.exists() {
        fs::remove_dir_all(&icons_dir).map_err(|e| format!("删除图标目录失败: {e}"))?;
    }

    Ok(())
}

#[tauri::command]
pub fn set_data_path(path: String) -> Result<(), String> {
    let mut config = AppConfig::load();
    config.data_path = if path.is_empty() { None } else { Some(path) };
    config.save()
}

#[tauri::command]
pub fn migrate_data_to_path(new_path: String) -> Result<config::MigrationResult, String> {
    let config = AppConfig::load();
    let old_path = config.get_data_dir();
    let new_path = std::path::PathBuf::from(&new_path);

    if old_path == new_path {
        return Err("Source and destination paths are the same".to_string());
    }

    let result = config::migrate_data(&old_path, &new_path)?;

    if result.success() {
        let mut new_config = AppConfig::load();
        new_config.data_path = Some(new_path.to_string_lossy().to_string());
        new_config.save()?;
    }

    Ok(result)
}

#[tauri::command]
pub async fn export_data(
    app: tauri::AppHandle,
    password: String,
    state: tauri::State<'_, std::sync::Arc<AppState>>,
) -> Result<String, String> {
    use std::fs::{self, File};
    use std::io::Write;
    use tauri_plugin_dialog::DialogExt;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    let config = AppConfig::load();
    let data_dir = config.get_data_dir();

    let password = zeroize::Zeroizing::new(password);
    let key = database::vault::portable(&password)?;
    let export_db = database::vault::Scratch(database::vault::temp(&config.get_db_path()));
    {
        let conn = state.db.write_connection();
        database::vault::export(&conn.lock(), &export_db.0, &key)?;
    }

    let timestamp = chrono_timestamp();
    let default_name = format!("ElegantClipboard_backup_{timestamp}.zip");
    let dest = app
        .dialog()
        .file()
        .set_title("导出数据")
        .set_file_name(&default_name)
        .add_filter("ZIP 压缩文件", &["zip"])
        .blocking_save_file();

    let dest_path = if let Some(p) = dest {
        p.to_string()
    } else {
        return Err("用户取消了导出".to_string());
    };

    let history = fs::read(&export_db.0).map_err(|_| "无法读取数据库副本")?;
    let media = backup_media::package(&data_dir, &key, &Sha256::digest(&history))?;
    let destination = std::path::Path::new(&dest_path);
    if !destination
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        return Err("请选择 ZIP 文件".into());
    }
    let tmp = database::vault::Scratch(database::vault::temp(destination));
    let file = File::create_new(&tmp.0).map_err(|e| format!("创建文件失败: {e}"))?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    zip.start_file("history-v2.db", options)
        .map_err(|e| e.to_string())?;
    zip.write_all(&history).map_err(|e| e.to_string())?;
    zip.start_file("media-v2.db", options)
        .map_err(|e| e.to_string())?;
    std::io::copy(
        &mut File::open(&media.0).map_err(|e| e.to_string())?,
        &mut zip,
    )
    .map_err(|e| e.to_string())?;

    let written = zip.finish().map_err(|e| e.to_string())?;
    written.sync_all().map_err(|e| e.to_string())?;
    drop(written);
    fs::rename(&tmp.0, destination).map_err(|_| "无法保存 ZIP，请检查目标文件是否正被占用")?;

    let size = fs::metadata(&dest_path).map_or(0, |m| m.len());
    Ok(format!("导出成功 ({})", format_size(size)))
}

#[tauri::command]
pub async fn import_data(app: tauri::AppHandle, password: String) -> Result<String, String> {
    use std::fs::{self, File};
    use std::io::Read;
    use tauri_plugin_dialog::DialogExt;

    let config = AppConfig::load();
    let data_dir = config.get_data_dir();

    let src = app
        .dialog()
        .file()
        .set_title("导入数据")
        .add_filter("ZIP 压缩文件", &["zip"])
        .blocking_pick_file();

    let src_path = match src {
        Some(p) => p.to_string(),
        None => return Err("用户取消了导入".to_string()),
    };

    let file = File::open(&src_path).map_err(|e| format!("打开文件失败: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("无效的 ZIP 文件: {e}"))?;

    let password = zeroize::Zeroizing::new(password);
    let db_path = config.get_db_path();
    let staging = db_path.with_added_extension("import");
    if staging.exists() {
        return Err("已有待导入的备份，请先重启".into());
    }
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    let protected = archive
        .file_names()
        .any(|n| n.is_ok_and(|s| s == "history-v2.db"));
    archive
        .by_name(if protected {
            "history-v2.db"
        } else {
            "clipboard.db"
        })
        .map_err(|_| "缺少 clipboard.db")?
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取备份")?;
    let hash = Sha256::digest(&bytes);
    let pending = database::vault::from_archive(&db_path, bytes, &password)?;

    fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;

    let mut files_extracted = 1u32;

    if protected {
        if archive.len() != 2 {
            return Err("备份内容不完整".into());
        }
        let media = archive
            .by_name("media-v2.db")
            .map_err(|_| "缺少受保护的附件")?;
        if media.compression() != zip::CompressionMethod::Stored {
            return Err("附件备份格式无效".into());
        }
        files_extracted += backup_media::restore(
            &data_dir,
            &database::vault::portable(&password)?,
            &hash,
            media,
        )?;
    } else {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let name = entry
                .name()
                .map_err(|_| "无法读取 ZIP 文件名")?
                .into_owned();

            let Some(rel_path) = sanitize_zip_relative_path(&name) else {
                tracing::warn!("Skipping unsafe zip entry path: {name}");
                continue;
            };

            // Only extract media. In particular, never overwrite the DB, key or app from an archive.
            if !["images", "icons", "staged"]
                .iter()
                .any(|dir| rel_path.starts_with(dir))
                || name.contains(':')
            {
                continue;
            }
            if entry.is_dir() {
                continue;
            }
            let out_path = backup_media::destination(&data_dir, &name)?;
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let tmp = database::vault::Scratch(database::vault::temp(&out_path));
            let mut file = File::create_new(&tmp.0).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut file).map_err(|e| e.to_string())?;
            drop(file);
            backup_media::publish(&tmp.0, &out_path)?;
            files_extracted += 1;
        }
    }

    fs::rename(&pending.0, &staging).map_err(|_| "无法暂存已校验的数据库")?;
    Ok(format!(
        "导入成功，共恢复 {files_extracted} 个文件，应用即将重启"
    ))
}

#[tauri::command]
pub fn restart_app(app: tauri::AppHandle) {
    crate::admin_launch::perform_restart(&app);
}

#[cfg(test)]
mod tests {
    use super::sanitize_zip_relative_path;
    use std::path::PathBuf;

    #[test]
    fn normal_relative_path() {
        assert_eq!(
            sanitize_zip_relative_path("images/screenshot.png"),
            Some(PathBuf::from("images/screenshot.png"))
        );
    }

    #[test]
    fn simple_filename() {
        assert_eq!(
            sanitize_zip_relative_path("clipboard.db"),
            Some(PathBuf::from("clipboard.db"))
        );
    }

    #[test]
    fn rejects_parent_dir_traversal() {
        assert_eq!(sanitize_zip_relative_path("../etc/passwd"), None);
        assert_eq!(sanitize_zip_relative_path("images/../../secret"), None);
    }

    #[test]
    fn rejects_absolute_path() {
        assert_eq!(sanitize_zip_relative_path("/etc/passwd"), None);
        assert_eq!(sanitize_zip_relative_path("C:\\Windows\\system32"), None);
    }

    #[test]
    fn rejects_empty_path() {
        assert_eq!(sanitize_zip_relative_path(""), None);
    }

    #[test]
    fn rejects_dot_only() {
        assert_eq!(sanitize_zip_relative_path("."), None);
        assert_eq!(sanitize_zip_relative_path("./"), None);
    }

    #[test]
    fn strips_current_dir_prefix() {
        assert_eq!(
            sanitize_zip_relative_path("./images/test.png"),
            Some(PathBuf::from("images/test.png"))
        );
    }

    #[test]
    fn nested_path_ok() {
        assert_eq!(
            sanitize_zip_relative_path("a/b/c/d.txt"),
            Some(PathBuf::from("a/b/c/d.txt"))
        );
    }
}
