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
}

#[cfg(not(target_os = "macos"))]
fn unsupported_platform(tool: &str) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(ToolError::ExecutionError(format!(
        "{tool} is only supported on macOS"
    )))
}

/// Lists open OS windows with metadata and global screen `bounds`.
pub struct WindowListTool;

impl Tool for WindowListTool {
    fn name(&self) -> &str {
        "window_list"
    }

    fn description(&self) -> &str {
        "Lists open OS windows with window_id, owner_name, pid, title, layer, on_screen, and global screen bounds ({ x, y, width, height })."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "on_screen_only": {
                    "type": "boolean",
                    "description": "When true, return only windows on the current active desktop/Space (default: false to also include windows on other desktops/Spaces)."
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
            let on_screen_only = input
                .get("on_screen_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let windows = macos::list_windows(on_screen_only)
                .map_err(ToolError::ExecutionError)?;
            Ok(json!({ "windows": windows }))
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
            let max_depth = input
                .get("max_depth")
                .and_then(|v| v.as_u64())
                .unwrap_or(8) as usize;
            let tree = macos::window_tree(pid, max_depth)
                .map_err(ToolError::ExecutionError)?;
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
        "Performs a window control action: click at global screen coordinates, press an accessibility action, or type text."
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
                    "description": "Target process ID for accessibility actions."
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
                    macos::mouse_click(x, y, right, double)
                        .map_err(ToolError::ExecutionError)?;
                    Ok(json!({ "ok": true, "action": action, "x": x, "y": y }))
                }
                "ax_press" => {
                    let pid = input
                        .get("pid")
                        .and_then(|v| v.as_i64())
                        .map(|p| p as i32);
                    macos::ax_press(pid).map_err(ToolError::ExecutionError)?;
                    Ok(json!({ "ok": true, "action": action }))
                }
                "type" => {
                    let text = input
                        .get("text")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ToolError::InvalidInput("missing 'text' field".into()))?;
                    macos::type_text(text).map_err(ToolError::ExecutionError)?;
                    Ok(json!({ "ok": true, "action": action, "length": text.len() }))
                }
                other => Err(Box::new(ToolError::InvalidInput(format!(
                    "unsupported action: {other}"
                )))),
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
                    "description": "If true and the window is off-screen/on another Space, activate its app briefly to capture and then restore the previously frontmost app (default: false)."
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
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let focus_if_needed = input
                .get("focus_if_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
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
                    "description": "If true and the window is off-screen/on another Space, activate its app briefly to capture and then restore the previously frontmost app (default: false)."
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
            let focus_if_needed = input
                .get("focus_if_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let region = Bounds::new(x, y, width, height);
            let (window_bounds, colors) =
                macos::window_color(window_id, region, focus_if_needed)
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
                    "description": "If true and the window is off-screen/on another Space, activate its app briefly to capture and then restore the previously frontmost app (default: false)."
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
            let focus_if_needed = input
                .get("focus_if_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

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
