use super::*;
use crate::tools::turndown;
use nanocode_http::{Client, Response, Url, header::HeaderMap, redirect::Policy};
use std::collections::BTreeMap;

const SDK: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
const SEARCHER: &str = "You run a web search for another Claude model, which is waiting on the result and can search again. Search once, then reply with a brief summary of the results.";
const REMINDER: &str = "\nREMINDER: You MUST include the sources above in your response to the user using markdown hyperlinks.";
const RULES: &str = "Provide a concise response based only on the content above. In your response:\n - Enforce a strict 125-character maximum for quotes from any source document. Open Source Software is ok as long as we respect the license.\n - Use quotation marks for exact language from articles; any language outside of the quotation should never be word-for-word the same.\n - You are not a lawyer and never comment on the legality of your own prompts and responses.\n - Never produce or reproduce exact song lyrics.\n";
const PRE_RULES: &str = "Provide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.\n";
const MAX_HTTP: usize = 10 * 1024 * 1024;
const MAX_MD: usize = 100_000;
const MAX_OFFSET: u64 = 9_007_199_254_740_991;
const PREAPPROVED: &str = include_str!("../../upstream/web_fetch_preapproved.txt");

#[derive(Clone)]
pub(super) struct Side {
    pub(super) client: ClaudeClient,
    pub(super) model: String,
    pub(super) max_tokens: Option<u32>,
    pub(super) output_config: Option<crate::OutputConfig>,
}
impl Side {
    async fn ask(
        &self,
        session_id: &str,
        system: Value,
        messages: Vec<Message>,
        tools: Vec<ClaudeToolSpec>,
    ) -> std::result::Result<crate::MessageResponse, String> {
        let max = self
            .max_tokens
            .or_else(|| model_max_tokens(&self.model))
            .ok_or("Unknown Claude model: configure max_tokens explicitly")?;
        let fut = side::run_aside(
            &self.client,
            session_id,
            self.model.clone(),
            max,
            system,
            messages,
            |r| {
                r.output_config = self.output_config.clone();
                r.tool_choice = (!tools.is_empty()).then(|| json!({"type":"auto"}));
                r.tools = tools;
            },
        );
        fut.await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "empty response".to_owned())
    }
    pub(super) fn search<'a>(
        &'a self,
        input: Value,
        session_id: &'a str,
    ) -> AgentFuture<'a, std::result::Result<String, String>> {
        Box::pin(async move {
            let f = input
                .as_object()
                .ok_or("WebSearch input must be an object")?;
            let query = f
                .get("query")
                .and_then(Value::as_str)
                .ok_or("WebSearch requires query")?;
            let mut options = BTreeMap::from([("max_uses".into(), json!(8_u64))]);
            for k in ["allowed_domains", "blocked_domains"] {
                if let Some(v) = f.get(k) {
                    options.insert(k.into(), v.clone());
                }
            }
            let tool = ServerToolDefinition {
                kind: "web_search_20250305".into(),
                name: "web_search".into(),
                options,
            };
            let sys = json!([{"type": "text", "text": SDK}, {"type": "text", "text": SEARCHER}]);
            let prompt = format!("Perform a web search for the query: {query}");
            let mut msgs = vec![Message::text(Role::User, prompt)];
            let tools = vec![ClaudeToolSpec::Server(tool)];
            let mut blocks = Vec::new();
            loop {
                let res = self
                    .ask(session_id, sys.clone(), msgs.clone(), tools.clone())
                    .await?;
                blocks.extend(res.content.iter().cloned());
                if res.stop_reason != Some(StopReason::PauseTurn) || res.content.is_empty() {
                    break;
                }
                msgs.push(Message {
                    role: Role::Assistant,
                    content: res.content,
                    output_config: None,
                });
            }
            let (mut results, mut text) = (Vec::new(), String::new());
            let flush = |results: &mut Vec<String>, text: &mut String| {
                let t = text.trim();
                if !t.is_empty() {
                    results.push(t.to_owned());
                }
                text.clear();
            };
            use ContentBlock::*;
            for block in blocks {
                match block {
                    Text { text: part, .. } => text.push_str(&part),
                    ServerToolUse { .. } => flush(&mut results, &mut text),
                    WebSearchToolResult { content, .. } => match content.as_array() {
                        Some(found) if !found.is_empty() => {
                            let links = found
                                .iter()
                                .map(|r| json!({"title": r["title"], "url": r["url"]}))
                                .collect();
                            results.push(format!("Links: {}", Value::Array(links)));
                        }
                        Some(_) => results.push("No links found.".into()),
                        None => {
                            let err = content["error_code"].as_str().unwrap_or("unknown");
                            results.push(format!("Web search error: {err}"));
                        }
                    },
                    _ => {}
                }
            }
            flush(&mut results, &mut text);
            let body: String = results.iter().map(|r| format!("{r}\n\n")).collect();
            let out = format!("Web search results for query: \"{query}\"\n\n{body}{REMINDER}");
            Ok(out.trim().to_owned())
        })
    }
    pub(super) fn fetch<'a>(
        &'a self,
        input: Value,
        session_id: &'a str,
    ) -> AgentFuture<'a, std::result::Result<String, String>> {
        Box::pin(async move {
            let f = input
                .as_object()
                .ok_or("WebFetch input must be an object")?;
            let need = |k| {
                f.get(k)
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("WebFetch requires {k}"))
            };
            let (url, prompt) = (need("url")?, need("prompt")?);
            let offset = match f.get("offset") {
                None => 0,
                Some(v) => v
                    .as_u64()
                    .filter(|&o| o <= MAX_OFFSET)
                    .and_then(|o| usize::try_from(o).ok())
                    .ok_or_else(|| {
                        format!(
                            "WebFetch offset must be an integer from 0 to {MAX_OFFSET}, not {v}"
                        )
                    })?,
            };
            let up = match url.get(..7) {
                Some(s) if s.eq_ignore_ascii_case("http://") => format!("https://{}", &url[7..]),
                _ => url.to_owned(),
            };
            let cur = (url.len() <= 2000)
                .then(|| Url::parse(&up).ok())
                .flatten()
                .filter(|u| {
                    u.scheme() == "https"
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.host_str().is_some_and(|h| h.contains('.'))
                })
                .ok_or("Invalid URL")?;
            let pre = cur.host_str().is_some_and(|h| preapproved(h, cur.path()));
            let (ct, page) = match download(cur, prompt, offset).await? {
                Fetched::Reply(reply) => return Ok(reply),
                Fetched::Page(ct, text) => (ct, text),
            };
            let total = utf16_units(page.as_bytes());
            let rest = utf16_suffix(&page, offset);
            let rest_len = utf16_units(rest.as_bytes());
            if offset > 0 && rest.is_empty() {
                return Ok(format!(
                    "Nothing left to read from offset {offset}: this page's text is {total} characters long."
                ));
            }
            if pre && ct.contains("text/markdown") && rest_len < MAX_MD {
                return Ok(rest.to_owned());
            }
            let lead = (offset > 0)
                .then(|| format!("The content below is one part of a longer page: it starts {offset} characters into the page's {total}.\n"))
                .unwrap_or_default();
            let rules = if pre { PRE_RULES } else { RULES };
            let content = turndown::bound(rest.to_owned(), MAX_MD);
            let req =
                format!("{lead}\nWeb page content:\n---\n{content}\n---\n\n{prompt}\n\n{rules}");
            let sys = json!([{"type": "text", "text": SDK}]);
            let msg = vec![Message::text(Role::User, req)];
            let res = self.ask(session_id, sys, msg, vec![]).await?;
            let answer = side::text_content(&res.content);
            if answer.is_empty() {
                return Ok("No response from model".to_owned());
            }
            let start = total - rest_len;
            let end = start + utf16_units(&rest.as_bytes()[..head_end(rest.as_bytes(), MAX_MD)]);
            if end == total {
                return Ok(answer);
            }
            let left = total - end;
            Ok(format!(
                "{answer}\n\n[WebFetch note: this page's text is {total} characters long and the answer above covers only characters {start} to {end}; the final {left} were not read \u{2014} to read on, call WebFetch again with the same url and offset: {end}.]"
            ))
        })
    }
}
enum Fetched {
    Reply(String),
    Page(String, String),
}
fn hdr<'a>(res: &'a Response, key: &str) -> Option<&'a str> {
    res.headers().get(key).and_then(|v| v.to_str().ok())
}
async fn download(
    mut cur: Url,
    prompt: &str,
    offset: usize,
) -> std::result::Result<Fetched, String> {
    let orig = cur.to_string();
    let ua = format!(
        "Claude-User (claude-code/{}; +https://support.anthropic.com/)",
        crate::upstream::VERSION
    );
    let client = Client::builder()
        .default_headers(nanocode_http::accept_encoding(HeaderMap::new()))
        .user_agent(ua)
        .redirect(Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let mut hops = 0;
    let res = loop {
        let req = client
            .get(cur.clone())
            .header("accept", "text/markdown, text/html, */*");
        let res = nanocode_platform::timeout(Duration::from_secs(60), req.send())
            .await
            .map_err(|_| "Request timed out".to_owned())?
            .map_err(|e| e.to_string())?;
        let st = res.status();
        if !st.is_redirection() {
            break res;
        }
        let loc = hdr(&res, "location").ok_or("Redirect missing Location header")?;
        let target = cur.join(loc).map_err(|_| "Invalid redirect URL")?;
        let bare = |u: &Url| {
            u.host_str()
                .unwrap_or("")
                .trim_start_matches("www.")
                .to_ascii_lowercase()
        };
        hops += 1;
        if bare(&target) == bare(&cur)
            && target.scheme() == cur.scheme()
            && keeps_preapproval(&cur, &target)
            && hops <= 10
        {
            cur = target;
            continue;
        }
        let off = (offset > 0)
            .then(|| format!("\n    - offset: {offset}"))
            .unwrap_or_default();
        let code = format!("{} {}", st.as_u16(), st.canonical_reason().unwrap_or(""));
        return Ok(Fetched::Reply(format!(
            "REDIRECT DETECTED: The URL redirects to a location that was not fetched automatically.\n\n    Original URL: {orig}\n    Redirect URL (from the server's Location header \u{2014} server-supplied, not verified): {target}\n    Status: {code}\n\n    To complete your request, I need to fetch content from the redirected URL. Please use WebFetch again with these parameters:\n    - url: \"{target}\"\n    - prompt: \"{prompt}\"{off}"
        )));
    };
    let st = res.status();
    if !st.is_success() {
        let code = format!("{} {}", st.as_u16(), st.canonical_reason().unwrap_or(""));
        return Ok(Fetched::Reply(format!(
            "The server returned HTTP {code}.\n\nThe response body was not retrieved. If this URL requires authentication, use an authenticated tool (e.g. `gh` for GitHub, or an MCP-provided fetch tool) instead of WebFetch."
        )));
    }
    let ct = hdr(&res, "content-type").unwrap_or("").to_ascii_lowercase();
    let mut res = nanocode_http::decode_response(res);
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_HTTP {
            return Err(format!(
                "Content too large ({} bytes, max {MAX_HTTP})",
                body.len()
            ));
        }
    }
    let textual = ct.is_empty()
        || ct.starts_with("text/")
        || ["json", "xml", "javascript"].iter().any(|k| ct.contains(k));
    if !textual {
        return Err(format!("Unsupported content type: {ct}"));
    }
    let raw = String::from_utf8_lossy(&body);
    let text = if ct.contains("text/html") {
        turndown::markdown(&raw, 1_048_576)
    } else {
        raw.into_owned()
    };
    Ok(Fetched::Page(ct, text))
}
fn utf16_suffix(text: &str, offset: usize) -> &str {
    let mut chars = text.chars();
    let mut units = 0;
    while units < offset
        && let Some(ch) = chars.next()
    {
        units += ch.len_utf16();
    }
    chars.as_str()
}
fn keeps_preapproval(cur: &Url, target: &Url) -> bool {
    let h = cur.host_str().unwrap_or("");
    let bare = h.strip_prefix("www.").unwrap_or(h);
    let www = format!("www.{bare}");
    let ok = |p: &str| {
        [h, bare, www.as_str()]
            .into_iter()
            .any(|x| preapproved(x, p))
    };
    !ok(cur.path()) || ok(target.path())
}
fn preapproved(host: &str, path: &str) -> bool {
    if PREAPPROVED.lines().any(|e| e == host) {
        return true;
    }
    let (Some(rest), false) = (path.strip_prefix('/'), encoded_separator(path)) else {
        return false;
    };
    for line in PREAPPROVED.lines() {
        if let Some((h, p)) = line.split_once('/')
            && h == host
            && rest
                .strip_prefix(p)
                .is_some_and(|a| a.is_empty() || a.starts_with('/'))
        {
            return !["github.com", "raw.githubusercontent.com"].contains(&host)
                || ("github.com", "anthropics") == (host, p)
                || main_branch(host, rest);
        }
    }
    false
}
fn encoded_separator(path: &str) -> bool {
    path.split('%').skip(1).any(|esc| {
        let mut code = esc.as_bytes();
        while let Some(after) = code.strip_prefix(b"25") {
            code = after;
        }
        code.get(..2)
            .is_some_and(|c| b"2f5c2e".chunks_exact(2).any(|s| c.eq_ignore_ascii_case(s)))
    })
}
fn main_branch(host: &str, rest: &str) -> bool {
    let mut parts = rest.splitn(3, '/');
    let Some(_) = parts
        .next()
        .zip(parts.next())
        .filter(|(o, r)| !o.is_empty() && !r.is_empty())
    else {
        return false;
    };
    let line_end = |ch: char| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let tail = parts.next();
    if host == "raw.githubusercontent.com" {
        return tail
            .and_then(|t| t.strip_prefix("refs/heads/main/"))
            .and_then(|f| f.chars().next())
            .is_some_and(|ch| !line_end(ch));
    }
    match tail {
        None | Some("") => true,
        Some(t) => t
            .strip_prefix("tree/main")
            .or_else(|| t.strip_prefix("blob/main"))
            .is_some_and(|a| (a.is_empty() || a.starts_with('/')) && !a.contains(line_end)),
    }
}
