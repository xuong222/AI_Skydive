//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries,
//! and record live transcripts for the window to show.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.
//!
//! Accessibility (`tree` and `act`) runs on a worker thread named
//! `freefall-uia`. This thread publishes the result. Pointer and keyboard
//! input (`Input::post`, including SendInput and its sleeps) runs on a
//! worker thread named `freefall-input`. This thread records the command
//! result when that worker replies. The two workers stay separate.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{Accessibility, AxAction, Backends, FoundApp, Input, InputNotice, refuse_open_name};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::plan::{self, Mapping, PlannedEvent};
use crate::privacy::{self, AxNode, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;

struct Executed {
    observed: Value,
    status: Option<CommandStatus>,
}

fn noop_status(line: &Line) -> Option<CommandStatus> {
    let verb = match line {
        Line::Wait { .. } => "wait",
        Line::NoInput { verb } => verb.as_str(),
        _ => return None,
    };
    // say, done, note, task, inspect and wait do not change the screen.
    // `point` only asks for a later click, so the action is not finished.
    match verb {
        "say" | "done" | "note" | "task" | "inspect" | "wait" => Some(CommandStatus::Succeeded),
        "point" => Some(CommandStatus::Accepted),
        _ => None,
    }
}

fn executed(via: &str, observed: Value) -> Executed {
    let status = match via {
        via if via.starts_with("ax-") => Some(CommandStatus::Succeeded),
        // dry-run, sendinput, hid-events, and any other posted via: the call
        // returned, but nothing read the app back.
        _ => Some(CommandStatus::Unverified),
    };
    Executed { observed, status }
}

fn finish(cmd_id: String, at: f64, outcome: Result<Executed, String>) -> CommandResult {
    match outcome {
        Err(error) if error == "unverified" => CommandResult {
            cmd_id,
            ok: true,
            at,
            error: None,
            observed: None,
            status: Some(CommandStatus::Unverified),
        },
        Err(error) => CommandResult { cmd_id, ok: false, at, error: Some(error), observed: None, status: None },
        Ok(done) => CommandResult {
            cmd_id,
            ok: true,
            at,
            error: None,
            observed: Some(done.observed),
            status: done.status,
        },
    }
}
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};

enum AxJob {
    Stop,
    Tree { id: u64, target: TargetBinding, region: [f64; 4], frame: [u32; 2] },
    Act { id: u64, target: TargetBinding, element: AxElement, action: AxAction },
}

enum AxReply {
    Tree { id: u64, result: Result<Vec<AxNode>, String> },
    Act { id: u64, result: Result<&'static str, String> },
}

struct TableRead {
    seq: u32,
    target: TargetBinding,
    region: [f64; 4],
    size: [u32; 2],
}

struct TreeReq {
    target: TargetBinding,
    region: [f64; 4],
    frame: [u32; 2],
    element: AxElement,
    action: AxAction,
}

struct PostReq {
    events: Vec<PlannedEvent>,
    target: Option<TargetBinding>,
}

enum RunStep {
    Done(Executed),
    ReadTree(TreeReq),
    Post(PostReq),
}

enum Step {
    Done(CommandResult),
    Waiting,
}

struct PausedBatch {
    cmds: Vec<WireCommand>,
    index: usize,
    results: Vec<CommandResult>,
}

enum Inflight {
    Table { id: u64, seq: u32, target: TargetBinding, size: [u32; 2] },
    Query { id: u64, query_id: String, app: Option<String>, target: TargetBinding, frame: [u32; 2] },
    Recheck { id: u64, req: TreeReq },
    Act { id: u64, cmd_id: String, read_back: Value },
}

struct IdleAx;

impl Accessibility for IdleAx {
    fn tree(&mut self, _: TargetBinding, _: [f64; 4], _: [u32; 2]) -> Result<Vec<AxNode>, String> {
        Err("accessibility is not on the session thread".into())
    }
    fn act(&mut self, _: TargetBinding, _: &AxElement, _: &AxAction) -> Result<&'static str, String> {
        Err("accessibility is not on the session thread".into())
    }
}

fn spawn_ax(ax: Box<dyn Accessibility + Send>) -> (Sender<AxJob>, Receiver<AxReply>, JoinHandle<()>) {
    let (job_tx, job_rx) = mpsc::channel();
    let (reply_tx, reply_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("freefall-uia".into())
        .spawn(move || ax_loop(ax, job_rx, reply_tx))
        .expect("spawn accessibility worker");
    (job_tx, reply_rx, handle)
}

fn ax_loop(mut ax: Box<dyn Accessibility + Send>, jobs: Receiver<AxJob>, replies: Sender<AxReply>) {
    while let Ok(job) = jobs.recv() {
        let reply = match job {
            AxJob::Stop => break,
            // A panic in one read or action must not kill this thread. The
            // session still has that request in flight; if the worker dies
            // here, the request never finishes and later queries fail too.
            AxJob::Tree { id, target, region, frame } => AxReply::Tree {
                id,
                result: catch_unwind(AssertUnwindSafe(|| ax.tree(target, region, frame))).unwrap_or_else(|_| Err("accessibility worker panicked".into())),
            },
            AxJob::Act { id, target, element, action } => AxReply::Act {
                id,
                result: catch_unwind(AssertUnwindSafe(|| ax.act(target, &element, &action))).unwrap_or_else(|_| Err("accessibility worker panicked".into())),
            },
        };
        if replies.send(reply).is_err() {
            break;
        }
    }
}

struct IdleInput;

impl Input for IdleInput {
    fn name(&self) -> &'static str {
        "input is not on the session thread"
    }
    fn post(&mut self, _: &[PlannedEvent], _: Mode, _: Option<TargetBinding>) -> Result<&'static str, String> {
        Err("input is not on the session thread".into())
    }
}

/// The input backend lives here. The worker takes it out for `post`, so a
/// sleep inside SendInput does not hold the lock the session uses for held
/// keys and stop notices.
struct InputShare {
    slot: Mutex<Option<Box<dyn Input + Send>>>,
}

struct InputPost {
    id: u64,
    cmd_id: String,
}

enum InputJob {
    Stop,
    Post { id: u64, events: Vec<PlannedEvent>, mode: Mode, target: Option<TargetBinding> },
}

struct InputReply {
    id: u64,
    result: Result<&'static str, String>,
}

fn spawn_input(input: Box<dyn Input + Send>) -> (Arc<InputShare>, Sender<InputJob>, Receiver<InputReply>, JoinHandle<()>) {
    let share = Arc::new(InputShare { slot: Mutex::new(Some(input)) });
    let (job_tx, job_rx) = mpsc::channel();
    let (reply_tx, reply_rx) = mpsc::channel();
    let worker = Arc::clone(&share);
    let handle = std::thread::Builder::new()
        .name("freefall-input".into())
        .spawn(move || input_loop(worker, job_rx, reply_tx))
        .expect("spawn input worker");
    (share, job_tx, reply_rx, handle)
}

fn input_loop(share: Arc<InputShare>, jobs: Receiver<InputJob>, replies: Sender<InputReply>) {
    while let Ok(job) = jobs.recv() {
        let InputJob::Post { id, events, mode, target } = job else { break };
        // Drop the slot lock before `post`. SendInput sleeps inside that
        // call, and this thread must not sit on the lock while it does.
        let taken = {
            let mut slot = share.slot.lock().unwrap_or_else(|p| p.into_inner());
            slot.take()
        };
        let Some(mut input) = taken else {
            let reply = InputReply { id, result: Err("input backend missing".into()) };
            if replies.send(reply).is_err() {
                break;
            }
            continue;
        };
        // A panic in one post must not kill this thread. The session still
        // has that command in flight; if the worker dies here, the command
        // never finishes and later posts fail too.
        let result = catch_unwind(AssertUnwindSafe(|| input.post(&events, mode, target)))
            .unwrap_or_else(|_| Err("input worker panicked".into()));
        *share.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(input);
        if replies.send(InputReply { id, result }).is_err() {
            break;
        }
    }
}

/// Something the window shell draws or speaks. The headless client records
/// these and does not show them.
#[derive(Debug, Clone, PartialEq)]
pub enum UiNote {
    Say(String),
    /// Screen pixels. The companion sits here.
    Point { x: f64, y: f64 },
    Ink(InkDraw),
    Confirm(ConfirmRequest),
    /// PCM16, 24 kHz, mono, from the brain. The Windows shell plays it.
    /// `say` is spoken separately.
    Voice(Vec<u8>),
    /// `live.transcript`. The window shows the text.
    Transcript(LiveTranscript),
    /// `live.state` from the brain.
    Live(LiveState),
    /// `live.activity`. `interrupted` is a barge-in.
    Activity(LiveActivity),
    /// `computer.label.updated`. `detail` is the optional longer text.
    Label { label: String, detail: Option<String> },
    /// `error` message from the brain. The log line is kept separately.
    BrainError(String),
}
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.1".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// Advertise `live` and `voice.out`. The window sets this. A headless run
    /// leaves it off, so the brain does not treat that process as a live client.
    pub live: bool,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            live: false,
        }
    }
}

/// `ax.query` always. `ax.elements` only with a bound target: those tables are
/// that app's elements. `live` and `voice.out` only when the client asked.
fn advertised(target_app: bool, live: bool) -> Vec<String> {
    let mut capabilities = Vec::new();
    for cap in CAPABILITIES {
        let keep = match cap {
            "ax.elements" => target_app,
            "live" | "voice.out" => live,
            _ => true,
        };
        if keep {
            capabilities.push(cap.to_string());
        }
    }
    capabilities
}

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;

struct PrevJpeg {
    width: u32,
    height: u32,
    jpeg: Vec<u8>,
}

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    /// Last encoded frame when the capture backend did not diff pixels.
    /// Matching bytes are an empty `changed_rect`; any other bytes are the
    /// whole frame. A frame that was sent never leaves the rectangle out.
    prev_jpeg: Option<PrevJpeg>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    ax_tx: Option<Sender<AxJob>>,
    ax_rx: Receiver<AxReply>,
    ax_thread: Option<JoinHandle<()>>,
    ax_ids: u64,
    inflight: Option<Inflight>,
    input_share: Arc<InputShare>,
    input_tx: Option<Sender<InputJob>>,
    input_rx: Receiver<InputReply>,
    input_thread: Option<JoinHandle<()>>,
    input_ids: u64,
    input_inflight: Option<InputPost>,
    /// Last held keys read while the input backend was idle. A drive post
    /// borrows the backend, so `held_keys` returns this instead of waiting.
    held_cache: Mutex<Vec<String>>,
    batch: Option<PausedBatch>,
    queued_tables: VecDeque<TableRead>,
    queued_events: VecDeque<BrainEvent>,
    table_error: Option<String>,
    query_error: Option<String>,
    in_service: bool,
    in_wait: u32,
    arbiter: InputArbiter,
    in_flight: Vec<String>,
    stopped: bool,
    /// Set when the user takes over. Every command still in this batch stops.
    /// Esc is `stopped` for the rest of the session. Cleared when the batch ends.
    took_over: bool,
    pending_confirm: Option<ConfirmRequest>,
    audio_seq: u32,
    /// Called from `wait_ms` so a window can send audio and capture during a wait.
    on_idle: Option<Box<dyn FnMut(&mut Client<T>)>>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    pub notes: Vec<UiNote>,
    /// Latest `clock.report` for each command, in the order they were first seen.
    /// A later report for the same command replaces that entry.
    pub clocks: Vec<ClockReport>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, mut b: Backends) -> Self {
        let ax = std::mem::replace(&mut b.ax, Box::new(IdleAx));
        let (ax_tx, ax_rx, ax_thread) = spawn_ax(ax);
        let input = std::mem::replace(&mut b.input, Box::new(IdleInput));
        let (input_share, input_tx, input_rx, input_thread) = spawn_input(input);
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            frames: VecDeque::new(),
            prev_jpeg: None,
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            ax_tx: Some(ax_tx),
            ax_rx,
            ax_thread: Some(ax_thread),
            ax_ids: 0,
            inflight: None,
            input_share,
            input_tx: Some(input_tx),
            input_rx,
            input_thread: Some(input_thread),
            input_ids: 0,
            input_inflight: None,
            held_cache: Mutex::new(Vec::new()),
            batch: None,
            queued_tables: VecDeque::new(),
            queued_events: VecDeque::new(),
            table_error: None,
            query_error: None,
            in_service: false,
            in_wait: 0,
            arbiter: InputArbiter::new(),
            in_flight: Vec::new(),
            stopped: false,
            took_over: false,
            pending_confirm: None,
            audio_seq: 0,
            on_idle: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            notes: Vec::new(),
            clocks: Vec::new(),
        }
    }

    /// The on-screen app `name` refers to, as the executable name capture would bind.
    pub fn find_app_name(&self, name: &str) -> Option<String> {
        self.b.capture.find_app(name).map(|app: FoundApp| app.name)
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let capabilities = advertised(target_app.is_some(), self.cfg.live);
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays: self.b.capture.displays(),
            modes,
            mode: self.cfg.mode,
            input_backend: if matches!(self.cfg.mode, Mode::DryRun | Mode::Guide) {
                "dry-run".into()
            } else {
                self.input_name()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(BrainEvent::SessionCreated(c)) = self.pump(deadline - Instant::now())? {
                return Ok(c);
            }
        }
        Err("no session.created from the brain".into())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// One microphone chunk: PCM16, 24 kHz, mono.
    pub fn send_audio(&mut self, pcm: &[u8]) -> Result<(), String> {
        if pcm.is_empty() || pcm.len() % 2 != 0 {
            return Err("audio must be PCM16".into());
        }
        self.audio_seq = self.audio_seq.wrapping_add(1);
        self.t.send_binary(media::encode(MediaKind::AudioIn, self.now(), self.audio_seq, pcm))
    }

    /// The utterance is finished. `input.audio.end` carries an empty object.
    pub fn end_audio(&mut self) -> Result<(), String> {
        self.send(ev::INPUT_AUDIO_END, &json!({}))
    }

    /// `live.start`. No provider: the brain uses the one it was configured with.
    pub fn start_live(&mut self, provider: Option<&str>) -> Result<(), String> {
        self.send(ev::LIVE_START, &LiveStart { provider: provider.map(str::to_string) })
    }

    /// `live.stop`. The brain ends the live session and answers with `live.state`.
    pub fn stop_live(&mut self) -> Result<(), String> {
        self.send(ev::LIVE_STOP, &json!({}))
    }

    /// Install a hook that `wait_ms` calls before each sleep.
    /// The hook runs on the session thread and must not call `pump`.
    pub fn set_on_idle(&mut self, hook: Option<Box<dyn FnMut(&mut Self)>>) {
        self.on_idle = hook;
    }

    pub fn take_notes(&mut self) -> Vec<UiNote> {
        std::mem::take(&mut self.notes)
    }

    /// Apply hook stops. Esc twice ends the session. A takeover NACKs what is
    /// in flight and stops the command that is waiting.
    pub fn drain_notices(&mut self) -> Result<(), String> {
        let notices = self.take_input_notices();
        for notice in notices {
            if notice.kill {
                self.stopped = true;
            } else {
                self.took_over = true;
            }
            if !notice.kill && self.in_flight.is_empty() && notice.released.is_empty() {
                continue;
            }
            let nack = InputNack {
                scope: if notice.kill { NackScope::Escape } else { NackScope::UserInput },
                cmd_ids: self.in_flight.clone(),
                released: notice.released,
            };
            self.send(ev::INPUT_NACK, &nack)?;
        }
        Ok(())
    }

    pub fn take_confirm(&mut self) -> Option<ConfirmRequest> {
        self.pending_confirm.take()
    }

    pub fn answer_confirm(&mut self, confirm_id: &str, approved: bool) -> Result<(), String> {
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply { confirm_id: confirm_id.to_string(), approved: approved && !self.stopped },
        )
    }

    /// Whole frame the first time, empty when this JPEG matches the last one
    /// sent, whole frame again when the bytes differ. Used only when the
    /// capture backend did not compare pixels.
    fn jpeg_changed(&self, width: u32, height: u32, jpeg: &[u8]) -> Vec<i64> {
        match &self.prev_jpeg {
            Some(prev) if prev.width == width && prev.height == height && prev.jpeg == jpeg => Vec::new(),
            _ => vec![0, 0, i64::from(width), i64::from(height)],
        }
    }

    /// Capture and send one frame if the scope allows it. The target's element
    /// table is read on the accessibility worker and published when that read
    /// finishes, so a slow tree walk does not hold the frame. Returns whether
    /// a frame was sent. `changed_rect` is the dirty rectangle in that frame's
    /// pixels, or empty when the picture matches the one sent before it.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        self.service_light()?;
        if let Some(err) = self.table_error.take() {
            return Err(err);
        }
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        let mut frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log.push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        let from_pixels = self.b.capture.last_changed_rect();
        let changed_rect = from_pixels.clone().unwrap_or_else(|| self.jpeg_changed(frame.width, frame.height, &frame.jpeg));
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t.send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: Some(changed_rect),
            region: private.then_some(plan.region),
            windows: plan.windows,
        };
        self.send(ev::FRAME_META, &meta)?;
        if from_pixels.is_some() {
            self.prev_jpeg = None;
        } else {
            self.prev_jpeg = Some(PrevJpeg { width: frame.width, height: frame.height, jpeg: std::mem::take(&mut frame.jpeg) });
        }
        // Both sends succeeded. A grab that was not sent is not the baseline.
        self.b.capture.commit_frame();
        self.frames.push_back((seq, Mapping { region: plan.region, frame: size }));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.enqueue_table(TableRead { seq, target, region: plan.region, size })?;
        }
        self.service_light()?;
        Ok(true)
    }

    fn emit_table(&mut self, seq: u32, target: TargetBinding, size: [u32; 2], tree: Result<Vec<AxNode>, String>) -> Result<(), String> {
        let tree = match tree {
            Ok(tree) => tree,
            // A panicked worker is a stuck reader, not an empty app. Anything
            // else is published as an empty table so capture keeps running and
            // the brain is not left waiting for elements that will never arrive.
            Err(err) if err.contains("panicked") => {
                if self.table_error.is_none() {
                    self.table_error = Some(err);
                }
                return Ok(());
            }
            Err(err) => {
                self.log.push(format!("accessibility: {err}"));
                Vec::new()
            }
        };
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref().is_some_and(|(prev, prev_size)| prev == &elements && *prev_size == size)
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements { table, frame_seq: seq, frame: size, elements: None, truncated: None, unchanged: Some(true) },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message. Accessibility work that is
    /// already finished is published first. A query or element action still
    /// running does not extend this wait.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        self.service(false)?;
        if let Some(err) = self.query_error.take() {
            return Err(err);
        }
        let text = match self.t.recv(timeout)? {
            None => return Ok(None),
            Some(Incoming::Binary(b)) => {
                if let Ok((MediaKind::VoiceOut, _, _, payload)) = media::decode(&b) {
                    self.notes.push(UiNote::Voice(payload.to_vec()));
                }
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err("brain closed the session".into()),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        if self.defer_brain(&event) {
            self.queued_events.push_back(event.clone());
            return Ok(Some(event));
        }
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn defer_brain(&self, event: &BrainEvent) -> bool {
        // A confirmation does not use the input worker. Answer it while a
        // drive post is waiting, so a slow SendInput does not freeze the prompt.
        // An accessibility read still holds it: that reply is published first.
        if matches!(event, BrainEvent::ConfirmRequest(_)) && self.inflight.is_none() && self.queued_events.is_empty() {
            return false;
        }
        let busy = self.inflight.is_some() || self.input_inflight.is_some() || self.batch.is_some() || !self.queued_events.is_empty();
        busy && matches!(event, BrainEvent::Commands(_) | BrainEvent::AxQuery(_) | BrainEvent::ConfirmRequest(_))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => {
                self.labels.push(l.label.clone());
                self.notes.push(UiNote::Label { label: l.label.clone(), detail: l.detail.clone() });
            }
            BrainEvent::Say(s) => {
                self.said.push(s.text.clone());
                self.notes.push(UiNote::Say(s.text.clone()));
            }
            BrainEvent::Ink(ink) => self.notes.push(UiNote::Ink(self.map_ink_event(ink))),
            BrainEvent::Error(e) => {
                self.log.push(format!("brain error {}: {}", e.code, e.message));
                self.notes.push(UiNote::BrainError(e.message.clone()));
            }
            BrainEvent::Commands(c) => {
                if self.inflight.is_some() || self.batch.is_some() {
                    self.queued_events.push_back(BrainEvent::Commands(c.clone()));
                } else {
                    self.in_flight = c.cmds.iter().map(|c| c.cmd_id.clone()).collect();
                    self.batch = Some(PausedBatch { cmds: c.cmds.clone(), index: 0, results: Vec::new() });
                    self.continue_batch()?;
                }
            }
            BrainEvent::ConfirmRequest(r) => {
                if self.cfg.confirm == ConfirmPolicy::Ask {
                    self.pending_confirm = Some(r.clone());
                    self.notes.push(UiNote::Confirm(r.clone()));
                } else {
                    let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                    self.log.push(format!("confirm {approved}: {}", r.summary));
                    self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id: r.confirm_id.clone(), approved })?;
                }
            }
            BrainEvent::AxQuery(q) => self.start_query(q)?,
            BrainEvent::LiveState(s) => self.notes.push(UiNote::Live(s.clone())),
            BrainEvent::LiveTranscript(t) => self.notes.push(UiNote::Transcript(t.clone())),
            BrainEvent::LiveActivity(a) => self.notes.push(UiNote::Activity(a.clone())),
            BrainEvent::SafetyStarted(_) => {}
            BrainEvent::SafetyFinished(event) => {
                if let Some(why) = event.block_reason() {
                    self.log.push(format!("blocked: {why}"));
                }
            }
            BrainEvent::Clock(clock) => self.remember_clock(clock.clone()),
            BrainEvent::TaskUpdated(_) | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Keep one clock row per command. A later report fills in clocks that
    /// were missing the first time.
    fn remember_clock(&mut self, clock: ClockReport) {
        if let Some(slot) = self.clocks.iter_mut().find(|have| have.cmd_id == clock.cmd_id) {
            *slot = clock;
        } else {
            self.clocks.push(clock);
        }
    }

    fn step(&mut self, c: &WireCommand) -> Result<Step, String> {
        self.set_input_busy(true);
        match self.run(c) {
            Err(error) => {
                let drained = self.drain_notices();
                self.set_input_busy(false);
                drained?;
                Ok(Step::Done(finish(c.cmd_id.clone(), self.now(), Err(error))))
            }
            Ok(RunStep::Done(done)) => {
                let drained = self.drain_notices();
                self.set_input_busy(false);
                drained?;
                Ok(Step::Done(finish(c.cmd_id.clone(), self.now(), Ok(done))))
            }
            Ok(RunStep::ReadTree(req)) => {
                if let Err(err) = self.start_recheck(req) {
                    self.set_input_busy(false);
                    return Err(err);
                }
                Ok(Step::Waiting)
            }
            Ok(RunStep::Post(req)) => {
                if let Err(err) = self.start_post(c.cmd_id.clone(), req) {
                    self.set_input_busy(false);
                    return Err(err);
                }
                Ok(Step::Waiting)
            }
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<RunStep, String> {
        if let Err(why) = self.refuse_cancelled() {
            return Err(why);
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if let Line::Wait { ms } = line {
            return self.wait_ms(ms).map(RunStep::Done);
        }
        if let Line::Open { name } = line {
            return self.run_open(&name).map(RunStep::Done);
        }
        if let Line::Ink { .. } = &line {
            let mapping = self.mapping_for(c);
            return self.draw_ink(&line, mapping).map(RunStep::Done);
        }
        if !line.posts_input() {
            return Ok(RunStep::Done(Executed { observed: json!({ "via": "noop" }), status: noop_status(&line) }));
        }
        if self.cfg.mode == Mode::Guide {
            return Err("guide_mode: Guide never acts".into());
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self.frames.iter().find(|(s, _)| *s == seq).map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if let Some((px, py)) = line.point()
            && let Ok((x, y)) = mapping.to_global(px, py)
        {
            self.notes.push(UiNote::Point { x, y });
        }
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(RunStep::Done(executed("dry-run", json!({ "via": "dry-run", "planned": planned }))));
        }
        // Element lines already returned through Accessibility::act. Anything
        // else in background would be pointer or keyboard input, which is not
        // attempted and not retried through Input::post. Alt+F4 and a click on
        // a window's close button close that window instead: they are how a
        // window is closed, and they are not a file delete. Drive posts run on
        // `freefall-input`; this thread records the command result when that
        // worker replies.
        if self.cfg.mode == Mode::Background {
            if let Some(done) = self.close_in_background(&line, target, &mapping)? {
                return Ok(done);
            }
            return Err("bad_command: background acts only through accessibility".into());
        }
        Ok(RunStep::Post(PostReq { events, target }))
    }

    /// Alt+F4, or a click on a close button, closes that window and does not
    /// post a key or move the pointer. A click anywhere else is not a close.
    fn close_in_background(
        &mut self,
        line: &Line,
        target: Option<TargetBinding>,
        mapping: &Mapping,
    ) -> Result<Option<RunStep>, String> {
        let at = match line {
            Line::Press { keys } if lines::alt_f4(keys) => None,
            Line::Click { x, y, .. } | Line::Double { x, y } => Some(mapping.to_global(*x, *y)?),
            _ => return Ok(None),
        };
        match self.b.apps.close_window(target, at) {
            Ok(via) => Ok(Some(RunStep::Done(executed(via, json!({ "via": via }))))),
            Err(err) if err == "not_close_button" => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Sleep, in short slices, so Esc or a takeover ends the wait.
    /// The idle hook runs before each slice, still on this thread.
    fn wait_ms(&mut self, ms: u64) -> Result<Executed, String> {
        self.in_wait += 1;
        let result = self.wait_inner(ms);
        self.in_wait -= 1;
        result
    }

    fn wait_inner(&mut self, ms: u64) -> Result<Executed, String> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            self.drain_notices()?;
            if let Err(why) = self.refuse_cancelled() {
                return Err(why);
            }
            self.service_light()?;
            self.fire_idle();
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
        Ok(Executed { observed: json!({ "via": "noop" }), status: Some(CommandStatus::Succeeded) })
    }

    /// Take the hook off `self` before calling it, so the hook can use the client.
    /// A hook that installs a replacement keeps that replacement.
    fn fire_idle(&mut self) {
        let Some(mut hook) = self.on_idle.take() else {
            return;
        };
        hook(self);
        if self.on_idle.is_none() {
            self.on_idle = Some(hook);
        }
    }

    fn run_open(&mut self, name: &str) -> Result<Executed, String> {
        let name = refuse_open_name(name)?;
        if self.cfg.mode == Mode::Guide {
            return Err("guide_mode: Guide never acts".into());
        }
        if self.cfg.mode == Mode::Drive && !self.cfg.drive_consent {
            return Err("bad_command: drive needs consent".into());
        }
        if self.cfg.mode == Mode::DryRun {
            return Ok(executed("dry-run", json!({ "via": "dry-run", "planned": [format!("open \"{name}\"")] })));
        }
        let private_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.as_str()),
            CaptureScope::FullScreen { .. } => None,
        };
        let via = self.b.apps.open(name, private_app)?;
        Ok(executed(via, json!({ "via": via })))
    }

    fn draw_ink(&mut self, line: &Line, mapping: Option<Mapping>) -> Result<Executed, String> {
        let Line::Ink { shape, nums, label } = line else { unreachable!() };
        let place = |x: f64, y: f64| match mapping {
            Some(m) => m.pixel(x, y),
            None => (x, y),
        };
        if shape == "element" {
            let n = u32::try_from(nums.first().copied().unwrap_or(0)).unwrap_or(0);
            let (_, table) = self.tables.back().ok_or("stale_target")?;
            let el = table.iter().find(|e| e.n == Some(n)).ok_or("stale_target")?;
            let (x, y) = place(el.x as f64 + el.w as f64 / 2.0, el.y as f64 + el.h as f64 / 2.0);
            self.notes.push(UiNote::Point { x, y });
            self.notes.push(UiNote::Ink(InkDraw {
                shape: "point".into(),
                params: json!({ "x": x, "y": y, "label": label }),
                color: None,
                ttl_ms: Some(4000),
            }));
        } else if shape == "clear" {
            self.notes.push(UiNote::Ink(InkDraw { shape: "clear".into(), params: json!({}), color: None, ttl_ms: None }));
        } else {
            let raw: Vec<f64> = nums.iter().map(|n| *n as f64).collect();
            let mapped = match mapping {
                Some(m) => map_ink_nums(&m, shape, &raw),
                None => raw,
            };
            let (x, y) = match mapped.as_slice() {
                [x, y, ..] => (*x, *y),
                _ => (0.0, 0.0),
            };
            if shape == "point" {
                self.notes.push(UiNote::Point { x, y });
            }
            let mut params = json!({ "nums": mapped, "label": label });
            if let Some(obj) = params.as_object_mut() {
                obj.insert("x".into(), json!(x));
                obj.insert("y".into(), json!(y));
            }
            self.notes.push(UiNote::Ink(InkDraw { shape: shape.clone(), params, color: None, ttl_ms: Some(4000) }));
        }
        Ok(Executed { observed: json!({ "via": "noop", "ink": shape }), status: Some(CommandStatus::Succeeded) })
    }

    /// The frame the command named, or the newest frame when it did not.
    fn mapping_for(&self, c: &WireCommand) -> Option<Mapping> {
        let named = c.frame_seq.or(c.seq).and_then(|seq| self.frames.iter().find(|(s, _)| *s == seq).map(|(_, m)| *m));
        named.or_else(|| self.frames.back().map(|(_, m)| *m))
    }

    /// `ink.draw` params are screenshot pixels. The overlay paints global points.
    fn map_ink_event(&self, ink: &InkDraw) -> InkDraw {
        let Some((_, mapping)) = self.frames.back().copied() else { return ink.clone() };
        let mut ink = ink.clone();
        let shape = ink.shape.clone();
        let Some(obj) = ink.params.as_object_mut() else { return ink };
        let num = |obj: &serde_json::Map<String, Value>, key: &str| obj.get(key).and_then(|v| v.as_f64());
        if let (Some(x), Some(y)) = (num(obj, "x"), num(obj, "y")) {
            let (gx, gy) = mapping.pixel(x, y);
            obj.insert("x".into(), json!(gx));
            obj.insert("y".into(), json!(gy));
        }
        for (xk, yk) in [("x1", "y1"), ("x2", "y2")] {
            if let (Some(x), Some(y)) = (num(obj, xk), num(obj, yk)) {
                let (gx, gy) = mapping.pixel(x, y);
                obj.insert(xk.into(), json!(gx));
                obj.insert(yk.into(), json!(gy));
            }
        }
        let (sx, sy) = mapping.scale();
        if let Some(w) = num(obj, "w") {
            obj.insert("w".into(), json!(w * sx));
        }
        if let Some(h) = num(obj, "h") {
            obj.insert("h".into(), json!(h * sy));
        }
        if let Some(r) = num(obj, "r") {
            obj.insert("r".into(), json!(r * sx));
        }
        if let Some(nums) = obj.get("nums").and_then(|v| v.as_array()).cloned() {
            let vals: Vec<f64> = nums.iter().filter_map(|v| v.as_f64()).collect();
            obj.insert("nums".into(), json!(map_ink_nums(&mapping, &shape, &vals)));
        }
        ink
    }

    fn refuse_cancelled(&self) -> Result<(), String> {
        if self.stopped {
            Err("bad_command: stopped by the user".into())
        } else if self.took_over {
            Err("bad_command: user took over".into())
        } else {
            Ok(())
        }
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<RunStep, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let element = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // The re-read runs on the worker. Matching and the element action hop
        // back here only to publish, then `act` itself runs on the worker.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        Ok(RunStep::ReadTree(TreeReq { target, region: m.region, frame: m.frame, element, action }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let busy = !self.in_flight.is_empty();
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => {
                self.took_over = true;
                NackScope::UserInput
            }
            Decision::KillAll => {
                self.stopped = true;
                NackScope::Escape
            }
        };
        let nack = InputNack { scope, cmd_ids: self.in_flight.clone(), released: Vec::new() };
        self.send(ev::INPUT_NACK, &nack)?;
        Ok(d)
    }

    /// Keys the input backend is holding. An empty list means that backend
    /// is not tracking keys. A drive post in progress does not block this:
    /// the last keys read before that post are returned.
    pub fn held_keys(&self) -> Vec<String> {
        let fresh = match self.input_share.slot.try_lock() {
            Ok(slot) => slot.as_ref().map(|input| input.held_keys()),
            Err(TryLockError::Poisoned(p)) => p.into_inner().as_ref().map(|input| input.held_keys()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(keys) = fresh {
            *self.held_cache.lock().unwrap_or_else(|p| p.into_inner()) = keys.clone();
            keys
        } else {
            self.held_cache.lock().unwrap_or_else(|p| p.into_inner()).clone()
        }
    }

    fn input_name(&self) -> String {
        self.input_share
            .slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|input| input.name().to_string())
            .unwrap_or_else(|| "input".into())
    }

    fn set_input_busy(&self, busy: bool) {
        if let Some(input) = self.input_share.slot.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            input.set_busy(busy);
        }
    }

    /// Stop notices, unless a drive post currently has the backend. Those
    /// stay queued in the backend and are taken when the post puts it back.
    fn take_input_notices(&self) -> Vec<InputNotice> {
        match self.input_share.slot.try_lock() {
            Ok(mut slot) => slot.as_mut().map(|input| input.take_notices()).unwrap_or_default(),
            Err(TryLockError::Poisoned(p)) => p.into_inner().as_mut().map(|input| input.take_notices()).unwrap_or_default(),
            Err(TryLockError::WouldBlock) => Vec::new(),
        }
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(&mut self, held: Vec<String>, pointer: Point, frontmost: Option<TargetBinding>) -> Result<(), String> {
        self.service_light()?;
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }

    /// Publish accessibility results that have already finished. Does not wait.
    pub fn poll_accessibility(&mut self) -> Result<(), String> {
        self.service_light()
    }

    /// Block until accessibility work and drive posts queued so far have been
    /// published. The window loop does not call this.
    pub fn finish_accessibility(&mut self) -> Result<(), String> {
        self.service(true)?;
        if let Some(err) = self.query_error.take() {
            return Err(err);
        }
        if let Some(err) = self.table_error.take() {
            return Err(err);
        }
        Ok(())
    }

    fn service(&mut self, block: bool) -> Result<(), String> {
        if self.in_service || self.in_wait > 0 {
            return self.service_light();
        }
        self.in_service = true;
        let result = self.service_inner(block);
        self.in_service = false;
        result
    }

    fn service_inner(&mut self, block: bool) -> Result<(), String> {
        loop {
            // A confirmation queued behind an accessibility read should not
            // then wait out a drive post. Answer it once that read is done.
            if self.input_inflight.is_some() && self.inflight.is_none() {
                self.answer_queued_confirms()?;
            }
            let input = self.try_input()?;
            let ax = self.poll_reply(false)?;
            if input.is_some() || ax.is_some() {
                if let Some(reply) = input {
                    self.apply_input(reply)?;
                }
                if let Some(reply) = ax {
                    self.apply(reply)?;
                }
                continue;
            }
            if self.inflight.is_some() || self.input_inflight.is_some() {
                if !block {
                    return Ok(());
                }
                self.wait_one_reply()?;
                continue;
            }
            if self.batch.is_some() {
                self.continue_batch()?;
                continue;
            }
            if let Some(table) = self.queued_tables.pop_front() {
                self.start_table(table)?;
                continue;
            }
            if let Some(event) = self.queued_events.pop_front() {
                self.handle(&event)?;
                continue;
            }
            return Ok(());
        }
    }

    /// Publish finished reads and posts, and start the next queued table.
    /// Does not resume a command batch, so capture cannot re-enter itself
    /// through `wait`.
    fn service_light(&mut self) -> Result<(), String> {
        loop {
            let input = self.try_input()?;
            let ax = self.try_reply()?;
            if input.is_none() && ax.is_none() {
                break;
            }
            if let Some(reply) = input {
                self.apply_input(reply)?;
            }
            if let Some(reply) = ax {
                self.apply(reply)?;
            }
        }
        if self.inflight.is_none()
            && let Some(table) = self.queued_tables.pop_front()
        {
            self.start_table(table)?;
        }
        Ok(())
    }

    fn answer_queued_confirms(&mut self) -> Result<(), String> {
        let mut kept = VecDeque::new();
        let mut result = Ok(());
        for event in std::mem::take(&mut self.queued_events) {
            if result.is_ok() && matches!(event, BrainEvent::ConfirmRequest(_)) {
                if let Err(err) = self.handle(&event) {
                    result = Err(err);
                }
            } else {
                kept.push_back(event);
            }
        }
        self.queued_events = kept;
        result
    }

    fn wait_one_reply(&mut self) -> Result<(), String> {
        if self.inflight.is_some() && self.input_inflight.is_none() {
            let reply = self.recv_reply()?;
            return self.apply(reply);
        }
        if self.input_inflight.is_some() && self.inflight.is_none() {
            let reply = self.recv_input()?;
            return self.apply_input(reply);
        }
        loop {
            match self.input_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(reply) => return self.apply_input(reply),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err("input worker stopped".into()),
            }
            if let Some(reply) = self.try_reply()? {
                return self.apply(reply);
            }
            if self.inflight.is_none() && self.input_inflight.is_none() {
                return Ok(());
            }
        }
    }

    fn poll_reply(&mut self, block: bool) -> Result<Option<AxReply>, String> {
        if self.inflight.is_none() {
            return Ok(None);
        }
        if block { Ok(Some(self.recv_reply()?)) } else { self.try_reply() }
    }

    fn try_reply(&mut self) -> Result<Option<AxReply>, String> {
        match self.ax_rx.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err("accessibility worker stopped".into()),
        }
    }

    fn recv_reply(&mut self) -> Result<AxReply, String> {
        self.ax_rx.recv().map_err(|_| "accessibility worker stopped".into())
    }

    fn try_input(&mut self) -> Result<Option<InputReply>, String> {
        if self.input_inflight.is_none() {
            return Ok(None);
        }
        match self.input_rx.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err("input worker stopped".into()),
        }
    }

    fn recv_input(&mut self) -> Result<InputReply, String> {
        self.input_rx.recv().map_err(|_| "input worker stopped".into())
    }

    fn next_ax_id(&mut self) -> u64 {
        self.ax_ids = self.ax_ids.wrapping_add(1);
        self.ax_ids
    }

    fn submit(&mut self, job: AxJob) -> Result<(), String> {
        // One job at a time. `act` looks up the element in the tree the worker
        // just read; a second tree queued ahead of it replaces that tree.
        if self.inflight.is_some() {
            return Err("accessibility job already in flight".into());
        }
        self.ax_tx.as_ref().ok_or("accessibility worker stopped")?.send(job).map_err(|_| "accessibility worker stopped".into())
    }

    fn next_input_id(&mut self) -> u64 {
        self.input_ids = self.input_ids.wrapping_add(1);
        self.input_ids
    }

    /// One drive post at a time. The backend is on `freefall-input` for the
    /// whole call, including its sleeps. This thread only records the reply.
    fn start_post(&mut self, cmd_id: String, req: PostReq) -> Result<(), String> {
        if self.input_inflight.is_some() {
            return Err("input job already in flight".into());
        }
        let id = self.next_input_id();
        self.input_inflight = Some(InputPost { id, cmd_id });
        let job = InputJob::Post { id, events: req.events, mode: self.cfg.mode, target: req.target };
        if self.input_tx.as_ref().ok_or("input worker stopped")?.send(job).is_err() {
            self.input_inflight = None;
            return Err("input worker stopped".into());
        }
        Ok(())
    }

    fn apply_input(&mut self, reply: InputReply) -> Result<(), String> {
        let inflight = self.input_inflight.take().ok_or("input reply with nothing in flight")?;
        if inflight.id != reply.id {
            return Err("input reply did not match the request".into());
        }
        let outcome = match reply.result {
            Ok(via) => Ok(executed(via, json!({ "via": via }))),
            Err(err) => Err(err),
        };
        self.push_cmd_result(inflight.cmd_id, outcome)
    }

    fn enqueue_table(&mut self, table: TableRead) -> Result<(), String> {
        if self.inflight.is_some() {
            self.queued_tables.push_back(table);
            Ok(())
        } else {
            self.start_table(table)
        }
    }

    fn start_table(&mut self, table: TableRead) -> Result<(), String> {
        let id = self.next_ax_id();
        self.submit(AxJob::Tree { id, target: table.target, region: table.region, frame: table.size })?;
        self.inflight = Some(Inflight::Table { id, seq: table.seq, target: table.target, size: table.size });
        Ok(())
    }

    fn start_query(&mut self, q: &AxQuery) -> Result<(), String> {
        if self.inflight.is_some() || self.batch.is_some() {
            self.queued_events.push_back(BrainEvent::AxQuery(q.clone()));
            return Ok(());
        }
        let app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        // Only the bound target's elements; without one, nothing (no other app is read).
        let Some(target) = self.binding() else {
            return self.send(ev::AX_RESULT, &AxResult { query_id: q.query_id.clone(), app, elements: Vec::new(), frame: None });
        };
        let Some(m) = self.frames.back().map(|(_, m)| *m) else {
            return self.send(ev::AX_RESULT, &AxResult { query_id: q.query_id.clone(), app, elements: Vec::new(), frame: None });
        };
        let id = self.next_ax_id();
        self.submit(AxJob::Tree { id, target, region: m.region, frame: m.frame })?;
        self.inflight = Some(Inflight::Query { id, query_id: q.query_id.clone(), app, target, frame: m.frame });
        Ok(())
    }

    fn start_recheck(&mut self, req: TreeReq) -> Result<(), String> {
        let id = self.next_ax_id();
        self.submit(AxJob::Tree { id, target: req.target, region: req.region, frame: req.frame })?;
        self.inflight = Some(Inflight::Recheck { id, req });
        Ok(())
    }

    fn continue_batch(&mut self) -> Result<(), String> {
        while self.batch.is_some() {
            let cmd = {
                let batch = self.batch.as_ref().unwrap();
                if batch.index >= batch.cmds.len() { None } else { Some(batch.cmds[batch.index].clone()) }
            };
            // `wait` captures frames, and that starts a table read. The next
            // command has to stay here until the read replies, or its re-read
            // is a second job and `act` runs against the other tree.
            // A drive post is one input job; the next command waits for it too.
            if cmd.is_some() && (self.inflight.is_some() || self.input_inflight.is_some()) {
                return Ok(());
            }
            let Some(cmd) = cmd else {
                let results = self.batch.take().unwrap().results;
                self.set_input_busy(false);
                self.in_flight.clear();
                self.took_over = false;
                self.results.extend(results.iter().cloned());
                self.send(ev::COMMAND_RESULTS, &CommandResults { results })?;
                return Ok(());
            };
            match self.step(&cmd)? {
                Step::Done(result) => {
                    let batch = self.batch.as_mut().unwrap();
                    batch.results.push(result);
                    batch.index += 1;
                }
                Step::Waiting => return Ok(()),
            }
        }
        Ok(())
    }

    fn push_cmd_result(&mut self, cmd_id: String, outcome: Result<Executed, String>) -> Result<(), String> {
        let drained = self.drain_notices();
        self.set_input_busy(false);
        drained?;
        let result = finish(cmd_id, self.now(), outcome);
        let batch = self.batch.as_mut().ok_or("no command batch")?;
        batch.results.push(result);
        batch.index += 1;
        Ok(())
    }

    fn apply(&mut self, reply: AxReply) -> Result<(), String> {
        let inflight = self.inflight.take().ok_or("accessibility reply with nothing in flight")?;
        match (inflight, reply) {
            (Inflight::Table { id, seq, target, size }, AxReply::Tree { id: rid, result }) if id == rid => {
                self.emit_table(seq, target, size, result)
            }
            (Inflight::Query { id, query_id, app, target, frame }, AxReply::Tree { id: rid, result }) if id == rid => {
                self.publish_query(query_id, app, target, frame, result)
            }
            (Inflight::Recheck { id, req }, AxReply::Tree { id: rid, result }) if id == rid => self.resolve_recheck(req, result),
            (Inflight::Act { id, cmd_id, read_back }, AxReply::Act { id: rid, result }) if id == rid => {
                let outcome = match result {
                    Ok(via) => Ok(executed(via, json!({ "via": via, "element": read_back }))),
                    Err(err) => Err(err),
                };
                self.push_cmd_result(cmd_id, outcome)
            }
            _ => Err("accessibility reply did not match the request".into()),
        }
    }

    fn publish_query(
        &mut self,
        query_id: String,
        app: Option<String>,
        target: TargetBinding,
        frame: [u32; 2],
        result: Result<Vec<AxNode>, String>,
    ) -> Result<(), String> {
        let tree = match result {
            Ok(tree) => tree,
            Err(err) if err.contains("panicked") => {
                if self.query_error.is_none() {
                    self.query_error = Some(err);
                }
                return Ok(());
            }
            Err(err) => {
                self.log.push(format!("accessibility: {err}"));
                self.send(ev::AX_RESULT, &AxResult { query_id, app, elements: Vec::new(), frame: Some(frame) })?;
                return Ok(());
            }
        };
        let elements = privacy::element_table(&tree, target, frame).0;
        self.send(ev::AX_RESULT, &AxResult { query_id, app, elements, frame: Some(frame) })
    }

    fn resolve_recheck(&mut self, req: TreeReq, result: Result<Vec<AxNode>, String>) -> Result<(), String> {
        let cmd_id = self.batch.as_ref().and_then(|b| b.cmds.get(b.index).map(|c| c.cmd_id.clone())).unwrap_or_default();
        // The re-read already finished. A cancel that arrived while it ran
        // must not start the action.
        self.drain_notices()?;
        if let Err(why) = self.refuse_cancelled() {
            return self.push_cmd_result(cmd_id, Err(why));
        }
        let tree = match result {
            Ok(tree) => tree,
            Err(err) => return self.push_cmd_result(cmd_id, Err(err)),
        };
        let (now, _) = privacy::element_table(&tree, req.target, req.frame);
        let el = &req.element;
        let same = |e: &AxElement| {
            e.role == el.role
                && (e.title.as_ref(), e.label.as_ref(), e.placeholder.as_ref(), e.id.as_ref())
                    == (el.title.as_ref(), el.label.as_ref(), el.placeholder.as_ref(), el.id.as_ref())
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let Some(current) = now.into_iter().find(same) else {
            return self.push_cmd_result(cmd_id, Err("stale_target".into()));
        };
        if current.enabled == Some(false) && req.action != AxAction::Focus {
            return self.push_cmd_result(cmd_id, Err("element_disabled".into()));
        }
        let n = el.n.unwrap_or(0);
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match req.action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            let done = executed("dry-run", json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
            return self.push_cmd_result(cmd_id, Ok(done));
        }
        let id = self.next_ax_id();
        self.submit(AxJob::Act { id, target: req.target, element: current, action: req.action })?;
        self.inflight = Some(Inflight::Act { id, cmd_id, read_back });
        Ok(())
    }
}

/// Guide ink numbers are screenshot pixels. The overlay draws global points.
fn map_ink_nums(m: &Mapping, shape: &str, nums: &[f64]) -> Vec<f64> {
    let (sx, sy) = m.scale();
    match shape {
        "circle" if nums.len() >= 3 => {
            let (x, y) = m.pixel(nums[0], nums[1]);
            vec![x, y, nums[2] * sx]
        }
        "arrow" if nums.len() >= 4 => {
            let (x1, y1) = m.pixel(nums[0], nums[1]);
            let (x2, y2) = m.pixel(nums[2], nums[3]);
            vec![x1, y1, x2, y2]
        }
        "highlight" if nums.len() >= 4 => {
            let (x, y) = m.pixel(nums[0], nums[1]);
            vec![x, y, nums[2] * sx, nums[3] * sy]
        }
        "point" if nums.len() >= 2 => {
            let (x, y) = m.pixel(nums[0], nums[1]);
            let mut out = vec![x, y];
            out.extend_from_slice(&nums[2..]);
            out
        }
        _ => nums.to_vec(),
    }
}

impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        if let Some(tx) = self.input_tx.take() {
            let _ = tx.send(InputJob::Stop);
        }
        if let Some(handle) = self.input_thread.take() {
            let _ = handle.join();
        }
        if let Some(tx) = self.ax_tx.take() {
            let _ = tx.send(AxJob::Stop);
        }
        if let Some(handle) = self.ax_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn done(via: &str) -> Result<Executed, String> {
        Ok(executed(via, json!({ "via": via })))
    }

    #[test]
    fn status_follows_the_outcome_and_failures_stay_unmarked() {
        let failed = finish("c".into(), 1.0, Err("stale_target".into()));
        assert!(!failed.ok && failed.status.is_none() && failed.error.as_deref() == Some("stale_target"));
        let stopped = finish("c".into(), 1.0, Err("bad_command: stopped by the user".into()));
        assert!(stopped.status.is_none() && !matches!(stopped.status, Some(CommandStatus::Succeeded)));
        let unseen = finish("c".into(), 1.0, Err("unverified".into()));
        assert!(unseen.ok && unseen.error.is_none() && unseen.status == Some(CommandStatus::Unverified));
        assert_eq!(finish("c".into(), 1.0, done("dry-run")).status, Some(CommandStatus::Unverified));
        assert_eq!(finish("c".into(), 1.0, done("sendinput")).status, Some(CommandStatus::Unverified));
        assert_eq!(finish("c".into(), 1.0, done("ax-press")).status, Some(CommandStatus::Succeeded));
        assert_eq!(finish("c".into(), 1.0, done("ax-focus")).status, Some(CommandStatus::Succeeded));
        let posted = finish("c".into(), 1.0, done("hid-events"));
        assert!(posted.ok && posted.error.is_none() && posted.status == Some(CommandStatus::Unverified));
        let unknown = finish("c".into(), 1.0, done("other-via"));
        assert!(unknown.ok && unknown.error.is_none() && unknown.status == Some(CommandStatus::Unverified));
        let say = Executed { observed: json!({ "via": "noop" }), status: noop_status(&Line::NoInput { verb: "say".into() }) };
        assert_eq!(finish("c".into(), 1.0, Ok(say)).status, Some(CommandStatus::Succeeded));
        let point = Executed { observed: json!({ "via": "noop" }), status: noop_status(&Line::NoInput { verb: "point".into() }) };
        let point = finish("c".into(), 1.0, Ok(point));
        assert!(point.ok && point.error.is_none() && point.status == Some(CommandStatus::Accepted));
    }

    fn idle_client() -> Client<crate::transport::MemTransport> {
        let (backends, _) = crate::fakes::backends(None);
        let (client_end, _brain_end) = crate::transport::mem_pair();
        Client::new(ClientConfig::new("freefall-test/0.1"), client_end, backends)
    }

    #[test]
    fn wait_runs_the_idle_hook_before_each_slice() {
        let mut client = idle_client();
        client.set_on_idle(Some(Box::new(|client| {
            client.log.push("idle".into());
        })));
        client.wait_ms(45).unwrap();
        assert!(client.log.len() >= 2, "the hook runs on more than one slice");
    }

    #[test]
    fn wait_keeps_a_hook_the_idle_call_installs() {
        let mut client = idle_client();
        client.set_on_idle(Some(Box::new(|client| {
            client.set_on_idle(Some(Box::new(|client| {
                client.log.push("next".into());
            })));
            client.log.push("first".into());
        })));
        client.wait_ms(45).unwrap();
        assert_eq!(client.log.first().map(String::as_str), Some("first"));
        assert!(client.log.len() >= 2, "the replacement runs on a later slice");
        assert!(client.log[1..].iter().all(|line| line == "next"));
    }
}
