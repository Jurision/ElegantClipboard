use super::file_clipboard;
use super::handler::{cleanup_capture_content, cleanup_stale_capture_files};
use super::source_app::SourceAppInfo;
use super::{ClipChangeSettings, ClipboardContent, ClipboardHandler, ImageCapture};
use crate::database::Database;
use clipboard_rs::common::RustImage;
use clipboard_rs::{
    Clipboard as ClipboardTrait, ClipboardContext, ClipboardHandler as CRHandler, ClipboardWatcher,
    ClipboardWatcherContext,
};
use image::ImageEncoder;
use parking_lot::{Mutex, RwLock};
use reqwest::header::{ACCEPT, CONTENT_TYPE, USER_AGENT};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use tauri::{AppHandle, Emitter};
use tracing::{debug, error, info, warn};

const MAX_REMOTE_IMAGE_DOWNLOAD_BYTES: usize = 50 * 1024 * 1024;
const REMOTE_IMAGE_TIMEOUT_SECS: u64 = 6;

/// 剪贴板监听服务
#[derive(Clone)]
pub struct ClipboardMonitor {
    running: Arc<AtomicBool>,
    /// 暂停计数器：> 0 时忽略剪贴板变化，防止并发复制操作竞态
    pause_count: Arc<AtomicU32>,
    /// 用户手动暂停（托盘菜单），独立于内部 pause_count
    user_paused: Arc<AtomicBool>,
    handler: Arc<RwLock<Option<Arc<ClipboardHandler>>>>,
    /// watcher 热路径读取，避免与 worker 争用 handler 锁
    clip_change_settings: Arc<RwLock<ClipChangeSettings>>,
    /// watcher 写入图片临时文件的目录
    capture_dir: Arc<RwLock<PathBuf>>,
    thread_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// 当前活动分组（None = 默认分组），与 AppState 共享
    active_group_id: Arc<Mutex<Option<i64>>>,
}

/// worker 线程接收的待处理剪贴板内容
struct CaptureWorkItem {
    content: ClipboardContent,
    source: Option<SourceAppInfo>,
    group_id: Option<i64>,
}

impl ClipboardMonitor {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            pause_count: Arc::new(AtomicU32::new(0)),
            user_paused: Arc::new(AtomicBool::new(false)),
            handler: Arc::new(RwLock::new(None)),
            clip_change_settings: Arc::new(RwLock::new(ClipChangeSettings::default())),
            capture_dir: Arc::new(RwLock::new(PathBuf::new())),
            thread_handle: Arc::new(Mutex::new(None)),
            active_group_id: Arc::new(Mutex::new(None)),
        }
    }

    /// 返回活动分组 Arc，供 AppState 共享
    pub fn active_group_id(&self) -> Arc<Mutex<Option<i64>>> {
        self.active_group_id.clone()
    }

    /// 初始化监控器（数据库与图片路径）
    pub fn init(&self, db: &Database, images_path: std::path::PathBuf) {
        let capture_dir = images_path.join("captures");
        std::fs::create_dir_all(&capture_dir).ok();
        cleanup_stale_capture_files(&capture_dir);

        let handler = Arc::new(ClipboardHandler::new(db, images_path));
        *self.clip_change_settings.write() = handler.get_clip_change_settings();
        *self.handler.write() = Some(handler);
        *self.capture_dir.write() = capture_dir;
        info!("Clipboard monitor initialized");
    }

    /// 设置变更后刷新 watcher 热路径缓存
    pub fn refresh_clip_change_settings(&self) {
        if let Some(handler) = self.handler.read().as_ref() {
            *self.clip_change_settings.write() = handler.get_clip_change_settings();
        }
    }

    /// 启动剪贴板监听（带自动重启 + 异步处理 worker）
    pub fn start(&self, app_handle: AppHandle) {
        // 用 compare_exchange 避免竞态
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            warn!("Clipboard monitor already running");
            return;
        }

        let running = self.running.clone();
        let pause_count = self.pause_count.clone();
        let user_paused = self.user_paused.clone();
        let handler = self.handler.clone();
        let active_group_id = self.active_group_id.clone();
        let capture_dir = self.capture_dir.clone();
        let clip_change_settings = self.clip_change_settings.clone();

        // ── 处理 worker 线程：从 channel 接收内容，串行处理 ──
        let (tx, rx) = mpsc::channel::<CaptureWorkItem>();

        let worker_handler = handler.clone();
        let worker_running = running.clone();
        let worker_app = app_handle.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("clipboard-worker".into())
            .spawn(move || {
                Self::run_capture_worker(rx, worker_handler, worker_running, worker_app);
            })
        {
            tracing::error!("Failed to spawn clipboard-worker thread: {e}");
            return;
        }

        // ── watcher 线程：OS 事件监听 + 快速校验 → 发送到 channel ──
        let handle = std::thread::spawn(move || {
            info!("Clipboard monitor thread started");

            // 带自动重启的监听循环
            let mut consecutive_failures: u32 = 0;
            const MAX_BACKOFF_MS: u64 = 5_000;

            while running.load(Ordering::SeqCst) {
                let clipboard_handler = MonitorHandler {
                    running: running.clone(),
                    pause_count: pause_count.clone(),
                    user_paused: user_paused.clone(),
                    app_handle: app_handle.clone(),
                    active_group_id: active_group_id.clone(),
                    work_tx: tx.clone(),
                    capture_dir: capture_dir.clone(),
                    clip_change_settings: clip_change_settings.clone(),
                };

                let mut watcher = match ClipboardWatcherContext::new() {
                    Ok(w) => w,
                    Err(e) => {
                        error!("Failed to create clipboard watcher: {}", e);
                        break;
                    }
                };
                watcher.add_handler(clipboard_handler);

                info!("Clipboard watcher started");
                // start_watch() 阻塞直到 Stop 回调或内部错误
                watcher.start_watch();
                if !running.load(Ordering::SeqCst) {
                    break;
                }
                // 异常退出 → 重启
                consecutive_failures += 1;
                let backoff = (100 * 2u64.pow(consecutive_failures.min(6))).min(MAX_BACKOFF_MS);
                warn!(
                    "Clipboard watcher exited, restarting in {}ms (failure #{})",
                    backoff, consecutive_failures
                );
                std::thread::sleep(std::time::Duration::from_millis(backoff));
            }

            // tx drop → worker 线程的 rx.recv() 返回 Err → worker 退出
            drop(tx);
            running.store(false, Ordering::SeqCst);
            info!("Clipboard monitor thread stopped");
        });

        // 保存线程句柄以便清理
        *self.thread_handle.lock() = Some(handle);
    }

    /// 处理 worker 主循环：串行处理剪贴板内容，快速合并连续事件
    fn run_capture_worker(
        rx: mpsc::Receiver<CaptureWorkItem>,
        handler: Arc<RwLock<Option<Arc<ClipboardHandler>>>>,
        running: Arc<AtomicBool>,
        app_handle: AppHandle,
    ) {
        info!("Clipboard worker thread started");

        while running.load(Ordering::SeqCst) {
            let Ok(mut item) = rx.recv() else {
                break;
            };

            // 防抖：等待 30ms 让快速连续事件（如 Firefox/Zen 多次 SetClipboardData）合并
            std::thread::sleep(std::time::Duration::from_millis(30));

            while let Ok(newer) = rx.try_recv() {
                cleanup_capture_content(&item.content);
                item = newer;
            }

            let handler = handler.read().clone();
            let Some(h) = handler else {
                cleanup_capture_content(&item.content);
                continue;
            };

            if !h.is_content_type_allowed(&item.content) {
                cleanup_capture_content(&item.content);
                debug!("Clipboard change ignored (content type not allowed)");
                continue;
            }

            // catch_unwind 防止单条异常数据的 panic 杀死整个进程（panic=abort）
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                h.process(item.content, item.source, item.group_id)
            }));

            match result {
                Ok(Ok(Some(id))) => {
                    debug!("Processed clipboard item: {}", id);
                    let _ = app_handle.emit("clipboard-updated", id);
                }
                Ok(Ok(None)) => {
                    debug!("Clipboard content already exists");
                }
                Ok(Err(e)) => {
                    error!("Failed to process clipboard: {}", e);
                }
                Err(panic_info) => {
                    let msg = if let Some(s) = panic_info.downcast_ref::<&str>() {
                        s.to_string()
                    } else if let Some(s) = panic_info.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "unknown panic".to_string()
                    };
                    error!("Clipboard worker panic during process(): {}", msg);
                }
            }
        }

        info!("Clipboard worker thread stopped");
    }

    /// 暂停监控（递增暂停计数，支持多个并发暂停）
    pub fn pause(&self) {
        let count = self.pause_count.fetch_add(1, Ordering::SeqCst);
        debug!("Clipboard monitor paused (count: {})", count + 1);
    }

    /// 恢复监控（递减暂停计数，归零时真正恢复）
    pub fn resume(&self) {
        if let Ok(prev) =
            self.pause_count
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                    if current > 0 { Some(current - 1) } else { None }
                })
        {
            debug!("Clipboard monitor resume (count: {})", prev - 1);
        } else {
            warn!("Resume called when not paused");
        }
    }

    pub fn is_paused(&self) -> bool {
        self.pause_count.load(Ordering::SeqCst) > 0
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn toggle_user_pause(&self) -> bool {
        let was = self.user_paused.fetch_xor(true, Ordering::SeqCst);
        let now = !was;
        info!("Clipboard monitor user pause toggled: {}", now);
        now
    }
}

impl Default for ClipboardMonitor {
    fn default() -> Self {
        Self::new()
    }
}

struct MonitorHandler {
    running: Arc<AtomicBool>,
    pause_count: Arc<AtomicU32>,
    user_paused: Arc<AtomicBool>,
    #[allow(dead_code)]
    app_handle: AppHandle,
    active_group_id: Arc<Mutex<Option<i64>>>,
    work_tx: mpsc::Sender<CaptureWorkItem>,
    capture_dir: Arc<RwLock<PathBuf>>,
    clip_change_settings: Arc<RwLock<ClipChangeSettings>>,
}

impl CRHandler for MonitorHandler {
    fn on_clipboard_change(&mut self) {
        if !self.running.load(Ordering::SeqCst) {
            return;
        }

        if self.pause_count.load(Ordering::SeqCst) > 0 || self.user_paused.load(Ordering::SeqCst) {
            debug!("Clipboard change ignored (paused)");
            return;
        }

        let source = super::source_app::get_clipboard_source_app();

        let settings = self.clip_change_settings.read().clone();
        if settings.is_source_app_excluded(&source) {
            debug!(
                "Clipboard change ignored (source app excluded: {:?})",
                source.as_ref().map(|s| &s.app_name)
            );
            return;
        }
        let max_image_bytes = settings.max_image_bytes;
        let capture_dir = self.capture_dir.read().clone();

        let observe = crate::commands::translate::selection::observe_copy();
        let Some(content) = read_clipboard_content_with_retry(max_image_bytes, &capture_dir) else {
            return;
        };

        observe(matches!(
            &content,
            ClipboardContent::Text(_)
                | ClipboardContent::Html { text: Some(_), .. }
                | ClipboardContent::Rtf { text: Some(_), .. }
        ));
        let group_id = *self.active_group_id.lock();

        let item = CaptureWorkItem {
            content,
            source,
            group_id,
        };
        if self.work_tx.send(item).is_err() {
            warn!("Clipboard worker channel closed, dropping event");
        }
    }
}

fn read_clipboard_content_with_retry(
    max_image_bytes: usize,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    const RETRY_DELAYS_MS: [u64; 7] = [0, 40, 80, 140, 220, 360, 560];

    for (attempt, &delay) in RETRY_DELAYS_MS.iter().enumerate() {
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            debug!(
                "Clipboard read retry {}/{}",
                attempt + 1,
                RETRY_DELAYS_MS.len()
            );
        }

        match read_clipboard_content(max_image_bytes, capture_dir) {
            Some(content) => return Some(content),
            None if attempt + 1 < RETRY_DELAYS_MS.len() => {
                if let Ok(ctx) = ClipboardContext::new()
                    && file_clipboard::clipboard_has_pending_files(&ctx)
                {
                    debug!("Clipboard file data pending, will retry");
                }
                debug!("Clipboard read returned nothing, will retry");
                continue;
            }
            None => {
                warn!(
                    "Clipboard read failed after {} attempts",
                    RETRY_DELAYS_MS.len()
                );
                return None;
            }
        }
    }
    None
}

fn read_clipboard_content(
    max_image_bytes: usize,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    const MAX_RETRIES: u32 = 2;

    for attempt in 0..=MAX_RETRIES {
        #[cfg(target_os = "windows")]
        let seq_before =
            unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };

        let result = read_clipboard_content_inner(max_image_bytes, capture_dir);

        #[cfg(target_os = "windows")]
        {
            let seq_after =
                unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
            if seq_before != seq_after && attempt < MAX_RETRIES {
                debug!(
                    "Clipboard changed during read (attempt {}/{}), retrying",
                    attempt + 1,
                    MAX_RETRIES + 1
                );
                continue;
            }
        }

        return result;
    }
    None
}

fn read_clipboard_content_inner(
    max_image_bytes: usize,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    let ctx = match ClipboardContext::new() {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "Failed to create clipboard context: {} (clipboard may be locked by another app)",
                e
            );
            return None;
        }
    };

    // ── 1. 文件：捕获 CF_HDROP 原始数据 + 伴生格式 ──
    if let Some(file_capture) = file_clipboard::capture_from_clipboard(&ctx) {
        debug!(
            "Got {} file(s) from clipboard (hdrop={}, extras={})",
            file_capture.paths.len(),
            file_capture.hdrop_raw.is_some(),
            file_capture.extra_formats.len()
        );
        return Some(ClipboardContent::Files(file_capture));
    }

    // ── 2. 探测所有文本格式（不短路） ──
    let html: Option<String> = ctx.get_html().ok().filter(|h| !h.is_empty());
    let rtf: Option<String> = read_rtf_from_context(&ctx);
    let text: Option<String> = ctx.get_text().ok().filter(|t| !t.is_empty());

    let has_text = html.is_some() || rtf.is_some() || text.is_some();

    // ── 3. 探测图片格式 ──
    let image_result = ctx.get_image_dib().ok();

    // WPS 单元格图片不会提供标准位图格式，而是同时提供 DISPIMG 公式和
    // 指向 ksohtml 临时 PNG 的 HTML。必须在临时文件仍存在时立即复制。
    if let Some(path) = wps_dispimg_local_image_path(html.as_deref(), text.as_deref()) {
        if let Some(content) = load_local_image_capture(&path, max_image_bytes, capture_dir) {
            debug!("Captured WPS DISPIMG source as image: {:?}", path);
            return Some(content);
        }

        warn!("Failed to capture WPS DISPIMG source: {:?}", path);
    }

    // 图片站点/网页应用复制图片时常只放一个 image-only HTML 片段：
    // <img src="blob:..."> 或 <img src="https://...">。保存为 HTML 后只会显示源码。
    if let Some(src) = html.as_deref().and_then(image_only_html_src) {
        if let Some((img, dib_bytes)) = image_result
            && let Some(content) = write_image_capture(img, dib_bytes, max_image_bytes, capture_dir)
        {
            debug!("Got image-only HTML with readable image data; storing as image");
            return Some(content);
        }

        if is_remote_image_url(&src) {
            if let Some(content) = download_remote_image_capture(&src, max_image_bytes, capture_dir)
            {
                debug!("Downloaded image-only HTML source as image: {}", src);
                return Some(content);
            }

            warn!(
                "Failed to download image-only HTML source; storing URL text instead: {}",
                src
            );
            return Some(ClipboardContent::Text(src));
        }

        if is_blob_url(&src) {
            debug!("Ignoring blob image-only HTML without readable image data");
            return None;
        }

        debug!(
            "Ignoring image-only HTML with unsupported image source: {}",
            src
        );
        return None;
    }

    // ── 4. 按语义决定类型 ──
    // Word/WPS/浏览器等复制富文本时会同时放 CF_DIB（文字位图预览），
    // 此时应优先作为富文本存储，而非图片。
    if has_text {
        if let Some(html) = html {
            debug!(
                "Got HTML from clipboard: {} bytes, rtf={}, text={}",
                html.len(),
                rtf.is_some(),
                text.is_some()
            );
            return Some(ClipboardContent::Html { html, text, rtf });
        }
        if let Some(rtf) = rtf {
            debug!("Got RTF from clipboard: {} bytes", rtf.len());
            return Some(ClipboardContent::Rtf { rtf, text });
        }
        if let Some(text) = text {
            debug!("Got text from clipboard: {} bytes", text.len());
            return Some(ClipboardContent::Text(text));
        }
    }

    // ── 5. 纯图片（无文本格式） ──
    if let Some((img, dib_bytes)) = image_result
        && let Some(content) = write_image_capture(img, dib_bytes, max_image_bytes, capture_dir)
    {
        return Some(content);
    }

    debug!("No recognizable content in clipboard");
    None
}

/// 将剪贴板图片编码为 PNG 写入临时文件，避免大 Vec 在 channel/worker 间传递
/// 如果有原始 CF_DIB 数据，同时写入 .dib 伴侣文件
fn write_image_capture(
    img: impl RustImage,
    dib_bytes: Option<Vec<u8>>,
    max_image_bytes: usize,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    let (width, height) = img.get_size();
    debug!("Got image from clipboard: {}x{}", width, height);

    if image_exceeds_max_rgba_bytes(width, height, max_image_bytes) {
        return None;
    }

    let png_bytes = match img.to_png() {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!("Failed to convert clipboard image to PNG: {}", e);
            return None;
        }
    };
    let bytes = png_bytes.get_bytes();

    write_png_capture(bytes, width, height, dib_bytes, capture_dir)
}

fn download_remote_image_capture(
    url: &str,
    max_image_bytes: usize,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    let encoded_limit = remote_image_encoded_limit(max_image_bytes);
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(REMOTE_IMAGE_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .ok()?;

    let response = client
        .get(url)
        .header(USER_AGENT, "ElegantClipboard/remote-image-capture")
        .header(ACCEPT, "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
        .send()
        .and_then(|resp| resp.error_for_status())
        .ok()?;

    if let Some(content_type) = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    {
        let content_type = content_type.to_ascii_lowercase();
        if !content_type.starts_with("image/") {
            warn!(
                "Remote image-only HTML source returned non-image content-type: {}",
                content_type
            );
            return None;
        }
    }

    if let Some(content_length) = response.content_length()
        && content_length > encoded_limit as u64
    {
        warn!(
            "Remote image-only HTML source is too large: {} > {} bytes",
            content_length, encoded_limit
        );
        return None;
    }

    let bytes = response.bytes().ok()?;
    if bytes.len() > encoded_limit {
        warn!(
            "Remote image-only HTML source exceeded download limit: {} > {} bytes",
            bytes.len(),
            encoded_limit
        );
        return None;
    }

    let decoded = match image::load_from_memory(&bytes) {
        Ok(image) => image,
        Err(e) => {
            warn!("Failed to decode remote image-only HTML source: {}", e);
            return None;
        }
    };
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if image_exceeds_max_rgba_bytes(width, height, max_image_bytes) {
        return None;
    }

    let mut png_bytes = Vec::new();
    if image::codecs::png::PngEncoder::new(&mut png_bytes)
        .write_image(rgba.as_raw(), width, height, image::ColorType::Rgba8.into())
        .is_err()
    {
        return None;
    }

    write_png_capture(&png_bytes, width, height, None, capture_dir)
}

fn load_local_image_capture(
    path: &std::path::Path,
    max_image_bytes: usize,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    let encoded_limit = remote_image_encoded_limit(max_image_bytes);
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > encoded_limit as u64 {
        return None;
    }

    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > encoded_limit {
        return None;
    }

    let decoded = match image::load_from_memory(&bytes) {
        Ok(image) => image,
        Err(e) => {
            warn!("Failed to decode local HTML image source: {}", e);
            return None;
        }
    };
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if image_exceeds_max_rgba_bytes(width, height, max_image_bytes) {
        return None;
    }

    let mut png_bytes = Vec::new();
    if image::codecs::png::PngEncoder::new(&mut png_bytes)
        .write_image(rgba.as_raw(), width, height, image::ColorType::Rgba8.into())
        .is_err()
    {
        return None;
    }

    write_png_capture(&png_bytes, width, height, None, capture_dir)
}

fn remote_image_encoded_limit(max_image_bytes: usize) -> usize {
    if max_image_bytes > 0 {
        max_image_bytes.min(MAX_REMOTE_IMAGE_DOWNLOAD_BYTES)
    } else {
        MAX_REMOTE_IMAGE_DOWNLOAD_BYTES
    }
}

fn image_exceeds_max_rgba_bytes(width: u32, height: u32, max_image_bytes: usize) -> bool {
    if max_image_bytes == 0 {
        return false;
    }

    let rgba_bytes = (width as u64)
        .saturating_mul(height as u64)
        .saturating_mul(4);
    if rgba_bytes > max_image_bytes as u64 {
        warn!(
            "Clipboard image {}x{} (~{} bytes RGBA) exceeds max {} bytes, skipping",
            width, height, rgba_bytes, max_image_bytes
        );
        return true;
    }

    false
}

fn write_png_capture(
    bytes: &[u8],
    width: u32,
    height: u32,
    dib_bytes: Option<Vec<u8>>,
    capture_dir: &std::path::Path,
) -> Option<ClipboardContent> {
    let byte_size = bytes.len();

    let temp_path = capture_dir.join(format!(
        "cap_{}.tmp",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    if std::fs::write(&temp_path, bytes).is_err() {
        return None;
    }
    debug!(
        "Wrote capture temp PNG: {} bytes -> {:?}",
        byte_size, temp_path
    );

    // 写入 DIB 伴侣文件（如果有的话）
    let dib_path = dib_bytes.and_then(|dib| {
        let dib_path = temp_path.with_extension("dib");
        if std::fs::write(&dib_path, &dib).is_ok() {
            debug!(
                "Wrote capture temp DIB: {} bytes -> {:?}",
                dib.len(),
                dib_path
            );
            Some(dib_path)
        } else {
            None
        }
    });

    Some(ClipboardContent::ImageFile(ImageCapture {
        temp_path,
        width,
        height,
        byte_size,
        dib_path,
    }))
}

fn read_rtf_from_context(ctx: &ClipboardContext) -> Option<String> {
    let bytes = ctx.get_buffer("Rich Text Format").ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(super::rtf_storage::encode_rtf_for_storage(&bytes))
}

#[cfg(test)]
fn is_ephemeral_blob_image_html(html: &str) -> bool {
    image_only_html_src(html).is_some_and(|src| is_blob_url(&src))
}

fn wps_dispimg_local_image_path(html: Option<&str>, text: Option<&str>) -> Option<PathBuf> {
    let formula = text?.trim();
    if !formula
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("=DISPIMG("))
        || !formula.ends_with(')')
    {
        return None;
    }

    let src = first_img_src(html?)?;
    local_file_url_to_path(&decode_html_attr_value(src.trim()))
}

fn local_file_url_to_path(src: &str) -> Option<PathBuf> {
    let trimmed = src.trim();
    if !trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return None;
    }

    let path_part = trimmed[5..].trim_start_matches('/');
    let decoded = urlencoding::decode(path_part).ok()?;
    let normalized = decoded.replace('/', "\\");
    let bytes = normalized.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }

    Some(PathBuf::from(normalized))
}

fn image_only_html_src(html: &str) -> Option<String> {
    let mut visible_text = String::new();
    let mut chars = html.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '<' {
            visible_text.push(ch);
            continue;
        }

        if chars.peek() == Some(&'!') {
            for c in chars.by_ref() {
                if c == '>' {
                    break;
                }
            }
            continue;
        }

        for c in chars.by_ref() {
            if c == '>' {
                break;
            }
        }
    }

    if !visible_text.trim().is_empty() {
        return None;
    }

    first_img_src(html).map(|src| decode_html_attr_value(src.trim()))
}

fn first_img_src(html: &str) -> Option<&str> {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0;

    while let Some(relative_pos) = lower[search_from..].find("<img") {
        let img_pos = search_from + relative_pos;
        let after_img_start = img_pos + 4;
        let relative_tag_end = lower[after_img_start..].find('>')?;
        let tag_end = after_img_start + relative_tag_end;
        let tag = &html[after_img_start..tag_end];
        if let Some(src) = img_tag_src(tag) {
            return Some(src);
        }
        search_from = tag_end + 1;
    }

    None
}

fn img_tag_src(tag: &str) -> Option<&str> {
    let bytes = tag.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let name_start = i;
        while i < bytes.len() && is_html_attr_name_byte(bytes[i]) {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let name = &tag[name_start..i];

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let value_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let value = &tag[value_start..i];
            if i < bytes.len() {
                i += 1;
            }
            value
        } else {
            let value_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            &tag[value_start..i]
        };

        if name.eq_ignore_ascii_case("src") {
            return Some(value);
        }
    }

    None
}

fn is_html_attr_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':')
}

fn is_blob_url(src: &str) -> bool {
    src.trim_start().to_ascii_lowercase().starts_with("blob:")
}

fn is_remote_image_url(src: &str) -> bool {
    let lower = src.trim_start().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn decode_html_attr_value(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut rest = value;

    while !rest.is_empty() {
        if let Some((ch, consumed)) = consume_html_entity(rest) {
            decoded.push(ch);
            rest = &rest[consumed..];
            continue;
        }

        let ch = rest.chars().next().expect("rest is not empty");
        decoded.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    decoded
}

fn consume_html_entity(rest: &str) -> Option<(char, usize)> {
    for (entity, ch) in [
        ("&amp;", '&'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&apos;", '\''),
        ("&lt;", '<'),
        ("&gt;", '>'),
    ] {
        if rest
            .get(..entity.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(entity))
        {
            return Some((ch, entity.len()));
        }
    }

    if !rest.starts_with("&#") {
        return None;
    }
    let semi = rest.find(';')?;
    let body = &rest[2..semi];
    let (radix, digits) =
        if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
            (16, hex)
        } else {
            (10, body)
        };
    if digits.is_empty() {
        return None;
    }
    let code = u32::from_str_radix(digits, radix).ok()?;
    let ch = char::from_u32(code)?;
    Some((ch, semi + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ephemeral_blob_image_html() {
        let html = r#"
            <html>
            <body>
            <!--StartFragment--><img src="blob:https://web.whatsapp.com/93be25b7-d3b1-40c1-9e7c-79354bb4acea"/><!--EndFragment-->
            </body>
            </html>
        "#;

        assert!(is_ephemeral_blob_image_html(html));
    }

    #[test]
    fn does_not_treat_regular_rich_html_as_ephemeral_blob_image() {
        let html = r#"
            <html>
            <body>
            <!--StartFragment--><p><strong>Hello</strong> world</p><img src="https://example.com/image.png"/><!--EndFragment-->
            </body>
            </html>
        "#;

        assert!(!is_ephemeral_blob_image_html(html));
    }

    #[test]
    fn only_treats_blob_url_in_img_src_as_ephemeral_blob_image() {
        let html = r#"
            <html>
            <body>
            <!--StartFragment--><img src="https://example.com/image.png" alt="blob:https://web.whatsapp.com/not-the-src"/><!--EndFragment-->
            </body>
            </html>
        "#;

        assert!(!is_ephemeral_blob_image_html(html));
    }

    #[test]
    fn extracts_remote_image_only_html_src_with_entities() {
        let html = r#"
            <html>
            <body>
            <!--StartFragment--><img src="https://pbs.twimg.com/media/HMrfa0_XYAAUSlH?format=jpg&amp;name=large" alt="Image"/><!--EndFragment-->
            </body>
            </html>
        "#;

        assert_eq!(
            image_only_html_src(html).as_deref(),
            Some("https://pbs.twimg.com/media/HMrfa0_XYAAUSlH?format=jpg&name=large")
        );
    }

    #[test]
    fn does_not_extract_remote_image_src_from_rich_html_with_text() {
        let html = r#"
            <html>
            <body>
            <!--StartFragment--><p>caption</p><img src="https://example.com/image.jpg"/><!--EndFragment-->
            </body>
            </html>
        "#;

        assert_eq!(image_only_html_src(html), None);
    }

    #[test]
    fn extracts_wps_dispimg_local_image_path() {
        let html = r#"
            <html>
            <head><style>td { color: #000; }</style></head>
            <body>
            <table><tr><td><img src="file:///C:\Fixtures\tester\AppData\Local\Temp\ksohtml\clip_cell_image127.png"></td></tr></table>
            </body>
            </html>
        "#;

        assert_eq!(
            wps_dispimg_local_image_path(
                Some(html),
                Some(r#"=DISPIMG("ID_4C81F4FC02BB474CA8B244DA2AD14E5E",1)"#)
            ),
            Some(PathBuf::from(
                r"C:\Fixtures\tester\AppData\Local\Temp\ksohtml\clip_cell_image127.png"
            ))
        );
    }

    #[test]
    fn does_not_treat_regular_wps_table_html_as_dispimg() {
        let html = r#"<table><tr><td><img src="file:///C:\Temp\cell.png"></td></tr></table>"#;

        assert_eq!(
            wps_dispimg_local_image_path(Some(html), Some("普通单元格文字")),
            None
        );
    }

    #[test]
    fn image_burst_scale() {
        if std::env::var_os("EC_SCALE_CHECK").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("synthetic.png");
        image::RgbaImage::from_fn(3840, 2160, |x, y| {
            image::Rgba([x as u8, y as u8, (x ^ y) as u8, 255])
        })
        .save(&path)
        .unwrap();
        assert!(load_local_image_capture(&path, 1024, &dir).is_none());
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let Some(ClipboardContent::ImageFile(ref c)) =
                load_local_image_capture(&path, 50 * 1024 * 1024, &dir)
            else {
                panic!("capture")
            };
            assert_eq!((c.width, c.height), (3840, 2160));
            println!(
                "SCALE image4k ms={} size={}",
                t.elapsed().as_millis(),
                c.byte_size
            );
        }
    }
    #[test]
    fn captures_wps_local_image_file() {
        let capture_dir = std::env::temp_dir().join(format!(
            "elegant_clipboard_wps_image_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&capture_dir).unwrap();
        let source_path = capture_dir.join("wps_source.png");

        let source = image::RgbaImage::from_pixel(3, 2, image::Rgba([20, 40, 60, 255]));
        source.save(&source_path).unwrap();

        let content =
            load_local_image_capture(&source_path, 50 * 1024 * 1024, &capture_dir).unwrap();
        match &content {
            ClipboardContent::ImageFile(capture) => {
                assert_eq!((capture.width, capture.height), (3, 2));
                assert!(capture.temp_path.exists());
                assert!(capture.byte_size > 0);
            }
            other => panic!("expected image capture, got {other:?}"),
        }

        drop(content);
        let _ = std::fs::remove_dir_all(capture_dir);
    }

    #[test]
    fn downloads_remote_image_only_html_source_as_image_capture() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let mut jpeg = Vec::new();
        let rgb = image::RgbImage::from_pixel(2, 1, image::Rgb([64, 128, 192]));
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(rgb.as_raw(), 2, 1, image::ColorType::Rgb8.into())
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                jpeg.len()
            );
            stream.write_all(headers.as_bytes()).unwrap();
            stream.write_all(&jpeg).unwrap();
        });

        let capture_dir = std::env::temp_dir().join(format!(
            "elegant_clipboard_remote_image_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&capture_dir).unwrap();

        let content = download_remote_image_capture(
            &format!("http://{addr}/image.jpg"),
            50 * 1024 * 1024,
            &capture_dir,
        )
        .unwrap();

        match &content {
            ClipboardContent::ImageFile(capture) => {
                assert_eq!((capture.width, capture.height), (2, 1));
                assert!(capture.temp_path.exists());
                assert!(capture.byte_size > 0);
            }
            other => panic!("expected image capture, got {other:?}"),
        }

        drop(content);
        let _ = std::fs::remove_dir_all(capture_dir);
    }
}
