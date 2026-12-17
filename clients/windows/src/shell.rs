//! The Windows window is the macOS menu-bar popover: ask, hold Right Ctrl to
//! talk, Live, and Dry-run, Background, Drive, Guide. A tray
//! icon, a disclosure before the first frame, a confirmation bar, a companion
//! mark, and Guide ink. Drive is allowed from the window or the tray, so the
//! command-line `--yes-drive` switch is not required here.
//! Private, from the tray or `--private NAME`, binds one app and captures
//! only that app. Whole screen keeps the full display. `say` is spoken with
//! SAPI. Brain voice (PCM16, 24 kHz) plays on the default output device. The
//! Talk button sends the microphone only while it is held, and letting go
//! ends the utterance. Right Ctrl is the same gesture from any app, including
//! while this window is in the background: that keyboard hook swallows the
//! key. Drive's input hook stays installed only in Drive mode. Live, from the
//! tray, sends `live.start` and `live.stop`.
//! While the brain reports Live on, that same microphone is streamed and the
//! utterance is not ended. Transcripts are shown on the window. `task.updated`
//! fills the task list: each row is that task's title and state, with notes
//! hanging under an active row. A finished row keeps the latest note beside
//! the title, and a later
//! update replaces the row with the same id. Safety blocks from the session
//! log are listed under the tasks, each line `blocked: …`. Clock rows are
//! shown under the mode note, up to the three latest: one row per command, and a later
//! report for the same command replaces that row. A barge-in or Live ending stops
//! agent audio. Esc twice stops speech and the session. The
//! pointer, held keys, and frontmost app are sent when they change. In Private
//! mode the frontmost name is the bound app only while it is foreground.
//! Nothing listening on the brain URL starts the local brain; quitting the
//! window stops only that brain.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::protocol::{DEFAULT_BRAIN_URL, InkDraw, Mode};
#[cfg(any(windows, test))]
use freefall_client_core::backend::Capture;
#[cfg(any(windows, test))]
use freefall_client_core::privacy::{CaptureScope, TargetBinding};
#[cfg(any(windows, test))]
use freefall_client_core::safety::ConfirmPolicy;
#[cfg(any(windows, test))]
use freefall_client_core::session::{Client, ClientConfig, UiNote};
#[cfg(any(windows, test))]
use freefall_client_core::transport::Transport;

/// What to do with a confirmation that is still on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmStep {
    /// The bar is still up. Keep pumping, sending audio, and capturing.
    Wait,
    /// The user answered, the bar is gone, or the countdown ended.
    Reply(bool),
}

/// `reply` is the window's answer: `Some(Ok(approved))` when the user chose,
/// `Some(Err(()))` when the bar is gone, `None` while it is still up.
/// A countdown that has ended, or a bar that closed, is a refusal.
fn confirm_step(reply: Option<Result<bool, ()>>, now: Instant, deadline: Instant) -> ConfirmStep {
    match reply {
        Some(Ok(approved)) => ConfirmStep::Reply(approved),
        Some(Err(())) => ConfirmStep::Reply(false),
        None if now >= deadline => ConfirmStep::Reply(false),
        None => ConfirmStep::Wait,
    }
}

/// Seconds shown on the bar, and the moment that countdown ends.
/// Below one second, non-finite, or too large to be a deadline: one second.
fn confirm_wait(now: Instant, countdown_s: f64) -> (f64, Instant) {
    let seconds = if countdown_s.is_finite() { countdown_s.max(1.0) } else { 1.0 };
    if let Some(deadline) = Duration::try_from_secs_f64(seconds).ok().and_then(|dur| now.checked_add(dur)) {
        return (seconds, deadline);
    }
    let deadline = now.checked_add(Duration::from_secs(1)).unwrap_or(now);
    (1.0, deadline)
}

#[cfg(any(windows, test))]
#[derive(Debug)]
struct AppArgs {
    brain: String,
    /// App to bind. None is the whole screen.
    private: Option<String>,
}

#[cfg(any(windows, test))]
const APP_USAGE: &str = "usage: freefall-windows app [--brain URL] [--private NAME]";

/// `--brain` and `--private` for the window. No private name is full screen.
#[cfg(any(windows, test))]
fn app_args(args: &[String]) -> Result<AppArgs, String> {
    let mut brain = DEFAULT_BRAIN_URL.to_string();
    let mut private = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--brain" => brain = it.next().cloned().ok_or_else(|| "--brain needs a url".to_string())?,
            "--private" => private = Some(it.next().cloned().ok_or_else(|| "--private needs an app name".to_string())?),
            "--help" | "-h" => return Err(APP_USAGE.to_string()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(AppArgs { brain, private })
}

/// The app a background request names, when it names one we can bind.
/// `记事本`, `notepad` and `notepad.exe` are Notepad. Anything else is left
/// to the frontmost normal app.
#[cfg(any(windows, test))]
pub fn named_background_app(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if text.contains("记事本") || lower.contains("notepad") {
        Some("notepad")
    } else {
        None
    }
}

/// The front window that is a normal app. Shell and this process are skipped.
/// `windows` is front-first, `(pid, exe file name)`.
#[cfg(any(windows, test))]
pub fn frontmost_normal_app<'a>(windows: &'a [(u32, &'a str)], self_pid: u32) -> Option<&'a str> {
    const SKIP: &[&str] = &[
        "explorer.exe",
        "applicationframehost.exe",
        "searchhost.exe",
        "shellexperiencehost.exe",
        "startmenuexperiencehost.exe",
        "textinputhost.exe",
        "dwm.exe",
        "sihost.exe",
        "freefall-windows.exe",
        "freefall.exe",
    ];
    windows
        .iter()
        .find(|(pid, exe)| *pid != 0 && *pid != self_pid && !SKIP.iter().any(|name| exe.eq_ignore_ascii_case(name)))
        .map(|(_, exe)| *exe)
}

/// The running app a background request should bind, or None when nothing
/// on screen matches. `on_screen` answers the executable name `find_app`
/// would bind, so a name with no window is not bound.
#[cfg(windows)]
fn background_bind_name(text: &str, on_screen: impl Fn(&str) -> Option<String>) -> Option<String> {
    background_query(text, on_screen, crate::open::exe_named_in_request)
}

/// Notepad's own name first, then a Start-menu name that occurs in the
/// request, then the frontmost normal app. A named app that is not on screen
/// is not replaced with whatever else is in front.
#[cfg(windows)]
fn background_query(
    text: &str,
    on_screen: impl Fn(&str) -> Option<String>,
    named_exe: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(name) = named_background_app(text) {
        return on_screen(name);
    }
    if let Some(exe) = named_exe(text) {
        return on_screen(&exe);
    }
    let me = std::process::id();
    let listed = crate::wnd::list();
    let mut rows = Vec::new();
    for window in listed.iter().filter(|window| window.info.on_screen) {
        let pid = window.info.owner.pid;
        let Some(path) = crate::proc::image_path(pid) else { continue };
        rows.push((pid, crate::proc::exe_name(&path).to_string()));
    }
    let view: Vec<(u32, &str)> = rows.iter().map(|(pid, exe)| (*pid, exe.as_str())).collect();
    let query = frontmost_normal_app(&view, me)?;
    on_screen(query)
}

/// The window's capture scope.
///
/// No name is the whole of display 1. A name binds the one app the command
/// line would bind. When that app has no window on screen, this is an error:
/// the whole screen is not captured in its place.
#[cfg(any(windows, test))]
fn window_scope(private: Option<&str>, capture: &dyn Capture) -> Result<CaptureScope, String> {
    match private {
        None => Ok(CaptureScope::FullScreen { display: 1 }),
        Some(name) => freefall_client_core::runner::private_scope(name, capture),
    }
}

/// Name allowed on `client.state.frontmost_app`.
///
/// Private mode: the target's name while that app is foreground, otherwise
/// none. Full screen: none. Another app's name is never returned.
#[cfg(any(windows, test))]
fn frontmost_name(scope: &CaptureScope, frontmost: Option<TargetBinding>) -> Option<String> {
    freefall_client_core::privacy::frontmost_for_wire(frontmost, scope)
}

/// Foreground binding stored on `client.state`.
///
/// Private mode keeps it only when `frontmost_name` is the target's name,
/// so a different app is not reported as frontmost. Full screen keeps the
/// real foreground process; the session still sends no app name.
#[cfg(any(windows, test))]
fn reported_frontmost(scope: &CaptureScope, frontmost: Option<TargetBinding>) -> Option<TargetBinding> {
    match scope {
        CaptureScope::Private { .. } => frontmost_name(scope, frontmost).and(frontmost),
        CaptureScope::FullScreen { .. } => frontmost,
    }
}

/// Session the window opens. It advertises Live. Headless runs do not.
#[cfg(any(windows, test))]
fn window_config(mode: Mode, consent: bool, scope: CaptureScope) -> ClientConfig {
    let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
    cfg.mode = mode;
    cfg.drive_consent = consent && mode == Mode::Drive;
    cfg.confirm = ConfirmPolicy::Ask;
    cfg.scope = scope;
    cfg.live = true;
    cfg
}

/// The tray Live item asks for the other state.
#[cfg(any(windows, test))]
fn toggled_live(on: bool) -> bool {
    !on
}

/// `live.start` or `live.stop`. The tray calls this with [`toggled_live`].
/// No provider: the brain uses the one it was configured with.
#[cfg(any(windows, test))]
fn send_live<T: Transport>(client: &mut Client<T>, on: bool) -> Result<(), String> {
    if on { client.start_live(None) } else { client.stop_live() }
}

/// Microphone chunks for one session tick.
///
/// Live streams whatever was captured and does not end an utterance. The brain
/// feeds that audio to the live model, and `input.audio.end` would start a
/// separate transcription. Otherwise the Talk button decides.
#[cfg(any(windows, test))]
fn mic_for_tick(live: bool, talking: bool, queued: Vec<Vec<u8>>) -> (Vec<Vec<u8>>, bool) {
    if live { (queued, false) } else { crate::audio::talk_mic(talking, talking, queued) }
}

/// Right Ctrl. The window names no other Talk binding. One key, shown on the
/// Talk button and the tray.
#[cfg(any(windows, test))]
const TALK_VK: u32 = 0xA3;
#[cfg(any(windows, test))]
const TALK_NAME: &str = "Right Ctrl";
/// Generic Ctrl. With [`TALK_EXTENDED`], the hook treats this as Right Ctrl too.
#[cfg(any(windows, test))]
const TALK_VK_CONTROL: u32 = 0x11;
/// Win32 `LLKHF_EXTENDED`.
#[cfg(any(windows, test))]
const TALK_EXTENDED: u32 = 0x01;
/// Win32 `WM_KEYDOWN`, `WM_KEYUP`, `WM_SYSKEYDOWN`, `WM_SYSKEYUP`.
#[cfg(any(windows, test))]
const TALK_KEY_DOWN: u32 = 0x0100;
#[cfg(any(windows, test))]
const TALK_KEY_UP: u32 = 0x0101;
#[cfg(any(windows, test))]
const TALK_SYS_DOWN: u32 = 0x0104;
#[cfg(any(windows, test))]
const TALK_SYS_UP: u32 = 0x0105;

/// The Talk button caption.
#[cfg(any(windows, test))]
#[allow(dead_code)]
fn talk_label() -> String {
    format!("Talk ({TALK_NAME})")
}

/// Tray tip. Hovering the icon shows which key Talk uses.
#[cfg(any(windows, test))]
fn tray_tip(lang: crate::face::Lang) -> String {
    if lang == crate::face::Lang::Zh {
        "Freefall：按住右 Ctrl 说话".into()
    } else {
        format!("Freefall: hold {TALK_NAME} to talk")
    }
}

/// A task update is not a connection status.
///
/// `done` and `stopped` used to be posted as a status line. That line is how
/// the window hears "not reachable", so the header stayed on the error colour
/// after the task had already ended. The row in the list is the record.
#[cfg(any(windows, test))]
fn task_link_note(state: &str, title: &str) -> Option<String> {
    let _ = (state, title);
    None
}

/// Speech-to-text fails after the key is released. Keep that on the banner.
/// The header still clears it (`stored_phase`), so Ready is not replaced.
fn transcribe_banner(text: &str, mic_open: bool) -> Option<&str> {
    if mic_open || !text.starts_with("Cannot transcribe") {
        None
    } else {
        Some(text)
    }
}

/// One keyboard event for the Talk hook.
///
/// `foreground` is whether the Freefall window is in front. The hotkey is the
/// same key either way. `injected` is Drive's tagged SendInput, which is the
/// agent's key and not this gesture.
#[cfg(any(windows, test))]
struct TalkKey {
    message: u32,
    vk: u32,
    extended: bool,
    foreground: bool,
    injected: bool,
    was_down: bool,
}

/// What the Talk hook does with one event. `swallow` returns 1 and does not
/// call `CallNextHookEx`, so the foreground app does not receive the key.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TalkAction {
    swallow: bool,
    /// `Some` when Talk went down or up. A repeat is swallowed and has no edge.
    edge: Option<bool>,
}

#[cfg(any(windows, test))]
fn is_talk_vk(vk: u32, extended: bool) -> bool {
    vk == TALK_VK || (vk == TALK_VK_CONTROL && extended)
}

/// Classify one keyboard event. This installs nothing and posts nothing.
#[cfg(any(windows, test))]
fn talk_hook(event: TalkKey) -> TalkAction {
    // The hotkey is armed while the window is in front and while it is not.
    let _ = event.foreground;
    let pressed = matches!(event.message, TALK_KEY_DOWN | TALK_SYS_DOWN);
    let released = matches!(event.message, TALK_KEY_UP | TALK_SYS_UP);
    if event.injected || !is_talk_vk(event.vk, event.extended) || !(pressed || released) {
        return TalkAction { swallow: false, edge: None };
    }
    let edge = (pressed != event.was_down).then_some(pressed);
    TalkAction { swallow: true, edge }
}

/// Send one Talk transition. Chunks captured while Talk is up are not in
/// `chunks`. A release sends `input.audio.end` only after a chunk of this
/// hold was sent. Returns whether a chunk of the current hold has been sent.
#[cfg(any(windows, test))]
fn dispatch_talk<T: Transport>(
    client: &mut Client<T>,
    was_down: bool,
    down: bool,
    voiced: bool,
    chunks: Vec<Vec<u8>>,
    end: bool,
) -> bool {
    let mut voiced = if !was_down && down { false } else { voiced };
    for pcm in &chunks {
        if client.send_audio(pcm).is_ok() {
            voiced = true;
        }
    }
    if crate::audio::end_if_voiced(end, voiced) {
        let _ = client.end_audio();
    }
    if end { false } else { voiced }
}

/// The line the window shows for `live.transcript`. Empty text is not a line.
#[cfg(any(windows, test))]
fn shown_line(role: &str, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let who = match role {
        "user" => "You",
        "agent" => "Freefall",
        other => other,
    };
    Some(format!("{who}: {text}"))
}

/// One row in the window's task list. `id` is the brain's `task_id`.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskRow {
    id: String,
    title: String,
    state: String,
    notes: Vec<String>,
}

/// `task_id` as text. A number and the same digits in a string are one id.
#[cfg(any(windows, test))]
fn task_key(task: &freefall_client_core::protocol::TaskUpdated) -> String {
    task.task_id.as_str().map(str::to_owned).unwrap_or_else(|| task.task_id.to_string())
}

/// Insert `task.updated`, or replace the row with the same id. Other rows stay where they are.
#[cfg(any(windows, test))]
fn apply_task(rows: &mut Vec<TaskRow>, task: &freefall_client_core::protocol::TaskUpdated) {
    let id = task_key(task);
    if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
        row.title = task.title.clone();
        row.state = task.state.clone();
        if let Some(notes) = &task.notes {
            row.notes = notes.clone();
        }
        return;
    }
    rows.push(TaskRow {
        id,
        title: task.title.clone(),
        state: task.state.clone(),
        notes: task.notes.clone().unwrap_or_default(),
    });
}

/// The line the window shows for one task: its title, then its state.
#[cfg(any(windows, test))]
#[allow(dead_code)]
fn task_line(row: &TaskRow) -> String {
    format!("{}  [{}]", row.title, row.state)
}

/// Every row, in the order tasks first arrived.
#[cfg(any(windows, test))]
#[allow(dead_code)]
fn task_lines(rows: &[TaskRow]) -> Vec<String> {
    let mut lines = Vec::new();
    for row in rows {
        lines.push(task_line(row));
        for note in &row.notes {
            if !note.is_empty() {
                lines.push(format!("  {note}"));
            }
        }
    }
    lines
}

/// Safety-block lines from the session log, in the order they were stored.
/// An allow is not one of these. Other log lines are not shown.
#[cfg(any(windows, test))]
fn block_lines(log: &[String]) -> Vec<String> {
    log.iter().filter(|line| line.starts_with("blocked:")).cloned().collect()
}

/// One clock row per command, in the order the session first saw them.
/// A later report for one command is already the only row for that command.
#[cfg(any(windows, test))]
fn clock_lines(clocks: &[freefall_client_core::protocol::ClockReport]) -> Vec<String> {
    clocks.iter().map(|clock| clock.summary()).collect()
}

/// What the window does with one note from the session.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq)]
enum Present {
    Say(String),
    Point(f64, f64),
    Ink(InkDraw),
    Voice(Vec<u8>),
    /// `live.transcript`, shown on the window.
    Caption(String),
    /// Whether the brain's live session is on. The tray check follows this.
    Live(bool),
    /// Drop queued agent audio. A barge-in, or Live turning off.
    StopVoice,
    /// The phase line under the clocks. An empty string clears it.
    Phase(String),
}

/// Text for the phase line.
/// `Working` with a non-empty detail shows that detail. `Working` with a
/// missing or empty detail shows `Working`. `Listening`, `Thinking`,
/// `Paused`, and `Waiting for you` show the label. `Idle` and any other
/// text are blank.
#[cfg(any(windows, test))]
fn phase_line(label: &str, detail: Option<&str>) -> String {
    if label == "Working"
        && let Some(text) = detail
        && !text.is_empty()
    {
        return text.to_string();
    }
    match label {
        "Listening" | "Thinking" | "Working" | "Paused" | "Waiting for you" => label.to_string(),
        _ => String::new(),
    }
}

/// Every brain note the window shows goes through here.
#[cfg(any(windows, test))]
fn present(note: UiNote) -> Vec<Present> {
    match note {
        UiNote::Say(text) => vec![Present::Say(text)],
        UiNote::Point { x, y } => vec![Present::Point(x, y)],
        UiNote::Ink(ink) => vec![Present::Ink(ink)],
        UiNote::Confirm(_) => Vec::new(),
        UiNote::Voice(pcm) => vec![Present::Voice(pcm)],
        UiNote::Transcript(t) => shown_line(&t.role, &t.text).into_iter().map(Present::Caption).collect(),
        UiNote::Live(state) => {
            let mut out = vec![Present::Live(state.on)];
            if !state.on {
                out.push(Present::StopVoice);
            }
            // Not a connection status: the header stays Ready. The reason is a
            // banner, otherwise turning Live on with the wrong key looks like
            // the brain died.
            if let Some(err) = state.error.as_deref().map(str::trim).filter(|err| !err.is_empty()) {
                out.push(Present::Caption(err.to_string()));
            }
            out
        }
        UiNote::Activity(a) => {
            if a.interrupted == Some(true) {
                vec![Present::StopVoice]
            } else {
                Vec::new()
            }
        }
        UiNote::Label { label, detail } => vec![Present::Phase(phase_line(&label, detail.as_deref()))],
        UiNote::BrainError(message) => vec![Present::Phase(message)],
    }
}

/// Scale a 96 DPI layout length by `scale` (system DPI / 96).
fn scale_px(v: i32, scale: f64) -> i32 {
    (f64::from(v) * scale).round() as i32
}

/// 32-bit DIB pixels are BGRA, and `UpdateLayeredWindow` with per-pixel alpha
/// requires the color channels to be premultiplied by alpha.
fn premul_bgra(rgba: [u8; 4]) -> [u8; 4] {
    let [r, g, b, a] = rgba;
    let scale = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
    [scale(b), scale(g), scale(r), a]
}

/// Screen geometry for one ink mark.
///
/// Guide lines arrive as `nums` (center and radius, or a rect). Brain
/// `ink.draw` circles are a box `{x, y, w, h}` whose top-left is `x, y`
/// (a find ring is 28 by 28 around the point). A missing `x1` must not be
/// treated as 0 when `x1` is negative.
fn ink_mark(ink: &InkDraw) -> Vec<f64> {
    if let Some(nums) = ink.params.get("nums").and_then(|v| v.as_array()) {
        return nums.iter().filter_map(|n| n.as_f64()).collect();
    }
    let n = |key: &str| ink.params.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0);
    let has = |key: &str| ink.params.get(key).and_then(|v| v.as_f64()).is_some();
    match ink.shape.as_str() {
        "circle" if has("w") || has("h") => {
            let w = n("w");
            let h = if has("h") { n("h") } else { w };
            vec![n("x") + w / 2.0, n("y") + h / 2.0, w.abs().min(h.abs()) / 2.0]
        }
        "circle" => vec![n("x"), n("y"), n("r")],
        "highlight" | "rect" => vec![n("x"), n("y"), n("w"), n("h")],
        "arrow" | "line" => {
            let x1 = ink.params.get("x1").and_then(|v| v.as_f64()).unwrap_or_else(|| n("x"));
            let y1 = ink.params.get("y1").and_then(|v| v.as_f64()).unwrap_or_else(|| n("y"));
            vec![x1, y1, n("x2"), n("y2")]
        }
        "point" | "text" => vec![n("x"), n("y")],
        _ => vec![],
    }
}

#[cfg(not(windows))]
pub fn main(_args: &[String]) -> i32 {
    eprintln!("the Freefall window is only available on Windows");
    2
}

/// Double-click gives this console program a black window. Drop it once the
/// real window is about to open. A terminal that launched a diagnostic command
/// is not detached, because this runs only for the window.
#[cfg(windows)]
fn hide_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeConsole() -> i32;
    }
    unsafe {
        FreeConsole();
    }
}

#[cfg(windows)]
pub fn main(args: &[String]) -> i32 {
    hide_console();
    // MessageBox below creates a window. DPI awareness has to be set first.
    crate::wnd::dpi_aware();
    let parsed = match app_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    if !disclosure() {
        return 2;
    }
    ui::run(parsed.brain, parsed.private)
}

fn language_path() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| std::env::temp_dir().display().to_string());
    std::path::PathBuf::from(base).join("Freefall").join("language")
}

/// Saved choice, or the Windows UI language when nothing is saved yet.
fn load_lang() -> crate::face::Lang {
    if let Ok(text) = std::fs::read_to_string(language_path()) {
        return match text.trim() {
            "zh" => crate::face::Lang::Zh,
            "en" => crate::face::Lang::En,
            _ => system_lang(),
        };
    }
    system_lang()
}

fn system_lang() -> crate::face::Lang {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // 0x04 is the primary language id for Chinese.
    if unsafe { GetUserDefaultUILanguage() } & 0x3ff == 0x04 { crate::face::Lang::Zh } else { crate::face::Lang::En }
}

fn store_lang(lang: crate::face::Lang) {
    let path = language_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let word = if lang == crate::face::Lang::Zh { "zh\n" } else { "en\n" };
    let _ = std::fs::write(path, word);
}

fn disclosure_path() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| std::env::temp_dir().display().to_string());
    std::path::PathBuf::from(base).join("Freefall").join("disclosure.ok")
}

#[cfg(windows)]
fn disclosure() -> bool {
    if disclosure_path().is_file() {
        return true;
    }
    use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONINFORMATION, MB_YESNO, MessageBoxW};
    use windows::core::HSTRING;
    let answer = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(crate::face::disclosure(load_lang())),
            &HSTRING::from("Freefall"),
            MB_YESNO | MB_ICONINFORMATION,
        )
    };
    if answer != IDYES {
        return false;
    }
    if let Some(parent) = disclosure_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(disclosure_path(), b"accepted\n").is_ok()
}

#[cfg(not(windows))]
fn disclosure() -> bool {
    false
}

#[cfg(windows)]
enum WorkerCmd {
    Ask(String),
    /// The Talk button went down (`true`) or came up (`false`).
    /// The `u64` is the last mic sequence already queued at that moment.
    Talk(bool, u64),
    Mode(Mode, bool),
    /// `Some(name)` binds that app. `None` is the whole screen.
    Scope(Option<String>),
    /// Start (`true`) or stop Live.
    Live(bool),
    /// The Stop button. Two Esc events, the same end as Esc twice.
    Stop,
    /// Stop the brain this window started and start it again, so a new model is read.
    Reload,
    Quit,
}

#[cfg(windows)]
enum End {
    Quit,
    Switch(Mode, bool),
    Scope(Option<String>),
    Down(String),
    Reload,
}

#[cfg(windows)]
fn cmds() -> &'static Mutex<VecDeque<WorkerCmd>> {
    static CMDS: OnceLock<Mutex<VecDeque<WorkerCmd>>> = OnceLock::new();
    CMDS.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[cfg(windows)]
fn push_cmd(cmd: WorkerCmd) {
    cmds().lock().unwrap_or_else(|p| p.into_inner()).push_back(cmd);
}

#[cfg(windows)]
fn pop_cmd() -> Option<WorkerCmd> {
    cmds().lock().unwrap_or_else(|p| p.into_inner()).pop_front()
}

/// Talk presses and releases, oldest first. Everything else stays queued, in
/// order, for the session loop. A wait can see the button while an Ask or a
/// mode change is still sitting in front.
#[cfg(windows)]
fn take_talk() -> Vec<(bool, u64)> {
    let mut queue = cmds().lock().unwrap_or_else(|p| p.into_inner());
    let mut downs = Vec::new();
    let mut kept = VecDeque::new();
    while let Some(cmd) = queue.pop_front() {
        match cmd {
            WorkerCmd::Talk(down, at) => downs.push((down, at)),
            other => kept.push_back(other),
        }
    }
    *queue = kept;
    downs
}

#[cfg(windows)]
mod ui {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use freefall_client_core::backend::{ReportedState, state_changed};
    use freefall_client_core::protocol::{BrainEvent, InkDraw, Mode};
    use freefall_client_core::session::Client;
    use freefall_client_core::transport::{Transport, WsTransport};
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BeginPaint, CreateCompatibleDC, CreateDIBSection,
        CreateSolidBrush, DEFAULT_GUI_FONT, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
        DrawTextW, EndPaint, FillRect, GetDC, GetStockObject, HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode,
        SetTextColor, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW};
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CallNextHookEx, CallWindowProcW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, ES_AUTOHSCROLL, GWLP_WNDPROC, GetClientRect, GetMessageW, GetParent, GetWindowTextLengthW, GetWindowTextW, HHOOK, HMENU,
        IDC_ARROW, IDI_APPLICATION, KBDLLHOOKSTRUCT, LoadCursorW, LoadIconW,
        MB_ICONWARNING, MB_YESNO,
        MF_CHECKED, MF_GRAYED, MF_STRING, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOW, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SM_CXSCREEN, SW_HIDE, SWP_SHOWWINDOW, SendMessageW, SetWindowLongPtrW, SetWindowsHookExW, SetWindowPos, ShowWindow,
        TPM_RIGHTBUTTON,
        TrackPopupMenu, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_COMMAND, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_SETFONT,
        WNDCLASS_STYLES, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_EX_LAYERED, WS_POPUP,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_OVERLAPPED, WS_VISIBLE,
        WINDOW_EX_STYLE, WNDCLASSW, GetCursorPos, GetSystemMetrics, SetForegroundWindow, MSG, ULW_ALPHA,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    use super::{End, WorkerCmd, pop_cmd, push_cmd, take_talk};
    use crate::audio;
    use crate::speech::Speaker;

    const WM_TRAY: u32 = 0x8000;
    const WM_WAKE: u32 = 0x8001;
    const ID_ASK: i32 = 101;
    const ID_GO: i32 = 102;
    const ID_NOW: i32 = 201;
    const ID_CANCEL: i32 = 202;
    const ID_DRY: u32 = 301;
    const ID_BACKGROUND: u32 = 302;
    const ID_DRIVE: u32 = 303;
    const ID_GUIDE: u32 = 304;
    const ID_QUIT: u32 = 305;
    const ID_SCREEN: u32 = 306;
    const ID_PRIVATE: u32 = 307;
    const ID_LIVE: u32 = 308;
    const ID_TALK_HINT: u32 = 309;
    const ID_BIND_OK: i32 = 203;
    const ID_BIND_CANCEL: i32 = 204;
    const ID_APP: i32 = 205;
    const ID_BIND_LABEL: i32 = 206;
    const ID_MODEL: i32 = 120;
    const ID_KEY: i32 = 121;
    const TRAY_ID: u32 = 1;
    /// Shown in the ask field until the user types. Same words as the macOS popover.
    fn open_settings(hwnd: HWND) {
        view().lock().unwrap_or_else(|p| p.into_inner()).page = crate::face::Page::Settings;
        place(hwnd);
        if let Some(edit) = model_window() {
            if read_text(hwnd, ID_MODEL).unwrap_or_default().trim().is_empty() {
                set_title(edit, &configured_provider());
            }
        }
    }

    fn save_model(hwnd: HWND) {
        let Some(spec) = read_text(hwnd, ID_MODEL) else { return };
        let spec = spec.trim().to_string();
        if spec.is_empty() || spec.contains(['\n', '\r', '"']) || !spec.contains(':') {
            remember_caption(hwnd, crate::face::text_model_hint(current_lang()));
            return;
        }
        let key = read_text(hwnd, ID_KEY).unwrap_or_default();
        let key = key.trim();
        if !key.is_empty() {
            if let Some(name) = key_env(spec.split(':').next().unwrap_or("")) {
                set_user_env(name, key);
            }
        }
        if let Err(err) = write_model(&spec) {
            remember_caption(hwnd, &err);
            return;
        }
        {
            let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
            if state.phase.starts_with("Cannot transcribe") || state.phase == "Listening" {
                state.phase.clear();
            }
        }
        push_cmd(WorkerCmd::Reload);
        remember_status(hwnd, "Starting the brain.");
    }

    fn current_lang() -> crate::face::Lang {
        view().lock().unwrap_or_else(|p| p.into_inner()).lang
    }

    fn user_config_path() -> std::path::PathBuf {
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
        std::path::PathBuf::from(home).join(".config").join("freefall").join("config.toml")
    }

    fn configured_provider() -> String {
        if let Ok(text) = std::fs::read_to_string(user_config_path()) {
            for line in text.lines() {
                let trimmed = line.trim();
                let Some(rest) = trimmed.strip_prefix("provider") else { continue };
                if !rest.trim_start().starts_with('=') {
                    continue;
                }
                let value = rest.trim_start().trim_start_matches('=').trim().trim_matches('"');
                if !value.is_empty() {
                    return value.to_string();
                }
            }
        }
        if std::env::var_os("DEEPSEEK_API_KEY").is_some() {
            "deepseek:deepseek-flash".into()
        } else {
            "openrouter:google/gemini-3.1-flash-lite".into()
        }
    }

    fn key_env(vendor: &str) -> Option<&'static str> {
        match vendor {
            "openai" => Some("OPENAI_API_KEY"),
            "anthropic" => Some("ANTHROPIC_API_KEY"),
            "gemini" => Some("GEMINI_API_KEY"),
            "openrouter" => Some("OPENROUTER_API_KEY"),
            "deepseek" => Some("DEEPSEEK_API_KEY"),
            "dashscope" => Some("DASHSCOPE_API_KEY"),
            "openai-compatible" => Some("OPENAI_COMPATIBLE_API_KEY"),
            _ => None,
        }
    }

    fn write_model(spec: &str) -> Result<(), String> {
        let path = user_config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(path, saved_model_text(&current, spec)).map_err(|err| err.to_string())
    }

    fn saved_model_text(current: &str, spec: &str) -> String {
        let mut next = upsert_assignment(current, "provider", spec);
        if let Some(decider) = decider_for(spec) {
            next = upsert_assignment(&next, "decider", &decider);
        }
        // A vendor that can hear gets an explicit stt line. Others keep whatever
        // stt is already written; an absent line stays with the brain's resolver.
        if let Some(stt) = stt_for(spec) {
            next = upsert_assignment(&next, "stt", &stt);
        }
        next
    }

    fn stt_for(spec: &str) -> Option<String> {
        match spec.split(':').next().unwrap_or("") {
            "deepseek" => Some("deepseek".into()),
            // GeminiTranscription's default model.
            "gemini" => Some("gemini:gemini-3.5-flash-lite".into()),
            "openai" => Some("openai:gpt-4o-mini-transcribe".into()),
            // Groq can transcribe. This repo names no Groq speech model.
            _ => None,
        }
    }

    fn decider_for(spec: &str) -> Option<String> {
        let (vendor, model) = spec.split_once(':')?;
        match vendor {
            "deepseek" | "openrouter" | "openai" | "gemini" => Some(format!("structured:{vendor}:{model}")),
            _ => None,
        }
    }

    fn upsert_assignment(text: &str, key: &str, value: &str) -> String {
        let line = format!("{key} = \"{value}\"");
        let mut found = false;
        let mut out = String::new();
        for raw in text.lines() {
            let trimmed = raw.trim();
            let replaces = trimmed.starts_with(key) && trimmed[key.len()..].trim_start().starts_with('=');
            if replaces {
                out.push_str(&line);
                found = true;
            } else {
                out.push_str(raw);
            }
            out.push('\n');
        }
        if !found {
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    fn set_user_env(name: &str, value: &str) {
        unsafe { std::env::set_var(name, value); }
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegOpenKeyExW(key: isize, sub: *const u16, options: u32, sam: u32, result: *mut isize) -> i32;
            fn RegSetValueExW(key: isize, name: *const u16, reserved: u32, kind: u32, data: *const u8, len: u32) -> i32;
            fn RegCloseKey(key: isize) -> i32;
        }
        let sub: Vec<u16> = "Environment\0".encode_utf16().collect();
        let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hkey = 0isize;
        unsafe {
            // KEY_SET_VALUE. The value is the user's own key, stored where Windows keeps user variables.
            if RegOpenKeyExW(0x8000_0001u32 as isize, sub.as_ptr(), 0, 0x0002, &mut hkey) == 0 {
                let _ = RegSetValueExW(hkey, name_w.as_ptr(), 0, 1, data.as_ptr() as *const u8, (data.len() * 2) as u32);
                let _ = RegCloseKey(hkey);
            }
        }
    }

    #[derive(Clone)]
    struct Mark {
        shape: String,
        nums: Vec<f64>,
        until: Option<Instant>,
    }

    enum UiMsg {
        Say(String),
        Status(String),
        Point(f64, f64),
        Ink(InkDraw),
        StopSpeech,
        /// `live.transcript`, already formatted for the window.
        Transcript(String),
        /// Task rows, in arrival order. The popover splits the active one from the rest.
        Tasks(Vec<super::TaskRow>),
        /// Safety block lines from the session log. Empty until a command is blocked.
        Blocks(Vec<String>),
        /// Clock rows. One line per command, in the order first seen.
        Clocks(Vec<String>),
        /// The phase line under the clocks. An empty string clears it.
        Phase(String),
        /// The mode the session is actually in. The four buttons follow this.
        Mode(Mode),
        /// The brain's live session is on or off. The tray check follows this.
        Live(bool),
        Confirm { summary: String, seconds: f64, reply: Sender<bool> }, // seconds is the bar's countdown
    }

    fn queue() -> &'static Mutex<VecDeque<UiMsg>> {
        static QUEUE: OnceLock<Mutex<VecDeque<UiMsg>>> = OnceLock::new();
        QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
    }

    fn main_hwnd() -> &'static AtomicIsize {
        static MAIN: AtomicIsize = AtomicIsize::new(0);
        &MAIN
    }

    struct View {
        overlay: isize,
        mode: Mode,
        marks: Vec<Mark>,
        dot: Option<(f64, f64, Instant)>,
        confirm_reply: Option<Sender<bool>>,
        confirm_hwnd: isize,
        /// App bound for Private mode. None is the whole screen.
        private: Option<String>,
        bind_hwnd: isize,
        /// Tray check. The brain's `live.state` is what makes this true.
        live: bool,
        ask: isize,
        model_edit: isize,
        key_edit: isize,
        link: crate::face::Link,
        problem: String,
        caption: String,
        phase: String,
        tasks: Vec<super::TaskRow>,
        blocks: Vec<String>,
        clocks: Vec<String>,
        page: crate::face::Page,
        lang: crate::face::Lang,
    }

    fn view() -> &'static Mutex<View> {
        static VIEW: OnceLock<Mutex<View>> = OnceLock::new();
        VIEW.get_or_init(|| {
            Mutex::new(View {
                overlay: 0,
                mode: Mode::DryRun,
                marks: Vec::new(),
                dot: None,
                confirm_reply: None,
                confirm_hwnd: 0,
                private: None,
                bind_hwnd: 0,
                live: false,
                ask: 0,
                model_edit: 0,
                key_edit: 0,
                link: crate::face::Link::Connecting,
                problem: "Starting the brain.".into(),
                caption: String::new(),
                phase: String::new(),
                tasks: Vec::new(),
                blocks: Vec::new(),
                clocks: Vec::new(),
                page: crate::face::Page::Popover,
                lang: super::load_lang(),
            })
        })
    }

    pub fn run(brain: String, private: Option<String>) -> i32 {
        view().lock().unwrap_or_else(|p| p.into_inner()).private = private.clone();
        let instance = unsafe { GetModuleHandleW(None) }.map(|m| m.0 as isize).unwrap_or(0);
        let class = w!("FreefallWindow");
        let overlay_class = w!("FreefallOverlay");
        let confirm_class = w!("FreefallConfirm");
        let bind_class = w!("FreefallBind");
        register(instance, class, Some(wndproc), 0x0002_0000);
        register(instance, overlay_class, Some(overlay_proc), 0);
        register(instance, confirm_class, Some(confirm_proc), 0);
        register(instance, bind_class, Some(bind_proc), 0);
        let width = dip(crate::face::WIDTH);
        let screen = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let origin_x = (screen - width - dip(16)).max(dip(8));
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0x0004_0000),
                class,
                &HSTRING::from("Freefall"),
                WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
                origin_x,
                dip(8),
                width,
                dip(560),
                None,
                None,
                Some(windows::Win32::Foundation::HINSTANCE(instance as *mut c_void)),
                None,
            )
        };
        let Ok(hwnd) = hwnd else {
            eprintln!("could not open the Freefall window");
            return 2;
        };
        main_hwnd().store(hwnd.0 as isize, Ordering::Relaxed);
        crate::paint::set_dark(system_dark());
        if let Some(ask) = child(hwnd, instance, "EDIT", "", WS_CHILD | WS_VISIBLE | WINDOW_STYLE_EDIT, 12, 12, 40, 16, ID_ASK) {
            view().lock().unwrap_or_else(|p| p.into_inner()).ask = ask.0 as isize;
            let cue: Vec<u16> = crate::face::ask_placeholder(current_lang()).encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = SendMessageW(ask, 0x1501, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
            }
            subclass_ask(ask);
        }
        let edit_style = WS_CHILD | WS_BORDER | WINDOW_STYLE_EDIT;
        if let Some(model) = child(hwnd, instance, "EDIT", "", edit_style, 0, 0, 10, 10, ID_MODEL) {
            view().lock().unwrap_or_else(|p| p.into_inner()).model_edit = model.0 as isize;
            unsafe { let _ = ShowWindow(model, SW_HIDE); }
        }
        // 0x20 is ES_PASSWORD. The key is typed here and stored in the user environment, not in a file.
        if let Some(key) = child(hwnd, instance, "EDIT", "", edit_style | WindowStyle(0x20), 0, 0, 10, 10, ID_KEY) {
            view().lock().unwrap_or_else(|p| p.into_inner()).key_edit = key.0 as isize;
            unsafe { let _ = ShowWindow(key, SW_HIDE); }
        }
        place(hwnd);
        let overlay = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                overlay_class,
                &HSTRING::from(""),
                popup_visible(),
                0,
                0,
                1,
                1,
                None,
                None,
                Some(windows::Win32::Foundation::HINSTANCE(instance as *mut c_void)),
                None,
            )
        };
        if let Ok(overlay) = overlay {
            view().lock().unwrap_or_else(|p| p.into_inner()).overlay = overlay.0 as isize;
        }
        add_tray(hwnd);
        let wake = hwnd.0 as isize;
        std::thread::spawn(move || worker(brain, wake, private));
        // Thread id 0: the hook is delivered here while another app is in front.
        // This thread pumps GetMessage. Keyboard only, so Drive's mouse hook
        // and SendInput stay out of every mode except Drive.
        let talk_hook = match arm_talk_hook() {
            Ok(hook) => Some(hook),
            Err(err) => {
                eprintln!("talk hotkey is not global: {err}");
                None
            }
        };
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let mut msg = MSG::default();
            // 0 is WM_QUIT. A negative return is an error; treating it as a
            // message spins this thread.
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(talk_hook);
        remove_tray(hwnd);
        push_cmd(WorkerCmd::Quit);
        0
    }

    fn voice_slot() -> &'static OnceLock<audio::PcmPlayer> {
        static PLAYER: OnceLock<audio::PcmPlayer> = OnceLock::new();
        &PLAYER
    }

    fn start_voice(wake: isize) {
        let _ = voice_slot().get_or_init(|| audio::PcmPlayer::spawn(move |err| post(wake, UiMsg::Status(err))));
    }

    fn stop_voice() {
        if let Some(player) = voice_slot().get() {
            player.stop();
        }
    }

    fn worker(brain: String, wake: isize, mut private: Option<String>) {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::sync::Arc;
        start_voice(wake);
        let run = Arc::new(AtomicBool::new(true));
        let mic = Arc::new(Mutex::new(VecDeque::new()));
        let _ = mic_handle().set(Arc::clone(&mic));
        let mic_run = run.clone();
        let mic_queue = mic.clone();
        std::thread::spawn(move || {
            if let Err(err) = audio::capture_loop(mic_run, mic_queue) {
                post(wake, UiMsg::Status(format!("microphone: {err}")));
            }
        });
        let mut mode = Mode::DryRun;
        let mut consent = false;
        let mut brain_proc: Option<crate::brain::OwnedBrain> = None;
        loop {
            if crate::brain::port_of(&brain).is_ok_and(|port| !crate::brain::listening(port)) {
                post(wake, UiMsg::Status("Starting the brain.".into()));
            }
            if let Err(err) = crate::brain::ensure(&brain, &mut brain_proc) {
                post(wake, UiMsg::Status(err));
                post(wake, UiMsg::Live(false));
                post(wake, UiMsg::StopSpeech);
                let mut leave = false;
                for _ in 0..20 {
                    match pop_cmd() {
                        Some(WorkerCmd::Quit) => leave = true,
                        Some(WorkerCmd::Mode(next, next_consent)) => {
                            mode = next;
                            consent = next_consent;
                        }
                        Some(WorkerCmd::Scope(next)) => private = next,
                        Some(WorkerCmd::Ask(_)) => post(wake, UiMsg::Status("The brain is not connected. That was not sent.".into())),
                        Some(WorkerCmd::Live(_)) => {
                            post(wake, UiMsg::Live(false));
                            post(wake, UiMsg::Status("The brain is not connected. That was not sent.".into()));
                        }
                        Some(WorkerCmd::Talk(..)) | Some(WorkerCmd::Stop) | Some(WorkerCmd::Reload) => {}
                        None => std::thread::sleep(Duration::from_millis(100)),
                    }
                }
                if leave {
                    break;
                }
                continue;
            }
            match session(&brain, mode, consent, private.as_deref(), Arc::clone(&mic), wake) {
                End::Quit => break,
                End::Switch(next, next_consent) => {
                    mode = next;
                    consent = next_consent;
                    post(wake, UiMsg::Mode(next));
                }
                End::Scope(next) => private = next,
                End::Down(status) => {
                    post(wake, UiMsg::Status(status));
                    post(wake, UiMsg::Live(false));
                    post(wake, UiMsg::StopSpeech);
                    let mut leave = false;
                    for _ in 0..20 {
                        match pop_cmd() {
                            Some(WorkerCmd::Quit) => leave = true,
                            Some(WorkerCmd::Mode(next, next_consent)) => {
                                mode = next;
                                consent = next_consent;
                            }
                            Some(WorkerCmd::Scope(next)) => private = next,
                            Some(WorkerCmd::Ask(_)) => post(wake, UiMsg::Status("The brain is not connected. That was not sent.".into())),
                            Some(WorkerCmd::Live(_)) => {
                                post(wake, UiMsg::Live(false));
                                post(wake, UiMsg::Status("The brain is not connected. That was not sent.".into()));
                            }
                            // No session, so a hold is not an utterance.
                            Some(WorkerCmd::Talk(..)) | Some(WorkerCmd::Stop) | Some(WorkerCmd::Reload) => {}
                            None => std::thread::sleep(Duration::from_millis(100)),
                        }
                    }
                    if leave {
                        break;
                    }
                }
                End::Reload => {
                    if let Some(mut owned) = brain_proc.take() {
                        owned.stop();
                    }
                }
            }
        }
        if let Some(mut owned) = brain_proc {
            owned.stop();
        }
        run.store(false, AtomicOrdering::Relaxed);
    }

    const FRAME_INTERVAL: Duration = Duration::from_secs(1);

    /// The Talk button and the time of the last frame, owned by the session thread.
    struct Pace {
        talking: bool,
        /// A chunk of this hold was sent. A release with none does not end.
        voiced: bool,
        /// The brain's live session is on. The microphone is streamed, and
        /// releasing Talk does not end an utterance.
        live: bool,
        last_frame: Instant,
        /// The last capture failed. One later success clears that caption.
        frame_error: bool,
    }

    struct PendingConfirm {
        id: String,
        deadline: Instant,
        rx: std::sync::mpsc::Receiver<bool>,
    }

    fn brain_down() -> End {
        End::Down("The brain disconnected. This window will try again.".into())
    }

    /// The named app has no window, so nothing is captured. Wait until the
    /// user picks another app, the whole screen, a mode, or quits.
    fn wait_for_scope(wake: isize, err: String) -> End {
        post(wake, UiMsg::Status(err.clone()));
        loop {
            match pop_cmd() {
                Some(WorkerCmd::Quit) => return End::Quit,
                Some(WorkerCmd::Mode(next, next_consent)) => return End::Switch(next, next_consent),
                Some(WorkerCmd::Scope(next)) => return End::Scope(next),
                Some(WorkerCmd::Ask(_)) => post(wake, UiMsg::Status(err.clone())),
                Some(WorkerCmd::Live(_)) => {
                    post(wake, UiMsg::Live(false));
                    post(wake, UiMsg::Status(err.clone()));
                }
                Some(WorkerCmd::Reload) => return End::Reload,
                Some(WorkerCmd::Talk(..)) | Some(WorkerCmd::Stop) => {}
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// Send `client.state` when the pointer, held keys, or frontmost app changed.
    ///
    /// Held keys are the input backend's `held_keys`. The pointer and the
    /// foreground process come from `wnd::foreground`. `reported_frontmost`
    /// keeps another app out of a Private session, and `send_state` sends the
    /// target's name only while that app is foreground. `last` is shared with
    /// the wait hook, so a wait does not send the same state on every slice,
    /// and a move during the wait still sends.
    fn report_state<T: Transport>(client: &mut Client<T>, last: &Mutex<Option<ReportedState>>) -> Result<(), String> {
        let held = client.held_keys();
        let fg = crate::wnd::foreground();
        let mut last = last.lock().unwrap_or_else(|p| p.into_inner());
        let pointer = if fg.pointer.x.is_finite() && fg.pointer.y.is_finite() {
            fg.pointer
        } else if let Some(prev) = last.as_ref() {
            prev.pointer
        } else {
            return Ok(());
        };
        let next = ReportedState {
            held,
            pointer,
            frontmost: super::reported_frontmost(&client.cfg.scope, fg.frontmost),
        };
        if state_changed(last.as_ref(), &next) {
            client.send_state(next.held.clone(), next.pointer, next.frontmost)?;
            *last = Some(next);
        }
        Ok(())
    }

    fn session(brain: &str, mode: Mode, consent: bool, private: Option<&str>, mic: Arc<Mutex<VecDeque<audio::MicChunk>>>, wake: isize) -> End {
        use freefall_client_core::backend::Backends;
        let backends: Backends = match crate::real_backends() {
            Ok(backends) => backends,
            Err(err) => return End::Down(err),
        };
        let mut backends = backends;
        let scope = match super::window_scope(private, backends.capture.as_ref()) {
            Ok(scope) => scope,
            Err(err) => return wait_for_scope(wake, err),
        };
        // Esc and takeover. Talk's keyboard hook is installed on the window
        // thread for every mode. It is not this input hook, and it does not
        // call SendInput.
        if mode == Mode::Drive {
            if let Err(err) = backends.input.arm_hooks() {
                return End::Down(format!("drive mode needs the Esc and takeover hooks: {err}"));
            }
        }
        let status = match &scope {
            freefall_client_core::privacy::CaptureScope::Private { .. } | freefall_client_core::privacy::CaptureScope::FullScreen { .. } => "Connected.".into(),
        };
        let cfg = super::window_config(mode, consent, scope);
        let transport = match WsTransport::connect(brain, Duration::from_secs(3)) {
            Ok(transport) => transport,
            Err(_) => return brain_down(),
        };
        let mut client = Client::new(cfg, transport, backends);
        let pace = Arc::new(Mutex::new(Pace { talking: false, voiced: false, live: false, last_frame: Instant::now(), frame_error: false }));
        let last = Arc::new(Mutex::new(None::<ReportedState>));
        let state_down = Arc::new(AtomicBool::new(false));
        let mic_hook = Arc::clone(&mic);
        let pace_hook = Arc::clone(&pace);
        let last_hook = Arc::clone(&last);
        let down_hook = Arc::clone(&state_down);
        client.set_on_idle(Some(Box::new(move |client| {
            mic_and_frame(client, mic_hook.as_ref(), pace_hook.as_ref(), wake);
            // The wait hook must not pump. A failed send marks the socket down.
            if down_hook.load(Ordering::Relaxed) {
                return;
            }
            if report_state(client, last_hook.as_ref()).is_err() {
                down_hook.store(true, Ordering::Relaxed);
            }
        })));
        if client.start(Duration::from_secs(5)).is_err() {
            return brain_down();
        }
        post(wake, UiMsg::Status(status));
        post(wake, UiMsg::Tasks(Vec::new()));
        // A new session has no block line and no clock rows. The previous session's lists are cleared.
        post(wake, UiMsg::Blocks(Vec::new()));
        post(wake, UiMsg::Clocks(Vec::new()));
        let mut tasks: Vec<super::TaskRow> = Vec::new();
        if report_state(&mut client, last.as_ref()).is_err() {
            return brain_down();
        }
        capture_frame(&mut client, wake, pace.as_ref());
        pace.lock().unwrap_or_else(|p| p.into_inner()).last_frame = Instant::now();
        let mut pending: Option<PendingConfirm> = None;
        forward(&mut client, mic.as_ref(), pace.as_ref(), wake);
        // The hook outlives this session. A key still held is a press.
        if talk_key_held().load(Ordering::Relaxed) {
            post_talk(true);
        }
        loop {
            if state_down.load(Ordering::Relaxed) {
                return brain_down();
            }
            mic_and_frame(&mut client, mic.as_ref(), pace.as_ref(), wake);
            if report_state(&mut client, last.as_ref()).is_err() {
                return brain_down();
            }
            match pop_cmd() {
                Some(WorkerCmd::Quit) => {
                    end_live(&mut client, mic.as_ref(), pace.as_ref(), wake);
                    return End::Quit;
                }
                Some(WorkerCmd::Mode(next, next_consent)) => {
                    end_live(&mut client, mic.as_ref(), pace.as_ref(), wake);
                    return End::Switch(next, next_consent);
                }
                Some(WorkerCmd::Scope(next)) => {
                    end_live(&mut client, mic.as_ref(), pace.as_ref(), wake);
                    return End::Scope(next);
                }
                Some(WorkerCmd::Ask(text)) => {
                    // Whole-screen background has no target, so a type is
                    // refused with no_target_app. Bind the app the request
                    // names, or the frontmost normal app, then send the
                    // request in that session. Alt+F4 and the close button
                    // close that window. Other pixel input stays refused.
                    if mode == Mode::Background && client.cfg.scope.binding().is_none() {
                        if let Some(name) = super::background_bind_name(&text, |query| client.find_app_name(query)) {
                            push_cmd(WorkerCmd::Ask(text));
                            return End::Scope(Some(name));
                        }
                    }
                    let _ = client.send_text(&text);
                }
                Some(WorkerCmd::Talk(down, at)) => apply_talk(&mut client, mic.as_ref(), pace.as_ref(), down, at),
                Some(WorkerCmd::Stop) => {
                    let t = client.now();
                    let esc = |at: f64| freefall_client_core::safety::UserEvent {
                        kind: freefall_client_core::safety::UserEventKind::KeyDown { escape: true },
                        tag: 0,
                        t: at,
                    };
                    let _ = client.on_user_event(esc(t));
                    let _ = client.on_user_event(esc(t + 0.05));
                }
                Some(WorkerCmd::Reload) => return End::Reload,
                Some(WorkerCmd::Live(on)) => {
                    if super::send_live(&mut client, on).is_err() {
                        return brain_down();
                    }
                    if on {
                        post(wake, UiMsg::Status("Connected.".into()));
                    } else {
                        mark_live_off(mic.as_ref(), pace.as_ref());
                        post(wake, UiMsg::Live(false));
                        post(wake, UiMsg::StopSpeech);
                    }
                }
                None => {}
            }
            if client.drain_notices().is_err() {
                return brain_down();
            }
            if client.stopped() {
                end_live(&mut client, mic.as_ref(), pace.as_ref(), wake);
                post(wake, UiMsg::StopSpeech);
                post(wake, UiMsg::Status("Starting the brain.".into()));
                return End::Switch(Mode::DryRun, false);
            }
            if poll_confirm(&mut client, &mut pending, wake).is_err() {
                return brain_down();
            }
            match client.pump(std::time::Duration::from_millis(50)) {
                Ok(Some(BrainEvent::TaskUpdated(task))) => {
                    if let Some(text) = super::task_link_note(&task.state, &task.title) {
                        post(wake, UiMsg::Status(text));
                    }
                    super::apply_task(&mut tasks, &task);
                    post(wake, UiMsg::Tasks(tasks.clone()));
                    forward(&mut client, mic.as_ref(), pace.as_ref(), wake);
                }
                Ok(Some(BrainEvent::SafetyFinished(_))) => {
                    // The session already logged `blocked: …`, or nothing for an allow.
                    post(wake, UiMsg::Blocks(super::block_lines(&client.log)));
                    forward(&mut client, mic.as_ref(), pace.as_ref(), wake);
                }
                Ok(Some(BrainEvent::Clock(_))) => {
                    // `clocks` is one row per command. A later report already replaced its row.
                    post(wake, UiMsg::Clocks(super::clock_lines(&client.clocks)));
                    forward(&mut client, mic.as_ref(), pace.as_ref(), wake);
                }
                Ok(_) => forward(&mut client, mic.as_ref(), pace.as_ref(), wake),
                Err(_) => return brain_down(),
            }
        }
    }

    /// Live is off: stop streaming, and do not turn the tail of it into an utterance.
    fn mark_live_off(mic: &Mutex<VecDeque<audio::MicChunk>>, pace: &Mutex<Pace>) {
        {
            let mut pace = pace.lock().unwrap_or_else(|p| p.into_inner());
            pace.live = false;
            pace.voiced = false;
            pace.talking = false;
        }
        mic.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    /// Leave this session's Live. A running one is stopped. The tray check is cleared
    /// either way, so a start that the brain has not confirmed does not stay checked.
    fn end_live<T: Transport>(client: &mut Client<T>, mic: &Mutex<VecDeque<audio::MicChunk>>, pace: &Mutex<Pace>, wake: isize) {
        let was = pace.lock().unwrap_or_else(|p| p.into_inner()).live;
        if was {
            let _ = super::send_live(client, false);
            mark_live_off(mic, pace);
            post(wake, UiMsg::StopSpeech);
        }
        post(wake, UiMsg::Live(false));
    }

    /// One frame. A device error is shown and the session stays up.
    /// The next frame that works clears that line. It is not left on the banner.
    fn capture_frame<T: Transport>(client: &mut Client<T>, wake: isize, pace: &Mutex<Pace>) {
        if let Err(err) = client.capture_once() {
            pace.lock().unwrap_or_else(|p| p.into_inner()).frame_error = true;
            post(wake, UiMsg::Status(format!("no frame: {err}")));
        } else if pace.lock().unwrap_or_else(|p| p.into_inner()).frame_error {
            pace.lock().unwrap_or_else(|p| p.into_inner()).frame_error = false;
            post(wake, UiMsg::Status("frame ok".into()));
        }
    }

    /// The microphone queue, published before capture starts so a click can
    /// sample how far the queue had got.
    fn mic_handle() -> &'static OnceLock<Arc<Mutex<VecDeque<audio::MicChunk>>>> {
        static MIC: OnceLock<Arc<Mutex<VecDeque<audio::MicChunk>>>> = OnceLock::new();
        &MIC
    }

    /// Queue a Talk change. The mic lock is held across the push, so no chunk
    /// is queued between the sequence we record and the command becoming
    /// visible. Lock order is the mic queue, then the command queue.
    fn post_talk(down: bool) {
        // A transcribe failure belongs to the hold that just ended. Releasing
        // Talk takes it off the header, so the next hold does not open on it.
        if !down {
            let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
            if state.phase.starts_with("Cannot transcribe") {
                state.phase.clear();
            }
        }
        let Some(mic) = mic_handle().get() else {
            push_cmd(WorkerCmd::Talk(down, 0));
            let raw = main_hwnd().load(Ordering::Relaxed);
            if raw != 0 {
                redraw(HWND(raw as *mut c_void));
            }
            return;
        };
        let queue = mic.lock().unwrap_or_else(|p| p.into_inner());
        let at = queue.back().map(|chunk| chunk.seq).unwrap_or(0);
        push_cmd(WorkerCmd::Talk(down, at));
        let raw = main_hwnd().load(Ordering::Relaxed);
        if raw != 0 {
            redraw(HWND(raw as *mut c_void));
        }
    }

    /// One change of the Talk button. `down` is the button after the change.
    /// `at` is the queue sequence sampled when it changed, so audio captured
    /// after that is not part of this change.
    fn apply_talk<T: Transport>(client: &mut Client<T>, mic: &Mutex<VecDeque<audio::MicChunk>>, pace: &Mutex<Pace>, down: bool, at: u64) {
        let (was_down, live) = {
            let mut pace = pace.lock().unwrap_or_else(|p| p.into_inner());
            let was_down = pace.talking;
            pace.talking = down;
            (was_down, pace.live)
        };
        // Live owns the microphone. A release must not send `input.audio.end`.
        if live {
            return;
        }
        let (chunks, end) = {
            let mut queue = mic.lock().unwrap_or_else(|p| p.into_inner());
            audio::talk_change(was_down, down, at, &mut queue)
        };
        send_chunks(client, pace, was_down, down, chunks, end);
    }

    /// Send `chunks` for the current button state. While the button is up the
    /// chunks are discarded. A release ends the utterance only if a chunk of
    /// this hold was sent.
    fn send_chunks<T: Transport>(client: &mut Client<T>, pace: &Mutex<Pace>, was_down: bool, down: bool, chunks: Vec<Vec<u8>>, end: bool) {
        let voiced = pace.lock().unwrap_or_else(|p| p.into_inner()).voiced;
        let voiced = super::dispatch_talk(client, was_down, down, voiced, chunks, end);
        pace.lock().unwrap_or_else(|p| p.into_inner()).voiced = voiced;
    }

    /// Drain the microphone for the Talk button, and capture when a second
    /// has passed since the last frame. The session loop and the wait hook
    /// both call this on the session thread.
    fn mic_and_frame<T: Transport>(client: &mut Client<T>, mic: &Mutex<VecDeque<audio::MicChunk>>, pace: &Mutex<Pace>, wake: isize) {
        // Apply every button change before touching the microphone queue. A press
        // that arrives while an earlier change is being sent has to be applied
        // too, or the idle drain would drop audio captured after it.
        let (talking, live, due, queued) = loop {
            let talks = take_talk();
            if !talks.is_empty() {
                for (down, at) in talks {
                    apply_talk(client, mic, pace, down, at);
                }
                continue;
            }
            let (talking, live, due) = {
                let pace = pace.lock().unwrap_or_else(|p| p.into_inner());
                (pace.talking, pace.live, pace.last_frame.elapsed() >= FRAME_INTERVAL)
            };
            let mut queue = mic.lock().unwrap_or_else(|p| p.into_inner());
            // Mic lock, then the command queue: the same order as `post_talk`.
            let talks = take_talk();
            if !talks.is_empty() {
                drop(queue);
                for (down, at) in talks {
                    apply_talk(client, mic, pace, down, at);
                }
                continue;
            }
            let queued = queue.drain(..).map(|chunk| chunk.pcm).collect();
            break (talking, live, due, queued);
        };
        let (chunks, end) = super::mic_for_tick(live, talking, queued);
        send_chunks(client, pace, talking, talking, chunks, end);
        if due {
            capture_frame(client, wake, pace);
            pace.lock().unwrap_or_else(|p| p.into_inner()).last_frame = Instant::now();
        }
    }

    /// Answer the bar if the user chose or the countdown ended, then raise
    /// the next request. Only one bar is up at a time.
    fn poll_confirm<T: Transport>(client: &mut Client<T>, pending: &mut Option<PendingConfirm>, wake: isize) -> Result<(), ()> {
        let answered = pending.as_ref().map(|wait| {
            let reply = match wait.rx.try_recv() {
                Ok(approved) => Some(Ok(approved)),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            };
            (wait.id.clone(), super::confirm_step(reply, Instant::now(), wait.deadline))
        });
        if let Some((id, super::ConfirmStep::Reply(approved))) = answered {
            *pending = None;
            if client.answer_confirm(&id, approved).is_err() {
                return Err(());
            }
        }
        if pending.is_none()
            && let Some(req) = client.take_confirm()
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let (seconds, deadline) = super::confirm_wait(Instant::now(), req.countdown_s);
            post(wake, UiMsg::Confirm { summary: req.summary.clone(), seconds, reply: tx });
            *pending = Some(PendingConfirm { id: req.confirm_id, deadline, rx });
        }
        Ok(())
    }

    fn forward<T: Transport>(client: &mut Client<T>, mic: &Mutex<VecDeque<audio::MicChunk>>, pace: &Mutex<Pace>, wake: isize) {
        for note in client.take_notes() {
            for item in super::present(note) {
                match item {
                    super::Present::Say(text) => post(wake, UiMsg::Say(text)),
                    super::Present::Point(x, y) => post(wake, UiMsg::Point(x, y)),
                    super::Present::Ink(ink) => post(wake, UiMsg::Ink(ink)),
                    super::Present::Voice(pcm) => {
                        if let Some(player) = voice_slot().get() {
                            player.play(pcm);
                        }
                    }
                    super::Present::Caption(text) => post(wake, UiMsg::Transcript(text)),
                    super::Present::Live(on) => {
                        if on {
                            pace.lock().unwrap_or_else(|p| p.into_inner()).live = true;
                        } else {
                            mark_live_off(mic, pace);
                        }
                        post(wake, UiMsg::Live(on));
                    }
                    super::Present::StopVoice => post(wake, UiMsg::StopSpeech),
                    super::Present::Phase(text) => post(wake, UiMsg::Phase(text)),
                }
            }
        }
    }

    fn post(wake: isize, msg: UiMsg) {
        queue().lock().unwrap_or_else(|p| p.into_inner()).push_back(msg);
        if wake != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(wake as *mut c_void)), WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn register(instance: isize, name: PCWSTR, proc: Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>, style: u32) {
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
        let class = WNDCLASSW {
            style: WNDCLASS_STYLES(style),
            lpfnWndProc: proc,
            hInstance: windows::Win32::Foundation::HINSTANCE(instance as *mut c_void),
            hCursor: cursor,
            lpszClassName: name,
            ..WNDCLASSW::default()
        };
        unsafe {
            let _ = RegisterClassW(&class);
        }
    }

    fn ui_dpi() -> &'static AtomicU32 {
        static DPI: AtomicU32 = AtomicU32::new(0);
        &DPI
    }

    fn set_ui_dpi(dpi: u32) {
        ui_dpi().store(dpi.max(96), Ordering::Relaxed);
    }

    fn ui_scale() -> f64 {
        let slot = ui_dpi();
        let mut dpi = slot.load(Ordering::Relaxed);
        if dpi == 0 {
            crate::wnd::dpi_aware();
            dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }.max(96);
            let _ = slot.compare_exchange(0, dpi, Ordering::Relaxed, Ordering::Relaxed);
            dpi = slot.load(Ordering::Relaxed).max(96);
        }
        f64::from(dpi) / 96.0
    }

    fn dip(v: i32) -> i32 {
        super::scale_px(v, ui_scale())
    }

    fn child(parent: HWND, instance: isize, class_name: &str, text: &str, style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: i32) -> Option<HWND> {
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                &HSTRING::from(class_name),
                &HSTRING::from(text),
                style,
                dip(x),
                dip(y),
                dip(w),
                dip(h),
                Some(parent),
                Some(HMENU(id as usize as *mut c_void)),
                Some(windows::Win32::Foundation::HINSTANCE(instance as *mut c_void)),
                None,
            )
            .ok()
            .map(|hwnd| {
                let font = GetStockObject(DEFAULT_GUI_FONT);
                if !font.is_invalid() {
                    let _ = SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                }
                hwnd
            })
        }
    }

    const fn popup_visible() -> windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE {
        windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x80000000 | 0x10000000)
    }

    use windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE as WindowStyle;
    const WINDOW_STYLE_EDIT: WindowStyle = WindowStyle(ES_AUTOHSCROLL as u32);

    fn talk_down() -> &'static AtomicBool {
        static DOWN: AtomicBool = AtomicBool::new(false);
        &DOWN
    }

    /// Right Ctrl, from the window thread. Drop removes the hook.
    struct InstalledTalkHook {
        keyboard: HHOOK,
    }

    impl Drop for InstalledTalkHook {
        fn drop(&mut self) {
            unsafe {
                let _ = UnhookWindowsHookEx(self.keyboard);
            }
        }
    }

    /// `WH_KEYBOARD_LL` for the Talk key only. Thread id 0 so it runs while
    /// another app is in front. No mouse hook and no SendInput.
    fn arm_talk_hook() -> Result<InstalledTalkHook, String> {
        let module = unsafe { GetModuleHandleW(None) }.map_err(|err| format!("talk hotkey: {err}"))?;
        let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(talk_keyboard_proc), Some(HINSTANCE(module.0)), 0) }
            .map_err(|err| format!("talk hotkey: {err}"))?;
        Ok(InstalledTalkHook { keyboard })
    }

    fn talk_key_held() -> &'static AtomicBool {
        static HELD: AtomicBool = AtomicBool::new(false);
        &HELD
    }

    /// Swallow the Talk key. Return 1 and skip `CallNextHookEx`, so the
    /// foreground app does not receive it. Any other key is passed on.
    unsafe extern "system" fn talk_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let action = super::talk_hook(super::TalkKey {
                message: wparam.0 as u32,
                vk: info.vkCode,
                extended: info.flags.0 & super::TALK_EXTENDED != 0,
                foreground: false,
                injected: info.dwExtraInfo == freefall_client_core::safety::EVENT_TAG as usize,
                was_down: talk_key_held().load(Ordering::Relaxed),
            });
            if action.swallow {
                if let Some(down) = action.edge {
                    talk_key_held().store(down, Ordering::Relaxed);
                    post_talk(down);
                }
                return LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_WAKE => {
                drain(hwnd);
                LRESULT(0)
            }
            WM_TRAY => {
                let mouse = lparam.0 as u32;
                if mouse == WM_RBUTTONUP || mouse == WM_LBUTTONUP {
                    show_menu(hwnd);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xffff) as u32;
                on_command(hwnd, id);
                LRESULT(0)
            }
            WM_PAINT => {
                unsafe {
                    let mut paint = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut paint);
                    crate::paint::paint(hdc, &snap_of(hwnd), ui_scale(), ask_focused());
                    let _ = EndPaint(hwnd, &paint);
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN => {
                on_down(hwnd, lparam.0);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                on_up();
                redraw(hwnd);
                LRESULT(0)
            }
            0x0133 => {
                let brush = crate::paint::prepare_edit(HDC(wparam.0 as *mut c_void));
                LRESULT(brush.0 as isize)
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // 0x02E0. Keep the new origin and lay the popover out again at the new scale.
            0x02E0 => {
                set_ui_dpi((wparam.0 as u32) & 0xffff);
                let rect = unsafe { *(lparam.0 as *const RECT) };
                let _ = unsafe { SetWindowPos(hwnd, None, rect.left, rect.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) };
                place(hwnd);
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn drain(hwnd: HWND) {
        let notes: Vec<UiMsg> = queue().lock().unwrap_or_else(|p| p.into_inner()).drain(..).collect();
        for note in notes {
            match note {
                UiMsg::Say(text) => {
                    // Live speaks with the model's audio. Show the line instead of
                    // talking over it. Otherwise `say` is spoken, as before.
                    if view().lock().unwrap_or_else(|p| p.into_inner()).live {
                        remember_caption(hwnd, &text);
                    } else if let Err(err) = speak(&text) {
                        remember_caption(hwnd, &err);
                    } else {
                        let changed = {
                            let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
                            crate::face::drop_spent_caption(&mut state.caption)
                        };
                        if changed {
                            redraw(hwnd);
                        }
                    }
                }
                UiMsg::StopSpeech => stop_speech(),
                UiMsg::Status(text) => remember_status(hwnd, &text),
                UiMsg::Mode(mode) => {
                    view().lock().unwrap_or_else(|p| p.into_inner()).mode = mode;
                    redraw(hwnd);
                }
                UiMsg::Transcript(text) => remember_caption(hwnd, &text),
                UiMsg::Tasks(rows) => {
                    let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
                    let busy = rows.iter().any(|row| row.state == "active");
                    state.phase = crate::face::phase_after_tasks(&state.phase, busy);
                    state.tasks = rows;
                    drop(state);
                    place(hwnd);
                }
                UiMsg::Blocks(lines) => {
                    view().lock().unwrap_or_else(|p| p.into_inner()).blocks = lines;
                    place(hwnd);
                }
                UiMsg::Clocks(lines) => {
                    let before = layout_height(&snap_of(hwnd));
                    view().lock().unwrap_or_else(|p| p.into_inner()).clocks = lines;
                    if layout_height(&snap_of(hwnd)) != before {
                        place(hwnd);
                    } else {
                        redraw(hwnd);
                    }
                }
                UiMsg::Phase(text) => {
                    let mic = {
                        let state = view().lock().unwrap_or_else(|p| p.into_inner());
                        talk_down().load(Ordering::Relaxed) || talk_key_held().load(Ordering::Relaxed) || state.live
                    };
                    // Transcription runs after Talk is released, so the header
                    // rule that hides this line once the mic is up would drop
                    // the only copy of the failure.
                    if let Some(banner) = super::transcribe_banner(&text, mic) {
                        remember_caption(hwnd, banner);
                    }
                    let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
                    let busy = state.tasks.iter().any(|row| row.state == "active");
                    state.phase = crate::face::stored_phase(&text, mic, busy);
                    drop(state);
                    redraw(hwnd);
                }
                UiMsg::Live(on) => {
                    view().lock().unwrap_or_else(|p| p.into_inner()).live = on;
                    if on {
                        let _ = with_speaker(|speaker| speaker.stop());
                    }
                    redraw(hwnd);
                }
                UiMsg::Point(x, y) => {
                    let mut view = view().lock().unwrap_or_else(|p| p.into_inner());
                    view.dot = Some((x, y, Instant::now()));
                    let overlay = view.overlay;
                    let marks = view.marks.clone();
                    let dot = view.dot;
                    drop(view);
                    paint(overlay, &marks, dot);
                }
                UiMsg::Ink(ink) => apply_ink(ink),
                UiMsg::Confirm { summary, seconds, reply } => {
                    show_confirm(crate::face::confirm_title(current_lang(), &summary, seconds), reply)
                }
            }
        }
    }

    fn apply_ink(ink: InkDraw) {
        let mut view = view().lock().unwrap_or_else(|p| p.into_inner());
        if ink.shape == "clear" {
            view.marks.clear();
        } else {
            let until = ink.ttl_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
            view.marks.push(Mark { shape: ink.shape.clone(), nums: ink_nums(&ink), until });
            view.marks.retain(|mark| mark.until.is_none_or(|t| t > Instant::now()));
        }
        let overlay = view.overlay;
        let marks = view.marks.clone();
        let dot = view.dot;
        drop(view);
        paint(overlay, &marks, dot);
    }

    fn ink_nums(ink: &InkDraw) -> Vec<f64> {
        super::ink_mark(ink)
    }

    fn on_command(hwnd: HWND, id: u32) {
        match id {
            x if x == ID_GO as u32 => {
                if let Some(text) = read_ask(hwnd) {
                    if !text.is_empty() {
                        push_cmd(WorkerCmd::Ask(text));
                    }
                }
            }
            ID_DRY => switch(hwnd, Mode::DryRun, false),
            ID_BACKGROUND => switch(hwnd, Mode::Background, false),
            ID_DRIVE => {
                if allow_drive(hwnd) {
                    switch(hwnd, Mode::Drive, true);
                }
            }
            ID_GUIDE => switch(hwnd, Mode::Guide, false),
            ID_LIVE => {
                let on = {
                    let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
                    state.live = super::toggled_live(state.live);
                    state.live
                };
                push_cmd(WorkerCmd::Live(on));
            }
            ID_SCREEN => {
                hide_bind();
                choose_scope(None);
            }
            ID_PRIVATE => show_bind(),
            ID_QUIT => unsafe {
                let _ = DestroyWindow(hwnd);
            },
            x if x == ID_NOW as u32 => answer_confirm(true),
            x if x == ID_CANCEL as u32 => answer_confirm(false),
            _ => {}
        }
    }

    fn switch(hwnd: HWND, mode: Mode, consent: bool) {
        view().lock().unwrap_or_else(|p| p.into_inner()).mode = mode;
        push_cmd(WorkerCmd::Mode(mode, consent));
        redraw(hwnd);
    }

    fn allow_drive(hwnd: HWND) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::IDYES;
        let answer = unsafe {
            MessageBoxW(
                Some(hwnd),
                &HSTRING::from(crate::face::drive_warning(current_lang())),
                &HSTRING::from("Freefall"),
                MB_YESNO | MB_ICONWARNING,
            )
        };
        answer == IDYES
    }

    fn read_text(hwnd: HWND, id: i32) -> Option<String> {
        let child = child_of(hwnd, id)?;
        let len = unsafe { GetWindowTextLengthW(child) };
        let mut buf = vec![0u16; len as usize + 1];
        let n = unsafe { GetWindowTextW(child, &mut buf) };
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }

    fn read_ask(hwnd: HWND) -> Option<String> {
        read_text(hwnd, ID_ASK)
    }

    fn child_of(parent: HWND, id: i32) -> Option<HWND> {
        use windows::Win32::UI::WindowsAndMessaging::GetDlgItem;
        unsafe { GetDlgItem(Some(parent), id) }.ok()
    }

    fn show_menu(hwnd: HWND) {
        let (mode, private_name, live, lang) = {
            let view = view().lock().unwrap_or_else(|p| p.into_inner());
            (view.mode, view.private.clone(), view.live, view.lang)
        };
        unsafe {
            let Some(menu) = CreatePopupMenu().ok() else { return };
            let item = |id: u32, label: &str, on: bool| {
                let flags = if on { MF_STRING | MF_CHECKED } else { MF_STRING };
                let _ = AppendMenuW(menu, flags, id as usize, &HSTRING::from(label));
            };
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, ID_TALK_HINT as usize, &HSTRING::from(super::tray_tip(lang)));
            item(ID_DRY, crate::face::mode_title(Mode::DryRun, lang), mode == Mode::DryRun);
            item(ID_BACKGROUND, crate::face::mode_title(Mode::Background, lang), mode == Mode::Background);
            item(ID_DRIVE, crate::face::mode_title(Mode::Drive, lang), mode == Mode::Drive);
            item(ID_GUIDE, crate::face::mode_title(Mode::Guide, lang), mode == Mode::Guide);
            item(ID_LIVE, "Live", live);
            item(ID_SCREEN, crate::face::text_whole_screen(lang), private_name.is_none());
            let private_label = crate::face::text_choose(lang, private_name.as_deref());
            item(ID_PRIVATE, &private_label, private_name.is_some());
            item(ID_QUIT, crate::face::text_quit(lang), false);
            let _ = SetForegroundWindow(hwnd);
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, cursor.x, cursor.y, Some(0), hwnd, None);
            // Without this, the next click outside the menu does not dismiss it.
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }

    fn show_confirm(summary: String, reply: Sender<bool>) {
        let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(previous) = state.confirm_reply.take() {
            let _ = previous.send(false);
        }
        state.confirm_reply = Some(reply);
        let existing = state.confirm_hwnd;
        drop(state);
        if existing != 0 {
            set_title(HWND(existing as *mut c_void), &summary);
            unsafe {
                let _ = ShowWindow(HWND(existing as *mut c_void), SW_SHOW);
            }
            return;
        }
        let instance = unsafe { GetModuleHandleW(None) }.map(|m| m.0 as isize).unwrap_or(0);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("FreefallConfirm"),
                &HSTRING::from(&summary),
                WS_OVERLAPPED | WS_CAPTION | WS_VISIBLE,
                dip(120),
                dip(160),
                dip(420),
                dip(110),
                None,
                None,
                Some(windows::Win32::Foundation::HINSTANCE(instance as *mut c_void)),
                None,
            )
        };
        if let Ok(hwnd) = hwnd {
            let lang = current_lang();
            let _ = child(hwnd, instance, "BUTTON", crate::face::text_now_button(lang), WS_CHILD | WS_VISIBLE, 220, 16, 80, 28, ID_NOW);
            let _ = child(hwnd, instance, "BUTTON", crate::face::text_cancel(lang), WS_CHILD | WS_VISIBLE, 310, 16, 80, 28, ID_CANCEL);
            view().lock().unwrap_or_else(|p| p.into_inner()).confirm_hwnd = hwnd.0 as isize;
        } else {
            answer_confirm(false);
        }
    }

    fn answer_confirm(approved: bool) {
        let reply = view().lock().unwrap_or_else(|p| p.into_inner()).confirm_reply.take();
        if let Some(reply) = reply {
            let _ = reply.send(approved);
        }
        let hwnd = view().lock().unwrap_or_else(|p| p.into_inner()).confirm_hwnd;
        if hwnd != 0 {
            unsafe {
                let _ = ShowWindow(HWND(hwnd as *mut c_void), windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
            }
        }
    }

    unsafe extern "system" fn confirm_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_COMMAND {
            let id = (wparam.0 & 0xffff) as u32;
            if id == ID_NOW as u32 {
                answer_confirm(true);
            } else if id == ID_CANCEL as u32 {
                answer_confirm(false);
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            answer_confirm(false);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Remember the capture choice and restart the session on it.
    fn choose_scope(private: Option<String>) {
        view().lock().unwrap_or_else(|p| p.into_inner()).private = private.clone();
        push_cmd(WorkerCmd::Scope(private));
        let raw = main_hwnd().load(Ordering::Relaxed);
        if raw != 0 {
            redraw(HWND(raw as *mut c_void));
        }
    }

    fn hide_bind() {
        let hwnd = view().lock().unwrap_or_else(|p| p.into_inner()).bind_hwnd;
        if hwnd != 0 {
            unsafe {
                let _ = ShowWindow(HWND(hwnd as *mut c_void), windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
            }
        }
    }

    /// Ask for the one app Private mode binds. Cancel leaves the current scope.
    fn show_bind() {
        let (existing, current) = {
            let state = view().lock().unwrap_or_else(|p| p.into_inner());
            (state.bind_hwnd, state.private.clone().unwrap_or_default())
        };
        if existing != 0 {
            let hwnd = HWND(existing as *mut c_void);
            set_title(hwnd, crate::face::text_private(current_lang()));
            if let Some(edit) = child_of(hwnd, ID_APP) {
                set_title(edit, &current);
            }
            raise_bind(hwnd);
            return;
        }
        let instance = unsafe { GetModuleHandleW(None) }.map(|m| m.0 as isize).unwrap_or(0);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("FreefallBind"),
                &HSTRING::from(crate::face::text_private(current_lang())),
                WS_OVERLAPPED | WS_CAPTION | WS_VISIBLE,
                dip(120),
                dip(280),
                dip(420),
                dip(160),
                None,
                None,
                Some(windows::Win32::Foundation::HINSTANCE(instance as *mut c_void)),
                None,
            )
        };
        let Ok(hwnd) = hwnd else { return };
        let lang = current_lang();
        let _ = child(hwnd, instance, "STATIC", crate::face::text_bind_label(lang), WS_CHILD | WS_VISIBLE, 12, 12, 380, 20, ID_BIND_LABEL);
        let _ = child(
            hwnd,
            instance,
            "EDIT",
            &current,
            WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE_EDIT,
            12,
            36,
            380,
            24,
            ID_APP,
        );
        let _ = child(hwnd, instance, "BUTTON", crate::face::text_bind(lang), WS_CHILD | WS_VISIBLE, 220, 76, 80, 28, ID_BIND_OK);
        let _ = child(hwnd, instance, "BUTTON", crate::face::text_cancel(lang), WS_CHILD | WS_VISIBLE, 310, 76, 80, 28, ID_BIND_CANCEL);
        view().lock().unwrap_or_else(|p| p.into_inner()).bind_hwnd = hwnd.0 as isize;
        raise_bind(hwnd);
    }

    fn raise_bind(hwnd: HWND) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    fn accept_bind(hwnd: HWND) {
        let Some(text) = read_text(hwnd, ID_APP) else { return };
        let name = text.trim().to_string();
        if name.is_empty() {
            set_title(hwnd, crate::face::text_type_app(current_lang()));
            return;
        }
        hide_bind();
        choose_scope(Some(name));
    }

    unsafe extern "system" fn bind_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_COMMAND {
            let id = (wparam.0 & 0xffff) as u32;
            if id == ID_BIND_OK as u32 {
                accept_bind(hwnd);
            } else if id == ID_BIND_CANCEL as u32 {
                hide_bind();
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            view().lock().unwrap_or_else(|p| p.into_inner()).bind_hwnd = 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    thread_local! {
        static SPEAKER: RefCell<Option<Speaker>> = const { RefCell::new(None) };
    }

    fn with_speaker<T>(f: impl FnOnce(&Speaker) -> Result<T, String>) -> Result<T, String> {
        SPEAKER.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(Speaker::new()?);
            }
            match slot.as_ref() {
                Some(speaker) => f(speaker),
                None => Err("speech: could not start".into()),
            }
        })
    }

    fn speak(text: &str) -> Result<(), String> {
        with_speaker(|speaker| speaker.say(text))
    }

    fn stop_speech() {
        stop_voice();
        let _ = with_speaker(|speaker| speaker.stop());
    }

    fn system_dark() -> bool {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut u8, len: *mut u32) -> i32;
        }
        let sub: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0".encode_utf16().collect();
        let name: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
        let mut data = 1u32;
        let mut len = 4u32;
        let err = unsafe { RegGetValueW(0x8000_0001u32 as isize, sub.as_ptr(), name.as_ptr(), 0xffff, std::ptr::null_mut(), &mut data as *mut u32 as *mut u8, &mut len) };
        err == 0 && data == 0
    }

    fn remember_status(hwnd: HWND, text: &str) {
        {
            let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
            let mut conn = crate::face::Connection {
                link: state.link,
                problem: std::mem::take(&mut state.problem),
                caption: std::mem::take(&mut state.caption),
            };
            crate::face::apply_connection(&mut conn, text);
            state.link = conn.link;
            state.problem = conn.problem;
            state.caption = conn.caption;
        }
        place(hwnd);
    }

    fn remember_caption(hwnd: HWND, text: &str) {
        // A ready link with an empty caption uses the 32px sending row. A caption
        // replaces that with the 36px problem row, and the ask field is placed
        // under the row. Same-height updates, including a caption while the link
        // is not ready, only need a redraw.
        let before = layout_height(&snap_of(hwnd));
        view().lock().unwrap_or_else(|p| p.into_inner()).caption = text.to_string();
        if layout_height(&snap_of(hwnd)) != before {
            place(hwnd);
        } else {
            redraw(hwnd);
        }
    }

    fn layout_height(snap: &crate::face::Snap) -> i32 {
        match crate::face::layout(snap) {
            crate::face::Frame::Popover(view) => view.height,
            crate::face::Frame::History(view) | crate::face::Frame::Settings(view) => view.height,
        }
    }

    fn snap_of(_hwnd: HWND) -> crate::face::Snap {
        let state = view().lock().unwrap_or_else(|p| p.into_inner());
        crate::face::Snap {
            link: state.link,
            problem: state.problem.clone(),
            caption: state.caption.clone(),
            phase: state.phase.clone(),
            live: state.live,
            listening: talk_down().load(Ordering::Relaxed) || talk_key_held().load(Ordering::Relaxed),
            mode: state.mode,
            private_app: state.private.clone(),
            tasks: state
                .tasks
                .iter()
                .map(|row| crate::face::TaskFace { title: row.title.clone(), state: row.state.clone(), notes: row.notes.clone() })
                .collect(),
            blocks: state.blocks.clone(),
            clocks: state.clocks.clone(),
            page: state.page,
            lang: state.lang,
        }
    }

    fn ask_window() -> Option<HWND> {
        let raw = view().lock().unwrap_or_else(|p| p.into_inner()).ask;
        if raw == 0 { None } else { Some(HWND(raw as *mut c_void)) }
    }

    fn place(hwnd: HWND) {
        let frame = crate::face::layout(&snap_of(hwnd));
        let (w, h) = match &frame {
            crate::face::Frame::Popover(view) => (view.width, view.height),
            crate::face::Frame::History(view) | crate::face::Frame::Settings(view) => (view.width, view.height),
        };
        unsafe {
            let _ = SetWindowPos(hwnd, None, 0, 0, dip(w), dip(h), SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if let Some(edit) = ask_window() {
            if let crate::face::Frame::Popover(view) = &frame {
                unsafe {
                    let _ = SetWindowPos(
                        edit,
                        None,
                        dip(view.edit.x),
                        dip(view.edit.y),
                        dip(view.edit.w),
                        dip(view.edit.h),
                        SWP_NOZORDER | SWP_SHOWWINDOW,
                    );
                }
            } else {
                unsafe {
                    let _ = ShowWindow(edit, SW_HIDE);
                }
            }
        }
        let settings = match &frame {
            crate::face::Frame::Settings(view) => Some((view.model, view.key)),
            _ => None,
        };
        move_secret(model_window(), settings.map(|pair| pair.0));
        move_secret(key_window(), settings.map(|pair| pair.1));
        redraw(hwnd);
    }

    fn move_secret(edit: Option<HWND>, slot: Option<crate::face::Px>) {
        let Some(edit) = edit else { return };
        unsafe {
            if let Some(rect) = slot {
                let _ = SetWindowPos(edit, None, dip(rect.x), dip(rect.y), dip(rect.w), dip(rect.h), SWP_NOZORDER | SWP_SHOWWINDOW);
            } else {
                let _ = ShowWindow(edit, SW_HIDE);
            }
        }
    }

    fn model_window() -> Option<HWND> {
        let raw = view().lock().unwrap_or_else(|p| p.into_inner()).model_edit;
        if raw == 0 { None } else { Some(HWND(raw as *mut c_void)) }
    }

    fn key_window() -> Option<HWND> {
        let raw = view().lock().unwrap_or_else(|p| p.into_inner()).key_edit;
        if raw == 0 { None } else { Some(HWND(raw as *mut c_void)) }
    }

    fn redraw(hwnd: HWND) {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    fn logical(lparam: isize) -> (i32, i32) {
        let x = (lparam & 0xffff) as i16 as i32;
        let y = ((lparam >> 16) & 0xffff) as i16 as i32;
        let scale = ui_scale();
        ((x as f64 / scale).round() as i32, (y as f64 / scale).round() as i32)
    }

    fn on_down(hwnd: HWND, lparam: isize) {
        use crate::face::{Hit, Page};
        let (x, y) = logical(lparam);
        let hit = crate::paint::hit_at(&snap_of(hwnd), x, y);
        match hit {
            Hit::Drag => unsafe {
                let _ = ReleaseCapture();
                let _ = SendMessageW(hwnd, 0x00A1, Some(WPARAM(2)), Some(LPARAM(0)));
            },
            Hit::Mic => {
                unsafe {
                    SetCapture(hwnd);
                }
                talk_down().store(true, Ordering::Relaxed);
                post_talk(true);
                redraw(hwnd);
            }
            Hit::Field => {
                if let Some(edit) = ask_window() {
                    unsafe {
                        SetFocus(edit);
                    }
                }
            }
            Hit::Live => {
                let on = {
                    let mut state = view().lock().unwrap_or_else(|p| p.into_inner());
                    state.live = !state.live;
                    state.live
                };
                push_cmd(WorkerCmd::Live(on));
                redraw(hwnd);
            }
            Hit::Mode(mode) => {
                if mode == Mode::Drive {
                    if allow_drive(hwnd) {
                        switch(hwnd, mode, true);
                    }
                } else {
                    switch(hwnd, mode, false);
                }
            }
            Hit::Stop => push_cmd(WorkerCmd::Stop),
            Hit::History | Hit::SeeAll => {
                view().lock().unwrap_or_else(|p| p.into_inner()).page = Page::History;
                place(hwnd);
            }
            Hit::Gear | Hit::Settings => open_settings(hwnd),
            Hit::SaveModel => save_model(hwnd),
            Hit::Quit => unsafe {
                let _ = DestroyWindow(hwnd);
            },
            Hit::Back => {
                view().lock().unwrap_or_else(|p| p.into_inner()).page = Page::Popover;
                place(hwnd);
            }
            Hit::Screen => {
                hide_bind();
                choose_scope(None);
            }
            Hit::ChooseApp => show_bind(),
            Hit::Lang(lang) => {
                view().lock().unwrap_or_else(|p| p.into_inner()).lang = lang;
                super::store_lang(lang);
                update_tray_tip(hwnd);
                if let Some(edit) = ask_window() {
                    unsafe {
                        let _ = InvalidateRect(Some(edit), None, false);
                    }
                }
                redraw(hwnd);
            }
            Hit::None => {}
        }
    }

    fn on_up() {
        if talk_down().swap(false, Ordering::Relaxed) {
            post_talk(false);
            unsafe {
                ReleaseCapture();
            }
        }
    }

    fn ask_focused() -> bool {
        let Some(edit) = ask_window() else { return false };
        unsafe { GetFocus() == edit }
    }

    fn ask_prev() -> &'static AtomicIsize {
        static PREV: AtomicIsize = AtomicIsize::new(0);
        &PREV
    }

    fn subclass_ask(edit: HWND) {
        unsafe {
            let previous = SetWindowLongPtrW(edit, GWLP_WNDPROC, ask_proc as *const () as usize as isize);
            ask_prev().store(previous, Ordering::Relaxed);
        }
    }

    /// The stock edit ignores `EM_SETCUEBANNER` unless common controls 6 is
    /// active. This process has no such manifest, so a successful banner is
    /// the only case that already draws the placeholder.
    fn ask_kept_cue(hwnd: HWND) -> bool {
        let mut buf = [0u16; 4];
        unsafe {
            let _ = SendMessageW(hwnd, 0x1502, Some(WPARAM(buf.as_mut_ptr() as usize)), Some(LPARAM(buf.len() as isize)));
        }
        buf[0] != 0
    }

    fn paint_ask_placeholder(hwnd: HWND) {
        let colors = crate::face::palette(crate::paint::is_dark());
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            if !hdc.0.is_null() {
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                if rect.right > rect.left && rect.bottom > rect.top {
                    let brush = CreateSolidBrush(bgr(colors.sunken));
                    FillRect(hdc, &rect, brush);
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                    let margins = SendMessageW(hwnd, 0x00D4, None, None).0 as u32;
                    rect.left += ((margins & 0xffff) as i32).max(1);
                    let mut wide: Vec<u16> = crate::face::ask_placeholder(current_lang()).encode_utf16().collect();
                    let font = SendMessageW(hwnd, WM_GETFONT, None, None);
                    let old = if font.0 != 0 { SelectObject(hdc, HGDIOBJ(font.0 as *mut c_void)) } else { HGDIOBJ(std::ptr::null_mut()) };
                    SetTextColor(hdc, bgr(colors.ink3));
                    SetBkMode(hdc, TRANSPARENT);
                    let _ = DrawTextW(hdc, &mut wide, &mut rect, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
                    if font.0 != 0 {
                        let _ = SelectObject(hdc, old);
                    }
                }
            }
            let _ = EndPaint(hwnd, &paint);
        }
    }

    fn bgr(rgb: u32) -> COLORREF {
        let r = (rgb >> 16) & 0xff;
        let g = (rgb >> 8) & 0xff;
        let b = rgb & 0xff;
        COLORREF((b << 16) | (g << 8) | r)
    }

    const WM_GETFONT: u32 = 0x0031;

    unsafe extern "system" fn ask_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == 0x0100 && wparam.0 == 0x0D {
            if let Ok(parent) = unsafe { GetParent(hwnd) } {
                submit_ask(parent);
            }
            return LRESULT(0);
        }
        if msg == 0x0102 && wparam.0 == 0x0D {
            return LRESULT(0);
        }
        if msg == WM_PAINT && unsafe { GetWindowTextLengthW(hwnd) } == 0 && !ask_kept_cue(hwnd) {
            paint_ask_placeholder(hwnd);
            return LRESULT(0);
        }
        let previous = ask_prev().load(Ordering::Relaxed);
        unsafe {
            if previous == 0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let call = std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(previous);
            CallWindowProcW(Some(call), hwnd, msg, wparam, lparam)
        }
    }

    fn submit_ask(hwnd: HWND) {
        if let Some(text) = read_ask(hwnd) {
            let text = text.trim().to_string();
            if !text.is_empty() {
                push_cmd(WorkerCmd::Ask(text));
            }
        }
    }

    unsafe extern "system" {
        fn SetFocus(hwnd: HWND) -> HWND;
        fn GetFocus() -> HWND;
        fn SetCapture(hwnd: HWND) -> HWND;
        fn ReleaseCapture() -> i32;
    }

    fn set_title(hwnd: HWND, text: &str) {
        use windows::Win32::UI::WindowsAndMessaging::SetWindowTextW;
        unsafe {
            let _ = SetWindowTextW(hwnd, &HSTRING::from(text));
        }
    }

    fn tray_tip_wide() -> [u16; 128] {
        let mut tip = [0u16; 128];
        for (i, unit) in super::tray_tip(current_lang()).encode_utf16().take(127).enumerate() {
            tip[i] = unit;
        }
        tip
    }

    fn add_tray(hwnd: HWND) {
        let tip = tray_tip_wide();
        let icon = unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() };
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icon,
            szTip: tip,
            ..NOTIFYICONDATAW::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &mut data);
        }
    }

    fn update_tray_tip(hwnd: HWND) {
        let tip = tray_tip_wide();
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            uFlags: NIF_TIP,
            szTip: tip,
            ..NOTIFYICONDATAW::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &mut data);
        }
    }

    fn remove_tray(hwnd: HWND) {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            ..NOTIFYICONDATAW::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &mut data);
        }
    }

    fn paint(overlay: isize, marks: &[Mark], dot: Option<(f64, f64, Instant)>) {
        if overlay == 0 {
            return;
        }
        use windows::Win32::UI::WindowsAndMessaging::{SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, GetSystemMetrics};
        let (origin_x, origin_y, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        // One 8K display, or four 4K displays, is about 33 million physical
        // pixels. Above that the metrics are not a desktop we can paint.
        if width <= 0 || height <= 0 || width as i64 * height as i64 > 48_000_000 {
            return;
        }
        let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        let mut draw = |x: i32, y: i32, color: [u8; 4]| {
            let lx = x - origin_x;
            let ly = y - origin_y;
            if lx < 0 || ly < 0 || lx >= width || ly >= height {
                return;
            }
            let at = ((ly as usize * width as usize) + lx as usize) * 4;
            pixels[at..at + 4].copy_from_slice(&super::premul_bgra(color));
        };
        for mark in marks {
            if mark.until.is_some_and(|t| t <= Instant::now()) {
                continue;
            }
            stroke(&mark.shape, &mark.nums, &mut draw);
        }
        if let Some((x, y, at)) = dot {
            if at.elapsed() < Duration::from_secs(3) {
                disk(x as i32, y as i32, 10, [40, 140, 255, 210], &mut draw);
            }
        }
        present(overlay, origin_x, origin_y, width, height, &pixels);
    }

    fn stroke(shape: &str, nums: &[f64], draw: &mut dyn FnMut(i32, i32, [u8; 4])) {
        let color = [40u8, 140, 255, 220];
        match (shape, nums) {
            ("circle", [x, y, r, ..]) => ring(*x as i32, *y as i32, *r as i32, color, draw),
            ("highlight" | "rect", [x, y, w, h, ..]) => frame(*x as i32, *y as i32, *w as i32, *h as i32, color, draw),
            ("arrow" | "line", [x1, y1, x2, y2, ..]) => line(*x1 as i32, *y1 as i32, *x2 as i32, *y2 as i32, color, draw),
            ("point" | "text", [x, y, ..]) => disk(*x as i32, *y as i32, 8, color, draw),
            _ => {}
        }
    }

    fn disk(cx: i32, cy: i32, r: i32, color: [u8; 4], draw: &mut dyn FnMut(i32, i32, [u8; 4])) {
        let r = r.max(1);
        for y in -r..=r {
            for x in -r..=r {
                if x * x + y * y <= r * r {
                    draw(cx + x, cy + y, color);
                }
            }
        }
    }

    fn ring(cx: i32, cy: i32, r: i32, color: [u8; 4], draw: &mut dyn FnMut(i32, i32, [u8; 4])) {
        let r = r.max(2);
        for y in -r..=r {
            for x in -r..=r {
                let d = x * x + y * y;
                if d <= r * r && d >= (r - 2) * (r - 2) {
                    draw(cx + x, cy + y, color);
                }
            }
        }
    }

    fn frame(x: i32, y: i32, w: i32, h: i32, color: [u8; 4], draw: &mut dyn FnMut(i32, i32, [u8; 4])) {
        for t in 0..w.max(0) {
            draw(x + t, y, color);
            draw(x + t, y + h, color);
        }
        for t in 0..h.max(0) {
            draw(x, y + t, color);
            draw(x + w, y + t, color);
        }
    }

    fn line(x1: i32, y1: i32, x2: i32, y2: i32, color: [u8; 4], draw: &mut dyn FnMut(i32, i32, [u8; 4])) {
        let steps = (x2 - x1).abs().max((y2 - y1).abs()).max(1);
        for i in 0..=steps {
            let x = x1 + (x2 - x1) * i / steps;
            let y = y1 + (y2 - y1) * i / steps;
            disk(x, y, 2, color, draw);
        }
    }

    fn present(overlay: isize, x: i32, y: i32, w: i32, h: i32, pixels: &[u8]) {
        unsafe {
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..BITMAPINFOHEADER::default()
                },
                ..BITMAPINFO::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(mem);
                ReleaseDC(None, screen);
                return;
            };
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
            }
            let old = SelectObject(mem, HGDIOBJ(bitmap.0));
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let dst = POINT { x, y };
            let src = POINT { x: 0, y: 0 };
            let size = SIZE { cx: w, cy: h };
            let hwnd = HWND(overlay as *mut c_void);
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            let _ = windows::Win32::UI::WindowsAndMessaging::UpdateLayeredWindow(
                hwnd,
                Some(screen),
                Some(std::ptr::from_ref(&dst)),
                Some(std::ptr::from_ref(&size)),
                Some(mem),
                Some(std::ptr::from_ref(&src)),
                COLORREF(0),
                Some(std::ptr::from_ref(&blend)),
                ULW_ALPHA,
            );
            let _ = SelectObject(mem, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            let _ = info;
        }
    }

    #[cfg(test)]
    mod model_config {
        use super::saved_model_text;

        #[test]
        fn saving_a_hearing_vendor_writes_stt_and_other_vendors_do_not() {
            let deepseek = saved_model_text("provider = \"old\"\n", "deepseek:deepseek-flash");
            assert!(deepseek.contains("provider = \"deepseek:deepseek-flash\"\n"), "{deepseek}");
            assert!(deepseek.contains("decider = \"structured:deepseek:deepseek-flash\"\n"), "{deepseek}");
            assert!(deepseek.contains("stt = \"deepseek\"\n"), "{deepseek}");

            let openai = saved_model_text("", "openai:gpt-6-luna");
            assert!(openai.contains("stt = \"openai:gpt-4o-mini-transcribe\"\n"), "{openai}");

            let gemini = saved_model_text("", "gemini:gemini-3.1-flash-lite");
            assert!(gemini.contains("stt = \"gemini:gemini-3.5-flash-lite\"\n"), "{gemini}");

            let kept = saved_model_text(
                "stt = \"openai:gpt-4o-transcribe\"\n",
                "openrouter:google/gemini-3.1-flash-lite",
            );
            assert!(kept.contains("stt = \"openai:gpt-4o-transcribe\"\n"), "{kept}");
            assert!(!kept.contains("stt = \"deepseek\""));
            assert!(
                kept.contains("decider = \"structured:openrouter:google/gemini-3.1-flash-lite\"\n"),
                "{kept}"
            );

            let groq = saved_model_text("stt = \"deepseek\"\n", "groq:placeholder");
            assert!(groq.contains("stt = \"deepseek\"\n"), "{groq}");
            assert_eq!(groq.matches("stt = ").count(), 1, "{groq}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use freefall_client_core::transport::Transport;

    use super::{ConfirmStep, confirm_step, confirm_wait};

    #[test]
    fn a_confirm_waits_until_the_user_answers_or_the_countdown_ends() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(30);
        assert_eq!(confirm_step(None, start, deadline), ConfirmStep::Wait);
        assert_eq!(confirm_step(Some(Ok(true)), start, deadline), ConfirmStep::Reply(true));
        assert_eq!(confirm_step(Some(Ok(false)), start, deadline), ConfirmStep::Reply(false));
        assert_eq!(confirm_step(Some(Err(())), start, deadline), ConfirmStep::Reply(false));
        assert_eq!(confirm_step(None, deadline, deadline), ConfirmStep::Reply(false));
        assert_eq!(confirm_step(None, deadline + Duration::from_millis(1), deadline), ConfirmStep::Reply(false));
    }

    #[test]
    fn a_ready_caption_lowers_the_ask_field_with_the_banner() {
        use crate::face::{layout, Frame, Link, Snap};

        let mut ready = Snap::default();
        ready.link = Link::Ready;
        ready.problem.clear();
        let mut captioned = ready.clone();
        captioned.caption = "You: search for Jev".into();
        let Frame::Popover(open) = layout(&ready) else { panic!("popover") };
        let Frame::Popover(said) = layout(&captioned) else { panic!("popover") };
        assert_eq!(open.sending.map(|row| row.h), Some(32));
        assert_eq!(said.problem.map(|row| row.h), Some(36));
        assert_eq!(said.edit.y, open.edit.y + 4);
        assert_eq!(said.height, open.height + 4);

        let offline = Snap::default();
        let mut offline_said = offline.clone();
        offline_said.caption = "no frame yet".into();
        let Frame::Popover(before) = layout(&offline) else { panic!("popover") };
        let Frame::Popover(after) = layout(&offline_said) else { panic!("popover") };
        assert_eq!(after.edit.y, before.edit.y);
        assert_eq!(after.height, before.height);
    }

    #[test]
    fn the_bar_countdown_matches_the_deadline() {
        let now = Instant::now();
        let (shown, deadline) = confirm_wait(now, 30.0);
        assert_eq!(shown, 30.0);
        assert_eq!(deadline, now + Duration::from_secs(30));
        let (shown, deadline) = confirm_wait(now, 2.5);
        assert_eq!(shown, 2.5);
        assert_eq!(deadline, now + Duration::try_from_secs_f64(2.5).unwrap());
        for countdown in [0.0, 0.4, -8.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MAX] {
            let (shown, deadline) = confirm_wait(now, countdown);
            assert_eq!(shown, 1.0);
            assert_eq!(deadline, now + Duration::from_secs(1));
        }
    }

    fn ink(json: &str) -> freefall_client_core::protocol::InkDraw {
        let event = freefall_client_core::protocol::BrainEvent::parse(&format!(
            r#"{{"type":"ink.draw","data":{json}}}"#
        ))
        .unwrap_or_else(|err| panic!("{err}"));
        let freefall_client_core::protocol::BrainEvent::Ink(ink) = event else { panic!("not ink") };
        ink
    }

    #[test]
    fn ink_circles_use_the_box_and_overlay_pixels_are_premultiplied_bgra() {
        // Live find draws a 28px box around the point, not a radius at the corner.
        let found = ink(r#"{"shape":"circle","params":{"x":10,"y":20,"w":28,"h":28}}"#);
        assert_eq!(super::ink_mark(&found), vec![24.0, 34.0, 14.0]);
        let guide = ink(r#"{"shape":"circle","params":{"nums":[10,20,8]}}"#);
        assert_eq!(super::ink_mark(&guide), vec![10.0, 20.0, 8.0]);
        let radius = ink(r#"{"shape":"circle","params":{"x":5,"y":6,"r":7}}"#);
        assert_eq!(super::ink_mark(&radius), vec![5.0, 6.0, 7.0]);
        let arrow = ink(r#"{"shape":"arrow","params":{"x1":-40,"y1":5,"x2":10,"y2":6}}"#);
        assert_eq!(super::ink_mark(&arrow), vec![-40.0, 5.0, 10.0, 6.0]);
        assert_eq!(super::premul_bgra([255, 0, 0, 255]), [0, 0, 255, 255]);
        assert_eq!(super::premul_bgra([40, 140, 255, 210]), [210, 115, 33, 210]);
        assert_eq!(super::scale_px(24, 1.0), 24);
        assert_eq!(super::scale_px(24, 1.5), 36);
        assert_eq!(super::scale_px(11, 1.25), 14);
    }

    #[test]
    fn private_binds_one_app_and_names_only_that_app() {
        use freefall_client_core::fakes;
        use freefall_client_core::privacy::{CaptureScope, TargetBinding};
        use freefall_client_core::runner::FAKE_TARGET;

        use super::{frontmost_name, reported_frontmost, window_scope};

        let (found, _) = fakes::backends(Some(FAKE_TARGET));
        let scope = window_scope(Some("FixtureApp"), found.capture.as_ref()).unwrap();
        assert_eq!(scope, CaptureScope::Private { display: 1, binding: FAKE_TARGET, name: "FixtureApp".into() });
        let other = TargetBinding { pid: 7, start_time: 5 };
        assert_eq!(frontmost_name(&scope, Some(FAKE_TARGET)).as_deref(), Some("FixtureApp"));
        assert_eq!(frontmost_name(&scope, Some(other)), None);
        assert_eq!(frontmost_name(&scope, None), None);
        assert_eq!(reported_frontmost(&scope, Some(FAKE_TARGET)), Some(FAKE_TARGET));
        assert_eq!(reported_frontmost(&scope, Some(other)), None);
        assert_eq!(reported_frontmost(&scope, None), None);

        // Whole screen stays display 1 when Private is not chosen.
        let (screen, _) = fakes::backends(Some(FAKE_TARGET));
        let scope = window_scope(None, screen.capture.as_ref()).unwrap();
        assert_eq!(scope, CaptureScope::FullScreen { display: 1 });
        assert_eq!(frontmost_name(&scope, Some(FAKE_TARGET)), None);
        assert_eq!(frontmost_name(&scope, Some(other)), None);
        assert_eq!(reported_frontmost(&scope, Some(FAKE_TARGET)), Some(FAKE_TARGET));

        let (missing, _) = fakes::backends(None);
        let err = window_scope(Some("FixtureApp"), missing.capture.as_ref()).unwrap_err();
        assert!(err.contains("nothing is captured"), "{err}");
    }

    #[test]
    fn background_binds_notepad_from_the_request_and_skips_the_shell() {
        assert_eq!(super::named_background_app("在记事本里输入 freefall-live-1217，不要保存"), Some("notepad"));
        assert_eq!(super::named_background_app("type into Notepad.exe"), Some("notepad"));
        assert_eq!(super::named_background_app("scroll down"), None);
        let windows = [(4, "explorer.exe"), (9, "Freefall-windows.exe"), (20, "Notepad.exe")];
        assert_eq!(super::frontmost_normal_app(&windows, 9), Some("Notepad.exe"));
        assert_eq!(super::frontmost_normal_app(&[(4, "explorer.exe")], 9), None);
        let bound = super::background_bind_name("在记事本里输入 hi", |query| {
            assert_eq!(query, "notepad");
            Some("Notepad.exe".into())
        });
        assert_eq!(bound.as_deref(), Some("Notepad.exe"));
        assert_eq!(super::background_bind_name("在记事本里输入 hi", |_| None), None);
        let named = super::background_query(
            "关闭播放器",
            |query| {
                assert_eq!(query, "player.exe");
                Some("player.exe".into())
            },
            |_| Some("player.exe".into()),
        );
        assert_eq!(named.as_deref(), Some("player.exe"));
        // The named app is not on screen, so a different front window is not bound.
        assert_eq!(super::background_query("关闭播放器", |_| None, |_| Some("player.exe".into())), None);
        let notepad = super::background_query(
            "在记事本里输入 hi",
            |query| {
                assert_eq!(query, "notepad");
                Some("Notepad.exe".into())
            },
            |_| panic!("a request that names Notepad does not search the Start menu"),
        );
        assert_eq!(notepad.as_deref(), Some("Notepad.exe"));
    }

    #[test]
    fn the_window_starts_on_the_whole_screen_until_a_private_app_is_named() {
        use freefall_client_core::protocol::DEFAULT_BRAIN_URL;

        use super::app_args;

        let full = app_args(&[]).unwrap();
        assert_eq!(full.brain, DEFAULT_BRAIN_URL);
        assert_eq!(full.private, None);
        let bound = app_args(&[
            "--brain".into(),
            "ws://127.0.0.1:9/v1/session".into(),
            "--private".into(),
            "notepad".into(),
        ])
        .unwrap();
        assert_eq!(bound.brain, "ws://127.0.0.1:9/v1/session");
        assert_eq!(bound.private.as_deref(), Some("notepad"));
        assert!(app_args(&["--private".into()]).unwrap_err().contains("app name"));
        assert!(app_args(&["--brain".into()]).unwrap_err().contains("url"));
        assert!(app_args(&["--bogus".into()]).unwrap_err().contains("unknown argument"));
    }

    type WindowClient = freefall_client_core::Client<freefall_client_core::transport::MemTransport>;

    struct Script {
        t: freefall_client_core::transport::MemTransport,
    }

    impl Script {
        fn say(&mut self, text: &str) {
            self.t.send_text(text.to_string()).unwrap();
        }
        fn next(&mut self) -> String {
            match self.t.recv(Duration::from_secs(1)).unwrap() {
                Some(freefall_client_core::transport::Incoming::Text(text)) => text,
                other => panic!("expected text, got {other:?}"),
            }
        }
        fn pull(&mut self) -> Option<freefall_client_core::transport::Incoming> {
            self.t.recv(Duration::from_millis(1)).unwrap()
        }
    }

    /// A window session against the in-memory brain. Nothing on this machine is captured.
    fn connect(private: bool) -> (WindowClient, Script) {
        use freefall_client_core::fakes;
        use freefall_client_core::privacy::CaptureScope;
        use freefall_client_core::protocol::Mode;
        use freefall_client_core::runner::FAKE_TARGET;
        use freefall_client_core::transport::mem_pair;
        use freefall_client_core::Client;

        let (client_end, brain_end) = mem_pair();
        let (backends, _) = fakes::backends(private.then_some(FAKE_TARGET));
        let scope = if private {
            CaptureScope::Private { display: 1, binding: FAKE_TARGET, name: "FixtureApp".into() }
        } else {
            CaptureScope::FullScreen { display: 1 }
        };
        let mut script = Script { t: brain_end };
        script.say(
            r#"{"type":"session.created","id":"evt_b","session":"s_1","ts":1,"data":{"session":"s_1","brain":"freefall/0.2"}}"#,
        );
        let mut client = Client::new(super::window_config(Mode::DryRun, false, scope), client_end, backends);
        client.start(Duration::from_secs(1)).unwrap();
        (client, script)
    }

    fn only(client: &mut WindowClient) -> freefall_client_core::session::UiNote {
        let mut notes = client.take_notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        notes.pop().unwrap()
    }

    #[test]
    fn the_window_advertises_live_and_the_tray_sends_start_and_stop() {
        use freefall_client_core::session::ClientConfig;

        assert!(!ClientConfig::new(crate::CLIENT_NAME).live);
        let (mut client, mut script) = connect(false);
        let create = script.next();
        assert!(create.contains(r#""capabilities":["ax.query","live","voice.out"]"#), "{create}");
        assert!(!create.contains("ax.elements"), "{create}");
        assert!(create.contains(&format!(r#""client":"{}""#, crate::CLIENT_NAME)), "{create}");

        let (bound, mut bound_script) = connect(true);
        let bound_create = bound_script.next();
        assert!(
            bound_create.contains(r#""capabilities":["ax.query","ax.elements","live","voice.out"]"#),
            "{bound_create}"
        );
        drop(bound);

        let mut on = false;
        on = super::toggled_live(on);
        super::send_live(&mut client, on).unwrap();
        let start = script.next();
        assert!(start.contains(r#""type":"live.start""#), "{start}");
        assert!(start.contains(r#""data":{}"#), "{start}");
        assert!(!start.contains("provider"), "{start}");

        on = super::toggled_live(on);
        assert!(!on);
        super::send_live(&mut client, on).unwrap();
        let stop = script.next();
        assert!(stop.contains(r#""type":"live.stop""#), "{stop}");
        assert!(stop.contains(r#""data":{}"#), "{stop}");
    }

    #[test]
    fn a_live_transcript_is_shown_and_live_events_are_not_ignored() {
        use freefall_client_core::session::UiNote;

        use super::{present, Present};

        let (mut client, mut script) = connect(false);
        let _ = script.next();

        script.say(
            r#"{"type":"live.transcript","id":"e","session":"s_1","ts":1,"data":{"role":"user","text":"search for Jev","final":false}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Caption("You: search for Jev".into())]);

        script.say(
            r#"{"type":"live.transcript","id":"e","session":"s_1","ts":1,"data":{"role":"agent","text":"Opening the search field","final":false}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Caption("Freefall: Opening the search field".into())]);

        script.say(r#"{"type":"live.activity","id":"e","session":"s_1","ts":1,"data":{"who":"user","active":true}}"#);
        client.pump(Duration::from_secs(1)).unwrap();
        let note = only(&mut client);
        assert!(matches!(note, UiNote::Activity(ref a) if a.who == "user" && a.active && a.interrupted.is_none()));
        assert!(present(note).is_empty());

        script.say(
            r#"{"type":"live.activity","id":"e","session":"s_1","ts":1,"data":{"who":"agent","active":false,"interrupted":true}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::StopVoice]);

        script.say(
            r#"{"type":"live.state","id":"e","session":"s_1","ts":1,"data":{"on":false,"provider":"fake-live","error":"cannot start the live session"}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(
            present(only(&mut client)),
            vec![Present::Live(false), Present::StopVoice, Present::Caption("cannot start the live session".into())]
        );

        script.say(
            r#"{"type":"live.state","id":"e","session":"s_1","ts":1,"data":{"on":true,"provider":"fake-live","fps":1,"audio_rate":24000}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Live(true)]);
    }

    #[test]
    fn a_transcribe_failure_stays_on_the_banner_after_talk_is_released() {
        assert_eq!(super::transcribe_banner("Cannot transcribe or start task", true), None);
        assert_eq!(super::transcribe_banner("Cannot transcribe or start task", false), Some("Cannot transcribe or start task"));
        assert_eq!(super::transcribe_banner("Thinking", false), None);
    }

    #[test]
    fn a_phase_label_and_a_brain_error_are_shown_on_the_phase_line() {
        use super::{present, Present};

        let (mut client, mut script) = connect(false);
        let _ = script.next();

        script.say(r#"{"type":"computer.label.updated","id":"e","session":"s_1","ts":1,"data":{"label":"Listening"}}"#);
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Phase("Listening".into())]);

        script.say(
            r#"{"type":"computer.label.updated","id":"e","session":"s_1","ts":1,"data":{"label":"Working","detail":"click Save"}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Phase("click Save".into())]);

        script.say(r#"{"type":"computer.label.updated","id":"e","session":"s_1","ts":1,"data":{"label":"Idle"}}"#);
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Phase("".into())]);

        script.say(r#"{"type":"error","id":"e","session":"s_1","ts":1,"data":{"code":"task","message":"Task failed"}}"#);
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Phase("Task failed".into())]);

        script.say(
            r#"{"type":"error","id":"e","session":"s_1","ts":1,"data":{"code":"task","message":"Task ended without verification"}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(present(only(&mut client)), vec![Present::Phase("Task ended without verification".into())]);
    }

    #[test]
    fn a_stopped_or_done_task_is_not_a_connection_status() {
        assert_eq!(super::task_link_note("stopped", "打开记事本"), None);
        assert_eq!(super::task_link_note("done", "打开记事本"), None);
        assert_eq!(super::task_link_note("done", "Open Notepad"), None);
        assert_eq!(super::task_link_note("stopped", "scroll down"), None);
        assert_eq!(super::task_link_note("active", "打开记事本"), None);
    }

    #[test]
    fn a_task_update_appears_in_the_window_list_and_a_later_update_changes_that_row() {
        use freefall_client_core::protocol::BrainEvent;

        use super::{apply_task, task_lines};

        let (mut client, mut script) = connect(false);
        let _ = script.next();
        let mut rows = Vec::new();

        script.say(
            r#"{"type":"task.updated","id":"e1","session":"s_1","ts":1,"data":{"task_id":1,"state":"active","title":"show me a dry run","notes":[]}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("task.updated");
        let BrainEvent::TaskUpdated(task) = &event else { panic!("expected task.updated, got {event:?}") };
        apply_task(&mut rows, task);
        assert_eq!(task_lines(&rows), vec!["show me a dry run  [active]".to_string()]);

        script.say(
            r#"{"type":"task.updated","id":"e2","session":"s_1","ts":2,"data":{"task_id":2,"state":"queued","title":"open the notes","notes":[]}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("task.updated");
        let BrainEvent::TaskUpdated(task) = &event else { panic!("expected task.updated, got {event:?}") };
        apply_task(&mut rows, task);
        assert_eq!(
            task_lines(&rows),
            vec!["show me a dry run  [active]".to_string(), "open the notes  [queued]".to_string()]
        );

        script.say(
            r#"{"type":"task.updated","id":"e3","session":"s_1","ts":3,"data":{"task_id":1,"state":"done","title":"show me a dry run","notes":["finished"]}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("task.updated");
        let BrainEvent::TaskUpdated(task) = &event else { panic!("expected task.updated, got {event:?}") };
        apply_task(&mut rows, task);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            task_lines(&rows),
            vec![
                "show me a dry run  [done]".to_string(),
                "  finished".to_string(),
                "open the notes  [queued]".to_string(),
            ]
        );

        script.say(
            r#"{"type":"task.updated","id":"e4","session":"s_1","ts":4,"data":{"task_id":1,"state":"done","title":"show me a dry run"}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("task.updated");
        let BrainEvent::TaskUpdated(task) = &event else { panic!("expected task.updated, got {event:?}") };
        apply_task(&mut rows, task);
        assert_eq!(
            task_lines(&rows),
            vec![
                "show me a dry run  [done]".to_string(),
                "  finished".to_string(),
                "open the notes  [queued]".to_string(),
            ]
        );
    }

    #[test]
    fn a_safety_block_and_clock_rows_are_shown_beside_the_tasks() {
        use freefall_client_core::protocol::BrainEvent;

        use super::{block_lines, clock_lines};

        let (mut client, mut script) = connect(false);
        let _ = script.next();
        // A new session shows neither.
        assert!(block_lines(&client.log).is_empty());
        assert!(clock_lines(&client.clocks).is_empty());

        script.say(r#"{"type":"computer.safety.started","id":"e0","session":"s_1","ts":1,"data":{"cmd_id":"c1"}}"#);
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("safety started");
        assert!(matches!(event, BrainEvent::SafetyStarted(_)), "{event:?}");
        assert!(block_lines(&client.log).is_empty(), "a start is not a block");

        script.say(
            r#"{"type":"computer.safety.finished","id":"e1","session":"s_1","ts":2,"data":{"cmd_id":"c1","outcome":"block","risk":0.9,"reason":"sends the message"}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("safety finished");
        assert!(matches!(event, BrainEvent::SafetyFinished(_)), "{event:?}");
        assert_eq!(block_lines(&client.log), vec!["blocked: sends the message".to_string()]);

        script.say(
            r#"{"type":"computer.safety.finished","id":"e2","session":"s_1","ts":3,"data":{"cmd_id":"c2","outcome":"allow","reason":"low risk"}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("allow");
        assert!(matches!(event, BrainEvent::SafetyFinished(_)), "{event:?}");
        assert_eq!(block_lines(&client.log), vec!["blocked: sends the message".to_string()], "an allow is not listed");

        script.say(
            r#"{"type":"computer.safety.finished","id":"e3","session":"s_1","ts":4,"data":{"cmd_id":"c3","outcome":"block","reason":null}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        script.say(
            r#"{"type":"computer.safety.finished","id":"e4","session":"s_1","ts":5,"data":{"cmd_id":"c4","outcome":"block","reason":""}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(
            block_lines(&client.log),
            vec![
                "blocked: sends the message".to_string(),
                "blocked: blocked for safety".to_string(),
                "blocked: blocked for safety".to_string(),
            ]
        );

        script.say(
            r#"{"type":"clock.report","id":"e5","session":"s_1","ts":6,"data":{"cmd_id":"c1","obs":12.5,"net":1.0,"inf":300.0,"line":20.0,"disp":3.0,"app":null,"fb":null}}"#,
        );
        let event = client.pump(Duration::from_secs(1)).unwrap().expect("clock");
        assert!(matches!(event, BrainEvent::Clock(_)), "{event:?}");
        assert_eq!(clock_lines(&client.clocks), vec!["clock c1 obs=12.5 net=1 inf=300 line=20 disp=3".to_string()]);

        script.say(
            r#"{"type":"clock.report","id":"e6","session":"s_1","ts":7,"data":{"cmd_id":"c1","obs":12.5,"net":1.0,"inf":300.0,"line":20.0,"disp":3.0,"app":40.0,"fb":8.0}}"#,
        );
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(
            clock_lines(&client.clocks),
            vec!["clock c1 obs=12.5 net=1 inf=300 line=20 disp=3 app=40 fb=8".to_string()],
            "a later report for the same command replaces that row"
        );

        script.say(r#"{"type":"clock.report","id":"e7","session":"s_1","ts":8,"data":{"cmd_id":"c2","obs":4.0}}"#);
        client.pump(Duration::from_secs(1)).unwrap();
        assert_eq!(
            clock_lines(&client.clocks),
            vec![
                "clock c1 obs=12.5 net=1 inf=300 line=20 disp=3 app=40 fb=8".to_string(),
                "clock c2 obs=4".to_string(),
            ]
        );
    }

    #[test]
    fn live_streams_the_microphone_without_ending_the_utterance() {
        let pcm = vec![vec![1, 0], vec![2, 0]];
        let (chunks, end) = super::mic_for_tick(true, false, pcm.clone());
        assert_eq!(chunks, pcm);
        assert!(!end);
        let (dropped, end) = super::mic_for_tick(false, false, pcm);
        assert!(dropped.is_empty() && !end);
        let (held, end) = super::mic_for_tick(false, true, vec![vec![1, 0]]);
        assert_eq!(held, vec![vec![1, 0]]);
        assert!(!end);
    }

    #[test]
    fn the_talk_hotkey_sends_audio_while_held_in_the_background_and_ends_on_release() {
        use std::collections::VecDeque;

        use freefall_client_core::media::{HEADER_BYTES, MediaKind};
        use freefall_client_core::protocol::ev;
        use freefall_client_core::transport::Incoming;

        use crate::audio::{MicChunk, talk_change};

        fn named_vk(name: &str) -> u32 {
            match crate::keys::virtual_key(name) {
                Ok(crate::keys::Vk::Code(code)) => u32::from(code),
                other => panic!("{name} should be a virtual key, got {other:?}"),
            }
        }
        let hook = |message: u32, vk: u32, extended: bool, foreground: bool, injected: bool, was_down: bool| {
            super::talk_hook(super::TalkKey { message, vk, extended, foreground, injected, was_down })
        };

        // The window had no Talk binding. Right Ctrl is the key on the button and the tray.
        assert_eq!(super::TALK_VK, named_vk("rightcontrol"));
        assert_eq!(super::TALK_NAME, "Right Ctrl");
        assert_eq!(super::talk_label(), "Talk (Right Ctrl)");
        assert_eq!(super::tray_tip(crate::face::Lang::En), "Freefall: hold Right Ctrl to talk");
        assert_eq!(super::tray_tip(crate::face::Lang::Zh), "Freefall：按住右 Ctrl 说话");
        assert_eq!(super::task_link_note("done", "Open Notepad"), None);
        assert_eq!(super::task_link_note("stopped", "scroll down"), None);
        assert_eq!(super::task_link_note("active", "Open Notepad"), None);
        assert_eq!(super::TALK_KEY_DOWN, crate::keys::HOOK_WM_KEYDOWN);
        assert_eq!(super::TALK_SYS_DOWN, crate::keys::HOOK_WM_SYSKEYDOWN);
        assert_eq!(super::TALK_KEY_UP, super::TALK_KEY_DOWN + 1);
        assert_eq!(super::TALK_SYS_UP, super::TALK_SYS_DOWN + 1);

        // Keys that type, and Left Ctrl, are passed on. Holding Talk must not be one of them.
        let letter = hook(super::TALK_KEY_DOWN, named_vk("a"), false, false, false, false);
        assert!(!letter.swallow && letter.edge.is_none());
        let space = hook(super::TALK_KEY_DOWN, named_vk("space"), false, false, false, false);
        assert!(!space.swallow && space.edge.is_none());
        let left = hook(super::TALK_KEY_DOWN, named_vk("control"), false, false, false, false);
        assert!(!left.swallow && left.edge.is_none());
        let generic = hook(super::TALK_KEY_DOWN, super::TALK_VK_CONTROL, false, false, false, false);
        assert!(!generic.swallow && generic.edge.is_none(), "generic Ctrl is not Right Ctrl");
        // Drive's tagged Right Ctrl is the agent's key. It is not swallowed.
        let injected = hook(super::TALK_KEY_DOWN, super::TALK_VK, true, false, true, false);
        assert!(!injected.swallow && injected.edge.is_none());

        // The same hold in the background and in front. This test installs no hook.
        let behind = hook(super::TALK_KEY_DOWN, super::TALK_VK, false, false, false, false);
        assert!(behind.swallow && behind.edge == Some(true));
        let front = hook(super::TALK_KEY_DOWN, super::TALK_VK, false, true, false, false);
        assert!(front.swallow && front.edge == Some(true));
        let right = hook(super::TALK_KEY_DOWN, super::TALK_VK_CONTROL, true, false, false, false);
        assert!(right.swallow && right.edge == Some(true), "extended Ctrl is Right Ctrl");
        let release = hook(super::TALK_KEY_UP, super::TALK_VK, false, false, false, true);
        assert!(release.swallow && release.edge == Some(false));
        // Alt+Right Ctrl arrives as a system key. It is still swallowed. Alt+A is not.
        let sys = hook(super::TALK_SYS_DOWN, super::TALK_VK, false, false, false, false);
        assert!(sys.swallow && sys.edge == Some(true));
        let sys_up = hook(super::TALK_SYS_UP, super::TALK_VK, false, false, false, true);
        assert!(sys_up.swallow && sys_up.edge == Some(false));
        let sys_letter = hook(super::TALK_SYS_DOWN, named_vk("a"), false, false, false, false);
        assert!(!sys_letter.swallow && sys_letter.edge.is_none());

        let (mut client, mut script) = connect(false);
        let _ = script.next();
        let mut queue = VecDeque::new();
        let mut talking = false;
        let mut voiced = false;

        // Audio captured while Talk is up is dropped.
        queue.push_back(MicChunk { seq: 1, pcm: vec![4, 0] });
        let queued: Vec<Vec<u8>> = queue.drain(..).map(|chunk| chunk.pcm).collect();
        let (chunks, end) = super::mic_for_tick(false, talking, queued);
        voiced = super::dispatch_talk(&mut client, talking, talking, voiced, chunks, end);
        assert!(script.pull().is_none());

        // Hold while the window is in the background. Audio from before the hold is dropped.
        queue.push_back(MicChunk { seq: 2, pcm: vec![9, 0] });
        let held = hook(super::TALK_KEY_DOWN, super::TALK_VK, false, false, false, talking);
        assert!(held.swallow);
        let down = held.edge.expect("hold");
        let at = queue.back().map(|chunk| chunk.seq).unwrap();
        let (chunks, end) = talk_change(talking, down, at, &mut queue);
        voiced = super::dispatch_talk(&mut client, talking, down, voiced, chunks, end);
        talking = down;
        assert!(queue.is_empty());
        assert!(script.pull().is_none());

        // Auto-repeat is swallowed and is not a new press.
        let repeat = hook(super::TALK_KEY_DOWN, super::TALK_VK, true, false, false, talking);
        assert!(repeat.swallow && repeat.edge.is_none());

        // While held, a tick sends the microphone and does not end the utterance.
        queue.push_back(MicChunk { seq: 3, pcm: vec![1, 0] });
        let queued: Vec<Vec<u8>> = queue.drain(..).map(|chunk| chunk.pcm).collect();
        let (chunks, end) = super::mic_for_tick(false, talking, queued);
        assert!(!end);
        voiced = super::dispatch_talk(&mut client, talking, talking, voiced, chunks, end);
        match script.pull() {
            Some(Incoming::Binary(frame)) => {
                assert_eq!(frame[0], MediaKind::AudioIn as u8);
                assert_eq!(&frame[HEADER_BYTES..], &[1, 0]);
            }
            other => panic!("expected audio, got {other:?}"),
        }
        assert!(script.pull().is_none(), "holding does not end the utterance");

        // Release sends the tail, then input.audio.end.
        queue.push_back(MicChunk { seq: 4, pcm: vec![3, 0] });
        let up = hook(super::TALK_KEY_UP, super::TALK_VK, false, false, false, talking);
        assert!(up.swallow);
        let down = up.edge.expect("release");
        assert!(!down);
        let at = queue.back().map(|chunk| chunk.seq).unwrap();
        let (chunks, end) = talk_change(talking, down, at, &mut queue);
        assert!(end);
        voiced = super::dispatch_talk(&mut client, talking, down, voiced, chunks, end);
        talking = down;
        match script.pull() {
            Some(Incoming::Binary(frame)) => assert_eq!(&frame[HEADER_BYTES..], &[3, 0]),
            other => panic!("expected the tail of the hold, got {other:?}"),
        }
        match script.pull() {
            Some(Incoming::Text(text)) => assert!(text.contains(&format!(r#""type":"{}""#, ev::INPUT_AUDIO_END)), "{text}"),
            other => panic!("expected input.audio.end, got {other:?}"),
        }

        // Released: further audio is dropped.
        queue.push_back(MicChunk { seq: 5, pcm: vec![8, 0] });
        let queued: Vec<Vec<u8>> = queue.drain(..).map(|chunk| chunk.pcm).collect();
        let (chunks, end) = super::mic_for_tick(false, talking, queued);
        voiced = super::dispatch_talk(&mut client, talking, talking, voiced, chunks, end);
        assert!(!talking && !voiced);
        assert!(script.pull().is_none());
    }
}
