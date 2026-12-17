//! Top-level windows as the core lists them.
//!
//! Pure: [`crate::x11`] reads `_NET_CLIENT_LIST_STACKING`, `_NET_WM_PID` and
//! each window's geometry, and each pid's start time from /proc
//! ([`crate::proc`]), then calls [`window_table`]. Nothing here links X11. A
//! window with no pid, and a pid with no start time, are dropped, so a window
//! whose process cannot be identified is never listed. [`private_windows`] is
//! Private mode: only the bound process remains.

use freefall_client_core::privacy::{TargetBinding, WindowInfo};

/// One top-level window before its process is pinned.
///
/// `rect` is `[x, y, w, h]` in global points, the same shape as
/// [`WindowInfo::rect`].
#[derive(Debug, Clone, PartialEq)]
pub struct RawWindow {
    /// `_NET_WM_PID`.
    pub pid: u32,
    pub on_screen: bool,
    pub rect: [f64; 4],
}

/// The windows to list, in input order.
///
/// `start_time` answers the /proc start time of a pid (`None` when it is
/// unknown). A slice of known `(pid, start_time)` pairs is the same lookup:
/// return that pid's time, or `None` when the slice has no entry. A window
/// whose pid has no start time is left out.
pub fn window_table(raw: &[RawWindow], start_time: &dyn Fn(u32) -> Option<u64>) -> Vec<WindowInfo> {
    raw.iter()
        .filter_map(|w| {
            let start = start_time(w.pid)?;
            Some(WindowInfo {
                owner: TargetBinding { pid: w.pid, start_time: start },
                rect: w.rect,
                on_screen: w.on_screen,
            })
        })
        .collect()
}

/// Private mode lists only the bound process.
///
/// A window stays only when `owner` is `binding`. Another process, including
/// the same pid with a different start time, is left out.
pub fn private_windows(windows: &[WindowInfo], binding: TargetBinding) -> Vec<WindowInfo> {
    windows.iter().filter(|w| w.owner == binding).cloned().collect()
}

/// X11 `MapState`: Unmapped, Unviewable, Viewable.
pub const MAP_UNMAPPED: u8 = 0;
pub const MAP_UNVIEWABLE: u8 = 1;
pub const MAP_VIEWABLE: u8 = 2;

/// ICCCM `WM_STATE` IconicState. Withdrawn is 0, Normal is 1.
pub const WM_ICONIC: u32 = 3;

/// Byte order of a format-32 property value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteOrder {
    Little,
    Big,
}

/// One managed top-level window after the X11 replies are decoded, before
/// the process start time is known.
///
/// `root_x` and `root_y` are the window origin in the root window.
/// `map_state` is [`MAP_UNMAPPED`], [`MAP_UNVIEWABLE`] or [`MAP_VIEWABLE`].
/// `iconic` is `WM_STATE` IconicState. `hidden` is `_NET_WM_STATE_HIDDEN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientWindow {
    pub pid: Option<u32>,
    pub root_x: i32,
    pub root_y: i32,
    pub width: u32,
    pub height: u32,
    pub map_state: u8,
    pub iconic: bool,
    pub hidden: bool,
}

/// A format-32 property (`WINDOW`, `CARDINAL`, `ATOM`) as host words.
///
/// X11 pads each 32-bit unit to 4 bytes. Format 8 or 16 is not a window id
/// or a pid, so it is rejected, as is a trailing partial word. `order` is
/// the connection byte order: the client asks for its own, and x11rb leaves
/// the property bytes in that order.
pub fn property_words(bytes: &[u8], format: u8, order: ByteOrder) -> Option<Vec<u32>> {
    if format != 32 || bytes.len() % 4 != 0 {
        return None;
    }
    Some(
        bytes
            .chunks_exact(4)
            .map(|word| {
                let word: [u8; 4] = word.try_into().unwrap();
                match order {
                    ByteOrder::Little => u32::from_le_bytes(word),
                    ByteOrder::Big => u32::from_be_bytes(word),
                }
            })
            .collect(),
    )
}

/// `_NET_WM_PID`: the first CARDINAL, when it is not zero. A padded property
/// still names the process. An empty property, or a pid of 0, does not.
pub fn pid_from_words(words: &[u32]) -> Option<u32> {
    match words.first() {
        Some(pid) if *pid != 0 => Some(*pid),
        _ => None,
    }
}

/// `WM_STATE`'s first word is IconicState.
pub fn iconic_from_words(words: &[u32]) -> bool {
    words.first().copied() == Some(WM_ICONIC)
}

/// `_NET_WM_STATE` contains the hidden atom. Atom 0 is not an atom, so it
/// never counts as hidden.
pub fn hidden_from_words(words: &[u32], hidden_atom: u32) -> bool {
    hidden_atom != 0 && words.contains(&hidden_atom)
}

/// Client-list order for the table.
///
/// `_NET_CLIENT_LIST_STACKING` is bottom-to-top, and the table is front-first
/// (the same order as the Windows list), so the first on-screen row is the
/// frontmost window. `_NET_CLIENT_LIST` is mapping order and is left as it
/// is. A zero id is not a window.
pub fn client_order(ids: &[u32], stacking: bool) -> Vec<u32> {
    let mut ids: Vec<u32> = ids.iter().copied().filter(|id| *id != 0).collect();
    if stacking {
        ids.reverse();
    }
    ids
}

/// Which client list to walk. `None` means that property is not set.
///
/// Stacking wins when it is set, because it carries z-order. An empty list
/// is still a list: there are no windows, and the other property is not
/// consulted. `None` from here means neither property is set.
pub fn choose_client_list(stacking: Option<&[u32]>, mapping: Option<&[u32]>) -> Option<Vec<u32>> {
    if let Some(ids) = stacking {
        return Some(client_order(ids, true));
    }
    mapping.map(|ids| client_order(ids, false))
}

/// The raw rows [`window_table`] consumes.
///
/// A window with no pid is dropped: its process cannot be identified. On
/// screen means viewable, not iconic, not hidden, and a positive size. A
/// minimized or unmapped window stays in the list with `on_screen` false.
pub fn clients_to_raw(clients: &[ClientWindow]) -> Vec<RawWindow> {
    clients
        .iter()
        .filter_map(|client| {
            let pid = client.pid.filter(|pid| *pid != 0)?;
            let on_screen = client.map_state == MAP_VIEWABLE
                && !client.iconic
                && !client.hidden
                && client.width > 0
                && client.height > 0;
            Some(RawWindow {
                pid,
                on_screen,
                rect: [
                    f64::from(client.root_x),
                    f64::from(client.root_y),
                    f64::from(client.width),
                    f64::from(client.height),
                ],
            })
        })
        .collect()
}

/// The on-screen app a pid or a process name refers to.
///
/// `process_name` is the file name of `/proc/<pid>/exe`, or `comm`. The
/// first on-screen window wins, so a front-first list binds the frontmost
/// instance. A number is a pid. A name matches in full, ignoring ASCII case,
/// and is not a prefix.
pub fn resolve(
    windows: &[WindowInfo],
    query: &str,
    process_name: &dyn Fn(u32) -> Option<String>,
) -> Option<(TargetBinding, String)> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    let by_pid: Option<u32> = query.parse().ok();
    windows.iter().filter(|w| w.on_screen).find_map(|w| {
        let owner = w.owner;
        let name = process_name(owner.pid);
        let hit = match by_pid {
            Some(pid) => owner.pid == pid,
            None => name.as_deref().is_some_and(|process| process.eq_ignore_ascii_case(query)),
        };
        hit.then(|| (owner, name.unwrap_or_default()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_pairs(known: &[(u32, u64)]) -> impl Fn(u32) -> Option<u64> + '_ {
        move |pid| known.iter().find_map(|&(p, t)| (p == pid).then_some(t))
    }

    #[test]
    fn a_window_with_a_known_start_time_is_kept_with_that_binding() {
        let raw = [
            RawWindow { pid: 42, on_screen: true, rect: [10.0, 20.0, 300.0, 200.0] },
            RawWindow { pid: 42, on_screen: false, rect: [400.0, 20.0, 80.0, 60.0] },
        ];
        let binding = TargetBinding { pid: 42, start_time: 1000 };
        assert_eq!(
            window_table(&raw, &from_pairs(&[(42, 1000)])),
            vec![
                WindowInfo { owner: binding, rect: [10.0, 20.0, 300.0, 200.0], on_screen: true },
                WindowInfo { owner: binding, rect: [400.0, 20.0, 80.0, 60.0], on_screen: false },
            ]
        );
    }

    #[test]
    fn a_window_with_no_start_time_is_dropped() {
        let raw = [
            RawWindow { pid: 42, on_screen: true, rect: [10.0, 20.0, 300.0, 200.0] },
            RawWindow { pid: 7, on_screen: true, rect: [0.0, 0.0, 1920.0, 1080.0] },
            RawWindow { pid: 99, on_screen: false, rect: [1.0, 2.0, 3.0, 4.0] },
        ];
        assert_eq!(
            window_table(&raw, &from_pairs(&[(42, 1000)])),
            vec![WindowInfo {
                owner: TargetBinding { pid: 42, start_time: 1000 },
                rect: [10.0, 20.0, 300.0, 200.0],
                on_screen: true,
            }]
        );
        assert!(window_table(&raw, &|_| None).is_empty());
    }

    #[test]
    fn private_mode_lists_only_the_bound_process() {
        let app = TargetBinding { pid: 42, start_time: 1000 };
        let other = TargetBinding { pid: 7, start_time: 5 };
        let reused = TargetBinding { pid: 42, start_time: 2000 };
        let same_clock = TargetBinding { pid: 8, start_time: 1000 };
        let win = |owner, x| WindowInfo { owner, rect: [x, 0.0, 10.0, 10.0], on_screen: true };
        let mine = win(app, 10.0);
        let also = WindowInfo { owner: app, rect: [30.0, 0.0, 10.0, 10.0], on_screen: false };
        let windows =
            [mine.clone(), win(other, 0.0), win(reused, 50.0), win(same_clock, 70.0), also.clone()];
        assert_eq!(private_windows(&windows, app), vec![mine, also]);
    }

    fn le(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn client(
        pid: Option<u32>,
        root_x: i32,
        root_y: i32,
        width: u32,
        height: u32,
        map_state: u8,
        iconic: bool,
        hidden: bool,
    ) -> ClientWindow {
        ClientWindow { pid, root_x, root_y, width, height, map_state, iconic, hidden }
    }

    #[test]
    fn format_32_properties_decode_in_the_connection_byte_order() {
        assert_eq!(property_words(&le(&[42]), 32, ByteOrder::Little), Some(vec![42]));
        assert_eq!(property_words(&[0, 0, 0, 42], 32, ByteOrder::Big), Some(vec![42]));
        assert_eq!(property_words(&le(&[7, 42, 0]), 32, ByteOrder::Little), Some(vec![7, 42, 0]));
        assert_eq!(property_words(&[1, 0, 0], 32, ByteOrder::Little), None, "a short word is not a CARDINAL");
        assert_eq!(property_words(&[42], 8, ByteOrder::Little), None, "a string is not a pid");
        assert_eq!(property_words(&[], 0, ByteOrder::Little), None, "a missing property has format 0");
        assert_eq!(property_words(&[], 32, ByteOrder::Little), Some(vec![]));
    }

    #[test]
    fn pid_iconic_and_hidden_come_from_the_property_words() {
        assert_eq!(pid_from_words(&[42]), Some(42));
        assert_eq!(pid_from_words(&[42, 0]), Some(42), "padding does not hide the pid");
        assert_eq!(pid_from_words(&[0]), None);
        assert_eq!(pid_from_words(&[]), None);
        assert!(iconic_from_words(&[WM_ICONIC, 0]));
        assert!(!iconic_from_words(&[1, 0]), "NormalState is on screen");
        assert!(!iconic_from_words(&[0]), "WithdrawnState is not iconic");
        assert!(!iconic_from_words(&[]));
        assert!(hidden_from_words(&[4, 9, 7], 9));
        assert!(!hidden_from_words(&[4, 9, 7], 5));
        assert!(!hidden_from_words(&[0, 9], 0), "atom 0 is not _NET_WM_STATE_HIDDEN");
    }

    #[test]
    fn stacking_order_is_front_first_and_a_client_fixture_lists_real_rows() {
        // `_NET_CLIENT_LIST_STACKING` bottom-to-top, plus a zero id that is
        // not a window. Front-first is the reverse, with the zero dropped.
        let ids = property_words(&le(&[7, 8, 42, 0]), 32, ByteOrder::Little).unwrap();
        assert_eq!(client_order(&ids, true), vec![42, 8, 7]);
        assert_eq!(client_order(&[7, 8, 42], false), vec![7, 8, 42], "mapping order is not reversed");
        assert_eq!(choose_client_list(Some(&[1, 2]), Some(&[9])), Some(vec![2, 1]));
        assert_eq!(choose_client_list(Some(&[]), Some(&[9])), Some(vec![]), "an empty stacking list is not missing");
        assert_eq!(choose_client_list(None, Some(&[7, 8])), Some(vec![7, 8]));
        assert_eq!(choose_client_list(None, None), None);

        let front_pid = pid_from_words(&property_words(&le(&[42]), 32, ByteOrder::Little).unwrap());
        let minimized_pid = pid_from_words(&property_words(&le(&[8]), 32, ByteOrder::Little).unwrap());
        let clients = [
            client(front_pid, 10, 20, 300, 200, MAP_VIEWABLE, false, false),
            client(minimized_pid, 400, 20, 80, 60, MAP_VIEWABLE, true, false),
            client(Some(7), -8, 4, 20, 10, MAP_VIEWABLE, false, true),
            client(None, 0, 0, 1920, 1080, MAP_VIEWABLE, false, false),
            client(Some(0), 1, 1, 2, 2, MAP_VIEWABLE, false, false),
            client(Some(9), 5, 6, 0, 10, MAP_VIEWABLE, false, false),
            client(Some(11), 1, 2, 3, 4, MAP_UNMAPPED, false, false),
            client(Some(12), 8, 9, 10, 11, MAP_UNVIEWABLE, false, false),
        ];
        let raw = clients_to_raw(&clients);
        assert_eq!(
            raw.iter().map(|w| (w.pid, w.on_screen)).collect::<Vec<_>>(),
            vec![(42, true), (8, false), (7, false), (9, false), (11, false), (12, false)]
        );
        assert_eq!(raw[0].rect, [10.0, 20.0, 300.0, 200.0]);
        assert_eq!(raw[2].rect, [-8.0, 4.0, 20.0, 10.0]);
        // Pid 11 has no start time, so the table drops it with the unidentified windows.
        let table = window_table(&raw, &|pid| (pid != 11).then_some(1000));
        let kept: Vec<_> = table.iter().map(|w| w.owner.pid).collect();
        assert_eq!(kept, vec![42, 8, 7, 9, 12]);
        assert!(table.iter().all(|w| w.owner.start_time == 1000));
        assert!(table[0].on_screen);
        assert!(!table[1].on_screen);
    }

    #[test]
    fn resolve_binds_the_front_on_screen_window_by_pid_or_name() {
        let win = |pid, on_screen| WindowInfo {
            owner: TargetBinding { pid, start_time: 5 },
            rect: [0.0, 0.0, 10.0, 10.0],
            on_screen,
        };
        let windows = [win(1, false), win(2, true), win(3, true), win(4, true)];
        let name = |pid: u32| match pid {
            1 => Some("hidden".into()),
            2 => Some("Firefox".into()),
            3 => Some("firefox".into()),
            _ => None,
        };
        assert_eq!(resolve(&windows, "firefox", &name).map(|(b, n)| (b.pid, n)), Some((2, "Firefox".into())));
        assert_eq!(resolve(&windows, "3", &name).map(|(b, _)| b.pid), Some(3));
        assert_eq!(resolve(&windows, "1", &name), None, "minimized only: nothing to bind to");
        assert_eq!(resolve(&windows, "fire", &name), None, "a prefix is not the process name");
        assert_eq!(resolve(&windows, "4", &name).map(|(b, n)| (b.pid, n)), Some((4, String::new())));
        assert_eq!(resolve(&windows, "  ", &name), None);
        assert_eq!(resolve(&windows, "word", &name), None);
    }
}
