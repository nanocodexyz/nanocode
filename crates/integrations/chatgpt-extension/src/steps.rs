use crate::{
    Error,
    proxy::{Extension, Unanswered},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    thread,
    time::{Duration, Instant},
};

pub const GROUP_TITLE_MAX: usize = 32;
const PAGE_WAIT: Duration = Duration::from_secs(10);
const NAVIGATING: Duration = Duration::from_millis(50);

const TRACK: &str = r#"(()=>{if(window.__nanocodeSteps?.document!==String(performance.timeOrigin)){const steps={document:String(performance.timeOrigin),requests:new Map(),next:0,leaving:-1};const begin=()=>{const id=++steps.next;steps.requests.set(id,performance.now());return()=>steps.requests.delete(id)};const fetched=window.fetch;window.fetch=function(...args){const end=begin();return fetched.apply(this,args).finally(end)};const send=XMLHttpRequest.prototype.send;XMLHttpRequest.prototype.send=function(...args){this.addEventListener('loadend',begin(),{once:true});return send.apply(this,args)};window.navigation?.addEventListener('navigate',event=>{if(!event.destination.sameDocument)steps.leaving=performance.now()});addEventListener('beforeunload',()=>{steps.leaving=performance.now()});window.__nanocodeSteps=steps}return[window.__nanocodeSteps.document,performance.now()]})()"#;
const SETTLE: &str = r#"new Promise(resolve=>{const steps=window.__nanocodeSteps;if(steps?.document!==DOCUMENT){resolve('document');return}const since=SINCE,end=performance.now()+LEFT;let calm=performance.now();const observer=new MutationObserver(()=>{calm=performance.now()});observer.observe(document,{subtree:true,childList:true,attributes:true,characterData:true});const poll=setInterval(()=>{const now=performance.now();if(steps.leaving>=since||document.readyState!=='complete'||[...steps.requests.values()].some(at=>at>=since&&now-at<2000))calm=now;if(now-calm>=200||now>end){clearInterval(poll);observer.disconnect();resolve(now>end?'timeout':'quiet')}},20)})"#;
const SELECT_JS: &str = "function(){if(typeof this.select==='function'){this.select();return}const range=document.createRange();range.selectNodeContents(this);const selection=getSelection();selection.removeAllRanges();selection.addRange(range)}";
const SCROLL_JS: &str = "function(sign){let element=this instanceof Element?this:document.elementFromPoint(innerWidth/2,innerHeight/2);while(element&&element!==document.documentElement){const style=getComputedStyle(element);if(/(auto|scroll|overlay)/.test(style.overflowY)&&element.scrollHeight>element.clientHeight)break;element=element.parentElement}const box=element&&element!==document.documentElement?element:document.scrollingElement;box.scrollBy({top:sign*0.8*(box===document.scrollingElement?innerHeight:box.clientHeight),behavior:'instant'})}";

fn is_transparent(role: &str) -> bool {
    matches!(
        role,
        "" | "none"
            | "generic"
            | "GenericContainer"
            | "InlineTextBox"
            | "LineBreak"
            | "RootWebArea"
            | "WebArea"
            | "Section"
            | "presentation"
            | "Pre"
            | "Div"
            | "paragraph"
            | "LabelText"
    )
}

fn is_actionable(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "checkbox"
            | "radio"
            | "switch"
            | "slider"
            | "spinbutton"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "option"
            | "tab"
            | "treeitem"
            | "listbox"
            | "textField"
            | "TextField"
    )
}

fn is_leaf(role: &str) -> bool {
    matches!(
        role,
        "heading" | "img" | "image" | "cell" | "columnheader" | "rowheader" | "label"
    )
}

#[derive(Clone, Debug)]
pub struct Reference {
    pub node: u64,
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub text: String,
    pub refs: HashMap<String, Reference>,
}

#[derive(Clone, Debug, Default)]
pub struct Numbering {
    nodes: HashMap<u64, String>,
    next: usize,
}

struct Mark {
    document: String,
    since: f64,
}

#[derive(Default)]
struct Tab {
    session: String,
    turn: String,
    refs: HashMap<String, Reference>,
    numbering: Numbering,
}

#[derive(Default)]
pub struct Tabs {
    tabs: HashMap<u64, Tab>,
    titles: HashMap<String, String>,
    active: HashMap<(String, String), Instant>,
    collapsed: HashSet<u64>,
    unmanaged: bool,
    fresh: HashMap<String, u32>,
}

struct TabCdp<'a> {
    ext: &'a mut Extension,
    session: &'a str,
    turn: &'a str,
    tab: u64,
}

impl TabCdp<'_> {
    fn cdp(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        self.ext
            .cdp(self.session, self.turn, self.tab, method, params)
    }

    fn eval(&mut self, expr: &str) -> Result<Value, Error> {
        self.ext.evaluate(self.session, self.turn, self.tab, expr)
    }

    fn call_node(&mut self, node: u64, decl: &str, args: Option<Value>) -> Result<Value, Error> {
        let obj = self.cdp("DOM.resolveNode", json!({"backendNodeId": node}))?;
        let mut p = json!({"objectId": obj["object"]["objectId"], "functionDeclaration": decl});
        if let Some(args) = args {
            p["arguments"] = args;
        }
        self.cdp("Runtime.callFunctionOn", p)
    }

    fn attach(&mut self) -> Result<Value, Error> {
        self.ext.rpc(
            "attach",
            json!({"session_id": self.session, "turn_id": self.turn, "tabId": self.tab, "networkPolicy": {"constraints": []}}),
        )
    }

    fn detach(&mut self) {
        let _ = self.ext.rpc(
            "detach",
            json!({"session_id": self.session, "turn_id": self.turn, "tabId": self.tab}),
        );
    }

    fn mark(&mut self) -> Option<Mark> {
        let m = self.eval(TRACK).ok()?;
        Some(Mark {
            document: m[0].as_str()?.to_owned(),
            since: m[1].as_f64()?,
        })
    }

    fn settle(&mut self, mut mark: Option<Mark>) -> Result<(), Error> {
        let deadline = Instant::now() + PAGE_WAIT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Some(Mark { document, since }) = &mark else {
                mark = self.mark().map(|m| Mark { since: 0.0, ..m });
                if mark.is_none() {
                    thread::sleep(NAVIGATING);
                }
                continue;
            };
            let expr = SETTLE
                .replace("DOCUMENT", &json!(document).to_string())
                .replace("SINCE", &since.to_string())
                .replace("LEFT", &left.as_millis().to_string());
            match self.eval(&expr) {
                Ok(v) if v == "document" => mark = None,
                Ok(_) => return Ok(()),
                Err(_) => {
                    mark = None;
                    thread::sleep(NAVIGATING);
                }
            }
        }
        Err("page did not finish loading".into())
    }

    fn press(&mut self, spec: &str) -> Result<(), Error> {
        let mut parts: Vec<&str> = spec.split('+').map(str::trim).collect();
        let key = parts.pop().unwrap_or("");
        let mut modifiers = 0;
        for part in parts {
            modifiers |= match part {
                "Alt" => 1,
                "Control" | "Ctrl" => 2,
                "Meta" | "Cmd" | "Command" => 4,
                "Shift" => 8,
                _ => return Err(format!("unknown key {spec}").into()),
            };
        }
        let named = match key {
            "Enter" => Some((13, "\r")),
            "Tab" => Some((9, "")),
            "Escape" => Some((27, "")),
            "Backspace" => Some((8, "")),
            "Delete" => Some((46, "")),
            "ArrowUp" => Some((38, "")),
            "ArrowDown" => Some((40, "")),
            "ArrowLeft" => Some((37, "")),
            "ArrowRight" => Some((39, "")),
            "PageUp" => Some((33, "")),
            "PageDown" => Some((34, "")),
            "Space" => Some((32, " ")),
            _ => None,
        };
        if named.is_none() && key.chars().count() != 1 {
            return Err(format!("unknown key {spec}").into());
        }
        let upper = key.to_ascii_uppercase();
        let letter = upper.bytes().all(|b| b.is_ascii_uppercase());
        let digit = key.bytes().all(|b| b.is_ascii_digit());
        let code = if named.is_some() {
            key.to_owned()
        } else if letter {
            format!("Key{upper}")
        } else if digit {
            format!("Digit{key}")
        } else {
            String::new()
        };
        let number = named.map_or_else(
            || {
                if letter || digit {
                    i32::from(upper.bytes().next().unwrap_or(0))
                } else {
                    0
                }
            },
            |(n, _)| n,
        );
        let text = if modifiers & !8 == 0 {
            named.map_or(key, |(_, t)| t)
        } else {
            ""
        };
        let key_val = if key == "Space" { " " } else { key };
        let down = if text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        };
        let mut ev = json!({"type": down, "key": key_val, "code": code, "windowsVirtualKeyCode": number, "modifiers": modifiers, "text": text});
        self.cdp("Input.dispatchKeyEvent", ev.clone())?;
        ev["type"] = "keyUp".into();
        if let Some(map) = ev.as_object_mut() {
            map.remove("text");
        }
        self.cdp("Input.dispatchKeyEvent", ev)?;
        Ok(())
    }
}

pub fn group_title(title: &str) -> Option<String> {
    let words = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() {
        return None;
    }
    if words.chars().count() <= GROUP_TITLE_MAX {
        return Some(words);
    }
    let cut: String = words.chars().take(GROUP_TITLE_MAX - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

fn url(value: &str) -> Result<String, Error> {
    let parsed = nanocode_url::Url::parse(value)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("browser URL must be an absolute http(s) URL without credentials".into());
    }
    Ok(parsed.to_string())
}

fn site(value: &str) -> String {
    nanocode_url::Url::parse(value)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "the page".into())
}

fn ax_text(node: &Value) -> String {
    match &node["value"] {
        Value::String(s) => s.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn clipped(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

pub fn snapshot(nodes: &[Value], offset: usize) -> Snapshot {
    numbered(nodes, offset, &mut Numbering::default())
}

struct Walk<'a> {
    by_id: HashMap<&'a str, &'a Value>,
    seen: HashSet<String>,
    lines: Vec<String>,
    refs: HashMap<String, Reference>,
    length: usize,
    cut: bool,
    offset: usize,
    walked: usize,
    numbering: &'a mut Numbering,
}

impl Walk<'_> {
    fn visit(&mut self, node: &Value, depth: usize) {
        let id = node["nodeId"].as_str().unwrap_or("");
        if self.cut || !self.seen.insert(id.into()) {
            return;
        }
        let (role, name) = (ax_text(&node["role"]), ax_text(&node["name"]));
        let ignored = node["ignored"] == true || is_transparent(&role);
        if !ignored {
            let indent = "  ".repeat(depth.min(30));
            let mut reference = None;
            let line = if role == "StaticText" || role == "text" {
                if name.is_empty() {
                    String::new()
                } else {
                    format!("{indent}- text: {}", json!(clipped(&name, 200)))
                }
            } else {
                let mut line = format!("{indent}- {role}");
                if !name.is_empty() {
                    let _ = write!(line, " {}", json!(clipped(&name, 200)));
                }
                let (mut focusable, mut node_url) = (false, String::new());
                for prop in node["properties"].as_array().into_iter().flatten() {
                    let key = prop["name"].as_str().unwrap_or("");
                    let val = &prop["value"]["value"];
                    match key {
                        "level" if val.is_number() => {
                            let _ = write!(line, " [level={val}]");
                        }
                        "focusable" if val == true => focusable = true,
                        "url" if node_url.is_empty() => node_url = ax_text(&prop["value"]),
                        "checked" | "disabled" | "expanded" | "selected" | "pressed"
                        | "required" | "focused"
                            if !val.is_null() && val != false && val != "false" =>
                        {
                            if val == true || val == "true" {
                                let _ = write!(line, " [{key}]");
                            } else {
                                let _ = write!(line, " [{key}={val}]");
                            }
                        }
                        _ => {}
                    }
                }
                if (is_actionable(&role) || focusable)
                    && let Some(dom) = node["backendDOMNodeId"].as_u64()
                {
                    let key = self
                        .numbering
                        .nodes
                        .entry(dom)
                        .or_insert_with(|| {
                            self.numbering.next += 1;
                            format!("e{}", self.numbering.next)
                        })
                        .clone();
                    let _ = write!(line, " [ref={key}]");
                    let label = if name.is_empty() {
                        role.clone()
                    } else {
                        format!("{role} “{}”", clipped(&name, 60))
                    };
                    reference = Some((key, Reference { node: dom, label }));
                }
                if !node_url.is_empty() {
                    let _ = write!(line, " [url={}]", clipped(&node_url, 500));
                }
                let value = ax_text(&node["value"]);
                if !value.is_empty() && value != name && value != node_url {
                    let _ = write!(line, ": {}", json!(clipped(&value, 200)));
                }
                line
            };
            if !line.is_empty() {
                if self.walked < self.offset {
                    self.walked += 1;
                } else if self.length + line.len() + 1 > 30000 {
                    self.cut = true;
                    return;
                } else {
                    self.length += line.len() + 1;
                    self.walked += 1;
                    self.lines.push(line);
                    if let Some((key, target)) = reference {
                        self.refs.insert(key, target);
                    }
                }
            }
        }
        if !ignored
            && !name.is_empty()
            && (is_actionable(&role) || is_leaf(&role) || role == "text" || role == "StaticText")
        {
            return;
        }
        for child in node["childIds"].as_array().into_iter().flatten() {
            if let Some(next) = child.as_str().and_then(|id| self.by_id.get(id)).copied() {
                self.visit(next, depth + usize::from(!ignored));
            }
        }
    }
}

pub fn numbered(nodes: &[Value], offset: usize, numbering: &mut Numbering) -> Snapshot {
    let present: HashSet<u64> = nodes
        .iter()
        .filter_map(|n| n["backendDOMNodeId"].as_u64())
        .collect();
    numbering.nodes.retain(|n, _| present.contains(n));
    let by_id: HashMap<_, _> = nodes
        .iter()
        .filter_map(|n| Some((n["nodeId"].as_str()?, n)))
        .collect();
    let children: HashSet<_> = nodes
        .iter()
        .flat_map(|n| {
            n["childIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let mut walk = Walk {
        by_id,
        seen: HashSet::new(),
        lines: Vec::new(),
        refs: HashMap::new(),
        length: 0,
        cut: false,
        offset,
        walked: 0,
        numbering,
    };
    for node in nodes {
        if node["nodeId"]
            .as_str()
            .is_some_and(|id| !children.contains(id))
        {
            walk.visit(node, 0);
        }
    }
    if offset > 0 {
        walk.lines.insert(
            0,
            if walk.walked < offset {
                format!(
                    "… offset {offset} is past the end: the snapshot has {} lines; offset 0 reads it from the top.",
                    walk.walked
                )
            } else {
                format!("… {offset} lines above (offset {offset}); offset 0 reads from the top.")
            },
        );
    }
    if walk.cut {
        walk.lines.push(format!(
            "… snapshot cut at 30000 characters after line {0}; snapshot with offset {0} reads on, or open a more specific page.",
            walk.walked
        ));
    }
    Snapshot {
        text: walk.lines.join("\n"),
        refs: walk.refs,
    }
}

impl Tabs {
    fn read(
        &mut self,
        cdp: &mut TabCdp<'_>,
        screenshot: bool,
        offset: usize,
    ) -> Result<Value, Error> {
        let current_url = cdp.eval("location.href")?;
        let title = cdp.eval("document.title")?;
        let tree = cdp.cdp("Accessibility.getFullAXTree", json!({}))?;
        let known = self.tabs.get_mut(&cdp.tab).ok_or("tab closed")?;
        let nodes = tree["nodes"]
            .as_array()
            .ok_or("extension returned no accessibility tree")?;
        let Snapshot { text, refs } = numbered(nodes, offset, &mut known.numbering);
        known.refs = refs;
        let mut result =
            json!({"tab": cdp.tab, "url": current_url, "title": title, "snapshot": text});
        if screenshot {
            let img = cdp.cdp(
                "Page.captureScreenshot",
                json!({"format": "jpeg", "quality": 70, "captureBeyondViewport": false}),
            )?;
            result["screenshot"] = json!({"media_type": "image/jpeg", "data": img["data"]});
        }
        Ok(result)
    }

    fn collapse(&mut self, ext: &mut Extension, namespace: &str, common: &Value, tab: u64) {
        if self.unmanaged {
            return;
        }
        let mut call = |module: &str, method: &str, args: Value| {
            let mut p = common.clone();
            p["type"] = "browser_management_call".into();
            p["browser_id"] = namespace.into();
            p["namespace"] = module.into();
            p["method"] = method.into();
            p["args"] = args;
            ext.rpc("executeUnhandledCommand", p)
                .map(|r| r["value"].clone())
        };
        let Ok(info) = call("tabs", "get", json!([tab])) else {
            self.unmanaged = true;
            return;
        };
        if let Some(group) = info["groupId"].as_i64().and_then(|g| u64::try_from(g).ok())
            && !self.collapsed.contains(&group)
            && call("tabGroups", "update", json!([group, {"collapsed": true}])).is_ok()
        {
            self.collapsed.insert(group);
        }
    }

    fn session_id(&self, namespace: &str, session: &str) -> String {
        match self.fresh.get(session) {
            Some(g) => format!("{namespace}:{session}:{g}"),
            None => format!("{namespace}:{session}"),
        }
    }

    pub(crate) fn step(
        &mut self,
        ext: &mut Extension,
        namespace: &str,
        owner: &str,
        session: &str,
        turn: Option<&str>,
        input: &Value,
    ) -> Result<(String, Value), Error> {
        match self.step_in(ext, namespace, owner, session, turn, input) {
            Err(error) if error.downcast_ref::<Unanswered>().is_some() => {
                *self.fresh.entry(session.to_owned()).or_default() += 1;
                self.tabs.retain(|_, tab| tab.session != session);
                Err(format!(
                    "{error} {owner} moved this thread to a new browser session, so its earlier tabs are no longer reachable: open a new tab."
                )
                .into())
            }
            result => result,
        }
    }

    fn step_in(
        &mut self,
        ext: &mut Extension,
        namespace: &str,
        owner: &str,
        session: &str,
        turn: Option<&str>,
        input: &Value,
    ) -> Result<(String, Value), Error> {
        let session_id = self.session_id(namespace, session);
        let fallback = format!("{namespace}-no-turn");
        let turn = turn.unwrap_or(&fallback);
        self.active
            .insert((session.to_owned(), turn.to_owned()), Instant::now());
        let common = json!({"session_id": session_id, "turn_id": turn});
        let action = input["action"].as_str().ok_or("missing browser action")?;
        let opened = action == "open";
        let target_url = opened
            .then(|| url(input["url"].as_str().ok_or("missing URL")?))
            .transpose()?;
        let new_tab = || Tab {
            session: session.into(),
            turn: turn.into(),
            ..Tab::default()
        };
        let tab = if opened {
            let tab = ext.rpc("createTab", common.clone())?["id"]
                .as_u64()
                .ok_or("extension returned no tab ID")?;
            self.collapse(ext, namespace, &common, tab);
            self.tabs.insert(tab, new_tab());
            tab
        } else {
            let tab = input["tab"].as_u64().ok_or("missing browser tab")?;
            match self.tabs.get_mut(&tab) {
                Some(known) if known.session == session => known.turn = turn.into(),
                None if ext.rpc("getTabs", common.clone()).is_ok_and(|tabs| {
                    tabs.as_array()
                        .is_some_and(|t| t.iter().any(|i| i["id"].as_u64() == Some(tab)))
                }) =>
                {
                    self.tabs.insert(tab, new_tab());
                }
                _ => {
                    return Err(format!(
                        "tab is not one of this session's {owner} tabs; open one first"
                    )
                    .into());
                }
            }
            tab
        };
        let mut cdp = TabCdp {
            ext,
            session: &session_id,
            turn,
            tab,
        };
        if action == "close" {
            cdp.attach()?;
            let closed = cdp.cdp("Page.close", json!({}));
            cdp.detach();
            closed?;
            self.tabs.remove(&tab);
            return Ok((
                "Closed a browser tab".into(),
                json!({"tab": tab, "closed": true}),
            ));
        }
        let result = (|| {
            cdp.attach()?;
            cdp.cdp(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
            )?;
            let current_url = if let Some(ref value) = target_url {
                cdp.cdp("Page.navigate", json!({"url": value}))?;
                cdp.settle(None)?;
                value.clone()
            } else {
                cdp.eval("location.href")?
                    .as_str()
                    .ok_or("missing tab URL")?
                    .to_owned()
            };
            let mark = matches!(action, "click" | "type" | "press" | "navigate")
                .then(|| cdp.mark())
                .flatten();
            let host = site(&current_url);
            let summary = match action {
                "open" => format!("Opened {host}"),
                "snapshot" => format!("Read {host}"),
                "click" => {
                    let (node, label) = self.target(tab, input)?;
                    let _ = cdp.cdp("DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": node}));
                    let quads = cdp.cdp("DOM.getContentQuads", json!({"backendNodeId": node}))?;
                    let v: Vec<f64> = quads["quads"][0]
                        .as_array()
                        .ok_or("element is not visible; take a new snapshot")?
                        .iter()
                        .filter_map(Value::as_f64)
                        .collect();
                    if v.len() != 8 {
                        return Err("invalid element position".into());
                    }
                    let (x, y) = (
                        (v[0] + v[2] + v[4] + v[6]) / 4.0,
                        (v[1] + v[3] + v[5] + v[7]) / 4.0,
                    );
                    for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
                        cdp.cdp(
                            "Input.dispatchMouseEvent",
                            json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1}),
                        )?;
                    }
                    cdp.settle(mark)?;
                    format!("Clicked {label} on {host}")
                }
                "type" => {
                    let (node, label) = self.target(tab, input)?;
                    cdp.cdp("DOM.focus", json!({"backendNodeId": node}))?;
                    cdp.call_node(node, SELECT_JS, None)?;
                    let text = input["text"].as_str().unwrap_or("");
                    if text.is_empty() {
                        cdp.press("Backspace")?;
                    } else {
                        cdp.cdp("Input.insertText", json!({"text": text}))?;
                    }
                    let submit = input["submit"] == true;
                    if submit {
                        cdp.press("Enter")?;
                    }
                    cdp.settle(mark)?;
                    format!(
                        "Typed into {label} on {host}{}",
                        if submit { " and pressed Enter" } else { "" }
                    )
                }
                "press" => {
                    let key = input["key"].as_str().ok_or("missing key")?;
                    cdp.press(key)?;
                    cdp.settle(mark)?;
                    format!("Pressed {key} on {host}")
                }
                "scroll" => {
                    let sign = if input["direction"] == "up" { -1 } else { 1 };
                    if !input["ref"].is_null() {
                        let (node, _) = self.target(tab, input)?;
                        cdp.call_node(node, SCROLL_JS, Some(json!([{"value": sign}])))?;
                    } else {
                        cdp.eval(&format!("({SCROLL_JS}).call(null,{sign})"))?;
                    }
                    format!(
                        "Scrolled {} on {host}",
                        if sign < 0 { "up" } else { "down" }
                    )
                }
                "navigate" => {
                    let dst = input["url"].as_str().ok_or("missing destination")?;
                    match dst {
                        "back" | "forward" => drop(cdp.eval(&format!("history.{dst}()"))?),
                        "reload" => drop(cdp.cdp("Page.reload", json!({}))?),
                        other => drop(cdp.cdp("Page.navigate", json!({"url": url(other)?}))?),
                    }
                    cdp.settle(mark)?;
                    let target = if matches!(dst, "back" | "forward" | "reload") {
                        &current_url
                    } else {
                        dst
                    };
                    format!("Navigated {}", site(target))
                }
                _ => return Err(format!("unknown browser action {action}").into()),
            };
            let offset =
                usize::try_from(input["offset"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
            Ok((
                summary,
                self.read(&mut cdp, input["screenshot"] == true, offset)?,
            ))
        })();
        cdp.detach();
        if result.is_err() && opened {
            let _ = cdp.cdp("Page.close", json!({}));
            self.tabs.remove(&tab);
        }
        result
    }

    pub(crate) fn name(
        &mut self,
        ext: &mut Extension,
        namespace: &str,
        session: &str,
        turn: Option<&str>,
        title: &str,
    ) -> Result<(), Error> {
        let Some(title) = group_title(title) else {
            return Ok(());
        };
        let session_id = self.session_id(namespace, session);
        if self.titles.get(&session_id) == Some(&title) {
            return Ok(());
        }
        let fallback = format!("{namespace}-no-turn");
        ext.rpc(
            "nameSession",
            json!({"session_id": session_id, "turn_id": turn.unwrap_or(&fallback), "name": title}),
        )?;
        self.titles.insert(session_id, title);
        Ok(())
    }

    pub(crate) fn end_turn(
        &mut self,
        ext: &mut Extension,
        namespace: &str,
        session: &str,
        turn: &str,
    ) -> Result<(), Error> {
        self.active.remove(&(session.to_owned(), turn.to_owned()));
        self.tabs
            .retain(|_, tab| tab.session != session || tab.turn != turn);
        ext.rpc(
            "turnEnded",
            json!({"session_id": self.session_id(namespace, session), "turn_id": turn}),
        )
        .map(drop)
    }

    pub(crate) fn end_idle(
        &mut self,
        ext: &mut Extension,
        namespace: &str,
        idle: Duration,
    ) -> Result<(), Error> {
        let now = Instant::now();
        let ended: Vec<_> = self
            .active
            .iter()
            .filter(|(_, last)| now.saturating_duration_since(**last) >= idle)
            .map(|(turn, _)| turn.clone())
            .collect();
        let mut failure = None;
        for (session, turn) in ended {
            if let Err(error) = self.end_turn(ext, namespace, &session, &turn) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn target(&self, tab: u64, input: &Value) -> Result<(u64, String), Error> {
        let key = input["ref"]
            .as_str()
            .ok_or("missing ref; take a new snapshot")?;
        self.tabs
            .get(&tab)
            .and_then(|t| t.refs.get(key))
            .map(|r| (r.node, r.label.clone()))
            .ok_or_else(|| format!("unknown ref {key}; take a new snapshot").into())
    }
}
