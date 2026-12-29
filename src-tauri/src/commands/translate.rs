use clipboard_rs::Clipboard as ClipboardTrait;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tauri::{Emitter, Manager, State};

use super::AppState;
use crate::database;

fn ensure_translate_available(db: &crate::database::Database) -> Result<(), String> {
    let repo = database::SettingsRepository::new(db);
    if !repo.get_bool("plugin_translate_enabled", false) {
        return Err("TRANSLATE:PLUGIN_DISABLED".to_string());
    }
    if !repo.get_bool("translate_enabled", false) {
        return Err("TRANSLATE:FEATURE_DISABLED".to_string());
    }
    Ok(())
}

fn ensure_translate_selection_available(db: &crate::database::Database) -> Result<(), String> {
    ensure_translate_available(db)?;
    let repo = database::SettingsRepository::new(db);
    if !repo.get_bool("translate_selection_enabled", false) {
        return Err("TRANSLATE:SELECTION_DISABLED".to_string());
    }
    Ok(())
}

/// 通用 HTTP 响应处理：检查状态码、读取文本、解析 JSON。
fn parse_response(
    resp: reqwest::blocking::Response,
    provider: &str,
) -> Result<serde_json::Value, String> {
    let status = resp.status();
    let text = resp
        .text()
        .map_err(|e| format!("TRANSLATE:READ_RESPONSE_FAILED:{e}"))?;
    if !status.is_success() {
        return Err(format!(
            "TRANSLATE:PROVIDER_ERROR:{provider}:{status}:{text}"
        ));
    }
    serde_json::from_str(&text).map_err(|e| format!("TRANSLATE:PARSE_RESPONSE_FAILED:{e}"))
}

/// 构建 HTTP 客户端（根据代理配置）
fn build_client(proxy_mode: &str, proxy_url: &str) -> Result<reqwest::blocking::Client, String> {
    let builder = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30));

    let builder = crate::proxy::apply_proxy(builder, proxy_mode, proxy_url)?;

    builder
        .build()
        .map_err(|e| format!("TRANSLATE:CREATE_CLIENT_FAILED:{e}"))
}

/// 微软翻译（通过 Edge 免费接口，无需 API Key）
fn translate_microsoft(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
) -> Result<String, String> {
    let token = client
        .get("https://edge.microsoft.com/translate/auth")
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0")
        .send()
        .map_err(|e| format!("TRANSLATE:TOKEN_FAILED:{e}"))?
        .text()
        .map_err(|e| format!("TRANSLATE:TOKEN_READ_FAILED:{e}"))?;

    if token.is_empty() || token.len() < 20 {
        return Err(format!("TRANSLATE:TOKEN_INVALID:{token}"));
    }

    let from_param = if from == "auto" { "" } else { from };
    let url = format!(
        "https://api-edge.cognitive.microsofttranslator.com/translate?api-version=3.0&to={to}{from_part}",
        to = to,
        from_part = if from_param.is_empty() {
            String::new()
        } else {
            format!("&from={from_param}")
        },
    );
    let body = serde_json::json!([{ "Text": text }]);
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0")
        .json(&body)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let arr = parse_response(resp, "microsoft")?;
    arr[0]["translations"][0]["text"]
        .as_str()
        .map(std::string::ToString::to_string)
        .ok_or_else(|| "TRANSLATE:INVALID_FORMAT".to_string())
}

/// DeepLX 翻译（自定义接口地址）
fn translate_deeplx(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
    endpoint: &str,
) -> Result<String, String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err("TRANSLATE:INVALID_CONFIG:DEEPLX_ENDPOINT".to_string());
    }
    let source_lang = if from == "auto" { "" } else { from };
    let body = serde_json::json!({
        "text": text,
        "source_lang": source_lang,
        "target_lang": to,
    });
    let resp = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let val = parse_response(resp, "DeepLX")?;
    if let Some(data) = val["data"].as_str()
        && !data.is_empty()
    {
        return Ok(data.to_string());
    }
    if let Some(alternatives) = val["alternatives"].as_array()
        && let Some(first) = alternatives.first().and_then(|v| v.as_str())
    {
        return Ok(first.to_string());
    }
    Err(format!("TRANSLATE:INVALID_FORMAT:{val}"))
}

/// 谷歌翻译（免费接口）
fn translate_google_free(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
) -> Result<String, String> {
    let sl = if from == "auto" { "auto" } else { from };
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl={sl}&tl={to}&dt=t&q={q}",
        sl = sl,
        to = to,
        q = urlencoding::encode(text),
    );
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let val = parse_response(resp, "google")?;
    let mut result = String::new();
    if let Some(sentences) = val[0].as_array() {
        for sentence in sentences {
            if let Some(t) = sentence[0].as_str() {
                result.push_str(t);
            }
        }
    }
    if result.is_empty() {
        Err("TRANSLATE:EMPTY_RESULT".to_string())
    } else {
        Ok(result)
    }
}

/// 谷歌翻译（API Key 版）
fn translate_google_api(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
    api_key: &str,
) -> Result<String, String> {
    if api_key.is_empty() {
        return Err("TRANSLATE:INVALID_CONFIG:GOOGLE_API_KEY".to_string());
    }
    let source = if from == "auto" { "" } else { from };
    let url = format!("https://translation.googleapis.com/language/translate/v2?key={api_key}");
    let mut body = serde_json::json!({ "q": text, "target": to, "format": "text" });
    if !source.is_empty() {
        body["source"] = serde_json::json!(source);
    }
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let val = parse_response(resp, "google_api")?;
    val["data"]["translations"][0]["translatedText"]
        .as_str()
        .map(std::string::ToString::to_string)
        .ok_or_else(|| "TRANSLATE:INVALID_FORMAT".to_string())
}

/// 百度翻译
fn translate_baidu(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
    app_id: &str,
    secret_key: &str,
) -> Result<String, String> {
    if app_id.is_empty() || secret_key.is_empty() {
        return Err("TRANSLATE:INVALID_CONFIG:BAIDU_CREDENTIALS".to_string());
    }
    fn map_lang(lang: &str) -> &str {
        match lang {
            "auto" => "auto",
            "zh" => "zh",
            "en" => "en",
            "ja" => "jp",
            "ko" => "kor",
            "fr" => "fra",
            "de" => "de",
            "es" => "spa",
            "pt" => "pt",
            "ru" => "ru",
            "ar" => "ara",
            "it" => "it",
            "th" => "th",
            "vi" => "vie",
            other => other,
        }
    }
    let from_baidu = map_lang(from);
    let to_baidu = map_lang(to);
    let salt = chrono::Utc::now().timestamp_millis().to_string();
    let sign_str = format!("{app_id}{text}{salt}{secret_key}");
    let sign = format!("{:x}", md5::compute(sign_str.as_bytes()));
    let params = [
        ("q", text),
        ("from", from_baidu),
        ("to", to_baidu),
        ("appid", app_id),
        ("salt", &salt),
        ("sign", &sign),
    ];
    let resp = client
        .post("https://fanyi-api.baidu.com/api/trans/vip/translate")
        .form(&params)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let val = parse_response(resp, "baidu")?;
    if let Some(err_code) = val["error_code"].as_str() {
        let err_msg = val["error_msg"].as_str().unwrap_or("UNKNOWN");
        return Err(format!("TRANSLATE:PROVIDER_ERROR:{err_code}:{err_msg}"));
    }
    let results = val["trans_result"]
        .as_array()
        .ok_or_else(|| "TRANSLATE:INVALID_FORMAT".to_string())?;
    let translated: Vec<&str> = results.iter().filter_map(|r| r["dst"].as_str()).collect();
    if translated.is_empty() {
        Err("TRANSLATE:EMPTY_RESULT".to_string())
    } else {
        Ok(translated.join("\n"))
    }
}

fn youdao_language(lang: &str) -> &str {
    match lang {
        "auto" => "auto",
        "zh" => "zh-CHS",
        "en" => "en",
        "ja" => "ja",
        "ko" => "ko",
        "fr" => "fr",
        "de" => "de",
        "es" => "es",
        "pt" => "pt",
        "ru" => "ru",
        "ar" => "ar",
        "it" => "it",
        "th" => "th",
        "vi" => "vi",
        other => other,
    }
}

/// 有道 v3 签名中的 input：20 字符以内用原文，否则为前 10 字符 + 字符数 + 后 10 字符。
fn youdao_sign_input(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 20 {
        return text.to_string();
    }
    let head: String = chars.iter().take(10).collect();
    let tail: String = chars.iter().skip(chars.len() - 10).collect();
    format!("{head}{}{tail}", chars.len())
}

fn parse_youdao_result(val: &serde_json::Value) -> Result<String, String> {
    let error_code = val["errorCode"]
        .as_str()
        .map(str::to_string)
        .or_else(|| val["errorCode"].as_i64().map(|code| code.to_string()))
        .unwrap_or_else(|| "UNKNOWN".to_string());
    if error_code != "0" {
        return Err(format!("TRANSLATE:PROVIDER_ERROR:youdao:{error_code}"));
    }

    let translations = val["translation"]
        .as_array()
        .ok_or_else(|| "TRANSLATE:INVALID_FORMAT:youdao.translation".to_string())?;
    let translated: Vec<&str> = translations
        .iter()
        .filter_map(|item| item.as_str())
        .collect();
    if translated.is_empty() {
        Err("TRANSLATE:EMPTY_RESULT".to_string())
    } else {
        Ok(translated.join("\n"))
    }
}

/// 有道智云文本翻译（v3 SHA-256 签名）。
fn translate_youdao(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
    app_key: &str,
    app_secret: &str,
) -> Result<String, String> {
    if app_key.trim().is_empty() || app_secret.trim().is_empty() {
        return Err("TRANSLATE:INVALID_CONFIG:YOUDAO_CREDENTIALS".to_string());
    }

    let salt = uuid::Uuid::new_v4().to_string();
    let curtime = chrono::Utc::now().timestamp().to_string();
    let sign_source = format!(
        "{}{}{}{}{}",
        app_key,
        youdao_sign_input(text),
        salt,
        curtime,
        app_secret
    );
    let sign = format!("{:x}", Sha256::digest(sign_source.as_bytes()));
    let params = [
        ("q", text),
        ("from", youdao_language(from)),
        ("to", youdao_language(to)),
        ("appKey", app_key),
        ("salt", salt.as_str()),
        ("sign", sign.as_str()),
        ("signType", "v3"),
        ("curtime", curtime.as_str()),
    ];

    let resp = client
        .post("https://openapi.youdao.com/api")
        .form(&params)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let val = parse_response(resp, "youdao")?;
    parse_youdao_result(&val)
}

fn build_openai_request_body(
    text: &str,
    from: &str,
    to: &str,
    model_id: &str,
) -> serde_json::Value {
    let from_desc = if from == "auto" {
        "auto-detected language"
    } else {
        from
    };
    let system_prompt = format!(
        "You are a professional translator. Translate the following text from {from_desc} to {to}. Only output the translation, no explanations.",
    );
    serde_json::json!({
        "model": model_id,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": text },
        ],
    })
}

/// OpenAI / AI 翻译
fn translate_openai(
    client: &reqwest::blocking::Client,
    text: &str,
    from: &str,
    to: &str,
    endpoint: &str,
    api_key: &str,
    model: &str,
) -> Result<String, String> {
    if api_key.is_empty() {
        return Err("TRANSLATE:INVALID_CONFIG:API_KEY".to_string());
    }
    let base = if endpoint.is_empty() {
        "https://api.openai.com/v1"
    } else {
        endpoint.trim_end_matches('/')
    };
    let url = format!("{base}/chat/completions");
    let model_id = if model.is_empty() {
        "gpt-4o-mini"
    } else {
        model
    };
    let body = build_openai_request_body(text, from, to, model_id);
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&body)
        .send()
        .map_err(|e| format!("TRANSLATE:REQUEST_FAILED:{e}"))?;
    let val = parse_response(resp, "openai")?;
    val["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| "TRANSLATE:INVALID_FORMAT".to_string())
}

/// 翻译文本（Tauri 命令）
// Only encrypted, bounded, session-local results. The key contains no raw credentials.
type CacheEntry = (
    blake3::Hash,
    std::time::Instant,
    zeroize::Zeroizing<Vec<u8>>,
);
#[derive(Default)]
struct TranslationCache(std::collections::VecDeque<CacheEntry>);
impl TranslationCache {
    fn lookup(&mut self, key: blake3::Hash) -> Option<String> {
        self.0
            .retain(|(_, at, _)| at.elapsed() < std::time::Duration::from_secs(600));
        let (_, _, data) = self.0.iter_mut().find(|(k, _, _)| *k == key)?;
        let clear = crate::database::vault::dpapi(data, true).ok()?;
        std::str::from_utf8(&clear).ok().map(str::to_owned)
    }
    fn remember(&mut self, key: blake3::Hash, result: &str) {
        if result.trim().is_empty() || result.len() > 65536 {
            return;
        }
        let mut bytes = zeroize::Zeroizing::new(result.as_bytes().to_vec());
        if let Ok(sealed) = crate::database::vault::dpapi(&mut bytes, false) {
            self.0.retain(|(k, _, _)| *k != key);
            self.0.push_front((key, std::time::Instant::now(), sealed));
            self.0.truncate(64);
        }
    }
}
fn translation_key(parts: &[&str]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    for part in parts {
        hash.update(&part.len().to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize()
}
#[test]
fn encrypted_cache_partitions_and_expires() {
    let key = translation_key(&["ab", "c"]);
    let mut c = TranslationCache::default();
    c.remember(key, "example result");
    assert!(!c.0[0].2.windows(14).any(|w| w == b"example result"));
    assert_eq!(c.lookup(key).as_deref(), Some("example result"));
    assert_eq!(c.lookup(translation_key(&["a", "bc"])), None);
    c.0[0].1 -= std::time::Duration::from_secs(601);
    assert_eq!(c.lookup(key), None);
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn translate_text(
    state: State<'_, Arc<AppState>>,
    text: String,
    from: String,
    to: String,
    provider: String,
    proxy_mode: String,
    proxy_url: String,
    deeplx_endpoint: Option<String>,
    google_api_key: Option<String>,
    baidu_app_id: Option<String>,
    baidu_secret_key: Option<String>,
    youdao_app_key: Option<String>,
    youdao_app_secret: Option<String>,
    openai_endpoint: Option<String>,
    openai_api_key: Option<String>,
    openai_model: Option<String>,
    refresh: Option<bool>,
) -> Result<String, String> {
    ensure_translate_available(&state.db)?;
    tokio::task::spawn_blocking(move || {
        static CACHE: std::sync::LazyLock<parking_lot::Mutex<TranslationCache>> =
            std::sync::LazyLock::new(Default::default);
        let key = translation_key(&[
            &text,
            &from,
            &to,
            &provider,
            &proxy_mode,
            &proxy_url,
            deeplx_endpoint.as_deref().unwrap_or_default(),
            google_api_key.as_deref().unwrap_or_default(),
            baidu_app_id.as_deref().unwrap_or_default(),
            baidu_secret_key.as_deref().unwrap_or_default(),
            youdao_app_key.as_deref().unwrap_or_default(),
            youdao_app_secret.as_deref().unwrap_or_default(),
            openai_endpoint.as_deref().unwrap_or_default(),
            openai_api_key.as_deref().unwrap_or_default(),
            openai_model.as_deref().unwrap_or_default(),
        ]);
        if refresh != Some(true)
            && let Some(result) = CACHE.lock().lookup(key)
        {
            return Ok(result);
        }
        let client = build_client(&proxy_mode, &proxy_url)?;
        let result = match provider.as_str() {
            "microsoft" => translate_microsoft(&client, &text, &from, &to),
            "deeplx" => translate_deeplx(
                &client,
                &text,
                &from,
                &to,
                &deeplx_endpoint.unwrap_or_default(),
            ),
            "google_free" => translate_google_free(&client, &text, &from, &to),
            "google_api" => translate_google_api(
                &client,
                &text,
                &from,
                &to,
                &google_api_key.unwrap_or_default(),
            ),
            "baidu" => translate_baidu(
                &client,
                &text,
                &from,
                &to,
                &baidu_app_id.unwrap_or_default(),
                &baidu_secret_key.unwrap_or_default(),
            ),
            "youdao" => translate_youdao(
                &client,
                &text,
                &from,
                &to,
                &youdao_app_key.unwrap_or_default(),
                &youdao_app_secret.unwrap_or_default(),
            ),
            "openai" => translate_openai(
                &client,
                &text,
                &from,
                &to,
                &openai_endpoint.unwrap_or_default(),
                &openai_api_key.unwrap_or_default(),
                &openai_model.unwrap_or_default(),
            ),
            other => Err(format!("TRANSLATE:UNSUPPORTED_PROVIDER:{other}")),
        }?;
        if result.trim().is_empty() {
            return Err("TRANSLATE:EMPTY_RESULT".into());
        }
        CACHE.lock().remember(key, &result);
        Ok(result)
    })
    .await
    .map_err(|e| format!("TRANSLATE:TASK_FAILED:{e}"))?
}

/// 将文本写入系统剪贴板
#[tauri::command]
pub async fn write_text_to_clipboard(
    state: State<'_, Arc<AppState>>,
    text: String,
    record: Option<bool>,
) -> Result<(), String> {
    let write_fn = || {
        let clipboard = clipboard_rs::ClipboardContext::new()
            .map_err(|e| format!("CLIPBOARD:ACCESS_FAILED:{e}"))?;
        clipboard
            .set_text(text.clone())
            .map_err(|e| format!("CLIPBOARD:WRITE_FAILED:{e}"))?;
        Ok(())
    };
    if record.unwrap_or(false) {
        write_fn()
    } else {
        super::with_paused_monitor(&state, write_fn)
    }
}

// ============ 翻译选中文字功能 ============

static PENDING_TRANSLATE_TEXT: parking_lot::Mutex<String> = parking_lot::Mutex::new(String::new());

const DEFAULT_TRANSLATE_WINDOW_WIDTH: f64 = 520.0;
const DEFAULT_TRANSLATE_WINDOW_HEIGHT: f64 = 420.0;
const MIN_TRANSLATE_WINDOW_WIDTH: f64 = 360.0;
const MIN_TRANSLATE_WINDOW_HEIGHT: f64 = 300.0;
const MAX_TRANSLATE_WINDOW_WIDTH: f64 = 1920.0;
const MAX_TRANSLATE_WINDOW_HEIGHT: f64 = 1200.0;

fn load_translate_window_size(state: &Arc<AppState>) -> (f64, f64) {
    let settings = database::SettingsRepository::new(&state.db);
    let width = settings
        .get_parsed::<f64>("translate_window_width")
        .unwrap_or(DEFAULT_TRANSLATE_WINDOW_WIDTH)
        .clamp(MIN_TRANSLATE_WINDOW_WIDTH, MAX_TRANSLATE_WINDOW_WIDTH);
    let height = settings
        .get_parsed::<f64>("translate_window_height")
        .unwrap_or(DEFAULT_TRANSLATE_WINDOW_HEIGHT)
        .clamp(MIN_TRANSLATE_WINDOW_HEIGHT, MAX_TRANSLATE_WINDOW_HEIGHT);
    (width, height)
}

pub(crate) fn save_translate_window_size(window: &tauri::WebviewWindow) {
    let app = window.app_handle();
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let Ok(size) = window.inner_size() else {
        return;
    };
    let scale = window.scale_factor().unwrap_or(1.0).max(f64::EPSILON);
    let width = (f64::from(size.width) / scale)
        .round()
        .clamp(MIN_TRANSLATE_WINDOW_WIDTH, MAX_TRANSLATE_WINDOW_WIDTH);
    let height = (f64::from(size.height) / scale)
        .round()
        .clamp(MIN_TRANSLATE_WINDOW_HEIGHT, MAX_TRANSLATE_WINDOW_HEIGHT);
    let settings = database::SettingsRepository::new(&state.db);
    if let Err(error) = settings.set("translate_window_width", &width.to_string()) {
        tracing::warn!("Failed to save translate window width: {error}");
    }
    if let Err(error) = settings.set("translate_window_height", &height.to_string()) {
        tracing::warn!("Failed to save translate window height: {error}");
    }
}

#[path = "selection.rs"]
pub(crate) mod selection;

/// 前端挂载后调用，获取暂存的待翻译文本
#[tauri::command]
pub async fn get_pending_translate_text() -> Result<String, String> {
    let text = std::mem::take(&mut *PENDING_TRANSLATE_TEXT.lock());
    Ok(text)
}

/// 打开翻译选中文字结果窗口
#[tauri::command]
pub async fn open_translate_result_window(
    app: tauri::AppHandle,
    text: String,
) -> Result<(), String> {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return Err("TRANSLATE:APP_STATE_UNAVAILABLE".to_string());
    };
    ensure_translate_selection_available(&state.db)?;
    let label = "translate-result";
    tracing::info!(
        "[TRANSLATE] open_translate_result_window called, text len={}",
        text.len()
    );

    if let Some(window) = app.get_webview_window(label) {
        tracing::info!("[TRANSLATE] window already exists, showing + focusing");
        let _ = window.emit("translate-result-update", &text);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_always_on_top(true);
        let _ = window.set_focus();
        crate::input_monitor::translate_window_shown();
        tracing::info!("[TRANSLATE] existing window shown + focused done");
        return Ok(());
    }

    tracing::info!("[TRANSLATE] window does not exist, creating new");
    *PENDING_TRANSLATE_TEXT.lock() = text;
    let (window_width, window_height) = load_translate_window_size(&state);

    let window = tauri::WebviewWindowBuilder::new(
        &app,
        label,
        tauri::WebviewUrl::App("/translate-result".into()),
    )
    .title("翻译选中文字")
    .inner_size(window_width, window_height)
    .min_inner_size(360.0, 300.0)
    .decorations(false)
    .transparent(true)
    .shadow(true)
    .visible(false)
    .resizable(true)
    .always_on_top(true)
    .center()
    .build()
    .map_err(|e| format!("TRANSLATE:CREATE_WINDOW_FAILED:{e}"))?;

    tracing::info!("[TRANSLATE] window built, calling setup_translate_window");
    crate::input_monitor::setup_translate_window(&window);

    // 立即显示窗口（与原 commit 行为一致，保证响应速度）
    tracing::info!("[TRANSLATE] showing + focusing new window from Rust");
    let _ = window.show();
    let _ = window.set_focus();
    crate::input_monitor::translate_window_shown();
    tracing::info!("[TRANSLATE] new window shown + focused done");

    Ok(())
}

/// 前端窗口完成 show + setFocus 后调用，通知后端启用输入监控
#[tauri::command]
pub fn translate_window_ready() {
    tracing::info!("[TRANSLATE] translate_window_ready called from frontend");
    crate::input_monitor::translate_window_shown();
    tracing::info!("[TRANSLATE] translate_window_shown() done");
}

#[tauri::command]
pub fn set_translate_window_pinned(pinned: bool) {
    crate::input_monitor::set_translate_window_pinned(pinned);
}

#[tauri::command]
pub fn is_translate_window_pinned() -> bool {
    crate::input_monitor::is_translate_window_pinned()
}

#[tauri::command]
pub fn set_translate_shortcut_recording(active: bool) -> Result<(), String> {
    if crate::hotkey::set_shortcut_recording(active) {
        Ok(())
    } else {
        Err("SHORTCUT:RECORDING_HOOK_FAILED".to_string())
    }
}

/// 串行化划词翻译，避免并发操作剪贴板
static TRANSLATE_SELECTION_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn translate_selection_shortcut_callback() -> crate::hotkey::ShortcutCallback {
    std::sync::Arc::new(|app, key_state| {
        tracing::info!("[TRANSLATE] shortcut fired, key_state={:?}", key_state);
        // 松键后触发：避免快捷键修饰键仍按住时模拟 Ctrl+C 失败
        if key_state == crate::hotkey::KeyState::Released {
            tracing::info!("[TRANSLATE] key released, spawning trigger thread");
            let source = selection::target();
            let app = app.clone();
            std::thread::spawn(move || {
                let Some(_guard) = TRANSLATE_SELECTION_LOCK.try_lock() else {
                    return;
                };
                tracing::info!("[TRANSLATE] lock acquired, calling trigger_translate_selection");
                trigger_translate_selection(&app, source);
                tracing::info!("[TRANSLATE] trigger_translate_selection returned");
            });
        }
    })
}

fn register_translate_selection_shortcut_value(shortcut: &str) -> bool {
    crate::hotkey::register(shortcut, translate_selection_shortcut_callback())
}

/// 注册翻译选中文字快捷键
pub fn register_translate_selection_shortcut(app: &tauri::AppHandle) -> bool {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return false;
    };
    let settings_repo = database::SettingsRepository::new(&state.db);

    if !settings_repo.get_bool("plugin_translate_enabled", false) {
        return false;
    }
    if !settings_repo.get_bool("translate_enabled", false) {
        return false;
    }

    let enabled = settings_repo
        .get("translate_selection_enabled")
        .ok()
        .flatten()
        .is_some_and(|v| v == "true");
    if !enabled {
        return false;
    }

    let shortcut_str = match settings_repo
        .get("translate_selection_shortcut")
        .ok()
        .flatten()
    {
        Some(s) if !s.is_empty() => s,
        _ => return false,
    };

    tracing::info!("[TRANSLATE] registering shortcut: {}", shortcut_str);
    let registered = register_translate_selection_shortcut_value(&shortcut_str);

    if !registered {
        tracing::warn!(
            "Invalid translate selection shortcut format: {}",
            shortcut_str
        );
    }
    registered
}

/// 注销翻译选中文字快捷键
pub fn unregister_translate_selection_shortcut(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let settings_repo = database::SettingsRepository::new(&state.db);
    if let Some(shortcut_str) = settings_repo
        .get("translate_selection_shortcut")
        .ok()
        .flatten()
        && !shortcut_str.is_empty()
    {
        crate::hotkey::unregister(&shortcut_str);
    }
}

fn trigger_translate_selection(app: &tauri::AppHandle, source: selection::Target) {
    tracing::info!("[TRANSLATE] trigger_translate_selection called");
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        tracing::error!("[TRANSLATE] no AppState");
        return;
    };
    if ensure_translate_selection_available(&state.db).is_err() {
        tracing::warn!("[TRANSLATE] selection translate unavailable, ignoring shortcut");
        return;
    }
    let Some(raw) = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
    else {
        selection::hint(None);
        return;
    };
    match selection::read(
        &state,
        source,
        windows::Win32::Foundation::HWND(raw.0.cast()),
    ) {
        Ok(text) => {
            tracing::info!(
                "[TRANSLATE] got text ({} chars), dispatching to UI thread",
                text.len()
            );
            let app = app.clone();
            if let Err(err) = crate::main_thread::run_on_ui_thread(&app.clone(), move || {
                tauri::async_runtime::spawn(async move {
                    tracing::info!("[TRANSLATE] calling open_translate_result_window");
                    if let Err(e) = open_translate_result_window(app, text).await {
                        tracing::error!(
                            "[TRANSLATE] Failed to open translate result window: {}",
                            e
                        );
                    }
                    tracing::info!("[TRANSLATE] open_translate_result_window returned Ok");
                });
            }) {
                tracing::error!(
                    "[TRANSLATE] Failed to dispatch translate window to main thread: {}",
                    err
                );
            }
        }
        Err(offer) => {
            tracing::warn!("[TRANSLATE] no verified selection");
            selection::hint(offer);
        }
    }
}

/// 更新翻译选中文字快捷键（前端调用）
#[tauri::command]
pub async fn update_translate_selection_shortcut(
    app: tauri::AppHandle,
    new_shortcut: String,
) -> Result<(), String> {
    let normalized = new_shortcut.trim().to_string();
    if !normalized.is_empty() && crate::shortcut::parse_shortcut(&normalized).is_none() {
        return Err("SHORTCUT:INVALID_FORMAT".to_string());
    }
    if !normalized.is_empty() && !crate::shortcut_has_modifier(&normalized) {
        return Err("SHORTCUT:MODIFIER_REQUIRED".to_string());
    }

    let state = app.state::<Arc<AppState>>();
    let settings_repo = database::SettingsRepository::new(&state.db);
    let previous = settings_repo
        .get("translate_selection_shortcut")
        .ok()
        .flatten()
        .unwrap_or_default();

    unregister_translate_selection_shortcut(&app);
    if let Err(error) = settings_repo.set("translate_selection_shortcut", &normalized) {
        if !previous.is_empty() {
            let _ = register_translate_selection_shortcut_value(&previous);
        }
        return Err(format!("SHORTCUT:SAVE_FAILED:{error}"));
    }

    if normalized.is_empty() {
        return Ok(());
    }

    if !settings_repo.get_bool("plugin_translate_enabled", false)
        || !settings_repo.get_bool("translate_enabled", false)
    {
        return Ok(());
    }

    let enabled = settings_repo
        .get("translate_selection_enabled")
        .ok()
        .flatten()
        .is_some_and(|v| v == "true");
    if enabled && !register_translate_selection_shortcut_value(&normalized) {
        let _ = settings_repo.set("translate_selection_shortcut", &previous);
        if !previous.is_empty() {
            let _ = register_translate_selection_shortcut_value(&previous);
        }
        return Err("SHORTCUT:REGISTER_FAILED".to_string());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        build_openai_request_body, parse_youdao_result, youdao_language, youdao_sign_input,
    };

    #[test]
    fn openai_request_omits_unsupported_temperature_override() {
        let body = build_openai_request_body("hello", "auto", "zh", "gpt-5.6-terra");
        assert_eq!(body["model"], "gpt-5.6-terra");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn youdao_sign_input_preserves_short_unicode_text() {
        assert_eq!(youdao_sign_input("你好，世界"), "你好，世界");
    }

    #[test]
    fn youdao_sign_input_truncates_by_characters() {
        let text = "一二三四五六七八九十ABCDEFGHIJK一二三四五六七八九十";
        let expected = format!(
            "一二三四五六七八九十{}一二三四五六七八九十",
            text.chars().count()
        );
        assert_eq!(youdao_sign_input(text), expected);
    }

    #[test]
    fn maps_youdao_chinese_language_code() {
        assert_eq!(youdao_language("zh"), "zh-CHS");
        assert_eq!(youdao_language("auto"), "auto");
    }

    #[test]
    fn parses_youdao_translation_array() {
        let response = serde_json::json!({
            "errorCode": "0",
            "translation": ["Hello", "World"]
        });
        assert_eq!(parse_youdao_result(&response).unwrap(), "Hello\nWorld");
    }

    #[test]
    fn surfaces_youdao_provider_error() {
        let response = serde_json::json!({ "errorCode": "202" });
        assert_eq!(
            parse_youdao_result(&response).unwrap_err(),
            "TRANSLATE:PROVIDER_ERROR:youdao:202"
        );
    }
}
