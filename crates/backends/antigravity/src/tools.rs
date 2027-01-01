use crate::sim::{Mutation, mutated};
use nanocode_backend_antigravity_client::{Client, Json};
use nanocode_backend_antigravity_tools::{
    Engine, LocalFiles, NAMES, RunOutput, WebSearch, WebSearchFuture,
};
use nanocode_http::layer::origin::{self, Origin};
use nanocode_process_contracts::{FileHost, ShellExecutor};
use nanocode_tool_contracts::Tool;
use nanocode_tool_host::contract::ToolOutputContent;
use nanocode_tool_host::embedded::HostFuture;
use nanocode_tool_host::{
    CodeModeToolObservation, CodeModeToolPolicy, FileAccess, SessionEnvironment, ToolContext,
    ToolDefinition, ToolInput, ToolOutput, ToolResult, Tools, ToolsBuildError,
    WorkspaceToolRouting,
};
use nanocode_types::ImageDetail;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const HOST_TOOLS: [&str; 5] = [
    "read_file",
    "write_file",
    "edit_file",
    "run_command",
    "manage_task",
];

const MAX_IMAGE_DATA_URL_BYTES: usize = if cfg!(target_family = "wasm") {
    2 * 1024 * 1024
} else {
    5 * 1024 * 1024
};

pub fn host_tools(
    workspace: PathBuf,
    app_data: PathBuf,
    files: Arc<dyn FileHost>,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    let engine = Engine::new(shell, files, workspace, app_data, None);
    build(&engine, HOST_TOOLS)
}

pub(crate) fn default_tools(
    workspace: PathBuf,
    app_data: PathBuf,
    shell: Arc<dyn ShellExecutor>,
    web: Arc<dyn WebSearch>,
) -> Result<Tools, ToolsBuildError> {
    let engine = Engine::new(shell, Arc::new(LocalFiles), workspace, app_data, Some(web));
    build(&engine, NAMES)
}

fn build(
    engine: &Engine,
    names: impl IntoIterator<Item = &'static str>,
) -> Result<Tools, ToolsBuildError> {
    let mut builder = Tools::builder().without_defaults();
    for name in names {
        builder = builder.tool(AgyTool::new(name, engine.clone())?);
    }
    Ok(builder
        .build()?
        .with_code_mode_policy(Arc::new(Notices(engine.clone()))))
}

struct AgyTool {
    name: &'static str,
    definition: ToolDefinition,
    engine: Engine,
}

impl AgyTool {
    fn new(name: &'static str, engine: Engine) -> Result<Self, ToolsBuildError> {
        let unreadable = |reason: String| {
            ToolsBuildError::HostInitialization(format!(
                "the pinned declaration of {name:?} {reason}"
            ))
        };
        let raw = nanocode_backend_antigravity_tools::declaration(name)
            .ok_or_else(|| unreadable("is missing".to_owned()))?;
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|error| unreadable(format!("is invalid: {error}")))?;
        let description = parsed["description"].as_str().unwrap_or_default();
        Ok(Self {
            name,
            definition: ToolDefinition::function(
                name,
                description,
                normalize_schema(parsed["parameters"].clone()),
            ),
            engine,
        })
    }
}

impl Tool for AgyTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> HostFuture<'async_trait, ToolResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let args: Value = input.decode_json()?;
            let session = context.session_id();
            let environment = SessionEnvironment::new(session, context.root_session_id());
            let scope = Origin {
                context: context
                    .host_context()
                    .map(Arc::from)
                    .or_else(origin::current),
                session: Some(Arc::from(session)),
            };
            Ok(scope
                .scope(async {
                    let ran = self.engine.run_output(&environment, self.name, &args).await;
                    let path = args.get("Path").and_then(Value::as_str).unwrap_or_default();
                    run_output(Path::new(path), ran)
                })
                .await)
        })
    }
}

fn run_output(path: &Path, ran: Result<RunOutput, String>) -> ToolOutput {
    match ran {
        Ok(RunOutput::Text(text)) => ToolOutput::text(text),
        Ok(RunOutput::Image { text, .. }) if mutated(Mutation::ReadImageDropped) => {
            ToolOutput::text(text)
        }
        Ok(RunOutput::Image { text, mime, bytes }) => image_output(path, text, mime, bytes),
        Ok(RunOutput::Pdf { text, .. }) if mutated(Mutation::ReadPdfDropped) => {
            ToolOutput::text(text)
        }
        Ok(RunOutput::Pdf { text, bytes }) => {
            let file = ToolOutputContent::InputFile {
                file_data: format!(
                    "data:application/pdf;base64,{}",
                    nanocode_sys::base64::STANDARD.encode(&bytes)
                ),
                filename: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
            };
            let structured = json!({ "content": [&file] });
            ToolOutput::content(vec![ToolOutputContent::InputText { text }, file])
                .with_structured_result(structured)
        }
        Err(error) => ToolOutput::error(error),
    }
}

fn image_output(path: &Path, text: String, source_mime: &str, bytes: Vec<u8>) -> ToolOutput {
    let prepared =
        match nanocode_tool_host::image::load_for_prompt_data_url(path, bytes, ImageDetail::Auto) {
            Ok(url) if url.len() <= MAX_IMAGE_DATA_URL_BYTES => url,
            Ok(url) => {
                match nanocode_tool_host::image::fit_data_url(&url, MAX_IMAGE_DATA_URL_BYTES) {
                    Ok(fitted) => fitted,
                    Err(error) => {
                        return ToolOutput::error(format!(
                            "Encountered error in tool execution: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                return ToolOutput::error(format!("Encountered error in tool execution: {error}"));
            }
        };
    let final_mime = prepared
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(';'))
        .map(|(mime, _)| mime);
    let text = match final_mime {
        Some(mime) if mime != source_mime => text.replace(
            &format!("Showing binary file of type {source_mime}"),
            &format!("Showing binary file of type {mime}"),
        ),
        _ => text,
    };
    let image = ToolOutputContent::InputImage {
        image_url: prepared,
        detail: ImageDetail::Auto,
    };
    let structured = json!({ "content": [&image] });
    let output = ToolOutput::content(vec![ToolOutputContent::InputText { text }, image]);
    match mutated(Mutation::ReadImageStructuredDropped) {
        true => output,
        false => output.with_structured_result(structured),
    }
}

struct Notices(Engine);

impl CodeModeToolPolicy for Notices {
    fn workspace_routing(&self, name: &str) -> Option<WorkspaceToolRouting> {
        match name {
            "run_command" | "manage_task" => Some(WorkspaceToolRouting::Shell),
            "read_file" | "write_file" | "edit_file" => Some(WorkspaceToolRouting::File),
            _ => None,
        }
    }

    fn file_access(&self, name: &str, input: &Value) -> Vec<FileAccess> {
        let Some(path) = input.get("Path").and_then(Value::as_str).map(str::to_owned) else {
            return Vec::new();
        };
        match name {
            "read_file" => vec![FileAccess::Read(path)],
            "write_file" | "edit_file" => vec![FileAccess::Write(path)],
            _ => Vec::new(),
        }
    }

    fn append_observation_content(
        &self,
        calls: &[CodeModeToolObservation<'_>],
        content: &mut Vec<ToolOutputContent>,
    ) {
        if !mutated(Mutation::NestedPdfHidden) {
            nanocode_tool_host::append_nested_files(calls, "read_file", content);
        }
    }

    fn session_notices(&self, session_id: &str) -> Vec<String> {
        let notices = self.0.take_notices(session_id);
        match mutated(Mutation::NoticesDropped) {
            true => Vec::new(),
            false => notices,
        }
    }

    fn session_busy(&self, session_id: &str) -> bool {
        self.0.busy(session_id)
    }

    fn session_notice<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, ()> {
        Box::pin(self.0.noticed(session_id))
    }

    fn close_session<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, ()> {
        Box::pin(self.0.close(session_id))
    }
}

pub(crate) fn normalize_schema(mut root: Value) -> Value {
    let mut stack = vec![&mut root];
    while let Some(Value::Object(map)) = stack.pop() {
        if let Some(Value::String(kind)) = map.get_mut("type") {
            *kind = kind.to_ascii_lowercase();
        }
        for keyword in ["minLength", "maxLength", "minItems", "maxItems"] {
            if let Some(Value::String(text)) = map.get(keyword)
                && let Ok(number) = text.parse::<u64>()
            {
                map.insert(keyword.to_owned(), json!(number));
            }
        }
        for (k, v) in map.iter_mut() {
            if k == "properties" {
                if let Value::Object(properties) = v {
                    stack.extend(properties.values_mut());
                }
            } else if k == "items" {
                stack.push(v);
            }
        }
    }
    root
}

pub(crate) struct GoogleSearch {
    pub(crate) client: Client,
    pub(crate) model: String,
}

impl WebSearch for GoogleSearch {
    fn search<'a>(&'a self, query: &'a str, domain: Option<&'a str>) -> WebSearchFuture<'a> {
        Box::pin(async move {
            let text = match domain {
                Some(domain) => format!("{query} site:{domain}"),
                None => query.to_owned(),
            };
            let user_text = |value: String| {
                Json::object([
                    ("role", Json::str("user")),
                    (
                        "parts",
                        Json::Array(vec![Json::object([("text", Json::str(value))])]),
                    ),
                ])
            };
            let body = Json::object(
                [
                    ("contents", Json::Array(vec![user_text(text)])),
                    (
                        "systemInstruction",
                        user_text(crate::prompts::SEARCH.to_owned()),
                    ),
                    (
                        "tools",
                        Json::Array(vec![Json::object([(
                            "googleSearch",
                            Json::Object(Vec::new()),
                        )])]),
                    ),
                    (
                        "labels",
                        Json::object([
                            ("client", Json::str("antigravity-cli")),
                            (
                                "goog-originating-logical-product-id",
                                Json::str("48c6cd67-05ce-4112-a170-ad8e0c7c136c"),
                            ),
                            ("goog-originating-service-id", Json::str("a153-a454-6272")),
                        ]),
                    ),
                    (
                        "generationConfig",
                        Json::object([("candidateCount", Json::int(1))]),
                    ),
                ]
                .into_iter()
                .filter(|(key, _)| *key != "labels" || !self.client.endpoint().route.is_vertex()),
            )
            .encode();
            let reply = self
                .client
                .generate_web_search(&self.model, &body)
                .await
                .map_err(|error| error.to_string())?;
            let summary: String = reply
                .parts
                .iter()
                .filter(|part| !part.is_thought())
                .filter_map(|part| part.text.as_deref())
                .collect();
            if summary.trim().is_empty() {
                return Err("no summary returned from GenerateContent".to_owned());
            }
            let sources = reply
                .grounding
                .as_ref()
                .and_then(|g| g.get("groundingChunks"))
                .and_then(Value::as_array)
                .map(|chunks| {
                    chunks
                        .iter()
                        .filter_map(|chunk| chunk.get("web"))
                        .enumerate()
                        .map(|(index, web)| {
                            let field = |k: &str| web.get(k).and_then(Value::as_str).unwrap_or("");
                            format!("[{}] [{}]({})", index + 1, field("title"), field("uri"))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut out =
                format!("The search for {query:?} returned the following summary:\n{summary}");
            if !sources.is_empty() {
                out.push_str("\n\nSources:\n");
                out.push_str(&sources.join("\n"));
            }
            out.push_str("\n\nNote: Source URLs are HTTP redirects; check where they resolve if you need the direct link.");
            Ok(out)
        })
    }
}
