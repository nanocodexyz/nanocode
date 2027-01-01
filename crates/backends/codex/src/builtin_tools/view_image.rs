use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(not(target_family = "wasm"))]
use nanocode_io::AsyncReadExt;
use nanocode_process_contracts::FileHost;
use nanocode_tools::{ToolCallFuture, ToolDefinition};
use serde::Deserialize;
use serde_json::json;

use super::{
    ImageDetail, StandardTool, Tool, ToolContext, ToolInput, ToolOutput, ToolOutputContent,
    ToolResult,
};

const MAX_PDF_BYTES: usize = 50 * 1000 * 1000;
#[cfg(not(target_family = "wasm"))]
const DATA_URL_PREFIX_BYTES: u64 = "data:application/octet-stream;base64,".len() as u64;
#[cfg(not(target_family = "wasm"))]
const WIRE_COPIES: u64 = 2;
#[cfg(not(target_family = "wasm"))]
const WIRE_HEADROOM_BYTES: u64 = 4 * 1024;
#[cfg(not(target_family = "wasm"))]
const INITIAL_READ_CAP: u64 = 64 * 1024;
#[cfg(not(target_family = "wasm"))]
const RESIZE_HINT: &str = "resize or convert it to a compact PNG, JPEG, or WebP inside the VM (for example with ffmpeg or ImageMagick), then call view_image on the smaller file";

enum ImageSource {
    Host(Arc<dyn FileHost>),
    #[cfg(not(target_family = "wasm"))]
    Local(Option<u64>),
}

pub(crate) struct ViewImageHandler {
    workspace: PathBuf,
    source: ImageSource,
}

impl ViewImageHandler {
    pub(crate) const fn host(workspace: PathBuf, files: Arc<dyn FileHost>) -> Self {
        Self {
            workspace,
            source: ImageSource::Host(files),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn local(workspace: PathBuf, max_wire_bytes: Option<u64>) -> Self {
        Self {
            workspace,
            source: ImageSource::Local(max_wire_bytes),
        }
    }

    async fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, ToolOutput> {
        match &self.source {
            ImageSource::Host(files) => match files.read_bytes(path).await {
                Ok(Some(bytes)) => Ok(bytes),
                Ok(None) => Err(ToolOutput::error(format!(
                    "unable to locate image at `{}`: No such file or directory",
                    path.display()
                ))),
                Err(e) => Err(ToolOutput::error(format!(
                    "unable to read image at `{}`: {e}",
                    path.display()
                ))),
            },
            #[cfg(not(target_family = "wasm"))]
            ImageSource::Local(limit) => read_local(path, *limit).await,
        }
    }
}

impl Tool for ViewImageHandler {
    fn definition(&self) -> ToolDefinition {
        StandardTool::ViewImage.definition()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        _context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let args: ViewImageArgs = input.decode_json()?;
            let detail = match args.detail.as_deref() {
                None | Some("high") => ImageDetail::High,
                Some("original") => ImageDetail::Original,
                Some(d) => {
                    return Ok(ToolOutput::error(format!(
                        "view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `{d}`"
                    )));
                }
            };
            let raw = Path::new(&args.path);
            let path = if raw.is_absolute() {
                raw.to_owned()
            } else {
                self.workspace.join(raw)
            };
            let bytes = match self.read_bytes(&path).await {
                Ok(b) => b,
                Err(e) => return Ok(e),
            };
            if bytes.starts_with(b"%PDF-")
                && !crate::sim::mutated(crate::sim::Mutation::ViewPdfDecodedAsImage)
            {
                if bytes.len() > MAX_PDF_BYTES {
                    return Ok(ToolOutput::error(format!(
                        "PDF at `{}` is {} bytes, over the {MAX_PDF_BYTES}-byte limit for a file sent to the model",
                        path.display(),
                        bytes.len()
                    )));
                }
                return Ok(ToolOutput::content(vec![ToolOutputContent::InputFile {
                    file_data: format!(
                        "data:application/pdf;base64,{}",
                        nanocode_sys::base64::STANDARD.encode(&bytes)
                    ),
                    filename: path.file_name().map(|n| n.to_string_lossy().into_owned()),
                }]));
            }
            let image_url = match nanocode_image::load_for_prompt_data_url(&path, bytes, detail) {
                Ok(url) => url,
                Err(e) => {
                    return Ok(ToolOutput::error(format!(
                        "unable to process image at `{}`: {e}",
                        path.display()
                    )));
                }
            };
            Ok(ToolOutput::content(vec![ToolOutputContent::InputImage {
                image_url: image_url.clone(),
                detail,
            }])
            .with_structured_result(json!({ "image_url": image_url, "detail": detail })))
        })
    }
}

#[derive(Deserialize)]
struct ViewImageArgs {
    path: String,
    #[serde(default)]
    detail: Option<String>,
}

#[cfg(not(target_family = "wasm"))]
async fn read_local(path: &Path, max_wire_bytes: Option<u64>) -> Result<Vec<u8>, ToolOutput> {
    let locate_err = |e| {
        ToolOutput::error(format!(
            "unable to locate image at `{}`: {e}",
            path.display()
        ))
    };
    let read_err =
        |e| ToolOutput::error(format!("unable to read image at `{}`: {e}", path.display()));
    let mut file = nanocode_executor::fs::File::open(path)
        .await
        .map_err(locate_err)?;
    let meta = file.metadata().await.map_err(locate_err)?;
    if !meta.is_file() {
        return Err(ToolOutput::error(format!(
            "image path `{}` is not a file",
            path.display()
        )));
    }
    let Some(max_wire) = max_wire_bytes else {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await.map_err(read_err)?;
        return Ok(bytes);
    };
    let fixed = DATA_URL_PREFIX_BYTES
        .saturating_mul(WIRE_COPIES)
        .saturating_add(WIRE_HEADROOM_BYTES);
    let max_raw = max_wire
        .saturating_sub(fixed)
        .checked_div(WIRE_COPIES)
        .unwrap_or(0)
        .checked_div(4)
        .unwrap_or(0)
        .saturating_mul(3);
    if meta.len() > max_raw {
        let est = meta
            .len()
            .div_ceil(3)
            .checked_mul(4)
            .and_then(|n| n.checked_add(DATA_URL_PREFIX_BYTES))
            .and_then(|n| n.checked_mul(WIRE_COPIES))
            .and_then(|n| n.checked_add(WIRE_HEADROOM_BYTES))
            .unwrap_or(u64::MAX);
        return Err(ToolOutput::error(format!(
            "image at `{}` is {} bytes and its VM transfer would require at least {est} bytes, exceeding the {max_wire}-byte VM tool frame limit; {RESIZE_HINT}",
            path.display(),
            meta.len()
        )));
    }
    let limit = max_raw.saturating_add(1);
    let cap = usize::try_from(meta.len().min(limit).min(INITIAL_READ_CAP)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(limit)
        .read_to_end(&mut bytes)
        .await
        .map_err(read_err)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_raw {
        return Err(ToolOutput::error(format!(
            "image at `{}` exceeded the {max_raw}-byte VM raw-image limit while it was read (the file may have grown), so its response cannot fit the {max_wire}-byte VM tool frame; {RESIZE_HINT}",
            path.display()
        )));
    }
    Ok(bytes)
}
