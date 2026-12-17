//! Wayland outputs and the window list.
//!
//! Outputs come from `wl_output`: geometry is the origin, the current mode is
//! the pixel size, and scale turns that into points. A window needs a pid and
//! a rectangle before it can be a [`WindowInfo`]. The compositor protocol that
//! carries both is `org_kde_plasma_window` (pid, geometry, minimized). A
//! window with no pid is left out, the same rule as the X11 list, and the
//! list is front-first so capture paints the front window last. The wire
//! codec is pure. The socket is opened only on Linux.

use std::collections::HashMap;

use freefall_client_core::privacy::WindowInfo;

use crate::x11_windows::{window_table, RawWindow};

/// `wl_output.mode` flag: the mode the output is in.
const MODE_CURRENT: u32 = 1;
/// Plasma `state` flag.
const STATE_MINIMIZED: u32 = 2;

const OP_GEOMETRY: u16 = 0;
const OP_MODE: u16 = 1;
const OP_DONE: u16 = 2;
const OP_SCALE: u16 = 3;

const OP_WINDOW: u16 = 1;
const OP_STACK_IDS: u16 = 2;
const OP_STACK_UUIDS: u16 = 3;
const OP_WINDOW_UUID: u16 = 4;

const WIN_TITLE: u16 = 0;
const WIN_APP: u16 = 1;
const WIN_STATE: u16 = 2;
const WIN_UNMAPPED: u16 = 5;
const WIN_INITIAL: u16 = 6;
const WIN_GEOMETRY: u16 = 8;
const WIN_PID: u16 = 10;

/// What an object id is, once the registry has been bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Registry,
    Output,
    Management,
    Window,
    Callback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width_px: u32,
    pub height_px: u32,
    /// `wl_output.scale`. One means a pixel is a point.
    pub scale: u32,
}

impl Output {
    /// `[x, y, w, h]` in points. A scale that does not divide the pixel size
    /// stays in pixels, so the region capture plans is still a whole buffer.
    pub fn presentation(&self) -> (f64, f64, u32, u32, f64) {
        let scale = self.scale.max(1);
        if scale > 0 && self.width_px % scale == 0 && self.height_px % scale == 0 {
            (f64::from(self.x), f64::from(self.y), self.width_px / scale, self.height_px / scale, f64::from(scale))
        } else {
            (f64::from(self.x), f64::from(self.y), self.width_px, self.height_px, 1.0)
        }
    }

    pub fn bounds(&self) -> [f64; 4] {
        let (x, y, w, h, _) = self.presentation();
        [x, y, f64::from(w), f64::from(h)]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Desktop {
    pub outputs: Vec<Output>,
    pub windows: Vec<WindowInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PartialOutput {
    object: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: u32,
    current: bool,
}

#[derive(Debug, Clone)]
struct PartialWindow {
    uuid: String,
    #[allow(dead_code)]
    internal: u32,
    pid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    state: u32,
    geometry: bool,
    pid_known: bool,
    ready: bool,
    unmapped: bool,
}

/// Something the management object asked the client to bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    Window { internal: u32, uuid: String },
}

#[derive(Debug, Default)]
pub struct Compositor {
    outputs: Vec<PartialOutput>,
    windows: HashMap<u32, PartialWindow>,
    /// Arrival order, which is back-to-front until a stacking event replaces it.
    arrival: Vec<u32>,
    /// Front-first object ids from an id stacking event.
    stacked: Option<Vec<u32>>,
    /// Uuid stacking as the compositor sent it, bottom to top, `;`-separated.
    /// Kept verbatim so windows that are bound after the event still sort.
    late_uuids: String,
    seen_internal: HashMap<u32, u32>,
}

fn fail(text: &str) -> String {
    format!("wayland: {text}")
}

fn pad4(len: usize) -> usize {
    (len + 3) & !3
}

pub fn encode_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub fn encode_i32(out: &mut Vec<u8>, value: i32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub fn encode_string(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    let len = u32::try_from(bytes.len() + 1).unwrap_or(u32::MAX);
    encode_u32(out, len);
    out.extend_from_slice(bytes);
    out.push(0);
    out.resize(out.len() + pad4(bytes.len() + 1) - (bytes.len() + 1), 0);
}

pub fn encode_message(object: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
    let size = 8 + payload.len();
    let mut out = Vec::with_capacity(size);
    encode_u32(&mut out, object);
    encode_u32(&mut out, ((size as u32) << 16) | u32::from(opcode));
    out.extend_from_slice(payload);
    out
}

pub struct Incoming {
    pub object: u32,
    pub opcode: u16,
    pub payload: Vec<u8>,
}

pub fn decode_message(bytes: &[u8]) -> Result<(Incoming, usize), String> {
    if bytes.len() < 8 {
        return Err(fail("short"));
    }
    let object = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let word = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let size = (word >> 16) as usize;
    let opcode = (word & 0xffff) as u16;
    if size < 8 || size % 4 != 0 || size > 16 * 1024 * 1024 {
        return Err(fail("a message has a bad size"));
    }
    if bytes.len() < size {
        return Err(fail("short"));
    }
    Ok((Incoming { object, opcode, payload: bytes[8..size].to_vec() }, size))
}

fn take_u32(payload: &mut &[u8]) -> Result<u32, String> {
    if payload.len() < 4 {
        return Err(fail("a word is short"));
    }
    let value = u32::from_le_bytes(payload[..4].try_into().unwrap());
    *payload = &payload[4..];
    Ok(value)
}

fn take_i32(payload: &mut &[u8]) -> Result<i32, String> {
    Ok(take_u32(payload)? as i32)
}

fn take_string(payload: &mut &[u8]) -> Result<String, String> {
    let len = take_u32(payload)? as usize;
    if len == 0 {
        return Err(fail("a string is empty"));
    }
    let padded = pad4(len);
    if payload.len() < padded {
        return Err(fail("a string is short"));
    }
    if payload[len - 1] != 0 {
        return Err(fail("a string is not terminated"));
    }
    let text = String::from_utf8_lossy(&payload[..len - 1]).into_owned();
    *payload = &payload[padded..];
    Ok(text)
}

fn take_ids(payload: &mut &[u8]) -> Result<Vec<u32>, String> {
    let len = take_u32(payload)? as usize;
    if len % 4 != 0 || payload.len() < pad4(len) {
        return Err(fail("an id array is short"));
    }
    let mut ids = Vec::new();
    let mut raw = &payload[..len];
    while !raw.is_empty() {
        ids.push(take_u32(&mut raw)?);
    }
    *payload = &payload[pad4(len)..];
    Ok(ids)
}

/// A registry `global`.
pub fn parse_global(payload: &[u8]) -> Result<(u32, String, u32), String> {
    let mut rest = payload;
    let name = take_u32(&mut rest)?;
    let interface = take_string(&mut rest)?;
    let version = take_u32(&mut rest)?;
    Ok((name, interface, version))
}

impl Compositor {
    pub fn bind_output(&mut self, object: u32) {
        if self.outputs.iter().any(|output| output.object == object) {
            return;
        }
        self.outputs.push(PartialOutput { object, x: 0, y: 0, width: 0, height: 0, scale: 1, current: false });
    }

    pub fn bind_window(&mut self, object: u32, internal: u32, uuid: String) {
        if self.windows.contains_key(&object) {
            return;
        }
        self.seen_internal.insert(internal, object);
        self.arrival.push(object);
        self.windows.insert(
            object,
            PartialWindow {
                uuid,
                internal,
                pid: 0,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
                state: 0,
                geometry: false,
                pid_known: false,
                ready: false,
                unmapped: false,
            },
        );
    }

    /// One event. `Pending::Window` is a toplevel the client still has to bind
    /// with `get_window` or `get_window_by_uuid`. Unknown opcodes are ignored
    /// so a newer compositor does not fail the list.
    pub fn apply(&mut self, object: u32, kind: ObjectKind, opcode: u16, payload: &[u8]) -> Result<Option<Pending>, String> {
        match kind {
            ObjectKind::Registry if opcode == 0 => Ok(None),
            ObjectKind::Output => {
                self.output_event(object, opcode, payload)?;
                Ok(None)
            }
            ObjectKind::Management => self.management_event(opcode, payload),
            ObjectKind::Window => {
                self.window_event(object, opcode, payload)?;
                Ok(None)
            }
            ObjectKind::Callback | ObjectKind::Registry => Ok(None),
        }
    }

    fn output_mut(&mut self, object: u32) -> Result<&mut PartialOutput, String> {
        self.outputs.iter_mut().find(|output| output.object == object).ok_or_else(|| fail("an output event has no output"))
    }

    fn output_event(&mut self, object: u32, opcode: u16, payload: &[u8]) -> Result<(), String> {
        let mut rest = payload;
        match opcode {
            OP_GEOMETRY => {
                let x = take_i32(&mut rest)?;
                let y = take_i32(&mut rest)?;
                let output = self.output_mut(object)?;
                output.x = x;
                output.y = y;
            }
            OP_MODE => {
                let flags = take_u32(&mut rest)?;
                let width = take_i32(&mut rest)?;
                let height = take_i32(&mut rest)?;
                let _refresh = take_i32(&mut rest)?;
                if flags & MODE_CURRENT == 0 || width <= 0 || height <= 0 {
                    return Ok(());
                }
                let output = self.output_mut(object)?;
                output.width = width as u32;
                output.height = height as u32;
                output.current = true;
            }
            OP_SCALE => {
                let factor = take_i32(&mut rest)?;
                let output = self.output_mut(object)?;
                output.scale = if factor > 0 { factor as u32 } else { 1 };
            }
            OP_DONE => {}
            _ => {}
        }
        Ok(())
    }

    fn management_event(&mut self, opcode: u16, payload: &[u8]) -> Result<Option<Pending>, String> {
        let mut rest = payload;
        match opcode {
            OP_WINDOW => {
                let internal = take_u32(&mut rest)?;
                if self.seen_internal.contains_key(&internal) {
                    return Ok(None);
                }
                Ok(Some(Pending::Window { internal, uuid: String::new() }))
            }
            OP_WINDOW_UUID => {
                let internal = take_u32(&mut rest)?;
                let uuid = take_string(&mut rest)?;
                if self.seen_internal.contains_key(&internal) {
                    return Ok(None);
                }
                Ok(Some(Pending::Window { internal, uuid }))
            }
            OP_STACK_IDS => {
                let ids = take_ids(&mut rest)?;
                // Bottom to top on the wire. The list capture paints is front-first.
                let order: Vec<u32> = ids.into_iter().rev().filter_map(|id| self.seen_internal.get(&id).copied()).collect();
                if !order.is_empty() {
                    self.stacked = Some(order);
                }
                Ok(None)
            }
            OP_STACK_UUIDS => {
                let text = take_string(&mut rest)?;
                let mut order = Vec::new();
                for uuid in text.split(';').rev() {
                    if uuid.is_empty() {
                        continue;
                    }
                    if let Some(object) = self.windows.iter().find(|(_, window)| window.uuid == uuid).map(|(id, _)| *id) {
                        order.push(object);
                    }
                }
                // `rev` above walks the wire bottom-to-top into front-first,
                // but only for windows already bound. A stacking event that
                // arrives first is applied again from the saved uuids at finish.
                self.stacked = Some(order);
                self.late_uuids = text;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn window_event(&mut self, object: u32, opcode: u16, payload: &[u8]) -> Result<(), String> {
        let Some(window) = self.windows.get_mut(&object) else {
            return Ok(());
        };
        let mut rest = payload;
        match opcode {
            WIN_TITLE | WIN_APP => {
                let _ = take_string(&mut rest)?;
            }
            WIN_STATE => window.state = take_u32(&mut rest)?,
            WIN_UNMAPPED => window.unmapped = true,
            WIN_INITIAL => window.ready = true,
            WIN_GEOMETRY => {
                window.x = take_i32(&mut rest)?;
                window.y = take_i32(&mut rest)?;
                window.width = take_u32(&mut rest)?;
                window.height = take_u32(&mut rest)?;
                window.geometry = true;
            }
            WIN_PID => {
                window.pid = take_u32(&mut rest)?;
                window.pid_known = window.pid != 0;
            }
            _ => {}
        }
        Ok(())
    }

    /// Outputs that have a current mode, and windows that reached
    /// `initial_state` with a pid and a rectangle. `start_time` is `/proc`.
    pub fn finish(&self, start_time: &dyn Fn(u32) -> Option<u64>) -> Desktop {
        let outputs = self
            .outputs
            .iter()
            .filter(|output| output.current && output.width > 0 && output.height > 0)
            .enumerate()
            .map(|(index, output)| Output {
                id: index as u32 + 1,
                x: output.x,
                y: output.y,
                width_px: output.width,
                height_px: output.height,
                scale: output.scale.max(1),
            })
            .collect();
        let order = self.order();
        let mut raw = Vec::new();
        for object in order {
            let Some(window) = self.windows.get(&object) else { continue };
            if !window.ready || window.unmapped || !window.pid_known || !window.geometry {
                continue;
            }
            raw.push(RawWindow {
                pid: window.pid,
                on_screen: window.state & STATE_MINIMIZED == 0 && window.width > 0 && window.height > 0,
                rect: [f64::from(window.x), f64::from(window.y), f64::from(window.width), f64::from(window.height)],
            });
        }
        Desktop { outputs, windows: window_table(&raw, start_time) }
    }

    fn order(&self) -> Vec<u32> {
        if !self.late_uuids.is_empty() {
            let text = &self.late_uuids;
            let mut front = Vec::new();
            for uuid in text.split(';').filter(|uuid| !uuid.is_empty()).rev() {
                if let Some(object) = self.windows.iter().find(|(_, window)| window.uuid == uuid).map(|(id, _)| *id) {
                    front.push(object);
                }
            }
            for object in &self.arrival {
                if !front.contains(object) {
                    front.push(*object);
                }
            }
            return front;
        }
        if let Some(stacked) = &self.stacked {
            let mut front = stacked.clone();
            for object in &self.arrival {
                if !front.contains(object) {
                    front.push(*object);
                }
            }
            return front;
        }
        let mut front = self.arrival.clone();
        front.reverse();
        front
    }
}

#[cfg(target_os = "linux")]
pub fn load_desktop() -> Result<Desktop, String> {
    connect()
}

#[cfg(not(target_os = "linux"))]
pub fn load_desktop() -> Result<Desktop, String> {
    Err(crate::atspi::NOT_LINUX.into())
}

#[cfg(target_os = "linux")]
fn connect() -> Result<Desktop, String> {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let path = socket_path()?;
    let sock = UnixStream::connect(&path).map_err(|err| format!("wayland: {err}"))?;
    sock.set_read_timeout(Some(Duration::from_secs(2))).map_err(|err| format!("wayland: {err}"))?;
    // wl_display is object 1. The registry we ask for is object 2.
    let mut link = Link {
        sock,
        buf: Vec::new(),
        next_id: 3,
        objects: HashMap::new(),
        comp: Compositor::default(),
        requests: 0,
        globals: Vec::new(),
    };
    link.objects.insert(2, ObjectKind::Registry);
    link.send(&encode_message(1, 1, &{
        let mut payload = Vec::new();
        encode_u32(&mut payload, 2);
        payload
    }))?;
    pull(&mut link)?;
    let globals = take_globals(&mut link)?;
    for (name, interface, version) in globals {
        if interface == "wl_output" {
            let id = link.alloc(ObjectKind::Output);
            link.comp.bind_output(id);
            link.send(&bind_request(name, &interface, version.min(4), id))?;
        } else if interface == "org_kde_plasma_window_management" && version >= 6 {
            let id = link.alloc(ObjectKind::Management);
            link.send(&bind_request(name, &interface, version.min(16), id))?;
        }
    }
    // Bind replies, then any get_window those replies ask for.
    for _ in 0..8 {
        let sent = link.requests;
        pull(&mut link)?;
        if link.requests == sent {
            break;
        }
    }
    let desktop = link.comp.finish(&|pid| crate::proc::ProcProbe.start_time(pid));
    if desktop.outputs.is_empty() {
        return Err(fail("no output"));
    }
    Ok(desktop)
}

#[cfg(target_os = "linux")]
fn socket_path() -> Result<std::path::PathBuf, String> {
    let name = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    let name = name.trim();
    if name.is_empty() {
        return Err(fail("no display"));
    }
    let path = std::path::Path::new(name);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR").map_err(|_| fail("no XDG_RUNTIME_DIR"))?;
    Ok(std::path::Path::new(&runtime).join(name))
}

#[cfg(target_os = "linux")]
struct Link {
    sock: std::os::unix::net::UnixStream,
    buf: Vec<u8>,
    next_id: u32,
    objects: HashMap<u32, ObjectKind>,
    comp: Compositor,
    requests: u32,
    globals: Vec<(u32, String, u32)>,
}

#[cfg(target_os = "linux")]
impl Link {
    fn alloc(&mut self, kind: ObjectKind) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.objects.insert(id, kind);
        id
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write;
        self.sock.write_all(bytes).map_err(|err| format!("wayland: {err}"))?;
        self.requests += 1;
        Ok(())
    }

    fn recv(&mut self) -> Result<Incoming, String> {
        use std::io::Read;
        loop {
            match decode_message(&self.buf) {
                Ok((message, used)) => {
                    self.buf.drain(..used);
                    return Ok(message);
                }
                Err(err) if err.ends_with("short") => {}
                Err(err) => return Err(err),
            }
            let mut tmp = [0u8; 8192];
            match self.sock.read(&mut tmp) {
                Ok(0) => return Err(fail("the compositor closed the connection")),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::TimedOut || err.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(fail("the compositor did not answer"));
                }
                Err(err) => return Err(format!("wayland: {err}")),
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn bind_request(name: u32, interface: &str, version: u32, id: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    encode_u32(&mut payload, name);
    encode_string(&mut payload, interface);
    encode_u32(&mut payload, version.max(1));
    encode_u32(&mut payload, id);
    // Registry object is 2. bind is opcode 0.
    encode_message(2, 0, &payload)
}

#[cfg(target_os = "linux")]
fn pull(link: &mut Link) -> Result<(), String> {
    let callback = link.alloc(ObjectKind::Callback);
    let mut payload = Vec::new();
    encode_u32(&mut payload, callback);
    // wl_display.sync is opcode 0 on object 1. This send counts as a request,
    // which would make the quiet-round loop spin. Count it aside.
    link.sock_write(&encode_message(1, 0, &payload))?;
    loop {
        let message = link.recv()?;
        if message.object == callback && message.opcode == 0 {
            return Ok(());
        }
        dispatch(link, message)?;
    }
}

#[cfg(target_os = "linux")]
impl Link {
    fn sock_write(&mut self, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write;
        self.sock.write_all(bytes).map_err(|err| format!("wayland: {err}"))
    }
}

#[cfg(target_os = "linux")]
fn dispatch(link: &mut Link, message: Incoming) -> Result<(), String> {
    let Some(kind) = link.objects.get(&message.object).copied() else {
        return Ok(());
    };
    if kind == ObjectKind::Registry && message.opcode == 0 {
        link.globals.push(parse_global(&message.payload)?);
        return Ok(());
    }
    let pending = link.comp.apply(message.object, kind, message.opcode, &message.payload)?;
    if let Some(Pending::Window { internal, uuid }) = pending {
        let id = link.alloc(ObjectKind::Window);
        link.comp.bind_window(id, internal, uuid.clone());
        let management = link
            .objects
            .iter()
            .find(|(_, kind)| **kind == ObjectKind::Management)
            .map(|(id, _)| *id)
            .ok_or_else(|| fail("a window arrived with no management object"))?;
        let bytes = if uuid.is_empty() {
            let mut payload = Vec::new();
            encode_u32(&mut payload, id);
            encode_u32(&mut payload, internal);
            encode_message(management, 1, &payload)
        } else {
            let mut payload = Vec::new();
            encode_u32(&mut payload, id);
            encode_string(&mut payload, &uuid);
            encode_message(management, 2, &payload)
        };
        link.send(&bytes)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn take_globals(link: &mut Link) -> Result<Vec<(u32, String, u32)>, String> {
    Ok(std::mem::take(&mut link.globals))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(values: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for value in values {
            encode_u32(&mut out, *value);
        }
        out
    }

    #[test]
    fn an_output_at_scale_two_is_half_as_many_points() {
        let mut comp = Compositor::default();
        comp.bind_output(4);
        let mut geometry = Vec::new();
        encode_i32(&mut geometry, 1920);
        encode_i32(&mut geometry, 0);
        encode_i32(&mut geometry, 300);
        encode_i32(&mut geometry, 200);
        encode_i32(&mut geometry, 0);
        encode_string(&mut geometry, "a");
        encode_string(&mut geometry, "panel");
        encode_i32(&mut geometry, 0);
        comp.apply(4, ObjectKind::Output, OP_GEOMETRY, &geometry).unwrap();
        let mut mode = Vec::new();
        encode_u32(&mut mode, MODE_CURRENT);
        encode_i32(&mut mode, 1920);
        encode_i32(&mut mode, 1080);
        encode_i32(&mut mode, 60000);
        comp.apply(4, ObjectKind::Output, OP_MODE, &mode).unwrap();
        comp.apply(4, ObjectKind::Output, OP_SCALE, &words(&[2])).unwrap();
        let desktop = comp.finish(&|_| None);
        assert_eq!(desktop.outputs.len(), 1);
        assert_eq!(desktop.outputs[0].id, 1);
        assert_eq!(desktop.outputs[0].bounds(), [1920.0, 0.0, 960.0, 540.0]);
        assert_eq!(desktop.outputs[0].presentation().4, 2.0);

        let bytes = encode_message(4, OP_MODE, &mode);
        let (incoming, used) = decode_message(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!((incoming.object, incoming.opcode), (4, OP_MODE));
    }

    #[test]
    fn a_window_needs_a_pid_and_the_front_one_is_first() {
        let mut comp = Compositor::default();
        comp.bind_window(10, 1, "back".into());
        comp.bind_window(11, 2, "front".into());
        // Back window, minimized. Front window, on screen. Stacking wire is
        // bottom to top: back then front.
        comp.apply(10, ObjectKind::Window, WIN_PID, &words(&[42])).unwrap();
        comp.apply(10, ObjectKind::Window, WIN_GEOMETRY, &{
            let mut payload = Vec::new();
            encode_i32(&mut payload, 0);
            encode_i32(&mut payload, 0);
            encode_u32(&mut payload, 8);
            encode_u32(&mut payload, 4);
            payload
        })
        .unwrap();
        comp.apply(10, ObjectKind::Window, WIN_STATE, &words(&[STATE_MINIMIZED])).unwrap();
        comp.apply(10, ObjectKind::Window, WIN_INITIAL, &[]).unwrap();

        comp.apply(11, ObjectKind::Window, WIN_PID, &words(&[7])).unwrap();
        comp.apply(11, ObjectKind::Window, WIN_GEOMETRY, &{
            let mut payload = Vec::new();
            encode_i32(&mut payload, 4);
            encode_i32(&mut payload, 1);
            encode_u32(&mut payload, 3);
            encode_u32(&mut payload, 3);
            payload
        })
        .unwrap();
        comp.apply(11, ObjectKind::Window, WIN_INITIAL, &[]).unwrap();

        let mut stack = Vec::new();
        encode_string(&mut stack, "back;front");
        comp.apply(5, ObjectKind::Management, OP_STACK_UUIDS, &stack).unwrap();

        // No start time for pid 42: that window is not listed. Pid 7 is.
        let desktop = comp.finish(&|pid| (pid == 7).then_some(1000));
        assert_eq!(desktop.windows.len(), 1);
        assert_eq!(desktop.windows[0].owner.pid, 7);
        assert!(desktop.windows[0].on_screen);
        assert_eq!(desktop.windows[0].rect, [4.0, 1.0, 3.0, 3.0]);

        let both = comp.finish(&|pid| Some(u64::from(pid) + 1));
        assert_eq!(both.windows.len(), 2);
        assert_eq!(both.windows[0].owner.pid, 7, "front-first");
        assert!(!both.windows[1].on_screen, "minimized");
        assert_eq!(both.windows[1].owner.pid, 42);

        // A pid that never arrives, and a window closed before initial_state.
        let mut bare = Compositor::default();
        bare.bind_window(3, 9, String::new());
        bare.apply(3, ObjectKind::Window, WIN_GEOMETRY, &words(&[0, 0, 2, 2])).unwrap();
        bare.apply(3, ObjectKind::Window, WIN_INITIAL, &[]).unwrap();
        assert!(bare.finish(&|pid| Some(u64::from(pid))).windows.is_empty());
    }

    #[test]
    fn a_global_and_a_new_window_roundtrip() {
        let mut payload = Vec::new();
        encode_u32(&mut payload, 12);
        encode_string(&mut payload, "wl_output");
        encode_u32(&mut payload, 4);
        let (name, interface, version) = parse_global(&payload).unwrap();
        assert_eq!((name, interface.as_str(), version), (12, "wl_output", 4));
        let bytes = encode_message(2, 0, &payload);
        let (incoming, _) = decode_message(&bytes).unwrap();
        assert_eq!(incoming.opcode, 0);

        let mut event = Vec::new();
        encode_u32(&mut event, 8);
        encode_string(&mut event, "app");
        let mut comp = Compositor::default();
        let pending = comp.apply(6, ObjectKind::Management, OP_WINDOW_UUID, &event).unwrap();
        assert_eq!(pending, Some(Pending::Window { internal: 8, uuid: "app".into() }));
        comp.bind_window(20, 8, "app".into());
        assert!(comp.apply(6, ObjectKind::Management, OP_WINDOW_UUID, &event).unwrap().is_none());
    }
}
