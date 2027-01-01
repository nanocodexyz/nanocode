use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub use crate::client::ImageDetail;
use crate::client::auth::OpenAiAuth;
#[cfg(not(target_family = "wasm"))]
use crate::client::auth::{OpenAiAuthMode, OpenAiAuthSnapshot};
#[cfg(not(target_family = "wasm"))]
use nanocode_http::header::{AUTHORIZATION, USER_AGENT};
use nanocode_process_contracts::{FileHost, ShellExecutor};
use nanocode_tool_host::{Tools, ToolsBuildError};
pub use nanocode_tools::{
    Tool, ToolContext, ToolInput, ToolOutput, ToolOutputBody, ToolOutputContent, ToolResult, tool,
};
use nanocode_tools::{ToolCallFuture, ToolDefinition};
use serde::Deserialize;
#[cfg(not(target_family = "wasm"))]
use serde::Serialize;
use serde_json::json;

pub mod contract {
    pub use nanocode_tools::*;
}
pub use nanocode_image as image;

pub mod apply_patch;
pub(crate) mod code_mode_policy;
pub mod image_generation;
pub mod jobs;
#[cfg(unix)]
pub mod served;
mod shell;
pub mod standard;
mod view_image;
#[cfg(not(target_family = "wasm"))]
pub mod web_search;
#[path = "web_search/host.rs"]
mod web_search_host;
#[cfg(not(target_family = "wasm"))]
pub mod workspace_runtime;

pub use apply_patch::check_patch_parity_for_sim;
pub use image_generation::{image_generation_tool, image_generation_tool_with_images};
#[doc(hidden)]
pub use nanocode_tools::__private;
pub use standard::StandardTool;
pub use web_search_host::{chatgpt_web_search_tool, web_search_tool, web_search_tool_with_model};
#[cfg(not(target_family = "wasm"))]
pub use workspace_runtime::WorkspaceTools;

pub mod extensions {
    use nanocode_tools::ToolDefinition;
    use serde::Deserialize;
    use serde_json::Value;

    #[derive(Deserialize)]
    struct Spec {
        name: String,
        description: String,
        parameters: Value,
        #[serde(rename = "outputSchema")]
        output_schema: Option<Value>,
    }

    pub fn definition(name: &str) -> ToolDefinition {
        let specs: Vec<Spec> = serde_json::from_str(include_str!("extensions/specs.json"))
            .expect("checked extension specifications");
        let spec = specs
            .into_iter()
            .find(|s| s.name == name)
            .expect("known extension tool");
        let def = ToolDefinition::function(spec.name, spec.description, spec.parameters);
        match spec.output_schema {
            Some(schema) => def.with_output_schema(schema),
            None => def,
        }
    }
}

pub struct WebSearchConfig {
    pub endpoint: String,
    pub auth: OpenAiAuth,
    #[cfg(not(target_family = "wasm"))]
    pub http_layer: Option<Arc<dyn nanocode_http::layer::Layer>>,
}

pub struct ImageGenerationConfig {
    pub api_base_url: String,
    pub auth: OpenAiAuth,
    pub save_root: PathBuf,
    #[cfg(not(target_family = "wasm"))]
    pub http_layer: Option<Arc<dyn nanocode_http::layer::Layer>>,
}

const CODE_MODE_EXEC_YIELD: Duration = Duration::from_secs(30);
const CODE_MODE_OUTPUT_TOKENS: usize = 10_000;
const UP_NEXT_NAME: &str = "update_up_next";

fn host_builder(workspace: &Path, files: &Arc<dyn FileHost>) -> nanocode_tool_host::ToolsBuilder {
    Tools::builder()
        .without_defaults()
        .tool(apply_patch::ApplyPatchHandler::host(
            workspace.to_path_buf(),
            Arc::clone(files),
        ))
        .tool(view_image::ViewImageHandler::host(
            workspace.to_path_buf(),
            Arc::clone(files),
        ))
}

pub fn host_tools(
    workspace: PathBuf,
    files: Arc<dyn FileHost>,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    let builder = host_builder(&workspace, &files).tool(shell::ExecCommandHandler::new(
        workspace,
        Arc::clone(&shell),
        apply_patch::Patches::Host(files),
    ));
    let builder = if shell.keeps_sessions() {
        builder.tool(shell::WriteStdinHandler::new(shell))
    } else {
        builder
    };
    builder
        .tool(standard::UpdatePlanTool::new())
        .build()
        .map(|t| t.with_code_mode_policy(code_mode_policy::standard_tool_policy()))
}

pub fn host_file_tools(
    workspace: PathBuf,
    files: Arc<dyn FileHost>,
) -> Result<Tools, ToolsBuildError> {
    host_builder(&workspace, &files)
        .build()
        .map(|t| t.with_code_mode_policy(code_mode_policy::standard_tool_policy()))
}

struct UpdateUpNextTool;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UpdateUpNextArgs {
    up_next: Option<String>,
    history_summary: Option<String>,
}

impl Tool for UpdateUpNextTool {
    fn definition(&self) -> ToolDefinition {
        extensions::definition(UP_NEXT_NAME)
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
            let args = input.decode_json::<UpdateUpNextArgs>()?;
            nanocode_trace::debug!(
                up_next = ?args.up_next,
                history_summary = ?args.history_summary,
                "updating up next"
            );
            Ok(ToolOutput::text("ok").with_structured_result(json!({ "ok": true })))
        })
    }
}

#[cfg(not(target_family = "wasm"))]
struct GatewayUnsupportedTool {
    inner: Arc<dyn Tool>,
    message: String,
}

#[cfg(not(target_family = "wasm"))]
impl Tool for GatewayUnsupportedTool {
    fn definition(&self) -> ToolDefinition {
        self.inner.definition()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.inner.supports_parallel_tool_calls()
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        _input: ToolInput,
        _context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move { Ok(ToolOutput::error(self.message.clone())) })
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) struct HttpRequestFailure {
    pub(super) message: String,
    pub(super) retryable: bool,
}

#[cfg(not(target_family = "wasm"))]
pub(super) async fn send_authorized_json<R: Serialize + ?Sized>(
    client: &nanocode_http::Client,
    http_layer: Option<&dyn nanocode_http::layer::Layer>,
    auth: &OpenAiAuth,
    endpoint: &str,
    body: &R,
    label: &str,
) -> Result<(nanocode_http::Response, Vec<OpenAiAuthSnapshot>), HttpRequestFailure> {
    let auth_err = |e: crate::client::auth::OpenAiAuthError| HttpRequestFailure {
        message: e.to_string(),
        retryable: false,
    };
    async fn send_once<R: Serialize + ?Sized>(
        client: &nanocode_http::Client,
        http_layer: Option<&dyn nanocode_http::layer::Layer>,
        endpoint: &str,
        body: &R,
        label: &str,
        snap: &OpenAiAuthSnapshot,
    ) -> Result<nanocode_http::Response, HttpRequestFailure> {
        let mut req = client
            .post(endpoint)
            .header(USER_AGENT, concat!("nanocode/", env!("CARGO_PKG_VERSION")))
            .header(AUTHORIZATION, format!("Bearer {}", snap.bearer()));
        if let Some(id) = snap.account_id() {
            req = req.header("ChatGPT-Account-ID", id);
        }
        if snap.is_fedramp() {
            req = req.header("X-OpenAI-Fedramp", "true");
        }
        let req = req.json(body).build().map_err(|e| HttpRequestFailure {
            message: format!("{label}: {e}"),
            retryable: false,
        })?;
        nanocode_http::execute(client, http_layer, req)
            .await
            .map_err(|e| HttpRequestFailure {
                message: format!("{label}: {e}"),
                retryable: e.is_retryable() || e.is_unsent(),
            })
    }
    let snap = auth.snapshot().await.map_err(auth_err)?;
    let resp = send_once(client, http_layer, endpoint, body, label, &snap).await?;
    if resp.status() == nanocode_http::StatusCode::UNAUTHORIZED
        && snap.mode() == OpenAiAuthMode::ChatGpt
    {
        auth.recover_unauthorized(&snap).await.map_err(auth_err)?;
        let refreshed = auth.snapshot().await.map_err(auth_err)?;
        return Ok((
            send_once(client, http_layer, endpoint, body, label, &refreshed).await?,
            vec![snap, refreshed],
        ));
    }
    Ok((resp, vec![snap]))
}

pub fn tool_runtime(
    workspace: impl AsRef<Path>,
    config: &crate::client::tower::ResponsesServiceConfig,
    tools: &Tools,
) -> nanocode_tool_host::runtime::ToolRuntime {
    let workspace = workspace.as_ref();
    let tools = if tools.background_jobs_enabled() {
        tools.clone()
    } else {
        tools
            .clone()
            .with_code_mode_policy(code_mode_policy::jobs_hidden_policy())
    }
    .with_code_mode_policy(code_mode_policy::standard_tool_policy())
    .with_exec_yield(CODE_MODE_EXEC_YIELD)
    .with_output_budget(CODE_MODE_OUTPUT_TOKENS)
    .with_full_exec_description();
    let up_next: Vec<Arc<dyn Tool>> =
        if crate::client::ModelConfig::persistent_instructions(config.model)
            .is_some_and(|i| i.contains(UP_NEXT_NAME))
        {
            vec![Arc::new(UpdateUpNextTool)]
        } else {
            Vec::new()
        };
    if tools.has_code_mode_host() {
        return nanocode_tool_host::runtime::ToolRuntime::new_with_tools(
            workspace, up_next, &tools,
        );
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let tools = if tools.workspace_enabled() && tools.workspace_source().is_none() {
            let source = if tools.background_jobs_enabled() {
                WorkspaceTools::with_jobs(workspace)
            } else {
                WorkspaceTools::new(workspace)
            };
            tools.with_workspace_source(source.source)
        } else {
            tools
        };
        let search = tools.web_search_enabled() && config.model.uses_responses_lite();
        let mut built = if search || tools.image_generation_enabled() {
            nanocode_tls::install_default_rustls_crypto_provider();
            handlers(
                search.then(|| WebSearchConfig {
                    endpoint: config.search_endpoint(),
                    auth: config.auth.clone(),
                    http_layer: config.http_layer.clone(),
                }),
                tools
                    .image_generation_enabled()
                    .then(|| ImageGenerationConfig {
                        api_base_url: config.api_base_url.clone(),
                        auth: config.auth.clone(),
                        save_root: workspace.to_path_buf(),
                        http_layer: config.http_layer.clone(),
                    }),
                tools
                    .remote_http_client()
                    .unwrap_or_else(nanocode_http::client),
            )
        } else {
            Vec::new()
        };
        let gateway = config
            .responses_gateway
            .as_deref()
            .map(|g| format!("the {} Responses gateway", g.name()))
            .or_else(|| {
                config
                    .chat_gateway
                    .as_deref()
                    .map(|g| format!("the {} Chat Completions gateway", g.name()))
            });
        if let Some(gw) = gateway {
            built = built
                .into_iter()
                .map(|inner| {
                    let message = format!(
                        "{} is unavailable through {gw}: the built-in adapter is not configured for auxiliary endpoints or authentication through gateways. No request was sent. Register an explicit adapter tool to provide it.",
                        inner.definition().name()
                    );
                    Arc::new(GatewayUnsupportedTool { inner, message }) as Arc<dyn Tool>
                })
                .collect();
        }
        if tools.workspace_enabled() {
            built.push(Arc::new(standard::UpdatePlanTool::new()));
        }
        built.extend(up_next);
        nanocode_tool_host::runtime::ToolRuntime::new_with_tools(workspace, built, &tools)
    }
    #[cfg(target_family = "wasm")]
    nanocode_tool_host::runtime::ToolRuntime::new_with_tools(workspace, up_next, &tools)
}

#[cfg(not(target_family = "wasm"))]
pub fn handlers(
    web: Option<WebSearchConfig>,
    image: Option<ImageGenerationConfig>,
    client: nanocode_http::Client,
) -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    if let Some(cfg) = web {
        out.push(Arc::new(web_search::WebSearchHandler::with_client(
            cfg,
            client.clone(),
        )));
    }
    if let Some(cfg) = image {
        out.push(Arc::new(
            image_generation::ImageGenerationHandler::with_client(cfg, client),
        ));
    }
    out
}

pub(crate) fn validate_tool_selection(tools: Tools) -> Result<Tools, ToolsBuildError> {
    if tools.has_code_mode_host() {
        return tools.with_builtin_names(std::iter::empty::<Box<str>>());
    }
    let ws = tools.workspace_enabled();
    let names = [
        (ws, StandardTool::ExecCommand.name()),
        (ws, StandardTool::WriteStdin.name()),
        (ws, StandardTool::UpdatePlan.name()),
        (ws, StandardTool::ApplyPatch.name()),
        (ws, StandardTool::ViewImage.name()),
        (tools.web_search_enabled(), "web__run"),
        (tools.image_generation_enabled(), "image_gen__imagegen"),
    ];
    tools.with_builtin_names(names.into_iter().filter_map(|(on, n)| on.then_some(n)))
}

#[doc(hidden)]
pub fn check_full_exec_description_for_sim(headless: bool) -> Result<(), String> {
    let mut config = crate::client::ModelConfig::for_sim(crate::client::Model::Sol62);
    config.headless = headless;
    config.codesign = true;
    let runtime = tool_runtime(Path::new("."), &config, &Tools::default());
    let (specs, _) = crate::__private::try_model_contract(&runtime, "sim")?;
    let desc = specs.iter().find_map(|spec| match spec {
        crate::client::ToolDefinition::Custom {
            name, description, ..
        } if name.as_ref() == "exec" => Some(description.as_ref()),
        _ => None,
    });
    match desc {
        Some(d)
            if d.contains(
                "Send raw JavaScript source text (no JSON, quotes, or markdown fences); no Node, file system, network, or console.",
            ) =>
        {
            Ok(())
        }
        Some(d) => Err(format!(
            "exec description was mutated away from full upstream wording (len={})",
            d.len()
        )),
        None => Err("missing exec tool in default Code Mode runtime".to_owned()),
    }
}
