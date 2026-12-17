//! Listen-only view of the user's physical keyboard and pointer.
//!
//! The RemoteDesktop portal accepts the events we send and does not send the
//! user's events back. A virtual pointer icon is that same outgoing device.
//! The physical devices under `/dev/input` are the other direction: the kernel
//! delivers a copy of each event to every reader that did not exclusive-grab
//! the device. This reader never grabs, so the compositor keeps the devices
//! and the user keeps the keys.
//!
//! `BUS_VIRTUAL` is skipped. That is ydotool and other uinput devices, not the
//! user's hands. libei injection from this client never appears here at all;
//! the compositor keeps it on a separate channel.

use freefall_client_core::safety::UserEventKind;

/// Linux `BUS_VIRTUAL`. uinput nodes use it. USB, i8042, Bluetooth, I2C, and PCI do not.
pub const BUS_VIRTUAL: u16 = 0x06;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;
const KEY_ESC: u16 = 1;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
/// Keys below this are keyboard keys. `BTN_LEFT` is `0x110`.
const BTN_MISC: u16 = 0x100;

/// `struct input_event` on this architecture: timeval, then type, code, value.
pub const RECORD_LEN: usize = if cfg!(target_pointer_width = "64") { 24 } else { 16 };

#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0x800;

pub const ACCESS_ERROR: &str = "wayland: cannot read /dev/input (permission denied). Drive mode listens for the user's keyboard and pointer without grabbing them. Add the user to the input group, or start from a context that can read those devices.";

/// One evdev record after the timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ev {
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

/// What one physical event means for the arbiter, or a modifier the user is holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatInput {
    Act(UserEventKind),
    Modifier { code: u16, down: bool },
}

pub fn modifier_name(code: u16) -> Option<&'static str> {
    match code {
        29 | 97 => Some("control"),
        42 | 54 => Some("shift"),
        56 | 100 => Some("alt"),
        125 | 126 => Some("super"),
        _ => None,
    }
}

/// A device is worth opening when it is not a virtual bus and it reports keys or motion.
pub fn listens(bustype: u16, ev_bits: u64) -> bool {
    if bustype == 0 || bustype == BUS_VIRTUAL {
        return false;
    }
    let key = ev_bits & (1 << EV_KEY) != 0;
    let rel = ev_bits & (1 << EV_REL) != 0;
    let abs = ev_bits & (1 << EV_ABS) != 0;
    key || rel || abs
}

pub fn parse_record(record: &[u8]) -> Option<Ev> {
    if record.len() < 8 {
        return None;
    }
    let tail = &record[record.len() - 8..];
    Some(Ev {
        type_: u16::from_le_bytes([tail[0], tail[1]]),
        code: u16::from_le_bytes([tail[2], tail[3]]),
        value: i32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]),
    })
}

/// Events in order, including a trailing `SYN_REPORT` that flushes one move or one scroll.
pub fn decode(events: &[Ev]) -> Vec<SeatInput> {
    let mut out = Vec::new();
    let mut moved = false;
    let mut scrolled = false;
    for ev in events {
        if ev.type_ == EV_SYN && ev.code == SYN_REPORT {
            if scrolled {
                out.push(SeatInput::Act(UserEventKind::Scroll));
                scrolled = false;
            }
            if moved {
                out.push(SeatInput::Act(UserEventKind::MouseMove));
                moved = false;
            }
            continue;
        }
        if ev.type_ == EV_KEY && ev.value == 1 {
            if modifier_name(ev.code).is_some() {
                out.push(SeatInput::Modifier { code: ev.code, down: true });
            }
            if ev.code >= BTN_MISC {
                out.push(SeatInput::Act(UserEventKind::MouseDown));
            } else {
                out.push(SeatInput::Act(UserEventKind::KeyDown { escape: ev.code == KEY_ESC }));
            }
        } else if ev.type_ == EV_KEY && ev.value == 0 {
            if modifier_name(ev.code).is_some() {
                out.push(SeatInput::Modifier { code: ev.code, down: false });
            }
        } else if ev.type_ == EV_REL && ev.value != 0 {
            if matches!(ev.code, REL_WHEEL | REL_HWHEEL | REL_WHEEL_HI_RES) {
                scrolled = true;
            } else if ev.code == REL_X || ev.code == REL_Y {
                moved = true;
            }
        } else if ev.type_ == EV_ABS && (ev.code == ABS_X || ev.code == ABS_Y) {
            moved = true;
        }
    }
    out
}

fn is_event_node(name: &str) -> bool {
    name.strip_prefix("event").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn low_bits(text: &str) -> Option<u64> {
    let token = text.split_whitespace().next_back()?;
    u64::from_str_radix(token, 16).ok()
}

#[cfg(target_os = "linux")]
pub fn open_physical() -> Result<Vec<std::fs::File>, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let dir = std::fs::read_dir("/dev/input").map_err(|_| ACCESS_ERROR.to_string())?;
    let mut files = Vec::new();
    let mut denied = false;
    for entry in dir.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_event_node(&name) {
            continue;
        }
        let Some(bustype) = std::fs::read_to_string(format!("/sys/class/input/{name}/device/id/bustype"))
            .ok()
            .and_then(|text| low_bits(&text))
        else {
            continue;
        };
        let Some(bits) = std::fs::read_to_string(format!("/sys/class/input/{name}/device/capabilities/ev"))
            .ok()
            .and_then(|text| low_bits(&text))
        else {
            continue;
        };
        let bustype = u16::try_from(bustype).unwrap_or(0);
        if !listens(bustype, bits) {
            continue;
        }
        match std::fs::OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(entry.path()) {
            Ok(file) => files.push(file),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    if files.is_empty() {
        return Err(if denied {
            ACCESS_ERROR.to_string()
        } else {
            "wayland: no physical keyboard or pointer in /dev/input".into()
        });
    }
    Ok(files)
}

#[cfg(target_os = "linux")]
pub fn run(stop: &std::sync::atomic::AtomicBool, mut files: Vec<std::fs::File>, mut on_input: impl FnMut(SeatInput)) {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::Duration;

    let mut pending = vec![Vec::new(); files.len()];
    let mut batch = vec![Vec::new(); files.len()];
    while !stop.load(Ordering::SeqCst) {
        let mut progress = false;
        for (index, file) in files.iter_mut().enumerate() {
            let mut buf = [0u8; RECORD_LEN * 16];
            match file.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    progress = true;
                    pending[index].extend_from_slice(&buf[..n]);
                    while pending[index].len() >= RECORD_LEN {
                        let record: Vec<u8> = pending[index].drain(..RECORD_LEN).collect();
                        let Some(ev) = parse_record(&record) else { continue };
                        batch[index].push(ev);
                        if ev.type_ == EV_SYN && ev.code == SYN_REPORT {
                            for input in decode(&batch[index]) {
                                on_input(input);
                            }
                            batch[index].clear();
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {}
            }
        }
        if !progress {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(type_: u16, code: u16, value: i32) -> Ev {
        Ev { type_, code, value }
    }

    fn syn() -> Ev {
        ev(EV_SYN, SYN_REPORT, 0)
    }

    #[test]
    fn access_error_says_the_devices_stay_with_the_user() {
        assert!(ACCESS_ERROR.contains("without grabbing"));
        assert!(ACCESS_ERROR.contains("input group"));
    }

    #[test]
    fn virtual_bus_is_not_the_user_and_a_usb_keyboard_is() {
        assert!(!listens(BUS_VIRTUAL, 1 << EV_KEY));
        assert!(!listens(0, 1 << EV_KEY));
        assert!(!listens(0x03, 1 << 17));
        assert!(listens(0x03, 1 << EV_KEY));
        assert!(listens(0x11, 1 << EV_REL));
    }

    #[test]
    fn physical_reports_become_takeover_events() {
        let moves = [
            ev(EV_REL, REL_X, 4),
            syn(),
            ev(EV_REL, REL_Y, -2),
            syn(),
            ev(EV_REL, REL_X, 1),
            syn(),
        ];
        let decoded = decode(&moves);
        assert_eq!(
            decoded,
            vec![
                SeatInput::Act(UserEventKind::MouseMove),
                SeatInput::Act(UserEventKind::MouseMove),
                SeatInput::Act(UserEventKind::MouseMove),
            ]
        );

        assert_eq!(
            decode(&[ev(EV_KEY, KEY_ESC, 1), syn()]),
            vec![SeatInput::Act(UserEventKind::KeyDown { escape: true })]
        );
        assert!(decode(&[ev(EV_KEY, KEY_ESC, 2), syn()]).is_empty());
        assert_eq!(
            decode(&[ev(EV_KEY, 30, 1), syn()]),
            vec![SeatInput::Act(UserEventKind::KeyDown { escape: false })]
        );
        assert_eq!(
            decode(&[ev(EV_KEY, 0x110, 1), syn()]),
            vec![SeatInput::Act(UserEventKind::MouseDown)]
        );
        assert_eq!(
            decode(&[ev(EV_REL, REL_WHEEL, 1), syn()]),
            vec![SeatInput::Act(UserEventKind::Scroll)]
        );
        assert_eq!(
            decode(&[ev(EV_KEY, 29, 1), ev(EV_KEY, 29, 0)]),
            vec![
                SeatInput::Modifier { code: 29, down: true },
                SeatInput::Act(UserEventKind::KeyDown { escape: false }),
                SeatInput::Modifier { code: 29, down: false },
            ]
        );
    }

    #[test]
    fn a_record_keeps_the_event_after_the_timestamp() {
        let mut record = [0u8; RECORD_LEN];
        let tail = RECORD_LEN - 8;
        record[tail] = EV_REL as u8;
        record[tail + 2] = REL_X as u8;
        record[tail + 4] = 5;
        assert_eq!(parse_record(&record), Some(ev(EV_REL, REL_X, 5)));
        assert!(is_event_node("event12"));
        assert!(!is_event_node("mouse0"));
        assert_eq!(low_bits("  120013\n"), Some(0x120013));
        assert_eq!(low_bits("1 3"), Some(0x3));
    }
}
