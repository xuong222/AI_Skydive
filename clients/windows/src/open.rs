//! `open "Name"` on Windows: one Start-menu shortcut or one existing folder.
//! The Start-menu listing is reused for 30 seconds.
//!
//! Names match exactly, ignoring case and a trailing `.exe`. Two matches are
//! refused. A web link is refused. In a Private session the only success is
//! bringing that session's own app forward.

use std::time::{Duration, Instant};

use freefall_client_core::backend::{Apps, refuse_open_name, same_app_name};

/// What a single exact name resolved to, before anything is launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    /// A Start-menu shortcut or an existing folder.
    Path(String),
    /// The Private session's own app. Nothing else may be launched.
    Focus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    pub path: String,
}

/// Pick the one app or folder named `request`. `private_app` limits the
/// session to focusing that app.
pub fn resolve(
    request: &str,
    shortcuts: &[Shortcut],
    folders: &[Folder],
    private_app: Option<&str>,
) -> Result<OpenTarget, String> {
    let request = refuse_open_name(request)?;
    if let Some(app) = private_app {
        if same_app_name(request, app) {
            return Ok(OpenTarget::Focus);
        }
        return Err("a private session only brings its own app forward".into());
    }
    let mut hits: Vec<String> = Vec::new();
    for shortcut in shortcuts {
        if same_app_name(&shortcut.name, request) {
            push_unique(&mut hits, &shortcut.path);
        }
    }
    for folder in folders {
        if same_app_name(&folder.name, request) {
            push_unique(&mut hits, &folder.path);
        }
    }
    match hits.len() {
        0 => Err(format!("no app or folder named {request:?}")),
        1 => Ok(OpenTarget::Path(hits.pop().unwrap())),
        _ => Err(format!("more than one app or folder is named {request:?}")),
    }
}

/// A Start-menu name and the executable that shortcut launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchName {
    pub name: String,
    pub exe: String,
}

/// The executable a request names, from the names Windows shows in the Start
/// menu. The longest name that occurs in `text` wins. Two different
/// executables with that same name are not guessed. This is the catalog the
/// caller read, not a list of apps kept in the program.
pub fn exe_named_in(text: &str, apps: &[LaunchName]) -> Option<String> {
    let mut best_len = 0usize;
    let mut best: Vec<&str> = Vec::new();
    for app in apps {
        let name = app.name.trim();
        if !name_in_text(text, name) {
            continue;
        }
        let exe = app.exe.trim();
        if exe.is_empty() {
            continue;
        }
        let len = name.chars().count();
        if len > best_len {
            best_len = len;
            best.clear();
            best.push(exe);
        } else if len == best_len && best.iter().all(|have| !have.eq_ignore_ascii_case(exe)) {
            best.push(exe);
        }
    }
    if best.len() == 1 { Some(best[0].to_string()) } else { None }
}

fn name_in_text(text: &str, name: &str) -> bool {
    if name.chars().count() < 2 {
        return false;
    }
    if name.is_ascii() {
        text.to_ascii_lowercase().contains(&name.to_ascii_lowercase())
    } else {
        text.contains(name)
    }
}

/// `open` either brings a program that already has a window forward, or
/// starts the shortcut or folder. A second process is not started while a
/// window of that program is already up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenChoice {
    Focus(String),
    Launch(String),
}

/// Focus the executable when one of its top-level windows is already up.
/// Otherwise launch `path`. A folder has no executable, so it is shown.
pub fn choose_open(path: &str, target_exe: Option<&str>, has_window: bool) -> OpenChoice {
    let exe = target_exe.unwrap_or("").trim();
    if has_window && exe.to_ascii_lowercase().ends_with(".exe") {
        OpenChoice::Focus(exe.to_string())
    } else {
        OpenChoice::Launch(path.to_string())
    }
}

fn push_unique(hits: &mut Vec<String>, path: &str) {
    if hits.iter().any(|have| have.eq_ignore_ascii_case(path)) {
        return;
    }
    hits.push(path.to_string());
}

/// English names for the folders Windows keeps for the user. The leaf of the
/// real path is added as well, so a localized name matches too.
pub const KNOWN_FOLDERS: [&str; 6] = ["Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos"];

/// How long one Start-menu read may be reused. A shortcut installed after
/// that shows up on the next `open`.
const CATALOG_TTL: Duration = Duration::from_secs(30);

/// True while a catalog read at `cached_at` is still inside [`CATALOG_TTL`].
fn catalog_fresh(cached_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(cached_at) < CATALOG_TTL
}

#[cfg(windows)]
pub struct WinApps {
    catalog: Option<(Instant, Vec<Shortcut>, Vec<Folder>)>,
}

#[cfg(windows)]
impl WinApps {
    pub fn new() -> Self {
        WinApps { catalog: None }
    }

    /// The last disk read, if it is still inside [`CATALOG_TTL`].
    fn catalog(&mut self) -> (Vec<Shortcut>, Vec<Folder>) {
        let now = Instant::now();
        if let Some((at, shortcuts, folders)) = &self.catalog
            && catalog_fresh(*at, now)
        {
            return (shortcuts.clone(), folders.clone());
        }
        let loaded = read_catalog();
        self.catalog = Some((now, loaded.0.clone(), loaded.1.clone()));
        loaded
    }
}

#[cfg(windows)]
impl Apps for WinApps {
    fn close_window(
        &mut self,
        target: Option<freefall_client_core::privacy::TargetBinding>,
        at: Option<(f64, f64)>,
    ) -> Result<&'static str, String> {
        crate::wnd::close_app_window(target, at)
    }

    fn open(&mut self, name: &str, private_app: Option<&str>) -> Result<&'static str, String> {
        let (shortcuts, folders) = self.catalog();
        match resolve(name, &shortcuts, &folders, private_app) {
            Ok(OpenTarget::Focus) => focus_app(private_app.unwrap_or(name)),
            Ok(OpenTarget::Path(path)) => {
                // macOS NSWorkspace opens an app that is already running by
                // activating it. A shortcut is started only when that program
                // has no top-level window.
                let exe = program_exe(&path);
                let running = exe.as_deref().is_some_and(app_has_window);
                match choose_open(&path, exe.as_deref(), running) {
                    OpenChoice::Focus(exe) => focus_app(&exe),
                    OpenChoice::Launch(path) => launch(&path),
                }
            }
            // The Store Notepad shortcut is often named 记事本, so open "Notepad"
            // misses the Start menu. A running Notepad.exe still comes forward.
            Err(err) if private_app.is_none() => focus_app(name).or(Err(err)),
            Err(err) => Err(err),
        }
    }
}

#[cfg(windows)]
fn read_catalog() -> (Vec<Shortcut>, Vec<Folder>) {
    let mut shortcuts = Vec::new();
    for root in start_menu_dirs() {
        collect_links(&root, &mut shortcuts);
    }
    let mut folders = Vec::new();
    for (name, path) in known_folder_paths() {
        folders.push(Folder { name, path: path.clone() });
        if let Some(leaf) = std::path::Path::new(&path).file_name().and_then(|s| s.to_str()) {
            if !same_app_name(leaf, folders.last().map(|f| f.name.as_str()).unwrap_or("")) {
                folders.push(Folder { name: leaf.to_string(), path });
            }
        }
    }
    (shortcuts, folders)
}

#[cfg(windows)]
fn start_menu_dirs() -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    if let Ok(program_data) = std::env::var("ProgramData") {
        roots.push(std::path::PathBuf::from(program_data).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Ok(app_data) = std::env::var("APPDATA") {
        roots.push(std::path::PathBuf::from(app_data).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    roots
}

#[cfg(windows)]
fn collect_links(dir: &std::path::Path, out: &mut Vec<Shortcut>) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_links(&path, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
            if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                out.push(Shortcut { name: name.to_string(), path: path.display().to_string() });
            }
        }
    }
}

#[cfg(windows)]
fn known_folder_paths() -> Vec<(String, String)> {
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos,
        KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    let ids = [
        (&FOLDERID_Desktop, "Desktop"),
        (&FOLDERID_Documents, "Documents"),
        (&FOLDERID_Downloads, "Downloads"),
        (&FOLDERID_Pictures, "Pictures"),
        (&FOLDERID_Music, "Music"),
        (&FOLDERID_Videos, "Videos"),
    ];
    let mut out = Vec::new();
    for (id, name) in ids {
        if let Ok(pw) = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) } {
            let path = unsafe { pw.to_string().unwrap_or_default() };
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(pw.as_ptr().cast())) };
            if !path.is_empty() && std::path::Path::new(&path).is_dir() {
                out.push((name.to_string(), path));
            }
        }
    }
    out
}

/// The running executable a request names, when a Start-menu shortcut's
/// name occurs in the request. Nothing is launched.
#[cfg(windows)]
pub fn exe_named_in_request(text: &str) -> Option<String> {
    let (shortcuts, _) = read_catalog();
    let mut apps = Vec::new();
    for shortcut in shortcuts {
        if !name_in_text(text, shortcut.name.trim()) {
            continue;
        }
        let path = std::path::Path::new(&shortcut.path);
        let Some(target) = link_target(path) else { continue };
        let exe = crate::proc::exe_name(&target);
        if !exe.to_ascii_lowercase().ends_with(".exe") {
            continue;
        }
        apps.push(LaunchName { name: shortcut.name, exe: exe.to_string() });
    }
    exe_named_in(text, &apps)
}

#[cfg(windows)]
fn link_target(path: &std::path::Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = link.cast().ok()?;
        file.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 1024];
        // 4 is SLGP_RAWPATH: the path the shortcut stores.
        link.GetPath(&mut buf, std::ptr::null_mut(), 4).ok()?;
        let end = buf.iter().position(|unit| *unit == 0).unwrap_or(buf.len());
        let target = String::from_utf16_lossy(&buf[..end]);
        if target.is_empty() { None } else { Some(target) }
    }
}

/// The program a shortcut or an executable path starts, when it is a program.
#[cfg(windows)]
fn program_exe(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    let target = if lower.ends_with(".lnk") {
        link_target(std::path::Path::new(path))?
    } else if lower.ends_with(".exe") {
        path.to_string()
    } else {
        return None;
    };
    let exe = crate::proc::exe_name(&target);
    exe.to_ascii_lowercase().ends_with(".exe").then(|| exe.to_string())
}

/// True when that executable already owns a top-level window, including one
/// that is minimized. A tray icon with no window is not enough.
#[cfg(windows)]
fn app_has_window(exe: &str) -> bool {
    crate::wnd::list().iter().any(|window| {
        crate::proc::image_path(window.info.owner.pid).is_some_and(|path| crate::proc::exe_matches(&path, exe))
    })
}

#[cfg(windows)]
fn launch(path: &str) -> Result<&'static str, String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::HSTRING;
    let rc = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(path), None, None, SW_SHOWNORMAL) };
    if (rc.0 as isize) <= 32 {
        return Err(format!("could not open {path}"));
    }
    Ok("shell")
}

#[cfg(windows)]
fn focus_app(name: &str) -> Result<&'static str, String> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use crate::proc::{self, exe_name};
    use crate::wnd;
    wnd::dpi_aware();
    let mine: Vec<_> = wnd::list()
        .into_iter()
        .filter(|w| {
            proc::image_path(w.info.owner.pid)
                .is_some_and(|path| same_app_name(name, exe_name(&path)) || same_app_name(name, &path))
        })
        .collect();
    // A minimized window is listed but not on screen. Bring that forward too.
    // An on-screen window wins, so a maximized window is not un-maximized:
    // SW_RESTORE also restores a maximized window to its normal size.
    let Some(window) = mine.iter().find(|w| w.info.on_screen).or_else(|| mine.first()) else {
        return Err("that app has no window to bring forward".into());
    };
    let hwnd = HWND(window.hwnd as *mut c_void);
    if !bring_forward(hwnd) {
        return Err("could not bring the app forward".into());
    }
    Ok("focus")
}

/// The session thread does not own the foreground lock. Join it to the
/// foreground thread, then show this window. A minimized window is restored;
/// a maximized one is left maximized.
#[cfg(windows)]
fn bring_forward(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow,
        ShowWindow,
    };
    unsafe {
        let foreground = GetForegroundWindow();
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let target_thread = GetWindowThreadProcessId(hwnd, None);
        let mine = GetCurrentThreadId();
        let join = |other: u32| other != 0 && other != mine && AttachThreadInput(mine, other, true).as_bool();
        let joined_foreground = join(foreground_thread);
        let joined_target = target_thread != foreground_thread && join(target_thread);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let brought = SetForegroundWindow(hwnd).as_bool();
        let _ = BringWindowToTop(hwnd);
        if joined_target {
            let _ = AttachThreadInput(mine, target_thread, false);
        }
        if joined_foreground {
            let _ = AttachThreadInput(mine, foreground_thread, false);
        }
        brought || GetForegroundWindow() == hwnd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::catalog_fresh;

    fn app(name: &str, path: &str) -> Shortcut {
        Shortcut { name: name.into(), path: path.into() }
    }

    fn folder(name: &str, path: &str) -> Folder {
        Folder { name: name.into(), path: path.into() }
    }

    fn named(name: &str, exe: &str) -> LaunchName {
        LaunchName { name: name.into(), exe: exe.into() }
    }

    #[test]
    fn a_program_that_already_has_a_window_is_focused() {
        let shortcut = r"C:\Start\Notepad.lnk";
        assert_eq!(choose_open(shortcut, Some("Notepad.exe"), true), OpenChoice::Focus("Notepad.exe".into()));
        assert_eq!(choose_open(shortcut, Some("Weixin.exe"), true), OpenChoice::Focus("Weixin.exe".into()));
        assert_eq!(choose_open(shortcut, Some("Weixin.exe"), false), OpenChoice::Launch(shortcut.into()));
        let folder = r"C:\Users\me\Downloads";
        assert_eq!(choose_open(folder, None, true), OpenChoice::Launch(folder.into()));
        assert_eq!(choose_open(folder, Some("not-a-program"), true), OpenChoice::Launch(folder.into()));
    }

    #[test]
    fn the_longest_start_menu_name_in_the_request_picks_the_exe() {
        let apps = [
            named("网易云音乐", "cloudmusic.exe"),
            named("卸载网易云音乐", "uninst.exe"),
            named("网易有道翻译", "youdao.exe"),
            named("Music", "groove.exe"),
        ];
        assert_eq!(exe_named_in("关闭网易云音乐", &apps).as_deref(), Some("cloudmusic.exe"));
        assert_eq!(exe_named_in("打开记事本", &[named("记事本", "notepad.exe")]).as_deref(), Some("notepad.exe"));
        assert_eq!(exe_named_in("open Notepad", &[named("Notepad", "notepad.exe")]).as_deref(), Some("notepad.exe"));
        assert!(exe_named_in("scroll down", &apps).is_none());
        let both = [named("Player", "a.exe"), named("Player", "b.exe")];
        assert!(exe_named_in("close Player", &both).is_none());
    }

    #[test]
    fn the_start_menu_name_in_a_sentence_resolves_when_the_shortcut_is_installed() {
        let path = r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\网易云音乐.lnk";
        if !std::path::Path::new(path).exists() {
            return;
        }
        let exe = exe_named_in_request("关闭网易云音乐").expect("that Start menu name is in the request");
        assert!(exe.to_ascii_lowercase().ends_with(".exe"), "{exe}");
        assert!(!exe.to_ascii_lowercase().contains("uninst"), "{exe}");
    }

    #[test]
    fn one_exact_name_opens_and_two_names_are_refused() {
        let shortcuts = [app("Notepad", r"C:\Start\Notepad.lnk")];
        let folders = [folder("Downloads", r"C:\Users\me\Downloads")];
        assert_eq!(resolve("notepad", &shortcuts, &folders, None).unwrap(), OpenTarget::Path(r"C:\Start\Notepad.lnk".into()));
        assert_eq!(resolve("Notepad.exe", &shortcuts, &folders, None).unwrap(), OpenTarget::Path(r"C:\Start\Notepad.lnk".into()));
        assert_eq!(resolve("Downloads", &shortcuts, &folders, None).unwrap(), OpenTarget::Path(r"C:\Users\me\Downloads".into()));
        assert!(resolve("https://example.com", &shortcuts, &folders, None).unwrap_err().contains("web"));
        assert!(resolve("www.example.com", &shortcuts, &folders, None).unwrap_err().contains("web"));
        assert!(resolve("Missing", &shortcuts, &folders, None).is_err());
        let chinese = [app("记事本", r"C:\Start\记事本.lnk")];
        assert_eq!(resolve("Notepad", &chinese, &[], None).unwrap(), OpenTarget::Path(r"C:\Start\记事本.lnk".into()));
        assert_eq!(resolve("记事本", &shortcuts, &[], None).unwrap(), OpenTarget::Path(r"C:\Start\Notepad.lnk".into()));
        let both = [app("Downloads", r"C:\Start\Downloads.lnk")];
        assert!(resolve("Downloads", &both, &folders, None).unwrap_err().contains("more than one"));
    }

    #[test]
    fn a_catalog_is_reused_for_thirty_seconds() {
        let at = Instant::now();
        assert!(catalog_fresh(at, at));
        assert!(catalog_fresh(at, at + Duration::from_secs(29)));
        assert!(!catalog_fresh(at, at + Duration::from_secs(30)));
    }

    #[test]
    fn a_private_session_only_focuses_its_own_app() {
        let shortcuts = [app("Notepad", r"C:\Start\Notepad.lnk"), app("Fixture", r"C:\Start\Fixture.lnk")];
        assert_eq!(resolve("notepad.exe", &shortcuts, &[], Some("Notepad")).unwrap(), OpenTarget::Focus);
        assert!(resolve("Fixture", &shortcuts, &[], Some("Notepad")).unwrap_err().contains("own app"));
        assert!(resolve("https://example.com", &shortcuts, &[], Some("Notepad")).unwrap_err().contains("web"));
    }
}
