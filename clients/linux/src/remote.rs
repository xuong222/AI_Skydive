//! Drive-mode input through the RemoteDesktop portal.
//!
//! A move is `NotifyPointerMotionAbsolute` in the stream's coordinates, a
//! click is an evdev button (`BTN_LEFT` is `0x110`), a key is an evdev keycode
//! (`KEY_A` is 30, which is the X11 keycode minus 8), and typed text is a
//! keysym so it does not depend on the layout. Scroll uses
//! `NotifyPointerAxisDiscrete`: positive `dy` is up, matching X11 button 4, so
//! the portal's positive step (down / right) is the negation. Dry-run,
//! background and guide return before a call is built.
//!
//! Escape is a GlobalShortcuts binding. The portal tells us when that shortcut
//! fires; two of those are the kill notice the session already turns into a
//! stop. The portal does not deliver the user's other keys or the pointer.
//! Those come from [`crate::evdev`]: a listen-only read of the physical
//! devices. A modifier still down on that path refuses the next Drive post.

#![cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use freefall_client_core::backend::{Input, InputNotice};
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::{Decision, InputArbiter, UserEvent, UserEventKind};

use crate::atspi::NOT_LINUX;
use crate::evdev::{self, SeatInput};
use crate::portal::{self, PortalCall, DEVICE_KEYBOARD, DEVICE_POINTER};
use crate::wayland_windows::Desktop;

const VIA: &str = "portal-remote-desktop";
const ERR_DRY_RUN: &str = "bad_command: dry-run posts nothing";
const ERR_BACKGROUND: &str = "bad_command: background acts only through accessibility";
const ERR_GUIDE: &str = "guide_mode: Guide never acts";
const ERR_STOPPED: &str = "bad_command: stopped by the user";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const ERR_TOOK_OVER: &str = "bad_command: user took over";
const ERR_MODIFIER: &str = "bad_command: a modifier is held";
const ERR_POINTER: &str = "pointer outside the screen";
const ERR_SCROLL: &str = "scroll distance exceeds the wheel range";

const PRESSED: u32 = 1;
const RELEASED: u32 = 0;
/// Linux evdev `BTN_LEFT`, `BTN_RIGHT`, `BTN_MIDDLE`.
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const AXIS_VERTICAL: u32 = 0;
const AXIS_HORIZONTAL: u32 = 1;

/// `KEY_*` values. These are the X11 evdev keycodes minus 8.
const NAMED: &[(&str, i32)] = &[
    ("escape", 1),
    ("esc", 1),
    ("backspace", 14),
    ("tab", 15),
    ("return", 28),
    ("enter", 28),
    ("control", 29),
    ("ctrl", 29),
    ("shift", 42),
    ("rightshift", 54),
    ("alt", 56),
    ("option", 56),
    ("space", 57),
    ("capslock", 58),
    ("rightcontrol", 97),
    ("rightoption", 100),
    ("home", 102),
    ("up", 103),
    ("pageup", 104),
    ("left", 105),
    ("right", 106),
    ("end", 107),
    ("down", 108),
    ("pagedown", 109),
    ("delete", 111),
    ("forwarddelete", 111),
    ("mute", 113),
    ("volumedown", 114),
    ("volumeup", 115),
    ("cmd", 125),
    ("win", 125),
    ("rightcmd", 126),
    ("help", 138),
];

#[derive(Debug, Clone, PartialEq)]
pub enum Notify {
    Motion { stream: u32, x: f64, y: f64 },
    Button { code: i32, state: u32 },
    Axis { axis: u32, steps: i32 },
    Key { code: i32, state: u32 },
    Keysym { keysym: i32, state: u32 },
}

impl Notify {
    pub fn call(&self, session: &str) -> Result<PortalCall, String> {
        match *self {
            Notify::Motion { stream, x, y } => portal::notify_motion_absolute(session, stream, x, y),
            Notify::Button { code, state } => portal::notify_button(session, code, state),
            Notify::Axis { axis, steps } => portal::notify_axis(session, axis, steps),
            Notify::Key { code, state } => portal::notify_keycode(session, code, state),
            Notify::Keysym { keysym, state } => portal::notify_keysym(session, keysym, state),
        }
    }
}

struct PostEnv<'a> {
    stopped: bool,
    /// The portal session the calls are addressed to. The notifies themselves
    /// carry the stream id; the session is applied when the call is sealed.
    #[allow(dead_code)]
    session: &'a str,
    stream: u32,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
    devices: u32,
    /// Modifier names the user is holding that this backend did not press.
    foreign: &'a [&'a str],
}

#[derive(Debug, Clone)]
struct HeldKey {
    name: String,
    code: i32,
}

#[derive(Debug, Clone, Default)]
struct Held {
    keys: Vec<HeldKey>,
    buttons: Vec<(Button, i32)>,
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

    fn release(&self) -> (Vec<String>, Vec<Notify>) {
        let mut names = Vec::new();
        let mut notifies = Vec::new();
        for (button, code) in self.buttons.iter().rev() {
            names.push(button_name(*button).to_string());
            notifies.push(Notify::Button { code: *code, state: RELEASED });
        }
        for key in self.keys.iter().rev() {
            if !key.name.is_empty() {
                names.push(key.name.clone());
            }
            notifies.push(Notify::Key { code: key.code, state: RELEASED });
        }
        (names, notifies)
    }
}

enum Step {
    Motion(Notify),
    Button { button: Button, code: i32, state: u32 },
    Key { name: String, code: i32, state: u32 },
    Keysym { keysym: i32, state: u32 },
    Axis { axis: u32, steps: i32 },
    Sleep { ms: u64 },
}

impl Step {
    fn notifies(&self) -> Vec<Notify> {
        match self {
            Step::Motion(notify) => vec![notify.clone()],
            Step::Button { code, state, .. } => vec![Notify::Button { code: *code, state: *state }],
            Step::Key { code, state, .. } => vec![Notify::Key { code: *code, state: *state }],
            Step::Keysym { keysym, state } => vec![Notify::Keysym { keysym: *keysym, state: *state }],
            Step::Axis { axis, steps } => vec![Notify::Axis { axis: *axis, steps: *steps }],
            Step::Sleep { .. } => Vec::new(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn button_code(button: Button) -> i32 {
    match button {
        Button::Left => BTN_LEFT,
        Button::Right => BTN_RIGHT,
        Button::Middle => BTN_MIDDLE,
    }
}

fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "button:left",
        Button::Right => "button:right",
        Button::Middle => "button:middle",
    }
}

fn letter_code(c: char) -> Option<i32> {
    const LETTERS: &[(char, i32)] = &[
        ('a', 30), ('b', 48), ('c', 46), ('d', 32), ('e', 18), ('f', 33), ('g', 34), ('h', 35), ('i', 23), ('j', 36),
        ('k', 37), ('l', 38), ('m', 50), ('n', 49), ('o', 24), ('p', 25), ('q', 16), ('r', 19), ('s', 31), ('t', 20),
        ('u', 22), ('v', 47), ('w', 17), ('x', 45), ('y', 21), ('z', 44),
    ];
    LETTERS.iter().find(|(letter, _)| *letter == c).map(|(_, code)| *code)
}

fn function_code(n: u8) -> Option<i32> {
    match n {
        1..=10 => Some(58 + i32::from(n)),
        11 => Some(87),
        12 => Some(88),
        _ => None,
    }
}

pub fn keycode(key: &str) -> Result<i32, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, code)) = NAMED.iter().find(|(name, _)| *name == k) {
        return Ok(*code);
    }
    if let Some(rest) = k.strip_prefix('f')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        let n = rest.parse::<u8>().unwrap_or(0);
        return function_code(n).ok_or_else(|| format!("unsupported Wayland key: {key}"));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ '0'..='9'), None) => Ok(if c == '0' { 11 } else { i32::from(c as u8 - b'1') + 2 }),
        (Some(c), None) if c.is_ascii_alphabetic() => letter_code(c).ok_or_else(|| format!("unsupported Wayland key: {key}")),
        _ => Err(format!("unsupported Wayland key: {key}")),
    }
}

fn keysym_of(c: char) -> Result<i32, String> {
    let sym = match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        c if !c.is_control() && (c as u32) <= 0xff => c as u32,
        c if !c.is_control() => 0x0100_0000 + (c as u32),
        c => return Err(format!("portal: cannot type {c:?}")),
    };
    i32::try_from(sym).map_err(|_| format!("portal: cannot type {c:?}"))
}

fn local(point: f64, origin: f64, size: f64) -> Result<f64, String> {
    if !point.is_finite() || !origin.is_finite() || !(size > 0.0) {
        return Err(ERR_POINTER.into());
    }
    let value = point - origin;
    if value < 0.0 || value >= size {
        return Err(ERR_POINTER.into());
    }
    Ok(value)
}

fn scroll_reaches(dx: i64, dy: i64) -> bool {
    match dx.checked_abs().zip(dy.checked_abs()).and_then(|(a, b)| a.max(b).checked_mul(120)) {
        Some(reach) if reach <= 32767 => true,
        _ => false,
    }
}

fn note(held: &mut Held, step: &Step) {
    match step {
        Step::Key { name, code, state: PRESSED } => {
            if !name.is_empty() && !held.keys.iter().any(|key| key.name == *name) {
                held.keys.push(HeldKey { name: name.clone(), code: *code });
            }
        }
        Step::Key { name, state: RELEASED, .. } => held.keys.retain(|key| key.name != *name),
        Step::Key { .. } => {}
        Step::Button { button, code, state: PRESSED } => {
            if !held.buttons.iter().any(|(held_button, _)| held_button == button) {
                held.buttons.push((*button, *code));
            }
        }
        Step::Button { button, state: RELEASED, .. } => held.buttons.retain(|(held_button, _)| held_button != button),
        Step::Button { .. } => {}
        Step::Motion(_) | Step::Keysym { .. } | Step::Axis { .. } | Step::Sleep { .. } => {}
    }
}

fn apply_steps(base: &Held, steps: &[Step]) -> Held {
    let mut held = base.clone();
    for step in steps {
        note(&mut held, step);
    }
    held
}

fn push_key(steps: &mut Vec<Step>, held: &mut Held, name: &str, code: i32, state: u32) {
    let step = Step::Key { name: name.to_string(), code, state };
    note(held, &step);
    steps.push(step);
}

fn devices_allow(devices: u32, pointer: bool) -> Result<(), String> {
    let bit = if pointer { DEVICE_POINTER } else { DEVICE_KEYBOARD };
    let name = if pointer { "pointer" } else { "keyboard" };
    if devices & bit == 0 {
        return Err(format!("portal: {name} was not shared"));
    }
    Ok(())
}

fn plan(events: &[PlannedEvent], env: &PostEnv<'_>, held: &Held) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut running = held.clone();
    for event in events {
        match event {
            PlannedEvent::MouseMove { x, y } => {
                devices_allow(env.devices, true)?;
                steps.push(Step::Motion(Notify::Motion {
                    stream: env.stream,
                    x: local(*x, env.origin_x, env.width)?,
                    y: local(*y, env.origin_y, env.height)?,
                }));
            }
            PlannedEvent::MouseDown { button } => {
                devices_allow(env.devices, true)?;
                let step = Step::Button { button: *button, code: button_code(*button), state: PRESSED };
                note(&mut running, &step);
                steps.push(step);
            }
            PlannedEvent::MouseUp { button } => {
                devices_allow(env.devices, true)?;
                let step = Step::Button { button: *button, code: button_code(*button), state: RELEASED };
                note(&mut running, &step);
                steps.push(step);
            }
            PlannedEvent::Scroll { dx, dy } => {
                devices_allow(env.devices, true)?;
                if !scroll_reaches(*dx, *dy) {
                    return Err(ERR_SCROLL.into());
                }
                // Positive dy is up (X11 button 4). The portal's positive
                // vertical step is down, and its positive horizontal step is
                // right, so both signs flip. Positive dx is left, as on X11.
                if *dy != 0 {
                    let steps_n = i32::try_from(-*dy).map_err(|_| ERR_SCROLL.to_string())?;
                    steps.push(Step::Axis { axis: AXIS_VERTICAL, steps: steps_n });
                }
                if *dx != 0 {
                    let steps_n = i32::try_from(-*dx).map_err(|_| ERR_SCROLL.to_string())?;
                    steps.push(Step::Axis { axis: AXIS_HORIZONTAL, steps: steps_n });
                }
            }
            PlannedEvent::KeyDown { key } => {
                devices_allow(env.devices, false)?;
                let name = key.to_ascii_lowercase();
                push_key(&mut steps, &mut running, &name, keycode(&name)?, PRESSED);
            }
            PlannedEvent::KeyUp { key } => {
                devices_allow(env.devices, false)?;
                let name = key.to_ascii_lowercase();
                push_key(&mut steps, &mut running, &name, keycode(&name)?, RELEASED);
            }
            PlannedEvent::Unicode { text } => {
                devices_allow(env.devices, false)?;
                for c in text.chars() {
                    let keysym = keysym_of(c)?;
                    steps.push(Step::Keysym { keysym, state: PRESSED });
                    steps.push(Step::Keysym { keysym, state: RELEASED });
                }
            }
            PlannedEvent::Sleep { ms } => steps.push(Step::Sleep { ms: *ms }),
        }
    }
    Ok(steps)
}

fn post_batch(running: &mut Held, steps: &[Step], send: &mut dyn FnMut(&Held, &[Notify]) -> Result<(), String>) -> Result<(), String> {
    if steps.is_empty() {
        return Ok(());
    }
    let mut notifies = Vec::new();
    for step in steps {
        note(running, step);
        notifies.extend(step.notifies());
    }
    if notifies.is_empty() {
        return Ok(());
    }
    send(running, &notifies)
}

fn dispatch(
    base: &Held,
    steps: &[Step],
    send: &mut dyn FnMut(&Held, &[Notify]) -> Result<(), String>,
    sleep_ms: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let mut running = base.clone();
    let mut start = 0;
    for (index, step) in steps.iter().enumerate() {
        if let Step::Sleep { ms } = step {
            post_batch(&mut running, &steps[start..index], send)?;
            start = index + 1;
            sleep_ms(*ms);
        }
    }
    post_batch(&mut running, &steps[start..], send)
}

/// Drive posting with the sender supplied by the caller. `Ok` is [`VIA`]:
/// the portal accepted the calls, not a verified change in the target app.
fn post_drive(
    events: &[PlannedEvent],
    env: &PostEnv<'_>,
    held: &mut Held,
    send: &mut dyn FnMut(&Held, &[Notify]) -> Result<(), String>,
    sleep_ms: &mut dyn FnMut(u64),
) -> Result<&'static str, String> {
    if env.stopped {
        return Err(ERR_STOPPED.into());
    }
    if !env.foreign.is_empty() {
        return Err(ERR_MODIFIER.into());
    }
    let steps = plan(events, env, held)?;
    let snapshot = held.clone();
    if let Err(err) = dispatch(&snapshot, &steps, send, sleep_ms) {
        *held = snapshot;
        return Err(err);
    }
    *held = apply_steps(&snapshot, &steps);
    Ok(VIA)
}

struct Stop {
    kill: bool,
    released: Vec<String>,
    notifies: Vec<Notify>,
}

fn observe_stop(arbiter: &mut InputArbiter, held: &mut Held, event: UserEvent, busy: bool) -> Option<Stop> {
    let kill = match arbiter.observe(event, busy) {
        Decision::Ignore => return None,
        Decision::Interrupt => false,
        Decision::KillAll => true,
    };
    let (released, notifies) = held.release();
    held.clear();
    Some(Stop { kill, released, notifies })
}

/// One Escape activation. The first press, while drive is holding something,
/// is the takeover and does not kill. The second within a second is the kill
/// notice. Releases are queued: the shortcut hook does not hold the remote
/// desktop session, and the next drive post sends them there. A later press
/// does not drop a release that has not been sent yet.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
fn note_user(st: &mut State, kind: UserEventKind, t: f64) -> Option<Vec<Notify>> {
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
    st.pending_release.extend(stop.notifies.iter().cloned());
    let notifies = stop.notifies;
    st.notices.push(InputNotice { kill: stop.kill, released: stop.released });
    Some(notifies)
}

fn note_escape(st: &mut State, t: f64) -> Option<Vec<Notify>> {
    note_user(st, UserEventKind::KeyDown { escape: true }, t)
}

fn foreign_list(codes: &[u16]) -> Vec<&'static str> {
    let mut names = Vec::new();
    for name in ["control", "shift", "alt", "super"] {
        if codes.iter().any(|code| evdev::modifier_name(*code) == Some(name)) {
            names.push(name);
        }
    }
    names
}

fn apply_seat(st: &mut State, input: SeatInput, t: f64) -> Option<Vec<Notify>> {
    match input {
        SeatInput::Modifier { code, down } => {
            if down {
                if !st.user_modifier_codes.contains(&code) {
                    st.user_modifier_codes.push(code);
                }
            } else {
                st.user_modifier_codes.retain(|held| *held != code);
            }
            None
        }
        SeatInput::Act(kind) => note_user(st, kind, t),
    }
}

/// What an `Activated` body can be. The signal is a shortcut id plus an
/// options vardict; coordinates or a keycode in that vardict are not a
/// pointer event and not a key. Escape is the only binding this hook asked
/// for, so it is the only event the arbiter hears.
fn user_kind_from_activated(body: &[u8]) -> Option<UserEventKind> {
    let Ok((_session, shortcut)) = crate::portal::parse_activated(body) else {
        return None;
    };
    if shortcut == crate::portal::ESCAPE_SHORTCUT {
        Some(UserEventKind::KeyDown { escape: true })
    } else {
        None
    }
}

fn on_activated(st: &mut State, body: &[u8], t: f64) -> Option<Vec<Notify>> {
    match user_kind_from_activated(body) {
        Some(UserEventKind::KeyDown { escape: true }) => note_escape(st, t),
        _ => None,
    }
}

struct State {
    held: Held,
    stopped: bool,
    busy: bool,
    posting: bool,
    epoch: u64,
    arbiter: InputArbiter,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    started: Instant,
    notices: Vec<InputNotice>,
    /// Physical modifier keys currently down. Drive refuses to post while any remain.
    user_modifier_codes: Vec<u16>,
    /// Button and key releases an Escape activation produced. The next drive
    /// post sends them before its own events.
    #[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
    pending_release: Vec<Notify>,
}

struct Inner {
    state: Mutex<State>,
    stop: AtomicBool,
}

/// Where absolute motion is measured. Filled from the portal stream once
/// drive mode has started, and from the Wayland output until then.
struct StreamGeom {
    session: String,
    stream: u32,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
    devices: u32,
}

pub struct RemoteDesktopInput {
    inner: Arc<Inner>,
    geom: StreamGeom,
    live: bool,
    #[cfg(target_os = "linux")]
    bus: Mutex<Option<zbus::blocking::Connection>>,
    #[cfg(target_os = "linux")]
    hook_bus: Mutex<Option<zbus::blocking::Connection>>,
    hook: Mutex<Option<std::thread::JoinHandle<()>>>,
    seat: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl RemoteDesktopInput {
    fn new(geom: StreamGeom, live: bool) -> Self {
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
                    user_modifier_codes: Vec::new(),
                    pending_release: Vec::new(),
                }),
                stop: AtomicBool::new(false),
            }),
            geom,
            live,
            #[cfg(target_os = "linux")]
            bus: Mutex::new(None),
            #[cfg(target_os = "linux")]
            hook_bus: Mutex::new(None),
            hook: Mutex::new(None),
            seat: Mutex::new(None),
        }
    }

    pub(crate) fn fixture(width: f64, height: f64) -> Self {
        Self::new(
            StreamGeom {
                session: "/s".into(),
                stream: 7,
                origin_x: 0.0,
                origin_y: 0.0,
                width,
                height,
                devices: DEVICE_KEYBOARD | DEVICE_POINTER,
            },
            false,
        )
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn live(desktop: Desktop) -> Self {
        let output = desktop.outputs.first();
        let (origin_x, origin_y, width, height) = output
            .map(|output| {
                let (x, y, w, h, _) = output.presentation();
                (x, y, f64::from(w), f64::from(h))
            })
            .unwrap_or((0.0, 0.0, 0.0, 0.0));
        Self::new(
            StreamGeom {
                session: String::new(),
                stream: 0,
                origin_x,
                origin_y,
                width,
                height,
                devices: DEVICE_KEYBOARD | DEVICE_POINTER,
            },
            true,
        )
    }

    fn drive(&mut self, events: &[PlannedEvent]) -> Result<&'static str, String> {
        if self.live && !cfg!(target_os = "linux") {
            return Err(NOT_LINUX.into());
        }
        if self.live {
            return live_drive(self, events);
        }
        let codes = lock(&self.inner.state).user_modifier_codes.clone();
        let foreign = foreign_list(&codes);
        let env = PostEnv {
            stopped: lock(&self.inner.state).stopped,
            session: &self.geom.session,
            stream: self.geom.stream,
            origin_x: self.geom.origin_x,
            origin_y: self.geom.origin_y,
            width: self.geom.width,
            height: self.geom.height,
            devices: self.geom.devices,
            foreign: &foreign,
        };
        let mut held = lock(&self.inner.state).held.clone();
        let via = post_drive(events, &env, &mut held, &mut |_, _| Ok(()), &mut |_| {})?;
        lock(&self.inner.state).held = held;
        Ok(via)
    }

    fn hooks_installed(&self) -> bool {
        lock(&self.hook).is_some() || !self.live
    }

    fn stop_hooks(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        {
            if let Some(conn) = lock(&self.hook_bus).take() {
                let _ = conn.close();
            }
            if let Some(conn) = lock(&self.bus).take() {
                let _ = conn.close();
            }
        }
        for slot in [&self.hook, &self.seat] {
            if let Some(handle) = lock(slot).take()
                && handle.thread().id() != std::thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    /// One Escape activation, without a portal. `t` is seconds, the same clock
    /// the arbiter uses. Releases are left in [`State::pending_release`].
    #[cfg(test)]
    fn activate_escape(&self, t: f64) -> Option<Vec<Notify>> {
        let mut st = lock(&self.inner.state);
        note_escape(&mut st, t)
    }

    /// One physical-device event, the records [`crate::evdev`] decodes. `t` is seconds.
    #[cfg(test)]
    fn apply_seat(&self, input: SeatInput, t: f64) -> Option<Vec<Notify>> {
        let mut st = lock(&self.inner.state);
        apply_seat(&mut st, input, t)
    }

    /// One `Activated` body, the bytes the shortcut hook reads. `t` is seconds.
    #[cfg(test)]
    fn apply_activated(&self, body: &[u8], t: f64) -> Option<Vec<Notify>> {
        let mut st = lock(&self.inner.state);
        on_activated(&mut st, body, t)
    }

    #[cfg(test)]
    fn queued_releases(&self) -> Vec<Notify> {
        lock(&self.inner.state).pending_release.clone()
    }
}

impl Drop for RemoteDesktopInput {
    fn drop(&mut self) {
        self.stop_hooks();
    }
}

impl Input for RemoteDesktopInput {
    fn name(&self) -> &'static str {
        VIA
    }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        match mode {
            Mode::DryRun => Err(ERR_DRY_RUN.into()),
            Mode::Background => Err(ERR_BACKGROUND.into()),
            Mode::Guide => Err(ERR_GUIDE.into()),
            Mode::Drive => self.drive(events),
        }
    }

    fn arm_hooks(&mut self) -> Result<(), String> {
        if !self.live {
            return Ok(());
        }
        if !cfg!(target_os = "linux") {
            return Err(NOT_LINUX.into());
        }
        live_arm(self)
    }

    fn set_busy(&mut self, busy: bool) {
        lock(&self.inner.state).busy = busy;
    }

    fn take_notices(&mut self) -> Vec<InputNotice> {
        std::mem::take(&mut lock(&self.inner.state).notices)
    }

    fn held_keys(&self) -> Vec<String> {
        if !self.hooks_installed() {
            return Vec::new();
        }
        lock(&self.inner.state).held.names()
    }
}

#[cfg(target_os = "linux")]
fn live_drive(input: &mut RemoteDesktopInput, events: &[PlannedEvent]) -> Result<&'static str, String> {
    host::drive(input, events)
}

#[cfg(not(target_os = "linux"))]
fn live_drive(_input: &mut RemoteDesktopInput, _events: &[PlannedEvent]) -> Result<&'static str, String> {
    Err(NOT_LINUX.into())
}

#[cfg(target_os = "linux")]
fn live_arm(input: &mut RemoteDesktopInput) -> Result<(), String> {
    host::arm(input)
}

#[cfg(not(target_os = "linux"))]
fn live_arm(_input: &mut RemoteDesktopInput) -> Result<(), String> {
    Err(NOT_LINUX.into())
}

#[cfg(target_os = "linux")]
mod host {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use zbus::blocking::{Connection, MessageIterator};
    use zbus::MatchRule;

    use super::{lock, RemoteDesktopInput, StreamGeom, VIA, ERR_STOPPED, ERR_TOOK_OVER};
    use crate::portal::{
        self, bind_escape, create_session_args, notify_axis_args, notify_button_args, notify_keycode_args, notify_keysym_args,
        notify_motion_absolute_args, select_devices_args, select_sources_args, start_args, BUS, DEVICE_KEYBOARD, DEVICE_POINTER,
        PATH, REMOTE, REQUEST_IFACE, SCREENCAST, SHORTCUTS, SOURCE_MONITOR, ESCAPE_SHORTCUT,
    };
    use crate::remote::Notify;

    fn token(n: &mut u32) -> String {
        *n += 1;
        format!("freefall{n}")
    }

    fn respond(
        conn: &Connection,
        unique: &str,
        interface: &str,
        method: &str,
        token: &str,
        body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
    ) -> Result<crate::portal::PortalResult, String> {
        let wanted = portal::request_path(unique, token);
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(REQUEST_IFACE)
            .map_err(|err| format!("portal: {err}"))?
            .member("Response")
            .map_err(|err| format!("portal: {err}"))?
            .path(wanted.as_str())
            .map_err(|err| format!("portal: {err}"))?
            .build();
        let mut iter = MessageIterator::for_match_rule(rule, conn, Some(4)).map_err(|err| format!("portal: {err}"))?;
        let reply = conn.call_method(Some(BUS), PATH, Some(interface), method, body).map_err(|err| format!("portal: {err}"))?;
        let handle: zbus::zvariant::OwnedObjectPath = reply.body().deserialize().map_err(|err| format!("portal: {err}"))?;
        if handle.as_str() != wanted {
            return Err(format!("portal: request path {handle} is not {wanted}"));
        }
        let message = iter.next().ok_or_else(|| "portal: no response".to_string())?.map_err(|err| format!("portal: {err}"))?;
        portal::parse_response(message.body().data().bytes())
    }

    fn ensure(input: &mut RemoteDesktopInput) -> Result<(), String> {
        if input.geom.stream != 0 && !input.geom.session.is_empty() {
            return Ok(());
        }
        let conn = Connection::session().map_err(|err| format!("portal: {err}"))?;
        let unique = conn.unique_name().ok_or_else(|| "portal: no bus name".to_string())?.to_string();
        let mut n = 0u32;
        let handle = token(&mut n);
        let session_token = token(&mut n);
        let created = respond(&conn, &unique, REMOTE, "CreateSession", &handle, &create_session_args(&handle, &session_token))?;
        let session = created.session_handle.unwrap_or_else(|| portal::session_path(&unique, &session_token));
        let handle = token(&mut n);
        respond(
            &conn,
            &unique,
            REMOTE,
            "SelectDevices",
            &handle,
            &select_devices_args(&session, &handle, DEVICE_KEYBOARD | DEVICE_POINTER)?,
        )?;
        let handle = token(&mut n);
        respond(&conn, &unique, SCREENCAST, "SelectSources", &handle, &select_sources_args(&session, &handle, SOURCE_MONITOR)?)?;
        let handle = token(&mut n);
        let started = respond(&conn, &unique, REMOTE, "Start", &handle, &start_args(&session, &handle)?)?;
        let stream = started.streams.first().ok_or_else(|| "portal: the remote desktop session has no screen".to_string())?;
        let (origin_x, origin_y) = stream.position.map(|(x, y)| (f64::from(x), f64::from(y))).unwrap_or((input.geom.origin_x, input.geom.origin_y));
        let (width, height) = stream
            .size
            .map(|(w, h)| (f64::from(w), f64::from(h)))
            .filter(|(w, h)| *w > 0.0 && *h > 0.0)
            .unwrap_or((input.geom.width, input.geom.height));
        input.geom = StreamGeom {
            session,
            stream: stream.node_id,
            origin_x,
            origin_y,
            width,
            height,
            devices: started.devices.unwrap_or(DEVICE_KEYBOARD | DEVICE_POINTER),
        };
        *lock(&input.bus) = Some(conn);
        Ok(())
    }

    fn send_notifies(conn: &Connection, session: &str, batch: &[Notify]) -> Result<(), String> {
        for notify in batch {
            let sent = match notify {
                Notify::Motion { stream, x, y } => conn.call_method(
                    Some(BUS),
                    PATH,
                    Some(REMOTE),
                    "NotifyPointerMotionAbsolute",
                    &notify_motion_absolute_args(session, *stream, *x, *y)?,
                ),
                Notify::Button { code, state } => {
                    conn.call_method(Some(BUS), PATH, Some(REMOTE), "NotifyPointerButton", &notify_button_args(session, *code, *state)?)
                }
                Notify::Axis { axis, steps } => {
                    conn.call_method(Some(BUS), PATH, Some(REMOTE), "NotifyPointerAxisDiscrete", &notify_axis_args(session, *axis, *steps)?)
                }
                Notify::Key { code, state } => {
                    conn.call_method(Some(BUS), PATH, Some(REMOTE), "NotifyKeyboardKeycode", &notify_keycode_args(session, *code, *state)?)
                }
                Notify::Keysym { keysym, state } => {
                    conn.call_method(Some(BUS), PATH, Some(REMOTE), "NotifyKeyboardKeysym", &notify_keysym_args(session, *keysym, *state)?)
                }
            };
            sent.map_err(|err| format!("portal: {err}"))?;
        }
        Ok(())
    }

    pub(super) fn drive(input: &mut RemoteDesktopInput, events: &[freefall_client_core::plan::PlannedEvent]) -> Result<&'static str, String> {
        ensure(input)?;
        let env_session = input.geom.session.clone();
        let codes = lock(&input.inner.state).user_modifier_codes.clone();
        let foreign = super::foreign_list(&codes);
        let env = super::PostEnv {
            stopped: lock(&input.inner.state).stopped,
            session: &env_session,
            stream: input.geom.stream,
            origin_x: input.geom.origin_x,
            origin_y: input.geom.origin_y,
            width: input.geom.width,
            height: input.geom.height,
            devices: input.geom.devices,
            foreign: &foreign,
        };
        let mut held = lock(&input.inner.state).held.clone();
        let start_epoch = lock(&input.inner.state).epoch;
        lock(&input.inner.state).posting = true;
        let session = env_session.clone();
        let send_conn = lock(&input.bus).as_ref().cloned().ok_or_else(|| "portal: no bus".to_string())?;
        // Escape queued these. Send them before the new events, including
        // when this post is about to stop, so a held key does not stay down.
        let queued = std::mem::take(&mut lock(&input.inner.state).pending_release);
        if !queued.is_empty() {
            if let Err(err) = send_notifies(&send_conn, &session, &queued) {
                let mut st = lock(&input.inner.state);
                let mut merged = queued;
                merged.append(&mut st.pending_release);
                st.pending_release = merged;
                st.posting = false;
                return Err(err);
            }
        }
        let via = super::post_drive(
            events,
            &env,
            &mut held,
            &mut |_held, batch| {
                if lock(&input.inner.state).stopped {
                    return Err(ERR_STOPPED.into());
                }
                if lock(&input.inner.state).epoch != start_epoch {
                    return Err(ERR_TOOK_OVER.into());
                }
                send_notifies(&send_conn, &session, batch)
            },
            &mut |ms| thread::sleep(Duration::from_millis(ms)),
        );
        lock(&input.inner.state).posting = false;
        let via = via?;
        if lock(&input.inner.state).stopped {
            return Err(ERR_STOPPED.into());
        }
        if lock(&input.inner.state).epoch != start_epoch {
            return Err(ERR_TOOK_OVER.into());
        }
        lock(&input.inner.state).held = held;
        let _ = VIA;
        Ok(via)
    }

    pub(super) fn arm(input: &mut RemoteDesktopInput) -> Result<(), String> {
        if lock(&input.hook).is_some() {
            return Ok(());
        }
        let devices = crate::evdev::open_physical()?;
        input.inner.stop.store(false, Ordering::SeqCst);
        let seat_inner = Arc::clone(&input.inner);
        let seat = thread::Builder::new()
            .name("freefall-seat".into())
            .spawn(move || {
                crate::evdev::run(&seat_inner.stop, devices, |event| {
                    let mut st = lock(&seat_inner.state);
                    let t = st.started.elapsed().as_secs_f64();
                    let _ = super::apply_seat(&mut st, event, t);
                });
            })
            .map_err(|err| err.to_string())?;
        *lock(&input.seat) = Some(seat);
        if let Err(err) = bind_escape_hook(input) {
            input.stop_hooks();
            return Err(err);
        }
        Ok(())
    }

    fn bind_escape_hook(input: &mut RemoteDesktopInput) -> Result<(), String> {
        let conn = Connection::session().map_err(|err| format!("portal: {err}"))?;
        let unique = conn.unique_name().ok_or_else(|| "portal: no bus name".to_string())?.to_string();
        let mut n = 0u32;
        let handle = token(&mut n);
        let session_token = token(&mut n);
        let created = respond(&conn, &unique, SHORTCUTS, "CreateSession", &handle, &create_session_args(&handle, &session_token))?;
        let session = created.session_handle.unwrap_or_else(|| portal::session_path(&unique, &session_token));
        let handle = token(&mut n);
        // bind_escape builds the call. Send the same arguments the bytes use.
        let _ = bind_escape(&session, &handle)?;
        respond(&conn, &unique, SHORTCUTS, "BindShortcuts", &handle, &bind_body(&session, &handle)?)?;
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(SHORTCUTS)
            .map_err(|err| format!("portal: {err}"))?
            .member("Activated")
            .map_err(|err| format!("portal: {err}"))?
            .path(session.as_str())
            .map_err(|err| format!("portal: {err}"))?
            .build();
        let inner = Arc::clone(&input.inner);
        input.inner.stop.store(false, Ordering::SeqCst);
        let iter = MessageIterator::for_match_rule(rule, &conn, Some(8)).map_err(|err| format!("portal: {err}"))?;
        let handle = thread::Builder::new()
            .name("freefall-input-hook".into())
            .spawn(move || hook_main(inner, iter))
            .map_err(|err| err.to_string())?;
        *lock(&input.hook) = Some(handle);
        *lock(&input.hook_bus) = Some(conn);
        Ok(())
    }

    fn bind_body<'a>(
        session: &'a str,
        handle_token: &'a str,
    ) -> Result<(zbus::zvariant::ObjectPath<'a>, Vec<(&'static str, crate::portal::Vardict<'a>)>, &'static str, crate::portal::Vardict<'a>), String> {
        let _ = bind_escape(session, handle_token)?;
        let mut props = std::collections::BTreeMap::new();
        props.insert("description", zbus::zvariant::Value::new("Stop Freefall"));
        props.insert("preferred_trigger", zbus::zvariant::Value::new("Escape"));
        let mut options = std::collections::BTreeMap::new();
        options.insert("handle_token", zbus::zvariant::Value::new(handle_token));
        Ok((
            zbus::zvariant::ObjectPath::try_from(session).map_err(|_| "portal: bad session".to_string())?,
            vec![(ESCAPE_SHORTCUT, props)],
            "",
            options,
        ))
    }

    fn hook_main(inner: Arc<super::Inner>, mut iter: MessageIterator) {
        // The RemoteDesktop portal and the Wayland connection do not deliver the user's pointer or keys other than the Escape shortcut.
        while !inner.stop.load(Ordering::SeqCst) {
            let message = match iter.next() {
                Some(Ok(message)) => message,
                _ => break,
            };
            let mut st = lock(&inner.state);
            let t = st.started.elapsed().as_secs_f64();
            // Queues the releases. This thread does not hold the remote
            // desktop session; the next drive post sends them.
            let _ = super::on_activated(&mut st, message.body().data().bytes(), t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> PostEnv<'static> {
        PostEnv {
            stopped: false,
            session: "/s",
            stream: 7,
            origin_x: 0.0,
            origin_y: 0.0,
            width: 1920.0,
            height: 1080.0,
            devices: DEVICE_KEYBOARD | DEVICE_POINTER,
            foreign: &[],
        }
    }

    fn posted(events: &[PlannedEvent]) -> Result<Vec<Notify>, String> {
        let mut out = Vec::new();
        post_drive(events, &env(), &mut Held::default(), &mut |_, batch| {
            out.extend(batch.iter().cloned());
            Ok(())
        }, &mut |_| {})?;
        Ok(out)
    }

    #[test]
    fn a_move_a_click_and_a_key_are_portal_calls() {
        assert_eq!(keycode("a").unwrap(), 30);
        assert_eq!(keycode("escape").unwrap(), 1);
        assert_eq!(keycode("return").unwrap(), 28);
        assert_eq!(keycode("shift").unwrap(), 42);
        assert_eq!(keycode("f1").unwrap(), 59);
        assert_eq!(keycode("f12").unwrap(), 88);
        assert_eq!(keycode("1").unwrap(), 2);
        assert_eq!(keycode("0").unwrap(), 11);
        assert_ne!(keycode("a").unwrap(), 38, "30 is the evdev code, not the X11 keycode");

        let notifies = posted(&[
            PlannedEvent::MouseMove { x: 100.5, y: 200.2 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::KeyDown { key: "a".into() },
            PlannedEvent::KeyUp { key: "a".into() },
        ])
        .unwrap();
        assert_eq!(
            notifies,
            vec![
                Notify::Motion { stream: 7, x: 100.5, y: 200.2 },
                Notify::Button { code: BTN_LEFT, state: PRESSED },
                Notify::Button { code: BTN_LEFT, state: RELEASED },
                Notify::Key { code: 30, state: PRESSED },
                Notify::Key { code: 30, state: RELEASED },
            ]
        );
        let button = notifies[1].call("/s").unwrap();
        assert_eq!(
            button.body,
            vec![
                0x02, 0x00, 0x00, 0x00, b'/', b's', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x01,
                0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            ]
        );
        let typed = posted(&[PlannedEvent::Unicode { text: "A".into() }]).unwrap();
        assert_eq!(typed, vec![Notify::Keysym { keysym: 0x41, state: PRESSED }, Notify::Keysym { keysym: 0x41, state: RELEASED }]);
    }

    #[test]
    fn scroll_flips_to_the_portal_sign_and_off_screen_posts_nothing() {
        let up = posted(&[PlannedEvent::Scroll { dx: 0, dy: 1 }]).unwrap();
        assert_eq!(up, vec![Notify::Axis { axis: AXIS_VERTICAL, steps: -1 }]);
        let down = posted(&[PlannedEvent::Scroll { dx: 0, dy: -1 }]).unwrap();
        assert_eq!(down, vec![Notify::Axis { axis: AXIS_VERTICAL, steps: 1 }]);
        let left = posted(&[PlannedEvent::Scroll { dx: 1, dy: 0 }]).unwrap();
        assert_eq!(left, vec![Notify::Axis { axis: AXIS_HORIZONTAL, steps: -1 }]);
        let right = posted(&[PlannedEvent::Scroll { dx: -1, dy: 0 }]).unwrap();
        assert_eq!(right, vec![Notify::Axis { axis: AXIS_HORIZONTAL, steps: 1 }]);

        let mut sent = false;
        let err = post_drive(
            &[PlannedEvent::Scroll { dx: 0, dy: 274 }],
            &env(),
            &mut Held::default(),
            &mut |_, _| {
                sent = true;
                Ok(())
            },
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, ERR_SCROLL);
        assert!(!sent);
        let err = post_drive(
            &[PlannedEvent::MouseMove { x: 1920.0, y: 0.0 }],
            &env(),
            &mut Held::default(),
            &mut |_, _| Ok(()),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, ERR_POINTER);
        let edge = posted(&[PlannedEvent::MouseMove { x: 1919.2, y: 0.0 }]).unwrap();
        assert_eq!(edge, vec![Notify::Motion { stream: 7, x: 1919.2, y: 0.0 }]);
    }

    #[test]
    fn escape_twice_kills_and_releases_what_drive_is_holding() {
        let mut input = RemoteDesktopInput::fixture(1920.0, 1080.0);
        assert_eq!(Input::name(&input), VIA);
        assert!(input.activate_escape(0.0).is_none());
        assert!(Input::take_notices(&mut input).is_empty());
        let releases = input.activate_escape(0.4).unwrap();
        assert!(releases.is_empty());
        assert_eq!(Input::take_notices(&mut input), vec![InputNotice { kill: true, released: vec![] }]);

        let mut input = RemoteDesktopInput::fixture(8.0, 8.0);
        Input::post(
            &mut input,
            &[PlannedEvent::KeyDown { key: "shift".into() }, PlannedEvent::MouseDown { button: Button::Left }],
            Mode::Drive,
            None,
        )
        .unwrap();
        assert_eq!(Input::held_keys(&input), vec!["shift".to_string()]);
        let releases = input.activate_escape(2.0).unwrap();
        let notices = Input::take_notices(&mut input);
        assert!(!notices[0].kill);
        assert_eq!(notices[0].released, vec!["button:left".to_string(), "shift".to_string()]);
        assert_eq!(
            releases,
            vec![Notify::Button { code: BTN_LEFT, state: RELEASED }, Notify::Key { code: 42, state: RELEASED }]
        );
        assert!(Input::held_keys(&input).is_empty());
        // The second press is the kill. It must not throw away the releases
        // the first press queued for the remote-desktop session, and it must
        // not be the only press.
        let kill = input.activate_escape(2.4).unwrap();
        assert!(kill.is_empty());
        assert_eq!(Input::take_notices(&mut input), vec![InputNotice { kill: true, released: vec![] }]);
        assert_eq!(input.queued_releases(), releases);
    }

    fn activated_body(shortcut: &str) -> Vec<u8> {
        use std::collections::BTreeMap;
        use zbus::zvariant::serialized::Context;
        use zbus::zvariant::{Endian, ObjectPath, Value, to_bytes};

        // A pointer position and a keycode in the options. The signal does not
        // define either; they are here so a reader of those bytes still is not
        // a takeover.
        let mut options = BTreeMap::new();
        options.insert("x", Value::new(12.0f64));
        options.insert("y", Value::new(24.0f64));
        options.insert("keycode", Value::new(30i32));
        let body = (ObjectPath::try_from("/s").unwrap(), shortcut, 10u64, options);
        let data = to_bytes(Context::new_dbus(Endian::Little, 0), &body).unwrap();
        data.bytes().to_vec()
    }

    #[test]
    fn user_pointer_and_other_keys_are_not_a_takeover() {
        let mut input = RemoteDesktopInput::fixture(1920.0, 1080.0);
        Input::set_busy(&mut input, true);
        Input::post(&mut input, &[PlannedEvent::KeyDown { key: "shift".into() }], Mode::Drive, None).unwrap();
        let pointer = activated_body("pointer");
        let other_key = activated_body("a");
        let saw_pointer = input.apply_activated(&pointer, 1.0);
        let saw_key = input.apply_activated(&other_key, 1.1);
        assert!(
            saw_pointer.is_none()
                && saw_key.is_none()
                && Input::take_notices(&mut input).is_empty()
                && Input::held_keys(&input) == vec!["shift".to_string()],
            "The RemoteDesktop portal and the Wayland connection do not deliver the user's pointer or keys other than the Escape shortcut."
        );

        // One Escape, even with a position and a keycode stuffed beside it,
        // does not kill. The release it queued stays when a later body arrives.
        let escape = activated_body(crate::portal::ESCAPE_SHORTCUT);
        let releases = input.apply_activated(&escape, 2.0).unwrap();
        let notices = Input::take_notices(&mut input);
        assert!(!notices[0].kill);
        assert_eq!(
            releases,
            vec![Notify::Key { code: 42, state: RELEASED }]
        );
        assert_eq!(input.queued_releases(), releases);
        assert!(input.apply_activated(&pointer, 2.2).is_none());
        assert_eq!(input.queued_releases(), releases);

        let mut idle = RemoteDesktopInput::fixture(8.0, 8.0);
        assert!(idle.apply_activated(&escape, 0.0).is_none());
        assert!(Input::take_notices(&mut idle).is_empty());
    }

    #[test]
    fn seat_events_take_over_and_a_held_modifier_blocks_drive() {
        use super::SeatInput;
        use freefall_client_core::safety::UserEventKind;

        let mut input = RemoteDesktopInput::fixture(1920.0, 1080.0);
        Input::set_busy(&mut input, true);
        Input::post(&mut input, &[PlannedEvent::KeyDown { key: "shift".into() }], Mode::Drive, None).unwrap();
        assert!(input.apply_seat(SeatInput::Act(UserEventKind::MouseMove), 1.0).is_none());
        assert!(input.apply_seat(SeatInput::Act(UserEventKind::MouseMove), 1.1).is_none());
        let releases = input.apply_seat(SeatInput::Act(UserEventKind::MouseMove), 1.2).unwrap();
        assert_eq!(releases, vec![Notify::Key { code: 42, state: RELEASED }]);
        let notices = Input::take_notices(&mut input);
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].kill);

        let mut typing = RemoteDesktopInput::fixture(1920.0, 1080.0);
        Input::set_busy(&mut typing, true);
        let releases = typing.apply_seat(SeatInput::Act(UserEventKind::KeyDown { escape: false }), 0.0).unwrap();
        assert!(releases.is_empty());
        assert_eq!(Input::take_notices(&mut typing), vec![InputNotice { kill: false, released: vec![] }]);

        let mut stopped = RemoteDesktopInput::fixture(8.0, 8.0);
        Input::set_busy(&mut stopped, true);
        let _ = stopped.apply_seat(SeatInput::Act(UserEventKind::KeyDown { escape: true }), 3.0).unwrap();
        assert!(Input::take_notices(&mut stopped).iter().all(|notice| !notice.kill));
        let _ = stopped.apply_seat(SeatInput::Act(UserEventKind::KeyDown { escape: true }), 3.4).unwrap();
        assert!(Input::take_notices(&mut stopped).iter().any(|notice| notice.kill));

        let mut held = RemoteDesktopInput::fixture(1920.0, 1080.0);
        assert!(held.apply_seat(SeatInput::Modifier { code: 29, down: true }, 0.0).is_none());
        let err = Input::post(&mut held, &[PlannedEvent::KeyDown { key: "a".into() }], Mode::Drive, None).unwrap_err();
        assert_eq!(err, ERR_MODIFIER);
        assert!(held.apply_seat(SeatInput::Modifier { code: 29, down: false }, 0.1).is_none());
        Input::post(&mut held, &[PlannedEvent::KeyDown { key: "a".into() }], Mode::Drive, None).unwrap();
    }

    #[test]
    fn dry_run_background_and_a_foreign_modifier_post_nothing() {
        let mut input = RemoteDesktopInput::fixture(1920.0, 1080.0);
        let events = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }];
        assert_eq!(Input::post(&mut input, &events, Mode::DryRun, None).unwrap_err(), ERR_DRY_RUN);
        assert_eq!(Input::post(&mut input, &events, Mode::Background, None).unwrap_err(), ERR_BACKGROUND);
        assert_eq!(Input::post(&mut input, &events, Mode::Guide, None).unwrap_err(), ERR_GUIDE);
        assert!(Input::held_keys(&input).is_empty());

        let mut sent = false;
        let blocked = PostEnv { foreign: &["control"], ..env() };
        let err = post_drive(
            &[PlannedEvent::KeyDown { key: "a".into() }],
            &blocked,
            &mut Held::default(),
            &mut |_, _| {
                sent = true;
                Ok(())
            },
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, ERR_MODIFIER);
        assert!(!sent);

        #[cfg(not(target_os = "linux"))]
        {
            let mut live = RemoteDesktopInput::live(Desktop { outputs: Vec::new(), windows: Vec::new() });
            let err = Input::post(&mut live, &events, Mode::Drive, None).unwrap_err();
            assert_eq!(err, NOT_LINUX);
            assert_ne!(err, "the Wayland backends are not built yet; run with --fake");
            assert_eq!(Input::arm_hooks(&mut live).unwrap_err(), NOT_LINUX);
        }
    }
}
