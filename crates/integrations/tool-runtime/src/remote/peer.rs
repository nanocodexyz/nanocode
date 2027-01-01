use nanocode_code_mode::{
    embedded::CodeModeHostError,
    remote::{
        PEER_CHUNK_BYTES, PEER_WIRE_PROTOCOL, PeerCommit, PeerCopyResult, PeerEntryKind,
        PeerEntryMeta, PeerFrameDecoder, PeerFrameEncoder, PeerOperation, PeerPacket,
        PeerReadReply, PeerReceiveReply, PeerServeReply, PeerStatReply, PeerTransport, WIRE_HEADER,
        base64_decode, base64_encode, constant_time_eq, hex_encode,
    },
};
use nanocode_digest::Sha256;
use nanocode_executor::{TcpListener, TcpStream};
use nanocode_http::types::{HeaderMap, HeaderValue, StatusCode, header};
use nanocode_sync::{SinkExt, StreamExt};
use nanocode_websocket::{IntoClientRequest, Message, WebSocketConfig, WebSocketStream, server};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    path::{Component, Path, PathBuf},
    time::Duration,
};
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const PEER_IO_TIMEOUT: Duration = Duration::from_secs(300);
const PEER_WS_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const PEER_WS_READ_BUFFER_BYTES: usize = 256 * 1024;
fn err(msg: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(msg.to_string())
}
fn peer_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_bytes(PEER_WS_READ_BUFFER_BYTES)
        .message_bytes_max(PEER_WS_MAX_FRAME_BYTES)
        .frame_bytes_max(PEER_WS_MAX_FRAME_BYTES)
}
fn resolve_path(workspace: &Path, raw: &str) -> Result<PathBuf, CodeModeHostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(err("path must be non-empty"));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home =
            std::env::var_os("HOME").ok_or_else(|| err("HOME is not set for ~ path expansion"))?;
        return Ok(PathBuf::from(home).join(rest));
    }
    let path = Path::new(trimmed);
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    })
}
fn validate_rel_path(rel: &str) -> Result<PathBuf, CodeModeHostError> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(err(format!(
            "peer relative path must not be absolute: {rel}"
        )));
    }
    let mut clean = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(err(format!("unsafe peer relative path: {rel}")));
            }
        }
    }
    Ok(clean)
}
const fn is_tailscale_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xc0) == 64
}
const fn is_tailscale_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}
#[must_use]
pub fn discover_peer_addrs(port: u16) -> Vec<String> {
    let mut addrs = Vec::with_capacity(3);
    for (bind, probe) in [
        ("0.0.0.0:0", "100.100.100.100:53"),
        ("[::]:0", "[fd7a:115c:a1e0::53]:53"),
    ] {
        if let Ok(sock) = UdpSocket::bind(bind)
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
        {
            match local.ip() {
                IpAddr::V4(ip) if is_tailscale_v4(ip) => addrs.push(format!("ws://{ip}:{port}/")),
                IpAddr::V6(ip) if is_tailscale_v6(ip) => addrs.push(format!("ws://[{ip}]:{port}/")),
                _ => {}
            }
        }
    }
    addrs.push(format!("ws://127.0.0.1:{port}/"));
    addrs
}
fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        if meta.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}
fn apply_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}
struct SourceEntry {
    abs_path: PathBuf,
    rel_path: String,
    size: u64,
    mode: u32,
}
fn collect_source(
    root: &Path,
) -> Result<(PeerEntryKind, Vec<SourceEntry>, u64), CodeModeHostError> {
    let meta =
        fs::symlink_metadata(root).map_err(|e| err(format!("stat {}: {e}", root.display())))?;
    if meta.file_type().is_symlink() {
        return Err(err(format!(
            "symlinks are not supported in peer copy: {}",
            root.display()
        )));
    }
    if meta.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let size = meta.len();
        return Ok((
            PeerEntryKind::File,
            vec![SourceEntry {
                abs_path: root.to_path_buf(),
                rel_path: name,
                size,
                mode: file_mode(&meta),
            }],
            size,
        ));
    }
    if !meta.is_dir() {
        return Err(err(format!(
            "unsupported source type for peer copy: {}",
            root.display()
        )));
    }
    let (mut entries, mut total_bytes, mut stack) =
        (Vec::new(), 0_u64, vec![(root.to_path_buf(), String::new())]);
    while let Some((dir, prefix)) = stack.pop() {
        let mut children = fs::read_dir(&dir)
            .map_err(|e| err(format!("read_dir {}: {e}", dir.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| err(format!("dir entry {}: {e}", dir.display())))?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let path = child.path();
            let cmeta = fs::symlink_metadata(&path)
                .map_err(|e| err(format!("stat {}: {e}", path.display())))?;
            if cmeta.file_type().is_symlink() {
                continue;
            }
            let name = child.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if cmeta.is_dir() {
                stack.push((path, rel));
            } else if cmeta.is_file() {
                let size = cmeta.len();
                total_bytes = total_bytes.saturating_add(size);
                entries.push(SourceEntry {
                    abs_path: path,
                    rel_path: rel,
                    size,
                    mode: file_mode(&cmeta),
                });
            }
        }
    }
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((PeerEntryKind::Directory, entries, total_bytes))
}
fn staging_path(dst: &Path, stage_id: &str) -> Result<PathBuf, CodeModeHostError> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| err(format!("create parent dir {}: {e}", parent.display())))?;
    let short = &stage_id[..stage_id.len().min(16)];
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "target".into());
    Ok(parent.join(format!(".{name}.nc-stage-{short}")))
}
fn staged_entry_path(
    stage: &Path,
    kind: PeerEntryKind,
    rel_path: &str,
) -> Result<PathBuf, CodeModeHostError> {
    let target = match kind {
        PeerEntryKind::File => stage.to_path_buf(),
        PeerEntryKind::Directory => {
            fs::create_dir_all(stage).map_err(err)?;
            stage.join(validate_rel_path(rel_path)?)
        }
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(err)?;
    }
    Ok(target)
}
fn commit_staged(stage: &Path, dst: &Path, kind: PeerEntryKind) -> Result<(), CodeModeHostError> {
    if let Ok(existing) = fs::symlink_metadata(dst) {
        if existing.is_dir() && !existing.file_type().is_symlink() {
            fs::remove_dir_all(dst)
                .map_err(|e| err(format!("remove existing dir {}: {e}", dst.display())))?;
        } else if kind == PeerEntryKind::Directory {
            fs::remove_file(dst)
                .map_err(|e| err(format!("remove existing file {}: {e}", dst.display())))?;
        }
    }
    fs::rename(stage, dst).map_err(|e| {
        err(format!(
            "commit staged {} -> {}: {e}",
            stage.display(),
            dst.display()
        ))
    })
}
fn cleanup_path(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}
fn has_peer_wire(headers: &HeaderMap) -> bool {
    headers
        .get(WIRE_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case(PEER_WIRE_PROTOCOL))
}
fn hash_rel(hasher: &mut Sha256, kind: PeerEntryKind, rel: &str) {
    if kind == PeerEntryKind::Directory {
        hasher.update(rel.as_bytes());
        hasher.update(&[0]);
    }
}
async fn accept_peer_ws(
    listener: TcpListener,
    token: String,
    ttl: Duration,
) -> Result<WebSocketStream<TcpStream>, CodeModeHostError> {
    let (stream, _) = nanocode_platform::timeout(ttl, listener.accept())
        .await
        .map_err(|_| err("peer listener timed out waiting for peer"))?
        .map_err(err)?;
    drop(listener);
    stream.set_nodelay(true).map_err(err)?;
    let auth = |req: &server::Request, mut res: server::Response| {
        let reject = |code, msg: &str| {
            let mut r = server::ErrorResponse::new(Some(msg.into()));
            *r.status_mut() = code;
            Err(r)
        };
        if !crate::attachment::extract_bearer_auth(req.headers())
            .0
            .is_some_and(|g| constant_time_eq(g.as_bytes(), token.as_bytes()))
        {
            return reject(StatusCode::UNAUTHORIZED, "unauthorized peer");
        }
        if !has_peer_wire(req.headers()) {
            return reject(
                StatusCode::UPGRADE_REQUIRED,
                "peer requires nanocode-wire: zstd-peer-v1",
            );
        }
        res.headers_mut()
            .insert(WIRE_HEADER, HeaderValue::from_static(PEER_WIRE_PROTOCOL));
        Ok(res)
    };
    nanocode_platform::timeout(
        Duration::from_secs(5),
        nanocode_websocket::accept_hdr_async_with_config(stream, auth, Some(peer_ws_config())),
    )
    .await
    .map_err(|_| err("peer WebSocket upgrade timed out"))?
    .map_err(err)
}
async fn dial_peer_ws(
    addrs: &[String],
    token: &str,
) -> Result<(WebSocketStream<TcpStream>, String), CodeModeHostError> {
    if addrs.is_empty() {
        return Err(err("no peer addresses available"));
    }
    let mut last_err = err("no peer address reachable");
    for addr in addrs {
        match dial_one_peer(addr, token).await {
            Ok(socket) => return Ok((socket, addr.clone())),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}
async fn dial_one_peer(
    addr: &str,
    token: &str,
) -> Result<WebSocketStream<TcpStream>, CodeModeHostError> {
    let mut req = addr.into_client_request().map_err(err)?;
    let uri = req.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| err("peer address missing host"))?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = uri
        .port_u16()
        .ok_or_else(|| err("peer address missing port"))?;
    let ip: IpAddr = host
        .parse()
        .map_err(|_| err("peer address must be an IP literal"))?;
    let allowed = match ip {
        IpAddr::V4(v4) => v4.is_loopback() || is_tailscale_v4(v4),
        IpAddr::V6(v6) => v6.is_loopback() || is_tailscale_v6(v6),
    };
    if !allowed {
        return Err(err(
            "refusing plaintext peer dial outside loopback/Tailscale",
        ));
    }
    let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(err)?;
    bearer.set_sensitive(true);
    req.headers_mut().insert(header::AUTHORIZATION, bearer);
    req.headers_mut()
        .insert(WIRE_HEADER, HeaderValue::from_static(PEER_WIRE_PROTOCOL));
    let tcp = nanocode_platform::timeout(
        PEER_CONNECT_TIMEOUT,
        TcpStream::connect(SocketAddr::new(ip, port)),
    )
    .await
    .map_err(|_| err(format!("peer connect to {addr} timed out")))?
    .map_err(|e| err(format!("peer connect to {addr}: {e}")))?;
    tcp.set_nodelay(true).map_err(err)?;
    let (socket, res) = nanocode_platform::timeout(
        PEER_CONNECT_TIMEOUT,
        nanocode_websocket::client_async_with_config(req, tcp, Some(peer_ws_config())),
    )
    .await
    .map_err(|_| err(format!("peer upgrade to {addr} timed out")))?
    .map_err(err)?;
    if !has_peer_wire(res.headers()) {
        return Err(err("peer did not negotiate nanocode-wire: zstd-peer-v1"));
    }
    Ok(socket)
}
async fn send_stream(
    socket: &mut WebSocketStream<TcpStream>,
    kind: PeerEntryKind,
    entries: &[SourceEntry],
) -> Result<(u64, u64, [u8; 32]), CodeModeHostError> {
    let (mut encoder, mut total_hasher, mut total_bytes, mut buf, mut pending) = (
        PeerFrameEncoder::new(),
        Sha256::new(),
        0_u64,
        vec![0_u8; PEER_CHUNK_BYTES],
        0_u8,
    );
    for entry in entries {
        hash_rel(&mut total_hasher, kind, &entry.rel_path);
        socket
            .feed(Message::Binary(encoder.encode_entry(
                kind,
                entry.mode,
                entry.size,
                &entry.rel_path,
            )))
            .await
            .map_err(err)?;
        let mut file = File::open(&entry.abs_path)
            .map_err(|e| err(format!("open {}: {e}", entry.abs_path.display())))?;
        let mut file_hasher = Sha256::new();
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| err(format!("read {}: {e}", entry.abs_path.display())))?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            file_hasher.update(slice);
            total_hasher.update(slice);
            total_bytes = total_bytes.saturating_add(n as u64);
            socket
                .feed(Message::Binary(encoder.encode_chunk(slice)))
                .await
                .map_err(err)?;
            pending += 1;
            if pending >= 4 {
                socket.flush().await.map_err(err)?;
                pending = 0;
            }
        }
        socket
            .feed(Message::Binary(
                encoder.encode_entry_end(file_hasher.finalize()),
            ))
            .await
            .map_err(err)?;
    }
    let (files, total_sha) = (entries.len() as u64, total_hasher.finalize());
    socket
        .feed(Message::Binary(encoder.encode_done(
            kind,
            files,
            total_bytes,
            total_sha,
        )))
        .await
        .map_err(err)?;
    socket.flush().await.map_err(err)?;
    Ok((files, total_bytes, total_sha))
}
async fn recv_stream(
    socket: &mut WebSocketStream<TcpStream>,
    dst: &Path,
) -> Result<(PeerEntryKind, u64, u64, [u8; 32]), CodeModeHostError> {
    let mut decoder = PeerFrameDecoder::new();
    let stage = staging_path(dst, &nanocode_platform::uuid_v4().to_string())?;
    let (mut total_hasher, mut current, mut staged_kind, mut files_rx, mut bytes_rx) = (
        Sha256::new(),
        None::<(File, PathBuf, u32, Sha256)>,
        None,
        0_u64,
        0_u64,
    );
    let outcome = async {
        while let Some(msg) = socket.next().await {
            let bytes = match msg.map_err(err)? {
                Message::Binary(b) => b,
                Message::Ping(p) => {
                    socket.send(Message::Pong(p)).await.map_err(err)?;
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(_) => return Err(err("peer closed before transfer completed")),
                _ => return Err(err("unexpected non-binary frame on peer stream")),
            };
            match decoder.decode(&bytes)? {
                PeerPacket::Entry {
                    kind,
                    mode,
                    size: _,
                    rel_path,
                } => {
                    if current.is_some() {
                        return Err(err("received new peer entry before closing previous entry"));
                    }
                    if staged_kind.is_some_and(|prev| prev != kind) {
                        return Err(err("inconsistent peer entry kind"));
                    }
                    staged_kind = Some(kind);
                    if kind == PeerEntryKind::File && files_rx > 0 {
                        return Err(err("unexpected second entry for file transfer"));
                    }
                    hash_rel(&mut total_hasher, kind, &rel_path);
                    let target = staged_entry_path(&stage, kind, &rel_path)?;
                    let file = File::create(&target).map_err(|e| err(format!("create {}: {e}", target.display())))?;
                    current = Some((file, target, mode, Sha256::new()));
                }
                PeerPacket::Chunk(data) => {
                    let Some((file, _, _, fh)) = current.as_mut() else {
                        return Err(err("received peer chunk without open entry"));
                    };
                    file.write_all(&data).map_err(err)?;
                    fh.update(&data);
                    total_hasher.update(&data);
                    bytes_rx = bytes_rx.saturating_add(data.len() as u64);
                }
                PeerPacket::EntryEnd { sha256 } => {
                    let Some((mut file, path, mode, fh)) = current.take() else {
                        return Err(err("received peer entry_end without open entry"));
                    };
                    file.flush().map_err(err)?;
                    drop(file);
                    if fh.finalize() != sha256 {
                        return Err(err(format!("peer file SHA-256 mismatch for {}", path.display())));
                    }
                    apply_mode(&path, mode);
                    files_rx = files_rx.saturating_add(1);
                }
                PeerPacket::Done { kind, files, bytes, sha256 } => {
                    if current.is_some() {
                        return Err(err("peer sent done while entry was still open"));
                    }
                    if files != files_rx || bytes != bytes_rx {
                        return Err(err(format!(
                            "peer transfer size mismatch: expected {files} files / {bytes} bytes, got {files_rx} / {bytes_rx}"
                        )));
                    }
                    let actual_sha = total_hasher.finalize();
                    if actual_sha != sha256 {
                        return Err(err("peer transfer aggregate SHA-256 mismatch"));
                    }
                    if kind == PeerEntryKind::Directory && files_rx == 0 {
                        fs::create_dir_all(&stage).map_err(err)?;
                    }
                    commit_staged(&stage, dst, kind)?;
                    return Ok((kind, files, bytes, actual_sha));
                }
                PeerPacket::Error(msg) => return Err(err(format!("peer error: {msg}"))),
                PeerPacket::Ack { .. } => return Err(err("unexpected peer ack packet")),
            }
        }
        Err(err("peer stream ended unexpectedly"))
    }
    .await;
    if outcome.is_err() {
        drop(current);
        cleanup_path(&stage);
    }
    outcome
}
fn local_copy_sync(src: &Path, dst: &Path) -> Result<PeerCopyResult, CodeModeHostError> {
    let started = nanocode_platform::now();
    let (kind, entries, _) = collect_source(src)?;
    let stage = staging_path(dst, &nanocode_platform::uuid_v4().to_string())?;
    let (mut hasher, mut total_bytes, mut buf) =
        (Sha256::new(), 0_u64, vec![0_u8; PEER_CHUNK_BYTES]);
    let work: Result<(), CodeModeHostError> = (|| {
        if kind == PeerEntryKind::Directory {
            fs::create_dir_all(&stage).map_err(err)?;
        }
        for entry in &entries {
            hash_rel(&mut hasher, kind, &entry.rel_path);
            let target = staged_entry_path(&stage, kind, &entry.rel_path)?;
            let (mut reader, mut writer) = (
                File::open(&entry.abs_path).map_err(err)?,
                File::create(&target).map_err(err)?,
            );
            loop {
                let n = reader.read(&mut buf).map_err(err)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).map_err(err)?;
                hasher.update(&buf[..n]);
                total_bytes = total_bytes.saturating_add(n as u64);
            }
            writer.flush().map_err(err)?;
            apply_mode(&target, entry.mode);
        }
        commit_staged(&stage, dst, kind)
    })();
    if let Err(e) = work {
        cleanup_path(&stage);
        return Err(e);
    }
    Ok(PeerCopyResult {
        kind,
        files: entries.len() as u64,
        bytes: total_bytes,
        sha256: hex_encode(&hasher.finalize()),
        transport: PeerTransport::Local,
        peer_addr: None,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}
fn verify_staged_sha256(
    stage: &Path,
    kind: PeerEntryKind,
    expected: &PeerCommit,
) -> Result<(), CodeModeHostError> {
    let (_, entries, bytes) = collect_source(stage)?;
    if entries.len() as u64 != expected.files || bytes != expected.bytes {
        return Err(err(format!(
            "relay commit size mismatch: expected {} files / {} bytes, got {} / {}",
            expected.files,
            expected.bytes,
            entries.len(),
            bytes
        )));
    }
    let (mut hasher, mut buf) = (Sha256::new(), vec![0_u8; PEER_CHUNK_BYTES]);
    for entry in &entries {
        hash_rel(&mut hasher, kind, &entry.rel_path);
        let mut f = File::open(&entry.abs_path).map_err(err)?;
        loop {
            let n = f.read(&mut buf).map_err(err)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    let actual = hex_encode(&hasher.finalize());
    if actual != expected.sha256 {
        return Err(err(format!(
            "relay SHA-256 mismatch: expected {}, got {actual}",
            expected.sha256
        )));
    }
    Ok(())
}
async fn bind_ephemeral(
    ttl_ms: u64,
) -> Result<(TcpListener, Vec<String>, Duration), CodeModeHostError> {
    let listener = TcpListener::bind("0.0.0.0:0").await.map_err(err)?;
    let addrs = discover_peer_addrs(listener.local_addr().map_err(err)?.port());
    Ok((
        listener,
        addrs,
        Duration::from_millis(ttl_ms.clamp(1_000, 60_000)),
    ))
}
fn copy_reply(
    kind: PeerEntryKind,
    files: u64,
    bytes: u64,
    sha: [u8; 32],
    transport: PeerTransport,
    peer_addr: Option<String>,
    started: nanocode_platform::Instant,
) -> Result<Value, CodeModeHostError> {
    serde_json::to_value(PeerCopyResult {
        kind,
        files,
        bytes,
        sha256: hex_encode(&sha),
        transport,
        peer_addr,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
    .map_err(err)
}
pub async fn execute_peer(
    workspace: &Path,
    operation: PeerOperation,
) -> Result<Value, CodeModeHostError> {
    match operation {
        PeerOperation::Serve {
            path,
            token,
            ttl_ms,
        } => {
            let (kind, entries, bytes) = collect_source(&resolve_path(workspace, &path)?)?;
            let files = entries.len() as u64;
            let (listener, addrs, ttl) = bind_ephemeral(ttl_ms).await?;
            nanocode_platform::spawn_task(async move {
                let Ok(mut socket) = accept_peer_ws(listener, token, ttl).await else {
                    return;
                };
                if let Err(e) = nanocode_platform::timeout(
                    PEER_IO_TIMEOUT,
                    send_stream(&mut socket, kind, &entries),
                )
                .await
                .unwrap_or_else(|_| Err(err("peer send timed out")))
                {
                    let _ = socket
                        .send(Message::Binary(
                            PeerFrameEncoder::new().encode_error(e.message()),
                        ))
                        .await;
                }
                let _ = socket.close(None).await;
            });
            serde_json::to_value(PeerServeReply {
                addrs,
                kind,
                files,
                bytes,
            })
            .map_err(err)
        }
        PeerOperation::Pull {
            addrs,
            token,
            dst_path,
        } => {
            let started = nanocode_platform::now();
            let dst = resolve_path(workspace, &dst_path)?;
            let (mut socket, peer_addr) = dial_peer_ws(&addrs, &token).await?;
            let (kind, files, bytes, sha) =
                nanocode_platform::timeout(PEER_IO_TIMEOUT, recv_stream(&mut socket, &dst))
                    .await
                    .map_err(|_| err("peer pull timed out"))??;
            let _ = socket.close(None).await;
            copy_reply(
                kind,
                files,
                bytes,
                sha,
                PeerTransport::DirectPull,
                Some(peer_addr),
                started,
            )
        }
        PeerOperation::Receive {
            dst_path,
            token,
            ttl_ms,
        } => {
            let dst = resolve_path(workspace, &dst_path)?;
            let (listener, addrs, ttl) = bind_ephemeral(ttl_ms).await?;
            nanocode_platform::spawn_task(async move {
                let Ok(mut socket) = accept_peer_ws(listener, token, ttl).await else {
                    return;
                };
                let mut enc = PeerFrameEncoder::new();
                let frame = match nanocode_platform::timeout(
                    PEER_IO_TIMEOUT,
                    recv_stream(&mut socket, &dst),
                )
                .await
                .unwrap_or_else(|_| Err(err("peer receive timed out")))
                {
                    Ok((_, files, bytes, sha)) => enc.encode_ack(files, bytes, sha),
                    Err(e) => enc.encode_error(e.message()),
                };
                let _ = socket.send(Message::Binary(frame)).await;
                let _ = socket.flush().await;
                let _ = socket.close(None).await;
            });
            serde_json::to_value(PeerReceiveReply { addrs }).map_err(err)
        }
        PeerOperation::Push {
            addrs,
            token,
            src_path,
        } => {
            let started = nanocode_platform::now();
            let (kind, entries, _) = collect_source(&resolve_path(workspace, &src_path)?)?;
            let (mut socket, peer_addr) = dial_peer_ws(&addrs, &token).await?;
            let (files, bytes, sha) = nanocode_platform::timeout(
                PEER_IO_TIMEOUT,
                send_stream(&mut socket, kind, &entries),
            )
            .await
            .map_err(|_| err("peer push timed out"))??;
            let mut decoder = PeerFrameDecoder::new();
            let acked = nanocode_platform::timeout(Duration::from_secs(30), async {
                while let Some(msg) = socket.next().await {
                    match msg.map_err(err)? {
                        Message::Binary(data) => match decoder.decode(&data)? {
                            PeerPacket::Ack {
                                files: af,
                                bytes: ab,
                                sha256: asha,
                            } => {
                                if af != files || ab != bytes || asha != sha {
                                    return Err(err("peer push ack mismatch"));
                                }
                                return Ok(());
                            }
                            PeerPacket::Error(m) => return Err(err(format!("peer error: {m}"))),
                            _ => return Err(err("unexpected packet while awaiting peer ack")),
                        },
                        Message::Ping(p) => {
                            socket.send(Message::Pong(p)).await.map_err(err)?;
                        }
                        Message::Pong(_) => {}
                        _ => return Err(err("peer closed before ack")),
                    }
                }
                Err(err("peer closed before ack"))
            })
            .await
            .map_err(|_| err("peer push ack timed out"))?;
            let _ = socket.close(None).await;
            acked?;
            copy_reply(
                kind,
                files,
                bytes,
                sha,
                PeerTransport::DirectPush,
                Some(peer_addr),
                started,
            )
        }
        PeerOperation::LocalCopy { src_path, dst_path } => {
            let (src, dst) = (
                resolve_path(workspace, &src_path)?,
                resolve_path(workspace, &dst_path)?,
            );
            serde_json::to_value(local_copy_sync(&src, &dst)?).map_err(err)
        }
        PeerOperation::Stat { path } => {
            let (kind, entries, bytes) = collect_source(&resolve_path(workspace, &path)?)?;
            let files = entries.len() as u64;
            let entries = entries
                .into_iter()
                .map(|e| PeerEntryMeta {
                    rel_path: e.rel_path,
                    size: e.size,
                    mode: e.mode,
                })
                .collect();
            serde_json::to_value(PeerStatReply {
                kind,
                files,
                bytes,
                entries,
            })
            .map_err(err)
        }
        PeerOperation::Read {
            path,
            rel_path,
            offset,
            length,
        } => {
            let root = resolve_path(workspace, &path)?;
            let target = match rel_path {
                Some(rel) => root.join(validate_rel_path(&rel)?),
                None => root,
            };
            let max_len = usize::try_from(length.min(1024 * 1024)).unwrap_or(PEER_CHUNK_BYTES);
            let mut file =
                File::open(&target).map_err(|e| err(format!("open {}: {e}", target.display())))?;
            file.seek(SeekFrom::Start(offset)).map_err(err)?;
            let (mut buf, mut total) = (vec![0_u8; max_len], 0);
            while total < max_len {
                let n = file.read(&mut buf[total..]).map_err(err)?;
                if n == 0 {
                    break;
                }
                total += n;
            }
            buf.truncate(total);
            serde_json::to_value(PeerReadReply {
                data_b64: base64_encode(&buf),
                eof: total < max_len,
            })
            .map_err(err)
        }
        PeerOperation::Write {
            dst_path,
            stage_id,
            kind,
            rel_path,
            offset,
            data_b64,
            mode,
            commit,
        } => {
            let dst = resolve_path(workspace, &dst_path)?;
            let stage = staging_path(&dst, &stage_id)?;
            if let Some(commit) = commit {
                if kind == PeerEntryKind::Directory && !stage.exists() {
                    fs::create_dir_all(&stage).map_err(err)?;
                }
                let res = verify_staged_sha256(&stage, kind, &commit)
                    .and_then(|()| commit_staged(&stage, &dst, kind));
                if let Err(e) = res {
                    cleanup_path(&stage);
                    return Err(e);
                }
                return Ok(serde_json::json!({"ok": true}));
            }
            let target = staged_entry_path(&stage, kind, &rel_path)?;
            let raw = base64_decode(&data_b64)?;
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&target)
                .map_err(|e| err(format!("open staged {}: {e}", target.display())))?;
            file.seek(SeekFrom::Start(offset)).map_err(err)?;
            file.write_all(&raw).map_err(err)?;
            apply_mode(&target, mode);
            Ok(serde_json::json!({"ok": true}))
        }
    }
}
