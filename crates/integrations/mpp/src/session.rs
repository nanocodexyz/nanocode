use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::hash::Hash as StdHash;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use nanocode_http::header::{AUTHORIZATION, CONNECTION, HeaderMap, HeaderName, HeaderValue};
use nanocode_http::{Client, RequestBuilder, Response, StatusCode, Url, decode_flate_response};
use nanocode_platform::{Handle, timeout};
use nanocode_sync::{Atom, Signal};
use nanocode_tempo::{Address, Call, U256, hex, keccak256};
use serde_json::{Value, json};

use super::charge::{AutoswapConfig, AutoswapRoute, resolve_autoswap_route};
use super::error::Fault;
use super::events::{Deposit, Events, PaymentUpdate};
use super::keys::{AccessKey, KeySigner, unix_now};
use super::protocol::{
    self, ACCEPT_PAYMENT_HEADER, Challenge, Credential, INTENT_SESSION, METHOD_NAME,
    PAYMENT_RECEIPT_HEADER, Receipt,
};
use super::provider::{ManagementTransport, PaymentContext, PaymentEventFuture, PaymentProvider};
use super::rpc::Rpc;
use super::signing::{
    PrimitiveSigner, TempoSigningMode, resolve_key_authorization,
    sign_and_encode_fee_payer_envelope_primitive_async, sign_and_encode_primitive_async,
};
use super::sim::{Mutation, mutated};
use super::store::{ChannelStore, StoreFault, StoredChannelEntry, channel_key};
use super::tx::{self, TempoTransactionRequest, TempoTxOptions, build_tempo_tx};

pub(crate) mod channel;
pub(crate) mod wire;

use channel::{
    Descriptor, Hash, OnChainChannelState, TIP20_CHANNEL_RESERVE_ADDRESS as RESERVE, hash_text,
    is_precompile_escrow, parse_hash, precompile_amount, random_hash, read_channel_state,
    resolve_chain_id, resolve_escrow, signing_hash, verify_voucher_signature, wire_channel_id,
};
use wire::{
    ChannelDescriptor, NeedVoucherEvent, SessionCredentialPayload as Payload, SessionReceipt,
    SessionRequest, SessionSnapshot, TRANSACTION,
};

const MANAGEMENT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_GAS_LIMIT: u64 = 2_000_000;
const SESSION_ACCEPT_PAYMENT: &str = "tempo/session";
const DROPPED_HEADERS: [&str; 9] = [
    "connection",
    "proxy-authorization",
    "proxy-authenticate",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
];

fn cfg(msg: impl Into<String>) -> Fault {
    Fault::config(msg)
}

fn parse_cfg<T: FromStr>(label: &str, value: &str) -> Result<T, Fault>
where
    T::Err: Display,
{
    value
        .parse()
        .map_err(|e| cfg(format!("invalid {label}: {e}")))
}

fn map_get<K: StdHash + Eq + Borrow<Q>, Q: StdHash + Eq + ?Sized, V: Clone>(
    atom: &Atom<HashMap<K, V>>,
    key: &Q,
) -> Option<V> {
    atom.read(|m| m.get(key).cloned())
}

fn map_put<K: StdHash + Eq + Clone, V: Clone>(atom: &Atom<HashMap<K, V>>, key: K, value: V) {
    atom.update(|m| m.insert(key.clone(), value.clone()).map(drop));
}

fn map_del<K: StdHash + Eq + Clone + Borrow<Q>, Q: StdHash + Eq + ?Sized, V: Clone>(
    atom: &Atom<HashMap<K, V>>,
    key: &Q,
) -> Option<V> {
    atom.update(|m| m.remove(key))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionSpend {
    pub(crate) spent: u128,
    pub(crate) last: Option<u128>,
    pub remaining: u128,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SpendLedger {
    channels: HashMap<String, u128>,
    spent: u128,
    last: Option<u128>,
}

impl SpendLedger {
    pub(crate) fn record(
        &mut self,
        channel_id: &str,
        spent: u128,
        quoted: Option<u128>,
        fresh: bool,
    ) -> u128 {
        let books_quoted = mutated(Mutation::SpendBooksQuoted);
        let (next, cost) = match self.channels.get(channel_id).copied() {
            Some(prev) => (
                if books_quoted { spent } else { prev.max(spent) },
                spent.saturating_sub(prev),
            ),
            None => (
                spent,
                if books_quoted {
                    quoted.unwrap_or_default()
                } else if fresh {
                    spent
                } else {
                    quoted.map_or(spent, |q| q.min(spent))
                },
            ),
        };
        self.channels.insert(channel_id.to_owned(), next);
        self.spent += cost;
        self.last = Some(cost);
        cost
    }

    pub(crate) const fn total(&self) -> u128 {
        self.spent
    }

    pub(crate) const fn last(&self) -> Option<u128> {
        self.last
    }

    fn update(&mut self, channel_id: &str, spent: u128) -> Option<i128> {
        let prev = self.channels.insert(channel_id.to_owned(), spent)?;
        let change = i128::try_from(spent).ok()? - i128::try_from(prev).ok()?;
        if change == 0 {
            return None;
        }
        self.spent = self.spent.saturating_add_signed(change);
        self.last = self.last.map(|l| l.saturating_add_signed(change));
        Some(change)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChannelEntry {
    pub(crate) channel_id: Hash,
    pub(crate) cumulative_amount: u128,
    pub(crate) deposit: u128,
    pub(crate) descriptor: ChannelDescriptor,
    pub(crate) settlement_route: Option<wire::SettlementRoute>,
    pub(crate) escrow_contract: Address,
    pub(crate) chain_id: u64,
    pub(crate) opened: bool,
}

impl ChannelEntry {
    fn id(&self) -> String {
        hash_text(&self.channel_id)
    }
}

#[derive(Clone, Debug)]
struct PendingOpen {
    payload: Option<(Payload, Option<u64>)>,
    challenge_id: String,
    store_key: Option<String>,
}

#[derive(Clone, Debug)]
struct PrepaidVoucher {
    challenge: Challenge,
    channel_id: String,
    spent: u128,
    price: u128,
}

struct Funding {
    shared: Arc<Shared>,
    key: String,
    done: Arc<Signal>,
}

impl Drop for Funding {
    fn drop(&mut self) {
        self.shared.funding.update(|f| {
            f.get(&self.key)
                .is_some_and(|r| Arc::ptr_eq(r, &self.done))
                .then(|| f.remove(&self.key))
                .flatten()
                .map(drop)
        });
        self.done.fire();
    }
}

struct PreparedTopUp {
    key: String,
    channel_id: Hash,
    chain_id: u64,
    cumulative_amount: u128,
    credential: Credential,
    headers: HeaderMap,
    new_deposit: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PaymentHold {
    LeaseOnChannel,
    Lease,
    Channel,
}

enum TopUpRoute<'a> {
    Http {
        client: &'a Client,
        url: &'a str,
        headers: HeaderMap,
    },
    Management {
        transport: &'a dyn ManagementTransport,
        url: &'a str,
    },
}

#[derive(Clone, Copy)]
struct RecoveryScope {
    payer: Address,
    authorized_signer: Address,
    payee: Address,
    operator: Address,
    token: Address,
    escrow: Address,
    chain_id: u64,
}

#[derive(Default)]
struct Shared {
    channels: Atom<HashMap<String, ChannelEntry>>,
    channel_keys: Atom<HashMap<String, String>>,
    channel_challenges: Atom<HashMap<String, Challenge>>,
    pending_opens: Atom<HashMap<String, PendingOpen>>,
    last_challenge: Atom<Option<Challenge>>,
    funding: Atom<HashMap<String, Arc<Signal>>>,
    issued: Atom<HashMap<String, Option<String>>>,
    prepaid: Atom<HashMap<String, PrepaidVoucher>>,
    topping_up: Atom<HashSet<String>>,
    spend: Atom<SpendLedger>,
    uncertain_top_ups: Atom<HashSet<Hash>>,
    origin: Atom<Option<String>>,
}

#[derive(Clone)]
pub struct SessionProvider {
    signer: PrimitiveSigner,
    rpc: Rpc,
    voucher_key: Option<PrimitiveSigner>,
    signing_mode: TempoSigningMode,
    default_deposit: Option<u128>,
    max_deposit: Option<u128>,
    top_up_amount: Option<u128>,
    autoswap: Option<AutoswapConfig>,
    fee_token: Option<Address>,
    channel_store: ChannelStore,
    prepaid_requests: u32,
    events: Events,
    management_timeout: Duration,
    shared: Arc<Shared>,
}

fn http_origin(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.origin().ascii_serialization())
}

fn check_header(c: &Challenge) -> Result<(), Fault> {
    if c.credential_header() != "Authorization" {
        return Err(cfg(
            "Payment-Authorization requires a redirect-safe client; refusing to create a credential",
        ));
    }
    Ok(())
}

fn cred_header(c: &Challenge) -> HeaderName {
    HeaderName::from_bytes(c.credential_header().as_bytes()).unwrap_or(AUTHORIZATION)
}

fn auth_val(cred: &Credential, ctx: &str) -> Result<HeaderValue, Fault> {
    cred.authorization()?
        .parse()
        .map_err(|e| cfg(format!("{ctx}: {e}")))
}

fn validate_for_session(c: &Challenge) -> Result<(), Fault> {
    if !c.method.eq_ignore_ascii_case(METHOD_NAME) {
        return Err(Fault::Unsupported(format!(
            "Payment method '{}' is not supported. Supported methods: {METHOD_NAME}",
            c.method
        )));
    }
    if c.intent != INTENT_SESSION {
        return Err(Fault::InvalidChallenge(Some(format!(
            "Expected 'session' intent, got: {}",
            c.intent
        ))));
    }
    if c.is_expired() {
        return Err(Fault::Expired(c.expires.clone()));
    }
    Ok(())
}

fn sess_req(c: &Challenge) -> Result<SessionRequest, Fault> {
    c.request
        .decode()
        .map_err(|e| cfg(format!("failed to decode session request: {e}")))
}

fn make_cred(
    c: &Challenge,
    p: &Payload,
    chain_id: u64,
    payer: Address,
) -> Result<Credential, Fault> {
    Ok(Credential::with_source(
        c.to_echo(),
        Credential::did(chain_id, &payer.to_string()),
        serde_json::to_value(p)?,
    ))
}

fn ch_key(c: &Challenge) -> Result<(String, u64), Fault> {
    let chain_id = resolve_chain_id(c);
    let escrow = resolve_escrow(c, chain_id)?;
    let (payee, _, token) = SessionProvider::payment_route(&sess_req(c)?)?;
    Ok((
        SessionProvider::scope_key(payee, token, escrow, chain_id),
        chain_id,
    ))
}

pub(crate) fn select_session_challenge(
    challenges: &[Challenge],
    expected_key: &str,
    expected_chain_id: u64,
) -> Option<Challenge> {
    let offers: Vec<&Challenge> = challenges
        .iter()
        .filter(|c| c.method == METHOD_NAME && c.intent == INTENT_SESSION)
        .collect();
    if !mutated(Mutation::RefreshPicksFirstOffer)
        && let Some(matched) = offers.iter().copied().find(|c| {
            ch_key(c).is_ok_and(|(k, chain)| k == expected_key && chain == expected_chain_id)
        })
    {
        return Some(matched.clone());
    }
    offers.first().copied().cloned()
}

pub(crate) fn cap_deposit_amount(
    amount: u128,
    max_deposit: Option<u128>,
    key_limit: Option<u128>,
) -> u128 {
    if mutated(Mutation::DepositIgnoresCap) {
        return amount;
    }
    [max_deposit, key_limit]
        .into_iter()
        .flatten()
        .fold(amount, u128::min)
}

pub(crate) fn resolve_deposit_amount(
    suggested: Option<&str>,
    default_deposit: Option<u128>,
    max_deposit: Option<u128>,
    key_limit: Option<u128>,
) -> Result<u128, Fault> {
    let chosen = suggested
        .and_then(|t| t.parse::<u128>().ok())
        .or(default_deposit)
        .or(max_deposit)
        .ok_or_else(|| {
            cfg("No deposit amount available. Set `default_deposit`, `max_deposit`, or ensure the server challenge includes `suggestedDeposit`.")
        })?;
    Ok(cap_deposit_amount(chosen, max_deposit, key_limit))
}

pub(crate) fn compute_required_top_up(
    required: u128,
    deposit: u128,
    suggested: Option<&str>,
    top_up_amount: Option<u128>,
    max_deposit: Option<u128>,
    key_limit: Option<u128>,
) -> Result<Option<(u128, u128)>, Fault> {
    let Some(shortfall) = required.checked_sub(deposit).filter(|&s| s > 0) else {
        return Ok(None);
    };
    let suggested: u128 = suggested
        .map(|s| parse_cfg("suggestedDeposit", s))
        .transpose()?
        .unwrap_or_default();
    let ignores_cap = mutated(Mutation::DepositIgnoresCap);
    if !ignores_cap
        && let Some(max) = max_deposit
        && shortfall > max
    {
        return Err(cfg(format!(
            "required top-up {shortfall} exceeds max_deposit {max}"
        )));
    }
    let raw = top_up_amount
        .unwrap_or_default()
        .max(suggested)
        .max(required)
        .max(shortfall);
    let chunk = cap_deposit_amount(raw, max_deposit, key_limit).max(shortfall);
    let floor = if ignores_cap {
        shortfall.max(top_up_amount.unwrap_or(suggested))
    } else {
        shortfall
    };
    Ok(Some((chunk, floor)))
}

fn response_receipt(res: &Response) -> Option<Receipt> {
    res.headers()
        .get(PAYMENT_RECEIPT_HEADER)?
        .to_str()
        .ok()
        .and_then(|v| Receipt::parse(v).ok())
}

fn management_headers(mut headers: HeaderMap) -> HeaderMap {
    let conn: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(',').map(|n| n.trim().to_owned()))
        .collect();
    for name in conn {
        headers.remove(name.as_str());
    }
    for name in DROPPED_HEADERS {
        headers.remove(name);
    }
    headers
}

fn random_past_valid_after() -> Result<Option<u64>, Fault> {
    let latest = unix_now().saturating_sub(60);
    if latest == 0 {
        return Ok(None);
    }
    let random = random_hash()?;
    let prefix: [u8; 8] = random[..8].try_into().unwrap_or([0; 8]);
    Ok(Some((u64::from_be_bytes(prefix) % latest).max(1)))
}

fn can_sign_descriptor(
    d: &ChannelDescriptor,
    payer: Address,
    signer: Address,
) -> Result<bool, Fault> {
    let d_payer: Address = parse_cfg("descriptor payer", &d.payer)?;
    let auth: Address = parse_cfg("descriptor authorizedSigner", &d.authorized_signer)?;
    let authority = if auth == Address::ZERO { d_payer } else { auth };
    Ok(d_payer == payer && authority == signer)
}

fn validate_descriptor(
    d: &ChannelDescriptor,
    id: &Hash,
    s: RecoveryScope,
) -> Result<Address, Fault> {
    let t = Descriptor::from_wire(d)?;
    let auth = t.authority();
    if (t.payer, t.payee, t.operator, t.token, auth)
        != (s.payer, s.payee, s.operator, s.token, s.authorized_signer)
    {
        return Err(cfg(
            "channel descriptor identity does not match the challenge",
        ));
    }
    if t.channel_id(s.escrow, s.chain_id) != *id {
        return Err(cfg("channelId does not match its descriptor"));
    }
    Ok(auth)
}

fn recover_stored_channel(
    mut entry: StoredChannelEntry,
    scope: RecoveryScope,
    state: OnChainChannelState,
) -> Result<StoredChannelEntry, Fault> {
    validate_descriptor(&entry.descriptor, &entry.channel_id, scope)?;
    if entry.escrow != scope.escrow || entry.chain_id != scope.chain_id {
        return Err(cfg("stored channel scope does not match the challenge"));
    }
    if state.deposit == 0 || state.close_requested_at != 0 {
        return Err(cfg("stored channel is absent or closing on-chain"));
    }
    let cumulative = entry.cumulative_amount.max(state.settled);
    if cumulative > state.deposit {
        return Err(cfg(
            "stored cumulative amount exceeds the on-chain channel deposit",
        ));
    }
    if state.settled != 0 && state.settled >= entry.cumulative_amount {
        entry.pending_open = None;
    }
    entry.cumulative_amount = cumulative;
    entry.deposit = state.deposit;
    entry.opened = true;
    Ok(entry)
}

fn hydrate_session_snapshot(
    snap: &SessionSnapshot,
    scope: RecoveryScope,
    state: OnChainChannelState,
) -> Result<(StoredChannelEntry, u128), Fault> {
    let id = parse_hash(&snap.channel_id)
        .map_err(|e| cfg(format!("invalid snapshot channelId: {e}")))?;
    let escrow: Address = parse_cfg("snapshot escrow", &snap.escrow)?;
    if snap.chain_id != scope.chain_id || escrow != scope.escrow {
        return Err(cfg("snapshot chain or escrow does not match the challenge"));
    }
    let auth = validate_descriptor(&snap.descriptor, &id, scope)?;
    let signed = snap
        .highest_voucher
        .as_ref()
        .ok_or_else(|| cfg("session snapshot is missing its highest signed voucher"))?;
    let v_id = parse_hash(&signed.channel_id)
        .map_err(|e| cfg(format!("invalid snapshot voucher channelId: {e}")))?;
    if v_id != id {
        return Err(cfg(
            "snapshot voucher channelId does not match snapshot channelId",
        ));
    }
    let accepted: u128 = parse_cfg("snapshot acceptedCumulative", &snap.accepted_cumulative)?;
    let v_cum: u128 = parse_cfg(
        "snapshot voucher cumulativeAmount",
        &signed.cumulative_amount,
    )?;
    let required: u128 = parse_cfg("snapshot requiredCumulative", &snap.required_cumulative)?;
    let s_dep: u128 = parse_cfg("snapshot deposit", &snap.deposit)?;
    let s_set: u128 = parse_cfg("snapshot settled", &snap.settled)?;
    let spent: u128 = parse_cfg("snapshot spent", &snap.spent)?;
    if v_cum != accepted {
        return Err(cfg(
            "snapshot voucher amount does not match acceptedCumulative",
        ));
    }
    if spent > accepted || s_set > s_dep {
        return Err(cfg("snapshot amounts are inconsistent"));
    }
    if state.deposit == 0 || state.close_requested_at != 0 {
        return Err(cfg("snapshot channel is absent or closing on-chain"));
    }
    let sig = hex::decode(signed.signature.trim_start_matches("0x"))
        .map_err(|e| cfg(format!("invalid snapshot voucher signature: {e}")))?;
    if !verify_voucher_signature(&sig, auth, &id, v_cum, escrow, snap.chain_id)? {
        return Err(cfg("snapshot highest voucher signature is invalid"));
    }
    let cumulative_amount = accepted.max(required).max(state.settled);
    if cumulative_amount > state.deposit {
        return Err(cfg(
            "recovered cumulative amount exceeds the on-chain channel deposit",
        ));
    }
    Ok((
        StoredChannelEntry {
            channel_id: id,
            cumulative_amount,
            deposit: state.deposit,
            descriptor: snap.descriptor.clone(),
            settlement_route: snap.settlement_route.clone(),
            escrow,
            chain_id: snap.chain_id,
            opened: true,
            pending_open: None,
            origin: None,
        },
        spent,
    ))
}

impl SessionProvider {
    pub(crate) fn new(key: AccessKey, rpc_url: &str) -> Result<Self, Fault> {
        let url: Url = rpc_url
            .parse()
            .map_err(|e| cfg(format!("invalid RPC URL: {e}")))?;
        Ok(Self {
            signer: PrimitiveSigner::from(key),
            rpc: Rpc::new(None, url),
            voucher_key: None,
            signing_mode: TempoSigningMode::Direct,
            default_deposit: None,
            max_deposit: None,
            top_up_amount: None,
            autoswap: None,
            fee_token: None,
            channel_store: ChannelStore::default(),
            prepaid_requests: 0,
            events: Events::default(),
            management_timeout: MANAGEMENT_REQUEST_TIMEOUT,
            shared: Arc::default(),
        })
    }

    pub(crate) fn with_signing_mode(mut self, mode: TempoSigningMode) -> Self {
        self.signing_mode = mode;
        self
    }

    pub(crate) fn with_voucher_key(mut self, key: Option<KeySigner>) -> Self {
        self.voucher_key = key.map(PrimitiveSigner::from);
        self
    }

    pub(crate) fn with_channel_store(mut self, store: impl Into<ChannelStore>) -> Self {
        self.channel_store = store.into();
        self
    }

    pub(crate) const fn with_autoswap(mut self, config: AutoswapConfig) -> Self {
        self.autoswap = Some(config);
        self
    }

    pub(crate) const fn with_default_deposit(mut self, amount: u128) -> Self {
        self.default_deposit = Some(amount);
        self
    }

    pub(crate) const fn with_max_deposit(mut self, amount: u128) -> Self {
        self.max_deposit = Some(amount);
        self
    }

    pub(crate) const fn with_top_up_amount(mut self, amount: u128) -> Self {
        self.top_up_amount = Some(amount);
        self
    }

    pub(crate) const fn with_fee_token(mut self, token: Address) -> Self {
        self.fee_token = Some(token);
        self
    }

    pub(crate) const fn with_prepaid_requests(mut self, requests: u32) -> Self {
        self.prepaid_requests = requests;
        self
    }

    pub(crate) fn with_events(mut self, events: Events) -> Self {
        self.events = events;
        self
    }

    fn payer(&self) -> Address {
        self.signing_mode.from_address(self.signer.address())
    }

    fn voucher_signer(&self) -> Address {
        self.voucher_key.as_ref().unwrap_or(&self.signer).address()
    }

    fn mark_uncertain(&self, id: Hash) {
        self.shared.uncertain_top_ups.update(|s| s.insert(id));
    }

    pub fn spend(&self) -> SessionSpend {
        let ledger = self.shared.spend.get();
        let remaining = self.shared.channels.read(|ch| {
            ch.values()
                .filter_map(|e| Some(e.deposit.saturating_sub(*ledger.channels.get(&e.id())?)))
                .sum()
        });
        SessionSpend {
            spent: ledger.spent,
            last: ledger.last,
            remaining,
        }
    }

    fn set_origin<E>(&self, origin: &str, mismatch: impl Fn() -> E) -> Result<(), E> {
        self.shared.origin.modify(|b| match b.as_deref() {
            Some(o) if o != origin => Err(mismatch()),
            Some(_) => Ok(()),
            None => {
                *b = Some(origin.to_owned());
                Ok(())
            }
        })
    }

    pub(crate) fn bind_origin(&self, url: &str) -> Result<(), Fault> {
        let origin =
            http_origin(url).ok_or_else(|| cfg("session payments require an HTTP origin"))?;
        self.set_origin(&origin, || cfg("session payment origin mismatch"))
    }

    fn holds_channel_hex(&self, channel_id: &str) -> bool {
        parse_hash(channel_id).is_ok_and(|id| {
            self.shared
                .channel_keys
                .read(|k| k.contains_key(&hash_text(&id)))
        })
    }

    pub(crate) fn payment_hold(
        &self,
        challenge: &Challenge,
        credential: &Credential,
    ) -> Option<PaymentHold> {
        let cid = Payload::channel_id(&credential.payload);
        let knows = cid
            .as_deref()
            .is_some_and(|id| self.shared.channel_keys.read(|k| k.contains_key(id)));
        self.shared
            .issued
            .read(|issued| match issued.get(&challenge.id) {
                Some(leased) => {
                    let on_ch = match (leased, &cid) {
                        (Some(l), Some(p)) => l.eq_ignore_ascii_case(p),
                        (None, Some(_)) => knows,
                        _ => false,
                    };
                    Some(if on_ch {
                        PaymentHold::LeaseOnChannel
                    } else {
                        PaymentHold::Lease
                    })
                }
                None => knows.then_some(PaymentHold::Channel),
            })
    }

    async fn send_req(
        &self,
        req: RequestBuilder,
        ctx: &str,
        uncertain: Option<Hash>,
    ) -> Result<Response, Fault> {
        let err = match timeout(self.management_timeout, req.send()).await {
            Ok(Ok(r)) => return Ok(decode_flate_response(r)),
            Ok(Err(e)) if uncertain.is_none() || e.is_connect() => {
                return Err(Fault::http(format!("{ctx}: {e}")));
            }
            Ok(Err(e)) => format!("{ctx}: {e}"),
            Err(_) => format!("{ctx}: session management request timed out"),
        };
        if let Some(id) = uncertain {
            self.mark_uncertain(id);
        }
        Err(Fault::SessionOutcomeUnknown { context: err })
    }

    pub(crate) async fn send_hint(
        &self,
        request: impl FnOnce(&Client) -> RequestBuilder,
        context: &str,
    ) -> Result<Response, Fault> {
        let client = Client::builder()
            .redirect(nanocode_http::redirect::Policy::none())
            .default_headers(nanocode_http::accept_encoding(HeaderMap::new()))
            .build()
            .map_err(|e| Fault::http(format!("failed to build the session hint client: {e}")))?;
        self.send_req(request(&client), context, None).await
    }

    fn report_deposit(&self, url: &str, e: &ChannelEntry, amount: u128, opened: bool) {
        if let Ok(url) = url.parse() {
            self.events.deposit(&Deposit {
                url,
                channel_id: e.id(),
                currency: Some(e.descriptor.token.clone()),
                amount,
                deposit: e.deposit,
                opened,
            });
        }
    }

    async fn autoswap_calls(
        &self,
        payer: Address,
        currency: Address,
        amount: u128,
    ) -> Result<(Vec<Call>, Option<AutoswapRoute>), Fault> {
        let Some(config) = &self.autoswap else {
            return Ok((Vec::new(), None));
        };
        let route = resolve_autoswap_route(
            &self.rpc,
            payer,
            currency,
            U256::from_u128(amount),
            config,
            self.signing_mode.call_scopes(),
        )
        .await?;
        let calls = route.as_ref().map(|r| r.calls.clone()).unwrap_or_default();
        Ok((calls, route))
    }

    fn session_fee_token(
        &self,
        req: &SessionRequest,
        currency: Address,
        route: Option<&AutoswapRoute>,
    ) -> Result<Address, Fault> {
        let adv: Option<Address> = req
            .advertised_fee_token()
            .map(|t| parse_cfg("session feeToken", &t))
            .transpose()?;
        Ok(match adv {
            Some(tok) if req.fee_payer() => tok,
            adv => self
                .fee_token
                .or(adv)
                .or_else(|| self.autoswap.as_ref()?.fee_token_for(route, currency))
                .unwrap_or(currency),
        })
    }

    async fn wallet_deposit(
        &self,
        currency: Address,
        amount: u128,
        min: u128,
    ) -> Result<u128, Fault> {
        if self.voucher_key.is_none()
            || !matches!(self.signing_mode, TempoSigningMode::Keychain { .. })
        {
            return Ok(amount);
        }
        if currency != tx::MACH {
            return Err(cfg("the passkey allows agent deposits in MACH only"));
        }
        let left =
            super::wallet::available(&self.rpc, self.payer(), self.signer.address(), min).await?;
        Ok(amount.min(left))
    }

    fn key_token_limit(&self, currency: Address) -> Option<u128> {
        let TempoSigningMode::Keychain {
            key_authorization: Some(auth),
            ..
        } = &self.signing_mode
        else {
            return None;
        };
        auth.authorization
            .limits
            .as_deref()?
            .iter()
            .filter(|l| l.token == currency)
            .filter_map(|l| l.limit.to_u128())
            .min()
    }

    async fn prepare_sized_top_up(
        &self,
        headers: HeaderMap,
        c: &Challenge,
        id: &str,
        (chunk, floor): (u128, u128),
    ) -> Result<PreparedTopUp, Fault> {
        match self.prepare_top_up(headers.clone(), c, id, chunk).await {
            Err(_) if floor < chunk => self.prepare_top_up(headers, c, id, floor).await,
            res => res,
        }
    }

    fn stored_entry(e: &ChannelEntry, pending_open: Option<String>) -> StoredChannelEntry {
        StoredChannelEntry {
            channel_id: e.channel_id,
            cumulative_amount: e.cumulative_amount,
            deposit: e.deposit,
            descriptor: e.descriptor.clone(),
            settlement_route: e.settlement_route.clone(),
            escrow: e.escrow_contract,
            chain_id: e.chain_id,
            opened: e.opened,
            pending_open,
            origin: None,
        }
    }

    fn store_key(e: &ChannelEntry) -> Option<String> {
        is_precompile_escrow(e.escrow_contract).then(|| Self::stored_entry(e, None).key())
    }

    async fn store_get(&self, key: &str) -> Result<Option<StoredChannelEntry>, Fault> {
        let entry = self.channel_store.get(key).await?;
        if let Some(origin) = entry.as_ref().and_then(|e| e.origin.as_deref()) {
            self.set_origin(origin, || {
                StoreFault::InvalidEntry("stored channel origin mismatch".into())
            })?;
        }
        Ok(entry)
    }

    fn bound_entry(&self, entry: &StoredChannelEntry) -> Result<StoredChannelEntry, Fault> {
        let mut entry = entry.clone();
        match (&entry.origin, self.shared.origin.get().as_ref()) {
            (Some(o), Some(b)) if o != b => {
                return Err(
                    StoreFault::InvalidEntry("stored channel origin mismatch".into()).into(),
                );
            }
            (_, Some(b)) => entry.origin = Some(b.clone()),
            (_, None) => {}
        }
        Ok(entry)
    }

    async fn store_set(&self, entry: &StoredChannelEntry) -> Result<(), Fault> {
        Ok(self.channel_store.set(&self.bound_entry(entry)?).await?)
    }

    async fn merge_stored_channel(&self, key: &str, e: &mut ChannelEntry) -> Result<(), Fault> {
        if let Some(s) = self
            .store_get(key)
            .await?
            .filter(|s| s.channel_id == e.channel_id)
        {
            e.cumulative_amount = e.cumulative_amount.max(s.cumulative_amount);
            e.deposit = e.deposit.max(s.deposit);
        }
        Ok(())
    }

    fn channel_by_id(&self, id: &str) -> Option<ChannelEntry> {
        map_get(&self.shared.channel_keys, id).and_then(|k| map_get(&self.shared.channels, &k))
    }

    fn track(&self, key: &str, e: &ChannelEntry) {
        map_put(&self.shared.channel_keys, e.id(), key.to_owned());
        map_put(&self.shared.channels, key.to_owned(), e.clone());
    }

    fn track_raised(&self, key: &str, e: &ChannelEntry) {
        self.shared.channels.update(|ch| {
            let mut next = e.clone();
            if let Some(cur) = ch.get(key).filter(|c| c.channel_id == next.channel_id) {
                next.cumulative_amount = next.cumulative_amount.max(cur.cumulative_amount);
                next.deposit = next.deposit.max(cur.deposit);
            }
            ch.insert(key.to_owned(), next).map(drop)
        });
    }

    fn forget(&self, key: &str, id: &str) {
        map_del(&self.shared.pending_opens, id);
        map_del(&self.shared.channel_keys, id);
        map_del(&self.shared.channel_challenges, key);
        map_del(&self.shared.channels, key);
        self.shared
            .prepaid
            .update(|p| p.retain(|_, v| v.channel_id != id));
    }

    fn is_pending_open(&self, id: &str) -> bool {
        self.shared.pending_opens.read(|p| p.contains_key(id))
    }

    fn settle_pending_payload(&self, id: &str) {
        self.shared.pending_opens.update(|p| {
            if let Some(open) = p.get_mut(id) {
                open.payload = None;
            }
        });
    }

    async fn reconcile_expired_open(
        &self,
        key: &str,
        e: &ChannelEntry,
        valid_before: u64,
    ) -> Result<bool, Fault> {
        async {
            let block = self
                .rpc
                .call("eth_getBlockByNumber", json!(["latest", false]))
                .await
                .map_err(|err| Fault::http(format!("failed to reconcile opening expiry: {err}")))?;
            let hex_u64 = |name: &str| {
                block
                    .get(name)?
                    .as_str()
                    .and_then(|t| u64::from_str_radix(t.trim_start_matches("0x"), 16).ok())
            };
            let (Some(ts), Some(num)) = (hex_u64("timestamp"), hex_u64("number")) else {
                return Err(Fault::http("opening expiry block unavailable"));
            };
            if ts <= valid_before {
                return Ok(false);
            }
            let st = read_channel_state(&self.rpc, &e.channel_id, Some(num)).await?;
            if st.deposit != 0 || st.settled != 0 || st.close_requested_at != 0 {
                self.settle_pending_payload(&e.id());
                return Ok(false);
            }
            if let Some(sk) = Self::store_key(e) {
                self.channel_store.delete(&sk).await?;
            }
            self.forget(key, &e.id());
            Ok(true)
        }
        .await
        .map_err(|_: Fault| Fault::SessionOutcomeUnknown {
            context: "pending opening expiry could not be reconciled".into(),
        })
    }

    fn persisted_entry(&self, e: &ChannelEntry) -> StoredChannelEntry {
        Self::stored_entry(
            e,
            map_get(&self.shared.pending_opens, &e.id()).map(|p| p.challenge_id),
        )
    }

    async fn persist_channel(&self, e: &ChannelEntry) -> Result<(), Fault> {
        if is_precompile_escrow(e.escrow_contract) {
            self.store_set(&self.persisted_entry(e)).await?;
        }
        Ok(())
    }

    async fn commit_or_reserve(
        &self,
        key: &str,
        e: &ChannelEntry,
        base: u128,
        advance: bool,
    ) -> Result<bool, Fault> {
        if !advance {
            self.persist_channel(e).await?;
        } else if is_precompile_escrow(e.escrow_contract) {
            let stored = self.bound_entry(&self.persisted_entry(e))?;
            if !self.channel_store.reserve(&stored, base).await? {
                return Ok(false);
            }
        }
        self.track_raised(key, e);
        Ok(true)
    }

    fn commit_referenced_open(&self, id: &str) {
        if self.channel_by_id(id).is_some_and(|e| e.id() == id) {
            map_del(&self.shared.pending_opens, id);
        }
    }

    fn channel_entry(e: StoredChannelEntry) -> Result<ChannelEntry, Fault> {
        parse_hash(&e.descriptor.salt)
            .map_err(|err| cfg(format!("invalid stored channel salt: {err}")))?;
        Ok(ChannelEntry {
            channel_id: e.channel_id,
            cumulative_amount: e.cumulative_amount,
            deposit: e.deposit,
            descriptor: e.descriptor,
            settlement_route: e.settlement_route,
            escrow_contract: e.escrow,
            chain_id: e.chain_id,
            opened: e.opened,
        })
    }

    fn payment_route(req: &SessionRequest) -> Result<(Address, Address, Address), Fault> {
        let merchant: Address = req
            .recipient
            .as_deref()
            .ok_or_else(|| cfg("session challenge missing recipient"))?
            .parse()
            .map_err(|_| cfg("invalid recipient address"))?;
        let target: Address = req
            .currency
            .parse()
            .map_err(|_| cfg("invalid currency address"))?;
        if req.machine_token_enabled() {
            return Err(cfg(
                "machine-token session settlement (machineTokenEnabled) is not supported by this client",
            ));
        }
        let operator = match req.operator() {
            None => Address::ZERO,
            Some(v) => {
                let t = v
                    .as_str()
                    .ok_or_else(|| cfg("methodDetails.operator must be a string"))?;
                t.parse()
                    .map_err(|_| cfg(format!("invalid operator address: {t}")))?
            }
        };
        Ok((merchant, operator, target))
    }

    fn scope_key(payee: Address, token: Address, escrow: Address, chain_id: u64) -> String {
        channel_key(
            &format!("{payee:#x}"),
            &format!("{token:#x}"),
            escrow,
            chain_id,
        )
    }

    fn scope(
        &self,
        payee: Address,
        operator: Address,
        token: Address,
        escrow: Address,
        chain_id: u64,
    ) -> RecoveryScope {
        RecoveryScope {
            payer: self.payer(),
            authorized_signer: self.voucher_signer(),
            payee,
            operator,
            token,
            escrow,
            chain_id,
        }
    }

    fn lookup_channel(
        &self,
        c: &Challenge,
        id: &str,
        require_opened: bool,
    ) -> Result<(String, ChannelEntry), Fault> {
        let key = map_get(&self.shared.channel_keys, id)
            .ok_or_else(|| cfg(format!("no channel found for id {id}")))?;
        let (exp_key, exp_chain) = ch_key(c)?;
        if key != exp_key {
            return Err(cfg("channel does not match active session"));
        }
        let entry = map_get(&self.shared.channels, &key)
            .filter(|e| !require_opened || e.opened)
            .ok_or_else(|| cfg("channel not found"))?;
        if entry.chain_id != exp_chain || entry.id() != id {
            return Err(cfg("channel does not match active session"));
        }
        Ok((key, entry))
    }

    async fn restore_from_snapshot(
        &self,
        stored: Option<&StoredChannelEntry>,
        scope: RecoveryScope,
        snap: &SessionSnapshot,
        req_amount: u128,
    ) -> Result<(ChannelEntry, bool), Fault> {
        let snap_id = parse_hash(&snap.channel_id)
            .map_err(|e| cfg(format!("invalid snapshot channelId: {e}")))?;
        if stored.is_some_and(|e| e.pending_open.is_some() && e.channel_id != snap_id) {
            return Err(cfg("snapshot does not match pending channel"));
        }
        let state = read_channel_state(&self.rpc, &snap_id, None).await?;
        let (mut rec, spent) = hydrate_session_snapshot(snap, scope, state)?;
        let boundary = spent
            .checked_add(req_amount)
            .ok_or_else(|| cfg("snapshot request cumulative amount overflowed"))?;
        rec.cumulative_amount = rec.cumulative_amount.max(boundary);
        if let Some(s) = stored.filter(|s| s.channel_id == rec.channel_id) {
            rec.cumulative_amount = rec.cumulative_amount.max(s.cumulative_amount);
        }
        if rec.cumulative_amount > rec.deposit {
            return Err(cfg(
                "recovered session cumulative amount exceeds channel deposit",
            ));
        }
        self.store_set(&rec).await?;
        let id = hash_text(&rec.channel_id);
        self.shared
            .spend
            .update(|l| l.channels.insert(id.clone(), spent).map(drop));
        Self::channel_entry(rec).map(|e| (e, true))
    }

    async fn restore_precompile_channel(
        &self,
        store_key: &str,
        scope: RecoveryScope,
        snap: Option<&SessionSnapshot>,
        req_amount: u128,
    ) -> Result<Option<(ChannelEntry, bool)>, Fault> {
        let stored = self.store_get(store_key).await?;
        if let Some(snap) = snap
            && can_sign_descriptor(&snap.descriptor, scope.payer, scope.authorized_signer)?
        {
            return self
                .restore_from_snapshot(stored.as_ref(), scope, snap, req_amount)
                .await
                .map(Some);
        }
        let Some(stored) = stored else {
            return Ok(None);
        };
        if !can_sign_descriptor(&stored.descriptor, scope.payer, scope.authorized_signer)? {
            return Ok(None);
        }
        let stored_spent = self
            .channel_store
            .server_spent(store_key, &stored.channel_id)
            .await
            .ok()
            .flatten()
            .filter(|&s| s <= stored.cumulative_amount);
        let state = read_channel_state(&self.rpc, &stored.channel_id, None).await?;
        if state.close_requested_at != 0 && state.deposit != 0 {
            return Err(cfg(
                "stored channel has a pending close; retained descriptor for recovery",
            ));
        }
        if state.deposit == 0 {
            self.channel_store.delete(store_key).await?;
            return Ok(None);
        }
        let rec = recover_stored_channel(stored, scope, state)?;
        let pending = rec.pending_open.clone();
        let id = hash_text(&rec.channel_id);
        if let Some(challenge_id) = &pending {
            map_put(
                &self.shared.pending_opens,
                id.clone(),
                PendingOpen {
                    payload: None,
                    challenge_id: challenge_id.clone(),
                    store_key: Some(store_key.to_owned()),
                },
            );
        }
        self.store_set(&rec).await?;
        if let Some(spent) = stored_spent {
            self.shared.spend.update(|l| {
                l.channels.entry(id.clone()).or_insert(spent);
            });
        }
        Self::channel_entry(rec).map(|e| Some((e, pending.is_some())))
    }

    fn top_up_ahead(&self, ctx: &PaymentContext, c: &Challenge, id: &str, price: u128) {
        let (Some(amount), Some(client), Ok(rt)) = (
            self.top_up_amount,
            ctx.http_client.clone(),
            Handle::try_current(),
        ) else {
            return;
        };
        let Some(entry) = self.channel_by_id(id) else {
            return;
        };
        let suggested = sess_req(c)
            .ok()
            .and_then(|r| r.suggested_deposit?.parse::<u128>().ok())
            .unwrap_or_default();
        let key_limit = entry
            .descriptor
            .token
            .parse::<Address>()
            .ok()
            .and_then(|t| self.key_token_limit(t));
        let chunk = cap_deposit_amount(
            amount.max(suggested).max(entry.cumulative_amount),
            self.max_deposit,
            key_limit,
        );
        if chunk == 0 {
            return;
        }
        let floor = cap_deposit_amount(amount, self.max_deposit, key_limit).min(chunk);
        let reserve = price.saturating_mul(u128::from(self.prepaid_requests) + 1);
        if entry.deposit.saturating_sub(entry.cumulative_amount) >= reserve
            || !self.shared.topping_up.update(|t| t.insert(id.to_owned()))
        {
            return;
        }
        let (p, url, hdrs, ch, cid) = (
            self.clone(),
            ctx.url.to_string(),
            ctx.headers.clone(),
            c.clone(),
            id.to_owned(),
        );
        rt.spawn(async move {
            let _ = p
                .top_up_in_background(&client, &url, hdrs, &ch, &cid, (chunk, floor), reserve)
                .await;
            p.shared.topping_up.update(|t| t.remove(&cid));
        });
    }

    fn prepay(
        &self,
        ctx: &PaymentContext,
        c: &Challenge,
        id: String,
        spent: u128,
        quoted: Option<u128>,
    ) {
        if self.prepaid_requests == 0 {
            return;
        }
        let url = ctx.url.to_string();
        let Some(price) = self
            .shared
            .prepaid
            .read(|p| {
                p.get(&url)
                    .filter(|v| v.channel_id == id && spent > v.spent)
                    .map(|v| spent - v.spent)
            })
            .or(quoted)
            .filter(|&p| p > 0)
        else {
            return;
        };
        map_put(
            &self.shared.prepaid,
            url,
            PrepaidVoucher {
                challenge: c.clone(),
                channel_id: id.clone(),
                spent,
                price,
            },
        );
        self.top_up_ahead(ctx, c, &id, price);
    }

    pub(crate) async fn restore(&self, challenge: &Challenge) -> Result<bool, Fault> {
        validate_for_session(challenge)?;
        let chain_id = resolve_chain_id(challenge);
        let escrow = resolve_escrow(challenge, chain_id)?;
        if !is_precompile_escrow(escrow) {
            return Ok(false);
        }
        let req = sess_req(challenge)?;
        let (payee, op, tok) = Self::payment_route(&req)?;
        let key = Self::scope_key(payee, tok, escrow, chain_id);
        if map_get(&self.shared.channels, &key).is_some() {
            return Ok(true);
        }
        let Some((entry, _)) = self
            .restore_precompile_channel(
                &key,
                self.scope(payee, op, tok, escrow, chain_id),
                req.session_snapshot().as_ref(),
                req.parse_amount()?,
            )
            .await?
        else {
            return Ok(false);
        };
        self.track(&key, &entry);
        Ok(true)
    }

    pub(crate) fn restored_channel_id(&self, challenge: &Challenge) -> Option<String> {
        let (key, _) = ch_key(challenge).ok()?;
        map_get(&self.shared.channels, &key)
            .filter(|e| e.opened)
            .map(|e| e.id())
    }

    pub(crate) fn prime_prepaid(&self, url: &str, challenge: &Challenge) -> bool {
        if self.prepaid_requests == 0 {
            return false;
        }
        let Ok(req) = challenge.request.decode::<SessionRequest>() else {
            return false;
        };
        let Some(snap) = req.session_snapshot() else {
            return false;
        };
        let (Ok(spent), Ok(price), Ok(id)) = (
            snap.spent.parse(),
            req.parse_amount(),
            parse_hash(&snap.channel_id),
        ) else {
            return false;
        };
        let cid = hash_text(&id);
        if self.restored_channel_id(challenge).as_deref() != Some(cid.as_str())
            || self.bind_origin(url).is_err()
        {
            return false;
        }
        self.shared
            .spend
            .update(|l| l.channels.insert(cid.clone(), spent).map(drop));
        map_put(
            &self.shared.prepaid,
            url.to_owned(),
            PrepaidVoucher {
                challenge: challenge.clone(),
                channel_id: cid,
                spent,
                price,
            },
        );
        true
    }

    fn sign_voucher(
        &self,
        close: bool,
        id: &Hash,
        amount: u128,
        chain_id: u64,
    ) -> Result<String, Fault> {
        let hash = signing_hash(close, id, amount, RESERVE, chain_id)?;
        let label = if close {
            "close authorization"
        } else {
            "precompile voucher"
        };
        let sig = self
            .voucher_key
            .as_ref()
            .unwrap_or(&self.signer)
            .sign_hash(&hash)
            .map_err(|e| Fault::Internal(format!("failed to sign {label}: {e}")))?;
        Ok(hex::encode_prefixed(sig.to_bytes()))
    }

    fn voucher_payload(
        &self,
        d: ChannelDescriptor,
        amount: u128,
        chain_id: u64,
    ) -> Result<Payload, Fault> {
        let id = wire_channel_id(&d, RESERVE, chain_id)?;
        Ok(Payload::Voucher {
            channel_id: hash_text(&id),
            descriptor: Some(d),
            cumulative_amount: amount.to_string(),
            signature: self.sign_voucher(false, &id, amount, chain_id)?,
        })
    }

    async fn voucher_credential_for_challenge(
        &self,
        c: &Challenge,
        id: &str,
        required: impl Fn(u128) -> Option<u128>,
    ) -> Result<Credential, Fault> {
        loop {
            let (key, mut e) = self.lookup_channel(c, id, false)?;
            self.merge_stored_channel(&key, &mut e).await?;
            let base = e.cumulative_amount;
            let req = required(base).ok_or_else(|| cfg("session cumulative amount overflowed"))?;
            if req > base && self.is_pending_open(id) {
                return Err(cfg(
                    "pending channel open requires settlement reconciliation before another payment",
                ));
            }
            e.cumulative_amount = base.max(req);
            if e.cumulative_amount > e.deposit {
                return Err(cfg("voucher cumulative amount exceeds channel deposit"));
            }
            if !is_precompile_escrow(e.escrow_contract) {
                return Err(cfg(
                    "Tempo access keys require the native TIP-1034 precompile",
                ));
            }
            let payload =
                self.voucher_payload(e.descriptor.clone(), e.cumulative_amount, e.chain_id)?;
            if !self
                .commit_or_reserve(&key, &e, base, e.cumulative_amount != base)
                .await?
            {
                continue;
            }
            return make_cred(c, &payload, e.chain_id, self.payer());
        }
    }

    async fn build_signed_tx(
        &self,
        mut calls: Vec<Call>,
        input: Vec<u8>,
        chain_id: u64,
        fee_token: Address,
        fee_payer: bool,
        valid_after: Option<u64>,
    ) -> Result<(Hash, String, Option<u64>), Fault> {
        calls.push(Call {
            to: RESERVE,
            value: U256::ZERO,
            input,
        });
        let gas_price = tx::gas_price(&self.rpc)
            .await
            .map_err(|e| Fault::http(format!("failed to get gas price: {e}")))?;
        let valid_before = Some(unix_now().saturating_add(25));
        let key_authorization =
            resolve_key_authorization(&self.rpc, &self.signing_mode, self.signer.address()).await?;
        let mut opts = TempoTxOptions {
            calls,
            chain_id,
            fee_token,
            nonce: 0,
            nonce_key: U256::MAX,
            gas_limit: SESSION_GAS_LIMIT,
            max_fee_per_gas: gas_price,
            max_priority_fee_per_gas: gas_price,
            fee_payer,
            valid_before,
            key_authorization,
        };
        let payer = self.payer();
        if !fee_payer {
            let req = TempoTransactionRequest {
                from: Some(payer),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                nonce: Some(0),
                chain_id: Some(chain_id),
                fee_token: Some(fee_token),
                nonce_key: Some(U256::MAX),
                calls: opts.calls.clone(),
                key_type: Some(self.signer.signature_type()),
                key_id: matches!(self.signing_mode, TempoSigningMode::Keychain { .. })
                    .then(|| self.signer.address()),
                key_authorization: opts.key_authorization.clone(),
                valid_before: valid_before.filter(|&v| v != 0),
                valid_after,
                ..TempoTransactionRequest::default()
            };
            opts.gas_limit = tx::estimate_gas(&self.rpc, req).await?;
        }
        let mut unsigned = build_tempo_tx(opts);
        if valid_after.is_some() {
            unsigned.valid_after = valid_after;
        }
        let mut preimage = unsigned.encode_for_signing();
        preimage.extend_from_slice(payer.as_bytes());
        let nonce_hash = keccak256(preimage);
        let bytes = if fee_payer {
            sign_and_encode_fee_payer_envelope_primitive_async(
                unsigned,
                &self.signer,
                &self.signing_mode,
            )
            .await?
        } else {
            sign_and_encode_primitive_async(unsigned, &self.signer, &self.signing_mode).await?
        };
        Ok((nonce_hash, hex::encode_prefixed(bytes), valid_before))
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_payload(
        &self,
        prefix_calls: Vec<Call>,
        operator: Address,
        payee: Address,
        currency: Address,
        fee_token: Address,
        deposit: u128,
        initial_amount: u128,
        chain_id: u64,
        fee_payer: bool,
    ) -> Result<(ChannelEntry, Payload, Option<u64>), Fault> {
        precompile_amount(deposit, "deposit")?;
        precompile_amount(initial_amount, "initial_amount")?;
        let (payer, auth) = (self.payer(), self.voucher_signer());
        let salt = random_hash()?;
        let input = channel::open_call(payee, operator, currency, deposit, salt, auth)?;
        let (expiring_nonce_hash, transaction, valid_before) = self
            .build_signed_tx(prefix_calls, input, chain_id, fee_token, fee_payer, None)
            .await?;
        let desc = Descriptor {
            payer,
            payee,
            operator,
            token: currency,
            salt,
            authorized_signer: auth,
            expiring_nonce_hash,
        };
        let channel_id = desc.channel_id(RESERVE, chain_id);
        let signature = self.sign_voucher(false, &channel_id, initial_amount, chain_id)?;
        let descriptor = desc.to_wire();
        let entry = ChannelEntry {
            channel_id,
            cumulative_amount: initial_amount,
            deposit,
            descriptor: descriptor.clone(),
            settlement_route: None,
            escrow_contract: RESERVE,
            chain_id,
            opened: true,
        };
        let payload = Payload::Open {
            payload_type: TRANSACTION.to_owned(),
            channel_id: hash_text(&channel_id),
            transaction,
            descriptor: Some(descriptor),
            authorized_signer: Some(auth.to_string()),
            cumulative_amount: initial_amount.to_string(),
            signature,
        };
        Ok((entry, payload, valid_before))
    }

    async fn acquire_funding_unless(
        &self,
        key: &str,
        c: &Challenge,
        mut done: impl FnMut() -> bool,
    ) -> Result<Option<Funding>, Fault> {
        loop {
            if done() {
                return Ok(None);
            }
            if let Some(f) = self.fund(key, c).await? {
                return Ok((!done()).then_some(f));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn top_up_in_background(
        &self,
        client: &Client,
        url: &str,
        headers: HeaderMap,
        c: &Challenge,
        id: &str,
        size: (u128, u128),
        reserve: u128,
    ) -> Result<(), Fault> {
        let Some(key) = map_get(&self.shared.channel_keys, id) else {
            return Ok(());
        };
        let Some(funding) = self
            .acquire_funding_unless(&key, c, || {
                map_get(&self.shared.channels, &key)
                    .filter(|e| e.id() == id)
                    .is_none_or(|e| e.deposit.saturating_sub(e.cumulative_amount) >= reserve)
            })
            .await?
        else {
            return Ok(());
        };
        let prepared = self.prepare_sized_top_up(headers, c, id, size).await?;
        self.submit_top_up(client, url, c, &prepared).await?;
        let previous = self.shared.channels.update(|ch| {
            let e = ch.get_mut(&prepared.key).filter(|e| e.id() == id)?;
            let prev = e.deposit;
            e.deposit = e.deposit.max(prepared.new_deposit);
            Some(prev)
        });
        drop(funding);
        self.record_top_up(url, &prepared, previous).await
    }

    async fn prepare_top_up(
        &self,
        headers: HeaderMap,
        c: &Challenge,
        id: &str,
        additional: u128,
    ) -> Result<PreparedTopUp, Fault> {
        check_header(c)?;
        if additional == 0 {
            return Err(cfg("top-up amount must be greater than zero"));
        }
        let (key, mut e) = self.lookup_channel(c, id, false)?;
        if !is_precompile_escrow(e.escrow_contract) {
            return Err(cfg(
                "automatic top-up requires the native TIP-1034 precompile",
            ));
        }
        if self
            .shared
            .uncertain_top_ups
            .read(|u| u.contains(&e.channel_id))
        {
            return Err(cfg(
                "session funding outcome is unknown; reconcile the pending payment before another top-up",
            ));
        }
        if let Some(s) = self.store_get(&key).await? {
            if s.channel_id != e.channel_id {
                return Err(cfg("stored channel no longer matches top-up"));
            }
            e.deposit = e.deposit.max(s.deposit);
            e.cumulative_amount = e.cumulative_amount.max(s.cumulative_amount);
        }
        e.deposit = e.deposit.max(
            read_channel_state(&self.rpc, &e.channel_id, None)
                .await?
                .deposit,
        );
        let new_deposit = e
            .deposit
            .checked_add(additional)
            .ok_or_else(|| cfg("channel deposit overflowed"))?;
        let req = sess_req(c)?;
        let payer = self.payer();
        let currency: Address = parse_cfg("TIP-1034 descriptor token", &e.descriptor.token)?;
        self.wallet_deposit(currency, additional, additional)
            .await?;
        let (prefix_calls, route) = self.autoswap_calls(payer, currency, additional).await?;
        let fee_token = self.session_fee_token(&req, currency, route.as_ref())?;
        precompile_amount(additional, "additional_deposit")?;
        let typed = Descriptor::from_wire(&e.descriptor)?;
        let input = channel::top_up_call(typed, additional)?;
        let (_, transaction, _) = self
            .build_signed_tx(
                prefix_calls,
                input,
                e.chain_id,
                fee_token,
                req.fee_payer(),
                random_past_valid_after()?,
            )
            .await?;
        let cid = typed.channel_id(RESERVE, e.chain_id);
        let payload = Payload::TopUp {
            payload_type: TRANSACTION.to_owned(),
            channel_id: hash_text(&cid),
            transaction,
            descriptor: Some(e.descriptor.clone()),
            additional_deposit: additional.to_string(),
        };
        let credential = make_cred(c, &payload, e.chain_id, payer)?;
        let mut headers = management_headers(headers);
        if !headers.contains_key(ACCEPT_PAYMENT_HEADER)
            && let Ok(v) = HeaderValue::from_str(SESSION_ACCEPT_PAYMENT)
        {
            headers.insert(ACCEPT_PAYMENT_HEADER, v);
        }
        headers.insert(
            cred_header(c),
            auth_val(&credential, "invalid top-up authorization header")?,
        );
        Ok(PreparedTopUp {
            key,
            channel_id: e.channel_id,
            chain_id: e.chain_id,
            cumulative_amount: e.cumulative_amount,
            credential,
            headers,
            new_deposit,
        })
    }

    async fn submit_top_up(
        &self,
        client: &Client,
        url: &str,
        c: &Challenge,
        p: &PreparedTopUp,
    ) -> Result<Option<Receipt>, Fault> {
        let mut headers = p.headers.clone();
        let mut res = self
            .send_req(
                client.post(url).headers(headers.clone()),
                "top-up POST failed",
                Some(p.channel_id),
            )
            .await?;
        if let Some(fresh) = self.refreshed_challenge_for(&res, &p.key, p.chain_id) {
            let (fk, fc) = ch_key(&fresh)?;
            if fk != p.key || fc != p.chain_id {
                return Err(cfg("top-up route challenge does not match active session"));
            }
            let refreshed = fresh
                .request
                .decode::<SessionRequest>()
                .map_err(|e| cfg(format!("failed to decode refreshed session request: {e}")))?;
            if sess_req(c)?.fee_payer() != refreshed.fee_payer() {
                return Err(cfg("top-up route changed fee-payer signing mode"));
            }
            check_header(&fresh)?;
            let mut cred = p.credential.clone();
            cred.challenge = fresh.to_echo();
            headers.remove(cred_header(c));
            headers.insert(
                cred_header(&fresh),
                auth_val(&cred, "invalid refreshed top-up authorization header")?,
            );
            res = self
                .send_req(
                    client.post(url).headers(headers),
                    "refreshed top-up POST failed",
                    Some(p.channel_id),
                )
                .await?;
        }
        let status = res.status();
        let receipt = response_receipt(&res);
        if !status.is_success() {
            let body = self.management_body(res).await;
            if status.is_server_error() {
                self.mark_uncertain(p.channel_id);
                return Err(Fault::SessionOutcomeUnknown {
                    context: format!("top-up POST returned {status}: {body}"),
                });
            }
            return Err(Fault::http(format!(
                "top-up POST returned {status}: {body}"
            )));
        }
        Ok(receipt)
    }

    async fn record_top_up(
        &self,
        url: &str,
        p: &PreparedTopUp,
        prev: Option<u128>,
    ) -> Result<(), Fault> {
        let mut e =
            map_get(&self.shared.channels, &p.key).ok_or_else(|| cfg("channel not found"))?;
        let prev = prev.unwrap_or(e.deposit).min(e.deposit);
        e.deposit = e.deposit.max(p.new_deposit);
        let amount = p.new_deposit.saturating_sub(prev);
        e.cumulative_amount = e.cumulative_amount.max(p.cumulative_amount);
        e.opened = true;
        self.persist_channel(&e).await?;
        self.track_raised(&p.key, &e);
        if amount > 0 {
            self.report_deposit(url, &e, amount, false);
        }
        Ok(())
    }

    async fn management_body(&self, res: Response) -> String {
        timeout(self.management_timeout, res.text())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    async fn post_credential(
        &self,
        client: &Client,
        url: &str,
        c: &Challenge,
        cred: &Credential,
        ctx: &str,
    ) -> Result<Response, Fault> {
        check_header(c)?;
        let req = client
            .post(url)
            .header(ACCEPT_PAYMENT_HEADER, SESSION_ACCEPT_PAYMENT)
            .header(cred_header(c), cred.authorization()?);
        self.send_req(req, ctx, None).await
    }

    fn refreshed_challenge_for(
        &self,
        res: &Response,
        key: &str,
        chain_id: u64,
    ) -> Option<Challenge> {
        (res.status() == StatusCode::PAYMENT_REQUIRED)
            .then(|| {
                select_session_challenge(
                    &protocol::response_challenges(res.headers()),
                    key,
                    chain_id,
                )
            })
            .flatten()
    }

    async fn post_voucher(
        &self,
        client: &Client,
        url: &str,
        c: &Challenge,
        id: &str,
        req: u128,
    ) -> Result<Response, Fault> {
        check_header(c)?;
        let cred = self
            .voucher_credential_for_challenge(c, id, |_| Some(req))
            .await?;
        self.post_credential(client, url, c, &cred, "voucher POST failed")
            .await
    }

    pub(crate) async fn send_voucher(
        &self,
        client: &Client,
        url: &str,
        channel_id: &str,
        required: u128,
    ) -> Result<(), Fault> {
        self.bind_origin(url)?;
        let c = self
            .shared
            .last_challenge
            .read(Clone::clone)
            .ok_or_else(|| cfg("no challenge available for voucher"))?;
        let mut res = self
            .post_voucher(client, url, &c, channel_id, required)
            .await?;
        let (exp_key, exp_chain) = ch_key(&c)?;
        let refreshed = self.refreshed_challenge_for(&res, &exp_key, exp_chain);
        if let Some(r) = &refreshed {
            res = self
                .post_voucher(client, url, r, channel_id, required)
                .await?;
        }
        if !res.status().is_success() {
            return Err(Fault::http(format!(
                "voucher POST returned status {}",
                res.status()
            )));
        }
        if let Some(r) = refreshed {
            self.shared.last_challenge.set(Some(r.clone()));
            map_put(&self.shared.channel_challenges, exp_key, r);
        }
        Ok(())
    }

    async fn save_server_spent(&self, id: &str) {
        let (Ok(hash), Some(key)) = (parse_hash(id), map_get(&self.shared.channel_keys, id)) else {
            return;
        };
        if let Some(spent) = self.shared.spend.read(|l| l.channels.get(id).copied()) {
            let _ = self
                .channel_store
                .set_server_spent(&key, &hash, spent)
                .await;
        }
    }

    pub(crate) async fn acknowledge_accepted(
        &self,
        channel_id: &str,
        accepted: u128,
    ) -> Result<bool, Fault> {
        let id = parse_hash(channel_id)
            .map(|h| hash_text(&h))
            .map_err(|_| cfg("invalid session channel ID"))?;
        if !self.is_pending_open(&id) {
            return Ok(false);
        }
        let Some(entry) = self
            .channel_by_id(&id)
            .filter(|e| accepted >= e.cumulative_amount)
        else {
            return Ok(false);
        };
        self.commit_referenced_open(&id);
        self.persist_channel(&entry).await?;
        Ok(true)
    }

    async fn probe_session_challenge(
        &self,
        client: &Client,
        url: &str,
        key: &str,
        chain_id: u64,
    ) -> Result<Option<Challenge>, Fault> {
        let req = client
            .post(url)
            .header(ACCEPT_PAYMENT_HEADER, SESSION_ACCEPT_PAYMENT);
        let res = self.send_req(req, "close probe failed", None).await?;
        Ok(self.refreshed_challenge_for(&res, key, chain_id))
    }

    async fn post_close(
        &self,
        client: &Client,
        url: &str,
        c: &Challenge,
        id: &str,
    ) -> Result<Response, Fault> {
        check_header(c)?;
        let (key, mut e) = self.lookup_channel(c, id, true)?;
        self.merge_stored_channel(&key, &mut e).await?;
        if !is_precompile_escrow(e.escrow_contract) {
            return Err(cfg(
                "Tempo access keys require the native TIP-1034 precompile",
            ));
        }
        if wire_channel_id(&e.descriptor, RESERVE, e.chain_id)? != e.channel_id {
            return Err(cfg("TIP-1034 close descriptor does not match channel_id"));
        }
        let payload = Payload::Close {
            channel_id: e.id(),
            descriptor: Some(e.descriptor),
            cumulative_amount: e.cumulative_amount.to_string(),
            signature: self.sign_voucher(false, &e.channel_id, e.cumulative_amount, e.chain_id)?,
            close_signature: Some(self.sign_voucher(
                true,
                &e.channel_id,
                e.cumulative_amount,
                e.chain_id,
            )?),
        };
        let cred = make_cred(c, &payload, e.chain_id, self.payer())?;
        self.post_credential(client, url, c, &cred, "close request failed")
            .await
    }

    async fn close_entry(
        &self,
        client: &Client,
        url: &str,
        key: &str,
        e: &ChannelEntry,
    ) -> Result<Option<Receipt>, Fault> {
        let cached = map_get(&self.shared.channel_challenges, key).or_else(|| {
            self.shared
                .last_challenge
                .read(Clone::clone)
                .filter(|c| ch_key(c).is_ok_and(|(k, chain)| k == key && chain == e.chain_id))
        });
        let Some(c) = (match cached {
            Some(c) => Some(c),
            None => {
                self.probe_session_challenge(client, url, key, e.chain_id)
                    .await?
            }
        }) else {
            return Ok(None);
        };
        let cid = e.id();
        let mut res = self.post_close(client, url, &c, &cid).await?;
        let refreshed = match self.refreshed_challenge_for(&res, key, e.chain_id) {
            Some(r) => Some(r),
            None if res.status() == StatusCode::BAD_REQUEST && c.digest.is_some() => {
                self.probe_session_challenge(client, url, key, e.chain_id)
                    .await?
            }
            None => None,
        };
        if let Some(r) = refreshed {
            res = self.post_close(client, url, &r, &cid).await?;
        }
        let status = res.status();
        let receipt = response_receipt(&res);
        if !status.is_success()
            && !(status == StatusCode::GONE && is_precompile_escrow(e.escrow_contract))
        {
            let body = self.management_body(res).await;
            return Err(Fault::http(format!(
                "close request returned {status}: {body}"
            )));
        }
        self.shared
            .prepaid
            .update(|p| p.retain(|_, v| v.channel_id != cid));
        if is_precompile_escrow(e.escrow_contract)
            && read_channel_state(&self.rpc, &e.channel_id, None)
                .await
                .is_ok_and(|s| s.deposit == 0)
        {
            self.channel_store
                .delete(&Self::stored_entry(e, None).key())
                .await?;
            self.forget(key, &cid);
            self.shared
                .uncertain_top_ups
                .update(|u| u.remove(&e.channel_id));
            self.shared
                .spend
                .update(|l| l.channels.remove(&cid).map(drop));
        }
        Ok(receipt)
    }

    pub async fn close(&self, client: &Client, url: &str) -> Result<Option<Receipt>, Fault> {
        Box::pin(async move {
            self.bind_origin(url)?;
            let mut opened: Vec<(String, ChannelEntry)> = self.shared.channels.read(|ch| {
                ch.iter()
                    .filter(|(_, e)| e.opened)
                    .map(|(k, e)| (k.clone(), e.clone()))
                    .collect()
            });
            opened.sort_by(|(a, _), (b, _)| a.cmp(b));
            let mut last = None;
            for (key, entry) in opened {
                if let Some(r) = self.close_entry(client, url, &key, &entry).await? {
                    last = Some(r);
                }
            }
            Ok(last)
        })
        .await
    }

    async fn fund(&self, key: &str, c: &Challenge) -> Result<Option<Funding>, Fault> {
        let done = Arc::new(Signal::new());
        let running = self.shared.funding.update(|f| match f.get(key) {
            Some(r) => Some(r.clone()),
            None => {
                f.insert(key.to_owned(), done.clone());
                None
            }
        });
        let Some(running) = running else {
            return Ok(Some(Funding {
                shared: self.shared.clone(),
                key: key.to_owned(),
                done,
            }));
        };
        let Some(expires) = c.expires_at() else {
            running.wait().await;
            return Ok(None);
        };
        let rem = u64::try_from(expires - protocol::now_seconds()).unwrap_or(0);
        timeout(Duration::from_secs(rem), running.wait())
            .await
            .map(|()| None)
            .map_err(|_| Fault::Expired(c.expires.clone()))
    }

    pub(crate) async fn pay(&self, challenge: &Challenge) -> Result<Credential, Fault> {
        self.payment_credential(challenge, None).await
    }

    async fn payment_credential(
        &self,
        c: &Challenge,
        top_up: Option<TopUpRoute<'_>>,
    ) -> Result<Credential, Fault> {
        validate_for_session(c)?;
        let (key, _) = ch_key(c)?;
        let cred = self.payment_credential_inner(c, top_up).await?;
        self.shared.last_challenge.set(Some(c.clone()));
        map_put(&self.shared.channel_challenges, key, c.clone());
        map_put(
            &self.shared.issued,
            c.id.clone(),
            Payload::channel_id(&cred.payload),
        );
        Ok(cred)
    }

    async fn existing_channel(
        &self,
        key: &str,
        scope: RecoveryScope,
        req: &SessionRequest,
        req_amount: u128,
    ) -> Result<Option<(ChannelEntry, bool)>, Fault> {
        let mut existing = map_get(&self.shared.channels, key).map(|e| (e, false));
        if let Some((e, _)) = existing.as_mut() {
            self.merge_stored_channel(key, e).await?;
        }
        if let Some((e, _)) = &existing
            && let Some(vb) = map_get(&self.shared.pending_opens, &e.id())
                .and_then(|p| p.payload)
                .and_then(|(_, vb)| vb)
            && unix_now() > vb
            && self.reconcile_expired_open(key, e, vb).await?
        {
            existing = None;
        }
        let snap = req.session_snapshot();
        let rec_pending = snap.is_some()
            && existing
                .as_ref()
                .is_some_and(|(e, _)| self.is_pending_open(&e.id()));
        if let (true, Some(snap), Some((e, _))) = (rec_pending, snap.as_ref(), existing.as_ref()) {
            if parse_hash(&snap.channel_id).ok() != Some(e.channel_id) {
                return Err(cfg("snapshot does not match pending channel"));
            }
            if !can_sign_descriptor(&snap.descriptor, scope.payer, scope.authorized_signer)? {
                return Err(cfg("pending channel snapshot does not match the signer"));
            }
            existing = None;
        }
        if existing.is_none() {
            existing = self
                .restore_precompile_channel(key, scope, snap.as_ref(), req_amount)
                .await?;
            if let Some((e, _)) = &existing {
                self.track(key, e);
                if rec_pending {
                    self.commit_referenced_open(&e.id());
                }
            }
        }
        if rec_pending && existing.is_none() {
            return Err(cfg("pending channel open could not be reconciled"));
        }
        Ok(existing)
    }

    async fn pending_retry(
        &self,
        key: &str,
        e: &mut ChannelEntry,
        includes_request: bool,
        amount: u128,
    ) -> Result<Option<Payload>, Fault> {
        let id = e.id();
        let mut pending = self.is_pending_open(&id);
        if pending && !includes_request {
            let st = read_channel_state(&self.rpc, &e.channel_id, None)
                .await
                .map_err(|_| Fault::SessionOutcomeUnknown {
                    context: "pending opening funding could not be reconciled".into(),
                })?;
            if st.deposit != 0 || st.settled != 0 || st.close_requested_at != 0 {
                self.settle_pending_payload(&id);
            }
            if st.settled != 0 && st.settled >= e.cumulative_amount {
                self.commit_referenced_open(&id);
                self.persist_channel(e).await?;
                pending = false;
            }
        }
        if !pending {
            return Ok(None);
        }
        let Some(mut payload) = map_get(&self.shared.pending_opens, &id)
            .and_then(|p| p.payload)
            .map(|(p, _)| p)
        else {
            return Ok(None);
        };
        if amount > e.cumulative_amount {
            if amount > e.deposit {
                return Err(Fault::SessionOutcomeUnknown {
                    context: "pending channel open deposit is below request amount".into(),
                });
            }
            if let Payload::Open {
                cumulative_amount,
                signature,
                ..
            } = &mut payload
            {
                *cumulative_amount = amount.to_string();
                *signature = self.sign_voucher(false, &e.channel_id, amount, e.chain_id)?;
                e.cumulative_amount = amount;
                self.persist_channel(e).await?;
                self.track_raised(key, e);
                self.shared.pending_opens.update(|opens| {
                    if let Some(open) = opens.get_mut(&id)
                        && let Some((stored, _)) = open.payload.as_mut()
                    {
                        *stored = payload.clone();
                    }
                });
            }
        }
        Ok(Some(payload))
    }

    #[allow(clippy::too_many_arguments)]
    async fn pay_existing(
        &self,
        c: &Challenge,
        key: &str,
        mut e: ChannelEntry,
        includes_request: bool,
        req: &SessionRequest,
        amount: u128,
        chain_id: u64,
        top_up: Option<TopUpRoute<'_>>,
    ) -> Result<Credential, Fault> {
        let payer = self.payer();
        if let Some(p) = self
            .pending_retry(key, &mut e, includes_request, amount)
            .await?
        {
            return make_cred(c, &p, chain_id, payer);
        }
        let advances = !includes_request && !self.is_pending_open(&e.id());
        loop {
            let base = e.cumulative_amount;
            if advances {
                e.cumulative_amount = base
                    .checked_add(amount)
                    .ok_or_else(|| cfg("session cumulative amount overflowed"))?;
            }
            if e.cumulative_amount > e.deposit {
                let top_up = top_up
                    .as_ref()
                    .ok_or_else(|| cfg("session cumulative amount exceeds channel deposit"))?;
                self.cover(c, key, &mut e, req, top_up).await?;
            }
            let payload =
                self.voucher_payload(e.descriptor.clone(), e.cumulative_amount, chain_id)?;
            if !self.commit_or_reserve(key, &e, base, advances).await? {
                e = map_get(&self.shared.channels, key)
                    .filter(|cur| cur.channel_id == e.channel_id)
                    .ok_or_else(|| cfg("channel changed during payment"))?;
                self.merge_stored_channel(key, &mut e).await?;
                continue;
            }
            return make_cred(c, &payload, chain_id, payer);
        }
    }

    async fn cover(
        &self,
        c: &Challenge,
        key: &str,
        e: &mut ChannelEntry,
        req: &SessionRequest,
        top_up: &TopUpRoute<'_>,
    ) -> Result<(), Fault> {
        let Some(_funding) = self
            .acquire_funding_unless(key, c, || {
                if let Some(cur) =
                    map_get(&self.shared.channels, key).filter(|x| x.channel_id == e.channel_id)
                {
                    e.deposit = e.deposit.max(cur.deposit);
                }
                e.cumulative_amount <= e.deposit
            })
            .await?
        else {
            return Ok(());
        };
        let currency: Address = parse_cfg("descriptor token", &e.descriptor.token)?;
        let size = compute_required_top_up(
            e.cumulative_amount,
            e.deposit,
            req.suggested_deposit.as_deref(),
            self.top_up_amount,
            self.max_deposit,
            self.key_token_limit(currency),
        )?
        .ok_or_else(|| cfg("session top-up amount underflowed"))?;
        let cid = e.id();
        let (url, prepared) = match top_up {
            TopUpRoute::Http {
                client,
                url,
                headers,
            } => {
                let p = self
                    .prepare_sized_top_up(headers.clone(), c, &cid, size)
                    .await?;
                self.submit_top_up(client, url, c, &p).await?;
                (*url, p)
            }
            TopUpRoute::Management { transport, url } => {
                let p = self
                    .prepare_sized_top_up(HeaderMap::new(), c, &cid, size)
                    .await?;
                let Ok(res) =
                    timeout(self.management_timeout, transport.send(c, &p.credential)).await
                else {
                    self.mark_uncertain(p.channel_id);
                    return Err(Fault::SessionOutcomeUnknown {
                        context: "top-up request failed: session management request timed out"
                            .into(),
                    });
                };
                res.map_err(|err| match err {
                    Fault::Http(_) => {
                        self.mark_uncertain(p.channel_id);
                        Fault::SessionOutcomeUnknown {
                            context: "top-up management call failed".into(),
                        }
                    }
                    other => other,
                })?;
                (*url, p)
            }
        };
        self.record_top_up(url, &prepared, None).await?;
        e.deposit = map_get(&self.shared.channels, key)
            .ok_or_else(|| cfg("channel disappeared after top-up"))?
            .deposit;
        Ok(())
    }

    async fn payment_credential_inner(
        &self,
        c: &Challenge,
        top_up: Option<TopUpRoute<'_>>,
    ) -> Result<Credential, Fault> {
        validate_for_session(c)?;
        let chain_id = resolve_chain_id(c);
        let escrow = resolve_escrow(c, chain_id)?;
        let req = sess_req(c)?;
        let (payee, op, currency) = Self::payment_route(&req)?;
        let amount = req.parse_amount()?;
        if !is_precompile_escrow(escrow) {
            return Err(cfg(
                "Tempo access keys require the native TIP-1034 precompile",
            ));
        }
        let key = Self::scope_key(payee, currency, escrow, chain_id);
        let scope = self.scope(payee, op, currency, escrow, chain_id);
        let mut funding = None;
        loop {
            if let Some((e, inc)) = self
                .existing_channel(&key, scope, &req, amount)
                .await?
                .filter(|(e, _)| e.opened)
            {
                drop(funding);
                return self
                    .pay_existing(c, &key, e, inc, &req, amount, chain_id, top_up)
                    .await;
            }
            if funding.is_some() {
                break;
            }
            funding = self.fund(&key, c).await?;
        }
        let deposit = resolve_deposit_amount(
            req.suggested_deposit.as_deref(),
            self.default_deposit,
            self.max_deposit,
            self.key_token_limit(currency),
        )?;
        let deposit = self.wallet_deposit(currency, deposit, amount).await?;
        if deposit < amount {
            return Err(cfg(format!(
                "opening deposit {deposit} below request amount {amount}"
            )));
        }
        let payer = self.payer();
        let (prefix_calls, route) = self.autoswap_calls(payer, currency, deposit).await?;
        let fee_token = self.session_fee_token(&req, currency, route.as_ref())?;
        let (entry, payload, valid_before) = self
            .open_payload(
                prefix_calls,
                op,
                payee,
                currency,
                fee_token,
                deposit,
                amount,
                chain_id,
                req.fee_payer(),
            )
            .await?;
        let id = entry.id();
        map_put(
            &self.shared.pending_opens,
            id.clone(),
            PendingOpen {
                payload: Some((payload.clone(), valid_before)),
                challenge_id: c.id.clone(),
                store_key: Self::store_key(&entry),
            },
        );
        if let Err(err) = self.persist_channel(&entry).await {
            map_del(&self.shared.pending_opens, &id);
            return Err(err);
        }
        self.track(&key, &entry);
        drop(funding);
        make_cred(c, &payload, chain_id, payer)
    }

    async fn invalidate_credential(&self, c: &Challenge, cred: &Credential) -> Result<(), Fault> {
        let Some(cid) = Payload::channel_id(&cred.payload) else {
            return Ok(());
        };
        let entry = self
            .shared
            .channels
            .read(|ch| ch.values().find(|e| e.id() == cid).cloned());
        if let Some(e) = entry.filter(|e| is_precompile_escrow(e.escrow_contract))
            && read_channel_state(&self.rpc, &e.channel_id, None)
                .await?
                .deposit
                != 0
        {
            return Err(cfg(
                "server rejected a funded channel; retained descriptor for recovery",
            ));
        }
        let pending = map_get(&self.shared.pending_opens, &cid);
        if pending.as_ref().is_some_and(|p| p.challenge_id != c.id) {
            return Ok(());
        }
        let p_key = pending
            .and_then(|_| map_del(&self.shared.pending_opens, &cid))
            .and_then(|p| p.store_key);
        let r_key = map_del(&self.shared.channel_keys, &cid).and_then(|rk| {
            self.shared
                .channels
                .update(|ch| {
                    ch.get(&rk)
                        .is_some_and(|e| e.id() == cid)
                        .then(|| ch.remove(&rk))
                        .flatten()
                })
                .and_then(|e| Self::store_key(&e))
        });
        if let Some(sk) = p_key.or(r_key) {
            self.channel_store.delete(&sk).await?;
        }
        Ok(())
    }
}

impl PaymentProvider for SessionProvider {
    fn supports(&self, method: &str, intent: &str) -> bool {
        method == METHOD_NAME && intent == INTENT_SESSION
    }

    fn select_challenge<'a>(&self, challenges: &[&'a Challenge]) -> Option<&'a Challenge> {
        challenges.first().copied()
    }

    async fn pay_with_context(
        &self,
        challenge: &Challenge,
        ctx: PaymentContext,
    ) -> Result<Credential, Fault> {
        let url = ctx.url.to_string();
        let Some(client) = ctx.http_client else {
            if http_origin(&url).is_some() {
                self.bind_origin(&url)?;
            }
            return self.pay(challenge).await;
        };
        self.bind_origin(&url)?;
        self.payment_credential(
            challenge,
            Some(TopUpRoute::Http {
                client: &client,
                url: &url,
                headers: ctx.headers,
            }),
        )
        .await
    }

    async fn pay_with_management(
        &self,
        challenge: &Challenge,
        ctx: PaymentContext,
        transport: &dyn ManagementTransport,
    ) -> Result<Credential, Fault> {
        let url = ctx.url.to_string();
        if http_origin(&url).is_some() {
            self.bind_origin(&url)?;
        }
        self.payment_credential(
            challenge,
            Some(TopUpRoute::Management {
                transport,
                url: &url,
            }),
        )
        .await
    }

    async fn commit_payment(&self, c: &Challenge, cred: &Credential) -> Result<(), Fault> {
        map_del(&self.shared.issued, &c.id);
        if let Some(id) = Payload::channel_id(&cred.payload) {
            if let Some(e) = self
                .channel_by_id(&id)
                .filter(|e| is_precompile_escrow(e.escrow_contract))
            {
                self.store_set(&Self::stored_entry(&e, None)).await?;
                self.save_server_spent(&id).await;
            }
            self.commit_referenced_open(&id);
        }
        Ok(())
    }

    async fn rollback_payment(&self, c: &Challenge, cred: &Credential) -> Result<(), Fault> {
        map_del(&self.shared.issued, &c.id);
        if let Some(id) = Payload::channel_id(&cred.payload)
            && map_get(&self.shared.pending_opens, &id).is_some_and(|p| p.challenge_id == c.id)
        {
            self.invalidate_credential(c, cred).await?;
        }
        Ok(())
    }

    async fn invalidate_payment(&self, c: &Challenge, cred: &Credential) -> Result<(), Fault> {
        map_del(&self.shared.issued, &c.id);
        self.invalidate_credential(c, cred).await
    }

    fn abandon_payment(&self, c: &Challenge, _cred: &Credential) {
        map_del(&self.shared.issued, &c.id);
    }

    async fn prepaid_credential(&self, ctx: PaymentContext) -> Option<(Challenge, Credential)> {
        if self.prepaid_requests == 0 {
            return None;
        }
        let url = ctx.url.to_string();
        let st = map_get(&self.shared.prepaid, &url)?;
        let origin = http_origin(&url)?;
        if self
            .shared
            .origin
            .read(|b| b.as_deref() != Some(origin.as_str()))
        {
            return None;
        }
        if st
            .challenge
            .expires_at()
            .is_some_and(|exp| exp <= protocol::now_seconds())
        {
            map_del(&self.shared.prepaid, &url);
            return None;
        }
        if let Some(h) = ctx.headers.get(ACCEPT_PAYMENT_HEADER) {
            let prefs = protocol::preferences(h.to_str().ok()?)?;
            if protocol::rank(&[&st.challenge], &prefs).is_empty() {
                return None;
            }
        }
        let target = st
            .price
            .checked_mul(u128::from(self.prepaid_requests))
            .and_then(|hr| st.spent.checked_add(hr))?;
        let cred = self
            .voucher_credential_for_challenge(&st.challenge, &st.channel_id, |b| {
                Some(target.max(b.checked_add(1)?))
            })
            .await
            .ok()?;
        self.shared.last_challenge.set(Some(st.challenge.clone()));
        Some((st.challenge, cred))
    }

    fn record_receipt(
        &self,
        ctx: &PaymentContext,
        c: &Challenge,
        receipt: &Receipt,
    ) -> Option<u128> {
        if c.intent != INTENT_SESSION {
            return None;
        }
        let spent: u128 = receipt
            .extensions
            .get("spent")
            .and_then(Value::as_str)?
            .parse()
            .ok()?;
        let cid = hash_text(&parse_hash(&receipt.reference).ok()?);
        let quoted = c
            .request
            .decode::<SessionRequest>()
            .ok()
            .and_then(|r| r.parse_amount().ok());
        let fresh = self.is_pending_open(&cid);
        let cost = self
            .shared
            .spend
            .update(|l| l.record(&cid, spent, quoted, fresh));
        if let Ok(rt) = Handle::try_current() {
            let (p, id) = (self.clone(), cid.clone());
            rt.spawn(async move { p.save_server_spent(&id).await });
        }
        if fresh && let Some(e) = self.channel_by_id(&cid) {
            self.report_deposit(ctx.url.as_str(), &e, e.deposit, true);
        }
        self.prepay(ctx, c, cid, spent, quoted);
        Some(cost)
    }

    fn funding_currency(&self, _challenge: &Challenge) -> Option<String> {
        None
    }

    fn stream_event(
        &self,
        client: &Client,
        url: &str,
        name: &str,
        data: &str,
    ) -> Option<PaymentEventFuture> {
        let s = self.clone();
        match name {
            "payment-need-voucher" => {
                let parsed = serde_json::from_str::<NeedVoucherEvent>(data)
                    .map_err(|e| cfg(format!("invalid payment-need-voucher event: {e}")));
                let bound = match &parsed {
                    Ok(ev) if self.holds_channel_hex(&ev.channel_id) => self.bind_origin(url),
                    Ok(_) => Err(cfg(
                        "payment-need-voucher event for an unknown session channel",
                    )),
                    Err(_) => Ok(()),
                };
                let (client, url) = (client.clone(), url.to_owned());
                Some(Box::pin(async move {
                    let ev = parsed?;
                    bound?;
                    s.acknowledge_accepted(
                        &ev.channel_id,
                        parse_cfg("session amount", &ev.accepted_cumulative)?,
                    )
                    .await?;
                    s.send_voucher(
                        &client,
                        &url,
                        &ev.channel_id,
                        parse_cfg("session amount", &ev.required_cumulative)?,
                    )
                    .await
                }))
            }
            "payment-receipt" => {
                let parsed = serde_json::from_str::<SessionReceipt>(data)
                    .map_err(|e| cfg(format!("invalid payment-receipt event: {e}")));
                let known = matches!(&parsed, Ok(r) if self.holds_channel_hex(&r.channel_id));
                let bound = if known { self.bind_origin(url) } else { Ok(()) };
                let url = url.parse::<Url>().ok();
                Some(Box::pin(async move {
                    let r = parsed?;
                    bound?;
                    if !known {
                        return Ok(());
                    }
                    s.acknowledge_accepted(
                        &r.channel_id,
                        parse_cfg("session amount", &r.accepted_cumulative)?,
                    )
                    .await?;
                    let spent: u128 = parse_cfg("session amount", &r.spent)?;
                    if let Ok(id) = parse_hash(&r.channel_id) {
                        let id = hash_text(&id);
                        if let (Some(change), Some(url)) =
                            (s.shared.spend.update(|l| l.update(&id, spent)), url)
                        {
                            s.events.payment_update(&PaymentUpdate { url, change });
                        }
                        s.save_server_spent(&id).await;
                    }
                    Ok(())
                }))
            }
            _ => None,
        }
    }

    fn accept_payment_header(&self) -> Option<String> {
        Some(SESSION_ACCEPT_PAYMENT.to_owned())
    }
}
