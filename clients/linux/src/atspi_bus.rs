//! AT-SPI over D-Bus. Compiled on every OS so the calls typecheck without a
//! session bus. The socket is opened only on Linux, and only when `tree` or
//! `act` runs.
//!
//! The registry's children are applications. Each child's `Application.Id` is
//! its pid. `Cache.GetItems` runs only for the child whose pid and `/proc`
//! start time are the bound target. Action, EditableText, and
//! Component.GrabFocus are the only methods used to act.

use std::time::Duration;

use freefall_client_core::backend::Accessibility;
use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use serde::Deserialize;
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Type, Value};

use crate::atspi::{
    self, Caps, Obj, Perform, Read, Registry, Reported, clip, is_enabled, listed_role, reads_value, role, role_name,
    MAX_DEPTH, MAX_NODES, NO_BUS, NOT_LINUX, NULL_PATH,
};
use crate::proc::ProcProbe;

const A11Y_BUS: &str = "org.a11y.Bus";
const A11Y_PATH: &str = "/org/a11y/bus";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const CACHE: &str = "/org/a11y/atspi/cache";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const EDITABLE: &str = "org.a11y.atspi.EditableText";
const CACHE_IFACE: &str = "org.a11y.atspi.Cache";
const APPLICATION: &str = "org.a11y.atspi.Application";
const PROPS: &str = "org.freedesktop.DBus.Properties";
/// Screen coordinates, `ATSPI_COORD_TYPE_SCREEN`.
const COORD_SCREEN: u32 = 0;
/// Don't enumerate a container that manages its own descendants.
const MANAGES_DESCENDANTS: u32 = 31;
const MAX_APPS: i32 = 512;

/// `(so)(so)(so)iiassusau` — the cache item at-spi2 has used since 2015.
#[derive(Debug, Deserialize, Type)]
#[zvariant(signature = "(so)(so)(so)iiassusau")]
struct CacheItem {
    object: (String, OwnedObjectPath),
    application: (String, OwnedObjectPath),
    parent: (String, OwnedObjectPath),
    index_in_parent: i32,
    child_count: i32,
    interfaces: Vec<String>,
    name: String,
    role: u32,
    description: String,
    states: Vec<u32>,
}

/// Qt's older cache item: child references instead of index and child count.
#[derive(Debug, Deserialize, Type)]
#[zvariant(signature = "(so)(so)(so)a(so)assusau")]
struct OldItem {
    object: (String, OwnedObjectPath),
    application: (String, OwnedObjectPath),
    parent: (String, OwnedObjectPath),
    children: Vec<(String, OwnedObjectPath)>,
    interfaces: Vec<String>,
    name: String,
    role: u32,
    description: String,
    states: Vec<u32>,
}

struct Seed {
    object: Obj,
    parent: Obj,
    index: i32,
    role: u32,
    name: String,
    description: String,
    states: Vec<u32>,
    interfaces: Vec<String>,
}

pub(crate) struct DbusRegistry {
    bus: Option<Connection>,
}

impl Default for DbusRegistry {
    fn default() -> Self {
        Self { bus: None }
    }
}

impl DbusRegistry {
    fn ensure(&mut self) -> Result<(), String> {
        if !cfg!(target_os = "linux") {
            return Err(NOT_LINUX.into());
        }
        if self.bus.is_none() {
            self.bus = Some(connect_a11y()?);
        }
        Ok(())
    }
}

/// The accessibility backend the X11 session installs. Connecting waits until
/// the first `tree` or `act`.
pub(crate) fn live() -> Box<dyn Accessibility + Send> {
    Box::new(atspi::AtspiAx::new(DbusRegistry::default()))
}

fn fail(context: &str, err: impl std::fmt::Display) -> String {
    format!("at-spi: {context}: {err}")
}

fn connect_a11y() -> Result<Connection, String> {
    let address = a11y_address()?;
    Builder::address(address.as_str())
        .map_err(|_| NO_BUS.to_string())?
        .method_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| NO_BUS.to_string())
}

fn a11y_address() -> Result<String, String> {
    if let Ok(addr) = std::env::var("AT_SPI_BUS_ADDRESS") {
        let addr = addr.trim();
        if !addr.is_empty() {
            return Ok(addr.to_string());
        }
    }
    let session = Builder::session()
        .map_err(|_| NO_BUS.to_string())?
        .method_timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| NO_BUS.to_string())?;
    let reply = session
        .call_method(Some(A11Y_BUS), A11Y_PATH, Some(A11Y_BUS), "GetAddress", &())
        .map_err(|_| NO_BUS.to_string())?;
    let address: String = reply.body().deserialize().map_err(|_| NO_BUS.to_string())?;
    let address = address.trim();
    if address.is_empty() {
        return Err(NO_BUS.into());
    }
    Ok(address.to_string())
}

fn call<B, T>(conn: &Connection, dest: &str, path: &str, iface: &str, method: &str, body: &B) -> Result<T, String>
where
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
    T: serde::de::DeserializeOwned + Type,
{
    let reply = conn.call_method(Some(dest), path, Some(iface), method, body).map_err(|err| fail(method, err))?;
    reply.body().deserialize().map_err(|err| fail(method, err))
}

fn has_iface(interfaces: &[String], name: &str) -> bool {
    let short = name.rsplit('.').next().unwrap_or(name);
    interfaces.iter().any(|iface| iface == name || iface == short)
}

fn obj_ref(name: &str, path: &OwnedObjectPath, fallback_bus: &str) -> Obj {
    Obj {
        bus: if name.is_empty() { fallback_bus.to_string() } else { name.to_string() },
        path: path.as_str().to_string(),
    }
}

/// A real object path. The null accessible is `/org/a11y/atspi/null`. An empty
/// bus name is not null: with a real path it means this application.
fn is_object_path(path: &str) -> bool {
    !path.is_empty() && path != NULL_PATH
}

/// `name` empty means the object is on `dest`. A different bus is another
/// application and is not read.
fn same_app_object(name: &str, path: &str, dest: &str) -> Option<Obj> {
    if !is_object_path(path) || (!name.is_empty() && name != dest) {
        return None;
    }
    Some(Obj {
        bus: if name.is_empty() { dest.to_string() } else { name.to_string() },
        path: path.to_string(),
    })
}

/// A registry child is an application only when it names that application's bus.
fn is_application_ref(name: &str, path: &str) -> bool {
    !name.is_empty() && is_object_path(path)
}

fn applications(conn: &Connection) -> Result<Vec<(String, String)>, String> {
    let children = match call::<_, Vec<(String, OwnedObjectPath)>>(conn, REGISTRY, ROOT, ACCESSIBLE, "GetChildren", &()) {
        Ok(children) => children.into_iter().map(|(name, path)| (name, path.to_string())).collect(),
        Err(_) => children_by_index(conn, REGISTRY, ROOT)?,
    };
    Ok(children.into_iter().filter(|(name, path)| is_application_ref(name, path)).collect())
}

fn children_by_index(conn: &Connection, dest: &str, path: &str) -> Result<Vec<(String, String)>, String> {
    let count: i32 = call(conn, dest, path, ACCESSIBLE, "GetChildCount", &())?;
    let count = count.clamp(0, MAX_APPS);
    let mut children = Vec::new();
    for index in 0..count {
        let (name, child): (String, OwnedObjectPath) =
            match call(conn, dest, path, ACCESSIBLE, "GetChildAtIndex", &index) {
                Ok(child) => child,
                Err(_) => continue,
            };
        if !is_object_path(child.as_str()) {
            continue;
        }
        children.push((name, child.to_string()));
    }
    Ok(children)
}

fn app_pid(conn: &Connection, dest: &str, path: &str) -> Option<u32> {
    let reply = conn.call_method(Some(dest), path, Some(PROPS), "Get", &(APPLICATION, "Id")).ok()?;
    let value: OwnedValue = reply.body().deserialize().ok()?;
    as_i32(&value).and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 0)
}

fn as_i32(value: &OwnedValue) -> Option<i32> {
    match &**value {
        Value::I32(number) => Some(*number),
        Value::U32(number) => i32::try_from(*number).ok(),
        Value::I16(number) => Some(i32::from(*number)),
        Value::U16(number) => Some(i32::from(*number)),
        Value::I64(number) => i32::try_from(*number).ok(),
        Value::U64(number) => i32::try_from(*number).ok(),
        Value::Value(inner) => match inner.as_ref() {
            Value::I32(number) => Some(*number),
            Value::U32(number) => i32::try_from(*number).ok(),
            _ => None,
        },
        _ => None,
    }
}

fn cache_items(conn: &Connection, dest: &str) -> Result<Vec<Seed>, String> {
    let mut last = String::new();
    for path in [CACHE, ROOT] {
        match fetch_items(conn, dest, path) {
            Ok(items) if !items.is_empty() => return Ok(items),
            Ok(_) => last = "at-spi: GetItems: empty cache".into(),
            Err(err) => last = err,
        }
    }
    Err(last)
}

fn fetch_items(conn: &Connection, dest: &str, path: &str) -> Result<Vec<Seed>, String> {
    let reply = conn
        .call_method(Some(dest), path, Some(CACHE_IFACE), "GetItems", &())
        .map_err(|err| fail("GetItems", err))?;
    let body = reply.body();
    if let Ok(items) = body.deserialize::<Vec<CacheItem>>() {
        return Ok(items.into_iter().filter_map(|item| seed_from_cache(dest, item)).take(MAX_NODES).collect());
    }
    if let Ok(items) = body.deserialize::<Vec<OldItem>>() {
        return Ok(items
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| seed_from_old(dest, index as i32, item))
            .take(MAX_NODES)
            .collect());
    }
    Err("at-spi: GetItems: unrecognized cache".into())
}

fn seed_from_cache(dest: &str, item: CacheItem) -> Option<Seed> {
    let _ = (item.child_count, item.application);
    let object = same_app_object(&item.object.0, item.object.1.as_str(), dest)?;
    Some(Seed {
        object,
        parent: obj_ref(&item.parent.0, &item.parent.1, dest),
        index: item.index_in_parent,
        role: item.role,
        name: item.name,
        description: item.description,
        states: item.states,
        interfaces: item.interfaces,
    })
}

fn seed_from_old(dest: &str, index: i32, item: OldItem) -> Option<Seed> {
    let _ = (item.children, item.application);
    let object = same_app_object(&item.object.0, item.object.1.as_str(), dest)?;
    Some(Seed {
        object,
        parent: obj_ref(&item.parent.0, &item.parent.1, dest),
        index,
        role: item.role,
        name: item.name,
        description: item.description,
        states: item.states,
        interfaces: item.interfaces,
    })
}

fn walk(
    conn: &Connection,
    dest: &str,
    path: &str,
    parent: Obj,
    index: i32,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<Seed>,
) -> Result<(), String> {
    if *budget == 0 || depth > MAX_DEPTH || out.len() >= MAX_NODES {
        return Ok(());
    }
    *budget -= 1;
    let role: u32 = match call(conn, dest, path, ACCESSIBLE, "GetRole", &()) {
        Ok(role) => role,
        Err(_) => return Ok(()),
    };
    let name = prop_string(conn, dest, path, ACCESSIBLE, "Name").unwrap_or_default();
    let description = prop_string(conn, dest, path, ACCESSIBLE, "Description").unwrap_or_default();
    let states: Vec<u32> = call(conn, dest, path, ACCESSIBLE, "GetState", &()).unwrap_or_default();
    let interfaces: Vec<String> = call(conn, dest, path, ACCESSIBLE, "GetInterfaces", &()).unwrap_or_default();
    let object = Obj { bus: dest.to_string(), path: path.to_string() };
    out.push(Seed { object: object.clone(), parent, index, role, name, description, states: states.clone(), interfaces });
    if atspi::state_on(&states, MANAGES_DESCENDANTS) {
        return Ok(());
    }
    let count: i32 = call(conn, dest, path, ACCESSIBLE, "GetChildCount", &()).unwrap_or(0);
    if count <= 0 {
        return Ok(());
    }
    for child_index in 0..count {
        if *budget == 0 || out.len() >= MAX_NODES {
            break;
        }
        let (child_name, child_path): (String, OwnedObjectPath) =
            match call(conn, dest, path, ACCESSIBLE, "GetChildAtIndex", &child_index) {
                Ok(child) => child,
                Err(_) => continue,
            };
        // An empty name is this application. Another bus name is not walked.
        let Some(child) = same_app_object(&child_name, child_path.as_str(), dest) else {
            continue;
        };
        walk(conn, dest, &child.path, object.clone(), child_index, depth + 1, budget, out)?;
    }
    Ok(())
}

fn prop_string(conn: &Connection, dest: &str, path: &str, iface: &str, name: &str) -> Result<String, String> {
    let reply = conn.call_method(Some(dest), path, Some(PROPS), "Get", &(iface, name)).map_err(|err| fail(name, err))?;
    let value: OwnedValue = reply.body().deserialize().map_err(|err| fail(name, err))?;
    string_of(&value).ok_or_else(|| fail(name, "not a string"))
}

fn string_of(value: &OwnedValue) -> Option<String> {
    match &**value {
        Value::Str(text) => Some(text.to_string()),
        Value::Value(inner) => match inner.as_ref() {
            Value::Str(text) => Some(text.to_string()),
            _ => None,
        },
        _ => None,
    }
}

fn extents(conn: &Connection, object: &Obj) -> Result<[i32; 4], String> {
    let (x, y, width, height): (i32, i32, i32, i32) =
        call(conn, &object.bus, &object.path, COMPONENT, "GetExtents", &COORD_SCREEN)?;
    Ok([x, y, width, height])
}

fn text_of(conn: &Connection, object: &Obj) -> Result<String, String> {
    // End offset -1 is the end of the string.
    call(conn, &object.bus, &object.path, TEXT, "GetText", &(0i32, -1i32))
}

fn finish(conn: &Connection, seeds: Vec<Seed>) -> Vec<Reported> {
    let mut nodes = Vec::with_capacity(seeds.len());
    for (order, seed) in seeds.into_iter().take(MAX_NODES).enumerate() {
        let role_name = role_name(seed.role).to_string();
        let (kind, secure) = role(&role_name);
        let mut screen = None;
        let mut text = None;
        let mut text_len = 0;
        if listed_role(&role_name) {
            if has_iface(&seed.interfaces, COMPONENT)
                && let Ok(rect) = extents(conn, &seed.object)
            {
                screen = Some(rect);
            }
            if reads_value(kind) && has_iface(&seed.interfaces, TEXT)
                && let Ok(raw) = text_of(conn, &seed.object)
            {
                text_len = raw.chars().count().min(i32::MAX as usize) as i32;
                text = Some(clip(&raw));
            }
        }
        nodes.push(Reported {
            object: seed.object,
            parent: seed.parent,
            index: seed.index,
            order: order as u32,
            role_name,
            name: seed.name,
            description: seed.description,
            enabled: is_enabled(&seed.states),
            screen,
            text: if secure { None } else { text },
            text_len: if secure { 0 } else { text_len },
            caps: Caps {
                actions: has_iface(&seed.interfaces, ACTION).then(|| Vec::new()),
                editable: has_iface(&seed.interfaces, EDITABLE) && !secure,
                component: has_iface(&seed.interfaces, COMPONENT),
            },
        });
    }
    nodes
}

fn read_tree(conn: &Connection, dest: &str) -> Result<Vec<Reported>, String> {
    if let Ok(seeds) = cache_items(conn, dest) {
        return Ok(finish(conn, seeds));
    }
    let mut seeds = Vec::new();
    let mut budget = MAX_NODES;
    let parent = Obj { bus: String::new(), path: NULL_PATH.into() };
    walk(conn, dest, ROOT, parent, 0, 0, &mut budget, &mut seeds)?;
    Ok(finish(conn, seeds))
}

fn action_list(conn: &Connection, object: &Obj) -> Result<Vec<String>, String> {
    if let Ok(actions) = call::<_, Vec<(String, String, String)>>(conn, &object.bus, &object.path, ACTION, "GetActions", &()) {
        return Ok(actions.into_iter().map(|(name, _, _)| name).collect());
    }
    let count: i32 = match call(conn, &object.bus, &object.path, ACTION, "GetNActions", &()) {
        Ok(count) => count,
        Err(_) => return Ok(Vec::new()),
    };
    let mut names = Vec::new();
    for index in 0..count.max(0) {
        let name: String = call(conn, &object.bus, &object.path, ACTION, "GetName", &index).unwrap_or_default();
        names.push(name);
    }
    Ok(names)
}

/// `InsertText` is `(position, text, length) -> b`. `position` is a character
/// offset. `length` is the byte count of `text`; the whole string is inserted
/// when that count is at most `length`.
fn insert_args(position: i32, text: &str) -> (i32, &str, i32) {
    let length = i32::try_from(text.len()).unwrap_or(i32::MAX);
    (position, text, length)
}

fn perform_call(conn: &Connection, object: &Obj, call_to_run: &Perform) -> Result<bool, String> {
    match call_to_run {
        Perform::Action { index } => call(conn, &object.bus, &object.path, ACTION, "DoAction", index),
        Perform::Insert { position, text } => {
            call(conn, &object.bus, &object.path, EDITABLE, "InsertText", &insert_args(*position, text))
        }
        Perform::GrabFocus => call(conn, &object.bus, &object.path, COMPONENT, "GrabFocus", &()),
    }
}

impl Registry for DbusRegistry {
    fn read_target(&mut self, target: TargetBinding) -> Result<Read, String> {
        self.ensure()?;
        let Some(conn) = self.bus.as_ref() else {
            return Err(NO_BUS.into());
        };
        let apps = applications(conn)?;
        for (dest, path) in apps {
            let Some(pid) = app_pid(conn, &dest, &path) else { continue };
            if pid != target.pid || ProcProbe.start_time(pid) != Some(target.start_time) {
                continue;
            }
            // This is the only application whose tree is read.
            return Ok(Read { nodes: read_tree(conn, &dest)? });
        }
        Ok(Read { nodes: Vec::new() })
    }

    fn action_names(&mut self, object: &Obj) -> Result<Vec<String>, String> {
        self.ensure()?;
        let Some(conn) = self.bus.as_ref() else {
            return Err(NO_BUS.into());
        };
        action_list(conn, object)
    }

    fn perform(&mut self, object: &Obj, call_to_run: &Perform) -> Result<bool, String> {
        self.ensure()?;
        let Some(conn) = self.bus.as_ref() else {
            return Err(NO_BUS.into());
        };
        perform_call(conn, object, call_to_run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn off_linux_refuses_before_any_bus() {
        use freefall_client_core::backend::AxAction;
        use freefall_client_core::privacy::TargetBinding;
        use freefall_client_core::protocol::AxElement;

        let mut ax = live();
        let target = TargetBinding { pid: 1, start_time: 2 };
        let err = ax.tree(target, [0.0, 0.0, 1.0, 1.0], [1, 1]).unwrap_err();
        assert_eq!(err, NOT_LINUX);
        assert_ne!(err, "AT-SPI is not built yet");
        assert!(ax.act(target, &AxElement::default(), &AxAction::Press).is_err());
    }

    fn obj_path(path: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(path).expect("object path")
    }

    #[test]
    fn insert_text_sends_position_text_and_byte_length() {
        use zbus::zvariant::DynamicType;

        // One character, two bytes. The third argument is the byte count.
        let args = insert_args(3, "é");
        assert_eq!(args, (3, "é", 2));
        assert_eq!(args.signature().to_string_no_parens(), "isi");
    }

    #[test]
    fn an_empty_bus_name_is_this_application_and_another_bus_is_not() {
        let dest = ":1.10";
        let path = "/org/a11y/atspi/accessible/4";
        let same = same_app_object("", path, dest).expect("empty name is this application");
        assert_eq!(same, Obj { bus: dest.into(), path: path.into() });
        assert!(same_app_object(":1.99", path, dest).is_none(), "another application is not read");
        assert!(same_app_object("", NULL_PATH, dest).is_none());
        assert!(same_app_object(dest, NULL_PATH, dest).is_none());
        assert!(!is_application_ref("", path), "the registry itself is not an application entry");
        assert!(!is_application_ref(dest, NULL_PATH));
        assert!(is_application_ref(dest, "/org/a11y/atspi/accessible/root"));

        let kept = seed_from_cache(
            dest,
            CacheItem {
                object: (String::new(), obj_path(path)),
                application: (String::new(), obj_path(NULL_PATH)),
                parent: (String::new(), obj_path(NULL_PATH)),
                index_in_parent: 1,
                child_count: 0,
                interfaces: vec!["Action".into()],
                name: "Save".into(),
                role: 43,
                description: String::new(),
                states: vec![1 << 8 | 1 << 24],
            },
        )
        .expect("cache item with an empty bus name");
        assert_eq!(kept.object.bus, dest);
        assert_eq!(kept.object.path, path);
        assert_eq!(kept.name, "Save");

        let other = seed_from_cache(
            dest,
            CacheItem {
                object: (":1.99".into(), obj_path(path)),
                application: (":1.99".into(), obj_path("/org/a11y/atspi/accessible/root")),
                parent: (String::new(), obj_path(NULL_PATH)),
                index_in_parent: 0,
                child_count: 0,
                interfaces: vec![],
                name: "Elsewhere".into(),
                role: 43,
                description: String::new(),
                states: vec![],
            },
        );
        assert!(other.is_none());

        let old = seed_from_old(
            dest,
            2,
            OldItem {
                object: (String::new(), obj_path("/org/a11y/atspi/accessible/8")),
                application: (String::new(), obj_path(NULL_PATH)),
                parent: (dest.into(), obj_path("/org/a11y/atspi/accessible/root")),
                children: vec![],
                interfaces: vec![],
                name: "Name".into(),
                role: 79,
                description: String::new(),
                states: vec![],
            },
        )
        .expect("old cache item with an empty bus name");
        assert_eq!(old.object, Obj { bus: dest.into(), path: "/org/a11y/atspi/accessible/8".into() });
        assert_eq!(old.index, 2);
    }
}
