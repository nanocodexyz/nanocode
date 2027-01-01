use nanocode_tempo::abi::{self, Token};
use nanocode_tempo::{Address, U256, hex, keccak256};
use serde_json::{Value, json};

use super::super::error::Fault;
use super::super::protocol::Challenge;
use super::super::rpc::Rpc;
use super::wire::{
    ChannelDescriptor, SESSION_PROTOCOL_LEGACY, SESSION_PROTOCOL_TIP1034, SessionRequest,
};

pub(crate) type Hash = [u8; 32];

pub(crate) const TIP20_CHANNEL_RESERVE_ADDRESS: Address = Address([
    0x4d, 0x50, 0x50, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
]);
pub(crate) const PRECOMPILE_MAX_CUMULATIVE_AMOUNT: u128 = (1 << 96) - 1;
pub(crate) const DEFAULT_CHAIN_ID: u64 = 4217;
pub(crate) const OPEN_SIGNATURE: &str = "open(address,address,address,uint96,bytes32,address)";
pub(crate) const TOP_UP_SIGNATURE: &str =
    "topUp((address,address,address,address,bytes32,address,bytes32),uint96)";

pub(crate) fn hash_text(hash: &Hash) -> String {
    hex::encode_prefixed(hash)
}

pub(crate) fn parse_hash(text: &str) -> Result<Hash, nanocode_tempo::Error> {
    hex::decode_array(text)
}

pub(crate) fn random_hash() -> Result<Hash, Fault> {
    let mut hash = [0u8; 32];
    nanocode_platform::fill_random(&mut hash)
        .map_err(|e| Fault::Internal(format!("randomness unavailable: {e}")))?;
    Ok(hash)
}

pub(crate) fn is_precompile_escrow(address: Address) -> bool {
    address == TIP20_CHANNEL_RESERVE_ADDRESS
}

pub(crate) fn resolve_chain_id(challenge: &Challenge) -> u64 {
    challenge
        .request
        .decode::<SessionRequest>()
        .ok()
        .and_then(|r| r.chain_id())
        .unwrap_or(DEFAULT_CHAIN_ID)
}

pub(crate) fn resolve_escrow(challenge: &Challenge, chain_id: u64) -> Result<Address, Fault> {
    let req = challenge.request.decode::<SessionRequest>().ok();
    let adv = req.as_ref().and_then(SessionRequest::escrow);
    let tip1034 = match req.as_ref().and_then(SessionRequest::session_protocol) {
        Some(SESSION_PROTOCOL_TIP1034) => true,
        Some(SESSION_PROTOCOL_LEGACY) => false,
        Some(other) => {
            return Err(Fault::config(format!(
                "unsupported Tempo session protocol {other:?}"
            )));
        }
        None => adv == Some(TIP20_CHANNEL_RESERVE_ADDRESS),
    };
    let trusted = if tip1034 {
        Some(TIP20_CHANNEL_RESERVE_ADDRESS)
    } else {
        match chain_id {
            DEFAULT_CHAIN_ID => "0x33b901018174DDabE4841042ab76ba85D4e24f25".parse().ok(),
            42431 => "0xe1c4d3dce17bc111181ddf716f75bae49e61a336".parse().ok(),
            _ => None,
        }
    };
    match (adv, trusted) {
        (Some(a), Some(t)) if a != t => Err(Fault::config(format!(
            "Tempo session escrow {a} does not match client escrow {t}"
        ))),
        (_, Some(t)) => Ok(t),
        (_, None) => Err(Fault::config(
            "No trusted escrowContract available. Provide it in parameters or use a supported chain.",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Descriptor {
    pub(crate) payer: Address,
    pub(crate) payee: Address,
    pub(crate) operator: Address,
    pub(crate) token: Address,
    pub(crate) salt: Hash,
    pub(crate) authorized_signer: Address,
    pub(crate) expiring_nonce_hash: Hash,
}

impl Descriptor {
    pub(crate) fn from_wire(d: &ChannelDescriptor) -> Result<Self, Fault> {
        fn f<T>(n: &str, r: Result<T, nanocode_tempo::Error>) -> Result<T, Fault> {
            r.map_err(|e| Fault::config(format!("invalid TIP-1034 descriptor {n}: {e}")))
        }
        Ok(Self {
            payer: f("payer", d.payer.parse())?,
            payee: f("payee", d.payee.parse())?,
            operator: f("operator", d.operator.parse())?,
            token: f("token", d.token.parse())?,
            salt: f("salt", parse_hash(&d.salt))?,
            authorized_signer: f("authorizedSigner", d.authorized_signer.parse())?,
            expiring_nonce_hash: f("expiringNonceHash", parse_hash(&d.expiring_nonce_hash))?,
        })
    }

    pub(crate) fn to_wire(self) -> ChannelDescriptor {
        ChannelDescriptor {
            payer: self.payer.to_string(),
            payee: self.payee.to_string(),
            operator: self.operator.to_string(),
            token: self.token.to_string(),
            salt: hash_text(&self.salt),
            authorized_signer: self.authorized_signer.to_string(),
            expiring_nonce_hash: hash_text(&self.expiring_nonce_hash),
        }
    }

    pub(crate) fn authority(self) -> Address {
        if self.authorized_signer == Address::ZERO {
            self.payer
        } else {
            self.authorized_signer
        }
    }

    fn tokens(self) -> Vec<Token> {
        vec![
            Token::Address(self.payer),
            Token::Address(self.payee),
            Token::Address(self.operator),
            Token::Address(self.token),
            Token::FixedBytes(self.salt),
            Token::Address(self.authorized_signer),
            Token::FixedBytes(self.expiring_nonce_hash),
        ]
    }

    pub(crate) fn channel_id(self, escrow: Address, chain_id: u64) -> Hash {
        let mut t = self.tokens();
        t.extend([
            Token::Address(escrow),
            Token::Uint(U256::from_u64(chain_id)),
        ]);
        keccak256(abi::encode(&t))
    }
}

pub(crate) fn wire_channel_id(
    d: &ChannelDescriptor,
    escrow: Address,
    chain_id: u64,
) -> Result<Hash, Fault> {
    Descriptor::from_wire(d).map(|d| d.channel_id(escrow, chain_id))
}

pub(crate) fn precompile_amount(value: u128, label: &str) -> Result<U256, Fault> {
    (value <= PRECOMPILE_MAX_CUMULATIVE_AMOUNT)
        .then(|| U256::from_u128(value))
        .ok_or_else(|| Fault::config(format!("{label} {value} exceeds precompile uint96 max")))
}

pub(crate) fn signing_hash(
    close: bool,
    channel_id: &Hash,
    cumulative_amount: u128,
    escrow: Address,
    chain_id: u64,
) -> Result<Hash, Fault> {
    let h = |b: &[u8]| Token::FixedBytes(keccak256(b));
    let kind: &[u8] = if close {
        b"CloseAuthorization(bytes32 channelId,uint96 cumulativeAmount)"
    } else {
        b"Voucher(bytes32 channelId,uint96 cumulativeAmount)"
    };
    let domain = keccak256(abi::encode(&[
        h(b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"),
        h(b"TIP20 Channel Reserve"),
        h(b"1"),
        Token::Uint(U256::from_u64(chain_id)),
        Token::Address(escrow),
    ]));
    let body = keccak256(abi::encode(&[
        h(kind),
        Token::FixedBytes(*channel_id),
        Token::Uint(precompile_amount(cumulative_amount, "cumulative_amount")?),
    ]));
    Ok(keccak256([&[0x19u8, 0x01][..], &domain, &body].concat()))
}

pub(crate) fn verify_voucher_signature(
    sig: &[u8],
    signer: Address,
    channel_id: &Hash,
    amount: u128,
    escrow: Address,
    chain_id: u64,
) -> Result<bool, Fault> {
    let hash = signing_hash(false, channel_id, amount, escrow, chain_id)?;
    let p = nanocode_tempo::PrimitiveSignature::from_bytes(sig)
        .map_err(|e| Fault::config(format!("invalid snapshot voucher signature: {e}")))?;
    Ok(p.to_bytes() == sig && p.recover(&hash).is_ok_and(|a| a == signer))
}

pub(crate) fn open_call(
    payee: Address,
    operator: Address,
    token: Address,
    deposit: u128,
    salt: Hash,
    authorized_signer: Address,
) -> Result<Vec<u8>, Fault> {
    Ok(abi::call(
        OPEN_SIGNATURE,
        &[
            Token::Address(payee),
            Token::Address(operator),
            Token::Address(token),
            Token::Uint(precompile_amount(deposit, "deposit")?),
            Token::FixedBytes(salt),
            Token::Address(authorized_signer),
        ],
    ))
}

pub(crate) fn top_up_call(descriptor: Descriptor, additional: u128) -> Result<Vec<u8>, Fault> {
    Ok(abi::call(
        TOP_UP_SIGNATURE,
        &[
            Token::Tuple(descriptor.tokens()),
            Token::Uint(precompile_amount(additional, "additional_deposit")?),
        ],
    ))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OnChainChannelState {
    pub(crate) settled: u128,
    pub(crate) deposit: u128,
    pub(crate) close_requested_at: u64,
}

pub(crate) async fn read_channel_state(
    rpc: &Rpc,
    channel_id: &Hash,
    block: Option<u64>,
) -> Result<OnChainChannelState, Fault> {
    let input = abi::call(
        "getChannelState(bytes32)",
        &[Token::FixedBytes(*channel_id)],
    );
    let block = block.map_or_else(
        || Value::from("pending"),
        |n| Value::from(format!("{n:#x}")),
    );
    let call = json!({
        "to": format!("{TIP20_CHANNEL_RESERVE_ADDRESS:#x}"),
        "input": hex::encode_prefixed(&input),
        "feeToken": null,
        "calls": [],
        "keyType": null,
        "keyData": null,
    });
    let read_err = |e: &dyn std::fmt::Display| {
        Fault::http(format!("failed to read TIP-1034 channel state: {e}"))
    };
    let raw: String = rpc
        .call_as("eth_call", json!([call, block]))
        .await
        .map_err(|e| read_err(&e))?;
    let data = hex::decode(&raw).map_err(|e| read_err(&e))?;
    let mut dec = abi::Decoder::new(&data);
    let mut low = |n: usize| -> Result<u128, Fault> {
        let w = dec
            .word()
            .map_err(|e| Fault::http(format!("failed to decode TIP-1034 channel state: {e}")))?;
        Ok(w[abi::WORD - n..]
            .iter()
            .fold(0u128, |v, &b| (v << 8) | u128::from(b)))
    };
    Ok(OnChainChannelState {
        settled: low(12)?,
        deposit: low(12)?,
        close_requested_at: low(4)? as u64,
    })
}
