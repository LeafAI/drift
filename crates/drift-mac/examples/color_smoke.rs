//! Live smoke test for `window_color` on a specific region of an open window.
//!
//! Run with: `cargo run -p drift-mac --example color_smoke`

use drift_core::SessionContext;
use drift_mac::{WindowColorTool, WindowListTool};
use drift_tools::Tool;
use serde_json::json;

fn main() {
    let ctx = SessionContext::test();

    let list_res = WindowListTool
        .execute(&json!({ "on_screen_only": true }), &ctx)
        .expect("window_list failed");
    let windows = list_res["windows"].as_array().expect("missing windows array");

    let target = windows.iter().find(|w| {
        w["layer"].as_i64() == Some(0)
            && w["bounds"]["width"].as_f64().unwrap_or(0.0) > 100.0
            && w["bounds"]["height"].as_f64().unwrap_or(0.0) > 100.0
    });

    let Some(win) = target else {
        eprintln!("No suitable layer-0 window found.");
        return;
    };

    let window_id = win["window_id"].as_u64().unwrap();
    let owner = win["owner_name"].as_str().unwrap_or("");
    let wx = win["bounds"]["x"].as_f64().unwrap();
    let wy = win["bounds"]["y"].as_f64().unwrap();

    // Sample a 120x40 area near the top-left corner of the window
    let region = json!({
        "window_id": window_id,
        "x": wx + 16.0,
        "y": wy + 12.0,
        "width": 120.0,
        "height": 40.0
    });

    println!("Target window: id={window_id} owner={owner:?} bounds={}", win["bounds"]);
    println!("Sampling region: {region}");

    match WindowColorTool.execute(&region, &ctx) {
        Ok(res) => println!("{}", serde_json::to_string_pretty(&res).unwrap()),
        Err(e) => eprintln!("window_color failed: {e}"),
    }
}
