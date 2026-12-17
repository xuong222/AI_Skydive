//! Client <-> brain wire contract, v1. The source of truth is
//! `protocol/freefall-protocol.v1.json`; `clients/core/tests/spec.rs` checks this file
//! against it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SESSION_PATH: &str = "/v1/session";
pub const DEFAULT_BRAIN_URL: &str = "ws://127.0.0.1:8765/v1/session";

pub mod ev {
    // client -> brain
    pub const SESSION_CREATE: &str = "session.create";
    pub const INPUT_TEXT_APPEND: &str = "input.text.append";
    pub const INPUT_AUDIO_END: &str = "input.audio.end";
    pub const COMMAND_RESULTS: &str = "computer.command.results";
    pub const INPUT_NACK: &str = "computer.input.nack";
    pub const TASK_ACTIVATE: &str = "task.activate";
    pub const TASK_DISMISS: &str = "task.dismiss";
    pub const TASK_FINISH: &str = "task.finish";
    pub const CONFIRM_REPLY: &str = "confirm.reply";
    pub const CLIENT_STATE: &str = "client.state";
    pub const FRAME_META: &str = "media.frame.meta";
    pub const LIVE_START: &str = "live.start";
    pub const LIVE_STOP: &str = "live.stop";
    pub const AX_RESULT: &str = "ax.result";
    pub const AX_ELEMENTS: &str = "ax.elements";
    // brain -> client
    pub const SESSION_CREATED: &str = "session.created";
    pub const LABEL_UPDATED: &str = "computer.label.updated";
    pub const COMMANDS: &str = "computer.commands";
    pub const SAFETY_STARTED: &str = "computer.safety.started";
    pub const SAFETY_FINISHED: &str = "computer.safety.finished";
    pub const CONFIRM_REQUEST: &str = "confirm.request";
    pub const INK_DRAW: &str = "ink.draw";
    pub const SAY: &str = "say";
    pub const TASK_UPDATED: &str = "task.updated";
    pub const CLOCK_REPORT: &str = "clock.report";
    pub const ERROR: &str = "error";
    pub const LIVE_STATE: &str = "live.state";
    pub const LIVE_TRANSCRIPT: &str = "live.transcript";
    pub const LIVE_ACTIVITY: &str = "live.activity";
    pub const AX_QUERY: &str = "ax.query";
}

pub const CLIENT_TO_BRAIN: [&str; 15] = [
    ev::SESSION_CREATE, ev::INPUT_TEXT_APPEND, ev::INPUT_AUDIO_END, ev::COMMAND_RESULTS, ev::INPUT_NACK,
    ev::TASK_ACTIVATE, ev::TASK_DISMISS, ev::TASK_FINISH, ev::CONFIRM_REPLY, ev::CLIENT_STATE, ev::FRAME_META,
    ev::LIVE_START, ev::LIVE_STOP, ev::AX_RESULT, ev::AX_ELEMENTS,
];
pub const BRAIN_TO_CLIENT: [&str; 15] = [
    ev::SESSION_CREATED, ev::LABEL_UPDATED, ev::COMMANDS, ev::SAFETY_STARTED, ev::SAFETY_FINISHED,
    ev::CONFIRM_REQUEST, ev::INK_DRAW, ev::SAY, ev::TASK_UPDATED, ev::CLOCK_REPORT, ev::ERROR, ev::LIVE_STATE,
    ev::LIVE_TRANSCRIPT, ev::LIVE_ACTIVITY, ev::AX_QUERY,
];

/// Capabilities a client may list on `session.create`. `ax.elements` is sent
/// only when a target app is bound. The window also lists `live` and
/// `voice.out`; a headless run does not.
pub const CAPABILITIES: [&str; 4] = ["ax.query", "ax.elements", "live", "voice.out"];

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Plan every event, post nothing. The default.
    #[default]
    DryRun,
    /// Act on the bound target app only, without the user's pointer.
    Background,
    /// Post real input; needs explicit drive consent.
    Drive,
    /// Explain, point and draw. Acting commands are refused.
    Guide,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Background => "background",
            Mode::Drive => "drive",
            Mode::Guide => "guide",
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "dry-run" => Some(Mode::DryRun),
            "background" => Some(Mode::Background),
            "drive" => Some(Mode::Drive),
            "guide" => Some(Mode::Guide),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default)]
    pub ts: f64,
    pub data: Value,
}

// ------------------------------------------------------------------ client -> brain

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub scale: f64,
    pub origin: [f64; 2],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionCreate {
    pub client: String,
    pub displays: Vec<DisplayInfo>,
    pub modes: Vec<Mode>,
    pub mode: Mode,
    pub input_backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_app: Option<String>,
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FrameMeta {
    pub seq: u32,
    pub width: u32,
    pub height: u32,
    pub display: u32,
    pub scale: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_rect: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<[f64; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<u32>,
}

/// `live.start`. No provider: the brain uses the one it was started with.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct LiveStart {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Completion outcome on `computer.command.results`. Absent on older clients
/// and on explicit failures. `accepted` is only a preliminary ack; this client
/// answers after the action finishes, so it sends `succeeded` or `unverified`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CommandStatus {
    Accepted,
    Succeeded,
    Unverified,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandResult {
    pub cmd_id: String,
    pub ok: bool,
    pub at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
    /// Omitted when the client has no completion outcome to add. Present only
    /// with `ok: true` and no `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<CommandStatus>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandResults {
    pub results: Vec<CommandResult>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NackScope {
    UserInput,
    Escape,
    Permission,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct InputNack {
    pub scope: NackScope,
    pub cmd_ids: Vec<String>,
    pub released: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmReply {
    pub confirm_id: String,
    pub approved: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClientState {
    pub held: Vec<String>,
    /// The target's name when it is frontmost, else null: never another app's name.
    pub frontmost_app: Option<String>,
    pub pointer: Point,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct AxElement {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `Some(false)` for a disabled element; omitted when enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxElements {
    pub table: String,
    pub frame_seq: u32,
    pub frame: [u32; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<AxElement>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unchanged: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxResult {
    pub query_id: String,
    pub app: Option<String>,
    pub elements: Vec<AxElement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<[u32; 2]>,
}

// ------------------------------------------------------------------ brain -> client

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionCreated {
    pub session: String,
    pub brain: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub decider: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LabelUpdated {
    pub label: String,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub display: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ElementRef {
    pub table: String,
    pub n: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireCommand {
    pub cmd_id: String,
    pub line: String,
    #[serde(default)]
    pub seq: Option<u32>,
    #[serde(default)]
    pub frame_seq: Option<u32>,
    #[serde(default)]
    pub mode: Option<Mode>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub element: Option<ElementRef>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Commands {
    pub cmds: Vec<WireCommand>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmRequest {
    pub confirm_id: String,
    #[serde(default)]
    pub cmd_id: Option<String>,
    pub summary: String,
    pub countdown_s: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Say {
    pub text: String,
}

/// One ink mark from the brain. `params` is the shape's own object.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct InkDraw {
    pub shape: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ErrorEvent {
    pub code: String,
    pub message: String,
}

/// `live.state`. `on` is whether the brain's live session is running.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveState {
    pub on: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `live.transcript`. `role` is `user` or `agent`. `text` is the words so far,
/// not a delta. `is_final` is the brain's `final` flag.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveTranscript {
    pub role: String,
    pub text: String,
    #[serde(default, rename = "final", skip_serializing_if = "Option::is_none")]
    pub is_final: Option<bool>,
}

/// `live.activity`. `interrupted` is the agent being talked over.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveActivity {
    pub who: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxQuery {
    pub query_id: String,
    #[serde(default)]
    pub app: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TaskUpdated {
    pub task_id: Value,
    pub state: String,
    pub title: String,
    #[serde(default, deserialize_with = "opt_string_list")]
    pub notes: Option<Vec<String>>,
}

/// Present `notes` is a string or an array of strings. A missing field stays `None`
/// through serde `default` and does not call this function.
fn opt_string_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    let value = Value::deserialize(deserializer)?;
    let bad = || Error::custom("notes must be a string or an array of strings");
    match value {
        Value::String(text) => Ok(Some(vec![text])),
        Value::Array(items) => {
            let mut notes = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => notes.push(text),
                    _ => return Err(bad()),
                }
            }
            Ok(Some(notes))
        }
        _ => Err(bad()),
    }
}

/// `computer.safety.started` and `computer.safety.finished`.
/// A start often carries only `cmd_id`. `outcome` is `allow`, `confirm`, or `block`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SafetyEvent {
    pub cmd_id: String,
    #[serde(default)]
    pub risk: Option<f64>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

impl SafetyEvent {
    /// The words to show when the brain blocked the command. None otherwise.
    pub fn block_reason(&self) -> Option<&str> {
        if self.outcome.as_deref() != Some("block") {
            return None;
        }
        Some(self.reason.as_deref().filter(|reason| !reason.is_empty()).unwrap_or("blocked for safety"))
    }
}

/// `clock.report`: the six clocks of one command, in milliseconds.
/// None when that clock was not measured.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClockReport {
    pub cmd_id: String,
    #[serde(default)]
    pub obs: Option<f64>,
    #[serde(default)]
    pub net: Option<f64>,
    #[serde(default)]
    pub inf: Option<f64>,
    #[serde(default)]
    pub line: Option<f64>,
    #[serde(default)]
    pub disp: Option<f64>,
    #[serde(default)]
    pub app: Option<f64>,
    #[serde(default)]
    pub fb: Option<f64>,
}

impl ClockReport {
    /// One headless line. Clocks that were not measured are left out.
    pub fn summary(&self) -> String {
        let mut text = format!("clock {}", self.cmd_id);
        for (name, value) in [
            ("obs", self.obs),
            ("net", self.net),
            ("inf", self.inf),
            ("line", self.line),
            ("disp", self.disp),
            ("app", self.app),
            ("fb", self.fb),
        ] {
            if let Some(value) = value {
                text.push_str(&format!(" {name}={value}"));
            }
        }
        text
    }
}

/// A decoded brain event. A known event with no client action stays `Other`.
#[derive(Debug, Clone, PartialEq)]
pub enum BrainEvent {
    SessionCreated(SessionCreated),
    Label(LabelUpdated),
    Commands(Commands),
    ConfirmRequest(ConfirmRequest),
    Say(Say),
    Ink(InkDraw),
    Error(ErrorEvent),
    AxQuery(AxQuery),
    TaskUpdated(TaskUpdated),
    LiveState(LiveState),
    LiveTranscript(LiveTranscript),
    LiveActivity(LiveActivity),
    SafetyStarted(SafetyEvent),
    SafetyFinished(SafetyEvent),
    Clock(ClockReport),
    Other(String),
}

impl BrainEvent {
    pub fn parse(text: &str) -> Result<BrainEvent, String> {
        let env: Envelope = serde_json::from_str(text).map_err(|e| format!("bad envelope: {e}"))?;
        fn data<T: serde::de::DeserializeOwned>(env: &Envelope) -> Result<T, String> {
            serde_json::from_value(env.data.clone()).map_err(|e| format!("bad {} data: {e}", env.kind))
        }
        Ok(match env.kind.as_str() {
            ev::SESSION_CREATED => BrainEvent::SessionCreated(data(&env)?),
            ev::LABEL_UPDATED => BrainEvent::Label(data(&env)?),
            ev::COMMANDS => BrainEvent::Commands(data(&env)?),
            ev::CONFIRM_REQUEST => BrainEvent::ConfirmRequest(data(&env)?),
            ev::SAY => BrainEvent::Say(data(&env)?),
            ev::INK_DRAW => BrainEvent::Ink(data(&env)?),
            ev::ERROR => BrainEvent::Error(data(&env)?),
            ev::AX_QUERY => BrainEvent::AxQuery(data(&env)?),
            ev::TASK_UPDATED => BrainEvent::TaskUpdated(data(&env)?),
            ev::LIVE_STATE => BrainEvent::LiveState(data(&env)?),
            ev::LIVE_TRANSCRIPT => BrainEvent::LiveTranscript(data(&env)?),
            ev::LIVE_ACTIVITY => BrainEvent::LiveActivity(data(&env)?),
            ev::SAFETY_STARTED => BrainEvent::SafetyStarted(data(&env)?),
            ev::SAFETY_FINISHED => BrainEvent::SafetyFinished(data(&env)?),
            ev::CLOCK_REPORT => BrainEvent::Clock(data(&env)?),
            other if BRAIN_TO_CLIENT.contains(&other) => BrainEvent::Other(other.to_string()),
            other => return Err(format!("unknown event {other}")),
        })
    }
}

/// One client envelope as JSON text.
pub fn encode(kind: &str, session: Option<&str>, ts: f64, id: u64, data: &impl Serialize) -> String {
    let env = Envelope {
        kind: kind.to_string(),
        id: Some(format!("evt_{id:016x}")),
        session: session.map(str::to_string),
        ts,
        data: serde_json::to_value(data).expect("payload serializes"),
    };
    serde_json::to_string(&env).expect("envelope serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn modes_use_wire_names() {
        assert_eq!(serde_json::to_string(&Mode::DryRun).unwrap(), "\"dry-run\"");
        assert_eq!(serde_json::to_string(&Mode::Guide).unwrap(), "\"guide\"");
        assert_eq!(Mode::parse("drive"), Some(Mode::Drive));
        assert_eq!(Mode::parse("guide"), Some(Mode::Guide));
        assert_eq!(Mode::default(), Mode::DryRun);
    }

    #[test]
    fn parses_commands_and_rejects_unknown_events() {
        let text = r#"{"type":"computer.commands","id":"e","session":"s","ts":1,
            "data":{"cmds":[{"cmd_id":"c1","line":"click 10 20","seq":3,"frame_seq":3,"mode":"dry-run",
            "target":{"x":10,"y":20,"display":1}}]}}"#;
        match BrainEvent::parse(text).unwrap() {
            BrainEvent::Commands(c) => {
                assert_eq!(c.cmds[0].mode, Some(Mode::DryRun));
                assert_eq!(c.cmds[0].target.unwrap().display, Some(1));
            }
            other => panic!("{other:?}"),
        }
        let accepted = CommandResult {
            cmd_id: "0003".into(),
            ok: true,
            at: 1.5,
            error: None,
            observed: None,
            status: Some(CommandStatus::Accepted),
        };
        let wire = serde_json::to_value(&accepted).unwrap();
        assert_eq!(wire["ok"], json!(true));
        assert_eq!(wire["status"], json!("accepted"));
        assert!(wire.get("error").is_none());
        let omitted = CommandResult { status: None, ok: false, error: Some("stale_target".into()), ..accepted };
        assert!(serde_json::to_value(&omitted).unwrap().get("status").is_none());
        assert!(BrainEvent::parse(r#"{"type":"nope","data":{}}"#).is_err());
    }

    #[test]
    fn clock_and_safety_events_keep_their_fields() {
        match BrainEvent::parse(
            r#"{"type":"clock.report","data":{"cmd_id":"0001","obs":12.5,"net":1.0,"inf":300.0,"line":20.0,"disp":3.0,"app":null,"fb":null}}"#,
        )
        .unwrap()
        {
            BrainEvent::Clock(clock) => {
                assert_eq!(clock.cmd_id, "0001");
                assert_eq!(clock.obs, Some(12.5));
                assert_eq!(clock.app, None);
                assert_eq!(clock.summary(), "clock 0001 obs=12.5 net=1 inf=300 line=20 disp=3");
            }
            other => panic!("{other:?}"),
        }
        match BrainEvent::parse(r#"{"type":"computer.safety.started","data":{"cmd_id":"0001"}}"#).unwrap() {
            BrainEvent::SafetyStarted(event) => {
                assert_eq!(event.cmd_id, "0001");
                assert!(event.outcome.is_none() && event.block_reason().is_none());
            }
            other => panic!("{other:?}"),
        }
        match BrainEvent::parse(
            r#"{"type":"computer.safety.finished","data":{"cmd_id":"0001","risk":0.1,"outcome":"allow","reason":"low risk"}}"#,
        )
        .unwrap()
        {
            BrainEvent::SafetyFinished(event) => {
                assert_eq!(event.outcome.as_deref(), Some("allow"));
                assert_eq!(event.risk, Some(0.1));
                assert_eq!(event.reason.as_deref(), Some("low risk"));
                assert!(event.block_reason().is_none());
            }
            other => panic!("{other:?}"),
        }
        match BrainEvent::parse(r#"{"type":"computer.safety.finished","data":{"cmd_id":"0001","outcome":"block","reason":null}}"#)
            .unwrap()
        {
            BrainEvent::SafetyFinished(event) => assert_eq!(event.block_reason(), Some("blocked for safety")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn live_events_decode_instead_of_being_ignored() {
        match BrainEvent::parse(
            r#"{"type":"live.transcript","id":"e","session":"s","ts":1,"data":{"role":"user","text":"search for Jev","final":false}}"#,
        )
        .unwrap()
        {
            BrainEvent::LiveTranscript(t) => {
                assert_eq!(t.role, "user");
                assert_eq!(t.text, "search for Jev");
                assert_eq!(t.is_final, Some(false));
            }
            other => panic!("transcript was not decoded: {other:?}"),
        }
        match BrainEvent::parse(
            r#"{"type":"live.state","data":{"on":true,"provider":"fake-live","fps":1,"audio_rate":24000}}"#,
        )
        .unwrap()
        {
            BrainEvent::LiveState(s) => {
                assert!(s.on);
                assert_eq!(s.provider.as_deref(), Some("fake-live"));
                assert_eq!(s.fps, Some(1.0));
                assert_eq!(s.audio_rate, Some(24000));
                assert!(s.error.is_none());
            }
            other => panic!("state was not decoded: {other:?}"),
        }
        match BrainEvent::parse(
            r#"{"type":"live.state","data":{"on":false,"provider":"fake-live","error":"cannot start the live session"}}"#,
        )
        .unwrap()
        {
            BrainEvent::LiveState(s) => {
                assert!(!s.on);
                assert_eq!(s.error.as_deref(), Some("cannot start the live session"));
                assert!(s.fps.is_none() && s.audio_rate.is_none());
            }
            other => panic!("state was not decoded: {other:?}"),
        }
        match BrainEvent::parse(r#"{"type":"live.activity","data":{"who":"agent","active":false,"interrupted":true}}"#)
            .unwrap()
        {
            BrainEvent::LiveActivity(a) => {
                assert_eq!(a.who, "agent");
                assert!(!a.active);
                assert_eq!(a.interrupted, Some(true));
            }
            other => panic!("activity was not decoded: {other:?}"),
        }
        match BrainEvent::parse(r#"{"type":"live.activity","data":{"who":"user","active":true}}"#).unwrap() {
            BrainEvent::LiveActivity(a) => assert!(a.interrupted.is_none()),
            other => panic!("activity was not decoded: {other:?}"),
        }
        assert_eq!(serde_json::to_value(LiveStart::default()).unwrap(), json!({}));
        assert_eq!(
            serde_json::to_value(LiveStart { provider: Some("gemini-live:gemini-4-live".into()) }).unwrap()["provider"],
            json!("gemini-live:gemini-4-live")
        );
    }

    #[test]
    fn task_updated_notes_parse_as_string_or_string_array() {
        fn parse_task(data: &str) -> Result<BrainEvent, String> {
            BrainEvent::parse(&format!(r#"{{"type":"task.updated","data":{data}}}"#))
        }
        let notes = |data: &str| match parse_task(data).unwrap() {
            BrainEvent::TaskUpdated(updated) => updated.notes,
            other => panic!("{other:?}"),
        };

        assert_eq!(
            notes(r#"{"task_id":1,"state":"active","title":"show me a dry run"}"#),
            None
        );
        assert_eq!(
            notes(r#"{"task_id":1,"state":"active","title":"show me a dry run","notes":"one"}"#),
            Some(vec!["one".to_string()])
        );
        assert_eq!(
            notes(r#"{"task_id":1,"state":"active","title":"show me a dry run","notes":["finished"]}"#),
            Some(vec!["finished".to_string()])
        );
        assert_eq!(
            notes(r#"{"task_id":1,"state":"active","title":"show me a dry run","notes":[]}"#),
            Some(vec![])
        );
        assert!(parse_task(r#"{"task_id":1,"state":"active","title":"show me a dry run","notes":1}"#).is_err());
    }
}
