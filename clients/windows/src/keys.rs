//! Key names to Windows virtual-key codes, and planned events to SendInput
//! records. The mapping is pure and tested on any OS. Drive mode posts those
//! records with SendInput; dry-run and background return before that call.
//!
//! Ported from the Windows port in the aievolutionpl/Voice-control-agent fork
//! of Freefall, file `src/freefall/act/windows.py`, MIT licensed
//! (<https://github.com/aievolutionpl/Voice-control-agent/blob/main/LICENSE>):
//! the virtual-key table, extended keys,
//! the 65536-unit absolute pointer mapping, Unicode typing as UTF-16 units and
//! the wheel range check.
//!
//! SendInput posts system input: it moves the user's pointer and goes to the
//! foreground window. Freefall uses it only in drive mode. Background mode
//! acts through UI Automation patterns on the bound target instead.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::{InputArbiter, UserEvent, UserEventKind, EVENT_TAG};

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const WHEEL_DELTA: i64 = 120;

/// Shift, Ctrl, Alt, left and right Windows keys: input must not start while
/// the user holds one, or plain input would become a different shortcut.
pub const MODIFIER_VKS: [u16; 5] = [0x10, 0x11, 0x12, 0x5B, 0x5C];

const NAMED: &[(&str, u16)] = &[
    ("delete", 0x2E), ("backspace", 0x08), ("tab", 0x09), ("return", 0x0D), ("enter", 0x0D),
    ("capslock", 0x14), ("escape", 0x1B), ("esc", 0x1B), ("space", 0x20), ("pageup", 0x21),
    ("pagedown", 0x22), ("end", 0x23), ("home", 0x24), ("left", 0x25), ("up", 0x26), ("right", 0x27),
    ("down", 0x28), ("forwarddelete", 0x2E), ("help", 0x2F), ("cmd", 0x5B), ("win", 0x5B),
    ("rightcmd", 0x5C), ("shift", 0xA0), ("rightshift", 0xA1), ("control", 0xA2), ("ctrl", 0xA2),
    ("rightcontrol", 0xA3), ("option", 0xA4), ("alt", 0xA4), ("rightoption", 0xA5), ("mute", 0xAD),
    ("volumedown", 0xAE), ("volumeup", 0xAF),
];

const EXTENDED: &[&str] = &[
    "pageup", "pagedown", "end", "home", "left", "up", "right", "down", "delete", "forwarddelete", "cmd", "win",
    "rightcmd", "rightcontrol", "rightoption", "mute", "volumedown", "volumeup",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vk {
    Code(u16),
    /// Punctuation: the code depends on the target window's keyboard layout
    /// (VkKeyScanExW). The real backend resolves it and must refuse a key
    /// that would need extra modifiers.
    NeedsLayout(char),
}

pub fn virtual_key(key: &str) -> Result<Vk, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, vk)) = NAMED.iter().find(|(n, _)| *n == k) {
        return Ok(Vk::Code(*vk));
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
        && (1..=12).contains(&n)
    {
        return Ok(Vk::Code(0x70 + n - 1));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Ok(Vk::Code(c.to_ascii_uppercase() as u16)),
        (Some(c), None) => Ok(Vk::NeedsLayout(c)),
        _ => Err(format!("unsupported Windows key: {key}")),
    }
}

pub fn is_extended(key: &str) -> bool {
    EXTENDED.contains(&key.to_ascii_lowercase().as_str())
}

/// A global pixel to SendInput's 0..65535 absolute space over the virtual
/// desktop (`origin`, `size` from SM_X/YVIRTUALSCREEN, SM_CX/CYVIRTUALSCREEN),
/// aiming inside the target pixel.
pub fn absolute(point: f64, origin: i32, size: i32) -> Result<i32, String> {
    let pixel = point.floor() as i64 - origin as i64;
    if !(0 < size && size <= 65536 && 0 <= pixel && pixel < size as i64) {
        return Err("pointer outside the addressable Windows desktop".into());
    }
    Ok((((pixel as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
}

pub fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// One SendInput INPUT record, before it becomes the Win32 struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Mouse { dx: i32, dy: i32, data: i32, flags: u32 },
    Key { vk: u16, scan: u16, flags: u32 },
    Sleep { ms: u64 },
}

/// The virtual desktop: `[x, y, width, height]` in physical pixels.
pub type VirtualScreen = [i32; 4];

fn buttons(b: Button) -> (u32, u32) {
    match b {
        Button::Left => (0x0002, 0x0004),
        Button::Right => (0x0008, 0x0010),
        Button::Middle => (0x0020, 0x0040),
    }
}

/// Planned events to SendInput records. Keys that need the target's layout
/// are refused here; [`records_resolved`] is the drive path that resolves them.
pub fn records(events: &[PlannedEvent], screen: VirtualScreen) -> Result<Vec<Record>, String> {
    records_resolved(events, screen, &mut |c| Err(format!("key {c:?} needs the target's keyboard layout")))
}

/// [`records`], but punctuation may be resolved to a virtual key. A key that
/// still needs Shift, Ctrl, or Alt is refused: injecting it would change the
/// shortcut the user is holding.
pub fn records_resolved(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &mut dyn FnMut(char) -> Result<u16, String>,
) -> Result<Vec<Record>, String> {
    let mut out = Vec::new();
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => out.push(Record::Mouse {
                dx: absolute(*x, screen[0], screen[2])?,
                dy: absolute(*y, screen[1], screen[3])?,
                data: 0,
                flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            }),
            PlannedEvent::MouseDown { button } => out.push(Record::Mouse { dx: 0, dy: 0, data: 0, flags: buttons(*button).0 }),
            PlannedEvent::MouseUp { button } => out.push(Record::Mouse { dx: 0, dy: 0, data: 0, flags: buttons(*button).1 }),
            PlannedEvent::Scroll { dx, dy } => {
                // Positive wheel deltas scroll up or right; the value is a signed 16-bit count.
                // Checked: a huge or i64::MIN distance must be refused, not overflow.
                let reach = dx.checked_abs().zip(dy.checked_abs()).and_then(|(a, b)| a.max(b).checked_mul(WHEEL_DELTA));
                if !matches!(reach, Some(r) if r <= 32767) {
                    return Err("scroll distance exceeds the Windows wheel range".into());
                }
                for (flags, lines) in [(MOUSEEVENTF_WHEEL, *dy), (MOUSEEVENTF_HWHEEL, -*dx)] {
                    if lines != 0 {
                        out.push(Record::Mouse { dx: 0, dy: 0, data: (lines * WHEEL_DELTA) as i32, flags });
                    }
                }
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let vk = vk_of(key, layout)?;
                let mut flags = if is_extended(key) { KEYEVENTF_EXTENDEDKEY } else { 0 };
                if matches!(e, PlannedEvent::KeyUp { .. }) {
                    flags |= KEYEVENTF_KEYUP;
                }
                out.push(Record::Key { vk, scan: 0, flags });
            }
            PlannedEvent::Unicode { text } => {
                // UTF-16 units straight to the window: the clipboard and the
                // user's layout stay untouched; surrogate pairs included.
                for unit in utf16_units(text) {
                    out.push(Record::Key { vk: 0, scan: unit, flags: KEYEVENTF_UNICODE });
                    out.push(Record::Key { vk: 0, scan: unit, flags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP });
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Record::Sleep { ms: *ms }),
        }
    }
    Ok(out)
}

fn vk_of(key: &str, layout: &mut dyn FnMut(char) -> Result<u16, String>) -> Result<u16, String> {
    match virtual_key(key)? {
        Vk::Code(vk) => Ok(vk),
        Vk::NeedsLayout(c) => layout(c),
    }
}

/// `observed.via` after SendInput accepts the records. The call returning
/// means they were queued, not that the target app changed. It is not
/// protocol status `succeeded`; core reads the app back.
pub const SENDINPUT_VIA: &str = "sendinput";

pub const ERR_DRY_RUN: &str = "bad_command: dry-run posts nothing";
pub const ERR_BACKGROUND: &str = "bad_command: background acts only through accessibility";
pub const ERR_STOPPED: &str = "bad_command: stopped by the user";
pub const ERR_MODIFIER: &str = "bad_command: a modifier is held";
pub const ERR_TOOK_OVER: &str = "bad_command: user took over";

/// Low-level hook messages the stop monitor cares about. Listen-only: key-up
/// and button-up are not takeover. Values match Win32.
pub const HOOK_WM_KEYDOWN: u32 = 0x0100;
pub const HOOK_WM_SYSKEYDOWN: u32 = 0x0104;
pub const HOOK_WM_MOUSEMOVE: u32 = 0x0200;
pub const HOOK_WM_LBUTTONDOWN: u32 = 0x0201;
pub const HOOK_WM_RBUTTONDOWN: u32 = 0x0204;
pub const HOOK_WM_MBUTTONDOWN: u32 = 0x0207;
pub const HOOK_WM_MOUSEWHEEL: u32 = 0x020A;
pub const HOOK_WM_XBUTTONDOWN: u32 = 0x020B;
pub const HOOK_WM_MOUSEHWHEEL: u32 = 0x020E;
pub const VK_ESCAPE: u32 = 0x1B;

const INPUT_MOUSE: u32 = 0;
const INPUT_KEYBOARD: u32 = 1;

/// Win32 `INPUT`. The size test pins the padding SendInput requires.
#[repr(C)]
#[derive(Clone, Copy)]
struct MouseBits {
    dx: i32,
    dy: i32,
    data: u32,
    flags: u32,
    time: u32,
    extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyBits {
    vk: u16,
    scan: u16,
    flags: u32,
    time: u32,
    extra: usize,
}

#[repr(C)]
union InputBits {
    mouse: MouseBits,
    key: KeyBits,
}

#[repr(C)]
struct SysInput {
    kind: u32,
    bits: InputBits,
}

fn blank_input() -> SysInput {
    // Keyboard records are smaller than the mouse half of the INPUT union.
    // SendInput reads the whole struct, so the tail and the padding after
    // `kind` have to be zero rather than leftover stack bytes.
    unsafe { std::mem::zeroed() }
}

fn to_sys(records: &[Record]) -> Vec<SysInput> {
    let mut out = Vec::new();
    for record in records {
        let extra = EVENT_TAG as usize;
        match *record {
            Record::Sleep { .. } => {}
            Record::Mouse { dx, dy, data, flags } => {
                let mut input = blank_input();
                input.kind = INPUT_MOUSE;
                input.bits.mouse = MouseBits { dx, dy, data: data as u32, flags, time: 0, extra };
                out.push(input);
            }
            Record::Key { vk, scan, flags } => {
                let mut input = blank_input();
                input.kind = INPUT_KEYBOARD;
                input.bits.key = KeyBits { vk, scan, flags, time: 0, extra };
                out.push(input);
            }
        }
    }
    out
}

/// What a drive post is allowed to do. Dry-run and background never continue
/// on to SendInput. Background does not use PostMessage either.
pub struct PostEnv<'a> {
    pub mode: Mode,
    pub stopped: bool,
    pub screen: VirtualScreen,
    pub foreign_modifiers: &'a [u16],
}

fn blocked(env: &PostEnv<'_>) -> Option<&'static str> {
    match env.mode {
        Mode::DryRun => Some(ERR_DRY_RUN),
        Mode::Background => Some(ERR_BACKGROUND),
        Mode::Guide => Some("guide_mode: Guide never acts"),
        Mode::Drive if env.stopped => Some(ERR_STOPPED),
        Mode::Drive if !env.foreign_modifiers.is_empty() => Some(ERR_MODIFIER),
        Mode::Drive => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldKey {
    name: String,
    vk: u16,
    extended: bool,
}

/// Keys and buttons this backend has pressed and not yet released.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Held {
    keys: Vec<HeldKey>,
    buttons: Vec<Button>,
}

impl Held {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// Key names in press order. Buttons stay out: their wire names are
    /// `button:left` and the brain reads `held` as key names.
    fn names(&self) -> Vec<String> {
        self.keys.iter().map(|k| k.name.clone()).collect()
    }

    pub fn apply(&mut self, events: &[PlannedEvent], layout: &mut dyn FnMut(char) -> Result<u16, String>) -> Result<(), String> {
        let mut next = self.clone();
        for e in events {
            match e {
                PlannedEvent::KeyDown { key } => {
                    if !next.keys.iter().any(|k| k.name == *key) {
                        next.keys.push(HeldKey { name: key.clone(), vk: vk_of(key, layout)?, extended: is_extended(key) });
                    }
                }
                PlannedEvent::KeyUp { key } => next.keys.retain(|k| k.name != *key),
                PlannedEvent::MouseDown { button } => {
                    if !next.buttons.contains(button) {
                        next.buttons.push(*button);
                    }
                }
                PlannedEvent::MouseUp { button } => next.buttons.retain(|b| b != button),
                _ => {}
            }
        }
        *self = next;
        Ok(())
    }

    fn release_plan(&self) -> (Vec<String>, Vec<Record>) {
        let mut names = Vec::new();
        let mut records = Vec::new();
        for button in self.buttons.iter().rev() {
            names.push(button_name(*button).to_string());
            records.push(Record::Mouse { dx: 0, dy: 0, data: 0, flags: buttons(*button).1 });
        }
        for key in self.keys.iter().rev() {
            names.push(key.name.clone());
            let mut flags = KEYEVENTF_KEYUP;
            if key.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            records.push(Record::Key { vk: key.vk, scan: 0, flags });
        }
        (names, records)
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }
}

fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "button:left",
        Button::Right => "button:right",
        Button::Middle => "button:middle",
    }
}

/// Modifiers reported down that this backend did not press. Generic Shift,
/// Ctrl, and Alt count as ours when the left or right key is held.
pub fn foreign_modifiers(down: &[u16], held: &Held) -> Vec<u16> {
    down.iter().copied().filter(|vk| MODIFIER_VKS.contains(vk) && !modifier_held(*vk, held)).collect()
}

fn modifier_held(vk: u16, held: &Held) -> bool {
    let vks: Vec<u16> = held.keys.iter().map(|k| k.vk).collect();
    match vk {
        0x10 => vks.iter().any(|v| matches!(*v, 0x10 | 0xA0 | 0xA1)),
        0x11 => vks.iter().any(|v| matches!(*v, 0x11 | 0xA2 | 0xA3)),
        0x12 => vks.iter().any(|v| matches!(*v, 0x12 | 0xA4 | 0xA5)),
        other => vks.contains(&other),
    }
}

/// Key-down from a listen-only keyboard hook, or `None` for our own tagged
/// input and for key-up.
pub fn hook_key(message: u32, vk: u32, extra: usize) -> Option<UserEventKind> {
    if extra == EVENT_TAG as usize {
        return None;
    }
    if message != HOOK_WM_KEYDOWN && message != HOOK_WM_SYSKEYDOWN {
        return None;
    }
    Some(UserEventKind::KeyDown { escape: vk == VK_ESCAPE })
}

/// Mouse message from a listen-only hook, or `None` for tagged input and for
/// button-up.
pub fn hook_mouse(message: u32, extra: usize) -> Option<UserEventKind> {
    if extra == EVENT_TAG as usize {
        return None;
    }
    match message {
        HOOK_WM_MOUSEMOVE => Some(UserEventKind::MouseMove),
        HOOK_WM_LBUTTONDOWN | HOOK_WM_RBUTTONDOWN | HOOK_WM_MBUTTONDOWN | HOOK_WM_XBUTTONDOWN => Some(UserEventKind::MouseDown),
        HOOK_WM_MOUSEWHEEL | HOOK_WM_MOUSEHWHEEL => Some(UserEventKind::Scroll),
        _ => None,
    }
}

/// Why the hooks released held input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// Two Esc presses. The stream must stop.
    Escape,
    /// The user moved the pointer or pressed a key or button.
    Takeover,
}

/// A stop decision plus the key-up and button-up records that release
/// everything this backend was holding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEvent {
    pub kind: StopKind,
    pub released: Vec<String>,
    pub records: Vec<Record>,
}

/// Run one hook event through the same arbiter as core. `KillAll` and
/// `Interrupt` clear `held` and return the ups that must be queued.
pub fn observe_stop(arbiter: &mut InputArbiter, held: &mut Held, event: UserEvent, busy: bool) -> Option<StopEvent> {
    let kind = match arbiter.observe(event, busy) {
        freefall_client_core::safety::Decision::Ignore => return None,
        freefall_client_core::safety::Decision::Interrupt => StopKind::Takeover,
        freefall_client_core::safety::Decision::KillAll => StopKind::Escape,
    };
    let (released, records) = held.release_plan();
    held.clear();
    Some(StopEvent { kind, released, records })
}

/// Ups for every press in `events`, including ones a later event releases.
/// Used when a batch was only partly queued.
fn release_of_presses(events: &[PlannedEvent], layout: &mut dyn FnMut(char) -> Result<u16, String>) -> Vec<Record> {
    let downs: Vec<_> = events
        .iter()
        .cloned()
        .filter(|e| matches!(e, PlannedEvent::KeyDown { .. } | PlannedEvent::MouseDown { .. }))
        .collect();
    let mut tmp = Held::default();
    if tmp.apply(&downs, layout).is_err() {
        return Vec::new();
    }
    tmp.release_plan().1
}

fn expand_release_all(events: &[PlannedEvent], held: &Held) -> Vec<PlannedEvent> {
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        match event {
            PlannedEvent::KeyUp { key } if key == "all" => {
                for button in held.buttons.iter().rev() {
                    out.push(PlannedEvent::MouseUp { button: *button });
                }
                for key in held.keys.iter().rev() {
                    out.push(PlannedEvent::KeyUp { key: key.name.clone() });
                }
            }
            other => out.push(other.clone()),
        }
    }
    out
}

fn dispatch(
    held: &Held,
    records: &[Record],
    send: &mut dyn FnMut(&Held, &[Record]) -> Result<(), String>,
    sleep_ms: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let mut batch = Vec::new();
    for record in records {
        if let Record::Sleep { ms } = *record {
            if !batch.is_empty() {
                send(held, &batch)?;
                batch.clear();
            }
            sleep_ms(ms);
        } else {
            batch.push(record.clone());
        }
    }
    if !batch.is_empty() {
        send(held, &batch)?;
    }
    Ok(())
}

/// Drive posting, with the injector supplied by the caller. Dry-run and
/// background return before `send` is called, so SendInput is never reached.
/// `Ok` is [`SENDINPUT_VIA`]: the records were accepted for queueing, not a
/// verified app change and not protocol status `succeeded`.
pub fn post_drive(
    events: &[PlannedEvent],
    env: &PostEnv<'_>,
    held: &mut Held,
    send: &mut dyn FnMut(&Held, &[Record]) -> Result<(), String>,
    sleep_ms: &mut dyn FnMut(u64),
    layout: &mut dyn FnMut(char) -> Result<u16, String>,
) -> Result<&'static str, String> {
    if let Some(err) = blocked(env) {
        return Err(err.into());
    }
    let mut cache: Vec<(char, Result<u16, String>)> = Vec::new();
    let mut memo = |c: char| {
        if let Some((_, prev)) = cache.iter().find(|(ch, _)| *ch == c) {
            return prev.clone();
        }
        let got = layout(c);
        cache.push((c, got.clone()));
        got
    };
    // `release all` is one KeyUp named "all". Expand it before the records
    // are built, so every key and button this backend still holds goes up.
    let events = expand_release_all(events, held);
    let recs = records_resolved(&events, env.screen, &mut memo)?;
    let snapshot = held.clone();
    held.apply(&events, &mut memo)?;
    if let Err(e) = dispatch(held, &recs, send, sleep_ms) {
        *held = snapshot;
        return Err(e);
    }
    Ok(SENDINPUT_VIA)
}

fn hook_slot() -> &'static Mutex<Option<Arc<Inner>>> {
    static SLOT: Mutex<Option<Arc<Inner>>> = Mutex::new(None);
    &SLOT
}

fn hooked() -> Option<Arc<Inner>> {
    lock(hook_slot()).clone()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct State {
    held: Held,
    stopped: bool,
    busy: bool,
    epoch: u64,
    arbiter: InputArbiter,
    started: Instant,
    notices: Vec<StopEvent>,
}

struct Inner {
    state: Mutex<State>,
    #[cfg(windows)]
    thread_id: std::sync::atomic::AtomicU32,
    #[cfg(windows)]
    posting: std::sync::atomic::AtomicBool,
}

/// Drive-mode input. SendInput is the only injector, and only [`Mode::Drive`]
/// reaches it. Two Esc presses stop further posts and release every held key
/// and button. User mouse or keyboard takeover releases them the same way.
pub struct DriveInput {
    inner: Arc<Inner>,
    hook: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Lets a unit test read staged key names without a hook thread.
    #[cfg(test)]
    hooks_for_test: std::sync::atomic::AtomicBool,
}

impl DriveInput {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    held: Held::default(),
                    stopped: false,
                    busy: false,
                    epoch: 0,
                    arbiter: InputArbiter::new(),
                    started: Instant::now(),
                    notices: Vec::new(),
                }),
                #[cfg(windows)]
                thread_id: std::sync::atomic::AtomicU32::new(0),
                #[cfg(windows)]
                posting: std::sync::atomic::AtomicBool::new(false),
            }),
            hook: Mutex::new(None),
            #[cfg(test)]
            hooks_for_test: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Injection plus the listen-only Esc and takeover hooks.
    pub fn with_hooks() -> Result<Self, String> {
        let input = Self::new();
        input.start_hooks()?;
        Ok(input)
    }

    /// `WH_KEYBOARD_LL` and `WH_MOUSE_LL`. The hooks call `CallNextHookEx`
    /// and never swallow a real user event.
    pub fn start_hooks(&self) -> Result<(), String> {
        #[cfg(windows)]
        {
            return self.start_hooks_win();
        }
        #[cfg(not(windows))]
        {
            let _ = self;
            Err("stop hooks are only available on Windows".into())
        }
    }

    /// While true, user mouse and keyboard count as takeover even if nothing
    /// is held. The session sets this for as long as a command is in flight.
    pub fn set_busy(&self, busy: bool) {
        lock(&self.inner.state).busy = busy;
    }

    pub fn stopped(&self) -> bool {
        lock(&self.inner.state).stopped
    }

    /// Stop notices since the last call. Escape means the stream is stopped.
    /// Both kinds have already tried to release every held key and button.
    pub fn take_stops(&self) -> Vec<StopEvent> {
        std::mem::take(&mut lock(&self.inner.state).notices)
    }

    #[cfg(windows)]
    fn start_hooks_win(&self) -> Result<(), String> {
        if lock(&self.hook).is_some() {
            return Ok(());
        }
        {
            let mut slot = lock(hook_slot());
            if slot.is_some() {
                return Err("stop hooks are already installed".into());
            }
            *slot = Some(Arc::clone(&self.inner));
        }
        let inner = Arc::clone(&self.inner);
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("freefall-input-hook".into()).spawn(move || {
            win::prime_queue();
            inner.thread_id.store(win::thread_id(), std::sync::atomic::Ordering::SeqCst);
            match win::install_hooks() {
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
                Ok(hooks) => {
                    let _ = tx.send(Ok(()));
                    win::pump_until_quit();
                    drop(hooks);
                }
            }
            inner.thread_id.store(0, std::sync::atomic::Ordering::SeqCst);
        });
        let handle = match spawned {
            Ok(handle) => handle,
            Err(e) => {
                self.clear_slot();
                return Err(e.to_string());
            }
        };
        *lock(&self.hook) = Some(handle);
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.stop_hooks();
                Err(e)
            }
            Err(_) => {
                self.stop_hooks();
                Err("stop hooks did not start".into())
            }
        }
    }

    fn stop_hooks(&self) {
        let handle = lock(&self.hook).take();
        #[cfg(windows)]
        if let Some(handle) = handle {
            let tid = self.inner.thread_id.load(std::sync::atomic::Ordering::SeqCst);
            if tid != 0 && handle.thread().id() != std::thread::current().id() {
                win::post_quit(tid);
            }
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
        #[cfg(not(windows))]
        drop(handle);
        self.clear_slot();
    }

    fn clear_slot(&self) {
        let mut slot = lock(hook_slot());
        if slot.as_ref().is_some_and(|arc| Arc::ptr_eq(arc, &self.inner)) {
            *slot = None;
        }
    }

    #[cfg(windows)]
    fn drive(&self, events: &[PlannedEvent]) -> Result<&'static str, String> {
        use std::sync::atomic::Ordering;
        let inner = Arc::clone(&self.inner);
        let (start_epoch, held_now) = {
            let _guard = win::inject_lock();
            let mut st = lock(&inner.state);
            if st.stopped {
                let ups = st.held.release_plan().1;
                st.held.clear();
                drop(st);
                if !ups.is_empty() {
                    let _ = win::raw_send(&ups);
                }
                return Err(ERR_STOPPED.into());
            }
            (st.epoch, st.held.clone())
        };
        let foreign = win::foreign_of(&held_now);
        let screen = win::virtual_screen();
        let env = PostEnv { mode: Mode::Drive, stopped: false, screen, foreign_modifiers: &foreign };
        if let Some(err) = blocked(&env) {
            return Err(err.into());
        }
        inner.posting.store(true, Ordering::SeqCst);
        let mut held = held_now;
        let mut injected = false;
        let mut layout = win::layout_vk;
        let mut send = |current: &Held, batch: &[Record]| {
            let _guard = win::inject_lock();
            {
                let st = lock(&inner.state);
                if st.stopped {
                    return Err(ERR_STOPPED.into());
                }
                if st.epoch != start_epoch {
                    return Err(ERR_TOOK_OVER.into());
                }
            }
            {
                let mut st = lock(&inner.state);
                st.held = current.clone();
            }
            injected = true;
            win::raw_send(batch)
        };
        let mut sleep_ms = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
        let result = post_drive(events, &env, &mut held, &mut send, &mut sleep_ms, &mut layout);
        inner.posting.store(false, Ordering::SeqCst);
        if result.is_err() && injected {
            let _guard = win::inject_lock();
            let mut ups = {
                let mut st = lock(&inner.state);
                let ups = st.held.release_plan().1;
                st.held.clear();
                ups
            };
            let mut layout = win::layout_vk;
            ups.extend(release_of_presses(events, &mut layout));
            let _ = win::raw_send(&ups);
            return result;
        }
        if result.is_ok() {
            let _guard = win::inject_lock();
            let mut st = lock(&inner.state);
            if st.stopped {
                return Err(ERR_STOPPED.into());
            }
            if st.epoch != start_epoch {
                return Err(ERR_TOOK_OVER.into());
            }
            st.held = held;
        }
        result
    }

    #[cfg(not(windows))]
    fn drive(&self, _events: &[PlannedEvent]) -> Result<&'static str, String> {
        Err("SendInput is unavailable".into())
    }

    /// The listen-only hooks are installed when this input owns the hook
    /// thread. A unit test can mark the same bit without `SetWindowsHookEx`.
    fn hooks_installed(&self) -> bool {
        if lock(&self.hook).is_some() {
            return true;
        }
        #[cfg(test)]
        {
            self.hooks_for_test.load(std::sync::atomic::Ordering::SeqCst)
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Record hook state without installing global hooks or starting the
    /// hook thread. Tests use this so a key name can be read with no desktop.
    #[cfg(test)]
    fn stage_held(&self, events: &[PlannedEvent]) {
        self.hooks_for_test.store(true, std::sync::atomic::Ordering::SeqCst);
        lock(&self.inner.state)
            .held
            .apply(events, &mut |_| unreachable!("staged keys do not need a layout"))
            .unwrap();
    }
}

impl Drop for DriveInput {
    fn drop(&mut self) {
        self.stop_hooks();
    }
}

impl Default for DriveInput {
    fn default() -> Self {
        Self::new()
    }
}

impl Input for DriveInput {
    fn name(&self) -> &'static str {
        SENDINPUT_VIA
    }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        // The session runs this on `freefall-input`. Drive mode reaches
        // `drive`, and that path's sleeps and SendInput stay on that worker.
        // This is not the session thread and not `freefall-uia`.
        // Dry-run and background return here. Neither arm calls SendInput or
        // PostMessage. Background acts only through accessibility.
        match mode {
            Mode::DryRun => Err(ERR_DRY_RUN.into()),
            Mode::Background => Err(ERR_BACKGROUND.into()),
            Mode::Guide => Err("guide_mode: Guide never acts".into()),
            Mode::Drive => self.drive(events),
        }
    }

    fn arm_hooks(&mut self) -> Result<(), String> {
        self.start_hooks()
    }

    fn set_busy(&mut self, busy: bool) {
        DriveInput::set_busy(self, busy);
    }

    fn take_notices(&mut self) -> Vec<freefall_client_core::backend::InputNotice> {
        self.take_stops()
            .into_iter()
            .map(|stop| freefall_client_core::backend::InputNotice {
                kill: stop.kind == StopKind::Escape,
                released: stop.released,
            })
            .collect()
    }

    fn held_keys(&self) -> Vec<String> {
        // Reading must not call start_hooks. Dry-run and background never
        // arm the listen-only hooks, so they report nothing held.
        if !self.hooks_installed() {
            return Vec::new();
        }
        lock(&self.inner.state).held.names()
    }
}

/// Post one key the stop hook will treat as the user's. Tests use this for Esc.
#[cfg(windows)]
pub fn send_user_key(vk: u16, up: bool) -> Result<(), String> {
    win::send_user_key(vk, up)
}

#[cfg(windows)]
fn on_hook(kind: UserEventKind) {
    {
        if win::sending() {
            return;
        }
        let Some(inner) = hooked() else { return };
        let _guard = win::inject_lock();
        let planned = {
            let mut st = lock(&inner.state);
            let busy = st.busy || inner.posting.load(std::sync::atomic::Ordering::SeqCst) || !st.held.is_empty();
            let event = UserEvent { kind, tag: 0, t: st.started.elapsed().as_secs_f64() };
            let snapshot = st.held.clone();
            let state = &mut *st;
            match observe_stop(&mut state.arbiter, &mut state.held, event, busy) {
                None => None,
                Some(stop) => Some((stop, snapshot)),
            }
        };
        let Some((mut stop, snapshot)) = planned else { return };
        let sent = if stop.records.is_empty() { Ok(()) } else { win::raw_send(&stop.records) };
        let mut st = lock(&inner.state);
        if matches!(stop.kind, StopKind::Escape) {
            st.stopped = true;
        }
        st.epoch = st.epoch.wrapping_add(1);
        if sent.is_err() {
            st.held = snapshot;
            stop.released.clear();
            stop.records.clear();
        }
        st.notices.push(stop);
    }
}

#[cfg(windows)]
mod win {
    use std::cell::Cell;
    use std::sync::atomic::Ordering;
    #[cfg(test)]
    use std::sync::atomic::AtomicU32;

    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetSystemMetrics, HHOOK, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, PostThreadMessageW, SetWindowsHookExW,
        UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    use super::{foreign_modifiers, Held, Record, SysInput, VirtualScreen, MODIFIER_VKS};

    #[repr(C, align(16))]
    struct MsgBuf {
        _bytes: [u8; 80],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(count: u32, inputs: *const SysInput, cb: i32) -> u32;
        fn GetAsyncKeyState(vk: i32) -> i16;
        fn VkKeyScanExW(ch: u16, layout: isize) -> i16;
        fn GetKeyboardLayout(thread: u32) -> isize;
        fn GetMessageW(msg: *mut MsgBuf, hwnd: isize, min: u32, max: u32) -> i32;
        fn PeekMessageW(msg: *mut MsgBuf, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut core::ffi::c_void;
        fn GetLastError() -> u32;
    }

    thread_local! {
        static SENDING: Cell<bool> = const { Cell::new(false) };
    }

    #[cfg(test)]
    static SENDS: AtomicU32 = AtomicU32::new(0);

    pub(super) fn sending() -> bool {
        SENDING.with(|flag| flag.get())
    }

    pub(super) fn inject_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    struct Sending;
    impl Drop for Sending {
        fn drop(&mut self) {
            SENDING.with(|flag| flag.set(false));
        }
    }

    /// The only SendInput call. `Ok` means every record was queued, which is
    /// not a verified change in the target app.
    pub(super) fn raw_send(records: &[Record]) -> Result<(), String> {
        let inputs = super::to_sys(records);
        if inputs.is_empty() {
            return Ok(());
        }
        let _sending = {
            SENDING.with(|flag| flag.set(true));
            Sending
        };
        #[cfg(test)]
        SENDS.fetch_add(1, Ordering::SeqCst);
        let n = u32::try_from(inputs.len()).map_err(|_| "too many input records".to_string())?;
        let sent = unsafe { SendInput(n, inputs.as_ptr(), i32::try_from(std::mem::size_of::<super::SysInput>()).unwrap_or(i32::MAX)) };
        if sent == n {
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        Err(format!("SendInput queued {sent} of {n} (win32 {err})"))
    }

    /// One key with no agent tag, so the stop hook treats it as the user.
    pub(super) fn send_user_key(vk: u16, up: bool) -> Result<(), String> {
        let flags = if up { super::KEYEVENTF_KEYUP } else { 0 };
        let mut input = super::blank_input();
        input.kind = super::INPUT_KEYBOARD;
        input.bits.key = super::KeyBits { vk, scan: 0, flags, time: 0, extra: 0 };
        let sent = unsafe { SendInput(1, &input, i32::try_from(std::mem::size_of::<SysInput>()).unwrap_or(i32::MAX)) };
        if sent == 1 {
            Ok(())
        } else {
            Err("could not post the user key".into())
        }
    }

    #[cfg(test)]
    pub(super) fn send_calls() -> u32 {
        SENDS.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn reset_sends() {
        SENDS.store(0, Ordering::SeqCst);
    }

    pub(super) fn foreign_of(held: &Held) -> Vec<u16> {
        let down: Vec<u16> = MODIFIER_VKS.into_iter().filter(|vk| unsafe { GetAsyncKeyState(i32::from(*vk)) } < 0).collect();
        foreign_modifiers(&down, held)
    }

    pub(super) fn layout_vk(c: char) -> Result<u16, String> {
        let mut buf = [0u16; 2];
        let encoded = c.encode_utf16(&mut buf);
        if encoded.len() != 1 {
            return Err(format!("key {c:?} needs the target's keyboard layout"));
        }
        let packed = unsafe { VkKeyScanExW(encoded[0], GetKeyboardLayout(0)) };
        if packed < 0 {
            return Err(format!("key {c:?} needs the target's keyboard layout"));
        }
        let bits = packed as u16;
        if bits >> 8 != 0 {
            return Err(format!("key {c:?} needs the target's keyboard layout"));
        }
        Ok(bits & 0xFF)
    }

    pub(super) fn virtual_screen() -> VirtualScreen {
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !DONE.swap(true, Ordering::SeqCst) {
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        }
        unsafe {
            [
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            ]
        }
    }

    pub(super) fn thread_id() -> u32 {
        unsafe { GetCurrentThreadId() }
    }

    pub(super) fn prime_queue() {
        let mut msg = MsgBuf { _bytes: [0; 80] };
        unsafe {
            PeekMessageW(&mut msg, 0, 0, 0, 0);
        }
    }

    pub(super) fn post_quit(thread: u32) {
        unsafe {
            let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }

    pub(super) struct Hooks {
        keyboard: HHOOK,
        mouse: HHOOK,
    }

    impl Drop for Hooks {
        fn drop(&mut self) {
            unsafe {
                let _ = UnhookWindowsHookEx(self.keyboard);
                let _ = UnhookWindowsHookEx(self.mouse);
            }
        }
    }

    pub(super) fn install_hooks() -> Result<Hooks, String> {
        let module = unsafe { GetModuleHandleW(core::ptr::null()) };
        if module.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!("could not install keyboard hook (win32 {err})"));
        }
        let module = HINSTANCE(module);
        let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(module), 0) }
            .map_err(|e| format!("could not install keyboard hook ({e})"))?;
        let mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(module), 0) } {
            Ok(hook) => hook,
            Err(e) => {
                unsafe {
                    let _ = UnhookWindowsHookEx(keyboard);
                }
                return Err(format!("could not install mouse hook ({e})"));
            }
        };
        Ok(Hooks { keyboard, mouse })
    }

    pub(super) fn pump_until_quit() {
        let mut msg = MsgBuf { _bytes: [0; 80] };
        loop {
            let rc = unsafe { GetMessageW(&mut msg, 0, 0, 0) };
            if rc <= 0 {
                break;
            }
        }
    }

    unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 && !sending() {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if let Some(kind) = super::hook_key(wparam.0 as u32, info.vkCode, info.dwExtraInfo) {
                super::on_hook(kind);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 && !sending() {
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            if let Some(kind) = super::hook_mouse(wparam.0 as u32, info.dwExtraInfo) {
                super::on_hook(kind);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_letters_function_and_layout_keys() {
        assert_eq!(virtual_key("delete").unwrap(), Vk::Code(0x2E));
        assert_eq!(virtual_key("backspace").unwrap(), Vk::Code(0x08));
        assert_eq!(virtual_key("forwarddelete").unwrap(), Vk::Code(0x2E));
        assert!(is_extended("delete") && !is_extended("backspace"));
        let del = records(&[PlannedEvent::KeyDown { key: "delete".into() }], [0, 0, 1920, 1080]).unwrap();
        assert_eq!(del, vec![Record::Key { vk: 0x2E, scan: 0, flags: KEYEVENTF_EXTENDEDKEY }]);
        assert_eq!(virtual_key("return").unwrap(), Vk::Code(0x0D));
        assert_eq!(virtual_key("cmd").unwrap(), Vk::Code(0x5B));
        assert_eq!(virtual_key("a").unwrap(), Vk::Code(0x41));
        assert_eq!(virtual_key("7").unwrap(), Vk::Code(0x37));
        assert_eq!(virtual_key("F12").unwrap(), Vk::Code(0x7B));
        assert_eq!(virtual_key(";").unwrap(), Vk::NeedsLayout(';'));
        assert!(virtual_key("f13").is_err());
        assert!(virtual_key("hyper").is_err());
        assert!(is_extended("left") && !is_extended("a"));
    }

    #[test]
    fn absolute_mapping_hits_the_pixel_and_refuses_outside() {
        assert_eq!(absolute(0.0, 0, 1920).unwrap(), 17);
        assert_eq!(absolute(1919.9, 0, 1920).unwrap(), 65519);
        assert_eq!(absolute(-1920.0, -1920, 3840).unwrap(), 9);
        assert!(absolute(1920.0, 0, 1920).is_err());
        assert!(absolute(-1.0, 0, 1920).is_err());
        assert!(absolute(0.0, 0, 70000).is_err());
    }

    #[test]
    fn records_for_a_click_a_combo_text_and_scroll() {
        let screen = [0, 0, 1920, 1080];
        let ev = |e| vec![e];
        let r = records(&ev(PlannedEvent::MouseMove { x: 960.0, y: 540.0 }), screen).unwrap();
        assert_eq!(r, vec![Record::Mouse { dx: 32785, dy: 32798, data: 0, flags: 0xC001 }]);
        let r = records(&[PlannedEvent::KeyDown { key: "control".into() }, PlannedEvent::KeyUp { key: "right".into() }], screen).unwrap();
        assert_eq!(r, vec![Record::Key { vk: 0xA2, scan: 0, flags: 0 }, Record::Key { vk: 0x27, scan: 0, flags: 3 }]);
        let r = records(&ev(PlannedEvent::Unicode { text: "é😀".into() }), screen).unwrap();
        assert_eq!(r.len(), 6, "one BMP unit plus a surrogate pair, down and up each");
        let r = records(&ev(PlannedEvent::Scroll { dx: 1, dy: -2 }), screen).unwrap();
        assert_eq!(r, vec![
            Record::Mouse { dx: 0, dy: 0, data: -240, flags: MOUSEEVENTF_WHEEL },
            Record::Mouse { dx: 0, dy: 0, data: -120, flags: MOUSEEVENTF_HWHEEL },
        ]);
        assert!(records(&ev(PlannedEvent::Scroll { dx: 0, dy: 300 }), screen).is_err());
        for (dx, dy) in [(i64::MAX, 0), (0, i64::MIN), (i64::MIN, i64::MIN), (i64::MAX / 100, 1)] {
            assert!(records(&ev(PlannedEvent::Scroll { dx, dy }), screen).is_err(), "{dx} {dy}");
        }
        assert_eq!(records(&ev(PlannedEvent::Scroll { dx: 0, dy: 273 }), screen).unwrap().len(), 1);
        assert!(records(&ev(PlannedEvent::KeyDown { key: ";".into() }), screen).is_err());
    }

    fn drive_env(foreign: &[u16]) -> PostEnv<'_> {
        PostEnv { mode: Mode::Drive, stopped: false, screen: [0, 0, 1920, 1080], foreign_modifiers: foreign }
    }

    #[test]
    fn release_all_lifts_the_keys_and_buttons_this_backend_holds() {
        let mut held = Held::default();
        held.apply(
            &[PlannedEvent::KeyDown { key: "shift".into() }, PlannedEvent::MouseDown { button: Button::Left }],
            &mut |_| unreachable!(),
        )
        .unwrap();
        let mut ups = Vec::new();
        post_drive(
            &[PlannedEvent::KeyUp { key: "all".into() }],
            &drive_env(&[]),
            &mut held,
            &mut |_, batch| {
                ups.extend(batch.iter().cloned());
                Ok(())
            },
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .unwrap();
        assert!(held.is_empty());
        assert!(ups.iter().any(|r| matches!(r, Record::Mouse { flags, .. } if *flags == buttons(Button::Left).1)));
        assert!(ups.iter().any(|r| matches!(r, Record::Key { flags, .. } if flags & KEYEVENTF_KEYUP != 0)));
    }

    #[test]
    fn sendinput_struct_matches_the_win32_layout_and_carries_the_tag() {
        if cfg!(target_pointer_width = "64") {
            assert_eq!(size_of::<SysInput>(), 40);
            assert_eq!(std::mem::offset_of!(MouseBits, extra), 24);
            assert_eq!(std::mem::offset_of!(KeyBits, extra), 16);
        } else {
            assert_eq!(size_of::<SysInput>(), 28);
            assert_eq!(std::mem::offset_of!(MouseBits, extra), 20);
            assert_eq!(std::mem::offset_of!(KeyBits, extra), 12);
        }
        let inputs = to_sys(&[
            Record::Key { vk: 0x41, scan: 0, flags: 0 },
            Record::Sleep { ms: 1 },
            Record::Mouse { dx: 1, dy: 2, data: -240, flags: MOUSEEVENTF_WHEEL },
        ]);
        assert_eq!(inputs.len(), 2, "sleep is not a SendInput record");
        let key = unsafe { inputs[0].bits.key };
        assert_eq!((inputs[0].kind, key.vk, key.extra), (INPUT_KEYBOARD, 0x41, EVENT_TAG as usize));
        // The key record is shorter than INPUT. The bytes past it are what
        // SendInput would read, and they have to be zero.
        let key_end = std::mem::offset_of!(SysInput, bits) + size_of::<KeyBits>();
        let bytes = unsafe { std::slice::from_raw_parts(std::ptr::from_ref(&inputs[0]).cast::<u8>(), size_of::<SysInput>()) };
        assert!(bytes[key_end..].iter().all(|&b| b == 0), "keyboard INPUT tail is uninitialized");
        let mouse = unsafe { inputs[1].bits.mouse };
        assert_eq!((inputs[1].kind, mouse.data, mouse.extra), (INPUT_MOUSE, -240i32 as u32, EVENT_TAG as usize));
        assert_eq!(SENDINPUT_VIA, "sendinput");
        assert_ne!(SENDINPUT_VIA, "succeeded");
    }

    #[test]
    fn dry_run_and_background_never_reach_the_injector() {
        let events = [PlannedEvent::KeyDown { key: "a".into() }, PlannedEvent::MouseDown { button: Button::Left }];
        let mut held = Held::default();
        held.apply(&[PlannedEvent::KeyDown { key: "shift".into() }], &mut |_| unreachable!()).unwrap();
        let mut injected = false;
        let mut layouts = 0;
        let mut send = |_held: &Held, _batch: &[Record]| {
            injected = true;
            Ok(())
        };
        let mut sleep_ms = |_ms| panic!("dry-run must not sleep");
        let mut layout = |_c| {
            layouts += 1;
            Ok(0)
        };
        let dry = PostEnv { mode: Mode::DryRun, stopped: false, screen: [0, 0, 1, 1], foreign_modifiers: &[0x11] };
        let err = post_drive(&events, &dry, &mut held, &mut send, &mut sleep_ms, &mut layout).unwrap_err();
        assert_eq!(err, ERR_DRY_RUN);
        assert_eq!(err, "bad_command: dry-run posts nothing");
        let background = PostEnv { mode: Mode::Background, ..dry };
        let err = post_drive(&events, &background, &mut held, &mut send, &mut sleep_ms, &mut layout).unwrap_err();
        assert_eq!(err, "bad_command: background acts only through accessibility");
        let stopped = PostEnv { mode: Mode::Drive, stopped: true, screen: dry.screen, foreign_modifiers: &[] };
        assert_eq!(post_drive(&events, &stopped, &mut held, &mut send, &mut sleep_ms, &mut layout).unwrap_err(), ERR_STOPPED);
        assert_eq!(post_drive(&events, &drive_env(&[0x11]), &mut held, &mut send, &mut sleep_ms, &mut layout).unwrap_err(), ERR_MODIFIER);
        assert!(!injected);
        assert_eq!(layouts, 0);
        assert_eq!(held.names(), vec!["shift".to_string()]);
    }

    #[test]
    fn drive_queues_records_under_the_sendinput_via() {
        let screen = [0, 0, 1920, 1080];
        let events = [
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::KeyDown { key: "a".into() },
            PlannedEvent::Sleep { ms: 4 },
            PlannedEvent::KeyUp { key: "a".into() },
        ];
        let mut batches = Vec::new();
        let mut slept = Vec::new();
        let mut held = Held::default();
        let via = post_drive(
            &events,
            &PostEnv { mode: Mode::Drive, stopped: false, screen, foreign_modifiers: &[] },
            &mut held,
            &mut |_held, batch| {
                batches.push(batch.to_vec());
                Ok(())
            },
            &mut |ms| slept.push(ms),
            &mut |_| unreachable!("letters do not need a layout"),
        )
        .unwrap();
        assert_eq!(via, "sendinput");
        assert_ne!(via, "succeeded");
        assert_eq!(slept, vec![4]);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0], records(&events[..2], screen).unwrap());
        assert!(held.is_empty(), "down then up leaves nothing held");
        let mut held = Held::default();
        let err = post_drive(
            &[PlannedEvent::KeyDown { key: "b".into() }],
            &drive_env(&[]),
            &mut held,
            &mut |_, _| Err("blocked".into()),
            &mut |_| {},
            &mut |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(err, "blocked");
        assert!(held.is_empty(), "a failed queue does not keep the key");
    }

    #[test]
    fn a_modifier_we_hold_is_not_foreign_and_layout_keys_resolve() {
        let mut held = Held::default();
        held.apply(&[PlannedEvent::KeyDown { key: "shift".into() }], &mut |_| unreachable!()).unwrap();
        assert!(foreign_modifiers(&[0x10, 0xA0], &held).is_empty());
        assert_eq!(foreign_modifiers(&[0x11], &held), vec![0x11]);
        let screen = [0, 0, 1920, 1080];
        let events = [PlannedEvent::KeyDown { key: ";".into() }];
        let recs = records_resolved(&events, screen, &mut |_| Ok(0xBA)).unwrap();
        assert_eq!(recs, vec![Record::Key { vk: 0xBA, scan: 0, flags: 0 }]);
        assert!(records_resolved(&events, screen, &mut |_| Err("no".into())).is_err());
    }

    #[test]
    fn two_escapes_stop_and_user_takeover_releases_every_held_input() {
        let mut held = Held::default();
        held.apply(
            &[PlannedEvent::KeyDown { key: "shift".into() }, PlannedEvent::MouseDown { button: Button::Left }, PlannedEvent::MouseDown { button: Button::Right }],
            &mut |_| unreachable!(),
        )
        .unwrap();
        let mut arbiter = InputArbiter::new();
        let esc = |t| UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
        assert!(observe_stop(&mut arbiter, &mut held, esc(0.0), false).is_none());
        assert!(!held.is_empty());
        let stop = observe_stop(&mut arbiter, &mut held, esc(0.4), false).unwrap();
        assert_eq!(stop.kind, StopKind::Escape);
        assert!(held.is_empty());
        assert_eq!(
            stop.released,
            vec!["button:right".to_string(), "button:left".to_string(), "shift".to_string()]
        );
        assert_eq!(
            stop.records,
            vec![
                Record::Mouse { dx: 0, dy: 0, data: 0, flags: buttons(Button::Right).1 },
                Record::Mouse { dx: 0, dy: 0, data: 0, flags: buttons(Button::Left).1 },
                Record::Key { vk: 0xA0, scan: 0, flags: KEYEVENTF_KEYUP },
            ]
        );

        let mut held = Held::default();
        held.apply(&[PlannedEvent::KeyDown { key: "a".into() }], &mut |_| unreachable!()).unwrap();
        let mut arbiter = InputArbiter::new();
        let mv = |t| UserEvent { kind: UserEventKind::MouseMove, tag: 0, t };
        assert!(observe_stop(&mut arbiter, &mut held, mv(1.0), true).is_none());
        assert!(observe_stop(&mut arbiter, &mut held, mv(1.1), true).is_none());
        let stop = observe_stop(&mut arbiter, &mut held, mv(1.2), true).unwrap();
        assert_eq!(stop.kind, StopKind::Takeover);
        assert!(held.is_empty());
        assert_eq!(stop.records, vec![Record::Key { vk: 0x41, scan: 0, flags: KEYEVENTF_KEYUP }]);
        let typed = UserEvent { kind: UserEventKind::KeyDown { escape: false }, tag: 0, t: 2.0 };
        let mut held = Held::default();
        held.apply(&[PlannedEvent::KeyDown { key: "control".into() }], &mut |_| unreachable!()).unwrap();
        let stop = observe_stop(&mut arbiter, &mut held, typed, true).unwrap();
        assert_eq!(stop.kind, StopKind::Takeover);
        assert!(held.is_empty());
    }

    #[test]
    fn hook_parsers_ignore_tagged_input_and_releases() {
        assert_eq!(hook_key(HOOK_WM_KEYDOWN, VK_ESCAPE, 0), Some(UserEventKind::KeyDown { escape: true }));
        assert_eq!(hook_key(HOOK_WM_SYSKEYDOWN, 0x41, 0), Some(UserEventKind::KeyDown { escape: false }));
        assert_eq!(hook_key(HOOK_WM_KEYDOWN, VK_ESCAPE, EVENT_TAG as usize), None);
        assert_eq!(hook_key(0x0101, VK_ESCAPE, 0), None);
        assert_eq!(hook_mouse(HOOK_WM_LBUTTONDOWN, 0), Some(UserEventKind::MouseDown));
        assert_eq!(hook_mouse(HOOK_WM_MOUSEWHEEL, 0), Some(UserEventKind::Scroll));
        assert_eq!(hook_mouse(HOOK_WM_MOUSEHWHEEL, 0), Some(UserEventKind::Scroll));
        assert_eq!(hook_mouse(HOOK_WM_MOUSEMOVE, EVENT_TAG as usize), None);
        assert_eq!(hook_mouse(0x0202, 0), None);
    }

    #[test]
    fn the_backend_refuses_dry_run_and_background_without_sending() {
        #[cfg(windows)]
        win::reset_sends();
        let mut input = DriveInput::new();
        let events = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }, PlannedEvent::KeyDown { key: "a".into() }];
        assert_eq!(input.name(), "sendinput");
        assert_eq!(Input::post(&mut input, &events, Mode::DryRun, None).unwrap_err(), "bad_command: dry-run posts nothing");
        assert_eq!(
            Input::post(&mut input, &events, Mode::Background, None).unwrap_err(),
            "bad_command: background acts only through accessibility"
        );
        assert!(!input.stopped());
        assert!(input.take_stops().is_empty());
        #[cfg(windows)]
        assert_eq!(win::send_calls(), 0, "dry-run and background must not call SendInput");
    }

    #[cfg(windows)]
    #[test]
    fn hook_messages_match_the_win32_headers() {
        use windows::Win32::UI::WindowsAndMessaging::{
            WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
            WM_XBUTTONDOWN,
        };
        assert_eq!(HOOK_WM_KEYDOWN, WM_KEYDOWN);
        assert_eq!(HOOK_WM_SYSKEYDOWN, WM_SYSKEYDOWN);
        assert_eq!(HOOK_WM_MOUSEMOVE, WM_MOUSEMOVE);
        assert_eq!(HOOK_WM_LBUTTONDOWN, WM_LBUTTONDOWN);
        assert_eq!(HOOK_WM_RBUTTONDOWN, WM_RBUTTONDOWN);
        assert_eq!(HOOK_WM_MBUTTONDOWN, WM_MBUTTONDOWN);
        assert_eq!(HOOK_WM_MOUSEWHEEL, WM_MOUSEWHEEL);
        assert_eq!(HOOK_WM_XBUTTONDOWN, WM_XBUTTONDOWN);
        assert_eq!(HOOK_WM_MOUSEHWHEEL, WM_MOUSEHWHEEL);
    }

    #[test]
    fn drive_input_with_no_hooks_reports_no_held_keys() {
        let mut input = DriveInput::new();
        assert!(Input::held_keys(&input).is_empty());
        let down = [
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::MouseDown { button: Button::Left },
        ];
        assert!(Input::post(&mut input, &down, Mode::DryRun, None).is_err());
        assert!(Input::post(&mut input, &down, Mode::Background, None).is_err());
        assert!(Input::held_keys(&input).is_empty());
        assert!(lock(&input.hook).is_none());
        assert!(hooked().is_none(), "reading held keys must not install hooks");

        input.stage_held(&down);
        assert_eq!(Input::held_keys(&input), vec!["shift".to_string()]);
        assert!(lock(&input.hook).is_none(), "staging a key must not start the hook thread");
        assert!(hooked().is_none(), "staging a key must not install global hooks");
    }
}
