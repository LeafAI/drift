//! Native macOS backends for `window_list`, `window_tree`, `window_action`, and `window_ocr`.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::Mutex;

use accessibility_sys::{
    AXError, AXUIElementCopyActionNames, AXUIElementCopyAttributeValue,
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementCreateSystemWide,
    AXUIElementIsAttributeSettable, AXUIElementPerformAction, AXUIElementRef,
    AXUIElementSetAttributeValue, AXValueGetTypeID, AXValueGetValue, AXValueRef,
    kAXChildrenAttribute, kAXEnabledAttribute, kAXErrorSuccess, kAXFocusedAttribute,
    kAXFocusedUIElementAttribute, kAXPositionAttribute, kAXPressAction, kAXRoleAttribute,
    kAXSizeAttribute, kAXTitleAttribute, kAXValueAttribute, kAXValueTypeCGPoint,
    kAXValueTypeCGSize,
};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFGetTypeID, CFRelease, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::display::{
    CGDisplayBounds, CGGetActiveDisplayList, CGPoint, CGSize, CGWindowListCopyWindowInfo,
    kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionIncludingWindow,
    kCGWindowListOptionOnScreenOnly,
};
use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

use crate::types::{Bounds, OcrObservation, UiElement, WindowInfo};

unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGPreflightScreenCaptureAccess() -> bool;
}

/// Check whether this process currently holds macOS Accessibility permission.
pub fn has_accessibility_permission() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Check whether this process currently holds macOS Screen Recording permission.
pub fn has_screen_recording_permission() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

fn require_accessibility_permission(tool: &str) -> Result<(), String> {
    if !has_accessibility_permission() {
        return Err(format!(
            "{tool} requires macOS Accessibility permission (missing or invalidated after binary rebuild). Re-enable Drift in System Settings > Privacy & Security > Accessibility and restart."
        ));
    }
    Ok(())
}

fn require_screen_recording_permission(tool: &str) -> Result<(), String> {
    if !has_screen_recording_permission() {
        return Err(format!(
            "{tool} requires macOS Screen Recording permission (missing or invalidated after binary rebuild — note that macOS may report this as declined even when the binary hash changed). Re-enable Drift in System Settings > Privacy & Security > Screen Recording and restart."
        ));
    }
    Ok(())
}

fn dict_get_i64(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<i64> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    if (*val).is_null() || unsafe { CFGetTypeID(*val) != CFNumber::type_id() } {
        return None;
    }
    let num = unsafe { CFNumber::wrap_under_get_rule((*val) as *const _) };
    num.to_i64()
}

fn dict_get_bool(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<bool> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    if (*val).is_null() || unsafe { CFGetTypeID(*val) != CFBoolean::type_id() } {
        return None;
    }
    let b = unsafe { CFBoolean::wrap_under_get_rule((*val) as *const _) };
    Some(b.into())
}

fn dict_get_string(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<String> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    if (*val).is_null() || unsafe { CFGetTypeID(*val) != CFString::type_id() } {
        return None;
    }
    let s = unsafe { CFString::wrap_under_get_rule((*val) as *const _) };
    Some(s.to_string())
}

fn dict_get_f64(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<f64> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    if (*val).is_null() || unsafe { CFGetTypeID(*val) != CFNumber::type_id() } {
        return None;
    }
    let num = unsafe { CFNumber::wrap_under_get_rule((*val) as *const _) };
    num.to_f64()
}

fn dict_get_bounds(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<Bounds> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    let bounds_dict: CFDictionary<CFString, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule((*val) as CFDictionaryRef) };
    let x = dict_get_f64(&bounds_dict, "X")?;
    let y = dict_get_f64(&bounds_dict, "Y")?;
    let width = dict_get_f64(&bounds_dict, "Width")?;
    let height = dict_get_f64(&bounds_dict, "Height")?;
    Some(Bounds::new(x, y, width, height))
}

/// Query active displays and their bounds in global top-left screen coordinates.
fn active_display_bounds() -> Vec<(u32, Bounds)> {
    const MAX_DISPLAYS: u32 = 16;
    let mut ids = [0u32; MAX_DISPLAYS as usize];
    let mut count: u32 = 0;
    let err = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Vec::new();
    }
    ids.into_iter()
        .take(count as usize)
        .map(|id| {
            let r = unsafe { CGDisplayBounds(id) };
            (id, Bounds::new(r.origin.x, r.origin.y, r.size.width, r.size.height))
        })
        .collect()
}

/// Find the display ID containing `bounds`' center, or with the largest intersection area.
fn display_for_bounds(bounds: &Bounds, displays: &[(u32, Bounds)]) -> Option<u32> {
    if displays.is_empty() || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return None;
    }
    let (cx, cy) = bounds.center();
    if let Some((id, _)) = displays
        .iter()
        .find(|(_, d)| cx >= d.x && cx < d.x + d.width && cy >= d.y && cy < d.y + d.height)
    {
        return Some(*id);
    }
    displays
        .iter()
        .map(|(id, d)| {
            let ix = (bounds.x + bounds.width).min(d.x + d.width) - bounds.x.max(d.x);
            let iy = (bounds.y + bounds.height).min(d.y + d.height) - bounds.y.max(d.y);
            let area = if ix > 0.0 && iy > 0.0 { ix * iy } else { 0.0 };
            (*id, area)
        })
        .filter(|(_, area)| *area > 0.0)
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(id, _)| id)
}

/// Map `space_id -> 1-based space_index` within each managed display via SkyLight/CGS.
fn space_index_map() -> std::collections::HashMap<u64, u32> {
    unsafe extern "C" {
        fn CGSMainConnectionID() -> i32;
        fn CGSCopyManagedDisplaySpaces(cid: i32) -> CFArrayRef;
    }
    let mut map = std::collections::HashMap::new();
    let cid = unsafe { CGSMainConnectionID() };
    if cid == 0 {
        return map;
    }
    let raw = unsafe { CGSCopyManagedDisplaySpaces(cid) };
    if raw.is_null() {
        return map;
    }
    let displays: CFArray<CFDictionary<CFString, *const c_void>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    for i in 0..displays.len() {
        let Some(disp_dict) = displays.get(i) else { continue };
        let key = CFString::new("Spaces");
        let Some(spaces_ptr) = disp_dict.find(&key) else { continue };
        let spaces: CFArray<CFDictionary<CFString, *const c_void>> =
            unsafe { CFArray::wrap_under_get_rule((*spaces_ptr) as CFArrayRef) };
        for j in 0..spaces.len() {
            let Some(sp_dict) = spaces.get(j) else { continue };
            if let Some(id) = dict_get_i64(&sp_dict, "ManagedSpaceID") {
                map.insert(id as u64, (j + 1) as u32);
            }
        }
    }
    map
}

/// Return the primary Space ID for a single `window_id` via SkyLight/CGS.
fn space_id_for_window(window_id: u32) -> Option<u64> {
    unsafe extern "C" {
        fn CGSMainConnectionID() -> i32;
        fn CGSCopySpacesForWindows(cid: i32, mask: i32, window_ids: CFArrayRef) -> CFArrayRef;
    }
    const K_CGS_ALL_SPACES_MASK: i32 = 0x7;
    let cid = unsafe { CGSMainConnectionID() };
    if cid == 0 {
        return None;
    }
    let wid_num = CFNumber::from(window_id as i32);
    let wid_arr = CFArray::from_CFTypes(&[wid_num]);
    let raw = unsafe {
        CGSCopySpacesForWindows(cid, K_CGS_ALL_SPACES_MASK, wid_arr.as_concrete_TypeRef())
    };
    if raw.is_null() {
        return None;
    }
    let spaces: CFArray<CFNumber> = unsafe { CFArray::wrap_under_create_rule(raw) };
    spaces.get(0).and_then(|n| n.to_i64()).map(|id| id as u64)
}

/// Best-effort backfill of missing window titles (common on other Spaces) using ScreenCaptureKit.
fn backfill_titles_from_sck(windows: &mut [WindowInfo]) {
    if !has_screen_recording_permission() {
        return;
    }
    let needs_title = windows.iter().any(|w| {
        w.layer == 0 && w.title.is_none() && w.bounds.width > 0.0 && w.bounds.height > 0.0
    });
    if !needs_title {
        return;
    }

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2_foundation::NSError;
    use objc2_screen_capture_kit::SCShareableContent;
    use std::sync::{Arc, mpsc};

    ensure_app_kit_init();
    let (tx, rx) = mpsc::channel::<Option<Retained<SCShareableContent>>>();
    #[allow(clippy::arc_with_non_send_sync)]
    let tx = Arc::new(Mutex::new(Some(tx)));
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let sender = tx.lock().ok().and_then(|mut g| g.take());
        let Some(sender) = sender else { return };
        if !err.is_null() || content.is_null() {
            let _ = sender.send(None);
        } else {
            let _ = sender.send(unsafe { Retained::retain(content) });
        }
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true,
            false,
            &block,
        );
    }
    let Ok(Some(content)) = rx.recv_timeout(std::time::Duration::from_millis(400)) else {
        return;
    };
    let mut titles = std::collections::HashMap::new();
    let sc_wins = unsafe { content.windows() };
    for sc_w in sc_wins.iter() {
        let id = unsafe { sc_w.windowID() };
        if let Some(t) = unsafe { sc_w.title() } {
            let s = t.to_string();
            if !s.is_empty() {
                titles.insert(id, s);
            }
        }
    }
    for w in windows.iter_mut() {
        if w.title.is_none()
            && let Some(t) = titles.remove(&w.window_id)
        {
            w.title = Some(t);
        }
    }
}

/// Fast single-window on-screen check (avoids copying the full window list during polling).
fn is_window_on_screen(window_id: u32) -> bool {
    let raw = unsafe { CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, window_id) };
    if raw.is_null() {
        return false;
    }
    let array: CFArray<CFDictionary<CFString, *const c_void>> =
        unsafe { CFArray::wrap_under_create_rule(raw as CFArrayRef) };
    array.get(0).and_then(|dict| dict_get_bool(&dict, "kCGWindowIsOnscreen")).unwrap_or(false)
}

/// Enumerate open OS windows using CoreGraphics (`CGWindowListCopyWindowInfo`),
/// enriched with `display_id`, `space_id`/`space_index`, and best-effort title backfill.
pub fn list_windows(on_screen_only: bool) -> Result<Vec<WindowInfo>, String> {
    let options = if on_screen_only {
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements
    } else {
        // kCGWindowListOptionAll (0) includes windows on other Spaces/desktops
        // as well as minimized and off-screen windows.
        kCGWindowListExcludeDesktopElements
    };

    let raw = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
    if raw.is_null() {
        return Err("CGWindowListCopyWindowInfo returned null".into());
    }

    let array: CFArray<CFDictionary<CFString, *const c_void>> =
        unsafe { CFArray::wrap_under_create_rule(raw as CFArrayRef) };

    let displays = active_display_bounds();
    let spaces_idx = space_index_map();

    let mut windows = Vec::with_capacity(array.len() as usize);
    for i in 0..array.len() {
        let Some(dict_ref) = array.get(i) else {
            continue;
        };
        let window_id = dict_get_i64(&dict_ref, "kCGWindowNumber").unwrap_or(0) as u32;
        let owner_name = dict_get_string(&dict_ref, "kCGWindowOwnerName").unwrap_or_default();
        let pid = dict_get_i64(&dict_ref, "kCGWindowOwnerPID").unwrap_or(0) as i32;
        let title = dict_get_string(&dict_ref, "kCGWindowName").filter(|s| !s.is_empty());
        let layer = dict_get_i64(&dict_ref, "kCGWindowLayer").unwrap_or(0) as i32;
        let on_screen = dict_get_bool(&dict_ref, "kCGWindowIsOnscreen").unwrap_or(false);
        let bounds = dict_get_bounds(&dict_ref, "kCGWindowBounds")
            .unwrap_or_else(|| Bounds::new(0.0, 0.0, 0.0, 0.0));
        let display_id = display_for_bounds(&bounds, &displays);
        let space_id = if layer == 0 { space_id_for_window(window_id) } else { None };
        let space_index = space_id.and_then(|sid| spaces_idx.get(&sid).copied());

        windows.push(WindowInfo {
            window_id,
            owner_name,
            pid,
            title,
            layer,
            on_screen,
            bounds,
            display_id,
            space_id,
            space_index,
        });
    }

    backfill_titles_from_sck(&mut windows);

    Ok(windows)
}

fn ax_copy_attr(el: AXUIElementRef, attr: &str) -> Result<CFTypeRef, AXError> {
    let cf_attr = CFString::new(attr);
    let mut value: CFTypeRef = std::ptr::null();
    let err =
        unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_concrete_TypeRef(), &mut value) };
    if err != kAXErrorSuccess {
        return Err(err);
    }
    Ok(value)
}

fn ax_get_string(el: AXUIElementRef, attr: &str) -> Option<String> {
    let raw = ax_copy_attr(el, attr).ok()?;
    if raw.is_null() {
        return None;
    }
    let type_id = unsafe { CFGetTypeID(raw) };
    if type_id != CFString::type_id() {
        unsafe { CFRelease(raw) };
        return None;
    }
    let s = unsafe { CFString::wrap_under_create_rule(raw as *const _) };
    Some(s.to_string())
}

/// Read `kAXValueAttribute` safely, handling `CFString`, `CFBoolean`, and `CFNumber`
/// without aborting on non-string values (common on checkboxes, sliders, and windows).
fn ax_get_value_string(el: AXUIElementRef) -> Option<String> {
    let raw = ax_copy_attr(el, kAXValueAttribute).ok()?;
    if raw.is_null() {
        return None;
    }
    let type_id = unsafe { CFGetTypeID(raw) };
    if type_id == CFString::type_id() {
        let s = unsafe { CFString::wrap_under_create_rule(raw as *const _) };
        return Some(s.to_string());
    }
    if type_id == CFBoolean::type_id() {
        let b: bool = unsafe { CFBoolean::wrap_under_create_rule(raw as *const _) }.into();
        return Some(b.to_string());
    }
    if type_id == CFNumber::type_id() {
        let n = unsafe { CFNumber::wrap_under_create_rule(raw as *const _) };
        if let Some(i) = n.to_i64() {
            return Some(i.to_string());
        }
        if let Some(f) = n.to_f64() {
            return Some(f.to_string());
        }
        return None;
    }
    unsafe { CFRelease(raw) };
    None
}

fn ax_get_bool(el: AXUIElementRef, attr: &str) -> Option<bool> {
    let raw = ax_copy_attr(el, attr).ok()?;
    if raw.is_null() {
        return None;
    }
    let type_id = unsafe { CFGetTypeID(raw) };
    if type_id != CFBoolean::type_id() {
        unsafe { CFRelease(raw) };
        return None;
    }
    let b = unsafe { CFBoolean::wrap_under_create_rule(raw as *const _) };
    Some(b.into())
}

fn ax_get_bounds(el: AXUIElementRef) -> Option<Bounds> {
    let pos_raw = ax_copy_attr(el, kAXPositionAttribute).ok()?;
    if pos_raw.is_null() {
        return None;
    }
    let Ok(size_raw) = ax_copy_attr(el, kAXSizeAttribute) else {
        unsafe { CFRelease(pos_raw) };
        return None;
    };
    if size_raw.is_null() {
        unsafe { CFRelease(pos_raw) };
        return None;
    }

    let ax_value_tid = unsafe { AXValueGetTypeID() };
    let mut point = CGPoint::new(0.0, 0.0);
    let mut size = CGSize::new(0.0, 0.0);

    let ok_pos = unsafe { CFGetTypeID(pos_raw) == ax_value_tid }
        && unsafe {
            AXValueGetValue(
                pos_raw as AXValueRef,
                kAXValueTypeCGPoint,
                (&mut point as *mut CGPoint) as *mut c_void,
            )
        };
    let ok_size = unsafe { CFGetTypeID(size_raw) == ax_value_tid }
        && unsafe {
            AXValueGetValue(
                size_raw as AXValueRef,
                kAXValueTypeCGSize,
                (&mut size as *mut CGSize) as *mut c_void,
            )
        };

    unsafe {
        CFRelease(pos_raw);
        CFRelease(size_raw);
    }

    if ok_pos && ok_size {
        Some(Bounds::new(point.x, point.y, size.width, size.height))
    } else {
        None
    }
}

fn walk_ax_element(el: AXUIElementRef, depth: usize, max_depth: usize) -> UiElement {
    let role = ax_get_string(el, kAXRoleAttribute).unwrap_or_else(|| "Unknown".into());
    let title = ax_get_string(el, kAXTitleAttribute).filter(|s| !s.is_empty());
    let value = ax_get_value_string(el).filter(|s| !s.is_empty());
    let enabled = ax_get_bool(el, kAXEnabledAttribute);
    let focused = ax_get_bool(el, kAXFocusedAttribute);
    let bounds = ax_get_bounds(el);

    let mut children = Vec::new();
    if depth < max_depth
        && let Ok(children_raw) = ax_copy_attr(el, kAXChildrenAttribute)
        && !children_raw.is_null()
    {
        if unsafe { CFGetTypeID(children_raw) == CFArray::<*const c_void>::type_id() } {
            let arr: CFArray<*const c_void> =
                unsafe { CFArray::wrap_under_create_rule(children_raw as CFArrayRef) };
            for i in 0..arr.len() {
                if let Some(child_ptr) = arr.get(i) {
                    let child_el = (*child_ptr) as AXUIElementRef;
                    if !child_el.is_null() {
                        children.push(walk_ax_element(child_el, depth + 1, max_depth));
                    }
                }
            }
        } else {
            unsafe { CFRelease(children_raw) };
        }
    }

    UiElement { role, title, value, enabled, focused, bounds, children }
}

/// Whether `pid` is a Chromium browser, which exposes page content only on request.
fn is_chromium_browser(pid: i32) -> bool {
    const BUNDLES: [&str; 6] = [
        "com.operasoftware.",
        "com.google.Chrome",
        "com.microsoft.edgemac",
        "com.brave.Browser",
        "com.vivaldi.Vivaldi",
        "org.chromium.Chromium",
    ];
    objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|app| app.bundleIdentifier())
        .is_some_and(|id| BUNDLES.iter().any(|b| id.to_string().starts_with(b)))
}

/// The accessibility element of `pid`, with the full tree of Electron apps and Chromium browsers
/// switched on.
///
/// Until then they list no `AXPress` on their buttons, or expose no page content at all.
/// Electron takes `AXManualAccessibility`; browsers take `AXEnhancedUserInterface`.
fn ax_app(pid: i32) -> AXUIElementRef {
    static ENABLED: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return app;
    }
    let Ok(mut enabled) = ENABLED.lock() else { return app };
    if !enabled.contains(&pid) {
        let mut switched = ax_set_bool(app, "AXManualAccessibility");
        if !switched && is_chromium_browser(pid) {
            // Chromium reports an error here even though the setting takes effect.
            ax_set_bool(app, "AXEnhancedUserInterface");
            switched = true;
        }
        if switched {
            enabled.insert(pid);
            // The app updates its tree asynchronously.
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    }
    app
}

/// Inspect the accessibility UI element tree for `pid`.
pub fn window_tree(pid: i32, max_depth: usize) -> Result<UiElement, String> {
    require_accessibility_permission("window_tree")?;
    let app = ax_app(pid);
    if app.is_null() {
        return Err(format!("AXUIElementCreateApplication failed for pid {pid}"));
    }
    let tree = walk_ax_element(app, 0, max_depth);
    unsafe { CFRelease(app as CFTypeRef) };
    Ok(tree)
}

/// Perform a pointer click at global screen coordinates `(x, y)` (top-left origin).
pub fn mouse_click(x: f64, y: f64, right: bool, double: bool) -> Result<(), String> {
    require_accessibility_permission("window_action")?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| "failed to create CGEventSource".to_string())?;
    let point = CGPoint::new(x, y);

    // Move the cursor to the target position first so the window server updates
    // hit-testing before the mouse down event arrives.
    if let Ok(move_ev) = CGEvent::new_mouse_event(
        source.clone(),
        CGEventType::MouseMoved,
        point,
        CGMouseButton::Left,
    ) {
        move_ev.post(CGEventTapLocation::HID);
        std::thread::sleep(std::time::Duration::from_millis(15));
    }

    let (down_type, up_type, button) = if right {
        (CGEventType::RightMouseDown, CGEventType::RightMouseUp, CGMouseButton::Right)
    } else {
        (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, CGMouseButton::Left)
    };

    let clicks = if double { 2 } else { 1 };
    for i in 0..clicks {
        let down = CGEvent::new_mouse_event(source.clone(), down_type, point, button)
            .map_err(|_| "failed to create mouse down CGEvent".to_string())?;
        let up = CGEvent::new_mouse_event(source.clone(), up_type, point, button)
            .map_err(|_| "failed to create mouse up CGEvent".to_string())?;
        down.post(CGEventTapLocation::HID);
        std::thread::sleep(std::time::Duration::from_millis(5));
        up.post(CGEventTapLocation::HID);
        if i + 1 < clicks {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    Ok(())
}

/// The app (and optionally the window) that should receive input without being activated.
#[derive(Clone, Copy)]
pub struct Target {
    pub pid: i32,
    window: Option<(u32, Bounds)>,
}

/// Resolve `window_id` / `pid` into a [`Target`]; `None` when the caller named neither.
pub fn resolve_target(window_id: Option<u32>, pid: Option<i32>) -> Result<Option<Target>, String> {
    let Some(id) = window_id else {
        return Ok(pid.map(|pid| Target { pid, window: None }));
    };
    let win = list_windows(false)?
        .into_iter()
        .find(|w| w.window_id == id)
        .ok_or_else(|| format!("window_id {id} not found"))?;
    if pid.is_some_and(|p| p != win.pid) {
        return Err(format!("window_id {id} belongs to pid {}, not the given pid", win.pid));
    }
    Ok(Some(Target { pid: win.pid, window: Some((id, win.bounds)) }))
}

fn same_frame(a: &Bounds, b: &Bounds) -> bool {
    (a.x - b.x).abs() < 2.0
        && (a.y - b.y).abs() < 2.0
        && (a.width - b.width).abs() < 2.0
        && (a.height - b.height).abs() < 2.0
}

/// Whether the window referenced by `el`'s attribute `attr` has the frame `bounds`.
fn ax_window_matches(el: AXUIElementRef, attr: &str, bounds: &Bounds) -> bool {
    let Ok(raw) = ax_copy_attr(el, attr) else { return false };
    if raw.is_null() {
        return false;
    }
    let found = ax_get_bounds(raw as AXUIElementRef);
    unsafe { CFRelease(raw) };
    found.is_some_and(|b| same_frame(&b, bounds))
}

/// Keys sent to a process land in its focused window. Refuse when that is not the requested one.
fn require_key_window(target: Target) -> Result<(), String> {
    let Some((id, bounds)) = target.window else { return Ok(()) };
    let app = ax_app(target.pid);
    if app.is_null() {
        return Err(format!("AXUIElementCreateApplication failed for pid {}", target.pid));
    }
    let ok = ax_window_matches(app, "AXFocusedWindow", &bounds);
    unsafe { CFRelease(app as CFTypeRef) };
    if !ok {
        return Err(format!(
            "window_id {id} is not its app's focused window, so keys could reach another window. Click inside it first."
        ));
    }
    Ok(())
}

fn post_to_pid(pid: i32, event: &CGEvent) {
    use foreign_types_shared::ForeignType;
    unsafe extern "C" {
        fn CGEventPostToPid(pid: i32, event: core_graphics::sys::CGEventRef);
    }
    unsafe { CGEventPostToPid(pid, event.as_ptr()) };
}

/// Store the key's characters in the event. Electron ignores some background keys (Return,
/// letters in an editor) whose characters are left for the system to derive from the keycode.
fn attach_characters(event: &CGEvent, shift: bool) {
    use foreign_types_shared::ForeignType;
    unsafe extern "C" {
        fn CGEventKeyboardGetUnicodeString(
            event: core_graphics::sys::CGEventRef,
            max_length: usize,
            actual_length: *mut usize,
            string: *mut u16,
        );
    }
    let mut buf = [0u16; 4];
    let mut len = 0;
    unsafe {
        CGEventKeyboardGetUnicodeString(event.as_ptr(), buf.len(), &mut len, buf.as_mut_ptr())
    };
    if len == 1 && shift {
        // The characters were derived before the modifier flags were applied.
        buf[0] = shifted_us(buf[0]);
    }
    if len > 0 {
        event.set_string_from_utf16_unchecked(&buf[..len.min(buf.len())]);
    }
}

/// The character Shift produces on the US layout that [`key_name_to_code`] assumes.
fn shifted_us(unit: u16) -> u16 {
    const PLAIN: &[u8] = b"`1234567890-=[]\\;',./";
    const SHIFTED: &[u8] = b"~!@#$%^&*()_+{}|:\"<>?";
    let Ok(byte) = u8::try_from(unit) else { return unit };
    match PLAIN.iter().position(|&c| c == byte) {
        Some(i) => SHIFTED[i].into(),
        None => byte.to_ascii_uppercase().into(),
    }
}

/// Whether `el` lists `AXPress`. Performing it on an element that does not (common for labels in
/// SwiftUI lists) can still return success while doing nothing.
fn ax_supports_press(el: AXUIElementRef) -> bool {
    let mut names: CFArrayRef = std::ptr::null();
    let err = unsafe { AXUIElementCopyActionNames(el, &mut names) };
    if err != kAXErrorSuccess || names.is_null() {
        return false;
    }
    let names: CFArray<CFString> = unsafe { CFArray::wrap_under_create_rule(names) };
    names.iter().any(|name| name.to_string() == kAXPressAction)
}

/// Set a boolean attribute to true without asking whether it is settable.
fn ax_set_bool(el: AXUIElementRef, attr: &str) -> bool {
    let attr = CFString::new(attr);
    unsafe {
        AXUIElementSetAttributeValue(
            el,
            attr.as_concrete_TypeRef(),
            CFBoolean::true_value().as_CFTypeRef(),
        ) == kAXErrorSuccess
    }
}

/// Whether `el` is a generic web container (`AXGroup` backed by a DOM node).
fn ax_is_web_group(el: AXUIElementRef, role: &str) -> bool {
    if role != "AXGroup" {
        return false;
    }
    let Ok(classes) = ax_copy_attr(el, "AXDOMClassList") else { return false };
    if !classes.is_null() {
        unsafe { CFRelease(classes) };
    }
    true
}

/// Set a boolean attribute such as `AXFocused` or `AXSelected`, if `el` allows it.
fn ax_set_true(el: AXUIElementRef, attr: &str) -> bool {
    let attr = CFString::new(attr);
    let mut settable = 0u8;
    let err = unsafe {
        AXUIElementIsAttributeSettable(
            el,
            attr.as_concrete_TypeRef(),
            (&mut settable as *mut u8).cast(),
        )
    };
    err == kAXErrorSuccess
        && settable != 0
        && unsafe {
            AXUIElementSetAttributeValue(
                el,
                attr.as_concrete_TypeRef(),
                CFBoolean::true_value().as_CFTypeRef(),
            )
        } == kAXErrorSuccess
}

/// Apply the accessibility equivalent of a left click to `el`, if it has one.
fn ax_activate_element(el: AXUIElementRef, role: &str) -> Option<&'static str> {
    if ax_supports_press(el) {
        let action = CFString::new(kAXPressAction);
        let err = unsafe { AXUIElementPerformAction(el, action.as_concrete_TypeRef()) };
        return (err == kAXErrorSuccess).then_some("ax_press");
    }
    match role {
        "AXTextField" | "AXTextArea" | "AXComboBox" => {
            ax_set_true(el, kAXFocusedAttribute).then_some("ax_focus")
        }
        "AXRow" => ax_set_true(el, "AXSelected").then_some("ax_select"),
        _ => None,
    }
}

const MAX_PRESSABLE_GROUP_HEIGHT: f64 = 64.0;

/// Press, focus or select the target app's element at `(x, y)` without activating the app or
/// moving the cursor. Returns what was done, or `None` when accessibility offers nothing.
fn ax_click_in_background(target: Target, x: f64, y: f64) -> Option<&'static str> {
    let app = ax_app(target.pid);
    if app.is_null() {
        return None;
    }
    let mut hit: AXUIElementRef = std::ptr::null_mut();
    let err = unsafe { AXUIElementCopyElementAtPosition(app, x as f32, y as f32, &mut hit) };
    unsafe { CFRelease(app as CFTypeRef) };
    if err != kAXErrorSuccess || hit.is_null() {
        return None;
    }
    if target.window.is_some_and(|(_, bounds)| !ax_window_matches(hit, "AXWindow", &bounds)) {
        unsafe { CFRelease(hit as CFTypeRef) };
        return None;
    }
    // The hit element is often a label inside the control, so look a few parents up.
    let mut element = hit;
    let mut done = None;
    for level in 0..4 {
        let role = ax_get_string(element, kAXRoleAttribute).unwrap_or_default();
        if role == "AXWindow" {
            break;
        }
        // Pressing a web container clicks its middle, not (x, y). Editors list AXPress on one.
        // A control-sized one is a clickable `div`, where the middle is as good as (x, y).
        if level > 0
            && ax_is_web_group(element, &role)
            && ax_get_bounds(element).is_none_or(|b| b.height > MAX_PRESSABLE_GROUP_HEIGHT)
        {
            done = None;
        } else {
            done = ax_activate_element(element, &role);
        }
        if done.is_some() || role == "AXRow" {
            break;
        }
        let Ok(parent) = ax_copy_attr(element, "AXParent") else { break };
        if parent.is_null() {
            break;
        }
        unsafe { CFRelease(element as CFTypeRef) };
        element = parent as AXUIElementRef;
    }
    unsafe { CFRelease(element as CFTypeRef) };
    done
}

/// Set the point relative to the window's top-left corner. Chromium views such as VS Code's
/// editor ignore a background mouse event that only has the global location.
fn set_window_location(event: &CGEvent, point: CGPoint) {
    use foreign_types_shared::ForeignType;
    unsafe extern "C" {
        fn CGEventSetWindowLocation(event: core_graphics::sys::CGEventRef, point: CGPoint);
    }
    unsafe { CGEventSetWindowLocation(event.as_ptr(), point) };
}

/// Click inside the target app without activating it. Returns the delivery method used.
pub fn background_click(
    target: Target,
    x: f64,
    y: f64,
    right: bool,
    double: bool,
) -> Result<&'static str, String> {
    require_accessibility_permission("window_action")?;
    if let Some((id, b)) = target.window
        && !(x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height)
    {
        return Err(format!("({x}, {y}) is outside window_id {id}"));
    }
    if !right
        && !double
        && let Some(method) = ax_click_in_background(target, x, y)
    {
        return Ok(method);
    }
    let source = CGEventSource::new(CGEventSourceStateID::Private)
        .map_err(|_| "failed to create CGEventSource".to_string())?;
    let (down, up, button) = if right {
        (CGEventType::RightMouseDown, CGEventType::RightMouseUp, CGMouseButton::Right)
    } else {
        (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, CGMouseButton::Left)
    };
    let send = |kind: CGEventType, click: i64| -> Result<(), String> {
        let ev = CGEvent::new_mouse_event(source.clone(), kind, CGPoint::new(x, y), button)
            .map_err(|_| "failed to create mouse CGEvent".to_string())?;
        ev.set_integer_value_field(1, click); // kCGMouseEventClickState
        if let Some((id, b)) = target.window {
            ev.set_integer_value_field(91, id.into()); // window under pointer
            ev.set_integer_value_field(92, id.into()); // window that can handle it
            ev.set_integer_value_field(51, id.into()); // window number, as AppKit sets it
            set_window_location(&ev, CGPoint::new(x - b.x, y - b.y));
        }
        post_to_pid(target.pid, &ev);
        std::thread::sleep(std::time::Duration::from_millis(10));
        Ok(())
    };
    // Web views update hit testing on a move, without which the press can land on a stale spot.
    send(CGEventType::MouseMoved, 0)?;
    for click in 1..=if double { 2 } else { 1 } {
        send(down, click)?;
        send(up, click)?;
    }
    Ok("pid_events")
}

/// Type Unicode text into the currently focused element using batched `CGEvent` keyboard events.
///
/// Chunks regular text up to 16 UTF-16 code units per event (avoiding per-character sleeps),
/// while emitting real virtual key events for `\n`, `\r`, and `\t`.
pub fn type_text(text: &str, target: Option<Target>) -> Result<(), String> {
    use core_graphics::event::CGEventFlags;
    require_accessibility_permission("window_action")?;
    if let Some(t) = target {
        require_key_window(t)?;
    }
    // A private source keeps keys the user is holding out of background events.
    let state = match target {
        Some(_) => CGEventSourceStateID::Private,
        None => CGEventSourceStateID::HIDSystemState,
    };
    let source =
        CGEventSource::new(state).map_err(|_| "failed to create CGEventSource".to_string())?;
    let post = |event: &CGEvent| match target {
        Some(t) => post_to_pid(t.pid, event),
        None => event.post(CGEventTapLocation::HID),
    };

    const CHUNK_UTF16_LIMIT: usize = 16;
    // Chromium editors drop background events that carry more than one character.
    let chunk_limit = if target.is_some() { 1 } else { CHUNK_UTF16_LIMIT };

    let flush_chunk = |utf16: &[u16]| -> Result<(), String> {
        if utf16.is_empty() {
            return Ok(());
        }
        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)
            .map_err(|_| "failed to create key down CGEvent".to_string())?;
        down.set_flags(CGEventFlags::CGEventFlagNull);
        down.set_string_from_utf16_unchecked(utf16);
        post(&down);

        let up = CGEvent::new_keyboard_event(source.clone(), 0, false)
            .map_err(|_| "failed to create key up CGEvent".to_string())?;
        up.set_flags(CGEventFlags::CGEventFlagNull);
        post(&up);
        if target.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(4));
        } else if utf16.len() >= CHUNK_UTF16_LIMIT {
            std::thread::sleep(std::time::Duration::from_micros(400));
        }
        Ok(())
    };

    let send_keycode = |keycode: u16| -> Result<(), String> {
        let down = CGEvent::new_keyboard_event(source.clone(), keycode, true)
            .map_err(|_| "failed to create key down CGEvent".to_string())?;
        if target.is_some() {
            attach_characters(&down, false);
        }
        let up = CGEvent::new_keyboard_event(source.clone(), keycode, false)
            .map_err(|_| "failed to create key up CGEvent".to_string())?;
        post(&down);
        post(&up);
        std::thread::sleep(std::time::Duration::from_micros(400));
        Ok(())
    };

    let mut chunk: Vec<u16> = Vec::with_capacity(CHUNK_UTF16_LIMIT);
    let mut char_buf = [0u16; 2];

    for ch in text.chars() {
        match ch {
            '\n' | '\r' => {
                flush_chunk(&chunk)?;
                chunk.clear();
                send_keycode(0x24)?; // Return
            }
            '\t' => {
                flush_chunk(&chunk)?;
                chunk.clear();
                send_keycode(0x30)?; // Tab
            }
            _ => {
                let encoded = ch.encode_utf16(&mut char_buf);
                if chunk.len() + encoded.len() > chunk_limit {
                    flush_chunk(&chunk)?;
                    chunk.clear();
                }
                chunk.extend_from_slice(encoded);
            }
        }
    }
    flush_chunk(&chunk)?;
    Ok(())
}

/// Human-readable description for common macOS `AXError` codes.
fn ax_error_message(err: AXError) -> &'static str {
    match err {
        0 => "success",
        -25200 => "failure",
        -25201 => "illegal argument",
        -25202 => "invalid UI element",
        -25203 => "invalid observer",
        -25204 => "cannot complete",
        -25205 => "attribute unsupported",
        -25206 => "action unsupported (this element does not support AXPress)",
        -25207 => "notification already registered",
        -25208 => "notification not registered",
        -25209 => "notification unsupported",
        -25210 => "parameterized attribute unsupported",
        -25211 => "accessibility API disabled",
        -25212 => "no value",
        -25213 => "not enough precision",
        _ => "unknown accessibility error",
    }
}

/// Depth-first search for an AX element matching `role` and/or `title`.
/// Returns a retained `AXUIElementRef` (caller must `CFRelease`).
fn find_ax_element(
    el: AXUIElementRef,
    role: Option<&str>,
    title: Option<&str>,
    depth: usize,
    max_depth: usize,
) -> Option<AXUIElementRef> {
    if depth > 0 {
        let role_ok = match role {
            Some(want) => ax_get_string(el, kAXRoleAttribute).as_deref() == Some(want),
            None => true,
        };
        let title_ok = match title {
            Some(want) => ax_get_string(el, kAXTitleAttribute).as_deref() == Some(want),
            None => true,
        };
        if role_ok && title_ok {
            unsafe extern "C" {
                fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
            }
            unsafe { CFRetain(el as CFTypeRef) };
            return Some(el);
        }
    }
    if depth >= max_depth {
        return None;
    }
    let children_raw = ax_copy_attr(el, kAXChildrenAttribute).ok()?;
    if children_raw.is_null() {
        return None;
    }
    if unsafe { CFGetTypeID(children_raw) != CFArray::<*const c_void>::type_id() } {
        unsafe { CFRelease(children_raw) };
        return None;
    }
    let arr: CFArray<*const c_void> =
        unsafe { CFArray::wrap_under_create_rule(children_raw as CFArrayRef) };
    for i in 0..arr.len() {
        if let Some(child_ptr) = arr.get(i) {
            let child_el = (*child_ptr) as AXUIElementRef;
            if !child_el.is_null()
                && let Some(found) = find_ax_element(child_el, role, title, depth + 1, max_depth)
            {
                return Some(found);
            }
        }
    }
    None
}

/// Trigger `AXPress` on a control selected by `(role, title)`, or at global coordinates `(x, y)`,
/// or on the currently focused UI element (scoped to `pid` when provided, otherwise system-wide).
pub fn ax_press(
    pid: Option<i32>,
    pos: Option<(f64, f64)>,
    role: Option<&str>,
    title: Option<&str>,
) -> Result<(), String> {
    require_accessibility_permission("window_action")?;
    let root = if let Some(p) = pid { ax_app(p) } else { unsafe { AXUIElementCreateSystemWide() } };
    if root.is_null() {
        return Err("failed to create AXUIElement root".into());
    }

    let target: AXUIElementRef = if role.is_some() || title.is_some() {
        // Web content such as VS Code nests its controls more than 20 levels deep.
        let found = find_ax_element(root, role, title, 0, 40);
        unsafe { CFRelease(root as CFTypeRef) };
        match found {
            Some(el) => el,
            None => {
                return Err(format!("no UI element found matching role={role:?}, title={title:?}"));
            }
        }
    } else if let Some((x, y)) = pos {
        let mut hit: AXUIElementRef = std::ptr::null_mut();
        let err = unsafe { AXUIElementCopyElementAtPosition(root, x as f32, y as f32, &mut hit) };
        unsafe { CFRelease(root as CFTypeRef) };
        if err != kAXErrorSuccess || hit.is_null() {
            return Err(format!(
                "AXUIElementCopyElementAtPosition({x}, {y}) failed with error {err}: {}",
                ax_error_message(err)
            ));
        }
        hit
    } else {
        let raw = ax_copy_attr(root, kAXFocusedUIElementAttribute);
        unsafe { CFRelease(root as CFTypeRef) };
        match raw {
            Ok(ptr) if !ptr.is_null() => ptr as AXUIElementRef,
            Ok(_) => return Err("no focused UI element found for AXPress".into()),
            Err(err) => {
                return Err(format!(
                    "failed to query kAXFocusedUIElementAttribute for AXPress (error {err}: {})",
                    ax_error_message(err)
                ));
            }
        }
    };

    if !ax_supports_press(target) {
        unsafe { CFRelease(target as CFTypeRef) };
        return Err(
            "the matched element does not support AXPress; click its position instead".into()
        );
    }
    let action = CFString::new(kAXPressAction);
    let err = unsafe { AXUIElementPerformAction(target, action.as_concrete_TypeRef()) };
    unsafe { CFRelease(target as CFTypeRef) };
    if err != kAXErrorSuccess {
        return Err(format!(
            "AXUIElementPerformAction(AXPress) failed with error {err}: {}",
            ax_error_message(err)
        ));
    }
    Ok(())
}

/// Map a human-readable key name to its macOS virtual keycode (US QWERTY ANSI layout).
pub fn key_name_to_code(key: &str) -> Option<u16> {
    match key.trim().to_ascii_lowercase().as_str() {
        // Letters
        "a" => Some(0x00),
        "s" => Some(0x01),
        "d" => Some(0x02),
        "f" => Some(0x03),
        "h" => Some(0x04),
        "g" => Some(0x05),
        "z" => Some(0x06),
        "x" => Some(0x07),
        "c" => Some(0x08),
        "v" => Some(0x09),
        "b" => Some(0x0B),
        "q" => Some(0x0C),
        "w" => Some(0x0D),
        "e" => Some(0x0E),
        "r" => Some(0x0F),
        "y" => Some(0x10),
        "t" => Some(0x11),
        "o" => Some(0x1F),
        "u" => Some(0x20),
        "i" => Some(0x22),
        "p" => Some(0x23),
        "l" => Some(0x25),
        "j" => Some(0x26),
        "k" => Some(0x28),
        "n" => Some(0x2D),
        "m" => Some(0x2E),
        // Digits
        "1" => Some(0x12),
        "2" => Some(0x13),
        "3" => Some(0x14),
        "4" => Some(0x15),
        "6" => Some(0x16),
        "5" => Some(0x17),
        "=" | "equal" => Some(0x18),
        "9" => Some(0x19),
        "7" => Some(0x1A),
        "-" | "minus" => Some(0x1B),
        "8" => Some(0x1C),
        "0" => Some(0x1D),
        "]" | "rightbracket" => Some(0x1E),
        "[" | "leftbracket" => Some(0x21),
        "'" | "quote" => Some(0x27),
        ";" | "semicolon" => Some(0x29),
        "\\" | "backslash" => Some(0x2A),
        "," | "comma" => Some(0x2B),
        "/" | "slash" => Some(0x2C),
        "." | "period" => Some(0x2F),
        "`" | "grave" | "backtick" => Some(0x32),
        // Control & whitespace
        "return" | "enter" => Some(0x24),
        "tab" => Some(0x30),
        "space" => Some(0x31),
        "delete" | "backspace" => Some(0x33),
        "escape" | "esc" => Some(0x35),
        "forwarddelete" | "del" => Some(0x75),
        // Navigation
        "left" | "arrowleft" => Some(0x7B),
        "right" | "arrowright" => Some(0x7C),
        "down" | "arrowdown" => Some(0x7D),
        "up" | "arrowup" => Some(0x7E),
        "home" => Some(0x73),
        "end" => Some(0x77),
        "pageup" | "pgup" => Some(0x74),
        "pagedown" | "pgdn" => Some(0x79),
        // Function keys
        "f1" => Some(0x7A),
        "f2" => Some(0x78),
        "f3" => Some(0x63),
        "f4" => Some(0x76),
        "f5" => Some(0x60),
        "f6" => Some(0x61),
        "f7" => Some(0x62),
        "f8" => Some(0x64),
        "f9" => Some(0x65),
        "f10" => Some(0x6D),
        "f11" => Some(0x67),
        "f12" => Some(0x6F),
        "f13" => Some(0x69),
        "f14" => Some(0x6B),
        "f15" => Some(0x71),
        "f16" => Some(0x6A),
        "f17" => Some(0x40),
        "f18" => Some(0x4F),
        "f19" => Some(0x50),
        "f20" => Some(0x5A),
        // Modifiers (standalone press if needed)
        "cmd" | "command" | "meta" | "super" => Some(0x37),
        "shift" => Some(0x38),
        "capslock" => Some(0x39),
        "alt" | "option" | "opt" => Some(0x3A),
        "ctrl" | "control" => Some(0x3B),
        "fn" => Some(0x3F),
        _ => None,
    }
}

/// Build `CGEventFlags` from a slice of modifier names (`cmd`, `shift`, `alt`/`option`, `ctrl`, `fn`).
fn parse_modifiers(modifiers: &[String]) -> Result<core_graphics::event::CGEventFlags, String> {
    use core_graphics::event::CGEventFlags;
    let mut flags = CGEventFlags::CGEventFlagNull;
    for m in modifiers {
        match m.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" => flags |= CGEventFlags::CGEventFlagCommand,
            "shift" => flags |= CGEventFlags::CGEventFlagShift,
            "alt" | "option" | "opt" => flags |= CGEventFlags::CGEventFlagAlternate,
            "ctrl" | "control" => flags |= CGEventFlags::CGEventFlagControl,
            "fn" => flags |= CGEventFlags::CGEventFlagSecondaryFn,
            other => return Err(format!("unknown modifier '{other}'")),
        }
    }
    Ok(flags)
}

/// Send a keyboard event (key press, down, or up) with optional modifiers.
/// If `pid` is provided, posts directly to that process via `CGEventPostToPid`;
/// otherwise posts to the global HID event stream.
pub fn press_key(
    key: &str,
    modifiers: &[String],
    action: &str,
    target: Option<Target>,
    repeat: usize,
) -> Result<u16, String> {
    use core_graphics::event::CGEventFlags;

    require_accessibility_permission("window_press")?;
    if let Some(t) = target {
        require_key_window(t)?;
    }

    let keycode = key_name_to_code(key).ok_or_else(|| format!("unknown key '{key}'"))?;
    let flags = parse_modifiers(modifiers)?;
    let source = CGEventSource::new(match target {
        Some(_) => CGEventSourceStateID::Private,
        None => CGEventSourceStateID::HIDSystemState,
    })
    .map_err(|_| "failed to create CGEventSource".to_string())?;

    let send_one = |is_down: bool| -> Result<(), String> {
        let ev = CGEvent::new_keyboard_event(source.clone(), keycode, is_down)
            .map_err(|_| "failed to create keyboard CGEvent".to_string())?;
        if flags != CGEventFlags::CGEventFlagNull {
            ev.set_flags(flags);
        }
        if let Some(t) = target {
            if is_down {
                attach_characters(&ev, flags.contains(CGEventFlags::CGEventFlagShift));
            }
            post_to_pid(t.pid, &ev);
        } else {
            ev.post(CGEventTapLocation::HID);
        }
        Ok(())
    };

    let count = repeat.max(1);
    for _ in 0..count {
        match action {
            "press" => {
                send_one(true)?;
                send_one(false)?;
            }
            "down" => send_one(true)?,
            "up" => send_one(false)?,
            other => return Err(format!("unsupported action '{other}' (use press, down, or up)")),
        }
    }
    Ok(keycode)
}

/// Capture a window by `window_id` and run Apple Vision OCR (`VNRecognizeTextRequest`),
/// mapping normalized bottom-left bounding boxes into global top-left screen coordinates.
pub fn window_ocr(
    window_id: u32,
    languages: &[String],
    focus_if_needed: bool,
) -> Result<(Bounds, Vec<OcrObservation>), String> {
    use objc2::AnyThread;
    use objc2_foundation::{NSArray, NSDictionary, NSString};
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
    };

    let windows = list_windows(false)?;
    let win = windows
        .into_iter()
        .find(|w| w.window_id == window_id)
        .ok_or_else(|| format!("window_id {window_id} not found"))?;

    let cg_img =
        with_window_on_screen(&win, focus_if_needed, || capture_window_cgimage(window_id))?;

    let options = NSDictionary::new();
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            &cg_img,
            &options,
        )
    };

    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setUsesLanguageCorrection(true);

    if !languages.is_empty() {
        let ns_langs: Vec<_> = languages.iter().map(|l| NSString::from_str(l)).collect();
        let refs: Vec<&NSString> = ns_langs.iter().map(|s| s.as_ref()).collect();
        let lang_array = NSArray::from_slice(&refs);
        request.setRecognitionLanguages(&lang_array);
    }

    let req_obj: &VNRequest = request.as_ref();
    let req_slice = [req_obj];
    let requests = NSArray::from_slice(&req_slice);

    handler
        .performRequests_error(&requests)
        .map_err(|e| format!("Vision performRequests failed: {e}"))?;

    let mut observations = Vec::new();
    if let Some(results) = request.results() {
        for obs in results.iter() {
            let candidates = obs.topCandidates(1);
            if let Some(top) = candidates.firstObject() {
                let text = top.string().to_string();
                let confidence = top.confidence();
                let bbox = unsafe { obs.boundingBox() };
                let bounds = Bounds::from_vision_normalized(
                    win.bounds,
                    bbox.origin.x,
                    bbox.origin.y,
                    bbox.size.width,
                    bbox.size.height,
                );
                observations.push(OcrObservation { text, confidence, bounds });
            }
        }
    }

    Ok((win.bounds, observations))
}

/// Capture a window by `window_id`, crop to `region` (global top-left screen coordinates),
/// and save the cropped PNG to `output_path` (or a temporary file if `None`).
/// Returns `(window_bounds, saved_path, width_px, height_px)`.
pub fn window_capture(
    window_id: u32,
    region: Bounds,
    output_path: Option<&str>,
    focus_if_needed: bool,
) -> Result<(Bounds, String, u32, u32), String> {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    if region.width <= 0.0 || region.height <= 0.0 {
        return Err("region width and height must be greater than 0".into());
    }

    let windows = list_windows(false)?;
    let win = windows
        .into_iter()
        .find(|w| w.window_id == window_id)
        .ok_or_else(|| format!("window_id {window_id} not found"))?;

    if win.bounds.width <= 0.0 || win.bounds.height <= 0.0 {
        return Err(format!("window_id {window_id} has empty bounds"));
    }

    let cg_img =
        with_window_on_screen(&win, focus_if_needed, || capture_window_cgimage(window_id))?;
    let rgb = cgimage_to_rgb8(&cg_img)?;
    let img = image::DynamicImage::ImageRgb8(rgb);

    let img_w = img.width();
    let img_h = img.height();
    if img_w == 0 || img_h == 0 {
        return Err("captured image is empty".into());
    }

    let scale_x = img_w as f64 / win.bounds.width;
    let scale_y = img_h as f64 / win.bounds.height;

    let x0 = ((region.x - win.bounds.x) * scale_x).floor().max(0.0) as u32;
    let y0 = ((region.y - win.bounds.y) * scale_y).floor().max(0.0) as u32;
    let x1 = ((region.x + region.width - win.bounds.x) * scale_x).ceil().min(img_w as f64) as u32;
    let y1 = ((region.y + region.height - win.bounds.y) * scale_y).ceil().min(img_h as f64) as u32;

    if x1 <= x0 || y1 <= y0 {
        return Err("requested region does not intersect window bounds".into());
    }

    let crop_w = x1 - x0;
    let crop_h = y1 - y0;
    let cropped = img.crop_imm(x0, y0, crop_w, crop_h);

    let dest_path = match output_path {
        Some(p) => PathBuf::from(p),
        None => {
            let nonce =
                SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            std::env::temp_dir().join(format!("drift_capture_{window_id}_{nonce}.png"))
        }
    };
    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create output directory: {e}"))?;
    }

    cropped
        .save(&dest_path)
        .map_err(|e| format!("failed to save cropped PNG to {}: {e}", dest_path.display()))?;

    Ok((win.bounds, dest_path.to_string_lossy().into_owned(), crop_w, crop_h))
}

fn format_hex_rgb(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// Capture a window by `window_id` and sample foreground, background, and average colors
/// inside a region given in global top-left screen coordinates (`x`, `y`, `width`, `height`).
pub fn window_color(
    window_id: u32,
    region: Bounds,
    focus_if_needed: bool,
) -> Result<(Bounds, crate::types::RegionColors), String> {
    if region.width <= 0.0 || region.height <= 0.0 {
        return Err("region width and height must be greater than 0".into());
    }

    let windows = list_windows(false)?;
    let win = windows
        .into_iter()
        .find(|w| w.window_id == window_id)
        .ok_or_else(|| format!("window_id {window_id} not found"))?;

    if win.bounds.width <= 0.0 || win.bounds.height <= 0.0 {
        return Err(format!("window_id {window_id} has empty bounds"));
    }

    let cg_img =
        with_window_on_screen(&win, focus_if_needed, || capture_window_cgimage(window_id))?;
    let rgb = cgimage_to_rgb8(&cg_img)?;

    let (img_w, img_h) = rgb.dimensions();
    if img_w == 0 || img_h == 0 {
        return Err("captured image is empty".into());
    }

    let scale_x = img_w as f64 / win.bounds.width;
    let scale_y = img_h as f64 / win.bounds.height;

    let x0 = ((region.x - win.bounds.x) * scale_x).floor().max(0.0) as u32;
    let y0 = ((region.y - win.bounds.y) * scale_y).floor().max(0.0) as u32;
    let x1 = ((region.x + region.width - win.bounds.x) * scale_x).ceil().min(img_w as f64) as u32;
    let y1 = ((region.y + region.height - win.bounds.y) * scale_y).ceil().min(img_h as f64) as u32;

    if x1 <= x0 || y1 <= y0 {
        return Err("requested region does not intersect window bounds".into());
    }

    let mut total_r: u64 = 0;
    let mut total_g: u64 = 0;
    let mut total_b: u64 = 0;
    let mut count: usize = 0;

    let mut bg_r: u64 = 0;
    let mut bg_g: u64 = 0;
    let mut bg_b: u64 = 0;
    let mut bg_count: usize = 0;

    for y in y0..y1 {
        let on_y_edge = y == y0 || y + 1 == y1;
        for x in x0..x1 {
            let p = rgb.get_pixel(x, y);
            let [r, g, b] = p.0;
            total_r += r as u64;
            total_g += g as u64;
            total_b += b as u64;
            count += 1;
            if on_y_edge || x == x0 || x + 1 == x1 {
                bg_r += r as u64;
                bg_g += g as u64;
                bg_b += b as u64;
                bg_count += 1;
            }
        }
    }

    let avg = (
        (total_r / count as u64) as u8,
        (total_g / count as u64) as u8,
        (total_b / count as u64) as u8,
    );
    let bg = if bg_count > 0 {
        (
            (bg_r / bg_count as u64) as u8,
            (bg_g / bg_count as u64) as u8,
            (bg_b / bg_count as u64) as u8,
        )
    } else {
        avg
    };

    // Estimate foreground as the average of pixels with the highest color distance from background.
    let mut fg_candidates: Vec<(i32, [u8; 3])> = Vec::with_capacity(count);
    for y in y0..y1 {
        for x in x0..x1 {
            let [r, g, b] = rgb.get_pixel(x, y).0;
            let dr = r as i32 - bg.0 as i32;
            let dg = g as i32 - bg.1 as i32;
            let db = b as i32 - bg.2 as i32;
            let dist_sq = dr * dr + dg * dg + db * db;
            fg_candidates.push((dist_sq, [r, g, b]));
        }
    }
    fg_candidates.sort_unstable_by_key(|(d, _)| std::cmp::Reverse(*d));
    let top_n = (fg_candidates.len() / 4).max(1);
    let mut fg_r: u64 = 0;
    let mut fg_g: u64 = 0;
    let mut fg_b: u64 = 0;
    for (_, [r, g, b]) in fg_candidates.iter().take(top_n) {
        fg_r += *r as u64;
        fg_g += *g as u64;
        fg_b += *b as u64;
    }
    let fg =
        ((fg_r / top_n as u64) as u8, (fg_g / top_n as u64) as u8, (fg_b / top_n as u64) as u8);

    Ok((
        win.bounds,
        crate::types::RegionColors {
            foreground: format_hex_rgb(fg.0, fg.1, fg.2),
            background: format_hex_rgb(bg.0, bg.1, bg.2),
            average: format_hex_rgb(avg.0, avg.1, avg.2),
            sample_count: count,
        },
    ))
}
/// If `on_screen` is false and `focus_if_needed` is true, activate the target app,
/// wait until the window appears on-screen, run `f()`, and restore the previously frontmost app.
fn with_window_on_screen<T, F>(
    win: &WindowInfo,
    focus_if_needed: bool,
    mut f: F,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    if win.on_screen || !focus_if_needed {
        return f();
    }
    // Off-screen windows can often be captured in place; only take focus if that fails.
    if let Ok(res) = f() {
        return Ok(res);
    }

    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

    let prev_pid =
        NSWorkspace::sharedWorkspace().frontmostApplication().map(|app| app.processIdentifier());

    if let Some(target_app) = NSRunningApplication::runningApplicationWithProcessIdentifier(win.pid)
    {
        #[allow(deprecated)]
        let _ = target_app
            .activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }

    // Poll briefly with a single-window check so we return and restore focus quickly.
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_millis(25));
        if is_window_on_screen(win.window_id) {
            break;
        }
    }

    let res = f();

    if let Some(pid) = prev_pid
        && pid != win.pid
        && let Some(prev_app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
    {
        #[allow(deprecated)]
        let _ =
            prev_app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }

    res
}

/// Convert a retained `CGImage` into an `image::RgbImage` directly in memory.
fn cgimage_to_rgb8(cg_img: &objc2_core_graphics::CGImage) -> Result<image::RgbImage, String> {
    use objc2_core_graphics::CGImage;

    let width = CGImage::width(Some(cg_img));
    let height = CGImage::height(Some(cg_img));
    let bpp = CGImage::bits_per_pixel(Some(cg_img));
    let bpr = CGImage::bytes_per_row(Some(cg_img));

    if width == 0 || height == 0 || bpp < 32 {
        return Err(format!("unsupported CGImage format: {width}x{height} bpp={bpp}"));
    }

    let provider = CGImage::data_provider(Some(cg_img))
        .ok_or_else(|| "CGImage has no data provider".to_string())?;
    let cf_data = objc2_core_graphics::CGDataProvider::data(Some(&provider))
        .ok_or_else(|| "CGDataProvider::data returned null".to_string())?;
    let bytes = unsafe { cf_data.as_bytes_unchecked() };
    let stride = bpr;
    let mut rgb = image::RgbImage::new(width as u32, height as u32);

    // ScreenCaptureKit returns BGRA8 by default on macOS.
    for y in 0..height {
        let row_start = y * stride;
        for x in 0..width {
            let i = row_start + x * 4;
            if i + 2 < bytes.len() {
                let b = bytes[i];
                let g = bytes[i + 1];
                let r = bytes[i + 2];
                rgb.put_pixel(x as u32, y as u32, image::Rgb([r, g, b]));
            }
        }
    }

    Ok(rgb)
}

/// Ensure AppKit / WindowServer is initialized so `SCContentFilter` does not abort
/// with `CGS_REQUIRE_INIT`. Safe to call multiple times from any thread.
fn ensure_app_kit_init() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            let _ = objc2_app_kit::NSApplication::sharedApplication(mtm);
        }
    });
}

/// Capture a window directly in memory using `ScreenCaptureKit` (`SCScreenshotManager`).
/// Returns the retained `CGImage` without spawning `/usr/sbin/screencapture` or writing to disk.
fn capture_window_cgimage(
    window_id: u32,
) -> Result<objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>, String> {
    require_screen_recording_permission("window_capture/window_ocr")?;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    use block2::RcBlock;
    use objc2::AnyThread;
    use objc2::rc::Retained;
    use objc2_core_foundation::CFRetained;
    use objc2_core_graphics::CGImage;
    use objc2_foundation::NSError;
    use objc2_screen_capture_kit::{
        SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
    };

    ensure_app_kit_init();

    // 1. Fetch shareable content to find the matching SCWindow.
    let (tx_content, rx_content) = mpsc::channel::<Result<Retained<SCShareableContent>, String>>();
    #[allow(clippy::arc_with_non_send_sync)]
    let tx_c = Arc::new(Mutex::new(Some(tx_content)));
    let content_block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let sender = tx_c.lock().ok().and_then(|mut g| g.take());
        let Some(sender) = sender else { return };
        if !err.is_null() {
            let msg = unsafe { (*err).localizedDescription().to_string() };
            let _ = sender.send(Err(format!("SCShareableContent failed: {msg}")));
        } else if content.is_null() {
            let _ = sender.send(Err("SCShareableContent returned null".into()));
        } else {
            let retained = unsafe { Retained::retain(content) };
            match retained {
                Some(c) => {
                    let _ = sender.send(Ok(c));
                }
                None => {
                    let _ = sender.send(Err("failed to retain SCShareableContent".into()));
                }
            }
        }
    });

    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false,
            false,
            &content_block,
        );
    }

    let content = rx_content
        .recv()
        .map_err(|_| "SCShareableContent completion channel dropped".to_string())??;

    let windows = unsafe { content.windows() };
    let mut target: Option<Retained<SCWindow>> = None;
    for win in windows.iter() {
        if unsafe { win.windowID() } == window_id {
            target = Some(win);
            break;
        }
    }
    let sc_win = target.ok_or_else(|| format!("SCWindow for window_id {window_id} not found"))?;
    let frame = unsafe { sc_win.frame() };
    if frame.size.width <= 0.0 || frame.size.height <= 0.0 {
        return Err(format!("SCWindow {window_id} has empty frame"));
    }

    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &sc_win)
    };
    let cfg = unsafe { SCStreamConfiguration::new() };
    unsafe {
        cfg.setWidth(frame.size.width.ceil() as usize);
        cfg.setHeight(frame.size.height.ceil() as usize);
        cfg.setShowsCursor(false);
    }

    // 2. Capture CGImage in memory via SCScreenshotManager.
    let (tx_img, rx_img) = mpsc::channel::<Result<CFRetained<CGImage>, String>>();
    let tx_i = Arc::new(Mutex::new(Some(tx_img)));
    let img_block = RcBlock::new(move |img: *mut CGImage, err: *mut NSError| {
        let sender = tx_i.lock().ok().and_then(|mut g| g.take());
        let Some(sender) = sender else { return };
        if !err.is_null() {
            let msg = unsafe { (*err).localizedDescription().to_string() };
            let _ = sender.send(Err(format!("SCScreenshotManager capture failed: {msg}")));
        } else if img.is_null() {
            let _ = sender.send(Err("SCScreenshotManager returned null image".into()));
        } else {
            let retained = unsafe { CFRetained::retain(std::ptr::NonNull::new_unchecked(img)) };
            let _ = sender.send(Ok(retained));
        }
    });

    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &cfg,
            Some(&img_block),
        );
    }

    rx_img.recv().map_err(|_| "SCScreenshotManager completion channel dropped".to_string())?
}

#[cfg(test)]
mod tests {
    use super::shifted_us;

    #[test]
    fn shift_follows_the_us_layout() {
        let shifted: String = "az19-;'/`\\"
            .encode_utf16()
            .map(|u| char::from_u32(shifted_us(u).into()).unwrap())
            .collect();
        assert_eq!(shifted, "AZ!(_:\"?~|");
    }
}
