use std::time::{SystemTime, UNIX_EPOCH};

use nanocode_tempo::{Address, Call, CallScope, U256, abi::Token, hex, keccak256};
use serde::Deserialize;
use serde_json::{Value, json};

use super::error::Fault;
use super::keys::{Accounts, AuthorizationReservation, calls_allowed};
use super::protocol::{Challenge, Credential, INTENT_CHARGE, INTENT_SESSION, METHOD_NAME};
use super::rpc::Rpc;
use super::signing::{
    build_tempo_signature_primitive, effective_signing_hash, encode_signed_fee_payer_envelope,
};
use super::tx::{
    self, CHAIN_ID, FEE_PAYER_MIN_REMAINING_VALIDITY_SECS as MIN_VALIDITY, FEE_PAYER_PLACEHOLDER,
    MAX_FEE_PER_GAS, MAX_PRIORITY_FEE_PER_GAS, OUSD, PATH_USD, STABLECOIN_DEX_ADDRESS,
    TempoTransactionRequest, USDC,
};

const VALID_BEFORE_SECS: u64 = 25;
const SPONSORED_GAS: u64 = 1_000_000;
const MAX_SPLITS: usize = 10;
const MEMO_LEN: usize = 32;
const MAX_SLIPPAGE_BPS: u16 = 5_000;
const BPS: u128 = 10_000;
const NANOS: i128 = 1_000_000_000;
const DEFAULT_AUTOSWAP: [Address; 3] = [PATH_USD, USDC, OUSD];

#[derive(Debug, Clone, Deserialize)]
struct ChargeRequest {
    amount: String,
    currency: String,
    recipient: Option<String>,
    #[serde(rename = "methodDetails")]
    method_details: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct SessionCurrency {
    #[serde(rename = "amount")]
    _amount: String,
    currency: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Split {
    amount: String,
    memo: Option<String>,
    recipient: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct TempoMethodDetails {
    #[serde(rename = "machineTokenEnabled")]
    machine_token_enabled: Option<bool>,
    #[serde(rename = "chainId")]
    chain_id: Option<u64>,
    #[serde(rename = "feePayer")]
    fee_payer: Option<bool>,
    splits: Option<Vec<Split>>,
}

fn digits(s: &str) -> Option<&str> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then_some(s)
}

pub(crate) fn requested_amount(challenge: &Challenge) -> Option<u128> {
    digits(challenge.request_value()?.get("amount")?.as_str()?)?
        .parse()
        .ok()
}

fn check_hex(s: &str, bytes: Option<usize>) -> Result<(), String> {
    if !s.len().is_multiple_of(2) {
        return Err("Odd number of digits".to_owned());
    }
    if bytes.is_some_and(|n| s.len() / 2 != n) {
        return Err("invalid string length".to_owned());
    }
    if let Some((i, ch)) = s.chars().enumerate().find(|(_, c)| !c.is_ascii_hexdigit()) {
        return Err(format!("Invalid character {ch:?} at position {i}"));
    }
    Ok(())
}

fn parse_address(s: &str) -> Result<Address, Fault> {
    s.parse().map_err(|_| {
        let reason = check_hex(
            s.strip_prefix("0x").unwrap_or(s),
            Some(nanocode_tempo::ADDRESS_BYTES),
        )
        .err()
        .unwrap_or_else(|| "invalid string length".to_owned());
        Fault::config(format!("Invalid EVM address '{s}': {reason}"))
    })
}

fn parse_amount(s: &str) -> Result<U256, Fault> {
    let d = digits(s).ok_or_else(|| {
        Fault::InvalidAmount(format!(
            "Invalid U256 amount '{s}': expected base-10 digits"
        ))
    })?;
    U256::from_str_radix(d, 10).map_err(|_| {
        Fault::InvalidAmount(format!(
            "Invalid U256 amount '{s}': the value is too large to fit the target type"
        ))
    })
}

fn parse_memo(memo: Option<&str>, ctx: &str) -> Result<Option<[u8; MEMO_LEN]>, Fault> {
    let Some(m) = memo.filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    let d = m.strip_prefix("0x").unwrap_or(m);
    let err = |msg: String| Fault::InvalidChallenge(Some(format!("Invalid {ctx}: {msg}")));
    check_hex(d, None).map_err(err)?;
    let b = hex::decode(d).map_err(|e| err(e.to_string()))?;
    let arr: [u8; MEMO_LEN] = b
        .as_slice()
        .try_into()
        .map_err(|_| err(format!("expected 32 bytes, got {}", b.len())))?;
    Ok(Some(arr))
}

fn attribution(id: &str, realm: &str, client: Option<&str>) -> [u8; MEMO_LEN] {
    let mut m = [0u8; MEMO_LEN];
    m[..4].copy_from_slice(&keccak256(b"mpp")[..4]);
    m[4] = 0x01;
    m[5..15].copy_from_slice(&keccak256(realm.as_bytes())[..10]);
    if let Some(c) = client {
        m[15..25].copy_from_slice(&keccak256(c.as_bytes())[..10]);
    }
    m[25..].copy_from_slice(&keccak256(id.as_bytes())[..7]);
    m
}

#[derive(Debug, Clone)]
struct Transfer {
    amount: U256,
    recipient: Address,
    memo: Option<[u8; MEMO_LEN]>,
}

fn get_transfers(
    total: U256,
    primary: Address,
    memo: Option<[u8; MEMO_LEN]>,
    splits: Option<&[Split]>,
) -> Result<Vec<Transfer>, Fault> {
    let err = |r: String| Fault::InvalidChallenge(Some(r));
    let splits = match splits {
        Some([]) => return Err(err("Splits must not be empty".to_owned())),
        Some(s) => s,
        None => {
            return Ok(vec![Transfer {
                amount: total,
                recipient: primary,
                memo,
            }]);
        }
    };
    if splits.len() > MAX_SPLITS {
        return Err(err(format!(
            "Too many splits: {} (max {MAX_SPLITS})",
            splits.len()
        )));
    }
    let mut sum = U256::ZERO;
    let mut extra = Vec::with_capacity(splits.len());
    for s in splits {
        let amount = parse_amount(&s.amount)
            .map_err(|_| err(format!("Invalid split amount: {}", s.amount)))?;
        if amount.is_zero() {
            return Err(err("Split amount must be greater than zero".to_owned()));
        }
        let recipient = parse_address(&s.recipient)?;
        let memo = parse_memo(s.memo.as_deref(), "split memo")?;
        sum = sum
            .checked_add(&amount)
            .ok_or_else(|| err("Split amounts overflow".to_owned()))?;
        extra.push(Transfer {
            amount,
            recipient,
            memo,
        });
    }
    if sum >= total {
        return Err(err(format!(
            "Sum of splits ({sum}) must be less than total amount ({total})"
        )));
    }
    let mut out = Vec::with_capacity(1 + extra.len());
    out.push(Transfer {
        amount: total.saturating_sub(&sum),
        recipient: primary,
        memo,
    });
    out.extend(extra);
    Ok(out)
}

fn proof_signing_hash(account: Address, chain_id: u64, id: &str, realm: &str) -> [u8; MEMO_LEN] {
    let sep = keccak256(
        &[
            keccak256(b"EIP712Domain(string name,string version,uint256 chainId)").as_slice(),
            &keccak256(b"MPP"),
            &keccak256(b"3"),
            &U256::from_u64(chain_id).to_be_bytes(),
        ]
        .concat(),
    );
    let body = keccak256(
        &[
            keccak256(b"Proof(address account,string challengeId,string realm)").as_slice(),
            &account.word(),
            &keccak256(id.as_bytes()),
            &keccak256(realm.as_bytes()),
        ]
        .concat(),
    );
    keccak256(&[&[0x19u8, 0x01][..], &sep, &body].concat())
}

async fn find_machine_route(
    rpc: &Rpc,
    account: Address,
    chain_id: u64,
    currency: Address,
    transfers: &[Transfer],
) -> Option<[Call; 2]> {
    let tok = tx::machine_token(chain_id).filter(|t| *t != currency)?;
    let swap = tx::machine_swapper(chain_id)?;
    let [t] = transfers else {
        return None;
    };
    let memo = t.memo?;
    let calls = [
        tx::abi_call(
            tok,
            tx::SIGNATURE_APPROVE,
            &[Token::Address(swap), Token::Uint(t.amount)],
        ),
        tx::abi_call(
            swap,
            tx::SIGNATURE_SWAP_TO,
            &[
                Token::Address(tok),
                Token::Uint(t.amount),
                Token::Address(currency),
                Token::Address(t.recipient),
                Token::FixedBytes(memo),
            ],
        ),
    ];
    let req = TempoTransactionRequest {
        calls: calls.to_vec(),
        from: Some(account),
        chain_id: Some(chain_id),
        ..Default::default()
    };
    let (bal, sim) = nanocode_sync::join!(
        tx::balance_of(rpc, tok, account),
        tx::eth_call_pending(rpc, &req)
    );
    (bal.ok()? >= t.amount && sim.is_ok()).then_some(calls)
}

#[derive(Debug, Clone)]
pub struct AutoswapConfig {
    pub(crate) token_in: Address,
    pub(crate) slippage_bps: u16,
    pub(crate) max_amount_in: Option<u128>,
    pub(crate) fallback: bool,
}

impl Default for AutoswapConfig {
    fn default() -> Self {
        Self {
            token_in: PATH_USD,
            slippage_bps: 100,
            max_amount_in: None,
            fallback: true,
        }
    }
}

impl AutoswapConfig {
    fn candidates(&self) -> Vec<Address> {
        let mut out = vec![self.token_in];
        if self.fallback {
            out.extend(DEFAULT_AUTOSWAP.into_iter().filter(|t| *t != self.token_in));
        }
        out
    }

    pub(crate) fn fee_token_for(
        &self,
        route: Option<&AutoswapRoute>,
        currency: Address,
    ) -> Option<Address> {
        let fb = || (self.token_in != OUSD).then_some(self.token_in);
        match route {
            Some(r) => (r.token_in != OUSD).then_some(r.token_in).or_else(fb),
            None => (currency == OUSD).then(fb).flatten(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AutoswapRoute {
    pub(crate) token_in: Address,
    pub(crate) calls: Vec<Call>,
}

fn with_slippage(amount: u128, bps: u16) -> U256 {
    let scaled = U256::from_u128(amount)
        .checked_mul_small(BPS as u64 + u64::from(bps))
        .unwrap_or(U256::MAX);
    let (mut q, mut rem) = (U256::ZERO, 0u128);
    for b in scaled.to_be_bytes() {
        rem = (rem << 8) | u128::from(b);
        q = q
            .checked_mul_small(256)
            .and_then(|s| s.checked_add(&U256::from_u128(rem / BPS)))
            .unwrap_or(U256::MAX);
        rem %= BPS;
    }
    q
}

async fn swap_from(
    rpc: &Rpc,
    owner: Address,
    token_in: Address,
    currency: Address,
    amount_out: u128,
    cfg: &AutoswapConfig,
    single: bool,
) -> Result<Option<Vec<Call>>, Fault> {
    let bal = tx::balance_of(rpc, token_in, owner)
        .await
        .map_err(|e| Fault::http(format!("failed to query balance: {e}")))?;
    if bal.is_zero() && !single {
        return Ok(None);
    }
    let quoted = tx::quote_swap_exact_amount_out(rpc, token_in, currency, amount_out)
        .await
        .map_err(|e| Fault::http(format!("DEX quote failed: {e}")))?;
    let limit = cfg
        .max_amount_in
        .map(U256::from_u128)
        .unwrap_or_else(|| with_slippage(amount_out, cfg.slippage_bps));
    if quoted == 0 || U256::from_u128(quoted) > limit {
        return Err(Fault::InvalidAmount(
            "autoswap quote exceeds spend limit or is zero".to_owned(),
        ));
    }
    let max_in = with_slippage(quoted, cfg.slippage_bps)
        .min(limit)
        .to_u128()
        .ok_or_else(|| Fault::InvalidAmount("autoswap maximum input exceeds u128".to_owned()))?;
    if bal < U256::from_u128(max_in) {
        return Err(Fault::TokenBalance {
            token: token_in.to_string(),
            available: bal.to_string(),
            required: max_in.to_string(),
        });
    }
    Ok(Some(vec![
        tx::abi_call(
            token_in,
            tx::SIGNATURE_APPROVE,
            &[
                Token::Address(STABLECOIN_DEX_ADDRESS),
                Token::Uint(U256::from_u128(max_in)),
            ],
        ),
        tx::abi_call(
            STABLECOIN_DEX_ADDRESS,
            "swapExactAmountOut(address,address,uint128,uint128)",
            &[
                Token::Address(token_in),
                Token::Address(currency),
                Token::Uint(U256::from_u128(amount_out)),
                Token::Uint(U256::from_u128(max_in)),
            ],
        ),
    ]))
}

pub(crate) async fn resolve_autoswap_route(
    rpc: &Rpc,
    owner: Address,
    currency: Address,
    amount: U256,
    cfg: &AutoswapConfig,
    scopes: Option<&[CallScope]>,
) -> Result<Option<AutoswapRoute>, Fault> {
    if cfg.slippage_bps > MAX_SLIPPAGE_BPS {
        return Err(Fault::config(format!(
            "autoswap slippage {}bps exceeds maximum {MAX_SLIPPAGE_BPS}bps",
            cfg.slippage_bps
        )));
    }
    let cands: Vec<_> = cfg
        .candidates()
        .into_iter()
        .filter(|t| *t != currency)
        .collect();
    if cands.is_empty() {
        return Ok(None);
    }
    let bal = tx::balance_of(rpc, currency, owner)
        .await
        .map_err(|e| Fault::http(format!("failed to query balance: {e}")))?;
    let Some(deficit) = amount.checked_sub(&bal).filter(|d| !d.is_zero()) else {
        return Ok(None);
    };
    let out = deficit
        .to_u128()
        .ok_or_else(|| Fault::InvalidAmount(format!("deficit {deficit} exceeds u128")))?;
    let single = cands.len() == 1;
    for token_in in cands {
        match swap_from(rpc, owner, token_in, currency, out, cfg, single).await {
            Ok(Some(calls)) if calls_allowed(scopes, &calls) => {
                return Ok(Some(AutoswapRoute { token_in, calls }));
            }
            Ok(_) => {}
            Err(e) if single => return Err(e),
            Err(_) => {}
        }
    }
    Err(Fault::InsufficientBalance(Some(format!(
        "no balance in {currency} and no viable swap route from fallback currencies"
    ))))
}

fn resolve_push_mode(req: &ChargeRequest) -> Result<bool, Fault> {
    let Some(modes) = req
        .method_details
        .as_ref()
        .and_then(|d| d.get("supportedModes"))
        .filter(|m| !m.is_null())
    else {
        return Ok(false);
    };
    let has = |w: &str| {
        modes
            .as_array()
            .is_some_and(|l| l.iter().any(|m| m.as_str() == Some(w)))
    };
    if has("pull") {
        Ok(false)
    } else if has("push") {
        Ok(true)
    } else {
        Err(Fault::Unsupported(
            "challenge supports neither pull nor push mode".to_owned(),
        ))
    }
}

fn now_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |e| i128::try_from(e.as_nanos()).unwrap_or(i128::MAX))
}

fn expires_nanos(c: &Challenge) -> Option<i128> {
    let exp = c.expires.as_deref()?;
    let secs = super::protocol::unix_seconds(exp)?;
    let mut nanos = 0i128;
    if let Some(frac) = exp.get(19..).and_then(|r| r.strip_prefix('.')) {
        let mut scale = NANOS;
        for ch in frac.chars().take_while(char::is_ascii_digit) {
            scale /= 10;
            nanos += i128::from(ch.to_digit(10).unwrap_or(0)) * scale;
        }
    }
    Some(i128::from(secs) * NANOS + nanos)
}

fn resolve_valid_before(c: &Challenge) -> u64 {
    let vb = u64::try_from(super::protocol::now_seconds())
        .unwrap_or(0)
        .saturating_add(VALID_BEFORE_SECS);
    let Some(exp) = c.expires_at() else {
        return vb;
    };
    let exp = u64::try_from(exp).unwrap_or(0).saturating_add(1);
    if vb == 0 { exp } else { vb.min(exp) }
}

fn check_sponsored_window(
    c: &Challenge,
    valid_before: Option<u64>,
    now: i128,
) -> Result<(), Fault> {
    if let Some(exp) = expires_nanos(c) {
        let rem = exp - now;
        if rem < i128::from(MIN_VALIDITY) * NANOS {
            return Err(Fault::BadRequest(format!(
                "fee-sponsored challenge expires in {}s, less than the {MIN_VALIDITY}s the server needs to co-sign and broadcast; request a new challenge",
                rem / NANOS
            )));
        }
    }
    if let Some(vb) = valid_before.filter(|v| *v != 0) {
        let now_s = now.div_euclid(NANOS) + i128::from(now.rem_euclid(NANOS) > 0);
        if i128::from(vb) < now_s + i128::from(MIN_VALIDITY) {
            return Err(Fault::BadRequest(format!(
                "sponsored transaction preparation took too long: less than {MIN_VALIDITY}s of its validity window remain, so the fee payer would reject it; request a new challenge"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct TempoCharge {
    challenge: Challenge,
    recipient: Address,
    currency: Address,
    amount: U256,
    memo: Option<[u8; MEMO_LEN]>,
    chain_id: u64,
    fee_payer: bool,
    machine_token_enabled: bool,
    splits: Option<Vec<Split>>,
    calls: Option<Vec<Call>>,
    push: bool,
}

impl TempoCharge {
    pub(crate) const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn transfers(&self) -> Result<Vec<Transfer>, Fault> {
        get_transfers(
            self.amount,
            self.recipient,
            self.memo,
            self.splits.as_deref(),
        )
    }

    fn transfer_calls(&self) -> Result<Vec<Call>, Fault> {
        Ok(self
            .transfers()?
            .into_iter()
            .map(|t| match t.memo {
                Some(m) => tx::abi_call(
                    self.currency,
                    tx::SIGNATURE_TRANSFER_WITH_MEMO,
                    &[
                        Token::Address(t.recipient),
                        Token::Uint(t.amount),
                        Token::FixedBytes(m),
                    ],
                ),
                None => tx::abi_call(
                    self.currency,
                    "transfer(address,uint256)",
                    &[Token::Address(t.recipient), Token::Uint(t.amount)],
                ),
            })
            .collect())
    }

    async fn sign_with_accounts(
        self,
        accounts: &Accounts,
        rpc: &Rpc,
        from: Address,
        fee_token: Option<Address>,
    ) -> Result<Charged, Fault> {
        if self.amount.is_zero() {
            return self.prove(accounts, from);
        }
        if self.fee_payer {
            check_sponsored_window(&self.challenge, None, now_nanos())?;
        }
        let mach = tx::machine_token(self.chain_id).is_some_and(|m| {
            self.currency == m
                || self
                    .calls
                    .as_ref()
                    .and_then(|c| c.first())
                    .is_some_and(|c| c.to == m)
        });
        let calls = match self.calls {
            Some(c) => c,
            None => self.transfer_calls()?,
        };
        let fee_token = resolve_fee_token(
            fee_token,
            self.currency,
            mach,
            self.fee_payer,
            self.chain_id,
            rpc,
            from,
        )
        .await;
        let vb = resolve_valid_before(&self.challenge);
        let gas = self.fee_payer.then_some(SPONSORED_GAS);
        let mut req = TempoTransactionRequest {
            calls,
            nonce_key: Some(U256::MAX),
            from: Some(from),
            chain_id: Some(self.chain_id),
            nonce: Some(0),
            gas,
            max_fee_per_gas: Some(MAX_FEE_PER_GAS),
            max_priority_fee_per_gas: Some(MAX_PRIORITY_FEE_PER_GAS),
            fee_payer_signature: self.fee_payer.then_some(FEE_PAYER_PLACEHOLDER),
            fee_token: (!self.fee_payer).then_some(fee_token),
            ..Default::default()
        }
        .with_valid_before(vb);
        let key = accounts
            .prepare_request(rpc, &mut req)
            .await
            .map_err(|e| Fault::http(format!("failed to prepare the Tempo ID access key: {e}")))?;
        let from = key.account();
        req.gas = Some(match gas {
            Some(g) => g,
            None => tx::estimate_gas(rpc, req.clone()).await?,
        });
        if self.fee_payer {
            check_sponsored_window(&self.challenge, Some(vb), now_nanos())?;
        }
        let signed = key
            .sign_request(req)
            .map_err(|e| Fault::http(format!("failed to sign Tempo transaction: {e}")))?;
        let res = key.authorization_reservation();
        let encoded = if self.fee_payer {
            check_sponsored_window(&self.challenge, Some(vb), now_nanos())
                .and_then(|()| encode_signed_fee_payer_envelope(signed, from))
        } else {
            Ok(signed.encoded_2718())
        };
        let bytes = match encoded {
            Ok(b) => b,
            Err(e) => {
                if let Some(r) = res {
                    key.release_authorization(r);
                }
                return Err(e);
            }
        };
        if !self.push {
            return Ok(Charged {
                credential: Credential::with_source(
                    self.challenge.to_echo(),
                    Credential::did(self.chain_id, &from.to_string()),
                    json!({"type": "transaction", "signature": hex::encode_prefixed(&bytes)}),
                ),
                reservation: res,
            });
        }
        let tx_hash = keccak256(&bytes);
        match push_tx(rpc, &self.challenge, &bytes, self.chain_id, from).await {
            Ok(credential) => Ok(Charged {
                credential,
                reservation: None,
            }),
            Err((e, rejected)) => {
                if let Some(r) = res
                    && (rejected || authorization_unused(rpc, tx_hash, r).await)
                {
                    key.release_authorization(r);
                }
                Err(e)
            }
        }
    }

    fn prove(&self, accounts: &Accounts, from: Address) -> Result<Charged, Fault> {
        let key = accounts
            .clone()
            .with_chain_id(self.chain_id)
            .active_access_key()
            .map_err(|e| Fault::config(format!("failed to select the Tempo ID access key: {e}")))?;
        if key.account() != from {
            return Err(Fault::config(
                "the active Tempo account changed while preparing the charge",
            ));
        }
        if key.chain_id() != self.chain_id {
            return Err(Fault::ChainIdMismatch {
                expected: key.chain_id(),
                got: self.chain_id,
            });
        }
        let mode = key.mode();
        let hash = effective_signing_hash(
            proof_signing_hash(
                from,
                self.chain_id,
                &self.challenge.id,
                &self.challenge.realm,
            ),
            &mode,
        );
        let inner = key
            .sign_hash(&hash)
            .map_err(|e| Fault::http(format!("failed to sign proof: {e}")))?;
        let sig = hex::encode_prefixed(build_tempo_signature_primitive(inner, &mode).to_bytes());
        Ok(Charged {
            credential: Credential::with_source(
                self.challenge.to_echo(),
                format!("did:pkh:eip155:{}:{from}", self.chain_id),
                json!({"type": "proof", "signature": sig}),
            ),
            reservation: None,
        })
    }
}

async fn resolve_fee_token(
    explicit: Option<Address>,
    currency: Address,
    mach: bool,
    fee_payer: bool,
    chain_id: u64,
    rpc: &Rpc,
    from: Address,
) -> Address {
    if let Some(t) = explicit {
        return t;
    }
    if fee_payer || (!mach && currency != OUSD) {
        return currency;
    }
    let mut cands = vec![PATH_USD];
    if let Some(d) = tx::default_currency(chain_id).filter(|t| *t != PATH_USD) {
        cands.push(d);
    }
    for &t in &cands {
        if tx::balance_of(rpc, t, from)
            .await
            .is_ok_and(|b| !b.is_zero())
        {
            return t;
        }
    }
    cands[0]
}

async fn authorization_unused(
    rpc: &Rpc,
    tx_hash: [u8; MEMO_LEN],
    res: AuthorizationReservation,
) -> bool {
    let h = hex::encode_prefixed(tx_hash);
    for m in ["eth_getTransactionReceipt", "eth_getTransactionByHash"] {
        if !matches!(rpc.call(m, json!([h])).await, Ok(Value::Null)) {
            return false;
        }
    }
    tx::get_key(rpc, res.account(), res.key_id())
        .await
        .is_ok_and(|k| k.key_id == Address::ZERO)
}

async fn push_tx(
    rpc: &Rpc,
    c: &Challenge,
    tx_bytes: &[u8],
    chain_id: u64,
    from: Address,
) -> Result<Credential, (Fault, bool)> {
    if let Some(exp) = c.expires.as_deref()
        && expires_nanos(c).is_none_or(|at| at <= now_nanos())
    {
        return Err((
            Fault::config(format!(
                "challenge expired at {exp} before the push payment was broadcast"
            )),
            true,
        ));
    }
    let unknown = || Fault::OutcomeUnknown {
        transaction_hash: hex::encode_prefixed(keccak256(tx_bytes)),
    };
    let receipt = tx::send_raw_transaction_sync(rpc, tx_bytes)
        .await
        .map_err(|e| {
            let rej = e.code() == Some(-32602);
            (
                if rej {
                    Fault::http(format!("failed to broadcast push payment: {e}"))
                } else {
                    unknown()
                },
                rej,
            )
        })?;
    let hash = receipt
        .get("transactionHash")
        .and_then(Value::as_str)
        .ok_or_else(|| (unknown(), false))?;
    match receipt.get("status").and_then(Value::as_str) {
        Some("0x1") => Ok(Credential::with_source(
            c.to_echo(),
            Credential::did(chain_id, &from.to_string()),
            json!({"type": "hash", "hash": hash}),
        )),
        Some("0x0") => Err((
            Fault::http(format!("push payment transaction {hash} reverted")),
            false,
        )),
        _ => Err((unknown(), false)),
    }
}

pub(crate) fn prepare_charge_request(
    c: &Challenge,
    expected_chain_id: Option<u64>,
    client_id: Option<&str>,
) -> Result<TempoCharge, Fault> {
    if !c.method.eq_ignore_ascii_case(METHOD_NAME) {
        return Err(Fault::Unsupported(format!(
            "Payment method '{}' is not supported. Supported methods: {METHOD_NAME}",
            c.method
        )));
    }
    if !c.intent.eq_ignore_ascii_case(INTENT_CHARGE) {
        return Err(Fault::ChallengeRejected {
            id: c.id.clone(),
            reason: format!("Only 'charge' intent is supported, got: {}", c.intent),
        });
    }
    if c.is_expired() {
        return Err(Fault::Expired(c.expires.clone()));
    }
    let req: ChargeRequest = c.request.decode()?;
    let d: TempoMethodDetails = match &req.method_details {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            Fault::InvalidChallenge(Some(format!("Invalid Tempo method details: {e}")))
        })?,
        None => TempoMethodDetails::default(),
    };
    let recipient = parse_address(
        req.recipient
            .as_deref()
            .ok_or_else(|| Fault::InvalidChallenge(Some("No recipient specified".to_owned())))?,
    )?;
    let currency = parse_address(&req.currency)?;
    let amount = parse_amount(&req.amount)?;
    let push = !amount.is_zero() && resolve_push_mode(&req)?;
    let memo = Some(attribution(&c.id, &c.realm, client_id));
    let chain_id = match (expected_chain_id, d.chain_id) {
        (Some(expected), Some(got)) if got != expected => {
            return Err(Fault::ChainIdMismatch { expected, got });
        }
        (Some(expected), None) => expected,
        (_, Some(id)) => id,
        (None, None) => CHAIN_ID,
    };
    get_transfers(amount, recipient, memo, d.splits.as_deref())?;
    Ok(TempoCharge {
        challenge: c.clone(),
        recipient,
        currency,
        amount,
        memo,
        chain_id,
        fee_payer: d.fee_payer.unwrap_or(false) && !push,
        machine_token_enabled: d.machine_token_enabled.unwrap_or(false),
        splits: d.splits,
        calls: None,
        push,
    })
}

#[derive(Debug)]
pub(crate) struct Charged {
    pub(crate) credential: Credential,
    pub(crate) reservation: Option<AuthorizationReservation>,
}

pub(crate) async fn pay(
    accounts: &Accounts,
    rpc: &Rpc,
    challenge: &Challenge,
    expected_chain_id: Option<u64>,
    client_id: Option<&str>,
    autoswap: Option<&AutoswapConfig>,
    on_funded: impl FnOnce(Address),
) -> Result<Charged, Fault> {
    let from = accounts
        .active_account()
        .map_err(|e| Fault::config(format!("failed to read the active Tempo account: {e}")))?;
    let mut charge = prepare_charge_request(challenge, expected_chain_id, client_id)?;
    if let Some(key) = accounts.wallet_agent()
        && !charge.amount.is_zero()
    {
        if charge.currency != tx::MACH {
            return Err(Fault::config(
                "the passkey allows agent charges in MACH only",
            ));
        }
        let amt = charge
            .amount
            .to_u128()
            .ok_or_else(|| Fault::config("invalid MACH charge"))?;
        super::wallet::available(rpc, from, key, amt).await?;
    }
    let (mut funding, mut fee_token, mut routed) = (charge.currency, None, false);
    if charge.machine_token_enabled
        && let Some(calls) = find_machine_route(
            rpc,
            from,
            charge.chain_id,
            charge.currency,
            &charge.transfers()?,
        )
        .await
    {
        funding = calls[0].to;
        charge.calls = Some(calls.to_vec());
        routed = true;
    }
    if !routed && let Some(cfg) = autoswap {
        let route =
            resolve_autoswap_route(rpc, from, charge.currency, charge.amount, cfg, None).await?;
        fee_token = cfg.fee_token_for(route.as_ref(), charge.currency);
        if let Some(mut r) = route {
            funding = r.token_in;
            r.calls.extend(charge.transfer_calls()?);
            charge.calls = Some(r.calls);
        }
    }
    on_funded(funding);
    charge
        .sign_with_accounts(accounts, rpc, from, fee_token)
        .await
}

pub(crate) fn funded_by(c: &Challenge, currency: Address) -> bool {
    if c.method != METHOD_NAME {
        return false;
    }
    match c.intent.as_str() {
        INTENT_CHARGE => c.request.decode::<ChargeRequest>().is_ok_and(|r| {
            let d = r.method_details.as_ref();
            let mach = d
                .and_then(|v| v.get("machineTokenEnabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cid = d
                .and_then(|v| v.get("chainId"))
                .and_then(Value::as_u64)
                .unwrap_or(CHAIN_ID);
            r.currency.parse::<Address>().ok() == Some(currency)
                || (mach && tx::machine_token(cid) == Some(currency))
        }),
        INTENT_SESSION => {
            c.request
                .decode::<SessionCurrency>()
                .ok()
                .and_then(|r| r.currency.parse::<Address>().ok())
                == Some(currency)
        }
        _ => false,
    }
}

pub(crate) fn settlement_rpc_url(chain_id: u64) -> Result<nanocode_http::Url, Fault> {
    tx::settlement_rpc_url(chain_id)
}
