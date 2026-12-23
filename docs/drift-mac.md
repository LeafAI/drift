# `drift-mac` Specification

Optional feature-gated crate (`--features mac` on `drift`) exposing macOS window sensing and control tools to the Drift agent.

## Coordinate Contract

All tools share a single global screen coordinate space (**top-left origin**, in points):

```json
{
  "x": 120.0,
  "y": 48.0,
  "width": 96.0,
  "height": 28.0
}
```

* **`window_tree` (`AXUIElement`):** Reads `kAXPositionAttribute` and `kAXSizeAttribute` directly in global top-left screen coordinates. Nodes that do not expose position/size omit `bounds` (`null`).
* **`window_ocr` (`ScreenCaptureKit` + `Vision`):** Converts normalized bottom-left `VNRecognizedTextObservation.boundingBox` values `[0..1]` against the captured window's CoreGraphics bounds (`kCGWindowBounds`) into the same global top-left `{ x, y, width, height }` coordinate space.

## Tools

Singular `window_` prefix across all tools (no `mac_` prefix), matching `drift-tools` conventions (`directory_list`, `memory_list`):

| Tool | Purpose | Backing macOS API |
| :--- | :--- | :--- |
| `window_list` | Enumerate open windows (`window_id`, `owner_name`, `pid`, `title`, `layer`, `on_screen`, `bounds`) | CoreGraphics (`CGWindowListCopyWindowInfo`) |
| `window_tree` | Inspect UI element hierarchy with `role`, `title`, `value`, `enabled`, `focused`, `bounds`, and `children` | Accessibility (`AXUIElement`) |
| `window_action` | Invoke an accessibility action (e.g. `AXPress`) or click/type at screen coordinates | Accessibility (`AXUIElementPerformAction`) / CoreGraphics (`CGEvent`) |
| `window_ocr` | Capture a window by `window_id` and run OCR returning recognized text + global `bounds` + `confidence` | `ScreenCaptureKit` + Vision (`VNRecognizeTextRequest`) |

## Feature Gate

* Workspace member: `crates/drift-mac` (auto-discovered via `members = ["crates/*"]`).
* Optional dependency in `crates/drift/Cargo.toml`:
  ```toml
  drift-mac = { path = "../drift-mac", optional = true }
  ```
* Feature in `crates/drift/Cargo.toml`:
  ```toml
  mac = ["dep:drift-mac"]
  ```
* Registration in `crates/drift/src/main.rs`:
  ```rust
  #[cfg(feature = "mac")]
  drift_mac::register_tools(&mut tool_registry);
  ```

## Cross-Platform Behavior

Non-macOS builds compile cleanly; tool invocations return a structured error on non-macOS hosts.

## Permissions & Signing (macOS)

Running `drift` built with `--features mac` requires:
1. **Accessibility** permission (for `AXUIElement` tree inspection and input events).
2. **Screen Recording** permission (for window titles in `CGWindowListCopyWindowInfo` and `ScreenCaptureKit` capture).
3. Consistent code signing (e.g. local Apple Development certificate) so macOS preserves permissions across rebuilds.

## Focus

Input tools must not take the user's focus by default, including across multiple displays.

* `window_action` and `window_press` take `window_id` or `pid` and deliver input to that process without activating it. A single left click first uses accessibility (press, focus a text field, or select a row), then process-targeted events. The result's `method` says which was used.
* `type` and `window_press` with a `window_id` fail unless that window is its app's focused window.
* Electron apps such as VS Code get `AXManualAccessibility` set on first accessibility use, without which their buttons ignore `AXPress`. It stays set until the app quits, and VS Code may then switch to screen reader optimized mode.
* Chromium browsers (tested: Opera, Google Chrome) get `AXEnhancedUserInterface` set, without which page content is invisible to accessibility. Window managers may move such a window oddly while it stays set. In Chrome, page content sits deeper than `window_tree`'s default `max_depth` of 8.
* Opera holds a posted single left click while inactive, so only clicks that accessibility can press take effect there. A spot with nothing to press (canvas, plain text) cannot be single-clicked in the background.
* Chromium views need more than a plain posted event: mouse events carry the window number and window-local point, typed text goes one character per event, and named keys carry their characters.
* Global input (moves the cursor, takes focus) needs `allow_focus: true`.
* Capture tools activate an app only with `focus_if_needed: true`, and only after capturing in place fails.
* Background delivery is best effort: some apps ignore events while inactive (kitty ignores keys), or activate themselves when pressed. Event-based results carry `delivered: "unverified"`, and there is no background scrolling. Verify the effect with `window_ocr` or `window_tree`.
