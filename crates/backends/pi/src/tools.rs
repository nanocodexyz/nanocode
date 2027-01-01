use crate::types::{PiContent, PiToolSpec};
use nanocode_backend_pi_tools::{
    Engine, LocalFiles, NAMES, ToolRunOutput, description, parameters,
};
use nanocode_process_contracts::{FileHost, SessionEnvironment, ShellExecutor};
use nanocode_tool_contracts::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolOutputBody, ToolOutputContent,
    ToolResult,
};
use nanocode_tool_host::{Tools, ToolsBuildError};
use nanocode_types::ImageDetail;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

pub const HAND_TOOLS: [&str; 4] = NAMES;

#[cfg(not(target_family = "wasm"))]
type ToolFut<'a> = Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>>;
#[cfg(target_family = "wasm")]
type ToolFut<'a> = Pin<Box<dyn Future<Output = ToolResult> + 'a>>;

#[derive(Clone)]
struct PiTool {
    name: &'static str,
    definition: ToolDefinition,
    engine: Engine,
}

impl PiTool {
    fn new(name: &'static str, engine: Engine) -> Result<Self, ToolsBuildError> {
        let init_err = |msg| ToolsBuildError::HostInitialization(msg);
        let desc =
            description(name).ok_or_else(|| init_err(format!("unknown Pi tool {name:?}")))?;
        let params =
            parameters(name).ok_or_else(|| init_err(format!("missing Pi tool schema {name:?}")))?;
        Ok(Self {
            name,
            definition: ToolDefinition::function(name, desc, params),
            engine,
        })
    }

    async fn run_inner(&self, input: ToolInput, ctx: ToolContext<'_>) -> ToolResult {
        let args: Value = input.decode_json()?;
        let sid = ctx.session_id().to_owned();
        let env = SessionEnvironment::new(sid.clone(), ctx.root_session_id());
        Ok(
            match self.engine.run(Some(&env), &sid, self.name, &args).await {
                Ok(ToolRunOutput::Text(text)) => ToolOutput::text(text),
                Ok(ToolRunOutput::Image {
                    text,
                    mime,
                    data_base64,
                }) => ToolOutput::content(vec![
                    ToolOutputContent::InputText { text },
                    ToolOutputContent::InputImage {
                        image_url: format!("data:{mime};base64,{data_base64}"),
                        detail: ImageDetail::Auto,
                    },
                ]),
                Ok(ToolRunOutput::Pdf {
                    text,
                    data_base64,
                    filename,
                }) => ToolOutput::content(vec![
                    ToolOutputContent::InputText { text },
                    ToolOutputContent::InputFile {
                        file_data: format!("data:application/pdf;base64,{data_base64}"),
                        filename,
                    },
                ]),
                Err(error) => ToolOutput::error(error),
            },
        )
    }
}

impl Tool for PiTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.name == "read"
    }

    fn execute<'a, 'b, 'c>(&'a self, input: ToolInput, ctx: ToolContext<'b>) -> ToolFut<'c>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move { self.run_inner(input, ctx).await })
    }
}

pub fn host_tools(
    workspace: PathBuf,
    files: Arc<dyn FileHost>,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    let engine = Engine::new(shell, files, workspace);
    HAND_TOOLS
        .iter()
        .try_fold(Tools::builder().without_defaults(), |b, &n| {
            Ok(b.tool(PiTool::new(n, engine.clone())?))
        })?
        .build()
}

pub fn local_tools(
    workspace: PathBuf,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    host_tools(workspace, Arc::new(LocalFiles), shell)
}

pub fn builtin_tool_specs() -> Vec<PiToolSpec> {
    HAND_TOOLS
        .iter()
        .filter_map(|&n| {
            Some(PiToolSpec {
                name: n.to_owned(),
                description: description(n)?.to_owned(),
                parameters: parameters(n)?,
            })
        })
        .collect()
}

pub(crate) fn parse_data_image(image_url: &str) -> Option<PiContent> {
    let (mime, data) = image_url.strip_prefix("data:")?.split_once(";base64,")?;
    Some(PiContent::Image {
        mime_type: mime.to_owned(),
        data: data.to_owned(),
    })
}

pub(crate) fn finalize_contents(mut content: Vec<PiContent>) -> Vec<PiContent> {
    if content.is_empty() {
        content.push(PiContent::Text {
            text: String::new(),
        });
    }
    content
}

pub fn tool_output_to_pi_content(output: &ToolOutput) -> (Vec<PiContent>, bool) {
    let mut out = Vec::new();
    match &output.output {
        ToolOutputBody::Text(text) => out.push(PiContent::Text { text: text.clone() }),
        ToolOutputBody::Content(items) => {
            for item in items {
                match item {
                    ToolOutputContent::InputText { text } if !text.is_empty() => {
                        out.push(PiContent::Text { text: text.clone() });
                    }
                    ToolOutputContent::InputImage { image_url, .. } => {
                        if let Some(img) = parse_data_image(image_url) {
                            out.push(img);
                        }
                    }
                    ToolOutputContent::InputFile {
                        file_data,
                        filename,
                    } if !crate::sim::mutated(crate::sim::Mutation::ToolFileDropped) => {
                        out.push(PiContent::from_file_data(file_data, filename.as_deref()));
                    }
                    _ => {}
                }
            }
        }
    }
    (finalize_contents(out), !output.success)
}
