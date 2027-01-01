use std::{borrow::Cow, sync::Arc, time::Duration};

use nanocode_tool_contracts::ToolDefinition;
use nanocode_types_core::responses::CustomToolFormat;
use serde_json::{Value, json};

use crate::code_mode_description as description;

const GRAMMAR: &str = r"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
";

struct ExecSpec {
    definitions: Vec<ToolDefinition>,
    provider_summaries: Vec<(String, String)>,
    flags: (bool, bool, bool, bool, bool),
    layout: description::ExecLayout,
    spec: ToolDefinition,
}

pub fn exec_spec(
    definitions: &[ToolDefinition],
    provider_summaries: &[(String, String)],
    has_deferred_tools: bool,
    code_mode_only: bool,
    compact: bool,
) -> ToolDefinition {
    exec_spec_for(
        definitions,
        provider_summaries,
        has_deferred_tools,
        code_mode_only,
        compact,
        &description::ExecLayout::default(),
        false,
    )
}

pub fn exec_spec_with(
    definitions: &[ToolDefinition],
    provider_summaries: &[(String, String)],
    has_deferred_tools: bool,
    code_mode_only: bool,
    compact: bool,
    layout: &description::ExecLayout,
) -> ToolDefinition {
    exec_spec_for(
        definitions,
        provider_summaries,
        has_deferred_tools,
        code_mode_only,
        compact,
        layout,
        false,
    )
}

pub fn exec_spec_for_fallback(
    definitions: &[ToolDefinition],
    provider_summaries: &[(String, String)],
    has_deferred_tools: bool,
    compact: bool,
    layout: &description::ExecLayout,
) -> ToolDefinition {
    exec_spec_for(
        definitions,
        provider_summaries,
        has_deferred_tools,
        true,
        compact,
        layout,
        true,
    )
}

fn exec_spec_for(
    definitions: &[ToolDefinition],
    provider_summaries: &[(String, String)],
    has_deferred_tools: bool,
    code_mode_only: bool,
    compact: bool,
    layout: &description::ExecLayout,
    prefer_direct: bool,
) -> ToolDefinition {
    static LAST: std::sync::OnceLock<nanocode_sync::Atom<Option<Arc<ExecSpec>>>> =
        std::sync::OnceLock::new();
    let last = LAST.get_or_init(nanocode_sync::Atom::default);
    let flags = (
        has_deferred_tools,
        code_mode_only,
        compact,
        description::has_node_builtins(),
        prefer_direct,
    );
    if let Some(spec) = last.read(|last| {
        last.as_ref()
            .filter(|last| {
                last.flags == flags
                    && last.layout == *layout
                    && last.definitions == definitions
                    && last.provider_summaries == provider_summaries
            })
            .map(|last| last.spec.clone())
    }) {
        return spec;
    }
    let spec = ToolDefinition::custom(
        "exec",
        description::exec_description_for(
            definitions,
            provider_summaries,
            has_deferred_tools,
            code_mode_only,
            compact,
            layout,
            prefer_direct,
        ),
        CustomToolFormat::grammar("lark", GRAMMAR),
    );
    last.set(Some(Arc::new(ExecSpec {
        definitions: definitions.to_vec(),
        provider_summaries: provider_summaries.to_vec(),
        flags,
        layout: layout.clone(),
        spec: spec.clone(),
    })));
    spec
}

pub const DEFAULT_YIELD: Duration = Duration::from_secs(10);

pub fn wait_spec() -> ToolDefinition {
    static SPEC: std::sync::LazyLock<ToolDefinition> =
        std::sync::LazyLock::new(|| wait_spec_with(DEFAULT_YIELD, None));
    SPEC.clone()
}

pub fn wait_spec_yielding(after: Duration) -> ToolDefinition {
    wait_spec_with(after, None)
}

pub fn wait_spec_with(after: Duration, budget: Option<usize>) -> ToolDefinition {
    let after = after.as_millis();
    let (budget_line, budget_schema) = budget.map_or_else(
        || {
            (
                "Omit it for no budget of its own.".to_owned(),
                "Output token budget for this wait call. Omit for no budget of its own.".to_owned(),
            )
        },
        |tokens| {
            (
                format!("Defaults to {tokens} tokens."),
                format!("Output token budget for this wait call. Defaults to {tokens} tokens."),
            )
        },
    );
    ToolDefinition::function(
        "wait",
        format!(
            "Waits on a yielded `exec` cell and returns new output or completion.\n- Use `wait` only after `exec` returns `Script running with cell ID ...`.\n- `cell_id` identifies the running `exec` cell to resume.\n- `yield_time_ms` controls how long to wait for more output before yielding again. Defaults to {after} ms.\n- `max_tokens` limits how much new output this wait call returns. {budget_line}\n- `terminate: true` stops the running cell; false or omitted waits for output.\n- `wait` returns only the new output since the last yield, or the final completion or termination result for that cell.\n- If the cell is still running, `wait` may yield again with the same `cell_id`.\n- If the cell has already finished, `wait` returns the completed result and closes the cell.\n- Finish or terminate yielded cells before ending the turn. Do not rely on a later turn to resume a cell or recover unread output. Separate background shell processes can outlive the cell."
        ),
        json!({
            "type": "object",
            "properties": {
                "cell_id": { "type": "string", "description": "Identifier of the running exec cell." },
                "max_tokens": { "type": "number", "description": budget_schema },
                "terminate": { "type": "boolean", "description": "True stops the running exec cell; false or omitted waits for output." },
                "yield_time_ms": { "type": "number", "description": format!("Wait before yielding more output. Defaults to {after} ms.") }
            },
            "required": ["cell_id"],
            "additionalProperties": false
        }),
    )
}

pub fn exec_spec_budgeted(spec: ToolDefinition, tokens: usize) -> ToolDefinition {
    let description = spec
        .description()
        .replacen(
            "Omit it for no budget of its own; the agent may still shorten a long result in its context, marking the cut with `…N tokens truncated…`.",
            &format!("Defaults to {tokens} tokens."),
            1,
        )
        .replacen(
            "(default none, though the agent may still cut a long result, marked `…N tokens truncated…`)",
            &format!("(default {tokens} tokens)"),
            1,
        );
    spec.with_description(description)
}

pub fn exec_spec_yielding(spec: ToolDefinition, after: Duration) -> ToolDefinition {
    let (default, after) = (DEFAULT_YIELD.as_millis(), after.as_millis());
    let description = spec
        .description()
        .replacen(
            &format!("still running. Defaults to {default} ms."),
            &format!("still running. Defaults to {after} ms."),
            1,
        )
        .replacen(
            &format!("still running yields (default {default} ms"),
            &format!("still running yields (default {after} ms"),
            1,
        );
    spec.with_description(description)
}

pub const EXEC_PRAGMA_PREFIX: &str = "// @exec:";
pub const RUNNING_STATUS: &str = "Script running with cell ID ";
pub const COMPLETED_STATUS: &str = "Script completed";
pub const SILENT_SINCE_YIELD: &str = "The script printed nothing since the last yield.";
pub const STILL_RUNNING: &str = "\nNested calls still running:";
pub const RUNNING_FOR: &str = ", running for ";
pub const NOTHING_YET: &str = ", nothing printed yet";
pub const RUNNING_OUTPUT: &str = ", its latest output:\n";

#[must_use]
pub fn unchanged_yield(text: &str, previous: Option<&str>) -> bool {
    let Some(body) = yield_body(text) else {
        return false;
    };
    if body.is_empty() {
        return true;
    }
    let Some(running) = still_running(body) else {
        return false;
    };
    if !running.contains(RUNNING_OUTPUT) && running.lines().skip(1).all(|l| l.starts_with("- ")) {
        return true;
    }
    previous
        .and_then(yield_body)
        .and_then(still_running)
        .is_some_and(|before| steady(before) == steady(running))
}

fn yield_body(text: &str) -> Option<&str> {
    let (_, rest) = text.strip_prefix(RUNNING_STATUS)?.split_once('\n')?;
    let (wall, rest) = rest.split_once('\n')?;
    wall.starts_with("Wall time ")
        .then_some(rest)?
        .strip_prefix("Output:\n")
}

fn still_running(body: &str) -> Option<&str> {
    body.strip_prefix(SILENT_SINCE_YIELD)?
        .strip_prefix(STILL_RUNNING)
}

fn steady(listing: &str) -> Vec<String> {
    listing
        .lines()
        .map(|line| {
            let Some(at) = line.find(RUNNING_FOR).filter(|_| line.starts_with("- ")) else {
                return line.to_owned();
            };
            let rest = &line[at + RUNNING_FOR.len()..];
            rest.find(" s").map_or_else(
                || line.to_owned(),
                |end| format!("{}{}", &line[..at], &rest[end + 2..]),
            )
        })
        .collect()
}

pub(crate) const MAX_JS_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

pub(crate) fn integer_value(value: &Value) -> Result<u64, String> {
    let integer = match value {
        Value::Number(n) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && (0.0..=MAX_JS_SAFE_INTEGER as f64).contains(f))
                .map(|f| f as u64)
        }),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    integer
        .filter(|n| *n <= MAX_JS_SAFE_INTEGER)
        .ok_or_else(|| format!("expected a non-negative safe integer, got {value}"))
}

#[derive(serde::Deserialize)]
#[cfg_attr(
    all(target_family = "wasm", not(feature = "local-cells")),
    expect(
        dead_code,
        reason = "only local cells read the wait options; a hand without them validates them"
    )
)]
pub(crate) struct WaitArguments {
    #[serde(deserialize_with = "cell_id")]
    pub(crate) cell_id: String,
    #[serde(default, deserialize_with = "requested_yield")]
    pub(crate) yield_time_ms: Option<u64>,
    #[serde(default, deserialize_with = "optional_integer")]
    pub(crate) max_tokens: Option<usize>,
    #[serde(default, deserialize_with = "optional_bool")]
    pub(crate) terminate: bool,
}

pub(crate) fn wait_arguments(input: &str) -> Result<(WaitArguments, u64), String> {
    let arguments = serde_json::from_str::<WaitArguments>(input)
        .map_err(|e| format!("failed to parse wait arguments: {e}"))?;
    let cell_id = arguments
        .cell_id
        .parse::<u64>()
        .map_err(|e| format!("invalid exec cell ID `{}`: {e}", arguments.cell_id))?;
    Ok((arguments, cell_id))
}

fn cell_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    match <Value as serde::Deserialize>::deserialize(deserializer)? {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected an exec cell ID, got {other}"
        ))),
    }
}

fn requested_yield<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    match <Value as serde::Deserialize>::deserialize(deserializer)? {
        Value::Null => Ok(None),
        value => integer_value(&value)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn optional_integer<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<usize>, D::Error> {
    Ok(requested_yield(deserializer)?.map(token_budget))
}

pub(crate) fn token_budget(tokens: u64) -> usize {
    usize::try_from(tokens).unwrap_or(usize::MAX)
}

fn optional_bool<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    match <Value as serde::Deserialize>::deserialize(deserializer)? {
        Value::Null => Ok(false),
        Value::Bool(flag) => Ok(flag),
        other => Err(serde::de::Error::custom(format!(
            "expected a boolean, got {other}"
        ))),
    }
}

pub fn source_with_options<'a>(
    source: &'a str,
    yield_time_ms: Option<&Value>,
    max_output_tokens: Option<&Value>,
) -> Result<Cow<'a, str>, String> {
    let mut pragma = serde_json::Map::new();
    for (name, value) in [
        ("yield_time_ms", yield_time_ms),
        ("max_output_tokens", max_output_tokens),
    ] {
        if let Some(value) = value.filter(|v| !v.is_null()) {
            let integer =
                integer_value(value).map_err(|e| format!("exec argument `{name}`: {e}"))?;
            pragma.insert(name.into(), integer.into());
        }
    }
    if pragma.is_empty() {
        return Ok(Cow::Borrowed(source));
    }
    if source.trim_start().starts_with(EXEC_PRAGMA_PREFIX) {
        return Err(
            "exec got `yield_time_ms` or `max_output_tokens` as arguments and a `// @exec:` pragma in its source; give them one way"
                .to_owned(),
        );
    }
    Ok(Cow::Owned(format!(
        "{EXEC_PRAGMA_PREFIX} {}\n{source}",
        Value::Object(pragma)
    )))
}

fn yield_ms(after: Duration) -> Value {
    u64::try_from(after.as_millis()).unwrap_or(u64::MAX).into()
}

fn source_with_default<'a>(source: &'a str, key: &str, value: Value) -> Cow<'a, str> {
    let (first, rest) = source.split_once('\n').unwrap_or((source, ""));
    let Some(pragma) = first.trim_start().strip_prefix(EXEC_PRAGMA_PREFIX) else {
        if source.trim().is_empty() || json_wrapper_key(source).is_some() {
            return Cow::Borrowed(source);
        }
        return Cow::Owned(format!(
            "{EXEC_PRAGMA_PREFIX} {}\n{source}",
            json!({ key: value })
        ));
    };
    match serde_json::from_str(pragma) {
        Ok(Value::Object(mut pragma)) if pragma.get(key).is_none_or(Value::is_null) => {
            pragma.insert(key.into(), value);
            Cow::Owned(format!(
                "{EXEC_PRAGMA_PREFIX} {}\n{rest}",
                Value::Object(pragma)
            ))
        }
        _ => Cow::Borrowed(source),
    }
}

pub fn source_yielding(source: &str, after: Duration) -> Cow<'_, str> {
    source_with_default(source, "yield_time_ms", yield_ms(after))
}

pub fn source_budgeted(source: &str, tokens: usize) -> Cow<'_, str> {
    source_with_default(source, "max_output_tokens", tokens.into())
}

fn wait_with_default<'a>(
    input: &'a str,
    key: &str,
    value: Value,
    skip_if_terminate: bool,
) -> Cow<'a, str> {
    match serde_json::from_str(input) {
        Ok(Value::Object(mut args))
            if args.get(key).is_none_or(Value::is_null)
                && (!skip_if_terminate || args.get("terminate") != Some(&Value::Bool(true))) =>
        {
            args.insert(key.into(), value);
            Cow::Owned(Value::Object(args).to_string())
        }
        _ => Cow::Borrowed(input),
    }
}

pub fn wait_budgeted(input: &str, tokens: usize) -> Cow<'_, str> {
    wait_with_default(input, "max_tokens", tokens.into(), false)
}

pub fn wait_yielding(input: &str, after: Duration) -> Cow<'_, str> {
    wait_with_default(input, "yield_time_ms", yield_ms(after), true)
}

const WRAPPER_KEYS: [&str; 2] = ["input", "code"];

#[must_use]
pub fn json_wrapper_key(source: &str) -> Option<&'static str> {
    let rest = source.trim_start().strip_prefix('{')?.trim_start();
    WRAPPER_KEYS.into_iter().find(|key| {
        rest.strip_prefix('"')
            .and_then(|r| r.strip_prefix(key))
            .and_then(|r| r.strip_prefix('"'))
            .is_some_and(|r| r.trim_start().starts_with(':'))
    })
}
