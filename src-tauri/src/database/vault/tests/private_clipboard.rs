//! Only the child test process changes its window station. Never touch WinSta0.
use super::*;
use std::ffi::c_void;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowStationW(
        name: *const u16,
        flags: u32,
        access: u32,
        attrs: *const c_void,
    ) -> *mut c_void;
    fn SetProcessWindowStation(station: *mut c_void) -> i32;
    fn GetProcessWindowStation() -> *mut c_void;
    fn GetUserObjectInformationW(
        obj: *mut c_void,
        index: i32,
        out: *mut c_void,
        size: u32,
        needed: *mut u32,
    ) -> i32;
    fn CreateDesktopW(
        name: *const u16,
        device: *const u16,
        mode: *const c_void,
        flags: u32,
        access: u32,
        attrs: *const c_void,
    ) -> *mut c_void;
    fn CountClipboardFormats() -> i32;
    fn GetClipboardOwner() -> *mut c_void;
    fn GetOpenClipboardWindow() -> *mut c_void;
    fn SetThreadDesktop(desktop: *mut c_void) -> i32;
}

fn private_station() {
    let name = format!("EC-test-{}\0", uuid::Uuid::new_v4())
        .encode_utf16()
        .collect::<Vec<_>>();
    // SAFETY: valid UTF-16 names, process-local handles and separate desktop.
    // handles released by child exit. No switching the user's input desktop.
    unsafe {
        let original = GetProcessWindowStation();
        let mut station = CreateWindowStationW(name.as_ptr(), 1, 0x02000000, std::ptr::null());
        // Standard accounts may only create/open the noninteractive service
        // station assigned to their logon. Require a different station, the
        // service name, no visibility, an empty clipboard and no current owner.
        let service = station.is_null();
        if service {
            station = CreateWindowStationW(std::ptr::null(), 0, 0x02000000, std::ptr::null());
        }
        assert_ne!(original, station);
        assert!(!station.is_null());
        assert_ne!(SetProcessWindowStation(station), 0);
        let desktop = CreateDesktopW(
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0x02000000,
            std::ptr::null(),
        );
        assert!(!desktop.is_null());
        assert_ne!(SetThreadDesktop(desktop), 0);
        let current = GetProcessWindowStation();
        let mut flags = [0u32; 3];
        let mut actual = [0u16; 128];
        assert_ne!(
            GetUserObjectInformationW(
                current,
                1,
                flags.as_mut_ptr().cast(),
                12,
                std::ptr::null_mut()
            ),
            0
        );
        assert_ne!(
            GetUserObjectInformationW(
                current,
                2,
                actual.as_mut_ptr().cast(),
                256,
                std::ptr::null_mut()
            ),
            0
        );
        assert_eq!(flags[2] & 1, 0, "station must be non-interactive");
        assert_eq!(station, current);
        if service {
            assert!(
                String::from_utf16_lossy(&actual)
                    .to_ascii_lowercase()
                    .starts_with("service-")
            );
        } else {
            assert!(actual.starts_with(&name), "station identity must match");
        }
        assert!(GetOpenClipboardWindow().is_null() && GetClipboardOwner().is_null());
        assert_eq!(CountClipboardFormats(), 0);
    }
}

fn paste(expected: &str) {
    // SAFETY: target is a hidden EDIT created on our isolated desktop. No global keystrokes.
    unsafe {
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR::null(),
            // Allow the entire payload even when the EDIT is only 200 px wide.
            WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            0,
            0,
            200,
            50,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        SendMessageW(edit, WM_PASTE, None, None);
        let mut text = [0u16; 256];
        let n = GetWindowTextW(edit, &mut text) as usize;
        DestroyWindow(edit).unwrap();
        assert!(String::from_utf16(&text[..n]).unwrap() == expected);
    }
}

#[test]
fn isolated_search_copy_and_paste() {
    const CHILD: &str = "EC_PRIVATE_STATION_TEST";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "database::vault::tests::private_clipboard::isolated_search_copy_and_paste",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        return;
    }
    private_station();
    crate::commands::translate::selection::check_isolated_restore();
    let dir = Fixture::new();
    add(&dir.db());
    let db = dir.db();
    let repo = ClipboardRepository::new(&db);
    let items = repo
        .list(QueryOptions {
            search: Some("搜索".into()),
            ..Default::default()
        })
        .unwrap();
    let mut ctx = clipboard_rs::ClipboardContext::new().unwrap();
    crate::clipboard::format_write::write_item_to_clipboard(&items[0], &mut ctx).unwrap();
    paste(CONTENT);
    crate::clipboard::merge_paste::merge_items_to_clipboard(
        &[items[0].clone(), items[0].clone()],
        " | ",
        &mut ctx,
    )
    .unwrap();
    paste(&format!("{CONTENT} | {CONTENT}"));
    use clipboard_rs::Clipboard;
    ctx.clear().unwrap();
}
