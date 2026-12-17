//! One GTK window the way it would appear on AT-SPI, with no GTK library and
//! no connection.
//!
//! The tree is the accessible root, a frame, and the content box. Inside that:
//! a push button whose action is `click`, a text entry (GTK reports it as role
//! text) that accepts insert, a non-activatable list row that can take focus,
//! and a password field whose characters stay on the widget. The read uses the
//! same rules as the bus client, so the password text is not copied. Tests
//! drive [`role`](crate::atspi::role), [`role_name`](crate::atspi::role_name),
//! and [`AtspiAx`](crate::atspi::AtspiAx) from this tree. Nothing here opens a
//! D-Bus socket or a display.

use std::sync::{Arc, Mutex};

use freefall_client_core::privacy::TargetBinding;

use crate::atspi::{
    clip, is_enabled, listed_role, reads_value, role, role_name, Caps, Obj, Perform, Read, Registry, Reported, NULL_PATH,
    STATE_ENABLED, STATE_SENSITIVE,
};

const BUS: &str = ":1.42";
const APP: TargetBinding = TargetBinding { pid: 4242, start_time: 100 };

const APP_NAME: &str = "freefall-gtk-fixture";
const FRAME_NAME: &str = "Fixture";
const BUTTON_NAME: &str = "Save";
const ENTRY_NAME: &str = "Name";
const ROW_NAME: &str = "Inbox";
const PASSWORD_NAME: &str = "Password";

/// GTK names a push button's action `click`. [`action_index`] selects it and
/// the via string is `ax-press`.
const BUTTON_ACTION: &str = "click";
const ENTRY_TEXT: &str = "Ada";
const ENTRY_INSERT: &str = " Lovelace";
/// On the password widget. The read must not copy it.
const PASSWORD_TEXT: &str = "gtk-secret";

const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_APPLICATION: &str = "org.a11y.atspi.Application";
const IFACE_ACTION: &str = "org.a11y.atspi.Action";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_EDITABLE: &str = "org.a11y.atspi.EditableText";

/// ATSPI_ROLE_FILLER. A GTK content box.
const ROLE_FILLER: u32 = 20;
/// ATSPI_ROLE_FRAME. A GtkWindow.
const ROLE_FRAME: u32 = 23;
/// ATSPI_ROLE_LIST. A GtkListBox.
const ROLE_LIST: u32 = 31;
/// ATSPI_ROLE_LIST_ITEM. One row of that list.
const ROLE_LIST_ITEM: u32 = 32;
/// ATSPI_ROLE_PASSWORD_TEXT.
const ROLE_PASSWORD: u32 = 40;
/// ATSPI_ROLE_PUSH_BUTTON.
const ROLE_PUSH_BUTTON: u32 = 43;
/// ATSPI_ROLE_TEXT. GTK reports a text entry as text, not entry.
const ROLE_TEXT: u32 = 61;
/// ATSPI_ROLE_APPLICATION. The accessible root.
const ROLE_APPLICATION: u32 = 75;

/// ATSPI_STATE_EDITABLE.
const STATE_EDITABLE: u32 = 7;
/// ATSPI_STATE_ACTIVE.
const STATE_ACTIVE: u32 = 1;
/// ATSPI_STATE_FOCUSABLE.
const STATE_FOCUSABLE: u32 = 11;
/// ATSPI_STATE_SELECTABLE.
const STATE_SELECTABLE: u32 = 22;
/// ATSPI_STATE_SHOWING.
const STATE_SHOWING: u32 = 25;
/// ATSPI_STATE_SINGLE_LINE.
const STATE_SINGLE_LINE: u32 = 26;
/// ATSPI_STATE_VISIBLE.
const STATE_VISIBLE: u32 = 30;

const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const ID_FRAME: u32 = 1;
const ID_BOX: u32 = 2;
const ID_BUTTON: u32 = 3;
const ID_ENTRY: u32 = 4;
const ID_LIST: u32 = 5;
const ID_ROW: u32 = 6;
const ID_PASSWORD: u32 = 7;

/// The window's on-screen origin. Control boxes below are inside it.
const ORIGIN_X: i32 = 100;
const ORIGIN_Y: i32 = 50;
const WINDOW_W: i32 = 280;
const WINDOW_H: i32 = 180;

/// Local boxes `[x, y, w, h]` inside the window. The capture region is the
/// window, so these are the frame pixels too.
const BUTTON_BOX: [i32; 4] = [16, 16, 80, 28];
const ENTRY_BOX: [i32; 4] = [16, 52, 200, 28];
const ROW_BOX: [i32; 4] = [16, 88, 200, 28];
const PASSWORD_BOX: [i32; 4] = [16, 124, 200, 28];

fn object_path(id: u32) -> String {
    format!("/org/a11y/atspi/accessible/{id}")
}

fn place(local: [i32; 4]) -> [i32; 4] {
    [ORIGIN_X + local[0], ORIGIN_Y + local[1], local[2], local[3]]
}

fn window_screen() -> [i32; 4] {
    [ORIGIN_X, ORIGIN_Y, WINDOW_W, WINDOW_H]
}

fn capture_region() -> [f64; 4] {
    [f64::from(ORIGIN_X), f64::from(ORIGIN_Y), f64::from(WINDOW_W), f64::from(WINDOW_H)]
}

fn capture_frame() -> [u32; 2] {
    [WINDOW_W as u32, WINDOW_H as u32]
}

/// GTK's cache sends two state words. Showing widgets set enabled and sensitive
/// in the first word; the root leaves both words clear.
fn state_set(bits: &[u32]) -> Vec<u32> {
    let mut word = 0u32;
    for bit in bits {
        word |= 1u32 << bit;
    }
    vec![word, 0]
}

fn showing(extra: &[u32]) -> Vec<u32> {
    let mut bits = vec![STATE_ENABLED, STATE_SENSITIVE, STATE_SHOWING, STATE_VISIBLE];
    bits.extend_from_slice(extra);
    state_set(&bits)
}

struct GtkNode {
    path: String,
    role: u32,
    name: String,
    description: String,
    /// Text interface contents. The password keeps this; the read does not copy it.
    text: Option<String>,
    states: Vec<u32>,
    interfaces: Vec<String>,
    /// `Action.GetName` results. None when the Action interface is absent.
    actions: Option<Vec<String>>,
    /// Screen pixels `[x, y, w, h]`. Copied only for roles the bus client lists.
    screen: [i32; 4],
    children: Vec<GtkNode>,
}

fn gtk_node(
    path: impl Into<String>,
    role: u32,
    name: &str,
    interfaces: &[&str],
    states: Vec<u32>,
    screen: [i32; 4],
    children: Vec<GtkNode>,
) -> GtkNode {
    GtkNode {
        path: path.into(),
        role,
        name: name.to_string(),
        description: String::new(),
        text: None,
        states,
        interfaces: interfaces.iter().map(|iface| (*iface).to_string()).collect(),
        actions: None,
        screen,
        children,
    }
}

fn control(id: u32, role: u32, name: &str, interfaces: &[&str], states: Vec<u32>, local: [i32; 4]) -> GtkNode {
    gtk_node(object_path(id), role, name, interfaces, states, place(local), Vec::new())
}

/// The small window: application, frame, content box, then the four controls.
fn gtk_window() -> GtkNode {
    let mut save = control(
        ID_BUTTON,
        ROLE_PUSH_BUTTON,
        BUTTON_NAME,
        &[IFACE_ACCESSIBLE, IFACE_ACTION, IFACE_COMPONENT],
        showing(&[STATE_FOCUSABLE]),
        BUTTON_BOX,
    );
    save.actions = Some(vec![BUTTON_ACTION.into()]);

    // GtkEntry is ATSPI_ROLE_TEXT and exposes EditableText plus activate.
    let mut name = control(
        ID_ENTRY,
        ROLE_TEXT,
        ENTRY_NAME,
        &[IFACE_ACCESSIBLE, IFACE_ACTION, IFACE_COMPONENT, IFACE_TEXT, IFACE_EDITABLE],
        showing(&[STATE_FOCUSABLE, STATE_EDITABLE, STATE_SINGLE_LINE]),
        ENTRY_BOX,
    );
    name.text = Some(ENTRY_TEXT.into());
    name.actions = Some(vec!["activate".into()]);

    // Non-activatable list row: GrabFocus works, and there is no Action.
    let inbox = control(
        ID_ROW,
        ROLE_LIST_ITEM,
        ROW_NAME,
        &[IFACE_ACCESSIBLE, IFACE_COMPONENT],
        showing(&[STATE_FOCUSABLE, STATE_SELECTABLE]),
        ROW_BOX,
    );
    let list = gtk_node(
        object_path(ID_LIST),
        ROLE_LIST,
        "",
        &[IFACE_ACCESSIBLE, IFACE_COMPONENT],
        showing(&[]),
        window_screen(),
        vec![inbox],
    );

    let mut password = control(
        ID_PASSWORD,
        ROLE_PASSWORD,
        PASSWORD_NAME,
        &[IFACE_ACCESSIBLE, IFACE_ACTION, IFACE_COMPONENT, IFACE_TEXT, IFACE_EDITABLE],
        showing(&[STATE_FOCUSABLE, STATE_EDITABLE, STATE_SINGLE_LINE]),
        PASSWORD_BOX,
    );
    password.text = Some(PASSWORD_TEXT.into());
    password.actions = Some(vec!["activate".into()]);

    let content = gtk_node(
        object_path(ID_BOX),
        ROLE_FILLER,
        "",
        &[IFACE_ACCESSIBLE, IFACE_COMPONENT],
        showing(&[]),
        window_screen(),
        vec![save, name, list, password],
    );
    let frame = gtk_node(
        object_path(ID_FRAME),
        ROLE_FRAME,
        FRAME_NAME,
        &[IFACE_ACCESSIBLE, IFACE_COMPONENT],
        showing(&[STATE_ACTIVE]),
        window_screen(),
        vec![content],
    );
    // GTK's root advertises Application and leaves the state set clear.
    gtk_node(
        ROOT_PATH,
        ROLE_APPLICATION,
        APP_NAME,
        &[IFACE_ACCESSIBLE, IFACE_APPLICATION],
        vec![0, 0],
        [0, 0, 0, 0],
        vec![frame],
    )
}

fn exposes(interfaces: &[String], name: &str) -> bool {
    let short = name.rsplit('.').next().unwrap_or(name);
    interfaces.iter().any(|iface| iface == name || iface == short)
}

fn find<'a>(node: &'a GtkNode, path: &str) -> Option<&'a GtkNode> {
    if node.path == path {
        return Some(node);
    }
    node.children.iter().find_map(|child| find(child, path))
}

fn find_mut<'a>(node: &'a mut GtkNode, path: &str) -> Option<&'a mut GtkNode> {
    if node.path == path {
        return Some(node);
    }
    node.children.iter_mut().find_map(|child| find_mut(child, path))
}

fn insert_chars(text: &mut String, position: i32, extra: &str) {
    let mut chars: Vec<char> = text.chars().collect();
    let at = if position < 0 { 0 } else { (position as usize).min(chars.len()) };
    chars.splice(at..at, extra.chars());
    *text = chars.into_iter().collect();
}

/// Same decisions as the bus client's finish: extents and text are read for
/// listed roles only, so a password's characters are never copied.
fn flatten(bus: &str, node: &GtkNode, parent: Obj, index: i32, order: &mut u32, out: &mut Vec<Reported>) {
    let object = Obj { bus: bus.to_string(), path: node.path.clone() };
    let role_name = role_name(node.role).to_string();
    let (kind, secure) = role(&role_name);
    let ord = *order;
    *order += 1;
    let mut screen = None;
    let mut text = None;
    let mut text_len = 0i32;
    if listed_role(&role_name) {
        if exposes(&node.interfaces, IFACE_COMPONENT) {
            screen = Some(node.screen);
        }
        if reads_value(kind) && exposes(&node.interfaces, IFACE_TEXT) {
            let raw = node.text.clone().unwrap_or_default();
            text_len = raw.chars().count().min(i32::MAX as usize) as i32;
            text = Some(clip(&raw));
        }
    }
    out.push(Reported {
        object: object.clone(),
        parent,
        index,
        order: ord,
        role_name,
        name: node.name.clone(),
        description: node.description.clone(),
        enabled: is_enabled(&node.states),
        screen,
        text: if secure { None } else { text },
        text_len: if secure { 0 } else { text_len },
        caps: Caps {
            actions: exposes(&node.interfaces, IFACE_ACTION).then(Vec::new),
            editable: exposes(&node.interfaces, IFACE_EDITABLE) && !secure,
            component: exposes(&node.interfaces, IFACE_COMPONENT),
        },
    });
    for (child_index, child) in node.children.iter().enumerate() {
        flatten(bus, child, object.clone(), child_index as i32, order, out);
    }
}

fn reported(root: &GtkNode) -> Vec<Reported> {
    let mut nodes = Vec::new();
    let mut order = 0;
    let parent = Obj { bus: String::new(), path: NULL_PATH.to_string() };
    flatten(BUS, root, parent, -1, &mut order, &mut nodes);
    nodes
}

fn apply(node: &mut GtkNode, call: &Perform) -> bool {
    match call {
        Perform::Action { index } => node.actions.as_ref().is_some_and(|names| {
            !names.is_empty() && *index >= 0 && (*index as usize) < names.len()
        }),
        Perform::Insert { position, text } => {
            if !exposes(&node.interfaces, IFACE_EDITABLE) {
                return false;
            }
            let mut current = node.text.take().unwrap_or_default();
            insert_chars(&mut current, *position, text);
            node.text = Some(current);
            true
        }
        Perform::GrabFocus => exposes(&node.interfaces, IFACE_COMPONENT),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// In-memory stand-in for the AT-SPI registry. It serves this one window only
/// when the binding is [`APP`].
struct GtkFixture {
    root: Arc<Mutex<GtkNode>>,
    log: Arc<Mutex<Vec<(String, Perform)>>>,
}

impl GtkFixture {
    fn open() -> (Self, Arc<Mutex<GtkNode>>, Arc<Mutex<Vec<(String, Perform)>>>) {
        let root = Arc::new(Mutex::new(gtk_window()));
        let log = Arc::new(Mutex::new(Vec::new()));
        (Self { root: Arc::clone(&root), log: Arc::clone(&log) }, root, log)
    }
}

impl Registry for GtkFixture {
    fn read_target(&mut self, target: TargetBinding) -> Result<Read, String> {
        if target != APP {
            return Ok(Read { nodes: Vec::new() });
        }
        let root = lock(&self.root);
        Ok(Read { nodes: reported(&root) })
    }

    fn action_names(&mut self, object: &Obj) -> Result<Vec<String>, String> {
        if object.bus != BUS {
            return Ok(Vec::new());
        }
        let root = lock(&self.root);
        Ok(find(&root, &object.path).and_then(|node| node.actions.clone()).unwrap_or_default())
    }

    fn perform(&mut self, object: &Obj, call: &Perform) -> Result<bool, String> {
        if object.bus != BUS {
            return Ok(false);
        }
        let mut root = lock(&self.root);
        let ran = find_mut(&mut root, &object.path).is_some_and(|node| apply(node, call));
        drop(root);
        lock(&self.log).push((object.path.clone(), call.clone()));
        Ok(ran)
    }
}

#[cfg(test)]
mod tests {
    use freefall_client_core::backend::{Accessibility, AxAction};
    use freefall_client_core::privacy::{element_table, AxNode};
    use freefall_client_core::protocol::AxElement;

    use crate::atspi::{action_index, role, role_name, AtspiAx, Perform, NO_PATTERN};

    use super::*;

    fn find_title<'a>(nodes: &'a [AxNode], title: &str) -> Option<&'a AxNode> {
        for node in nodes {
            if node.title.as_deref() == Some(title) {
                return Some(node);
            }
            if let Some(found) = find_title(&node.children, title) {
                return Some(found);
            }
        }
        None
    }

    fn by_title<'a>(table: &'a [AxElement], title: &str) -> &'a AxElement {
        table.iter().find(|element| element.title.as_deref() == Some(title)).unwrap_or_else(|| panic!("missing {title}"))
    }

    #[test]
    fn gtk_window_lists_the_button_entry_and_row_and_omits_the_password() {
        assert_eq!(role(role_name(ROLE_PUSH_BUTTON)), ("button", false));
        assert_eq!(role(role_name(ROLE_TEXT)), ("field", false));
        assert_eq!(role(role_name(ROLE_LIST_ITEM)), ("row", false));
        assert_eq!(role(role_name(ROLE_PASSWORD)), ("field", true));
        assert_eq!(role(role_name(ROLE_FRAME)), ("window", false));

        let window = gtk_window();
        let nodes = reported(&window);
        let password = nodes.iter().find(|node| node.object.path == object_path(ID_PASSWORD)).expect("password");
        assert!(password.text.is_none(), "password text is not read");
        assert!(password.screen.is_none(), "password extents are not read");
        assert_eq!(password.text_len, 0);
        assert!(!password.caps.editable);
        let source = find(&window, &object_path(ID_PASSWORD)).expect("password widget");
        assert_eq!(source.text.as_deref(), Some(PASSWORD_TEXT));
        assert_eq!(source.screen, place(PASSWORD_BOX));
        assert!(nodes.iter().all(|node| node.text.as_deref() != Some(PASSWORD_TEXT)));
        let entry = nodes.iter().find(|node| node.object.path == object_path(ID_ENTRY)).expect("entry");
        assert_eq!(entry.text.as_deref(), Some(ENTRY_TEXT));
        assert!(entry.caps.editable);

        let (fixture, _, _) = GtkFixture::open();
        let mut ax = AtspiAx::new(fixture);
        let reused = TargetBinding { pid: APP.pid, start_time: APP.start_time.wrapping_add(1) };
        assert!(ax.tree(reused, capture_region(), capture_frame()).unwrap().is_empty());

        let tree = ax.tree(APP, capture_region(), capture_frame()).expect("gtk window");
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].role, "group");
        assert_eq!(tree[0].title.as_deref(), Some(APP_NAME));
        let frame = find_title(&tree, FRAME_NAME).expect("frame");
        assert_eq!(frame.role, "window");
        assert_eq!(frame.children.len(), 1, "a GTK window has one content child");
        let names: Vec<_> = frame.children[0].children.iter().map(|child| child.title.as_deref()).collect();
        assert_eq!(names, [Some(BUTTON_NAME), Some(ENTRY_NAME), None, Some(PASSWORD_NAME)]);
        assert_eq!(frame.children[0].children[2].children[0].role, "row");
        assert_eq!(frame.children[0].children[2].children[0].title.as_deref(), Some(ROW_NAME));

        let hidden = find_title(&tree, PASSWORD_NAME).expect("password stays on the tree");
        assert_eq!(hidden.role, "field");
        assert!(hidden.secure);
        assert!(hidden.value.is_none());
        assert!(hidden.children.is_empty());
        assert!(!format!("{tree:?}").contains(PASSWORD_TEXT));

        let frame_px = capture_frame();
        let (table, truncated) = element_table(&tree, APP, frame_px);
        assert!(!truncated);
        let listed: Vec<_> = table.iter().map(|element| (element.role.as_str(), element.title.as_deref().unwrap())).collect();
        assert_eq!(listed, vec![("button", BUTTON_NAME), ("field", ENTRY_NAME), ("row", ROW_NAME)]);
        assert!(table.iter().all(|element| element.enabled.is_none()));
        assert!(table.iter().all(|element| element.title.as_deref() != Some(PASSWORD_NAME)));
        assert!(!format!("{table:?}").contains(PASSWORD_TEXT));
        assert_eq!(by_title(&table, ENTRY_NAME).value.as_deref(), Some(ENTRY_TEXT));
        let rect = |title| {
            let element = by_title(&table, title);
            [element.x, element.y, element.w, element.h]
        };
        let as_frame = |local: [i32; 4]| [i64::from(local[0]), i64::from(local[1]), i64::from(local[2]), i64::from(local[3])];
        assert_eq!(rect(BUTTON_NAME), as_frame(BUTTON_BOX));
        assert_eq!(rect(ENTRY_NAME), as_frame(ENTRY_BOX));
        assert_eq!(rect(ROW_NAME), as_frame(ROW_BOX));
    }

    #[test]
    fn gtk_window_selects_press_insert_focus_and_no_pattern() {
        let (fixture, root, log) = GtkFixture::open();
        let mut ax = AtspiAx::new(fixture);
        let tree = ax.tree(APP, capture_region(), capture_frame()).expect("gtk window");
        let (table, _) = element_table(&tree, APP, capture_frame());
        let save = by_title(&table, BUTTON_NAME).clone();
        let name = by_title(&table, ENTRY_NAME).clone();
        let row = by_title(&table, ROW_NAME).clone();

        assert_eq!(ax.act(APP, &save, &AxAction::Press).unwrap(), "ax-press");
        assert_eq!(ax.act(APP, &name, &AxAction::Insert(ENTRY_INSERT.into())).unwrap(), "ax-insert");
        assert_eq!(ax.act(APP, &row, &AxAction::Focus).unwrap(), "ax-focus");
        assert_eq!(ax.act(APP, &row, &AxAction::Press).unwrap_err(), NO_PATTERN);
        assert_eq!(ax.act(APP, &save, &AxAction::Insert("x".into())).unwrap_err(), NO_PATTERN);

        let calls = lock(&log).clone();
        assert_eq!(
            calls,
            vec![
                (object_path(ID_BUTTON), Perform::Action { index: action_index(&[BUTTON_ACTION.to_string()]) }),
                (
                    object_path(ID_ENTRY),
                    Perform::Insert { position: ENTRY_TEXT.chars().count() as i32, text: ENTRY_INSERT.into() },
                ),
                (object_path(ID_ROW), Perform::GrabFocus),
            ]
        );
        assert!(calls.iter().all(|(path, _)| path != &object_path(ID_PASSWORD)));

        let tree = ax.tree(APP, capture_region(), capture_frame()).expect("after insert");
        let (table, _) = element_table(&tree, APP, capture_frame());
        let joined = format!("{ENTRY_TEXT}{ENTRY_INSERT}");
        assert_eq!(by_title(&table, ENTRY_NAME).value.as_deref(), Some(joined.as_str()));
        assert!(table.iter().all(|element| element.title.as_deref() != Some(PASSWORD_NAME)));
        assert!(!format!("{tree:?}").contains(PASSWORD_TEXT));
        let root = lock(&root);
        assert_eq!(find(&root, &object_path(ID_ENTRY)).unwrap().text.as_deref(), Some(joined.as_str()));
        assert_eq!(find(&root, &object_path(ID_PASSWORD)).unwrap().text.as_deref(), Some(PASSWORD_TEXT));
    }
}
