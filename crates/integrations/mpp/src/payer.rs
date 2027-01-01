use std::{collections::HashMap, hash::Hash, sync::Arc};

use nanocode_sync::Atom;
use nanocode_tempo::Address;

use super::{
    charge::{self, AutoswapConfig},
    error::Fault,
    events::Events,
    flow::{self, Selection},
    keys::{Accounts, AuthorizationReservation, KeySigner},
    protocol::{
        self, ACCEPT_PAYMENT_HEADER, Challenge, Credential, INTENT_CHARGE, INTENT_SESSION,
        METHOD_NAME, Receipt,
    },
    provider::{Boxed, ManagementTransport, PaymentContext, PaymentEventFuture, PaymentProvider},
    rpc::Rpc,
    session::{SessionProvider, channel::resolve_chain_id},
    store::ChannelStore,
};

type SessionKey = (u64, Option<String>);

#[derive(Clone, Copy)]
enum Lifecycle {
    Commit,
    Rollback,
    Invalidate,
}

#[derive(Clone)]
struct AccountsSession {
    store: ChannelStore,
    providers: Arc<Atom<HashMap<SessionKey, SessionProvider>>>,
}

#[derive(Clone, Default)]
struct SessionSettings {
    default_deposit: Option<u128>,
    max_deposit: Option<u128>,
    top_up_amount: Option<u128>,
    fee_token: Option<Address>,
    prepaid_requests: Option<u32>,
    events: Option<Events>,
}

#[derive(Clone)]
pub struct Payer {
    accounts: Accounts,
    voucher: Option<KeySigner>,
    autoswap: Option<AutoswapConfig>,
    preferred_currency: Option<Address>,
    expected_chain_id: Option<u64>,
    pending_authorizations: Arc<Atom<HashMap<String, AuthorizationReservation>>>,
    funding: Arc<Atom<HashMap<String, Address>>>,
    session: Option<AccountsSession>,
    settings: SessionSettings,
    rpcs: Arc<Atom<HashMap<String, Rpc>>>,
}

fn http_origin(url: &str) -> Option<String> {
    nanocode_http::Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.origin().ascii_serialization())
}

fn cached<K: Eq + Hash + Clone, V: Clone, E>(
    atom: &Atom<HashMap<K, V>>,
    key: K,
    build: impl FnOnce() -> Result<V, E>,
) -> Result<V, E> {
    if let Some(v) = atom.read(|m| m.get(&key).cloned()) {
        return Ok(v);
    }
    let v = build()?;
    Ok(atom.update(|m| m.entry(key.clone()).or_insert_with(|| v.clone()).clone()))
}

impl Payer {
    pub fn from_default_store() -> Result<Self, Fault> {
        let accounts = Accounts::from_default_store()
            .map_err(|e| Fault::Config(format!("failed to read the Tempo ID sign-in: {e}")))?;
        Ok(Self::new(accounts, None))
    }

    pub fn from_wallet(wallet: &super::wallet::Wallet) -> Result<Self, Fault> {
        Ok(Self::new(
            Accounts::from_access_key(wallet.signer()?),
            Some(wallet.voucher()),
        ))
    }

    fn new(accounts: Accounts, voucher: Option<KeySigner>) -> Self {
        Self {
            accounts,
            voucher,
            autoswap: None,
            preferred_currency: None,
            expected_chain_id: None,
            pending_authorizations: Arc::default(),
            funding: Arc::default(),
            session: None,
            settings: SessionSettings::default(),
            rpcs: Arc::default(),
        }
    }

    pub const fn with_expected_chain_id(mut self, chain_id: u64) -> Self {
        self.expected_chain_id = Some(chain_id);
        self
    }

    pub const fn with_preferred_currency(mut self, currency: Address) -> Self {
        self.preferred_currency = Some(currency);
        self
    }

    pub const fn with_autoswap(mut self, config: AutoswapConfig) -> Self {
        self.autoswap = Some(config);
        self
    }

    pub fn with_session_store(mut self, store: impl Into<ChannelStore>) -> Self {
        self.session = Some(AccountsSession {
            store: store.into(),
            providers: Arc::default(),
        });
        self
    }

    pub const fn with_session_default_deposit(mut self, amount: u128) -> Self {
        self.settings.default_deposit = Some(amount);
        self
    }

    pub const fn with_session_max_deposit(mut self, amount: u128) -> Self {
        self.settings.max_deposit = Some(amount);
        self
    }

    pub const fn with_session_top_up_amount(mut self, amount: u128) -> Self {
        self.settings.top_up_amount = Some(amount);
        self
    }

    pub const fn with_session_prepaid_requests(mut self, requests: u32) -> Self {
        self.settings.prepaid_requests = Some(requests);
        self
    }

    pub fn with_session_events(mut self, events: Events) -> Self {
        self.settings.events = Some(events);
        self
    }

    pub const fn with_session_fee_token(mut self, token: Address) -> Self {
        self.settings.fee_token = Some(token);
        self
    }

    pub fn session_for(&self, url: &str) -> Result<SessionProvider, Fault> {
        self.session_provider(Some(url))
    }

    pub fn select_for_currency<'a>(
        challenges: &[&'a Challenge],
        preferred: Option<Address>,
    ) -> Option<&'a Challenge> {
        let first = challenges.first().copied()?;
        let Some(cur) = preferred else {
            return Some(first);
        };
        challenges
            .iter()
            .copied()
            .find(|c| c.method == METHOD_NAME && charge::funded_by(c, cur))
            .or(Some(first))
    }

    pub async fn preconnect(
        &self,
        client: &nanocode_http::Client,
        url: &str,
        body: String,
    ) -> Result<(), Fault> {
        self.preconnect_boxed(client, url, body).await
    }

    fn check_chain(&self, c: &Challenge) -> Result<(), Fault> {
        if let Some(expected) = self.expected_chain_id {
            let got = resolve_chain_id(c);
            if got != expected {
                return Err(Fault::ChainIdMismatch { expected, got });
            }
        }
        Ok(())
    }

    fn session_holding(&self, c: &Challenge, cr: &Credential) -> Result<SessionProvider, Fault> {
        if let (Some(sess), Some(cid)) = (self.session.as_ref(), self.expected_chain_id)
            && let Some(p) = sess.providers.read(|ps| {
                ps.iter()
                    .filter(|((ch, _), _)| *ch == cid)
                    .filter_map(|((_, o), p)| {
                        p.payment_hold(c, cr).map(|h| (h, o.clone(), p.clone()))
                    })
                    .min_by(|(a, ao, _), (b, bo, _)| a.cmp(b).then_with(|| ao.cmp(bo)))
                    .map(|(_, _, p)| p)
            })
        {
            return Ok(p);
        }
        self.session_provider(None)
    }

    fn session_provider(&self, url: Option<&str>) -> Result<SessionProvider, Fault> {
        let sess = self
            .session
            .as_ref()
            .ok_or_else(|| Fault::Unsupported("tempo.session is not configured".to_owned()))?;
        let origin = url.and_then(http_origin);
        let cid = self.expected_chain_id.ok_or_else(|| {
            Fault::config("the Tempo ID session provider requires an expected chain ID")
        })?;
        cached(&sess.providers, (cid, origin.clone()), || {
            let key = self
                .accounts
                .clone()
                .with_chain_id(cid)
                .active_access_key()
                .map_err(|e| {
                    Fault::Config(format!("failed to select a Tempo ID session key: {e}"))
                })?;
            let mode = key.mode();
            let rpc = charge::settlement_rpc_url(cid)?;
            let mut p = SessionProvider::new(key, rpc.as_str())?
                .with_signing_mode(mode)
                .with_voucher_key(self.voucher.clone())
                .with_channel_store(sess.store.clone());
            let s = &self.settings;
            if let Some(c) = &self.autoswap {
                p = p.with_autoswap(c.clone());
            }
            if let Some(v) = s.default_deposit {
                p = p.with_default_deposit(v);
            }
            if let Some(v) = s.max_deposit {
                p = p.with_max_deposit(v);
            }
            if let Some(v) = s.top_up_amount {
                p = p.with_top_up_amount(v);
            }
            if let Some(v) = s.fee_token {
                p = p.with_fee_token(v);
            }
            if let Some(v) = s.prepaid_requests {
                p = p.with_prepaid_requests(v);
            }
            if let Some(v) = &s.events {
                p = p.with_events(v.clone());
            }
            if let Some(o) = &origin {
                p.bind_origin(o)?;
            }
            Ok(p)
        })
    }

    async fn probe(
        &self,
        client: &nanocode_http::Client,
        url: &str,
        body: String,
        hint: Option<(&str, &SessionProvider)>,
    ) -> Result<Vec<Challenge>, Fault> {
        let post = |c: &nanocode_http::Client| {
            c.post(url)
                .header(nanocode_http::header::CONTENT_TYPE, "application/json")
                .body(body)
        };
        let resp = match hint {
            Some((id, sess)) => {
                sess.send_hint(
                    |c| {
                        post(c)
                            .header("payment-session", id)
                            .header(ACCEPT_PAYMENT_HEADER, "tempo/session")
                    },
                    "preconnect probe failed",
                )
                .await?
            }
            None => post(client)
                .send()
                .await
                .map(nanocode_http::decode_flate_response)
                .map_err(|e| Fault::Http(format!("preconnect probe failed: {e}")))?,
        };
        Ok(protocol::response_challenges(resp.headers())
            .into_iter()
            .filter(|c| self.supports(&c.method, &c.intent))
            .collect())
    }

    async fn pay_charge(&self, ch: &Challenge) -> Result<Credential, Fault> {
        let req = charge::prepare_charge_request(ch, self.expected_chain_id, None)?;
        let rpc_url = charge::settlement_rpc_url(req.chain_id())?;
        let rpc = cached(&self.rpcs, rpc_url.to_string(), || {
            Ok::<_, Fault>(Rpc::new(None, rpc_url))
        })?;
        let (funding, id) = (self.funding.clone(), ch.id.clone());
        let charged = charge::pay(
            &self.accounts,
            &rpc,
            ch,
            self.expected_chain_id,
            None,
            self.autoswap.as_ref(),
            move |cur| {
                funding.update(|f| f.insert(id.clone(), cur));
            },
        )
        .await?;
        if let Some(res) = charged.reservation {
            let ok = self.pending_authorizations.update(|p| match p.get(&ch.id) {
                None => {
                    p.insert(ch.id.clone(), res);
                    true
                }
                Some(ex) => *ex == res,
            });
            if !ok {
                self.accounts.release_authorization(res);
                return Err(Fault::Config(format!(
                    "challenge {} already has a different Tempo authorization in flight",
                    ch.id
                )));
            }
        }
        Ok(charged.credential)
    }

    #[inline(never)]
    fn pay<'a>(
        &'a self,
        ch: &'a Challenge,
        ctx: PaymentContext,
        mgmt: Option<&'a dyn ManagementTransport>,
    ) -> Boxed<'a, Result<Credential, Fault>> {
        Box::pin(async move {
            if ch.intent == INTENT_SESSION {
                self.check_chain(ch)?;
                let p = self.session_provider(Some(ctx.url.as_str()))?;
                return match mgmt {
                    Some(m) => p.pay_with_management(ch, ctx, m).await,
                    None => p.pay_with_context(ch, ctx).await,
                };
            }
            self.pay_charge(ch).await
        })
    }

    #[inline(never)]
    fn finish<'a>(
        &'a self,
        ch: &'a Challenge,
        cr: &'a Credential,
        op: Lifecycle,
    ) -> Boxed<'a, Result<(), Fault>> {
        Box::pin(async move {
            if ch.intent == INTENT_SESSION {
                let p = self.session_holding(ch, cr)?;
                return match op {
                    Lifecycle::Commit => p.commit_payment(ch, cr).await,
                    Lifecycle::Rollback => p.rollback_payment(ch, cr).await,
                    Lifecycle::Invalidate => p.invalidate_payment(ch, cr).await,
                };
            }
            self.funding.update(|f| f.remove(&ch.id));
            if cr.challenge.id != ch.id {
                return Err(Fault::config(
                    "payment lifecycle credential does not match its challenge",
                ));
            }
            if let Some(res) = self.pending_authorizations.update(|p| p.remove(&ch.id))
                && !matches!(op, Lifecycle::Commit)
            {
                self.accounts.release_authorization(res);
            }
            Ok(())
        })
    }

    #[inline(never)]
    fn prepaid_boxed<'a>(
        &'a self,
        ctx: PaymentContext,
    ) -> Boxed<'a, Option<(Challenge, Credential)>> {
        Box::pin(async move {
            self.session.as_ref()?;
            let p = self.session_provider(Some(ctx.url.as_str())).ok()?;
            let (ch, cr) = p.prepaid_credential(ctx).await?;
            if self.check_chain(&ch).is_err() {
                p.abandon_payment(&ch, &cr);
                return None;
            }
            Some((ch, cr))
        })
    }

    #[inline(never)]
    fn preconnect_boxed<'a>(
        &'a self,
        client: &'a nanocode_http::Client,
        url: &'a str,
        body: String,
    ) -> Boxed<'a, Result<(), Fault>> {
        Box::pin(async move {
            let chs = self.probe(client, url, body.clone(), None).await?;
            let rank = self.accept_payment_header();
            let Selection::Chosen(ch) = flow::select(
                &chs,
                rank.as_deref(),
                |c| self.supports(&c.method, &c.intent),
                |cs| self.select_challenge(cs),
            ) else {
                return Ok(());
            };
            if ch.intent != INTENT_SESSION {
                return Ok(());
            }
            self.check_chain(&ch)?;
            let sess = self.session_provider(Some(url))?;
            sess.bind_origin(url)?;
            if !sess.restore(&ch).await? {
                return Ok(());
            }
            let Some(id) = sess.restored_channel_id(&ch) else {
                return Ok(());
            };
            for c in &self.probe(client, url, body, Some((&id, &sess))).await? {
                if self.check_chain(c).is_ok() && sess.prime_prepaid(url, c) {
                    break;
                }
            }
            Ok(())
        })
    }
}

impl PaymentProvider for Payer {
    fn supports(&self, method: &str, intent: &str) -> bool {
        method == METHOD_NAME
            && (intent == INTENT_CHARGE || (intent == INTENT_SESSION && self.session.is_some()))
    }

    fn select_challenge<'a>(&self, cs: &[&'a Challenge]) -> Option<&'a Challenge> {
        Self::select_for_currency(cs, self.preferred_currency)
    }

    async fn pay_with_context(
        &self,
        c: &Challenge,
        ctx: PaymentContext,
    ) -> Result<Credential, Fault> {
        self.pay(c, ctx, None).await
    }

    async fn pay_with_management(
        &self,
        c: &Challenge,
        ctx: PaymentContext,
        m: &dyn ManagementTransport,
    ) -> Result<Credential, Fault> {
        self.pay(c, ctx, Some(m)).await
    }

    async fn commit_payment(&self, c: &Challenge, cr: &Credential) -> Result<(), Fault> {
        self.finish(c, cr, Lifecycle::Commit).await
    }

    async fn rollback_payment(&self, c: &Challenge, cr: &Credential) -> Result<(), Fault> {
        self.finish(c, cr, Lifecycle::Rollback).await
    }

    async fn invalidate_payment(&self, c: &Challenge, cr: &Credential) -> Result<(), Fault> {
        self.finish(c, cr, Lifecycle::Invalidate).await
    }

    fn abandon_payment(&self, c: &Challenge, cr: &Credential) {
        self.funding.update(|f| f.remove(&c.id));
        if c.intent == INTENT_SESSION
            && let Ok(p) = self.session_holding(c, cr)
        {
            p.abandon_payment(c, cr);
        }
    }

    async fn prepaid_credential(&self, ctx: PaymentContext) -> Option<(Challenge, Credential)> {
        self.prepaid_boxed(ctx).await
    }

    fn record_receipt(&self, ctx: &PaymentContext, c: &Challenge, r: &Receipt) -> Option<u128> {
        (c.intent == INTENT_SESSION).then_some(())?;
        self.session_provider(Some(ctx.url.as_str()))
            .ok()?
            .record_receipt(ctx, c, r)
    }

    fn funding_currency(&self, c: &Challenge) -> Option<String> {
        self.funding
            .update(|f| f.remove(&c.id))
            .map(|t| t.to_string())
    }

    fn stream_event(
        &self,
        client: &nanocode_http::Client,
        url: &str,
        name: &str,
        data: &str,
    ) -> Option<PaymentEventFuture> {
        self.session.as_ref()?;
        self.session_provider(Some(url))
            .ok()?
            .stream_event(client, url, name, data)
    }

    fn accept_payment_header(&self) -> Option<String> {
        Some(if self.session.is_some() {
            "tempo/session, tempo/charge;q=0.5".to_owned()
        } else {
            "tempo/charge".to_owned()
        })
    }
}
