//! The UI Automation backend: reads the bound target's accessibility tree and
//! acts on its elements without the pointer.
//!
//! [`UiaAccessibility`] is not called on the session thread. The session's
//! worker owns [`UiaOnWorker`] and calls `tree` and `act` there. COM is
//! created on that worker. The session thread only publishes the result.
//!
//! - Reads only the target's own top-level windows (pid plus creation time),
//!   one cache request per window, the control view only.
//! - A password field stays on the tree, so the field is recorded. Its value
//!   is never read, and nothing under it is walked. It is marked secure, and
//!   the core drops it from every table.
//! - Values are read only for fields, combo boxes and sliders, clipped to
//!   [`uia::MAX_VALUE_CHARS`].
//! - `act` works on the element the last `tree` read found (the session
//!   re-reads the tree right before it acts), matched by role, names and
//!   frame; anything else is `stale_target`.
//! - Background actions call only a pattern the control already supports:
//!   Invoke, Toggle, SelectionItem, ExpandCollapse, Value, Focus, and the
//!   LegacyIAccessible default action. No match is [`uia::NO_PATTERN`] and
//!   nothing is called. The pointer stays put, and no window message is posted.
//! - After a pattern call returns, the control is read again. The expected
//!   state keeps that pattern's existing via string (`ax-press`, `ax-focus`,
//!   `ax-value`). A call that returned without that state is
//!   [`uia::UNVERIFIED`], which is not success. A high-privilege failure is
//!   the existing `uia:` error, never `Ok`.

use std::collections::HashMap;
use std::ffi::c_void;

use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, ProcessProbe, TargetBinding};
use freefall_client_core::protocol::AxElement;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_Collapsed, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    ExpandCollapseState_Expanded, ExpandCollapseState_PartiallyExpanded, UIA_ExpandCollapsePatternId,
    UIA_HelpTextPropertyId, UIA_InvokePatternId, UIA_IsEnabledPropertyId, UIA_IsPasswordPropertyId,
    UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId, UIA_PATTERN_ID, UIA_ProcessIdPropertyId,
    UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
};
use windows::core::BSTR;

use crate::proc::WinProbe;
use crate::uia::{self, PressWay, UiaElement};
use crate::wnd;

/// Upper bounds for one read, so one walk cannot occupy the worker forever.
/// The core lists at most 150 elements anyway.
pub const MAX_NODES: usize = 4000;
pub const MAX_DEPTH: usize = 64;

/// A BSTR as a String (it derefs to its UTF-16 units).
fn string(b: &BSTR) -> String {
    String::from_utf16_lossy(b)
}

fn err(context: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("uia: {context}: {}", e.message())
}

pub struct UiaAccessibility {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    /// Every element of the last read, with the node it was listed as.
    last: Vec<(AxNode, IUIAutomationElement)>,
}

impl UiaAccessibility {
    pub fn new() -> Result<Self, String> {
        unsafe {
            // S_FALSE (already initialized) and RPC_E_CHANGED_MODE (another
            // apartment) both leave COM usable on this thread.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).map_err(err("create"))?;
            let cache = automation.CreateCacheRequest().map_err(err("cache request"))?;
            for p in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_HelpTextPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_ProcessIdPropertyId,
                UIA_BoundingRectanglePropertyId,
            ] {
                cache.AddProperty(p).map_err(err("cache property"))?;
            }
            cache.SetTreeScope(TreeScope_Subtree).map_err(err("cache scope"))?;
            cache.SetTreeFilter(&automation.ControlViewCondition().map_err(err("control view"))?).map_err(err("cache filter"))?;
            Ok(UiaAccessibility { automation, cache, last: Vec::new() })
        }
    }
}

/// One read: the budget and the pid start times seen so far.
struct Walk<'a> {
    region: [f64; 4],
    frame: [u32; 2],
    budget: usize,
    starts: HashMap<u32, Option<u64>>,
    flat: &'a mut Vec<(AxNode, IUIAutomationElement)>,
}

impl Walk<'_> {
    fn owner(&mut self, pid: u32) -> Option<TargetBinding> {
        let start = *self.starts.entry(pid).or_insert_with(|| WinProbe.start_time(pid));
        start.map(|start_time| TargetBinding { pid, start_time })
    }

    /// Read one cached element and its cached subtree. `secure`: under a
    /// password field, so nothing is read beyond what marks it secure.
    fn element(&mut self, el: &IUIAutomationElement, depth: usize, secure: bool) -> Option<UiaElement> {
        if self.budget == 0 {
            return None;
        }
        self.budget -= 1;
        unsafe {
            let control_type = el.CachedControlType().ok()?.0;
            // A failed password read is treated as secure, same as skip_value.
            // unwrap_or(false) used to publish the field's value.
            let is_password = secure || match el.CachedIsPassword() {
                Ok(b) => b.as_bool(),
                Err(_) => true,
            };
            let r = el.CachedBoundingRectangle().unwrap_or_default();
            let screen = [f64::from(r.left), f64::from(r.top), f64::from(r.right - r.left), f64::from(r.bottom - r.top)];
            let role = uia::role(control_type);
            let value = if !is_password && uia::reads_value(role) {
                el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.CurrentValue())
                    .ok()
                    .map(|v| uia::clip_value(&string(&v)))
                    .filter(|v| !v.is_empty())
            } else {
                None
            };
            let mut node = UiaElement {
                control_type,
                name: el.CachedName().map(|s| string(&s)).unwrap_or_default(),
                automation_id: el.CachedAutomationId().map(|s| string(&s)).unwrap_or_default(),
                help_text: el.CachedHelpText().map(|s| string(&s)).unwrap_or_default(),
                value,
                is_enabled: el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
                is_password,
                process_id: el.CachedProcessId().map(|p| p as u32).unwrap_or(0),
                rect: uia::to_frame(screen, self.region, self.frame),
                children: Vec::new(),
            };
            // The flat list `act` matches against: the node as the table
            // would list it (no children), with its owner.
            let owner = self.owner(node.process_id);
            let flat = uia::to_ax(&UiaElement { children: Vec::new(), ..node.clone() }, &|_| owner.map(|o| o.start_time));
            self.flat.push((flat, el.clone()));
            if !is_password
                && depth < MAX_DEPTH
                && let Ok(children) = el.GetCachedChildren()
            {
                let n = children.Length().unwrap_or(0);
                for i in 0..n {
                    if let Ok(c) = children.GetElement(i)
                        && let Some(child) = self.element(&c, depth + 1, is_password)
                    {
                        node.children.push(child);
                    }
                }
            }
            Some(node)
        }
    }
}

fn is_privilege(e: &windows::core::Error) -> bool {
    uia::hresult_kind(e.code().0 as u32) == uia::HResultKind::Privilege
}

/// `Ok(Some)` when the control implements the pattern. `Ok(None)` when it does
/// not: the caller must not call it. Privilege and any other failure come back
/// as the existing `uia:` error so they cannot be reported as success.
fn supported_pattern<T: windows::core::Interface>(
    el: &IUIAutomationElement,
    id: UIA_PATTERN_ID,
    context: &str,
) -> Result<Option<T>, String> {
    match unsafe { el.GetCurrentPatternAs::<T>(id) } {
        Ok(pattern) => Ok(Some(pattern)),
        Err(e) if is_privilege(&e) => Err(err(context)(e)),
        Err(e) if uia::pattern_absent(e.code().0 as u32) => Ok(None),
        Err(e) => Err(err(context)(e)),
    }
}

/// A pattern used only to read state. Absence is `None`. Privilege is an error.
fn peek_pattern<T: windows::core::Interface>(el: &IUIAutomationElement, id: UIA_PATTERN_ID) -> Result<Option<T>, String> {
    match unsafe { el.GetCurrentPatternAs::<T>(id) } {
        Ok(pattern) => Ok(Some(pattern)),
        Err(e) if is_privilege(&e) => Err(err("read")(e)),
        Err(_) => Ok(None),
    }
}

fn opt_bool(r: windows::core::Result<windows::core::BOOL>) -> Result<Option<bool>, String> {
    match r {
        Ok(b) => Ok(Some(b.as_bool())),
        Err(e) if is_privilege(&e) => Err(err("read")(e)),
        Err(_) => Ok(None),
    }
}

/// True when the value must not be read: a password field, or a field we
/// cannot classify. Privilege is the existing `uia:` error.
fn skip_value(el: &IUIAutomationElement, context: &str) -> Result<bool, String> {
    match unsafe { el.CurrentIsPassword() } {
        Ok(b) => Ok(b.as_bool()),
        Err(e) if is_privilege(&e) => Err(err(context)(e)),
        Err(_) => Ok(true),
    }
}

fn snapshot(el: &IUIAutomationElement) -> Result<uia::Seen, String> {
    let mut seen = uia::Seen::default();
    seen.name = match unsafe { el.CurrentName() } {
        Ok(b) => Some(string(&b)),
        Err(e) if is_privilege(&e) => return Err(err("read")(e)),
        Err(_) => None,
    };
    seen.enabled = opt_bool(unsafe { el.CurrentIsEnabled() })?;
    seen.offscreen = opt_bool(unsafe { el.CurrentIsOffscreen() })?;
    seen.focused = opt_bool(unsafe { el.CurrentHasKeyboardFocus() })?;
    if !skip_value(el, "read")?
        && let Some(pattern) = peek_pattern::<IUIAutomationValuePattern>(el, UIA_ValuePatternId)?
    {
        seen.value = match unsafe { pattern.CurrentValue() } {
            Ok(v) => Some(string(&v)),
            Err(e) if is_privilege(&e) => return Err(err("read")(e)),
            Err(_) => None,
        };
    }
    if let Some(pattern) = peek_pattern::<IUIAutomationTogglePattern>(el, UIA_TogglePatternId)? {
        seen.toggle = match unsafe { pattern.CurrentToggleState() } {
            Ok(state) => Some(state.0),
            Err(e) if is_privilege(&e) => return Err(err("read")(e)),
            Err(_) => None,
        };
    }
    if let Some(pattern) = peek_pattern::<IUIAutomationSelectionItemPattern>(el, UIA_SelectionItemPatternId)? {
        seen.selected = match unsafe { pattern.CurrentIsSelected() } {
            Ok(b) => Some(b.as_bool()),
            Err(e) if is_privilege(&e) => return Err(err("read")(e)),
            Err(_) => None,
        };
    }
    if let Some(pattern) = peek_pattern::<IUIAutomationExpandCollapsePattern>(el, UIA_ExpandCollapsePatternId)? {
        seen.expand = match unsafe { pattern.CurrentExpandCollapseState() } {
            Ok(state) => Some(state.0),
            Err(e) if is_privilege(&e) => return Err(err("read")(e)),
            Err(_) => None,
        };
    }
    Ok(seen)
}

enum Way {
    /// The control does not support this pattern. Nothing was called.
    Skip,
    Done(&'static str),
    /// The call itself failed. Another supported pattern may be tried.
    Fail(String),
}

enum Called {
    Returned,
    Failed(String),
}

fn perform(context: &str, result: windows::core::Result<()>) -> Result<Called, String> {
    match result {
        Ok(()) => Ok(Called::Returned),
        Err(e) if is_privilege(&e) => Err(err(context)(e)),
        Err(e) => Ok(Called::Failed(err(context)(e))),
    }
}

fn outcome(via: &'static str, expect: uia::Expect, after: &uia::Seen) -> Result<Way, String> {
    uia::judged(via, &expect, after).map(Way::Done).map_err(|e| e.to_string())
}

fn act_focus(el: &IUIAutomationElement) -> Result<Way, String> {
    match unsafe { el.CurrentIsKeyboardFocusable() } {
        Ok(b) if !b.as_bool() => return Ok(Way::Skip),
        Err(e) if is_privilege(&e) => return Err(err("focus")(e)),
        Err(_) => return Ok(Way::Skip),
        Ok(_) => {}
    }
    if let Called::Failed(msg) = perform("focus", unsafe { el.SetFocus() })? {
        return Ok(Way::Fail(msg));
    }
    let mut after = uia::Seen::default();
    after.focused = match unsafe { el.CurrentHasKeyboardFocus() } {
        Ok(b) => Some(b.as_bool()),
        Err(e) if is_privilege(&e) => return Err(err("focus")(e)),
        Err(_) => None,
    };
    outcome("ax-focus", uia::Expect::Focused, &after)
}

fn act_invoke(el: &IUIAutomationElement) -> Result<Way, String> {
    let Some(pattern) = supported_pattern::<IUIAutomationInvokePattern>(el, UIA_InvokePatternId, "invoke")? else {
        return Ok(Way::Skip);
    };
    let before = snapshot(el)?;
    if let Called::Failed(msg) = perform("invoke", unsafe { pattern.Invoke() })? {
        return Ok(Way::Fail(msg));
    }
    outcome("ax-press", uia::Expect::Changed(before), &snapshot(el)?)
}

fn act_toggle(el: &IUIAutomationElement) -> Result<Way, String> {
    let Some(pattern) = supported_pattern::<IUIAutomationTogglePattern>(el, UIA_TogglePatternId, "toggle")? else {
        return Ok(Way::Skip);
    };
    let before = match unsafe { pattern.CurrentToggleState() } {
        Ok(state) => state.0,
        Err(e) if is_privilege(&e) => return Err(err("toggle")(e)),
        Err(e) => return Ok(Way::Fail(err("toggle")(e))),
    };
    if let Called::Failed(msg) = perform("toggle", unsafe { pattern.Toggle() })? {
        return Ok(Way::Fail(msg));
    }
    let mut after = uia::Seen::default();
    after.toggle = match unsafe { pattern.CurrentToggleState() } {
        Ok(state) => Some(state.0),
        Err(e) if is_privilege(&e) => return Err(err("toggle")(e)),
        Err(_) => None,
    };
    outcome("ax-press", uia::Expect::Toggled { before }, &after)
}

fn act_select(el: &IUIAutomationElement) -> Result<Way, String> {
    let Some(pattern) = supported_pattern::<IUIAutomationSelectionItemPattern>(el, UIA_SelectionItemPatternId, "select")?
    else {
        return Ok(Way::Skip);
    };
    if let Called::Failed(msg) = perform("select", unsafe { pattern.Select() })? {
        return Ok(Way::Fail(msg));
    }
    let mut after = uia::Seen::default();
    after.selected = match unsafe { pattern.CurrentIsSelected() } {
        Ok(b) => Some(b.as_bool()),
        Err(e) if is_privilege(&e) => return Err(err("select")(e)),
        Err(_) => None,
    };
    outcome("ax-press", uia::Expect::Selected, &after)
}

fn act_expand(el: &IUIAutomationElement) -> Result<Way, String> {
    let Some(pattern) = supported_pattern::<IUIAutomationExpandCollapsePattern>(el, UIA_ExpandCollapsePatternId, "expand")?
    else {
        return Ok(Way::Skip);
    };
    let state = match unsafe { pattern.CurrentExpandCollapseState() } {
        Ok(state) => state.0,
        Err(e) if is_privilege(&e) => return Err(err("expand")(e)),
        Err(e) => return Ok(Way::Fail(err("expand")(e))),
    };
    let expect = if state == ExpandCollapseState_Collapsed.0 {
        if let Called::Failed(msg) = perform("expand", unsafe { pattern.Expand() })? {
            return Ok(Way::Fail(msg));
        }
        uia::Expect::Expanded
    } else if state == ExpandCollapseState_Expanded.0 || state == ExpandCollapseState_PartiallyExpanded.0 {
        if let Called::Failed(msg) = perform("expand", unsafe { pattern.Collapse() })? {
            return Ok(Way::Fail(msg));
        }
        uia::Expect::Collapsed
    } else {
        // A leaf exposes the pattern and has no expand or collapse to call.
        return Ok(Way::Skip);
    };
    let mut after = uia::Seen::default();
    after.expand = match unsafe { pattern.CurrentExpandCollapseState() } {
        Ok(state) => Some(state.0),
        Err(e) if is_privilege(&e) => return Err(err("expand")(e)),
        Err(_) => None,
    };
    outcome("ax-press", expect, &after)
}

fn act_default(el: &IUIAutomationElement) -> Result<Way, String> {
    let Some(pattern) =
        supported_pattern::<IUIAutomationLegacyIAccessiblePattern>(el, UIA_LegacyIAccessiblePatternId, "default action")?
    else {
        return Ok(Way::Skip);
    };
    let before = snapshot(el)?;
    if let Called::Failed(msg) = perform("default action", unsafe { pattern.DoDefaultAction() })? {
        return Ok(Way::Fail(msg));
    }
    outcome("ax-press", uia::Expect::Changed(before), &snapshot(el)?)
}

fn act_way(el: &IUIAutomationElement, way: PressWay) -> Result<Way, String> {
    match way {
        PressWay::Focus => act_focus(el),
        PressWay::Invoke => act_invoke(el),
        PressWay::Toggle => act_toggle(el),
        PressWay::Select => act_select(el),
        PressWay::ExpandCollapse => act_expand(el),
        PressWay::DefaultAction => act_default(el),
    }
}

/// `type #N "text"`: append through ValuePattern and read the value back.
/// A password field is not read and not written. Read-only fields refuse.
fn insert(el: &IUIAutomationElement, text: &str) -> Result<&'static str, String> {
    if skip_value(el, "set value")? {
        return Err(uia::NO_PATTERN.into());
    }
    let Some(pattern) = supported_pattern::<IUIAutomationValuePattern>(el, UIA_ValuePatternId, "set value")? else {
        return Err(uia::NO_PATTERN.into());
    };
    match unsafe { pattern.CurrentIsReadOnly() } {
        Ok(b) if b.as_bool() => return Err("no_ax_action: the field is read-only".into()),
        Ok(_) => {}
        Err(e) => return Err(err("set value")(e)),
    }
    let before = match unsafe { pattern.CurrentValue() } {
        Ok(v) => string(&v),
        Err(e) => return Err(err("set value")(e)),
    };
    let want = format!("{before}{text}");
    if let Err(e) = unsafe { pattern.SetValue(&BSTR::from(want.as_str())) } {
        return Err(err("set value")(e));
    }
    let after = match unsafe { pattern.CurrentValue() } {
        Ok(v) => string(&v),
        Err(e) if is_privilege(&e) => return Err(err("set value")(e)),
        Err(_) => return Err(uia::UNVERIFIED.into()),
    };
    let seen = uia::Seen { value: Some(after), ..uia::Seen::default() };
    uia::judged("ax-value", &uia::Expect::Value(want), &seen).map_err(|e| e.to_string())
}

/// Accessibility backend for the session worker. UI Automation objects live
/// in that thread's local storage, not on the session thread.
pub struct UiaOnWorker;

thread_local! {
    static UIA: std::cell::RefCell<Option<UiaAccessibility>> = const { std::cell::RefCell::new(None) };
}

impl Accessibility for UiaOnWorker {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        with_uia(|uia| uia.tree(target, region, frame))
    }
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        with_uia(|uia| uia.act(target, element, action))
    }
}

fn with_uia<T>(f: impl FnOnce(&mut UiaAccessibility) -> Result<T, String>) -> Result<T, String> {
    UIA.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(UiaAccessibility::new()?);
        }
        f(slot.as_mut().expect("uia"))
    })
}

impl Accessibility for UiaAccessibility {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.last.clear();
        let mut flat = Vec::new();
        let mut walk = Walk { region, frame, budget: MAX_NODES, starts: HashMap::new(), flat: &mut flat };
        let mut roots = Vec::new();
        // Only the target's own windows: another process's tree is never read.
        let windows: Vec<_> = wnd::list().into_iter().filter(|w| w.info.owner == target && w.info.on_screen).collect();
        let mut missed = 0;
        for w in &windows {
            let hwnd = HWND(w.ax_root as *mut c_void);
            let Ok(root) = (unsafe { self.automation.ElementFromHandleBuildCache(hwnd, &self.cache) }) else {
                missed += 1; // the window closed between the listing and the read
                continue;
            };
            if let Some(u) = walk.element(&root, 0, false) {
                let starts = walk.starts.clone();
                roots.push(uia::to_ax(&u, &|pid| starts.get(&pid).copied().flatten()));
            }
        }
        self.last = flat;
        // Every on-screen window failed to bind. An empty Ok would look like
        // an app with no controls.
        if !windows.is_empty() && missed == windows.len() {
            return Err("uia: could not read the window".into());
        }
        Ok(roots)
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        let el = self
            .last
            .iter()
            .find(|(n, _)| n.owner == Some(target) && !n.secure && uia::same_element(element, n))
            .map(|(_, el)| el.clone())
            .ok_or("stale_target")?;
        match action {
            AxAction::Focus => match act_focus(&el)? {
                Way::Done(via) => Ok(via),
                Way::Skip => Err(uia::NO_PATTERN.into()),
                Way::Fail(msg) => Err(msg),
            },
            AxAction::Press => {
                let mut failed: Option<String> = None;
                for &way in uia::press_ways(&element.role) {
                    match act_way(&el, way)? {
                        Way::Skip => {}
                        Way::Done(via) => return Ok(via),
                        Way::Fail(msg) => failed = Some(msg),
                    }
                }
                // A failed call keeps that error. No supported pattern means nothing was called.
                Err(failed.unwrap_or_else(|| uia::NO_PATTERN.into()))
            }
            AxAction::Insert(text) => insert(&el, text),
        }
    }
}
