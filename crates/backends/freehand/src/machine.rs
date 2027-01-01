use crate::fold::Synced;
use crate::prompts::{BASH, TOOL_OUTPUT_MAX_CHARS};
use nanocode_digest::Sha256;
use nanocode_model_wire::types::ProviderKind::{self, Anthropic, Google, OpenAi};
use nanocode_sys::base64;
use nanocode_tool_contracts::{ToolContext, ToolInput, ToolOutputBody, ToolOutputContent};
use nanocode_tool_host::runtime::ToolRuntime;
use serde::Serialize;
use serde_json::ser::PrettyFormatter;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const HEAD: &str = "{\n \"items\": [\n  ";
const SEPARATOR: &str = ",\n  ";
const TAIL: &str = "\n ]\n}\n";
const IMAGE_PREFIX: &str = "freehand-image:";
const FETCH_PAGE_BYTES: usize = (50 * 1024 - 1024) / 4 * 3;
const SCRIPT_PAGE_BYTES: usize = 128 * 1024 / 2;
const START: &str = "freehand start ";
const END: &str = "freehand end ";
const CUT: &str = "\nfreehand cut\n";
const STALE: &str = "freehand stale";
const RECORD_SEPARATOR: char = '\u{1e}';

#[derive(Clone, Copy)]
pub(crate) struct Machine<'a> {
    pub(crate) runtime: &'a ToolRuntime,
    pub(crate) context: ToolContext<'a>,
    pub(crate) directory: &'a str,
}

pub(crate) enum Ran {
    Stale,
    Finished {
        shown: String,
        before: String,
        after: String,
    },
}

#[derive(Clone)]
struct Image(String, String);

enum Reference {
    Inline(Image),
    Pointer(String),
}

pub(crate) fn transcript_path(dir: &str) -> String {
    format!("{dir}/transcript.json")
}

pub(crate) fn parse_data_url(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix("data:")?.split_once(";base64,")
}

fn non_empty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

const fn blocks_key(p: ProviderKind) -> &'static str {
    match p {
        Google => "parts",
        Anthropic | OpenAi => "content",
    }
}

fn user_blocks_ref(p: ProviderKind, item: &Value) -> Option<&[Value]> {
    (non_empty(item.get("role")) == Some("user"))
        .then(|| item.get(blocks_key(p))?.as_array().map(Vec::as_slice))
        .flatten()
}

fn user_blocks(p: ProviderKind, item: &mut Value) -> Option<&mut Vec<Value>> {
    (non_empty(item.get("role")) == Some("user"))
        .then(|| item.get_mut(blocks_key(p))?.as_array_mut())
        .flatten()
}

fn reference(p: ProviderKind, block: &Value) -> Option<Reference> {
    let from_url = |u: &str| match parse_data_url(u) {
        Some((m, d)) => Reference::Inline(Image(m.to_owned(), d.to_owned())),
        None => Reference::Pointer(u.to_owned()),
    };
    match p {
        OpenAi => (non_empty(block.get("type")) == Some("input_image"))
            .then(|| non_empty(block.get("image_url")).or_else(|| non_empty(block.get("path"))))
            .flatten()
            .map(from_url),
        Anthropic => {
            if non_empty(block.get("type")) != Some("image") {
                return None;
            }
            let src = block.get("source");
            let part = |k| non_empty(src.and_then(|s| s.get(k)));
            match (part("media_type"), part("data")) {
                (Some(m), Some(d)) => Some(Reference::Inline(Image(m.to_owned(), d.to_owned()))),
                _ => part("url")
                    .or_else(|| non_empty(block.get("path")))
                    .map(from_url),
            }
        }
        Google => {
            let inline = block.get("inlineData")?;
            let data = non_empty(inline.get("data"))?;
            if data.starts_with(IMAGE_PREFIX) || data.starts_with('/') {
                return Some(Reference::Pointer(data.to_owned()));
            }
            Some(Reference::Inline(Image(
                non_empty(inline.get("mimeType"))?.to_owned(),
                data.to_owned(),
            )))
        }
    }
}

fn pointer_of(img: &Image) -> String {
    let digest = Sha256::digest(img.1.as_bytes());
    let mut out = String::with_capacity(IMAGE_PREFIX.len() + digest.len() * 2);
    out.push_str(IMAGE_PREFIX);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn render_items(p: ProviderKind, items: &[Value]) -> String {
    items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            for block in user_blocks(p, &mut item).into_iter().flatten() {
                if let Some(Reference::Inline(img)) = reference(p, block) {
                    let ptr = pointer_of(&img);
                    match p {
                        OpenAi => block["image_url"] = json!(ptr),
                        Anthropic => block["source"] = json!({ "type": "url", "url": ptr }),
                        Google => block["inlineData"]["data"] = json!(ptr),
                    }
                }
            }
            let mut out = Vec::new();
            let mut ser = serde_json::Serializer::with_formatter(
                &mut out,
                PrettyFormatter::with_indent(b" "),
            );
            item.serialize(&mut ser)
                .expect("a JSON value serializes into memory");
            String::from_utf8(out)
                .expect("serialized JSON is UTF-8")
                .replace('\n', "\n  ")
        })
        .collect::<Vec<_>>()
        .join(SEPARATOR)
}

pub(crate) fn adopt(
    p: ProviderKind,
    current: &[Value],
    tail_start: usize,
    on_disk: usize,
    mut edited: Vec<Value>,
) -> (Vec<Value>, usize) {
    let is_user_msg = |item: &Value| {
        user_blocks_ref(p, item).is_some_and(|bs| {
            bs.iter().all(|b| {
                non_empty(b.get("type")) != Some("tool_result")
                    && b.get("functionResponse").is_none()
            })
        })
    };
    if let Some(appended) = edited
        .get(on_disk..)
        .filter(|_| on_disk > 0 && current.get(..on_disk) == edited.get(..on_disk))
        && appended.iter().all(is_user_msg)
    {
        let mut items = current.to_vec();
        items.extend_from_slice(appended);
        return (items, 0);
    }
    let tail: Vec<_> = current
        .get(tail_start..)
        .unwrap_or_default()
        .iter()
        .filter(|i| !edited.contains(i))
        .cloned()
        .collect();
    let kept = tail.len();
    edited.extend(tail);
    (edited, kept)
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn quoted_pages(text: &str) -> Vec<String> {
    let (mut pages, mut page) = (Vec::new(), String::new());
    for ch in text.chars() {
        if page.len() + 4 > SCRIPT_PAGE_BYTES {
            pages.push(format!("'{page}'"));
            page.clear();
        }
        if ch == '\'' {
            page.push_str(r"'\''");
        } else {
            page.push(ch);
        }
    }
    pages.push(format!("'{page}'"));
    pages
}

fn size_of(sum: &str) -> Option<usize> {
    sum.split_whitespace().nth(1)?.parse().ok()
}

fn swap_nl(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\n' {
                RECORD_SEPARATOR
            } else if c == RECORD_SEPARATOR {
                '\n'
            } else {
                c
            }
        })
        .collect()
}

impl Machine<'_> {
    fn preamble(&self) -> String {
        format!(
            "d={}; f=\"$d/transcript.json\"; sum() {{ {{ cksum < \"$1\"; }} 2>/dev/null; }}\n",
            quoted(self.directory)
        )
    }

    async fn shell(
        &self,
        script: String,
        timeout_secs: Option<u64>,
    ) -> Result<(String, bool), String> {
        let mut args = json!({ "command": &script });
        if let Some(secs) = timeout_secs {
            args["timeout"] = json!(secs);
        }
        let input = serde_json::value::to_raw_value(&args).map_err(|e| e.to_string())?;
        let out = self
            .runtime
            .execute_tool(BASH, ToolInput::Function(input), self.context)
            .await
            .map_err(|e| e.to_string())?;
        let text = match out.output {
            ToolOutputBody::Text(t) => t,
            ToolOutputBody::Content(ps) => ps
                .into_iter()
                .filter_map(|p| match p {
                    ToolOutputContent::InputText { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        if out.success {
            Ok((text, false))
        } else if text
            .lines()
            .next_back()
            .is_some_and(|l| l.starts_with("Command timed out after "))
        {
            Ok((text, true))
        } else {
            Err(text.replace(&script, "the command"))
        }
    }

    async fn finished(&self, script: String) -> Result<String, String> {
        match self.shell(script, None).await? {
            (text, false) => Ok(text),
            (text, true) => Err(text),
        }
    }

    fn guarded(&self, synced: Option<&Synced>, body: &str) -> String {
        match synced {
            None => format!("{}{body}\n", self.preamble()),
            Some(s) => format!(
                "{}if [ \"$(sum \"$f\")\" != {} ]; then echo '{STALE}'; else\n{body}\nfi\n",
                self.preamble(),
                quoted(&s.sum)
            ),
        }
    }

    fn report(output: &str) -> String {
        let half = TOOL_OUTPUT_MAX_CHARS / 2;
        format!(
            "swap() {{ tr '\\n\\036' '\\036\\n'; }}\n\
             n=$(($(wc -c < {output})))\n\
             if [ \"$n\" -le {TOOL_OUTPUT_MAX_CHARS} ]; then swap < {output}; else\n\
             head -c {half} {output} | swap; printf '{}'; tail -c {half} {output} | swap; fi\n\
             printf '\\n{END}%s %s %s\\n' \"$rc\" \"$n\" \"$(sum \"$f\")\"",
            CUT.replace('\n', "\\n")
        )
    }

    async fn stage(
        &self,
        p: ProviderKind,
        items: &[Value],
        synced: Option<&Synced>,
    ) -> Result<Option<String>, String> {
        let (keep, total, mut pages) = if let Some(s) =
            synced.filter(|s| s.canonical && s.items > 0)
            && let Some(fresh) = items.get(s.items..)
            && let Some(keep) = size_of(&s.sum).and_then(|n| n.checked_sub(TAIL.len()))
        {
            if fresh.is_empty() {
                return Ok(Some("mkdir -p \"$d/log/outputs\"".into()));
            }
            let delta = format!("{SEPARATOR}{}{TAIL}", render_items(p, fresh));
            (keep, keep + delta.len(), quoted_pages(&delta))
        } else {
            let whole = format!("{HEAD}{}{TAIL}", render_items(p, items));
            (0, whole.len(), quoted_pages(&whole))
        };
        let head = if keep > 0 {
            format!("head -c {keep} \"$f\" > \"$f.new\"")
        } else {
            ": > \"$f.new\"".into()
        };
        let last = pages.pop().unwrap_or_else(|| quoted(""));
        let mut first = format!("mkdir -p \"$d/log/outputs\" && {head} && ");
        for page in pages {
            let body = format!("{first}printf %s {page} >> \"$f.new\" && echo staged");
            if self
                .finished(self.guarded(synced, &body))
                .await?
                .contains(STALE)
            {
                return Ok(None);
            }
            first.clear();
        }
        Ok(Some(format!(
            "{first}printf %s {last} >> \"$f.new\" && [ \"$(($(wc -c < \"$f.new\")))\" -eq {total} ] && mv \"$f.new\" \"$f\""
        )))
    }

    pub(crate) async fn run(
        &self,
        script: &str,
        timeout_secs: u64,
        output_name: &str,
        p: ProviderKind,
        items: &[Value],
        synced: Option<&Synced>,
    ) -> Result<Ran, String> {
        let Some(install) = self.stage(p, items, synced).await? else {
            return Ok(Ran::Stale);
        };
        let output = format!("\"$d/log/outputs/{output_name}\"");
        let body = format!(
            "if {install}; then\nprintf '{START}%s\\n' \"$(sum \"$f\")\"\n\
             FREEHAND_SESSION=\"$d\" bash -lc {} > {output} 2>&1 < /dev/null\nrc=$?\n{}\n\
             else echo 'freehand torn'; fi",
            quoted(script),
            Self::report(&output)
        );
        let started = nanocode_platform::now();
        let (text, killed) = match self
            .shell(self.guarded(synced, &body), Some(timeout_secs))
            .await?
        {
            (text, false) => (text, false),
            (text, true) => {
                let ended = self
                    .finished(format!(
                        "{}rc=killed\n{}",
                        self.preamble(),
                        Self::report(&output)
                    ))
                    .await?;
                let start = text
                    .lines()
                    .find(|l| l.starts_with(START))
                    .unwrap_or_default();
                (format!("{start}\n{ended}"), true)
            }
        };
        let elapsed_ms = nanocode_platform::elapsed(started).as_millis();
        if text.contains(STALE) && !text.contains(START) {
            return Ok(Ran::Stale);
        }
        let path = format!("{}/log/outputs/{output_name}", self.directory);
        let parsed = (|| {
            let (_, rest) = text.split_once(START)?;
            let (before, rest) = rest.split_once('\n')?;
            let (payload, end) = rest.rsplit_once(END)?;
            let payload = payload.strip_suffix('\n').unwrap_or(payload);
            let mut f = end.trim().splitn(3, ' ');
            let (exit, bytes) = (f.next()?, f.next()?.parse::<usize>().ok()?);
            let after = f.next().unwrap_or_default().trim().to_owned();
            let raw = match payload.split_once(CUT) {
                Some((h, t)) if bytes > TOOL_OUTPUT_MAX_CHARS => format!(
                    "{}\n…[{} chars truncated; full output: {path}]…\n{}",
                    swap_nl(h).trim_end_matches(char::REPLACEMENT_CHARACTER),
                    bytes - TOOL_OUTPUT_MAX_CHARS,
                    swap_nl(t).trim_start_matches(char::REPLACEMENT_CHARACTER),
                ),
                _ => swap_nl(payload),
            };
            Some((before.trim().to_owned(), exit.to_owned(), raw, after))
        })();
        let (before, exit, raw, after) =
            parsed.ok_or_else(|| format!("bash returned no exit status: {}", text.trim()))?;
        let status = if killed {
            format!("[killed after {timeout_secs}s timeout]")
        } else {
            let t = elapsed_ms.saturating_add(50) / 100;
            format!("[exit {exit}, {}.{}s]", t / 10, t % 10)
        };
        let shown = if raw.trim().is_empty() {
            status
        } else {
            format!("{}\n{status}", raw.trim_end_matches('\n'))
        };
        Ok(Ran::Finished {
            shown,
            before,
            after,
        })
    }

    async fn fetch(&self, path: &str) -> Result<(Vec<u8>, String), String> {
        let path = quoted(path);
        let (mut bytes, mut first_sum) = (Vec::new(), None::<String>);
        loop {
            let script = format!(
                "{}p={path}; if [ -f \"$p\" ]; then \
                 tail -c +{} \"$p\" | head -c {FETCH_PAGE_BYTES} | base64 | tr -d '\\n'; \
                 printf '\\n{END}%s\\n' \"$(sum \"$p\")\"; \
                 else echo 'freehand missing'; fi\n",
                self.preamble(),
                bytes.len() + 1
            );
            let text = self.finished(script).await?;
            let (page, sum) = text
                .rsplit_once(END)
                .ok_or_else(|| "the file does not exist or is not a regular file".to_owned())?;
            let sum = sum.trim().to_owned();
            let size = size_of(&sum).ok_or_else(|| format!("cksum reported {sum:?}"))?;
            if first_sum.get_or_insert_with(|| sum.clone()) != &sum {
                return Err("the file changed while it was read".into());
            }
            let page = base64::STANDARD
                .decode(page.trim())
                .map_err(|e| e.to_string())?;
            if page.is_empty() && bytes.len() < size {
                return Err(format!("read {} of {size} bytes", bytes.len()));
            }
            bytes.extend_from_slice(&page);
            if bytes.len() >= size {
                return Ok((bytes, sum));
            }
        }
    }

    pub(crate) async fn fetch_edit(
        &self,
        p: ProviderKind,
        existing: &[Value],
    ) -> Result<(Result<Vec<Value>, String>, String), String> {
        let (bytes, sum) = self.fetch(&transcript_path(self.directory)).await?;
        let parsed = serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                let items = match v {
                    Value::Object(mut obj) => obj.remove("items"),
                    other => Some(other),
                };
                match items {
                    Some(Value::Array(items)) if items.iter().all(Value::is_object) => Ok(items),
                    _ => Err("expected {\"items\": [ {...}, ... ]}".into()),
                }
            });
        let mut items = match parsed {
            Ok(items) => items,
            Err(err) => return Ok((Err(err), sum)),
        };
        let mut known = BTreeMap::new();
        for item in existing {
            for block in user_blocks_ref(p, item).into_iter().flatten() {
                if let Some(Reference::Inline(img)) = reference(p, block) {
                    known.insert(pointer_of(&img), img);
                }
            }
        }
        let mut cache: BTreeMap<String, Result<Image, String>> = BTreeMap::new();
        for item in &mut items {
            for block in user_blocks(p, item).into_iter().flatten() {
                let Some(Reference::Pointer(ptr)) = reference(p, block) else {
                    continue;
                };
                if ptr.starts_with("https://") || ptr.starts_with("http://") {
                    continue;
                }
                if !cache.contains_key(&ptr) {
                    let img = match known.get(&ptr) {
                        Some(img) => Ok(img.clone()),
                        None => {
                            async {
                                let (data, _) = self
                                    .fetch(ptr.strip_prefix("file://").unwrap_or(&ptr))
                                    .await?;
                                let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
                                    "image/png"
                                } else if data.starts_with(b"\xff\xd8\xff") {
                                    "image/jpeg"
                                } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")
                                {
                                    "image/gif"
                                } else if data.starts_with(b"RIFF")
                                    && data.get(8..12) == Some(b"WEBP")
                                {
                                    "image/webp"
                                } else {
                                    return Err(
                                        "not a supported PNG, JPEG, GIF or WEBP image.".into()
                                    );
                                };
                                Ok(Image(mime.to_owned(), base64::STANDARD.encode(&data)))
                            }
                            .await
                        }
                    };
                    cache.insert(ptr.clone(), img);
                }
                match cache.get(&ptr) {
                    Some(Ok(Image(mime, data))) => {
                        match p {
                            OpenAi => {
                                block["image_url"] = json!(format!("data:{mime};base64,{data}"))
                            }
                            Anthropic => {
                                block["source"] =
                                    json!({ "type": "base64", "media_type": mime, "data": data })
                            }
                            Google => {
                                block["inlineData"] = json!({ "mimeType": mime, "data": data })
                            }
                        }
                        if let Some(obj) = block.as_object_mut() {
                            obj.remove("path");
                        }
                    }
                    Some(Err(reason)) => {
                        let text = format!("[harness] image not sent: {reason}");
                        *block = match p {
                            OpenAi => json!({ "type": "input_text", "text": text }),
                            Anthropic => json!({ "type": "text", "text": text }),
                            Google => json!({ "text": text }),
                        };
                    }
                    None => {}
                }
            }
        }
        Ok((Ok(items), sum))
    }
}
