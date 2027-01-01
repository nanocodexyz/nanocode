use serde_json::{Number, Value};

pub fn validate(name: &str, schema: &Value, input: &Value) -> Result<Option<Value>, String> {
    let Some(fields) = input.as_object() else {
        return Ok(None);
    };
    let props = schema.get("properties").and_then(Value::as_object);
    let mut coerced = fields.clone();
    let mut issues: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| !fields.contains_key(*k))
        .map(|k| format!("The required parameter `{k}` is missing"))
        .collect();
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        issues.extend(
            fields
                .keys()
                .filter(|k| props.is_none_or(|p| !p.contains_key(*k)))
                .map(|k| format!("An unexpected parameter `{k}` was provided")),
        );
    }
    for (key, prop) in props.into_iter().flatten() {
        let (Some(val), Some(kind)) = (
            coerced.get_mut(key),
            prop.get("type").and_then(Value::as_str),
        ) else {
            continue;
        };
        if matches!(kind, "number" | "integer")
            && let Some(n) = val.as_str().and_then(numeric)
        {
            *val = n;
        }
        let expected = match (kind, &*val) {
            ("string", Value::String(_))
            | ("boolean", Value::Bool(_))
            | ("array", Value::Array(_))
            | ("object", Value::Object(_))
            | ("number", Value::Number(_)) => continue,
            ("integer", Value::Number(n)) if n.as_f64().is_some_and(|n| n.fract() == 0.0) => {
                continue;
            }
            ("integer", Value::Number(_)) => "int",
            ("integer", _) => "number",
            ("string" | "boolean" | "array" | "object" | "number", _) => kind,
            _ => continue,
        };
        let got = match val {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        issues.push(format!(
            "The parameter `{key}` type is expected as `{expected}` but provided as `{got}`"
        ));
    }
    if issues.is_empty() {
        return Ok((coerced != *fields).then_some(Value::Object(coerced)));
    }
    Err(format!(
        "{name} failed due to the following {}:\n{}",
        if issues.len() > 1 { "issues" } else { "issue" },
        issues.join("\n")
    ))
}

fn numeric(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let n = trimmed.parse::<f64>().ok().filter(|n| n.is_finite())?;
    if n.fract() == 0.0
        && let Ok(whole) = trimmed.parse::<i64>()
    {
        return Some(Value::from(whole));
    }
    Number::from_f64(n).map(Value::Number)
}
