//! Freefall client for Linux.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Linux backends:
//!
//! - X11: full screen from the root window; Private mode composites only the
//!   bound process's top-level windows (each window's own pixels, `_NET_WM_PID`
//!   plus the /proc start time). Drive-mode input is XTest ([`xtest`]).
//! - Wayland: the xdg-desktop-portal ScreenCast picker. Full screen is a
//!   monitor source; Private mode a window source, so the compositor sends
//!   that one window only. Drive-mode input through the RemoteDesktop portal,
//!   which asks the user first.
//! - Accessibility on both: AT-SPI over D-Bus, the target's application only
//!   ([`atspi`]). Background mode acts through AT-SPI actions (Action,
//!   EditableText, Component.GrabFocus), never the pointer.
//! - open ([`open`]): one desktop application or one XDG user directory.
//!   The application is spawned from its `Exec` line, not a shell. A folder
//!   is `xdg-open`. A Private session only brings its own app forward.
//!   Neither moves the pointer.
//!
//! The X11 window list and capture ([`x11`], [`capture`]) are built. The list
//! reads `_NET_CLIENT_LIST_STACKING` and `_NET_WM_PID`, pins each pid with the
//! /proc start time, and calls [`x11_windows::window_table`]. Full screen reads
//! the root window. Private mode composites only the bound process's windows.
//! Accessibility ([`atspi`]) reads that application's tree from the AT-SPI bus
//! and acts with Action, EditableText, and Component.GrabFocus. Drive mode
//! ([`xtest`]) posts pointer and key input with XTest. Listen-only XInput raw
//! events arm the Esc and takeover hooks; Esc twice is the kill notice the
//! session already turns into a stop. Opening an app or a folder is built for
//! an X11 session ([`open`]). Wayland capture is the ScreenCast portal
//! ([`screencast`]) and drive-mode input is the RemoteDesktop portal
//! ([`remote`]). Takeover on Wayland reads the physical devices in
//! [`evdev`] without grabbing them; the portal still only reports Escape.
//! The window list ([`wayland_windows`]) is filled when the
//! compositor sends a pid and a rectangle. With no display, [`real_backends`]
//! refuses to start.

pub mod atspi;
mod atspi_bus;
#[cfg(test)]
mod gtk_fixture;
pub mod capture;
pub mod display;
pub mod evdev;
pub mod open;
pub mod pipewire;
pub mod portal;
pub mod proc;
pub mod remote;
pub mod screencast;
pub mod wayland;
pub mod wayland_windows;
pub mod x11;
pub mod x11_windows;
pub mod xtest;

use freefall_client_core::backend::Backends;

pub const CLIENT_NAME: &str = "freefall-linux/0.1";

/// A session with no display has no backend. X11 and Wayland do.
/// `None` means the server has a backend: [`x11::backends`] or [`wayland::backends`].
pub(crate) fn not_built(server: display::DisplayServer) -> Option<&'static str> {
    match server {
        display::DisplayServer::X11 | display::DisplayServer::Wayland => None,
        display::DisplayServer::None => Some("no graphical session; run with --fake"),
    }
}

/// The Linux backends. On Linux in an X11 session this captures the root
/// window, or only the bound process's windows in Private mode, serves
/// background actions from the bound application's AT-SPI tree, and posts
/// drive-mode input through XTest. A Wayland session uses the ScreenCast and
/// RemoteDesktop portals. Anywhere else it refuses, and `--fake` is the way
/// to run.
pub fn real_backends() -> Result<Backends, String> {
    if !cfg!(target_os = "linux") {
        return Err("the Linux backends only run on Linux; run with --fake".into());
    }
    let server = display::detect(&|k| std::env::var(k).ok());
    if let Some(why) = not_built(server) {
        return Err(why.into());
    }
    match server {
        display::DisplayServer::X11 => x11::backends(),
        display::DisplayServer::Wayland => wayland::backends(),
        display::DisplayServer::None => Err("no graphical session; run with --fake".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_and_wayland_are_built_and_no_display_is_not() {
        assert_eq!(not_built(display::DisplayServer::X11), None);
        assert_eq!(not_built(display::DisplayServer::Wayland), None);
        assert_eq!(not_built(display::DisplayServer::None), Some("no graphical session; run with --fake"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn real_backends_do_not_run_off_linux() {
        let err = match real_backends() {
            Err(err) => err,
            Ok(_) => panic!("off Linux, real backends must refuse"),
        };
        assert_eq!(err, "the Linux backends only run on Linux; run with --fake");
    }
}
