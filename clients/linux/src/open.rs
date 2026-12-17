//! `open "Name"` on Linux: one desktop application or one XDG user directory.
//!
//! An application comes from a `Type=Application` desktop entry. The launch is
//! that entry's `Exec` with field codes removed, started as a process, not
//! through a shell, so the request text is never part of the command. A folder
//! is `xdg-open` of that directory. A Private session does not launch anything:
//! it asks the window manager to raise that session's own app with
//! `_NET_ACTIVE_WINDOW`. None of these move the pointer, and none of them is
//! an XTest event.
//!
//! Names match exactly, ignoring case and a trailing `.exe`, the same rule the
//! rest of the client uses. Two different matches are refused. Nothing with
//! that name is `open_not_found`, which the brain already maps to "no app or
//! folder by that name".
//!
//! [`resolve`] is the whole decision. Tests hand it a fixture catalog, or call
//! [`LinuxApps`] with a fake spawn, and read the command line. The live
//! launcher reads the desktop directories and `user-dirs.dirs` only on Linux.
//! Off Linux it reports that the Linux backends are not built.

use std::path::Path;

use freefall_client_core::backend::{Apps, refuse_open_name, same_app_name};

use crate::atspi::NOT_LINUX;

/// Client error the brain maps to "no app or folder by that name".
pub const OPEN_NOT_FOUND: &str = "open_not_found";

const FOLDER_OPENER: &str = "xdg-open";
const PRIVATE_OTHER: &str = "a private session only brings its own app forward";

/// English names for the XDG user directories, in the same order Windows lists
/// its known folders. The leaf of the real path is added as well, so a
/// localized directory matches too.
const USER_DIRS: [(&str, &str); 6] = [
    ("XDG_DESKTOP_DIR", "Desktop"),
    ("XDG_DOCUMENTS_DIR", "Documents"),
    ("XDG_DOWNLOAD_DIR", "Downloads"),
    ("XDG_PICTURES_DIR", "Pictures"),
    ("XDG_MUSIC_DIR", "Music"),
    ("XDG_VIDEOS_DIR", "Videos"),
];

/// One desktop application that can be launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    /// `Name=`.
    pub name: String,
    /// File stem (`firefox` from `firefox.desktop`). A second name the user can say.
    pub id: String,
    /// `Exec=` after desktop-entry escapes, before field codes are removed.
    pub exec: String,
    /// `Path=`, the working directory. None when the entry does not set one.
    pub cwd: Option<String>,
    /// `Icon=`, used only to expand `%i`.
    pub icon: Option<String>,
    /// Desktop-file path. Two names of this file are one app, and `%k` expands to it.
    pub file: String,
}

/// One existing user directory the user can ask for by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    pub path: String,
}

/// The process to start. `argv[0]` is the program. This is not a shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

/// What a single exact name resolved to, before anything is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    /// Spawn this program. A folder's program is `xdg-open`.
    Launch(Launch),
    /// The Private session's own app. Nothing is spawned.
    Focus,
}

pub(crate) struct ParsedDesktop {
    pub app: DesktopApp,
    pub try_exec: Option<String>,
    pub only_show_in: String,
    pub not_show_in: String,
}

/// One top-level window that can be brought forward.
///
/// `on_screen` is the X11 viewable state. The slice is front-first, the same
/// order as the window list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindow {
    pub id: u32,
    pub on_screen: bool,
    pub process: String,
}

/// Pick the one app or folder named `request`.
///
/// `private_app` limits the session to raising that app. The returned
/// [`Launch`] is the command line a test inspects; nothing is started here.
pub fn resolve(
    request: &str,
    apps: &[DesktopApp],
    folders: &[Folder],
    private_app: Option<&str>,
) -> Result<OpenTarget, String> {
    let request = refuse_open_name(request)?;
    if let Some(app) = private_app {
        if same_app_name(request, app) {
            return Ok(OpenTarget::Focus);
        }
        return Err(PRIVATE_OTHER.into());
    }
    let mut keys = Vec::new();
    let mut hits = Vec::new();
    for app in apps {
        let named = same_app_name(request, &app.name) || (!app.id.is_empty() && same_app_name(request, &app.id));
        if named {
            let key = if app.file.is_empty() { format!("exec:{}:{}", app.name, app.exec) } else { format!("app:{}", app.file) };
            push_hit(&mut keys, &mut hits, key, launch_app(app));
        }
    }
    for folder in folders {
        if same_app_name(request, &folder.name) {
            let launch = Launch { argv: vec![FOLDER_OPENER.to_string(), folder.path.clone()], cwd: None };
            push_hit(&mut keys, &mut hits, format!("dir:{}", folder.path), Ok(launch));
        }
    }
    match hits.len() {
        0 => Err(OPEN_NOT_FOUND.into()),
        1 => hits.pop().unwrap().map(OpenTarget::Launch),
        _ => Err(format!("more than one app or folder is named {request:?}")),
    }
}

fn push_hit(keys: &mut Vec<String>, hits: &mut Vec<Result<Launch, String>>, key: String, launch: Result<Launch, String>) {
    if keys.iter().any(|have| have == &key) {
        return;
    }
    keys.push(key);
    hits.push(launch);
}

fn launch_app(app: &DesktopApp) -> Result<Launch, String> {
    let name = if app.name.is_empty() { app.id.as_str() } else { app.name.as_str() };
    if name.is_empty() {
        return Err("could not open".into());
    }
    if app.exec.trim().is_empty() {
        return Err(format!("could not open {name}"));
    }
    let argv = exec_argv(app.exec.trim(), name, app.icon.as_deref(), &app.file).map_err(|err| format!("could not open {name}: {err}"))?;
    if argv.is_empty() {
        return Err(format!("could not open {name}"));
    }
    Ok(Launch { argv, cwd: app.cwd.clone() })
}

/// `Exec` as an argument vector with no files and no URLs to substitute.
///
/// Field codes that would insert a file or URL are removed. `%i` becomes
/// `--icon` and the icon name. `%c` is the application name. `%k` is the
/// desktop-file path. `%%` is a literal percent. The string has already had
/// desktop-entry escapes (`\s`, `\n`, `\t`, `\r`, `\\`) applied.
fn exec_argv(exec: &str, name: &str, icon: Option<&str>, desktop_file: &str) -> Result<Vec<String>, String> {
    let mut argv = Vec::new();
    for arg in split_exec(exec)? {
        argv.extend(expand_field(&arg, name, icon, desktop_file));
    }
    Ok(argv)
}

fn split_exec(exec: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut buf = String::new();
    let mut chars = exec.chars().peekable();
    let mut quoted = false;
    let mut started = false;
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                quoted = false;
                continue;
            }
            if c == '\\' {
                match chars.next() {
                    Some(escaped @ ('"' | '`' | '$' | '\\')) => buf.push(escaped),
                    Some(other) => {
                        buf.push('\\');
                        buf.push(other);
                    }
                    None => return Err("desktop entry has an unfinished Exec quote".into()),
                }
                continue;
            }
            buf.push(c);
            continue;
        }
        if c == '"' {
            quoted = true;
            started = true;
            continue;
        }
        if c == ' ' || c == '\t' || c == '\n' || c == '\r' {
            if started {
                args.push(std::mem::take(&mut buf));
                started = false;
            }
            continue;
        }
        started = true;
        buf.push(c);
    }
    if quoted {
        return Err("desktop entry has an unfinished Exec quote".into());
    }
    if started {
        args.push(buf);
    }
    Ok(args)
}

fn expand_field(arg: &str, name: &str, icon: Option<&str>, desktop_file: &str) -> Vec<String> {
    if arg == "%i" {
        return match icon {
            Some(icon) if !icon.is_empty() => vec!["--icon".to_string(), icon.to_string()],
            _ => Vec::new(),
        };
    }
    if let Some(code) = single_code(arg) {
        return match code {
            'c' => vec![name.to_string()],
            'k' => vec![desktop_file.to_string()],
            '%' => vec!["%".to_string()],
            'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm' => Vec::new(),
            _ => vec![arg.to_string()],
        };
    }
    let chars: Vec<char> = arg.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() {
            match chars[i + 1] {
                '%' => out.push('%'),
                'c' => out.push_str(name),
                'k' => out.push_str(desktop_file),
                'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm' | 'i' => {}
                other => {
                    out.push('%');
                    out.push(other);
                }
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    if out.is_empty() { Vec::new() } else { vec![out] }
}

fn single_code(arg: &str) -> Option<char> {
    let mut chars = arg.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some('%'), Some(code), None) => Some(code),
        _ => None,
    }
}

/// The front-most window of `name`. An on-screen window wins over a minimized
/// one. `windows` is front-first.
pub fn choose_raise<'a>(windows: &'a [AppWindow], name: &str) -> Option<&'a AppWindow> {
    let same = |window: &&AppWindow| same_app_name(name, &window.process);
    windows.iter().find(|window| window.on_screen && same(window)).or_else(|| windows.iter().find(same))
}

/// A desktop file, or `None` when it is not an application the menu would show.
///
/// `Hidden` and `NoDisplay` are skipped. A desktop action's `Exec` is not the
/// application's command. `OnlyShowIn` is not applied here; the loader checks
/// it against the current desktop.
pub(crate) fn parse_desktop(text: &str, file: &str) -> Option<ParsedDesktop> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut group = String::new();
    let mut kind = String::new();
    let mut name = String::new();
    let mut exec = String::new();
    let mut icon = None;
    let mut cwd = None;
    let mut hidden = false;
    let mut no_display = false;
    let mut try_exec = None;
    let mut only_show_in = String::new();
    let mut not_show_in = String::new();
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            group = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if group != "Desktop Entry" {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        let value = unescape_value(value.trim());
        match key {
            "Type" => kind = value,
            "Name" => name = value,
            "Exec" => exec = value,
            "Icon" => icon = non_empty(value),
            "Path" => cwd = non_empty(value),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "TryExec" => try_exec = non_empty(value),
            "OnlyShowIn" => only_show_in = value,
            "NotShowIn" => not_show_in = value,
            _ => {}
        }
    }
    if hidden || no_display || kind != "Application" || exec.trim().is_empty() {
        return None;
    }
    Some(ParsedDesktop {
        app: DesktopApp { name, id: file_stem(file), exec, cwd, icon, file: file.to_string() },
        try_exec,
        only_show_in,
        not_show_in,
    })
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

fn file_stem(file: &str) -> String {
    let tail = file.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(file);
    tail.strip_suffix(".desktop").unwrap_or(tail).to_string()
}

fn unescape_value(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Desktop-file id relative to an `applications` directory: `/` becomes `-`.
pub fn desktop_id(root: &str, file: &str) -> Option<String> {
    let root = root.trim_end_matches(['/', '\\']);
    let rest = file.strip_prefix(root)?;
    let rest = rest.trim_start_matches(['/', '\\']);
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split(['/', '\\']).filter(|part| !part.is_empty() && *part != ".").collect();
    if parts.is_empty() { None } else { Some(parts.join("-")) }
}

/// `OnlyShowIn` / `NotShowIn` against `XDG_CURRENT_DESKTOP`.
///
/// An empty current desktop shows every entry. Hiding apps then would be a guess.
pub fn shown_on_desktop(only_show_in: &str, not_show_in: &str, current: &str) -> bool {
    let current = desktop_tokens(current);
    if current.is_empty() {
        return true;
    }
    let only = desktop_tokens(only_show_in);
    if !only.is_empty() && !only.iter().any(|item| current.contains(item)) {
        return false;
    }
    !desktop_tokens(not_show_in).iter().any(|item| current.contains(item))
}

fn desktop_tokens(list: &str) -> Vec<String> {
    list.split([';', ':']).map(|item| item.trim().to_ascii_lowercase()).filter(|item| !item.is_empty()).collect()
}

/// Folders named in `user-dirs.dirs`. `$HOME` and `${HOME}` are expanded.
/// The English name and, when it differs, the directory's own leaf are both names.
pub fn parse_user_dirs(text: &str, home: &str) -> Vec<Folder> {
    read_user_dirs(text, home).0
}

/// One `user-dirs.dirs`. `keys` are the entries that had a usable path.
/// A line that does not parse is not a key, so the caller treats it as missing.
fn read_user_dirs(text: &str, home: &str) -> (Vec<Folder>, Vec<&'static str>) {
    let mut found = Vec::new();
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let Some((dir_key, name)) = USER_DIRS.iter().find(|(dir_key, _)| *dir_key == key.trim()) else { continue };
        let Some(path) = expand_home(value, home) else { continue };
        found.push((*name, path, *dir_key));
    }
    let mut out = Vec::new();
    let mut keys = Vec::new();
    for (name, path, key) in &found {
        keys.push(*key);
        push_folder(&mut out, name, path);
        if let Some(leaf) = Path::new(path).file_name().and_then(|leaf| leaf.to_str()) {
            push_folder(&mut out, leaf, path);
        }
    }
    (out, keys)
}

/// `text` wins for the keys it sets. A missing key uses `$HOME/<English name>`.
///
/// The leaf of another directory is only an extra name for that path. It does
/// not satisfy a different key: `Videos=/data/Music` still leaves `Music` as
/// `$HOME/Music`. Those are two directories, so the name is refused.
pub fn user_folders(text: Option<&str>, home: &str) -> Vec<Folder> {
    let (mut out, keys) = match text {
        Some(text) => read_user_dirs(text, home),
        None => (Vec::new(), Vec::new()),
    };
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return out;
    }
    for (key, name) in USER_DIRS {
        if keys.iter().any(|set| *set == key) {
            continue;
        }
        push_folder(&mut out, name, &format!("{home}/{name}"));
    }
    out
}

fn push_folder(folders: &mut Vec<Folder>, name: &str, path: &str) {
    if name.is_empty() || path.is_empty() {
        return;
    }
    if folders.iter().any(|have| have.path == path && same_app_name(&have.name, name)) {
        return;
    }
    folders.push(Folder { name: name.to_string(), path: path.to_string() });
}

fn expand_home(value: &str, home: &str) -> Option<String> {
    let value = unquote(value.trim());
    if value.is_empty() {
        return None;
    }
    let home = home.trim_end_matches('/');
    if home.is_empty() && (value.contains("$HOME") || value.contains("${HOME}")) {
        return None;
    }
    let expanded = value.replace("${HOME}", home).replace("$HOME", home);
    let expanded = expanded.trim_end_matches('/');
    if expanded.is_empty() || expanded.contains('$') { None } else { Some(expanded.to_string()) }
}

fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let (first, last) = (bytes[0], bytes[bytes.len() - 1]);
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].trim();
        }
    }
    value
}

/// Desktop and folder launcher.
///
/// [`LinuxApps::live`] is what an X11 session installs. It refuses off Linux
/// before it reads a catalog or starts a process. Tests build one with a
/// fixture catalog and a spawn that records the command line.
pub struct LinuxApps {
    load: Box<dyn FnMut() -> (Vec<DesktopApp>, Vec<Folder>)>,
    spawn: Box<dyn FnMut(&Launch) -> Result<(), String>>,
    raise: Box<dyn FnMut(&str) -> Result<(), String>>,
    /// Production launcher. Off Linux this returns [`NOT_LINUX`] and does not spawn.
    live: bool,
}

impl LinuxApps {
    pub fn live() -> Self {
        LinuxApps {
            load: Box::new(host::load_catalog),
            spawn: Box::new(host::spawn_launch),
            raise: Box::new(host::raise_app),
            live: true,
        }
    }

    #[cfg(test)]
    fn fixture(
        apps: Vec<DesktopApp>,
        folders: Vec<Folder>,
        spawn: impl FnMut(&Launch) -> Result<(), String> + 'static,
        raise: impl FnMut(&str) -> Result<(), String> + 'static,
    ) -> Self {
        LinuxApps {
            load: Box::new(move || (apps.clone(), folders.clone())),
            spawn: Box::new(spawn),
            raise: Box::new(raise),
            live: false,
        }
    }
}

impl Apps for LinuxApps {
    fn open(&mut self, name: &str, private_app: Option<&str>) -> Result<&'static str, String> {
        if self.live && !cfg!(target_os = "linux") {
            return Err(NOT_LINUX.into());
        }
        let (apps, folders) = (self.load)();
        match resolve(name, &apps, &folders, private_app)? {
            OpenTarget::Focus => {
                (self.raise)(private_app.unwrap_or(name))?;
                Ok("focus")
            }
            OpenTarget::Launch(launch) => {
                (self.spawn)(&launch)?;
                Ok("shell")
            }
        }
    }
}

/// Process start and the X11 raise. Compiled on every OS so the calls
/// typecheck without a display. [`LinuxApps::live`] is the only caller, and
/// off Linux it returns before these run. [`host::spawn_launch`] and
/// [`host::raise_app`] also refuse off Linux, so a direct call does not start
/// a process or report a successful raise.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod host {
    use super::{shown_on_desktop, user_folders, DesktopApp, Folder, Launch, ParsedDesktop, NOT_LINUX};

    pub(super) fn load_catalog() -> (Vec<DesktopApp>, Vec<Folder>) {
        #[cfg(not(target_os = "linux"))]
        {
            return (Vec::new(), Vec::new());
        }
        #[cfg(target_os = "linux")]
        {
            (load_apps(), load_folders())
        }
    }

    pub(super) fn spawn_launch(launch: &Launch) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = launch;
            return Err(NOT_LINUX.into());
        }
        #[cfg(target_os = "linux")]
        {
            spawn_process(launch)
        }
    }

    pub(super) fn raise_app(name: &str) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(NOT_LINUX.into());
        }
        #[cfg(target_os = "linux")]
        {
            raise_on_x11(name)
        }
    }

    fn load_apps() -> Vec<DesktopApp> {
        let current = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for root in application_dirs() {
            collect_desktops(&root, &root, &current, &mut seen, &mut out);
        }
        out
    }

    fn application_dirs() -> Vec<std::path::PathBuf> {
        let home = std::env::var("HOME").unwrap_or_default();
        let data_home = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
        let data_dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
        let mut dirs = vec![std::path::PathBuf::from(&data_home).join("applications")];
        for dir in std::env::split_paths(&data_dirs) {
            if !dir.as_os_str().is_empty() {
                dirs.push(dir.join("applications"));
            }
        }
        dirs
    }

    fn collect_desktops(
        root: &std::path::Path,
        dir: &std::path::Path,
        current: &str,
        seen: &mut std::collections::HashSet<String>,
        out: &mut Vec<DesktopApp>,
    ) {
        let Ok(read) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = read.flatten().collect();
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                collect_desktops(root, &path, current, seen, out);
                continue;
            }
            // A symlink to a directory would cycle. A symlink to a desktop file is that file.
            if kind.is_symlink() && path.is_dir() {
                continue;
            }
            let is_desktop = path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext == "desktop");
            if !is_desktop {
                continue;
            }
            let root_text = root.to_string_lossy();
            let file_text = path.to_string_lossy();
            let Some(id) = super::desktop_id(&root_text, &file_text) else { continue };
            // The first directory in the XDG data path owns this id. A later
            // copy, including one that would have been visible, does not replace it.
            if !seen.insert(id) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let Some(parsed) = super::parse_desktop(&text, &file_text) else { continue };
            if !keep_parsed(&parsed, current) {
                continue;
            }
            out.push(parsed.app);
        }
    }

    fn keep_parsed(parsed: &ParsedDesktop, current: &str) -> bool {
        if !shown_on_desktop(&parsed.only_show_in, &parsed.not_show_in, current) {
            return false;
        }
        parsed.try_exec.as_deref().is_none_or(|bin| command_exists(bin))
    }

    fn command_exists(try_exec: &str) -> bool {
        let path = std::path::Path::new(try_exec);
        if try_exec.contains('/') || try_exec.contains('\\') {
            return is_exec_file(path);
        }
        let Ok(path_env) = std::env::var("PATH") else { return false };
        std::env::split_paths(&path_env).any(|dir| is_exec_file(&dir.join(try_exec)))
    }

    fn is_exec_file(path: &std::path::Path) -> bool {
        if !path.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            return path.metadata().map(|meta| meta.permissions().mode() & 0o111 != 0).unwrap_or(false);
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    fn load_folders() -> Vec<Folder> {
        let home = std::env::var("HOME").unwrap_or_default();
        let config = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
        let text = std::fs::read_to_string(std::path::Path::new(&config).join("user-dirs.dirs")).ok();
        user_folders(text.as_deref(), &home).into_iter().filter(|folder| std::path::Path::new(&folder.path).is_dir()).collect()
    }

    fn spawn_process(launch: &Launch) -> Result<(), String> {
        use std::process::{Command, Stdio};
        let Some(program) = launch.argv.first().map(String::as_str).filter(|program| !program.is_empty()) else {
            return Err("could not open".into());
        };
        let mut cmd = Command::new(program);
        cmd.args(launch.argv.iter().skip(1));
        if let Some(dir) = launch.cwd.as_deref().filter(|dir| !dir.is_empty()) {
            cmd.current_dir(dir);
        }
        // The app is not a child of the client's foreground group, and its
        // output is not a pipe the client reads. The pointer is not moved.
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|err| format!("could not open {program}: {err}"))?;
        // Reap the child when it exits. The app itself keeps running.
        let _ = std::thread::Builder::new().name("freefall-open".into()).spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    fn raise_on_x11(name: &str) -> Result<(), String> {
        use x11rb::connection::Connection;
        use x11rb::errors::ReplyError;
        use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, MapState};
        use x11rb::protocol::ErrorKind;
        use x11rb::rust_connection::RustConnection;
        use x11rb::x11_utils::X11Error;

        use crate::proc::process_name;
        use crate::x11_windows::{choose_client_list, pid_from_words, property_words, ByteOrder};

        use super::{choose_raise, AppWindow};

        fn xerr(err: impl std::fmt::Display) -> String {
            format!("x11: {err}")
        }

        fn gone(err: &X11Error) -> bool {
            matches!(err.error_kind, ErrorKind::Window | ErrorKind::Drawable)
        }

        fn host_order() -> ByteOrder {
            if cfg!(target_endian = "little") { ByteOrder::Little } else { ByteOrder::Big }
        }

        fn intern(conn: &RustConnection, atom: &[u8]) -> Result<u32, String> {
            Ok(conn.intern_atom(true, atom).map_err(xerr)?.reply().map_err(xerr)?.atom)
        }

        /// `None` when the property is not set. An empty vec is a set, empty list.
        fn cardinals(conn: &RustConnection, window: u32, property: u32, longs: u32) -> Result<Option<Vec<u32>>, String> {
            if property == 0 {
                return Ok(None);
            }
            let reply = match conn.get_property(false, window, property, AtomEnum::ANY, 0, longs).map_err(xerr)?.reply() {
                Ok(reply) => reply,
                Err(ReplyError::X11Error(err)) if gone(&err) => return Err("x11: the root window disappeared".into()),
                Err(err) => return Err(xerr(err)),
            };
            if reply.type_ == 0 || reply.format != 32 {
                return Ok(None);
            }
            Ok(Some(property_words(&reply.value, reply.format, host_order()).unwrap_or_default()))
        }

        fn window_pid(conn: &RustConnection, window: u32, pid_atom: u32) -> Result<Option<u32>, String> {
            if pid_atom == 0 {
                return Ok(None);
            }
            let reply = match conn.get_property(false, window, pid_atom, AtomEnum::ANY, 0, 4).map_err(xerr)?.reply() {
                Ok(reply) => reply,
                Err(ReplyError::X11Error(err)) if gone(&err) => return Ok(None),
                Err(err) => return Err(xerr(err)),
            };
            if reply.type_ == 0 || reply.format != 32 {
                return Ok(None);
            }
            let words = property_words(&reply.value, reply.format, host_order()).unwrap_or_default();
            Ok(pid_from_words(&words))
        }

        fn viewable(conn: &RustConnection, window: u32) -> Result<Option<bool>, String> {
            match conn.get_window_attributes(window).map_err(xerr)?.reply() {
                Ok(attrs) => Ok(Some(attrs.map_state == MapState::VIEWABLE)),
                Err(ReplyError::X11Error(err)) if gone(&err) => Ok(None),
                Err(err) => Err(xerr(err)),
            }
        }

        let (conn, screen) = RustConnection::connect(None).map_err(xerr)?;
        let root = conn.setup().roots.get(screen).ok_or("x11: no screen")?.root;
        let stacking_atom = intern(&conn, b"_NET_CLIENT_LIST_STACKING")?;
        let list_atom = intern(&conn, b"_NET_CLIENT_LIST")?;
        let pid_atom = intern(&conn, b"_NET_WM_PID")?;
        let active = intern(&conn, b"_NET_ACTIVE_WINDOW")?;
        if active == 0 {
            return Err("could not bring the app forward".into());
        }
        let stacking = cardinals(&conn, root, stacking_atom, 100_000)?;
        let mapping = if stacking.is_some() { None } else { cardinals(&conn, root, list_atom, 100_000)? };
        let Some(ids) = choose_client_list(stacking.as_deref(), mapping.as_deref()) else {
            return Err("x11: no EWMH window list (_NET_CLIENT_LIST)".into());
        };
        let mut windows = Vec::new();
        for id in ids {
            let Some(pid) = window_pid(&conn, id, pid_atom)? else { continue };
            let Some(process) = process_name(pid).filter(|process| !process.is_empty()) else { continue };
            let Some(on_screen) = viewable(&conn, id)? else { continue };
            windows.push(AppWindow { id, on_screen, process });
        }
        let Some(window) = choose_raise(&windows, name) else {
            return Err("that app has no window to bring forward".into());
        };
        // Source 1 is an application. Timestamp 0 is CurrentTime. This message
        // raises the window. It is not a pointer warp and it is not XTest.
        let event = ClientMessageEvent::new(32, window.id, active, [1u32, 0, 0, 0, 0]);
        conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, event)
            .map_err(xerr)?
            .check()
            .map_err(xerr)?;
        conn.flush().map_err(xerr)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use freefall_client_core::backend::Apps;

    use super::*;

    fn desktop(name: &str, id: &str, exec: &str, file: &str) -> DesktopApp {
        DesktopApp { name: name.into(), id: id.into(), exec: exec.into(), cwd: None, icon: None, file: file.into() }
    }

    fn firefox() -> DesktopApp {
        desktop("Firefox", "firefox", "firefox %u", "/usr/share/applications/firefox.desktop")
    }

    fn downloads() -> Folder {
        Folder { name: "Downloads".into(), path: "/home/me/Downloads".into() }
    }

    #[test]
    fn a_known_name_builds_the_launch_and_an_unknown_name_is_not_found() {
        // The spawn records the command line. It does not start a process.
        let launched = Rc::new(RefCell::new(Vec::new()));
        let record = launched.clone();
        let mut apps = LinuxApps::fixture(
            vec![firefox()],
            vec![downloads()],
            move |launch| {
                record.borrow_mut().push(launch.clone());
                Ok(())
            },
            |_| -> Result<(), String> { panic!("a launch does not raise a window") },
        );
        assert_eq!(apps.open("Firefox", None).unwrap(), "shell");
        assert_eq!(apps.open("downloads", None).unwrap(), "shell");
        assert_eq!(apps.open("no-such-app", None).unwrap_err(), OPEN_NOT_FOUND);
        let got = launched.borrow();
        assert_eq!(got.len(), 2, "the missing name must not spawn");
        assert_eq!(got[0].argv, vec!["firefox".to_string()]);
        assert_eq!(got[0].cwd, None);
        assert_eq!(got[1].argv, vec!["xdg-open".to_string(), "/home/me/Downloads".to_string()]);
        assert_ne!(got[0].argv[0], "sh");
    }

    #[test]
    fn a_session_without_a_display_is_not_built() {
        assert_eq!(crate::not_built(crate::display::DisplayServer::Wayland), None);
        assert_eq!(crate::not_built(crate::display::DisplayServer::None), Some("no graphical session; run with --fake"));
        assert_eq!(crate::not_built(crate::display::DisplayServer::X11), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn live_open_does_not_launch_off_linux() {
        let mut apps = LinuxApps::live();
        assert_eq!(apps.open("firefox", None).unwrap_err(), NOT_LINUX);
        assert_eq!(apps.open("Downloads", Some("firefox")).unwrap_err(), NOT_LINUX);
    }

    #[test]
    fn a_private_session_focuses_its_own_app_and_launches_nothing_else() {
        let launched = Rc::new(RefCell::new(0u32));
        let raised = Rc::new(RefCell::new(None));
        let count = launched.clone();
        let focus = raised.clone();
        let notes = desktop("Notes", "notes", "notes", "/usr/share/applications/notes.desktop");
        let mut apps = LinuxApps::fixture(
            vec![firefox(), notes],
            vec![downloads()],
            move |_| {
                *count.borrow_mut() += 1;
                Ok(())
            },
            move |name| {
                *focus.borrow_mut() = Some(name.to_string());
                Ok(())
            },
        );
        assert_eq!(apps.open("firefox.exe", Some("Firefox")).unwrap(), "focus");
        assert_eq!(raised.borrow().as_deref(), Some("Firefox"));
        assert_eq!(*launched.borrow(), 0);
        assert!(apps.open("Notes", Some("Firefox")).unwrap_err().contains("own app"));
        assert!(apps.open("Downloads", Some("Firefox")).unwrap_err().contains("own app"));
        assert!(apps.open("https://example.com", Some("Firefox")).unwrap_err().contains("web"));
        assert_eq!(*launched.borrow(), 0);
    }

    #[test]
    fn two_matches_are_refused_and_a_broken_exec_is_not_a_launch() {
        let notes = desktop("Notes", "notes", "notes", "/usr/share/applications/notes.desktop");
        let other = desktop("Notes", "notes2", "notes2", "/usr/share/applications/notes2.desktop");
        assert!(resolve("Notes", &[notes, other], &[], None).unwrap_err().contains("more than one"));
        let app = desktop("Downloads", "downloads", "downloads", "/usr/share/applications/downloads.desktop");
        assert!(resolve("Downloads", &[app], &[downloads()], None).unwrap_err().contains("more than one"));
        let broken = desktop("Broken", "broken", "\"unterminated", "/usr/share/applications/broken.desktop");
        assert!(resolve("Broken", &[broken], &[], None).unwrap_err().contains("quote"));
        assert_eq!(resolve("  ", &[], &[], None).unwrap_err(), "open needs a name");
        assert!(resolve("https://example.com", &[firefox()], &[], None).unwrap_err().contains("web"));
    }

    #[test]
    fn a_desktop_file_and_a_user_directory_become_launches() {
        let text = "\
[Desktop Entry]
Type=Application
Name=My\\sApp
Exec=\"/usr/bin/my app\" %i %c %U
Icon=my-app
Path=/usr/lib/my-app
TryExec=my-app
OnlyShowIn=GNOME;

[Desktop Action NewWindow]
Exec=my-app --new-window
";
        let parsed = parse_desktop(text, "/usr/share/applications/my-app.desktop").unwrap();
        assert_eq!(parsed.app.name, "My App");
        assert_eq!(parsed.app.id, "my-app");
        assert_eq!(parsed.app.exec, "\"/usr/bin/my app\" %i %c %U");
        assert_eq!(parsed.app.cwd.as_deref(), Some("/usr/lib/my-app"));
        assert_eq!(parsed.try_exec.as_deref(), Some("my-app"));
        assert_eq!(parsed.only_show_in, "GNOME;");
        assert!(shown_on_desktop(&parsed.only_show_in, "", "ubuntu:GNOME"));
        assert!(!shown_on_desktop(&parsed.only_show_in, "", "KDE"));
        assert!(!shown_on_desktop("", "GNOME", "ubuntu:GNOME"));
        assert!(shown_on_desktop("GNOME;", "", ""));
        let OpenTarget::Launch(launch) = resolve("my app", &[parsed.app], &[], None).unwrap() else {
            panic!("expected a launch");
        };
        assert_eq!(
            launch.argv,
            vec!["/usr/bin/my app".to_string(), "--icon".to_string(), "my-app".to_string(), "My App".to_string()]
        );
        assert_eq!(launch.cwd.as_deref(), Some("/usr/lib/my-app"));

        let hidden = "[Desktop Entry]\nType=Application\nName=Secret\nExec=secret\nNoDisplay=true\n";
        assert!(parse_desktop(hidden, "/secret.desktop").is_none());
        let link = "[Desktop Entry]\nType=Link\nName=Site\nURL=https://example.com\n";
        assert!(parse_desktop(link, "/site.desktop").is_none());

        let dirs = "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\n";
        let folders = parse_user_dirs(dirs, "/home/me");
        assert!(folders.iter().any(|folder| folder.name == "Downloads" && folder.path == "/home/me/Téléchargements"));
        assert!(folders.iter().any(|folder| folder.name == "Téléchargements" && folder.path == "/home/me/Téléchargements"));
        assert_eq!(folders.iter().filter(|folder| folder.path == "/home/me/Desktop").count(), 1);
        let filled = user_folders(Some(dirs), "/home/me");
        assert!(filled.iter().any(|folder| folder.name == "Documents" && folder.path == "/home/me/Documents"));
        let OpenTarget::Launch(folder_launch) = resolve("Downloads", &[], &folders, None).unwrap() else {
            panic!("expected a folder launch");
        };
        assert_eq!(folder_launch.argv, vec!["xdg-open".to_string(), "/home/me/Téléchargements".to_string()]);
        assert!(!filled.iter().any(|folder| folder.path == "/home/me/Downloads"));

        assert_eq!(desktop_id("/usr/share/applications", "/usr/share/applications/firefox.desktop").as_deref(), Some("firefox.desktop"));
        assert_eq!(
            desktop_id("/usr/share/applications", "/usr/share/applications/kde/kwrite.desktop").as_deref(),
            Some("kde-kwrite.desktop")
        );
    }

    #[test]
    fn a_leaf_name_does_not_hide_a_missing_user_dir() {
        // Videos lives at /data/Music, and the Music key is absent, so ~/Music
        // is still a folder. The spawn records the command line.
        let folders = user_folders(Some("XDG_VIDEOS_DIR=\"/data/Music\"\n"), "/home/me");
        assert!(folders.iter().any(|folder| folder.name == "Music" && folder.path == "/data/Music"));
        assert!(folders.iter().any(|folder| folder.name == "Music" && folder.path == "/home/me/Music"));
        let launched = Rc::new(RefCell::new(Vec::new()));
        let record = launched.clone();
        let mut apps = LinuxApps::fixture(
            vec![],
            folders,
            move |launch| {
                record.borrow_mut().push(launch.clone());
                Ok(())
            },
            |_| panic!("a folder launch does not raise a window"),
        );
        assert!(apps.open("Music", None).unwrap_err().contains("more than one"));
        assert_eq!(apps.open("Videos", None).unwrap(), "shell");
        let got = launched.borrow();
        assert_eq!(got.len(), 1, "two Music directories must not spawn");
        assert_eq!(got[0].argv, vec!["xdg-open".to_string(), "/data/Music".to_string()]);
        assert_ne!(got[0].argv[0], "sh");
    }

    #[test]
    fn the_front_on_screen_window_is_the_one_brought_forward() {
        let windows = [
            AppWindow { id: 1, on_screen: false, process: "firefox".into() },
            AppWindow { id: 2, on_screen: true, process: "firefox".into() },
            AppWindow { id: 3, on_screen: true, process: "other".into() },
            AppWindow { id: 4, on_screen: true, process: "firefox".into() },
        ];
        assert_eq!(choose_raise(&windows, "Firefox").unwrap().id, 2);
        let minimized = [AppWindow { id: 9, on_screen: false, process: "firefox".into() }];
        assert_eq!(choose_raise(&minimized, "firefox").unwrap().id, 9);
        assert!(choose_raise(&windows, "missing").is_none());
    }
}
