//! Live smoke test for `drift-mac` backends (`window_list`, `window_tree`, `window_ocr`).
//!
//! Run with: `cargo run -p drift-mac --example smoke`

use drift_core::SessionContext;
use drift_mac::{WindowListTool, WindowOcrTool, WindowTreeTool};
use drift_tools::Tool;
use serde_json::json;

fn main() {
    let ctx = SessionContext::test();

    println!("=== window_list ===");
    let list_res = WindowListTool
        .execute(&json!({ "on_screen_only": true }), &ctx)
        .expect("window_list failed");
    let windows = list_res["windows"].as_array().expect("missing windows array");
    println!("Found {} on-screen windows", windows.len());

    for w in windows.iter().take(5) {
        println!(
            "  id={} pid={} owner={:?} title={:?} display={} space={} (#{}) bounds={}",
            w["window_id"],
            w["pid"],
            w["owner_name"],
            w["title"],
            w["display_id"],
            w["space_id"],
            w["space_index"],
            w["bounds"]
        );
    }

    let target = windows.iter().find(|w| {
        w["layer"].as_i64() == Some(0)
            && w["bounds"]["width"].as_f64().unwrap_or(0.0) > 50.0
            && w["bounds"]["height"].as_f64().unwrap_or(0.0) > 50.0
    });

    let Some(win) = target else {
        println!("No suitable layer-0 window found for window_tree/window_ocr smoke test.");
        return;
    };

    let pid = win["pid"].as_i64().unwrap();
    let window_id = win["window_id"].as_u64().unwrap();
    println!("\nTarget window: id={window_id} pid={pid} owner={}", win["owner_name"]);

    println!("\n=== window_tree (max_depth=2) ===");
    match WindowTreeTool.execute(&json!({ "pid": pid, "max_depth": 2 }), &ctx) {
        Ok(tree) => {
            let child_count = tree["children"].as_array().map(|a| a.len()).unwrap_or(0);
            println!(
                "  root role={} bounds={} children={child_count}",
                tree["role"], tree["bounds"]
            );
            if let Some(children) = tree["children"].as_array() {
                for child in children.iter().take(5) {
                    println!(
                        "    - role={} title={} bounds={}",
                        child["role"], child["title"], child["bounds"]
                    );
                }
            }
        }
        Err(e) => println!("  window_tree error: {e}"),
    }

    println!("\n=== window_ocr ===");
    match WindowOcrTool.execute(&json!({ "window_id": window_id }), &ctx) {
        Ok(ocr) => {
            let obs = ocr["observations"].as_array().map(|a| a.len()).unwrap_or(0);
            println!("  window bounds={} observations={obs}", ocr["bounds"]);
            if let Some(items) = ocr["observations"].as_array() {
                for item in items.iter().take(5) {
                    println!(
                        "    - text={} conf={} bounds={}",
                        item["text"], item["confidence"], item["bounds"]
                    );
                }
            }
        }
        Err(e) => println!("  window_ocr error: {e}"),
    }
}
