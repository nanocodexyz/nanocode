use super::*;
use nanocode_agent_core::title;

impl State {
    pub(super) async fn generate_title(
        &self,
        content: String,
        model: ModelSelection,
    ) -> Result<Option<String>> {
        let Some(input) = title::input(&content) else {
            return Ok(None);
        };
        let Some(max_tokens) = model_max_tokens(&model.model).or(self.max_tokens) else {
            let msg = format!("unknown output limit for the title model {}", model.model);
            return Err(NanocodeError::InvalidRequest(msg));
        };
        let failed = |s| provider_error(format!("session title {s} failed"));
        let msg = vec![Message::text(Role::User, input)];
        let sys = title::INSTRUCTIONS.into();
        let fut = side::run_aside(
            &self.client,
            &self.session_id,
            model.model,
            max_tokens,
            sys,
            msg,
            |r| {
                let format = Some(json!({"type": "json_schema", "schema": title::schema()}));
                r.output_config = Some(crate::OutputConfig {
                    effort: None,
                    format,
                });
                r.thinking = Some(json!({"type": "disabled"}));
            },
        );
        let response = fut
            .await
            .map_err(provider_error)?
            .ok_or_else(|| failed("stream"))?;
        if response.stop_reason != Some(StopReason::EndTurn) {
            return Err(failed("response"));
        }
        Ok(title::parse(&side::text_content(&response.content)))
    }
}
