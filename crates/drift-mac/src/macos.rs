//! Native macOS backends for `window_list`, `window_tree`, `window_action`, and `window_ocr`.

use std::ffi::c_void;

use accessibility_sys::{
    AXError, AXUIElementCopyAttributeValue, AXUIElementCreateApplication,
    AXUIElementCreateSystemWide, AXUIElementPerformAction, AXUIElementRef,
    AXValueGetValue, AXValueRef, kAXChildrenAttribute, kAXEnabledAttribute, kAXErrorSuccess,
    kAXFocusedAttribute, kAXPositionAttribute, kAXPressAction, kAXRoleAttribute,
    kAXSizeAttribute, kAXTitleAttribute, kAXValueAttribute, kAXValueTypeCGPoint,
    kAXValueTypeCGSize,
};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::display::{
    CGPoint, CGSize, CGWindowListCopyWindowInfo, kCGNullWindowID,
    kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
};
use core_graphics::event::{
    CGEvent, CGEventTapLocation, CGEventType, CGMouseButton,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

use crate::types::{Bounds, OcrObservation, UiElement, WindowInfo};

fn dict_get_i64(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<i64> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    let num = unsafe { CFNumber::wrap_under_get_rule((*val) as *const _) };
    num.to_i64()
}

fn dict_get_bool(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<bool> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    let b = unsafe { CFBoolean::wrap_under_get_rule((*val) as *const _) };
    Some(b.into())
}

fn dict_get_string(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<String> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    let s = unsafe { CFString::wrap_under_get_rule((*val) as *const _) };
    Some(s.to_string())
}

fn dict_get_f64(dict: &CFDictionary<CFString, *const c_void>, key: &str) -> Option<f64> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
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

/// Enumerate open OS windows using CoreGraphics (`CGWindowListCopyWindowInfo`).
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

        windows.push(WindowInfo {
            window_id,
            owner_name,
            pid,
            title,
            layer,
            on_screen,
            bounds,
        });
    }

    Ok(windows)
}

fn ax_copy_attr(el: AXUIElementRef, attr: &str) -> Result<CFTypeRef, AXError> {
    let cf_attr = CFString::new(attr);
    let mut value: CFTypeRef = std::ptr::null();
    let err = unsafe {
        AXUIElementCopyAttributeValue(el, cf_attr.as_concrete_TypeRef(), &mut value)
    };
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
    let s = unsafe { CFString::wrap_under_create_rule(raw as *const _) };
    Some(s.to_string())
}

fn ax_get_bool(el: AXUIElementRef, attr: &str) -> Option<bool> {
    let raw = ax_copy_attr(el, attr).ok()?;
    if raw.is_null() {
        return None;
    }
    let b = unsafe { CFBoolean::wrap_under_create_rule(raw as *const _) };
    Some(b.into())
}

fn ax_get_bounds(el: AXUIElementRef) -> Option<Bounds> {
    let pos_raw = ax_copy_attr(el, kAXPositionAttribute).ok()?;
    let size_raw = ax_copy_attr(el, kAXSizeAttribute).ok()?;

    let mut point = CGPoint::new(0.0, 0.0);
    let mut size = CGSize::new(0.0, 0.0);

    let ok_pos = unsafe {
        AXValueGetValue(
            pos_raw as AXValueRef,
            kAXValueTypeCGPoint,
            (&mut point as *mut CGPoint) as *mut c_void,
        )
    };
    let ok_size = unsafe {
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
    let value = ax_get_string(el, kAXValueAttribute).filter(|s| !s.is_empty());
    let enabled = ax_get_bool(el, kAXEnabledAttribute);
    let focused = ax_get_bool(el, kAXFocusedAttribute);
    let bounds = ax_get_bounds(el);

    let mut children = Vec::new();
    if depth < max_depth {
        if let Ok(children_raw) = ax_copy_attr(el, kAXChildrenAttribute) {
            if !children_raw.is_null() {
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
            }
        }
    }

    UiElement {
        role,
        title,
        value,
        enabled,
        focused,
        bounds,
        children,
    }
}

/// Inspect the accessibility UI element tree for `pid`.
pub fn window_tree(pid: i32, max_depth: usize) -> Result<UiElement, String> {
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return Err(format!("AXUIElementCreateApplication failed for pid {pid}"));
    }
    let tree = walk_ax_element(app, 0, max_depth);
    unsafe { CFRelease(app as CFTypeRef) };
    Ok(tree)
}

/// Perform a pointer click at global screen coordinates `(x, y)` (top-left origin).
pub fn mouse_click(x: f64, y: f64, right: bool, double: bool) -> Result<(), String> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| "failed to create CGEventSource".to_string())?;
    let point = CGPoint::new(x, y);
    let (down_type, up_type, button) = if right {
        (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGMouseButton::Right,
        )
    } else {
        (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
        )
    };

    let clicks = if double { 2 } else { 1 };
    for _ in 0..clicks {
        let down = CGEvent::new_mouse_event(source.clone(), down_type, point, button)
            .map_err(|_| "failed to create mouse down CGEvent".to_string())?;
        let up = CGEvent::new_mouse_event(source.clone(), up_type, point, button)
            .map_err(|_| "failed to create mouse up CGEvent".to_string())?;
        down.post(CGEventTapLocation::HID);
        up.post(CGEventTapLocation::HID);
    }
    Ok(())
}

/// Type Unicode text into the currently focused element using `CGEvent` keyboard events.
pub fn type_text(text: &str) -> Result<(), String> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| "failed to create CGEventSource".to_string())?;
    for ch in text.chars() {
        let mut buf = [0u16; 2];
        let utf16 = ch.encode_utf16(&mut buf);

        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)
            .map_err(|_| "failed to create key down CGEvent".to_string())?;
        down.set_string_from_utf16_unchecked(utf16);
        down.post(CGEventTapLocation::HID);

        let up = CGEvent::new_keyboard_event(source.clone(), 0, false)
            .map_err(|_| "failed to create key up CGEvent".to_string())?;
        up.set_string_from_utf16_unchecked(utf16);
        up.post(CGEventTapLocation::HID);
    }
    Ok(())
}

/// Trigger `AXPress` on the currently focused UI element (or application root if `pid` is provided).
pub fn ax_press(pid: Option<i32>) -> Result<(), String> {
    let target = if let Some(p) = pid {
        unsafe { AXUIElementCreateApplication(p) }
    } else {
        unsafe { AXUIElementCreateSystemWide() }
    };
    if target.is_null() {
        return Err("failed to create AXUIElement target".into());
    }
    let action = CFString::new(kAXPressAction);
    let err = unsafe { AXUIElementPerformAction(target, action.as_concrete_TypeRef()) };
    unsafe { CFRelease(target as CFTypeRef) };
    if err != kAXErrorSuccess {
        return Err(format!("AXUIElementPerformAction(AXPress) failed with error {err}"));
    }
    Ok(())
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

    let cg_img = with_window_on_screen(&win, focus_if_needed, || capture_window_cgimage(window_id))?;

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
                observations.push(OcrObservation {
                    text,
                    confidence,
                    bounds,
                });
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

    let cg_img = with_window_on_screen(&win, focus_if_needed, || capture_window_cgimage(window_id))?;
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
    let x1 = ((region.x + region.width - win.bounds.x) * scale_x)
        .ceil()
        .min(img_w as f64) as u32;
    let y1 = ((region.y + region.height - win.bounds.y) * scale_y)
        .ceil()
        .min(img_h as f64) as u32;

    if x1 <= x0 || y1 <= y0 {
        return Err("requested region does not intersect window bounds".into());
    }

    let crop_w = x1 - x0;
    let crop_h = y1 - y0;
    let cropped = img.crop_imm(x0, y0, crop_w, crop_h);

    let dest_path = match output_path {
        Some(p) => PathBuf::from(p),
        None => {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            std::env::temp_dir().join(format!("drift_capture_{window_id}_{nonce}.png"))
        }
    };
    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create output directory: {e}"))?;
        }
    }

    cropped
        .save(&dest_path)
        .map_err(|e| format!("failed to save cropped PNG to {}: {e}", dest_path.display()))?;

    Ok((
        win.bounds,
        dest_path.to_string_lossy().into_owned(),
        crop_w,
        crop_h,
    ))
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

    let cg_img = with_window_on_screen(&win, focus_if_needed, || capture_window_cgimage(window_id))?;
    let rgb = cgimage_to_rgb8(&cg_img)?;

    let (img_w, img_h) = rgb.dimensions();
    if img_w == 0 || img_h == 0 {
        return Err("captured image is empty".into());
    }

    let scale_x = img_w as f64 / win.bounds.width;
    let scale_y = img_h as f64 / win.bounds.height;

    let x0 = ((region.x - win.bounds.x) * scale_x).floor().max(0.0) as u32;
    let y0 = ((region.y - win.bounds.y) * scale_y).floor().max(0.0) as u32;
    let x1 = ((region.x + region.width - win.bounds.x) * scale_x)
        .ceil()
        .min(img_w as f64) as u32;
    let y1 = ((region.y + region.height - win.bounds.y) * scale_y)
        .ceil()
        .min(img_h as f64) as u32;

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
    let fg = (
        (fg_r / top_n as u64) as u8,
        (fg_g / top_n as u64) as u8,
        (fg_b / top_n as u64) as u8,
    );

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
fn with_window_on_screen<T, F>(win: &WindowInfo, focus_if_needed: bool, f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    if win.on_screen || !focus_if_needed {
        return f();
    }

    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

    let prev_pid = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier());

    if let Some(target_app) =
        NSRunningApplication::runningApplicationWithProcessIdentifier(win.pid)
    {
        #[allow(deprecated)]
        let _ = target_app
            .activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }

    // Wait briefly for the Space-switch animation to finish so WindowServer backs the surface.
    for _ in 0..15 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(windows) = list_windows(false) {
            if windows
                .iter()
                .any(|w| w.window_id == win.window_id && w.on_screen)
            {
                break;
            }
        }
    }

    let res = f();

    if let Some(pid) = prev_pid {
        if pid != win.pid {
            if let Some(prev_app) =
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            {
                #[allow(deprecated)]
                let _ = prev_app
                    .activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
            }
        }
    }

    res
}

/// Convert a retained `CGImage` into an `image::RgbImage` directly in memory.
fn cgimage_to_rgb8(
    cg_img: &objc2_core_graphics::CGImage,
) -> Result<image::RgbImage, String> {
    use objc2_core_graphics::CGImage;

    let width = CGImage::width(Some(cg_img));
    let height = CGImage::height(Some(cg_img));
    let bpp = CGImage::bits_per_pixel(Some(cg_img));
    let bpr = CGImage::bytes_per_row(Some(cg_img));

    if width == 0 || height == 0 || bpp < 32 {
        return Err(format!(
            "unsupported CGImage format: {width}x{height} bpp={bpp}"
        ));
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
fn capture_window_cgimage(window_id: u32) -> Result<objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>, String> {
    use std::sync::{Arc, Mutex};
    use std::sync::mpsc;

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
                Some(c) => { let _ = sender.send(Ok(c)); }
                None => { let _ = sender.send(Err("failed to retain SCShareableContent".into())); }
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

    let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &sc_win) };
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

    rx_img
        .recv()
        .map_err(|_| "SCScreenshotManager completion channel dropped".to_string())?
}
