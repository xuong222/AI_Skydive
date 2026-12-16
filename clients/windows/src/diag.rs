//! `freefall-windows windows`, `freefall-windows elements <app>`,
//! `freefall-windows snap` and `freefall-windows act`: show on this terminal
//! what process identity, UI Automation and capture read, so the built
//! backends can be checked on a real machine. Nothing is sent anywhere.
//! `windows`, `elements` and `snap` do not act. `act` presses one numbered
//! element and types into another through UI Automation only: no SendInput
//! and no posted window message. `snap` writes one frame to the file it is
//! given.

use crate::{proc, wnd};

/// List the top-level windows with their owning app instance.
pub fn windows() -> i32 {
    wnd::dpi_aware();
    println!("{:>7}  {:>20}  {:<24}  {:<6}  rect (x y w h, physical px)", "pid", "start (FILETIME)", "exe", "shown");
    for w in wnd::list() {
        let o = w.info.owner;
        let exe = proc::image_path(o.pid).map(|p| proc::exe_name(&p).to_string()).unwrap_or_default();
        let [x, y, width, height] = w.info.rect;
        println!(
            "{:>7}  {:>20}  {:<24}  {:<6}  {x} {y} {width} {height}",
            o.pid,
            o.start_time,
            exe,
            if w.info.on_screen { "yes" } else { "no" }
        );
    }
    0
}

/// Print the numbered element table the brain would get for one app.
#[cfg(windows)]
pub fn elements(args: &[String]) -> i32 {
    use freefall_client_core::backend::Accessibility;
    use freefall_client_core::privacy::element_table;

    let raw = args.iter().any(|a| a == "--raw");
    let Some(query) = args.iter().find(|a| !a.starts_with("--")).map(String::as_str) else {
        eprintln!("usage: freefall-windows elements <pid | exe name> [--raw]");
        return 2;
    };
    wnd::dpi_aware();
    let windows = wnd::list();
    let Some((target, exe)) = wnd::resolve(&windows, query, &proc::image_path) else {
        eprintln!("no on-screen window of {query:?}");
        return 1;
    };
    // One frame pixel per physical pixel over the union of the target's windows.
    let rects: Vec<[f64; 4]> =
        windows.iter().filter(|w| w.info.owner == target && w.info.on_screen).map(|w| w.info.rect).collect();
    let (x1, y1) = rects.iter().fold((f64::MAX, f64::MAX), |(a, b), r| (a.min(r[0]), b.min(r[1])));
    let (x2, y2) = rects.iter().fold((f64::MIN, f64::MIN), |(a, b), r| (a.max(r[0] + r[2]), b.max(r[1] + r[3])));
    let region = [x1, y1, x2 - x1, y2 - y1];
    let frame = [region[2] as u32, region[3] as u32];
    let mut ax = match crate::uia_win::UiaAccessibility::new() {
        Ok(ax) => ax,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let t0 = std::time::Instant::now();
    let tree = match ax.tree(target, region, frame) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let read_ms = t0.elapsed().as_millis();
    if raw {
        // The tree before the core's filter: every node with its owner, to
        // see why something is or is not listed. Values are never printed.
        fn dump(n: &freefall_client_core::privacy::AxNode, depth: usize, count: &mut usize) {
            *count += 1;
            if *count > 400 {
                return;
            }
            let owner = n.owner.map(|o| o.pid.to_string()).unwrap_or_else(|| "?".into());
            let name = n.title.as_deref().or(n.label.as_deref()).unwrap_or("");
            let secure = if n.secure { " SECURE" } else { "" };
            println!("{:indent$}{} {name:?} pid {owner}{secure} @ {:?}", "", n.role, n.rect, indent = depth * 2);
            for c in &n.children {
                dump(c, depth + 1, count);
            }
        }
        let mut count = 0;
        for r in &tree {
            dump(r, 0, &mut count);
        }
        return 0;
    }
    let (table, truncated) = element_table(&tree, target, frame);
    println!(
        "{exe} pid {} start {}: {} windows, region {region:?}, {} elements{} ({read_ms} ms)",
        target.pid,
        target.start_time,
        rects.len(),
        table.len(),
        if truncated { " (truncated)" } else { "" }
    );
    for e in table {
        let name = e.title.or(e.label).or(e.id).unwrap_or_default();
        let value = e.value.map(|v| format!(" = {v:?}")).unwrap_or_default();
        let off = if e.enabled == Some(false) { " (disabled)" } else { "" };
        println!("#{:<4} {:<9} {name:?}{value}{off}  @ {} {} {} {}", e.n.unwrap_or(0), e.role, e.x, e.y, e.w, e.h);
    }
    0
}

#[cfg(not(windows))]
pub fn elements(_args: &[String]) -> i32 {
    eprintln!("UI Automation is only available on Windows");
    1
}

/// `snap --private <pid | exe name> --out FILE` or `snap --screen [--display
/// N] --out FILE`: write the one frame a session would send, as a JPEG, to a
/// local file. The steps are the session's: plan, grab, then the frame guard.
#[cfg(windows)]
pub fn snap(args: &[String]) -> i32 {
    use freefall_client_core::backend::Capture;
    use freefall_client_core::privacy::{CaptureScope, FrameGuard, plan_capture};

    const USAGE: &str = "usage: freefall-windows snap (--private <pid | exe name> | --screen [--display N]) --out FILE";
    let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str);
    let screen = args.iter().any(|a| a == "--screen");
    let (Some(out), true) = (value("--out"), screen != value("--private").is_some()) else {
        // The whole screen is never the silent default here: it is asked for by name.
        eprintln!("{USAGE}");
        return 2;
    };
    let mut capture = match crate::capture_win::WinCapture::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let scope = match value("--private") {
        Some(name) => match capture.find_app(name) {
            Some(app) => CaptureScope::Private { display: app.display, binding: app.binding, name: app.name },
            None => {
                eprintln!("no app named {name:?} has a window on screen; nothing is captured instead");
                return 1;
            }
        },
        None => match value("--display").map_or(Ok(1), str::parse::<u32>) {
            Ok(display) => CaptureScope::FullScreen { display },
            Err(_) => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
    };
    let display = scope.display();
    let Some(bounds) = capture.display_bounds(display) else {
        eprintln!("unknown display {display}");
        return 1;
    };
    let t0 = std::time::Instant::now();
    let windows = capture.windows();
    let plan = match plan_capture(&scope, bounds, &windows) {
        Ok(p) => p,
        Err(why) => {
            eprintln!("no frame: {why:?}");
            return 1;
        }
    };
    let frame = match capture.grab(display, &plan) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let first_ms = t0.elapsed().as_millis();
    let mut guard = FrameGuard::new(&scope);
    if !guard.allow(frame.owner, &proc::WinProbe) {
        eprintln!("no frame: {}", guard.tripped().unwrap_or("guard"));
        return 1;
    }
    // A second frame, now that the captures are running: what a session pays per frame.
    let t1 = std::time::Instant::now();
    let again = plan_capture(&scope, bounds, &capture.windows()).ok().and_then(|p| capture.grab(display, &p).ok());
    let next_ms = t1.elapsed().as_millis();
    if let Err(e) = std::fs::write(out, &frame.jpeg) {
        eprintln!("cannot write {out}: {e}");
        return 1;
    }
    let what = match &scope {
        CaptureScope::Private { binding, name, .. } => {
            format!("private {name} pid {} start {}, windows: {}", binding.pid, binding.start_time, plan.windows.unwrap_or(0))
        }
        CaptureScope::FullScreen { .. } => "full screen".to_string(),
    };
    println!(
        "{what}, display {display}, region {:?}, frame {}x{}, {} bytes, first frame {first_ms} ms, next {}",
        plan.region,
        frame.width,
        frame.height,
        frame.jpeg.len(),
        if again.is_some() { format!("{next_ms} ms") } else { "failed".into() }
    );
    0
}

#[cfg(not(windows))]
pub fn snap(_args: &[String]) -> i32 {
    eprintln!("capture is only available on Windows");
    1
}

/// One background press and one background type, by element number.
/// `succeeded` is only an `ax-` result from [`step_done`]. `unverified` and
/// `no_pattern` are not a finished step.
pub fn act(args: &[String]) -> i32 {
    let Ok(req) = parse_act(args) else {
        eprintln!("usage: freefall-windows act <pid | exe name> press <n> type <n> <text>");
        return 2;
    };
    perform(&req)
}

struct ActRequest {
    query: String,
    press: u32,
    type_n: u32,
    text: String,
}

fn parse_act(args: &[String]) -> Result<ActRequest, ()> {
    if args.len() != 6 || args[1] != "press" || args[3] != "type" || args[0].is_empty() || args[5].is_empty() {
        return Err(());
    }
    let press: u32 = args[2].parse().map_err(|_| ())?;
    let type_n: u32 = args[4].parse().map_err(|_| ())?;
    Ok(ActRequest { query: args[0].clone(), press, type_n, text: args[5].clone() })
}

/// The session's rule, local to this check: an `ax-` via finished the step.
/// Anything else, including `unverified` and `no_pattern`, did not.
struct Step<'a> {
    status: &'static str,
    via: Option<&'a str>,
    error: Option<&'a str>,
    done: bool,
}

fn step_done<'a>(result: Result<&'a str, &'a str>) -> Step<'a> {
    match result {
        Ok(via) if via.starts_with("ax-") => Step { status: "succeeded", via: Some(via), error: None, done: true },
        Ok(via) => Step { status: "unverified", via: Some(via), error: None, done: false },
        Err("unverified") => Step { status: "unverified", via: None, error: None, done: false },
        Err(error) => Step { status: "error", via: None, error: Some(error), done: false },
    }
}

#[cfg(windows)]
fn print_step(kind: &str, n: u32, result: &Result<&str, String>) {
    let step = match result {
        Ok(via) => step_done(Ok(via)),
        Err(error) => step_done(Err(error.as_str())),
    };
    match (step.error, step.via) {
        (Some(error), _) => println!("{kind} #{n} error {error}"),
        (None, Some(via)) => println!("{kind} #{n} {} via={via}", step.status),
        (None, None) => println!("{kind} #{n} {}", step.status),
    }
}

#[cfg(windows)]
struct Bound {
    target: freefall_client_core::privacy::TargetBinding,
    exe: String,
    region: [f64; 4],
    frame: [u32; 2],
}

#[cfg(windows)]
fn bind(query: &str) -> Result<Bound, i32> {
    wnd::dpi_aware();
    let windows = wnd::list();
    let Some((target, exe)) = wnd::resolve(&windows, query, &proc::image_path) else {
        eprintln!("no on-screen window of {query:?}");
        return Err(1);
    };
    let rects: Vec<[f64; 4]> =
        windows.iter().filter(|w| w.info.owner == target && w.info.on_screen).map(|w| w.info.rect).collect();
    let (x1, y1) = rects.iter().fold((f64::MAX, f64::MAX), |(a, b), r| (a.min(r[0]), b.min(r[1])));
    let (x2, y2) = rects.iter().fold((f64::MIN, f64::MIN), |(a, b), r| (a.max(r[0] + r[2]), b.max(r[1] + r[3])));
    let region = [x1, y1, x2 - x1, y2 - y1];
    let frame = [region[2] as u32, region[3] as u32];
    Ok(Bound { target, exe, region, frame })
}

#[cfg(windows)]
fn read_table(
    ax: &mut crate::uia_win::UiaAccessibility,
    bound: &Bound,
) -> Result<Vec<freefall_client_core::protocol::AxElement>, String> {
    use freefall_client_core::backend::Accessibility;
    use freefall_client_core::privacy::element_table;

    let tree = ax.tree(bound.target, bound.region, bound.frame)?;
    Ok(element_table(&tree, bound.target, bound.frame).0)
}

#[cfg(windows)]
fn row(e: &freefall_client_core::protocol::AxElement) -> String {
    let name = e.title.clone().or(e.label.clone()).or(e.id.clone()).unwrap_or_default();
    let value = match &e.value {
        Some(v) => format!(" = {v:?}"),
        None => String::new(),
    };
    let off = if e.enabled == Some(false) { " (disabled)" } else { "" };
    format!("#{} {} {name:?}{value}{off}", e.n.unwrap_or(0), e.role)
}

#[cfg(windows)]
fn window_caption(target: freefall_client_core::privacy::TargetBinding) -> String {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowTextW;

    let mut titles = Vec::new();
    for w in wnd::list() {
        if w.info.owner != target || !w.info.on_screen {
            continue;
        }
        let mut buf = [0u16; 256];
        let n = unsafe { GetWindowTextW(HWND(w.hwnd as *mut c_void), &mut buf) };
        let n = usize::try_from(n).unwrap_or(0).min(buf.len());
        titles.push(String::from_utf16_lossy(&buf[..n]));
    }
    titles.join(" | ")
}

#[cfg(windows)]
fn summary(when: &str, bound: &Bound, table: &[freefall_client_core::protocol::AxElement], type_n: u32) -> String {
    let click = table.iter().find_map(|e| e.title.as_deref().and_then(|t| t.strip_prefix("clicks: "))).unwrap_or("-");
    let text = match table.iter().find(|e| e.n == Some(type_n)).and_then(|e| e.value.as_deref()) {
        Some(v) => format!("{v:?}"),
        None => "<none>".into(),
    };
    format!(
        "{when} {} pid {} window={:?} click={click} text={text}",
        bound.exe,
        bound.target.pid,
        window_caption(bound.target)
    )
}

#[cfg(windows)]
struct Spot {
    x: i32,
    y: i32,
    fg_pid: u32,
    fg_title: String,
}

#[cfg(windows)]
impl std::fmt::Display for Spot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{} foreground {} {:?}", self.x, self.y, self.fg_pid, self.fg_title)
    }
}

#[cfg(windows)]
fn spot() -> Spot {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId};

    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let hwnd = unsafe { GetForegroundWindow() };
    let mut fg_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut fg_pid));
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    let n = usize::try_from(n).unwrap_or(0).min(buf.len());
    Spot { x: pt.x, y: pt.y, fg_pid, fg_title: String::from_utf16_lossy(&buf[..n]) }
}

#[cfg(windows)]
fn perform(req: &ActRequest) -> i32 {
    use freefall_client_core::backend::{Accessibility, AxAction};

    let bound = match bind(&req.query) {
        Ok(bound) => bound,
        Err(code) => return code,
    };
    let mut ax = match crate::uia_win::UiaAccessibility::new() {
        Ok(ax) => ax,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let before = match read_table(&mut ax, &bound) {
        Ok(table) => table,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let Some(press_el) = before.iter().find(|e| e.n == Some(req.press)).cloned() else {
        eprintln!("no element #{}", req.press);
        return 1;
    };
    let Some(type_el) = before.iter().find(|e| e.n == Some(req.type_n)).cloned() else {
        eprintln!("no element #{}", req.type_n);
        return 1;
    };
    println!("{}", summary("before", &bound, &before, req.type_n));
    println!("before {}", row(&press_el));
    println!("before {}", row(&type_el));
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let cursor_before = spot();
    println!("cursor before {cursor_before}");
    let pressed = ax.act(bound.target, &press_el, &AxAction::Press);
    let typed = ax.act(bound.target, &type_el, &AxAction::Insert(req.text.clone()));
    let cursor_after = spot();
    print_step("press", req.press, &pressed);
    print_step("type", req.type_n, &typed);
    println!("cursor after {cursor_after}");
    let moved = cursor_before.x != cursor_after.x || cursor_before.y != cursor_after.y;
    let fg_changed = cursor_before.fg_pid != cursor_after.fg_pid || cursor_before.fg_title != cursor_after.fg_title;
    println!("cursor_moved={}", if moved { "yes" } else { "no" });
    println!("foreground_changed={}", if fg_changed { "yes" } else { "no" });
    let after = match read_table(&mut ax, &bound) {
        Ok(table) => table,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    println!("{}", summary("after", &bound, &after, req.type_n));
    if let Some(e) = after.iter().find(|e| e.n == Some(req.press)) {
        println!("after {}", row(e));
    }
    if let Some(e) = after.iter().find(|e| e.n == Some(req.type_n)) {
        println!("after {}", row(e));
    }
    let press_done = match &pressed {
        Ok(via) => step_done(Ok(via)).done,
        Err(error) => step_done(Err(error.as_str())).done,
    };
    let type_done = match &typed {
        Ok(via) => step_done(Ok(via)).done,
        Err(error) => step_done(Err(error.as_str())).done,
    };
    if press_done && type_done { 0 } else { 1 }
}

#[cfg(not(windows))]
fn perform(_req: &ActRequest) -> i32 {
    eprintln!("UI Automation is only available on Windows");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn only_an_accessibility_via_finishes_the_step() {
        let press = step_done(Ok("ax-press"));
        assert!(press.done && press.status == "succeeded" && press.via == Some("ax-press"));
        assert!(step_done(Ok("ax-value")).done);
        assert!(step_done(Ok("ax-focus")).done);
        let posted = step_done(Ok("sendinput"));
        assert!(!posted.done && posted.status == "unverified");
        let dry = step_done(Ok("dry-run"));
        assert!(!dry.done && dry.status == "unverified");
        let unread = step_done(Err("unverified"));
        assert!(!unread.done && unread.status == "unverified" && unread.error.is_none());
        let missing = step_done(Err("no_pattern"));
        assert!(!missing.done && missing.status == "error" && missing.error == Some("no_pattern"));
        assert!(!step_done(Err("stale_target")).done);
    }

    #[test]
    fn act_args_name_one_press_and_one_type() {
        let ok = parse_act(&args(&["2288", "press", "5", "type", "6", "bg-act"])).unwrap();
        assert_eq!(ok.query, "2288");
        assert_eq!(ok.press, 5);
        assert_eq!(ok.type_n, 6);
        assert_eq!(ok.text, "bg-act");
        assert!(parse_act(&args(&["2288", "press", "5"])).is_err());
        assert!(parse_act(&args(&["2288", "click", "5", "type", "6", "bg-act"])).is_err());
        assert!(parse_act(&args(&["2288", "press", "x", "type", "6", "bg-act"])).is_err());
        assert!(parse_act(&args(&["", "press", "5", "type", "6", "bg-act"])).is_err());
        assert!(parse_act(&args(&["2288", "press", "5", "type", "6", ""])).is_err());
    }
}
