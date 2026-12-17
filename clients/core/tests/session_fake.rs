//! A whole client session against a scripted brain in memory, with the fake
//! OS backends. Nothing on this machine is captured or touched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, Frame, FrameDiff, InputNotice};
use freefall_client_core::fakes::{self, AxGate, AxHold, FakeHandles};
use freefall_client_core::session::UiNote;
use freefall_client_core::media;
use freefall_client_core::privacy::{AxNode, CapturePlan, CaptureScope, TargetBinding, WindowInfo};
use freefall_client_core::protocol::*;
use freefall_client_core::safety::{ConfirmPolicy, Decision, UserEvent, UserEventKind};
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{Client, ClientConfig};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    /// The next text event from the client (binary frames are returned as `media`).
    fn next(&mut self) -> (String, Value) {
        match self.0.recv(T).unwrap().expect("client sent nothing") {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                (v["type"].as_str().unwrap().to_string(), v["data"].clone())
            }
            Incoming::Binary(b) => {
                let (kind, _, seq, _) = media::decode(&b).unwrap();
                ("media".into(), json!({"kind": kind as u8, "seq": seq}))
            }
            Incoming::Closed => panic!("closed"),
        }
    }
    fn expect(&mut self, kind: &str) -> Value {
        let (k, d) = self.next();
        assert_eq!(k, kind, "{d}");
        d
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

fn session(mode: Mode, private: bool) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(private.then_some(APP));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = mode;
    if private {
        cfg.scope = CaptureScope::Private { display: 1, binding: APP, name: "FixtureApp".into() };
    }
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    assert_eq!(create["mode"], json!(mode.as_str()));
    (c, brain, handles)
}

fn command(brain: &mut Brain, c: &mut Client<MemTransport>, cmds: Value) -> Vec<Value> {
    brain.say("computer.commands", json!({ "cmds": cmds }));
    c.pump(T).unwrap();
    c.finish_accessibility().unwrap();
    brain.expect("computer.command.results")["results"].as_array().unwrap().clone()
}

/// One capture, then publish the element table the worker read for it.
fn capture(c: &mut Client<MemTransport>) -> bool {
    let sent = c.capture_once().unwrap();
    c.finish_accessibility().unwrap();
    sent
}

fn button(title: &str, rect: [i64; 4], enabled: bool) -> AxNode {
    AxNode { role: "button".into(), title: Some(title.into()), enabled, owner: Some(APP), rect, ..Default::default() }
}

#[test]
fn full_screen_dry_run_plans_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(capture(&mut c));
    assert_eq!(brain.expect("media")["seq"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!((meta["width"].clone(), meta.get("region")), (json!(1280), None));
    assert!(brain.idle(), "no element table without a bound target");
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"},
        {"cmd_id": "c2", "line": "type \"hello\"", "frame_seq": 1, "mode": "dry-run"},
        {"cmd_id": "c3", "line": "say \"hi\"", "frame_seq": 1, "mode": "dry-run"},
        {"cmd_id": "c4", "line": "click 640 360", "frame_seq": 99, "mode": "dry-run"},
        {"cmd_id": "c5", "line": "click 640 360", "frame_seq": 1, "mode": "drive"},
        {"cmd_id": "c6", "line": "press #1", "frame_seq": 1, "mode": "dry-run", "element": {"table": "t1", "n": 1}},
        {"cmd_id": "c7", "line": "point \"the button\"", "frame_seq": 1, "mode": "dry-run"},
        {"cmd_id": "c8", "line": "wait 10", "frame_seq": 1, "mode": "dry-run"},
    ]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["status"], json!("unverified"));
    assert!(r[0].get("error").is_none());
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(r[0]["observed"]["planned"], json!(["mouse_move 640.5 360.5", "mouse_down left", "mouse_up left"]));
    assert_eq!(r[1]["status"], json!("unverified"));
    assert_eq!(r[1]["observed"]["planned"], json!(["unicode 5 chars"]));
    assert_eq!(r[2]["observed"]["via"], json!("noop"));
    assert_eq!(r[2]["status"], json!("succeeded"));
    assert_eq!(r[3]["error"], json!("no_frame_mapping"));
    assert!(r[3].get("status").is_none());
    assert!(r[4]["error"].as_str().unwrap().starts_with("bad_command: mode drive"));
    assert!(r[4].get("status").is_none());
    assert_eq!(r[5]["error"], json!("no_target_app"));
    assert_eq!(r[6]["ok"], json!(true));
    assert_eq!(r[6]["observed"]["via"], json!("noop"));
    assert_eq!(r[6]["status"], json!("accepted"));
    assert!(r[6].get("error").is_none());
    assert_eq!(r[7]["status"], json!("succeeded"));
    assert!(h.posted.borrow().is_empty(), "dry-run never posts");
    assert!(h.ax_reads.lock().unwrap().is_empty(), "no app is read without a target");
}

#[test]
fn confirmations_are_denied_and_queries_never_read_other_apps() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert_eq!(c.cfg.confirm, ConfirmPolicy::Deny);
    brain.say("confirm.request", json!({"confirm_id": "k1", "cmd_id": "c1", "summary": "press return (send)", "countdown_s": 60}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k1", "approved": false}));
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect("ax.result"), json!({"query_id": "q1", "app": null, "elements": []}));
    assert!(h.ax_reads.lock().unwrap().is_empty());
}

#[test]
fn background_alt_f4_closes_the_bound_window_and_posts_no_key() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    assert!(capture(&mut c));
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.expect("ax.elements");
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "c1", "line": "press alt+f4", "frame_seq": 1, "mode": "background"},
        {"cmd_id": "c2", "line": "press option+f4", "frame_seq": 1, "mode": "background"},
        {"cmd_id": "c3", "line": "press return", "frame_seq": 1, "mode": "background"},
    ]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["status"], json!("unverified"));
    assert!(r[0].get("error").is_none());
    assert_eq!(r[0]["observed"]["via"], json!("wm-close"));
    assert_eq!(r[1]["observed"]["via"], json!("wm-close"));
    assert_eq!(r[2]["error"], json!("bad_command: background acts only through accessibility"));
    assert!(h.posted.borrow().is_empty(), "closing a window does not post a key");
    assert_eq!(h.opened.borrow().as_slice(), ["close-window", "close-window"]);
}

#[test]
fn private_background_session_acts_on_the_target_without_the_pointer() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.lock().unwrap().extend([button("Search", [600, 300, 80, 30], true), button("Later", [100, 100, 80, 30], false)]);
    assert!(capture(&mut c));
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["region"], json!([92.0, 92.0, 816.0, 516.0]));
    assert_eq!(meta["windows"], json!(1));
    let table = brain.expect("ax.elements");
    assert_eq!(table["table"], json!("t1"));
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["enabled"], json!(false));
    assert!(capture(&mut c));
    brain.expect("media");
    brain.expect("media.frame.meta");
    assert_eq!(brain.expect("ax.elements")["unchanged"], json!(true));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "c1", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)},
        {"cmd_id": "c2", "line": "type #1 \"Jev\"", "frame_seq": 2, "mode": "background", "element": el(1)},
        {"cmd_id": "c3", "line": "press #2", "frame_seq": 2, "mode": "background", "element": el(2)},
        {"cmd_id": "c4", "line": "press #1", "frame_seq": 2, "mode": "background", "element": {"table": "t9", "n": 1}},
        {"cmd_id": "c5", "line": "click 10 10", "frame_seq": 2, "mode": "background"},
    ]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["status"], json!("succeeded"));
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[1]["status"], json!("succeeded"));
    assert_eq!(r[1]["observed"]["via"], json!("ax-insert"));
    assert_eq!(r[2]["error"], json!("element_disabled"));
    assert!(r[2].get("status").is_none());
    assert_eq!(r[3]["error"], json!("stale_target"));
    assert!(r[3].get("status").is_none());
    assert_eq!(r[4]["ok"], json!(false));
    assert_eq!(r[4]["error"], json!("bad_command: background acts only through accessibility"));
    assert!(r[4].get("status").is_none());
    assert_eq!(h.acted.lock().unwrap().len(), 2);
    assert!(h.posted.borrow().is_empty(), "background does not call Input::post");

    // The element moved: the old table no longer holds.
    h.tree.lock().unwrap()[0].rect = [10, 10, 80, 30];
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c6", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]));
    assert_eq!(r[0]["error"], json!("stale_target"));
    // The element is back, but act itself fails: still no Input::post.
    h.tree.lock().unwrap()[0].rect = [600, 300, 80, 30];
    *h.fail_act.lock().unwrap() = true;
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c7", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]));
    assert_eq!(r[0]["ok"], json!(false));
    assert_eq!(r[0]["error"], json!("no_pattern"));
    assert!(r[0].get("status").is_none());
    assert!(h.posted.borrow().is_empty(), "a failed act is not retried through Input::post");
    *h.fail_act.lock().unwrap() = false;
    *h.act_error.lock().unwrap() = Some("unverified".into());
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c8", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["status"], json!("unverified"));
    assert!(r[0].get("error").is_none());
    assert!(h.posted.borrow().is_empty(), "unverified act is not retried through Input::post");
    // Queries answer with the target's elements only.
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    c.finish_accessibility().unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["app"], json!("FixtureApp"));
    assert_eq!(res["elements"].as_array().unwrap().len(), 2);
    assert!(h.ax_reads.lock().unwrap().iter().all(|b| *b == APP));
}

#[test]
fn private_capture_stops_for_good_when_the_pid_is_reused() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    assert!(capture(&mut c));
    while !brain.idle() {}
    h.alive.borrow_mut().insert(APP.pid, 999); // same pid, another process
    assert!(!capture(&mut c));
    h.alive.borrow_mut().insert(APP.pid, APP.start_time);
    assert!(!capture(&mut c), "latched");
    assert!(brain.idle(), "nothing sent after the guard tripped");
    assert_eq!(*h.grabs.borrow(), 2);
    assert!(c.log.iter().any(|l| l.contains("pid was reused")));
}

#[test]
fn escape_twice_nacks_and_stops_every_later_command() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    assert!(capture(&mut c));
    while !brain.idle() {}
    let esc = |t| UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.4)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack"), json!({"scope": "escape", "cmd_ids": [], "released": []}));
    assert!(c.stopped());
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]));
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.posted.borrow().is_empty());
    assert!(!capture(&mut c));
}

#[test]
fn drive_mode_still_posts_system_input() {
    let (mut c, mut brain, h) = session(Mode::Drive, true);
    c.cfg.drive_consent = true;
    assert!(capture(&mut c));
    while !brain.idle() {}
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"},
    ]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["observed"]["via"], json!("hid-events"));
    assert_eq!(r[0]["status"], json!("unverified"));
    assert!(r[0].get("error").is_none());
    let posted = h.posted.borrow();
    assert!(posted.iter().all(|(m, _)| *m == Mode::Drive) && !posted.is_empty());
}

#[test]
fn a_wait_ends_when_escape_arrives_and_otherwise_finishes() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    let started = std::time::Instant::now();
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "w", "line": "wait 30", "mode": "dry-run"}]));
    assert!(started.elapsed() >= Duration::from_millis(20), "wait actually waits");
    assert_eq!(r[0]["status"], json!("succeeded"));

    h.notices.borrow_mut().push(InputNotice { kill: true, released: vec!["shift".into()] });
    let started = std::time::Instant::now();
    brain.say("computer.commands", json!({"cmds": [{"cmd_id": "k", "line": "wait 5000", "mode": "dry-run"}]}));
    c.pump(Duration::from_secs(2)).unwrap();
    assert!(started.elapsed() < Duration::from_millis(500), "escape interrupts the wait");
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert!(results[0]["error"].as_str().unwrap().contains("stopped"));
    assert!(c.stopped());
}

#[test]
fn open_launches_only_outside_dry_run_and_private_stays_on_its_app() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "o1", "line": "open \"Notepad\"", "mode": "dry-run"},
        {"cmd_id": "o2", "line": "open \"https://example.com\"", "mode": "dry-run"},
    ]));
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(r[0]["observed"]["planned"], json!(["open \"Notepad\""]));
    assert!(r[1]["error"].as_str().unwrap().contains("web"));
    assert!(h.opened.borrow().is_empty());

    let (mut c, mut brain, h) = session(Mode::Background, true);
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "o3", "line": "open \"Other\"", "mode": "background"},
        {"cmd_id": "o4", "line": "open \"FixtureApp\"", "mode": "background"},
    ]));
    assert!(r[0]["error"].as_str().unwrap().contains("own app"));
    assert_eq!(r[1]["observed"]["via"], json!("focus"));
    assert_eq!(h.opened.borrow().as_slice(), ["FixtureApp".to_string()]);
}

#[test]
fn guide_draws_and_refuses_every_action() {
    let (mut c, mut brain, h) = session(Mode::Guide, false);
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "g1", "line": "click 10 10", "frame_seq": 1, "mode": "guide"},
        {"cmd_id": "g2", "line": "circle 10 20 4", "mode": "guide"},
        {"cmd_id": "g3", "line": "open \"Safari\"", "mode": "guide"},
    ]));
    assert!(r[0]["error"].as_str().unwrap().contains("Guide never acts"));
    assert_eq!(r[1]["status"], json!("succeeded"));
    assert_eq!(r[1]["observed"]["ink"], json!("circle"));
    assert!(r[2]["error"].as_str().unwrap().contains("Guide never acts"));
    assert!(h.posted.borrow().is_empty());
    assert!(h.opened.borrow().is_empty());
    assert!(c.notes.iter().any(|n| matches!(n, UiNote::Ink(ink) if ink.shape == "circle")));
}

#[test]
fn a_window_answers_confirmations_the_headless_client_denies() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    c.cfg.confirm = ConfirmPolicy::Ask;
    brain.say("confirm.request", json!({"confirm_id": "k1", "summary": "press return (send)", "countdown_s": 30}));
    c.pump(T).unwrap();
    assert!(brain.idle(), "Ask waits for the window");
    let req = c.take_confirm().unwrap();
    c.answer_confirm(&req.confirm_id, true).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k1", "approved": true}));
}

#[test]
fn microphone_audio_is_a_media_frame() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    c.send_audio(&[0, 1, 2, 3]).unwrap();
    let media = brain.expect("media");
    assert_eq!(media["kind"], json!(2));
    assert!(c.send_audio(&[1]).is_err());
}

#[test]
fn ending_an_utterance_sends_audio_end_with_empty_data() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    c.end_audio().unwrap();
    assert_eq!(brain.expect(ev::INPUT_AUDIO_END), json!({}));
}

#[test]
fn client_state_never_names_another_app() {
    let (mut c, mut brain, _) = session(Mode::DryRun, true);
    let other = TargetBinding { pid: 7, start_time: 7 };
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(other)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], Value::Null);
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(APP)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], json!("FixtureApp"));
}

fn wait_entered(gate: &AxGate, n: usize) {
    wait_for_gate(gate, n, "accessibility call did not start");
}

fn wait_for_gate(gate: &AxGate, n: usize, what: &str) {
    let start = Instant::now();
    while gate.entered() < n {
        if start.elapsed() > Duration::from_secs(2) {
            panic!("{what}");
        }
        std::thread::yield_now();
    }
}

/// `body` runs while the gate is still closed. The watchdog opens it if `body`
/// blocks, so a session thread that waits on accessibility fails the timing
/// check instead of hanging.
fn during_slow_uia(gate: &Arc<AxGate>, body: impl FnOnce()) -> Duration {
    let release = Arc::clone(gate);
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        release.release();
    });
    let started = Instant::now();
    body();
    let elapsed = started.elapsed();
    gate.release();
    watchdog.join().unwrap();
    elapsed
}

#[test]
fn a_slow_accessibility_read_does_not_stall_frames_audio_or_state() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.lock().unwrap().push(button("Search", [600, 300, 80, 30], true));
    assert!(capture(&mut c));
    while !brain.idle() {}
    let hold = AxHold::closed(0);
    *h.gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    wait_entered(&hold.0, 1);
    assert_eq!(h.ax_reads.lock().unwrap().len(), 1, "the blocked read has not finished");
    let elapsed = during_slow_uia(&hold.0, || {
        c.send_state(vec!["shift".into()], Point { x: 4.0, y: 5.0 }, None).unwrap();
        c.send_audio(&[0, 1]).unwrap();
        assert!(c.capture_once().unwrap());
    });
    assert!(elapsed < Duration::from_millis(250), "uia stalled the session loop: {elapsed:?}");
    assert_eq!(brain.expect("client.state")["pointer"]["x"], json!(4.0));
    assert_eq!(brain.expect("media")["kind"], json!(2));
    assert_eq!(brain.expect("media")["kind"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["seq"], json!(2));
    assert!(brain.idle(), "the accessibility result arrived while the read was blocked");
    c.finish_accessibility().unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["query_id"], json!("q1"));
    assert_eq!(res["app"], json!("FixtureApp"));
    assert_eq!(res["elements"][0]["title"], json!("Search"));
    let table = brain.expect("ax.elements");
    assert_eq!(table["frame_seq"], json!(2));
    assert_eq!(table["unchanged"], json!(true));
    assert_eq!(h.ax_reads.lock().unwrap().len(), 3);
}

#[test]
fn a_slow_element_action_does_not_stall_frames_audio_or_state() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.lock().unwrap().push(button("Search", [600, 300, 80, 30], true));
    assert!(capture(&mut c));
    while !brain.idle() {}
    // The re-read passes; the action waits. SendInput is not this path.
    let hold = AxHold::closed(1);
    *h.gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    brain.say(
        "computer.commands",
        json!({"cmds": [{
            "cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "background",
            "element": {"table": "t1", "n": 1}
        }]}),
    );
    c.pump(T).unwrap();
    let start = Instant::now();
    while hold.0.entered() < 2 {
        c.poll_accessibility().unwrap();
        if start.elapsed() > Duration::from_secs(2) {
            panic!("element action did not start");
        }
        std::thread::yield_now();
    }
    assert!(h.acted.lock().unwrap().is_empty(), "act has not run");
    assert!(h.posted.borrow().is_empty());
    let elapsed = during_slow_uia(&hold.0, || {
        c.send_state(vec![], Point { x: 8.0, y: 9.0 }, None).unwrap();
        c.send_audio(&[2, 3]).unwrap();
        assert!(c.capture_once().unwrap());
    });
    assert!(elapsed < Duration::from_millis(250), "uia stalled the session loop: {elapsed:?}");
    assert_eq!(brain.expect("client.state")["pointer"]["y"], json!(9.0));
    assert_eq!(brain.expect("media")["kind"], json!(2));
    assert_eq!(brain.expect("media")["kind"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["seq"], json!(2));
    assert!(brain.idle(), "the command result arrived while the action was blocked");
    c.finish_accessibility().unwrap();
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert_eq!(results[0]["ok"], json!(true));
    assert_eq!(results[0]["status"], json!("succeeded"));
    assert_eq!(results[0]["observed"]["via"], json!("ax-press"));
    assert!(results[0].get("error").is_none());
    let table = brain.expect("ax.elements");
    assert_eq!(table["unchanged"], json!(true));
    assert_eq!(h.acted.lock().unwrap().len(), 1);
    assert!(h.posted.borrow().is_empty(), "element actions do not call Input::post");
}

#[test]
fn a_table_read_during_wait_does_not_overlap_the_element_action() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.lock().unwrap().push(button("Search", [600, 300, 80, 30], true));
    assert!(capture(&mut c));
    while !brain.idle() {}
    let hold = AxHold::closed(0);
    *h.gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    let captured = AtomicBool::new(false);
    c.set_on_idle(Some(Box::new(move |client| {
        if captured.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = client.capture_once();
    })));
    brain.say(
        "computer.commands",
        json!({"cmds": [
            {"cmd_id": "w", "line": "wait 0", "mode": "background"},
            {"cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "background", "element": {"table": "t1", "n": 1}}
        ]}),
    );
    c.pump(T).unwrap();
    wait_entered(&hold.0, 1);
    assert_eq!(hold.0.entered(), 1, "the element re-read ran before the table read unblocked");
    assert!(h.acted.lock().unwrap().is_empty(), "act ran before the table read finished");
    hold.0.release();
    c.finish_accessibility().unwrap();
    assert_eq!(brain.expect("media")["kind"], json!(1));
    brain.expect("media.frame.meta");
    let table = brain.expect("ax.elements");
    assert_eq!(table["frame_seq"], json!(2));
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert_eq!(results[0]["cmd_id"], json!("w"));
    assert_eq!(results[0]["status"], json!("succeeded"));
    assert_eq!(results[1]["ok"], json!(true));
    assert_eq!(results[1]["status"], json!("succeeded"));
    assert_eq!(results[1]["observed"]["via"], json!("ax-press"));
    assert!(results[1].get("error").is_none());
    // Initial table, the frame during wait, then the re-read. Nothing else ran before act.
    assert_eq!(h.ax_reads.lock().unwrap().len(), 3);
    assert_eq!(h.acted.lock().unwrap().len(), 1);
    assert!(h.posted.borrow().is_empty(), "element actions do not call Input::post");
}

#[test]
fn a_panicked_accessibility_call_does_not_stick_the_worker() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.lock().unwrap().push(button("Search", [600, 300, 80, 30], true));
    assert!(capture(&mut c));
    while !brain.idle() {}

    h.panic_tree.store(true, Ordering::SeqCst);
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    let err = c.finish_accessibility().unwrap_err();
    assert!(err.contains("panicked"), "{err}");
    assert!(brain.idle(), "a panicked read is not published as ax.result");

    brain.say("ax.query", json!({"query_id": "q2"}));
    c.pump(T).unwrap();
    c.finish_accessibility().unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["query_id"], json!("q2"));
    assert_eq!(res["elements"][0]["title"], json!("Search"));

    h.panic_act.store(true, Ordering::SeqCst);
    brain.say(
        "computer.commands",
        json!({"cmds": [{
            "cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "background",
            "element": {"table": "t1", "n": 1}
        }]}),
    );
    c.pump(T).unwrap();
    c.finish_accessibility().unwrap();
    let failed = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert!(failed[0]["error"].as_str().unwrap().contains("panicked"));
    assert!(failed[0].get("status").is_none());
    assert!(h.acted.lock().unwrap().is_empty());
    assert!(h.posted.borrow().is_empty(), "a panicked act is not retried through Input::post");

    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c2", "line": "press #1", "frame_seq": 1, "mode": "background", "element": {"table": "t1", "n": 1}}]),
    );
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"));
    assert_eq!(h.acted.lock().unwrap().len(), 1);
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn a_slow_input_post_does_not_stall_frames_audio_or_state() {
    let (mut c, mut brain, h) = session(Mode::Drive, false);
    c.cfg.drive_consent = true;
    assert!(capture(&mut c));
    while !brain.idle() {}
    let hold = AxHold::closed(0);
    *h.post_gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    brain.say(
        "computer.commands",
        json!({"cmds": [{
            "cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"
        }]}),
    );
    c.pump(T).unwrap();
    wait_for_gate(&hold.0, 1, "input post did not start");
    assert_eq!(h.post_thread.lock().unwrap().as_deref(), Some("freefall-input"));
    assert!(h.posted.borrow().is_empty(), "the blocked post has not finished");
    let elapsed = during_slow_uia(&hold.0, || {
        c.send_state(vec!["shift".into()], Point { x: 4.0, y: 5.0 }, None).unwrap();
        c.send_audio(&[0, 1]).unwrap();
        assert!(c.capture_once().unwrap());
    });
    assert!(elapsed < Duration::from_millis(250), "input post stalled the session loop: {elapsed:?}");
    assert_eq!(brain.expect("client.state")["pointer"]["x"], json!(4.0));
    assert_eq!(brain.expect("media")["kind"], json!(2));
    assert_eq!(brain.expect("media")["kind"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["seq"], json!(2));
    assert!(brain.idle(), "the command result arrived while the post was blocked");
    c.finish_accessibility().unwrap();
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert_eq!(results[0]["cmd_id"], json!("c1"));
    assert_eq!(results[0]["ok"], json!(true));
    assert_eq!(results[0]["status"], json!("unverified"));
    assert_eq!(results[0]["observed"]["via"], json!("hid-events"));
    assert!(results[0].get("error").is_none());
    assert!(!h.posted.borrow().is_empty(), "the post ran after the gate opened");
}

#[test]
fn a_slow_input_post_does_not_stall_a_confirmation() {
    let (mut c, mut brain, h) = session(Mode::Drive, false);
    c.cfg.confirm = ConfirmPolicy::Ask;
    c.cfg.drive_consent = true;
    assert!(capture(&mut c));
    while !brain.idle() {}
    let hold = AxHold::closed(0);
    *h.post_gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    brain.say(
        "computer.commands",
        json!({"cmds": [{
            "cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"
        }]}),
    );
    c.pump(T).unwrap();
    wait_for_gate(&hold.0, 1, "input post did not start");
    brain.say("confirm.request", json!({"confirm_id": "k1", "summary": "press return (send)", "countdown_s": 30}));
    let elapsed = during_slow_uia(&hold.0, || {
        c.pump(T).unwrap();
    });
    assert!(elapsed < Duration::from_millis(250), "input post stalled the confirmation: {elapsed:?}");
    let req = c.take_confirm().unwrap();
    c.answer_confirm(&req.confirm_id, true).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k1", "approved": true}));
    assert!(brain.idle(), "the command result arrived while the post was blocked");
    c.finish_accessibility().unwrap();
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert_eq!(results[0]["ok"], json!(true));
    assert_eq!(results[0]["observed"]["via"], json!("hid-events"));
}

#[test]
fn a_panicked_input_post_does_not_stick_the_worker() {
    let (mut c, mut brain, h) = session(Mode::Drive, false);
    c.cfg.drive_consent = true;
    assert!(capture(&mut c));
    while !brain.idle() {}
    h.panic_post.store(true, Ordering::SeqCst);
    let failed = command(&mut brain, &mut c, json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"}]));
    assert!(failed[0]["error"].as_str().unwrap().contains("panicked"), "{failed:?}");
    assert!(failed[0].get("status").is_none());
    assert!(h.posted.borrow().is_empty(), "a panicked post records nothing");
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c2", "line": "click 10 10", "frame_seq": 1, "mode": "drive"}]));
    assert_eq!(r[0]["ok"], json!(true));
    assert_eq!(r[0]["status"], json!("unverified"));
    assert_eq!(r[0]["observed"]["via"], json!("hid-events"));
    assert!(!h.posted.borrow().is_empty());
    assert_eq!(h.post_thread.lock().unwrap().as_deref(), Some("freefall-input"));
}

/// JPEG bytes stay the same, so a compare of the encoded frame would miss the
/// pixel change. The rectangle has to come from the pixels.
struct ScriptedCapture {
    width: u32,
    height: u32,
    jpegs: Vec<Vec<u8>>,
    pixels: Option<Vec<Vec<u8>>>,
    at: usize,
    diff: FrameDiff,
    rect: Option<Vec<i64>>,
    /// Pixels of the grab the session has not sent yet.
    pending: Option<Vec<u8>>,
}

impl Capture for ScriptedCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo { id: 1, width_pt: 1280.0, height_pt: 800.0, scale: 1.0, origin: [0.0, 0.0] }]
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == 1).then_some([0.0, 0.0, 1280.0, 800.0])
    }
    fn windows(&self) -> Vec<WindowInfo> {
        Vec::new()
    }
    fn grab(&mut self, _display: u32, _plan: &CapturePlan) -> Result<Frame, String> {
        let i = self.at.min(self.jpegs.len() - 1);
        if self.at + 1 < self.jpegs.len() {
            self.at += 1;
        }
        let jpeg = self.jpegs[i].clone();
        let pixels = self.pixels.as_ref().map(|frames| frames[i].clone());
        let rect = pixels.as_ref().map(|px| self.diff.preview(px, self.width, self.height));
        self.pending = pixels;
        self.rect = rect;
        Ok(Frame { jpeg, width: self.width, height: self.height, owner: None })
    }
    fn last_changed_rect(&self) -> Option<Vec<i64>> {
        self.rect.clone()
    }
    fn commit_frame(&mut self) {
        if let Some(px) = self.pending.take() {
            self.diff.commit(px, self.width, self.height);
        }
    }
}

fn client_with(capture: ScriptedCapture) -> (Client<MemTransport>, Brain) {
    let (client_end, brain_end) = mem_pair();
    let (mut backends, _) = fakes::backends(None);
    backends.capture = Box::new(capture);
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(ClientConfig::new("freefall-test/0.1"), client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    (c, brain)
}

fn frame_meta(c: &mut Client<MemTransport>, brain: &mut Brain) -> Value {
    assert!(capture(c));
    brain.expect("media");
    brain.expect("media.frame.meta")
}

fn blank(width: u32, height: u32) -> Vec<u8> {
    vec![0; (width * height * 3) as usize]
}

fn paint(buf: &mut [u8], width: u32, x: u32, y: u32) {
    let i = ((y * width + x) * 3) as usize;
    buf[i..i + 3].fill(9);
}

#[test]
fn capture_sends_a_dirty_rectangle() {
    let (w, h) = (8u32, 6u32);
    let base = blank(w, h);
    let mut changed = base.clone();
    paint(&mut changed, w, 2, 1);
    paint(&mut changed, w, 3, 4);
    let jpeg = b"same-jpeg".to_vec();
    let (mut c, mut brain) = client_with(ScriptedCapture {
        width: w,
        height: h,
        jpegs: vec![jpeg.clone(), jpeg.clone(), jpeg],
        pixels: Some(vec![base.clone(), base, changed]),
        at: 0,
        diff: FrameDiff::default(),
        rect: None,
        pending: None,
    });
    let first = frame_meta(&mut c, &mut brain);
    assert_eq!((first["width"].clone(), first["height"].clone()), (json!(8), json!(6)));
    assert_eq!(first["changed_rect"], json!([0, 0, 8, 6]));
    assert_eq!(frame_meta(&mut c, &mut brain)["changed_rect"], json!([]));
    // (2, 1) and (3, 4) are inside [2, 1, 2, 4], and that is not the whole frame.
    assert_eq!(frame_meta(&mut c, &mut brain)["changed_rect"], json!([2, 1, 2, 4]));
}

#[test]
fn an_unchanged_jpeg_sends_an_empty_changed_rect() {
    let (w, h) = (4u32, 2u32);
    let same = b"jpeg-a".to_vec();
    let (mut c, mut brain) = client_with(ScriptedCapture {
        width: w,
        height: h,
        jpegs: vec![same.clone(), same, b"jpeg-b".to_vec()],
        pixels: None,
        at: 0,
        diff: FrameDiff::default(),
        rect: None,
        pending: None,
    });
    assert_eq!(frame_meta(&mut c, &mut brain)["changed_rect"], json!([0, 0, 4, 2]));
    assert_eq!(frame_meta(&mut c, &mut brain)["changed_rect"], json!([]));
    assert_eq!(frame_meta(&mut c, &mut brain)["changed_rect"], json!([0, 0, 4, 2]));
}

/// The first screen-frame send fails. The same pixels are still the first
/// frame the brain receives, not an empty rectangle.
struct FailFirstBinary {
    inner: MemTransport,
    failed: bool,
}

impl Transport for FailFirstBinary {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.inner.send_text(text)
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        if !self.failed {
            self.failed = true;
            return Err("send failed".into());
        }
        self.inner.send_binary(bytes)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        self.inner.recv(timeout)
    }
}

#[test]
fn a_frame_that_failed_to_send_is_not_an_unchanged_baseline() {
    let (w, h) = (8u32, 6u32);
    let (client_end, brain_end) = mem_pair();
    let (mut backends, _) = fakes::backends(None);
    backends.capture = Box::new(ScriptedCapture {
        width: w,
        height: h,
        jpegs: vec![b"jpeg".to_vec()],
        pixels: Some(vec![blank(w, h)]),
        at: 0,
        diff: FrameDiff::default(),
        rect: None,
        pending: None,
    });
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(ClientConfig::new("freefall-test/0.1"), FailFirstBinary { inner: client_end, failed: false }, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap_err().contains("send failed"));
    assert!(c.capture_once().unwrap());
    c.finish_accessibility().unwrap();
    brain.expect("media");
    assert_eq!(brain.expect("media.frame.meta")["changed_rect"], json!([0, 0, 8, 6]));
}

#[test]
fn clock_reports_are_kept_and_a_safety_block_is_logged() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    brain.say("computer.safety.started", json!({"cmd_id": "c1"}));
    match c.pump(T).unwrap() {
        Some(BrainEvent::SafetyStarted(event)) => {
            assert_eq!(event.cmd_id, "c1");
            assert!(event.block_reason().is_none());
        }
        other => panic!("safety start was dropped: {other:?}"),
    }
    brain.say(
        "computer.safety.finished",
        json!({"cmd_id": "c1", "outcome": "block", "risk": 0.9, "reason": "sends the message"}),
    );
    match c.pump(T).unwrap() {
        Some(BrainEvent::SafetyFinished(event)) => {
            assert_eq!(event.outcome.as_deref(), Some("block"));
            assert_eq!(event.risk, Some(0.9));
        }
        other => panic!("safety finish was dropped: {other:?}"),
    }
    assert_eq!(c.log, vec!["blocked: sends the message".to_string()]);
    brain.say(
        "clock.report",
        json!({"cmd_id": "c1", "obs": 12.5, "net": 1.0, "inf": 300.0, "line": 20.0, "disp": 3.0, "app": null, "fb": null}),
    );
    c.pump(T).unwrap();
    brain.say(
        "clock.report",
        json!({"cmd_id": "c1", "obs": 12.5, "net": 1.0, "inf": 300.0, "line": 20.0, "disp": 3.0, "app": 40.0, "fb": 8.0}),
    );
    match c.pump(T).unwrap() {
        Some(BrainEvent::Clock(clock)) => assert_eq!(clock.fb, Some(8.0)),
        other => panic!("clock was dropped: {other:?}"),
    }
    assert_eq!(c.clocks.len(), 1, "a later report replaces the row for that command");
    assert_eq!(c.clocks[0].app, Some(40.0));
    assert_eq!(c.clocks[0].summary(), "clock c1 obs=12.5 net=1 inf=300 line=20 disp=3 app=40 fb=8");
    brain.say("computer.safety.finished", json!({"cmd_id": "c2", "outcome": "allow", "reason": "low risk"}));
    c.pump(T).unwrap();
    assert_eq!(c.log.len(), 1, "an allow does not look like a block");
}

#[test]
fn takeover_stops_every_command_still_in_the_batch() {
    let (mut c, mut brain, h) = session(Mode::Drive, false);
    c.cfg.drive_consent = true;
    assert!(capture(&mut c));
    while !brain.idle() {}
    h.notices.borrow_mut().push(InputNotice { kill: false, released: vec!["shift".into()] });
    c.drain_notices().unwrap();
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"},
        {"cmd_id": "c2", "line": "click 20 20", "frame_seq": 1, "mode": "drive"},
    ]));
    assert!(r[0]["error"].as_str().unwrap().contains("took over"), "{r:?}");
    assert!(r[1]["error"].as_str().unwrap().contains("took over"), "{r:?}");
    assert!(h.posted.borrow().is_empty(), "a takeover still posted");
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "c3", "line": "click 10 10", "frame_seq": 1, "mode": "drive"},
    ]));
    assert_eq!(r[0]["ok"], json!(true));
    assert!(!h.posted.borrow().is_empty(), "the next batch can act");
}

#[test]
fn a_takeover_during_element_reread_does_not_act() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.lock().unwrap().push(button("Search", [600, 300, 80, 30], true));
    assert!(capture(&mut c));
    while !brain.idle() {}
    let hold = AxHold::closed(0);
    *h.gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    brain.say("computer.commands", json!({"cmds": [
        {"cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "background", "element": {"table": "t1", "n": 1}},
        {"cmd_id": "c2", "line": "press #1", "frame_seq": 1, "mode": "background", "element": {"table": "t1", "n": 1}},
    ]}));
    c.pump(T).unwrap();
    wait_entered(&hold.0, 1);
    let esc = |t| UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Interrupt);
    hold.0.release();
    c.finish_accessibility().unwrap();
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert!(results[0]["error"].as_str().unwrap().contains("took over"), "{results:?}");
    assert!(results[1]["error"].as_str().unwrap().contains("took over"), "{results:?}");
    assert!(h.acted.lock().unwrap().is_empty(), "act ran after takeover");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn a_stop_during_a_drive_post_is_not_recorded() {
    let (mut c, mut brain, h) = session(Mode::Drive, false);
    c.cfg.drive_consent = true;
    assert!(capture(&mut c));
    while !brain.idle() {}
    let hold = AxHold::closed(0);
    *h.post_gate.lock().unwrap() = Some(Arc::clone(&hold.0));
    brain.say("computer.commands", json!({"cmds": [
        {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "drive"},
        {"cmd_id": "c2", "line": "click 20 20", "frame_seq": 1, "mode": "drive"},
    ]}));
    c.pump(T).unwrap();
    wait_for_gate(&hold.0, 1, "input post did not start");
    h.notices.borrow_mut().push(InputNotice { kill: true, released: vec![] });
    hold.0.release();
    c.finish_accessibility().unwrap();
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    let results = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
    assert!(results[0]["error"].as_str().unwrap().contains("stopped"), "{results:?}");
    assert!(results[1]["error"].as_str().unwrap().contains("stopped"), "{results:?}");
    assert!(h.posted.borrow().is_empty(), "the cancelled post was recorded");
}

#[test]
fn guide_ink_and_brain_ink_use_screen_points() {
    let (mut c, mut brain, _) = session(Mode::Guide, true);
    assert!(capture(&mut c));
    while !brain.idle() {}
    let r = command(&mut brain, &mut c, json!([
        {"cmd_id": "g", "line": "circle 10 20 4", "frame_seq": 1, "mode": "guide"},
    ]));
    assert_eq!(r[0]["status"], json!("succeeded"));
    let ink = c.notes.iter().find_map(|n| match n {
        UiNote::Ink(ink) if ink.shape == "circle" => Some(ink),
        _ => None,
    }).expect("circle");
    let nums = ink.params["nums"].as_array().unwrap();
    let x = nums[0].as_f64().unwrap();
    let y = nums[1].as_f64().unwrap();
    let rad = nums[2].as_f64().unwrap();
    // Private crop is [92, 92, 816, 516] shown in a 1280x800 frame.
    assert!((x - 98.69375).abs() < 0.02, "{x}");
    assert!((y - 105.2225).abs() < 0.02, "{y}");
    assert!((rad - 2.55).abs() < 0.02, "{rad}");

    brain.say("ink.draw", json!({"shape": "rect", "params": {"x": 10, "y": 20, "w": 40, "h": 30}, "ttl_ms": 1000}));
    c.pump(T).unwrap();
    let rect = c.notes.iter().rev().find_map(|n| match n {
        UiNote::Ink(ink) if ink.shape == "rect" => Some(ink),
        _ => None,
    }).expect("rect");
    assert!((rect.params["x"].as_f64().unwrap() - x).abs() < 0.02);
    assert!((rect.params["y"].as_f64().unwrap() - y).abs() < 0.02);
    assert!((rect.params["w"].as_f64().unwrap() - 25.5).abs() < 0.02);
    assert!((rect.params["h"].as_f64().unwrap() - 19.35).abs() < 0.02);
}
