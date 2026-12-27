//! Reading the content blocks of a prompt: text, media and attachments.

use super::*;

/// Extracts text content from a list of ContentBlocks.
pub(crate) fn extract_text_from_prompt(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text_content) => Some(text_content.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Inline attachments are bounded before queue admission. Do not resolve
// client-provided URIs to server files or network resources.
pub(super) const MAX_ATTACHMENTS: usize = 8;

pub(super) const MAX_ATTACHMENT_IMAGE_BYTES: usize = 4 * 1024 * 1024;

pub(super) const MAX_ATTACHMENT_TEXT_BYTES: usize = 256 * 1024;

pub(super) const MAX_ATTACHMENT_WIRE_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn validate_attachments(blocks: &[ContentBlock]) -> Result<(), String> {
    use agent_client_protocol::schema::v1::EmbeddedResourceResource;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut count = 0;
    let mut total = 0usize;
    for block in blocks {
        let size = match block {
            ContentBlock::Text(_) => continue,
            ContentBlock::Image(image) => {
                if !matches!(
                    image.mime_type.as_str(),
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                ) || image.data.len() > MAX_ATTACHMENT_IMAGE_BYTES.div_ceil(3) * 4
                {
                    return Err("unsupported image format or image exceeds 4 MiB".into());
                }
                let bytes = STANDARD.decode(&image.data).map_err(|_| "invalid base64 image")?;
                let valid = match image.mime_type.as_str() {
                    "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
                    "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
                    "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
                    _ => false,
                };
                if !valid
                    || bytes.len() > MAX_ATTACHMENT_IMAGE_BYTES
                    || drift_tools::validate_and_cap_tool_media(
                        &image.data,
                        &image.mime_type,
                        MAX_ATTACHMENT_IMAGE_BYTES,
                        drift_tools::DEFAULT_MAX_DIMENSION_PX,
                    )
                    .is_none()
                {
                    return Err("invalid image payload".into());
                }
                image.data.len()
            }
            ContentBlock::Resource(resource) => match &resource.resource {
                EmbeddedResourceResource::TextResourceContents(text) => {
                    if text.text.len() > MAX_ATTACHMENT_TEXT_BYTES
                        || text.uri.len() > 1024
                        || text.text.contains('\0')
                    {
                        return Err(
                            "embedded text attachment exceeds 256 KiB or contains invalid data"
                                .into(),
                        );
                    }
                    text.text.len() + text.uri.len()
                }
                _ => return Err(
                    "binary embedded resources are not supported; attach an image or UTF-8 text"
                        .into(),
                ),
            },
            // Keep legacy audio ingestion available to native clients, but
            // don't advertise unsupported audio as a browser feature.
            ContentBlock::Audio(audio) => {
                if audio.data.len() > MAX_ATTACHMENT_IMAGE_BYTES.div_ceil(3) * 4
                    || STANDARD.decode(&audio.data).is_err()
                {
                    return Err("invalid or oversized audio attachment".into());
                }
                audio.data.len()
            }
            _ => return Err("resource references are not fetched; provide inline content".into()),
        };
        count += 1;
        total = total.saturating_add(size);
        if count > MAX_ATTACHMENTS || total > MAX_ATTACHMENT_WIRE_BYTES {
            return Err("attachment limit: 8 files and 8 MiB encoded payload per prompt".into());
        }
    }
    Ok(())
}

pub(super) fn attachment_text(blocks: &[ContentBlock]) -> String {
    use agent_client_protocol::schema::v1::EmbeddedResourceResource;
    let mut content = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Resource(resource) => {
                if let EmbeddedResourceResource::TextResourceContents(text) = &resource.resource {
                    content.push(format!(
                        "Attached text resource: {}\n---\n{}\n---",
                        text.uri, text.text
                    ));
                }
            }
            ContentBlock::Image(image) => content.push(format!(
                "[Attached image: {}]",
                image.uri.as_deref().unwrap_or(&image.mime_type)
            )),
            ContentBlock::Audio(audio) => {
                content.push(format!("[Attached audio: {}]", audio.mime_type))
            }
            _ => {}
        }
    }
    content.join("\n\n")
}

pub(super) fn has_attachments(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| !matches!(block, ContentBlock::Text(_)))
}

/// Extracts media attachments (images, audio) from a list of ContentBlocks,
/// for a client that pastes/attaches a file directly into a `session/prompt`
/// (e.g. a screenshot) rather than the model reading one via a tool. Only
/// `ContentBlock::Image`/`Audio` carry inline base64 data ACP-side;
/// `ResourceLink`/`Resource` (references to content the agent would have to
/// fetch separately) are out of scope for this pass.
///
/// Images are capped to the same byte-size and pixel-dimension limits
/// `media_read` applies (see `drift_tools::cap_media_content`) -- unlike a
/// model-invoked tool call, a client attachment never passes through that
/// tool at all, so without this an oversized/overwide screenshot pasted
/// directly into a prompt reaches the provider unmodified and can be
/// rejected outright (e.g. Anthropic's 2000px-per-dimension cap on
/// multi-image requests).
pub(super) fn extract_media_from_prompt(
    blocks: &[ContentBlock],
) -> Vec<aisdk::core::messages::MediaContent> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image(img) => {
                let (data, mime_type) = drift_tools::cap_media_content(
                    &img.data,
                    &img.mime_type,
                    drift_tools::DEFAULT_MAX_BYTES,
                    drift_tools::DEFAULT_MAX_DIMENSION_PX,
                );
                Some(aisdk::core::messages::MediaContent::new(data, mime_type))
            }
            ContentBlock::Audio(audio) => Some(aisdk::core::messages::MediaContent::new(
                audio.data.clone(),
                audio.mime_type.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// Creates a Text ContentBlock from a string.
pub(crate) fn create_text_content_block(text: String) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
}
