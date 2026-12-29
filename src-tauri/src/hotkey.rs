//! 热键注册抽象层（Register 模式，基于 tauri-plugin-global-shortcut）

use std::sync::Arc;

#[cfg(windows)]
use parking_lot::Mutex;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use tauri::Emitter;
#[cfg(windows)]
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
#[cfg(windows)]
use windows::Win32::System::Threading::GetCurrentThreadId;
#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyState {
    Pressed,
    Released,
}

pub type ShortcutCallback = Arc<dyn Fn(&tauri::AppHandle, KeyState) + Send + Sync>;

static APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

#[cfg(windows)]
const MOD_CONTROL: u8 = 0b0001;
#[cfg(windows)]
const MOD_ALT: u8 = 0b0010;
#[cfg(windows)]
const MOD_SHIFT: u8 = 0b0100;
#[cfg(windows)]
const MOD_WIN: u8 = 0b1000;
#[cfg(windows)]
const MSG_INSTALL_FALLBACK_HOOK: u32 = WM_APP + 31;
#[cfg(windows)]
const MSG_UNINSTALL_FALLBACK_HOOK: u32 = WM_APP + 32;

#[cfg(windows)]
#[derive(Clone)]
struct FallbackRegistration {
    shortcut: String,
    key_vk: u32,
    modifiers: u8,
    callback: ShortcutCallback,
}

#[cfg(windows)]
static FALLBACK_REGISTRATION: Mutex<Option<FallbackRegistration>> = Mutex::new(None);
#[cfg(windows)]
static FALLBACK_KEY_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static FALLBACK_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static FALLBACK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static FALLBACK_THREAD_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
#[cfg(windows)]
static SHORTCUT_RECORDING_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static SHORTCUT_RECORDING_SPACE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 初始化热键系统，保存 AppHandle 供后续使用
pub fn start(app: tauri::AppHandle) {
    let _ = APP_HANDLE.set(app);
}

/// 注册快捷键
pub fn register(shortcut_str: &str, callback: ShortcutCallback) -> bool {
    let Some(app) = APP_HANDLE.get() else {
        return false;
    };
    let Some(parsed) = crate::shortcut::parse_shortcut(shortcut_str) else {
        tracing::warn!("热键: 无法解析快捷键 '{shortcut_str}'");
        return false;
    };
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let cb = callback.clone();
    match app
        .global_shortcut()
        .on_shortcut(parsed, move |app, _sc, event| {
            let state = match event.state {
                tauri_plugin_global_shortcut::ShortcutState::Pressed => KeyState::Pressed,
                tauri_plugin_global_shortcut::ShortcutState::Released => KeyState::Released,
            };
            cb(app, state);
        }) {
        Ok(_) => {
            tracing::info!("热键: 已注册 '{}'", shortcut_str);
            true
        }
        Err(e) => {
            tracing::warn!("热键: 注册失败 '{}': {}", shortcut_str, e);
            #[cfg(windows)]
            {
                if register_fallback(shortcut_str, callback) {
                    tracing::info!("热键: 已通过键盘钩子注册后备快捷键 '{}'", shortcut_str);
                    return true;
                }
            }
            false
        }
    }
}

/// 注销快捷键
pub(crate) fn fallback_active(key: &str) -> bool {
    FALLBACK_HOOK_INSTALLED.load(Ordering::SeqCst)
        && FALLBACK_REGISTRATION
            .lock()
            .as_ref()
            .is_some_and(|r| r.shortcut.eq_ignore_ascii_case(key))
}
pub fn unregister(shortcut_str: &str) {
    let Some(app) = APP_HANDLE.get() else {
        return;
    };
    if let Some(parsed) = crate::shortcut::parse_shortcut(shortcut_str) {
        use tauri_plugin_global_shortcut::GlobalShortcutExt;
        let _ = app.global_shortcut().unregister(parsed);
        tracing::info!("热键: 已注销 '{}'", shortcut_str);
    }
    #[cfg(windows)]
    unregister_fallback(shortcut_str);
}

#[cfg(windows)]
fn parse_fallback_shortcut(shortcut: &str) -> Option<(u32, u8)> {
    let mut modifiers = 0_u8;
    let mut key_vk = None;
    for part in shortcut.split('+').map(|part| part.trim().to_uppercase()) {
        match part.as_str() {
            "CTRL" | "CONTROL" => modifiers |= MOD_CONTROL,
            "ALT" => modifiers |= MOD_ALT,
            "SHIFT" => modifiers |= MOD_SHIFT,
            "WIN" | "SUPER" | "META" | "CMD" => modifiers |= MOD_WIN,
            "" => return None,
            key => {
                if key_vk.is_some() {
                    return None;
                }
                key_vk = virtual_key_for_name(key);
            }
        }
    }
    if modifiers == 0 {
        return None;
    }
    key_vk.map(|key| (key, modifiers))
}

#[cfg(windows)]
fn virtual_key_for_name(key: &str) -> Option<u32> {
    if key.len() == 1 {
        let byte = key.as_bytes()[0];
        if byte.is_ascii_uppercase() || byte.is_ascii_digit() {
            return Some(u32::from(byte));
        }
    }
    if let Some(number) = key
        .strip_prefix('F')
        .and_then(|value| value.parse::<u32>().ok())
        && (1..=12).contains(&number)
    {
        return Some(0x70 + number - 1);
    }
    if let Some(number) = key
        .strip_prefix("NUMPAD")
        .and_then(|value| value.parse::<u32>().ok())
        && number <= 9
    {
        return Some(0x60 + number);
    }
    match key {
        "SPACE" => Some(0x20),
        "TAB" => Some(0x09),
        "ENTER" | "RETURN" => Some(0x0D),
        "BACKSPACE" => Some(0x08),
        "DELETE" | "DEL" => Some(0x2E),
        "ESCAPE" | "ESC" => Some(0x1B),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" => Some(0x21),
        "PAGEDOWN" => Some(0x22),
        "UP" | "ARROWUP" => Some(0x26),
        "DOWN" | "ARROWDOWN" => Some(0x28),
        "LEFT" | "ARROWLEFT" => Some(0x25),
        "RIGHT" | "ARROWRIGHT" => Some(0x27),
        "`" | "BACKQUOTE" => Some(0xC0),
        _ => None,
    }
}

#[cfg(windows)]
fn register_fallback(shortcut: &str, callback: ShortcutCallback) -> bool {
    let Some((key_vk, modifiers)) = parse_fallback_shortcut(shortcut) else {
        return false;
    };
    *FALLBACK_REGISTRATION.lock() = Some(FallbackRegistration {
        shortcut: shortcut.trim().to_string(),
        key_vk,
        modifiers,
        callback,
    });
    FALLBACK_KEY_ACTIVE.store(false, Ordering::SeqCst);

    if ensure_fallback_hook_installed() {
        return true;
    }
    *FALLBACK_REGISTRATION.lock() = None;
    FALLBACK_KEY_ACTIVE.store(false, Ordering::SeqCst);
    uninstall_fallback_hook_if_idle();
    false
}

#[cfg(windows)]
fn ensure_fallback_hook_installed() -> bool {
    FALLBACK_THREAD_STARTED.get_or_init(|| {
        std::thread::Builder::new()
            .name("translate-hotkey-fallback".to_string())
            .spawn(run_fallback_hook_thread)
            .expect("failed to start translate hotkey fallback thread");
    });

    for _ in 0..100 {
        let thread_id = FALLBACK_THREAD_ID.load(Ordering::SeqCst);
        if thread_id != 0 {
            unsafe {
                let _ =
                    PostThreadMessageW(thread_id, MSG_INSTALL_FALLBACK_HOOK, WPARAM(0), LPARAM(0));
            }
            for _ in 0..50 {
                if FALLBACK_HOOK_INSTALLED.load(Ordering::SeqCst) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

#[cfg(windows)]
fn uninstall_fallback_hook_if_idle() {
    if FALLBACK_REGISTRATION.lock().is_some() || SHORTCUT_RECORDING_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let thread_id = FALLBACK_THREAD_ID.load(Ordering::SeqCst);
    if thread_id != 0 {
        unsafe {
            let _ =
                PostThreadMessageW(thread_id, MSG_UNINSTALL_FALLBACK_HOOK, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(windows)]
fn unregister_fallback(shortcut: &str) {
    let should_remove = FALLBACK_REGISTRATION
        .lock()
        .as_ref()
        .is_some_and(|registration| registration.shortcut.eq_ignore_ascii_case(shortcut.trim()));
    if !should_remove {
        return;
    }
    *FALLBACK_REGISTRATION.lock() = None;
    FALLBACK_KEY_ACTIVE.store(false, Ordering::SeqCst);
    uninstall_fallback_hook_if_idle();
}

/// 录入快捷键时临时拦截 Windows 保留的 Alt+Space，并把组合键回传给设置页。
pub fn set_shortcut_recording(active: bool) -> bool {
    #[cfg(windows)]
    {
        SHORTCUT_RECORDING_ACTIVE.store(active, Ordering::SeqCst);
        SHORTCUT_RECORDING_SPACE_ACTIVE.store(false, Ordering::SeqCst);
        if active {
            if ensure_fallback_hook_installed() {
                return true;
            }
            SHORTCUT_RECORDING_ACTIVE.store(false, Ordering::SeqCst);
            return false;
        }
        uninstall_fallback_hook_if_idle();
        true
    }
    #[cfg(not(windows))]
    {
        let _ = active;
        true
    }
}

#[cfg(windows)]
fn run_fallback_hook_thread() {
    // 显式创建线程消息队列，避免注册线程在首次 GetMessageW 前投递安装消息失败。
    let mut initial_message = MSG::default();
    unsafe {
        let _ = PeekMessageW(&raw mut initial_message, None, 0, 0, PM_NOREMOVE);
    }
    FALLBACK_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    let mut hook: Option<HHOOK> = None;
    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        match msg.message {
            MSG_INSTALL_FALLBACK_HOOK => {
                if hook.is_none() {
                    match unsafe {
                        SetWindowsHookExW(
                            WH_KEYBOARD_LL,
                            Some(fallback_keyboard_hook_proc),
                            None,
                            0,
                        )
                    } {
                        Ok(installed) => {
                            hook = Some(installed);
                            FALLBACK_HOOK_INSTALLED.store(true, Ordering::SeqCst);
                        }
                        Err(error) => {
                            tracing::warn!("翻译快捷键后备键盘钩子安装失败: {error}");
                        }
                    }
                }
            }
            MSG_UNINSTALL_FALLBACK_HOOK => {
                if let Some(installed) = hook.take() {
                    unsafe {
                        let _ = UnhookWindowsHookEx(installed);
                    }
                }
                FALLBACK_HOOK_INSTALLED.store(false, Ordering::SeqCst);
            }
            _ => unsafe {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            },
        }
    }
    if let Some(installed) = hook {
        unsafe {
            let _ = UnhookWindowsHookEx(installed);
        }
    }
    FALLBACK_HOOK_INSTALLED.store(false, Ordering::SeqCst);
    FALLBACK_THREAD_ID.store(0, Ordering::SeqCst);
}

#[cfg(windows)]
fn key_is_down(key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

#[cfg(windows)]
fn fallback_modifiers_match(required: u8) -> bool {
    let control = key_is_down(VK_CONTROL);
    let alt = key_is_down(VK_MENU);
    let shift = key_is_down(VK_SHIFT);
    let win = key_is_down(VK_LWIN) || key_is_down(VK_RWIN);
    control == (required & MOD_CONTROL != 0)
        && alt == (required & MOD_ALT != 0)
        && shift == (required & MOD_SHIFT != 0)
        && win == (required & MOD_WIN != 0)
}

#[cfg(windows)]
unsafe extern "system" fn fallback_keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0
        && let Some(info) = unsafe { (lparam.0 as *const KBDLLHOOKSTRUCT).as_ref() }
    {
        let message = wparam.0 as u32;
        let is_keydown = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        let is_keyup = message == WM_KEYUP || message == WM_SYSKEYUP;
        if SHORTCUT_RECORDING_ACTIVE.load(Ordering::SeqCst) && info.vkCode == 0x20 {
            if is_keydown && fallback_modifiers_match(MOD_ALT) {
                if !SHORTCUT_RECORDING_SPACE_ACTIVE.swap(true, Ordering::SeqCst)
                    && let Some(app) = APP_HANDLE.get()
                {
                    let _ = app.emit_to("settings", "translate-shortcut-recorded", "Alt+Space");
                }
                return LRESULT(1);
            }
            if is_keyup && SHORTCUT_RECORDING_SPACE_ACTIVE.swap(false, Ordering::SeqCst) {
                return LRESULT(1);
            }
        }
        let registration = FALLBACK_REGISTRATION.lock().clone();
        if let Some(registration) = registration
            && info.vkCode == registration.key_vk
        {
            if is_keydown && fallback_modifiers_match(registration.modifiers) {
                if !FALLBACK_KEY_ACTIVE.swap(true, Ordering::SeqCst)
                    && let Some(app) = APP_HANDLE.get()
                {
                    (registration.callback)(app, KeyState::Pressed);
                }
                return LRESULT(1);
            }
            if is_keyup && FALLBACK_KEY_ACTIVE.swap(false, Ordering::SeqCst) {
                if let Some(app) = APP_HANDLE.get() {
                    (registration.callback)(app, KeyState::Released);
                }
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{MOD_ALT, MOD_CONTROL, parse_fallback_shortcut};

    #[test]
    fn parses_reserved_space_shortcuts_for_fallback() {
        assert_eq!(parse_fallback_shortcut("Alt+Space"), Some((0x20, MOD_ALT)));
        assert_eq!(
            parse_fallback_shortcut("Ctrl+Space"),
            Some((0x20, MOD_CONTROL))
        );
    }
}
