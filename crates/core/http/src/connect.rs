use std::{
    collections::VecDeque,
    env, fmt,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nanocode_executor::TcpStream;
use nanocode_io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use nanocode_platform::sleep_until;
use nanocode_sync::{Duplex, StreamExt, SwapOption, stream::FuturesUnordered};
use nanocode_sys::base64::STANDARD;
use nanocode_tls::{
    ClientStream,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    },
};

const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);
#[cfg(unix)]
const UNACKNOWLEDGED_DATA_TIMEOUT: Duration = Duration::from_secs(100);
const CONNECT_RESPONSE_BYTES_MAX: usize = 8_192;
const ALPN_HTTP1: &[u8] = b"http/1.1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyScheme {
    Http,
    Https,
    Socks5,
    Socks5h,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyAuth {
    pub username: String,
    pub password: String,
}

impl ProxyAuth {
    #[must_use]
    pub fn basic(&self) -> String {
        format!(
            "Basic {}",
            STANDARD.encode(format!("{}:{}", self.username, self.password))
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proxy {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub auth: Option<ProxyAuth>,
}

impl Proxy {
    pub fn parse(value: &str) -> io::Result<Self> {
        let value = value.trim();
        let full = if value.contains("://") {
            value.to_owned()
        } else {
            format!("http://{value}")
        };
        let uri: crate::types::Uri = full
            .parse()
            .map_err(|_| invalid_input(format!("invalid proxy URL {full:?}")))?;
        let scheme = match uri.scheme_str() {
            Some("http") => ProxyScheme::Http,
            Some("https") => ProxyScheme::Https,
            Some("socks5") => ProxyScheme::Socks5,
            Some("socks5h") => ProxyScheme::Socks5h,
            _ => return Err(invalid_input("unsupported proxy URL scheme")),
        };
        let authority = uri
            .authority()
            .ok_or_else(|| invalid_input("proxy URL has no authority"))?
            .as_str();
        let (userinfo, host_port) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(u, hp)| (Some(u), hp));
        let host_uri: crate::types::Uri = format!("http://{host_port}")
            .parse()
            .map_err(|_| invalid_input("proxy URL has an invalid host"))?;
        let host = host_uri
            .host()
            .ok_or_else(|| invalid_input("proxy URL has no host"))?
            .to_owned();
        let port = host_uri.port_u16().unwrap_or(match scheme {
            ProxyScheme::Http => 80,
            ProxyScheme::Https => 443,
            ProxyScheme::Socks5 | ProxyScheme::Socks5h => 1080,
        });
        let auth = userinfo.map(parse_userinfo).transpose()?;
        Ok(Self {
            scheme,
            host,
            port,
            auth,
        })
    }

    #[must_use]
    pub fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn from_env(host: &str, port: u16, secure: bool) -> io::Result<Option<Self>> {
        if bypasses_proxy(host, port) {
            return Ok(None);
        }
        let value = if secure {
            env_first(&["HTTPS_PROXY", "https_proxy"])
        } else if env::var_os("REQUEST_METHOD").is_some() {
            None
        } else {
            env_first(&["HTTP_PROXY", "http_proxy"])
        }
        .or_else(|| env_first(&["ALL_PROXY", "all_proxy"]));
        value.map(|v| Self::parse(&v)).transpose()
    }
}

#[must_use]
pub fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| env::var(k).ok())
        .filter(|v| !v.is_empty())
}

#[must_use]
pub fn bypasses_proxy(host: &str, port: u16) -> bool {
    let Some(no_proxy) = env_first(&["NO_PROXY", "no_proxy"]) else {
        return false;
    };
    let no_proxy = no_proxy.trim();
    if no_proxy == "*" {
        return true;
    }
    let host = normalize_host(host);
    let address = host.parse::<IpAddr>().ok();
    no_proxy
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .any(|token| {
            if let Some(addr) = address
                && let Some(matched) = cidr_contains(token, addr)
            {
                return matched;
            }
            let (token_host, token_port) = split_host_port(token);
            if token_port.is_some_and(|p| p != port) {
                return false;
            }
            let th = normalize_host(token_host);
            let th = th.strip_prefix("*.").unwrap_or(th);
            let th = th.strip_prefix('.').unwrap_or(th);
            host.eq_ignore_ascii_case(th)
                || host.len().checked_sub(th.len() + 1).is_some_and(|s| {
                    host.as_bytes()[s] == b'.' && host[s + 1..].eq_ignore_ascii_case(th)
                })
        })
}

fn cidr_contains(token: &str, address: IpAddr) -> Option<bool> {
    let (network, prefix) = token.split_once('/').unwrap_or((token, ""));
    let (net, addr, width) = match (normalize_host(network).parse::<IpAddr>().ok()?, address) {
        (IpAddr::V4(n), IpAddr::V4(a)) => {
            (u128::from(n.to_bits()), u128::from(a.to_bits()), u32::BITS)
        }
        (IpAddr::V6(n), IpAddr::V6(a)) => (n.to_bits(), a.to_bits(), u128::BITS),
        _ => return Some(false),
    };
    let prefix = if prefix.is_empty() {
        width
    } else {
        prefix.parse::<u32>().ok().filter(|p| *p <= width)?
    };
    let shift = width - prefix;
    Some(prefix == 0 || net >> shift == addr >> shift)
}

fn split_host_port(token: &str) -> (&str, Option<u16>) {
    if token.starts_with('[') {
        if let Some(close) = token.find(']') {
            let port = token[close + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse().ok());
            return (&token[..=close], port);
        }
        return (token, None);
    }
    if token.matches(':').count() == 1 {
        let (host, port) = token.rsplit_once(':').unwrap_or((token, ""));
        return (host, port.parse().ok());
    }
    (token, None)
}

#[must_use]
pub fn normalize_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn parse_userinfo(userinfo: &str) -> io::Result<ProxyAuth> {
    let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    Ok(ProxyAuth {
        username: percent_decode(username)?,
        password: percent_decode(password)?,
    })
}

fn percent_decode(value: &str) -> io::Result<String> {
    let bad = || invalid_input("invalid proxy credential encoding");
    let mut output = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = char::from(bytes.next().ok_or_else(bad)?)
                .to_digit(16)
                .ok_or_else(bad)? as u8;
            let lo = char::from(bytes.next().ok_or_else(bad)?)
                .to_digit(16)
                .ok_or_else(bad)? as u8;
            output.push((hi << 4) | lo);
        } else {
            output.push(byte);
        }
    }
    String::from_utf8(output).map_err(|_| invalid_input("proxy credentials are not UTF-8"))
}

pub async fn tunnel<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    proxy: &Proxy,
    host: &str,
    port: u16,
    user_agent: Option<&str>,
) -> io::Result<()> {
    match proxy.scheme {
        ProxyScheme::Http | ProxyScheme::Https => {
            http_connect(stream, host, port, proxy.auth.as_ref(), user_agent).await
        }
        ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
            socks5_connect(stream, host, port, proxy.auth.as_ref()).await
        }
    }
}

async fn http_connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host: &str,
    port: u16,
    auth: Option<&ProxyAuth>,
    user_agent: Option<&str>,
) -> io::Result<()> {
    let authority = format!("{host}:{port}");
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    let auth = auth.map(ProxyAuth::basic);
    match (user_agent, auth) {
        (None, None) => {}
        (None, Some(auth)) => request.push_str(&format!("Proxy-Authorization: {auth}\r\n")),
        (Some(ua), auth) => {
            request.push_str(&format!("user-agent: {ua}\r\n"));
            if let Some(auth) = auth {
                request.push_str(&format!("proxy-authorization: {auth}\r\n"));
            }
        }
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() >= CONNECT_RESPONSE_BYTES_MAX {
            return Err(invalid_input("HTTP CONNECT response is too large"));
        }
        response.push(stream.read_u8().await?);
    }
    let status = std::str::from_utf8(&response)
        .ok()
        .and_then(|r| r.lines().next())
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| crate::types::StatusCode::from_bytes(s.as_bytes()).ok())
        .ok_or_else(|| invalid_input("HTTP CONNECT response has no valid status"))?;
    if !status.is_success() {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("HTTP CONNECT failed with status {status}"),
        ));
    }
    Ok(())
}

async fn socks5_connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host: &str,
    port: u16,
    auth: Option<&ProxyAuth>,
) -> io::Result<()> {
    let greeting: &[u8] = if auth.is_some() {
        &[5, 2, 0, 2]
    } else {
        &[5, 1, 0]
    };
    stream.write_all(greeting).await?;
    stream.flush().await?;
    let mut choice = [0; 2];
    stream.read_exact(&mut choice).await?;
    if choice[0] != 5 {
        return Err(invalid_input("SOCKS5 proxy returned an invalid version"));
    }
    match choice[1] {
        0 => {}
        2 => {
            let auth = auth.ok_or_else(|| invalid_input("SOCKS5 proxy requested credentials"))?;
            let (user, pass) = (auth.username.as_bytes(), auth.password.as_bytes());
            let ulen = u8::try_from(user.len())
                .map_err(|_| invalid_input("SOCKS5 proxy username is too long"))?;
            let plen = u8::try_from(pass.len())
                .map_err(|_| invalid_input("SOCKS5 proxy password is too long"))?;
            let mut req = Vec::with_capacity(3 + user.len() + pass.len());
            req.extend_from_slice(&[1, ulen]);
            req.extend_from_slice(user);
            req.push(plen);
            req.extend_from_slice(pass);
            stream.write_all(&req).await?;
            stream.flush().await?;
            let mut resp = [0; 2];
            stream.read_exact(&mut resp).await?;
            if resp != [1, 0] {
                return Err(invalid_input("SOCKS5 authentication failed"));
            }
        }
        0xff => return Err(invalid_input("SOCKS5 proxy rejected authentication")),
        _ => return Err(invalid_input("SOCKS5 proxy selected an unsupported method")),
    }
    let host = host.as_bytes();
    let hlen = u8::try_from(host.len())
        .map_err(|_| invalid_input("SOCKS5 destination host is too long"))?;
    let mut req = Vec::with_capacity(7 + host.len());
    req.extend_from_slice(&[5, 1, 0, 3, hlen]);
    req.extend_from_slice(host);
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;
    stream.flush().await?;
    let mut header = [0; 4];
    stream.read_exact(&mut header).await?;
    let [version, reply, _, address_type] = header;
    if version != 5 || reply != 0 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 connection failed with code {reply}"),
        ));
    }
    let address_bytes = match address_type {
        1 => 4,
        3 => usize::from(stream.read_u8().await?),
        4 => 16,
        _ => {
            return Err(invalid_input(
                "SOCKS5 proxy returned an invalid address type",
            ));
        }
    };
    let mut remainder = vec![0; address_bytes + 2];
    stream.read_exact(&mut remainder).await?;
    Ok(())
}

pub async fn tcp(host: &str, port: u16, resolved: &[SocketAddr]) -> io::Result<TcpStream> {
    let addresses = if resolved.is_empty() {
        let literal = normalize_host(host);
        match literal.parse::<IpAddr>() {
            Ok(address) => vec![SocketAddr::new(address, port)],
            Err(_) => nanocode_executor::lookup_host((literal, port))
                .await?
                .collect(),
        }
    } else {
        resolved.to_vec()
    };
    let stream = happy_eyeballs(addresses, TcpStream::connect).await?;
    stream.set_nodelay(true)?;
    #[cfg(unix)]
    stream.set_user_timeout(UNACKNOWLEDGED_DATA_TIMEOUT)?;
    Ok(stream)
}

pub async fn happy_eyeballs<T, F, Fut>(addresses: Vec<SocketAddr>, mut connect: F) -> io::Result<T>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut addresses = interleave(addresses);
    let first = addresses
        .pop_front()
        .ok_or_else(|| invalid_input("host did not resolve to any address"))?;
    let mut attempts = FuturesUnordered::new();
    attempts.push(connect(first));
    let mut next_attempt = nanocode_platform::now() + CONNECTION_ATTEMPT_DELAY;
    let mut last_error = None;
    loop {
        if addresses.is_empty() {
            match attempts.next().await {
                Some(Ok(stream)) => return Ok(stream),
                Some(Err(error)) => last_error = Some(error),
                None => break,
            }
            continue;
        }
        nanocode_sync::select! {
            result = attempts.next() => match result {
                Some(Ok(stream)) => return Ok(stream),
                Some(Err(error)) => last_error = Some(error),
                None => {}
            },
            () = sleep_until(next_attempt) => {}
        }
        if let Some(address) = addresses.pop_front() {
            attempts.push(connect(address));
            next_attempt = nanocode_platform::now() + CONNECTION_ATTEMPT_DELAY;
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "all connection attempts failed",
        )
    }))
}

fn interleave(addresses: Vec<SocketAddr>) -> VecDeque<SocketAddr> {
    let mut iter = addresses.into_iter();
    let Some(first) = iter.next() else {
        return VecDeque::new();
    };
    let (mut preferred, mut alternate) = (VecDeque::from([first]), VecDeque::new());
    for addr in iter {
        if addr.is_ipv4() == first.is_ipv4() {
            preferred.push_back(addr);
        } else {
            alternate.push_back(addr);
        }
    }
    let mut out = VecDeque::with_capacity(preferred.len() + alternate.len());
    while !preferred.is_empty() || !alternate.is_empty() {
        out.extend(preferred.pop_front());
        out.extend(alternate.pop_front());
    }
    out
}

pub(crate) struct Configs {
    pub base: Arc<ClientConfig>,
    pub http1: Arc<ClientConfig>,
}

static HTTP1: SwapOption<Configs> = SwapOption::const_empty();

async fn http1_config() -> io::Result<Arc<ClientConfig>> {
    let base = nanocode_tls::native_client_config().await?;
    if let Some(derived) = &*HTTP1.load()
        && Arc::ptr_eq(&derived.base, &base)
    {
        return Ok(Arc::clone(&derived.http1));
    }
    let mut config = ClientConfig::clone(&base);
    config.alpn_protocols = vec![ALPN_HTTP1.to_vec()];
    let http1 = Arc::new(config);
    HTTP1.store(Some(Arc::new(Configs {
        base,
        http1: Arc::clone(&http1),
    })));
    Ok(http1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpn {
    None,
    Http1,
}

#[derive(Clone, Copy)]
pub(crate) struct Handshake<'a> {
    pub alpn: Alpn,
    pub roots: Option<&'a Configs>,
}

pub async fn tls<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    host: &str,
    alpn: Alpn,
) -> io::Result<ClientStream<S>> {
    handshake(stream, host, Handshake { alpn, roots: None }).await
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    host: &str,
    handshake: Handshake<'_>,
) -> io::Result<ClientStream<S>> {
    let config = match (handshake.roots, handshake.alpn) {
        (None, Alpn::None) => nanocode_tls::native_client_config().await?,
        (None, Alpn::Http1) => http1_config().await?,
        (Some(roots), Alpn::None) => Arc::clone(&roots.base),
        (Some(roots), Alpn::Http1) => Arc::clone(&roots.http1),
    };
    let name = ServerName::try_from(normalize_host(host).to_owned())
        .map_err(|_| invalid_input(format!("invalid TLS server name {host:?}")))?;
    nanocode_tls::connect(config, name, stream)
        .await
        .map_err(|error| {
            let rejected = error
                .get_ref()
                .and_then(|i| i.downcast_ref::<nanocode_tls::rustls::Error>())
                .is_some_and(|tls| {
                    matches!(tls, nanocode_tls::rustls::Error::InvalidCertificate(_))
                });
            if rejected {
                io::Error::new(io::ErrorKind::InvalidData, UntrustedCertificate(error))
            } else {
                error
            }
        })
}

#[derive(Debug)]
pub struct UntrustedCertificate(io::Error);

impl fmt::Display for UntrustedCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the server's TLS certificate is not trusted; if a proxy intercepts TLS, set SSL_CERT_FILE to its CA bundle",
        )
    }
}

impl std::error::Error for UntrustedCertificate {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub fn untrusted_certificate(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(cause) = next {
        if cause.is::<UntrustedCertificate>()
            || cause
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
                .is_some_and(|i| i.is::<UntrustedCertificate>())
        {
            return true;
        }
        next = cause.source();
    }
    false
}

pub async fn stream(
    host: &str,
    port: u16,
    secure: bool,
    proxy: Option<&Proxy>,
    resolved: &[SocketAddr],
    user_agent: Option<&str>,
    alpn: Alpn,
) -> io::Result<Box<dyn Duplex>> {
    stream_with(
        host,
        port,
        secure,
        proxy,
        resolved,
        user_agent,
        Handshake { alpn, roots: None },
    )
    .await
}

pub(crate) async fn stream_with(
    host: &str,
    port: u16,
    secure: bool,
    proxy: Option<&Proxy>,
    resolved: &[SocketAddr],
    user_agent: Option<&str>,
    target: Handshake<'_>,
) -> io::Result<Box<dyn Duplex>> {
    let Some(proxy) = proxy else {
        let socket = tcp(host, port, resolved).await?;
        return Ok(if secure {
            Box::new(handshake(socket, host, target).await?)
        } else {
            Box::new(socket)
        });
    };
    let socket = tcp(&proxy.host, proxy.port, &[]).await?;
    let mut socket: Box<dyn Duplex> = if proxy.scheme == ProxyScheme::Https {
        Box::new(
            handshake(
                socket,
                &proxy.host,
                Handshake {
                    alpn: Alpn::Http1,
                    roots: target.roots,
                },
            )
            .await?,
        )
    } else {
        Box::new(socket)
    };
    if !secure && !matches!(proxy.scheme, ProxyScheme::Socks5 | ProxyScheme::Socks5h) {
        return Ok(socket);
    }
    tunnel(&mut socket, proxy, host, port, user_agent).await?;
    Ok(if secure {
        Box::new(handshake(socket, host, target).await?)
    } else {
        socket
    })
}

pub fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[derive(Clone)]
pub(crate) struct Identity {
    certificates: Vec<CertificateDer<'static>>,
    key_pem: Vec<u8>,
}

impl Identity {
    pub fn from_pem(certificate_pem: &[u8], key_pem: &[u8]) -> io::Result<Self> {
        let bad = |d: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid client identity: {d}"),
            )
        };
        let certificates = CertificateDer::pem_slice_iter(certificate_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| bad(e.to_string()))?;
        if certificates.is_empty() {
            return Err(bad("no PEM certificates found".to_owned()));
        }
        PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| bad(e.to_string()))?;
        Ok(Self {
            certificates,
            key_pem: key_pem.to_vec(),
        })
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("certificates", &self.certificates.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RootsBuilder {
    built_in: bool,
    anchors: RootCertStore,
    files: Vec<PathBuf>,
    identity: Option<Identity>,
}

impl Default for RootsBuilder {
    fn default() -> Self {
        Self {
            built_in: true,
            anchors: RootCertStore::empty(),
            files: Vec::new(),
            identity: None,
        }
    }
}

impl RootsBuilder {
    pub const fn built_in(&mut self, enabled: bool) {
        self.built_in = enabled;
    }

    pub fn add_pem(&mut self, pem: &[u8]) -> io::Result<()> {
        let before = self.anchors.len();
        add_pem(&mut self.anchors, pem, "configured PEM bytes")?;
        assert!(self.anchors.len() > before);
        Ok(())
    }

    pub fn add_pem_file(&mut self, path: PathBuf) {
        self.files.push(path);
    }

    pub fn identity(&mut self, identity: Identity) {
        self.identity = Some(identity);
    }

    pub fn build(self) -> io::Result<Option<Arc<Roots>>> {
        if self.anchors.is_empty() && self.files.is_empty() && self.identity.is_none() {
            return if self.built_in {
                Ok(None)
            } else {
                Err(invalid_input(
                    "built-in TLS roots are disabled and no root certificates are configured",
                ))
            };
        }
        Ok(Some(Arc::new(Roots {
            built_in: self.built_in,
            anchors: self.anchors,
            files: self.files,
            identity: self.identity,
            loaded: SwapOption::empty(),
        })))
    }
}

pub(crate) struct Roots {
    built_in: bool,
    anchors: RootCertStore,
    files: Vec<PathBuf>,
    identity: Option<Identity>,
    loaded: SwapOption<Configs>,
}

impl Roots {
    pub async fn configs(self: &Arc<Self>) -> io::Result<Arc<Configs>> {
        if let Some(configs) = &*self.loaded.load() {
            return Ok(Arc::clone(configs));
        }
        let roots = Arc::clone(self);
        let base = nanocode_platform::spawn_blocking(move || roots.load())
            .await
            .map_err(io::Error::other)
            .and_then(|loaded| loaded)?;
        assert!(base.alpn_protocols.is_empty());
        let mut http1 = base.clone();
        http1.alpn_protocols = vec![ALPN_HTTP1.to_vec()];
        let configs = Arc::new(Configs {
            base: Arc::new(base),
            http1: Arc::new(http1),
        });
        self.loaded.store(Some(Arc::clone(&configs)));
        Ok(configs)
    }

    fn load(&self) -> io::Result<ClientConfig> {
        nanocode_tls::cpu::check()?;
        nanocode_tls::install_default_rustls_crypto_provider();
        let mut store = RootCertStore::empty();
        if self.built_in {
            let native = nanocode_platform::trust::load_native_certificates();
            let (added, _) = store.add_parsable_certificates(native.certificates);
            if added == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no usable native TLS trust roots",
                ));
            }
        }
        for file in &self.files {
            add_pem_file(&mut store, file)?;
        }
        store.roots.extend(self.anchors.roots.iter().cloned());
        if store.is_empty() {
            return Err(invalid_input(
                "built-in TLS roots are disabled and no root certificates are configured",
            ));
        }
        let builder = ClientConfig::builder().with_root_certificates(store);
        match &self.identity {
            None => Ok(builder.with_no_client_auth()),
            Some(id) => {
                let key = PrivateKeyDer::from_pem_slice(&id.key_pem)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                builder
                    .with_client_auth_cert(id.certificates.clone(), key)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
            }
        }
    }
}

fn add_pem_file(store: &mut RootCertStore, path: &Path) -> io::Result<()> {
    let pem = std::fs::read(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "cannot read root certificate file '{}': {e}",
                path.display()
            ),
        )
    })?;
    add_pem(store, &pem, &format!("'{}'", path.display()))
}

fn add_pem(store: &mut RootCertStore, pem: &[u8], source: &str) -> io::Result<()> {
    let bad = |d: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid root certificates in {source}: {d}"),
        )
    };
    let mut added = 0_usize;
    for cert in CertificateDer::pem_slice_iter(pem) {
        store
            .add(cert.map_err(|e| bad(e.to_string()))?)
            .map_err(|e| bad(e.to_string()))?;
        added += 1;
    }
    if added == 0 {
        return Err(bad("no PEM certificates found".to_owned()));
    }
    Ok(())
}
