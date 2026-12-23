//! Optional macOS window sensing and control tools for Drift.
//!
//! Built and registered only when `drift` is compiled with `--features mac`.
//!
//! Tools registered by [`register_tools`]:
//! - `window_list`
//! - `window_tree`
//! - `window_action`
//! - `window_ocr`
//! - `window_color`
//! - `window_capture`
//! - `window_press`

pub mod types;

#[cfg(target_os = "macos")]
mod macos;

use drift_core::SessionContext;
use drift_tools::{Tool, ToolError, ToolRegistry};
use schemars::Schema;
use serde_json::{Value, json};

pub use types::{Bounds, OcrObservation, RegionColors, UiElement, WindowInfo};

/// Register all window sensing and control tools into the given [`ToolRegistry`].
pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register("window_list", WindowListTool);
    registry.register("window_tree", WindowTreeTool);
    registry.register("window_action", WindowActionTool);
    registry.register("window_ocr", WindowOcrTool);
    registry.register("window_color", WindowColorTool);
    registry.register("window_capture", WindowCaptureTool);
    registry.register("window_press", WindowPressTool);
}

#[cfg(not(target_os = "macos"))]
fn unsupported_platform(tool: &str) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(ToolError::ExecutionError(format!("{tool} is only supported on macOS")))
}

#[cfg(target_os = "macos")]
const NEEDS_TARGET: &str = "give window_id or pid to act in the background, or set allow_focus=true to take the user's focus";

/// Read the `window_id` / `pid` target and the `allow_focus` opt-in of an input tool call.
#[cfg(target_os = "macos")]
fn input_target(input: &Value) -> Result<(Option<macos::Target>, bool), ToolError> {
    let window_id = input.get("window_id").and_then(|v| v.as_u64()).map(|v| v as u32);
    let pid = input.get("pid").and_then(|v| v.as_i64()).map(|v| v as i32);
    let target = macos::resolve_target(window_id, pid).map_err(ToolError::ExecutionError)?;
    Ok((target, input.get("allow_focus").and_then(|v| v.as_bool()).unwrap_or(false)))
}

/// Lists open OS windows with metadata and global screen `bounds`.
pub struct WindowListTool;

impl Tool for WindowListTool {
    fn name(&self) -> &str {
        "window_list"
    }

    fn description(&self) -> &str {
        "Lists open OS windows with window_id, owner_name, pid, title, layer, on_screen, display_id, space_id, space_index, and global screen bounds ({ x, y, width, height })."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "on_screen_only": {
                    "type": "boolean",
                    "description": "When true, return only windows on the current active desktop/Space (default: false to also include windows on other desktops/Spaces)."
                },
                "normal_layer_only": {
                    "type": "boolean",
                    "description": "When true, return only standard app windows (layer == 0) with non-empty bounds, filtering out menu bar, status bar, and system overlay windows (default: true)."
                }
            },
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let on_screen_only =
                input.get("on_screen_only").and_then(|v| v.as_bool()).unwrap_or(false);
            let normal_layer_only =
                input.get("normal_layer_only").and_then(|v| v.as_bool()).unwrap_or(true);
            let mut windows =
                macos::list_windows(on_screen_only).map_err(ToolError::ExecutionError)?;
            if normal_layer_only {
                windows.retain(|w| w.layer == 0 && w.bounds.width > 0.0 && w.bounds.height > 0.0);
            }
            let has_screen_recording_permission = macos::has_screen_recording_permission();
            Ok(json!({
                "has_screen_recording_permission": has_screen_recording_permission,
                "windows": windows,
            }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_list"))
        }
    }
}

/// Inspects the accessibility UI element tree for a window, exposing `bounds` for each child element.
pub struct WindowTreeTool;

impl Tool for WindowTreeTool {
    fn name(&self) -> &str {
        "window_tree"
    }

    fn description(&self) -> &str {
        "Inspects a window's accessibility UI tree, returning role, title, value, enabled, focused, global screen bounds ({ x, y, width, height }), and children for each element."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "Owning process ID of the target window."
                },
                "window_id": {
                    "type": "integer",
                    "description": "Optional CoreGraphics window ID to scope inspection."
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Maximum tree depth to traverse (default: 8)."
                }
            },
            "required": ["pid"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let pid = input
                .get("pid")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'pid' field".into()))?
                as i32;
            let max_depth = input.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
            let tree = macos::window_tree(pid, max_depth).map_err(ToolError::ExecutionError)?;
            Ok(serde_json::to_value(tree)?)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_tree"))
        }
    }
}

/// Performs an accessibility action or pointer/keyboard action on a window.
pub struct WindowActionTool;

impl Tool for WindowActionTool {
    fn name(&self) -> &str {
        "window_action"
    }

    fn description(&self) -> &str {
        "Clicks, presses an accessibility element, or types text. Give window_id (preferred) or pid to act in the background without taking the user's focus. allow_focus sends global input instead, which moves the cursor and takes focus. A result with delivered=unverified only means events were sent: check the effect with window_ocr."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["click", "double_click", "right_click", "type", "ax_press"],
                    "description": "Action to perform."
                },
                "x": {
                    "type": "number",
                    "description": "Global screen X coordinate (top-left origin) for pointer actions."
                },
                "y": {
                    "type": "number",
                    "description": "Global screen Y coordinate (top-left origin) for pointer actions."
                },
                "text": {
                    "type": "string",
                    "description": "Text to type for the 'type' action."
                },
                "pid": {
                    "type": "integer",
                    "description": "Target process ID; input is delivered to it without activating it."
                },
                "window_id": {
                    "type": "integer",
                    "description": "Target window ID from window_list (preferred over pid)."
                },
                "allow_focus": {
                    "type": "boolean",
                    "description": "Send global input that moves the cursor and takes the user's focus. Use only if background delivery had no effect (default: false)."
                },
                "role": {
                    "type": "string",
                    "description": "Optional AX role to match for 'ax_press' (e.g. 'AXButton', 'AXCheckBox')."
                },
                "title": {
                    "type": "string",
                    "description": "Optional AX title to match for 'ax_press' (e.g. 'OK', 'Submit'). Preferred over coordinates when a window may move, resize, or be occluded."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let action = input
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("missing 'action' field".into()))?;
            let (target, allow_focus) = input_target(input)?;
            // Global input is used only when the caller opted in.
            let background = target.filter(|_| !allow_focus);
            if background.is_none() && !allow_focus && action != "ax_press" {
                return Err(Box::new(ToolError::InvalidInput(NEEDS_TARGET.into())));
            }
            match action {
                "click" | "double_click" | "right_click" => {
                    let x = input
                        .get("x")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| ToolError::InvalidInput("missing 'x' field".into()))?;
                    let y = input
                        .get("y")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| ToolError::InvalidInput("missing 'y' field".into()))?;
                    let right = action == "right_click";
                    let double = action == "double_click";
                    let method = match background {
                        Some(t) => macos::background_click(t, x, y, right, double),
                        None => macos::mouse_click(x, y, right, double).map(|()| "global"),
                    }
                    .map_err(ToolError::ExecutionError)?;
                    let mut result =
                        json!({ "ok": true, "action": action, "x": x, "y": y, "method": method });
                    if method == "pid_events" {
                        result["delivered"] = json!("unverified");
                    }
                    Ok(result)
                }
                "ax_press" => {
                    let pid = target.map(|t| t.pid);
                    let role = input.get("role").and_then(|v| v.as_str());
                    let title = input.get("title").and_then(|v| v.as_str());
                    let pos = match (
                        input.get("x").and_then(|v| v.as_f64()),
                        input.get("y").and_then(|v| v.as_f64()),
                    ) {
                        (Some(x), Some(y)) => Some((x, y)),
                        _ => None,
                    };
                    macos::ax_press(pid, pos, role, title).map_err(ToolError::ExecutionError)?;
                    Ok(json!({ "ok": true, "action": action }))
                }
                "type" => {
                    let text = input
                        .get("text")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidInput("missing 'text' field".into()))?;
                    macos::type_text(text, background).map_err(ToolError::ExecutionError)?;
                    let mut result = json!({ "ok": true, "action": action, "length": text.len() });
                    if background.is_some() {
                        result["delivered"] = json!("unverified");
                    }
                    Ok(result)
                }
                other => {
                    Err(Box::new(ToolError::InvalidInput(format!("unsupported action: {other}"))))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_action"))
        }
    }
}

/// Runs OCR on a captured window and returns text observations with global screen `bounds`.
pub struct WindowOcrTool;

impl Tool for WindowOcrTool {
    fn name(&self) -> &str {
        "window_ocr"
    }

    fn description(&self) -> &str {
        "Captures a window by window_id and runs OCR, returning recognized text, confidence, and global screen bounds ({ x, y, width, height })."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "window_id": {
                    "type": "integer",
                    "description": "CoreGraphics window ID to capture and OCR."
                },
                "languages": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional BCP-47 language hints (e.g. [\"en-US\", \"zh-Hans\"])."
                },
                "focus_if_needed": {
                    "type": "boolean",
                    "description": "If true and the window is off-screen/on another Space and cannot be captured in place, attempt to activate its app briefly to capture and then restore the previously frontmost app (minimized windows are typically captured in place by ScreenCaptureKit without changing focus; default: false)."
                }
            },
            "required": ["window_id"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let window_id = input
                .get("window_id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'window_id' field".into()))?
                as u32;
            let languages: Vec<String> = input
                .get("languages")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let focus_if_needed =
                input.get("focus_if_needed").and_then(|v| v.as_bool()).unwrap_or(false);
            let (bounds, observations) = macos::window_ocr(window_id, &languages, focus_if_needed)
                .map_err(ToolError::ExecutionError)?;
            Ok(json!({
                "window_id": window_id,
                "bounds": bounds,
                "observations": observations,
            }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_ocr"))
        }
    }
}

/// Samples foreground, background, and average colors for a region inside a window.
pub struct WindowColorTool;

impl Tool for WindowColorTool {
    fn name(&self) -> &str {
        "window_color"
    }

    fn description(&self) -> &str {
        "Captures a window by window_id and samples foreground, background, and average hex colors inside a region given in global top-left screen coordinates ({ x, y, width, height })."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "window_id": {
                    "type": "integer",
                    "description": "CoreGraphics window ID to capture and sample."
                },
                "x": {
                    "type": "number",
                    "description": "Global screen X coordinate (top-left origin) of the region."
                },
                "y": {
                    "type": "number",
                    "description": "Global screen Y coordinate (top-left origin) of the region."
                },
                "width": {
                    "type": "number",
                    "description": "Region width in screen points (must be > 0)."
                },
                "height": {
                    "type": "number",
                    "description": "Region height in screen points (must be > 0)."
                },
                "focus_if_needed": {
                    "type": "boolean",
                    "description": "If true and the window is off-screen/on another Space and cannot be captured in place, attempt to activate its app briefly to capture and then restore the previously frontmost app (minimized windows are typically captured in place by ScreenCaptureKit without changing focus; default: false)."
                }
            },
            "required": ["window_id", "x", "y", "width", "height"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let window_id = input
                .get("window_id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'window_id' field".into()))?
                as u32;
            let x = input
                .get("x")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'x' field".into()))?;
            let y = input
                .get("y")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'y' field".into()))?;
            let width = input
                .get("width")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'width' field".into()))?;
            let height = input
                .get("height")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'height' field".into()))?;
            let focus_if_needed =
                input.get("focus_if_needed").and_then(|v| v.as_bool()).unwrap_or(false);

            let region = Bounds::new(x, y, width, height);
            let (window_bounds, colors) = macos::window_color(window_id, region, focus_if_needed)
                .map_err(ToolError::ExecutionError)?;

            Ok(json!({
                "window_id": window_id,
                "window_bounds": window_bounds,
                "region": region,
                "colors": colors,
            }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_color"))
        }
    }
}

/// Captures a specific region inside a window and saves it as a PNG file.
pub struct WindowCaptureTool;

impl Tool for WindowCaptureTool {
    fn name(&self) -> &str {
        "window_capture"
    }

    fn description(&self) -> &str {
        "Captures a window by window_id, crops it to the requested region in global top-left screen coordinates ({ x, y, width, height }), and saves the PNG to output_path (or a temporary file if omitted)."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "window_id": {
                    "type": "integer",
                    "description": "CoreGraphics window ID to capture."
                },
                "x": {
                    "type": "number",
                    "description": "Global screen X coordinate (top-left origin) of the region."
                },
                "y": {
                    "type": "number",
                    "description": "Global screen Y coordinate (top-left origin) of the region."
                },
                "width": {
                    "type": "number",
                    "description": "Region width in screen points (must be > 0)."
                },
                "height": {
                    "type": "number",
                    "description": "Region height in screen points (must be > 0)."
                },
                "output_path": {
                    "type": "string",
                    "description": "Optional file path where the cropped PNG should be saved. Uses a temporary file if omitted."
                },
                "focus_if_needed": {
                    "type": "boolean",
                    "description": "If true and the window is off-screen/on another Space and cannot be captured in place, attempt to activate its app briefly to capture and then restore the previously frontmost app (minimized windows are typically captured in place by ScreenCaptureKit without changing focus; default: false)."
                }
            },
            "required": ["window_id", "x", "y", "width", "height"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let window_id = input
                .get("window_id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'window_id' field".into()))?
                as u32;
            let x = input
                .get("x")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'x' field".into()))?;
            let y = input
                .get("y")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'y' field".into()))?;
            let width = input
                .get("width")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'width' field".into()))?;
            let height = input
                .get("height")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidInput("missing 'height' field".into()))?;
            let output_path = input.get("output_path").and_then(|v| v.as_str());
            let focus_if_needed =
                input.get("focus_if_needed").and_then(|v| v.as_bool()).unwrap_or(false);

            let region = Bounds::new(x, y, width, height);
            let (window_bounds, path, width_px, height_px) =
                macos::window_capture(window_id, region, output_path, focus_if_needed)
                    .map_err(ToolError::ExecutionError)?;

            Ok(json!({
                "window_id": window_id,
                "window_bounds": window_bounds,
                "region": region,
                "path": path,
                "width_px": width_px,
                "height_px": height_px,
            }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_capture"))
        }
    }
}

/// Sends keyboard events (single key, shortcut with modifiers, key down/up, or repeated press).
pub struct WindowPressTool;

impl Tool for WindowPressTool {
    fn name(&self) -> &str {
        "window_press"
    }

    fn description(&self) -> &str {
        "Sends a keyboard event (press, down, or up) for a named key with optional modifiers (cmd, shift, alt/option, ctrl, fn) and repeat count. Give window_id or pid to deliver it in the background; allow_focus sends it to whatever the user has focused. delivered=unverified means the app may have ignored it: check the effect with window_ocr."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "Key name (e.g. a-z, 0-9, return/enter, tab, space, escape/esc, delete/backspace, forwarddelete/del, left, right, up, down, home, end, pageup, pagedown, f1-f20, punctuation)."
                },
                "modifiers": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional modifier keys held during the event: cmd/command, shift, alt/option, ctrl/control, fn."
                },
                "action": {
                    "type": "string",
                    "enum": ["press", "down", "up"],
                    "description": "Event action: 'press' (down then up, default), 'down', or 'up'."
                },
                "pid": {
                    "type": "integer",
                    "description": "Target process ID; the key is delivered to it without activating it."
                },
                "window_id": {
                    "type": "integer",
                    "description": "Target window ID; must be its app's focused window."
                },
                "allow_focus": {
                    "type": "boolean",
                    "description": "Post to the global event stream, reaching the focused app (default: false)."
                },
                "repeat": {
                    "type": "integer",
                    "description": "Number of times to repeat the action (default: 1)."
                }
            },
            "required": ["key"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(target_os = "macos")]
        {
            let key = input
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("missing 'key' field".into()))?;
            let modifiers: Vec<String> = input
                .get("modifiers")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("press");
            let (target, allow_focus) = input_target(input)?;
            if target.is_none() && !allow_focus {
                return Err(Box::new(ToolError::InvalidInput(NEEDS_TARGET.into())));
            }
            let pid = target.map(|t| t.pid);
            let repeat = input.get("repeat").and_then(|v| v.as_u64()).unwrap_or(1) as usize;

            let keycode =
                macos::press_key(key, &modifiers, action, target.filter(|_| !allow_focus), repeat)
                    .map_err(ToolError::ExecutionError)?;

            let mut result = json!({
                "key": key,
                "keycode": keycode,
                "modifiers": modifiers,
                "action": action,
                "pid": pid,
                "repeat": repeat.max(1),
            });
            if !allow_focus {
                result["delivered"] = json!("unverified");
            }
            Ok(result)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Err(unsupported_platform("window_press"))
        }
    }
}
