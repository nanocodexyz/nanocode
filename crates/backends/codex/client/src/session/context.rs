use std::{collections::HashSet, hash::Hash, sync::Arc};

use crate::client::{
    ContentItem, FunctionOutputBody, FunctionOutputContent, MessageRole, ResponseItem,
    ResponseItemId, ToolDefinition, Usage, responses::ResponseHistory,
    tools::valid_tool_image_data_url,
};

use super::compaction;

pub const TOOL_OUTPUT_TOKEN_LIMIT: usize = 12_000;

#[must_use]
pub const fn with_serialization_allowance(tokens: usize) -> usize {
    tokens.saturating_add(tokens.div_ceil(5))
}

const REQUEST_PREFIX_ID_NAMESPACE: nanocode_platform::Uuid =
    nanocode_platform::Uuid::from_u128(0x3e203f80_1cd8_4938_9588_0990bb023db5);
const SYNTHETIC_OUTPUT_ID_NAMESPACE: nanocode_platform::Uuid =
    nanocode_platform::Uuid::from_u128(0x90d38d3e_6a5b_4d52_bfe2_2f1e634bfac4);

#[derive(Clone)]
pub struct ContextManager {
    items: ResponseHistory,
    pub(super) last_token_usage: Option<Usage>,
    pub(super) token_usage_is_estimate: bool,
    pub(super) tool_output_token_limit: usize,
    calls: CallIds<Box<str>>,
}

#[derive(Clone)]
struct CallIds<S> {
    function_calls: HashSet<S>,
    function_outputs: HashSet<S>,
    custom_calls: HashSet<S>,
    custom_outputs: HashSet<S>,
    tool_search_calls: HashSet<S>,
    tool_search_outputs: HashSet<S>,
    non_server_tool_search_outputs: HashSet<S>,
}

impl<S> Default for CallIds<S> {
    fn default() -> Self {
        Self {
            function_calls: HashSet::new(),
            function_outputs: HashSet::new(),
            custom_calls: HashSet::new(),
            custom_outputs: HashSet::new(),
            tool_search_calls: HashSet::new(),
            tool_search_outputs: HashSet::new(),
            non_server_tool_search_outputs: HashSet::new(),
        }
    }
}

impl<S: Eq + Hash> CallIds<S> {
    fn is_balanced(&self) -> bool {
        self.function_calls == self.function_outputs
            && self.custom_calls == self.custom_outputs
            && self.tool_search_calls.is_subset(&self.tool_search_outputs)
            && self
                .non_server_tool_search_outputs
                .is_subset(&self.tool_search_calls)
    }
}

impl CallIds<Box<str>> {
    fn from_items<'a>(items: impl IntoIterator<Item = &'a ResponseItem>) -> Self {
        let mut calls = Self::default();
        for item in items {
            calls.track(item);
        }
        calls
    }

    fn track(&mut self, item: &ResponseItem) {
        match item {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            } => {
                self.function_calls.insert(call_id.clone());
            }
            ResponseItem::FunctionCallOutput { call_id, .. } => {
                self.function_outputs.insert(call_id.clone());
            }
            ResponseItem::CustomToolCall { call_id, .. } => {
                self.custom_calls.insert(call_id.clone());
            }
            ResponseItem::CustomToolCallOutput {
                call_id,
                name: None,
                ..
            } => {
                self.custom_outputs.insert(call_id.clone());
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                ..
            } => {
                self.tool_search_calls.insert(call_id.clone());
            }
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                ..
            } => {
                self.tool_search_outputs.insert(call_id.clone());
                if execution.as_ref() != "server" {
                    self.non_server_tool_search_outputs.insert(call_id.clone());
                }
            }
            _ => {}
        }
    }
}

impl ContextManager {
    #[must_use]
    pub fn new(items: Vec<ResponseItem>) -> Self {
        let mut ctx = Self {
            items: ResponseHistory::default(),
            last_token_usage: None,
            token_usage_is_estimate: false,
            tool_output_token_limit: TOOL_OUTPUT_TOKEN_LIMIT,
            calls: CallIds::default(),
        };
        ctx.record_items(items);
        ctx
    }

    pub(super) fn resume(items: Vec<ResponseItem>, loaded: Option<ResponseHistory>) -> Self {
        let mut ctx = Self::new(Vec::new());
        let len = items.len();
        let truncated = ctx.record(items);
        if let Some(loaded) = loaded
            && !truncated
            && ctx.items.len() == len
            && loaded.len() == len
        {
            ctx.items = loaded;
        }
        ctx
    }

    pub(super) fn try_resume_history(loaded: &ResponseHistory) -> Option<Self> {
        let mut calls = CallIds::default();
        for item in loaded {
            if !is_api_item(item) || item_needs_truncation(item, TOOL_OUTPUT_TOKEN_LIMIT) {
                return None;
            }
            if let ResponseItem::CustomToolCallOutput {
                call_id,
                name: Some(_),
                ..
            } = item
                && !calls.custom_calls.contains(call_id.as_ref())
            {
                return None;
            }
            calls.track(item);
        }
        Some(Self {
            items: loaded.clone(),
            last_token_usage: None,
            token_usage_is_estimate: false,
            tool_output_token_limit: TOOL_OUTPUT_TOKEN_LIMIT,
            calls,
        })
    }

    #[must_use]
    pub fn flattened_items(&self) -> Vec<ResponseItem> {
        self.items.iter().cloned().collect()
    }

    #[must_use]
    pub fn shared_items(&self) -> ResponseHistory {
        self.items.clone()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &ResponseItem> {
        self.items.iter()
    }

    pub fn record_items(&mut self, items: impl IntoIterator<Item = ResponseItem>) {
        self.record(items);
    }

    fn record(&mut self, items: impl IntoIterator<Item = ResponseItem>) -> bool {
        let limit = self.tool_output_token_limit;
        let mut truncated = false;
        for mut item in items.into_iter().filter(is_api_item) {
            truncated |= truncate_tool_output(&mut item, limit);
            if let ResponseItem::CustomToolCallOutput { call_id, name: Some(_), .. } = &item
                && !self.items.iter().any(|i| {
                    matches!(i, ResponseItem::CustomToolCall { call_id: c, .. } if c == call_id)
                })
            {
                continue;
            }
            assign_missing_response_item_id(&mut item);
            self.calls.track(&item);
            if self.token_usage_is_estimate
                && let Some(usage) = &mut self.last_token_usage
            {
                usage.total_tokens = usage
                    .total_tokens
                    .saturating_add(compaction::estimate_item_tokens(&item));
            }
            self.items.push(item);
        }
        truncated
    }

    pub fn trailing(&self, run: impl Fn(&ResponseItem) -> bool) -> usize {
        self.items.iter_rev().take_while(|item| run(item)).count()
    }

    pub fn retain_from(&mut self, start: usize, keep: impl Fn(&ResponseItem) -> bool) {
        let kept: Vec<_> = self
            .items
            .iter_from(start)
            .filter(|i| keep(i))
            .cloned()
            .collect();
        if kept.len() == self.items.len() - start {
            return;
        }
        if self.token_usage_is_estimate
            && let Some(usage) = &mut self.last_token_usage
        {
            let removed = self
                .items
                .iter_from(start)
                .filter(|i| !keep(i))
                .map(compaction::estimate_item_tokens)
                .fold(0, u64::saturating_add);
            usage.total_tokens = usage.total_tokens.saturating_sub(removed);
        }
        self.items.replace_suffix(start, kept);
    }

    pub fn commit_tail(&mut self) {
        self.items.commit_tail();
        if self.calls.is_balanced() {
            self.calls = CallIds::default();
        }
    }

    pub(super) fn replace_invalid_tool_images(&mut self) -> usize {
        if !self.items.iter().any(|i| {
            output_content(i).is_some_and(|c| c.iter().any(|p| invalid_tool_image_msg(p).is_some()))
        }) {
            return 0;
        }
        let mut replaced = 0;
        let mut items = self.flattened_items();
        for item in &mut items {
            if let Some(content) = output_content_mut(item) {
                for part in content {
                    if let Some(text) = invalid_tool_image_msg(part) {
                        *part = FunctionOutputContent::InputText { text: text.into() };
                        replaced += 1;
                    }
                }
            }
        }
        if replaced > 0 {
            self.replace_and_recompute(items, &[]);
        }
        replaced
    }

    pub fn replace_rejected_images(&mut self) -> usize {
        const MSG: &str = "[image omitted after the provider rejected its data]";
        if !self.items.iter().any(|item| match item {
            ResponseItem::Message { content, .. } => content.iter().any(is_msg_image),
            _ => output_content(item).is_some_and(|c| c.iter().any(is_out_image)),
        }) {
            return 0;
        }
        let mut replaced = 0;
        let mut items = self.flattened_items();
        for item in &mut items {
            if let ResponseItem::Message { content, .. } = item {
                for part in content {
                    if is_msg_image(part) {
                        *part = ContentItem::input_text(MSG);
                        replaced += 1;
                    }
                }
            } else if let Some(content) = output_content_mut(item) {
                for part in content {
                    if is_out_image(part) {
                        *part = FunctionOutputContent::InputText { text: MSG.into() };
                        replaced += 1;
                    }
                }
            }
        }
        if replaced > 0 {
            self.replace_and_recompute(items, &[]);
        }
        replaced
    }

    pub fn remove_tool_definition(&mut self, definition: &serde_json::Value) -> usize {
        if !self
            .items
            .iter()
            .any(|i| matches!(i, ResponseItem::ToolSearchOutput { tools, .. } if !tools.is_empty()))
        {
            return 0;
        }
        let mut removed = 0;
        let mut items = self.flattened_items();
        for item in &mut items {
            if let ResponseItem::ToolSearchOutput { tools, .. } = item {
                tools.retain_mut(|tool| {
                    let mut v = tool.as_value().clone();
                    let before = removed;
                    let keep = retain_tool_definition(&mut v, definition, &mut removed);
                    if keep && removed != before {
                        *tool = v.into();
                    }
                    keep
                });
            }
        }
        if removed > 0 {
            self.replace_and_recompute(items, &[]);
        }
        removed
    }

    pub fn replace_and_recompute(&mut self, mut items: Vec<ResponseItem>, prefix: &[ResponseItem]) {
        assign_missing_response_item_ids(&mut items);
        self.items.replace(items);
        let total_tokens = prefix
            .iter()
            .chain(self.items.iter())
            .map(compaction::estimate_item_tokens)
            .fold(0, u64::saturating_add);
        self.last_token_usage = Some(Usage {
            total_tokens,
            ..Usage::default()
        });
        self.token_usage_is_estimate = true;
        self.calls = CallIds::from_items(self.items.iter());
    }

    pub fn update_token_info(&mut self, usage: Option<&Usage>) {
        if let Some(usage) = usage {
            self.last_token_usage = Some(usage.clone());
            self.token_usage_is_estimate = false;
        }
    }

    #[must_use]
    pub fn active_context_tokens(&self, server_reasoning_included: bool) -> u64 {
        let reported = self.last_token_usage.as_ref().map_or(0, |u| u.total_tokens);
        if self.token_usage_is_estimate {
            return reported;
        }
        let mut local_tail = 0_u64;
        let mut saw_model = false;
        for item in self.items.iter_rev() {
            if is_model_generated_item(item) {
                saw_model = true;
                break;
            }
            local_tail = local_tail.saturating_add(compaction::estimate_item_tokens(item));
        }
        if !saw_model {
            local_tail = 0;
        }
        if server_reasoning_included {
            reported.saturating_add(local_tail)
        } else {
            let reasoning = self
                .items
                .iter_rev()
                .position(is_user_turn_boundary)
                .map_or(0, |after| {
                    self.items
                        .reasoning_tokens_before(self.items.len() - 1 - after)
                });
            reported
                .saturating_add(reasoning)
                .saturating_add(local_tail)
        }
    }

    #[must_use]
    pub fn prompt_items(&self) -> ResponseHistory {
        self.prompt_items_with_repair().0
    }

    pub(crate) fn prompt_items_with_repair(&self) -> (ResponseHistory, bool) {
        if self.calls.is_balanced() {
            return (self.items.clone(), false);
        }
        let calls = CallIds::from_items(self.items.iter());
        let mut out = Vec::with_capacity(self.items.len() + 2);
        for item in &self.items {
            match item {
                ResponseItem::FunctionCall { id, call_id, .. }
                | ResponseItem::LocalShellCall {
                    id,
                    call_id: Some(call_id),
                    ..
                } => {
                    out.push(item.clone());
                    if !calls.function_outputs.contains(call_id.as_ref()) {
                        let mut o = ResponseItem::function_call_output(
                            call_id.to_string(),
                            FunctionOutputBody::Text("aborted".into()),
                        );
                        o.set_id(synthetic_output_id("fco", id.as_ref()));
                        out.push(o);
                    }
                }
                ResponseItem::CustomToolCall { id, call_id, .. } => {
                    out.push(item.clone());
                    if !calls.custom_outputs.contains(call_id.as_ref()) {
                        let mut o = ResponseItem::custom_tool_output(
                            call_id.to_string(),
                            None,
                            FunctionOutputBody::Text("aborted".into()),
                        );
                        o.set_id(synthetic_output_id("ctco", id.as_ref()));
                        out.push(o);
                    }
                }
                ResponseItem::FunctionCallOutput { call_id, .. }
                    if !calls.function_calls.contains(call_id.as_ref()) => {}
                ResponseItem::CustomToolCallOutput { call_id, .. }
                    if !calls.custom_calls.contains(call_id.as_ref()) => {}
                ResponseItem::ToolSearchCall {
                    id,
                    call_id: Some(call_id),
                    ..
                } => {
                    out.push(item.clone());
                    if !calls.tool_search_outputs.contains(call_id.as_ref()) {
                        out.push(ResponseItem::ToolSearchOutput {
                            id: synthetic_output_id("tso", id.as_ref()),
                            call_id: Some(call_id.clone()),
                            status: "completed".into(),
                            execution: "client".into(),
                            tools: Vec::new(),
                            internal_chat_message_metadata_passthrough: None,
                        });
                    }
                }
                ResponseItem::ToolSearchOutput {
                    call_id: Some(call_id),
                    execution,
                    ..
                } if execution.as_ref() != "server"
                    && !calls.tool_search_calls.contains(call_id.as_ref()) => {}
                _ => out.push(item.clone()),
            }
        }
        (ResponseHistory::new(out), true)
    }

    pub(crate) fn adopt_prompt_items(&mut self, items: ResponseHistory) {
        if self.token_usage_is_estimate
            && let Some(usage) = &mut self.last_token_usage
        {
            let sum = |h: &ResponseHistory| {
                h.iter()
                    .map(compaction::estimate_item_tokens)
                    .fold(0, u64::saturating_add)
            };
            usage.total_tokens = usage
                .total_tokens
                .saturating_sub(sum(&self.items))
                .saturating_add(sum(&items));
        }
        self.items = items;
        self.calls = CallIds::from_items(self.items.iter());
    }
}

fn output_content(item: &ResponseItem) -> Option<&[FunctionOutputContent]> {
    match item {
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => Some(c),
        _ => None,
    }
}

fn output_content_mut(item: &mut ResponseItem) -> Option<&mut Vec<FunctionOutputContent>> {
    match item {
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => Some(c),
        _ => None,
    }
}

fn is_msg_image(part: &ContentItem) -> bool {
    matches!(
        part,
        ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. }
    )
}

fn is_out_image(part: &FunctionOutputContent) -> bool {
    matches!(
        part,
        FunctionOutputContent::InputImage { .. } | FunctionOutputContent::InputImageFile { .. }
    )
}

fn invalid_tool_image_msg(part: &FunctionOutputContent) -> Option<&'static str> {
    match part {
        FunctionOutputContent::InputImage { image_url, .. }
            if !valid_tool_image_data_url(image_url)
                && !image_url.starts_with("nanocode-blob:") =>
        {
            Some("[image omitted: malformed base64 image data in restored tool output]")
        }
        FunctionOutputContent::InputImageFile { file_id, .. }
            if !crate::client::responses::valid_image_file_id(file_id) =>
        {
            Some("[image omitted: invalid file ID in restored tool output]")
        }
        _ => None,
    }
}

pub fn assign_missing_response_item_ids(items: &mut [ResponseItem]) {
    for item in items {
        assign_missing_response_item_id(item);
    }
}

pub fn assign_missing_response_item_id(item: &mut ResponseItem) {
    if item.id().is_some_and(|id| !id.is_empty()) {
        return;
    }
    if let Some(prefix) = item.id_prefix() {
        item.set_id(Some(ResponseItemId::with_suffix(
            prefix,
            nanocode_platform::uuid_v7(),
        )));
    }
}

struct RequestPrefix {
    cache_lineage: Box<str>,
    items: Arc<[ResponseItem]>,
}

pub fn responses_lite_request_prefix(
    cache_lineage: &str,
    tools: Vec<ToolDefinition>,
    instructions: &str,
) -> Result<[ResponseItem; 2], serde_json::Error> {
    build_request_prefix(
        cache_lineage,
        crate::client::responses::canonicalize_tool_definitions(tools),
        instructions,
    )
}

pub fn shared_request_prefix(
    cache_lineage: &str,
    tools: Vec<ToolDefinition>,
    instructions: &str,
) -> Result<Arc<[ResponseItem]>, serde_json::Error> {
    static LAST: nanocode_sync::SwapOption<RequestPrefix> =
        nanocode_sync::SwapOption::const_empty();
    let canonicalized = crate::client::responses::tool_schemas_canonicalized();
    let tools = crate::client::responses::canonicalize_tool_definitions(tools);
    if canonicalized
        && let Some(last) = LAST.load().as_deref()
        && *last.cache_lineage == *cache_lineage
        && matches!(
            last.items.get(1),
            Some(ResponseItem::Message { content, .. })
                if matches!(&content[..], [ContentItem::InputText { text }] if **text == *instructions)
        )
        && matches!(
            last.items.first(),
            Some(ResponseItem::AdditionalTools { tools: prev, .. }) if *prev == tools
        )
    {
        return Ok(Arc::clone(&last.items));
    }
    let items =
        Arc::<[ResponseItem]>::from(build_request_prefix(cache_lineage, tools, instructions)?);
    if canonicalized {
        LAST.store(Some(Arc::new(RequestPrefix {
            cache_lineage: cache_lineage.into(),
            items: Arc::clone(&items),
        })));
    }
    Ok(items)
}

fn build_request_prefix(
    cache_lineage: &str,
    tools: Vec<ToolDefinition>,
    instructions: &str,
) -> Result<[ResponseItem; 2], serde_json::Error> {
    let ns =
        nanocode_platform::Uuid::new_v5(&REQUEST_PREFIX_ID_NAMESPACE, cache_lineage.as_bytes());
    let tools_id = ResponseItemId::with_suffix(
        "at",
        nanocode_platform::Uuid::new_v5(&ns, &serde_json::to_vec(&tools)?),
    );
    let instructions_id = ResponseItemId::with_suffix(
        "msg",
        nanocode_platform::Uuid::new_v5(&ns, instructions.as_bytes()),
    );
    let mut tools_item = ResponseItem::additional_tools(tools);
    tools_item.set_id(Some(tools_id));
    let mut inst_item = ResponseItem::message(
        MessageRole::Developer,
        [ContentItem::InputText {
            text: instructions.into(),
        }],
    );
    inst_item.set_id(Some(instructions_id));
    Ok([tools_item, inst_item])
}

fn retain_tool_definition(
    tool: &mut serde_json::Value,
    rejected: &serde_json::Value,
    removed: &mut usize,
) -> bool {
    if tool == rejected {
        *removed += 1;
        return false;
    }
    if tool["type"] == "namespace"
        && let Some(children) = tool
            .get_mut("tools")
            .and_then(serde_json::Value::as_array_mut)
    {
        let before = *removed;
        children.retain_mut(|c| retain_tool_definition(c, rejected, removed));
        if *removed != before && children.is_empty() {
            return false;
        }
    }
    true
}

fn synthetic_id(prefix: &str, name: &str) -> ResponseItemId {
    let key = format!("{prefix}:{name}");
    ResponseItemId::with_suffix(
        prefix,
        nanocode_platform::Uuid::new_v5(&SYNTHETIC_OUTPUT_ID_NAMESPACE, key.as_bytes()),
    )
}

fn synthetic_output_id(prefix: &str, source_id: Option<&ResponseItemId>) -> Option<ResponseItemId> {
    let id = source_id.filter(|id| !id.is_empty())?;
    Some(synthetic_id(prefix, id.as_str()))
}

#[must_use]
pub fn folded_item(mut item: ResponseItem, token_limit: usize, name: &str) -> Option<ResponseItem> {
    if !is_api_item(&item) {
        return None;
    }
    truncate_tool_output(&mut item, token_limit);
    if !item.id().is_some_and(|id| !id.is_empty())
        && let Some(prefix) = item.id_prefix()
    {
        item.set_id(Some(synthetic_id(prefix, name)));
    }
    Some(item)
}

#[must_use]
pub fn has_well_formed_tool_calls(items: &[ResponseItem]) -> bool {
    has_well_formed_tool_calls_iter(items.iter())
}

pub(super) fn has_well_formed_tool_calls_iter<'a>(
    items: impl IntoIterator<Item = &'a ResponseItem>,
) -> bool {
    let mut c: CallIds<&'a str> = CallIds::default();
    for item in items {
        let valid = match item {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            } => c.function_calls.insert(call_id.as_ref()),
            ResponseItem::FunctionCallOutput { call_id, .. } => {
                c.function_calls.contains(call_id.as_ref())
                    && c.function_outputs.insert(call_id.as_ref())
            }
            ResponseItem::CustomToolCall { call_id, .. } => c.custom_calls.insert(call_id.as_ref()),
            ResponseItem::CustomToolCallOutput { call_id, name, .. } => {
                c.custom_calls.contains(call_id.as_ref())
                    && (name.is_some() || c.custom_outputs.insert(call_id.as_ref()))
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                ..
            } => c.tool_search_calls.insert(call_id.as_ref()),
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                ..
            } => {
                c.tool_search_outputs.insert(call_id.as_ref());
                execution.as_ref() == "server"
                    || c.non_server_tool_search_outputs.insert(call_id.as_ref())
            }
            _ => true,
        };
        if !valid {
            return false;
        }
    }
    c.is_balanced()
}

const fn is_model_generated_item(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::Message {
            role: MessageRole::Assistant,
            ..
        } | ResponseItem::Reasoning { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ContextCompaction { .. }
    )
}

fn is_user_turn_boundary(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::AgentMessage { .. } => true,
        ResponseItem::Message {
            role: MessageRole::Assistant,
            content,
            ..
        } => is_inter_agent_instruction_content(content),
        _ => item.is_user_message() && !is_contextual_user_message(item),
    }
}

fn is_inter_agent_instruction_content(content: &[ContentItem]) -> bool {
    #[derive(serde::Deserialize)]
    struct Meta {
        #[serde(rename = "turn_id")]
        _turn_id: Option<String>,
        #[serde(rename = "create_time")]
        _create_time: Option<serde_json::Number>,
    }
    #[derive(serde::Deserialize)]
    struct Instruction {
        author: String,
        recipient: String,
        #[serde(default)]
        other_recipients: Vec<String>,
        #[serde(rename = "content")]
        _content: String,
        #[serde(rename = "trigger_turn")]
        _trigger_turn: bool,
        #[serde(rename = "id")]
        _id: Option<String>,
        #[serde(rename = "encrypted_content")]
        _encrypted_content: Option<String>,
        #[serde(rename = "internal_chat_message_metadata_passthrough")]
        _metadata: Option<Meta>,
    }
    let valid = |path: &str| {
        matches!(path, "/root" | "/morpheus")
            || path.strip_prefix("/root/").is_some_and(|s| {
                s.split('/').all(|seg| {
                    !seg.is_empty()
                        && seg != "root"
                        && seg
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                })
            })
    };
    let [ContentItem::InputText { text } | ContentItem::OutputText { text, .. }] = content else {
        return false;
    };
    serde_json::from_str::<Instruction>(text).is_ok_and(|i| {
        valid(&i.author) && valid(&i.recipient) && i.other_recipients.iter().all(|p| valid(p))
    })
}

fn has_marked_input_text(content: &[ContentItem], include_aborted: bool) -> bool {
    content.iter().any(|part| {
        let ContentItem::InputText { text } = part else {
            return false;
        };
        let t = text.trim();
        let marked = |start: &str, end: &str| {
            t.get(..start.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(start))
                && t.get(t.len().saturating_sub(end.len())..)
                    .is_some_and(|s| s.eq_ignore_ascii_case(end))
        };
        marked("# AGENTS.md instructions", "</INSTRUCTIONS>")
            || marked("<environment_context>", "</environment_context>")
            || (include_aborted && marked("<turn_aborted>", "</turn_aborted>"))
    })
}

#[must_use]
pub fn is_contextual_user_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { content, .. } if has_marked_input_text(content, true))
}

pub(crate) fn is_canonical_context_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message {
            role: MessageRole::Developer,
            ..
        } => true,
        ResponseItem::Message {
            role: MessageRole::User,
            content,
            ..
        } => has_marked_input_text(content, false),
        _ => false,
    }
}

const fn is_api_item(item: &ResponseItem) -> bool {
    !matches!(
        item,
        ResponseItem::CompactionTrigger {} | ResponseItem::Other(_)
    )
}

fn item_needs_truncation(item: &ResponseItem, limit: usize) -> bool {
    let (ResponseItem::FunctionCallOutput { output, .. }
    | ResponseItem::CustomToolCallOutput { output, .. }) = item
    else {
        return false;
    };
    match output {
        FunctionOutputBody::Text(text) => {
            !text.is_empty() && (limit == 0 || text.len() > limit.saturating_mul(4))
        }
        FunctionOutputBody::Content(content) => {
            let mut remaining = limit;
            for part in content {
                match part {
                    FunctionOutputContent::InputText { text } => {
                        let tokens = text.len().div_ceil(4);
                        if remaining == 0 || tokens > remaining {
                            return true;
                        }
                        remaining -= tokens;
                    }
                    FunctionOutputContent::InputAudio { .. } => return true,
                    _ => {}
                }
            }
            false
        }
    }
}

fn truncate_tool_output(item: &mut ResponseItem, limit: usize) -> bool {
    let (ResponseItem::FunctionCallOutput { output, .. }
    | ResponseItem::CustomToolCallOutput { output, .. }) = item
    else {
        return false;
    };
    match output {
        FunctionOutputBody::Text(text) => {
            if text.is_empty() || (limit > 0 && text.len() <= limit.saturating_mul(4)) {
                return false;
            }
            let truncated = compaction::truncate_middle_with_token_budget(text, limit);
            let changed = *truncated != **text;
            if changed {
                *text = Arc::from(truncated);
            }
            changed
        }
        FunctionOutputBody::Content(content) => truncate_output_content(content, limit),
    }
}

fn omitted_marker(omitted: usize) -> String {
    format!("[omitted {omitted} text items ...]")
}

#[must_use]
pub fn truncated_output(
    output: &FunctionOutputBody,
    token_limit: usize,
) -> Option<FunctionOutputBody> {
    let mut item = ResponseItem::function_call_output(String::new(), output.clone());
    if !truncate_tool_output(&mut item, token_limit) {
        return None;
    }
    if truncate_tool_output(&mut item.clone(), token_limit) {
        return None;
    }
    match item {
        ResponseItem::FunctionCallOutput { output, .. } => Some(output),
        _ => None,
    }
}

fn truncate_output_content(items: &mut Vec<FunctionOutputContent>, limit: usize) -> bool {
    let earlier = match items.last() {
        Some(FunctionOutputContent::InputText { text }) => text
            .strip_prefix("[omitted ")
            .and_then(|r| r.strip_suffix(" text items ...]"))
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n > 0 && **text == *omitted_marker(n))
            .inspect(|_| {
                items.pop();
            })
            .unwrap_or(0),
        _ => 0,
    };
    let mut remaining = limit;
    let mut omitted_text = 0usize;
    let mut truncated = false;
    let mut out = Vec::with_capacity(items.len());
    for mut item in std::mem::take(items) {
        match &mut item {
            FunctionOutputContent::InputText { text } => {
                if remaining == 0 {
                    omitted_text += 1;
                    continue;
                }
                let tokens = text.len().div_ceil(4);
                if tokens <= remaining {
                    remaining -= tokens;
                    out.push(item);
                } else {
                    *text = compaction::truncate_middle_with_token_budget(text, remaining)
                        .into_boxed_str();
                    truncated = true;
                    if text.is_empty() || text.len().div_ceil(4) > remaining {
                        omitted_text += 1;
                    } else {
                        out.push(item);
                    }
                    remaining = 0;
                }
            }
            FunctionOutputContent::InputAudio { .. } => truncated = true,
            _ => out.push(item),
        }
    }
    let omitted = earlier + omitted_text;
    if omitted > 0 {
        out.push(FunctionOutputContent::InputText {
            text: omitted_marker(omitted).into_boxed_str(),
        });
    }
    *items = out;
    truncated || omitted_text > 0
}
