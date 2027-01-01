use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
};

use nanocode_tempo::{
    Address, P256Signature, PrimitiveSignature, Signature, SignatureType, U256, WebAuthnSignature,
    hex,
};
use serde::{Deserialize, Deserializer, de};
use serde_json::Value;

const CREDENTIALS: &str = "tempo-id/credentials.json";

#[derive(Debug)]
pub enum AccountsError {
    HomeUnavailable,
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Decode {
        path: PathBuf,
        source: serde_json::Error,
    },
    MissingChainId,
    AuthorizationResolutionRequired,
    MissingAccessKey {
        account: Address,
        chain_id: u64,
    },
    InvalidMetadata,
}

impl fmt::Display for AccountsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HomeUnavailable => f.write_str("home directory is unavailable"),
            Self::Read { path, source } => write!(
                f,
                "no Tempo ID sign-in at {}: {source}; /login tempo signs in",
                path.display()
            ),
            Self::Decode { path, source } => {
                write!(f, "invalid Tempo ID sign-in at {}: {source}", path.display())
            }
            Self::MissingChainId => f.write_str("the Tempo ID access key needs a chain ID"),
            Self::AuthorizationResolutionRequired => f.write_str(
                "the Tempo ID access key has an unresolved authorization; call prepare_request or use the payer as a provider filler",
            ),
            Self::MissingAccessKey { account, chain_id } => write!(
                f,
                "the Tempo ID sign-in has no usable access key for account {account} on chain {chain_id}"
            ),
            Self::InvalidMetadata => f.write_str("invalid Tempo ID transaction metadata"),
        }
    }
}

impl std::error::Error for AccountsError {}

fn de_str<'de, D: Deserializer<'de>, T, E: fmt::Display>(
    d: D,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> Result<T, D::Error> {
    parse(&String::deserialize(d)?).map_err(de::Error::custom)
}

#[derive(Clone, Copy)]
pub(crate) struct Hex(pub(crate) Address);

impl<'de> Deserialize<'de> for Hex {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        de_str(d, Address::from_str).map(Self)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Word(pub(crate) [u8; 32]);

impl<'de> Deserialize<'de> for Word {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        de_str(d, hex::decode_array).map(Self)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Quantity(pub(crate) U256);

impl<'de> Deserialize<'de> for Quantity {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Str(String),
        }
        match Raw::deserialize(d)? {
            Raw::Num(v) => Ok(Self(U256::from_u64(v))),
            Raw::Str(s) => s
                .strip_prefix("0x")
                .map_or_else(
                    || U256::from_str_radix(&s, 10),
                    |h| U256::from_str_radix(h, 16),
                )
                .map(Self)
                .map_err(de::Error::custom),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Quantity64(pub(crate) u64);

impl<'de> Deserialize<'de> for Quantity64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Quantity::deserialize(d)?
            .0
            .to_u64()
            .map(Self)
            .ok_or_else(|| de::Error::custom("integer exceeds u64"))
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct PersistedCredentials {
    pub(crate) account: Hex,
    pub(crate) chain_id: u64,
    pub(crate) key_type: PersistedKeyType,
    pub(crate) private_key: Word,
    pub(crate) key_authorization: RpcKeyAuthorization,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub(crate) enum PersistedKeyType {
    #[serde(rename = "secp256k1")]
    Secp256k1,
    #[serde(rename = "p256")]
    P256,
    #[serde(rename = "webAuthn")]
    WebAuthn,
    #[serde(other)]
    Unsupported,
}

impl PersistedKeyType {
    pub(crate) const fn signature_type(self) -> Result<SignatureType, PersistedKeyError> {
        match self {
            Self::Secp256k1 => Ok(SignatureType::Secp256k1),
            Self::P256 => Ok(SignatureType::P256),
            Self::WebAuthn => Ok(SignatureType::WebAuthn),
            Self::Unsupported => Err(PersistedKeyError::UnsupportedKeyType),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PersistedSelector(pub(crate) [u8; 4]);

impl<'de> Deserialize<'de> for PersistedSelector {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        de_str(d, |s| {
            hex::decode_array(s).map_err(|_| "call selector must be four-byte hex")
        })
        .map(Self)
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RpcKeyAuthorization {
    pub(crate) account: Option<Hex>,
    pub(crate) allowed_calls: Option<Vec<RpcCallScope>>,
    pub(crate) chain_id: Quantity64,
    pub(crate) expiry: Option<Quantity64>,
    pub(crate) key_id: Hex,
    pub(crate) key_type: PersistedKeyType,
    pub(crate) limits: Option<Vec<RpcTokenLimit>>,
    pub(crate) signature: Value,
    pub(crate) witness: Option<Word>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RpcCallScope {
    pub(crate) target: Hex,
    #[serde(default)]
    pub(crate) selector_rules: Vec<RpcSelectorRule>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct RpcSelectorRule {
    pub(crate) selector: PersistedSelector,
    #[serde(default)]
    pub(crate) recipients: Vec<Hex>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct RpcTokenLimit {
    pub(crate) token: Hex,
    pub(crate) limit: Quantity,
    pub(crate) period: Option<Quantity64>,
}

impl From<RpcTokenLimit> for nanocode_tempo::TokenLimit {
    fn from(v: RpcTokenLimit) -> Self {
        Self {
            token: v.token.0,
            limit: v.limit.0,
            period: v.period.map_or(0, |p| p.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersistedKeyError {
    UnsupportedKeyType,
    InvalidPrivateKey,
    UnsupportedAuthorizationSignature,
    InvalidConfigurableSignature(nanocode_tempo::Error),
    ConfigurableAccountMismatch,
    ZeroAuthorizationExpiry,
    InvalidCallScope,
    InvalidRecipientConstraint,
    InvalidYParity,
}

impl fmt::Display for PersistedKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedKeyType => "unsupported access-key type",
            Self::InvalidPrivateKey => "invalid local private key",
            Self::UnsupportedAuthorizationSignature => {
                "unsupported key-authorization signature type"
            }
            Self::InvalidConfigurableSignature(e) => {
                return write!(f, "invalid configurable-account signature: {e}");
            }
            Self::ConfigurableAccountMismatch => {
                "configurable-account signature does not match the key-authorization account"
            }
            Self::ZeroAuthorizationExpiry => "key-authorization expiry must be non-zero",
            Self::InvalidCallScope => "call-scope targets and selectors must be unique and nonzero",
            Self::InvalidRecipientConstraint => {
                "recipient constraints require a TIP-20 transfer or approve selector"
            }
            Self::InvalidYParity => "invalid secp256k1 y parity",
        })
    }
}

impl std::error::Error for PersistedKeyError {}

pub(crate) fn rpc_signature(value: &Value) -> Result<PrimitiveSignature, PersistedKeyError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Raw {
        #[serde(rename = "type")]
        kind: String,
        r: Quantity,
        s: Quantity,
        y_parity: Option<Quantity>,
        pub_key_x: Option<Quantity>,
        pub_key_y: Option<Quantity>,
        #[serde(default)]
        pre_hash: bool,
        webauthn_data: Option<String>,
    }
    let bad = || PersistedKeyError::UnsupportedAuthorizationSignature;
    let raw = Raw::deserialize(value).map_err(|_| bad())?;
    let (r, s) = (raw.r.0.to_be_bytes(), raw.s.0.to_be_bytes());
    let xy = || {
        Ok((
            raw.pub_key_x.ok_or_else(bad)?.0.to_be_bytes(),
            raw.pub_key_y.ok_or_else(bad)?.0.to_be_bytes(),
        ))
    };
    match raw.kind.as_str() {
        "secp256k1" => {
            let y_parity = match raw.y_parity.ok_or_else(bad)?.0 {
                v if v == U256::ZERO => false,
                v if v == U256::ONE => true,
                _ => return Err(PersistedKeyError::InvalidYParity),
            };
            Ok(PrimitiveSignature::Secp256k1(Signature { r, s, y_parity }))
        }
        "p256" => {
            let (public_x, public_y) = xy()?;
            Ok(PrimitiveSignature::P256(P256Signature {
                r,
                s,
                public_x,
                public_y,
                pre_hash: raw.pre_hash,
            }))
        }
        "webAuthn" => {
            let (public_x, public_y) = xy()?;
            let data = hex::decode(&raw.webauthn_data.ok_or_else(bad)?).map_err(|_| bad())?;
            Ok(PrimitiveSignature::WebAuthn(WebAuthnSignature {
                r,
                s,
                public_x,
                public_y,
                data,
            }))
        }
        _ => Err(bad()),
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

pub(crate) fn open_private(path: &Path, create_new: bool, truncate: bool) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(truncate);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)
}

pub(crate) fn write_private(
    path: &Path,
    temp: &Path,
    bytes: &[u8],
    create_new: bool,
    sync: bool,
    sync_dir: bool,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let mut file = open_private(temp, create_new, !create_new)?;
    let res = (|| {
        io::Write::write_all(&mut file, bytes)?;
        if sync {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(temp, path)?;
        let _ = sync_dir;
        #[cfg(unix)]
        if sync_dir && let Some(parent) = path.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(temp);
    }
    res
}

pub fn default_credentials_path() -> Result<PathBuf, AccountsError> {
    if let Some(dir) = std::env::var_os("NANOCODE_HOME").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(dir).join(CREDENTIALS));
    }
    #[cfg(target_os = "linux")]
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            nanocode_platform::unix::user_entry(nanocode_platform::unix::user_id())
                .ok()
                .flatten()
                .map(|u| u.home)
        });
    #[cfg(not(target_os = "linux"))]
    let home = std::env::home_dir();
    home.map(|dir| dir.join(".nanocode").join(CREDENTIALS))
        .ok_or(AccountsError::HomeUnavailable)
}

pub(crate) fn load_credentials(path: &Path) -> Result<PersistedCredentials, AccountsError> {
    let bytes = fs::read(path).map_err(|source| AccountsError::Read {
        path: path.to_owned(),
        source,
    })?;
    serde_json::from_slice(&bytes).map_err(|source| AccountsError::Decode {
        path: path.to_owned(),
        source,
    })
}

pub fn default_active_account() -> Result<Address, AccountsError> {
    load_credentials(&default_credentials_path()?).map(|c| c.account.0)
}
