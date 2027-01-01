use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use crate::client::{
    auth::{OpenAiAuth, OpenAiAuthSnapshot},
    responses::{ContentItem, MessageRole, ResponseItem},
};
use nanocode_platform::{sleep, timeout};
use nanocode_tools::{ToolCallFuture, ToolDefinition};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    HttpRequestFailure, Tool, ToolContext, ToolInput, ToolOutput, ToolResult, WebSearchConfig,
    web_search_host::{DESCRIPTION, SearchCommands, commands_schema},
};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const TOOL_TIMEOUT: Duration = Duration::from_secs(45);
const RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Deserialize)]
struct SearchResponse {
    output: String,
    #[serde(default)]
    results: Option<Vec<Value>>,
}

pub struct WebSearchHandler {
    client: nanocode_http::Client,
    endpoint: String,
    auth: OpenAiAuth,
    http_layer: Option<Arc<dyn nanocode_http::layer::Layer>>,
}

impl WebSearchHandler {
    pub fn with_client(config: WebSearchConfig, client: nanocode_http::Client) -> Self {
        Self {
            client,
            endpoint: config.endpoint,
            auth: config.auth,
            http_layer: config.http_layer,
        }
    }

    async fn run_inner(&self, input: &str, context: ToolContext<'_>) -> ToolOutput {
        let commands: SearchCommands = if input.trim().is_empty() {
            SearchCommands::default()
        } else {
            match serde_json::from_str(input) {
                Ok(c) => c,
                Err(e) => {
                    return ToolOutput::error(format!("failed to parse web.run arguments: {e}"));
                }
            }
        };
        let mut req = json!({
            "id": context.session_id(),
            "model": context.model(),
            "commands": commands,
            "settings": { "allowed_callers": ["direct"], "external_web_access": true },
        });
        if let Some(history) = recent_input(context.history()) {
            req["input"] = json!(history);
        }
        if context.output_token_budget() != usize::MAX {
            req["max_output_tokens"] =
                json!(u64::try_from(context.output_token_budget()).unwrap_or(u64::MAX));
        }
        match self.search(&req).await {
            Ok(resp) => {
                let out = ToolOutput::text(resp.output);
                match resp.results {
                    Some(r) => out.with_metadata(json!({ "results": r })),
                    None => out,
                }
            }
            Err(err) => ToolOutput::error(err),
        }
    }

    async fn search(&self, request: &Value) -> Result<SearchResponse, String> {
        for attempt in 1..=2 {
            let (status, body) = match self.send(request).await {
                Ok(r) => r,
                Err(e) if e.retryable && attempt < 2 => {
                    sleep(RETRY_DELAY).await;
                    continue;
                }
                Err(e) => return Err(e.message),
            };
            if status.is_server_error() && attempt < 2 {
                sleep(RETRY_DELAY).await;
                continue;
            }
            if !status.is_success() {
                let text = String::from_utf8_lossy(&body);
                let end = text.floor_char_boundary(4_096);
                let suffix = if end < text.len() { "…" } else { "" };
                return Err(format!(
                    "standalone web search returned HTTP {status}: {}{suffix}",
                    &text[..end]
                ));
            }
            return serde_json::from_slice(&body)
                .map_err(|e| format!("failed to decode standalone web search response: {e}"));
        }
        Err("standalone web search exhausted its retry attempts".to_owned())
    }

    async fn send(
        &self,
        request: &Value,
    ) -> Result<(nanocode_http::StatusCode, Vec<u8>), HttpRequestFailure> {
        let (mut resp, used) = super::send_authorized_json(
            &self.client,
            self.http_layer.as_deref(),
            &self.auth,
            &self.endpoint,
            request,
            "standalone web search request failed",
        )
        .await?;
        let status = resp.status();
        let too_large = || HttpRequestFailure {
            message: format!(
                "standalone web search response exceeded the {MAX_RESPONSE_BYTES}-byte limit"
            ),
            retryable: status.is_server_error(),
        };
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| HttpRequestFailure {
            message: format!("failed to read standalone web search response: {e}"),
            retryable: true,
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok((
            status,
            if status.is_success() {
                body
            } else {
                redact_credentials(body, &used)
            },
        ))
    }
}

impl Tool for WebSearchHandler {
    fn definition(&self) -> ToolDefinition {
        static DEF: LazyLock<ToolDefinition> =
            LazyLock::new(|| ToolDefinition::function("web__run", DESCRIPTION, commands_schema()));
        DEF.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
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
            Ok(timeout(TOOL_TIMEOUT, self.run_inner(input.get(), context))
                .await
                .unwrap_or_else(|_| {
                    ToolOutput::error(format!(
                        "standalone web search timed out after {} seconds",
                        TOOL_TIMEOUT.as_secs()
                    ))
                }))
        })
    }
}

fn redact_credentials(body: Vec<u8>, used: &[OpenAiAuthSnapshot]) -> Vec<u8> {
    let text = String::from_utf8_lossy(&body);
    if !used
        .iter()
        .any(|a| a.sends_bearer() && text.contains(a.bearer()))
    {
        return body;
    }
    let mut text = text.into_owned();
    for auth in used.iter().filter(|a| a.sends_bearer()) {
        text = text.replace(auth.bearer(), "[redacted]");
    }
    text.into_bytes()
}

fn recent_input(history: &[ResponseItem]) -> Option<Vec<ResponseItem>> {
    let mut msgs: Vec<ResponseItem> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::Message {
                role: MessageRole::Assistant,
                ..
            } => {
                let mut m = item.clone();
                m.strip_id();
                Some(m)
            }
            ResponseItem::Message {
                role: MessageRole::User,
                ..
            } => {
                let mut m = item.clone();
                let ResponseItem::Message { id, content, .. } = &mut m else {
                    return None;
                };
                content.retain(|p| matches!(p, ContentItem::InputText { .. }));
                let only_ctx = content.iter().all(|p| {
                    matches!(p, ContentItem::InputText { text } if {
                        let t = text.trim_start();
                        t.starts_with("# AGENTS.md instructions for ") || t.starts_with("<environment_context>")
                    })
                });
                let keep = !content.is_empty() && !only_ctx;
                if keep {
                    *id = None;
                    Some(m)
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    let latest_user = msgs.iter().rposition(ResponseItem::is_user_message)?;
    msgs.truncate(latest_user + 1);
    let first = msgs
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.is_user_message())
        .take(2)
        .last()
        .map_or(latest_user, |(i, _)| i);
    msgs.drain(..first);
    let mut rem = 1_000usize;
    let approx = |b: usize| b.saturating_add(3) / 4;
    msgs.retain_mut(|msg| {
        let ResponseItem::Message {
            role: MessageRole::Assistant,
            content,
            ..
        } = msg
        else {
            return true;
        };
        content.retain_mut(|part| {
            let (ContentItem::OutputText { text, .. } | ContentItem::Refusal { refusal: text }) =
                part
            else {
                return true;
            };
            if rem == 0 {
                return false;
            }
            let tokens = approx(text.len());
            if tokens <= rem {
                rem -= tokens;
                return true;
            }
            let max_bytes = rem.saturating_mul(4);
            let left = text.floor_char_boundary(max_bytes / 2);
            let right = text
                .ceil_char_boundary(text.len().saturating_sub(max_bytes - max_bytes / 2))
                .max(left);
            *text = format!(
                "{}…{} tokens truncated…{}",
                &text[..left],
                approx(right.saturating_sub(left)),
                &text[right..]
            )
            .into_boxed_str();
            rem = 0;
            true
        });
        !content.is_empty()
    });
    (!msgs.is_empty()).then_some(msgs)
}
