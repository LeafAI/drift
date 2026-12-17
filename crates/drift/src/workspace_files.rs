//! ACP extension methods for browsing the session working directory (`workspace/list_dir`)
//! and reading file contents (`workspace/read_file`) from the web UI.
//!
//! Every path is strictly confined to the session's `cwd` (or process `current_dir`
//! when the session has none) via canonicalization and prefix verification.

use std::path::{Component, Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

use agent_client_protocol::{Dispatch, Error as AcpError, UntypedMessage};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tracing::warn;

use crate::acp_server::ServerState;

pub(crate) const WORKSPACE_LIST_DIR_METHOD: &str = "workspace/list_dir";
pub(crate) const WORKSPACE_READ_FILE_METHOD: &str = "workspace/read_file";
pub(crate) const SESSION_PLAN_METHOD: &str = "session/plan";

const MAX_DIR_ENTRIES: usize = 1000;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListDirParams {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadFileParams {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListDirResult {
    root: String,
    path: String,
    entries: Vec<DirEntry>,
    truncated: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadFileResult {
    path: String,
    binary: bool,
    truncated: bool,
    size: u64,
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'static str>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPlanParams {
    session_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionPlanResult {
    items: Vec<drift_core::plan::PlanItem>,
}

pub(crate) async fn handle_dispatch(state: &ServerState, message: Dispatch) -> bool {
    let Dispatch::Request(request, responder) = message else {
        return false;
    };
    let method = request.method().to_string();
    let result = match method.as_str() {
        WORKSPACE_LIST_DIR_METHOD => handle_list_dir(state, request).await,
        WORKSPACE_READ_FILE_METHOD => handle_read_file(state, request).await,
        SESSION_PLAN_METHOD => handle_session_plan(state, request).await,
        _ => return false,
    };
    if let Err(e) = responder.respond_with_result(result) {
        warn!("{method}: failed to send response: {e}");
    }
    true
}

async fn handle_session_plan(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: SessionPlanParams = serde_json::from_value(request.params().clone())
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let sid = drift_core::SessionId(params.session_id);
    let items = state
        .session_manager
        .get_plan(&sid)
        .await
        .map_err(|e| AcpError::internal_error().data(e.to_string()))?;
    serde_json::to_value(SessionPlanResult { items })
        .map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn resolve_session_root(
    state: &ServerState,
    session_id: Option<&str>,
) -> Result<PathBuf, AcpError> {
    let session_cwd = match session_id {
        Some(sid) if !sid.trim().is_empty() => state
            .session_manager
            .get_session(&drift_core::SessionId(sid.to_string()))
            .await
            .ok()
            .and_then(|s| s.cwd),
        _ => None,
    };
    let raw = session_cwd
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    tokio::fs::canonicalize(&raw)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot access workspace root: {e}")))
}

fn validate_relative_path(raw: &str) -> Result<PathBuf, AcpError> {
    if raw.contains('\0') {
        return Err(AcpError::invalid_params().data("path contains null byte"));
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return Err(AcpError::invalid_params().data("path must be relative to workspace"));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AcpError::invalid_params().data("path escapes workspace"));
            }
        }
    }
    Ok(clean)
}

fn format_rel_components(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn resolve_within_root(root: &Path, rel: &str) -> Result<(PathBuf, String), AcpError> {
    if rel.contains('\0') {
        return Err(AcpError::invalid_params().data("path contains null byte"));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(AcpError::invalid_params().data("path escapes workspace"));
        }
        let canonical = tokio::fs::canonicalize(p)
            .await
            .map_err(|e| AcpError::invalid_params().data(format!("path not found: {e}")))?;
        let rel_stripped = canonical
            .strip_prefix(root)
            .map_err(|_| AcpError::invalid_params().data("path escapes workspace"))?;
        return Ok((canonical.clone(), format_rel_components(rel_stripped)));
    }
    let clean = validate_relative_path(rel)?;
    let joined = if clean.as_os_str().is_empty() { root.to_path_buf() } else { root.join(&clean) };
    let canonical = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|e| AcpError::invalid_params().data(format!("path not found: {e}")))?;
    if !canonical.starts_with(root) {
        return Err(AcpError::invalid_params().data("path escapes workspace"));
    }
    Ok((canonical, format_rel_components(&clean)))
}

fn image_mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

async fn list_dir_inner(root: &Path, rel: &str) -> Result<ListDirResult, AcpError> {
    let (target, norm) = resolve_within_root(root, rel).await?;
    let meta = tokio::fs::metadata(&target)
        .await
        .map_err(|e| AcpError::invalid_params().data(format!("cannot stat directory: {e}")))?;
    if !meta.is_dir() {
        return Err(AcpError::invalid_params().data("target is not a directory"));
    }

    let mut rd = tokio::fs::read_dir(&target)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot read directory: {e}")))?;
    let mut entries = Vec::new();
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| AcpError::internal_error().data(format!("error reading directory: {e}")))?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let (is_dir, size) = match tokio::fs::metadata(entry.path()).await {
            Ok(m) => (m.is_dir(), if m.is_file() { Some(m.len()) } else { None }),
            Err(_) => {
                let ft = entry.file_type().await.ok();
                (ft.is_some_and(|t| t.is_dir()), None)
            }
        };
        let rel_path = if norm.is_empty() { name.clone() } else { format!("{norm}/{name}") };
        entries.push(DirEntry { name, path: rel_path, is_dir, size });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > MAX_DIR_ENTRIES;
    if truncated {
        entries.truncate(MAX_DIR_ENTRIES);
    }

    Ok(ListDirResult { root: root.to_string_lossy().into_owned(), path: norm, entries, truncated })
}

async fn read_file_inner(root: &Path, rel: &str) -> Result<ReadFileResult, AcpError> {
    if rel.trim().is_empty() {
        return Err(AcpError::invalid_params().data("file path is required"));
    }
    let (target, norm) = resolve_within_root(root, rel).await?;
    read_file_at(&target, norm).await
}

async fn read_file_at(target: &Path, norm: String) -> Result<ReadFileResult, AcpError> {
    let meta = tokio::fs::metadata(target)
        .await
        .map_err(|e| AcpError::invalid_params().data(format!("cannot stat file: {e}")))?;
    if !meta.is_file() {
        return Err(AcpError::invalid_params().data("target is not a file"));
    }

    let size = meta.len();
    let image_mime = image_mime_for_path(target);
    if let Some(mime) = image_mime
        && mime != "image/svg+xml"
    {
        if size > MAX_IMAGE_BYTES as u64 {
            return Ok(ReadFileResult {
                path: norm,
                binary: true,
                truncated: true,
                size,
                content: None,
                mime_type: Some(mime),
                encoding: None,
            });
        }
        let mut buf = Vec::with_capacity(size as usize);
        tokio::fs::File::open(target)
            .await
            .map_err(|e| AcpError::internal_error().data(format!("cannot open file: {e}")))?
            .take((MAX_IMAGE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .await
            .map_err(|e| AcpError::internal_error().data(format!("cannot read file: {e}")))?;
        let truncated = buf.len() > MAX_IMAGE_BYTES;
        if truncated {
            return Ok(ReadFileResult {
                path: norm,
                binary: true,
                truncated: true,
                size,
                content: None,
                mime_type: Some(mime),
                encoding: None,
            });
        }
        return Ok(ReadFileResult {
            path: norm,
            binary: true,
            truncated: false,
            size,
            content: Some(BASE64_STANDARD.encode(&buf)),
            mime_type: Some(mime),
            encoding: Some("base64"),
        });
    }

    let file = tokio::fs::File::open(target)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot open file: {e}")))?;
    let mut buf = Vec::with_capacity((size as usize).min(MAX_READ_BYTES + 1));
    file.take((MAX_READ_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .await
        .map_err(|e| AcpError::internal_error().data(format!("cannot read file: {e}")))?;

    let truncated = buf.len() > MAX_READ_BYTES;
    if truncated {
        buf.truncate(MAX_READ_BYTES);
    }

    let is_binary = buf.iter().take(8192).any(|&b| b == 0);
    if is_binary {
        return Ok(ReadFileResult {
            path: norm,
            binary: true,
            truncated,
            size,
            content: None,
            mime_type: image_mime,
            encoding: None,
        });
    }

    match String::from_utf8(buf) {
        Ok(content) => Ok(ReadFileResult {
            path: norm,
            binary: false,
            truncated,
            size,
            content: Some(content),
            mime_type: image_mime,
            encoding: Some("utf8"),
        }),
        Err(_) => Ok(ReadFileResult {
            path: norm,
            binary: true,
            truncated,
            size,
            content: None,
            mime_type: image_mime,
            encoding: None,
        }),
    }
}

async fn handle_list_dir(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: ListDirParams = if request.params.is_null() {
        ListDirParams::default()
    } else {
        serde_json::from_value(request.params)
            .map_err(|e| AcpError::invalid_params().data(e.to_string()))?
    };
    let root = resolve_session_root(state, params.session_id.as_deref()).await?;
    let res = list_dir_inner(&root, params.path.as_deref().unwrap_or("")).await?;
    serde_json::to_value(res).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

async fn resolve_session_changed_file(
    state: &ServerState,
    session_id: Option<&str>,
    raw_path: &str,
) -> Option<PathBuf> {
    let sid = session_id?.trim();
    if sid.is_empty() || raw_path.contains('\0') {
        return None;
    }
    let req_path = Path::new(raw_path);
    if !req_path.is_absolute() || req_path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let canonical = tokio::fs::canonicalize(req_path).await.ok()?;
    let changes = state.session_manager.load_changes(&drift_core::SessionId(sid.to_string())).await;
    for entry in changes {
        let Some(recorded) = entry.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        if recorded == raw_path {
            return Some(canonical);
        }
        if let Ok(rec_canonical) = tokio::fs::canonicalize(recorded).await
            && rec_canonical == canonical
        {
            return Some(canonical);
        }
    }
    None
}

async fn handle_read_file(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: ReadFileParams = serde_json::from_value(request.params)
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let root = resolve_session_root(state, params.session_id.as_deref()).await?;
    let res = match read_file_inner(&root, &params.path).await {
        Ok(res) => res,
        Err(err) => {
            if let Some(target) =
                resolve_session_changed_file(state, params.session_id.as_deref(), &params.path)
                    .await
            {
                read_file_at(&target, params.path).await?
            } else {
                return Err(err);
            }
        }
    };
    serde_json::to_value(res).map_err(|e| AcpError::internal_error().data(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn list_dir_sorts_dirs_first_and_skips_git() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        tokio::fs::create_dir(root.join(".git")).await.unwrap();
        tokio::fs::create_dir(root.join("src")).await.unwrap();
        tokio::fs::create_dir(root.join("assets")).await.unwrap();
        tokio::fs::write(root.join("README.md"), b"hello").await.unwrap();
        tokio::fs::write(root.join("Cargo.toml"), b"[package]").await.unwrap();

        let res = list_dir_inner(&root, "").await.unwrap();
        let names: Vec<(&str, bool)> =
            res.entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(
            names,
            vec![("assets", true), ("src", true), ("Cargo.toml", false), ("README.md", false),]
        );
        assert!(!res.truncated);
    }

    #[tokio::test]
    async fn rejects_path_traversal_and_absolute_paths() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        assert!(list_dir_inner(&root, "../etc").await.is_err());
        assert!(list_dir_inner(&root, "/etc").await.is_err());
        assert!(read_file_inner(&root, "../secret").await.is_err());
        assert!(read_file_inner(&root, "/etc/passwd").await.is_err());
    }

    #[tokio::test]
    async fn read_file_handles_text_and_binary() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        tokio::fs::create_dir(root.join("src")).await.unwrap();
        tokio::fs::write(root.join("src/main.rs"), b"fn main() {}\n").await.unwrap();
        tokio::fs::write(root.join("blob.bin"), &[0u8, 1, 2, 3]).await.unwrap();

        let text = read_file_inner(&root, "src/main.rs").await.unwrap();
        assert!(!text.binary);
        assert!(!text.truncated);
        assert_eq!(text.path, "src/main.rs");
        assert_eq!(text.content.as_deref(), Some("fn main() {}\n"));

        let bin = read_file_inner(&root, "blob.bin").await.unwrap();
        assert!(bin.binary);
        assert!(bin.content.is_none());
        assert!(bin.mime_type.is_none());
    }

    #[tokio::test]
    async fn read_file_accepts_absolute_path_within_workspace() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        tokio::fs::create_dir_all(root.join("plans/case")).await.unwrap();
        tokio::fs::write(root.join("plans/case/meeting.md"), b"# Notes\n").await.unwrap();

        let abs = root.join("plans/case/meeting.md");
        let res = read_file_inner(&root, abs.to_str().unwrap()).await.unwrap();
        assert!(!res.binary);
        assert_eq!(res.path, "plans/case/meeting.md");
        assert_eq!(res.content.as_deref(), Some("# Notes\n"));
    }

    #[tokio::test]
    async fn read_file_returns_base64_for_images_and_utf8_for_svg() {
        let dir = tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let png_bytes = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        tokio::fs::write(root.join("shot.png"), &png_bytes).await.unwrap();
        tokio::fs::write(root.join("icon.svg"), b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>")
            .await
            .unwrap();

        let png = read_file_inner(&root, "shot.png").await.unwrap();
        assert!(png.binary);
        assert!(!png.truncated);
        assert_eq!(png.mime_type, Some("image/png"));
        assert_eq!(png.encoding, Some("base64"));
        assert_eq!(png.content.as_deref(), Some(BASE64_STANDARD.encode(png_bytes).as_str()));

        let svg = read_file_inner(&root, "icon.svg").await.unwrap();
        assert!(!svg.binary);
        assert_eq!(svg.mime_type, Some("image/svg+xml"));
        assert_eq!(svg.encoding, Some("utf8"));
        assert!(svg.content.unwrap().contains("<svg"));
    }
}
