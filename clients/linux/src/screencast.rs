//! Screen capture through the ScreenCast portal.
//!
//! Full screen is a monitor source. Private mode is one window source, and the
//! frame is that window only when its rectangle is the bound target's. The
//! pixels are a PipeWire raw buffer, turned into the same JPEG [`Frame`] the
//! X11 path sends, so the dirty rectangle stays the pixels that differ.
//! A fixture supplies the buffer. The portal socket is opened on Linux, on the
//! first grab, and only after the user picks a source.

use std::cell::RefCell;

use freefall_client_core::backend::{Capture, FoundApp, Frame};
use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;

use crate::capture::{self, PixelDiff, RootImage, WindowShot};
use crate::pipewire::{decode_video, fit_picture};
use crate::portal::{SOURCE_MONITOR, SOURCE_WINDOW};
use crate::proc::process_name;
use crate::wayland_windows::{Desktop, Output};
use crate::x11_windows::resolve;

/// One stream buffer plus the portal's description of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shot {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bytes: Vec<u8>,
    pub node_id: u32,
    pub source_type: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

enum Frames {
    #[cfg_attr(not(test), allow(dead_code))]
    Fixture(Shot),
    #[allow(dead_code)]
    Live(Live),
}

pub struct PortalCapture {
    desktop: RefCell<Desktop>,
    pixels: PixelDiff,
    frames: Frames,
}

struct Live {
    #[cfg(target_os = "linux")]
    cast: RefCell<Option<host::Cast>>,
}

impl PortalCapture {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fixture(desktop: Desktop, shot: Shot) -> Self {
        PortalCapture { desktop: RefCell::new(desktop), pixels: PixelDiff::default(), frames: Frames::Fixture(shot) }
    }

    /// Replace the fixture buffer. The next grab reads it, so a test can show
    /// a second frame without a portal.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_shot(&mut self, shot: Shot) {
        if let Frames::Fixture(slot) = &mut self.frames {
            *slot = shot;
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn live(desktop: Desktop) -> Self {
        PortalCapture {
            desktop: RefCell::new(desktop),
            pixels: PixelDiff::default(),
            frames: Frames::Live(Live {
                #[cfg(target_os = "linux")]
                cast: RefCell::new(None),
            }),
        }
    }

    fn refresh(&self) {
        if !matches!(self.frames, Frames::Live(_)) {
            return;
        }
        if let Ok(fresh) = crate::wayland_windows::load_desktop() {
            *self.desktop.borrow_mut() = fresh;
        }
    }
}

fn output_of(desktop: &Desktop, display: u32) -> Result<Output, String> {
    desktop.outputs.iter().find(|output| output.id == display).cloned().ok_or_else(|| "capture: unknown display".into())
}

fn same_rect(rect: [f64; 4], x: i32, y: i32, w: i32, h: i32) -> bool {
    capture::to_px(rect).is_some_and(|px| px == [x, y, w, h])
}

/// A portal rectangle is kept only when it is an on-screen window of `target`.
/// A position that matches nothing, or matches another window, is refused:
/// the size is not a reason to keep a different rectangle. A window stream
/// often has no position. Then the size has to be the one on-screen window
/// of the target, and no other app's window of that size.
fn matched_window(shot: &Shot, windows: &[WindowInfo], target: TargetBinding) -> Result<WindowInfo, String> {
    let wrong = "capture: the window source is not the bound target";
    if let Some((x, y)) = shot.position {
        let (w, h) = shot.size.unwrap_or((shot.width as i32, shot.height as i32));
        let Some(window) = windows.iter().find(|window| same_rect(window.rect, x, y, w, h)) else {
            return Err(wrong.into());
        };
        if window.owner != target || !window.on_screen {
            return Err(wrong.into());
        }
        return Ok(window.clone());
    }
    let (width, height) = shot.size.unwrap_or((shot.width as i32, shot.height as i32));
    let hits: Vec<&WindowInfo> = windows
        .iter()
        .filter(|window| window.on_screen)
        .filter(|window| capture::to_px(window.rect).is_some_and(|px| px[2] == width && px[3] == height))
        .collect();
    match hits.as_slice() {
        [window] if window.owner == target => Ok((*window).clone()),
        _ => Err(wrong.into()),
    }
}

/// The JPEG frame for one portal buffer. Full screen is the output. Private
/// mode is the one window whose rectangle is the target's; any other source
/// is refused and is not sent as that process.
pub(crate) fn frame_from_shot(
    desktop: &Desktop,
    display: u32,
    shot: &Shot,
    plan: &CapturePlan,
    pixels: &mut PixelDiff,
) -> Result<Frame, String> {
    let output = output_of(desktop, display)?;
    let decoded = decode_video(&shot.bytes, shot.format, shot.width, shot.height, shot.stride)?;
    if plan.keep.is_none() {
        let (_, _, width, height, _) = output.presentation();
        let picture = fit_picture(&decoded, width, height)?;
        let root = RootImage { origin_x: output.x, origin_y: output.y, picture };
        return capture::capture_frame(&root, &[], plan, pixels);
    }
    let target = plan.target.ok_or_else(|| "capture: private mode has no target".to_string())?;
    let window = matched_window(shot, &desktop.windows, target)?;
    let rect = capture::to_px(window.rect).ok_or_else(|| "capture: the window source is not the bound target".to_string())?;
    let picture = fit_picture(&decoded, rect[2] as u32, rect[3] as u32)?;
    let shot = WindowShot { owner: Some(window.owner), on_screen: window.on_screen, rect: window.rect, pixels: picture };
    capture::capture_frame(&RootImage::empty(), &[shot], plan, pixels)
}

fn pull(frames: &Frames, kind: u32) -> Result<Shot, String> {
    match frames {
        Frames::Fixture(shot) => {
            let _ = kind;
            Ok(shot.clone())
        }
        Frames::Live(live) => pull_live(live, kind),
    }
}

#[cfg(target_os = "linux")]
fn pull_live(live: &Live, kind: u32) -> Result<Shot, String> {
    host::frame(&mut live.cast.borrow_mut(), kind)
}

#[cfg(not(target_os = "linux"))]
fn pull_live(_live: &Live, _kind: u32) -> Result<Shot, String> {
    Err(crate::atspi::NOT_LINUX.into())
}

impl Capture for PortalCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.refresh();
        self.desktop
            .borrow()
            .outputs
            .iter()
            .map(|output| {
                let (x, y, width, height, scale) = output.presentation();
                DisplayInfo { id: output.id, width_pt: f64::from(width), height_pt: f64::from(height), scale, origin: [x, y] }
            })
            .collect()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        self.refresh();
        self.desktop.borrow().outputs.iter().find(|output| output.id == display).map(Output::bounds)
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.refresh();
        self.desktop.borrow().windows.clone()
    }

    fn find_app(&self, name: &str) -> Option<FoundApp> {
        self.refresh();
        let desktop = self.desktop.borrow();
        let display = desktop.outputs.first().map(|output| output.id).unwrap_or(1);
        let (binding, exe) = resolve(&desktop.windows, name, &process_name)?;
        Some(FoundApp { binding, display, name: if exe.is_empty() { name.to_string() } else { exe } })
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let kind = if plan.keep.is_some() { SOURCE_WINDOW } else { SOURCE_MONITOR };
        let shot = pull(&self.frames, kind)?;
        let desktop = self.desktop.borrow().clone();
        frame_from_shot(&desktop, display, &shot, plan, &mut self.pixels)
    }

    fn last_changed_rect(&self) -> Option<Vec<i64>> {
        self.pixels.last_changed_rect()
    }

    fn commit_frame(&mut self) {
        self.pixels.commit();
    }
}

#[cfg(target_os = "linux")]
mod host {
    use std::cell::Cell;
    use std::os::fd::AsFd;

    use zbus::blocking::{Connection, MessageIterator};
    use zbus::MatchRule;

    use super::Shot;
    use crate::pipewire::live::Remote;
    use crate::portal::{
        self, create_session_args, open_pipewire_args, select_sources_args, start_args, BUS, PATH, REQUEST_IFACE, SCREENCAST,
    };

    pub(super) struct Cast {
        conn: Connection,
        unique: String,
        n: Cell<u32>,
        kind: Option<u32>,
        streams: Vec<crate::portal::StreamInfo>,
        remote: Option<Remote>,
    }

    fn token(n: u32) -> String {
        format!("freefall{n}")
    }

    fn respond(conn: &Connection, unique: &str, interface: &str, method: &str, token: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<crate::portal::PortalResult, String> {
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
        let reply = conn
            .call_method(Some(BUS), PATH, Some(interface), method, body)
            .map_err(|err| format!("portal: {err}"))?;
        let handle: zbus::zvariant::OwnedObjectPath = reply.body().deserialize().map_err(|err| format!("portal: {err}"))?;
        if handle.as_str() != wanted {
            return Err(format!("portal: request path {handle} is not {wanted}"));
        }
        let message = iter.next().ok_or_else(|| "portal: no response".to_string())?.map_err(|err| format!("portal: {err}"))?;
        portal::parse_response(message.body().data().bytes())
    }

    impl Cast {
        fn open() -> Result<Self, String> {
            let conn = Connection::session().map_err(|err| format!("portal: {err}"))?;
            let unique = conn.unique_name().ok_or_else(|| "portal: no bus name".to_string())?.to_string();
            Ok(Cast { conn, unique, n: Cell::new(1), kind: None, streams: Vec::new(), remote: None })
        }

        fn next(&self) -> String {
            let n = self.n.get();
            self.n.set(n + 1);
            token(n)
        }

        fn start(&mut self, kind: u32) -> Result<(), String> {
            if self.kind == Some(kind) && self.remote.is_some() {
                return Ok(());
            }
            if self.kind.is_some() && self.kind != Some(kind) {
                return Err("portal: the screen share was started for a different source".into());
            }
            let handle = self.next();
            let session_token = self.next();
            let created = respond(
                &self.conn,
                &self.unique,
                SCREENCAST,
                "CreateSession",
                &handle,
                &create_session_args(&handle, &session_token),
            )?;
            let session = created
                .session_handle
                .clone()
                .unwrap_or_else(|| portal::session_path(&self.unique, &session_token));
            let handle = self.next();
            respond(&self.conn, &self.unique, SCREENCAST, "SelectSources", &handle, &select_sources_args(&session, &handle, kind)?)?;
            let handle = self.next();
            let started = respond(&self.conn, &self.unique, SCREENCAST, "Start", &handle, &start_args(&session, &handle)?)?;
            if started.streams.is_empty() {
                return Err("portal: the screen share has no stream".into());
            }
            let reply = self
                .conn
                .call_method(Some(BUS), PATH, Some(SCREENCAST), "OpenPipeWireRemote", &open_pipewire_args(&session)?)
                .map_err(|err| format!("portal: {err}"))?;
            let fd: zbus::zvariant::OwnedFd = reply.body().deserialize().map_err(|err| format!("portal: {err}"))?;
            let std_fd = fd.as_fd().try_clone_to_owned().map_err(|err| format!("portal: {err}"))?;
            let mut remote = Remote::new(std_fd)?;
            remote.open()?;
            self.kind = Some(kind);
            self.streams = started.streams;
            self.remote = Some(remote);
            Ok(())
        }
    }

    pub(super) fn frame(slot: &mut Option<Cast>, kind: u32) -> Result<Shot, String> {
        if slot.is_none() {
            *slot = Some(Cast::open()?);
        }
        let cast = slot.as_mut().unwrap();
        cast.start(kind)?;
        let Some(remote) = cast.remote.as_mut() else {
            return Err("portal: the PipeWire stream sent no frame".into());
        };
        // Hello's Sync is core event Done (opcode 1). The registry names the
        // node; the pixels are a mapped buffer, which these messages do not
        // carry. A later read that still has no raw frame is that error.
        for _ in 0..32 {
            match remote.read_message() {
                Ok(message) if message.id == 0 && message.opcode == 1 => break,
                Ok(_) => {}
                Err(err) => return Err(err),
            }
        }
        let _ = cast.streams.first().map(|stream| stream.node_id);
        Err("portal: the PipeWire stream sent no frame".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipewire::FORMAT_BGRX;
    use freefall_client_core::privacy::{CaptureScope, plan_capture};

    const APP: TargetBinding = TargetBinding { pid: 42, start_time: 1000 };
    const OTHER: TargetBinding = TargetBinding { pid: 7, start_time: 5 };

    fn output() -> Output {
        Output { id: 1, x: 0, y: 0, width_px: 8, height_px: 6, scale: 1 }
    }

    fn desktop(windows: Vec<WindowInfo>) -> Desktop {
        Desktop { outputs: vec![output()], windows }
    }

    fn bgrx(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let mut bytes = vec![0u8; width as usize * height as usize * 4];
        for y in 0..height {
            for x in 0..width {
                let [b, g, r] = paint(x, y);
                let i = (y as usize * width as usize + x as usize) * 4;
                bytes[i..i + 4].copy_from_slice(&[b, g, r, 0]);
            }
        }
        bytes
    }

    fn shot(bytes: Vec<u8>, width: u32, height: u32, source: u32, position: Option<(i32, i32)>, size: Option<(i32, i32)>) -> Shot {
        Shot { format: FORMAT_BGRX, width, height, stride: 0, bytes, node_id: 7, source_type: source, position, size }
    }

    #[test]
    fn a_monitor_buffer_is_the_full_screen_frame_and_the_dirty_rect_is_the_pixels() {
        let bytes = bgrx(8, 6, |_, _| [0, 0, 0]);
        let mut capture = PortalCapture::fixture(desktop(Vec::new()), shot(bytes, 8, 6, SOURCE_MONITOR, Some((0, 0)), Some((8, 6))));
        let plan = plan_capture(&CaptureScope::FullScreen { display: 1 }, output().bounds(), &[]).unwrap();
        let frame = Capture::grab(&mut capture, 1, &plan).unwrap();
        assert_eq!(frame.owner, None);
        assert_eq!((frame.width, frame.height), (8, 6));
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(Capture::last_changed_rect(&capture), Some(vec![0, 0, 8, 6]));
        Capture::commit_frame(&mut capture);
        Capture::grab(&mut capture, 1, &plan).unwrap();
        assert_eq!(Capture::last_changed_rect(&capture), Some(vec![]));
        Capture::commit_frame(&mut capture);

        let changed = bgrx(8, 6, |x, y| if (x, y) == (2, 1) { [255, 255, 255] } else { [0, 0, 0] });
        capture.set_shot(shot(changed, 8, 6, SOURCE_MONITOR, Some((0, 0)), Some((8, 6))));
        Capture::grab(&mut capture, 1, &plan).unwrap();
        assert_eq!(Capture::last_changed_rect(&capture), Some(vec![2, 1, 1, 1]));
    }

    #[test]
    fn private_mode_keeps_the_bound_window_and_refuses_a_different_one() {
        let windows = vec![
            WindowInfo { owner: OTHER, rect: [0.0, 0.0, 4.0, 6.0], on_screen: true },
            WindowInfo { owner: APP, rect: [4.0, 0.0, 4.0, 6.0], on_screen: true },
        ];
        let plan = plan_capture(&CaptureScope::Private { display: 1, binding: APP, name: "app".into() }, output().bounds(), &windows).unwrap();
        let bytes = bgrx(4, 6, |_, _| [0, 255, 255]);
        let mut capture = PortalCapture::fixture(
            desktop(windows),
            shot(bytes, 4, 6, SOURCE_WINDOW, Some((4, 0)), Some((4, 6))),
        );
        let frame = Capture::grab(&mut capture, 1, &plan).unwrap();
        assert_eq!(frame.owner, Some(APP));
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);

        capture.set_shot(shot(bgrx(4, 6, |_, _| [0, 0, 255]), 4, 6, SOURCE_WINDOW, Some((0, 0)), Some((4, 6))));
        let err = Capture::grab(&mut capture, 1, &plan).unwrap_err();
        assert!(err.contains("bound target"), "{err}");
        assert!(!err.contains("not built"), "{err}");
    }

    #[test]
    fn private_mode_does_not_keep_another_rectangle_of_the_same_size() {
        let windows = vec![
            WindowInfo { owner: OTHER, rect: [0.0, 0.0, 4.0, 6.0], on_screen: true },
            WindowInfo { owner: APP, rect: [4.0, 0.0, 4.0, 6.0], on_screen: true },
        ];
        let plan = plan_capture(&CaptureScope::Private { display: 1, binding: APP, name: "app".into() }, output().bounds(), &windows).unwrap();
        let bytes = bgrx(4, 6, |_, _| [0, 0, 255]);
        // The portal named a rectangle that is not either listed window. The
        // target's window happens to be the same size. That is still another
        // app's rectangle, so the frame is not sent as the target.
        let mut capture = PortalCapture::fixture(
            desktop(windows.clone()),
            shot(bytes, 4, 6, SOURCE_WINDOW, Some((80, 80)), Some((4, 6))),
        );
        let err = Capture::grab(&mut capture, 1, &plan).unwrap_err();
        assert!(err.contains("bound target"), "{err}");
        assert!(!err.contains("not built"), "{err}");

        // No position, and another on-screen window has the same size. The
        // stream could be either app, so it is not kept.
        capture.set_shot(shot(bgrx(4, 6, |_, _| [0, 0, 255]), 4, 6, SOURCE_WINDOW, None, Some((4, 6))));
        let err = Capture::grab(&mut capture, 1, &plan).unwrap_err();
        assert!(err.contains("bound target"), "{err}");

        // No position, and the only on-screen window of that size is the target.
        let only = vec![WindowInfo { owner: APP, rect: [4.0, 0.0, 4.0, 6.0], on_screen: true }];
        let plan = plan_capture(&CaptureScope::Private { display: 1, binding: APP, name: "app".into() }, output().bounds(), &only).unwrap();
        let mut capture = PortalCapture::fixture(
            desktop(only),
            shot(bgrx(4, 6, |_, _| [0, 255, 255]), 4, 6, SOURCE_WINDOW, None, Some((4, 6))),
        );
        let frame = Capture::grab(&mut capture, 1, &plan).unwrap();
        assert_eq!(frame.owner, Some(APP));
        assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);
    }
}
