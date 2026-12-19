/// 窗口 WS_EX_LAYERED 扩展样式操作工具函数。
///
/// 三处使用场景：
/// - window.rs: 切换窗口特效时，有特效→移除，无特效→添加
/// - preview.rs: 预览窗口应用特效前移除
/// - lib.rs: 主窗口启动时添加（防止 Win10 无 DWM 特效时闪烁）
#[cfg(target_os = "windows")]
pub(crate) fn set_ws_ex_layered(hwnd: windows::Win32::Foundation::HWND, enable: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowLongW, SetWindowPos, WS_EX_LAYERED,
    };

    unsafe {
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let has_layered = (ex_style as u32) & WS_EX_LAYERED.0 != 0;

        if enable && !has_layered {
            SetWindowLongW(
                hwnd,
                GWL_EXSTYLE,
                ((ex_style as u32) | WS_EX_LAYERED.0) as i32,
            );
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        } else if !enable && has_layered {
            SetWindowLongW(
                hwnd,
                GWL_EXSTYLE,
                ((ex_style as u32) & !WS_EX_LAYERED.0) as i32,
            );
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

pub(crate) fn is_tauri_system_invisible_window(
    identifier: &str,
    title: &str,
    class_name: &str,
) -> bool {
    let system_window_title = format!("{identifier}-siw");
    let system_window_class = format!("{identifier}-sic");
    let tao_event_target = title.is_empty() && class_name == "Tao Thread Event Target";

    title == system_window_title || class_name == system_window_class || tao_event_target
}

/// Tauri/Wry/Tao create tiny helper windows on Windows. They should remain
/// invisible, but on some Windows 11/WebView2 combinations they can be left
/// visible at the top-left corner during hidden startup.
#[cfg(target_os = "windows")]
pub(crate) fn hide_tauri_system_invisible_windows(identifier: &str) -> usize {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        SW_HIDE, ShowWindow,
    };
    use windows_core::BOOL;

    struct EnumCtx<'a> {
        self_pid: u32,
        identifier: &'a str,
        hidden_count: usize,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);

            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }

            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
            if pid != ctx.self_pid {
                return BOOL(1);
            }

            let mut title_buf = [0u16; 512];
            let title_len = GetWindowTextW(hwnd, &mut title_buf);
            let title = if title_len > 0 {
                String::from_utf16_lossy(&title_buf[..title_len as usize])
            } else {
                String::new()
            };

            let mut class_buf = [0u16; 256];
            let class_len = GetClassNameW(hwnd, &mut class_buf);
            let class_name = if class_len > 0 {
                String::from_utf16_lossy(&class_buf[..class_len as usize])
            } else {
                String::new()
            };

            if is_tauri_system_invisible_window(ctx.identifier, &title, &class_name) {
                let _ = ShowWindow(hwnd, SW_HIDE);
                ctx.hidden_count += 1;
                tracing::info!(
                    "Hidden Tauri system helper window hwnd={:?} title=\"{}\" class=\"{}\"",
                    hwnd.0,
                    title,
                    class_name
                );
            }

            BOOL(1)
        }
    }

    let mut ctx = EnumCtx {
        self_pid: std::process::id(),
        identifier,
        hidden_count: 0,
    };

    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&raw mut ctx as isize));
    }

    ctx.hidden_count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_tauri_system_invisible_window() {
        let identifier = "com.aslant.elegant-clipboard";

        assert!(is_tauri_system_invisible_window(
            identifier,
            "com.aslant.elegant-clipboard-siw",
            "com.aslant.elegant-clipboard-sic"
        ));
        assert!(is_tauri_system_invisible_window(
            identifier,
            "",
            "com.aslant.elegant-clipboard-sic"
        ));
        assert!(is_tauri_system_invisible_window(
            identifier,
            "",
            "Tao Thread Event Target"
        ));

        assert!(!is_tauri_system_invisible_window(
            identifier,
            "ElegantClipboard",
            "Chrome_WidgetWin_1"
        ));
        assert!(!is_tauri_system_invisible_window(
            identifier,
            "image-preview",
            "Chrome_WidgetWin_1"
        ));
        assert!(!is_tauri_system_invisible_window(
            "com.other.app",
            "com.aslant.elegant-clipboard-siw",
            "com.aslant.elegant-clipboard-sic"
        ));
    }
}
