//! The X11 window list and capture.
//!
//! Reads the EWMH client list and, for each window, `_NET_WM_PID`, the root
//! coordinates, the size, the map state, ICCCM `WM_STATE` and
//! `_NET_WM_STATE_HIDDEN`. [`crate::x11_windows::window_table`] then pins the
//! pid with `/proc`. `WM_HINTS` is not the current state (it is the state the
//! window wants when it leaves Withdrawn), so it is not read.
//!
//! A point here is an X pixel, and the one display is the default screen's
//! root window, id 1, which is the id the session uses for full screen.
//! Full screen is `GetImage` of that root. Private mode is `GetImage` of each
//! of the bound process's windows, composited by [`crate::capture`]. Drive-mode
//! input is [`crate::xtest`]: XTest posts the pointer and the keys, and the
//! Esc / takeover hooks stop that input. Background actions go through AT-SPI
//! ([`crate::atspi`]) and do not move the pointer.
//!
//! The property bytes are decoded by [`crate::x11_windows::property_words`].
//! x11rb asks the server for this machine's byte order and leaves a property
//! value in that order, which is also what `GetPropertyReply::value32` reads.

use std::cell::RefCell;

use freefall_client_core::backend::{Backends, Capture, FoundApp, Frame};
use freefall_client_core::privacy::{plan_capture, CapturePlan, CaptureScope, ProcessProbe, TargetBinding};
use freefall_client_core::protocol::DisplayInfo;
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, GetPropertyReply, ImageFormat, ImageOrder, MapState, Setup};
use x11rb::protocol::ErrorKind;
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::X11Error;

use crate::capture::{self, Picture, PixmapLayout, RootImage, WindowShot};
use crate::proc::{process_name, ProcProbe};
use crate::x11_windows::{
    choose_client_list, clients_to_raw, hidden_from_words, iconic_from_words, pid_from_words, property_words, resolve,
    window_table, ByteOrder, ClientWindow,
};

/// The session's full-screen scope starts at display 1.
pub const DISPLAY_ID: u32 = 1;

const CLIENT_LIST_LONGS: u32 = 100_000;
const STATE_LONGS: u32 = 64;
const PID_LONGS: u32 = 4;

struct Atoms {
    stacking: u32,
    list: u32,
    pid: u32,
    wm_state: u32,
    net_wm_state: u32,
    hidden: u32,
}

fn xerr(err: impl std::fmt::Display) -> String {
    format!("x11: {err}")
}

fn host_order() -> ByteOrder {
    if cfg!(target_endian = "little") { ByteOrder::Little } else { ByteOrder::Big }
}

/// Format-32 words, or empty when the property is missing or not 32-bit.
fn words_of(reply: &GetPropertyReply) -> Vec<u32> {
    if reply.type_ == 0 || reply.format == 0 {
        return Vec::new();
    }
    property_words(&reply.value, reply.format, host_order()).unwrap_or_default()
}

fn gone(err: &X11Error) -> bool {
    matches!(err.error_kind, ErrorKind::Window | ErrorKind::Drawable)
}

/// `Ok(None)` when this window is gone (`BadWindow` / `BadDrawable`).
fn reply_or_gone<T>(result: Result<T, ReplyError>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ReplyError::X11Error(err)) if gone(&err) => Ok(None),
        Err(err) => Err(xerr(err)),
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<u32, String> {
    Ok(conn.intern_atom(true, name).map_err(xerr)?.reply().map_err(xerr)?.atom)
}

enum Prop {
    /// `BadWindow` or `BadDrawable`: this window is gone.
    Gone,
    /// The atom or the property is not there.
    Missing,
    Words(Vec<u32>),
}

fn read_prop(conn: &RustConnection, window: u32, property: u32, longs: u32) -> Result<Prop, String> {
    if property == 0 {
        return Ok(Prop::Missing);
    }
    let cookie = conn.get_property(false, window, property, AtomEnum::ANY, 0, longs).map_err(xerr)?;
    let Some(reply) = reply_or_gone(cookie.reply())? else {
        return Ok(Prop::Gone);
    };
    // A format other than 32 is not a window id or a pid. Treat it as absent
    // so a bad stacking property falls through to `_NET_CLIENT_LIST`.
    if reply.type_ == 0 || reply.format != 32 {
        return Ok(Prop::Missing);
    }
    Ok(Prop::Words(words_of(&reply)))
}

fn words_or_skip(prop: Prop) -> Result<Option<Vec<u32>>, String> {
    match prop {
        Prop::Gone => Ok(None),
        Prop::Missing => Ok(Some(Vec::new())),
        Prop::Words(words) => Ok(Some(words)),
    }
}

fn map_byte(state: MapState) -> u8 {
    // MapState is the X11 value itself (0 unmapped, 1 unviewable, 2 viewable).
    // Anything else is not viewable, so it stays off screen.
    u8::from(state)
}

fn screen_root(conn: &RustConnection, screen: usize) -> Result<(u32, [f64; 4]), String> {
    let screen = conn.setup().roots.get(screen).ok_or("x11: no screen")?;
    let bounds = [0.0, 0.0, f64::from(screen.width_in_pixels), f64::from(screen.height_in_pixels)];
    Ok((screen.root, bounds))
}

fn list_ids(prop: Prop) -> Result<Option<Vec<u32>>, String> {
    match prop {
        Prop::Gone => Err("x11: the root window disappeared".into()),
        Prop::Missing => Ok(None),
        Prop::Words(words) => Ok(Some(words)),
    }
}

fn client_ids(conn: &RustConnection, root: u32, atoms: &Atoms) -> Result<Vec<u32>, String> {
    // Stacking is preferred. `_NET_CLIENT_LIST` is the fallback only when
    // the stacking property is absent. An empty stacking property means
    // there are no windows, so it does not fall through.
    let stacking = list_ids(read_prop(conn, root, atoms.stacking, CLIENT_LIST_LONGS)?)?;
    let mapping = if stacking.is_some() {
        None
    } else {
        list_ids(read_prop(conn, root, atoms.list, CLIENT_LIST_LONGS)?)?
    };
    match choose_client_list(stacking.as_deref(), mapping.as_deref()) {
        Some(ids) => Ok(ids),
        None if atoms.stacking == 0 && atoms.list == 0 => Err("x11: no EWMH window list (_NET_CLIENT_LIST)".into()),
        None => Ok(Vec::new()),
    }
}

fn one_client(conn: &RustConnection, root: u32, window: u32, atoms: &Atoms) -> Result<Option<ClientWindow>, String> {
    let cookie = conn.get_window_attributes(window).map_err(xerr)?;
    let Some(attrs) = reply_or_gone(cookie.reply())? else {
        return Ok(None);
    };
    let cookie = conn.get_geometry(window).map_err(xerr)?;
    let Some(geo) = reply_or_gone(cookie.reply())? else {
        return Ok(None);
    };
    // (0, 0) of the client window, in the root. That is the global origin
    // even when a frame window has reparented it.
    let cookie = conn.translate_coordinates(window, root, 0, 0).map_err(xerr)?;
    let Some(pos) = reply_or_gone(cookie.reply())? else {
        return Ok(None);
    };
    let Some(pid_words) = words_or_skip(read_prop(conn, window, atoms.pid, PID_LONGS)?)? else {
        return Ok(None);
    };
    let Some(state_words) = words_or_skip(read_prop(conn, window, atoms.wm_state, STATE_LONGS)?)? else {
        return Ok(None);
    };
    let Some(net_words) = words_or_skip(read_prop(conn, window, atoms.net_wm_state, STATE_LONGS)?)? else {
        return Ok(None);
    };
    Ok(Some(ClientWindow {
        pid: pid_from_words(&pid_words),
        root_x: i32::from(pos.dst_x),
        root_y: i32::from(pos.dst_y),
        width: u32::from(geo.width),
        height: u32::from(geo.height),
        map_state: map_byte(attrs.map_state),
        iconic: iconic_from_words(&state_words),
        hidden: hidden_from_words(&net_words, atoms.hidden),
    }))
}

/// `(window id, client)` in the same order [`read_clients`] returns. The id is
/// what capture reads; the list itself still drops it.
fn read_named(conn: &RustConnection, screen: usize) -> Result<Vec<(u32, ClientWindow)>, String> {
    let (root, _) = screen_root(conn, screen)?;
    let atoms = Atoms {
        stacking: intern(conn, b"_NET_CLIENT_LIST_STACKING")?,
        list: intern(conn, b"_NET_CLIENT_LIST")?,
        pid: intern(conn, b"_NET_WM_PID")?,
        wm_state: intern(conn, b"WM_STATE")?,
        net_wm_state: intern(conn, b"_NET_WM_STATE")?,
        hidden: intern(conn, b"_NET_WM_STATE_HIDDEN")?,
    };
    let mut clients = Vec::new();
    for window in client_ids(conn, root, &atoms)? {
        if let Some(client) = one_client(conn, root, window, &atoms)? {
            clients.push((window, client));
        }
    }
    Ok(clients)
}

fn read_clients(conn: &RustConnection, screen: usize) -> Result<Vec<ClientWindow>, String> {
    Ok(read_named(conn, screen)?.into_iter().map(|(_, client)| client).collect())
}

fn read_windows(conn: &RustConnection, screen: usize) -> Result<Vec<freefall_client_core::privacy::WindowInfo>, String> {
    let clients = read_clients(conn, screen)?;
    Ok(window_table(&clients_to_raw(&clients), &|pid| ProcProbe.start_time(pid)))
}

fn alive(target: TargetBinding) -> bool {
    ProcProbe.start_time(target.pid) == Some(target.start_time)
}

fn image_box(rect: capture::Rect) -> Result<(i16, i16, u16, u16), String> {
    let [x, y, w, h] = rect;
    let x = i16::try_from(x).map_err(|_| "capture: the area is off the root window".to_string())?;
    let y = i16::try_from(y).map_err(|_| "capture: the area is off the root window".to_string())?;
    let w = u16::try_from(w).map_err(|_| "capture: the area is too large".to_string())?;
    let h = u16::try_from(h).map_err(|_| "capture: the area is too large".to_string())?;
    if w == 0 || h == 0 {
        return Err("capture: nothing to capture in that area".into());
    }
    Ok((x, y, w, h))
}

fn pixmap_layout(setup: &Setup, screen: usize, depth: u8, visual: u32) -> Result<PixmapLayout, String> {
    let format = setup
        .pixmap_formats
        .iter()
        .find(|fmt| fmt.depth == depth)
        .ok_or("capture: no pixmap format for this depth")?;
    let screen = setup.roots.get(screen).ok_or("x11: no screen")?;
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|depth| depth.visuals.iter())
        .find(|item| item.visual_id == visual)
        .ok_or("capture: the image visual is not on this screen")?;
    if visual.red_mask == 0 || visual.green_mask == 0 || visual.blue_mask == 0 {
        return Err("capture: the visual is not true color".into());
    }
    Ok(PixmapLayout {
        bits_per_pixel: format.bits_per_pixel,
        scanline_pad: format.scanline_pad,
        red_mask: visual.red_mask,
        green_mask: visual.green_mask,
        blue_mask: visual.blue_mask,
        little_endian: setup.image_byte_order == ImageOrder::LSB_FIRST,
    })
}

fn zpixmap(conn: &RustConnection, screen: usize, drawable: u32, x: i16, y: i16, width: u16, height: u16) -> Result<Picture, String> {
    let reply = conn
        .get_image(ImageFormat::Z_PIXMAP, drawable, x, y, width, height, u32::MAX)
        .map_err(xerr)?
        .reply()
        .map_err(|err| match err {
            ReplyError::X11Error(err) if gone(&err) => "capture: the window disappeared".to_string(),
            other => xerr(other),
        })?;
    let layout = pixmap_layout(conn.setup(), screen, reply.depth, reply.visual)?;
    capture::decode_zpixmap(&reply.data, u32::from(width), u32::from(height), layout)
}

/// Top-level windows on the default X screen. This connects, so it is the
/// call a Linux host runs; tests feed [`crate::x11_windows::clients_to_raw`]
/// instead.
pub fn list_windows() -> Result<Vec<freefall_client_core::privacy::WindowInfo>, String> {
    let (conn, screen) = RustConnection::connect(None).map_err(xerr)?;
    read_windows(&conn, screen)
}

/// `freefall-linux windows`: the list, on this terminal only.
pub fn print_windows() -> i32 {
    if !cfg!(target_os = "linux") {
        eprintln!("the X11 window list only runs on Linux");
        return 2;
    }
    let server = crate::display::detect(&|key| std::env::var(key).ok());
    if server != crate::display::DisplayServer::X11 {
        if let Some(why) = crate::not_built(server) {
            eprintln!("{why}");
            return 2;
        }
        return crate::wayland::print_windows();
    }
    let windows = match list_windows() {
        Ok(windows) => windows,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    println!("{:>7}  {:>16}  {:<24}  {:<6}  rect (x y w h, X pixels)", "pid", "start (ticks)", "exe", "shown");
    for window in windows {
        let owner = window.owner;
        let exe = process_name(owner.pid).unwrap_or_default();
        let [x, y, width, height] = window.rect;
        let shown = if window.on_screen { "yes" } else { "no" };
        println!("{:>7}  {:>16}  {exe:<24}  {shown:<6}  {x} {y} {width} {height}", owner.pid, owner.start_time);
    }
    0
}

pub struct X11Capture {
    conn: RefCell<RustConnection>,
    screen: usize,
    bounds: [f64; 4],
    /// Canvas pixels, so the dirty rectangle is the pixels that differ.
    pixels: capture::PixelDiff,
}

impl X11Capture {
    fn connect() -> Result<Self, String> {
        let (conn, screen) = RustConnection::connect(None).map_err(xerr)?;
        let (_, bounds) = screen_root(&conn, screen)?;
        Ok(X11Capture { conn: RefCell::new(conn), screen, bounds, pixels: capture::PixelDiff::default() })
    }

    /// `GetImage` of the root, covering `region`.
    fn root_image(&self, region: capture::Rect) -> Result<RootImage, String> {
        let (x, y, w, h) = image_box(region)?;
        let conn = self.conn.borrow();
        let (root, _) = screen_root(&conn, self.screen)?;
        let picture = zpixmap(&conn, self.screen, root, x, y, w, h)?;
        Ok(RootImage { origin_x: i32::from(x), origin_y: i32::from(y), picture })
    }

    /// The bound process's windows, each read from that window. A window with
    /// no pid is omitted here, the same way the list omits it. [`crate::capture`]
    /// also drops a shot whose owner is missing.
    fn target_shots(&self, target: TargetBinding, keep: &[[f64; 4]]) -> Result<Vec<WindowShot>, String> {
        let conn = self.conn.borrow();
        let named = read_named(&conn, self.screen)?;
        let clients: Vec<ClientWindow> = named.iter().map(|(_, client)| client.clone()).collect();
        let infos = window_table(&clients_to_raw(&clients), &|pid| ProcProbe.start_time(pid));
        let scope = CaptureScope::Private { display: DISPLAY_ID, binding: target, name: String::new() };
        let fresh = plan_capture(&scope, self.bounds, &infos)
            .map_err(|_| "capture: the target's windows delivered no frame".to_string())?;
        if fresh.keep.as_deref() != Some(keep) {
            return Err("capture: the windows changed since this frame was planned".into());
        }
        let mut shots = Vec::new();
        let mut failed = None;
        let mut got_pixels = false;
        for (id, client) in &named {
            let Some(raw) = clients_to_raw(std::slice::from_ref(client)).into_iter().next() else {
                continue;
            };
            let owner = ProcProbe.start_time(raw.pid).map(|start_time| TargetBinding { pid: raw.pid, start_time });
            let pixels = if owner == Some(target) && raw.on_screen {
                let width = u16::try_from(client.width).map_err(|_| "capture: the window is too large".to_string())?;
                let height = u16::try_from(client.height).map_err(|_| "capture: the window is too large".to_string())?;
                match zpixmap(&conn, self.screen, *id, 0, 0, width, height) {
                    Ok(picture) => {
                        got_pixels = true;
                        picture
                    }
                    Err(err) => {
                        failed = Some(err);
                        Picture::empty()
                    }
                }
            } else {
                Picture::empty()
            };
            shots.push(WindowShot { owner, on_screen: raw.on_screen, rect: raw.rect, pixels });
        }
        if !got_pixels {
            return Err(failed.unwrap_or_else(|| "capture: the target's windows delivered no frame".into()));
        }
        Ok(shots)
    }
}

impl Capture for X11Capture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let [x, y, width, height] = self.bounds;
        vec![DisplayInfo { id: DISPLAY_ID, width_pt: width, height_pt: height, scale: 1.0, origin: [x, y] }]
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == DISPLAY_ID).then_some(self.bounds)
    }

    fn windows(&self) -> Vec<freefall_client_core::privacy::WindowInfo> {
        let conn = self.conn.borrow();
        // The trait has no error. A failed query lists nothing, the same way
        // a failed window enumeration does; `list_windows` reports the error.
        read_windows(&conn, self.screen).unwrap_or_default()
    }

    fn find_app(&self, name: &str) -> Option<FoundApp> {
        let (binding, exe) = resolve(&self.windows(), name, &process_name)?;
        Some(FoundApp { binding, display: DISPLAY_ID, name: if exe.is_empty() { name.to_string() } else { exe } })
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        if display != DISPLAY_ID {
            return Err("capture: unknown display".into());
        }
        let (root, windows) = if let Some(keep) = plan.keep.as_deref() {
            let target = plan.target.ok_or("capture: private mode has no target")?;
            if !alive(target) {
                return Err("capture: the target exited".into());
            }
            let windows = self.target_shots(target, keep)?;
            if !alive(target) {
                return Err("capture: the target exited".into());
            }
            (RootImage::empty(), windows)
        } else {
            let region = capture::to_px(plan.region).ok_or("capture: nothing to capture in that area")?;
            (self.root_image(region)?, Vec::new())
        };
        capture::capture_frame(&root, &windows, plan, &mut self.pixels)
    }

    fn last_changed_rect(&self) -> Option<Vec<i64>> {
        self.pixels.last_changed_rect()
    }

    fn commit_frame(&mut self) {
        self.pixels.commit();
    }
}

/// Window list, root and per-window capture, AT-SPI background actions,
/// XTest drive input, process identity, and the desktop launcher
/// ([`crate::open`]). Opening an app does not move the pointer.
pub fn backends() -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(X11Capture::connect()?),
        ax: crate::atspi_bus::live(),
        input: Box::new(crate::xtest::XTestInput::new()),
        probe: Box::new(ProcProbe),
        apps: Box::new(crate::open::LinuxApps::live()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x11_windows::{MAP_UNMAPPED, MAP_UNVIEWABLE, MAP_VIEWABLE};

    #[test]
    fn property_words_match_the_x11_value_decoder() {
        let word = 0x0102_0304u32;
        let reply = GetPropertyReply {
            format: 32,
            sequence: 0,
            length: 0,
            type_: 1,
            bytes_after: 0,
            value_len: 1,
            value: word.to_ne_bytes().to_vec(),
        };
        let from_x11rb: Vec<u32> = reply.value32().unwrap().collect();
        assert_eq!(from_x11rb, vec![word]);
        assert_eq!(words_of(&reply), from_x11rb);
        let missing = GetPropertyReply {
            format: 0,
            sequence: 0,
            length: 0,
            type_: 0,
            bytes_after: 0,
            value_len: 0,
            value: Vec::new(),
        };
        assert!(words_of(&missing).is_empty());
    }

    #[test]
    fn map_states_are_the_x11_values() {
        assert_eq!(map_byte(MapState::UNMAPPED), MAP_UNMAPPED);
        assert_eq!(map_byte(MapState::UNVIEWABLE), MAP_UNVIEWABLE);
        assert_eq!(map_byte(MapState::VIEWABLE), MAP_VIEWABLE);
    }
}
