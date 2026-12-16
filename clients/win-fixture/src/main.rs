#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

//! Unpackaged Win32 fixture for later UI Automation and Drive checks.
//!
//! One top-level window, class [`CLASS_NAME`]:
//!
//! - Button, control id [`ID_BUTTON`]. Each click adds one. The count is that
//!   button's window text (`clicks: N`) and the frame window text
//!   (`freefall-fixture clicks: N`).
//! - Text field, control id [`ID_TEXT`]. A normal single-line edit. Its window
//!   text is the value, so `GetWindowText` or the UIA Value pattern reads it
//!   back. This process does not copy that value anywhere else.
//! - Password field, control id [`ID_PASSWORD`]. A real `ES_PASSWORD` edit.
//!   The secret stays in that control. It is never written to the title, the
//!   button caption, a log line, or another control.
//!
//! The accessible names of the two edits are the fixed labels "Text" and
//! "Password", not whatever was typed. No screen capture, no `SendInput`, and
//! no `PostMessage` to another process.

/// `RegisterClass` name. Window enumeration finds this fixture by it.
const CLASS_NAME: &str = "FreefallFixture";
/// Push button. Window text is the click count.
const ID_BUTTON: i32 = 1001;
/// Ordinary edit. Window text is the value.
const ID_TEXT: i32 = 1002;
/// `ES_PASSWORD` edit. Window text is the secret and is never copied out.
const ID_PASSWORD: i32 = 1003;
const ID_TEXT_LABEL: i32 = 1004;
const ID_PASSWORD_LABEL: i32 = 1005;
/// Accessible name of the text field. Not a value.
const TEXT_LABEL: &str = "Text";
/// Accessible name of the password field. Not the secret.
const PASSWORD_LABEL: &str = "Password";

/// Button window text. A function of the count alone, so a password cannot be appended.
fn button_caption(clicks: u32) -> String {
    format!("clicks: {clicks}")
}

/// Frame window text (`GetWindowText` on the top-level window). The count only.
fn window_text(clicks: u32) -> String {
    format!("freefall-fixture {}", button_caption(clicks))
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, HBRUSH};
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Accessibility::{CAccPropServices, IAccPropServices, PROPID_ACC_NAME};
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetProcessDpiAwarenessContext};
    use windows::Win32::UI::WindowsAndMessaging::{
        BN_CLICKED, CHILDID_SELF, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, ES_AUTOHSCROLL, ES_PASSWORD,
        GetDlgItem, GetMessageW, HMENU, IDC_ARROW, IsDialogMessageW, LoadCursorW, MB_ICONERROR, MB_OK, MSG, MessageBoxW,
        OBJID_CLIENT, PostQuitMessage, RegisterClassW, SW_SHOW, SendMessageW, SetWindowTextW, ShowWindow, TranslateMessage,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND, WM_DESTROY, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CHILD, WS_CLIPCHILDREN,
        WS_EX_CLIENTEDGE, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
    };
    use windows::core::{HSTRING, PCWSTR};

    use super::{
        CLASS_NAME, ID_BUTTON, ID_PASSWORD, ID_PASSWORD_LABEL, ID_TEXT, ID_TEXT_LABEL, PASSWORD_LABEL, TEXT_LABEL, button_caption,
        window_text,
    };

    /// One fixture window. The count is published only through [`show_clicks`].
    static CLICKS: AtomicU32 = AtomicU32::new(0);

    pub(crate) fn edit_style(password: bool) -> WINDOW_STYLE {
        let mut bits = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | WS_BORDER.0 | ES_AUTOHSCROLL as u32;
        if password {
            bits |= ES_PASSWORD as u32;
        }
        WINDOW_STYLE(bits)
    }

    pub(crate) fn run() -> i32 {
        // Physical pixels, same coordinate space the Windows client reads.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let dpi = unsafe { GetDpiForSystem() }.max(96);
        let class_name = leaked_wide(CLASS_NAME);
        let instance = match module_instance() {
            Ok(instance) => instance,
            Err(err) => return fatal("module", &err),
        };
        if let Err(err) = register_class(instance, class_name) {
            return fatal("register class", &err);
        }
        let frame = match create_frame(instance, class_name, dpi) {
            Ok(frame) => frame,
            Err(err) => return fatal("create window", &err),
        };
        if let Err(err) = create_children(frame, instance, dpi) {
            return fatal("create controls", &err);
        }
        show_clicks(frame, 0);
        let com = init_com();
        if com {
            // Names only. The strings are the fixed labels, never control contents.
            name_edit(frame, ID_TEXT, TEXT_LABEL);
            name_edit(frame, ID_PASSWORD, PASSWORD_LABEL);
        }
        unsafe {
            let _ = ShowWindow(frame, SW_SHOW);
        }
        let code = message_loop(frame);
        if com {
            unsafe { CoUninitialize() };
        }
        code
    }

    fn leaked_wide(text: &str) -> PCWSTR {
        let wide = text.encode_utf16().chain(std::iter::once(0)).collect::<Vec<_>>();
        // The class name has to outlive RegisterClass, for the life of the process.
        PCWSTR::from_raw(Box::leak(wide.into_boxed_slice()).as_ptr())
    }

    fn module_instance() -> windows::core::Result<HINSTANCE> {
        let module = unsafe { GetModuleHandleW(PCWSTR::null())? };
        Ok(HINSTANCE(module.0))
    }

    fn register_class(instance: HINSTANCE, class_name: PCWSTR) -> windows::core::Result<()> {
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: cursor,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut c_void),
            lpszClassName: class_name,
            ..WNDCLASSW::default()
        };
        let atom = unsafe { RegisterClassW(&class) };
        if atom == 0 { Err(windows::core::Error::from_thread()) } else { Ok(()) }
    }

    fn create_frame(instance: HINSTANCE, class_name: PCWSTR, dpi: u32) -> windows::core::Result<HWND> {
        let title = HSTRING::from(window_text(0));
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                &title,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                dip(dpi, 480),
                dip(dpi, 230),
                None,
                None,
                Some(instance),
                None,
            )
        }
    }

    fn create_children(frame: HWND, instance: HINSTANCE, dpi: u32) -> windows::core::Result<()> {
        let d = |px| dip(dpi, px);
        child(frame, instance, "BUTTON", &button_caption(0), button_style(), WINDOW_EX_STYLE::default(), ID_BUTTON, d(16), d(16), d(220), d(32))?;
        child(frame, instance, "STATIC", TEXT_LABEL, static_style(), WINDOW_EX_STYLE::default(), ID_TEXT_LABEL, d(16), d(64), d(88), d(24))?;
        child(frame, instance, "EDIT", "", edit_style(false), WS_EX_CLIENTEDGE, ID_TEXT, d(112), d(62), d(336), d(26))?;
        child(frame, instance, "STATIC", PASSWORD_LABEL, static_style(), WINDOW_EX_STYLE::default(), ID_PASSWORD_LABEL, d(16), d(104), d(88), d(24))?;
        child(
            frame,
            instance,
            "EDIT",
            "",
            edit_style(true),
            WS_EX_CLIENTEDGE,
            ID_PASSWORD,
            d(112),
            d(102),
            d(336),
            d(26),
        )?;
        Ok(())
    }

    fn child(
        parent: HWND,
        instance: HINSTANCE,
        class_name: &str,
        text: &str,
        style: WINDOW_STYLE,
        ex: WINDOW_EX_STYLE,
        id: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> windows::core::Result<HWND> {
        let class_name = HSTRING::from(class_name);
        let text = HSTRING::from(text);
        let hwnd = unsafe {
            CreateWindowExW(
                ex,
                &class_name,
                &text,
                style,
                x,
                y,
                width,
                height,
                Some(parent),
                Some(HMENU(id as usize as *mut c_void)),
                Some(instance),
                None,
            )?
        };
        let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
        if !font.is_invalid() {
            // Our own child, so it uses the dialog font. Not an input injection.
            unsafe {
                let _ = SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            }
        }
        Ok(hwnd)
    }

    fn button_style() -> WINDOW_STYLE {
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0)
    }

    fn static_style() -> WINDOW_STYLE {
        WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0)
    }

    fn dip(dpi: u32, px: i32) -> i32 {
        px * dpi as i32 / 96
    }

    /// Title and button caption from the count. Does not read either edit.
    fn show_clicks(frame: HWND, clicks: u32) {
        let _ = set_text(frame, &window_text(clicks));
        if let Ok(button) = unsafe { GetDlgItem(Some(frame), ID_BUTTON) } {
            let _ = set_text(button, &button_caption(clicks));
        }
    }

    fn set_text(hwnd: HWND, text: &str) -> windows::core::Result<()> {
        unsafe { SetWindowTextW(hwnd, &HSTRING::from(text)) }
    }

    fn init_com() -> bool {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok()
    }

    /// Pin the edit's accessible name to `name`. `name` is a label, not contents.
    fn name_edit(frame: HWND, id: i32, name: &str) {
        let Ok(hwnd) = (unsafe { GetDlgItem(Some(frame), id) }) else {
            return;
        };
        let Ok(services) = (unsafe { CoCreateInstance::<_, IAccPropServices>(&CAccPropServices, None, CLSCTX_INPROC_SERVER) }) else {
            return;
        };
        let _ = unsafe { services.SetHwndPropStr(hwnd, OBJID_CLIENT.0 as u32, CHILDID_SELF, PROPID_ACC_NAME, &HSTRING::from(name)) };
    }

    fn message_loop(frame: HWND) -> i32 {
        let mut msg = MSG::default();
        loop {
            let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if got.0 == 0 {
                return 0;
            }
            if got.0 < 0 {
                return 1;
            }
            unsafe {
                if !IsDialogMessageW(frame, &msg).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    fn fatal(step: &str, err: &windows::core::Error) -> i32 {
        // `step` is one of the fixed strings in `run`. The Win32 message is not control text.
        let text = format!("freefall-fixture: {step}: {}", err.message());
        unsafe {
            let _ = MessageBoxW(None, &HSTRING::from(&text), &HSTRING::from("freefall-fixture"), MB_OK | MB_ICONERROR);
        }
        1
    }

    /// Button clicks only. Edit notifications are ignored, so neither field is read.
    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, _lparam: LPARAM) -> LRESULT {
        match msg {
            WM_DESTROY => {
                // Quits this thread. Not a message to another process.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xffff) as i32;
                let code = ((wparam.0 >> 16) & 0xffff) as u32;
                if id == ID_BUTTON && code == BN_CLICKED {
                    let n = CLICKS.fetch_add(1, Ordering::Relaxed) + 1;
                    show_clicks(hwnd, n);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, _lparam) },
        }
    }
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::run());
}

#[cfg(not(windows))]
fn main() {
    let _linked = (CLASS_NAME, ID_BUTTON, ID_TEXT, ID_PASSWORD, TEXT_LABEL, PASSWORD_LABEL, button_caption(0), window_text(0));
    eprintln!("freefall-fixture is a Win32 window and only runs on Windows");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_count_is_the_only_window_text() {
        assert_eq!(button_caption(0), "clicks: 0");
        assert_eq!(window_text(0), "freefall-fixture clicks: 0");
        assert_eq!(button_caption(4), "clicks: 4");
        assert_eq!(window_text(4), "freefall-fixture clicks: 4");
        let secret = "s3cret-value";
        assert!(!window_text(4).contains(secret));
        assert!(!button_caption(4).contains(secret));
        assert!(!window_text(4).contains(PASSWORD_LABEL));
        assert!(!button_caption(4).contains(PASSWORD_LABEL));
    }

    #[test]
    fn control_ids_are_distinct_and_nonzero() {
        let mut ids = vec![ID_BUTTON, ID_TEXT, ID_PASSWORD, ID_TEXT_LABEL, ID_PASSWORD_LABEL];
        assert!(ids.iter().all(|id| *id > 0 && *id <= 0xffff));
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 5);
    }

    #[cfg(windows)]
    #[test]
    fn only_the_password_edit_carries_es_password() {
        use windows::Win32::UI::WindowsAndMessaging::ES_PASSWORD;
        let text = win::edit_style(false);
        let password = win::edit_style(true);
        assert_eq!(text.0 & ES_PASSWORD as u32, 0);
        assert_eq!(password.0 & ES_PASSWORD as u32, ES_PASSWORD as u32);
        assert_eq!(password.0 & !(ES_PASSWORD as u32), text.0);
    }
}
