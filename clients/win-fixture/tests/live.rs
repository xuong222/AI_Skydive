//! The fixture on a real Windows desktop: Background acts through UI
//! Automation, the password stays out of the element table, Drive clicks the
//! button, and Esc twice stops further input.

#![cfg(windows)]

use std::ffi::c_void;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Input};
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{element_table, AxNode, ProcessProbe, TargetBinding};
use freefall_client_core::protocol::Mode;
use freefall_windows::keys::{self, DriveInput, VK_ESCAPE};
use freefall_windows::proc::WinProbe;
use freefall_windows::uia_win::UiaAccessibility;
use freefall_windows::wnd;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::core::BOOL;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetCursorPos, GetDlgItem, GetSystemMetrics, GetWindowTextW, GetWindowThreadProcessId,
    SM_CMONITORS, SW_RESTORE, SendMessageW, SetCursorPos, SetForegroundWindow, ShowWindow, WM_SETTEXT, GetWindowRect,
};

const SECRET: &str = "s3cret-value";

struct Fixture(Child);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Cursor {
    x: i32,
    y: i32,
}

impl Drop for Cursor {
    fn drop(&mut self) {
        unsafe {
            let _ = SetCursorPos(self.x, self.y);
        }
    }
}

#[test]
fn background_hides_the_password_drive_clicks_and_escape_stops() {
    wnd::dpi_aware();
    if unsafe { GetSystemMetrics(SM_CMONITORS) } < 1 {
        return;
    }
    let mut point = windows::Win32::Foundation::POINT::default();
    let _cursor = if unsafe { GetCursorPos(&mut point) }.is_ok() { Some(Cursor { x: point.x, y: point.y }) } else { None };
    let fixture = Fixture(Command::new(env!("CARGO_BIN_EXE_freefall-fixture")).spawn().expect("fixture"));
    let hwnd = wait_for_window().expect("fixture window");
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
    let start = WinProbe.start_time(pid).expect("fixture start time");
    let binding = TargetBinding { pid, start_time: start };
    let password = dlg(hwnd, 1003);
    set_text(password, SECRET);
    std::thread::sleep(Duration::from_millis(200));

    let (region, frame) = window_frame(hwnd);
    let mut ax = UiaAccessibility::new().expect("uia");
    let tree = ax.tree(binding, region, frame).expect("tree");
    assert!(any_secure(&tree), "the password field is on the tree");
    assert!(!contains_secret(&tree, SECRET), "the password value is never read");
    let (table, _) = element_table(&tree, binding, frame);
    assert!(table.iter().all(|e| !text_has(&e.title, SECRET) && !text_has(&e.label, SECRET) && !text_has(&e.value, SECRET)));

    let button = table
        .iter()
        .find(|e| e.role == "button" && e.title.as_deref().is_some_and(|t| t.starts_with("clicks:")))
        .cloned()
        .expect("click counter button");
    let pressed = ax.act(binding, &button, &AxAction::Press);
    std::thread::sleep(Duration::from_millis(200));
    let title = window_text(hwnd);
    assert!(title.contains("clicks: 1"), "background press updates the title (via {pressed:?}, title {title})");
    let accepted = matches!(pressed, Ok("ax-press")) || matches!(pressed, Err(ref err) if err == "unverified");
    assert!(accepted, "{pressed:?}");

    let tree = ax.tree(binding, region, frame).expect("tree after press");
    let (table, _) = element_table(&tree, binding, frame);
    let field = table.iter().find(|e| e.role == "field" && e.title.as_deref() == Some("Text")).cloned().expect("text field");
    assert_eq!(ax.act(binding, &field, &AxAction::Insert("hello-win".into())).expect("type"), "ax-value");
    let tree = ax.tree(binding, region, frame).expect("tree after type");
    let (table, _) = element_table(&tree, binding, frame);
    let field = table.iter().find(|e| e.role == "field" && e.title.as_deref() == Some("Text")).expect("text field after type");
    assert_eq!(field.value.as_deref(), Some("hello-win"));

    let button_hwnd = dlg(hwnd, 1001);
    let (x, y) = center(button_hwnd);
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
    std::thread::sleep(Duration::from_millis(150));
    let mut drive = DriveInput::new();
    drive
        .post(
            &[
                PlannedEvent::MouseMove { x, y },
                PlannedEvent::MouseDown { button: freefall_client_core::lines::Button::Left },
                PlannedEvent::MouseUp { button: freefall_client_core::lines::Button::Left },
            ],
            Mode::Drive,
            Some(binding),
        )
        .expect("drive click");
    std::thread::sleep(Duration::from_millis(200));
    assert!(window_text(hwnd).contains("clicks: 2"), "drive click updates the title");

    let mut hooked = DriveInput::with_hooks().expect("hooks");
    hooked
        .post(&[PlannedEvent::KeyDown { key: "shift".into() }], Mode::Drive, None)
        .expect("hold shift");
    keys::send_user_key(VK_ESCAPE as u16, false).unwrap();
    keys::send_user_key(VK_ESCAPE as u16, true).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    keys::send_user_key(VK_ESCAPE as u16, false).unwrap();
    keys::send_user_key(VK_ESCAPE as u16, true).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(hooked.stopped(), "esc twice stops drive input");
    assert!(hooked.post(&[PlannedEvent::KeyDown { key: "a".into() }], Mode::Drive, None).is_err());
    drop(hooked);
    drop(fixture);
}

fn dlg(parent: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(Some(parent), id) }.expect("control")
}

fn set_text(hwnd: HWND, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETTEXT, Some(WPARAM(0)), Some(LPARAM(wide.as_ptr() as isize)));
    }
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize])
}

fn window_frame(hwnd: HWND) -> ([f64; 4], [u32; 2]) {
    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    let w = (rect.right - rect.left).max(1);
    let h = (rect.bottom - rect.top).max(1);
    ([rect.left as f64, rect.top as f64, w as f64, h as f64], [w as u32, h as u32])
}

fn center(hwnd: HWND) -> (f64, f64) {
    let (region, _) = window_frame(hwnd);
    (region[0] + region[2] / 2.0, region[1] + region[3] / 2.0)
}

fn wait_for_window() -> Option<HWND> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(hwnd) = find_fixture() {
            return Some(hwnd);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn find_fixture() -> Option<HWND> {
    let mut found = 0isize;
    unsafe {
        let _ = EnumWindows(Some(enum_fixture), LPARAM(&mut found as *mut isize as isize));
    }
    (found != 0).then(|| HWND(found as *mut c_void))
}

unsafe extern "system" fn enum_fixture(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    let name = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    if name == "FreefallFixture" {
        unsafe {
            *(lparam.0 as *mut isize) = hwnd.0 as isize;
        }
        return false.into();
    }
    true.into()
}

fn contains_secret(nodes: &[AxNode], secret: &str) -> bool {
    nodes.iter().any(|n| {
        text_has(&n.value, secret) || text_has(&n.title, secret) || text_has(&n.label, secret) || contains_secret(&n.children, secret)
    })
}

fn any_secure(nodes: &[AxNode]) -> bool {
    nodes.iter().any(|n| n.secure || any_secure(&n.children))
}

fn text_has(value: &Option<String>, secret: &str) -> bool {
    value.as_deref().is_some_and(|text| text.contains(secret))
}
