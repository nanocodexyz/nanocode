use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::File,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nanocode::{
    ClaudeModel, Model, ModelSelection,
    http::{self as layer, BoxFuture, Event, EventHook, Layer, Next},
    tools::mcp::{McpPaymentManagement, McpPaymentProvider, McpPendingPayment, McpServer},
};
use nanocode_mpp::{
    Listeners,
    charge::AutoswapConfig,
    error::Fault,
    events::Events,
    flow::{self, DEFAULT_MAX_PAYMENT_RETRIES, Exchange, FlowError, Policy},
    http_client,
    identity::{Asker, Identity, Proved},
    mcp::{self, McpPayment},
    notify,
    payer::Payer,
    protocol::{Challenge, Credential, INTENT_CHARGE, INTENT_SESSION, METHOD_NAME, Receipt},
    provider::{
        ManagementFuture, ManagementTransport, PaymentContext, PaymentEventFuture, PaymentProvider,
        PendingPayment,
    },
    proxy::ForwardProxy,
    session::SessionProvider,
    store::{FileChannelStore, FileChannelStoreOptions, default_channel_database_path},
    tx::{CHAIN_ID, DEFAULT_RPC_URL, OUSD, PATH_USD, USDC, USDT0, machine_token},
    wallet,
};
use nanocode_sync::{Atom, Signal, SingleFlight, Stream};
use nanocode_tempo::{Address, U256};
use serde_json::Value;

use crate::{
    cli::GatewayArgs,
    host::{ModelClients, Panel, Result, Route},
};

const MERCATOR: &str = "https://mercator.sh/mcp";
const GATEWAY: &str = "https://gateway.tempo-dev.workers.dev/mcp";
const TEMPO_GATEWAY: &str = "https://gateway.tempo-dev.workers.dev";
const BOUNDLESS: &str = "https://api.inference.boundless.network/mpp/v1";
const MACH: u128 = 1_000_000;
const WATERFALL: Duration = Duration::from_secs(30);
const WATERFALL_COLUMNS: usize = 30;
const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

type StrRes<T> = std::result::Result<T, String>;
type Slot = (String, Arc<File>);
type Closable = (SessionProvider, String, Arc<File>);
type Bundle = (PathBuf, Arc<AtomicBool>);
type OpenAiSource = Arc<dyn Fn() -> nanocode::codex::OpenAiBuilder + Send + Sync>;
type ClaudeSource = Arc<dyn Fn() -> nanocode::claude::ClaudeClient + Send + Sync>;
pub(crate) type Offered = Vec<(ModelSelection, Option<String>)>;
pub(crate) type Start = Box<dyn FnOnce() + Send>;

fn to_str<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn warn_proxy(error: impl std::fmt::Display) {
    nanocode_trace::warn!(
        target: "nanocode",
        error = %error,
        "shell commands pay no Tempo services: the paying proxy did not start"
    );
}

async fn fetch_bytes(
    request: nanocode_http::RequestBuilder,
) -> std::result::Result<Vec<u8>, nanocode_http::Error> {
    request
        .send()
        .await
        .map(nanocode_http::decode_flate_response)?
        .error_for_status()?
        .bytes()
        .await
        .map(|b| b.to_vec())
}

async fn blocking<T, E>(f: impl FnOnce() -> std::result::Result<T, E> + Send + 'static) -> StrRes<T>
where
    T: Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    nanocode_platform::spawn_blocking(f)
        .await
        .map_err(to_str)?
        .map_err(to_str)
}

#[derive(Clone)]
struct Mpp {
    wallet: Wallet,
    probe: String,
    warm: Arc<(Signal, SingleFlight<()>)>,
    identity: Arc<Identity>,
}

impl Mpp {
    fn new(wallet: Wallet, probe: String, identity: Arc<Identity>) -> Self {
        Self {
            wallet,
            probe,
            warm: Arc::default(),
            identity,
        }
    }

    async fn preconnect(&self, request: &[u8]) {
        if self.warm.0.is_fired() {
            return;
        }
        self.warm
            .1
            .run(|| async {
                let (Ok(wallet), Ok(client)) =
                    (self.wallet.get().await, self.wallet.payments.client())
                else {
                    return;
                };
                let Ok(req) = serde_json::from_slice::<Value>(request) else {
                    return;
                };
                if !req["model"].is_string() {
                    return;
                }
                let body = serde_json::json!({ "model": req["model"] }).to_string();
                let _ = wallet.preconnect(&client, &self.probe, body).await;
                self.warm.0.fire();
            })
            .await;
    }
}

impl Layer for Mpp {
    fn send<'a>(
        &'a self,
        request: layer::Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, std::result::Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            self.preconnect(request.body.as_bytes().map_or(&[], |v| v))
                .await;
            let url = nanocode_http::Url::parse(&request.url)
                .map_err(|e| layer::Error::new(e.to_string()).unsent(true))?;
            let mut paid = nanocode_http::Request::new(request.method, url);
            *paid.headers_mut() = request.headers;
            *paid.body_mut() = Some(request.body.into());
            let mut exchange = Proved {
                exchange: NextExchange {
                    next,
                    client: self
                        .wallet
                        .payments
                        .client()
                        .map_err(|e| layer::Error::new(e).unsent(true))?,
                    body: None,
                },
                identity: Some(self.identity.as_ref()),
            };
            let response = flow::send_with_exchange(
                &mut exchange,
                paid,
                &self.wallet,
                &Policy::Always,
                &self.wallet.payments.events,
                DEFAULT_MAX_PAYMENT_RETRIES,
            )
            .await
            .map_err(|e| match e {
                FlowError::Send(e) => e,
                FlowError::Payment(e) => layer::Error::new(e.to_string()),
            })?;
            let body = exchange
                .exchange
                .body
                .ok_or_else(|| layer::Error::new("the payment flow returned no response"))?;
            Ok(
                layer::Response::new(response.status(), response.headers().clone(), body)
                    .with_events(StreamPayments {
                        mpp: self.clone(),
                        url: request.url,
                    }),
            )
        })
    }
}

struct PaidSender {
    client: nanocode_http::Client,
    layer: Mpp,
}

impl layer::Sender for PaidSender {
    fn send(
        &self,
        request: layer::Request,
    ) -> BoxFuture<'_, std::result::Result<layer::Response, layer::Error>> {
        Box::pin(async move {
            let sender = nanocode_http::ClientSender::new(&self.client);
            match self.layer.send(request, Next::new(&sender)).await {
                Err(e)
                    if !(e.is_retryable()
                        || e.is_timeout()
                        || e.is_unsent()
                        || e.is_interrupted()) =>
                {
                    Ok(layer::Response::new(
                        nanocode_http::StatusCode::PAYMENT_REQUIRED,
                        Default::default(),
                        Box::pin(nanocode_sync::stream::iter([Ok(e
                            .to_string()
                            .into_bytes())])),
                    ))
                }
                answered => answered,
            }
        })
    }
}

impl nanocode::freehand::Spend for Payments {
    fn spent(&self) -> Option<nanocode::UsdAmount> {
        self.ledger.read(Ledger::spent_usd)
    }
}

struct StreamPayments {
    mpp: Mpp,
    url: String,
}

impl EventHook for StreamPayments {
    fn event(
        &mut self,
        event: Event<'_>,
    ) -> Option<BoxFuture<'static, std::result::Result<(), layer::Error>>> {
        let client = self.mpp.wallet.payments.client().ok()?;
        let work = self
            .mpp
            .wallet
            .stream_event(&client, &self.url, event.name?, event.data)?;
        Some(Box::pin(async move {
            work.await
                .map_err(|e| layer::Error::new(format!("MPP session stream: {e}")))
        }))
    }
}

struct NextExchange<'a> {
    next: Next<'a>,
    client: nanocode_http::Client,
    body: Option<layer::Body>,
}

impl Exchange for NextExchange<'_> {
    type Error = layer::Error;

    fn http_client(&self) -> Option<nanocode_http::Client> {
        Some(self.client.clone())
    }

    async fn send(
        &mut self,
        request: nanocode_http::Request,
    ) -> std::result::Result<nanocode_http::Response, layer::Error> {
        let sent = layer::Request {
            method: request.method().clone(),
            url: request.url().to_string(),
            headers: request.headers().clone(),
            body: request
                .body()
                .and_then(nanocode_http::Body::request_body)
                .unwrap_or_default(),
        };
        let (status, headers, mut body, _) = self.next.send(sent).await?.into_parts();
        if status != nanocode_http::StatusCode::UNAUTHORIZED
            && status != nanocode_http::StatusCode::FORBIDDEN
        {
            self.body = Some(body);
            return Ok(nanocode_http::Response::from_stream(
                status,
                headers,
                request.url().clone(),
                nanocode_sync::stream::empty(),
            ));
        }
        let mut refusal = Vec::new();
        while let Some(chunk) = nanocode_sync::StreamExt::next(&mut body).await {
            refusal.extend_from_slice(&chunk?);
        }
        self.body = Some(Box::pin(nanocode_sync::stream::iter([Ok(refusal.clone())])));
        Ok(nanocode_http::Response::from_stream(
            status,
            headers,
            request.url().clone(),
            nanocode_sync::stream::iter([Ok(refusal.into())]),
        ))
    }
}

#[derive(Clone)]
struct Payments {
    client: Arc<Atom<Option<nanocode_http::Client>>>,
    ledger: Arc<Atom<Ledger>>,
    listeners: Arc<Listeners>,
    events: Events,
    failure: Arc<Atom<Option<String>>>,
    session: Option<String>,
    wallets: Arc<Atom<HashMap<String, Wallet>>>,
    slots: Arc<Atom<HashMap<String, Slot>>>,
    closing: Arc<Atom<Vec<Closable>>>,
    short: Arc<Atom<bool>>,
}

#[derive(Clone, Default)]
struct Ledger {
    machine: Address,
    models: Vec<String>,
    services: BTreeMap<String, Service>,
    sessions: HashMap<String, SessionProvider>,
}

#[derive(Clone)]
struct Service {
    host: String,
    model: bool,
    symbol: String,
    spent: u128,
    requests: u64,
    last: u128,
    charges: VecDeque<(Instant, i128)>,
}

impl Service {
    fn charged(&mut self, change: i128) {
        let now = Instant::now();
        self.charges.push_back((now, change));
        while self
            .charges
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > WATERFALL)
        {
            self.charges.pop_front();
        }
    }

    fn buckets(&self, now: Instant) -> [i128; WATERFALL_COLUMNS] {
        let mut buckets = [0; WATERFALL_COLUMNS];
        let width = (WATERFALL / WATERFALL_COLUMNS as u32).as_nanos();
        for (at, change) in &self.charges {
            let age = now.duration_since(*at);
            if age < WATERFALL {
                buckets[WATERFALL_COLUMNS - 1 - (age.as_nanos() / width) as usize] += change;
            }
        }
        buckets
    }
}

impl Payments {
    fn new(machine: Address, models: Vec<String>, session: Option<String>) -> Self {
        let events = Events::default();
        let ledger = Arc::new(Atom::new(Ledger {
            machine,
            models,
            ..Ledger::default()
        }));
        let listeners = Arc::<Listeners>::default();
        let short = Arc::<Atom<bool>>::default();
        let (paid, updated, funded) = (ledger.clone(), ledger.clone(), short.clone());
        let (told, deposits) = (listeners.clone(), listeners.clone());
        events.on_payment_response(move |ctx| {
            funded.set(false);
            if let Some(amount) = ctx.amount {
                let receipt = ctx.receipt.as_ref();
                let funding = ctx
                    .funding_currency
                    .clone()
                    .or_else(|| Some(receipt?.extension("fundingCurrency")?.to_owned()));
                let reference = receipt.map_or("", |r| r.reference.as_str());
                notify(
                    &told,
                    paid.update(|l| {
                        l.record(
                            &ctx.url,
                            &ctx.challenge,
                            amount,
                            funding.as_deref(),
                            reference,
                        )
                    }),
                );
            }
        });
        events.on_deposit(move |ctx| {
            let sym = ctx
                .currency
                .as_deref()
                .map(|c| symbol(c, machine))
                .unwrap_or_default();
            let host = ctx.url.host_str().unwrap_or_default();
            let msg = if ctx.opened {
                format!(
                    "opened a {} {sym} session with {host} (channel {})",
                    mach(ctx.amount),
                    ctx.channel_id
                )
            } else {
                format!(
                    "topped up the {host} session by {} {sym} (deposit {} {sym})",
                    mach(ctx.amount),
                    mach(ctx.deposit)
                )
            };
            notify(&deposits, Some(msg));
        });
        events.on_payment_update(move |ctx| {
            updated.update(|l| l.update(&ctx.url, ctx.change));
        });
        Self {
            client: Arc::default(),
            ledger,
            listeners,
            events,
            failure: Arc::default(),
            session,
            wallets: Arc::default(),
            slots: Arc::default(),
            closing: Arc::default(),
            short,
        }
    }

    fn record_charge(
        &self,
        url: &nanocode_http::Url,
        challenge: &Challenge,
        amount: u128,
        funding: Option<&str>,
        reference: &str,
    ) {
        notify(
            &self.listeners,
            self.ledger
                .update(|l| l.record(url, challenge, amount, funding, reference)),
        );
    }

    fn client(&self) -> StrRes<nanocode_http::Client> {
        http_client(&self.client)
    }

    fn wallet(&self, url: &nanocode_http::Url, terms: &Terms) -> Wallet {
        let origin = url.origin().ascii_serialization();
        self.wallets.update(|wallets| {
            wallets
                .entry(origin.clone())
                .or_insert_with(|| Wallet {
                    url: url.clone(),
                    terms: terms.clone(),
                    payments: self.clone(),
                    loaded: Arc::default(),
                    loading: Arc::default(),
                })
                .clone()
        })
    }

    fn store(&self, origin: String, service: &str) -> Result<(FileChannelStore, Arc<File>)> {
        let (namespace, users) = match self.slots.read(|slots| slots.get(&origin).cloned()) {
            Some(slot) => slot,
            None => {
                let (slot, users) = session_slot(&origin, self.session.as_deref())?;
                let namespace = if slot == "0" {
                    origin.clone()
                } else {
                    format!("{origin}#{slot}")
                };
                let users = Arc::new(users);
                self.slots.update(|slots| {
                    slots
                        .entry(origin.clone())
                        .or_insert_with(|| (namespace.clone(), Arc::clone(&users)))
                        .clone()
                })
            }
        };
        let store = FileChannelStore::open(FileChannelStoreOptions {
            namespace,
            path: Some(default_channel_database_path()?.with_file_name("wallet-channels.db")),
            request_url: Some(service.to_owned()),
        })?;
        Ok((store, users))
    }

    fn sessions(
        &self,
        wallet: &Payer,
        service: &nanocode_http::Url,
        terms: &Terms,
    ) -> Result<Payer> {
        let mut origin = service.origin().ascii_serialization();
        if let Some(variant) = &terms.variant {
            origin = format!("{origin}~{variant}");
        }
        let (store, users) = self.store(origin, service.as_str())?;
        let wallet = wallet.clone().with_session_store(store);
        let host = service.host_str().unwrap_or_default().to_owned();
        let session = wallet.session_for(service.as_str())?;
        self.ledger.update(|l| {
            l.sessions.insert(host.clone(), session.clone());
        });
        let close = match terms.close {
            Close::Keep => None,
            Close::Responses => Some(format!("{service}/responses")),
            Close::Service => Some(service.to_string()),
        };
        if let Some(url) = close {
            self.closing
                .update(|c| c.push((session.clone(), url.clone(), Arc::clone(&users))));
        }
        Ok(wallet)
    }

    fn mcp(&self, url: &str, terms: &Terms) -> Result<McpServer> {
        let url: nanocode_http::Url = url.parse()?;
        Ok(
            McpServer::http(url.as_str()).payment_provider(Arc::new(McpPayments {
                wallet: self.wallet(&url, terms),
                url,
            })),
        )
    }

    fn notices(&self) -> impl Stream<Item = String> + use<> {
        let (sender, receiver) = nanocode_sync::mpsc::unbounded_channel();
        self.listeners.update(|l| l.push(sender.clone()));
        nanocode_sync::stream::unfold(receiver, |mut rx| async move {
            rx.recv().await.map(|notice| (notice, rx))
        })
    }

    fn status(&self) -> Option<String> {
        if let Some(error) = self.failure.read(Clone::clone) {
            return Some(format!("mpp.dev directory unavailable: {error}"));
        }
        self.ledger
            .read(|l| (!l.services.is_empty()).then(|| format!("spent {}", l.totals())))
    }
}

impl Ledger {
    fn panel(&self) -> Option<Panel> {
        let mut services: Vec<_> = self.services.iter().collect();
        if services.is_empty() {
            return None;
        }
        services.sort_by_key(|(_, s)| std::cmp::Reverse(s.spent));
        let now = Instant::now();
        let buckets: Vec<_> = services.iter().map(|(_, s)| s.buckets(now)).collect();
        let peak = buckets.iter().flatten().copied().max().unwrap_or(0).max(1);
        let window: i128 = buckets.iter().flatten().filter(|c| **c > 0).sum();
        let calls: u64 = services.iter().map(|(_, s)| s.requests).sum();
        let rows = services
            .iter()
            .zip(&buckets)
            .map(|((host, s), b)| {
                let left = self
                    .sessions
                    .get(&s.host)
                    .map(|sess| sess.spend().remaining)
                    .filter(|left| *left > 0)
                    .map_or_else(String::new, |left| {
                        format!("{} {} left", mach(left), s.symbol)
                    });
                let live = s
                    .charges
                    .back()
                    .is_some_and(|(at, _)| now.duration_since(*at) < Duration::from_secs(2));
                vec![
                    format!("{} {host}", if live { '●' } else { ' ' }),
                    if s.model { "model" } else { "tool" }.to_owned(),
                    b.iter().map(|c| bar(*c, peak)).collect(),
                    priced(s.spent, &s.symbol),
                    format!("{}×", s.requests),
                    format!("last {}", priced(s.last, &s.symbol)),
                    left,
                ]
            })
            .collect();
        let rate = u128::try_from(window).unwrap_or(0) * 60 / WATERFALL.as_secs() as u128;
        let rate = match services.first() {
            _ if services.iter().all(|(_, s)| dollars(&s.symbol)) => {
                format!(" · ${}/min", mach(rate))
            }
            Some((_, first)) if services.iter().all(|(_, s)| s.symbol == first.symbol) => {
                format!(" · {} {}/min", mach(rate), first.symbol)
            }
            _ => String::new(),
        };
        Some(Panel {
            title: format!(
                "⚡ {} streamed · {calls} paid calls · {} services{rate}",
                self.totals(),
                services.len(),
            ),
            rows,
            accent: vec![2],
            refresh: buckets.iter().flatten().any(|c| *c != 0),
        })
    }

    fn record(
        &mut self,
        url: &nanocode_http::Url,
        challenge: &Challenge,
        amount: u128,
        funding: Option<&str>,
        reference: &str,
    ) -> Option<String> {
        let request = challenge.request.decode::<Value>().ok()?;
        let currency = match funding {
            Some(f) => f.to_owned(),
            None => request.get("currency")?.as_str()?.to_owned(),
        };
        let sym = symbol(&currency, self.machine);
        let host = url.host_str()?.to_owned();
        let model = self
            .models
            .iter()
            .any(|p| url.as_str().starts_with(p.as_str()));
        let key = match challenge.description.as_deref() {
            Some(d) if !model && !d.trim().is_empty() => format!("{host} · {d}"),
            _ => host.clone(),
        };
        let service = self.services.entry(key.clone()).or_insert(Service {
            host,
            model,
            symbol: sym.clone(),
            spent: 0,
            requests: 0,
            last: 0,
            charges: VecDeque::new(),
        });
        service.spent += amount;
        service.requests += 1;
        service.last = amount;
        service.charged(i128::try_from(amount).unwrap_or(i128::MAX));
        if model {
            return None;
        }
        let (intent, label) = match challenge.intent.as_str() {
            "session" => ("session", "channel"),
            intent => (intent, "tx"),
        };
        let token = if dollars(&sym) {
            format!(" in {sym}")
        } else {
            String::new()
        };
        Some(format!(
            "paid {}{token} to {key} ({intent}, {label} {reference})",
            priced(amount, &sym),
        ))
    }

    fn update(&mut self, url: &nanocode_http::Url, change: i128) {
        if let Some(s) = url.host_str().and_then(|h| self.services.get_mut(h)) {
            s.spent = s.spent.saturating_add_signed(change);
            s.last = s.last.saturating_add_signed(change);
            s.charged(change);
        }
    }

    fn spent_usd(&self) -> Option<nanocode::UsdAmount> {
        let mut paid = self
            .services
            .values()
            .filter(|s| dollars(&s.symbol))
            .map(|s| s.spent)
            .peekable();
        paid.peek()?;
        let nano = paid.sum::<u128>().saturating_mul(1_000);
        Some(nanocode::UsdAmount::from_nano_usd(
            u64::try_from(nano).unwrap_or(u64::MAX),
        ))
    }

    fn totals(&self) -> String {
        let mut usd = None::<u128>;
        let mut tokens = BTreeMap::<&str, u128>::new();
        for s in self.services.values() {
            if dollars(&s.symbol) {
                *usd.get_or_insert(0) += s.spent;
            } else {
                *tokens.entry(&s.symbol).or_default() += s.spent;
            }
        }
        usd.map(|t| format!("${}", mach(t)))
            .into_iter()
            .chain(tokens.into_iter().map(|(s, t)| priced(t, s)))
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

#[derive(Clone, Copy)]
enum Gas {
    Challenge,
    Token(Address),
    Held,
}

#[derive(Clone, Copy)]
enum Close {
    Keep,
    Responses,
    Service,
}

#[derive(Clone)]
struct Terms {
    currency: Address,
    gas: Gas,
    deposit: Option<u128>,
    variant: Option<String>,
    close: Close,
}

impl Terms {
    fn mainnet(deposit: Option<u128>, close: Close) -> Result<Self> {
        Ok(Self {
            currency: machine_token(CHAIN_ID).ok_or("MACH is not deployed on Tempo mainnet")?,
            gas: Gas::Challenge,
            deposit,
            variant: None,
            close,
        })
    }

    fn tempo(args: &GatewayArgs) -> Result<Self> {
        let machine = Self::mainnet(None, Close::Keep)?.currency;
        let wanted = args
            .tempo_currency
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let currency: Address = match wanted.as_str() {
            "" | "mach" => machine,
            "usdc.e" | "usdc" => USDC,
            "ousd" => OUSD,
            addr if addr.starts_with("0x") => addr.parse()?,
            other => {
                return Err(format!(
                    "--tempo-currency must be mach, ousd, usdc.e or a token address, not {other}"
                )
                .into());
            }
        };
        Ok(Self {
            currency,
            gas: match args.tempo_fee_token.as_deref() {
                Some(token) => Gas::Token(gas_token(token)?),
                None => Gas::Challenge,
            },
            deposit: Some(args.tempo_deposit.unwrap_or(2 * MACH)),
            variant: (currency != machine).then_some(wanted),
            close: if args.tempo_keep_session {
                Close::Keep
            } else {
                Close::Responses
            },
        })
    }
}

#[derive(Clone)]
struct Wallet {
    url: nanocode_http::Url,
    terms: Terms,
    payments: Payments,
    loaded: Arc<Atom<Option<(Payer, [u8; 32])>>>,
    loading: Arc<SingleFlight<StrRes<Payer>>>,
}

impl Wallet {
    fn ready(&self) -> Option<Payer> {
        self.loaded.read(|s| s.as_ref().map(|(p, _)| p.clone()))
    }

    async fn get(&self) -> StrRes<Payer> {
        self.loading
            .run(|| async {
                if let Some((payer, rev)) = self.loaded.read(Clone::clone)
                    && blocking(wallet::Wallet::revision).await? == rev
                {
                    return Ok(payer);
                }
                let (local, _) = blocking(wallet::Wallet::open).await?;
                let revision = local.fingerprint().map_err(to_str)?;
                let fee = match self.terms.gas {
                    Gas::Challenge => None,
                    Gas::Token(token) => Some(token),
                    Gas::Held => Some(self.held(local.account()).await?),
                };
                let opening = self.clone();
                let payer = blocking(move || opening.open(&local, fee)).await?;
                self.loaded.set(Some((payer.clone(), revision)));
                Ok(payer)
            })
            .await
    }

    async fn load(&self) -> std::result::Result<Payer, Fault> {
        self.get().await.map_err(Fault::Config)
    }

    async fn held(&self, account: Address) -> StrRes<Address> {
        let host = self.url.host_str().unwrap_or_default();
        let client = self.payments.client()?;
        let mut held = (U256::ZERO, None);
        for token in [
            "0x20C000000000000000000000b9537d11c60E8b50",
            "0x20c00000000000000000000014f22ca97301eb73",
            "0x20c0000000000000000000000000000000000000",
        ] {
            let bal = balance(&client, token, account).await?;
            if bal > held.0 {
                held = (bal, Some(token));
            }
        }
        held.1
            .ok_or_else(|| format!("{host} sponsors no gas, and the Tempo account holds no USDC.e, USDT0 or pathUSD to pay it in; --tempo-fee-token names another token"))?
            .parse()
            .map_err(to_str)
    }

    fn open(&self, local: &wallet::Wallet, fee: Option<Address>) -> StrRes<Payer> {
        let mut w = Payer::from_wallet(local)
            .map_err(to_str)?
            .with_expected_chain_id(CHAIN_ID)
            .with_preferred_currency(self.terms.currency)
            .with_autoswap(AutoswapConfig::default())
            .with_session_prepaid_requests(2)
            .with_session_events(self.payments.events.clone());
        if let Some(d) = self.terms.deposit {
            w = w
                .with_session_default_deposit(d)
                .with_session_top_up_amount(d);
        }
        if let Some(token) = fee {
            w = w.with_session_fee_token(token);
        }
        self.payments
            .sessions(&w, &self.url, &self.terms)
            .map_err(to_str)
    }

    fn noted<T>(&self, paid: std::result::Result<T, Fault>) -> std::result::Result<T, Fault> {
        if let Err(Fault::SpendingLimitExceeded { .. }) = &paid {
            notify(
                &self.payments.listeners,
                Some("Tempo spending limit reached. Run /wallet to see the remaining allowance or /wallet limit 150 to approve a new limit with your passkey.".to_owned()),
            );
        }
        if let Err(e) = &paid
            && e.is_insufficient_balance()
            && !*self.payments.short.set(true)
        {
            notify(
                &self.payments.listeners,
                Some(format!(
                    "the Tempo account holds too little to pay {} ({e}). Use /wallet fund to buy MACH by card",
                    self.url.host_str().unwrap_or_default()
                )),
            );
        }
        paid
    }
}

impl PaymentProvider for Wallet {
    fn supports(&self, method: &str, intent: &str) -> bool {
        match self.ready() {
            Some(w) => w.supports(method, intent),
            None => method == METHOD_NAME && [INTENT_CHARGE, INTENT_SESSION].contains(&intent),
        }
    }

    fn select_challenge<'a>(&self, challenges: &[&'a Challenge]) -> Option<&'a Challenge> {
        match self.ready() {
            Some(w) => w.select_challenge(challenges),
            None => Payer::select_for_currency(challenges, Some(self.terms.currency)),
        }
    }

    async fn pay_with_context(
        &self,
        challenge: &Challenge,
        context: PaymentContext,
    ) -> std::result::Result<Credential, Fault> {
        let w = self.load().await?;
        self.noted(w.pay_with_context(challenge, context).await)
    }

    async fn pay_with_management(
        &self,
        challenge: &Challenge,
        context: PaymentContext,
        management: &dyn ManagementTransport,
    ) -> std::result::Result<Credential, Fault> {
        let w = self.load().await?;
        self.noted(w.pay_with_management(challenge, context, management).await)
    }

    async fn commit_payment(
        &self,
        challenge: &Challenge,
        credential: &Credential,
    ) -> std::result::Result<(), Fault> {
        if let Some(w) = self.ready() {
            w.commit_payment(challenge, credential).await?;
        }
        Ok(())
    }

    async fn rollback_payment(
        &self,
        challenge: &Challenge,
        credential: &Credential,
    ) -> std::result::Result<(), Fault> {
        if let Some(w) = self.ready() {
            w.rollback_payment(challenge, credential).await?;
        }
        Ok(())
    }

    async fn invalidate_payment(
        &self,
        challenge: &Challenge,
        credential: &Credential,
    ) -> std::result::Result<(), Fault> {
        if let Some(w) = self.ready() {
            w.invalidate_payment(challenge, credential).await?;
        }
        Ok(())
    }

    fn abandon_payment(&self, challenge: &Challenge, credential: &Credential) {
        if let Some(w) = self.ready() {
            w.abandon_payment(challenge, credential);
        }
    }

    async fn prepaid_credential(&self, context: PaymentContext) -> Option<(Challenge, Credential)> {
        self.get().await.ok()?.prepaid_credential(context).await
    }

    fn record_receipt(
        &self,
        context: &PaymentContext,
        challenge: &Challenge,
        receipt: &Receipt,
    ) -> Option<u128> {
        self.ready()?.record_receipt(context, challenge, receipt)
    }

    fn funding_currency(&self, challenge: &Challenge) -> Option<String> {
        self.ready()?.funding_currency(challenge)
    }

    fn stream_event(
        &self,
        client: &nanocode_http::Client,
        url: &str,
        name: &str,
        data: &str,
    ) -> Option<PaymentEventFuture> {
        self.ready()?.stream_event(client, url, name, data)
    }

    fn accept_payment_header(&self) -> Option<String> {
        match self.ready() {
            Some(w) => w.accept_payment_header(),
            None => Some(format!(
                "{METHOD_NAME}/{INTENT_SESSION}, {METHOD_NAME}/{INTENT_CHARGE};q=0.5"
            )),
        }
    }
}

struct McpPayments {
    wallet: Wallet,
    url: nanocode_http::Url,
}

impl McpPaymentProvider for McpPayments {
    fn prepare<'life0, 'life1, 'async_trait>(
        &'life0 self,
        payment_required: &'life1 Value,
    ) -> BoxFuture<'async_trait, StrRes<Option<Box<dyn McpPendingPayment>>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.pay(payment_required, None).await })
    }

    fn prepare_with_management<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        payment_required: &'life1 Value,
        management: &'life2 dyn McpPaymentManagement,
    ) -> BoxFuture<'async_trait, StrRes<Option<Box<dyn McpPendingPayment>>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.pay(payment_required, Some(&ToolCall(management)))
                .await
        })
    }
}

impl McpPayments {
    async fn pay(
        &self,
        payment_required: &Value,
        management: Option<&ToolCall<'_>>,
    ) -> StrRes<Option<Box<dyn McpPendingPayment>>> {
        let Some(challenges) = mcp::extract_challenges_from_data(payment_required) else {
            return Ok(None);
        };
        self.wallet.get().await?;
        let payment = McpPayment::new(
            self.wallet.clone(),
            PaymentContext {
                url: self.url.clone(),
                headers: Default::default(),
                http_client: None,
            },
        );
        let pending = match management {
            Some(m) => payment.prepare_with_management(&challenges, m).await,
            None => payment.prepare(&challenges).await,
        }
        .map_err(to_str)?;
        let Some(pending) = pending else {
            return Ok(None);
        };
        Ok(Some(Box::new(McpPending {
            credential: mcp::credential_value(pending.credential()).map_err(to_str)?,
            pending,
            payment,
            receipt: None,
            url: self.url.clone(),
        })))
    }
}

struct ToolCall<'a>(&'a dyn McpPaymentManagement);

impl ManagementTransport for ToolCall<'_> {
    fn send<'a>(
        &'a self,
        _challenge: &'a Challenge,
        credential: &'a Credential,
    ) -> ManagementFuture<'a> {
        Box::pin(async move {
            let receipt = self
                .0
                .send(mcp::credential_value(credential)?)
                .await
                .map_err(Fault::Http)?;
            Ok(receipt.and_then(Receipt::from_value))
        })
    }
}

struct McpPending {
    pending: PendingPayment<Wallet>,
    payment: McpPayment<Wallet>,
    credential: Value,
    receipt: Option<Value>,
    url: nanocode_http::Url,
}

impl McpPendingPayment for McpPending {
    fn credential(&self) -> &Value {
        &self.credential
    }

    fn receipt(&mut self, receipt: &Value) {
        self.receipt = Some(receipt.clone());
    }

    fn commit<'async_trait>(self: Box<Self>) -> BoxFuture<'async_trait, StrRes<()>>
    where
        Self: 'async_trait,
    {
        Box::pin(async move {
            let challenge = self.pending.challenge();
            let charged = self
                .receipt
                .clone()
                .and_then(Receipt::from_value)
                .and_then(|r| self.payment.record_receipt(challenge, &r));
            let amount = match challenge.intent.as_str() {
                INTENT_SESSION => charged,
                _ => charged.or_else(|| challenge.amount()),
            };
            if let (Some(receipt), Some(amount)) = (&self.receipt, amount) {
                let wallet = self.payment.provider();
                let funding = wallet.funding_currency(challenge);
                let reference = receipt
                    .get("reference")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                wallet.payments.record_charge(
                    &self.url,
                    challenge,
                    amount,
                    funding.as_deref(),
                    reference,
                );
            }
            self.pending.commit().await.map_err(to_str)
        })
    }

    fn rollback<'async_trait>(self: Box<Self>) -> BoxFuture<'async_trait, StrRes<()>>
    where
        Self: 'async_trait,
    {
        Box::pin(async move { self.pending.rollback().await.map_err(to_str) })
    }
}

fn symbol(currency: &str, machine: Address) -> String {
    match currency.parse::<Address>() {
        Ok(c) if c == machine => "MACH".to_owned(),
        Ok(c) if c == USDC => "USDC.e".to_owned(),
        Ok(c) if c == PATH_USD => "pathUSD".to_owned(),
        Ok(c) if c == OUSD => "OUSD".to_owned(),
        _ => currency.to_owned(),
    }
}

fn bar(change: i128, peak: i128) -> char {
    if change <= 0 {
        return BARS[0];
    }
    let level = ((change as f64 / peak as f64).sqrt() * (BARS.len() - 1) as f64).ceil() as usize;
    BARS[level.clamp(1, BARS.len() - 1)]
}

pub(crate) fn mach(amount: u128) -> String {
    format!("{}.{:06}", amount / MACH, amount % MACH)
}

fn dollars(symbol: &str) -> bool {
    matches!(symbol, "MACH" | "USDC.e" | "pathUSD" | "OUSD")
}

fn priced(amount: u128, symbol: &str) -> String {
    if dollars(symbol) {
        format!("${}", mach(amount))
    } else {
        format!("{} {symbol}", mach(amount))
    }
}

pub(crate) struct Listing {
    url: String,
    gateway: bool,
    state: Atom<Listed>,
    flight: SingleFlight<()>,
}

enum Listed {
    Loading,
    Offers(Vec<Offer>),
    Failed(String),
}

struct Offer {
    model: Model,
    provider: String,
    upstream: String,
    price: Option<String>,
}

impl Listing {
    fn remote(url: String, gateway: bool) -> Arc<Self> {
        Arc::new(Self {
            url,
            gateway,
            state: Atom::new(Listed::Loading),
            flight: SingleFlight::default(),
        })
    }

    async fn load(&self, payments: &Payments) {
        if self.state.read(|s| matches!(s, Listed::Offers(_))) {
            return;
        }
        self.flight
            .run(|| async {
                let listed = match payments.client() {
                    Ok(client) => fetch_offers(&client, &self.url, self.gateway).await,
                    Err(e) => Err(e),
                };
                self.state.set(match listed {
                    Ok(offers) => Listed::Offers(offers),
                    Err(e) => Listed::Failed(e),
                });
            })
            .await;
    }

    fn read<T>(&self, f: impl FnOnce(&[Offer]) -> T) -> StrRes<T> {
        self.state.read(|s| match s {
            Listed::Loading => Err("listing models…".to_owned()),
            Listed::Failed(e) => Err(e.clone()),
            Listed::Offers(offers) => Ok(f(offers)),
        })
    }
}

async fn fetch_offers(
    client: &nanocode_http::Client,
    url: &str,
    gateway: bool,
) -> StrRes<Vec<Offer>> {
    let body = fetch_bytes(client.get(url))
        .await
        .map_err(|e| format!("listing models at {url}: {e}"))?;
    let listing: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("{url} did not return a model list: {e}"))?;
    let entries = listing[if gateway { "models" } else { "data" }]
        .as_array()
        .ok_or_else(|| format!("{url} returned no model list"))?;
    let mut offers = Vec::new();
    for entry in entries {
        let id = entry["id"]
            .as_str()
            .ok_or_else(|| format!("{url} listed a model without an id"))?;
        if gateway && id.starts_with("boundless/") {
            continue;
        }
        let rates = &entry[if gateway { "house" } else { "pricing" }];
        let price = match (&rates["input"], &rates["output"]) {
            (Value::Number(i), Value::Number(o)) => Some(format!("${i}/${o}")),
            _ => None,
        };
        let offer = Offer {
            model: id.parse::<Model>()?,
            provider: if gateway {
                entry["provider"]
                    .as_str()
                    .ok_or_else(|| format!("{url} names no provider for {id}"))?
                    .to_owned()
            } else {
                Tempo::BOUNDLESS.to_owned()
            },
            upstream: if gateway {
                entry["upstream"].as_str().unwrap_or(id).to_owned()
            } else {
                id.to_owned()
            },
            price,
        };
        if !gateway
            || offers
                .iter()
                .all(|known: &Offer| known.model != offer.model)
        {
            offers.push(offer);
        }
    }
    if offers.is_empty() {
        return Err(format!("{url} lists no models"));
    }
    Ok(offers)
}

#[derive(Clone)]
pub(crate) struct Tempo {
    openai: OpenAiSource,
    claude: ClaudeSource,
    boundless: OpenAiSource,
    freehand: [nanocode::freehand::FreehandHarness; 2],
    payments: Payments,
    listing: Arc<Listing>,
    catalog: Arc<Listing>,
}

impl Tempo {
    pub(crate) const NAME: &str = "tempo";
    pub(crate) const OUTPUT_TOKENS: u32 = 32_768;
    pub(crate) const PREFIX: &str = "tempo/";
    pub(crate) const ABOUT: &str = "models the Tempo gateway serves (OpenAI, Anthropic, Workers AI, Vercel, OpenRouter), paid from your Tempo wallet";
    pub(crate) const BOUNDLESS: &str = "boundless";
    pub(crate) const BOUNDLESS_ABOUT: &str = "models Boundless serves at api.inference.boundless.network, paid directly from your Tempo wallet";

    fn new(payments: &Payments, args: &GatewayArgs, identity: Arc<Identity>) -> Result<Self> {
        let terms = Terms::tempo(args)?;
        let gateway_v1 = format!("{TEMPO_GATEWAY}/v1");
        let wallet = payments.wallet(&nanocode_http::Url::parse(&gateway_v1)?, &terms);
        let unsponsored = Terms {
            gas: match terms.gas {
                Gas::Challenge => Gas::Held,
                gas => gas,
            },
            ..terms
        };
        let boundless = Mpp::new(
            payments.wallet(&nanocode_http::Url::parse(BOUNDLESS)?, &unsponsored),
            format!("{BOUNDLESS}/responses"),
            identity.clone(),
        );
        let responses = Mpp::new(
            wallet.clone(),
            format!("{gateway_v1}/responses"),
            identity.clone(),
        );
        let messages = Mpp::new(wallet, format!("{gateway_v1}/messages"), identity);
        let client = payments.client()?;
        let paid = |layer: &Mpp| -> Arc<dyn layer::Sender> {
            Arc::new(PaidSender {
                client: client.clone(),
                layer: layer.clone(),
            })
        };
        let on_responses = |base_url: String, layer: &Mpp| {
            nanocode::freehand::FreehandHarness::new()
                .openai(nanocode::freehand::OpenAiEndpoint {
                    base_url,
                    ..Default::default()
                })
                .sender(paid(layer))
                .spend(Arc::new(payments.clone()))
        };
        let openai_src = |base_url: String, layer: Mpp| -> OpenAiSource {
            let client = client.clone();
            Arc::new(move || {
                nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::gateway_managed())
                    .api_base_url(base_url.clone())
                    .transport(nanocode::codex::transport::ResponsesTransport::Https)
                    .http_client(client.clone())
                    .http_layer(layer.clone())
            })
        };
        let freehand = [
            on_responses(gateway_v1.clone(), &responses)
                .anthropic(nanocode::freehand::AnthropicEndpoint {
                    base_url: TEMPO_GATEWAY.to_owned(),
                    ..Default::default()
                })
                .anthropic_sender(paid(&messages)),
            on_responses(BOUNDLESS.to_owned(), &boundless),
        ];
        let claude_client = client.clone();
        Ok(Self {
            freehand,
            openai: openai_src(gateway_v1, responses),
            claude: Arc::new(move || {
                nanocode::claude::ClaudeClient::with_auth_headers(
                    claude_client.clone(),
                    format!("{TEMPO_GATEWAY}/v1/messages"),
                    Default::default(),
                )
                .with_http_layer(messages.clone())
            }),
            boundless: openai_src(BOUNDLESS.to_owned(), boundless),
            payments: payments.clone(),
            listing: Listing::remote(format!("{TEMPO_GATEWAY}/api/auction/models"), true),
            catalog: Listing::remote(format!("{BOUNDLESS}/models"), false),
        })
    }

    pub(crate) fn openai(&self) -> nanocode::codex::OpenAiBuilder {
        (self.openai)()
    }

    pub(crate) fn claude(&self) -> nanocode::claude::ClaudeClient {
        (self.claude)()
    }

    pub(crate) fn boundless(&self) -> nanocode::codex::OpenAiBuilder {
        (self.boundless)()
    }

    pub(crate) fn freehand(&self) -> nanocode::freehand::FreehandHarness {
        self.freehand[0].clone()
    }

    pub(crate) fn freehand_boundless(&self) -> nanocode::freehand::FreehandHarness {
        self.freehand[1].clone()
    }

    pub(crate) async fn load(&self) {
        nanocode_sync::future::join(
            self.listing.load(&self.payments),
            self.catalog.load(&self.payments),
        )
        .await;
    }

    fn spawn_providers(&self) -> Vec<nanocode::subagents::SpawnProvider> {
        let (groups, note) = self.groups();
        [
            (Route::Tempo, Self::NAME, Self::ABOUT),
            (Route::Boundless, Self::BOUNDLESS, Self::BOUNDLESS_ABOUT),
        ]
        .map(|(route, name, about)| nanocode::subagents::SpawnProvider {
            name: name.to_owned(),
            about: about.to_owned(),
            models: groups
                .iter()
                .filter(|(_, offered, _)| *offered == route)
                .flat_map(|(_, _, models)| models.iter().map(|(m, _)| m.clone()))
                .collect(),
            note: note.clone(),
        })
        .to_vec()
    }

    pub(crate) fn offer(&self, subagents: &nanocode::SubagentControl, drawn: bool) {
        let providers = self.spawn_providers();
        subagents.update_spawn_policy(|p| p.providers = Some(providers.clone()));
        if !drawn {
            let (tempo, registry) = (self.clone(), Arc::downgrade(subagents.registry()));
            subagents.registry().set_providers_loader(Arc::new(move || {
                let (tempo, registry) = (tempo.clone(), registry.clone());
                Box::pin(async move {
                    tempo.load().await;
                    let providers = tempo.spawn_providers();
                    if let Some(registry) = registry.upgrade() {
                        registry.update_spawn_policy(|p| p.providers = Some(providers.clone()));
                    }
                })
            }));
            return;
        }
        let (tempo, subagents) = (self.clone(), subagents.clone());
        nanocode_platform::spawn_task(async move {
            crate::app::FIRST_FRAME.wait().await;
            tempo.load().await;
            let providers = tempo.spawn_providers();
            subagents.update_spawn_policy(|p| p.providers = Some(providers.clone()));
        });
    }

    pub(crate) fn model(id: &str) -> ModelSelection {
        match (Model::known(id), id.parse::<ClaudeModel>()) {
            (Some(m), _) => ModelSelection::Codex(m),
            (None, Ok(m)) => ModelSelection::Claude(m),
            (None, Err(_)) => Self::boundless_model(id),
        }
    }

    pub(crate) fn boundless_model(id: &str) -> ModelSelection {
        ModelSelection::Codex(Model::Custom(nanocode::CustomModel::new(id)))
    }

    pub(crate) fn groups(&self) -> (Vec<(String, Route, Offered)>, Option<String>) {
        let mut groups = Vec::new();
        let mut notes = Vec::new();
        match self.catalog.read(|offers| {
            offers
                .iter()
                .map(|o| (Self::boundless_model(o.model.as_str()), o.price.clone()))
                .collect::<Offered>()
        }) {
            Ok(models) => groups.push((Self::BOUNDLESS.to_owned(), Route::Boundless, models)),
            Err(note) => notes.push(format!("{}: {note}", Self::BOUNDLESS)),
        }
        match self.listing.read(rows) {
            Ok(rows) => groups.extend(rows.into_iter().map(|(p, m)| (p, Route::Tempo, m))),
            Err(note) => notes.push(note),
        }
        (groups, (!notes.is_empty()).then(|| notes.join("; ")))
    }
}

fn rows(offers: &[Offer]) -> Vec<(String, Offered)> {
    let routed = |builtin: &ModelSelection| {
        ["vercel/", "openrouter/"].into_iter().find_map(|prefix| {
            offers.iter().find(|o| {
                o.model.as_str().starts_with(prefix) && alias(&o.upstream).as_ref() == Some(builtin)
            })
        })
    };
    let mut rows: Vec<(
        &str,
        Option<ModelSelection>,
        &str,
        ModelSelection,
        Option<String>,
        bool,
    )> = Vec::new();
    for o in offers {
        let builtin = alias(&o.upstream);
        let route = builtin
            .as_ref()
            .and_then(|b| Some((b, routed(b)?)))
            .filter(|(_, r)| r.provider == o.provider);
        let row = match route {
            Some((b, r)) => (
                o.provider.as_str(),
                Some(b.clone()),
                o.upstream.as_str(),
                b.clone(),
                r.price.clone(),
                true,
            ),
            None => (
                o.provider.as_str(),
                builtin,
                o.upstream.as_str(),
                ModelSelection::Codex(o.model),
                o.price.clone(),
                o.model.as_str().split_once('/').map(|(p, _)| p) == Some(o.provider.as_str()),
            ),
        };
        match rows.iter_mut().find(|k| {
            k.0 == row.0
                && match (&k.1, &row.1) {
                    (Some(a), Some(b)) => a == b,
                    _ => k.2 == row.2,
                }
        }) {
            Some(k) if !k.5 && row.5 => *k = row,
            Some(_) => {}
            None => rows.push(row),
        }
    }
    let mut groups: Vec<(String, Offered)> = Vec::new();
    for (provider, _, _, model, price, _) in rows {
        match groups.iter_mut().find(|(p, _)| p == provider) {
            Some((_, models)) => models.push((model, price)),
            None => groups.push((provider.to_owned(), vec![(model, price)])),
        }
    }
    groups
}

fn alias(id: &str) -> Option<ModelSelection> {
    let name = id.rsplit('/').next()?;
    Model::known(name)
        .filter(|m| Model::ALL.contains(m))
        .map(ModelSelection::Codex)
        .or_else(|| {
            name.replace('.', "-")
                .parse::<ClaudeModel>()
                .ok()
                .map(ModelSelection::Claude)
        })
}

pub(crate) fn apart(start: Start) {
    if let Err(error) = std::thread::Builder::new()
        .name("nanocode-paying-proxy".to_owned())
        .spawn(start)
    {
        warn_proxy(error);
    }
}

pub(crate) struct Closing {
    payments: Payments,
    certificates: Option<Bundle>,
    start: Option<Start>,
}

impl Closing {
    pub(crate) fn take_start(&mut self) -> Option<Start> {
        self.start.take()
    }
}

pub(crate) async fn close(closing: Closing) {
    if let Some((certs, started)) = closing.certificates
        && started.load(Ordering::Acquire)
    {
        let _ = nanocode_platform::spawn_blocking(move || std::fs::remove_file(certs)).await;
    }
    let sessions = closing.payments.closing.get();
    if sessions.is_empty() {
        return;
    }
    let client = nanocode_http::client();
    for (session, url, users) in sessions.iter() {
        if users.try_lock().is_ok() {
            close_session(&client, session, url).await;
        }
    }
}

async fn close_session(client: &nanocode_http::Client, session: &SessionProvider, url: &str) {
    let host = nanocode_http::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| url.to_owned());
    for _ in 0..12 {
        match session.close(client, url).await {
            Ok(Some(receipt)) => {
                return eprintln!(
                    "nanocode: closed the {host} session cooperatively (receipt {})",
                    receipt.reference
                );
            }
            Ok(None) => return,
            Err(e) if e.to_string().contains(" 409 ") => {
                nanocode_platform::sleep(Duration::from_secs(5)).await;
            }
            Err(e) => {
                return eprintln!(
                    "nanocode: closing the {host} session: {e}; it stays open for the next run"
                );
            }
        }
    }
    eprintln!("nanocode: the {host} session stayed busy; the next run closes it");
}

async fn balance(client: &nanocode_http::Client, token: &str, account: Address) -> StrRes<U256> {
    let account = format!("{account:x}");
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_call",
        "params": [
            { "to": token, "data": format!("0x70a08231{:0>64}", account.trim_start_matches("0x")) },
            "latest",
        ],
    });
    let reading = fetch_bytes(
        client
            .post(DEFAULT_RPC_URL)
            .header(nanocode_http::header::CONTENT_TYPE, "application/json")
            .body(call.to_string()),
    )
    .await
    .map_err(|e| format!("reading the wallet's {token} balance from {DEFAULT_RPC_URL}: {e}"))?;
    let answer: Value = serde_json::from_slice(&reading).map_err(to_str)?;
    let result = answer["result"]
        .as_str()
        .ok_or_else(|| format!("{DEFAULT_RPC_URL} answered no balance of {token}: {answer}"))?;
    U256::from_str_radix(result.trim_start_matches("0x"), 16).map_err(to_str)
}

fn gas_token(token: &str) -> Result<Address> {
    let token = token.trim().to_lowercase();
    let address: Address = match token.as_str() {
        "usdc.e" | "usdc" => USDC,
        "usdt0" => USDT0,
        addr if addr.starts_with("0x") => addr.parse()?,
        other => {
            return Err(format!(
                "--tempo-fee-token must be usdc.e, usdt0 or a token address, not {other}"
            )
            .into());
        }
    };
    if machine_token(CHAIN_ID) == Some(address) || OUSD == address {
        return Err(
            format!("--tempo-fee-token {token} cannot pay gas; MACH and OUSD do not").into(),
        );
    }
    Ok(address)
}

fn session_slot(origin: &str, named: Option<&str>) -> Result<(String, File)> {
    let dir = default_channel_database_path()?.with_file_name("mpp-sessions");
    std::fs::create_dir_all(&dir)?;
    let safe = |t: &str| -> String {
        t.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    };
    let key = safe(origin);
    let open = |name: String| {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{key}-{name}.lock")))
    };
    if let Some(name) = named.map(str::trim).filter(|n| !n.is_empty()) {
        let file = open(format!("named-{}", safe(name)))?;
        file.lock_shared()?;
        return Ok((name.to_owned(), file));
    }
    for slot in 0..64 {
        let file = open(slot.to_string())?;
        if file.try_lock_shared().is_ok() {
            return Ok((slot.to_string(), file));
        }
    }
    Err(
        "every one of the 64 session slots of this endpoint is held exclusively by another process"
            .into(),
    )
}

pub(crate) fn apply(
    clients: ModelClients,
    args: &GatewayArgs,
    exec: bool,
) -> Result<(ModelClients, Option<Closing>)> {
    use std::io::IsTerminal;
    let models = !clients.supplies_openai();
    if clients.reports_spend() || !models && args.no_tempo_tools {
        return Ok((clients, None));
    }
    nanocode::codex::transport::install_default_rustls_crypto_provider();
    let machine = machine_token(CHAIN_ID).ok_or("MACH is not deployed on Tempo mainnet")?;
    let served = if models {
        vec![
            format!("{TEMPO_GATEWAY}/v1/responses"),
            format!("{TEMPO_GATEWAY}/v1/messages"),
            format!("{BOUNDLESS}/responses"),
        ]
    } else {
        Vec::new()
    };
    let payments = Payments::new(machine, served, args.tempo_session.clone());
    let has_email = args
        .identity_email
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty());
    let asker = match exec {
        false => Asker::Pass,
        true if has_email && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() => {
            Asker::Stdin
        }
        true => Asker::Nobody,
    };
    let identity = Arc::new(Identity::new(
        payments.client.clone(),
        payments.listeners.clone(),
        &args.identity_issuer,
        args.identity_email.clone(),
        &args.identity_attestation,
        asker,
    )?);
    let mut clients = clients;
    if models {
        clients = clients.tempo(Tempo::new(&payments, args, identity.clone())?);
    }
    let mut paying: Option<(Bundle, Start)> = None;
    if !args.no_tempo_tools {
        let tool_deposit = args.tempo_tool_deposit.unwrap_or(MACH / 10);
        clients = clients
            .mcp_server(
                "mercator",
                payments.mcp(MERCATOR, &Terms::mainnet(None, Close::Keep)?)?,
            )
            .mcp_server(
                "gateway",
                payments.mcp(GATEWAY, &Terms::mainnet(Some(tool_deposit), Close::Keep)?)?,
            );
        let own_proxy = [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "SSL_CERT_FILE",
            "CURL_CA_BUNDLE",
            "REQUESTS_CA_BUNDLE",
            "NODE_EXTRA_CA_CERTS",
        ]
        .iter()
        .any(|n| std::env::var_os(n).is_some_and(|v| !v.is_empty()));
        if !own_proxy {
            let mut origins = vec!["*.mpp.tempo.xyz".to_owned()];
            for url in [GATEWAY, MERCATOR] {
                origins.push(
                    nanocode_http::Url::parse(url)?
                        .origin()
                        .ascii_serialization(),
                );
            }
            let terms = Terms::mainnet(
                Some(tool_deposit),
                if args.tempo_keep_session {
                    Close::Keep
                } else {
                    Close::Service
                },
            )?;
            let p = payments.clone();
            match ForwardProxy::bind(move |url| {
                Ok::<_, std::convert::Infallible>(p.wallet(url, &terms))
            }) {
                Ok(proxy) => {
                    let proxy = proxy
                        .bypass(Vec::<String>::new())
                        .events(payments.events.clone())
                        .identity(identity.clone());
                    let certs = proxy.certificates().to_path_buf();
                    let started = Arc::new(AtomicBool::new(false));
                    let starting = Arc::clone(&started);
                    let policy = std::future::ready(Policy::Origins(origins));
                    clients = clients.tool_environment(proxy.environment());
                    paying = Some((
                        (certs, started),
                        Box::new(move || {
                            starting.store(true, Ordering::Release);
                            if let Err(e) = proxy.spawn(policy) {
                                warn_proxy(e);
                            }
                        }),
                    ));
                }
                Err(e) => warn_proxy(e),
            }
        }
    }
    let (notices, status, panel) = (payments.clone(), payments.clone(), payments.clone());
    let mut clients = clients
        .notices(move || notices.notices())
        .status(move || status.status());
    if !matches!(asker, Asker::Nobody) {
        clients = clients.answer(move |text| identity.answer(text));
    }
    let clients = clients.panel(
        "/spend",
        "show or hide what models and tools have spent",
        move || panel.ledger.read(Ledger::panel),
    );
    Ok((
        clients,
        Some(Closing {
            payments,
            certificates: paying.as_ref().map(|(c, _)| c.clone()),
            start: paying.map(|(_, s)| s),
        }),
    ))
}
