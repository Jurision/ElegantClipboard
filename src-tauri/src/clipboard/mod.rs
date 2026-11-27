mod dedup;
pub(crate) mod file_clipboard;
pub(crate) mod format_write;
mod handler;
pub(crate) mod merge_paste;
mod monitor;
pub(crate) mod rtf_storage;
pub mod source_app;

pub(crate) use dedup::{
    canonical_url_text, compute_semantic_hash, is_url, semantic_hash_from_text,
};
pub use handler::*;
pub use monitor::*;

/// 从磁盘删除图片文件（含同名 .dib 伴侣文件），失败时记录日志，返回成功删除数。
pub fn cleanup_image_files(paths: &[String]) -> usize {
    let mut deleted = 0;
    for path in paths {
        let p = std::path::Path::new(path);
        match std::fs::remove_file(p) {
            Ok(()) => {
                tracing::debug!("Deleted image file: {}", path);
                deleted += 1;
            }
            Err(e) => {
                tracing::debug!("Failed to delete image file {}: {}", path, e);
            }
        }
        let dib = p.with_extension("dib");
        if dib != p && dib.exists() && std::fs::remove_file(&dib).is_ok() {
            tracing::debug!("Deleted companion DIB file: {}", dib.display());
        }
    }
    deleted
}

/// 从磁盘删除 staging 文件，并尝试清理空的 staging 子目录。
pub fn cleanup_staged_files(paths: &[String]) -> usize {
    let mut deleted = 0;
    let mut dirs: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
    for path in paths {
        let p = std::path::Path::new(path);
        if let Some(parent) = p.parent() {
            dirs.insert(parent.to_path_buf());
        }
        match std::fs::remove_file(p) {
            Ok(()) => {
                tracing::debug!("Deleted staged file: {}", path);
                deleted += 1;
            }
            Err(e) => {
                tracing::debug!("Failed to delete staged file {}: {}", path, e);
            }
        }
    }
    for dir in dirs {
        let _ = std::fs::remove_dir(&dir);
    }
    deleted
}

/// 删除条目关联的图片与 staging 文件。
pub fn cleanup_deleted_assets(image_paths: &[String], file_payloads: &[String]) {
    cleanup_image_files(image_paths);
    let staged: Vec<String> = file_payloads
        .iter()
        .flat_map(|p| file_clipboard::staged_paths_from_payload(Some(p.as_str())))
        .collect();
    cleanup_staged_files(&staged);
}

/// 扫描并清理磁盘上已不被任何数据库记录引用的孤儿图片（含孤儿 .dib）与孤儿 staged 文件。
/// 返回 `(删除的孤儿图片文件数, 删除的孤儿 staged 文件数)`。
pub fn cleanup_orphan_assets(
    db: &crate::database::Database,
    data_dir: &std::path::Path,
) -> (usize, usize) {
    let repo = crate::database::ClipboardRepository::new(db);
    let Ok(live_images) = repo.get_all_image_paths() else {
        return (0, 0);
    };
    let Ok(live_payloads) = repo.get_all_file_payloads() else {
        return (0, 0);
    };

    let mut kept_image_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for img in &live_images {
        let p = std::path::Path::new(img);
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            kept_image_names.insert(name.to_ascii_lowercase());
        }
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            kept_image_names.insert(format!("{}.dib", stem.to_ascii_lowercase()));
        }
    }

    let mut kept_staged_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    for payload in &live_payloads {
        for sp in file_clipboard::staged_paths_from_payload(Some(payload.as_str())) {
            kept_staged_paths.insert(normalize_win_path(&sp));
        }
    }

    let mut removed_images = 0usize;
    let images_dir = data_dir.join("images");
    if let Ok(entries) = std::fs::read_dir(&images_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !kept_image_names.contains(&name.to_ascii_lowercase())
                && std::fs::remove_file(&path).is_ok()
            {
                removed_images += 1;
            }
        }
    }

    let mut removed_staged = 0usize;
    let staged_dir = data_dir.join("staged");
    if staged_dir.is_dir() {
        removed_staged = prune_orphan_staged_dir(&staged_dir, &staged_dir, &kept_staged_paths);
    }

    if removed_images > 0 || removed_staged > 0 {
        tracing::info!(
            removed_images,
            removed_staged,
            "Cleaned up orphan media/staged files"
        );
    }
    (removed_images, removed_staged)
}

fn normalize_win_path(p: &str) -> String {
    p.replace('/', "\\").to_ascii_lowercase()
}

fn prune_orphan_staged_dir(
    root: &std::path::Path,
    dir: &std::path::Path,
    kept: &std::collections::HashSet<String>,
) -> usize {
    let mut removed = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            removed += prune_orphan_staged_dir(root, &path, kept);
            let _ = std::fs::remove_dir(&path);
        } else if path.is_file() {
            let norm = normalize_win_path(&path.to_string_lossy());
            if !kept.contains(&norm) && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    if dir != root {
        let _ = std::fs::remove_dir(dir);
    }
    removed
}

#[cfg(test)]
mod media_cleanup_tests {
    use super::*;
    use crate::database::{ClipboardRepository, ContentType, Database, NewClipboardItem};

    #[test]
    fn clear_media_and_orphan_gc_preserve_text_and_clean_dib() {
        let base = std::env::temp_dir().join(format!("ec_media_gc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let images_dir = base.join("images");
        let staged_dir = base.join("staged").join("abcd1234");
        std::fs::create_dir_all(&images_dir).unwrap();
        std::fs::create_dir_all(&staged_dir).unwrap();

        let db = Database::new(base.join("clipboard.db")).unwrap();
        let repo = ClipboardRepository::new(&db);

        // 1. Insert text item
        let text_id = repo
            .insert(NewClipboardItem {
                content_type: ContentType::Text,
                text_content: Some("keep me".into()),
                content_hash: "h_text".into(),
                semantic_hash: "s_text".into(),
                preview: Some("keep me".into()),
                byte_size: 7,
                ..Default::default()
            })
            .unwrap();

        // 2. Insert clearable image item + companion .dib + orphan .png/.dib
        let live_png = images_dir.join("liveimg.png");
        let live_dib = images_dir.join("liveimg.dib");
        let orphan_png = images_dir.join("orphan.png");
        let orphan_dib = images_dir.join("orphan.dib");
        for f in [&live_png, &live_dib, &orphan_png, &orphan_dib] {
            std::fs::write(f, b"img").unwrap();
        }
        repo.insert(NewClipboardItem {
            content_type: ContentType::Image,
            image_path: Some(live_png.to_string_lossy().to_string()),
            content_hash: "h_img".into(),
            semantic_hash: "s_img".into(),
            preview: Some("[图片]".into()),
            byte_size: 3,
            ..Default::default()
        })
        .unwrap();

        // 3. Insert orphan staged file
        let orphan_staged = staged_dir.join("dead.bin");
        std::fs::write(&orphan_staged, b"123").unwrap();

        // Orphan GC first should keep liveimg.png + liveimg.dib, remove orphan.png + orphan.dib + dead.bin
        let (rm_imgs, rm_stg) = cleanup_orphan_assets(&db, &base);
        assert_eq!(rm_imgs, 2);
        assert_eq!(rm_stg, 1);
        assert!(live_png.exists() && live_dib.exists());

        // Clearing media should delete the image item + both liveimg.png and liveimg.dib, while keeping text!
        let (deleted, img_paths, payloads) = repo.clear_clearable_media_all_groups().unwrap();
        assert_eq!(deleted, 1);
        cleanup_deleted_assets(&img_paths, &payloads);
        assert!(!live_png.exists() && !live_dib.exists());
        assert!(repo.get_by_id(text_id).unwrap().is_some());

        let _ = std::fs::remove_dir_all(&base);
    }
}
