use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode_sync::Atom;
use nanocode_tempo::{
    AccountSignature, Address, Call, CallScope, ClientData, ConfigurableAccountSignature,
    KeyAuthorization, P256Signature, PrimitiveSignature, SelectorRule, SignatureType,
    SignedKeyAuthorization, SigningKey, TempoSignature, TempoTransaction, abi, hex, sha256,
};
use serde::Deserialize;

use super::accounts::{
    self, AccountsError, PersistedCredentials, PersistedKeyError, PersistedKeyType, RpcCallScope,
    RpcKeyAuthorization,
};
use super::rpc::{Rpc, RpcFault};
use super::signing::{
    KeychainVersion, TempoSigningMode, build_tempo_signature_primitive, effective_signing_hash,
};
use super::tx::{self, TempoTransactionRequest};

const WORD: usize = 32;
const SELECTOR: usize = 4;
const ADDR_OFF: usize = WORD - nanocode_tempo::ADDRESS_BYTES;
const TIP20_PREFIX: [u8; 12] = [0x20, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum P256SignerError {
    InvalidPrivateKey,
}

impl fmt::Display for P256SignerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid P-256 private key")
    }
}

impl std::error::Error for P256SignerError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyError(String);

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyError {}

#[derive(Debug, Clone)]
pub(crate) enum PrepareError {
    Rpc(RpcFault),
    Local(String),
}

impl PrepareError {
    fn local(e: impl fmt::Display) -> Self {
        Self::Local(e.to_string())
    }
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(e) => write!(f, "{e}"),
            Self::Local(e) => write!(f, "local usage error: {e}"),
        }
    }
}

impl std::error::Error for PrepareError {}

#[derive(Clone)]
pub(crate) enum KeySigner {
    Secp256k1(SigningKey),
    P256 { key: SigningKey, pre_hash: bool },
}

impl fmt::Debug for KeySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeySigner")
            .field("address", &self.address())
            .field("signature_type", &self.signature_type())
            .finish_non_exhaustive()
    }
}

impl KeySigner {
    pub(crate) fn secp256k1(secret: &[u8]) -> Result<Self, PersistedKeyError> {
        SigningKey::secp256k1(secret)
            .map(Self::Secp256k1)
            .map_err(|_| PersistedKeyError::InvalidPrivateKey)
    }

    pub(crate) fn p256(secret: &[u8], pre_hash: bool) -> Result<Self, P256SignerError> {
        SigningKey::p256(secret)
            .map(|key| Self::P256 { key, pre_hash })
            .map_err(|_| P256SignerError::InvalidPrivateKey)
    }

    pub(crate) const fn signature_type(&self) -> SignatureType {
        match self {
            Self::Secp256k1(_) => SignatureType::Secp256k1,
            Self::P256 { .. } => SignatureType::P256,
        }
    }

    pub(crate) fn address(&self) -> Address {
        match self {
            Self::Secp256k1(k) | Self::P256 { key: k, .. } => k.address(),
        }
    }

    pub(crate) fn sign_hash(&self, hash: &[u8; WORD]) -> Result<PrimitiveSignature, KeyError> {
        match self {
            Self::Secp256k1(k) => k
                .sign_prehash(hash)
                .map(PrimitiveSignature::Secp256k1)
                .map_err(|e| KeyError(e.to_string())),
            Self::P256 { key, pre_hash } => {
                let d = if *pre_hash { sha256(hash) } else { *hash };
                let s = key.sign_prehash(&d).map_err(|e| KeyError(e.to_string()))?;
                let (x, y) = key.public_key();
                Ok(PrimitiveSignature::P256(P256Signature {
                    r: s.r,
                    s: s.s,
                    public_x: *x,
                    public_y: *y,
                    pre_hash: *pre_hash,
                }))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
struct AuthId {
    chain_id: u64,
    account: Address,
    key_id: Address,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct AuthorizationReservation {
    id: AuthId,
    generation: u64,
}

impl AuthorizationReservation {
    pub(crate) const fn account(&self) -> Address {
        self.id.account
    }

    pub(crate) const fn key_id(&self) -> Address {
        self.id.key_id
    }
}

#[derive(Clone, Default)]
struct ReservationState {
    next_gen: u64,
    active: BTreeMap<AuthId, u64>,
    observed: BTreeMap<u64, BTreeSet<AuthorizationReservation>>,
}

static RESERVATIONS: LazyLock<Atom<ReservationState>> = LazyLock::new(Atom::default);
static OWNERS: AtomicU64 = AtomicU64::new(0);

struct Owner(u64);

impl Drop for Owner {
    fn drop(&mut self) {
        let id = self.0;
        RESERVATIONS.update(|s| {
            s.observed.remove(&id);
        });
    }
}

#[derive(Clone)]
struct Reservations(Arc<Owner>);

impl Default for Reservations {
    fn default() -> Self {
        Self(Arc::new(Owner(OWNERS.fetch_add(1, Ordering::Relaxed))))
    }
}

impl Reservations {
    fn reserve(&self, id: AuthId) -> Result<(), KeyError> {
        let owner = self.0.0;
        RESERVATIONS.modify(|s| {
            if s.active.contains_key(&id) {
                return Err(KeyError(format!(
                    "Tempo key authorization for {} on account {} and chain {} is already in flight",
                    id.key_id, id.account, id.chain_id
                )));
            }
            let generation = s.next_gen.checked_add(1).ok_or_else(|| {
                KeyError("Tempo key-authorization reservation state is unavailable".to_owned())
            })?;
            s.next_gen = generation;
            s.active.insert(id, generation);
            s.observed
                .entry(owner)
                .or_default()
                .insert(AuthorizationReservation { id, generation });
            Ok(())
        })
    }

    fn release_owned(&self, r: AuthorizationReservation) {
        let owner = self.0.0;
        RESERVATIONS.update(|s| {
            if s.observed.get_mut(&owner).is_some_and(|set| set.remove(&r))
                && s.active.get(&r.id) == Some(&r.generation)
            {
                s.active.remove(&r.id);
            }
        });
    }

    fn resolve_on_chain(&self, id: AuthId) {
        let owner = self.0.0;
        RESERVATIONS.update(|s| {
            s.active.remove(&id);
            if let Some(set) = s.observed.get_mut(&owner) {
                set.retain(|r| r.id != id);
            }
        });
    }

    fn in_flight(&self) -> Vec<AuthorizationReservation> {
        let owner = self.0.0;
        RESERVATIONS.update(|s| {
            let Some(set) = s.observed.get_mut(&owner) else {
                return Vec::new();
            };
            set.retain(|r| s.active.get(&r.id) == Some(&r.generation));
            set.iter().copied().collect()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SignedTransaction {
    pub(crate) transaction: TempoTransaction,
    pub(crate) signature: TempoSignature,
}

impl SignedTransaction {
    pub(crate) fn encoded_2718(&self) -> Vec<u8> {
        self.transaction.encode_signed(&self.signature)
    }
}

fn check_auth(
    signed: &SignedKeyAuthorization,
    account: Address,
    key_id: Address,
    key_type: SignatureType,
    chain_id: u64,
) -> Result<(), &'static str> {
    let a = &signed.authorization;
    if a.key_id != key_id {
        Err("key ID does not match the selected signer")
    } else if a.key_type != key_type {
        Err("key type does not match the selected signer")
    } else if a.chain_id != chain_id {
        Err("chain ID does not match the selected key")
    } else if a.account.is_some_and(|x| x != account) {
        Err("account does not match the selected key")
    } else if a.account.is_none() && recover_signer(signed) != Some(account) {
        Err("signature does not recover the root account")
    } else {
        Ok(())
    }
}

fn check_opt<T: PartialEq + fmt::Display>(
    got: Option<T>,
    exp: T,
    what: &str,
) -> Result<(), KeyError> {
    match got.filter(|v| *v != exp) {
        Some(actual) => Err(KeyError(format!(
            "Tempo {what} mismatch: expected {exp}, got {actual}"
        ))),
        None => Ok(()),
    }
}

#[derive(Clone)]
pub(crate) struct AccessKey {
    account: Address,
    address: Address,
    chain_id: u64,
    signer: KeySigner,
    key_authorization: Option<Box<SignedKeyAuthorization>>,
    reservations: Reservations,
}

impl fmt::Debug for AccessKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessKey")
            .field("account", &self.account)
            .field("address", &self.address)
            .field("chain_id", &self.chain_id)
            .finish_non_exhaustive()
    }
}

impl AccessKey {
    pub(crate) fn wallet(account: Address, signer: KeySigner) -> Self {
        Self {
            account,
            address: signer.address(),
            chain_id: tx::CHAIN_ID,
            signer,
            key_authorization: None,
            reservations: Reservations::default(),
        }
    }

    pub(crate) fn mode(&self) -> TempoSigningMode {
        if self.account == self.address {
            TempoSigningMode::Direct
        } else {
            TempoSigningMode::Keychain {
                wallet: self.account,
                key_authorization: self.key_authorization.clone(),
                version: KeychainVersion::V2,
            }
        }
    }

    pub(crate) const fn account(&self) -> Address {
        self.account
    }

    pub(crate) const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    pub(crate) const fn signer(&self) -> &KeySigner {
        &self.signer
    }

    pub(crate) fn sign_hash(&self, hash: &[u8; WORD]) -> Result<PrimitiveSignature, KeyError> {
        self.signer.sign_hash(hash)
    }

    fn fill_request(&self, r: &mut TempoTransactionRequest) -> Result<(), KeyError> {
        if let Some(signed) = self.key_authorization.as_deref() {
            check_auth(
                signed,
                self.account,
                self.address,
                self.signer.signature_type(),
                self.chain_id,
            )
            .map_err(|e| KeyError(format!("invalid pending Tempo key authorization: {e}")))?;
        }
        check_opt(r.chain_id, self.chain_id, "access-key chain")?;
        r.chain_id = Some(self.chain_id);
        check_opt(r.from, self.account, "access-key sender")?;
        r.from = Some(self.account);
        check_opt(r.key_id, self.address, "access-key")?;
        r.key_id = (self.account != self.address).then_some(self.address);
        let st = self.signer.signature_type();
        if let Some(actual) = r.key_type.filter(|v| *v != st) {
            return Err(KeyError(format!(
                "Tempo signature type mismatch: expected {st:?}, got {actual:?}"
            )));
        }
        r.key_type = Some(st);
        if let Some(exp) = self.key_authorization.as_deref() {
            if r.key_authorization.as_ref().is_some_and(|a| a != exp) {
                return Err(KeyError(
                    "request key authorization does not match the selected Tempo ID access key"
                        .to_owned(),
                ));
            }
            r.key_authorization = Some(exp.clone());
        }
        Ok(())
    }

    fn sign_request(&self, mut r: TempoTransactionRequest) -> Result<SignedTransaction, KeyError> {
        self.fill_request(&mut r)?;
        let transaction = tx::transaction_from_request(&r).map_err(|m| KeyError(m.to_owned()))?;
        let mode = self.mode();
        let prim = self
            .signer
            .sign_hash(&effective_signing_hash(transaction.signature_hash(), &mode))?;
        let id = |key_id| AuthId {
            chain_id: self.chain_id,
            account: self.account,
            key_id,
        };
        match transaction.key_authorization.as_ref() {
            Some(a) => self.reservations.reserve(id(a.authorization.key_id))?,
            None => self.reservations.resolve_on_chain(id(self.address)),
        }
        Ok(SignedTransaction {
            transaction,
            signature: build_tempo_signature_primitive(prim, &mode),
        })
    }
}

#[derive(Clone)]
enum Source {
    Store {
        path: PathBuf,
        fallback_account: Address,
    },
    Local {
        account: Address,
        signer: KeySigner,
        signer_chain_id: Option<u64>,
        key_authorization: Option<Box<SignedKeyAuthorization>>,
    },
}

#[derive(Clone)]
pub(crate) struct Accounts {
    source: Source,
    chain_id: Option<u64>,
    reservations: Reservations,
}

impl fmt::Debug for Accounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("Accounts");
        match &self.source {
            Source::Store {
                path,
                fallback_account,
            } => {
                d.field("source", &"store")
                    .field("path", path)
                    .field("fallback_account", fallback_account);
            }
            Source::Local {
                account, signer, ..
            } => {
                d.field("source", &"local")
                    .field("account", account)
                    .field("key_id", &signer.address());
            }
        }
        d.field("chain_id", &self.chain_id).finish()
    }
}

impl Accounts {
    pub(crate) fn from_default_store() -> Result<Self, AccountsError> {
        let path = accounts::default_credentials_path()?;
        let fallback_account = accounts::load_credentials(&path)?.account.0;
        Ok(Self {
            source: Source::Store {
                path,
                fallback_account,
            },
            chain_id: None,
            reservations: Reservations::default(),
        })
    }

    pub(crate) fn from_access_key(k: AccessKey) -> Self {
        Self {
            chain_id: Some(k.chain_id),
            reservations: k.reservations,
            source: Source::Local {
                account: k.account,
                signer: k.signer,
                signer_chain_id: Some(k.chain_id),
                key_authorization: k.key_authorization,
            },
        }
    }

    pub(crate) const fn with_chain_id(mut self, chain_id: u64) -> Self {
        self.chain_id = Some(chain_id);
        self
    }

    pub(crate) const fn account(&self) -> Address {
        match &self.source {
            Source::Store {
                fallback_account, ..
            } => *fallback_account,
            Source::Local { account, .. } => *account,
        }
    }

    pub(crate) fn active_account(&self) -> Result<Address, AccountsError> {
        match &self.source {
            Source::Store { path, .. } => Ok(accounts::load_credentials(path)?.account.0),
            Source::Local { account, .. } => Ok(*account),
        }
    }

    pub(crate) fn wallet_agent(&self) -> Option<Address> {
        match &self.source {
            Source::Local {
                account,
                signer,
                key_authorization: None,
                ..
            } if signer.address() != *account => Some(signer.address()),
            _ => None,
        }
    }

    pub(crate) fn authorization_reservation(&self) -> Option<AuthorizationReservation> {
        let Source::Local {
            account,
            key_authorization: Some(a),
            ..
        } = &self.source
        else {
            return None;
        };
        let id = AuthId {
            chain_id: self.chain_id?,
            account: *account,
            key_id: a.authorization.key_id,
        };
        self.reservations
            .in_flight()
            .into_iter()
            .find(|r| r.id == id)
    }

    pub(crate) fn release_authorization(&self, reservation: AuthorizationReservation) {
        self.reservations.release_owned(reservation);
    }

    fn select(&self, req: Option<&TempoTransactionRequest>) -> Result<AccessKey, AccountsError> {
        match &self.source {
            Source::Store { path, .. } => {
                let state = accounts::load_credentials(path)?;
                let account = req.and_then(|r| r.from).unwrap_or(state.account.0);
                let chain_id = match req {
                    Some(r) => r
                        .chain_id
                        .or(self.chain_id)
                        .ok_or(AccountsError::MissingChainId)?,
                    None => self.chain_id.unwrap_or(state.chain_id),
                };
                let calls = req.map(|r| {
                    let mut v: Vec<_> =
                        r.calls.iter().map(|c| (c.to, c.input.as_slice())).collect();
                    if let Some(to) = r.to {
                        v.push((to, r.input.as_deref().unwrap_or_default()));
                    }
                    (!v.is_empty()).then_some(v)
                });
                select_access_key(
                    &state,
                    account,
                    chain_id,
                    req.map_or((None, None), |r| (r.key_id, r.key_type)),
                    calls.as_ref().map(|c| c.as_deref()),
                    unix_now(),
                    &self.reservations,
                )
            }
            Source::Local {
                account,
                signer,
                signer_chain_id,
                key_authorization,
            } => {
                let chain_id = req
                    .and_then(|r| r.chain_id)
                    .or(self.chain_id)
                    .or(*signer_chain_id)
                    .ok_or(AccountsError::MissingChainId)?;
                Ok(AccessKey {
                    account: *account,
                    address: signer.address(),
                    chain_id,
                    signer: signer.clone(),
                    key_authorization: key_authorization.clone(),
                    reservations: self.reservations.clone(),
                })
            }
        }
    }

    pub(crate) fn active_access_key(&self) -> Result<AccessKey, AccountsError> {
        self.select(None)
    }

    pub(crate) async fn prepare_request(
        &self,
        rpc: &Rpc,
        req: &mut TempoTransactionRequest,
    ) -> Result<Self, PrepareError> {
        if req.chain_id.is_none() {
            req.chain_id = Some(match self.chain_id {
                Some(id) => id,
                None => tx::chain_id(rpc).await.map_err(PrepareError::Rpc)?,
            });
        }
        let mut sel = self.select(Some(req)).map_err(PrepareError::local)?;
        let mut resolved = req.clone();
        sel.fill_request(&mut resolved)
            .map_err(PrepareError::local)?;
        let auth = resolve_key_authorization(rpc, &resolved).await?;
        if sel.key_authorization.is_some() {
            sel.key_authorization = auth.clone().map(Box::new);
        }
        req.key_authorization = auth;
        sel.fill_request(req).map_err(PrepareError::local)?;
        Ok(Self::from_access_key(sel))
    }

    pub(crate) fn sign_request(
        &self,
        mut req: TempoTransactionRequest,
    ) -> Result<SignedTransaction, KeyError> {
        if req.chain_id.is_none() {
            req.chain_id = Some(
                self.chain_id
                    .ok_or_else(|| KeyError(AccountsError::MissingChainId.to_string()))?,
            );
        }
        let sel = self
            .select(Some(&req))
            .map_err(|e| KeyError(e.to_string()))?;
        sel.fill_request(&mut req)
            .map_err(|_| KeyError(AccountsError::InvalidMetadata.to_string()))?;
        if matches!(&self.source, Source::Store { .. }) && sel.key_authorization.is_some() {
            return Err(KeyError(
                AccountsError::AuthorizationResolutionRequired.to_string(),
            ));
        }
        sel.sign_request(req)
    }
}

async fn resolve_key_authorization(
    rpc: &Rpc,
    req: &TempoTransactionRequest,
) -> Result<Option<SignedKeyAuthorization>, PrepareError> {
    let Some(signed) = req.key_authorization.as_ref() else {
        return Ok(None);
    };
    let account = req.from.ok_or_else(|| {
        PrepareError::local("Tempo access-key authorization requires a transaction sender")
    })?;
    let a = &signed.authorization;
    if let Some(exp) = req.chain_id.filter(|c| a.chain_id != *c) {
        return Err(PrepareError::local(format!(
            "Tempo key authorization chain is {}, expected {exp}",
            a.chain_id
        )));
    }
    if let Some(act) = a.account.filter(|x| *x != account) {
        return Err(PrepareError::local(format!(
            "Tempo key authorization account is {act}, expected {account}"
        )));
    }
    if a.expiry.is_some_and(|e| e <= unix_now()) {
        return Err(PrepareError::local("Tempo key authorization is expired"));
    }
    let Some(key_id) = req.key_id.filter(|id| *id == a.key_id) else {
        return Ok(Some(signed.clone()));
    };
    if req.key_type.is_some_and(|t| a.key_type != t) {
        return Err(PrepareError::local(
            "Tempo key authorization signature type does not match the selected signer",
        ));
    }
    let k = tx::get_key(rpc, account, key_id)
        .await
        .map_err(|e| match e {
            tx::CallError::Rpc(e) => PrepareError::Rpc(e),
            e => PrepareError::local(e),
        })?;
    if k.is_revoked {
        return Err(PrepareError::local(format!(
            "Tempo access key {key_id} for {account} has been revoked"
        )));
    }
    if k.key_id == Address::ZERO {
        return Ok(Some(signed.clone()));
    }
    if k.key_id != key_id {
        return Err(PrepareError::local(format!(
            "Account Keychain returned key {}, expected {key_id}",
            k.key_id
        )));
    }
    if k.expiry <= unix_now() {
        return Err(PrepareError::local(format!(
            "Tempo access key {key_id} for {account} has expired"
        )));
    }
    Ok(None)
}

#[derive(Deserialize)]
struct ClientDataJson<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    challenge: &'a str,
}

pub(crate) fn recover_signer(signed: &SignedKeyAuthorization) -> Option<Address> {
    let AccountSignature::Primitive(sig) = &signed.signature else {
        return None;
    };
    let hash = signed.authorization.signature_hash();
    match sig {
        PrimitiveSignature::WebAuthn(w) => {
            let c: ClientDataJson<'_> = serde_json::from_slice(w.client_data_json().ok()?).ok()?;
            w.recover(
                &hash,
                &ClientData {
                    kind: c.kind,
                    challenge: c.challenge,
                },
            )
            .ok()
        }
        s => s.recover(&hash).ok(),
    }
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn call_scopes_allow(scopes: Option<&[CallScope]>, target: &Address, input: &[u8]) -> bool {
    let Some(scopes) = scopes else {
        return true;
    };
    let Some(scope) = scopes.iter().find(|s| s.target == *target) else {
        return false;
    };
    if scope.selector_rules.is_empty() {
        return true;
    }
    let Some(sel) = input
        .get(..SELECTOR)
        .and_then(|s| <[u8; SELECTOR]>::try_from(s).ok())
    else {
        return false;
    };
    let Some(rule) = scope.selector_rules.iter().find(|r| r.selector == sel) else {
        return false;
    };
    if rule.recipients.is_empty() {
        return true;
    }
    input
        .get(SELECTOR..SELECTOR + WORD)
        .filter(|w| w[..ADDR_OFF].iter().all(|b| *b == 0))
        .and_then(|w| Address::from_slice(&w[ADDR_OFF..]).ok())
        .is_some_and(|r| rule.recipients.contains(&r))
}

pub(crate) fn calls_allowed(scopes: Option<&[CallScope]>, calls: &[Call]) -> bool {
    calls
        .iter()
        .all(|c| call_scopes_allow(scopes, &c.to, &c.input))
}

fn rpc_call_scopes(scopes: Vec<RpcCallScope>) -> Result<Vec<CallScope>, PersistedKeyError> {
    let recip_sels = [
        abi::selector("transfer(address,uint256)"),
        abi::selector(tx::SIGNATURE_APPROVE),
        abi::selector(tx::SIGNATURE_TRANSFER_WITH_MEMO),
    ];
    let mut targets = BTreeSet::new();
    scopes
        .into_iter()
        .map(|s| {
            let target = s.target.0;
            if target.is_zero() || !targets.insert(target) {
                return Err(PersistedKeyError::InvalidCallScope);
            }
            let mut sels = BTreeSet::new();
            let rules = s
                .selector_rules
                .into_iter()
                .map(|r| {
                    if !sels.insert(r.selector.0) {
                        return Err(PersistedKeyError::InvalidCallScope);
                    }
                    let recipients: Vec<Address> = r.recipients.into_iter().map(|x| x.0).collect();
                    let mut uniq = BTreeSet::new();
                    if !recipients.is_empty()
                        && (!target.as_bytes().starts_with(&TIP20_PREFIX)
                            || !recip_sels.contains(&r.selector.0)
                            || recipients.iter().any(|x| x.is_zero() || !uniq.insert(*x)))
                    {
                        return Err(PersistedKeyError::InvalidRecipientConstraint);
                    }
                    Ok(SelectorRule {
                        selector: r.selector.0,
                        recipients,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(CallScope {
                target,
                selector_rules: rules,
            })
        })
        .collect()
}

pub(crate) fn rpc_authorization(
    v: RpcKeyAuthorization,
) -> Result<SignedKeyAuthorization, PersistedKeyError> {
    let expiry = v
        .expiry
        .map(|e| {
            (e.0 != 0)
                .then_some(e.0)
                .ok_or(PersistedKeyError::ZeroAuthorizationExpiry)
        })
        .transpose()?;
    let authorization = KeyAuthorization {
        chain_id: v.chain_id.0,
        key_type: v.key_type.signature_type()?,
        key_id: v.key_id.0,
        expiry,
        limits: v.limits.map(|ls| ls.into_iter().map(Into::into).collect()),
        allowed_calls: v.allowed_calls.map(rpc_call_scopes).transpose()?,
        witness: v.witness.map(|w| w.0),
        is_admin: false,
        account: v.account.map(|a| a.0),
    };
    let signature = match v.signature.as_str() {
        Some(rlp) => {
            let sig = hex::decode(rlp)
                .and_then(ConfigurableAccountSignature::from_rlp)
                .map_err(PersistedKeyError::InvalidConfigurableSignature)?;
            if authorization.account != Some(sig.account()) {
                return Err(PersistedKeyError::ConfigurableAccountMismatch);
            }
            AccountSignature::Configurable(sig)
        }
        None => AccountSignature::Primitive(accounts::rpc_signature(&v.signature)?),
    };
    Ok(SignedKeyAuthorization {
        authorization,
        signature,
    })
}

fn select_access_key(
    creds: &PersistedCredentials,
    account: Address,
    chain_id: u64,
    (preferred, sig_type): (Option<Address>, Option<SignatureType>),
    intent: Option<Option<&[(Address, &[u8])]>>,
    now: u64,
    reservations: &Reservations,
) -> Result<AccessKey, AccountsError> {
    let missing = || AccountsError::MissingAccessKey { account, chain_id };
    if creds.account.0 != account || creds.chain_id != chain_id {
        return Err(missing());
    }
    let signer = match creds.key_type {
        PersistedKeyType::Secp256k1 => KeySigner::secp256k1(&creds.private_key.0).ok(),
        PersistedKeyType::P256 => KeySigner::p256(&creds.private_key.0, false).ok(),
        PersistedKeyType::WebAuthn | PersistedKeyType::Unsupported => None,
    }
    .ok_or_else(missing)?;
    let Ok(signed) = rpc_authorization(creds.key_authorization.clone()) else {
        return Err(missing());
    };
    let auth = &signed.authorization;
    if signer.address() == account
        || preferred.is_some_and(|p| p != signer.address())
        || sig_type.is_some_and(|t| signer.signature_type() != t)
        || auth.expiry.is_some_and(|e| e <= now)
        || check_auth(
            &signed,
            account,
            signer.address(),
            signer.signature_type(),
            chain_id,
        )
        .is_err()
    {
        return Err(missing());
    }
    if let Some(calls) = intent
        && (preferred.is_none() || calls.is_some())
        && let Some(scopes) = auth.allowed_calls.as_deref()
        && !calls.is_some_and(|cs| {
            cs.iter()
                .all(|(to, inp)| call_scopes_allow(Some(scopes), to, inp))
        })
    {
        return Err(missing());
    }
    Ok(AccessKey {
        account,
        address: signer.address(),
        chain_id,
        signer,
        key_authorization: Some(Box::new(signed)),
        reservations: reservations.clone(),
    })
}
