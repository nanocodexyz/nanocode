use super::*;

fn quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', r"'\''"))
}
fn env_name(name: &str) -> bool {
    let mut c = name.chars();
    c.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
pub(super) fn repair_bash(input: Value) -> Value {
    let Value::Object(mut fields) = input else {
        return input;
    };
    let Some(mut cmd) = fields
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Value::Object(fields);
    };
    let (mut prefix, mut stdin) = (String::new(), None);
    for key in fields.keys().cloned().collect::<Vec<_>>() {
        let remove = match key.as_str() {
            "yield_time_ms" | "max_output_tokens" | "login" | "tty" | "shell" => true,
            "cwd" | "workdir" | "working_directory" | "dir" | "directory" => fields[&key]
                .as_str()
                .filter(|d| !d.trim().is_empty())
                .is_some_and(|d| {
                    prefix.push_str(&format!("cd -- {} && ", quote(d)));
                    true
                }),
            "env" => fields[&key]
                .as_object()
                .and_then(|env| {
                    env.iter()
                        .map(|(k, v)| {
                            let val = match v {
                                Value::String(s) => Some(s.clone()),
                                Value::Number(n) => Some(n.to_string()),
                                Value::Bool(b) => Some(b.to_string()),
                                _ => None,
                            }?;
                            env_name(k).then(|| format!("export {k}={}; ", quote(&val)))
                        })
                        .collect::<Option<Vec<_>>>()
                })
                .is_some_and(|pairs| {
                    prefix.insert_str(0, &pairs.concat());
                    true
                }),
            "stdin" | "input" if stdin.is_none() => fields[&key].as_str().is_some_and(|t| {
                stdin = Some(t.to_owned());
                true
            }),
            "timeout_ms" if !fields.contains_key("timeout") && fields[&key].is_number() => {
                let v = fields[&key].clone();
                fields.insert("timeout".into(), v);
                true
            }
            _ => false,
        };
        if remove {
            fields.remove(&key);
        }
    }
    if !prefix.is_empty() || stdin.is_some() {
        cmd = format!("{prefix}{cmd}");
        if let Some(text) = stdin {
            let mut delim = "NANOCODE_STDIN".to_owned();
            while text.lines().any(|l| l == delim) || cmd.contains(&delim) {
                delim.push('_');
            }
            let body = text.strip_suffix('\n').unwrap_or(&text);
            cmd = format!("{{ {cmd}\n}} <<'{delim}'\n{body}\n{delim}");
        }
        fields.insert("command".into(), cmd.into());
    }
    Value::Object(fields)
}
fn excerpt(code: &str, message: &str) -> Option<String> {
    let start = message.find("<input>:")? + "<input>:".len();
    let mut parts = message[start..].splitn(3, |c: char| !c.is_ascii_digit());
    let (line, col): (usize, usize) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    let chars: Vec<_> = code.lines().nth(line.checked_sub(1)?)?.chars().collect();
    let at = col.saturating_sub(1).min(chars.len());
    let from = at.saturating_sub(80);
    let shown: String = chars[from..(from + 160).min(chars.len())].iter().collect();
    Some(format!(
        "Line {line} of your code:\n  {shown}\n  {}^",
        " ".repeat(at - from)
    ))
}
pub(super) fn script_hint(code: &str, message: &str) -> Option<String> {
    let mut notes: Vec<String> = excerpt(code, message).into_iter().collect();
    if let Some((name, _)) = message
        .split("ReferenceError: '")
        .nth(1)
        .and_then(|r| r.split_once("' is not defined"))
    {
        notes.push(format!(
            "`{name}` is not defined in this cell. Each exec cell runs in a fresh context: variables, constants and functions from earlier cells do not carry over. Define `{name}` again in this cell, or save it with store(\"{name}\", value) in the cell that makes it and read it back with load(\"{name}\")."
        ));
    } else if message.contains("SyntaxError") && message.contains("template") {
        notes.push("Inside a JavaScript template literal (backticks), `${` starts a JavaScript expression, so a shell `${VAR}` or `${VAR#...}` breaks the script. Write it as `\\${VAR}`, or build the command with plain string concatenation.".into());
    } else if message.contains("SyntaxError") {
        notes.push("The script did not parse, so nothing ran. Check quotes, backticks and braces near that position; for long file contents, String.raw with backticks avoids most escaping mistakes.".into());
    }
    (!notes.is_empty()).then(|| notes.join("\n\n"))
}
pub(super) fn bash_handler(handler: Handler) -> Handler {
    Arc::new(move |input, invocation| handler(repair_bash(input), invocation))
}
pub(super) fn exec_handler(handler: Handler) -> Handler {
    Arc::new(move |input, invocation| {
        let code = input.get("code").and_then(Value::as_str).map(str::to_owned);
        let handler = handler.clone();
        Box::pin(async move {
            let mut reply = handler(input, invocation).await?;
            let err = match &reply.content {
                ToolResultContent::Text(t) => t.find("Script error:\n").map(|i| t[i..].to_owned()),
                ToolResultContent::Blocks(b) => b
                    .iter()
                    .filter_map(|x| x.get("text").and_then(Value::as_str))
                    .find(|t| t.starts_with("Script error:\n"))
                    .map(str::to_owned),
            };
            if let (Some(code), Some(msg)) = (code, err)
                && let Some(hint) = script_hint(&code, &msg)
            {
                crate::deadline::append(&mut reply.content, &hint);
            }
            Ok(reply)
        })
    })
}
