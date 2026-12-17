//! Shared types and coordinate conversion helpers for `drift-mac`.

use serde::{Deserialize, Serialize};

/// Bounding rectangle in global screen coordinates (top-left origin, points).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bounds {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self { x, y, width, height }
    }

    /// Center point of this rectangle in global screen coordinates.
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Convert a normalized bottom-left Vision bounding box (`[0..1]`) within
    /// `window_bounds` into global top-left screen coordinates.
    pub fn from_vision_normalized(
        window_bounds: Bounds,
        norm_x: f64,
        norm_y: f64,
        norm_w: f64,
        norm_h: f64,
    ) -> Self {
        let x = window_bounds.x + norm_x * window_bounds.width;
        let y = window_bounds.y + (1.0 - norm_y - norm_h) * window_bounds.height;
        let width = norm_w * window_bounds.width;
        let height = norm_h * window_bounds.height;
        Self { x, y, width, height }
    }
}

/// Metadata for a single OS window returned by `window_list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u32,
    pub owner_name: String,
    pub pid: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub layer: i32,
    pub on_screen: bool,
    pub bounds: Bounds,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_index: Option<u32>,
}

/// A node in an accessibility UI tree returned by `window_tree`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiElement {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Bounds>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<UiElement>,
}

/// A single OCR observation returned by `window_ocr`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrObservation {
    pub text: String,
    pub confidence: f32,
    pub bounds: Bounds,
}

/// Foreground/background color summary for a region returned by `window_color`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionColors {
    /// Hex color of the most contrasting interior pixels (e.g. text/icon glyphs, `#FFFFFF`).
    pub foreground: String,
    /// Hex color of the region border/background (e.g. `#1E1E1E`).
    pub background: String,
    /// Average hex color across the entire sampled region.
    pub average: String,
    /// Sampled pixel count within the requested area.
    pub sample_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_vision_normalized_box_to_global_top_left() {
        let win = Bounds::new(100.0, 200.0, 1000.0, 500.0);
        // Bottom-left normalized box: x=0.1, y=0.2, w=0.3, h=0.1
        // In top-left coords: top = 1.0 - 0.2 - 0.1 = 0.7 -> y = 200 + 350 = 550
        let mapped = Bounds::from_vision_normalized(win, 0.1, 0.2, 0.3, 0.1);
        assert!((mapped.x - 200.0).abs() < 1e-6);
        assert!((mapped.y - 550.0).abs() < 1e-6);
        assert!((mapped.width - 300.0).abs() < 1e-6);
        assert!((mapped.height - 50.0).abs() < 1e-6);
    }

    #[test]
    fn computes_bounds_center() {
        let b = Bounds::new(10.0, 20.0, 100.0, 40.0);
        assert_eq!(b.center(), (60.0, 40.0));
    }
}
