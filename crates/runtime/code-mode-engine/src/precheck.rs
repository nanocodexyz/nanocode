use serde_json::{Map, Value};

use crate::{
    cell::CellTools,
    schema::{CompiledSchema, PropRule},
    typecheck::{Tok, TokKind, lex, step_delims},
};

pub(crate) fn precheck_source(source: &str, tools: &CellTools) -> Result<(), String> {
    if !source.contains("tools.")
        || ["const tools", "let tools", "var tools"]
            .iter()
            .any(|p| source.contains(p))
    {
        return Ok(());
    }
    let toks = lex(source);
    let (mut i, mut depth, mut prev_dot, mut prev_try) = (0, 0u32, false, false);
    let mut try_braces = Vec::new();
    while let Some(tok) = toks.get(i) {
        i += 1;
        let mut next = (false, false);
        match &tok.kind {
            TokKind::Punct(b'{') => {
                depth += 1;
                if prev_try {
                    try_braces.push(depth);
                }
            }
            TokKind::Punct(b'}') => {
                if try_braces.last() == Some(&depth) {
                    try_braces.pop();
                }
                depth = depth.saturating_sub(1);
            }
            TokKind::Punct(b'.') => next.0 = true,
            TokKind::Ident(id) if id.as_ref() == "try" && !prev_dot => next.1 = true,
            TokKind::Ident(id)
                if id.as_ref() == "tools"
                    && !prev_dot
                    && try_braces.is_empty()
                    && matches!(kind_at(&toks, i), TokKind::Punct(b'.'))
                    && let TokKind::Ident(method) = kind_at(&toks, i + 1)
                    && matches!(kind_at(&toks, i + 2), TokKind::Punct(b'('))
                    && let Some((schema, is_fn)) = tools.schema_for(method) =>
            {
                i += 3;
                let arg = if matches!(kind_at(&toks, i), TokKind::Punct(b')')) {
                    i += 1;
                    Some(PartialArg::Empty)
                } else {
                    let parsed = if matches!(kind_at(&toks, i), TokKind::Punct(b'{')) {
                        parse_object(&toks, &mut i, 0)
                    } else {
                        parse_literal(&toks, &mut i, 0).map(PartialArg::Value)
                    };
                    parsed.filter(|_| matches!(kind_at(&toks, i), TokKind::Punct(b')' | b',')))
                };
                if let Some(arg) = arg {
                    validate_arg(schema, &arg, is_fn, method, tok.line)?;
                }
            }
            _ => {}
        }
        (prev_dot, prev_try) = next;
    }
    Ok(())
}

enum PartialArg {
    Empty,
    Value(Value),
    PartialObject(Vec<(String, Option<Value>)>, bool),
}

fn validate_arg(
    schema: &CompiledSchema,
    arg: &PartialArg,
    is_fn: bool,
    method: &str,
    line: u32,
) -> Result<(), String> {
    let err =
        |msg: String| format!("Invalid arguments for tools.{method}(...) at line {line}: {msg}");
    match arg {
        PartialArg::Empty => {
            let v = if is_fn {
                Value::Object(Map::new())
            } else {
                Value::Null
            };
            schema
                .validate_root(&v)
                .map_err(|e| format!("Invalid arguments for tools.{method}() at line {line}: {e}"))
        }
        PartialArg::Value(v) => schema.validate_root(v).map_err(err),
        PartialArg::PartialObject(fields, has_spread) => {
            if !schema.types.matches_value(&Value::Object(Map::new())) {
                return Err(err(
                    "object literal passed where non-object is expected".into()
                ));
            }
            if !*has_spread {
                for req in &schema.required {
                    if !fields.iter().any(|(k, _)| k.as_str() == req.as_ref()) {
                        return Err(err(format!("missing required property '{req}'")));
                    }
                }
            }
            for (k, val) in fields {
                match schema.property_rule(k, true) {
                    PropRule::Schema(sub) => {
                        if let Some(v) = val {
                            sub.validate_root(v).map_err(|e| err(format!("{k}: {e}")))?;
                        }
                    }
                    PropRule::HandRouting if val.as_ref().is_some_and(|v| !v.is_string()) => {
                        return Err(err("hand: expected string for hand routing".into()));
                    }
                    PropRule::Deny => return Err(err(format!("unknown property '{k}'"))),
                    _ => {}
                }
            }
            Ok(())
        }
    }
}

fn kind_at(toks: &[Tok], i: usize) -> &TokKind {
    toks.get(i).map_or(&TokKind::Eof, |t| &t.kind)
}

fn parse_object(toks: &[Tok], i: &mut usize, depth: usize) -> Option<PartialArg> {
    if depth > 16 {
        return None;
    }
    *i += 1;
    let (mut fields, mut has_spread, mut all_static) = (Vec::new(), false, true);
    loop {
        match kind_at(toks, *i) {
            TokKind::Punct(b'}') => {
                *i += 1;
                break;
            }
            TokKind::Eof => return None,
            TokKind::Spread | TokKind::Punct(b'[') => {
                (has_spread, all_static) = (true, false);
                *i += usize::from(matches!(kind_at(toks, *i), TokKind::Spread));
                skip_expr(toks, i);
            }
            TokKind::Ident(k) | TokKind::Str(k) => {
                let key = k.to_string();
                *i += 1;
                match kind_at(toks, *i) {
                    TokKind::Punct(b':') => {
                        *i += 1;
                        let save = *i;
                        let val = parse_literal(toks, i, depth + 1)
                            .filter(|_| matches!(kind_at(toks, *i), TokKind::Punct(b',' | b'}')));
                        if val.is_none() {
                            *i = save;
                            skip_expr(toks, i);
                            all_static = false;
                        }
                        fields.push((key, val));
                    }
                    TokKind::Punct(b',' | b'}') => {
                        all_static = false;
                        fields.push((key, None));
                    }
                    _ => {
                        (has_spread, all_static) = (true, false);
                        skip_expr(toks, i);
                    }
                }
            }
            _ => return None,
        }
        *i += usize::from(matches!(kind_at(toks, *i), TokKind::Punct(b',')));
    }
    Some(if all_static && !has_spread {
        PartialArg::Value(Value::Object(
            fields
                .into_iter()
                .filter_map(|(k, v)| Some((k, v?)))
                .collect(),
        ))
    } else {
        PartialArg::PartialObject(fields, has_spread)
    })
}

fn parse_literal(toks: &[Tok], i: &mut usize, depth: usize) -> Option<Value> {
    if depth > 16 {
        return None;
    }
    let val = match kind_at(toks, *i) {
        TokKind::Str(s) => Value::String(s.to_string()),
        TokKind::Int(n) => Value::Number((*n).into()),
        TokKind::Float(f) => Value::Number(serde_json::Number::from_f64(*f)?),
        TokKind::Punct(b'-') => {
            let v = match kind_at(toks, *i + 1) {
                TokKind::Int(n) => Value::Number(n.wrapping_neg().into()),
                TokKind::Float(f) => Value::Number(serde_json::Number::from_f64(-*f)?),
                _ => return None,
            };
            *i += 2;
            return Some(v);
        }
        TokKind::Ident(s) => match s.as_ref() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            "null" => Value::Null,
            _ => return None,
        },
        TokKind::Punct(b'{') => match parse_object(toks, i, depth)? {
            PartialArg::Value(v) => return Some(v),
            _ => return None,
        },
        TokKind::Punct(b'[') => {
            *i += 1;
            let mut arr = Vec::new();
            while !matches!(kind_at(toks, *i), TokKind::Punct(b']')) {
                arr.push(parse_literal(toks, i, depth + 1)?);
                if matches!(kind_at(toks, *i), TokKind::Punct(b',')) {
                    *i += 1;
                } else if !matches!(kind_at(toks, *i), TokKind::Punct(b']')) {
                    return None;
                }
            }
            *i += 1;
            return Some(Value::Array(arr));
        }
        _ => return None,
    };
    *i += 1;
    Some(val)
}

fn skip_expr(toks: &[Tok], i: &mut usize) {
    let mut delims = [0u32; 3];
    while let Some(tok) = toks.get(*i) {
        if matches!(tok.kind, TokKind::Eof)
            || (matches!(tok.kind, TokKind::Punct(b',' | b'}')) && delims == [0, 0, 0])
        {
            return;
        }
        step_delims(&tok.kind, &mut delims);
        *i += 1;
    }
}
