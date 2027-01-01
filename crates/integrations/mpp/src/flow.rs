use std::{
    collections::HashSet,
    fmt::{self, Display},
    future::Future,
};

use nanocode_http::{
    Method, Request, Response, StatusCode, Url,
    header::{AUTHORIZATION, HOST, HeaderMap, HeaderName, HeaderValue, WWW_AUTHENTICATE},
};

use super::{
    error::Fault,
    events::{Events, PaymentResponse},
    protocol::{
        self, ACCEPT_PAYMENT_HEADER, Challenge, Credential, INTENT_CHARGE, INTENT_SESSION,
        METHOD_NAME, PAYMENT_RECEIPT_HEADER, Receipt,
    },
    provider::{PaymentContext, PaymentProvider, PendingPayment},
    sim::{Mutation, mutated},
};

pub const DEFAULT_MAX_PAYMENT_RETRIES: usize = 3;

#[derive(Debug, Clone)]
pub enum Policy {
    Always,
    Origins(Vec<String>),
}

impl Policy {
    pub(crate) fn allows(&self, url: &Url) -> bool {
        match self {
            Self::Always => true,
            Self::Origins(ps) => ps.iter().any(|p| match p.strip_prefix("*.") {
                Some(s) => url.host_str().is_some_and(|h| {
                    let (h, s) = (h.to_ascii_lowercase(), s.to_ascii_lowercase());
                    h == s || h.ends_with(&format!(".{s}"))
                }),
                None => Url::parse(p).is_ok_and(|p| url.origin() == p.origin()),
            }),
        }
    }
}

#[derive(Debug)]
pub enum HttpFault {
    MissingChallenge,
    NoSupportedChallenge(String),
    InvalidCredential(String),
    CloneFailed,
    CrossOriginRedirect,
    RedirectedRequest(String),
    CrossRealmProof,
    UnsafeCredentialHeader,
    Payment(Fault),
    Request(String),
}

impl Display for HttpFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingChallenge => f.write_str("402 response missing WWW-Authenticate header"),
            Self::NoSupportedChallenge(m) => f.write_str(m),
            Self::InvalidCredential(m) => write!(f, "invalid credential: {m}"),
            Self::CloneFailed => f.write_str("request could not be cloned for retry"),
            Self::CrossOriginRedirect => {
                f.write_str("Refusing to send payment credential across redirect")
            }
            Self::RedirectedRequest(m) => {
                write!(f, "Cannot automatically pay a redirected {m} request")
            }
            Self::CrossRealmProof => {
                f.write_str("Refusing to sign Tempo proof for a different HTTP realm")
            }
            Self::UnsafeCredentialHeader => f.write_str(
                "Payment-Authorization requires a redirect-safe client; refusing to create a credential",
            ),
            Self::Payment(e) => write!(f, "payment failed: {e}"),
            Self::Request(e) => write!(f, "HTTP request failed: {e}"),
        }
    }
}

impl From<Fault> for HttpFault {
    fn from(e: Fault) -> Self {
        Self::Payment(e)
    }
}

#[derive(Debug)]
pub enum FlowError<E> {
    Payment(HttpFault),
    Send(E),
}

impl<E> From<HttpFault> for FlowError<E> {
    fn from(e: HttpFault) -> Self {
        Self::Payment(e)
    }
}

pub trait Exchange: Send {
    type Error: Display + Send;

    fn check_challenge(&self, challenge: &Challenge) -> Result<(), HttpFault> {
        (challenge.credential_header() == "Authorization")
            .then_some(())
            .ok_or(HttpFault::UnsafeCredentialHeader)
    }

    fn http_client(&self) -> Option<nanocode_http::Client>;

    fn send(
        &mut self,
        request: Request,
    ) -> impl Future<Output = Result<Response, Self::Error>> + Send;
}

impl Exchange for nanocode_http::Client {
    type Error = HttpFault;

    fn http_client(&self) -> Option<nanocode_http::Client> {
        Some(self.clone())
    }

    async fn send(&mut self, request: Request) -> Result<Response, HttpFault> {
        self.execute(request)
            .await
            .map(nanocode_http::decode_flate_response)
            .map_err(|e| HttpFault::Request(e.without_url().to_string()))
    }
}

pub(crate) enum Selection {
    Chosen(Challenge),
    Expired(Challenge),
    None(String),
}

pub(crate) fn select<'c>(
    challenges: &'c [Challenge],
    ranking: Option<&str>,
    supports: impl Fn(&Challenge) -> bool,
    choose: impl for<'a> Fn(&[&'a Challenge]) -> Option<&'a Challenge>,
) -> Selection {
    let prefs = ranking.and_then(protocol::preferences);
    let rank = |c: Vec<&'c Challenge>| match prefs.as_deref() {
        Some(p) => protocol::rank(&c, p),
        None => c,
    };
    let sup: Vec<&Challenge> = challenges.iter().filter(|c| supports(c)).collect();
    let pay = rank(sup.iter().copied().filter(|c| !c.is_expired()).collect());
    let none = || {
        let list: Vec<_> = challenges
            .iter()
            .map(|c| format!("{}.{}", c.method, c.intent))
            .collect();
        Selection::None(format!(
            "No method found for challenges: {}",
            list.join(", ")
        ))
    };
    if !pay.is_empty() {
        choose(&pay).map_or_else(none, |c| Selection::Chosen(c.clone()))
    } else {
        choose(&rank(sup)).map_or_else(none, |c| Selection::Expired(c.clone()))
    }
}

pub(crate) fn cross_realm_proof(c: &Challenge, url: &Url, hdrs: &HeaderMap) -> bool {
    let req = hdrs
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Url::parse(&format!("http://{v}")).ok())
        .and_then(|h| h.host_str().map(str::to_owned))
        .or_else(|| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    c.method == METHOD_NAME
        && c.intent == INTENT_CHARGE
        && super::charge::requested_amount(c) == Some(0)
        && !c.realm.eq_ignore_ascii_case(&req)
}

fn cred_hdr(c: &Challenge) -> HeaderName {
    HeaderName::from_bytes(c.credential_header().as_bytes()).unwrap_or(AUTHORIZATION)
}

fn auth_val(c: &Credential) -> Result<HeaderValue, HttpFault> {
    let h = c
        .authorization()
        .map_err(|e| HttpFault::InvalidCredential(e.to_string()))?;
    HeaderValue::from_str(&h).map_err(|e| HttpFault::InvalidCredential(e.to_string()))
}

fn paid_receipt(resp: &Response, ch: &Challenge, cr: &Credential) -> Option<Receipt> {
    let r = resp
        .headers()
        .get(PAYMENT_RECEIPT_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Receipt::parse(v).ok())?;
    if ch.intent != INTENT_SESSION {
        return Some(r);
    }
    (r.is_success()
        && r.method == ch.method
        && r.extension("challengeId") == Some(ch.id.as_str())
        && cr
            .payload_str("channelId")
            .is_some_and(|id| r.reference.eq_ignore_ascii_case(id)))
    .then_some(r)
}

fn origin_mismatch() -> HttpFault {
    HttpFault::Payment(Fault::config("session response origin mismatch"))
}

async fn send<X: Exchange>(ex: &mut X, req: Request) -> Result<Response, FlowError<X::Error>> {
    ex.send(req).await.map_err(FlowError::Send)
}

pub async fn send_with_exchange<P: PaymentProvider, X: Exchange>(
    exchange: &mut X,
    request: Request,
    provider: &P,
    policy: &Policy,
    events: &Events,
    max_payment_retries: usize,
) -> Result<Response, FlowError<X::Error>> {
    Flow {
        provider,
        policy,
        events,
        max_retries: max_payment_retries,
    }
    .run(exchange, request)
    .await
}

struct Flow<'a, P> {
    provider: &'a P,
    policy: &'a Policy,
    events: &'a Events,
    max_retries: usize,
}

impl<P: PaymentProvider> Flow<'_, P> {
    fn sup(&self, c: &Challenge) -> bool {
        self.provider.supports(&c.method, &c.intent)
    }

    fn check<X: Exchange>(
        &self,
        ex: &X,
        ch: &Challenge,
        rank: Option<&str>,
    ) -> Result<(), HttpFault> {
        ex.check_challenge(ch)?;
        match select(
            std::slice::from_ref(ch),
            rank,
            |c| self.sup(c),
            |cs| cs.first().copied(),
        ) {
            Selection::Chosen(_) => Ok(()),
            Selection::Expired(c) => Err(Fault::Expired(c.expires).into()),
            Selection::None(m) => Err(HttpFault::NoSupportedChallenge(m)),
        }
    }

    fn responded(&self, ctx: &PaymentContext, ch: Challenge, receipt: Option<Receipt>) {
        let amount = if ch.intent == INTENT_SESSION {
            receipt
                .as_ref()
                .and_then(|r| self.provider.record_receipt(ctx, &ch, r))
        } else {
            ch.amount()
        };
        let funding_currency = self.provider.funding_currency(&ch);
        self.events.payment_response(&PaymentResponse {
            challenge: ch,
            url: ctx.url.clone(),
            receipt,
            amount,
            funding_currency,
        });
    }

    async fn select_and_pay<X: Exchange>(
        &self,
        ex: &mut X,
        challenges: &[Challenge],
        rank: Option<&str>,
        ctx: &PaymentContext,
        paid: &mut HashSet<String>,
    ) -> Result<Option<(Challenge, Credential)>, HttpFault> {
        let mut rem = challenges.to_vec();
        let mut fail: Option<Fault> = None;
        loop {
            let ch = match select(
                &rem,
                rank,
                |c| ex.check_challenge(c).is_ok() && self.sup(c),
                |cs| self.provider.select_challenge(cs),
            ) {
                Selection::Chosen(c) => c,
                Selection::Expired(c) => {
                    return Err(fail.unwrap_or(Fault::Expired(c.expires)).into());
                }
                Selection::None(msg) => {
                    if let Some(e) = fail {
                        return Err(e.into());
                    }
                    if !paid.is_empty() {
                        return Ok(None);
                    }
                    let avail: Vec<_> = self
                        .provider
                        .accept_payment_header()
                        .as_deref()
                        .and_then(protocol::preferences)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|e| format!("{}.{}", e.method, e.intent))
                        .collect();
                    return Err(HttpFault::NoSupportedChallenge(format!(
                        "{msg}. Available: {}",
                        avail.join(", ")
                    )));
                }
            };
            self.check(ex, &ch, rank)?;
            if cross_realm_proof(&ch, &ctx.url, &ctx.headers) {
                return Err(HttpFault::CrossRealmProof);
            }
            if paid.contains(&ch.id) {
                return Ok(None);
            }
            match self.provider.pay_with_context(&ch, ctx.clone()).await {
                Ok(cr) => {
                    paid.insert(ch.id.clone());
                    return Ok(Some((ch, cr)));
                }
                Err(e)
                    if matches!(
                        e,
                        Fault::OutcomeUnknown { .. } | Fault::SessionOutcomeUnknown { .. }
                    ) || mutated(Mutation::SkipOfferFallback) =>
                {
                    return Err(e.into());
                }
                Err(e) => {
                    fail.get_or_insert(e);
                    rem.retain(|c| {
                        (&c.id, &c.method, &c.intent, &c.request)
                            != (&ch.id, &ch.method, &ch.intent, &ch.request)
                    });
                }
            }
        }
    }

    async fn run<X: Exchange>(
        &self,
        ex: &mut X,
        mut req: Request,
    ) -> Result<Response, FlowError<X::Error>> {
        let caller = req
            .headers()
            .get(ACCEPT_PAYMENT_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let allowed = if req.headers().contains_key(ACCEPT_PAYMENT_HEADER) {
            caller
                .as_deref()
                .is_some_and(|v| protocol::preferences(v).is_some_and(|e| !e.is_empty()))
        } else {
            self.policy.allows(req.url())
        };
        let prov = self.provider.accept_payment_header();
        let mut injected = false;
        if caller.is_none()
            && self.policy.allows(req.url())
            && let Some(v) = prov.as_deref().and_then(|h| HeaderValue::from_str(h).ok())
        {
            req.headers_mut().append(ACCEPT_PAYMENT_HEADER, v);
            injected = true;
        }
        let rank_owned = caller.or(prov);
        let rank = rank_owned.as_deref();
        let retry = req.try_clone();
        let ctx = retry.as_ref().map(|r| {
            let mut headers = r.headers().clone();
            if injected {
                headers.remove(ACCEPT_PAYMENT_HEADER);
            }
            PaymentContext {
                http_client: ex.http_client(),
                url: r.url().clone(),
                headers,
            }
        });
        let prepaid = match &ctx {
            Some(c) if allowed => {
                self.provider
                    .prepaid_credential(c.clone())
                    .await
                    .filter(|(ch, cr)| {
                        let ok = self.check(ex, ch, rank).is_ok();
                        if !ok {
                            self.provider.abandon_payment(ch, cr);
                        }
                        ok
                    })
            }
            _ => None,
        };
        let mut resp = match (prepaid, &ctx) {
            (Some((ch, cr)), Some(c)) => {
                let (done, r) = self
                    .send_prepaid(ex, req, retry.as_ref(), c, ch, cr)
                    .await?;
                if done {
                    return Ok(r);
                }
                r
            }
            _ => send(ex, req).await?,
        };
        if resp.status() != StatusCode::PAYMENT_REQUIRED || !allowed {
            return Ok(resp);
        }
        let (Some(retry), Some(ctx)) = (retry, ctx) else {
            return Err(HttpFault::CloneFailed.into());
        };
        let (mut paid, mut stale, mut attempt) = (HashSet::new(), false, 0);
        while attempt < self.max_retries {
            if resp.status() != StatusCode::PAYMENT_REQUIRED {
                return Ok(resp);
            }
            if ctx.url.origin() != resp.url().origin() {
                return Err(HttpFault::CrossOriginRedirect.into());
            }
            let m = retry.method();
            if !matches!(*m, Method::GET | Method::HEAD)
                && ctx.url.as_str().split('#').next() != resp.url().as_str().split('#').next()
            {
                return if attempt > 0 {
                    Ok(resp)
                } else {
                    Err(HttpFault::RedirectedRequest(m.to_string()).into())
                };
            }
            let vals: Vec<_> = resp
                .headers()
                .get_all(WWW_AUTHENTICATE)
                .iter()
                .map(HeaderValue::as_bytes)
                .collect();
            if vals.is_empty() {
                return if !paid.is_empty() {
                    Ok(resp)
                } else {
                    Err(HttpFault::MissingChallenge.into())
                };
            }
            let chs = protocol::challenges(vals);
            if !chs
                .iter()
                .any(|c| ex.check_challenge(c).is_ok() && self.sup(c))
            {
                chs.iter()
                    .filter(|c| self.sup(c))
                    .try_for_each(|c| ex.check_challenge(c))?;
            }
            let Some((ch, cr)) = self.select_and_pay(ex, &chs, rank, &ctx, &mut paid).await? else {
                return Ok(resp);
            };
            attempt += 1;
            let pending = PendingPayment::new(self.provider.clone(), ch.clone(), cr.clone());
            let built = auth_val(&cr).and_then(|h| {
                retry
                    .try_clone()
                    .map(|p| (h, p))
                    .ok_or(HttpFault::CloneFailed)
            });
            let (hdr, mut paid_req) = match built {
                Ok(v) => v,
                Err(e) => {
                    pending.rollback().await.map_err(HttpFault::from)?;
                    return Err(e.into());
                }
            };
            *paid_req.url_mut() = resp.url().clone();
            paid_req.headers_mut().insert(cred_hdr(&ch), hdr);
            resp = send(ex, paid_req).await?;
            let sess = ch.intent == INTENT_SESSION;
            if sess && resp.url().origin() != ctx.url.origin() {
                drop(pending);
                return Err(origin_mismatch().into());
            }
            let st = resp.status();
            let rcpt = paid_receipt(&resp, &ch, &cr);
            if st.is_success() {
                let valid = !sess || rcpt.is_some();
                self.responded(&ctx, ch, rcpt);
                if valid {
                    pending.commit().await.map_err(HttpFault::from)?;
                } else {
                    drop(pending);
                }
                return Ok(resp);
            }
            if st == StatusCode::GONE && sess {
                pending.invalidate().await.map_err(HttpFault::from)?;
                if stale {
                    return Ok(resp);
                }
                stale = true;
                paid.clear();
                resp = send(ex, retry.try_clone().ok_or(HttpFault::CloneFailed)?).await?;
                continue;
            }
            let has_rcpt = resp.headers().contains_key(PAYMENT_RECEIPT_HEADER);
            let settled = rcpt.is_some() || (!sess && mutated(Mutation::InvalidReceiptCommits));
            if has_rcpt && settled {
                pending.commit().await.map_err(HttpFault::from)?;
            } else if has_rcpt || st.is_server_error() {
                drop(pending);
            } else {
                pending.rollback().await.map_err(HttpFault::from)?;
            }
            if st.is_server_error()
                || cr.is_hash()
                || st != StatusCode::PAYMENT_REQUIRED
                || attempt == self.max_retries
            {
                return Ok(resp);
            }
        }
        Ok(resp)
    }

    async fn send_prepaid<X: Exchange>(
        &self,
        ex: &mut X,
        mut req: Request,
        retry: Option<&Request>,
        ctx: &PaymentContext,
        ch: Challenge,
        cr: Credential,
    ) -> Result<(bool, Response), FlowError<X::Error>> {
        let Ok(hdr) = auth_val(&cr) else {
            return Ok((false, send(ex, req).await?));
        };
        req.headers_mut().insert(cred_hdr(&ch), hdr);
        let resp = send(ex, req).await?;
        if ch.intent == INTENT_SESSION && resp.url().origin() != ctx.url.origin() {
            return Err(origin_mismatch().into());
        }
        let st = resp.status();
        if matches!(st, StatusCode::PAYMENT_REQUIRED | StatusCode::GONE) {
            if st == StatusCode::GONE {
                self.provider
                    .invalidate_payment(&ch, &cr)
                    .await
                    .map_err(HttpFault::from)?;
            }
            let retry = retry
                .and_then(Request::try_clone)
                .ok_or(HttpFault::CloneFailed)?;
            return Ok((false, send(ex, retry).await?));
        }
        if st.is_success() {
            let rcpt = paid_receipt(&resp, &ch, &cr);
            self.responded(ctx, ch, rcpt);
        }
        Ok((true, resp))
    }
}
