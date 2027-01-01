use super::*;
use crate::{FrozenWireProfile, MessageResponse};
use nanocode_agent_core::backend::{TranscriptBuilder, side_question_prompt};
use nanocode_agent_core::{SideAnswer, input::PromptMessage};

pub(super) type SideRequest = (MessagesRequest, Option<FrozenWireProfile>);

const RUNNING: &str =
    "This tool call is still running in the main conversation; its result is not available yet.";
const PENDING: &str = "<system-reminder>The user message above is still being handled by the main agent. Do not answer it or act on it here; only answer the side question below.</system-reminder>";

pub(super) async fn run_aside(
    client: &ClaudeClient,
    session_id: &str,
    model: String,
    max_tokens: u32,
    system: Value,
    messages: Vec<Message>,
    patch: impl FnOnce(&mut MessagesRequest),
) -> std::result::Result<Option<MessageResponse>, ClaudeError> {
    let mut req = MessagesRequest {
        model,
        max_tokens,
        cache_control: None,
        output_config: None,
        speed: None,
        effort_updates: false,
        thinking: None,
        context_management: None,
        compaction: None,
        diagnostics: None,
        tool_choice: None,
        system: Some(Arc::new(system)),
        messages,
        container: None,
        tools: Vec::new(),
    };
    patch(&mut req);
    client.prepare_request(&mut req);
    let mut stream = client.stream(&req).await?;
    let Some(first) = stream.next().await.transpose()? else {
        return Ok(None);
    };
    let response = collect_stream(first, stream).await?;
    spend_aside(session_id, &req.model, &response.usage);
    Ok(Some(response))
}
pub(super) fn text_content(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}
pub(super) fn claude_transcript(messages: &[HistoryMessage]) -> Vec<PromptMessage> {
    use ContentBlock::*;
    let mut tr = TranscriptBuilder::default();
    let mut tools = HashMap::new();
    let push = |t: &mut TranscriptBuilder, role, s: &str| match role {
        Role::User => t.user(s),
        Role::Assistant => t.assistant(s),
        Role::System => {}
    };
    for message in messages {
        let role = message.role();
        for block in &message.view().content {
            match block {
                Text { text, .. } => push(&mut tr, role, text),
                ToolUse {
                    id, name, input, ..
                } => {
                    tools.insert(id.clone(), name.clone());
                    tr.tool_call(name, &input.to_string());
                }
                ToolResult {
                    tool_use_id: id,
                    content,
                    ..
                } => {
                    let body = match content {
                        ToolResultContent::Text(t) => t.clone(),
                        ToolResultContent::Blocks(bs) => bs
                            .iter()
                            .map(|b| match b["type"].as_str() {
                                Some("text") => b["text"].as_str().unwrap_or("").to_owned(),
                                Some("image") => "[image]".to_owned(),
                                _ => b.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    };
                    tr.tool_result(tools.get(id).map_or(id.as_str(), String::as_str), &body);
                }
                Thinking { .. } | RedactedThinking { .. } => {}
                Image { .. } => push(&mut tr, role, "[image]"),
                Document { .. } => push(&mut tr, role, "[document]"),
                other => {
                    let s = serde_json::to_string(other).unwrap_or_default();
                    push(&mut tr, role, &s);
                }
            }
        }
    }
    tr.finish()
}
fn side_messages(mut messages: Vec<HistoryMessage>, question: &str) -> Vec<HistoryMessage> {
    let text = ContentBlock::text(side_question_prompt(question));
    if let Some(m) = messages.last_mut().filter(|m| m.role() == Role::User) {
        let mut m = m.make_mut();
        let all_res = m
            .content
            .iter()
            .all(|b| matches!(b, ContentBlock::ToolResult { .. }));
        if !all_res {
            m.content.push(ContentBlock::text(PENDING));
        }
        m.content.push(text);
    } else {
        let mut content = Vec::new();
        if let Some(m) = messages.last().filter(|m| m.role() == Role::Assistant) {
            for b in &m.view().content {
                if let ContentBlock::ToolUse { id, .. } = b {
                    content.push(ContentBlock::tool_result(id, RUNNING, false));
                }
            }
        }
        content.push(text);
        messages.push(Message::tool_results(content).into());
    }
    messages
}
impl State {
    pub(super) async fn transcript(&self) -> Result<Vec<PromptMessage>> {
        if self.life.stopped() {
            return Err(NanocodeError::AgentStopped);
        }
        let msgs = self.latest_boundary().await?.conversation.packed_messages();
        Ok(claude_transcript(&msgs))
    }
    pub(super) fn clear_side_view(&self) {
        self.keep_side_spare(self.side_view.set(None));
    }
    pub(super) fn publish_side_view(
        &self,
        pending: &history::History,
        assistant: Option<&HistoryMessage>,
    ) {
        let mut spares = self.side_spares.take().unwrap_or_default();
        let spare = spares.pop();
        self.side_spares.put(spares);
        let mut view = spare
            .and_then(|s| Arc::try_unwrap(s).ok())
            .unwrap_or_default();
        view.refill(pending);
        view.extend(assistant.cloned());
        assert_eq!(view.len(), pending.len() + usize::from(assistant.is_some()));
        self.keep_side_spare(self.side_view.set(Some(Arc::new(view))));
    }
    fn keep_side_spare(&self, previous: Arc<Option<Arc<history::History>>>) {
        if let Some(view) = Arc::try_unwrap(previous).ok().flatten() {
            let mut spares = self.side_spares.take().unwrap_or_default();
            spares.push(view);
            self.side_spares.put(spares);
        }
    }
    pub(super) fn publish_side_request(
        &self,
        template: &MessagesRequest,
        wire_profile: Option<&FrozenWireProfile>,
    ) {
        let same = self.side_request.read(|l| {
            l.as_ref()
                .is_some_and(|l| l.0 == *template && l.1.as_ref() == wire_profile)
        });
        if !same {
            let entry = Arc::new((template.clone(), wire_profile.cloned()));
            self.side_request.set(Some(entry));
        }
    }
    pub(super) async fn side_question(&self, question: String) -> Result<SideAnswer> {
        if self.life.stopped() {
            return Err(NanocodeError::AgentStopped);
        }
        let live = self
            .conversation
            .busy()
            .then(|| Option::clone(&self.side_view.get()))
            .flatten();
        let transcript = match live {
            Some(m) => m.to_vec(),
            None => self
                .latest_boundary()
                .await?
                .conversation
                .packed_messages()
                .into_vec(),
        };
        let (mut template, wp) = match Option::clone(&self.side_request.get()) {
            Some(latest) => SideRequest::clone(&latest),
            None => {
                let t = self.request_template(self.speed(), EffortPin::Unpinned);
                let wp = self.client.freeze_wire_profile(t.cache_control.is_some());
                (t, Some(wp))
            }
        };
        let bp = crate::cache_tail(&transcript);
        let mut messages = side_messages(transcript, &question);
        if let (Some(control), Some((msg, blk))) = (template.cache_control.clone(), bp) {
            let prof = wp
                .as_ref()
                .map_or_else(|| self.client.wire_profile(), FrozenWireProfile::view);
            let sub = prof.uses_subscription()
                && !crate::openai_responses::is_openai_model(&template.model);
            template
                .cache_system_prefix_for(&messages, sub)
                .map_err(provider_error)?;
            template.cache_control = None;
            messages[msg].make_mut().content[blk]
                .set_cache_control(&control)
                .map_err(provider_error)?;
        }
        let ctx = ResponseContext {
            origin: self.host_context.clone(),
            disable_tools: false,
            force_text: false,
            container: None,
            previous_message_id: None,
            template: Some(&template),
            wire_profile: wp.as_ref(),
            effect: None,
            journal: None,
            threaded: false,
            preempt: None,
            stamp: None,
        };
        let res = self
            .response(&messages, None, &Cancellation::default(), None, 0, ctx)
            .await;
        let res = res.map_err(|f| f.error)?.message;
        let text = text_content(&res.content);
        if text.trim().is_empty() {
            let tool = res
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
            return Err(provider_error(if tool {
                "the side question response called a tool instead of answering directly"
            } else {
                "the side question response contained no text"
            }));
        }
        Ok(SideAnswer::new(text, Some(turn_usage(&res.usage))))
    }
}
