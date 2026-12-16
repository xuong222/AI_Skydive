//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - process identity ([`proc`]): pid plus creation time (GetProcessTimes),
//!   so a reused pid never passes as the bound target. Built.
//! - windows ([`wnd`]): visible, uncloaked top-level windows with their
//!   owning app instance; Store apps are attributed to their own process, not
//!   ApplicationFrameHost. Physical pixels, per-monitor DPI aware. Built.
//! - accessibility ([`uia`], `uia_win`): UI Automation, scoped to the
//!   target's windows; password fields are never read. Background-mode
//!   actions through UIA patterns (Invoke, Toggle, SelectionItem,
//!   ExpandCollapse, Value, Focus), without the pointer. Built.
//! - capture ([`capture`], `capture_win`): Windows.Graphics.Capture, read
//!   back through Direct3D 11, JPEG by the Windows Imaging Component. Full
//!   screen: one monitor item. Private mode: one item per top-level window of
//!   the bound process, drawn on black at their screen positions, so a window
//!   of another app lying on top is never in a frame; no window, no frame.
//!   Built.
//! - input: SendInput ([`keys`]) only in drive mode. Background actions stay
//!   on UI Automation. Dry-run and background never reach SendInput.
//!
//! `freefall-windows windows`, `elements <app>`, `snap` and `act` show what
//! the built parts read on this machine. `act` presses and types through UI
//! Automation only. They send nothing.

pub mod capture;
#[cfg(windows)]
pub mod capture_win;
pub mod diag;
pub mod keys;
pub mod proc;
pub mod uia;
#[cfg(windows)]
pub mod uia_win;
pub mod wnd;

use freefall_client_core::backend::Backends;
#[cfg(test)]
use freefall_client_core::backend::Input;
#[cfg(test)]
use freefall_client_core::protocol::Mode;

pub const CLIENT_NAME: &str = "freefall-windows/0.1";

/// Capture, UI Automation, process identity, and drive-mode SendInput.
/// Background input is not posted here: the session calls `Accessibility::act`.
#[cfg(windows)]
pub fn real_backends() -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(capture_win::WinCapture::new()?),
        ax: Box::new(uia_win::UiaAccessibility::new()?),
        input: Box::new(keys::DriveInput::new()),
        probe: Box::new(proc::WinProbe),
    })
}

#[cfg(not(windows))]
pub fn real_backends() -> Result<Backends, String> {
    Err("the Windows backends only run on Windows; run with --fake".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_input_is_wired_and_refuses_background() {
        let mut input = keys::DriveInput::new();
        assert_eq!(input.name(), "sendinput");
        assert!(input.post(&[], Mode::DryRun, None).unwrap_err().contains("dry-run"));
        assert!(input.post(&[], Mode::Background, None).unwrap_err().contains("accessibility"));
    }
}
