use std::fmt;

use nanocode_tempo::{
    AccountSignature, Address, Call, PrimitiveSignature, Signature, SignatureType,
    SignedKeyAuthorization, TempoTransaction, U256,
    abi::{self, Token},
    hex,
};
use serde_json::{Map, Value, json};

use super::error::Fault;
use super::rpc::{Rpc, RpcFault};

pub const CHAIN_ID: u64 = 4217;
const MODERATO_CHAIN_ID: u64 = 42431;
pub const DEFAULT_RPC_URL: &str = "https://rpc.tempo.xyz";
const MODERATO_RPC_URL: &str = "https://rpc.moderato.tempo.xyz";
pub const PATH_USD: Address = address("20c0000000000000000000000000000000000000");
pub const USDC: Address = address("20C000000000000000000000b9537d11c60E8b50");
pub const OUSD: Address = address("20c0000000000000000000006a37DA5C996874BE");
pub const USDT0: Address = address("20c00000000000000000000014f22ca97301eb73");
pub(crate) const MACH: Address = address("20c000000000000000000000f37de3740ADec032");
const MACH_SWAPPER_MAINNET: Address = address("F72E5107c32C655ffA7539a3C8e97B7C3cE16A3F");
const MACH_SWAPPER_TESTNET: Address = address("d05f8EdFBB54Da0d765C9fE9b2B3f7d2E3a8C466");
pub(crate) const ACCOUNT_KEYCHAIN_ADDRESS: Address =
    address("aAAAaaAA00000000000000000000000000000000");
pub(crate) const STABLECOIN_DEX_ADDRESS: Address =
    address("dec0000000000000000000000000000000000000");
pub(crate) const MAX_PRIORITY_FEE_PER_GAS: u128 = 1_000_000_000;
pub(crate) const MAX_FEE_PER_GAS: u128 = 20_000_000_000 * 2 + MAX_PRIORITY_FEE_PER_GAS;
pub(crate) const FEE_PAYER_MIN_REMAINING_VALIDITY_SECS: u64 = 15;
pub(crate) const SIGNATURE_TRANSFER_WITH_MEMO: &str = "transferWithMemo(address,uint256,bytes32)";
pub(crate) const SIGNATURE_APPROVE: &str = "approve(address,uint256)";
pub(crate) const SIGNATURE_SWAP_TO: &str = "swapTo(address,uint256,address,address,bytes32)";
pub(crate) const FEE_PAYER_PLACEHOLDER: Signature = Signature {
    r: [0; 32],
    s: [0; 32],
    y_parity: false,
};

const fn nibble(d: u8) -> u8 {
    match d {
        b'0'..=b'9' => d - b'0',
        b'a'..=b'f' => d - b'a' + 10,
        b'A'..=b'F' => d - b'A' + 10,
        _ => panic!("invalid hex digit in address constant"),
    }
}

pub(crate) const fn address(text: &str) -> Address {
    let d = text.as_bytes();
    let mut b = [0u8; nanocode_tempo::ADDRESS_BYTES];
    let mut i = 0;
    while i < b.len() {
        b[i] = (nibble(d[2 * i]) << 4) | nibble(d[2 * i + 1]);
        i += 1;
    }
    Address(b)
}

pub const fn machine_token(chain_id: u64) -> Option<Address> {
    match chain_id {
        CHAIN_ID | MODERATO_CHAIN_ID => Some(MACH),
        _ => None,
    }
}

pub(crate) const fn machine_swapper(chain_id: u64) -> Option<Address> {
    match chain_id {
        CHAIN_ID => Some(MACH_SWAPPER_MAINNET),
        MODERATO_CHAIN_ID => Some(MACH_SWAPPER_TESTNET),
        _ => None,
    }
}

pub(crate) const fn default_currency(chain_id: u64) -> Option<Address> {
    match chain_id {
        CHAIN_ID => Some(USDC),
        MODERATO_CHAIN_ID => Some(PATH_USD),
        _ => None,
    }
}

pub(crate) fn settlement_rpc_url(chain_id: u64) -> Result<nanocode_http::Url, Fault> {
    let url = match chain_id {
        CHAIN_ID => DEFAULT_RPC_URL,
        MODERATO_CHAIN_ID => MODERATO_RPC_URL,
        _ => {
            return Err(Fault::config(format!(
                "unknown chain ID {chain_id}: configure an explicit settlement RPC URL"
            )));
        }
    };
    url.parse()
        .map_err(|e| Fault::config(format!("invalid default Tempo RPC URL: {e}")))
}

fn qty(v: u128) -> Value {
    Value::from(format!("{v:#x}"))
}

fn addr_v(a: &Address) -> Value {
    Value::from(format!("{a:#x}"))
}

fn bytes_v(b: &[u8]) -> Value {
    Value::from(hex::encode_prefixed(b))
}

const fn sig_name(k: SignatureType) -> &'static str {
    match k {
        SignatureType::Secp256k1 => "secp256k1",
        SignatureType::P256 => "p256",
        SignatureType::WebAuthn => "webAuthn",
    }
}

fn rec_json(s: &Signature) -> Value {
    let p = qty(u128::from(s.y_parity));
    json!({
        "r": U256::from_be_bytes(s.r).to_hex_quantity(),
        "s": U256::from_be_bytes(s.s).to_hex_quantity(),
        "yParity": p,
        "v": p,
    })
}

fn prim_sig_json(sig: &PrimitiveSignature) -> Value {
    let kind = sig_name(sig.signature_type());
    let p256_base = |r: &[u8], s: &[u8], x: &[u8], y: &[u8]| {
        json!({
            "type": kind,
            "r": bytes_v(r),
            "s": bytes_v(s),
            "pubKeyX": bytes_v(x),
            "pubKeyY": bytes_v(y),
        })
    };
    match sig {
        PrimitiveSignature::Secp256k1(s) => {
            let mut v = rec_json(s);
            v["type"] = kind.into();
            v
        }
        PrimitiveSignature::P256(s) => {
            let mut v = p256_base(&s.r, &s.s, &s.public_x, &s.public_y);
            v["preHash"] = s.pre_hash.into();
            v
        }
        PrimitiveSignature::WebAuthn(s) => {
            let mut v = p256_base(&s.r, &s.s, &s.public_x, &s.public_y);
            v["webauthnData"] = bytes_v(&s.data);
            v
        }
    }
}

fn key_auth_json(signed: &SignedKeyAuthorization) -> Value {
    let a = &signed.authorization;
    let limits = a.limits.as_ref().map(|ls| {
        ls.iter()
            .map(|l| json!({"token": addr_v(&l.token), "limit": l.limit.to_hex_quantity(), "period": qty(u128::from(l.period))}))
            .collect::<Vec<_>>()
    });
    let allowed = a.allowed_calls.as_ref().map(|ss| {
        ss.iter()
            .map(|s| {
                let mut m = Map::from_iter([("target".into(), addr_v(&s.target))]);
                if !s.selector_rules.is_empty() {
                    let rs = s
                        .selector_rules
                        .iter()
                        .map(|r| {
                            let mut rm =
                                Map::from_iter([("selector".into(), bytes_v(&r.selector))]);
                            if !r.recipients.is_empty() {
                                rm.insert(
                                    "recipients".into(),
                                    r.recipients.iter().map(addr_v).collect(),
                                );
                            }
                            Value::Object(rm)
                        })
                        .collect();
                    m.insert("selectorRules".into(), Value::Array(rs));
                }
                Value::Object(m)
            })
            .collect::<Vec<_>>()
    });
    let sig = match &signed.signature {
        AccountSignature::Primitive(s) => prim_sig_json(s),
        AccountSignature::Configurable(s) => bytes_v(s.rlp()),
    };
    json!({
        "chainId": qty(u128::from(a.chain_id)),
        "keyType": sig_name(a.key_type),
        "keyId": addr_v(&a.key_id),
        "expiry": a.expiry.map(|e| qty(u128::from(e))),
        "limits": limits,
        "allowedCalls": allowed,
        "witness": a.witness.as_ref().map(|w| bytes_v(w)),
        "isAdmin": a.is_admin,
        "account": a.account.as_ref().map(addr_v),
        "signature": sig,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TempoTransactionRequest {
    pub(crate) from: Option<Address>,
    pub(crate) to: Option<Address>,
    pub(crate) max_fee_per_gas: Option<u128>,
    pub(crate) max_priority_fee_per_gas: Option<u128>,
    pub(crate) gas: Option<u64>,
    pub(crate) value: Option<U256>,
    pub(crate) input: Option<Vec<u8>>,
    pub(crate) nonce: Option<u64>,
    pub(crate) chain_id: Option<u64>,
    pub(crate) fee_token: Option<Address>,
    pub(crate) nonce_key: Option<U256>,
    pub(crate) calls: Vec<Call>,
    pub(crate) key_type: Option<SignatureType>,
    pub(crate) key_id: Option<Address>,
    pub(crate) key_authorization: Option<SignedKeyAuthorization>,
    pub(crate) valid_before: Option<u64>,
    pub(crate) valid_after: Option<u64>,
    pub(crate) fee_payer_signature: Option<Signature>,
}

impl TempoTransactionRequest {
    pub(crate) fn with_valid_before(mut self, valid_before: u64) -> Self {
        self.valid_before = (valid_before != 0).then_some(valid_before);
        self
    }

    pub(crate) fn to_json(&self) -> Value {
        let q = |v: u64| qty(u128::from(v));
        let u = |v: &U256| Value::from(v.to_hex_quantity());
        let calls = self
            .calls
            .iter()
            .map(|c| json!({"to": addr_v(&c.to), "value": c.value.to_hex_quantity(), "input": bytes_v(&c.input), "data": Value::Null}))
            .collect();
        let mut m = Map::from_iter([
            (
                "feeToken".into(),
                self.fee_token.as_ref().map_or(Value::Null, addr_v),
            ),
            ("calls".into(), calls),
            (
                "keyType".into(),
                self.key_type.map_or(Value::Null, |k| sig_name(k).into()),
            ),
            ("keyData".into(), Value::Null),
        ]);
        for (k, v) in [
            ("from", self.from.as_ref().map(addr_v)),
            ("to", self.to.as_ref().map(addr_v)),
            ("maxFeePerGas", self.max_fee_per_gas.map(qty)),
            (
                "maxPriorityFeePerGas",
                self.max_priority_fee_per_gas.map(qty),
            ),
            ("gas", self.gas.map(q)),
            ("value", self.value.as_ref().map(u)),
            ("input", self.input.as_deref().map(bytes_v)),
            ("nonce", self.nonce.map(q)),
            ("chainId", self.chain_id.map(q)),
            ("nonceKey", self.nonce_key.as_ref().map(u)),
            ("keyId", self.key_id.as_ref().map(addr_v)),
            (
                "keyAuthorization",
                self.key_authorization.as_ref().map(key_auth_json),
            ),
            ("validBefore", self.valid_before.map(q)),
            ("validAfter", self.valid_after.map(q)),
            (
                "feePayerSignature",
                self.fee_payer_signature.as_ref().map(rec_json),
            ),
        ] {
            if let Some(v) = v {
                m.insert(k.into(), v);
            }
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TempoTxOptions {
    pub(crate) calls: Vec<Call>,
    pub(crate) chain_id: u64,
    pub(crate) fee_token: Address,
    pub(crate) nonce: u64,
    pub(crate) nonce_key: U256,
    pub(crate) gas_limit: u64,
    pub(crate) max_fee_per_gas: u128,
    pub(crate) max_priority_fee_per_gas: u128,
    pub(crate) fee_payer: bool,
    pub(crate) valid_before: Option<u64>,
    pub(crate) key_authorization: Option<SignedKeyAuthorization>,
}

pub(crate) fn build_tempo_tx(o: TempoTxOptions) -> TempoTransaction {
    TempoTransaction {
        chain_id: o.chain_id,
        fee_token: (!o.fee_payer).then_some(o.fee_token),
        max_priority_fee_per_gas: o.max_priority_fee_per_gas,
        max_fee_per_gas: o.max_fee_per_gas,
        gas_limit: o.gas_limit,
        calls: o.calls,
        nonce_key: o.nonce_key,
        nonce: o.nonce,
        fee_payer_signature: o.fee_payer.then_some(FEE_PAYER_PLACEHOLDER),
        valid_before: o.valid_before.filter(|v| *v != 0),
        valid_after: None,
        key_authorization: o.key_authorization,
    }
}

pub(crate) fn transaction_from_request(
    r: &TempoTransactionRequest,
) -> Result<TempoTransaction, &'static str> {
    if r.calls.is_empty() && r.to.is_none() {
        return Err("Missing 'calls' or 'to' field for Tempo transaction.");
    }
    let mut calls = r.calls.clone();
    if let Some(to) = r.to {
        calls.push(Call {
            to,
            value: r.value.unwrap_or_default(),
            input: r.input.clone().unwrap_or_default(),
        });
    }
    Ok(TempoTransaction {
        chain_id: r.chain_id.unwrap_or(CHAIN_ID),
        fee_token: r.fee_token,
        max_priority_fee_per_gas: r
            .max_priority_fee_per_gas
            .ok_or("Missing 'max_priority_fee_per_gas' field for Tempo transaction.")?,
        max_fee_per_gas: r
            .max_fee_per_gas
            .ok_or("Missing 'max_fee_per_gas' field for Tempo transaction.")?,
        gas_limit: r
            .gas
            .ok_or("Missing 'gas_limit' field for Tempo transaction.")?,
        calls,
        nonce_key: r.nonce_key.unwrap_or_default(),
        nonce: r
            .nonce
            .ok_or("Missing 'nonce' field for Tempo transaction.")?,
        fee_payer_signature: r.fee_payer_signature,
        valid_before: r.valid_before,
        valid_after: r.valid_after,
        key_authorization: r.key_authorization.clone(),
    })
}

fn extract_field(raw: &str, key: &str) -> Option<String> {
    let needle = format!("{key}: ");
    let rest = &raw[raw.find(&needle)? + needle.len()..];
    let val = rest[..rest.find([',', '}', ')']).unwrap_or(rest.len())].trim();
    (!val.is_empty()).then(|| val.to_owned())
}

fn spelunk_revert(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::String(s) => hex::decode(s).ok(),
        Value::Object(m) => m.values().find_map(spelunk_revert),
        _ => None,
    }
}

fn addr_word(w: &[u8; 32]) -> Address {
    Address::from_slice(&w[abi::WORD - nanocode_tempo::ADDRESS_BYTES..]).unwrap_or_default()
}

fn classify_transport_error(err: &RpcFault) -> Option<Fault> {
    let limit_fault = |msg: String| Fault::SpendingLimitExceeded {
        token: extract_field(&msg, "token").unwrap_or_default(),
        limit: extract_field(&msg, "limit").unwrap_or_default(),
        required: extract_field(&msg, "required").unwrap_or(msg),
    };
    if let Some(data) = err
        .message()
        .filter(|m| m.contains("revert"))
        .and_then(|_| err.data())
        .and_then(spelunk_revert)
    {
        if let Some(args) = data
            .strip_prefix(abi::selector("InsufficientBalance(uint256,uint256,address)").as_slice())
        {
            let mut d = abi::Decoder::new(args);
            if let (Ok(avail), Ok(req), Ok(tok)) = (d.uint(), d.uint(), d.word()) {
                return Some(Fault::TokenBalance {
                    token: addr_word(&tok).to_string(),
                    available: avail.to_string(),
                    required: req.to_string(),
                });
            }
        }
        if data.starts_with(&abi::selector("SpendingLimitExceeded()")) {
            return Some(limit_fault(err.to_string()));
        }
    }
    let msg = err.to_string();
    let low = msg.to_lowercase();
    if low.contains("not provisioned") {
        Some(Fault::AccessKeyNotProvisioned)
    } else if low.contains("spendinglimitexceeded") || low.contains("spending limit") {
        Some(limit_fault(msg))
    } else if low.contains("insufficientbalance")
        || low.contains("transfer amount exceeds balance")
        || (low.contains("insufficient") && low.contains("balance"))
    {
        Some(Fault::TokenBalance {
            token: extract_field(&msg, "token").unwrap_or_default(),
            available: extract_field(&msg, "available").unwrap_or_default(),
            required: extract_field(&msg, "required").unwrap_or(msg),
        })
    } else if low.contains("revert") || low.contains("execution reverted") {
        Some(Fault::Reverted(msg))
    } else {
        None
    }
}

fn parse_hex_u128(v: &Value) -> Result<u128, RpcFault> {
    let s = v
        .as_str()
        .ok_or_else(|| RpcFault::Decode(format!("invalid type: {v}, expected a hex quantity")))?;
    let d = s
        .strip_prefix("0x")
        .ok_or_else(|| RpcFault::Decode(format!("missing 0x prefix in {s}")))?;
    u128::from_str_radix(d, 16).map_err(|e| RpcFault::Decode(e.to_string()))
}

fn parse_hex_u64(v: &Value) -> Result<u64, RpcFault> {
    u64::try_from(parse_hex_u128(v)?).map_err(|e| RpcFault::Decode(e.to_string()))
}

pub(crate) async fn estimate_gas(
    rpc: &Rpc,
    mut req: TempoTransactionRequest,
) -> Result<u64, Fault> {
    req.gas = Some(if req.key_authorization.is_some() {
        20_000_000
    } else {
        3_000_000
    });
    rpc.call("eth_estimateGas", json!([req.to_json(), "pending"]))
        .await
        .and_then(|v| parse_hex_u64(&v))
        .map(|g| g.saturating_add(5_000))
        .map_err(|e| {
            classify_transport_error(&e)
                .unwrap_or_else(|| Fault::http(format!("gas estimation failed: {e}")))
        })
}

pub(crate) async fn chain_id(rpc: &Rpc) -> Result<u64, RpcFault> {
    parse_hex_u64(&rpc.call("eth_chainId", json!([])).await?)
}

pub(crate) async fn gas_price(rpc: &Rpc) -> Result<u128, RpcFault> {
    parse_hex_u128(&rpc.call_without_params("eth_gasPrice").await?)
}

async fn eth_call_at(
    rpc: &Rpc,
    req: &TempoTransactionRequest,
    block: &str,
) -> Result<Vec<u8>, RpcFault> {
    let v = rpc.call("eth_call", json!([req.to_json(), block])).await?;
    let s = v
        .as_str()
        .ok_or_else(|| RpcFault::Decode(format!("invalid type: {v}, expected hex bytes")))?;
    hex::decode(s).map_err(|e| RpcFault::Decode(e.to_string()))
}

pub(crate) async fn eth_call(
    rpc: &Rpc,
    req: &TempoTransactionRequest,
) -> Result<Vec<u8>, RpcFault> {
    eth_call_at(rpc, req, "latest").await
}

pub(crate) async fn eth_call_pending(
    rpc: &Rpc,
    req: &TempoTransactionRequest,
) -> Result<Vec<u8>, RpcFault> {
    eth_call_at(rpc, req, "pending").await
}

#[derive(Debug, Clone)]
pub(crate) enum CallError {
    Rpc(RpcFault),
    ZeroData(&'static str),
    Overrun,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(e) => write!(f, "{e}"),
            Self::ZeroData(func) => write!(
                f,
                "contract call to `{func}` returned no data (\"0x\"); the called address might not be a contract"
            ),
            Self::Overrun => f.write_str("buffer overrun while deserializing"),
        }
    }
}

impl std::error::Error for CallError {}

async fn contract_call(
    rpc: &Rpc,
    to: Address,
    sig: &str,
    tokens: &[Token],
    func: &'static str,
    words: usize,
) -> Result<Vec<u8>, CallError> {
    let req = TempoTransactionRequest {
        to: Some(to),
        input: Some(abi::call(sig, tokens)),
        ..Default::default()
    };
    let out = eth_call(rpc, &req).await.map_err(CallError::Rpc)?;
    if out.is_empty() {
        return Err(CallError::ZeroData(func));
    }
    (out.len() >= words * abi::WORD)
        .then_some(out)
        .ok_or(CallError::Overrun)
}

pub(crate) fn abi_call(to: Address, signature: &str, tokens: &[Token]) -> Call {
    Call {
        to,
        value: U256::ZERO,
        input: abi::call(signature, tokens),
    }
}

pub(crate) async fn balance_of(
    rpc: &Rpc,
    token: Address,
    owner: Address,
) -> Result<U256, CallError> {
    let out = contract_call(
        rpc,
        token,
        "balanceOf(address)",
        &[Token::Address(owner)],
        "balanceOf",
        1,
    )
    .await?;
    abi::Decoder::new(&out)
        .uint()
        .map_err(|_| CallError::Overrun)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyInfo {
    pub(crate) signature_type: u8,
    pub(crate) key_id: Address,
    pub(crate) expiry: u64,
    pub(crate) enforce_limits: bool,
    pub(crate) is_revoked: bool,
}

pub(crate) async fn get_key(
    rpc: &Rpc,
    account: Address,
    key_id: Address,
) -> Result<KeyInfo, CallError> {
    let out = contract_call(
        rpc,
        ACCOUNT_KEYCHAIN_ADDRESS,
        "getKey(address,address)",
        &[Token::Address(account), Token::Address(key_id)],
        "getKey",
        5,
    )
    .await?;
    let mut dec = abi::Decoder::new(&out);
    let mut w = [[0u8; 32]; 5];
    for slot in &mut w {
        *slot = dec.word().map_err(|_| CallError::Overrun)?;
    }
    let expiry = u64::from_be_bytes(
        w[2][abi::WORD - 8..]
            .try_into()
            .map_err(|_| CallError::Overrun)?,
    );
    Ok(KeyInfo {
        signature_type: w[0][abi::WORD - 1],
        key_id: addr_word(&w[1]),
        expiry,
        enforce_limits: w[3][abi::WORD - 1] != 0,
        is_revoked: w[4][abi::WORD - 1] != 0,
    })
}

pub(crate) async fn quote_swap_exact_amount_out(
    rpc: &Rpc,
    token_in: Address,
    token_out: Address,
    amount_out: u128,
) -> Result<u128, CallError> {
    let out = contract_call(
        rpc,
        STABLECOIN_DEX_ADDRESS,
        "quoteSwapExactAmountOut(address,address,uint128)",
        &[
            Token::Address(token_in),
            Token::Address(token_out),
            Token::Uint(U256::from_u128(amount_out)),
        ],
        "quoteSwapExactAmountOut",
        1,
    )
    .await?;
    let w = abi::Decoder::new(&out)
        .word()
        .map_err(|_| CallError::Overrun)?;
    Ok(u128::from_be_bytes(
        w[abi::WORD - 16..]
            .try_into()
            .map_err(|_| CallError::Overrun)?,
    ))
}

pub(crate) async fn send_raw_transaction_sync(
    rpc: &Rpc,
    transaction: &[u8],
) -> Result<Value, RpcFault> {
    rpc.call(
        "eth_sendRawTransactionSync",
        json!([hex::encode_prefixed(transaction)]),
    )
    .await
}
