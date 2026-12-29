//! Selection-only path. Never send the previous clipboard as a translation request.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT},
    System::{Com::*, DataExchange::*, Memory::*},
    UI::{Accessibility::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
use windows::core::w;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Target {
    window: usize,
    process: u32,
    focus: usize,
}

fn pid(hwnd: HWND) -> u32 {
    let mut id = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut id));
    }
    id
}

pub(super) fn target() -> Target {
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let _ = GetGUIThreadInfo(0, &mut gui);
        Target {
            window: hwnd.0 as usize,
            process: pid(hwnd),
            focus: gui.hwndFocus.0 as usize,
        }
    }
}

impl Target {
    fn active(self) -> bool {
        self.window != 0 && self.process != 0 && self == target()
    }
    fn terminal(self) -> bool {
        let mut class = [0u16; 128];
        let n = unsafe { GetClassNameW(HWND(self.window as _), &mut class) };
        matches!(
            String::from_utf16_lossy(&class[..n as usize]).as_str(),
            "ConsoleWindowClass"
                | "CASCADIA_HOSTING_WINDOW_CLASS"
                | "mintty"
                | "VirtualConsoleClass"
        )
    }
}

#[derive(Debug, PartialEq)]
enum Selection {
    Text(String),
    Protected,
    Missing,
}

unsafe fn read_element(el: &IUIAutomationElement) -> windows::core::Result<Selection> {
    unsafe {
        if el.CurrentIsPassword()?.as_bool() {
            return Ok(Selection::Protected);
        }
        let text: IUIAutomationTextPattern = el.GetCurrentPatternAs(UIA_TextPatternId)?;
        let ranges = text.GetSelection()?;
        let count = ranges.Length()?;
        if !(1..=64).contains(&count) {
            return Ok(Selection::Missing);
        }
        let mut parts = Vec::new();
        for i in 0..count {
            let value = ranges.GetElement(i)?.GetText(-1)?.to_string();
            if !value.trim().is_empty() {
                parts.push(value)
            }
        }
        if parts.is_empty() {
            Ok(Selection::Missing)
        } else {
            Ok(Selection::Text(parts.join("\n")))
        }
    }
}

// UIA providers may hang. Keep at most one outstanding probe, never block the hook.
fn direct(source: Target) -> Selection {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::AcqRel) {
        return Selection::Missing;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("selection-uia".into())
        .spawn(move || {
            let result = unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() {
                    let found = (|| -> windows::core::Result<Selection> {
                        let uia: IUIAutomation =
                            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                        let el = uia.GetFocusedElement()?;
                        if !source.active() {
                            return Ok(Selection::Protected);
                        }
                        read_element(&el)
                    })();
                    CoUninitialize();
                    found.unwrap_or(Selection::Missing)
                } else {
                    Selection::Missing
                }
            };
            BUSY.store(false, Ordering::Release);
            let _ = tx.send(result);
        });
    if worker.is_err() {
        BUSY.store(false, Ordering::Release);
        return Selection::Missing;
    }
    rx.recv_timeout(Duration::from_millis(240))
        .unwrap_or(Selection::Missing)
}

struct Open;
impl Open {
    fn get(hwnd: HWND) -> Option<Self> {
        unsafe {
            OpenClipboard(Some(hwnd)).ok()?;
        }
        Some(Self)
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
fn seq() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}
fn owner() -> Option<u32> {
    unsafe { GetClipboardOwner().ok().map(pid) }
}

// Copy only documented global-memory formats. Never treat GDI handles as memory.
fn supported(fmt: u32) -> Option<bool> {
    if matches!(fmt, 1 | 7 | 8 | 13 | 15 | 16 | 17) {
        return Some(fmt != 16);
    }
    if fmt < 0xc000 {
        return None;
    }
    let mut name = [0u16; 128];
    let n = unsafe { GetClipboardFormatNameW(fmt, &mut name) };
    match String::from_utf16_lossy(&name[..n as usize]).as_str() {
        "HTML Format"
        | "Rich Text Format"
        | "PNG"
        | "JFIF"
        | "UniformResourceLocatorW"
        | "UniformResourceLocator" => Some(true),
        "Preferred DropEffect"
        | "FileNameW"
        | "FileName"
        | "ExcludeClipboardContentFromMonitorProcessing"
        | "CanIncludeInClipboardHistory"
        | "CanUploadToCloudClipboard" => Some(false),
        _ => None,
    }
}

struct Block(HGLOBAL);
impl Drop for Block {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}
struct Snapshot {
    sequence: u32,
    blocks: Vec<(u32, Block)>,
}
impl Snapshot {
    fn capture(hwnd: HWND) -> Option<Self> {
        let _lock = Open::get(hwnd)?;
        let mut blocks = Vec::new();
        let mut budget = 64usize << 20;
        let mut fmt = 0;
        let mut useful = false;
        unsafe {
            let count = CountClipboardFormats();
            loop {
                fmt = EnumClipboardFormats(fmt);
                if fmt == 0 {
                    break;
                }
                let Some(content) = supported(fmt) else {
                    continue;
                };
                let src = HGLOBAL(GetClipboardData(fmt).ok()?.0);
                let size = GlobalSize(src);
                if size == 0 || size > budget {
                    return None;
                }
                budget -= size;
                let block = Block(GlobalAlloc(GMEM_MOVEABLE, size).ok()?);
                let from = GlobalLock(src);
                if from.is_null() {
                    return None;
                }
                let to = GlobalLock(block.0);
                if !to.is_null() {
                    std::ptr::copy_nonoverlapping(from.cast::<u8>(), to.cast::<u8>(), size);
                }
                let _ = GlobalUnlock(src);
                if to.is_null() {
                    return None;
                }
                let _ = GlobalUnlock(block.0);
                if content {
                    useful = true;
                }
                blocks.push((fmt, block));
            }
            if count != 0 && !useful {
                return None;
            }
        }
        Some(Self {
            sequence: seq(),
            blocks,
        })
    }
    // Check the sequence again while holding the clipboard lock. A newer copy wins.
    fn restore(self, hwnd: HWND, expected: u32, source: Target) {
        for _ in 0..8 {
            if let Some(_lock) = Open::get(hwnd) {
                if !ours(self.sequence, expected, seq(), owner(), source.process) {
                    return;
                }
                unsafe {
                    if EmptyClipboard().is_err() {
                        return;
                    }
                    for (fmt, block) in self.blocks {
                        if SetClipboardData(fmt, Some(HANDLE(block.0.0))).is_ok() {
                            std::mem::forget(block);
                        } else {
                            tracing::warn!("selection clipboard format restore failed");
                        }
                    }
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        tracing::warn!("selection clipboard busy during restore");
    }
}

fn ours(before: u32, expected: u32, current: u32, writer: Option<u32>, process: u32) -> bool {
    expected != before && current == expected && writer == Some(process) && process != 0
}

fn copy_once(source: Target, before: u32) -> bool {
    unsafe {
        for _ in 0..30 {
            if [VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN, VK_SHIFT, VK_C]
                .iter()
                .all(|k| GetAsyncKeyState(k.0.into()) >= 0)
            {
                if !source.active() || seq() != before {
                    return false;
                }
                let inputs = [
                    (VK_CONTROL, false),
                    (VK_C, false),
                    (VK_C, true),
                    (VK_CONTROL, true),
                ]
                .map(|(key, up)| INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: key,
                            dwFlags: if up {
                                KEYEVENTF_KEYUP
                            } else {
                                KEYBD_EVENT_FLAGS(0)
                            },
                            ..Default::default()
                        },
                    },
                });
                return SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == 4;
            }
            std::thread::sleep(Duration::from_millis(6));
        }
    }
    false
}

#[derive(Default)]
struct Poll {
    version: Option<u32>,
    invalid: bool,
}
impl Poll {
    fn observe(&mut self, before: u32, now: u32, writer: Option<u32>, process: u32) -> bool {
        if self.invalid || now == before {
            return false;
        }
        if writer.is_none() {
            return false;
        }
        if !ours(
            before,
            *self.version.get_or_insert(now),
            now,
            writer,
            process,
        ) {
            self.invalid = true;
            self.version = None;
            return false;
        }
        true
    }
}

fn poll_text(
    before: u32,
    source: Target,
    mut active: impl FnMut() -> bool,
    mut stamp: impl FnMut() -> (u32, Option<u32>),
    mut read: impl FnMut() -> Option<String>,
    mut wait: impl FnMut(),
) -> (Option<String>, Option<u32>) {
    let mut state = Poll::default();
    for _ in 0..40 {
        wait();
        let (now, writer) = stamp();
        let verified = state.observe(before, now, writer, source.process);
        if !active() || state.invalid {
            break;
        }
        if !verified {
            continue;
        }
        let candidate = read();
        let (after, owner) = stamp();
        if !state.observe(before, after, owner, source.process) {
            if state.invalid {
                break;
            }
            continue;
        }
        if let Some(text) = candidate.filter(|s| !s.trim().is_empty()) {
            return (Some(text), state.version);
        }
    }
    (None, state.version)
}

// Do not pin a sequence number mid-write while the owner is still publishing formats.
fn stamp(hwnd: HWND) -> (u32, Option<u32>) {
    let Some(_lock) = Open::get(hwnd) else {
        return (seq(), None);
    };
    (seq(), owner())
}
fn fallback(source: Target, hwnd: HWND) -> Option<String> {
    let saved = (0..6).find_map(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(15))
        }
        Snapshot::capture(hwnd)
    })?;
    if !copy_once(source, saved.sequence) {
        return None;
    }
    let (value, version) = poll_text(
        saved.sequence,
        source,
        || source.active(),
        || stamp(hwnd),
        || {
            use clipboard_rs::Clipboard;
            clipboard_rs::ClipboardContext::new()
                .ok()
                .and_then(|ctx| ctx.get_text().ok())
        },
        || std::thread::sleep(Duration::from_millis(20)),
    );
    if let Some(version) = version {
        saved.restore(hwnd, version, source);
    }
    value.filter(|_| source.active())
}

pub(super) fn read(
    state: &std::sync::Arc<super::super::AppState>,
    source: Target,
    hwnd: HWND,
) -> Option<String> {
    if !source.active() {
        return None;
    }
    let result = direct(source);
    if !source.active() {
        return None;
    }
    match result {
        Selection::Text(text) => Some(text),
        Selection::Protected => None,
        Selection::Missing if source.terminal() => None,
        Selection::Missing => super::super::with_paused_monitor(state, || fallback(source, hwnd)),
    }
}

// Short non-activating tip, independent of Windows notification settings.
pub(super) fn hint() {
    static SHOWING: AtomicBool = AtomicBool::new(false);
    if SHOWING.swap(true, Ordering::AcqRel) {
        return;
    }
    if std::thread::Builder::new()
        .name("selection-hint".into())
        .spawn(|| {
            unsafe {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                use windows::Win32::Graphics::Gdi::*;
                let mut monitor = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let _ =
                    GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut monitor);
                let area = monitor.rcWork;
                let x = (pt.x - 150).min(area.right - 300).max(area.left);
                let y = (pt.y + 24).min(area.bottom - 40).max(area.top);
                if let Ok(h) = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TRANSPARENT,
                    w!("STATIC"),
                    w!("未获取到文字，请重新选中后再试"),
                    WS_POPUP | WINDOW_STYLE(0x201),
                    x,
                    y,
                    300,
                    40,
                    None,
                    None,
                    None,
                    None,
                ) {
                    let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                    let start = Instant::now();
                    let mut msg = MSG::default();
                    while start.elapsed() < Duration::from_millis(1450) {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            DispatchMessageW(&msg);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let _ = DestroyWindow(h);
                }
            }
            SHOWING.store(false, Ordering::Release);
        })
        .is_err()
    {
        SHOWING.store(false, Ordering::Release);
    }
}

// Called only after the test harness has verified its private station and desktop.
#[cfg(test)]
pub(crate) fn check_isolated_restore() {
    use clipboard_rs::Clipboard;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    unsafe {
        let ctx = clipboard_rs::ClipboardContext::new().unwrap();
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!("fake selection end"),
            WS_POPUP,
            0,
            0,
            320,
            80,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let source = Target {
            window: edit.0 as usize,
            focus: edit.0 as usize,
            process: std::process::id(),
        };
        SendMessageW(edit, 0x00b1, Some(WPARAM(5)), Some(LPARAM(14)));
        for kind in 0..7 {
            ctx.clear().unwrap();
            match kind {
                1 | 3 => ctx.set_text("original 原文".into()).unwrap(),
                4 => ctx
                    .set_files(vec![
                        std::env::current_exe()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    ])
                    .unwrap(),
                5 => ctx
                    .set_buffer("Rich Text Format", b"{\\rtf1 test}\0".to_vec())
                    .unwrap(),
                6 => ctx
                    .set_buffer("PNG", vec![137, 80, 78, 71, 13, 10, 26, 10])
                    .unwrap(),
                2 => ctx.set_html("<b>example</b>".into()).unwrap(),
                _ => {}
            }
            let backup = Snapshot::capture(edit).unwrap();
            SendMessageW(edit, WM_COPY, None, None);
            let (read, version) = poll_text(
                backup.sequence,
                source,
                || true,
                || stamp(edit),
                || ctx.get_text().ok(),
                || {},
            );
            assert_eq!(read.as_deref(), Some("selection"));
            if kind == 3 {
                ctx.set_text("later".into()).unwrap();
            }
            backup.restore(edit, version.unwrap(), source);
            match kind {
                0 => assert_eq!(CountClipboardFormats(), 0),
                1 => assert_eq!(ctx.get_text().unwrap(), "original 原文"),
                2 => assert!(ctx.get_html().unwrap().contains("<b>example</b>")),
                4 => assert_eq!(
                    ctx.get_files().unwrap(),
                    vec![
                        std::env::current_exe()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                    ]
                ),
                5 => assert!(
                    ctx.get_buffer("Rich Text Format")
                        .unwrap()
                        .starts_with(b"{\\rtf1 test}\0")
                ),
                6 => assert!(
                    ctx.get_buffer("PNG")
                        .unwrap()
                        .starts_with(&[137, 80, 78, 71, 13, 10, 26, 10])
                ),
                _ => assert_eq!(ctx.get_text().unwrap(), "later"),
            }
        }
        ctx.clear().unwrap();
        DestroyWindow(edit).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SRC: Target = Target {
        window: 9,
        process: 42,
        focus: 10,
    };
    #[test]
    fn no_change_never_reads_or_restores_old_content() {
        assert_eq!(
            poll_text(
                100,
                SRC,
                || true,
                || (100, Some(42)),
                || panic!("stale read"),
                || {}
            ),
            (None, None)
        );
    }
    #[test]
    fn clipboard_busy_then_empty_then_text() {
        let mut reads = 0;
        let answer = poll_text(
            100,
            SRC,
            || true,
            || (101, Some(42)),
            || {
                reads += 1;
                match reads {
                    1 => None,
                    2 => Some("  ".into()),
                    _ => Some("fresh".into()),
                }
            },
            || {},
        );
        assert_eq!(answer, (Some("fresh".into()), Some(101)));
        assert_eq!(reads, 3);
    }
    #[test]
    fn timeout_restores_only_our_own_write() {
        let mut n = 0;
        assert_eq!(
            poll_text(100, SRC, || true, || (101, Some(42)), || None, || n += 1),
            (None, Some(101))
        );
        assert_eq!(n, 40);
        assert!(ours(100, 101, 101, Some(42), 42));
        assert!(!ours(100, 101, 102, Some(42), 42));
        assert!(!ours(100, 101, 101, Some(88), 42));
    }
    #[test]
    fn reject_concurrent_copy_during_read() {
        let mut stamp = 100;
        assert_eq!(
            poll_text(
                100,
                SRC,
                || true,
                || {
                    stamp += 1;
                    (stamp, Some(42))
                },
                || Some("foreign".into()),
                || {}
            ),
            (None, None)
        );
    }
    #[test]
    fn unsupported_owner_or_lost_focus_never_read() {
        for owner in [None, Some(45)] {
            assert_eq!(
                poll_text(100, SRC, || true, || (101, owner), || panic!(), || {}),
                (None, None)
            );
        }
        assert_eq!(
            poll_text(100, SRC, || false, || (101, Some(42)), || panic!(), || {}),
            (None, Some(101))
        );
    }
    #[test]
    fn late_owner_and_wrapped_sequence() {
        let mut tick = 0;
        assert_eq!(
            poll_text(
                u32::MAX,
                SRC,
                || true,
                || {
                    tick += 1;
                    (0, (tick > 3).then_some(42))
                },
                || Some("new".into()),
                || {}
            ),
            (Some("new".into()), Some(0))
        );
    }
    #[test]
    fn hidden_edit_selected_range_and_password() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryW(name: *const u16) -> usize;
        }
        // RichEdit exposes UIA TextPattern even when hidden. Classic EDIT is covered
        // by the isolated WM_COPY and restoration test.
        unsafe {
            assert_ne!(LoadLibraryW(w!("Msftedit.dll").as_ptr()), 0);
        }
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        unsafe {
            for (style, expected) in [
                (0, Selection::Text("test".into())),
                (0x20, Selection::Protected),
            ] {
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("RICHEDIT50W"),
                    w!("one test two"),
                    WS_POPUP | WINDOW_STYLE(style),
                    0,
                    0,
                    320,
                    80,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                assert!(!IsWindowVisible(hwnd).as_bool());
                SendMessageW(hwnd, 0x00b1, Some(WPARAM(4)), Some(LPARAM(8)));
                let address = hwnd.0 as usize;
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
                    let result = {
                        let a: IUIAutomation =
                            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
                        let e = a.ElementFromHandle(HWND(address as _)).unwrap();
                        read_element(&e)
                    };
                    CoUninitialize();
                    tx.send(result).unwrap();
                });
                let mut msg = MSG::default();
                let deadline = Instant::now() + Duration::from_secs(5);
                let value = loop {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    if let Ok(value) = rx.try_recv() {
                        break value;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(4));
                };
                DestroyWindow(hwnd).unwrap();
                assert_eq!(value.unwrap(), expected);
            }
        }
    }
}
