//! Fake OS backends: a fixture frame, a scripted accessibility tree, an input
//! recorder. They run on any OS and never touch the real screen, pointer or
//! keyboard, so the whole client is testable on a Mac.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::backend::{Accessibility, Apps, AxAction, Backends, Capture, FoundApp, Frame, Input, InputNotice, refuse_open_name, same_app_name};
use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode};

/// 1280x800 JPEG: white, a blue button-sized block in the middle.
pub const FIXTURE_JPEG: &[u8] = include_bytes!("../fixtures/frame.jpg");
pub const FIXTURE_SIZE: [u32; 2] = [1280, 800];

pub struct FakeCapture {
    pub display: DisplayInfo,
    pub windows: Vec<WindowInfo>,
    /// The owner the next frames report (Private mode). None = full screen.
    pub owner: Option<TargetBinding>,
    pub grabs: Rc<RefCell<u32>>,
}

impl FakeCapture {
    pub fn new() -> Self {
        FakeCapture {
            display: DisplayInfo { id: 1, width_pt: 1280.0, height_pt: 800.0, scale: 1.0, origin: [0.0, 0.0] },
            windows: Vec::new(),
            owner: None,
            grabs: Rc::new(RefCell::new(0)),
        }
    }
}

impl Default for FakeCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl Capture for FakeCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![self.display.clone()]
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == self.display.id).then_some([
            self.display.origin[0],
            self.display.origin[1],
            self.display.width_pt,
            self.display.height_pt,
        ])
    }
    fn windows(&self) -> Vec<WindowInfo> {
        self.windows.clone()
    }
    fn find_app(&self, name: &str) -> Option<FoundApp> {
        self.owner.map(|binding| FoundApp { binding, display: self.display.id, name: name.to_string() })
    }
    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        *self.grabs.borrow_mut() += 1;
        // The fixture stands in for whatever the plan allows; Private-mode
        // frames report the owner the test set.
        let owner = if plan.keep.is_some() { self.owner } else { None };
        Ok(Frame { jpeg: FIXTURE_JPEG.to_vec(), width: FIXTURE_SIZE[0], height: FIXTURE_SIZE[1], owner })
    }
}

/// Test gate for the accessibility worker. `enter` counts every call, then
/// waits once `allow_first` calls have passed, until [`AxGate::release`].
/// The session thread never calls `enter`; a slow read blocks only the worker.
pub struct AxGate {
    allow_first: usize,
    entered: AtomicUsize,
    open: Mutex<bool>,
    cv: Condvar,
}

impl AxGate {
    pub fn closed(allow_first: usize) -> Arc<Self> {
        Arc::new(AxGate { allow_first, entered: AtomicUsize::new(0), open: Mutex::new(false), cv: Condvar::new() })
    }

    pub fn enter(&self) {
        let n = self.entered.fetch_add(1, Ordering::SeqCst);
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        if *open || n < self.allow_first {
            return;
        }
        while !*open {
            open = self.cv.wait(open).unwrap_or_else(|p| p.into_inner());
        }
    }

    pub fn release(&self) {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        *open = true;
        self.cv.notify_all();
    }

    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
}

/// Releases the gate when dropped, so a panicked test cannot leave the worker blocked.
pub struct AxHold(pub Arc<AxGate>);

impl AxHold {
    pub fn closed(allow_first: usize) -> Self {
        AxHold(AxGate::closed(allow_first))
    }
}

impl Drop for AxHold {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub struct FakeAccessibility {
    pub tree: Arc<Mutex<Vec<AxNode>>>,
    pub acted: Arc<Mutex<Vec<(String, AxAction)>>>,
    pub reads: Arc<Mutex<Vec<TargetBinding>>>,
    /// When set, `act` fails and the session must not fall back to input.
    pub fail: Arc<Mutex<bool>>,
    /// Exact error `act` returns. `"unverified"` is a finished call with no visible change.
    pub act_error: Arc<Mutex<Option<String>>>,
    /// When set, the next `tree` panics once, on the worker.
    pub panic_tree: Arc<AtomicBool>,
    /// When set, the next `act` panics once, on the worker.
    pub panic_act: Arc<AtomicBool>,
    /// When set, `tree` and `act` wait on the worker before they touch the script.
    pub gate: Arc<Mutex<Option<Arc<AxGate>>>>,
}

impl Default for FakeAccessibility {
    fn default() -> Self {
        FakeAccessibility {
            tree: Arc::new(Mutex::new(Vec::new())),
            acted: Arc::new(Mutex::new(Vec::new())),
            reads: Arc::new(Mutex::new(Vec::new())),
            fail: Arc::new(Mutex::new(false)),
            act_error: Arc::new(Mutex::new(None)),
            panic_tree: Arc::new(AtomicBool::new(false)),
            panic_act: Arc::new(AtomicBool::new(false)),
            gate: Arc::new(Mutex::new(None)),
        }
    }
}

fn panic_if(flag: &AtomicBool) {
    if flag.swap(false, Ordering::SeqCst) {
        panic!("scripted accessibility panic");
    }
}

impl FakeAccessibility {
    fn wait_gate(&self) {
        let gate = self.gate.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(gate) = gate {
            gate.enter();
        }
    }
}

impl Accessibility for FakeAccessibility {
    fn tree(&mut self, target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        panic_if(&self.panic_tree);
        self.wait_gate();
        self.reads.lock().unwrap_or_else(|p| p.into_inner()).push(target);
        Ok(self.tree.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }
    fn act(&mut self, _target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        panic_if(&self.panic_act);
        self.wait_gate();
        if let Some(error) = self.act_error.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return Err(error);
        }
        if *self.fail.lock().unwrap_or_else(|p| p.into_inner()) {
            return Err("no_pattern".into());
        }
        let name = element.title.clone().or(element.label.clone()).unwrap_or_default();
        self.acted.lock().unwrap_or_else(|p| p.into_inner()).push((name, action.clone()));
        Ok(match action {
            AxAction::Press => "ax-press",
            AxAction::Focus => "ax-focus",
            AxAction::Insert(_) => "ax-insert",
        })
    }
}

/// Cell shared by the session thread and the input worker.
/// `borrow` matches the old `RefCell` calls in the harness.
#[derive(Clone)]
pub struct Shared<T>(Arc<Mutex<T>>);

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Shared(Arc::new(Mutex::new(T::default())))
    }
}

impl<T> Shared<T> {
    pub fn borrow(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn borrow_mut(&self) -> MutexGuard<'_, T> {
        self.borrow()
    }
}

#[derive(Default)]
pub struct FakeInput {
    pub posted: Shared<Vec<(Mode, PlannedEvent)>>,
    pub notices: Shared<Vec<InputNotice>>,
    busy: bool,
    /// When set, the next `post` panics once, on the input worker.
    pub panic_post: Arc<AtomicBool>,
    /// When set, `post` waits on the input worker before it records events.
    /// That wait stands in for a drive-mode sleep.
    pub gate: Arc<Mutex<Option<Arc<AxGate>>>>,
    /// Thread name seen by `post`, so a test can see it left the session thread.
    pub thread_name: Arc<Mutex<Option<String>>>,
}

impl FakeInput {
    fn wait_gate(&self) {
        let gate = self.gate.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(gate) = gate {
            gate.enter();
        }
    }
}

impl Input for FakeInput {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        *self.thread_name.lock().unwrap_or_else(|p| p.into_inner()) = Some(std::thread::current().name().unwrap_or("").to_string());
        if self.panic_post.swap(false, Ordering::SeqCst) {
            panic!("scripted input panic");
        }
        assert_ne!(mode, Mode::DryRun, "dry-run must never reach an input backend");
        if mode == Mode::Guide {
            return Err("guide_mode: Guide never acts".into());
        }
        if mode == Mode::Background {
            return Err("bad_command: background acts only through accessibility".into());
        }
        self.wait_gate();
        // A stop that arrived while this post was waiting is the same as the
        // Windows backend seeing Esc or a takeover before SendInput.
        let stop = {
            let notes = self.notices.borrow();
            if notes.iter().any(|n| n.kill) {
                Some("bad_command: stopped by the user")
            } else if !notes.is_empty() {
                Some("bad_command: user took over")
            } else {
                None
            }
        };
        if let Some(err) = stop {
            return Err(err.into());
        }
        self.posted.borrow_mut().extend(events.iter().cloned().map(|e| (mode, e)));
        Ok("hid-events")
    }
    fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }
    fn take_notices(&mut self) -> Vec<InputNotice> {
        std::mem::take(&mut *self.notices.borrow_mut())
    }
}

#[derive(Default)]
pub struct FakeApps {
    pub opened: Rc<RefCell<Vec<String>>>,
}

impl Apps for FakeApps {
    fn close_window(&mut self, _target: Option<TargetBinding>, at: Option<(f64, f64)>) -> Result<&'static str, String> {
        if at.is_some() {
            return Err("not_close_button".into());
        }
        self.opened.borrow_mut().push("close-window".into());
        Ok("wm-close")
    }

    fn open(&mut self, name: &str, private_app: Option<&str>) -> Result<&'static str, String> {
        let name = refuse_open_name(name)?;
        if let Some(app) = private_app {
            if !same_app_name(name, app) {
                return Err("a private session only brings its own app forward".into());
            }
            self.opened.borrow_mut().push(name.to_string());
            return Ok("focus");
        }
        self.opened.borrow_mut().push(name.to_string());
        Ok("shell")
    }
}

#[derive(Default, Clone)]
pub struct FakeProbe {
    pub alive: Rc<RefCell<HashMap<u32, u64>>>,
}

impl ProcessProbe for FakeProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        self.alive.borrow().get(&pid).copied()
    }
}

/// Handles to inspect the fakes after they are boxed into `Backends`.
pub struct FakeHandles {
    pub grabs: Rc<RefCell<u32>>,
    pub tree: Arc<Mutex<Vec<AxNode>>>,
    pub acted: Arc<Mutex<Vec<(String, AxAction)>>>,
    pub ax_reads: Arc<Mutex<Vec<TargetBinding>>>,
    pub posted: Shared<Vec<(Mode, PlannedEvent)>>,
    pub notices: Shared<Vec<InputNotice>>,
    pub opened: Rc<RefCell<Vec<String>>>,
    pub alive: Rc<RefCell<HashMap<u32, u64>>>,
    pub fail_act: Arc<Mutex<bool>>,
    pub act_error: Arc<Mutex<Option<String>>>,
    pub panic_tree: Arc<AtomicBool>,
    pub panic_act: Arc<AtomicBool>,
    pub gate: Arc<Mutex<Option<Arc<AxGate>>>>,
    pub panic_post: Arc<AtomicBool>,
    pub post_gate: Arc<Mutex<Option<Arc<AxGate>>>>,
    pub post_thread: Arc<Mutex<Option<String>>>,
}

/// Fake backends. `target` makes the fake capture report frames from that
/// app instance and lists one window for it; it is also alive in the probe.
pub fn backends(target: Option<TargetBinding>) -> (Backends, FakeHandles) {
    let mut capture = FakeCapture::new();
    let probe = FakeProbe::default();
    if let Some(t) = target {
        capture.owner = Some(t);
        capture.windows.push(WindowInfo { owner: t, rect: [100.0, 100.0, 800.0, 500.0], on_screen: true });
        probe.alive.borrow_mut().insert(t.pid, t.start_time);
    }
    let ax = FakeAccessibility::default();
    let input = FakeInput::default();
    let apps = FakeApps::default();
    let handles = FakeHandles {
        grabs: capture.grabs.clone(),
        tree: ax.tree.clone(),
        acted: ax.acted.clone(),
        ax_reads: ax.reads.clone(),
        posted: input.posted.clone(),
        notices: input.notices.clone(),
        opened: apps.opened.clone(),
        alive: probe.alive.clone(),
        fail_act: ax.fail.clone(),
        act_error: ax.act_error.clone(),
        panic_tree: ax.panic_tree.clone(),
        panic_act: ax.panic_act.clone(),
        gate: ax.gate.clone(),
        panic_post: input.panic_post.clone(),
        post_gate: input.gate.clone(),
        post_thread: input.thread_name.clone(),
    };
    (
        Backends {
            capture: Box::new(capture),
            ax: Box::new(ax),
            input: Box::new(input),
            probe: Box::new(probe),
            apps: Box::new(apps),
        },
        handles,
    )
}
