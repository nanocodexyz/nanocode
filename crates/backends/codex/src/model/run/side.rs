use std::collections::HashSet;

use super::*;
use crate::client::responses::StrictJsonSchema;
use nanocode_agent_core::{SideAnswer, backend::side_question_prompt, title};

const RUNNING_TOOL_OUTPUT: &str =
    "This tool call is still running in the main conversation; its result is not available yet.";

fn running_outputs(history: &[ResponseItem]) -> Vec<ResponseItem> {
    let answered: HashSet<&str> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCallOutput { call_id, .. }
            | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id.as_ref()),
            _ => None,
        })
        .collect();
    let body = || FunctionOutputBody::Text(RUNNING_TOOL_OUTPUT.into());
    history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            } if !answered.contains(call_id.as_ref()) => Some(ResponseItem::function_call_output(
                call_id.to_string(),
                body(),
            )),
            ResponseItem::CustomToolCall { call_id, name, .. }
                if !answered.contains(call_id.as_ref()) =>
            {
                Some(ResponseItem::custom_tool_output(
                    call_id.to_string(),
                    Some(name.to_string()),
                    body(),
                ))
            }
            _ => None,
        })
        .collect()
}

pub(crate) async fn generate_title(
    mut config: ModelConfig,
    connect: impl FnOnce(Arc<ModelConfig>) -> ResponsesClientBox,
    provider_session_id: &str,
    model: Model,
    thinking: Thinking,
    content: &str,
) -> Result<Option<String>> {
    let Some(input) = title::input(content) else {
        return Ok(None);
    };
    let thinking = if mutated(Mutation::TitleThinkingIgnored) {
        model.default_thinking()
    } else {
        thinking
    };
    config.retarget(model);
    config.strict_json_schema = Some(StrictJsonSchema::new("session_title", title::schema()));
    let (events, _rx) = EventSink::channel(provider_session_id.to_owned());
    let profile = request_profile(
        provider_session_id,
        provider_session_id,
        Vec::new(),
        title::INSTRUCTIONS,
    )?;
    let factory =
        ResponsesAttemptFactory::new(profile, events, Arc::new(TransportStats::default()));
    let history = ManagedSessionState::new(vec![ResponseItem::message(
        MessageRole::User,
        [ContentItem::input_text(input)],
    )])
    .generation_request();
    let ResponsesOutput::Generation(resp) = connect(Arc::new(config))
        .execute(factory.generation(1, &history, model, thinking, ServiceTier::Standard))
        .await?
        .into_output()
    else {
        return Err(NanocodeError::InvalidAttemptState {
            detail: "a session title returned a non-generation response",
        });
    };
    Ok(resp.final_message.as_deref().and_then(title::parse))
}

impl ModelCheckpoint {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn side_question(
        &self,
        config: &ModelConfig,
        images: &ImageHistory,
        mut client: ResponsesClientBox,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        thread_id: &str,
        question: &str,
    ) -> Result<SideAnswer> {
        let (events, _rx) = EventSink::channel(thread_id.to_owned());
        let profile = RequestProfile::new(
            self.provider_session_id.to_string(),
            self.prompt_cache_key.to_string(),
            Arc::clone(&self.request_prefix),
        )
        .with_thread_id(thread_id);
        let factory =
            ResponsesAttemptFactory::new(profile, events, Arc::new(TransportStats::default()));
        let mut conv = self.conversation.clone();
        conv.managed.reset_for_full_request();
        let running = running_outputs(&conv.managed.flattened_history());
        conv.managed.append_client(running);
        conv.managed
            .append_client([context_notice(&side_question_prompt(question))]);
        let history = sent_history(&conv.managed.generation_request(), model, config);
        let effort = conv.reasoning.request_effort(
            model,
            thinking,
            config.supports_reasoning_effort_updates(model),
        );
        let req = factory.generation(
            1,
            &inline_images(images, history).await?,
            model,
            effort,
            service_tier,
        );
        let ResponsesOutput::Generation(resp) = client.execute(req).await?.into_output() else {
            return Err(NanocodeError::InvalidAttemptState {
                detail: "side question returned a non-generation response",
            });
        };
        let text = resp
            .final_message
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                NanocodeError::InvalidRequest(if resp.code_calls.is_empty() {
                    "the side question response contained no text".into()
                } else {
                    "the side question response called a tool instead of answering directly".into()
                })
            })?;
        let mut stats = RunStats::default();
        if let Some(usage) = &resp.usage {
            stats
                .usage
                .add(usage, model, service_tier.served(resp.service_tier));
        }
        Ok(SideAnswer::new(text, Some(stats.turn_usage())))
    }
}
