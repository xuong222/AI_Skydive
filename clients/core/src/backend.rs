//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode, Point};

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
}

/// An app found for Private mode.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundApp {
    /// The one instance: pid plus start time.
    pub binding: TargetBinding,
    /// The display its frontmost window is on.
    pub display: u32,
    /// Its name as the brain is told it (`target_app`): the app's own, not
    /// whatever was typed to find it.
    pub name: String,
}

pub trait Capture {
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// Private mode: the app instance a user names (an executable name or a
    /// pid). None when no such app has a window on screen; nothing else is
    /// captured instead.
    fn find_app(&self, _name: &str) -> Option<FoundApp> {
        None
    }
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set.
    /// In Private mode the frame holds pixels of `plan.target`'s windows only,
    /// and `Frame.owner` names the process they were read from.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
    /// Dirty rectangle of the frame [`grab`] just returned: `[x, y, w, h]` in
    /// that frame's pixels, or an empty vec when every pixel matched the
    /// last sent frame. None when this backend did not keep the pixels. The
    /// session then compares the JPEG, and a frame that is sent still carries
    /// a rectangle.
    fn last_changed_rect(&self) -> Option<Vec<i64>> {
        None
    }
    /// The last [`grab`] was sent. A backend that compared pixels keeps them
    /// as the baseline, so the next rectangle is against that frame and not
    /// one that never left the machine. The default keeps nothing.
    fn commit_frame(&mut self) {}
}

/// Baseline of one capture backend's pixels. The first frame is the whole
/// rectangle. An identical frame is empty. Anything else is the bounding box
/// of the pixels that differ, in that frame's pixels.
#[derive(Debug, Default)]
pub struct FrameDiff {
    prev: Option<(u32, u32, Vec<u8>)>,
}

impl FrameDiff {
    /// Rectangle against the last [`commit`], without moving that baseline.
    /// `pixels` is packed BGR, three bytes a pixel, rows packed.
    pub fn preview(&self, pixels: &[u8], width: u32, height: u32) -> Vec<i64> {
        let prev = self.prev.as_ref().and_then(|(w, h, buf)| (*w == width && *h == height).then_some(buf.as_slice()));
        changed_rect(prev, pixels, width, height)
    }

    /// Pixels of a frame that was sent. The next [`preview`] compares with these.
    pub fn commit(&mut self, pixels: Vec<u8>, width: u32, height: u32) {
        self.prev = Some((width, height, pixels));
    }

    /// The rectangle, then these pixels become the baseline.
    pub fn observe(&mut self, pixels: Vec<u8>, width: u32, height: u32) -> Vec<i64> {
        let rect = self.preview(&pixels, width, height);
        self.commit(pixels, width, height);
        rect
    }
}

/// `[x, y, w, h]` covering every pixel of `next` that differs from `prev`,
/// or empty when they match. No previous buffer, or a buffer that is not
/// this frame, is the whole frame.
fn changed_rect(prev: Option<&[u8]>, next: &[u8], width: u32, height: u32) -> Vec<i64> {
    let full = vec![0, 0, i64::from(width), i64::from(height)];
    let Some(len) = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(3)) else {
        return full;
    };
    if width == 0 || height == 0 || next.len() != len {
        return full;
    }
    let Some(prev) = prev else {
        return full;
    };
    if prev.len() != len {
        return full;
    }
    if prev == next {
        return Vec::new();
    }
    let w = width as usize;
    let mut min_x = w;
    let mut min_y = height as usize;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for (i, (a, b)) in prev.chunks_exact(3).zip(next.chunks_exact(3)).enumerate() {
        if a != b {
            let x = i % w;
            let y = i / w;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    if min_x > max_x {
        return full;
    }
    vec![min_x as i64, min_y as i64, (max_x - min_x + 1) as i64, (max_y - min_y + 1) as i64]
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

pub trait Accessibility {
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size. Reads only that process.
    /// Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Act on an element without the pointer (invoke, focus, set value).
    /// Returns the `observed.via` value: ax-press, ax-focus, ax-insert, ax-value.
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
}

/// A stop the OS monitor has already acted on: held keys and buttons are
/// released. `kill` is Esc twice. Anything else is the user taking over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputNotice {
    pub kill: bool,
    pub released: Vec<String>,
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// Post drive-mode events. The session does not call this in background
    /// mode: those actions go through [`Accessibility::act`], and an `act`
    /// failure is not retried here. Returns `observed.via`.
    fn post(&mut self, events: &[PlannedEvent], mode: Mode, target: Option<TargetBinding>) -> Result<&'static str, String>;
    /// Listen-only Esc and takeover hooks. Dry-run does not need them.
    /// The default installs nothing, so tests never touch the real pointer.
    fn arm_hooks(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// While a command is in flight, user mouse and keyboard count as takeover
    /// even when the agent is holding nothing.
    fn set_busy(&mut self, _busy: bool) {}
    /// Stop notices since the last call.
    fn take_notices(&mut self) -> Vec<InputNotice> {
        Vec::new()
    }
    /// Names of keys and buttons this backend is holding. The default is
    /// empty, so a backend that does not track them still implements the trait.
    fn held_keys(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Held keys, the pointer, and the frontmost app instance at one moment.
/// [`state_changed`] decides whether this differs from the previous report.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportedState {
    /// Key names the input backend is holding.
    pub held: Vec<String>,
    /// Pointer position. Comparison rounds each coordinate to a pixel.
    pub pointer: Point,
    /// Frontmost app instance, when one is known.
    pub frontmost: Option<TargetBinding>,
}

/// Whether `next` should be sent to the brain.
///
/// The first observation always sends, so a session reports once as soon as
/// it looks. After that, the pointer counts as moved when a coordinate rounds
/// to a different integer pixel. Key names are sorted before they are
/// compared, and the frontmost app uses [`TargetBinding`] equality.
pub fn state_changed(prev: Option<&ReportedState>, next: &ReportedState) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    pointer_pixels(prev.pointer) != pointer_pixels(next.pointer)
        || sorted_key_names(&prev.held) != sorted_key_names(&next.held)
        || prev.frontmost != next.frontmost
}

/// The pointer with each coordinate rounded to an integer pixel.
fn pointer_pixels(point: Point) -> (i64, i64) {
    (point.x.round() as i64, point.y.round() as i64)
}

/// Key names sorted, so two reports of the same keys compare equal.
fn sorted_key_names(keys: &[String]) -> Vec<&str> {
    let mut names: Vec<&str> = keys.iter().map(String::as_str).collect();
    names.sort_unstable();
    names
}

/// Launch a Start-menu app or an existing folder, or bring the bound app forward.
pub trait Apps {
    /// `private_app` is the Private-mode app. Only that app may come forward;
    /// nothing else is launched. Returns `observed.via`: `shell` or `focus`.
    fn open(&mut self, name: &str, private_app: Option<&str>) -> Result<&'static str, String>;
    /// Close one window. `at` is a screen point: the window whose close button
    /// contains it, or an error of `not_close_button` when the point is not a
    /// close button. No point closes the bound app's front window, or the
    /// front normal app when nothing is bound. Returns `observed.via`.
    /// The default refuses, so a platform that does not close windows keeps
    /// background keys on the accessibility path.
    fn close_window(&mut self, _target: Option<TargetBinding>, at: Option<(f64, f64)>) -> Result<&'static str, String> {
        if at.is_some() {
            return Err("not_close_button".into());
        }
        Err("bad_command: background acts only through accessibility".into())
    }
}

/// A request that is a web link, or empty. Apps and folders are left to the
/// OS launcher. Comparison is the trimmed name.
pub fn refuse_open_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("open needs a name".into());
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("://") || lower.starts_with("www.") {
        return Err("web links are not opened".into());
    }
    Ok(name)
}

/// `Notepad`, `notepad.exe` and `记事本` are the same app. A different stem is not.
pub fn same_app_name(request: &str, app: &str) -> bool {
    fn stem(s: &str) -> String {
        let lower = s.trim().trim_end_matches(['.', ' ']).to_ascii_lowercase();
        lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
    }
    fn canonical(s: &str) -> String {
        let stem = stem(s);
        match stem.as_str() {
            "记事本" | "notepad" => "notepad".to_string(),
            other => other.to_string(),
        }
    }
    let a = canonical(request);
    let b = canonical(app);
    !a.is_empty() && a == b
}

/// Every OS seam a client needs, boxed so the session is OS-neutral.
///
/// `ax` is `Send` so the session can run it on `freefall-uia`. The session
/// thread only publishes that result. `input` is `Send` so [`Input::post`]
/// (SendInput and its sleeps) runs on `freefall-input`. The session thread
/// records the command result when that worker replies. The two workers
/// stay separate.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility + Send>,
    pub input: Box<dyn Input + Send>,
    pub probe: Box<dyn ProcessProbe>,
    pub apps: Box<dyn Apps>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: TargetBinding = TargetBinding { pid: 42, start_time: 1000 };
    const OTHER: TargetBinding = TargetBinding { pid: 7, start_time: 5 };

    fn sample(held: &[&str], x: f64, y: f64, frontmost: Option<TargetBinding>) -> ReportedState {
        ReportedState {
            held: held.iter().map(|name| name.to_string()).collect(),
            pointer: Point { x, y },
            frontmost,
        }
    }

    #[test]
    fn notepad_and_its_chinese_name_are_the_same_app() {
        assert!(same_app_name("记事本", "Notepad.exe"));
        assert!(same_app_name("Notepad", "notepad.exe"));
        assert!(same_app_name("notepad.exe", "记事本"));
        assert!(!same_app_name("记事本", "Calculator.exe"));
    }

    #[test]
    fn the_first_observation_sends() {
        let next = sample(&["shift"], 1.2, 3.8, Some(APP));
        assert!(state_changed(None, &next));
    }

    #[test]
    fn the_same_rounded_pointer_sorted_keys_and_binding_do_not_send() {
        let prev = sample(&["shift", "ctrl"], 10.2, 20.4, Some(APP));
        // 10.2 and 9.6 round to the same pixel, and 20.4 and 20.2 do too.
        // The key lists are the same names in a different order.
        let next = sample(&["ctrl", "shift"], 9.6, 20.2, Some(APP));
        assert_ne!(prev.held, next.held);
        assert_ne!(prev.pointer, next.pointer);
        assert!(!state_changed(Some(&prev), &next));
        let origin = sample(&[], 0.2, -0.4, None);
        let origin_again = sample(&[], -0.2, 0.4, None);
        assert!(!state_changed(Some(&origin), &origin_again));
    }

    #[test]
    fn a_pixel_move_a_new_key_or_a_different_binding_sends() {
        let prev = sample(&["shift"], 10.2, 20.4, Some(APP));
        assert!(state_changed(Some(&prev), &sample(&["shift"], 10.6, 20.4, Some(APP))));
        assert!(state_changed(Some(&prev), &sample(&["shift"], 10.2, 21.4, Some(APP))));
        assert!(state_changed(Some(&prev), &sample(&["shift", "a"], 10.2, 20.4, Some(APP))));
        assert!(state_changed(Some(&prev), &sample(&["shift"], 10.2, 20.4, Some(OTHER))));
        assert!(state_changed(Some(&prev), &sample(&["shift"], 10.2, 20.4, None)));
    }

    fn paint(buf: &mut [u8], width: u32, x: u32, y: u32) {
        let i = ((y * width + x) * 3) as usize;
        buf[i..i + 3].fill(9);
    }

    #[test]
    fn frame_diff_reports_the_whole_frame_then_nothing_then_the_changed_pixels() {
        let (w, h) = (8u32, 6u32);
        let base = vec![0u8; (w * h * 3) as usize];
        let mut diff = FrameDiff::default();
        assert_eq!(diff.observe(base.clone(), w, h), vec![0, 0, 8, 6]);
        assert_eq!(diff.observe(base.clone(), w, h), Vec::<i64>::new());
        // (2, 1) and (3, 4): x 2..=3, y 1..=4. Not the 8 by 6 frame.
        let mut changed = base.clone();
        paint(&mut changed, w, 2, 1);
        paint(&mut changed, w, 3, 4);
        assert_eq!(diff.observe(changed, w, h), vec![2, 1, 2, 4]);
        // A look that is not committed is not the baseline. The next look is
        // still the whole first frame, and the small box is against the frame
        // that was committed.
        let mut held = FrameDiff::default();
        assert_eq!(held.preview(&base, w, h), vec![0, 0, 8, 6]);
        let mut later = base.clone();
        paint(&mut later, w, 2, 1);
        paint(&mut later, w, 3, 4);
        assert_eq!(held.preview(&later, w, h), vec![0, 0, 8, 6]);
        held.commit(base.clone(), w, h);
        assert_eq!(held.preview(&later, w, h), vec![2, 1, 2, 4]);
        // The last pixel, and only that pixel.
        let mut edge = FrameDiff::default();
        edge.observe(base.clone(), w, h);
        let mut corner = base.clone();
        paint(&mut corner, w, w - 1, h - 1);
        assert_eq!(edge.observe(corner, w, h), vec![7, 5, 1, 1]);
        // A different size is a new frame, not a rect into the old pixels.
        assert_eq!(edge.observe(vec![1; 4 * 4 * 3], 4, 4), vec![0, 0, 4, 4]);
        assert_eq!(FrameDiff::default().observe(vec![0; 3], w, h), vec![0, 0, 8, 6]);
    }
}
