//! Drive-mode input through XTest, and the Esc / takeover hooks.
//!
//! [`XTestInput`] is the [`Input`] backend the X11 session installs. Drive
//! mode turns planned events into `XTestFakeInput` requests and sends them
//! only on Linux. A move is an absolute `MotionNotify` on the root, a click
//! is button 1, 2, or 3, and a key is the Xorg evdev keycode (`KEY_*` + 8),
//! the same key names the Windows client posts as virtual keys. Typed text
//! asks the server keymap which keycode produces that character. Dry-run,
//! background, and guide return before a request is built. Off Linux, drive
//! mode returns the same error as the other Linux backends and does not
//! report a post.
//!
//! The hooks are listen-only XInput2 raw events. They do not grab and they
//! do not swallow a key. Events from an XTEST device are this backend's own
//! posts, which is the job `EVENT_TAG` does on Windows, and they are ignored.
//! Every other event goes through the core [`InputArbiter`]. Esc twice is
//! [`InputNotice::kill`]; anything else the arbiter accepts is a takeover
//! (`kill` false). Both release the keys and buttons this backend is holding.
//! The session already reads that notice in `drain_notices`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;

use freefall_client_core::backend::{Input, InputNotice};
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::{Decision, InputArbiter, UserEvent, UserEventKind};
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
#[cfg(test)]
use x11rb::protocol::xtest::{FakeInputRequest, FAKE_INPUT_REQUEST};

use crate::atspi::NOT_LINUX;

const XTEST_VIA: &str = "xtest";
const ERR_DRY_RUN: &str = "bad_command: dry-run posts nothing";
const ERR_BACKGROUND: &str = "bad_command: background acts only through accessibility";
const ERR_GUIDE: &str = "guide_mode: Guide never acts";
const ERR_STOPPED: &str = "bad_command: stopped by the user";
const ERR_TOOK_OVER: &str = "bad_command: user took over";
const ERR_MODIFIER: &str = "bad_command: a modifier is held";
const ERR_POINTER: &str = "pointer outside the X screen";
const ERR_SCROLL: &str = "scroll distance exceeds the wheel range";

/// Xorg evdev keycode for Escape (`KEY_ESC` + 8). The hook treats this detail
/// as Esc; the core arbiter decides whether two of them are a kill.
pub const ESCAPE_KEYCODE: u8 = 9;

/// Linux `KEY_*` + 8. These are the positions `xev` reports on an evdev X
/// server, and they are the key names the command language already uses.
const NAMED: &[(&str, u8)] = &[
    ("escape", 9),
    ("esc", 9),
    ("backspace", 22),
    ("tab", 23),
    ("return", 36),
    ("enter", 36),
    ("control", 37),
    ("ctrl", 37),
    ("shift", 50),
    ("rightshift", 62),
    ("alt", 64),
    ("option", 64),
    ("space", 65),
    ("capslock", 66),
    ("rightcontrol", 105),
    ("rightoption", 108),
    ("home", 110),
    ("up", 111),
    ("pageup", 112),
    ("left", 113),
    ("right", 114),
    ("end", 115),
    ("down", 116),
    ("pagedown", 117),
    ("delete", 119),
    ("forwarddelete", 119),
    ("mute", 121),
    ("volumedown", 122),
    ("volumeup", 123),
    ("cmd", 133),
    ("win", 133),
    ("rightcmd", 134),
    ("help", 146),
];

/// Keycodes of one modifier, then the command names that count as "we are
/// holding it". Either side covers the group, as on Windows.
const MODIFIER_CODES: &[(&[u8], &[&str])] = &[
    (&[50, 62], &["shift", "rightshift"]),
    (&[37, 105], &["control", "ctrl", "rightcontrol"]),
    (&[64, 108], &["alt", "option", "rightoption"]),
    (&[133, 134], &["cmd", "win", "rightcmd"]),
];

/// One `XTestFakeInput` request. `time` is CurrentTime and `deviceid` is the
/// core device; both stay zero, so they are not stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fake {
    type_: u8,
    detail: u8,
    root: u32,
    root_x: i16,
    root_y: i16,
}

impl Fake {
    fn key(keycode: u8, down: bool) -> Self {
        Self {
            type_: if down { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT },
            detail: keycode,
            root: 0,
            root_x: 0,
            root_y: 0,
        }
    }

    fn button(button: Button, down: bool) -> Self {
        Self {
            type_: if down { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT },
            detail: button_code(button),
            root: 0,
            root_x: 0,
            root_y: 0,
        }
    }

    fn motion(root: u32, x: i16, y: i16) -> Self {
        Self { type_: MOTION_NOTIFY_EVENT, detail: 0, root, root_x: x, root_y: y }
    }

    fn scroll(button: u8) -> [Self; 2] {
        [
            Self { type_: BUTTON_PRESS_EVENT, detail: button, root: 0, root_x: 0, root_y: 0 },
            Self { type_: BUTTON_RELEASE_EVENT, detail: button, root: 0, root_x: 0, root_y: 0 },
        ]
    }

    /// The matching release, for a press that may have reached the server
    /// before a later request failed.
    fn release_of(&self) -> Option<Self> {
        let type_ = match self.type_ {
            KEY_PRESS_EVENT => KEY_RELEASE_EVENT,
            BUTTON_PRESS_EVENT => BUTTON_RELEASE_EVENT,
            _ => return None,
        };
        Some(Self { type_, detail: self.detail, root: 0, root_x: 0, root_y: 0 })
    }
}

/// The bytes x11rb queues for [`Fake`]. The server's major opcode is chosen
/// at runtime; tests pass a stand-in and compare the layout.
#[cfg(test)]
fn request_bytes(fake: &Fake, opcode: u8) -> Vec<u8> {
    let request = FakeInputRequest {
        type_: fake.type_,
        detail: fake.detail,
        time: 0,
        root: fake.root,
        root_x: fake.root_x,
        root_y: fake.root_y,
        deviceid: 0,
    };
    let (bufs, fds) = request.serialize(opcode);
    assert!(fds.is_empty(), "XTestFakeInput carries no file descriptor");
    bufs[0].to_vec()
}

enum Step {
    Motion(Fake),
    Button { button: Button, down: bool },
    Key { name: String, keycode: u8, down: bool },
    /// One wheel notch: press and release of button 4, 5, 6, or 7.
    Scroll { button: u8 },
    Sleep { ms: u64 },
}

impl Step {
    fn fakes(&self) -> Vec<Fake> {
        match self {
            Step::Motion(fake) => vec![fake.clone()],
            Step::Button { button, down } => vec![Fake::button(*button, *down)],
            Step::Key { keycode, down, .. } => vec![Fake::key(*keycode, *down)],
            Step::Scroll { button } => Fake::scroll(*button).to_vec(),
            Step::Sleep { .. } => Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct HeldKey {
    name: String,
    keycode: u8,
}

#[derive(Debug, Clone, Default)]
struct Held {
    keys: Vec<HeldKey>,
    buttons: Vec<Button>,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    fn names(&self) -> Vec<String> {
        self.keys.iter().filter(|key| !key.name.is_empty()).map(|key| key.name.clone()).collect()
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }

    /// Button releases first, then key releases, last press first. The names
    /// are what `computer.input.nack` reports as `released`.
    fn release(&self) -> (Vec<String>, Vec<Fake>) {
        let mut names = Vec::new();
        let mut fakes = Vec::new();
        for button in self.buttons.iter().rev() {
            names.push(button_name(*button).to_string());
            fakes.push(Fake::button(*button, false));
        }
        for key in self.keys.iter().rev() {
            if !key.name.is_empty() {
                names.push(key.name.clone());
            }
            fakes.push(Fake::key(key.keycode, false));
        }
        (names, fakes)
    }
}

struct CharKey {
    keycode: u8,
    shift: bool,
}

struct PostEnv<'a> {
    mode: Mode,
    stopped: bool,
    root: u32,
    width: u16,
    height: u16,
    foreign_modifiers: &'a [u8],
}

struct Stop {
    kill: bool,
    released: Vec<String>,
    fakes: Vec<Fake>,
}

/// A raw XInput event after the device filter. `from_user` is false for an
/// XTEST source, which is our own post.
enum RawInput {
    Key(u32),
    Button(u32),
    Motion,
}

fn xerr(err: impl std::fmt::Display) -> String {
    format!("x11: {err}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn button_code(button: Button) -> u8 {
    match button {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
    }
}

fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "button:left",
        Button::Right => "button:right",
        Button::Middle => "button:middle",
    }
}

fn letter_keycode(c: char) -> Option<u8> {
    const LETTERS: &[(char, u8)] = &[
        ('a', 38), ('b', 56), ('c', 54), ('d', 40), ('e', 26), ('f', 41), ('g', 42), ('h', 43), ('i', 31), ('j', 44),
        ('k', 45), ('l', 46), ('m', 58), ('n', 57), ('o', 32), ('p', 33), ('q', 24), ('r', 27), ('s', 39), ('t', 28),
        ('u', 30), ('v', 55), ('w', 25), ('x', 53), ('y', 29), ('z', 52),
    ];
    LETTERS.iter().find(|(letter, _)| *letter == c).map(|(_, code)| *code)
}

fn function_keycode(n: u8) -> Option<u8> {
    match n {
        1..=10 => Some(66 + n),
        11 => Some(95),
        12 => Some(96),
        _ => None,
    }
}

fn keycode(key: &str) -> Result<u8, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, code)) = NAMED.iter().find(|(name, _)| *name == k) {
        return Ok(*code);
    }
    if let Some(rest) = k.strip_prefix('f')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        let n = rest.parse::<u8>().unwrap_or(0);
        return function_keycode(n).ok_or_else(|| format!("unsupported X11 key: {key}"));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ '0'..='9'), None) => Ok(if c == '0' { 19 } else { 10 + (c as u8 - b'1') }),
        (Some(c), None) if c.is_ascii_alphabetic() => {
            letter_keycode(c).ok_or_else(|| format!("unsupported X11 key: {key}"))
        }
        _ => Err(format!("unsupported X11 key: {key}")),
    }
}

fn key_down(map: &[u8; 32], code: u8) -> bool {
    let index = usize::from(code);
    map[index / 8] & (1 << (index % 8)) != 0
}

fn down_modifiers(map: &[u8; 32]) -> Vec<u8> {
    let mut down = Vec::new();
    for (codes, _) in MODIFIER_CODES {
        for code in *codes {
            if key_down(map, *code) {
                down.push(*code);
            }
        }
    }
    down
}

fn foreign_modifiers(down: &[u8], held: &Held) -> Vec<u8> {
    let mut foreign = Vec::new();
    for (codes, names) in MODIFIER_CODES {
        let ours = held.keys.iter().any(|key| names.contains(&key.name.as_str()));
        if ours {
            continue;
        }
        for code in *codes {
            if down.contains(code) {
                foreign.push(*code);
            }
        }
    }
    foreign
}

/// `XIAllDevices` is rejected here when it is the XTEST slave, and a master
/// event is rejected because its source is the slave we already count.
fn from_user(device: u16, source: u16, xtest: &[u16]) -> bool {
    if source != 0 && device != source {
        return false;
    }
    !xtest.contains(&device) && !xtest.contains(&source)
}

fn is_xtest_name(name: &[u8]) -> bool {
    name.windows(5).any(|window| window.eq_ignore_ascii_case(b"xtest"))
}

fn user_kind(raw: RawInput, from_user_device: bool) -> Option<UserEventKind> {
    if !from_user_device {
        return None;
    }
    Some(match raw {
        RawInput::Key(detail) => UserEventKind::KeyDown { escape: detail == u32::from(ESCAPE_KEYCODE) },
        RawInput::Button(4 | 5 | 6 | 7) => UserEventKind::Scroll,
        RawInput::Button(_) => UserEventKind::MouseDown,
        RawInput::Motion => UserEventKind::MouseMove,
    })
}

fn pixel(point: f64, size: u16) -> Result<i16, String> {
    if !point.is_finite() {
        return Err(ERR_POINTER.into());
    }
    let px = point.floor();
    if px < 0.0 || px >= f64::from(size) {
        return Err(ERR_POINTER.into());
    }
    i16::try_from(px as i64).map_err(|_| ERR_POINTER.into())
}

fn scroll_reaches(dx: i64, dy: i64) -> bool {
    match dx.checked_abs().zip(dy.checked_abs()).and_then(|(a, b)| a.max(b).checked_mul(120)) {
        Some(reach) if reach <= 32767 => true,
        _ => false,
    }
}

fn note(held: &mut Held, step: &Step) {
    match step {
        Step::Key { name, keycode, down: true } => {
            if !held.keys.iter().any(|key| key.name == *name) {
                held.keys.push(HeldKey { name: name.clone(), keycode: *keycode });
            }
        }
        Step::Key { name, down: false, .. } => held.keys.retain(|key| key.name != *name),
        Step::Button { button, down: true } => {
            if !held.buttons.contains(button) {
                held.buttons.push(*button);
            }
        }
        Step::Button { button, down: false } => held.buttons.retain(|held_button| held_button != button),
        Step::Motion(_) | Step::Scroll { .. } | Step::Sleep { .. } => {}
    }
}

fn apply_steps(base: &Held, steps: &[Step]) -> Held {
    let mut held = base.clone();
    for step in steps {
        note(&mut held, step);
    }
    held
}

fn push_key(steps: &mut Vec<Step>, held: &mut Held, name: &str, keycode: u8, down: bool) {
    let step = Step::Key { name: name.to_string(), keycode, down };
    note(held, &step);
    steps.push(step);
}

fn push_scroll(steps: &mut Vec<Step>, lines: i64, positive: u8, negative: u8) {
    if lines == 0 {
        return;
    }
    let (button, count) = if lines > 0 { (positive, lines) } else { (negative, -lines) };
    for _ in 0..count {
        steps.push(Step::Scroll { button });
    }
}

/// Press and release `stroke`. Shift is added only when the keymap needs it
/// and this backend is not already holding shift. A key that was already
/// held is restored afterward, so typing does not drop that hold.
fn push_char(steps: &mut Vec<Step>, held: &mut Held, stroke: CharKey) -> Result<(), String> {
    let shift_held = held.keys.iter().any(|key| key.name == "shift" || key.name == "rightshift");
    if stroke.shift && !shift_held {
        push_key(steps, held, "shift", keycode("shift")?, true);
    }
    let existing = held.keys.iter().find(|key| key.keycode == stroke.keycode).map(|key| key.name.clone());
    if let Some(name) = &existing {
        push_key(steps, held, name, stroke.keycode, false);
    }
    push_key(steps, held, "", stroke.keycode, true);
    push_key(steps, held, "", stroke.keycode, false);
    if let Some(name) = &existing {
        push_key(steps, held, name, stroke.keycode, true);
    }
    if stroke.shift && !shift_held {
        push_key(steps, held, "shift", keycode("shift")?, false);
    }
    Ok(())
}

fn keysym_of(c: char) -> Result<u32, String> {
    match c {
        '\n' | '\r' => Ok(0xff0d),
        '\t' => Ok(0xff09),
        c if !c.is_control() && (c as u32) <= 0xff => Ok(c as u32),
        c if !c.is_control() => Ok(0x0100_0000 + (c as u32)),
        c => Err(format!("x11: cannot type {c:?}")),
    }
}

/// `keysyms` is the `GetKeyboardMapping` array: `per` symbols per keycode,
/// starting at `first`. Level 0 needs no shift. Level 1 needs shift. A
/// character that exists only with AltGr is refused, because injecting that
/// modifier would change a shortcut the user is holding.
fn resolve_char(per: u8, first: u8, keysyms: &[u32], c: char) -> Result<CharKey, String> {
    if per == 0 {
        return Err("x11: the keymap is unusable".into());
    }
    let want = keysym_of(c)?;
    let per = usize::from(per);
    let mut shifted = None;
    for (index, keysym) in keysyms.iter().copied().enumerate() {
        if keysym != want {
            continue;
        }
        let level = index % per;
        let code = usize::from(first) + index / per;
        if code > 255 {
            continue;
        }
        let code = code as u8;
        if level == 0 {
            return Ok(CharKey { keycode: code, shift: false });
        }
        if level == 1 && shifted.is_none() {
            shifted = Some(code);
        }
    }
    shifted.map(|keycode| CharKey { keycode, shift: true }).ok_or_else(|| format!("x11: cannot type {c:?}"))
}

fn plan(
    events: &[PlannedEvent],
    env: &PostEnv<'_>,
    held: &Held,
    keysym: &mut dyn FnMut(char) -> Result<CharKey, String>,
) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut running = held.clone();
    for event in events {
        match event {
            PlannedEvent::MouseMove { x, y } => {
                steps.push(Step::Motion(Fake::motion(env.root, pixel(*x, env.width)?, pixel(*y, env.height)?)));
            }
            PlannedEvent::MouseDown { button } => {
                let step = Step::Button { button: *button, down: true };
                note(&mut running, &step);
                steps.push(step);
            }
            PlannedEvent::MouseUp { button } => {
                let step = Step::Button { button: *button, down: false };
                note(&mut running, &step);
                steps.push(step);
            }
            PlannedEvent::Scroll { dx, dy } => {
                if !scroll_reaches(*dx, *dy) {
                    return Err(ERR_SCROLL.into());
                }
                // Positive dy scrolls up (button 4), matching the Windows
                // wheel. Positive dx is a leftward horizontal wheel (button
                // 6) because that client negates dx before posting it.
                push_scroll(&mut steps, *dy, 4, 5);
                push_scroll(&mut steps, *dx, 6, 7);
            }
            PlannedEvent::KeyDown { key } => {
                let name = key.to_ascii_lowercase();
                push_key(&mut steps, &mut running, &name, keycode(&name)?, true);
            }
            PlannedEvent::KeyUp { key } => {
                let name = key.to_ascii_lowercase();
                push_key(&mut steps, &mut running, &name, keycode(&name)?, false);
            }
            PlannedEvent::Unicode { text } => {
                for c in text.chars() {
                    let stroke = keysym(c)?;
                    push_char(&mut steps, &mut running, stroke)?;
                }
            }
            PlannedEvent::Sleep { ms } => steps.push(Step::Sleep { ms: *ms }),
        }
    }
    Ok(steps)
}

fn blocked(env: &PostEnv<'_>) -> Option<&'static str> {
    match env.mode {
        Mode::DryRun => Some(ERR_DRY_RUN),
        Mode::Background => Some(ERR_BACKGROUND),
        Mode::Guide => Some(ERR_GUIDE),
        Mode::Drive if env.stopped => Some(ERR_STOPPED),
        Mode::Drive if !env.foreign_modifiers.is_empty() => Some(ERR_MODIFIER),
        Mode::Drive => None,
    }
}

/// One batch, applied onto `running` before it is posted. The held value
/// `send` sees is what is down once this batch has been handed over, which
/// is what a takeover during a later sleep has to release.
fn post_batch(
    running: &mut Held,
    steps: &[Step],
    send: &mut dyn FnMut(&Held, &[Fake]) -> Result<(), String>,
) -> Result<(), String> {
    if steps.is_empty() {
        return Ok(());
    }
    let mut fakes = Vec::new();
    for step in steps {
        note(running, step);
        fakes.extend(step.fakes());
    }
    if fakes.is_empty() {
        return Ok(());
    }
    send(running, &fakes)
}

fn dispatch(
    base: &Held,
    steps: &[Step],
    send: &mut dyn FnMut(&Held, &[Fake]) -> Result<(), String>,
    sleep_ms: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let mut running = base.clone();
    let mut start = 0;
    for (index, step) in steps.iter().enumerate() {
        if let Step::Sleep { ms } = step {
            // The sleep is not part of the batch. Keys pressed before it and
            // released after it are down while `sleep_ms` runs.
            post_batch(&mut running, &steps[start..index], send)?;
            start = index + 1;
            sleep_ms(*ms);
        }
    }
    post_batch(&mut running, &steps[start..], send)
}

/// Releases after a batch failed to reach the server. `previous` is what was
/// already down; a KeyUp in `batch` does not undo that press by itself.
fn undo_posted(snapshot: &Held, previous: &Held, current: &Held, batch: &[Fake]) -> Vec<Fake> {
    let mut ups = snapshot.release().1;
    ups.extend(previous.release().1);
    ups.extend(current.release().1);
    for fake in batch {
        if let Some(up) = fake.release_of() {
            ups.push(up);
        }
    }
    ups
}

/// Drive posting with the injector supplied by the caller. Dry-run,
/// background, guide, a stop, and a foreign modifier return before `send`.
/// `Ok` is [`XTEST_VIA`]: the requests were handed to XTest, not a verified
/// change in the target app.
fn post_drive(
    events: &[PlannedEvent],
    env: &PostEnv<'_>,
    held: &mut Held,
    send: &mut dyn FnMut(&Held, &[Fake]) -> Result<(), String>,
    sleep_ms: &mut dyn FnMut(u64),
    keysym: &mut dyn FnMut(char) -> Result<CharKey, String>,
) -> Result<&'static str, String> {
    if let Some(err) = blocked(env) {
        return Err(err.into());
    }
    let steps = plan(events, env, held, keysym)?;
    let snapshot = held.clone();
    if let Err(err) = dispatch(&snapshot, &steps, send, sleep_ms) {
        *held = snapshot;
        return Err(err);
    }
    *held = apply_steps(&snapshot, &steps);
    Ok(XTEST_VIA)
}

fn observe_stop(arbiter: &mut InputArbiter, held: &mut Held, event: UserEvent, busy: bool) -> Option<Stop> {
    let kill = match arbiter.observe(event, busy) {
        Decision::Ignore => return None,
        Decision::Interrupt => false,
        Decision::KillAll => true,
    };
    let (released, fakes) = held.release();
    held.clear();
    Some(Stop { kill, released, fakes })
}

struct State {
    held: Held,
    stopped: bool,
    busy: bool,
    posting: bool,
    epoch: u64,
    arbiter: InputArbiter,
    started: Instant,
    notices: Vec<InputNotice>,
}

struct Inner {
    state: Mutex<State>,
    inject: Mutex<()>,
    stop: AtomicBool,
}

/// XTest drive input. The X connection is opened on the first Linux drive
/// post, and the hook thread is started by [`Input::arm_hooks`]. Neither runs
/// off Linux.
pub struct XTestInput {
    inner: Arc<Inner>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    server: Option<live::Server>,
    hook: Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    hooks_for_test: AtomicBool,
}

impl XTestInput {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    held: Held::default(),
                    stopped: false,
                    busy: false,
                    posting: false,
                    epoch: 0,
                    arbiter: InputArbiter::new(),
                    started: Instant::now(),
                    notices: Vec::new(),
                }),
                inject: Mutex::new(()),
                stop: AtomicBool::new(false),
            }),
            server: None,
            hook: Mutex::new(None),
            #[cfg(test)]
            hooks_for_test: AtomicBool::new(false),
        }
    }

    fn drive(&mut self, events: &[PlannedEvent]) -> Result<&'static str, String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = events;
            Err(NOT_LINUX.into())
        }
        #[cfg(target_os = "linux")]
        {
            live::drive(self, events)
        }
    }

    fn stop_hooks(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        let handle = lock(&self.hook).take();
        if let Some(handle) = handle
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }

    fn hooks_installed(&self) -> bool {
        if lock(&self.hook).is_some() {
            return true;
        }
        #[cfg(test)]
        {
            self.hooks_for_test.load(Ordering::SeqCst)
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Record presses without a hook thread, so a test can read them back.
    #[cfg(test)]
    fn stage_held(&mut self, events: &[PlannedEvent]) {
        self.hooks_for_test.store(true, Ordering::SeqCst);
        let env = PostEnv {
            mode: Mode::Drive,
            stopped: false,
            root: 1,
            width: 1,
            height: 1,
            foreign_modifiers: &[],
        };
        let mut st = lock(&self.inner.state);
        let steps = plan(events, &env, &st.held, &mut |_| unreachable!("staged keys are named")).unwrap();
        st.held = apply_steps(&st.held, &steps);
    }

    /// One user event, the same update the hook thread performs, without an
    /// X connection. Returns the releases the hook would post.
    #[cfg(test)]
    fn inject_user(&self, kind: UserEventKind, t: f64) -> Option<Vec<Fake>> {
        self.hooks_for_test.store(true, Ordering::SeqCst);
        let mut st = lock(&self.inner.state);
        let busy = st.busy || st.posting || !st.held.is_empty();
        let event = UserEvent { kind, tag: 0, t };
        let mut arbiter = std::mem::take(&mut st.arbiter);
        let mut held = std::mem::take(&mut st.held);
        let stop = observe_stop(&mut arbiter, &mut held, event, busy);
        st.arbiter = arbiter;
        st.held = held;
        let stop = stop?;
        if stop.kill {
            st.stopped = true;
        }
        st.epoch = st.epoch.wrapping_add(1);
        let fakes = stop.fakes.clone();
        st.notices.push(InputNotice { kill: stop.kill, released: stop.released });
        Some(fakes)
    }
}

impl Drop for XTestInput {
    fn drop(&mut self) {
        self.stop_hooks();
    }
}

impl Input for XTestInput {
    fn name(&self) -> &'static str {
        XTEST_VIA
    }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        // Dry-run, background, and guide never open a display and never build
        // a request. Drive mode off Linux returns before that too.
        match mode {
            Mode::DryRun => Err(ERR_DRY_RUN.into()),
            Mode::Background => Err(ERR_BACKGROUND.into()),
            Mode::Guide => Err(ERR_GUIDE.into()),
            Mode::Drive => self.drive(events),
        }
    }

    fn arm_hooks(&mut self) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        {
            Err(NOT_LINUX.into())
        }
        #[cfg(target_os = "linux")]
        {
            live::start_hooks(self)
        }
    }

    fn set_busy(&mut self, busy: bool) {
        lock(&self.inner.state).busy = busy;
    }

    fn take_notices(&mut self) -> Vec<InputNotice> {
        std::mem::take(&mut lock(&self.inner.state).notices)
    }

    fn held_keys(&self) -> Vec<String> {
        // Dry-run and background never arm the hooks, so they report nothing
        // held. Reading this must not start the hook thread.
        if !self.hooks_installed() {
            return Vec::new();
        }
        lock(&self.inner.state).held.names()
    }
}

/// The X connection and the hook thread. Compiled on every OS so the calls
/// typecheck without a display; [`XTestInput::drive`] and [`Input::arm_hooks`]
/// are the only callers, and both refuse off Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod live {
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use x11rb::connection::Connection;
    use x11rb::errors::ConnectionError;
    use x11rb::protocol::xinput::{EventMask, XIEventMask};
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xinput::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    use super::{
        down_modifiers, foreign_modifiers, from_user, is_xtest_name, lock, post_drive, resolve_char, undo_posted,
        user_kind, xerr, Fake, Held, Inner, PostEnv, RawInput, XTestInput, ERR_STOPPED, ERR_TOOK_OVER,
    };

    /// `XIAllDevices`. The selection is listen-only; raw events are copies.
    const XI_ALL_DEVICES: u16 = 0;

    pub(super) struct Server {
        conn: RustConnection,
        root: u32,
        width: u16,
        height: u16,
    }

    struct Posting<'a>(&'a std::sync::Mutex<super::State>);

    impl Drop for Posting<'_> {
        fn drop(&mut self) {
            lock(self.0).posting = false;
        }
    }

    fn extension_missing(err: &ConnectionError) -> bool {
        matches!(err, ConnectionError::UnsupportedExtension)
    }

    fn xtest_ready(conn: &RustConnection) -> Result<(), String> {
        match conn.xtest_get_version(2, 2) {
            Err(err) if extension_missing(&err) => Err("x11: XTest is not available".into()),
            Err(err) => Err(xerr(err)),
            Ok(cookie) => {
                let ver = cookie.reply().map_err(xerr)?;
                if ver.major_version < 2 { Err("x11: XTest is too old".into()) } else { Ok(()) }
            }
        }
    }

    fn xinput_ready(conn: &RustConnection) -> Result<(), String> {
        match conn.xinput_xi_query_version(2, 2) {
            Err(err) if extension_missing(&err) => {
                Err("x11: XInput2 is not available; Esc and takeover hooks cannot listen".into())
            }
            Err(err) => Err(xerr(err)),
            Ok(cookie) => {
                let ver = cookie.reply().map_err(xerr)?;
                if ver.major_version < 2 {
                    Err("x11: XInput2 is not available; Esc and takeover hooks cannot listen".into())
                } else {
                    Ok(())
                }
            }
        }
    }

    fn connect() -> Result<Server, String> {
        let (conn, screen) = RustConnection::connect(None).map_err(xerr)?;
        xtest_ready(&conn)?;
        let (root, width, height) = {
            let setup = conn.setup();
            let root = setup.roots.get(screen).ok_or("x11: no screen")?;
            (root.root, root.width_in_pixels, root.height_in_pixels)
        };
        Ok(Server { conn, root, width, height })
    }

    fn keymap(conn: &RustConnection) -> Result<(u8, u8, Vec<u32>), String> {
        let (first, last) = {
            let setup = conn.setup();
            (setup.min_keycode, setup.max_keycode)
        };
        if last < first {
            return Err("x11: the keymap is unusable".into());
        }
        let count = u8::try_from(u16::from(last) - u16::from(first) + 1).map_err(|_| "x11: the keymap is unusable".to_string())?;
        let reply = conn.get_keyboard_mapping(first, count).map_err(xerr)?.reply().map_err(xerr)?;
        Ok((first, reply.keysyms_per_keycode, reply.keysyms))
    }

    fn send_fakes(conn: &RustConnection, fakes: &[Fake]) -> Result<(), String> {
        for fake in fakes {
            conn.xtest_fake_input(fake.type_, fake.detail, 0, fake.root, fake.root_x, fake.root_y, 0)
                .map_err(xerr)?
                .check()
                .map_err(xerr)?;
        }
        Ok(())
    }

    fn begin(inner: &Inner, conn: &RustConnection) -> Result<(u64, Held), String> {
        let _guard = lock(&inner.inject);
        let mut st = lock(&inner.state);
        if !st.stopped {
            return Ok((st.epoch, st.held.clone()));
        }
        let snapshot = st.held.clone();
        let ups = st.held.release().1;
        st.held.clear();
        drop(st);
        if let Err(err) = send_fakes(conn, &ups) {
            lock(&inner.state).held = snapshot;
            return Err(err);
        }
        Err(ERR_STOPPED.into())
    }

    pub(super) fn drive(input: &mut XTestInput, events: &[freefall_client_core::plan::PlannedEvent]) -> Result<&'static str, String> {
        let inner = Arc::clone(&input.inner);
        if input.server.is_none() {
            input.server = Some(connect()?);
        }
        let server = input.server.as_mut().expect("server was just connected");
        let (start_epoch, held_now) = begin(&inner, &server.conn)?;
        let (first, per, keysyms) = keymap(&server.conn)?;
        let map = server.conn.query_keymap().map_err(xerr)?.reply().map_err(xerr)?.keys;
        let foreign = foreign_modifiers(&down_modifiers(&map), &held_now);
        let env = PostEnv {
            mode: freefall_client_core::protocol::Mode::Drive,
            stopped: false,
            root: server.root,
            width: server.width,
            height: server.height,
            foreign_modifiers: &foreign,
        };
        lock(&inner.state).posting = true;
        let _posting = Posting(&inner.state);
        let snapshot = held_now.clone();
        let mut held = held_now;
        let conn = &server.conn;
        let mut chars = |c: char| resolve_char(per, first, &keysyms, c);
        let mut send = |current: &Held, batch: &[Fake]| {
            let _guard = lock(&inner.inject);
            let previous = {
                let st = lock(&inner.state);
                if st.stopped {
                    return Err(ERR_STOPPED.into());
                }
                if st.epoch != start_epoch {
                    return Err(ERR_TOOK_OVER.into());
                }
                st.held.clone()
            };
            {
                let mut st = lock(&inner.state);
                st.held = current.clone();
            }
            if let Err(err) = send_fakes(conn, batch) {
                let ups = undo_posted(&snapshot, &previous, current, batch);
                let _ = send_fakes(conn, &ups);
                lock(&inner.state).held.clear();
                return Err(err);
            }
            Ok(())
        };
        let mut sleep_ms = |ms| thread::sleep(Duration::from_millis(ms));
        let via = post_drive(events, &env, &mut held, &mut send, &mut sleep_ms, &mut chars)?;
        let _guard = lock(&inner.inject);
        let mut st = lock(&inner.state);
        if st.stopped {
            return Err(ERR_STOPPED.into());
        }
        if st.epoch != start_epoch {
            return Err(ERR_TOOK_OVER.into());
        }
        st.held = held;
        Ok(via)
    }

    fn xtest_devices(conn: &RustConnection) -> Result<Vec<u16>, String> {
        // 0 is XIAllDevices: every slave, including the XTEST pair.
        let reply = conn.xinput_xi_query_device(XI_ALL_DEVICES).map_err(xerr)?.reply().map_err(xerr)?;
        let ids: Vec<u16> = reply
            .infos
            .iter()
            .filter(|info| is_xtest_name(&info.name))
            .map(|info| info.deviceid)
            .collect();
        if ids.is_empty() {
            return Err("x11: no XTEST device; Esc and takeover hooks would treat agent input as the user".into());
        }
        Ok(ids)
    }

    fn select_raw(conn: &RustConnection, screen: usize) -> Result<(), String> {
        let root = conn.setup().roots.get(screen).ok_or("x11: no screen")?.root;
        // One CARD32 of bits, which is the mask unit x11rb writes. Raw events
        // are delivered in addition to the real ones; nothing is grabbed.
        let mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_MOTION;
        conn.xinput_xi_select_events(root, &[EventMask { deviceid: XI_ALL_DEVICES, mask: vec![mask] }])
            .map_err(xerr)?
            .check()
            .map_err(xerr)?;
        Ok(())
    }

    fn on_user(inner: &Inner, conn: &RustConnection, kind: freefall_client_core::safety::UserEventKind) {
        let _guard = lock(&inner.inject);
        let snapshot = lock(&inner.state).held.clone();
        let planned = {
            let mut st = lock(&inner.state);
            let busy = st.busy || st.posting || !st.held.is_empty();
            let event = freefall_client_core::safety::UserEvent {
                kind,
                tag: 0,
                t: st.started.elapsed().as_secs_f64(),
            };
            // Take the two fields out so observe can update both. They go
            // back before the lock is released, still before any X request.
            let mut arbiter = std::mem::take(&mut st.arbiter);
            let mut held = std::mem::take(&mut st.held);
            let stop = super::observe_stop(&mut arbiter, &mut held, event, busy);
            st.arbiter = arbiter;
            st.held = held;
            stop
        };
        let Some(mut stop) = planned else { return };
        let sent = send_fakes(conn, &stop.fakes);
        let mut st = lock(&inner.state);
        if stop.kill {
            st.stopped = true;
        }
        st.epoch = st.epoch.wrapping_add(1);
        if sent.is_err() {
            st.held = snapshot;
            stop.released.clear();
        }
        st.notices.push(freefall_client_core::backend::InputNotice { kill: stop.kill, released: stop.released });
    }

    fn handle(inner: &Inner, conn: &RustConnection, xtest: &[u16], event: Event) {
        let kind = match event {
            Event::XinputRawKeyPress(ev) => {
                user_kind(RawInput::Key(ev.detail), from_user(ev.deviceid, ev.sourceid, xtest))
            }
            Event::XinputRawButtonPress(ev) => {
                user_kind(RawInput::Button(ev.detail), from_user(ev.deviceid, ev.sourceid, xtest))
            }
            Event::XinputRawMotion(ev) => user_kind(RawInput::Motion, from_user(ev.deviceid, ev.sourceid, xtest)),
            _ => None,
        };
        if let Some(kind) = kind {
            on_user(inner, conn, kind);
        }
    }

    fn hook_main(inner: Arc<Inner>, ready: mpsc::Sender<Result<(), String>>) {
        let started = (|| {
            let (conn, screen) = RustConnection::connect(None).map_err(xerr)?;
            xtest_ready(&conn)?;
            xinput_ready(&conn)?;
            let xtest = xtest_devices(&conn)?;
            select_raw(&conn, screen)?;
            Ok((conn, xtest))
        })();
        let (conn, xtest) = match started {
            Ok(ready_state) => {
                let _ = ready.send(Ok(()));
                ready_state
            }
            Err(err) => {
                let _ = ready.send(Err(err));
                return;
            }
        };
        while !inner.stop.load(std::sync::atomic::Ordering::SeqCst) {
            match conn.poll_for_event() {
                Ok(Some(event)) => handle(&inner, &conn, &xtest, event),
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(_) => {
                    // The listen socket died. Further drive posts must stop
                    // rather than run with nobody watching Esc.
                    lock(&inner.state).stopped = true;
                    break;
                }
            }
        }
    }

    pub(super) fn start_hooks(input: &mut XTestInput) -> Result<(), String> {
        if lock(&input.hook).is_some() {
            return Ok(());
        }
        input.inner.stop.store(false, std::sync::atomic::Ordering::SeqCst);
        let inner = Arc::clone(&input.inner);
        let (tx, rx) = mpsc::channel();
        let handle = match thread::Builder::new().name("freefall-input-hook".into()).spawn(move || hook_main(inner, tx)) {
            Ok(handle) => handle,
            Err(err) => return Err(err.to_string()),
        };
        *lock(&input.hook) = Some(handle);
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                input.stop_hooks();
                Err(err)
            }
            Err(_) => {
                input.stop_hooks();
                Err("X11 Esc and takeover hooks did not start".into())
            }
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::safety::EVENT_TAG;

    fn drive_env() -> PostEnv<'static> {
        PostEnv { mode: Mode::Drive, stopped: false, root: 0x4a, width: 1920, height: 1080, foreign_modifiers: &[] }
    }

    fn wire(opcode: u8, type_: u8, detail: u8, root: u32, x: i16, y: i16) -> Vec<u8> {
        let mut bytes = vec![0u8; 36];
        bytes[0] = opcode;
        bytes[1] = FAKE_INPUT_REQUEST;
        bytes[2..4].copy_from_slice(&9u16.to_ne_bytes());
        bytes[4] = type_;
        bytes[5] = detail;
        bytes[12..16].copy_from_slice(&root.to_ne_bytes());
        bytes[24..26].copy_from_slice(&x.to_ne_bytes());
        bytes[26..28].copy_from_slice(&y.to_ne_bytes());
        bytes
    }

    fn posted(events: &[PlannedEvent], env: &PostEnv<'_>) -> Result<Vec<Fake>, String> {
        let mut out = Vec::new();
        let mut held = Held::default();
        post_drive(events, env, &mut held, &mut |_held, batch| {
            out.extend(batch.iter().cloned());
            Ok(())
        }, &mut |_| {}, &mut |_| unreachable!("these events are not typed text"))?;
        Ok(out)
    }

    #[test]
    fn xtest_request_bytes_for_a_move_a_click_and_a_key() {
        assert_eq!(FAKE_INPUT_REQUEST, 2);
        assert_eq!(
            (KEY_PRESS_EVENT, KEY_RELEASE_EVENT, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT),
            (2, 3, 4, 5, 6)
        );
        assert_eq!(keycode("a").unwrap(), 38);
        assert_eq!(keycode("escape").unwrap(), ESCAPE_KEYCODE);
        assert_eq!(keycode("return").unwrap(), 36);
        assert_eq!(keycode("shift").unwrap(), 50);
        assert_eq!(keycode("f1").unwrap(), 67);
        assert_eq!(keycode("f12").unwrap(), 96);
        assert_eq!(keycode("1").unwrap(), 10);
        assert_eq!(keycode("0").unwrap(), 19);
        for letter in 'a'..='z' {
            assert!(keycode(&letter.to_string()).is_ok(), "{letter}");
        }

        let opcode = 147u8;
        let root = 0x4a;
        let events = [
            PlannedEvent::MouseMove { x: 100.5, y: 200.2 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::KeyDown { key: "a".into() },
            PlannedEvent::KeyUp { key: "a".into() },
        ];
        let fakes = posted(&events, &drive_env()).unwrap();
        assert_eq!(fakes.len(), 5);
        assert_eq!(request_bytes(&fakes[0], opcode), wire(opcode, MOTION_NOTIFY_EVENT, 0, root, 100, 200));
        assert_eq!(request_bytes(&fakes[1], opcode), wire(opcode, BUTTON_PRESS_EVENT, 1, 0, 0, 0));
        assert_eq!(request_bytes(&fakes[2], opcode), wire(opcode, BUTTON_RELEASE_EVENT, 1, 0, 0, 0));
        assert_eq!(request_bytes(&fakes[3], opcode), wire(opcode, KEY_PRESS_EVENT, 38, 0, 0, 0));
        assert_eq!(request_bytes(&fakes[4], opcode), wire(opcode, KEY_RELEASE_EVENT, 38, 0, 0, 0));
        assert_eq!(request_bytes(&fakes[3], opcode).len(), 36);
        assert_eq!(request_bytes(&fakes[0], opcode)[35], 0, "deviceid stays the core device");
    }

    #[test]
    fn scroll_buttons_match_the_wheel_and_off_screen_posts_nothing() {
        let up = posted(&[PlannedEvent::Scroll { dx: 0, dy: 1 }], &drive_env()).unwrap();
        assert_eq!(up.iter().map(|fake| (fake.type_, fake.detail)).collect::<Vec<_>>(), vec![
            (BUTTON_PRESS_EVENT, 4),
            (BUTTON_RELEASE_EVENT, 4),
        ]);
        let down = posted(&[PlannedEvent::Scroll { dx: 0, dy: -1 }], &drive_env()).unwrap();
        assert_eq!(down[0].detail, 5);
        let left = posted(&[PlannedEvent::Scroll { dx: 1, dy: 0 }], &drive_env()).unwrap();
        assert_eq!(left[0].detail, 6);
        let right = posted(&[PlannedEvent::Scroll { dx: -1, dy: 0 }], &drive_env()).unwrap();
        assert_eq!(right[0].detail, 7);
        let mut sent = false;
        let err = post_drive(
            &[PlannedEvent::Scroll { dx: 0, dy: 274 }],
            &drive_env(),
            &mut Held::default(),
            &mut |_, _| {
                sent = true;
                Ok(())
            },
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(err, ERR_SCROLL);
        assert!(!sent);
        let err = post_drive(
            &[PlannedEvent::MouseMove { x: 1920.0, y: 0.0 }],
            &drive_env(),
            &mut Held::default(),
            &mut |_, _| Ok(()),
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(err, ERR_POINTER);
        assert!(post_drive(
            &[PlannedEvent::MouseMove { x: -0.1, y: 1.0 }],
            &drive_env(),
            &mut Held::default(),
            &mut |_, _| Ok(()),
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .is_err());
        let edge = posted(&[PlannedEvent::MouseMove { x: 1919.2, y: 0.0 }], &drive_env()).unwrap();
        assert_eq!((edge[0].root_x, edge[0].root_y), (1919, 0));
    }

    #[test]
    fn escape_twice_kills_and_takeover_releases_held_input() {
        // Idle, nothing held. The first Esc is ignored. The second, inside
        // one second, is the kill notice `drain_notices` treats as escape.
        let mut input = XTestInput::new();
        assert!(Input::held_keys(&input).is_empty());
        assert!(input.inject_user(UserEventKind::KeyDown { escape: true }, 0.0).is_none());
        assert!(Input::take_notices(&mut input).is_empty());
        let releases = input.inject_user(UserEventKind::KeyDown { escape: true }, 0.4).unwrap();
        assert!(releases.is_empty());
        assert_eq!(Input::take_notices(&mut input), vec![InputNotice { kill: true, released: vec![] }]);

        // A command is in flight, so the first Esc is a takeover, not a kill.
        // The second Esc inside the window is the kill.
        let mut input = XTestInput::new();
        Input::set_busy(&mut input, true);
        let first = input.inject_user(UserEventKind::KeyDown { escape: true }, 1.0).unwrap();
        assert!(first.is_empty());
        assert!(!Input::take_notices(&mut input)[0].kill);
        let second = input.inject_user(UserEventKind::KeyDown { escape: true }, 1.4).unwrap();
        assert!(second.is_empty());
        assert!(Input::take_notices(&mut input)[0].kill);

        // Holding a key counts as busy. The first Esc releases it. The bytes
        // are the XTest key and button releases the hook would send.
        let mut input = XTestInput::new();
        input.stage_held(&[
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::MouseDown { button: Button::Left },
        ]);
        assert_eq!(Input::held_keys(&input), vec!["shift".to_string()]);
        assert!(lock(&input.hook).is_none(), "staging a key must not start the hook thread");
        let releases = input.inject_user(UserEventKind::KeyDown { escape: true }, 2.0).unwrap();
        let notices = Input::take_notices(&mut input);
        assert!(!notices[0].kill);
        assert_eq!(notices[0].released, vec!["button:left".to_string(), "shift".to_string()]);
        assert_eq!(request_bytes(&releases[0], 147), wire(147, BUTTON_RELEASE_EVENT, 1, 0, 0, 0));
        assert_eq!(request_bytes(&releases[1], 147), wire(147, KEY_RELEASE_EVENT, 50, 0, 0, 0));
        assert!(Input::held_keys(&input).is_empty());
        let kill = input.inject_user(UserEventKind::KeyDown { escape: true }, 2.4).unwrap();
        assert!(kill.is_empty());
        assert!(Input::take_notices(&mut input)[0].kill);

        // Three pointer moves while a command is in flight are a takeover.
        let mut input = XTestInput::new();
        Input::set_busy(&mut input, true);
        input.stage_held(&[PlannedEvent::KeyDown { key: "a".into() }]);
        assert!(input.inject_user(UserEventKind::MouseMove, 3.0).is_none());
        assert!(input.inject_user(UserEventKind::MouseMove, 3.1).is_none());
        let releases = input.inject_user(UserEventKind::MouseMove, 3.2).unwrap();
        let notices = Input::take_notices(&mut input);
        assert!(!notices[0].kill);
        assert_eq!(notices[0].released, vec!["a".to_string()]);
        assert_eq!(request_bytes(&releases[0], 147), wire(147, KEY_RELEASE_EVENT, 38, 0, 0, 0));
    }

    #[test]
    fn takeover_during_sleep_releases_the_key_still_down() {
        // KeyDown, sleep, KeyUp. During the sleep the key is down. The held
        // state published for that batch is what the hook releases. Publishing
        // the final state (empty) would leave the key down: the later KeyUp
        // is not sent once the user has taken over.
        let mut input = XTestInput::new();
        let mut releases = None;
        let mut held = Held::default();
        post_drive(
            &[
                PlannedEvent::KeyDown { key: "a".into() },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::Sleep { ms: 1 },
                PlannedEvent::KeyUp { key: "a".into() },
                PlannedEvent::MouseUp { button: Button::Left },
            ],
            &drive_env(),
            &mut held,
            &mut |current, _batch| {
                lock(&input.inner.state).held = current.clone();
                Ok(())
            },
            &mut |_| {
                lock(&input.inner.state).posting = true;
                releases = input.inject_user(UserEventKind::KeyDown { escape: true }, 1.0);
            },
            &mut |_| unreachable!("these events are not typed text"),
        )
        .unwrap();
        let releases = releases.expect("esc while the key is down is a takeover");
        assert_eq!(releases.len(), 2);
        assert_eq!(request_bytes(&releases[0], 147), wire(147, BUTTON_RELEASE_EVENT, 1, 0, 0, 0));
        assert_eq!(request_bytes(&releases[1], 147), wire(147, KEY_RELEASE_EVENT, 38, 0, 0, 0));
        let notices = Input::take_notices(&mut input);
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].kill);
        assert_eq!(notices[0].released, vec!["button:left".to_string(), "a".to_string()]);
    }

    #[test]
    fn a_failed_key_release_still_undoes_the_press_from_the_earlier_batch() {
        let mut previous = Held::default();
        let down = plan(
            &[PlannedEvent::KeyDown { key: "a".into() }],
            &drive_env(),
            &previous,
            &mut |_| unreachable!("named key"),
        )
        .unwrap();
        previous = apply_steps(&previous, &down);
        let failed_up = posted(&[PlannedEvent::KeyUp { key: "a".into() }], &drive_env()).unwrap();
        // The KeyUp never reached the server. `current` is the state after
        // that release, so it no longer lists `a`. The earlier press is still down.
        let ups = undo_posted(&Held::default(), &previous, &Held::default(), &failed_up);
        assert!(ups.iter().any(|fake| fake.type_ == KEY_RELEASE_EVENT && fake.detail == 38));
    }

    #[test]
    fn xtest_sources_are_not_user_input() {
        assert!(is_xtest_name(b"Virtual core XTEST keyboard"));
        assert!(is_xtest_name(b"Virtual core XTEST pointer"));
        assert!(!is_xtest_name(b"Virtual core keyboard"));
        let xtest = [9u16];
        assert!(!from_user(9, 9, &xtest), "the XTEST slave is our own post");
        assert!(!from_user(2, 9, &xtest), "the master copy of an XTEST event is still ours");
        assert!(from_user(6, 6, &xtest));
        assert!(!from_user(2, 6, &xtest), "a master repeats the slave, so it is not a second event");
        assert!(user_kind(RawInput::Key(u32::from(ESCAPE_KEYCODE)), false).is_none());
        assert_eq!(
            user_kind(RawInput::Key(u32::from(ESCAPE_KEYCODE)), true),
            Some(UserEventKind::KeyDown { escape: true })
        );
        assert_eq!(user_kind(RawInput::Key(38), true), Some(UserEventKind::KeyDown { escape: false }));
        assert_eq!(user_kind(RawInput::Button(1), true), Some(UserEventKind::MouseDown));
        assert_eq!(user_kind(RawInput::Button(4), true), Some(UserEventKind::Scroll));
        assert_eq!(user_kind(RawInput::Motion, true), Some(UserEventKind::MouseMove));
        assert!(user_kind(RawInput::Motion, false).is_none());

        // The core arbiter ignores the agent tag. Two tagged Esc presses do
        // not become a kill; the XTEST device filter is what keeps our posts
        // out of the arbiter on this backend.
        let mut arbiter = InputArbiter::new();
        let mut held = Held::default();
        let tagged = UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: EVENT_TAG, t: 0.0 };
        assert!(observe_stop(&mut arbiter, &mut held, tagged, true).is_none());
        assert!(observe_stop(&mut arbiter, &mut held, UserEvent { t: 0.2, ..tagged }, true).is_none());
        assert!(!arbiter.kill.stopped());
    }

    #[test]
    fn typed_text_uses_the_keymap_and_a_failed_send_keeps_the_previous_hold() {
        // Keycode 38: level 0 is 'a' (0x61), level 1 is 'A' (0x41).
        let map = [0x61u32, 0x41];
        assert_eq!(resolve_char(2, 38, &map, 'a').unwrap().shift, false);
        let upper = resolve_char(2, 38, &map, 'A').unwrap();
        assert!(upper.shift && upper.keycode == 38);
        assert!(resolve_char(2, 38, &map, 'é').is_err());

        let mut saw = Vec::new();
        let mut held = Held::default();
        let via = post_drive(
            &[PlannedEvent::Unicode { text: "Aa".into() }],
            &drive_env(),
            &mut held,
            &mut |_held, batch| {
                saw.extend(batch.iter().cloned());
                Ok(())
            },
            &mut |_| {},
            &mut |c| resolve_char(2, 38, &map, c),
        )
        .unwrap();
        assert_eq!(via, XTEST_VIA);
        assert_ne!(via, "succeeded");
        let details: Vec<_> = saw.iter().map(|fake| (fake.type_, fake.detail)).collect();
        assert_eq!(details, vec![
            (KEY_PRESS_EVENT, 50),
            (KEY_PRESS_EVENT, 38),
            (KEY_RELEASE_EVENT, 38),
            (KEY_RELEASE_EVENT, 50),
            (KEY_PRESS_EVENT, 38),
            (KEY_RELEASE_EVENT, 38),
        ]);
        assert!(held.is_empty());

        let mut sent = false;
        let err = post_drive(
            &[PlannedEvent::Unicode { text: "é".into() }],
            &drive_env(),
            &mut Held::default(),
            &mut |_, _| {
                sent = true;
                Ok(())
            },
            &mut |_| {},
            &mut |c| resolve_char(2, 38, &map, c),
        )
        .unwrap_err();
        assert!(!sent);
        assert!(err.contains("cannot type"));

        let mut held = Held::default();
        let shift = plan(&[PlannedEvent::KeyDown { key: "shift".into() }], &drive_env(), &held, &mut |_| unreachable!()).unwrap();
        held = apply_steps(&held, &shift);
        let err = post_drive(
            &[PlannedEvent::KeyDown { key: "a".into() }],
            &drive_env(),
            &mut held,
            &mut |_, _| Err("blocked".into()),
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(err, "blocked");
        assert_eq!(held.names(), vec!["shift".to_string()]);
    }

    #[test]
    fn a_foreign_modifier_or_a_stop_posts_nothing() {
        let mut held = Held::default();
        let shift = plan(&[PlannedEvent::KeyDown { key: "shift".into() }], &drive_env(), &held, &mut |_| unreachable!()).unwrap();
        held = apply_steps(&held, &shift);
        assert!(foreign_modifiers(&[50, 62], &held).is_empty());
        assert_eq!(foreign_modifiers(&[37], &held), vec![37]);

        let mut sent = false;
        let blocked_env = PostEnv { foreign_modifiers: &[37], ..drive_env() };
        let err = post_drive(
            &[PlannedEvent::KeyDown { key: "a".into() }],
            &blocked_env,
            &mut Held::default(),
            &mut |_, _| {
                sent = true;
                Ok(())
            },
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(err, ERR_MODIFIER);
        assert!(!sent);

        let stopped = PostEnv { stopped: true, ..drive_env() };
        assert_eq!(
            post_drive(
                &[PlannedEvent::KeyDown { key: "a".into() }],
                &stopped,
                &mut Held::default(),
                &mut |_, _| Ok(()),
                &mut |_| {},
                &mut |_| unreachable!(),
            )
            .unwrap_err(),
            ERR_STOPPED
        );

        let mut batches = Vec::new();
        let mut slept = Vec::new();
        post_drive(
            &[
                PlannedEvent::KeyDown { key: "a".into() },
                PlannedEvent::Sleep { ms: 4 },
                PlannedEvent::KeyUp { key: "a".into() },
            ],
            &drive_env(),
            &mut Held::default(),
            &mut |_held, batch| {
                batches.push(batch.len());
                Ok(())
            },
            &mut |ms| slept.push(ms),
            &mut |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(slept, vec![4]);
        assert_eq!(batches, vec![1, 1], "a sleep is not an XTest request");
    }

    #[test]
    fn dry_run_background_and_off_linux_do_not_post() {
        let mut input = XTestInput::new();
        assert_eq!(Input::name(&input), "xtest");
        assert_ne!(Input::name(&input), "unimplemented");
        let events = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }, PlannedEvent::KeyDown { key: "a".into() }];
        assert_eq!(Input::post(&mut input, &events, Mode::DryRun, None).unwrap_err(), ERR_DRY_RUN);
        assert_eq!(Input::post(&mut input, &events, Mode::Background, None).unwrap_err(), ERR_BACKGROUND);
        assert_eq!(Input::post(&mut input, &events, Mode::Guide, None).unwrap_err(), ERR_GUIDE);
        assert!(Input::held_keys(&input).is_empty());
        assert!(lock(&input.hook).is_none());
        #[cfg(not(target_os = "linux"))]
        {
            let err = Input::post(&mut input, &events, Mode::Drive, None).unwrap_err();
            assert_eq!(err, NOT_LINUX);
            assert_ne!(err, "XTest is not built yet");
            let hooks = Input::arm_hooks(&mut input).unwrap_err();
            assert_eq!(hooks, NOT_LINUX);
            assert_ne!(hooks, "X11 Esc and takeover hooks are not built yet");
        }
    }
}
