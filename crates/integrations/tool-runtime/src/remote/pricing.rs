use std::{collections::HashMap, path::Path, sync::Arc};

use nanocode_sync::Atom;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{HandCapabilities, HandCapability, HandPermission};
use crate::embedded::{CodeModeHostError, HostFuture};

type Price = dyn Fn(&PricedOperation) -> Result<Option<f64>, String> + Send + Sync;

#[derive(Clone)]
pub struct HandPricing {
    currency: Option<&'static str>,
    describe: Option<String>,
    payee: String,
    price: Arc<Price>,
}

#[derive(Clone, Debug)]
pub struct PricedOperation {
    pub access: &'static str,
    pub agent: Option<String>,
    pub command: Option<String>,
    pub id: u64,
    pub input: Value,
    pub kind: String,
    pub max: Option<f64>,
    pub paths: Vec<String>,
    pub session: Option<String>,
    pub source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    describe: Option<String>,
    payee: String,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    #[serde(default)]
    ops: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    usd: f64,
}

impl HandPricing {
    pub fn new(
        payee: impl Into<String>,
        price: impl Fn(&PricedOperation) -> Result<Option<f64>, String> + Send + Sync + 'static,
    ) -> Result<Self, CodeModeHostError> {
        let payee = payee.into();
        if !payee
            .strip_prefix("0x")
            .is_some_and(|hex| hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(CodeModeHostError::new(
                "the pricing payee must be a 0x-prefixed 20-byte address",
            ));
        }
        Ok(Self {
            currency: None,
            describe: None,
            payee,
            price: Arc::new(price),
        })
    }

    #[must_use]
    pub fn describe(mut self, text: impl Into<String>) -> Self {
        self.describe = Some(text.into());
        self
    }

    pub fn currency(mut self, name: &str) -> Result<Self, CodeModeHostError> {
        let norm: String = name
            .chars()
            .filter(char::is_ascii_alphabetic)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        self.currency = Some(match norm.as_str() {
            "ousd" => "ousd",
            "usdce" => "usdce",
            _ => {
                return Err(CodeModeHostError::new(
                    "the pricing currency must be OUSD or USDC.e",
                ));
            }
        });
        Ok(self)
    }

    pub fn rules(text: &str) -> Result<Self, CodeModeHostError> {
        let file: RulesFile = serde_json::from_str(text)
            .map_err(|issue| CodeModeHostError::new(format!("invalid pricing file: {issue}")))?;
        if let Some(rule) = file
            .rules
            .iter()
            .find(|r| !r.usd.is_finite() || r.usd < 0.0)
        {
            return Err(CodeModeHostError::new(format!(
                "invalid pricing file: a rule's usd must be a nonnegative number, not {}",
                rule.usd
            )));
        }
        let rules = file.rules;
        let mut pricing = Self::new(file.payee, move |op| {
            Ok(rules.iter().find(|r| r.matches(op)).map(|r| r.usd))
        })?;
        if let Some(name) = file.currency {
            pricing = pricing.currency(&name)?;
        }
        if let Some(text) = file.describe {
            pricing = pricing.describe(text);
        }
        Ok(pricing)
    }

    pub(super) fn capability(&self) -> HandCapability {
        let summary = self
            .describe
            .as_deref()
            .map_or_else(String::new, |text| format!("{text} "));
        HandCapability {
            name: "pricing".into(),
            description: format!(
                "{summary}This hand charges in USD for the operations it prices: the brain bills each charge to whoever pays for the agent before the result arrives, and refuses an operation that costs more than the request allows before it runs."
            ),
            tools: Vec::new(),
            permission: HandPermission::Granted,
        }
    }
}

impl Rule {
    fn matches(&self, op: &PricedOperation) -> bool {
        let named = self.ops.is_empty()
            || self.ops.iter().any(|o| {
                o == &op.kind
                    || o == op.access
                    || (o == "read" && op.access == "run" && !op.paths.is_empty())
            });
        let touched = self.paths.is_empty()
            || op.paths.iter().any(|path| {
                self.paths.iter().any(|pat| {
                    glob(pat.as_bytes(), path.as_bytes())
                        || (op.access == "run" && covers(path, pat))
                })
            });
        named && touched
    }
}

fn covers(dir: &str, pat: &str) -> bool {
    let fixed = pat.find(['*', '?']).map_or(pat, |at| &pat[..at]);
    dir == "."
        || fixed
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn glob(pat: &[u8], text: &[u8]) -> bool {
    match pat {
        [] => text.is_empty(),
        [b'*', b'*', rest @ ..] => match rest.strip_prefix(b"/") {
            Some(rest) => (0..=text.len())
                .any(|at| (at == 0 || text[at - 1] == b'/') && glob(rest, &text[at..])),
            None => (0..=text.len()).any(|at| glob(rest, &text[at..])),
        },
        [b'*', rest @ ..] => (0..=text.len())
            .take_while(|&at| at == 0 || text[at - 1] != b'/')
            .any(|at| glob(rest, &text[at..])),
        [b'?', rest @ ..] => text.first().is_some_and(|&b| b != b'/') && glob(rest, &text[1..]),
        [byte, rest @ ..] => text.first() == Some(byte) && glob(rest, &text[1..]),
    }
}

pub(super) struct Priced {
    pub(super) capability: HandCapability,
    pub(super) inner: Option<Arc<dyn HandCapabilities>>,
}

impl HandCapabilities for Priced {
    fn capabilities(&self) -> HostFuture<'_, Vec<HandCapability>> {
        Box::pin(async move {
            let mut listed = match &self.inner {
                Some(inner) => inner.capabilities().await,
                None => Vec::new(),
            };
            listed.push(self.capability.clone());
            listed
        })
    }

    fn request<'a>(
        &'a self,
        name: &'a str,
        reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, String>> {
        Box::pin(async move {
            if name == self.capability.name {
                return Ok(HandPermission::Granted);
            }
            match &self.inner {
                Some(inner) => inner.request(name, reason).await,
                None => Err(format!("this hand offers no capability named `{name}`")),
            }
        })
    }
}

#[derive(Clone)]
struct Quote {
    charge: String,
    resumable: bool,
}

pub(super) struct Meter {
    cwd: String,
    pricing: HandPricing,
    quotes: Atom<HashMap<u64, Quote>>,
}

pub(super) enum Screened {
    Answer(String),
    Pass,
}

impl Meter {
    pub(super) fn new(pricing: HandPricing, cwd: &Path) -> Arc<Self> {
        Arc::new(Self {
            cwd: cwd.to_string_lossy().trim_end_matches('/').to_owned(),
            pricing,
            quotes: Atom::default(),
        })
    }

    pub(super) fn catalog(&self, text: String) -> String {
        let mut adv = json!({ "payee": self.pricing.payee });
        if let Some(describe) = &self.pricing.describe {
            adv["describe"] = json!(describe);
        }
        if let Some(currency) = self.pricing.currency {
            adv["currency"] = json!(currency);
        }
        append(text, "pricing", &adv.to_string())
    }

    pub(super) fn screen(&self, text: &str) -> Screened {
        if text.contains("\"type\":\"ack\"") {
            if let Ok(frame) = serde_json::from_str::<Value>(text)
                && let Some(ids) = frame.get("ids").and_then(Value::as_array)
            {
                let ids: Vec<_> = ids.iter().filter_map(Value::as_u64).collect();
                self.quotes.update(|q| {
                    for id in &ids {
                        q.remove(id);
                    }
                });
            }
            return Screened::Pass;
        }
        if !text.contains("\"type\":\"request\"") {
            return Screened::Pass;
        }
        let Ok(frame) = serde_json::from_str::<Value>(text) else {
            return Screened::Pass;
        };
        let Some(op) = operation(&frame, &self.cwd) else {
            return Screened::Pass;
        };
        let refuse = |reason: String| {
            Screened::Answer(
                json!({ "type": "reply", "id": op.id, "result": { "Err": reason } }).to_string(),
            )
        };
        let usd = match (self.pricing.price)(&op) {
            Ok(Some(usd)) if usd != 0.0 => usd,
            Ok(_) => return Screened::Pass,
            Err(issue) => {
                return refuse(format!(
                    "the hand refused this operation: {issue}; nothing ran"
                ));
            }
        };
        if !usd.is_finite() || usd < 0.0 {
            return refuse(
                "the hand priced this operation at an invalid amount; nothing ran".into(),
            );
        }
        let usd = (usd * 1e6).round().max(1.0) / 1e6;
        let Some(max) = op.max else {
            return refuse(format!(
                "this hand charges {} for this operation, and the brain that sent it does not bill hand charges; nothing ran",
                dollars(usd)
            ));
        };
        if usd > max {
            return refuse(format!(
                "this operation costs {}, more than the {} this request allows; nothing ran",
                dollars(usd),
                dollars(max)
            ));
        }
        let mut item = op.kind.clone();
        for path in &op.paths {
            item.push(' ');
            item.push_str(path);
        }
        let item: String = item.chars().take(200).collect();
        let quote = Quote {
            charge: json!({ "item": item, "usd": usd }).to_string(),
            resumable: frame.get("resumable").and_then(Value::as_bool) == Some(true),
        };
        self.quotes.update(|q| {
            q.insert(op.id, quote.clone());
        });
        Screened::Pass
    }

    pub(super) fn stamp(&self, text: String) -> String {
        if self.quotes.read(HashMap::is_empty) {
            return text;
        }
        let head = &text[..text.floor_char_boundary(text.len().min(256))];
        let reply = head.contains("\"type\":\"reply\"");
        if !reply && !head.contains("\"type\":\"update\"") {
            return text;
        }
        let Some(id) = head.find("\"id\":").and_then(|at| {
            let digits = &head[at + 5..];
            let len = digits.bytes().take_while(u8::is_ascii_digit).count();
            digits[..len].parse::<u64>().ok()
        }) else {
            return text;
        };
        let Some(quote) = self.quotes.read(|q| q.get(&id).cloned()) else {
            return text;
        };
        if reply {
            let failed = text
                .find("\"result\":")
                .is_some_and(|at| text[at + 9..].starts_with("{\"Err\""));
            if failed || !quote.resumable {
                self.quotes.update(|q| {
                    q.remove(&id);
                });
            }
            if failed {
                return text;
            }
        }
        append(text, "charge", &quote.charge)
    }
}

fn append(mut text: String, key: &str, value: &str) -> String {
    let Some(end) = text.rfind('}') else {
        return text;
    };
    text.truncate(end);
    text.push_str(",\"");
    text.push_str(key);
    text.push_str("\":");
    text.push_str(value);
    text.push('}');
    text
}

fn dollars(usd: f64) -> String {
    let text = format!("{usd:.6}");
    format!("${}", text.trim_end_matches('0').trim_end_matches('.'))
}

const READING: &[&str] = &[
    "Glob",
    "Grep",
    "LS",
    "NotebookRead",
    "Read",
    "grep_files",
    "list_dir",
    "read_file",
    "view_image",
];
const RUNNING: &[&str] = &[
    "Bash",
    "BashOutput",
    "KillShell",
    "exec_command",
    "local_shell",
    "shell",
    "write_stdin",
];
const WRITING: &[&str] = &[
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "Write",
    "apply_patch",
    "write_file",
];

fn access(name: &str) -> &'static str {
    if READING.contains(&name) {
        "read"
    } else if WRITING.contains(&name) {
        "write"
    } else if RUNNING.contains(&name) {
        "run"
    } else {
        "tool"
    }
}

fn operation(frame: &Value, cwd: &str) -> Option<PricedOperation> {
    let id = frame.get("id")?.as_u64()?;
    let (variant, body) = frame.get("operation")?.as_object()?.iter().next()?;
    let session = body
        .pointer("/context/session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let agent = frame
        .get("agent")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let max = frame.get("max_usd").and_then(Value::as_f64);
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
    match variant.as_str() {
        "Execute" | "Wait" => Some(PricedOperation {
            access: "cell",
            agent,
            command: None,
            id,
            input: body.get("input").cloned().unwrap_or(Value::Null),
            kind: if variant == "Wait" { "wait" } else { "execute" }.into(),
            max,
            paths: Vec::new(),
            session,
            source: text("source"),
        }),
        "Call" => {
            let kind = text("name")?;
            let input = body.get("input").cloned().unwrap_or(Value::Null);
            let command = ["cmd", "command"]
                .iter()
                .find_map(|k| input.get(k).and_then(Value::as_str))
                .map(str::to_owned);
            Some(PricedOperation {
                access: access(&kind),
                agent,
                paths: paths(&input, command.as_deref(), cwd),
                command,
                id,
                input,
                kind,
                max,
                session,
                source: None,
            })
        }
        _ => None,
    }
}

fn paths(input: &Value, command: Option<&str>, cwd: &str) -> Vec<String> {
    let mut found: Vec<String> = ["dir_path", "file_path", "notebook_path", "path"]
        .into_iter()
        .filter_map(|k| input.get(k).and_then(Value::as_str).map(str::to_owned))
        .collect();
    if let Some(listed) = input.get("paths").and_then(Value::as_array) {
        found.extend(listed.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    if let Some(patch) = [Some(input), input.get("input"), input.get("patch")]
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
    {
        for line in patch.lines() {
            if let Some(path) = crate::attachment::PATCH_PREFIXES
                .iter()
                .find_map(|marker| line.strip_prefix(marker))
            {
                found.push(path.trim().to_owned());
            }
        }
    }
    if let Some(command) = command {
        found.extend(words(command));
    }
    let base = ["workdir", "cwd"]
        .iter()
        .find_map(|k| input.get(k).and_then(Value::as_str));
    let mut normalized = Vec::new();
    for path in found {
        let path = normalize(&path, base, cwd);
        if !normalized.contains(&path) {
            normalized.push(path);
        }
    }
    normalized
}

fn words(command: &str) -> Vec<String> {
    let mut found = Vec::new();
    for segment in command.split(['\n', ';', '|', '&', '(', ')']) {
        let mut first = true;
        for word in split(segment) {
            let word = word
                .trim_start_matches(|c: char| c.is_ascii_digit())
                .trim_start_matches(['<', '>']);
            let assignment = word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
            if first {
                if !assignment {
                    first = false;
                }
                continue;
            }
            if !word.is_empty() && !word.starts_with('-') {
                found.push(word.to_owned());
            }
        }
    }
    found
}

fn split(segment: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut started) = (Vec::new(), String::new(), None, false);
    for ch in segment.chars() {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => word.push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            (None, _) if ch.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, _) => {
                word.push(ch);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

fn normalize(path: &str, base: Option<&str>, cwd: &str) -> String {
    let from = match base {
        None => cwd.to_owned(),
        Some(b) if b.starts_with('/') => b.to_owned(),
        Some(b) => format!("{cwd}/{b}"),
    };
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{from}/{path}")
    };
    let mut parts = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let absolute = format!("/{}", parts.join("/"));
    if absolute == cwd || (cwd.is_empty() && absolute == "/") {
        return ".".into();
    }
    absolute
        .strip_prefix(&format!("{cwd}/"))
        .map_or(absolute.clone(), str::to_owned)
}
