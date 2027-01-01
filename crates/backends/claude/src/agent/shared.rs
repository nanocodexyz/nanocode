use super::*;
use crate::claude_tools::reply;
use nanocode_tool_host::{Tool, ToolContext, ToolInput};
use serde_json::value::RawValue;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub(super) fn bridge<T: Tool>(tool: T) -> Result<(ToolDefinition, Handler)> {
    bridge_shared(Arc::new(tool))
}
pub(super) fn bridge_shared(tool: Arc<dyn Tool>) -> Result<(ToolDefinition, Handler)> {
    let def = tool.definition();
    let Some(input_schema) = def.parameters().cloned() else {
        let name = def.name();
        let msg = format!("Claude can only call function tools; `{name}` is not one");
        return Err(NanocodeError::InvalidRequest(msg));
    };
    let definition = ToolDefinition {
        name: def.name().to_owned(),
        description: def.description().into(),
        input_schema,
        strict: None,
        defer_loading: false,
        cache_control: None,
    };
    let handler: Handler = Arc::new(move |input, inv| {
        let tool = Arc::clone(&tool);
        Box::pin(async move {
            let raw = serde_json::value::to_raw_value(&input).map_err(err)?;
            let ctx = ToolContext::new(&inv.model, &inv.session_id, &inv.call_id, &[], usize::MAX)
                .with_root_session_id(Some(&inv.root_session_id))
                .with_turn_id(Some(&inv.turn_id))
                .with_host_context(inv.host_context.as_deref())
                .with_instruction_revision(inv.instruction_revision);
            let res = tool.execute(ToolInput::Function(raw), ctx).await;
            let out = res.map_err(err)?.into_wire().map_err(err)?;
            let dec =
                |v: Option<Box<RawValue>>| v.map(|x| serde_json::from_str(x.get())).transpose();
            let (meta, structured) = (
                dec(out.metadata).map_err(err)?,
                dec(out.structured_result).map_err(err)?,
            );
            Ok(reply(out.output, out.success, meta, structured))
        })
    });
    Ok((definition, handler))
}
