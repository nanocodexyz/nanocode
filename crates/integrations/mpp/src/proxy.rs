use std::{
    collections::HashMap,
    fmt::Display,
    future::Future,
    io::Write as _,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use nanocode_bytes::Bytes;
use nanocode_http::{
    Method, StatusCode, Url,
    header::{
        CONNECTION, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHENTICATE,
        PROXY_AUTHORIZATION,
    },
    server::{self, Outgoing, Reply, Upgraded},
    types::uri::Authority,
};
use nanocode_sync::{Atom, FutureExt, StreamExt};
use nanocode_tls::rustls::{
    ServerConfig,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};

use super::{
    error::Fault,
    events::Events,
    flow::{DEFAULT_MAX_PAYMENT_RETRIES, FlowError, Policy, send_with_exchange},
    identity::{Identity, Proved},
    provider::PaymentProvider,
    x509::{self, Issuer, KeyPair},
};

type Providers<P> = Box<dyn Fn(&Url) -> Result<P, String> + Send + Sync>;

pub struct ForwardProxy<P> {
    listener: std::net::TcpListener,
    address: SocketAddr,
    token: String,
    certificates: PathBuf,
    providers: Providers<P>,
    events: Events,
    bypass: Vec<String>,
    identity: Option<Arc<Identity>>,
}

impl<P: PaymentProvider + 'static> ForwardProxy<P> {
    pub fn bind<E: Display>(
        providers: impl Fn(&Url) -> Result<P, E> + Send + Sync + 'static,
    ) -> Result<Self, Fault> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let mut rnd = [0u8; 16];
        nanocode_platform::fill_random(&mut rnd).map_err(|e| Fault::Internal(e.to_string()))?;
        Ok(Self {
            listener,
            address,
            token: nanocode_platform::Uuid::from_random_bytes(rnd)
                .simple()
                .to_string(),
            certificates: std::env::temp_dir()
                .join(format!("mpp-forward-proxy-{}.pem", std::process::id())),
            providers: Box::new(move |u| providers(u).map_err(|e| e.to_string())),
            events: Events::default(),
            bypass: Vec::new(),
            identity: None,
        })
    }

    #[must_use]
    pub fn bypass(mut self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.bypass.extend(hosts.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn events(mut self, events: Events) -> Self {
        self.events = events;
        self
    }

    #[must_use]
    pub fn identity(mut self, identity: Arc<Identity>) -> Self {
        self.identity = Some(identity);
        self
    }

    pub fn certificates(&self) -> &Path {
        &self.certificates
    }

    pub fn environment(&self) -> Vec<(&'static str, String)> {
        let proxy = format!("http://mpp:{}@{}", self.token, self.address);
        let mut no: Vec<String> = ["NO_PROXY", "no_proxy"]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok())
            .flat_map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .chain(["localhost", "127.0.0.1", "::1"].map(String::from))
            .chain(self.bypass.iter().cloned())
            .filter(|h| !h.is_empty())
            .collect();
        no.sort();
        no.dedup();
        let no = no.join(",");
        let ca = self.certificates.display().to_string();
        vec![
            ("HTTP_PROXY", proxy.clone()),
            ("HTTPS_PROXY", proxy.clone()),
            ("http_proxy", proxy.clone()),
            ("https_proxy", proxy),
            ("NO_PROXY", no.clone()),
            ("no_proxy", no),
            ("NODE_USE_ENV_PROXY", "1".to_owned()),
            ("SSL_CERT_FILE", ca.clone()),
            ("CURL_CA_BUNDLE", ca.clone()),
            ("REQUESTS_CA_BUNDLE", ca.clone()),
            ("NODE_EXTRA_CA_CERTS", ca),
        ]
    }

    pub fn spawn(self, policy: impl Future<Output = Policy> + Send + 'static) -> Result<(), Fault> {
        let (authority, root) = CertificateAuthority::generate()?;
        write_ca_bundle(&self.certificates, &root)?;
        let rt = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()?;
        self.listener.set_nonblocking(true)?;
        let client = nanocode_http::Client::builder()
            .no_proxy()
            .redirect(nanocode_http::redirect::Policy::none())
            .build()
            .map_err(|e| Fault::http(format!("failed to build the proxy's HTTP client: {e}")))?;
        let creds = x509::base64(format!("mpp:{}", self.token).as_bytes());
        let auth = HeaderValue::from_str(&format!("Basic {creds}"))
            .map_err(cfg_err("invalid proxy credentials"))?;
        let (providers, events, identity) = (self.providers, self.events, self.identity);
        let serve = move |listener: std::net::TcpListener, first: Option<std::net::TcpStream>| {
            std::thread::Builder::new()
                .name("mpp-forward-proxy".into())
                .spawn(move || {
                    let reg = {
                        let _g = rt.enter();
                        nanocode_executor::TcpListener::from_std(listener).and_then(|l| {
                            first.map(nanocode_executor::TcpStream::from_std).transpose().map(|f| (l, f))
                        })
                    };
                    let (listener, mut next) = match reg {
                        Ok(r) => r,
                        Err(error) => {
                            nanocode_trace::warn!(%error, "the paying proxy stopped before its first connection");
                            return;
                        }
                    };
                    rt.block_on(async move {
                        let proxy = Arc::new(Proxy {
                            client,
                            policy: policy.await,
                            events,
                            auth,
                            authority,
                            providers,
                            paying: Atom::default(),
                            identity,
                        });
                        loop {
                            let s = match next.take() {
                                Some(s) => s,
                                None => match listener.accept().await {
                                    Ok((s, _)) => s,
                                    Err(_) => continue,
                                },
                            };
                            let p = proxy.clone();
                            nanocode_platform::spawn_task(async move {
                                let _ = server::serve(Box::new(s), server::Options::default(), move |r| {
                                    p.clone().handle(r).boxed()
                                })
                                .await;
                            });
                        }
                    })
                })
                .map(drop)
        };
        let Ok(ambient) = nanocode_executor::Handle::try_current() else {
            return serve(self.listener, None).map_err(Into::into);
        };
        let waiting = nanocode_executor::TcpListener::from_std(self.listener)?;
        drop(ambient.spawn(async move {
            let first = waiting.accept().await.and_then(|(s, _)| s.into_std());
            if let Err(error) = waiting.into_std().and_then(|l| serve(l, first.ok())) {
                nanocode_trace::warn!(%error, "the paying proxy did not start");
            }
        }));
        Ok(())
    }
}

fn write_ca_bundle(path: &Path, root: &[u8]) -> Result<(), Fault> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(x509::pem(root).as_bytes())?;
    if let Some(native) = nanocode_platform::trust::native_bundle_file() {
        std::io::copy(&mut std::fs::File::open(native)?, &mut f)?;
        return Ok(());
    }
    let native = nanocode_platform::trust::load_native_certificates();
    if native.certificates.is_empty() {
        return Err(Fault::config(format!(
            "no trusted root certificates to bundle with the proxy's: {:?}",
            native.errors
        )));
    }
    for c in &native.certificates {
        f.write_all(x509::pem(c.as_ref()).as_bytes())?;
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .fold(0u8, |d, (l, r)| std::hint::black_box(d | (l ^ r)))
            == 0
}

fn cached<V: Clone, E>(
    cache: &Atom<HashMap<String, V>>,
    key: &str,
    build: impl FnOnce() -> Result<V, E>,
) -> Result<V, E> {
    if let Some(v) = cache.read(|m| m.get(key).cloned()) {
        return Ok(v);
    }
    let v = build()?;
    Ok(cache.update(|m| m.entry(key.to_owned()).or_insert_with(|| v.clone()).clone()))
}

struct Proxy<P> {
    client: nanocode_http::Client,
    policy: Policy,
    events: Events,
    auth: HeaderValue,
    authority: CertificateAuthority,
    providers: Providers<P>,
    paying: Atom<HashMap<String, P>>,
    identity: Option<Arc<Identity>>,
}

impl<P: PaymentProvider + 'static> Proxy<P> {
    async fn handle(self: Arc<Self>, mut req: server::Request) -> Reply {
        if !req
            .headers
            .get(PROXY_AUTHORIZATION)
            .is_some_and(|v| constant_time_eq(v.as_bytes(), self.auth.as_bytes()))
        {
            let mut r = respond(
                StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                "proxy authentication required",
            );
            r.headers.insert(
                PROXY_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"mpp\""),
            );
            return r;
        }
        if req.method != Method::CONNECT {
            return match Url::parse(&req.target) {
                Ok(u) if u.scheme() == "http" => self.forward(req, u).await,
                _ => respond(
                    StatusCode::BAD_REQUEST,
                    "expected CONNECT or an absolute http:// URL",
                ),
            };
        }
        let (Ok(auth), Some(up)) = (req.target.parse::<Authority>(), req.upgrade.take()) else {
            return respond(StatusCode::BAD_REQUEST, "CONNECT needs host:port");
        };
        if Url::parse(&format!("https://{auth}/")).is_ok_and(|u| self.policy.allows(&u)) {
            nanocode_platform::spawn_task(async move {
                if let Ok(u) = up.await {
                    self.intercept(u, auth).await;
                }
            });
            return Reply::empty();
        }
        match nanocode_executor::TcpStream::connect(auth.as_str()).await {
            Ok(mut srv) => {
                nanocode_platform::spawn_task(async move {
                    if let Ok(mut u) = up.await {
                        let _ = nanocode_io::copy_bidirectional(&mut u, &mut srv).await;
                    }
                });
                Reply::empty()
            }
            Err(e) => respond(StatusCode::BAD_GATEWAY, &format!("{auth}: {e}")),
        }
    }

    async fn intercept(self: Arc<Self>, upgraded: Upgraded, auth: Authority) {
        let host = auth.host().trim_start_matches('[').trim_end_matches(']');
        let Ok(cfg) = self.authority.server_config(host) else {
            return;
        };
        let Ok(stream) = nanocode_tls::accept(cfg, upgraded).await else {
            return;
        };
        let _ = server::serve(Box::new(stream), server::Options::default(), move |req| {
            let p = self.clone();
            let url = Url::parse(&format!("https://{auth}{}", req.target));
            async move {
                match url {
                    Ok(u) => p.forward(req, u).await,
                    Err(e) => respond(StatusCode::BAD_REQUEST, &e.to_string()),
                }
            }
            .boxed()
        })
        .await;
    }

    async fn forward(&self, req: server::Request, url: Url) -> Reply {
        self.pay(req, url)
            .await
            .unwrap_or_else(|(s, m)| respond(s, &m))
    }

    async fn pay(&self, req: server::Request, url: Url) -> Result<Reply, (StatusCode, String)> {
        let server::Request {
            method,
            mut headers,
            body,
            ..
        } = req;
        let body = body
            .collect()
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        strip_hop_by_hop(&mut headers);
        headers.remove(HOST);
        let mut fwd = nanocode_http::Request::new(method, url.clone());
        *fwd.headers_mut() = headers;
        *fwd.body_mut() = Some(body.into());
        let provider = self
            .policy
            .allows(&url)
            .then(|| {
                cached(&self.paying, &url.origin().ascii_serialization(), || {
                    (self.providers)(&url)
                })
                .map_err(|e| (StatusCode::BAD_GATEWAY, e))
            })
            .transpose()?;
        let resp = match &provider {
            Some(p) => send_with_exchange(
                &mut Proved {
                    exchange: self.client.clone(),
                    identity: self.identity.as_deref(),
                },
                fwd,
                p,
                &self.policy,
                &self.events,
                DEFAULT_MAX_PAYMENT_RETRIES,
            )
            .await
            .map_err(|e| match e {
                FlowError::Payment(e) => (
                    StatusCode::PAYMENT_REQUIRED,
                    format!("MPP payment failed: {e}"),
                ),
                FlowError::Send(e) => (StatusCode::BAD_GATEWAY, e.to_string()),
            })?,
            None => self
                .client
                .execute(fwd)
                .await
                .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?,
        };
        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        let status = resp.status();
        let mut hdrs = resp.headers().clone();
        strip_hop_by_hop(&mut hdrs);
        let stream = resp.bytes_stream();
        let body: server::BodyStream = match provider.filter(|_| is_sse) {
            Some(p) => {
                let client = self.client.clone();
                let mut sse = ServerSentEvents::default();
                stream
                    .map(move |chunk| {
                        let chunk = chunk?;
                        for (name, data) in sse.push(&chunk) {
                            if let Some(w) = p.stream_event(&client, url.as_str(), &name, &data) {
                                nanocode_platform::spawn_task(async move {
                                    let _ = w.await;
                                });
                            }
                        }
                        Ok(chunk)
                    })
                    .boxed()
            }
            None => stream.map(|c| c.map_err(Into::into)).boxed(),
        };
        let mut reply = Reply::new(status, Outgoing::Stream(body));
        reply.headers = hdrs;
        Ok(reply)
    }
}

struct CertificateAuthority {
    issuer: Issuer,
    key: KeyPair,
    crypto: Arc<CryptoProvider>,
    configs: Atom<HashMap<String, Arc<ServerConfig>>>,
}

fn cfg_err<E: Display>(msg: &'static str) -> impl FnOnce(E) -> Fault {
    move |e| Fault::config(format!("{msg}: {e}"))
}

impl CertificateAuthority {
    fn generate() -> Result<(Self, Vec<u8>), Fault> {
        nanocode_tls::cpu::check().map_err(|e| Fault::config(e.to_string()))?;
        let crypto = CryptoProvider::get_default().cloned().ok_or_else(|| {
            Fault::config("install a default rustls CryptoProvider before binding a ForwardProxy")
        })?;
        let ca_key = KeyPair::generate().map_err(cfg_err("failed to generate the proxy CA key"))?;
        let (issuer, root) =
            Issuer::self_signed(ca_key).map_err(cfg_err("failed to sign the proxy CA"))?;
        let key = KeyPair::generate().map_err(cfg_err("failed to generate the proxy key"))?;
        Ok((
            Self {
                issuer,
                key,
                crypto,
                configs: Atom::default(),
            },
            root,
        ))
    }

    fn server_config(&self, host: &str) -> Result<Arc<ServerConfig>, Fault> {
        cached(&self.configs, host, || {
            let cert = self
                .issuer
                .sign_server(host, &self.key)
                .map_err(cfg_err("failed to sign a proxy certificate"))?;
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.pkcs8().to_vec()));
            let mut cfg = ServerConfig::builder_with_provider(self.crypto.clone())
                .with_safe_default_protocol_versions()
                .map_err(cfg_err("unsupported TLS versions"))?
                .with_no_client_auth()
                .with_single_cert(vec![CertificateDer::from(cert)], key)
                .map_err(cfg_err("invalid proxy certificate"))?;
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(Arc::new(cfg))
        })
    }
}

#[derive(Default)]
struct ServerSentEvents {
    buf: Vec<u8>,
    name: Option<String>,
    data: Vec<String>,
}

impl ServerSentEvents {
    fn push(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=end).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\n', '\r']);
            let field = |p| {
                line.strip_prefix(p)
                    .map(|v| v.strip_prefix(' ').unwrap_or(v).to_owned())
            };
            if line.is_empty() {
                let data = std::mem::take(&mut self.data).join("\n");
                events.extend(self.name.take().map(|n| (n, data)));
            } else if let Some(n) = field("event:") {
                self.name = Some(n);
            } else if let Some(d) = field("data:") {
                self.data.push(d);
            }
        }
        events
    }
}

fn strip_hop_by_hop(hdrs: &mut HeaderMap) {
    let nom: Vec<_> = hdrs
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| HeaderName::from_bytes(n.trim().as_bytes()).ok())
        .collect();
    for n in nom {
        hdrs.remove(n);
    }
    for n in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        hdrs.remove(n);
    }
}

fn respond(status: StatusCode, msg: &str) -> Reply {
    Reply::new(status, Outgoing::Full(Bytes::from(format!("{msg}\n"))))
}
