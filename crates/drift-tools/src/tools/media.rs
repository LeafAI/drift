//! Media-reading tool for the Drift AI agent.
//!
//! Reads a binary media file (image today; audio and other kinds are
//! accepted by the output shape but not yet rendered by any provider —
//! see `MediaContent::is_image` in aisdk) from disk, base64-encodes it, and
//! returns a result the ACP tool-calling loop recognizes and forwards to
//! the model as a native image content block (Anthropic `image` blocks,
//! OpenAI `input_image`/`image_url` parts) instead of only a textual
//! description of the file.
//!
//! Images over the byte budget (`max_bytes`, default 5 MB — comfortably
//! under both Anthropic's and OpenAI's per-image request limits) are
//! automatically downscaled/re-encoded rather than truncated or rejected —
//! see [`downscale_to_budget`].

use crate::{Tool, ToolError, expand_tilde, fs_read_perm, normalize_path_lexically};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use drift_core::SessionContext;
use drift_core::permissions::Permission;
use image::{DynamicImage, GenericImageView, ImageFormat};
use std::path::Path;

/// Extensions this tool recognizes without requiring an explicit
/// `mime_type` override, and their MIME types. Deliberately limited to the
/// image formats Anthropic and OpenAI's vision APIs actually accept —
/// forwarding an unsupported format wastes a whole round-trip on a request
/// the provider will reject.
const KNOWN_IMAGE_EXTENSIONS: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
];

/// Default byte budget for the encoded image sent to the model, used when
/// `max_bytes` is not given. Anthropic's Messages API rejects images over
/// 5 MB; OpenAI's limit is higher, so 5 MB is the tighter, safer default
/// that works unmodified against either.
const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;

/// Hard floor callers can't go under via `max_bytes` — a budget smaller
/// than this can't fit even a heavily downscaled, still-useful image, and
/// almost certainly indicates a mistaken input (e.g. bytes vs. kilobytes).
const MIN_MAX_BYTES: usize = 4 * 1024;

/// Guesses a MIME type from a file's extension. Returns `None` for an
/// unrecognized or missing extension, so the caller can fall back to an
/// explicit `mime_type` input or a clear error rather than guessing wrong.
fn guess_mime_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    KNOWN_IMAGE_EXTENSIONS.iter().find(|(known, _)| *known == ext).map(|(_, mime)| *mime)
}

/// Re-encodes `img` as PNG (when it carries an alpha channel worth
/// preserving) or JPEG (otherwise — JPEG compresses photographic content
/// far better than PNG, which matters when the whole point is shrinking
/// the file). Returns the encoded bytes and the MIME type actually used,
/// which may differ from the file's original format once downscaling
/// kicks in.
fn encode_image(
    img: &DynamicImage,
    jpeg_quality: u8,
) -> Result<(Vec<u8>, &'static str), ToolError> {
    let mut buf = Vec::new();
    if img.color().has_alpha() {
        img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
            .map_err(|e| ToolError::ExecutionError(format!("failed to encode PNG: {e}")))?;
        Ok((buf, "image/png"))
    } else {
        let rgb = img.to_rgb8();
        let mut encoder =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, jpeg_quality);
        encoder
            .encode_image(&rgb)
            .map_err(|e| ToolError::ExecutionError(format!("failed to encode JPEG: {e}")))?;
        Ok((buf, "image/jpeg"))
    }
}

/// Downscales `img` in successive passes (progressively smaller dimensions,
/// and for JPEG, progressively lower quality) until its encoded size fits
/// within `max_bytes`. Returns the final bytes, MIME type, and dimensions.
///
/// Bounded to a handful of attempts: an image that still won't fit after
/// shrinking to a fraction of its original size and heavily compressing is
/// pathological input (e.g. `max_bytes` set unreasonably low), not
/// something more aggressive downscaling would fix usefully.
fn downscale_to_budget(
    img: DynamicImage,
    max_bytes: usize,
) -> Result<(Vec<u8>, &'static str, u32, u32), ToolError> {
    const MAX_ATTEMPTS: u32 = 8;
    let mut scale: f32 = 1.0;
    let mut quality: u8 = 85;
    let (orig_w, orig_h) = img.dimensions();

    for _attempt in 0..MAX_ATTEMPTS {
        let resized = if scale < 1.0 {
            let new_w = ((orig_w as f32) * scale).max(16.0) as u32;
            let new_h = ((orig_h as f32) * scale).max(16.0) as u32;
            img.resize(new_w, new_h, image::imageops::FilterType::Lanczos3)
        } else {
            img.clone()
        };
        let (bytes, mime) = encode_image(&resized, quality)?;
        if bytes.len() <= max_bytes {
            let (w, h) = resized.dimensions();
            return Ok((bytes, mime, w, h));
        }
        scale *= 0.75;
        quality = quality.saturating_sub(10).max(30);
    }

    Err(ToolError::ExecutionError(format!(
        "could not downscale the image under the {max_bytes}-byte budget after {MAX_ATTEMPTS} \
         attempts (down to {}x{} px); try a larger max_bytes",
        ((orig_w as f32) * scale.max(0.05)) as u32,
        ((orig_h as f32) * scale.max(0.05)) as u32,
    )))
}

/// Reads a binary media file (image) from disk and returns it base64-encoded
/// with its MIME type, for the model to view directly rather than only
/// reading a text description of it.
pub struct MediaReadTool;

impl Tool for MediaReadTool {
    fn name(&self) -> &str {
        "media_read"
    }

    fn description(&self) -> &str {
        "Reads an image file (PNG, JPEG, GIF, WebP) from disk and returns it \
         base64-encoded for direct visual analysis, instead of only a text \
         description. Use this when you need to actually see an image's \
         contents (e.g. a screenshot, diagram, or photo) rather than just \
         inspect its metadata. Images over the byte budget (`max_bytes`, \
         default 5 MB) are automatically downscaled/re-encoded to fit, so \
         large photos and screenshots work without a separate resize step."
    }

    fn required_permissions(&self, input: &serde_json::Value) -> Vec<Permission> {
        fs_read_perm(input, "path")
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the media file to read."
                },
                "mime_type": {
                    "type": "string",
                    "description": "Override the MIME type instead of guessing it from the \
                        file extension (e.g. when the file has no extension, or an \
                        unusual one). Must be an image/* type for the model to actually \
                        see it -- other MIME types are accepted but currently rendered as \
                        base64 text, not a visible image, by every supported provider."
                },
                "max_bytes": {
                    "type": "integer",
                    "description": "Maximum size in bytes of the encoded image actually sent \
                        to the model. Defaults to 5,242,880 (5 MB), safely under both \
                        Anthropic's and OpenAI's per-image request limits. An image over \
                        this budget is automatically downscaled/re-encoded (resized down \
                        and, for photos, re-encoded as JPEG at reduced quality) rather than \
                        truncated or rejected -- raise this for a case that needs more \
                        visual detail, or lower it to save context/tokens on a large image \
                        where only a rough look is needed."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;
        let path = normalize_path_lexically(&expand_tilde(path));
        let path = Path::new(&path);

        if !path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "file not found: {}",
                path.display()
            ))));
        }
        if !path.is_file() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "not a file: {}",
                path.display()
            ))));
        }

        let mime_type = match input.get("mime_type").and_then(|v| v.as_str()) {
            Some(explicit) => explicit.to_string(),
            None => guess_mime_type(path)
                .ok_or_else(|| {
                    ToolError::InvalidInput(format!(
                        "could not guess a MIME type for {} from its extension; pass \
                         'mime_type' explicitly (e.g. \"image/png\")",
                        path.display()
                    ))
                })?
                .to_string(),
        };

        let max_bytes = match input.get("max_bytes") {
            None => DEFAULT_MAX_BYTES,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidInput("'max_bytes' must be a positive integer".into())
                })? as usize;
                if n < MIN_MAX_BYTES {
                    return Err(Box::new(ToolError::InvalidInput(format!(
                        "'max_bytes' must be at least {MIN_MAX_BYTES} bytes; got {n}"
                    ))));
                }
                n
            }
        };

        let bytes = std::fs::read(path).map_err(|e| {
            ToolError::ExecutionError(format!("failed to read {}: {}", path.display(), e))
        })?;
        let original_bytes = bytes.len();

        let (final_bytes, final_mime, downscaled) = if original_bytes <= max_bytes {
            (bytes, mime_type.clone(), false)
        } else if !mime_type.starts_with("image/") {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "{} is {} bytes, over the {}-byte budget, and downscaling is only supported \
                 for images (mime_type '{}' is not image/*); raise 'max_bytes' instead",
                path.display(),
                original_bytes,
                max_bytes,
                mime_type
            ))));
        } else {
            let img = image::load_from_memory(&bytes).map_err(|e| {
                ToolError::ExecutionError(format!(
                    "{} is {} bytes, over the {}-byte budget, and could not be decoded for \
                     downscaling: {}",
                    path.display(),
                    original_bytes,
                    max_bytes,
                    e
                ))
            })?;
            let (b, m, _w, _h) = downscale_to_budget(img, max_bytes)?;
            (b, m.to_string(), true)
        };

        let data = BASE64.encode(&final_bytes);

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "mime_type": final_mime,
            "bytes": final_bytes.len(),
            "original_bytes": original_bytes,
            "downscaled": downscaled,
            // Recognized by the ACP tool-calling loop, which lifts this
            // into the tool result's `media` field (see
            // `aisdk::core::tools::ToolResultInfo::media`) so the provider
            // sends it as a native image content block. The `data` here is
            // also kept in the plain JSON output for providers/paths that
            // don't consume `media` -- always readable as text, at minimum.
            "media": [{ "data": data, "mime_type": final_mime }],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A 1x1 transparent PNG (67 bytes), used across these tests to keep
    /// fixture size and any downstream token usage minimal.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn write_tiny_png(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(TINY_PNG).unwrap();
        path
    }

    /// Builds a real (properly encoded, decodable) solid-color PNG of the
    /// given dimensions, for tests that need something `image::load_from_memory`
    /// can actually decode and downscale -- unlike `TINY_PNG`, whose exact
    /// bytes matter for other tests and shouldn't be entangled with this.
    fn make_solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |_, _| {
            image::Rgb(rgb)
        }));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png).unwrap();
        buf
    }

    /// Builds a real pseudo-random-noise PNG of the given dimensions. Unlike
    /// a solid color (which PNG compresses to almost nothing regardless of
    /// pixel count), noise is close to incompressible, so this reliably
    /// produces a large encoded size that downscaling actually has to work
    /// to shrink -- needed for tests that must force the "still over budget
    /// after every attempt" path.
    fn make_noise_png(width: u32, height: u32) -> Vec<u8> {
        let mut state: u32 = 0x1234_5678;
        let mut next = move || {
            // xorshift32 -- deterministic, no extra dependency needed.
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |_, _| {
            let v = next();
            image::Rgb([(v & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, ((v >> 16) & 0xFF) as u8])
        }));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png).unwrap();
        buf
    }

    #[test]
    fn test_media_read_tool_name_and_schema() {
        let tool = MediaReadTool;
        assert_eq!(tool.name(), "media_read");
        let schema = tool.parameters_schema();
        let value = serde_json::to_value(&schema).unwrap();
        assert_eq!(value["required"], serde_json::json!(["path"]));
        assert!(value["properties"]["max_bytes"].is_object());
    }

    #[test]
    fn test_media_read_guesses_mime_type_from_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_tiny_png(dir.path(), "photo.png");
        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": path.to_str().unwrap() });
        let result = tool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["mime_type"], "image/png");
        assert_eq!(result["bytes"], TINY_PNG.len());
        assert_eq!(result["original_bytes"], TINY_PNG.len());
        assert_eq!(result["downscaled"], false);
        let media = result["media"].as_array().unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0]["mime_type"], "image/png");
        assert_eq!(
            media[0]["data"].as_str().unwrap(),
            base64::engine::general_purpose::STANDARD.encode(TINY_PNG)
        );
    }

    #[test]
    fn test_media_read_explicit_mime_type_overrides_guess() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_tiny_png(dir.path(), "weird_extension.bin");
        let tool = MediaReadTool;
        let input = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mime_type": "image/png",
        });
        let result = tool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["mime_type"], "image/png");
    }

    #[test]
    fn test_media_read_unknown_extension_without_override_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_tiny_png(dir.path(), "no_clue.bin");
        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": path.to_str().unwrap() });
        let err = tool.execute(&input, &SessionContext::test()).unwrap_err();
        assert!(err.to_string().contains("MIME type"), "got: {err}");
    }

    #[test]
    fn test_media_read_missing_file_errors() {
        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": "/nonexistent/path/photo.png" });
        assert!(tool.execute(&input, &SessionContext::test()).is_err());
    }

    #[test]
    fn test_media_read_directory_errors() {
        let dir = tempfile::tempdir().unwrap();
        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": dir.path().to_str().unwrap() });
        assert!(tool.execute(&input, &SessionContext::test()).is_err());
    }

    #[test]
    fn test_media_read_required_permissions_is_fs_read() {
        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": "/tmp/x.png" });
        let perms = tool.required_permissions(&input);
        assert_eq!(perms, vec![Permission::FsRead("/tmp/x.png".to_string())]);
    }

    #[test]
    fn test_media_read_under_budget_is_not_downscaled() {
        let dir = tempfile::tempdir().unwrap();
        let png = make_solid_png(50, 50, [10, 20, 30]);
        let path = dir.path().join("small.png");
        std::fs::write(&path, &png).unwrap();

        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": path.to_str().unwrap(), "max_bytes": 1_000_000 });
        let result = tool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["downscaled"], false);
        assert_eq!(result["bytes"], png.len());
        assert_eq!(result["original_bytes"], png.len());
    }

    #[test]
    fn test_media_read_over_budget_is_downscaled_under_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        // A larger noise image whose PNG encoding comfortably exceeds a
        // small (but still floor-respecting) max_bytes budget, forcing the
        // downscale path -- noise (unlike a solid color) doesn't collapse
        // to almost nothing under PNG's own compression, so this reliably
        // starts out over budget.
        let png = make_noise_png(300, 300);
        let path = dir.path().join("big.png");
        std::fs::write(&path, &png).unwrap();
        let max_bytes = MIN_MAX_BYTES;
        assert!(
            png.len() > max_bytes,
            "fixture must exceed the test budget to exercise downscaling"
        );

        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": path.to_str().unwrap(), "max_bytes": max_bytes });
        let result = tool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["downscaled"], true);
        assert_eq!(result["original_bytes"], png.len());
        let final_bytes = result["bytes"].as_u64().unwrap() as usize;
        assert!(final_bytes <= max_bytes, "downscaled result must fit the budget: {result}");

        let media = result["media"].as_array().unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(media[0]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded.len(), final_bytes);
        // The re-encoded bytes must still be a valid, decodable image.
        assert!(image::load_from_memory(&decoded).is_ok());
    }

    #[test]
    fn test_downscale_to_budget_impossible_budget_errors_clearly() {
        // Exercises `downscale_to_budget` directly with a budget far below
        // what even a 16x16 (its minimum-shrink floor) noise image can hit
        // -- this scenario can't be reached through `MediaReadTool::execute`
        // itself, since its own `MIN_MAX_BYTES` input floor (4 KiB) is
        // already big enough for any real image once fully downscaled.
        let img = image::load_from_memory(&make_noise_png(400, 400)).unwrap();
        let err = downscale_to_budget(img, 32).unwrap_err();
        assert!(err.to_string().contains("could not downscale"), "got: {err}");
    }

    #[test]
    fn test_media_read_max_bytes_below_floor_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_tiny_png(dir.path(), "photo.png");
        let tool = MediaReadTool;
        let input = serde_json::json!({ "path": path.to_str().unwrap(), "max_bytes": 10 });
        let err = tool.execute(&input, &SessionContext::test()).unwrap_err();
        assert!(err.to_string().contains("at least"), "got: {err}");
    }

    #[test]
    fn test_media_read_non_image_over_budget_errors_without_attempting_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.bin");
        std::fs::write(&path, vec![0u8; 10_000]).unwrap();

        let tool = MediaReadTool;
        let input = serde_json::json!({
            "path": path.to_str().unwrap(),
            "mime_type": "application/octet-stream",
            "max_bytes": MIN_MAX_BYTES,
        });
        let err = tool.execute(&input, &SessionContext::test()).unwrap_err();
        assert!(err.to_string().contains("only supported for images"), "got: {err}");
    }
}
