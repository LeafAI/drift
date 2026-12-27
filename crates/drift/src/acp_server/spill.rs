//! Writing oversized tool results to a file.

use super::*;

/// Policy for spilling oversized tool results to disk: a result whose
/// serialized content exceeds `max_inline_bytes` is written to a file under
/// `outputs_dir` and replaced in the conversation by a plain-text metadata
/// pointer (byte count + path + how to read it back with `file_read`/
/// `file_grep`), so one huge output can't blow up the context window.
#[derive(Debug, Clone)]
pub(crate) struct ToolResultSpill {
    /// Directory receiving spilled outputs; created on demand.
    pub(super) outputs_dir: std::path::PathBuf,
    /// Serialized-content byte threshold above which a result spills.
    pub(super) max_inline_bytes: usize,
}

/// Global sequence for spilled outputs of id-less tool calls, keeping file
/// names unique when several parallel calls lack provider-assigned ids.
pub(super) static SPILL_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

impl ToolResultSpill {
    #[cfg(test)]
    pub(crate) fn for_test(outputs_dir: std::path::PathBuf, max_inline_bytes: usize) -> Self {
        Self { outputs_dir, max_inline_bytes }
    }

    /// Builds the spill policy for a session: `<session_dir>/outputs/` when
    /// persistence is enabled. With `--no-session-persistence` there is no
    /// on-disk session directory, so outputs spill to a per-session directory
    /// under the system temp dir instead of disabling the feature — an
    /// oversized result would otherwise still blow up the context window.
    pub(super) async fn for_session(state: &ServerState, session_id: &DriftSessionId) -> Self {
        let outputs_dir =
            state.session_manager.session_outputs_dir(session_id).await.unwrap_or_else(|| {
                std::env::temp_dir().join("drift").join("outputs").join(&session_id.0)
            });
        Self { outputs_dir, max_inline_bytes: state.tool_result_max_inline_bytes }
    }

    /// Spills `result`'s content to disk when it exceeds the byte budget,
    /// returning the (possibly rewritten) result. Write failures degrade to
    /// keeping the original content inline: losing the output is worse than
    /// an oversized message.
    ///
    /// A top-level `media` array (the convention `media_read` and any other
    /// vision-capable tool use — see `Self::extract_tool_media`) is excluded
    /// from both the size check and the spilled file: it's about to be
    /// lifted onto `ToolResultInfo::media` and sent as a native image
    /// content block, not read back as JSON text, so counting its base64
    /// bulk against the inline budget would spill (and destroy) the image
    /// on every real photo — undermining the whole point of attaching one.
    pub(crate) fn apply(&self, result: ToolResult) -> ToolResult {
        let (measured, media) = match &result.content {
            serde_json::Value::Object(obj) if obj.contains_key("media") => {
                let mut rest = obj.clone();
                let media = rest.remove("media");
                (serde_json::Value::Object(rest), media)
            }
            other => (other.clone(), None),
        };

        let serialized = match serde_json::to_string(&measured) {
            Ok(s) => s,
            Err(_) => return result,
        };
        let byte_count = serialized.len();
        if byte_count <= self.max_inline_bytes {
            return result;
        }
        let file_name = match &result.id {
            Some(id) => format!("call_{}.log", sanitize_file_component(id)),
            None => format!(
                "call_seq_{}.log",
                SPILL_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
        };
        let path = self.outputs_dir.join(file_name);
        let body = match &measured {
            serde_json::Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or(serialized),
        };
        if let Err(e) =
            std::fs::create_dir_all(&self.outputs_dir).and_then(|()| std::fs::write(&path, &body))
        {
            tracing::warn!(
                "failed to spill oversized tool result ({} bytes) to {:?}: {}; keeping it inline",
                byte_count,
                path,
                e
            );
            return result;
        }

        // A result whose shape is known (command output, search hits) keeps
        // its informative parts inline -- head and tail of a log, the first
        // matches per file -- and is spilled only if still too big trimmed.
        let mut trimmed = measured.clone();
        if let Some(cut) =
            crate::result_trim::trim(&result.name, &mut trimmed, self.max_inline_bytes)
            && serde_json::to_string(&trimmed)
                .map(|s| s.len() <= self.max_inline_bytes)
                .unwrap_or(false)
        {
            let note = format!(
                "[Output trimmed: {cut}. Full {} bytes saved to {}; read it with file_read \
                 (start_line/end_line) or search it with file_search.]",
                format_with_thousands_separators(byte_count),
                path.display()
            );
            let content = match (trimmed, media) {
                (serde_json::Value::Object(mut obj), media) => {
                    obj.insert("note".into(), serde_json::Value::String(note));
                    if let Some(media) = media {
                        obj.insert("media".into(), media);
                    }
                    serde_json::Value::Object(obj)
                }
                (other, _) => other,
            };
            return ToolResult { content, ..result };
        }

        let pointer = format!(
            "[Tool output too large: {} bytes — saved to {}]\n\
             Read a line range of it with file_read (start_line/end_line) or search it with \
             file_search to inspect specific parts.",
            format_with_thousands_separators(byte_count),
            path.display()
        );
        // The pointer replaces only the measured (non-media) text; a
        // `media` array, if present, survives untouched so the image is
        // still delivered.
        let content = match media {
            Some(media) => {
                serde_json::json!({ "note": pointer, "media": media })
            }
            None => serde_json::Value::String(pointer),
        };
        ToolResult { content, ..result }
    }
}

/// Makes a tool-call id safe to use as a file-name component.
pub(super) fn sanitize_file_component(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect()
}

/// Renders a byte count with `,` thousands separators (e.g. `421,337`).
pub(super) fn format_with_thousands_separators(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}
