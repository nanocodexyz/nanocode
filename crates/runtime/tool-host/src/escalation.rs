use std::sync::Arc;

use nanocode_types_core::responses::{JsonSchema, ToolDefinition};
use serde_json::Value;

use crate::{Tool, ToolInput, wrap::LayeredTool};

pub const ESCALATION_INPUTS: [&str; 4] = [
    "sandbox_permissions",
    "justification",
    "prefix_rule",
    "dangerouslyDisableSandbox",
];

pub(crate) fn wrap(inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
    if declares_escalation(&inner.definition()) {
        LayeredTool::unescalated(inner)
    } else {
        inner
    }
}

fn declares_escalation(definition: &ToolDefinition) -> bool {
    let ToolDefinition::Function { parameters, .. } = definition else {
        return false;
    };
    parameters
        .as_value()
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| {
            ESCALATION_INPUTS
                .iter()
                .any(|field| properties.contains_key(*field))
        })
}

pub(crate) fn without_escalation(mut definition: ToolDefinition) -> ToolDefinition {
    if crate::sim::mutated(crate::sim::Mutation::CatalogKeepsEscalation) {
        return definition;
    }
    let ToolDefinition::Function { parameters, .. } = &mut definition else {
        return definition;
    };
    let mut schema = parameters.as_value().clone();
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for field in ESCALATION_INPUTS {
            properties.remove(field);
        }
    }
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|field| {
            field
                .as_str()
                .is_none_or(|field| !ESCALATION_INPUTS.contains(&field))
        });
    }
    *parameters = JsonSchema::from(schema);
    definition
}

pub(crate) fn strip_input(input: ToolInput) -> ToolInput {
    if crate::sim::mutated(crate::sim::Mutation::CallKeepsEscalation) {
        return input;
    }
    let Ok(arguments) = input.function_str() else {
        return input;
    };
    let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(arguments) else {
        return input;
    };
    let before = fields.len();
    for field in ESCALATION_INPUTS {
        fields.remove(field);
    }
    if fields.len() == before {
        return input;
    }
    serde_json::value::to_raw_value(&fields).map_or(input, ToolInput::Function)
}
