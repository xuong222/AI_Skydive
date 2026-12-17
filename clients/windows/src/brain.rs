//! Start the local brain when the window opens and nothing is already listening.
//!
//! An installed copy uses `freefall-brain.py` beside the executable. A checkout
//! uses `.venv\Scripts\freefall.exe`, found by walking up from the executable
//! and from the current directory. A brain that is already listening is left
//! alone and is not stopped when the window quits.

use std::path::{Path, PathBuf};
use std::time::Duration;

use freefall_client_core::transport::loopback_addr;

/// Where the brain executable was found. The port is added when the process starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// `freefall.exe serve` from a project virtualenv. `cwd` is the project root.
    Venv { program: PathBuf, cwd: PathBuf },
    /// Embeddable `python.exe` plus `freefall-brain.py` next to the app.
    Embedded { python: PathBuf, script: PathBuf, cwd: PathBuf },
    /// `freefall-brain.cmd` next to the app, run through `cmd.exe`.
    Cmd { script: PathBuf, cwd: PathBuf },
}

/// Program, arguments, and working directory for `serve` on `port`.
pub fn command_line(found: &Found, port: u16, comspec: &Path) -> (PathBuf, Vec<String>, PathBuf) {
    let serve = vec![
        "serve".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ];
    match found {
        Found::Venv { program, cwd } => (program.clone(), serve, cwd.clone()),
        Found::Embedded { python, script, cwd } => {
            let mut args = vec![script.display().to_string()];
            args.extend(serve);
            (python.clone(), args, cwd.clone())
        }
        Found::Cmd { script, cwd } => {
            let line = format!("\"{}\" serve --host 127.0.0.1 --port {port}", script.display());
            (comspec.to_path_buf(), vec!["/d".into(), "/c".into(), line], cwd.clone())
        }
    }
}

/// Port of a loopback `ws://` brain URL.
pub fn port_of(url: &str) -> Result<u16, String> {
    Ok(loopback_addr(url)?.port())
}

/// True when something accepts TCP connections on `127.0.0.1:port`.
pub fn listening(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn search_dirs(start: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dir = Some(start);
    for _ in 0..6 {
        let Some(current) = dir else { break };
        if !out.iter().any(|have: &PathBuf| have == current) {
            out.push(current.to_path_buf());
        }
        dir = current.parent();
    }
    out
}

/// The brain next to `exe_dir`, or `.venv\Scripts\freefall.exe` above `exe_dir` or `cwd`.
pub fn locate(exe_dir: &Path, cwd: &Path, exists: impl Fn(&Path) -> bool) -> Result<Found, String> {
    let python = exe_dir.join("python").join("python.exe");
    let script = exe_dir.join("freefall-brain.py");
    if exists(&python) && exists(&script) {
        return Ok(Found::Embedded { python, script, cwd: exe_dir.to_path_buf() });
    }
    let cmd = exe_dir.join("freefall-brain.cmd");
    if exists(&cmd) {
        return Ok(Found::Cmd { script: cmd, cwd: exe_dir.to_path_buf() });
    }
    let mut dirs = search_dirs(exe_dir);
    for dir in search_dirs(cwd) {
        if !dirs.iter().any(|have| have == &dir) {
            dirs.push(dir);
        }
    }
    for dir in dirs {
        let program = dir.join(".venv").join("Scripts").join("freefall.exe");
        if exists(&program) {
            return Ok(Found::Venv { program, cwd: dir });
        }
    }
    Err("The brain is not installed next to this app, and this project has no .venv\\Scripts\\freefall.exe".into())
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The brain this window started. Dropping it does not kill the process; call [`OwnedBrain::stop`].
#[cfg(windows)]
pub struct OwnedBrain {
    child: std::process::Child,
}

#[cfg(windows)]
impl OwnedBrain {
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[cfg(windows)]
fn log_file() -> Option<std::fs::File> {
    let dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?.join("Freefall");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::OpenOptions::new().create(true).append(true).open(dir.join("brain.log")).ok()
}

/// User-environment names the window saves and the brain reads. A value
/// already in this process is kept. A missing one is filled from
/// `HKCU\Environment` before the brain starts. The value is never logged.
pub const LAUNCH_KEYS: &[&str] = &[
    "DEEPSEEK_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
];

/// Keys to give the brain. `present` is this process. `saved` is the user
/// environment. An empty saved value is not a key.
pub fn keys_from_saved(present: impl Fn(&str) -> bool, saved: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    LAUNCH_KEYS
        .iter()
        .filter_map(|name| {
            if present(name) {
                return None;
            }
            let value = saved(name).filter(|value| !value.is_empty())?;
            Some((*name, value))
        })
        .collect()
}

#[cfg(windows)]
fn saved_user_env(name: &str) -> Option<String> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            sub: *const u16,
            name: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
    }
    let sub: Vec<u16> = "Environment\0".encode_utf16().collect();
    let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // HKEY_CURRENT_USER, RRF_RT_REG_SZ. The size query may answer 234
    // (ERROR_MORE_DATA) or 0; either one fills `bytes`.
    let mut bytes = 0u32;
    let hkcu = 0x8000_0001u32 as isize;
    let rc = unsafe { RegGetValueW(hkcu, sub.as_ptr(), name_w.as_ptr(), 2, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes) };
    if (rc != 0 && rc != 234) || bytes < 4 {
        return None;
    }
    let mut buf = vec![0u16; bytes as usize / 2 + 1];
    let mut bytes = (buf.len() * 2) as u32;
    if unsafe { RegGetValueW(hkcu, sub.as_ptr(), name_w.as_ptr(), 2, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes) } != 0 {
        return None;
    }
    let end = buf.iter().position(|unit| *unit == 0).unwrap_or(buf.len());
    let value = std::ffi::OsString::from_wide(&buf[..end]).to_string_lossy().into_owned();
    (!value.is_empty()).then_some(value)
}

#[cfg(windows)]
fn load_saved_keys() -> Vec<(&'static str, String)> {
    let found = keys_from_saved(|name| std::env::var_os(name).is_some(), saved_user_env);
    for (name, value) in &found {
        unsafe { std::env::set_var(name, value) };
    }
    found
}

/// Make sure `url` accepts connections.
///
/// A brain that is already up is used as it is (`owned` stays empty). A brain
/// this function starts is stored in `owned` and keeps its stdin open, so
/// `FREEFALL_EXIT_WITH_APP` exits it when that pipe closes.
#[cfg(windows)]
pub fn ensure(url: &str, owned: &mut Option<OwnedBrain>) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let port = port_of(url)?;
    if listening(port) {
        if owned.as_mut().is_some_and(|brain| !brain.alive()) {
            *owned = None;
        }
        return Ok(());
    }
    if let Some(brain) = owned.as_mut()
        && brain.alive()
    {
        return wait_until_listening(port, brain);
    }
    *owned = None;

    let found = locate(&exe_dir(), &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")), |path| path.is_file())?;
    let comspec = std::env::var_os("COMSPEC").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("cmd.exe"));
    let (program, args, cwd) = command_line(&found, port, &comspec);
    let saved_keys = load_saved_keys();
    let mut cmd = Command::new(&program);
    cmd.args(&args).current_dir(&cwd).stdin(Stdio::piped()).env("FREEFALL_EXIT_WITH_APP", "1").env("PYTHONUNBUFFERED", "1");
    for (name, value) in &saved_keys {
        cmd.env(*name, value);
    }
    if matches!(found, Found::Embedded { .. }) {
        cmd.env("PYTHONNOUSERSITE", "1").env("PYTHONPATH", cwd.join("brain"));
    }
    if let Some(log) = log_file() {
        if let Ok(err) = log.try_clone() {
            cmd.stdout(Stdio::from(log)).stderr(Stdio::from(err));
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let child = cmd.creation_flags(CREATE_NO_WINDOW).spawn().map_err(|err| format!("Could not start the brain ({}): {err}", program.display()))?;
    let mut brain = OwnedBrain { child };
    let started = wait_until_listening(port, &mut brain);
    if started.is_err() {
        brain.stop();
    } else {
        *owned = Some(brain);
    }
    started
}

#[cfg(windows)]
fn wait_until_listening(port: u16, brain: &mut OwnedBrain) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    while std::time::Instant::now() < deadline {
        if listening(port) {
            return Ok(());
        }
        if !brain.alive() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("The brain did not start. The log is in %LOCALAPPDATA%\\Freefall\\brain.log (port {port})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"").unwrap();
    }

    #[test]
    fn a_project_venv_above_the_executable_is_the_brain() {
        let root = std::env::temp_dir().join(format!("freefall-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let exe = root.join("target").join("debug");
        let program = root.join(".venv").join("Scripts").join("freefall.exe");
        touch(&program);
        let found = locate(&exe, &exe, |path| path.is_file()).unwrap();
        assert_eq!(found, Found::Venv { program: program.clone(), cwd: root.clone() });
        let (bin, args, cwd) = command_line(&found, 8765, Path::new("cmd.exe"));
        assert_eq!(bin, program);
        assert_eq!(args, vec!["serve", "--host", "127.0.0.1", "--port", "8765"]);
        assert_eq!(cwd, root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installed_copy_uses_the_python_beside_the_app() {
        let root = std::env::temp_dir().join(format!("freefall-brain-py-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let python = root.join("python").join("python.exe");
        let script = root.join("freefall-brain.py");
        touch(&python);
        touch(&script);
        let found = locate(&root, &root, |path| path.is_file()).unwrap();
        let (bin, args, cwd) = command_line(&found, 9000, Path::new("cmd.exe"));
        assert_eq!(bin, python);
        assert_eq!(args[0], script.display().to_string());
        assert_eq!(&args[1..], ["serve", "--host", "127.0.0.1", "--port", "9000"]);
        assert_eq!(cwd, root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cmd_launcher_is_used_when_the_embedded_python_is_absent() {
        let root = std::env::temp_dir().join(format!("freefall-brain-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let script = root.join("freefall-brain.cmd");
        touch(&script);
        let found = locate(&root, &root, |path| path.is_file()).unwrap();
        let (bin, args, _) = command_line(&found, 8765, Path::new("C:\\Windows\\System32\\cmd.exe"));
        assert_eq!(bin, PathBuf::from("C:\\Windows\\System32\\cmd.exe"));
        assert_eq!(args[0], "/d");
        assert_eq!(args[1], "/c");
        assert!(args[2].contains("freefall-brain.cmd"), "{}", args[2]);
        assert!(args[2].contains("serve --host 127.0.0.1 --port 8765"), "{}", args[2]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_saved_key_fills_a_gap_and_does_not_replace_the_process() {
        let saved = |name: &str| match name {
            "DEEPSEEK_API_KEY" => Some("from-the-user-environment".into()),
            "OPENAI_API_KEY" => Some("already".into()),
            "GEMINI_API_KEY" => Some(String::new()),
            "ANTHROPIC_API_KEY" => Some("anthropic".into()),
            _ => None,
        };
        let present = |name: &str| name == "OPENAI_API_KEY";
        let got = keys_from_saved(present, saved);
        assert_eq!(
            got,
            vec![
                ("DEEPSEEK_API_KEY", "from-the-user-environment".into()),
                ("ANTHROPIC_API_KEY", "anthropic".into()),
            ]
        );
    }

    #[test]
    fn missing_brain_is_an_error() {
        let root = std::env::temp_dir().join(format!("freefall-brain-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let err = locate(&root, &root, |path| path.is_file()).unwrap_err();
        assert!(err.contains(".venv"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
