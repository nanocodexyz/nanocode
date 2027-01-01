use std::{
    fmt::Display,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

#[cfg(not(target_family = "wasm"))]
use crate::client::auth::OpenAiAuth;
use crate::client::{
    responses::{
        ContentItem, FunctionOutputBody, FunctionOutputContent, ImageReference, ResponseItem,
        valid_image_file_id,
    },
    transport::host::{HostConnectRequest, HostError, HostTransport},
};
#[cfg(not(target_family = "wasm"))]
use nanocode_http::layer::origin::{self, Origin};
use nanocode_process_contracts::FileHost;
use nanocode_tool_host::image::ImageHistory;
use nanocode_tools::{ToolCallFuture, ToolDefinition};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ImageDetail, Tool, ToolContext, ToolInput, ToolOutput, ToolOutputContent, ToolResult};
#[cfg(not(target_family = "wasm"))]
use super::{ImageGenerationConfig, image::load_for_prompt_data_url};

const DESCRIPTION: &str = include_str!("imagegen_description.md");
const IMAGE_MODEL: &str = "gpt-image-2";
const MAX_EDIT_IMAGES: usize = 5;
const MAX_OUTPUT_HINT_BYTES: usize = 1_024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

fn definition() -> ToolDefinition {
    static DEF: LazyLock<ToolDefinition> = LazyLock::new(|| {
        ToolDefinition::function(
            "image_gen__imagegen",
            DESCRIPTION,
            nanocode_tools::json_schema!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "transparent_background": { "type": "boolean", "default": false },
                    "referenced_image_paths": {
                        "type": ["array", "null"],
                        "items": {
                            "type": "string",
                            "description": "A path that is guaranteed to be absolute and normalized (though it is not guaranteed to be canonicalized or exist on the filesystem).\n\nIMPORTANT: When deserializing an `AbsolutePathBuf`, a base path must be set using [AbsolutePathBufGuard::new]. If no base path is set, the deserialization will fail unless the path being deserialized is already absolute."
                        }
                    },
                    "num_last_images_to_include": { "type": ["integer", "null"] }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        )
    });
    DEF.clone()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImagegenArgs {
    prompt: String,
    #[serde(default)]
    transparent_background: bool,
    #[serde(default)]
    referenced_image_paths: Option<Vec<PathBuf>>,
    #[serde(default)]
    num_last_images_to_include: Option<usize>,
}

struct ImageFailure(String, Option<String>, Option<String>);

impl From<String> for ImageFailure {
    fn from(msg: String) -> Self {
        Self(msg, None, None)
    }
}

impl ImageFailure {
    fn output(self) -> ToolOutput {
        let meta = image_ids(self.1, self.2);
        let mut res = meta.clone();
        res["error"] = Value::String(self.0.clone());
        ToolOutput::error(self.0)
            .with_structured_result(res)
            .with_metadata(meta)
    }
}

fn safe_id(v: &str) -> Option<String> {
    (!v.is_empty()
        && v.len() <= 256
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')))
    .then(|| v.to_owned())
}

fn image_ids(req_id: Option<String>, gen_id: Option<String>) -> Value {
    let mut map = json!({});
    if let Some(id) = req_id {
        map["imagegen_request_id"] = Value::String(id);
    }
    if let Some(id) = gen_id {
        map["generation_id"] = Value::String(id);
    }
    map
}

fn decode_response(
    ok: bool,
    status: impl Display,
    body: &[u8],
    req_id: Option<String>,
    op: &str,
) -> Result<(Value, Option<String>), ImageFailure> {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let gen_id = parsed
        .as_ref()
        .and_then(|v| v.get("generation_id")?.as_str())
        .and_then(safe_id);
    if !ok {
        return Err(ImageFailure(
            format!("{op} returned HTTP {status}"),
            req_id,
            gen_id,
        ));
    }
    match parsed {
        Some(v) if v.get("data").is_some_and(Value::is_array) => Ok((v, req_id)),
        _ => Err(ImageFailure(
            format!("failed to decode {op} response"),
            req_id,
            gen_id,
        )),
    }
}

enum ImageBackend {
    Host {
        transport: Arc<dyn HostTransport>,
        files: Arc<dyn FileHost>,
        images: ImageHistory,
    },
    #[cfg(not(target_family = "wasm"))]
    Native {
        client: nanocode_http::Client,
        auth: OpenAiAuth,
        http_layer: Option<Arc<dyn nanocode_http::layer::Layer>>,
    },
}

struct ImageTool {
    generation_endpoint: String,
    edit_endpoint: String,
    save_root: PathBuf,
    backend: ImageBackend,
}

impl ImageTool {
    fn new(api_base_url: &str, save_root: PathBuf, backend: ImageBackend) -> Self {
        let base = api_base_url.trim_end_matches('/');
        Self {
            generation_endpoint: format!("{base}/images/generations"),
            edit_endpoint: format!("{base}/images/edits"),
            save_root,
            backend,
        }
    }

    async fn run(&self, input: &str, context: ToolContext<'_>) -> ToolOutput {
        let args: ImagegenArgs = match serde_json::from_str(input) {
            Ok(a) => a,
            Err(e) => {
                return ToolOutput::error(format!(
                    "failed to parse image_gen.imagegen arguments: {e}"
                ));
            }
        };
        let (request, is_edit) = match self.build_request(&args, context.history()).await {
            Ok(r) => r,
            Err(e) => return ToolOutput::error(e),
        };
        let (endpoint, op) = if is_edit {
            (&self.edit_endpoint, "image edit")
        } else {
            (&self.generation_endpoint, "image generation")
        };
        let (resp, req_id) = match self
            .post(context.session_id(), endpoint, &request, op)
            .await
        {
            Ok(r) => r,
            Err(e) => return e.output(),
        };
        self.format_output(resp, req_id, context.session_id(), context.call_id())
            .await
    }

    async fn build_request(
        &self,
        args: &ImagegenArgs,
        history: &[ResponseItem],
    ) -> Result<(Value, bool), String> {
        let paths = args.referenced_image_paths.as_deref().unwrap_or_default();
        if paths.len() > MAX_EDIT_IMAGES {
            return Err(format!(
                "`referenced_image_paths` must contain at most {MAX_EDIT_IMAGES} paths"
            ));
        }
        let images = match (paths.is_empty(), args.num_last_images_to_include) {
            (true, None) => None,
            (false, None) => {
                let mut imgs = Vec::with_capacity(paths.len());
                for path in paths {
                    if !(path.is_absolute() || cfg!(target_family = "wasm") && path.has_root()) {
                        return Err(format!(
                            "referenced image path `{}` must be absolute",
                            path.display()
                        ));
                    }
                    imgs.push(ImageReference::Inline {
                        image_url: self.local_image_url(path).await?,
                    });
                }
                Some(imgs)
            }
            (true, Some(count)) => {
                if !(1..=MAX_EDIT_IMAGES).contains(&count) {
                    return Err(format!(
                        "`num_last_images_to_include` must be between 1 and {MAX_EDIT_IMAGES}"
                    ));
                }
                let mut imgs = recent_images(history, count);
                if imgs.len() != count {
                    return Err(format!(
                        "requested the last {count} conversation images, but only {} were available",
                        imgs.len()
                    ));
                }
                match &self.backend {
                    ImageBackend::Host { images, .. } => {
                        for img in &mut imgs {
                            if let ImageReference::Inline { image_url } = img
                                && let Some(data) = images.inline(image_url).await.map_err(|e| {
                                    format!("unable to load conversation image: {e}")
                                })?
                            {
                                *image_url = data;
                            }
                        }
                    }
                    #[cfg(not(target_family = "wasm"))]
                    ImageBackend::Native { .. } => {}
                }
                Some(imgs)
            }
            (false, Some(_)) => {
                return Err(
                    "provide only one of `referenced_image_paths` or `num_last_images_to_include`"
                        .to_owned(),
                );
            }
        };
        if let Some(imgs) = &images
            && imgs.iter().any(|img| match img {
                ImageReference::File { file_id } => !valid_image_file_id(file_id),
                ImageReference::Inline { image_url } => !image_url.starts_with("data:image/"),
            })
        {
            return Err(
                "selected conversation image has an invalid or unsupported reference".to_owned(),
            );
        }
        let mut body = json!({
            "prompt": args.prompt,
            "background": if args.transparent_background { "transparent" } else { "opaque" },
            "model": IMAGE_MODEL,
            "quality": "auto",
            "size": "auto",
        });
        let is_edit = images.is_some();
        if let Some(imgs) = images {
            body["images"] = serde_json::to_value(imgs).map_err(|e| e.to_string())?;
        }
        Ok((body, is_edit))
    }

    async fn local_image_url(&self, path: &Path) -> Result<String, String> {
        let read_err = |e: &dyn Display| {
            format!(
                "unable to read referenced image at `{}`: {e}",
                path.display()
            )
        };
        let proc_err = |e: &dyn Display| {
            format!(
                "unable to process referenced image at `{}`: {e}",
                path.display()
            )
        };
        match &self.backend {
            ImageBackend::Host { files, .. } => {
                let bytes = match files.read_bytes(path).await {
                    Ok(Some(b)) => b,
                    Ok(None) => return Err(read_err(&"No such file or directory")),
                    Err(e) => return Err(read_err(&e)),
                };
                let mime = nanocode_image::guess_format(&bytes)
                    .ok_or_else(|| proc_err(&nanocode_image::DecodeError::UnknownFormat))?
                    .mime_type();
                let mut url = format!("data:{mime};base64,");
                nanocode_sys::base64::STANDARD.encode_string(&bytes, &mut url);
                Ok(url)
            }
            #[cfg(not(target_family = "wasm"))]
            ImageBackend::Native { .. } => {
                let bytes = nanocode_executor::fs::read(path)
                    .await
                    .map_err(|e| read_err(&e))?;
                let owned = path.to_path_buf();
                nanocode_platform::spawn_blocking(move || {
                    load_for_prompt_data_url(&owned, bytes, ImageDetail::Original)
                })
                .await
                .map_err(|e| proc_err(&e))?
                .map_err(|e| proc_err(&e))
            }
        }
    }

    async fn post(
        &self,
        session: &str,
        endpoint: &str,
        request: &Value,
        op: &str,
    ) -> Result<(Value, Option<String>), ImageFailure> {
        match &self.backend {
            ImageBackend::Host { transport, .. } => {
                let body = serde_json::to_string(request)
                    .map_err(|e| format!("image request failed: {e}"))?;
                let status_text = |s: u16| {
                    nanocode_http::types::StatusCode::from_u16(s)
                        .map_or_else(|_| s.to_string(), |c| c.to_string())
                };
                let connect = HostConnectRequest::new(endpoint, "", None, false, session, None);
                let mut resp = match transport.http(connect, &body).await {
                    Ok(r) => r,
                    Err(HostError::HandshakeRejected { status, body, .. }) => {
                        return decode_response(
                            false,
                            status_text(status),
                            body.as_bytes(),
                            None,
                            op,
                        );
                    }
                    Err(e) => return Err(format!("image request failed: {e}").into()),
                };
                let mut bytes = Vec::new();
                loop {
                    match resp.body.next().await {
                        Ok(Some(c)) if bytes.len() + c.len() <= MAX_RESPONSE_BYTES => {
                            bytes.extend(c);
                        }
                        Ok(None) => break,
                        Ok(Some(_)) | Err(_) => {
                            return Err(format!("failed to read {op} response").into());
                        }
                    }
                }
                let s = resp.metadata.status();
                decode_response((200..300).contains(&s), status_text(s), &bytes, None, op)
            }
            #[cfg(not(target_family = "wasm"))]
            ImageBackend::Native {
                client,
                auth,
                http_layer,
            } => {
                let (resp, _) = super::send_authorized_json(
                    client,
                    http_layer.as_deref(),
                    auth,
                    endpoint,
                    request,
                    "image request failed",
                )
                .await
                .map_err(|f| f.message)?;
                let status = resp.status();
                let req_id = resp
                    .headers()
                    .get("x-codex-imagegen-request-id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(safe_id);
                let body = resp.bytes().await.map_err(|_| {
                    ImageFailure(
                        format!("failed to read {op} response"),
                        req_id.clone(),
                        None,
                    )
                })?;
                decode_response(status.is_success(), status, &body, req_id, op)
            }
        }
    }

    async fn save_image(&self, session_id: &str, call_id: &str, b64: &str) -> Option<PathBuf> {
        let bytes = nanocode_sys::base64::STANDARD
            .decode(b64.trim().as_bytes())
            .ok()?;
        let sanitize = |s: &str| {
            let out: String = s
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            if out.is_empty() {
                "generated_image".to_owned()
            } else {
                out
            }
        };
        let path = self
            .save_root
            .join("generated_images")
            .join(sanitize(session_id))
            .join(format!("{}.png", sanitize(call_id)));
        match &self.backend {
            ImageBackend::Host { files, .. } => files.write_bytes(&path, &bytes).await.ok()?,
            #[cfg(not(target_family = "wasm"))]
            ImageBackend::Native { .. } => {
                nanocode_executor::fs::create_dir_all(path.parent()?)
                    .await
                    .ok()?;
                nanocode_executor::fs::write(&path, bytes).await.ok()?;
            }
        }
        Some(path)
    }

    async fn format_output(
        &self,
        resp: Value,
        req_id: Option<String>,
        session_id: &str,
        call_id: &str,
    ) -> ToolOutput {
        let first = resp
            .get("data")
            .and_then(Value::as_array)
            .and_then(|a| a.first());
        let gen_id = resp
            .get("generation_id")
            .and_then(Value::as_str)
            .and_then(safe_id)
            .or_else(|| {
                first
                    .and_then(|d| d.get("generation_id")?.as_str())
                    .and_then(safe_id)
            });
        let meta = image_ids(req_id.clone(), gen_id.clone());
        let fail =
            |msg: &str| ImageFailure(msg.to_owned(), req_id.clone(), gen_id.clone()).output();
        let Some(data) = first else {
            return fail("image generation returned no image data");
        };
        let (mut structured, mut items) = (meta.clone(), Vec::new());
        match (
            data.get("b64_json").and_then(Value::as_str),
            data.get("file_id").and_then(Value::as_str),
        ) {
            (Some(b64), None) if !b64.is_empty() => {
                let saved = self.save_image(session_id, call_id, b64).await;
                let image_url = format!("data:image/png;base64,{b64}");
                items.push(ToolOutputContent::InputImage {
                    image_url: image_url.clone(),
                    detail: ImageDetail::High,
                });
                structured["image_url"] = Value::String(image_url);
                if let Some(path) = saved
                    && let Some(dir) = path.parent()
                {
                    let hint = format!(
                        "Generated images are saved to {} as {} by default.\nIf you need to use a generated image at another path, copy it and leave the original in place unless the user explicitly asks you to delete it.\nThe generated image is already displayed to the user. There is no need to render it in the final response as a Markdown image or file link.",
                        dir.display(),
                        path.display()
                    );
                    if hint.len() <= MAX_OUTPUT_HINT_BYTES {
                        items.push(ToolOutputContent::InputText { text: hint.clone() });
                        structured["output_hint"] = Value::String(hint);
                    }
                }
            }
            (None, Some(file_id)) if valid_image_file_id(file_id) => {
                items.push(ToolOutputContent::InputImageFile {
                    file_id: file_id.to_owned(),
                    detail: ImageDetail::High,
                });
                structured["file_id"] = Value::String(file_id.to_owned());
            }
            _ => return fail("image generation returned an invalid image reference"),
        }
        ToolOutput::content(items)
            .with_structured_result(structured)
            .with_metadata(meta)
    }
}

fn recent_images(history: &[ResponseItem], count: usize) -> Vec<ImageReference> {
    let mut out = Vec::with_capacity(count);
    'history: for item in history.iter().rev() {
        match item {
            ResponseItem::Message { content, .. } => {
                for c in content.iter().rev() {
                    let r = match c {
                        ContentItem::InputImage { image_url, .. } => ImageReference::Inline {
                            image_url: image_url.to_string(),
                        },
                        ContentItem::InputImageFile { file_id, .. } => ImageReference::File {
                            file_id: file_id.to_string(),
                        },
                        _ => continue,
                    };
                    out.push(r);
                    if out.len() == count {
                        break 'history;
                    }
                }
            }
            ResponseItem::FunctionCallOutput {
                output: FunctionOutputBody::Content(content),
                ..
            }
            | ResponseItem::CustomToolCallOutput {
                output: FunctionOutputBody::Content(content),
                ..
            } => {
                for c in content.iter().rev() {
                    let r = match c {
                        FunctionOutputContent::InputImage { image_url, .. } => {
                            ImageReference::Inline {
                                image_url: image_url.to_string(),
                            }
                        }
                        FunctionOutputContent::InputImageFile { file_id, .. } => {
                            ImageReference::File {
                                file_id: file_id.to_string(),
                            }
                        }
                        _ => continue,
                    };
                    out.push(r);
                    if out.len() == count {
                        break 'history;
                    }
                }
            }
            ResponseItem::ImageGenerationCall { result, .. } if !result.is_empty() => {
                out.push(ImageReference::Inline {
                    image_url: format!("data:image/png;base64,{result}"),
                });
                if out.len() == count {
                    break 'history;
                }
            }
            _ => {}
        }
    }
    out.reverse();
    out
}

impl Tool for ImageTool {
    fn definition(&self) -> ToolDefinition {
        definition()
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let input = input.function_json()?;
            let run = self.run(input.get(), context);
            #[cfg(not(target_family = "wasm"))]
            if matches!(self.backend, ImageBackend::Native { .. })
                && !crate::sim::mutated(crate::sim::Mutation::ImageOriginMissing)
            {
                let origin = Origin {
                    context: context
                        .host_context()
                        .map(Arc::from)
                        .or_else(origin::current),
                    session: Some(Arc::from(context.session_id())),
                };
                return Ok(origin.scope(run).await);
            }
            Ok(run.await)
        })
    }
}

#[must_use]
pub fn image_generation_tool(
    api_base_url: &str,
    transport: Arc<dyn HostTransport>,
    files: Arc<dyn FileHost>,
    workspace: PathBuf,
) -> impl Tool {
    image_generation_tool_with_images(
        api_base_url,
        transport,
        files,
        workspace,
        ImageHistory::default(),
    )
}

#[must_use]
pub fn image_generation_tool_with_images(
    api_base_url: &str,
    transport: Arc<dyn HostTransport>,
    files: Arc<dyn FileHost>,
    workspace: PathBuf,
    images: ImageHistory,
) -> impl Tool {
    ImageTool::new(
        api_base_url,
        workspace,
        ImageBackend::Host {
            transport,
            files,
            images,
        },
    )
}

#[cfg(not(target_family = "wasm"))]
pub struct ImageGenerationHandler(ImageTool);

#[cfg(not(target_family = "wasm"))]
impl ImageGenerationHandler {
    pub fn with_client(config: ImageGenerationConfig, client: nanocode_http::Client) -> Self {
        Self(ImageTool::new(
            &config.api_base_url,
            config.save_root,
            ImageBackend::Native {
                client,
                auth: config.auth,
                http_layer: config.http_layer,
            },
        ))
    }
}

#[cfg(not(target_family = "wasm"))]
impl Tool for ImageGenerationHandler {
    fn definition(&self) -> ToolDefinition {
        self.0.definition()
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        self.0.execute(input, context)
    }
}
