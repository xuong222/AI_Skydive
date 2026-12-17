//! AT-SPI accessibles to the core's normalized nodes, and the background
//! actions those nodes can run.
//!
//! The bus client reads one application's tree: the application whose pid and
//! start time are the bound target. That report becomes accessibility nodes,
//! and an action calls Action, EditableText, or Component.GrabFocus. The
//! pointer is never moved. Tests stand in an in-memory registry for the bus.

use std::collections::{HashMap, HashSet};

use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, TargetBinding};
use freefall_client_core::protocol::AxElement;

/// The longest element value sent to the brain, as on macOS and Windows.
pub const MAX_VALUE_CHARS: usize = 200;

/// One read stops here. The core lists at most 150 elements.
pub(crate) const MAX_NODES: usize = 4000;
pub(crate) const MAX_DEPTH: usize = 64;

/// Off Linux, `tree` and `act` return this and do not open a bus.
pub(crate) const NOT_LINUX: &str = "the Linux backends only run on Linux; run with --fake";
/// The session bus has no AT-SPI address, or that bus cannot be opened.
pub(crate) const NO_BUS: &str = "no AT-SPI bus; run with --fake";

pub(crate) const NO_PATTERN: &str = "no_pattern";
pub(crate) const STALE: &str = "stale_target";
/// The AT-SPI method returned and said the action did not run.
pub(crate) const NOT_RUN: &str = "at-spi: the action did not run";

pub(crate) const NULL_PATH: &str = "/org/a11y/atspi/null";

/// STATE_ENABLED. A control is actionable when this and [`STATE_SENSITIVE`] are set.
pub(crate) const STATE_ENABLED: u32 = 8;
/// STATE_SENSITIVE.
pub(crate) const STATE_SENSITIVE: u32 = 24;

/// AT-SPI role name (Accessible.GetRoleName) to a normalized role. The second
/// value is true for protected text, which is never listed.
pub fn role(name: &str) -> (&'static str, bool) {
    match name {
        "password text" => ("field", true),
        "push button" | "toggle button" | "button" => ("button", false),
        "text" | "entry" | "editbar" | "terminal" => ("field", false),
        "link" => ("link", false),
        "page tab" => ("tab", false),
        "menu item" | "check menu item" | "radio menu item" => ("menuitem", false),
        "table cell" => ("cell", false),
        "list item" | "table row" | "tree item" => ("row", false),
        "check box" => ("checkbox", false),
        "radio button" => ("radio", false),
        "combo box" => ("combobox", false),
        "slider" | "spin button" => ("slider", false),
        "label" | "static" | "paragraph" | "heading" | "caption" => ("text", false),
        "image" | "icon" => ("image", false),
        "frame" | "window" | "dialog" => ("window", false),
        _ => ("group", false),
    }
}

/// `Accessible.GetRole` number to the role name [`role`] already understands.
pub fn role_name(role_id: u32) -> &'static str {
    match role_id {
        7 => "check box",
        8 => "check menu item",
        11 => "combo box",
        16 => "dialog",
        23 => "frame",
        26 => "icon",
        27 => "image",
        29 => "label",
        32 => "list item",
        35 => "menu item",
        37 => "page tab",
        40 => "password text",
        43 | 129 => "push button",
        44 => "radio button",
        45 => "radio menu item",
        51 => "slider",
        52 => "spin button",
        56 => "table cell",
        60 => "terminal",
        61 => "text",
        62 | 130 => "toggle button",
        69 => "window",
        73 => "paragraph",
        77 => "editbar",
        79 => "entry",
        81 => "caption",
        83 => "heading",
        88 => "link",
        90 => "table row",
        91 => "tree item",
        116 => "static",
        _ => "unknown",
    }
}

pub(crate) fn state_on(states: &[u32], bit: u32) -> bool {
    let index = (bit / 32) as usize;
    let mask = 1u32 << (bit % 32);
    states.get(index).copied().unwrap_or(0) & mask != 0
}

/// Enabled for a background action: both STATE_ENABLED and STATE_SENSITIVE.
pub(crate) fn is_enabled(states: &[u32]) -> bool {
    state_on(states, STATE_ENABLED) && state_on(states, STATE_SENSITIVE)
}

pub(crate) fn clip(value: &str) -> String {
    value.chars().take(MAX_VALUE_CHARS).collect()
}

/// Roles whose text is read. Password text is decided before this is called.
pub(crate) fn reads_value(kind: &str) -> bool {
    matches!(kind, "field" | "combobox" | "slider")
}

/// Roles the element table can publish. Extents are read for these only.
pub(crate) fn listed_role(role_name: &str) -> bool {
    let (kind, secure) = role(role_name);
    !secure
        && matches!(
            kind,
            "button"
                | "field"
                | "link"
                | "tab"
                | "menuitem"
                | "cell"
                | "row"
                | "checkbox"
                | "radio"
                | "combobox"
                | "slider"
                | "text"
                | "image"
        )
}

/// A screen rect `[x, y, w, h]` in pixels, in pixels of the frame that shows
/// `region` (same space) scaled to `frame`.
pub fn to_frame(rect: [f64; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    if region[2] <= 0.0 || region[3] <= 0.0 {
        return [0, 0, 0, 0];
    }
    let (sx, sy) = (f64::from(frame[0]) / region[2], f64::from(frame[1]) / region[3]);
    [
        ((rect[0] - region[0]) * sx).round() as i64,
        ((rect[1] - region[1]) * sy).round() as i64,
        (rect[2] * sx).round() as i64,
        (rect[3] * sy).round() as i64,
    ]
}

/// Whether a freshly read node is the table element the brain named.
pub(crate) fn same_element(element: &AxElement, node: &AxNode) -> bool {
    element.role == node.role
        && (element.title.as_ref(), element.label.as_ref(), element.placeholder.as_ref(), element.id.as_ref())
            == (node.title.as_ref(), node.label.as_ref(), node.placeholder.as_ref(), node.id.as_ref())
        && (element.x - node.rect[0]).abs() <= 1
        && (element.y - node.rect[1]).abs() <= 1
        && (element.w - node.rect[2]).abs() <= 1
        && (element.h - node.rect[3]).abs() <= 1
}

#[derive(Debug, Clone, Default)]
pub struct Accessible {
    pub role_name: String,
    pub name: String,
    pub description: String,
    /// Text interface contents; never read for protected text.
    pub text: Option<String>,
    /// STATE_ENABLED / STATE_SENSITIVE.
    pub enabled: bool,
    /// Component.GetExtents mapped to frame pixels by the backend.
    pub rect: [i64; 4],
    pub children: Vec<Accessible>,
}

/// Every accessible of one application shares its process, so the backend
/// passes the application's binding (D-Bus connection pid plus /proc start
/// time); the tree of any other application is never walked.
pub fn to_ax(accessible: &Accessible, app: TargetBinding) -> AxNode {
    let (role, secure) = role(&accessible.role_name);
    let some = |text: &str| (!text.trim().is_empty()).then(|| text.to_string());
    AxNode {
        role: role.to_string(),
        title: some(&accessible.name),
        label: some(&accessible.description),
        placeholder: None,
        id: None,
        value: if secure { None } else { accessible.text.clone() },
        enabled: accessible.enabled,
        secure,
        owner: Some(app),
        rect: accessible.rect,
        children: if secure { Vec::new() } else { accessible.children.iter().map(|child| to_ax(child, app)).collect() },
    }
}

/// One accessible object on the bus: unique name plus object path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Obj {
    pub bus: String,
    pub path: String,
}

/// Interfaces a node exposes. `actions: Some` means the Action interface is
/// present; the names are DoAction indexes, empty when they have not been read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Caps {
    pub actions: Option<Vec<String>>,
    pub editable: bool,
    pub component: bool,
}

/// The AT-SPI call a background action becomes. There is no pointer variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Perform {
    /// `org.a11y.atspi.Action.DoAction`. Reported as `ax-press`.
    Action { index: i32 },
    /// `org.a11y.atspi.EditableText.InsertText`. Reported as `ax-insert`.
    Insert { position: i32, text: String },
    /// `org.a11y.atspi.Component.GrabFocus`. Reported as `ax-focus`.
    GrabFocus,
}

/// One node as the bus, or a fixture standing in for it, reported it.
#[derive(Debug, Clone)]
pub(crate) struct Reported {
    pub object: Obj,
    pub parent: Obj,
    pub index: i32,
    pub order: u32,
    pub role_name: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    /// Screen pixels `[x, y, w, h]`. None when Component extents were not read.
    pub screen: Option<[i32; 4]>,
    pub text: Option<String>,
    /// Character length of the text before clipping, for InsertText.
    pub text_len: i32,
    pub caps: Caps,
}

pub(crate) struct Read {
    pub nodes: Vec<Reported>,
}

/// The registry [`AtspiAx`] reads and acts through. The D-Bus client and the
/// test fixture both implement it. `read_target` returns nodes of `target`
/// only.
pub(crate) trait Registry {
    fn read_target(&mut self, target: TargetBinding) -> Result<Read, String>;
    fn action_names(&mut self, object: &Obj) -> Result<Vec<String>, String>;
    fn perform(&mut self, object: &Obj, call: &Perform) -> Result<bool, String>;
}

/// Prefer a press, click, or activate action. Otherwise the default action is
/// index 0, including when the Action interface is present and its names have
/// not been read yet.
pub(crate) fn action_index(names: &[String]) -> i32 {
    const WANT: &[&str] = &["press", "click", "activate"];
    for want in WANT {
        if let Some(index) = names.iter().position(|name| name.trim().eq_ignore_ascii_case(want)) {
            return index as i32;
        }
    }
    0
}

/// Which AT-SPI method runs `action`. A missing interface is [`NO_PATTERN`];
/// nothing is called.
pub(crate) fn choose(caps: &Caps, action: &AxAction, text_len: i32) -> Result<(Perform, &'static str), String> {
    match action {
        AxAction::Press => {
            let names = caps.actions.as_ref().ok_or_else(|| NO_PATTERN.to_string())?;
            Ok((Perform::Action { index: action_index(names) }, "ax-press"))
        }
        AxAction::Focus => {
            if !caps.component {
                return Err(NO_PATTERN.to_string());
            }
            Ok((Perform::GrabFocus, "ax-focus"))
        }
        AxAction::Insert(text) => {
            if !caps.editable {
                return Err(NO_PATTERN.to_string());
            }
            Ok((Perform::Insert { position: text_len.max(0), text: text.clone() }, "ax-insert"))
        }
    }
}

#[derive(Clone)]
struct Listed {
    node: AxNode,
    object: Obj,
    caps: Caps,
    text_len: i32,
}

struct Built {
    acc: Accessible,
    object: Obj,
    caps: Caps,
    text_len: i32,
    kids: Vec<Built>,
}

fn node_key(object: &Obj) -> (String, String) {
    (object.bus.clone(), object.path.clone())
}

fn frame_rect(screen: Option<[i32; 4]>, region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    let Some(rect) = screen else {
        return [-1, -1, 0, 0];
    };
    to_frame([f64::from(rect[0]), f64::from(rect[1]), f64::from(rect[2]), f64::from(rect[3])], region, frame)
}

fn shallow(node: &AxNode) -> AxNode {
    AxNode {
        role: node.role.clone(),
        title: node.title.clone(),
        label: node.label.clone(),
        placeholder: node.placeholder.clone(),
        id: node.id.clone(),
        value: node.value.clone(),
        enabled: node.enabled,
        secure: node.secure,
        owner: node.owner,
        rect: node.rect,
        children: Vec::new(),
    }
}

fn materialize(built: &Built) -> Accessible {
    let mut acc = built.acc.clone();
    acc.children = built.kids.iter().map(materialize).collect();
    acc
}

fn record(built: &Built, node: &AxNode, listed: &mut Vec<Listed>) {
    listed.push(Listed {
        node: shallow(node),
        object: built.object.clone(),
        caps: built.caps.clone(),
        text_len: built.text_len,
    });
    if node.secure {
        return;
    }
    for (child, child_node) in built.kids.iter().zip(&node.children) {
        record(child, child_node, listed);
    }
}

fn assemble(nodes: &[Reported], app: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> (Vec<AxNode>, Vec<Listed>) {
    let nodes: Vec<&Reported> = nodes
        .iter()
        .filter(|node| !node.object.path.is_empty() && node.object.path != NULL_PATH)
        .take(MAX_NODES)
        .collect();
    let mut keys = HashSet::new();
    let mut children_of: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let object = node_key(&node.object);
        let parent = node_key(&node.parent);
        keys.insert(object);
        if parent != node_key(&node.object) {
            children_of.entry(parent).or_default().push(index);
        }
    }
    for kids in children_of.values_mut() {
        kids.sort_by_key(|&index| (nodes[index].index, nodes[index].order));
        kids.dedup();
    }
    let mut roots: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            let parent = node_key(&node.parent);
            parent == node_key(&node.object) || !keys.contains(&parent)
        })
        .map(|(index, _)| index)
        .collect();
    roots.sort_by_key(|&index| (nodes[index].index, nodes[index].order));

    let mut seen = HashSet::new();
    let mut listed = Vec::new();
    let mut ax_roots = Vec::new();
    for index in roots {
        if let Some(built) = build(index, &nodes, &children_of, region, frame, 0, &mut seen) {
            let ax = to_ax(&materialize(&built), app);
            record(&built, &ax, &mut listed);
            ax_roots.push(ax);
        }
    }
    (ax_roots, listed)
}

fn build(
    index: usize,
    nodes: &[&Reported],
    children_of: &HashMap<(String, String), Vec<usize>>,
    region: [f64; 4],
    frame: [u32; 2],
    depth: usize,
    seen: &mut HashSet<usize>,
) -> Option<Built> {
    if depth > MAX_DEPTH || !seen.insert(index) {
        return None;
    }
    let src = nodes[index];
    let (_, secure) = role(&src.role_name);
    let child_indexes = children_of.get(&node_key(&src.object)).cloned().unwrap_or_default();
    let kids = if secure {
        Vec::new()
    } else {
        child_indexes
            .iter()
            .filter_map(|&child| build(child, nodes, children_of, region, frame, depth + 1, seen))
            .collect()
    };
    Some(Built {
        acc: Accessible {
            role_name: src.role_name.clone(),
            name: src.name.clone(),
            description: src.description.clone(),
            text: if secure { None } else { src.text.clone() },
            enabled: src.enabled,
            rect: frame_rect(src.screen, region, frame),
            children: Vec::new(),
        },
        object: src.object.clone(),
        caps: src.caps.clone(),
        text_len: if secure { 0 } else { src.text_len },
        kids,
    })
}

/// Accessibility backend. `R` is the AT-SPI bus, or a fixture in tests.
pub(crate) struct AtspiAx<R> {
    reg: R,
    last: Vec<Listed>,
}

impl<R> AtspiAx<R> {
    pub(crate) fn new(reg: R) -> Self {
        Self { reg, last: Vec::new() }
    }
}

impl<R: Registry + Send> Accessibility for AtspiAx<R> {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.last.clear();
        let read = self.reg.read_target(target)?;
        let (roots, listed) = assemble(&read.nodes, target, region, frame);
        self.last = listed;
        Ok(roots)
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        let found = self
            .last
            .iter()
            .find(|item| item.node.owner == Some(target) && !item.node.secure && same_element(element, &item.node))
            .cloned()
            .ok_or_else(|| STALE.to_string())?;
        let mut caps = found.caps.clone();
        if matches!(action, AxAction::Press) && caps.actions.is_some() {
            match self.reg.action_names(&found.object) {
                Ok(names) if !names.is_empty() => caps.actions = Some(names),
                Ok(_) => {}
                Err(err) => return Err(err),
            }
        }
        let (call, via) = choose(&caps, action, found.text_len)?;
        let ran = self.reg.perform(&found.object, &call)?;
        if !ran {
            return Err(NOT_RUN.to_string());
        }
        Ok(via)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use freefall_client_core::privacy::element_table;

    use super::*;

    #[test]
    fn protected_text_is_never_listed() {
        let app = TargetBinding { pid: 3, start_time: 4 };
        let acc = |role: &str, name: &str, rect| Accessible {
            role_name: role.into(),
            name: name.into(),
            enabled: true,
            rect,
            ..Default::default()
        };
        let mut pw = acc("password text", "Password", [0, 30, 100, 20]);
        pw.text = Some("secret".into());
        let mut win = acc("frame", "Login", [0, 0, 300, 200]);
        win.children = vec![acc("entry", "User", [0, 0, 100, 20]), pw, acc("push button", "Log in", [0, 60, 80, 20])];
        let node = to_ax(&win, app);
        assert!(node.children[1].secure && node.children[1].value.is_none());
        let (table, _) = element_table(&[node], app, [300, 200]);
        let names: Vec<_> = table.iter().map(|element| element.title.clone().unwrap()).collect();
        assert_eq!(names, ["User", "Log in"]);
        assert_eq!(role("spin button"), ("slider", false));
        assert_eq!(role("unknown thing"), ("group", false));
    }

    #[test]
    fn role_numbers_land_in_the_table_roles() {
        assert_eq!(role(role_name(43)), ("button", false));
        assert_eq!(role(role_name(40)), ("field", true));
        assert_eq!(role(role_name(79)), ("field", false));
        assert_eq!(role(role_name(88)), ("link", false));
        assert_eq!(role(role_name(37)), ("tab", false));
        assert_eq!(role(role_name(999)), ("group", false));
        assert!(is_enabled(&[1 << STATE_ENABLED | 1 << STATE_SENSITIVE]));
        assert!(!is_enabled(&[1 << STATE_ENABLED]));
        assert!(!is_enabled(&[1 << STATE_SENSITIVE]));
        assert_eq!(action_index(&["show".into(), "press".into()]), 1);
        assert_eq!(action_index(&["click".into()]), 0);
        assert_eq!(action_index(&[]), 0);
    }

    #[test]
    fn maps_screen_rects_into_frame_pixels() {
        let region = [200.0, 100.0, 1000.0, 500.0];
        assert_eq!(to_frame([300.0, 200.0, 100.0, 40.0], region, [500, 250]), [50, 50, 50, 20]);
        assert_eq!(to_frame([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 0.0, 0.0], [10, 10]), [0, 0, 0, 0]);
    }

    #[test]
    fn insert_uses_character_offsets() {
        let mut text = "é".to_string();
        insert_chars(&mut text, 1, "x");
        assert_eq!(text, "éx");
        insert_chars(&mut text, 0, "a");
        assert_eq!(text, "aéx");
    }

    fn insert_chars(text: &mut String, position: i32, extra: &str) {
        let mut chars: Vec<char> = text.chars().collect();
        let at = if position < 0 { 0 } else { (position as usize).min(chars.len()) };
        chars.splice(at..at, extra.chars());
        *text = chars.into_iter().collect();
    }

    #[derive(Default)]
    struct FixLog {
        walked: Vec<TargetBinding>,
        calls: Vec<(String, Perform)>,
    }

    struct FixNode {
        path: String,
        role_name: String,
        name: String,
        text: Option<String>,
        enabled: bool,
        screen: [i32; 4],
        actions: Option<Vec<String>>,
        editable: bool,
        component: bool,
        children: Vec<FixNode>,
    }

    struct FixApp {
        binding: TargetBinding,
        bus: String,
        root: FixNode,
    }

    struct Fixture {
        apps: Arc<Mutex<Vec<FixApp>>>,
        log: Arc<Mutex<FixLog>>,
    }

    impl Fixture {
        fn new(apps: Vec<FixApp>) -> (Self, Arc<Mutex<FixLog>>) {
            let log = Arc::new(Mutex::new(FixLog::default()));
            (Self { apps: Arc::new(Mutex::new(apps)), log: log.clone() }, log)
        }
    }

    fn flatten(bus: &str, node: &FixNode, parent: Obj, index: i32, order: &mut u32, out: &mut Vec<Reported>) {
        let object = Obj { bus: bus.to_string(), path: node.path.clone() };
        let ord = *order;
        *order += 1;
        let (_, secure) = role(&node.role_name);
        let full = node.text.clone().unwrap_or_default();
        out.push(Reported {
            object: object.clone(),
            parent,
            index,
            order: ord,
            role_name: node.role_name.clone(),
            name: node.name.clone(),
            description: String::new(),
            enabled: node.enabled,
            screen: Some(node.screen),
            text: if secure || node.text.is_none() { None } else { Some(clip(&full)) },
            text_len: if secure { 0 } else { full.chars().count() as i32 },
            caps: Caps {
                actions: node.actions.clone(),
                editable: node.editable && !secure,
                component: node.component,
            },
        });
        for (child_index, child) in node.children.iter().enumerate() {
            flatten(bus, child, object.clone(), child_index as i32, order, out);
        }
    }

    fn find_node<'a>(node: &'a mut FixNode, path: &str) -> Option<&'a mut FixNode> {
        if node.path == path {
            return Some(node);
        }
        for child in &mut node.children {
            if let Some(found) = find_node(child, path) {
                return Some(found);
            }
        }
        None
    }

    fn apply(node: &mut FixNode, call: &Perform) -> bool {
        match call {
            Perform::Action { index } => node.actions.as_ref().is_some_and(|names| {
                names.is_empty() || (*index >= 0 && (*index as usize) < names.len())
            }),
            Perform::Insert { position, text } => {
                if !node.editable {
                    return false;
                }
                let mut current = node.text.take().unwrap_or_default();
                insert_chars(&mut current, *position, text);
                node.text = Some(current);
                true
            }
            Perform::GrabFocus => node.component,
        }
    }

    impl Registry for Fixture {
        fn read_target(&mut self, target: TargetBinding) -> Result<Read, String> {
            let apps = self.apps.lock().unwrap_or_else(|poison| poison.into_inner());
            let Some(app) = apps.iter().find(|app| app.binding == target) else {
                return Ok(Read { nodes: Vec::new() });
            };
            let mut nodes = Vec::new();
            let mut order = 0;
            let parent = Obj { bus: app.bus.clone(), path: NULL_PATH.into() };
            flatten(&app.bus, &app.root, parent, 0, &mut order, &mut nodes);
            drop(apps);
            self.log.lock().unwrap_or_else(|poison| poison.into_inner()).walked.push(target);
            Ok(Read { nodes })
        }

        fn action_names(&mut self, object: &Obj) -> Result<Vec<String>, String> {
            let mut apps = self.apps.lock().unwrap_or_else(|poison| poison.into_inner());
            for app in apps.iter_mut() {
                if app.bus != object.bus {
                    continue;
                }
                if let Some(node) = find_node(&mut app.root, &object.path) {
                    return Ok(node.actions.clone().unwrap_or_default());
                }
            }
            Ok(Vec::new())
        }

        fn perform(&mut self, object: &Obj, call: &Perform) -> Result<bool, String> {
            let mut apps = self.apps.lock().unwrap_or_else(|poison| poison.into_inner());
            let mut ran = false;
            for app in apps.iter_mut() {
                if app.bus != object.bus {
                    continue;
                }
                if let Some(node) = find_node(&mut app.root, &object.path) {
                    ran = apply(node, call);
                    break;
                }
            }
            drop(apps);
            if ran {
                self.log.lock().unwrap_or_else(|poison| poison.into_inner()).calls.push((object.path.clone(), call.clone()));
            }
            Ok(ran)
        }
    }

    fn button(path: &str, name: &str, screen: [i32; 4], actions: &[&str]) -> FixNode {
        FixNode {
            path: path.into(),
            role_name: "push button".into(),
            name: name.into(),
            text: None,
            enabled: true,
            screen,
            actions: Some(actions.iter().map(|action| (*action).to_string()).collect()),
            editable: false,
            component: true,
            children: Vec::new(),
        }
    }

    fn apps() -> Vec<FixApp> {
        let root = |children| FixNode {
            path: "/root".into(),
            role_name: "frame".into(),
            name: "Login".into(),
            text: None,
            enabled: true,
            screen: [0, 0, 800, 600],
            actions: None,
            editable: false,
            component: true,
            children,
        };
        let mut password = button("/secret", "Password", [10, 80, 200, 24], &["activate"]);
        password.role_name = "password text".into();
        password.text = Some("secret".into());
        password.actions = None;
        password.editable = true;
        vec![
            FixApp {
                binding: TargetBinding { pid: 10, start_time: 100 },
                bus: ":1.10".into(),
                root: root(vec![
                    button("/save", "Save", [10, 10, 80, 24], &["show", "press"]),
                    FixNode {
                        path: "/name".into(),
                        role_name: "entry".into(),
                        name: "Name".into(),
                        text: Some("Ada".into()),
                        enabled: true,
                        screen: [10, 40, 200, 24],
                        actions: None,
                        editable: true,
                        component: true,
                        children: Vec::new(),
                    },
                    password,
                ]),
            },
            FixApp {
                binding: TargetBinding { pid: 11, start_time: 200 },
                bus: ":1.11".into(),
                root: root(vec![button("/elsewhere", "Elsewhere", [10, 120, 80, 24], &["click"])]),
            },
            FixApp {
                binding: TargetBinding { pid: 10, start_time: 999 },
                bus: ":1.10b".into(),
                root: root(vec![button("/reused", "Reused", [10, 160, 80, 24], &["click"])]),
            },
        ]
    }

    #[test]
    fn background_lists_the_bound_app_and_uses_action_insert_and_grab_focus() {
        let app = TargetBinding { pid: 10, start_time: 100 };
        let (fixture, log) = Fixture::new(apps());
        let mut ax = AtspiAx::new(fixture);
        let region = [0.0, 0.0, 800.0, 600.0];
        let frame = [800, 600];
        let tree = ax.tree(app, region, frame).expect("fixture tree");
        let (table, _) = element_table(&tree, app, frame);
        let listed: Vec<_> = table.iter().map(|element| (element.role.as_str(), element.title.clone().unwrap())).collect();
        assert_eq!(listed, vec![("button", "Save".to_string()), ("field", "Name".to_string())]);
        assert!(!format!("{table:?}").contains("secret"));
        assert!(table.iter().all(|element| {
            let title = element.title.as_deref();
            title != Some("Elsewhere") && title != Some("Reused") && title != Some("Password")
        }));
        let walked = log.lock().unwrap().walked.clone();
        assert_eq!(walked, vec![app]);

        let save = table.iter().find(|element| element.title.as_deref() == Some("Save")).unwrap().clone();
        let name = table.iter().find(|element| element.title.as_deref() == Some("Name")).unwrap().clone();
        assert_eq!(name.value.as_deref(), Some("Ada"));
        assert_eq!(ax.act(app, &save, &AxAction::Press).unwrap(), "ax-press");
        assert_eq!(ax.act(app, &name, &AxAction::Insert(" Lovelace".into())).unwrap(), "ax-insert");
        assert_eq!(ax.act(app, &name, &AxAction::Focus).unwrap(), "ax-focus");
        assert_eq!(ax.act(app, &name, &AxAction::Press).unwrap_err(), NO_PATTERN);

        let calls = log.lock().unwrap().calls.clone();
        assert_eq!(
            calls,
            vec![
                ("/save".into(), Perform::Action { index: 1 }),
                ("/name".into(), Perform::Insert { position: 3, text: " Lovelace".into() }),
                ("/name".into(), Perform::GrabFocus),
            ]
        );
        assert!(calls.iter().all(|(path, _)| path != "/elsewhere" && path != "/reused" && path != "/secret"));

        let tree = ax.tree(app, region, frame).expect("tree after insert");
        let (table, _) = element_table(&tree, app, frame);
        let name = table.iter().find(|element| element.title.as_deref() == Some("Name")).unwrap();
        assert_eq!(name.value.as_deref(), Some("Ada Lovelace"));
        let walked = log.lock().unwrap().walked.clone();
        assert!(walked.iter().all(|binding| *binding == app));
    }

    struct Down;

    impl Registry for Down {
        fn read_target(&mut self, _: TargetBinding) -> Result<Read, String> {
            Err(NO_BUS.into())
        }
        fn action_names(&mut self, _: &Obj) -> Result<Vec<String>, String> {
            Err(NO_BUS.into())
        }
        fn perform(&mut self, _: &Obj, _: &Perform) -> Result<bool, String> {
            Err(NO_BUS.into())
        }
    }

    #[test]
    fn a_missing_bus_is_a_refusal() {
        let mut ax = AtspiAx::new(Down);
        let target = TargetBinding { pid: 1, start_time: 2 };
        let err = ax.tree(target, [0.0, 0.0, 1.0, 1.0], [1, 1]).unwrap_err();
        assert_eq!(err, NO_BUS);
        assert_ne!(err, "AT-SPI is not built yet");
        assert!(ax.act(target, &AxElement::default(), &AxAction::Press).is_err());
    }

    struct Deny;

    impl Registry for Deny {
        fn read_target(&mut self, _target: TargetBinding) -> Result<Read, String> {
            Ok(Read {
                nodes: vec![Reported {
                    object: Obj { bus: ":1.1".into(), path: "/save".into() },
                    parent: Obj { bus: String::new(), path: NULL_PATH.into() },
                    index: 0,
                    order: 0,
                    role_name: "push button".into(),
                    name: "Save".into(),
                    description: String::new(),
                    enabled: true,
                    screen: Some([4, 4, 40, 16]),
                    text: None,
                    text_len: 0,
                    caps: Caps { actions: Some(vec!["press".into()]), editable: false, component: true },
                }],
            })
        }
        fn action_names(&mut self, _: &Obj) -> Result<Vec<String>, String> {
            Ok(vec!["press".into()])
        }
        fn perform(&mut self, _: &Obj, _: &Perform) -> Result<bool, String> {
            Ok(false)
        }
    }

    #[test]
    fn a_refused_action_is_not_reported_as_done() {
        let app = TargetBinding { pid: 4, start_time: 5 };
        let mut ax = AtspiAx::new(Deny);
        let tree = ax.tree(app, [0.0, 0.0, 100.0, 100.0], [100, 100]).unwrap();
        let (table, _) = element_table(&tree, app, [100, 100]);
        let save = table.iter().find(|element| element.title.as_deref() == Some("Save")).expect("button");
        assert_eq!(ax.act(app, save, &AxAction::Press).unwrap_err(), NOT_RUN);
    }
}
