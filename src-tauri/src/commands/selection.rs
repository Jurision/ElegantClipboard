//! Prefer live selection. A recent copy requires explicit confirmation for that exact revision.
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
fn related_writer(source: u32, writer: u32) -> bool {
    if source == 0 || writer == 0 {
        return false;
    }
    if source == writer {
        return true;
    }
    use crate::clipboard::source_app::get_exe_path_from_pid;
    let paths = unsafe { (get_exe_path_from_pid(source), get_exe_path_from_pid(writer)) };
    matches!(paths,(Some(a),Some(b)) if same_binary(&a,&b))
}
fn same_binary(a: &str, b: &str) -> bool {
    !a.is_empty() && !a.contains('\u{fffd}') && a == b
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
    expected != before
        && current == expected
        && writer.is_some_and(|id| related_writer(process, id))
}

fn copy_once(source: Target, before: u32) -> bool {
    unsafe {
        for _ in 0..125 {
            if [VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN, VK_SHIFT, VK_C]
                .iter()
                .all(|k| GetAsyncKeyState(k.0.into()) >= 0)
            {
                if !source.active() || seq() != before {
                    tracing::warn!("[TRANSLATE] focus or clipboard changed before copy");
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
                let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                if sent != 4 {
                    tracing::warn!("[TRANSLATE] copy input rejected");
                }
                return sent == 4;
            }
            std::thread::sleep(Duration::from_millis(6));
        }
    }
    tracing::warn!("[TRANSLATE] modifiers still pressed");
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
            tracing::warn!(
                "[TRANSLATE] {}",
                if state.invalid {
                    "copy writer or revision changed"
                } else {
                    "focus changed during copy"
                }
            );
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
    if !state.invalid {
        tracing::warn!(
            "[TRANSLATE] {}",
            if state.version.is_none() {
                "no new verified clipboard revision"
            } else {
                "new copy has no readable text"
            }
        );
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
    let saved = (0..6)
        .find_map(|i| {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(15))
            }
            Snapshot::capture(hwnd)
        })
        .or_else(|| {
            tracing::warn!("[TRANSLATE] clipboard busy or snapshot unsupported");
            None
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

// Keep metadata only, never cache text or send a previous clipboard on first press.
#[derive(Debug, Clone, Copy)]
struct Recent {
    source: Target,
    revision: u32,
    seen: Instant,
    offered: Option<Instant>,
}
impl Recent {
    fn valid(&self, source: Target, revision: u32, now: Instant) -> bool {
        self.source == source
            && self.revision == revision
            && revision != 0
            && now.saturating_duration_since(self.seen) <= Duration::from_secs(15)
    }
    fn confirmed(&self, source: Target, revision: u32, now: Instant) -> bool {
        self.valid(source, revision, now)
            && self.offered.is_some_and(|at| {
                (Duration::from_millis(250)..=Duration::from_secs(3))
                    .contains(&now.saturating_duration_since(at))
            })
    }
}
static RECENT: parking_lot::Mutex<Option<Recent>> = parking_lot::Mutex::new(None);

pub(crate) fn observe_copy() -> impl FnOnce(bool) {
    let source = target();
    let revision = seq();
    let seen = Instant::now();
    move |text| {
        if !text
            || source.process == std::process::id()
            || !source.active()
            || !owner().is_some_and(|id| related_writer(source.process, id))
            || seq() != revision
        {
            return;
        }
        let mut last = RECENT.lock();
        if last.is_none_or(|v| v.revision != revision) {
            *last = Some(Recent {
                source,
                revision,
                seen,
                offered: None,
            });
        }
    }
}
fn confirm_copy(source: Target, hwnd: HWND) -> Option<String> {
    let last = (*RECENT.lock())?;
    if !last.confirmed(source, seq(), Instant::now()) || !source.active() {
        return None;
    }
    let text = read_revision(hwnd, last)?;
    if !source.active() || seq() != last.revision {
        return None;
    }
    RECENT.lock().take();
    Some(text)
}
fn read_revision(hwnd: HWND, last: Recent) -> Option<String> {
    let source = last.source;
    let _lock = Open::get(hwnd)?;
    if !ours(0, last.revision, seq(), owner(), source.process) {
        return None;
    }
    let text = unsafe {
        let h = HGLOBAL(GetClipboardData(13).ok()?.0);
        let size = GlobalSize(h);
        if !(2..=64 * 1024 * 1024).contains(&size) {
            return None;
        }
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            return None;
        }
        let chars = std::slice::from_raw_parts(ptr.cast::<u16>(), size / 2);
        let value = chars
            .iter()
            .position(|&c| c == 0)
            .and_then(|n| String::from_utf16(&chars[..n]).ok());
        let _ = GlobalUnlock(h);
        value?
    };
    if text.trim().is_empty() || seq() != last.revision {
        return None;
    }
    Some(text)
}
pub(super) fn read(
    state: &std::sync::Arc<super::super::AppState>,
    source: Target,
    hwnd: HWND,
) -> Result<String, Option<u32>> {
    let before = seq();
    if !source.active() {
        tracing::warn!("[TRANSLATE] focus lost before probe");
        return Err(None);
    }
    let result = direct(source);
    if !source.active() {
        tracing::warn!("[TRANSLATE] focus lost during probe");
        return Err(None);
    }
    match result {
        Selection::Text(text) => {
            RECENT.lock().take();
            Ok(text)
        }
        Selection::Protected => {
            tracing::warn!("[TRANSLATE] protected input");
            RECENT.lock().take();
            Err(None)
        }
        Selection::Missing if source.terminal() => {
            tracing::warn!("[TRANSLATE] terminal copy suppressed");
            Err(None)
        }
        Selection::Missing => {
            if let Some(text) = confirm_copy(source, hwnd) {
                return Ok(text);
            }
            if before != seq() {
                return Err(None);
            }
            if let Some(text) = super::super::with_paused_monitor(state, || fallback(source, hwnd))
            {
                RECENT.lock().take();
                return Ok(text);
            }
            let now = Instant::now();
            let mut last = RECENT.lock();
            if let Some(copy) = last
                .as_mut()
                .filter(|c| c.valid(source, before, now) && before == seq() && source.active())
            {
                copy.offered = None;
                return Err(Some(before));
            }
            Err(None)
        }
    }
}

// Short non-activating tip, independent of Windows notification settings.
pub(super) fn hint(revision: Option<u32>) {
    let offer = revision.is_some();
    static SHOWING: AtomicBool = AtomicBool::new(false);
    if SHOWING.swap(true, Ordering::AcqRel) {
        return;
    }
    if std::thread::Builder::new()
        .name("selection-hint".into())
        .spawn(move || {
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
                    if offer {
                        w!("再按一次快捷键，翻译刚复制的文字")
                    } else {
                        w!("未获取到文字，请重新选中后再试")
                    },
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
                    if let Some(id) = revision
                        && let Some(c) = RECENT.lock().as_mut().filter(|c| {
                            c.revision == id
                                && seq() == id
                                && c.source.active()
                                && IsWindowVisible(h).as_bool()
                        })
                    {
                        c.offered = Some(start);
                        tracing::info!("[TRANSLATE] recent copy confirmation offered");
                    }
                    let mut msg = MSG::default();
                    while start.elapsed() < Duration::from_millis(if offer { 3000 } else { 1450 }) {
                        if let Some(id) = revision {
                            let mut ticket = RECENT.lock();
                            let Some(c) = ticket
                                .as_mut()
                                .filter(|c| c.revision == id && c.offered == Some(start))
                            else {
                                break;
                            };
                            if !c.source.active() || seq() != id {
                                c.offered = None;
                                break;
                            }
                        }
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
            let recent = Recent {
                source,
                revision: seq(),
                seen: Instant::now(),
                offered: None,
            };
            assert_eq!(read_revision(edit, recent).as_deref(), Some("selection"));
            assert_eq!(seq(), recent.revision);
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
                assert!(read_revision(edit, recent).is_none());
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
    #[test]
    fn only_explicit_recent_same_copy() {
        let now = Instant::now();
        let mut copy = Recent {
            source: SRC,
            revision: 22,
            seen: now,
            offered: None,
        };
        let next = now + Duration::from_secs(1);
        assert!(!copy.confirmed(SRC, 22, next));
        copy.offered = Some(now);
        assert!(copy.confirmed(SRC, 22, next));
        assert!(!copy.confirmed(SRC, 22, now));
        assert!(!copy.confirmed(SRC, 23, next));
        assert!(!copy.confirmed(
            Target {
                focus: 123456,
                ..SRC
            },
            22,
            next
        ));
        assert!(!copy.confirmed(SRC, 22, now + Duration::from_secs(4)));
        assert!(!copy.valid(SRC, 22, now + Duration::from_secs(16)));
    }
    #[test]
    fn sibling_process_can_publish_but_unrelated_writer_is_rejected() {
        use std::process::Command;
        let flag = "EC_SELECTION_SIBLING";
        if let Ok(parent) = std::env::var(flag) {
            let parent = parent.parse::<u32>().unwrap();
            let me = std::process::id();
            assert_ne!(parent, me);
            assert!(related_writer(parent, me));
            assert!(!related_writer(parent, 0));
            let mut ticks = 0;
            let (text, _) = poll_text(
                22,
                Target {
                    process: parent,
                    ..SRC
                },
                || true,
                || {
                    ticks += 1;
                    if ticks < 8 {
                        (22, None)
                    } else {
                        (23, Some(me))
                    }
                },
                || Some("fresh".into()),
                || {},
            );
            assert_eq!(text.as_deref(), Some("fresh"));
            return;
        }
        let result=Command::new(std::env::current_exe().unwrap()).args(["--exact","commands::translate::selection::tests::sibling_process_can_publish_but_unrelated_writer_is_rejected"]).env(flag,std::process::id().to_string()).output().unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
    }
    #[test]
    fn shared_binary_requires_full_path() {
        assert!(same_binary("C:/foo/app.exe", "C:/foo/app.exe"));
        assert!(!same_binary("C:/foo/app.exe", "D:/foo/app.exe"));
        assert!(!same_binary("", ""));
        assert!(!related_writer(0, 0));
    }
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
