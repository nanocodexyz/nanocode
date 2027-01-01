use crate::{
    Bridge, EDGE_EXTENSION_ID, EDGE_ORIGIN, EXTENSION_ID, Error, ORIGIN,
    bridge::{host_path, live_record, random_prefix, started_path},
    link::REDIAL,
    steps::Tabs,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const MAX_NATIVE: usize = 8 * 1024 * 1024;
pub const MAX_RESPONSE: usize = 1024 * 1024;

const RESPONSES: usize = 256;
const OUTGOING: usize = 64;
const HOST_LINES: usize = 64;
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FROM_BROWSER: usize = 64 * 1024 * 1024;
const ID_PEEK: usize = 256;

fn read_exact_len(reader: &mut impl Read) -> io::Result<usize> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    Ok(u32::from_ne_bytes(length) as usize)
}

fn read_bytes(reader: &mut impl Read, size: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    if reader.take(size as u64).read_to_end(&mut body)? != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(body)
}

pub fn read_body(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let size = read_exact_len(reader)?;
    if size > MAX_NATIVE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native message exceeds 8 MiB",
        ));
    }
    read_bytes(reader, size)
}

pub fn write_body(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    writer.write_all(&(body.len() as u32).to_ne_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

fn frame(value: &Value) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(value)?;
    if body.len() > MAX_RESPONSE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native response exceeds 1 MiB",
        ));
    }
    Ok(body)
}

pub fn standalone_reply(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    message["method"].as_str()?;
    Some(if message["method"] == "ping" {
        json!({"jsonrpc":"2.0","id":id,"result":{}})
    } else {
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
    })
}

#[derive(Debug)]
pub(crate) struct Unanswered(String);

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unanswered {}

enum Incoming {
    Message(Vec<u8>),
    Oversized { head: Vec<u8>, size: usize },
}

fn read_incoming(reader: &mut impl Read, max: usize) -> io::Result<Incoming> {
    let size = read_exact_len(reader)?;
    if size <= max {
        return Ok(Incoming::Message(read_bytes(reader, size)?));
    }
    let mut head = Vec::new();
    reader.take(ID_PEEK as u64).read_to_end(&mut head)?;
    let rest = (size - head.len()) as u64;
    if io::copy(&mut reader.take(rest), &mut io::sink())? != rest {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Incoming::Oversized { head, size })
}

fn reply_id(head: &[u8], prefix: &str) -> Option<String> {
    let text = String::from_utf8_lossy(head);
    let start = text.find("\"id\":\"")? + 6;
    let id = &text[start..start + text[start..].find('"')?];
    id.starts_with(prefix).then(|| id.to_owned())
}

fn pump(
    input: &mut impl Read,
    max: usize,
    prefix: &str,
    sender: &mpsc::SyncSender<Value>,
    mut to_original: Option<&mut dyn Write>,
    answer: &mpsc::SyncSender<Vec<u8>>,
) {
    while let Ok(incoming) = read_incoming(input, max) {
        let body = match incoming {
            Incoming::Message(body) => body,
            Incoming::Oversized { head, size } => {
                if let Some(id) = reply_id(&head, prefix) {
                    let message = format!(
                        "the extension's answer was {} MiB, more than the {} MiB the connector reads",
                        size.div_ceil(1024 * 1024),
                        max / (1024 * 1024)
                    );
                    if sender
                        .send(json!({"id": id, "error": {"message": message}}))
                        .is_err()
                    {
                        break;
                    }
                }
                continue;
            }
        };
        let message = serde_json::from_slice::<Value>(&body);
        let ours = message.as_ref().is_ok_and(|m| {
            m["method"].is_null() && m["id"].as_str().is_some_and(|id| id.starts_with(prefix))
        });
        if ours {
            if let Ok(message) = message
                && sender.send(message).is_err()
            {
                break;
            }
        } else if let Some(ref mut to_original) = to_original {
            if write_body(to_original, &body).is_err() {
                break;
            }
        } else if let Some(reply) = message.ok().as_ref().and_then(standalone_reply)
            && frame(&reply)
                .ok()
                .and_then(|body| answer.send(body).ok())
                .is_none()
        {
            break;
        }
    }
}

pub(crate) struct Extension {
    responses: mpsc::Receiver<Value>,
    output: mpsc::SyncSender<Vec<u8>>,
    connected: Arc<AtomicBool>,
    upstream: Option<Child>,
    prefix: String,
    owner: String,
    alternative: Option<String>,
    next: u64,
    timeout: Duration,
}

impl Extension {
    fn start(original: Option<&Path>, args: &[String], bridge: &Bridge) -> Result<Self, Error> {
        let (sender, responses) = mpsc::sync_channel(RESPONSES);
        let (output, outgoing) = mpsc::sync_channel::<Vec<u8>>(OUTGOING);
        let connected = Arc::new(AtomicBool::new(true));
        let prefix = random_prefix(&bridge.namespace)?;
        let writer_live = Arc::clone(&connected);
        thread::spawn(move || {
            let mut stdout = io::stdout();
            for body in outgoing {
                if write_body(&mut stdout, &body).is_err() {
                    writer_live.store(false, Ordering::Release);
                    break;
                }
            }
        });
        let (upstream, mut to_original) = match original {
            Some(original) => {
                let mut upstream = Command::new(original)
                    .args(args)
                    .current_dir(
                        original
                            .parent()
                            .ok_or("original host has no executable directory")?,
                    )
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .spawn()?;
                let to_original = upstream.stdin.take().ok_or("original host has no stdin")?;
                let mut from_original = upstream
                    .stdout
                    .take()
                    .ok_or("original host has no stdout")?;
                let (forward, live) = (output.clone(), Arc::clone(&connected));
                thread::spawn(move || {
                    while let Ok(body) = read_body(&mut from_original) {
                        if forward.send(body).is_err() {
                            break;
                        }
                    }
                    live.store(false, Ordering::Release);
                });
                (Some(upstream), Some(to_original))
            }
            None => (None, None),
        };
        let (own_prefix, answer, reader_live) =
            (prefix.clone(), output.clone(), Arc::clone(&connected));
        thread::spawn(move || {
            let mut input = io::stdin().lock();
            pump(
                &mut input,
                MAX_FROM_BROWSER,
                &own_prefix,
                &sender,
                to_original.as_mut().map(|pipe| pipe as &mut dyn Write),
                &answer,
            );
            reader_live.store(false, Ordering::Release);
        });
        Ok(Self {
            responses,
            output,
            connected,
            upstream,
            prefix,
            owner: bridge.owner.clone(),
            alternative: bridge.alternative.clone(),
            next: 0,
            timeout: RPC_TIMEOUT,
        })
    }

    fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub(crate) fn rpc(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        self.next += 1;
        let id = format!("{}{}", self.prefix, self.next);
        let mut body = frame(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            match self.output.try_send(body) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) if Instant::now() < deadline => {
                    body = returned;
                    thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Full(_)) => {
                    return Err(format!("{method}: the browser is not reading").into());
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "extension disconnected",
                    )
                    .into());
                }
            }
        }
        loop {
            let reply = match self
                .responses
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(reply) => reply,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let alternative = self
                        .alternative
                        .as_deref()
                        .map_or_else(String::new, |alt| format!("; or to {alt}"));
                    return Err(Unanswered(format!(
                        "The ChatGPT extension did not answer {}'s {method} request within {} seconds; whether it took effect is unknown. Ask the user to open the ChatGPT extension in that browser, check they are signed in to ChatGPT there and that it may use the browser, then try again{alternative}.",
                        self.owner,
                        self.timeout.as_secs()
                    ))
                    .into());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "The ChatGPT extension disconnected before answering {}'s {method} request; whether it took effect is unknown. Ask the user to check the extension is on, then try again.",
                        self.owner
                    )
                    .into());
                }
            };
            if reply["id"] != id {
                continue;
            }
            if !reply["error"].is_null() {
                return Err(format!(
                    "{method}: {}",
                    reply["error"]["message"]
                        .as_str()
                        .unwrap_or("extension request failed")
                )
                .into());
            }
            return Ok(reply["result"].clone());
        }
    }

    pub(crate) fn cdp(
        &mut self,
        session: &str,
        turn: &str,
        tab: u64,
        method: &str,
        params: Value,
    ) -> Result<Value, Error> {
        self.rpc(
            "executeCdp",
            json!({"session_id":session,"turn_id":turn,"target":{"tabId":tab},"method":method,"commandParams":params}),
        )
    }

    pub(crate) fn evaluate(
        &mut self,
        session: &str,
        turn: &str,
        tab: u64,
        expression: &str,
    ) -> Result<Value, Error> {
        let result = self.cdp(
            session,
            turn,
            tab,
            "Runtime.evaluate",
            json!({"expression":expression,"returnByValue":true,"awaitPromise":true}),
        )?;
        if !result["exceptionDetails"].is_null() {
            return Err(format!(
                "page evaluation failed: {}",
                result["exceptionDetails"]["text"]
            )
            .into());
        }
        Ok(result["result"]["value"].clone())
    }
}

impl Drop for Extension {
    fn drop(&mut self) {
        self.connected.store(false, Ordering::Release);
        if let Some(ref mut upstream) = self.upstream {
            let _ = upstream.kill();
            let _ = upstream.wait();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Handshake {
    Controls,
    Refused,
    Forwards,
}

pub struct Connection {
    extension: Extension,
    handshake: Handshake,
    record: PathBuf,
    owner: String,
    namespace: String,
}

impl Bridge {
    pub fn connect(
        &self,
        manifest: &Path,
        browser: &str,
        args: &[String],
    ) -> Result<Connection, Error> {
        let marker = started_path(&self.record_path(&self.browser_root(browser)?)?);
        let _ = fs::write(&marker, "");
        let result = self.open(manifest, browser, args);
        let failure = match result {
            Err(ref error) => Some(error.to_string()),
            Ok(ref conn) if conn.handshake == Handshake::Refused => {
                Some("the ChatGPT extension did not answer the getInfo handshake".into())
            }
            Ok(_) => None,
        };
        if let Some(failure) = failure {
            let _ = fs::write(&marker, failure);
        }
        result
    }

    fn open(&self, manifest: &Path, browser: &str, args: &[String]) -> Result<Connection, Error> {
        let origin = args.first().ok_or("missing extension origin")?;
        let root = self.browser_root(browser)?;
        if manifest != host_path(&root) {
            return Err("native-host registration does not belong to this browser".into());
        }
        let record_path = self.record_path(&root)?;
        let launcher = self.launcher_path(&root)?;
        let record = self.registration(&root)?;
        if !self.owns(manifest, &launcher) {
            return Err(format!(
                "{} no longer owns this native-host registration",
                self.owner
            )
            .into());
        }
        let upstream = self.upstream_of(&record)?;
        if !upstream
            .origins
            .as_array()
            .is_some_and(|allowed| allowed.iter().any(|entry| entry == origin))
        {
            return Err("original OpenAI host does not allow this extension".into());
        }
        let mut extension = Extension::start(upstream.executable.as_deref(), args, self)?;
        let expected = match origin.as_str() {
            ORIGIN => Some(EXTENSION_ID),
            EDGE_ORIGIN => Some(EDGE_EXTENSION_ID),
            _ => None,
        };
        let handshake = match expected {
            None => Handshake::Forwards,
            Some(expected)
                if extension
                    .rpc("getInfo", json!({}))
                    .is_ok_and(|info| info["metadata"]["extensionId"] == expected) =>
            {
                Handshake::Controls
            }
            Some(_) => Handshake::Refused,
        };
        Ok(Connection {
            extension,
            handshake,
            record: record_path,
            owner: self.owner.clone(),
            namespace: self.namespace.clone(),
        })
    }
}

impl Connection {
    pub fn controls(&self) -> bool {
        self.handshake == Handshake::Controls
    }

    pub fn connected(&self) -> bool {
        self.extension.connected()
    }

    pub fn owned(&self) -> bool {
        live_record(&self.record)
    }

    pub fn live(&self) -> bool {
        self.controls() && self.connected() && self.owned()
    }

    pub fn step(
        &mut self,
        tabs: &mut Tabs,
        session: &str,
        turn: Option<&str>,
        input: &Value,
    ) -> Result<(String, Value), Error> {
        self.controlled()?;
        tabs.step(
            &mut self.extension,
            &self.namespace,
            &self.owner,
            session,
            turn,
            input,
        )
    }

    pub fn name_session(
        &mut self,
        tabs: &mut Tabs,
        session: &str,
        turn: Option<&str>,
        title: &str,
    ) -> Result<(), Error> {
        self.controlled()?;
        tabs.name(&mut self.extension, &self.namespace, session, turn, title)
    }

    pub fn end_turn(&mut self, tabs: &mut Tabs, session: &str, turn: &str) -> Result<(), Error> {
        self.controlled()?;
        tabs.end_turn(&mut self.extension, &self.namespace, session, turn)
    }

    pub fn end_idle(&mut self, tabs: &mut Tabs, idle: Duration) -> Result<(), Error> {
        self.controlled()?;
        tabs.end_idle(&mut self.extension, &self.namespace, idle)
    }

    fn controlled(&self) -> Result<(), Error> {
        if self.controls() {
            Ok(())
        } else {
            Err("this extension connection only forwards to the original host".into())
        }
    }

    pub fn finish(self) {
        while self.extension.connected() {
            thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn relay(mut self, socket: &Path, idle: Duration, title: &str) {
        while self.live() {
            if self.relay_once(socket, idle, title) {
                thread::sleep(REDIAL);
            }
        }
        self.finish();
    }

    fn answer(&mut self, tabs: &mut Tabs, line: &str, title: &str) -> Option<Value> {
        let call = serde_json::from_str::<Value>(line).ok()?;
        if call["type"] == "turn_ended" {
            if let (Some(session), Some(turn)) = (call["session"].as_str(), call["turn"].as_str()) {
                let _ = self.end_turn(tabs, session, turn);
            }
            return None;
        }
        if call["type"] != "call" {
            return None;
        }
        let step = match call["session"].as_str() {
            Some(session) => {
                let turn = call["turn"].as_str();
                if let Some(title) = call["input"][title].as_str() {
                    let _ = self.name_session(tabs, session, turn, title);
                }
                self.step(tabs, session, turn, &call["input"])
            }
            None => Err("invalid browser session".into()),
        };
        Some(match step {
            Ok((summary, result)) => {
                json!({"type":"result","id":call["id"],"ok":true,"summary":summary,"result":result})
            }
            Err(error) => {
                json!({"type":"result","id":call["id"],"ok":false,"error":error.to_string()})
            }
        })
    }

    fn relay_once(&mut self, socket: &Path, idle: Duration, title: &str) -> bool {
        let Ok(stream) = UnixStream::connect(socket) else {
            return true;
        };
        let Ok(mut writer) = stream.try_clone() else {
            return true;
        };
        let (tx, rx) = mpsc::sync_channel(HOST_LINES);
        let reading = thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let retry = 'session: {
            let Ok(Ok(line)) = rx.recv_timeout(Duration::from_secs(3)) else {
                break 'session false;
            };
            let Ok(first) = serde_json::from_str::<Value>(&line) else {
                break 'session false;
            };
            if first["type"] != "hello" {
                break 'session true;
            }
            let mut tabs = Tabs::default();
            while self.live() {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(Ok(line)) => {
                        let Some(answer) = self.answer(&mut tabs, &line, title) else {
                            continue;
                        };
                        if writer.write_all(answer.to_string().as_bytes()).is_err()
                            || writer.write_all(b"\n").is_err()
                        {
                            break;
                        }
                    }
                    Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let _ = self.end_idle(&mut tabs, idle);
                    }
                }
            }
            false
        };
        let _ = writer.shutdown(std::net::Shutdown::Both);
        drop(rx);
        let _ = reading.join();
        retry
    }
}
