use std::{collections::HashMap, sync::Arc};

use nanocode_agent_core::{
    Result,
    input::{Prompt, PromptInput, UserInput},
};
use nanocode_backend_antigravity_client::{Content, InlineData, Part};
use nanocode_durability::{BlobUrl, agent_store_error};
use nanocode_tool_host::{
    contract::{ToolOutputBody, ToolOutputContent},
    image::ImageHistory,
};
use serde_json::{Map, Value, json};

pub(crate) const EVENT_INLINE_BYTES: usize = 256;
const REFUSED_PDF_OMITTED: &str = "[The provider rejected the PDF. Its contents are unavailable.]";

enum Resolved {
    Inline(InlineData),
    Omit(String),
}

fn data_url(inline: &InlineData) -> String {
    format!("data:{};base64,{}", inline.mime_type, inline.data)
}

fn unsupported_media_omission(mime_type: &str) -> &'static str {
    if mime_type.starts_with("image/") {
        "[image omitted: Antigravity requires base64 data URLs for images]"
    } else {
        "[file omitted: Antigravity requires base64 data URLs for files]"
    }
}

pub(crate) fn prompt_text(input: &PromptInput) -> String {
    let PromptInput::Content(items) = input else {
        let PromptInput::Text(text) = input else {
            unreachable!()
        };
        return text.clone();
    };
    let mut texts = Vec::new();
    for item in items {
        match item {
            UserInput::Text { text } => texts.push(text.clone()),
            UserInput::Image { image_url, .. }
                if BlobUrl::parse(image_url).is_none()
                    && InlineData::from_data_url(image_url).is_none() =>
            {
                texts.push(unsupported_media_omission("image/").to_owned());
            }
            UserInput::File {
                file_data,
                filename,
            } if BlobUrl::parse(file_data).is_none()
                && InlineData::from_data_url(file_data).is_none() =>
            {
                texts.push(match filename.as_deref() {
                    Some(name) => format!(
                        "[file omitted ({name}): Antigravity requires base64 data URLs for files]"
                    ),
                    None => unsupported_media_omission("").to_owned(),
                });
            }
            UserInput::Image { .. } | UserInput::File { .. } => {}
            UserInput::ImageFile { .. } => {
                texts.push(
                    "[image omitted: Antigravity does not support image file references]"
                        .to_owned(),
                );
            }
            UserInput::LocalImage { path, .. } => texts.push(format!(
                "[image omitted: local image path {} must be provided as inline data]",
                path.display()
            )),
            UserInput::Audio { .. } => {
                texts.push("[audio omitted: Antigravity does not support audio content]".to_owned())
            }
            UserInput::LocalAudio { path } => texts.push(format!(
                "[audio omitted: local audio path {} is not supported by Antigravity]",
                path.display()
            )),
        }
    }
    texts.join("\n")
}

pub(crate) async fn store_prompt_images(images: &ImageHistory, prompt: &mut Prompt) -> Result<()> {
    if !images.has_blob_store() || images.is_inlined() {
        return Ok(());
    }
    let PromptInput::Content(items) = &mut prompt.instruction else {
        return Ok(());
    };
    for item in items {
        let url = match item {
            UserInput::Image { image_url, .. } => image_url,
            UserInput::File { file_data, .. } => file_data,
            _ => continue,
        };
        if !BlobUrl::is_blob_url(url)
            && let Some(inline) = InlineData::from_data_url(url)
            && let Some(blob_url) = images
                .store(&data_url(&inline))
                .await
                .map_err(agent_store_error)?
        {
            *url = blob_url;
        }
    }
    Ok(())
}

pub(crate) async fn store_prompt_parts(
    images: &ImageHistory,
    input: &PromptInput,
) -> Result<(String, Vec<Part>)> {
    let text = prompt_text(input);
    let PromptInput::Content(items) = input else {
        return Ok((text, Vec::new()));
    };
    let mut attachments = Vec::new();
    for item in items {
        let url = match item {
            UserInput::Image { image_url, .. } => image_url.as_str(),
            UserInput::File { file_data, .. } => file_data.as_str(),
            _ => continue,
        };
        if let Some(blob) = BlobUrl::parse(url) {
            let part = if !images.has_blob_store() {
                Part::text(format!(
                    "image content omitted because no blob store is configured to read {url}"
                ))
            } else if images.is_inlined() {
                match images
                    .inline(url)
                    .await
                    .map_err(agent_store_error)?
                    .as_deref()
                    .and_then(InlineData::from_data_url)
                {
                    Some(inline) => Part::inline_data(inline.mime_type, inline.data),
                    None => Part::text(unsupported_media_omission(blob.media_type())),
                }
            } else {
                Part::inline_data(blob.media_type(), url)
            };
            attachments.push(part);
        } else if let Some(inline) = InlineData::from_data_url(url) {
            let stored = images
                .store(&data_url(&inline))
                .await
                .map_err(agent_store_error)?;
            attachments.push(Part::inline_data(
                inline.mime_type,
                stored.unwrap_or(inline.data),
            ));
        }
    }
    Ok((text, attachments))
}

async fn offload_inline(images: &ImageHistory, inline: &mut InlineData) -> Result<()> {
    if !BlobUrl::is_blob_url(&inline.data)
        && let Some(blob_url) = images
            .store(&data_url(inline))
            .await
            .map_err(agent_store_error)?
    {
        inline.data = blob_url;
    }
    Ok(())
}

pub(crate) async fn offload_parts(images: &ImageHistory, parts: &mut [Part]) -> Result<()> {
    if images.is_inlined() {
        let mut cache = HashMap::new();
        for part in parts.iter() {
            resolve_part_blobs(images, part, &mut cache).await?;
        }
        if !cache.is_empty() {
            for part in parts.iter_mut() {
                if part_has_blob(part) {
                    *part = apply_part_blobs(part, &cache);
                }
            }
        }
        return Ok(());
    }
    if !images.has_blob_store() {
        return Ok(());
    }
    for part in parts {
        if let Some(inline) = part.inline_data.as_mut() {
            offload_inline(images, inline).await?;
        }
        if let Some(response) = part.function_response.as_mut() {
            for nested in &mut response.parts {
                if let Some(inline) = nested.inline_data.as_mut() {
                    offload_inline(images, inline).await?;
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn inline_contents(
    images: &ImageHistory,
    contents: Arc<Vec<Content>>,
) -> Result<Arc<Vec<Content>>> {
    if !contents.iter().any(content_has_blob) {
        return Ok(contents);
    }
    let mut cache = HashMap::new();
    for content in contents.iter() {
        for part in content.parts.iter() {
            resolve_part_blobs(images, part, &mut cache).await?;
        }
    }
    Ok(Arc::new(
        contents
            .iter()
            .map(|content| apply_content_blobs(content, &cache))
            .collect(),
    ))
}

pub(crate) async fn inline_content(images: &ImageHistory, content: &Content) -> Result<Content> {
    if !content_has_blob(content) {
        return Ok(content.clone());
    }
    let mut cache = HashMap::new();
    for part in content.parts.iter() {
        resolve_part_blobs(images, part, &mut cache).await?;
    }
    Ok(apply_content_blobs(content, &cache))
}

fn content_has_blob(content: &Content) -> bool {
    content.parts.iter().any(part_has_blob)
}

fn part_has_blob(part: &Part) -> bool {
    part.inline_data
        .as_ref()
        .is_some_and(|inline| BlobUrl::is_blob_url(&inline.data))
        || part
            .function_response
            .as_ref()
            .is_some_and(|response| response.parts.iter().any(part_has_blob))
}

async fn resolve_part_blobs(
    images: &ImageHistory,
    part: &Part,
    cache: &mut HashMap<String, Resolved>,
) -> Result<()> {
    let nested = part
        .function_response
        .as_ref()
        .map(|response| response.parts.as_slice())
        .unwrap_or_default();
    for inline in part.inline_data.iter().chain(
        nested
            .iter()
            .filter_map(|nested| nested.inline_data.as_ref()),
    ) {
        if !BlobUrl::is_blob_url(&inline.data) || cache.contains_key(&inline.data) {
            continue;
        }
        let resolved = if !images.has_blob_store() {
            Resolved::Omit(format!(
                "image content omitted because no blob store is configured to read {}",
                inline.data
            ))
        } else {
            match images
                .inline(&inline.data)
                .await
                .map_err(agent_store_error)?
                .as_deref()
                .and_then(InlineData::from_data_url)
            {
                Some(data) => Resolved::Inline(data),
                None => Resolved::Omit(unsupported_media_omission(&inline.mime_type).to_owned()),
            }
        };
        cache.insert(inline.data.clone(), resolved);
    }
    Ok(())
}

fn apply_content_blobs(content: &Content, cache: &HashMap<String, Resolved>) -> Content {
    if !content_has_blob(content) {
        return content.clone();
    }
    Content {
        role: content.role.clone(),
        parts: Arc::new(
            content
                .parts
                .iter()
                .map(|part| apply_part_blobs(part, cache))
                .collect(),
        ),
    }
}

fn apply_part_blobs(part: &Part, cache: &HashMap<String, Resolved>) -> Part {
    if let Some(inline) = &part.inline_data
        && let Some(resolved) = cache.get(&inline.data)
    {
        return match resolved {
            Resolved::Inline(data) => {
                let mut cloned = part.clone();
                cloned.inline_data = Some(data.clone());
                cloned
            }
            Resolved::Omit(text) => Part::text(text.clone()),
        };
    }
    let Some(response) = &part.function_response else {
        return part.clone();
    };
    if !response.parts.iter().any(part_has_blob) {
        return part.clone();
    }
    let mut cloned = part.clone();
    if let Some(response) = cloned.function_response.as_mut() {
        let mut hydrated = Vec::with_capacity(response.parts.len());
        let mut omissions = Vec::new();
        for nested in &response.parts {
            match nested
                .inline_data
                .as_ref()
                .and_then(|inline| cache.get(&inline.data))
            {
                Some(Resolved::Inline(data)) => {
                    let mut next = nested.clone();
                    next.inline_data = Some(data.clone());
                    hydrated.push(next);
                }
                Some(Resolved::Omit(note)) => omissions.push(note.as_str()),
                None => hydrated.push(nested.clone()),
            }
        }
        response.parts = hydrated;
        if !omissions.is_empty() {
            append_response_omission(&mut response.response, &omissions.join("\n"));
        }
    }
    cloned
}

fn is_pdf(part: &Part) -> bool {
    part.inline_data
        .as_ref()
        .is_some_and(|inline| inline.mime_type.eq_ignore_ascii_case("application/pdf"))
}

fn has_pdf(content: &Content) -> bool {
    content.parts.iter().any(|part| {
        is_pdf(part)
            || part
                .function_response
                .as_ref()
                .is_some_and(|response| response.parts.iter().any(is_pdf))
    })
}

pub(crate) fn omit_refused_pdfs(contents: &mut Arc<Vec<Content>>) -> bool {
    if !contents.iter().any(has_pdf) {
        return false;
    }
    for content in Arc::make_mut(contents)
        .iter_mut()
        .filter(|content| has_pdf(content))
    {
        for part in Arc::make_mut(&mut content.parts) {
            if is_pdf(part) {
                *part = Part::text(REFUSED_PDF_OMITTED.to_owned());
            } else if let Some(response) = part.function_response.as_mut() {
                let before = response.parts.len();
                response.parts.retain(|part| !is_pdf(part));
                if response.parts.len() < before {
                    append_response_omission(&mut response.response, REFUSED_PDF_OMITTED);
                }
            }
        }
    }
    true
}

fn append_response_omission(response: &mut Value, note: &str) {
    let Some(object) = response.as_object_mut() else {
        return;
    };
    let key = if object.contains_key("output") || !object.contains_key("error") {
        "output"
    } else {
        "error"
    };
    match object.get_mut(key) {
        Some(Value::String(existing)) if !existing.is_empty() => {
            existing.push('\n');
            existing.push_str(note);
        }
        _ => {
            object.insert(key.to_owned(), Value::String(note.to_owned()));
        }
    }
}

#[must_use]
pub(crate) fn redacted_data_url(mime_type: &str, encoded_bytes: usize) -> String {
    format!("data:{mime_type};base64,[omitted base64: {encoded_bytes} bytes]")
}

fn redact_base64_data_url(url: &str) -> Option<(String, usize)> {
    let rest = url
        .split_at_checked(5)
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("data:"))?
        .1;
    let (header, data) = rest.split_once(',')?;
    if data.len() <= EVENT_INLINE_BYTES {
        return None;
    }
    let mut params = header.split(';');
    let media_type = params.next()?.trim();
    params
        .any(|param| param.trim().eq_ignore_ascii_case("base64"))
        .then(|| (redacted_data_url(media_type, data.len()), data.len()))
}

fn media_item(
    kind: &str,
    field: &str,
    url: &str,
    redact: bool,
    extra: impl FnOnce(&mut Map<String, Value>),
) -> Value {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String(kind.to_owned()));
    let encoded_bytes = if redact && let Some((redacted, bytes)) = redact_base64_data_url(url) {
        map.insert(field.to_owned(), Value::String(redacted));
        Some(bytes)
    } else {
        map.insert(field.to_owned(), Value::String(url.to_owned()));
        None
    };
    extra(&mut map);
    if let Some(bytes) = encoded_bytes {
        map.insert("encoded_bytes".to_owned(), Value::from(bytes));
    }
    Value::Object(map)
}

#[must_use]
pub(crate) fn tool_output_body_value(body: &ToolOutputBody, redact: bool) -> Value {
    match body {
        ToolOutputBody::Text(text) => Value::String(text.clone()),
        ToolOutputBody::Content(items) => Value::Array(
            items
                .iter()
                .map(|item| match item {
                    ToolOutputContent::InputText { text } => {
                        json!({ "type": "input_text", "text": text })
                    }
                    ToolOutputContent::InputImage { image_url, detail } => {
                        media_item("input_image", "image_url", image_url, redact, |map| {
                            map.insert("detail".to_owned(), json!(detail));
                        })
                    }
                    ToolOutputContent::InputImageFile { file_id, detail } => {
                        json!({ "type": "input_image", "file_id": file_id, "detail": detail })
                    }
                    ToolOutputContent::InputFile {
                        file_data,
                        filename,
                    } => media_item("input_file", "file_data", file_data, redact, |map| {
                        if let Some(filename) = filename {
                            map.insert("filename".to_owned(), Value::String(filename.clone()));
                        }
                    }),
                    ToolOutputContent::InputAudio { audio_url } => {
                        media_item("input_audio", "audio_url", audio_url, redact, |_| {})
                    }
                    ToolOutputContent::EncryptedContent { encrypted_content } => {
                        json!({ "type": "encrypted_content", "encrypted_content": encrypted_content })
                    }
                })
                .collect(),
        ),
    }
}

fn carries_media_url(output: &ToolOutputBody, candidate: &str) -> bool {
    let ToolOutputBody::Content(items) = output else {
        return false;
    };
    items.iter().any(|item| match item {
        ToolOutputContent::InputImage { image_url, .. } => image_url == candidate,
        ToolOutputContent::InputFile { file_data, .. } => file_data == candidate,
        ToolOutputContent::InputAudio { audio_url } => audio_url == candidate,
        _ => false,
    })
}

fn redacted_entry(
    kind: Option<&str>,
    has_mime: bool,
    key: &str,
    value: &Value,
    output: &ToolOutputBody,
) -> Option<(String, usize)> {
    let text = value.as_str()?;
    match key {
        "image_url" | "file_data" | "audio_url" => redact_base64_data_url(text),
        "text" if kind == Some("text") => {
            redact_base64_data_url(text).filter(|_| carries_media_url(output, text))
        }
        "data"
            if matches!(kind, Some("image" | "audio"))
                && has_mime
                && text.len() > EVENT_INLINE_BYTES
                && !BlobUrl::is_blob_url(text) =>
        {
            Some((
                format!("[omitted base64: {} bytes]", text.len()),
                text.len(),
            ))
        }
        _ => None,
    }
}

#[must_use]
pub(crate) fn redacted_value(root: &Value, output: &ToolOutputBody) -> Value {
    let mut out = root.clone();
    let mut stack = vec![&mut out];
    while let Some(node) = stack.pop() {
        match node {
            Value::Array(items) => stack.extend(items.iter_mut()),
            Value::Object(map) => {
                let had_encoded = map.contains_key("encoded_bytes");
                let kind = map.get("type").and_then(Value::as_str).map(str::to_owned);
                let has_mime = ["mimeType", "mime_type"]
                    .iter()
                    .any(|name| map.get(*name).is_some_and(Value::is_string));
                let mut encoded_bytes = None;
                for (key, value) in map.iter_mut() {
                    if let Some((redacted, bytes)) =
                        redacted_entry(kind.as_deref(), has_mime, key, value, output)
                    {
                        *value = Value::String(redacted);
                        encoded_bytes = encoded_bytes.or(Some(bytes));
                    }
                }
                if let Some(bytes) = encoded_bytes
                    && !had_encoded
                {
                    map.insert("encoded_bytes".to_owned(), Value::from(bytes));
                }
                for value in map.values_mut() {
                    if matches!(value, Value::Array(_) | Value::Object(_)) {
                        stack.push(value);
                    }
                }
            }
            _ => {}
        }
    }
    out
}
