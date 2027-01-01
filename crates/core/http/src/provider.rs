use core::fmt::Write;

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

#[cfg(not(target_family = "wasm"))]
mod native {
    use nanocode_executor::{TcpListener, TcpStream};
    use nanocode_io::{AsyncReadExt, AsyncWriteExt};
    use std::net::Ipv4Addr;
    use std::time::Duration;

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
}

#[cfg(not(target_family = "wasm"))]
pub use native::{LoopbackCallback, bind_loopback};
