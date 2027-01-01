use std::{fmt, fs, io, path::PathBuf, time::Duration};

use nanocode_http::{
    Url,
    header::{ACCEPT, CONTENT_TYPE},
};
use nanocode_tempo::{Address, hex};
use serde::Deserialize;
use serde_json::{Value, json};

use super::accounts::{self, AccountsError, PersistedCredentials, RpcKeyAuthorization};
use super::keys::{self, KeySigner};
use super::session::channel::{OPEN_SIGNATURE, TIP20_CHANNEL_RESERVE_ADDRESS, TOP_UP_SIGNATURE};
use super::tx::{self, PATH_USD, USDC};

pub const TEMPO_ID_URL: &str = "https://id.tempo.xyz";
pub const CLIENT_ID: &str = "nanocode";
pub(crate) const CHANNEL_SIGNATURES: [&str; 4] = [
    OPEN_SIGNATURE,
    TOP_UP_SIGNATURE,
    "requestClose((address,address,address,address,bytes32,address,bytes32))",
    "withdraw((address,address,address,address,bytes32,address,bytes32))",
];

#[derive(Debug)]
pub enum TempoIdError {
    Network(String),
    Refused {
        status: u16,
        error: String,
        description: Option<String>,
    },
    Denied,
    Expired,
    Invalid(String),
    Unsupported(u64),
    Store(io::Error),
    Accounts(AccountsError),
}

impl fmt::Display for TempoIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(e) => write!(f, "cannot reach Tempo ID: {e}"),
            Self::Refused {
                status,
                error,
                description: Some(d),
            } => {
                write!(f, "Tempo ID refused ({status} {error}): {d}")
            }
            Self::Refused {
                status,
                error,
                description: None,
            } => {
                write!(f, "Tempo ID refused ({status} {error})")
            }
            Self::Denied => f.write_str("the sign-in was denied in Tempo ID"),
            Self::Expired => f.write_str(
                "the Tempo ID code expired before it was approved; run /login tempo again",
            ),
            Self::Invalid(e) => write!(f, "Tempo ID answered unexpectedly: {e}"),
            Self::Unsupported(id) => write!(f, "nanocode has no MACH access key for chain {id}"),
            Self::Store(e) => write!(f, "cannot save the Tempo ID sign-in: {e}"),
            Self::Accounts(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for TempoIdError {}

impl From<AccountsError> for TempoIdError {
    fn from(error: AccountsError) -> Self {
        Self::Accounts(error)
    }
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    interval: Option<u64>,
    expires_in: u64,
}

#[derive(Deserialize)]
struct Grant {
    account: Option<String>,
    key_authorization: Value,
}

pub struct DeviceLogin {
    base: Url,
    device_code: String,
    user_code: String,
    verification_url: String,
    interval: Duration,
    deadline: u64,
    chain_id: u64,
    secret: [u8; 32],
    key_id: Address,
    path: PathBuf,
}

impl fmt::Debug for DeviceLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceLogin")
            .field("user_code", &self.user_code)
            .field("verification_url", &self.verification_url)
            .field("chain_id", &self.chain_id)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

fn inv(e: impl fmt::Display) -> TempoIdError {
    TempoIdError::Invalid(e.to_string())
}

pub fn access_key_request(key_id: Address, chain_id: u64, now: u64) -> Result<Value, TempoIdError> {
    let mach = tx::machine_token(chain_id).ok_or(TempoIdError::Unsupported(chain_id))?;
    let swapper = tx::machine_swapper(chain_id).ok_or(TempoIdError::Unsupported(chain_id))?;
    let sel = |sig: &str| hex::encode_prefixed(nanocode_tempo::abi::selector(sig));
    let addr = |a: Address| hex::encode_prefixed(a.as_bytes());
    let mut scopes = vec![
        json!({ "address": addr(mach), "selector": sel(tx::SIGNATURE_TRANSFER_WITH_MEMO) }),
        json!({ "address": addr(mach), "selector": sel(tx::SIGNATURE_APPROVE), "recipients": [addr(swapper)] }),
        json!({ "address": addr(swapper), "selector": sel(tx::SIGNATURE_SWAP_TO) }),
    ];
    scopes.extend(CHANNEL_SIGNATURES.map(
        |sig| json!({ "address": addr(TIP20_CHANNEL_RESERVE_ADDRESS), "selector": sel(sig) }),
    ));
    let fees: &[Address] = if chain_id == tx::CHAIN_ID {
        &[USDC, PATH_USD]
    } else {
        &[PATH_USD]
    };
    let limits: Vec<_> = std::iter::once((mach, 2_000_000u64))
        .chain(fees.iter().map(|&t| (t, 100_000)))
        .map(|(t, n)| json!({ "token": addr(t), "limit": format!("{n:#x}") }))
        .collect();
    Ok(json!({
        "address": addr(key_id),
        "chainId": format!("{chain_id:#x}"),
        "expiry": now + 24 * 60 * 60,
        "keyType": "secp256k1",
        "limits": limits,
        "scopes": scopes,
    }))
}

pub(crate) async fn post(url: Url, pairs: &[(&str, &str)]) -> Result<(u16, String), TempoIdError> {
    let mut form = Url::parse("http://form.invalid/").expect("static URL parses");
    form.query_pairs_mut().extend_pairs(pairs);
    let body = form.query().unwrap_or_default().as_bytes().to_vec();
    let net = |e: nanocode_http::Error| TempoIdError::Network(e.to_string());
    let resp = nanocode_http::client()
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(body)
        .send()
        .await
        .map(nanocode_http::decode_flate_response)
        .map_err(net)?;
    Ok((resp.status().as_u16(), resp.text().await.map_err(net)?))
}

async fn post_path(
    base: &Url,
    path: &str,
    pairs: &[(&str, &str)],
) -> Result<(u16, String), TempoIdError> {
    let url = base
        .join(path)
        .map_err(|e| inv(format_args!("{path}: {e}")))?;
    post(url, pairs).await
}

fn refusal(status: u16, text: &str) -> TempoIdError {
    let v = serde_json::from_str::<Value>(text).ok();
    match v.as_ref().and_then(|v| v["error"].as_str()) {
        Some(error) => TempoIdError::Refused {
            status,
            error: error.to_owned(),
            description: v
                .as_ref()
                .and_then(|v| v["error_description"].as_str())
                .map(str::to_owned),
        },
        None => TempoIdError::Refused {
            status,
            error: "unexpected_response".to_owned(),
            description: Some(text.chars().take(200).collect()),
        },
    }
}

impl DeviceLogin {
    pub async fn start(chain_id: u64) -> Result<Self, TempoIdError> {
        let base = Url::parse(TEMPO_ID_URL).map_err(inv)?;
        Self::start_at(base, chain_id, accounts::default_credentials_path()?).await
    }

    pub async fn start_at(base: Url, chain_id: u64, path: PathBuf) -> Result<Self, TempoIdError> {
        let mut secret = [0u8; 32];
        nanocode_platform::fill_random(&mut secret).map_err(TempoIdError::Store)?;
        let key_id = KeySigner::secp256k1(&secret).map_err(inv)?.address();
        let auth = nanocode_tempo::base64::encode_url(
            access_key_request(key_id, chain_id, keys::unix_now())?.to_string(),
        );
        let host = fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()));
        let device = host.map_or_else(|| "nanocode".to_owned(), |h| format!("nanocode on {h}"));
        let (status, text) = post_path(
            &base,
            "/device/code",
            &[
                ("client_id", CLIENT_ID),
                ("device", &device),
                ("scope", "openid"),
                ("key_authorization", &auth),
                ("funding_hint", "2"),
                ("funding_token", "MACH"),
            ],
        )
        .await?;
        if status != 200 {
            return Err(refusal(status, &text));
        }
        let code: DeviceCode = serde_json::from_str(&text).map_err(inv)?;
        Ok(Self {
            base,
            verification_url: code
                .verification_uri_complete
                .unwrap_or(code.verification_uri),
            device_code: code.device_code,
            user_code: code.user_code,
            interval: Duration::from_secs(code.interval.unwrap_or(1).max(1)),
            deadline: keys::unix_now().saturating_add(code.expires_in),
            chain_id,
            secret,
            key_id,
            path,
        })
    }

    pub fn user_code(&self) -> &str {
        &self.user_code
    }

    pub fn verification_url(&self) -> &str {
        &self.verification_url
    }

    pub const fn key_id(&self) -> Address {
        self.key_id
    }

    pub async fn poll(&self) -> Result<Option<Address>, TempoIdError> {
        let (status, text) = post_path(
            &self.base,
            "/oauth2/token",
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", CLIENT_ID),
                ("device_code", &self.device_code),
            ],
        )
        .await?;
        if status == 200 {
            return self.save(&text).map(Some);
        }
        let err = refusal(status, &text);
        let TempoIdError::Refused { error, .. } = &err else {
            return Err(err);
        };
        match error.as_str() {
            "authorization_pending" => Ok(None),
            "slow_down" => Err(TempoIdError::Refused {
                status,
                error: error.clone(),
                description: None,
            }),
            "access_denied" => Err(TempoIdError::Denied),
            "expired_token" => Err(TempoIdError::Expired),
            _ => Err(err),
        }
    }

    pub async fn complete(mut self) -> Result<Address, TempoIdError> {
        while keys::unix_now() < self.deadline {
            nanocode_platform::sleep(self.interval).await;
            match self.poll().await {
                Ok(Some(account)) => return Ok(account),
                Ok(None) => {}
                Err(TempoIdError::Refused { error, .. }) if error == "slow_down" => {
                    self.interval += Duration::from_secs(5);
                }
                Err(e) => return Err(e),
            }
        }
        Err(TempoIdError::Expired)
    }

    fn save(&self, text: &str) -> Result<Address, TempoIdError> {
        let grant: Grant = serde_json::from_str(text).map_err(inv)?;
        let auth = RpcKeyAuthorization::deserialize(&grant.key_authorization)
            .map_err(|e| inv(format_args!("key_authorization: {e}")))?;
        let signed = keys::rpc_authorization(auth)
            .map_err(|e| inv(format_args!("key_authorization: {e}")))?;
        if signed.authorization.key_id != self.key_id
            || signed.authorization.chain_id != self.chain_id
        {
            return Err(inv("key_authorization names another key or chain"));
        }
        let grant_account = grant
            .account
            .map(|a| a.parse().map_err(|_| inv(format_args!("account {a}"))))
            .transpose()?;
        let account = match (signed.authorization.account, grant_account) {
            (Some(s), Some(g)) if s != g => {
                return Err(inv("key_authorization names another account"));
            }
            (Some(a), _) | (None, Some(a)) => a,
            (None, None) => keys::recover_signer(&signed)
                .ok_or_else(|| inv("key_authorization names no account"))?,
        };
        let credentials = json!({
            "account": hex::encode_prefixed(account.as_bytes()),
            "chain_id": self.chain_id,
            "key_type": "secp256k1",
            "private_key": hex::encode_prefixed(self.secret),
            "key_authorization": grant.key_authorization,
        });
        if PersistedCredentials::deserialize(&credentials)
            .map_err(inv)?
            .account
            .0
            != account
        {
            return Err(inv("account does not round-trip"));
        }
        accounts::write_private(
            &self.path,
            &self.path.with_extension("json.tmp"),
            credentials.to_string().as_bytes(),
            false,
            false,
            false,
        )
        .map_err(TempoIdError::Store)?;
        Ok(account)
    }
}

pub fn deposit_url(account: Address, chain_id: u64, amount: Option<&str>) -> String {
    let mut url = Url::parse(TEMPO_ID_URL).expect("static URL parses");
    url.set_path("/deposit");
    url.query_pairs_mut().extend_pairs([
        ("address", hex::encode_prefixed(account.as_bytes()).as_str()),
        (
            "chain",
            if chain_id == tx::CHAIN_ID {
                "mainnet"
            } else {
                "testnet"
            },
        ),
        ("client_id", CLIENT_ID),
        ("funding_token", "MACH"),
        (
            "funding_hint",
            amount.filter(|s| !s.is_empty()).unwrap_or("2"),
        ),
    ]);
    url.to_string()
}
