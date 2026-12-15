//! UI Automation elements to the core's normalized accessibility nodes. Pure:
//! the real backend reads these fields with IUIAutomation (cached properties,
//! a cache request scoped to the target's top-level windows) and hands them
//! here, so the mapping and the privacy rules are tested on any OS.

use freefall_client_core::privacy::{AxNode, TargetBinding};
use freefall_client_core::protocol::AxElement;

/// The longest element value sent to the brain, as on macOS.
pub const MAX_VALUE_CHARS: usize = 200;

pub fn clip_value(v: &str) -> String {
    v.chars().take(MAX_VALUE_CHARS).collect()
}

/// Roles whose ValuePattern value is read (never for a password field).
pub fn reads_value(role: &str) -> bool {
    matches!(role, "field" | "combobox" | "slider")
}

/// A screen rect `[x, y, w, h]` in physical pixels, in pixels of the frame
/// that shows `region` (same space) scaled to `frame`.
pub fn to_frame(r: [f64; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    if region[2] <= 0.0 || region[3] <= 0.0 {
        return [0, 0, 0, 0];
    }
    let (sx, sy) = (f64::from(frame[0]) / region[2], f64::from(frame[1]) / region[3]);
    [
        ((r[0] - region[0]) * sx).round() as i64,
        ((r[1] - region[1]) * sy).round() as i64,
        (r[2] * sx).round() as i64,
        (r[3] * sy).round() as i64,
    ]
}

/// Whether a freshly read node is the table element the brain named: the
/// same role and names, and the same frame within a pixel (the check the
/// session makes before it acts).
pub fn same_element(e: &AxElement, n: &AxNode) -> bool {
    e.role == n.role
        && (e.title.as_ref(), e.label.as_ref(), e.placeholder.as_ref(), e.id.as_ref())
            == (n.title.as_ref(), n.label.as_ref(), n.placeholder.as_ref(), n.id.as_ref())
        && (e.x - n.rect[0]).abs() <= 1
        && (e.y - n.rect[1]).abs() <= 1
        && (e.w - n.rect[2]).abs() <= 1
        && (e.h - n.rect[3]).abs() <= 1
}

/// The UI Automation patterns `press #N` tries, in order. A text field is
/// focused, as on macOS. Nothing here moves the pointer or posts a message.
/// `DefaultAction` is the LegacyIAccessible pattern already used for press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressWay {
    Focus,
    Invoke,
    Toggle,
    Select,
    ExpandCollapse,
    DefaultAction,
}

pub fn press_ways(role: &str) -> &'static [PressWay] {
    use PressWay::*;
    match role {
        "field" => &[Focus],
        "checkbox" => &[Toggle, Invoke, DefaultAction],
        "tab" | "radio" | "row" | "cell" => &[Select, Invoke, DefaultAction],
        "combobox" => &[ExpandCollapse, Invoke, DefaultAction],
        _ => &[Invoke, Toggle, Select, ExpandCollapse, DefaultAction],
    }
}

/// `act` reports one of these when no pattern ran, or when a pattern ran and
/// the following read did not show the expected state. Neither is success.
pub const NO_PATTERN: &str = "no_pattern";
pub const UNVERIFIED: &str = "unverified";

/// HRESULT class for a pattern probe or a pattern call.
/// High privilege is never reported as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HResultKind {
    /// E_ACCESSDENIED, elevation required, or privilege not held.
    Privilege,
    /// The control does not implement the pattern.
    Unsupported,
    Other,
}

/// `code` is an HRESULT bit pattern (`Error::code().0 as u32`).
pub fn hresult_kind(code: u32) -> HResultKind {
    match code {
        // E_ACCESSDENIED, HRESULT_FROM_WIN32(ERROR_ELEVATION_REQUIRED),
        // HRESULT_FROM_WIN32(ERROR_PRIVILEGE_NOT_HELD).
        0x8007_0005 | 0x8007_02E4 | 0x8007_0522 => HResultKind::Privilege,
        // UIA_E_NOTSUPPORTED, UIA_E_INVALIDOPERATION, E_NOINTERFACE, E_NOTIMPL.
        0x8004_0204 | 0x8013_1509 | 0x8000_4002 | 0x8000_4001 => HResultKind::Unsupported,
        _ => HResultKind::Other,
    }
}

/// Pattern probe says the control has no such pattern, so the call is not made.
/// `E_FAIL` is included: providers return it when the pattern is absent.
/// Privilege is not absence.
pub fn pattern_absent(code: u32) -> bool {
    hresult_kind(code) == HResultKind::Unsupported || code == 0x8000_4005
}

/// Facts read off one control. `None` means that fact was not read, which is
/// not a visible change.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Seen {
    pub focused: Option<bool>,
    pub toggle: Option<i32>,
    pub selected: Option<bool>,
    pub expand: Option<i32>,
    pub value: Option<String>,
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub offscreen: Option<bool>,
}

/// What the read after a pattern call has to show.
/// Toggle states: 0 off, 1 on, 2 indeterminate.
/// Expand states: 0 collapsed, 1 expanded, 2 partial, 3 leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    Focused,
    Toggled { before: i32 },
    Selected,
    Expanded,
    Collapsed,
    Value(String),
    /// Invoke and the legacy default action have no state of their own.
    /// Any fact that was read both times and differs is the change.
    Changed(Seen),
}

fn differs<T: PartialEq>(before: &Option<T>, after: &Option<T>) -> bool {
    match (before, after) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// The expected state is visible in `after`.
pub fn shows(expect: &Expect, after: &Seen) -> bool {
    match expect {
        Expect::Focused => after.focused == Some(true),
        Expect::Toggled { before } => after.toggle.is_some_and(|state| state != *before),
        Expect::Selected => after.selected == Some(true),
        Expect::Expanded => matches!(after.expand, Some(1) | Some(2)),
        Expect::Collapsed => after.expand == Some(0),
        Expect::Value(want) => after.value.as_deref() == Some(want.as_str()),
        Expect::Changed(before) => {
            differs(&before.focused, &after.focused)
                || differs(&before.toggle, &after.toggle)
                || differs(&before.selected, &after.selected)
                || differs(&before.expand, &after.expand)
                || differs(&before.value, &after.value)
                || differs(&before.name, &after.name)
                || differs(&before.enabled, &after.enabled)
                || differs(&before.offscreen, &after.offscreen)
        }
    }
}

/// A pattern call that returned. `via` stays the string that pattern already
/// reports (`ax-press`, `ax-focus`, `ax-value`). The read either shows
/// `expect`, or the result is [`UNVERIFIED`].
pub fn judged(via: &'static str, expect: &Expect, after: &Seen) -> Result<&'static str, &'static str> {
    if shows(expect, after) { Ok(via) } else { Err(UNVERIFIED) }
}

/// UIA_*ControlTypeId values.
pub mod control {
    pub const BUTTON: i32 = 50000;
    pub const CHECK_BOX: i32 = 50002;
    pub const COMBO_BOX: i32 = 50003;
    pub const EDIT: i32 = 50004;
    pub const HYPERLINK: i32 = 50005;
    pub const IMAGE: i32 = 50006;
    pub const LIST_ITEM: i32 = 50007;
    pub const MENU_ITEM: i32 = 50011;
    pub const RADIO_BUTTON: i32 = 50013;
    pub const SLIDER: i32 = 50015;
    pub const SPINNER: i32 = 50016;
    pub const TAB_ITEM: i32 = 50019;
    pub const TEXT: i32 = 50020;
    pub const TREE_ITEM: i32 = 50024;
    pub const DATA_ITEM: i32 = 50029;
    pub const DOCUMENT: i32 = 50030;
    pub const SPLIT_BUTTON: i32 = 50031;
    pub const WINDOW: i32 = 50032;
}

pub fn role(control_type: i32) -> &'static str {
    use control::*;
    match control_type {
        BUTTON | SPLIT_BUTTON => "button",
        EDIT | DOCUMENT => "field",
        HYPERLINK => "link",
        TAB_ITEM => "tab",
        MENU_ITEM => "menuitem",
        DATA_ITEM => "cell",
        LIST_ITEM | TREE_ITEM => "row",
        CHECK_BOX => "checkbox",
        RADIO_BUTTON => "radio",
        COMBO_BOX => "combobox",
        SLIDER | SPINNER => "slider",
        TEXT => "text",
        IMAGE => "image",
        WINDOW => "window",
        _ => "group",
    }
}

/// The UIA properties the backend caches for each element.
#[derive(Debug, Clone, Default)]
pub struct UiaElement {
    pub control_type: i32,
    pub name: String,
    pub automation_id: String,
    pub help_text: String,
    /// ValuePattern.Value; never read for password fields.
    pub value: Option<String>,
    pub is_enabled: bool,
    /// UIA_IsPasswordPropertyId.
    pub is_password: bool,
    pub process_id: u32,
    /// BoundingRectangle mapped to frame pixels by the backend.
    pub rect: [i64; 4],
    pub children: Vec<UiaElement>,
}

fn non_empty(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

/// `start_time` answers the start time of a pid (GetProcessTimes), so each
/// node carries the app instance it belongs to and the core can drop nodes
/// of any other process.
pub fn to_ax(e: &UiaElement, start_time: &dyn Fn(u32) -> Option<u64>) -> AxNode {
    AxNode {
        role: role(e.control_type).to_string(),
        title: non_empty(&e.name),
        label: non_empty(&e.help_text),
        placeholder: None,
        id: non_empty(&e.automation_id),
        value: if e.is_password { None } else { e.value.clone() },
        enabled: e.is_enabled,
        secure: e.is_password,
        owner: start_time(e.process_id).map(|start_time| TargetBinding { pid: e.process_id, start_time }),
        rect: e.rect,
        children: if e.is_password { Vec::new() } else { e.children.iter().map(|c| to_ax(c, start_time)).collect() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::privacy::element_table;

    #[test]
    fn maps_controls_and_never_lists_password_fields_or_other_processes() {
        let me = TargetBinding { pid: 10, start_time: 99 };
        let el = |control_type, name: &str, pid, rect| UiaElement {
            control_type, name: name.into(), is_enabled: true, process_id: pid, rect, ..Default::default()
        };
        let mut pw = el(control::EDIT, "Password", 10, [0, 40, 100, 20]);
        pw.is_password = true;
        pw.value = Some("hunter2".into());
        let mut window = el(control::WINDOW, "Sign in", 10, [0, 0, 400, 300]);
        window.children = vec![
            el(control::EDIT, "User", 10, [0, 10, 100, 20]),
            pw,
            el(control::BUTTON, "OK", 10, [0, 80, 50, 20]),
            el(control::BUTTON, "Injected", 11, [0, 120, 50, 20]),
        ];
        let start = |pid: u32| Some(if pid == 10 { 99 } else { 1 });
        let node = to_ax(&window, &start);
        let recorded = &node.children[1];
        assert_eq!(recorded.role, "field");
        assert!(recorded.secure, "the password field is recorded");
        assert_eq!(recorded.value, None, "its value is not read");
        assert!(recorded.children.is_empty());
        assert!(!format!("{recorded:?}").contains("hunter2"));
        let (table, _) = element_table(&[node], me, [400, 300]);
        assert!(table.iter().all(|e| e.value.as_deref() != Some("hunter2")));
        let names: Vec<_> = table.iter().map(|e| (e.role.as_str(), e.title.clone().unwrap())).collect();
        assert_eq!(names, vec![("field", "User".to_string()), ("button", "OK".to_string())]);
        assert_eq!(role(control::SPLIT_BUTTON), "button");
        assert_eq!(role(12345), "group");
    }

    #[test]
    fn maps_screen_rects_into_frame_pixels() {
        // A 1000x500 region at (200, 100) shown in a 500x250 frame.
        let region = [200.0, 100.0, 1000.0, 500.0];
        assert_eq!(to_frame([300.0, 200.0, 100.0, 40.0], region, [500, 250]), [50, 50, 50, 20]);
        assert_eq!(to_frame([200.0, 100.0, 1000.0, 500.0], region, [1000, 500]), [0, 0, 1000, 500]);
        // Left of the region: negative, so the element table drops it.
        assert_eq!(to_frame([0.0, 0.0, 10.0, 10.0], region, [1000, 500]), [-200, -100, 10, 10]);
        assert_eq!(to_frame([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 0.0, 0.0], [10, 10]), [0, 0, 0, 0]);
    }

    #[test]
    fn matches_the_named_element_within_a_pixel() {
        let node = AxNode {
            role: "button".into(),
            title: Some("OK".into()),
            enabled: true,
            rect: [10, 20, 60, 24],
            ..Default::default()
        };
        let mut e = AxElement {
            n: Some(1),
            role: "button".into(),
            title: Some("OK".into()),
            label: None,
            placeholder: None,
            id: None,
            value: None,
            enabled: None,
            x: 11,
            y: 19,
            w: 60,
            h: 25,
        };
        assert!(same_element(&e, &node));
        e.x = 12;
        assert!(!same_element(&e, &node), "moved by two pixels");
        e.x = 10;
        e.title = Some("Cancel".into());
        assert!(!same_element(&e, &node), "renamed");
        e.title = Some("OK".into());
        e.role = "link".into();
        assert!(!same_element(&e, &node), "another role");
    }

    #[test]
    fn values_are_clipped_and_press_focuses_text_fields() {
        assert_eq!(clip_value(&"é".repeat(300)).chars().count(), MAX_VALUE_CHARS);
        assert_eq!(clip_value("short"), "short");
        assert!(reads_value("field") && reads_value("combobox") && !reads_value("button"));
        assert_eq!(press_ways("field"), &[PressWay::Focus]);
        assert_eq!(press_ways("checkbox")[0], PressWay::Toggle);
        assert_eq!(press_ways("tab")[0], PressWay::Select);
        assert_eq!(press_ways("button")[0], PressWay::Invoke);
    }

    #[test]
    fn readback_keeps_the_existing_via_or_is_unverified() {
        let focused = Seen { focused: Some(true), ..Seen::default() };
        assert_eq!(judged("ax-focus", &Expect::Focused, &focused), Ok("ax-focus"));
        assert_eq!(judged("ax-focus", &Expect::Focused, &Seen::default()), Err(UNVERIFIED));
        assert_eq!(judged("ax-focus", &Expect::Focused, &Seen { focused: Some(false), ..Seen::default() }), Err(UNVERIFIED));

        let flipped = Seen { toggle: Some(1), ..Seen::default() };
        assert_eq!(judged("ax-press", &Expect::Toggled { before: 0 }, &flipped), Ok("ax-press"));
        assert_eq!(judged("ax-press", &Expect::Toggled { before: 1 }, &flipped), Err(UNVERIFIED));

        let selected = Seen { selected: Some(true), ..Seen::default() };
        assert_eq!(judged("ax-press", &Expect::Selected, &selected), Ok("ax-press"));
        assert_eq!(judged("ax-press", &Expect::Selected, &Seen { selected: Some(false), ..Seen::default() }), Err(UNVERIFIED));

        assert_eq!(judged("ax-press", &Expect::Expanded, &Seen { expand: Some(1), ..Seen::default() }), Ok("ax-press"));
        assert_eq!(judged("ax-press", &Expect::Expanded, &Seen { expand: Some(2), ..Seen::default() }), Ok("ax-press"));
        assert_eq!(judged("ax-press", &Expect::Expanded, &Seen { expand: Some(0), ..Seen::default() }), Err(UNVERIFIED));
        assert_eq!(judged("ax-press", &Expect::Collapsed, &Seen { expand: Some(0), ..Seen::default() }), Ok("ax-press"));
        assert_eq!(judged("ax-press", &Expect::Collapsed, &Seen { expand: Some(1), ..Seen::default() }), Err(UNVERIFIED));

        let wrote = Seen { value: Some("ab".into()), ..Seen::default() };
        assert_eq!(judged("ax-value", &Expect::Value("ab".into()), &wrote), Ok("ax-value"));
        assert_eq!(judged("ax-value", &Expect::Value("ab".into()), &Seen::default()), Err(UNVERIFIED));
        assert_eq!(judged("ax-value", &Expect::Value("ab".into()), &Seen { value: Some("a".into()), ..Seen::default() }), Err(UNVERIFIED));

        let before = Seen { name: Some("0".into()), enabled: Some(true), ..Seen::default() };
        let after = Seen { name: Some("1".into()), enabled: Some(true), ..Seen::default() };
        assert_eq!(judged("ax-press", &Expect::Changed(before.clone()), &after), Ok("ax-press"));
        assert_eq!(judged("ax-press", &Expect::Changed(before.clone()), &before), Err(UNVERIFIED));
        // A fact that was not read again is not a visible change.
        let unread = Seen { enabled: Some(true), ..Seen::default() };
        assert_eq!(judged("ax-press", &Expect::Changed(before), &unread), Err(UNVERIFIED));
    }

    #[test]
    fn privilege_is_not_a_missing_pattern() {
        assert_eq!(hresult_kind(0x8007_0005), HResultKind::Privilege);
        assert_eq!(hresult_kind(0x8007_02E4), HResultKind::Privilege);
        assert_eq!(hresult_kind(0x8007_0522), HResultKind::Privilege);
        for code in [0x8007_0005, 0x8007_02E4, 0x8007_0522] {
            assert!(!pattern_absent(code), "0x{code:08x} must not be treated as no pattern");
        }
        for code in [0x8004_0204, 0x8013_1509, 0x8000_4002, 0x8000_4001, 0x8000_4005] {
            assert!(pattern_absent(code));
            assert_ne!(hresult_kind(code), HResultKind::Privilege);
        }
        // Element gone is a real error, not "no pattern" and not success.
        assert_eq!(hresult_kind(0x8004_0201), HResultKind::Other);
        assert!(!pattern_absent(0x8004_0201));
    }
}
