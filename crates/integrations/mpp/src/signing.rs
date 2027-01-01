use nanocode_tempo::{
    Address, CallScope, KeychainSignature, PrimitiveSignature, SignatureType,
    SignedKeyAuthorization, TempoSignature, TempoTransaction, U256,
};

use super::error::Fault;
use super::keys::{AccessKey, KeyError, KeySigner, SignedTransaction, calls_allowed, unix_now};
use super::rpc::Rpc;
use super::tx;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum KeychainVersion {
    #[default]
    V2,
}

#[derive(Clone, Debug, Default)]
pub(crate) enum TempoSigningMode {
    #[default]
    Direct,
    Keychain {
        wallet: Address,
        key_authorization: Option<Box<SignedKeyAuthorization>>,
        version: KeychainVersion,
    },
}

impl TempoSigningMode {
    #[allow(clippy::wrong_self_convention)]
    pub(crate) const fn from_address(&self, signer: Address) -> Address {
        match self {
            Self::Direct => signer,
            Self::Keychain { wallet, .. } => *wallet,
        }
    }

    pub(crate) fn call_scopes(&self) -> Option<&[CallScope]> {
        match self {
            Self::Keychain {
                key_authorization: Some(a),
                ..
            } => a.authorization.allowed_calls.as_deref(),
            _ => None,
        }
    }
}

pub(crate) fn effective_signing_hash(hash: [u8; 32], mode: &TempoSigningMode) -> [u8; 32] {
    match mode {
        TempoSigningMode::Direct => hash,
        TempoSigningMode::Keychain {
            wallet,
            version: KeychainVersion::V2,
            ..
        } => KeychainSignature::signing_hash(&hash, wallet),
    }
}

pub(crate) const fn build_tempo_signature_primitive(
    signature: PrimitiveSignature,
    mode: &TempoSigningMode,
) -> TempoSignature {
    match mode {
        TempoSigningMode::Direct => TempoSignature::Primitive(signature),
        TempoSigningMode::Keychain {
            wallet,
            version: KeychainVersion::V2,
            ..
        } => TempoSignature::Keychain(KeychainSignature {
            account: *wallet,
            signature,
        }),
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PrimitiveSigner {
    Key(KeySigner),
    Accounts(AccessKey),
}

impl From<KeySigner> for PrimitiveSigner {
    fn from(v: KeySigner) -> Self {
        Self::Key(v)
    }
}

impl From<AccessKey> for PrimitiveSigner {
    fn from(v: AccessKey) -> Self {
        Self::Accounts(v)
    }
}

impl PrimitiveSigner {
    const fn key(&self) -> &KeySigner {
        match self {
            Self::Key(s) => s,
            Self::Accounts(a) => a.signer(),
        }
    }

    pub(crate) const fn signature_type(&self) -> SignatureType {
        self.key().signature_type()
    }

    pub(crate) fn address(&self) -> Address {
        self.key().address()
    }

    pub(crate) fn sign_hash(&self, hash: &[u8; 32]) -> Result<PrimitiveSignature, KeyError> {
        self.key().sign_hash(hash)
    }
}

fn signed(
    tx: &TempoTransaction,
    signer: &PrimitiveSigner,
    mode: &TempoSigningMode,
) -> Result<TempoSignature, Fault> {
    if !calls_allowed(mode.call_scopes(), &tx.calls) {
        return Err(Fault::config(
            "a payment transaction call is outside the Tempo ID access key's scopes",
        ));
    }
    let hash = effective_signing_hash(tx.signature_hash(), mode);
    let sig = signer
        .sign_hash(&hash)
        .map_err(|e| Fault::http(format!("failed to sign transaction: {e}")))?;
    Ok(build_tempo_signature_primitive(sig, mode))
}

fn check_envelope(tx: &TempoTransaction) -> Result<(), Fault> {
    for (bad, msg) in [
        (
            tx.fee_payer_signature.is_none(),
            "fee payer envelope requires fee_payer_signature placeholder; build tx with TempoTxOptions { fee_payer: true }",
        ),
        (
            tx.fee_token.is_some(),
            "fee payer envelope must not include fee_token (server chooses)",
        ),
        (
            tx.nonce_key != U256::MAX,
            "fee payer envelope must use expiring nonce key (U256::MAX)",
        ),
        (
            tx.valid_before.is_none(),
            "fee payer envelope must include valid_before",
        ),
    ] {
        if bad {
            return Err(Fault::config(msg));
        }
    }
    Ok(())
}

pub(crate) async fn sign_and_encode_primitive_async(
    tx: TempoTransaction,
    signer: &PrimitiveSigner,
    mode: &TempoSigningMode,
) -> Result<Vec<u8>, Fault> {
    Ok(tx.encode_signed(&signed(&tx, signer, mode)?))
}

pub(crate) async fn sign_and_encode_fee_payer_envelope_primitive_async(
    tx: TempoTransaction,
    signer: &PrimitiveSigner,
    mode: &TempoSigningMode,
) -> Result<Vec<u8>, Fault> {
    let sender = mode.from_address(signer.address());
    check_envelope(&tx)?;
    Ok(tx.encode_fee_payer_envelope(&sender, &signed(&tx, signer, mode)?))
}

pub(crate) fn encode_signed_fee_payer_envelope(
    signed: SignedTransaction,
    sender: Address,
) -> Result<Vec<u8>, Fault> {
    check_envelope(&signed.transaction)?;
    Ok(signed
        .transaction
        .encode_fee_payer_envelope(&sender, &signed.signature))
}

pub(crate) async fn resolve_key_authorization(
    rpc: &Rpc,
    mode: &TempoSigningMode,
    key: Address,
) -> Result<Option<SignedKeyAuthorization>, Fault> {
    let TempoSigningMode::Keychain {
        wallet,
        key_authorization: Some(auth),
        ..
    } = mode
    else {
        return Ok(None);
    };
    let now = unix_now();
    if auth.authorization.expiry.is_some_and(|e| e <= now) {
        return Ok(None);
    }
    let info = tx::get_key(rpc, *wallet, key)
        .await
        .map_err(|e| Fault::http(format!("failed to query key authorization state: {e}")))?;
    Ok((info.key_id != key || info.is_revoked || info.expiry <= now).then(|| (**auth).clone()))
}
