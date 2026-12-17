//! xdg-desktop-portal calls, as D-Bus bodies.
//!
//! ScreenCast is the Wayland capture path: full screen asks for a monitor,
//! Private mode asks for one window. RemoteDesktop is drive-mode input: the
//! virtual pointer and keyboard, after the user agrees. GlobalShortcuts binds
//! Escape so the session's Esc-twice rule still has a hook. Nothing here opens
//! a socket. The live client sends these same bodies; tests compare them.

use std::collections::BTreeMap;

use zbus::zvariant::serialized::{Context, Data};
use zbus::zvariant::{DynamicType, Endian, ObjectPath, OwnedObjectPath, Value, to_bytes};

/// `a{sv}`. A [`BTreeMap`] so the bytes are stable: keys are sorted.
pub type Vardict<'a> = BTreeMap<&'a str, Value<'a>>;

pub const BUS: &str = "org.freedesktop.portal.Desktop";
pub const PATH: &str = "/org/freedesktop/portal/desktop";
pub const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
pub const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
pub const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
pub const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// `AvailableSourceTypes`: share a monitor.
pub const SOURCE_MONITOR: u32 = 1;
/// `AvailableSourceTypes`: share one window.
pub const SOURCE_WINDOW: u32 = 2;

/// `AvailableDeviceTypes`.
pub const DEVICE_KEYBOARD: u32 = 1;
pub const DEVICE_POINTER: u32 = 2;

/// `Request::Response` codes.
pub const RESPONSE_OK: u32 = 0;
pub const RESPONSE_CANCELLED: u32 = 1;
pub const RESPONSE_ENDED: u32 = 2;

/// One method call the portal would receive. `body` is the D-Bus body in
/// little-endian, starting on an 8-byte boundary, which is where a message
/// body sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalCall {
    pub interface: &'static str,
    pub method: &'static str,
    pub signature: String,
    pub body: Vec<u8>,
}

/// One PipeWire stream from `Start`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub node_id: u32,
    pub source_type: Option<u32>,
    /// Compositor coordinates. Absent on a window stream.
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
    pub id: Option<String>,
    /// `pipewire-serial`, when the portal sends it.
    pub serial: Option<u64>,
}

/// A successful `Response`. `devices` is set by RemoteDesktop.Start.
#[derive(Debug, Clone, PartialEq)]
pub struct PortalResult {
    pub session_handle: Option<String>,
    pub streams: Vec<StreamInfo>,
    pub devices: Option<u32>,
    pub restore_token: Option<String>,
}

/// Escape, the shortcut [`crate::remote`] asks the user to bind.
pub const ESCAPE_SHORTCUT: &str = "escape";

fn fail(err: impl std::fmt::Display) -> String {
    format!("portal: {err}")
}

fn options<'a>(pairs: Vec<(&'a str, Value<'a>)>) -> Vardict<'a> {
    pairs.into_iter().collect()
}

fn seal(interface: &'static str, method: &'static str, body: &(impl serde::Serialize + DynamicType)) -> Result<PortalCall, String> {
    let signature = body.signature().to_string();
    let data = to_bytes(Context::new_dbus(Endian::Little, 0), body).map_err(fail)?;
    Ok(PortalCall { interface, method, signature, body: data.bytes().to_vec() })
}

fn path<'a>(text: &'a str) -> Result<ObjectPath<'a>, String> {
    ObjectPath::try_from(text).map_err(|_| format!("portal: {text:?} is not an object path"))
}

/// `:1.42` becomes `1_42`, the sender element of a request path.
pub fn sender_element(unique_name: &str) -> String {
    unique_name.trim().trim_start_matches(':').replace('.', "_")
}

pub fn request_path(unique_name: &str, token: &str) -> String {
    format!("/org/freedesktop/portal/desktop/request/{}/{token}", sender_element(unique_name))
}

pub fn session_path(unique_name: &str, token: &str) -> String {
    format!("/org/freedesktop/portal/desktop/session/{}/{token}", sender_element(unique_name))
}

fn session_options<'a>(handle_token: &'a str, session_token: &'a str) -> Vardict<'a> {
    options(vec![
        ("handle_token", Value::new(handle_token)),
        ("session_handle_token", Value::new(session_token)),
    ])
}

pub(crate) fn create_session_args<'a>(handle_token: &'a str, session_token: &'a str) -> Vardict<'a> {
    session_options(handle_token, session_token)
}

pub fn create_session(interface: &'static str, handle_token: &str, session_token: &str) -> Result<PortalCall, String> {
    seal(interface, "CreateSession", &create_session_args(handle_token, session_token))
}

pub(crate) fn select_sources_args<'a>(session: &'a str, handle_token: &'a str, source: u32) -> Result<(ObjectPath<'a>, Vardict<'a>), String> {
    Ok((
        path(session)?,
        options(vec![
            ("handle_token", Value::new(handle_token)),
            ("multiple", Value::new(false)),
            ("types", Value::new(source)),
        ]),
    ))
}

pub fn select_sources(session: &str, handle_token: &str, source: u32) -> Result<PortalCall, String> {
    seal(SCREENCAST, "SelectSources", &select_sources_args(session, handle_token, source)?)
}

pub(crate) fn select_devices_args<'a>(session: &'a str, handle_token: &'a str, types: u32) -> Result<(ObjectPath<'a>, Vardict<'a>), String> {
    Ok((path(session)?, options(vec![("handle_token", Value::new(handle_token)), ("types", Value::new(types))])))
}

pub fn select_devices(session: &str, handle_token: &str, types: u32) -> Result<PortalCall, String> {
    seal(REMOTE, "SelectDevices", &select_devices_args(session, handle_token, types)?)
}

pub(crate) fn start_args<'a>(session: &'a str, handle_token: &'a str) -> Result<(ObjectPath<'a>, &'static str, Vardict<'a>), String> {
    // No parent window: this client has no window of its own.
    Ok((path(session)?, "", options(vec![("handle_token", Value::new(handle_token))])))
}

pub fn start(interface: &'static str, session: &str, handle_token: &str) -> Result<PortalCall, String> {
    seal(interface, "Start", &start_args(session, handle_token)?)
}

pub(crate) fn open_pipewire_args<'a>(session: &'a str) -> Result<(ObjectPath<'a>, Vardict<'a>), String> {
    Ok((path(session)?, options(Vec::new())))
}

pub fn open_pipewire(session: &str) -> Result<PortalCall, String> {
    seal(SCREENCAST, "OpenPipeWireRemote", &open_pipewire_args(session)?)
}

fn notify_options<'a>() -> Vardict<'a> {
    options(Vec::new())
}

pub(crate) fn notify_motion_absolute_args<'a>(
    session: &'a str,
    stream: u32,
    x: f64,
    y: f64,
) -> Result<(ObjectPath<'a>, Vardict<'a>, u32, f64, f64), String> {
    Ok((path(session)?, notify_options(), stream, x, y))
}

pub fn notify_motion_absolute(session: &str, stream: u32, x: f64, y: f64) -> Result<PortalCall, String> {
    seal(REMOTE, "NotifyPointerMotionAbsolute", &notify_motion_absolute_args(session, stream, x, y)?)
}

pub(crate) fn notify_button_args<'a>(session: &'a str, button: i32, state: u32) -> Result<(ObjectPath<'a>, Vardict<'a>, i32, u32), String> {
    Ok((path(session)?, notify_options(), button, state))
}

pub fn notify_button(session: &str, button: i32, state: u32) -> Result<PortalCall, String> {
    seal(REMOTE, "NotifyPointerButton", &notify_button_args(session, button, state)?)
}

pub(crate) fn notify_axis_args<'a>(session: &'a str, axis: u32, steps: i32) -> Result<(ObjectPath<'a>, Vardict<'a>, u32, i32), String> {
    Ok((path(session)?, notify_options(), axis, steps))
}

pub fn notify_axis(session: &str, axis: u32, steps: i32) -> Result<PortalCall, String> {
    seal(REMOTE, "NotifyPointerAxisDiscrete", &notify_axis_args(session, axis, steps)?)
}

pub(crate) fn notify_keycode_args<'a>(session: &'a str, keycode: i32, state: u32) -> Result<(ObjectPath<'a>, Vardict<'a>, i32, u32), String> {
    Ok((path(session)?, notify_options(), keycode, state))
}

pub fn notify_keycode(session: &str, keycode: i32, state: u32) -> Result<PortalCall, String> {
    seal(REMOTE, "NotifyKeyboardKeycode", &notify_keycode_args(session, keycode, state)?)
}

pub(crate) fn notify_keysym_args<'a>(session: &'a str, keysym: i32, state: u32) -> Result<(ObjectPath<'a>, Vardict<'a>, i32, u32), String> {
    Ok((path(session)?, notify_options(), keysym, state))
}

pub fn notify_keysym(session: &str, keysym: i32, state: u32) -> Result<PortalCall, String> {
    seal(REMOTE, "NotifyKeyboardKeysym", &notify_keysym_args(session, keysym, state)?)
}

/// Bind Escape. The portal shows the shortcut dialog; the id is what
/// `Activated` sends back.
pub fn bind_escape(session: &str, handle_token: &str) -> Result<PortalCall, String> {
    let shortcut = (
        ESCAPE_SHORTCUT,
        options(vec![
            ("description", Value::new("Stop Freefall")),
            ("preferred_trigger", Value::new("Escape")),
        ]),
    );
    let body = (path(session)?, vec![shortcut], "", options(vec![("handle_token", Value::new(handle_token))]));
    seal(SHORTCUTS, "BindShortcuts", &body)
}

/// `Activated` body: session, shortcut id, timestamp, options.
pub fn parse_activated(body: &[u8]) -> Result<(String, String), String> {
    let data = Data::new(body, Context::new_dbus(Endian::Little, 0));
    let ((session, shortcut, _timestamp, _options), _): ((OwnedObjectPath, String, u64, BTreeMap<String, Value>), usize) =
        data.deserialize().map_err(fail)?;
    Ok((session.to_string(), shortcut))
}

fn u32_of(value: &Value<'_>) -> Option<u32> {
    u32::try_from(value).ok().or_else(|| i32::try_from(value).ok().and_then(|n| u32::try_from(n).ok()))
}

fn i32_of(value: &Value<'_>) -> Option<i32> {
    i32::try_from(value).ok().or_else(|| u32::try_from(value).ok().and_then(|n| i32::try_from(n).ok()))
}

fn u64_of(value: &Value<'_>) -> Option<u64> {
    u64::try_from(value).ok().or_else(|| u32::try_from(value).ok().map(u64::from))
}

fn text_of(value: &Value<'_>) -> Option<String> {
    match value {
        Value::Str(text) => Some(text.as_str().to_string()),
        Value::ObjectPath(path) => Some(path.as_str().to_string()),
        _ => None,
    }
}

fn pair_of(value: &Value<'_>) -> Option<(i32, i32)> {
    let Value::Structure(fields) = value else { return None };
    let fields = fields.fields();
    if fields.len() != 2 {
        return None;
    }
    Some((i32_of(&fields[0])?, i32_of(&fields[1])?))
}

fn stream_props(value: &Value<'_>) -> StreamInfo {
    let mut info = StreamInfo { node_id: 0, source_type: None, position: None, size: None, id: None, serial: None };
    let Value::Dict(dict) = value else { return info };
    if let Ok(Some(value)) = dict.get::<_, Value<'_>>(&"source_type") {
        info.source_type = u32_of(&value);
    }
    if let Ok(Some(value)) = dict.get::<_, Value<'_>>(&"position") {
        info.position = pair_of(&value);
    }
    if let Ok(Some(value)) = dict.get::<_, Value<'_>>(&"size") {
        info.size = pair_of(&value);
    }
    if let Ok(Some(value)) = dict.get::<_, Value<'_>>(&"id") {
        info.id = text_of(&value);
    }
    if let Ok(Some(value)) = dict.get::<_, Value<'_>>(&"pipewire-serial") {
        info.serial = u64_of(&value);
    }
    info
}

fn one_stream(value: &Value<'_>) -> Option<StreamInfo> {
    let Value::Structure(fields) = value else { return None };
    let fields = fields.fields();
    if fields.len() < 2 {
        return None;
    }
    let mut info = stream_props(&fields[1]);
    info.node_id = u32_of(&fields[0])?;
    Some(info)
}

fn streams_of(value: &Value<'_>) -> Result<Vec<StreamInfo>, String> {
    let Value::Array(items) = value else {
        return Err("portal: streams are not an array".into());
    };
    let mut out = Vec::new();
    for item in items.iter() {
        let Some(stream) = one_stream(item) else {
            return Err("portal: a stream is not a node id and properties".into());
        };
        out.push(stream);
    }
    Ok(out)
}

/// The `Response` signal body `(ua{sv})`. A cancel or an unexpected end is an
/// error: the user did not grant the session, so nothing is captured or posted.
pub fn parse_response(body: &[u8]) -> Result<PortalResult, String> {
    let data = Data::new(body, Context::new_dbus(Endian::Little, 0));
    let ((code, results), _): ((u32, BTreeMap<String, Value>), usize) = data.deserialize().map_err(fail)?;
    match code {
        RESPONSE_OK => {}
        RESPONSE_CANCELLED => return Err("portal: the user declined".into()),
        RESPONSE_ENDED => return Err("portal: the session ended".into()),
        other => return Err(format!("portal: response {other}")),
    }
    let mut parsed = PortalResult { session_handle: None, streams: Vec::new(), devices: None, restore_token: None };
    if let Some(value) = results.get("session_handle") {
        parsed.session_handle = text_of(value);
    }
    if let Some(value) = results.get("streams") {
        parsed.streams = streams_of(value)?;
    }
    if let Some(value) = results.get("devices") {
        parsed.devices = u32_of(value);
    }
    if let Some(value) = results.get("restore_token") {
        parsed.restore_token = text_of(value);
    }
    Ok(parsed)
}

#[derive(zbus::zvariant::SerializeDict, zbus::zvariant::Type)]
#[zvariant(signature = "a{sv}")]
struct StreamProps<'a> {
    source_type: Option<u32>,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    id: Option<&'a str>,
    #[zvariant(rename = "pipewire-serial")]
    pipewire_serial: Option<u64>,
}

#[derive(serde::Serialize, zbus::zvariant::Type)]
struct StreamEntry<'a> {
    node_id: u32,
    props: StreamProps<'a>,
}

#[derive(zbus::zvariant::SerializeDict, zbus::zvariant::Type)]
#[zvariant(signature = "a{sv}")]
struct StartResults<'a> {
    session_handle: Option<&'a str>,
    devices: Option<u32>,
    restore_token: Option<&'a str>,
    streams: Option<Vec<StreamEntry<'a>>>,
}

/// A `Response` body, so a test can stand in for the portal.
pub fn response_body(result: &PortalResult) -> Result<Vec<u8>, String> {
    let streams: Vec<StreamEntry<'_>> = result
        .streams
        .iter()
        .map(|stream| StreamEntry {
            node_id: stream.node_id,
            props: StreamProps {
                source_type: stream.source_type,
                position: stream.position,
                size: stream.size,
                id: stream.id.as_deref(),
                pipewire_serial: stream.serial,
            },
        })
        .collect();
    let results = StartResults {
        session_handle: result.session_handle.as_deref(),
        devices: result.devices,
        restore_token: result.restore_token.as_deref(),
        streams: (!streams.is_empty()).then_some(streams),
    };
    let data = to_bytes(Context::new_dbus(Endian::Little, 0), &(RESPONSE_OK, results)).map_err(fail)?;
    Ok(data.bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(body: &[u8]) -> (u32, bool, String) {
        let owned = body.to_vec();
        let data = Data::new(&owned, Context::new_dbus(Endian::Little, 0));
        let ((_, dict), _): ((ObjectPath, BTreeMap<String, Value>), _) = data.deserialize().unwrap();
        let types = u32::try_from(dict.get("types").unwrap()).unwrap();
        let multiple = bool::try_from(dict.get("multiple").unwrap()).unwrap();
        let token = text_of(dict.get("handle_token").unwrap()).unwrap();
        (types, multiple, token)
    }

    #[test]
    fn screencast_selects_a_monitor_or_one_window() {
        let session = "/org/freedesktop/portal/desktop/session/1_7/freefall";
        let monitor = select_sources(session, "h1", SOURCE_MONITOR).unwrap();
        assert_eq!((monitor.interface, monitor.method, monitor.signature.as_str()), (SCREENCAST, "SelectSources", "(oa{sv})"));
        let (types, multiple, token) = selected(&monitor.body);
        assert_eq!(types, SOURCE_MONITOR);
        assert!(!multiple);
        assert_eq!(token, "h1");

        let window = select_sources(session, "h2", SOURCE_WINDOW).unwrap();
        let (types, _, _) = selected(&window.body);
        assert_eq!(types, SOURCE_WINDOW);
        assert_ne!(types, SOURCE_MONITOR);
    }

    #[test]
    fn a_click_is_the_evdev_button_and_the_request_path_uses_the_sender() {
        assert_eq!(sender_element(":1.42"), "1_42");
        assert_eq!(
            request_path(":1.42", "h1"),
            "/org/freedesktop/portal/desktop/request/1_42/h1"
        );
        assert_eq!(
            session_path(":1.42", "s1"),
            "/org/freedesktop/portal/desktop/session/1_42/s1"
        );

        // `/s`, an empty options dict, button 0x110 down. The array of dict
        // entries is aligned to 8, which this path already is.
        let call = notify_button("/s", 0x110, 1).unwrap();
        assert_eq!((call.interface, call.method, call.signature.as_str()), (REMOTE, "NotifyPointerButton", "(oa{sv}iu)"));
        // Path `/s`, then an empty `a{sv}`. The dict-entry alignment is 8, so
        // the zero length is followed by 4 bytes of padding before the button.
        assert_eq!(
            call.body,
            vec![
                0x02, 0x00, 0x00, 0x00, b'/', b's', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x01,
                0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            ]
        );

        let up = notify_keycode("/s", 30, 0).unwrap();
        assert_eq!(up.method, "NotifyKeyboardKeycode");
        assert_eq!(&up.body[up.body.len() - 8..], &[30, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_start_response_lists_the_stream_and_a_cancel_is_declined() {
        let body = response_body(&PortalResult {
            session_handle: Some("/org/freedesktop/portal/desktop/session/1_7/freefall".into()),
            streams: vec![StreamInfo {
                node_id: 7,
                source_type: Some(SOURCE_MONITOR),
                position: Some((0, 10)),
                size: Some((8, 6)),
                id: Some("screen".into()),
                serial: Some(99),
            }],
            devices: Some(DEVICE_KEYBOARD | DEVICE_POINTER),
            restore_token: None,
        })
        .unwrap();
        let parsed = parse_response(&body).unwrap();
        assert_eq!(parsed.session_handle.as_deref(), Some("/org/freedesktop/portal/desktop/session/1_7/freefall"));
        assert_eq!(parsed.devices, Some(DEVICE_KEYBOARD | DEVICE_POINTER));
        assert_eq!(parsed.streams.len(), 1);
        assert_eq!(parsed.streams[0].node_id, 7);
        assert_eq!(parsed.streams[0].source_type, Some(SOURCE_MONITOR));
        assert_eq!(parsed.streams[0].position, Some((0, 10)));
        assert_eq!(parsed.streams[0].size, Some((8, 6)));
        assert_eq!(parsed.streams[0].id.as_deref(), Some("screen"));
        assert_eq!(parsed.streams[0].serial, Some(99));

        let data = Data::new(vec![1u8, 0, 0, 0, 0, 0, 0, 0], Context::new_dbus(Endian::Little, 0));
        // code 1 and an empty dict. The empty array is 4 bytes; pad the code's
        // following dict to 8 first, so this hand build is: u32 1, pad 4, u32 0.
        let _ = data;
        let mut declined = Vec::new();
        declined.extend_from_slice(&1u32.to_le_bytes());
        declined.extend_from_slice(&[0, 0, 0, 0]); // pad to 8 for the dict array
        declined.extend_from_slice(&0u32.to_le_bytes());
        let err = parse_response(&declined).unwrap_err();
        assert!(err.contains("declined"), "{err}");
        assert!(!err.contains("not built"), "{err}");
    }

    #[test]
    fn escape_is_the_shortcut_that_comes_back_activated() {
        let call = bind_escape("/org/freedesktop/portal/desktop/session/1_7/freefall", "h9").unwrap();
        assert_eq!((call.interface, call.method), (SHORTCUTS, "BindShortcuts"));
        assert!(call.signature.starts_with("(oa(sa{sv})"));
        let text = String::from_utf8_lossy(&call.body);
        assert!(text.contains("escape"), "{text}");
        assert!(text.contains("Escape"), "{text}");

        let body = (
            ObjectPath::try_from("/org/freedesktop/portal/desktop/session/1_7/freefall").unwrap(),
            ESCAPE_SHORTCUT,
            10u64,
            options(Vec::new()),
        );
        let data = to_bytes(Context::new_dbus(Endian::Little, 0), &body).unwrap();
        let (session, shortcut) = parse_activated(data.bytes()).unwrap();
        assert!(session.ends_with("/freefall"));
        assert_eq!(shortcut, ESCAPE_SHORTCUT);
    }
}
