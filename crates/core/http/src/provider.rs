use core::fmt::Write;
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

#[derive(Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    cursor: usize,
    scan: usize,
    event: Option<String>,
    data: Vec<String>,
    id: Option<String>,
    retry: Option<u64>,
}

impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.compact();
        self.buf.extend_from_slice(bytes);
        self.drain()
    }

    pub fn push_str(&mut self, text: &str) -> Vec<SseEvent> {
        self.push(text.as_bytes())
    }

    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() && !self.buf.ends_with(b"\n") {
            self.buf.push(b'\n');
        }
        self.buf.push(b'\n');
        self.drain().into_iter().last()
    }

    fn drain(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        loop {
            let haystack = &self.buf[self.scan..];
            let Some(rel) = haystack.iter().position(|&b| b == b'\n') else {
                self.scan = self.buf.len();
                break;
            };
            let nl = self.scan + rel;
            let start = self.cursor;
            self.cursor = nl + 1;
            self.scan = self.cursor;
            let end = if nl > start && self.buf[nl - 1] == b'\r' {
                nl - 1
            } else {
                nl
            };
            let Ok(line) = core::str::from_utf8(&self.buf[start..end]) else {
                continue;
            };
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(SseEvent {
                        event: self.event.take(),
                        data: self.data.join("\n"),
                        id: self.id.clone(),
                        retry: self.retry.take(),
                    });
                    self.data.clear();
                } else {
                    self.event = None;
                    self.retry = None;
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.find(':') {
                Some(pos) => {
                    let v = &line[pos + 1..];
                    (&line[..pos], v.strip_prefix(' ').unwrap_or(v))
                }
                None => (line, ""),
            };
            match field {
                "data" => self.data.push(value.to_owned()),
                "event" => self.event = Some(value.to_owned()),
                "id" => {
                    if !value.contains('\0') {
                        self.id = Some(value.to_owned());
                    }
                }
                "retry" => {
                    if let Ok(ms) = value.parse::<u64>() {
                        self.retry = Some(ms);
                    }
                }
                _ => {}
            }
        }
        events
    }

    fn compact(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let rem = self.buf.len() - self.cursor;
        self.buf.copy_within(self.cursor.., 0);
        self.buf.truncate(rem);
        self.scan -= self.cursor;
        self.cursor = 0;
    }
}

pub struct RetryBackoff {
    pub initial: Duration,
    pub max: Duration,
    pub multiplier: u32,
    pub max_retries: u32,
    attempt: u32,
    current: Duration,
}

impl RetryBackoff {
    pub fn new(initial: Duration, max: Duration, multiplier: u32, max_retries: u32) -> Self {
        Self {
            initial,
            max,
            multiplier,
            max_retries,
            attempt: 0,
            current: initial,
        }
    }

    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.attempt >= self.max_retries {
            return None;
        }
        let delay = self.current.min(self.max);
        self.current = self.current.saturating_mul(self.multiplier).min(self.max);
        self.attempt += 1;
        Some(delay)
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
        self.current = self.initial;
    }

    pub fn parse_retry_after(header: &str) -> Option<Duration> {
        if let Ok(secs) = header.trim().parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        None
    }
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

pub fn url_decode(input: &str) -> String {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        encode_form_component(k, &mut out);
        out.push('=');
        encode_form_component(v, &mut out);
    }
    out
}

fn encode_form_component(input: &str, out: &mut String) {
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
}

pub fn parse_query_params(input: &str) -> Vec<(String, String)> {
    let qs = input.find('?').map(|i| &input[i + 1..]).unwrap_or(input);
    let qs = qs.split('#').next().unwrap_or(qs);
    if qs.is_empty() {
        return Vec::new();
    }
    qs.split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let (k, v) = match pair.find('=') {
                Some(pos) => (&pair[..pos], &pair[pos + 1..]),
                None => (pair, ""),
            };
            (url_decode(k), url_decode(v))
        })
        .collect()
}

pub fn extract_callback_code(input: &str, expected_state: Option<&str>) -> Result<String, String> {
    let params = parse_query_params(input);
    if let Some(expected) = expected_state {
        let state = params
            .iter()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.as_str());
        if state != Some(expected) {
            return Err("callback state does not match".into());
        }
    }
    if let Some((_, err)) = params.iter().find(|(k, _)| k == "error") {
        return Err(format!("OAuth error: {err}"));
    }
    params
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| "no authorization code in callback".into())
}

pub fn base64url_encode(bytes: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let (b0, b1, b2) = (
            chunk[0] as u32,
            chunk.get(1).copied().unwrap_or(0) as u32,
            chunk.get(2).copied().unwrap_or(0) as u32,
        );
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(CHARS[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use nanocode_executor::{TcpListener, TcpStream};
    use nanocode_io::{AsyncReadExt, AsyncWriteExt};
    use nanocode_platform::TemporaryFile;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use std::io::Write;
    use std::net::Ipv4Addr;
    use std::path::Path;
    use std::time::Duration;

    use crate::Client;

    #[derive(Clone, Debug)]
    pub struct OAuthTokens {
        pub access_token: String,
        pub refresh_token: Option<String>,
        pub expires_at_ms: Option<i64>,
    }

    impl OAuthTokens {
        pub fn is_fresh(&self, now_ms: i64, skew_ms: i64) -> bool {
            match self.expires_at_ms {
                Some(exp) => now_ms + skew_ms < exp,
                None => true,
            }
        }
    }

    pub fn write_private_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(parent)?;
        }
        let bytes =
            serde_json::to_vec_pretty(value).map_err(|e| std::io::Error::other(e.to_string()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut tmp = TemporaryFile::new_in(parent)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        tmp.persist(path)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(())
    }

    pub fn read_json_file<T: DeserializeOwned>(path: &Path) -> std::io::Result<Option<T>> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let val = serde_json::from_slice(&bytes)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                Ok(Some(val))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub struct LoopbackConfig {
        pub ports: Vec<u16>,
        pub path: String,
    }

    pub struct LoopbackCallback {
        listener: TcpListener,
        path: String,
        pub port: u16,
    }

    pub async fn bind_loopback(ports: &[u16], path: &str) -> Result<LoopbackCallback, String> {
        for &port in ports {
            if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                let actual = listener.local_addr().map_err(|e| e.to_string())?.port();
                return Ok(LoopbackCallback {
                    listener,
                    path: path.to_owned(),
                    port: actual,
                });
            }
        }
        if ports.is_empty() {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0u16))
                .await
                .map_err(|e| format!("could not bind loopback listener: {e}"))?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            return Ok(LoopbackCallback {
                listener,
                path: path.to_owned(),
                port,
            });
        }
        Err(format!(
            "could not listen on localhost ports {}",
            ports
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    impl LoopbackCallback {
        pub async fn await_callback(
            &self,
            timeout: Duration,
            success_html: &str,
            error_html: &str,
        ) -> Result<Vec<(String, String)>, String> {
            let fut = self.receive(success_html, error_html);
            nanocode_platform::timeout(timeout, fut)
                .await
                .map_err(|_| "timed out waiting for OAuth callback".to_owned())?
        }

        async fn receive(
            &self,
            success_html: &str,
            error_html: &str,
        ) -> Result<Vec<(String, String)>, String> {
            loop {
                let (mut stream, _) = self
                    .listener
                    .accept()
                    .await
                    .map_err(|e| format!("accept failed: {e}"))?;
                let target = match read_request_target(&mut stream).await {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let req_path = target.split('?').next().unwrap_or(&target);
                if req_path != self.path {
                    write_response(&mut stream, 404, error_html).await;
                    continue;
                }
                let params = super::parse_query_params(&target);
                write_response(&mut stream, 200, success_html).await;
                return Ok(params);
            }
        }
    }

    async fn read_request_target(stream: &mut TcpStream) -> Result<String, String> {
        let mut bytes = Vec::with_capacity(2048);
        let mut tmp = [0u8; 2048];
        loop {
            let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&tmp[..n]);
            if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            if bytes.len() > 16 * 1024 {
                return Err("request too large".into());
            }
        }
        let text = String::from_utf8_lossy(&bytes);
        text.lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .map(|t| t.to_owned())
            .ok_or_else(|| "invalid HTTP request".into())
    }

    async fn write_response(stream: &mut TcpStream, status: u16, body: &str) {
        let reason = match status {
            200 => "OK",
            404 => "Not Found",
            _ => "Error",
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        drop(stream.write_all(resp.as_bytes()).await);
        drop(stream.shutdown().await);
    }

    pub async fn post_form_json<T: DeserializeOwned>(
        client: &Client,
        url: &str,
        pairs: &[(&str, &str)],
    ) -> Result<T, String> {
        let body = super::form_encode(pairs);
        let resp = client
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("body read failed: {e}"))?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&bytes);
            return Err(format!("HTTP {status}: {detail}"));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("JSON decode failed: {e}"))
    }

    pub async fn post_json_value(
        client: &Client,
        url: &str,
        bearer: Option<&str>,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut req = client.post(url).header("Content-Type", "application/json");
        if let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        let payload = serde_json::to_vec(body).map_err(|e| format!("serialize failed: {e}"))?;
        let resp = req
            .body(payload)
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("body read failed: {e}"))?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&bytes);
            return Err(format!("HTTP {status}: {detail}"));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("JSON decode failed: {e}"))
    }
}

#[cfg(not(target_family = "wasm"))]
pub use native::{
    LoopbackCallback, LoopbackConfig, OAuthTokens, bind_loopback, post_form_json, post_json_value,
    read_json_file, write_private_json,
};
