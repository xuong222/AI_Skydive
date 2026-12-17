//! Wayland backends: ScreenCast capture, RemoteDesktop input, AT-SPI, and open.
//!
//! The window list is the plasma toplevel protocol when the compositor offers
//! it. A compositor that does not send a pid leaves `windows` empty, and
//! Private mode then captures nothing. Full screen does not need that list.

use freefall_client_core::backend::Backends;

use crate::atspi::NOT_LINUX;
use crate::proc::process_name;
use crate::wayland_windows::load_desktop;

/// Window list, portal capture, AT-SPI, RemoteDesktop input, process identity,
/// and the desktop launcher. The portal dialogs wait until the first grab or
/// the first drive post.
pub fn backends() -> Result<Backends, String> {
    #[cfg(not(target_os = "linux"))]
    {
        Err(NOT_LINUX.into())
    }
    #[cfg(target_os = "linux")]
    {
        let desktop = load_desktop()?;
        Ok(Backends {
            capture: Box::new(crate::screencast::PortalCapture::live(desktop.clone())),
            ax: crate::atspi_bus::live(),
            input: Box::new(crate::remote::RemoteDesktopInput::live(desktop)),
            probe: Box::new(crate::proc::ProcProbe),
            apps: Box::new(crate::open::LinuxApps::live()),
        })
    }
}

/// `freefall-linux windows` on a Wayland session.
pub fn print_windows() -> i32 {
    let desktop = match load_desktop() {
        Ok(desktop) => desktop,
        Err(err) => {
            eprintln!("{err}");
            return if err == NOT_LINUX { 2 } else { 1 };
        }
    };
    println!("{:>7}  {:>16}  {:<24}  {:<6}  rect (x y w h, points)", "pid", "start (ticks)", "exe", "shown");
    for window in desktop.windows {
        let owner = window.owner;
        let exe = process_name(owner.pid).unwrap_or_default();
        let [x, y, width, height] = window.rect;
        let shown = if window.on_screen { "yes" } else { "no" };
        println!("{:>7}  {:>16}  {exe:<24}  {shown:<6}  {x} {y} {width} {height}", owner.pid, owner.start_time);
    }
    0
}
