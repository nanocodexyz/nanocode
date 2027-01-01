use std::{
    fmt::Display,
    fs::{self, File},
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use nanocode_http::Url;
use nanocode_tempo::{
    Address, SigningKey, TEMPO_TRANSACTION_TYPE, U256,
    abi::{self, Token},
    base64, hex, keccak256,
    rlp::Reader,
    sha256,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    accounts,
    error::Fault,
    keys::{self, AccessKey, KeySigner},
    rpc::Rpc,
    session::channel::TIP20_CHANNEL_RESERVE_ADDRESS,
    tempo_id::{self, CHANNEL_SIGNATURES, CLIENT_ID, TEMPO_ID_URL},
    tx::{self, ACCOUNT_KEYCHAIN_ADDRESS, CHAIN_ID, MACH, SIGNATURE_TRANSFER_WITH_MEMO},
};

const CONFIGURABLE: Address = tx::address("aacc000000000000000000000000000000000000");
const WALLET_URL: &str = "https://wallet.tempo.xyz";
const GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const UNIT: u128 = 1_000_000;
pub const MONTHLY: u128 = 100 * UNIT;
const DAY: u64 = 24 * 60 * 60;
const MONTH: u64 = 30 * DAY;
const YEAR: u64 = 365 * DAY;
const SCOPES: [(Address, &[&str]); 2] = [
    (
        MACH,
        &[SIGNATURE_TRANSFER_WITH_MEMO, "transfer(address,uint256)"],
    ),
    (TIP20_CHANNEL_RESERVE_ADDRESS, &CHANNEL_SIGNATURES),
];

#[derive(Deserialize)]
pub struct Approval {
    pub verification_uri_complete: String,
    pub user_code: String,
    device_code: String,
    interval: u64,
    expires_in: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Owner {
    Guest {
        secret: [u8; 32],
    },
    Pending {
        secret: [u8; 32],
        commitment: [u8; 32],
        valid_before: u64,
        expiry: u64,
    },
    Passkey {
        expiry: u64,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    account: String,
    agent: [u8; 32],
    owner: Owner,
}

pub struct Wallet {
    path: PathBuf,
    account: Address,
    agent: KeySigner,
    stored: Stored,
}

pub struct Allowance {
    pub remaining: U256,
    pub resets_at: u64,
}

impl Allowance {
    pub fn days_until_reset(&self) -> u64 {
        self.resets_at
            .saturating_sub(keys::unix_now())
            .div_ceil(DAY)
    }
}

fn cfg(e: impl Display) -> Fault {
    Fault::config(e.to_string())
}

fn http_err(e: impl Display) -> Fault {
    Fault::http(e.to_string())
}

fn random() -> Result<[u8; 32], Fault> {
    let mut b = [0; 32];
    nanocode_platform::fill_random(&mut b)?;
    Ok(b)
}

fn save(path: &Path, stored: &Stored) -> Result<(), Fault> {
    let tmp = path.with_extension(hex::encode(random()?));
    Ok(accounts::write_private(
        path,
        &tmp,
        &serde_json::to_vec(stored)?,
        true,
        true,
        true,
    )?)
}

fn lock_file(path: &Path) -> Result<File, Fault> {
    Ok(accounts::open_private(
        &path.with_extension("lock"),
        false,
        false,
    )?)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Fault> + Send + 'static,
) -> Result<T, Fault> {
    nanocode_platform::spawn_blocking(f)
        .await
        .map_err(|e| Fault::Io(e.to_string()))?
}

fn field<'a>(v: &'a Value, name: &str) -> Result<&'a str, Fault> {
    v[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Fault::config(format!("missing {name} in wallet response")))
}

fn parse_addr(v: &Value, name: &str) -> Result<Address, Fault> {
    Ok(field(v, name)?.parse()?)
}

fn refused(v: &Value) -> Fault {
    let code = v
        .get("reason")
        .or_else(|| v.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("unexpected_response");
    let detail = v["error_description"].as_str().unwrap_or("request failed");
    Fault::http(format!("Tempo {code}: {detail}"))
}

async fn post_json(origin: &str, path: &str, body: Value) -> Result<(u16, Value), Fault> {
    let resp = nanocode_http::client()
        .post(format!("{origin}{path}"))
        .header(nanocode_http::header::CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .send()
        .await
        .map(nanocode_http::decode_flate_response)
        .map_err(http_err)?;
    let status = resp.status().as_u16();
    Ok((
        status,
        serde_json::from_slice(&resp.bytes().await.map_err(http_err)?)?,
    ))
}

async fn post_form(path: &str, pairs: &[(&str, &str)]) -> Result<(u16, Value), Fault> {
    let url = Url::parse(&format!("{TEMPO_ID_URL}{path}")).map_err(cfg)?;
    let (status, body) = tempo_id::post(url, pairs).await.map_err(http_err)?;
    Ok((status, serde_json::from_str(&body)?))
}

fn approval(origin: &str, (status, v): (u16, Value)) -> Result<Approval, Fault> {
    if status != 200 {
        return Err(refused(&v));
    }
    let code: Approval = serde_json::from_value(v)?;
    let link = Url::parse(&code.verification_uri_complete).map_err(cfg)?;
    if link.origin().ascii_serialization() != origin
        || code.interval == 0
        || code.user_code.is_empty()
    {
        return Err(Fault::config(
            "invalid wallet approval link or polling interval",
        ));
    }
    Ok(code)
}

async fn poll_device<Fut: Future<Output = Result<(u16, Value), Fault>>>(
    code: &Approval,
    expired: &str,
    mut poll: impl FnMut() -> Fut,
) -> Result<(u16, Value), Fault> {
    let deadline = keys::unix_now().saturating_add(code.expires_in);
    let mut wait = code.interval;
    while keys::unix_now().saturating_add(wait) < deadline {
        nanocode_platform::sleep(Duration::from_secs(wait)).await;
        let (status, body) = poll().await?;
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => wait = wait.saturating_add(5),
            _ => return Ok((status, body)),
        }
    }
    Err(Fault::config(expired))
}

const fn uint(v: u64) -> Token {
    Token::Uint(U256::from_u64(v))
}

fn authorize_call(key: Address, expiry: u64) -> Vec<u8> {
    use Token::{Address as Addr, Array as Arr, Bool, FixedBytes as Bytes, Tuple, Uint};
    let limits = vec![Tuple(vec![
        Addr(MACH),
        Uint(U256::from_u128(MONTHLY)),
        uint(MONTH),
    ])];
    let scopes = SCOPES.map(|(target, sigs)| {
        let rules = sigs
            .iter()
            .map(|sig| {
                let mut w = [0; 32];
                w[..abi::SELECTOR].copy_from_slice(&abi::selector(sig));
                Tuple(vec![Bytes(w), Arr(vec![])])
            })
            .collect();
        Tuple(vec![Addr(target), Arr(rules)])
    });
    abi::call(
        "authorizeKey(address,uint8,(uint64,bool,(address,uint256,uint64)[],bool,(address,(bytes4,address[])[])[]))",
        &[
            Addr(key),
            uint(0),
            Tuple(vec![
                uint(expiry),
                Bool(true),
                Arr(limits),
                Bool(false),
                Arr(scopes.into()),
            ]),
        ],
    )
}

fn upgrade_call(owner: Address) -> Vec<u8> {
    abi::call(
        "upgradeAccount(uint8,(address,uint8)[])",
        &[
            uint(1),
            Token::Array(vec![Token::Tuple(vec![Token::Address(owner), uint(1)])]),
        ],
    )
}

fn commitment(account: Address, owner: Address) -> [u8; 32] {
    let salt = keccak256(
        [
            b"tempo:configurable-account:upgrade".as_slice(),
            account.as_bytes(),
        ]
        .concat(),
    );
    keccak256(
        [
            b"tempo:configurable-account:config".as_slice(),
            &salt,
            &1u64.to_be_bytes(),
            &[1, 1],
            owner.as_bytes(),
            &[1],
        ]
        .concat(),
    )
}

fn read_call<'a>(calls: &mut Reader<'a>, expected: Address) -> Result<&'a [u8], Fault> {
    let mut e = calls.list()?;
    if Address(e.fixed()?) != expected || !e.bytes()?.is_empty() {
        return Err(Fault::config("unexpected claim target or value"));
    }
    let input = e.bytes()?;
    e.finish()?;
    Ok(input)
}

fn read_fees(tx: &mut Reader<'_>) -> Result<u128, Fault> {
    let amt = |r: &mut Reader<'_>| {
        U256::from_be_slice(r.uint(size_of::<u128>())?)?
            .to_u128()
            .ok_or_else(|| Fault::config("invalid claim fee"))
    };
    let (priority, fee, gas) = (amt(tx)?, amt(tx)?, tx.u64()?);
    if priority > fee || gas == 0 {
        return Err(Fault::config("invalid claim gas or priority fee"));
    }
    fee.checked_mul(u128::from(gas))
        .ok_or_else(|| Fault::config("claim fee overflow"))
}

fn validate_terms(tx: &mut Reader<'_>, fee: u128) -> Result<u64, Fault> {
    tx.list()?.finish()?;
    if tx.fixed::<32>()? != [0xff; 32] || tx.u64()? != 0 {
        return Err(Fault::config("claim must use an expiring nonce"));
    }
    let (now, before, after) = (keys::unix_now(), tx.u64()?, tx.u64()?);
    if before <= now || before > now + 360 || after > now + 60 || after >= before {
        return Err(Fault::config("unexpected claim validity window"));
    }
    let token = tx.bytes()?;
    let ok = match tx.bytes()? {
        [0] => token.is_empty(),
        [] => {
            fee > 0
                && fee <= 1_000_000_000_000_000_000
                && (token.is_empty()
                    || (token.len() == nanocode_tempo::ADDRESS_BYTES
                        && token.starts_with(&[0x20, 0xc0])))
        }
        _ => false,
    };
    if !ok {
        return Err(Fault::config(
            "unexpected claim fee payer, token or fee over $1",
        ));
    }
    tx.list()?.finish()?;
    tx.finish()?;
    Ok(before)
}

impl Wallet {
    fn path() -> Result<PathBuf, Fault> {
        Ok(accounts::default_credentials_path()
            .map_err(cfg)?
            .with_file_name("wallet.json"))
    }

    pub fn open() -> Result<(Self, bool), Fault> {
        Self::open_at(Self::path()?)
    }

    pub fn revision() -> Result<[u8; 32], Fault> {
        Ok(sha256(fs::read(Self::path()?)?))
    }

    pub fn fingerprint(&self) -> Result<[u8; 32], Fault> {
        Ok(sha256(serde_json::to_vec(&self.stored)?))
    }

    fn open_at(path: PathBuf) -> Result<(Self, bool), Fault> {
        accounts::create_private_dir(
            path.parent()
                .ok_or_else(|| Fault::config("wallet needs a directory"))?,
        )?;
        let mut created = false;
        if !path.try_exists()? {
            let guard = lock_file(&path)?;
            guard.lock()?;
            if !path.try_exists()? {
                let secret = random()?;
                let account = SigningKey::p256(&secret)?.address();
                let stored = Stored {
                    account: format!("{account:#x}"),
                    agent: random()?,
                    owner: Owner::Guest { secret },
                };
                SigningKey::secp256k1(&stored.agent)?;
                save(&path, &stored)?;
                created = true;
            }
            drop(guard);
        }
        let stored: Stored = serde_json::from_slice(&fs::read(&path)?)?;
        let account: Address = stored.account.parse()?;
        let agent = KeySigner::secp256k1(&stored.agent).map_err(cfg)?;
        if account.is_zero() || agent.address() == account {
            return Err(Fault::config("invalid wallet keys"));
        }
        let wallet = Self {
            path,
            account,
            agent,
            stored,
        };
        if wallet.root()?.is_some_and(|k| k.address() != account) {
            return Err(Fault::config("wallet key does not match the saved account"));
        }
        Ok((wallet, created))
    }

    pub const fn account(&self) -> Address {
        self.account
    }

    pub fn access_key(&self) -> Address {
        self.agent.address()
    }

    pub const fn protected(&self) -> bool {
        matches!(self.stored.owner, Owner::Passkey { .. })
    }

    pub const fn pending(&self) -> bool {
        matches!(self.stored.owner, Owner::Pending { .. })
    }

    fn root(&self) -> Result<Option<SigningKey>, Fault> {
        match &self.stored.owner {
            Owner::Guest { secret } | Owner::Pending { secret, .. } => {
                Ok(Some(SigningKey::p256(secret)?))
            }
            Owner::Passkey { .. } => Ok(None),
        }
    }

    fn guest(&self) -> Result<SigningKey, Fault> {
        self.root()?
            .ok_or_else(|| Fault::config("a passkey already owns this wallet"))
    }

    fn public_key(&self) -> Result<String, Fault> {
        let guest = self.guest()?;
        let (x, y) = guest.public_key();
        Ok(format!("0x04{}{}", hex::encode(x), hex::encode(y)))
    }

    fn sign_prehash(&self, digest: &[u8; 32]) -> Result<String, Fault> {
        let sig = self.guest()?.sign_prehash(digest)?;
        Ok(hex::encode_prefixed([sig.r, sig.s].concat()))
    }

    pub(crate) fn signer(&self) -> Result<AccessKey, Fault> {
        let key = match self.stored.owner {
            Owner::Guest { secret } => KeySigner::p256(&secret, false).map_err(cfg)?,
            Owner::Passkey { expiry } if expiry > keys::unix_now() => self.agent.clone(),
            Owner::Passkey { .. } => {
                return Err(Fault::config(
                    "wallet access key expired. Open /wallet to manage it",
                ));
            }
            Owner::Pending { .. } => {
                return Err(Fault::config(
                    "wallet upgrade pending. Run /wallet 2fa to check it",
                ));
            }
        };
        Ok(AccessKey::wallet(self.account, key))
    }

    pub(crate) fn voucher(&self) -> KeySigner {
        self.agent.clone()
    }

    fn rpc() -> Result<Rpc, Fault> {
        Ok(Rpc::new(None, tx::settlement_rpc_url(CHAIN_ID)?))
    }

    pub async fn balance(&self) -> Result<U256, Fault> {
        tx::balance_of(&Self::rpc()?, MACH, self.account)
            .await
            .map_err(|e| Fault::http(format!("MACH balance: {e}")))
    }

    pub async fn allowance(&self) -> Result<Option<Allowance>, Fault> {
        if !self.protected() {
            return Ok(None);
        }
        let (rpc, key) = (Self::rpc()?, self.access_key());
        let info = tx::get_key(&rpc, self.account, key)
            .await
            .map_err(http_err)?;
        if info.key_id != key
            || info.is_revoked
            || info.expiry <= keys::unix_now()
            || !info.enforce_limits
        {
            return Err(Fault::config(
                "wallet access key missing, revoked, expired or unrestricted",
            ));
        }
        remaining(&rpc, self.account, key).await.map(Some)
    }

    pub async fn funding(&self, amount: Option<&str>) -> Result<String, Fault> {
        if self.pending() {
            return Err(Fault::config(
                "run /wallet 2fa to finish the wallet upgrade first",
            ));
        }
        if self.protected() {
            let mut url = Url::parse(WALLET_URL).map_err(cfg)?;
            url.set_path("/agent");
            let chain = CHAIN_ID.to_string();
            url.query_pairs_mut().extend_pairs([
                ("action", "fund"),
                ("intent", "mach"),
                ("address", self.stored.account.as_str()),
                ("chainId", &chain),
            ]);
            if let Some(a) = amount {
                url.query_pairs_mut().append_pair("amount", a);
            }
            return Ok(url.to_string());
        }
        let (exp, checkout) = (keys::unix_now() + 300, base64::encode_url(random()?));
        let msg = format!(
            "tempo-id:guest\nchain_id={CHAIN_ID}\ncheckout={checkout}\nclient_id={CLIENT_ID}\nexp={exp}\nredirect_uri="
        );
        let req = base64::encode_url(
            json!({
                "chain_id": CHAIN_ID,
                "checkout": checkout,
                "client_id": CLIENT_ID,
                "exp": exp,
                "public_key": self.public_key()?,
                "redirect_uri": "",
                "signature": self.sign_prehash(&sha256(msg.as_bytes()))?,
            })
            .to_string(),
        );
        let reply = post_form(
            "/device/code",
            &[
                ("client_id", CLIENT_ID),
                ("chain_id", &CHAIN_ID.to_string()),
                ("device", "nanocode"),
                ("guest_request", &req),
                ("funding_hint", amount.unwrap_or("5")),
                ("funding_token", &format!("{MACH:#x}")),
            ],
        )
        .await?;
        Ok(approval(TEMPO_ID_URL, reply)?.verification_uri_complete)
    }

    async fn persist(&mut self, owner: Owner) -> Result<(), Fault> {
        let (path, mut stored) = (self.path.clone(), self.stored.clone());
        stored.owner = owner;
        self.stored = blocking(move || save(&path, &stored).map(|()| stored)).await?;
        Ok(())
    }

    async fn reconcile(&mut self) -> Result<(), Fault> {
        let Owner::Pending {
            secret,
            commitment,
            valid_before,
            expiry,
        } = self.stored.owner
        else {
            return Ok(());
        };
        let rpc = Self::rpc()?;
        let actual = read(
            &rpc,
            CONFIGURABLE,
            abi::call(
                "getConfigCommitment(address)",
                &[Token::Address(self.account)],
            ),
        )
        .await?;
        if actual == [0; 32] && keys::unix_now() > valid_before {
            return self.persist(Owner::Guest { secret }).await;
        }
        if actual != commitment {
            return Err(Fault::config(
                "passkey ownership not confirmed. Run /wallet 2fa to check again",
            ));
        }
        let key = self.access_key();
        let info = tx::get_key(&rpc, self.account, key)
            .await
            .map_err(http_err)?;
        if info.key_id != key
            || info.is_revoked
            || !info.enforce_limits
            || info.expiry != expiry
            || info.signature_type != 0
        {
            return Err(Fault::config(
                "passkey owner changed but the expected limited key is missing",
            ));
        }
        self.persist(Owner::Passkey { expiry }).await
    }

    fn claim_request(&self, expiry: u64) -> Result<Value, Fault> {
        let scopes: Vec<Value> = SCOPES
            .into_iter()
            .flat_map(|(t, sigs)| sigs.iter().map(move |s| json!({ "address": format!("{t:#x}"), "selector": hex::encode_prefixed(abi::selector(s)) })))
            .collect();
        Ok(json!({
            "chain": CHAIN_ID,
            "account": self.stored.account,
            "config": { "guest_public_key": self.public_key()? },
            "access_key": {
                "address": format!("{:#x}", self.access_key()),
                "expiry": expiry,
                "limits": [{ "token": format!("{MACH:#x}"), "limit": MONTHLY.to_string(), "period": MONTH }],
                "scopes": scopes,
            },
        }))
    }

    fn verify_claim(&self, pending: &Value, expiry: u64) -> Result<([u8; 32], u64, String), Fault> {
        let (bytes, digest) = (
            hex::decode(field(pending, "transaction")?)?,
            hex::decode_array::<32>(field(pending, "digest")?)?,
        );
        if keccak256(&bytes) != digest || expiry <= keys::unix_now() {
            return Err(Fault::config("claim digest mismatch or expired access key"));
        }
        let mut r = Reader::new(
            bytes
                .strip_prefix(&[TEMPO_TRANSACTION_TYPE])
                .ok_or_else(|| Fault::config("expected an unsigned Tempo transaction"))?,
        );
        let mut tx = r.list()?;
        r.finish()?;
        if tx.u64()? != CHAIN_ID {
            return Err(Fault::config("claim is for another chain"));
        }
        let fee = read_fees(&mut tx)?;
        let mut calls = tx.list()?;
        if read_call(&mut calls, ACCOUNT_KEYCHAIN_ADDRESS)?
            != authorize_call(self.access_key(), expiry)
        {
            return Err(Fault::config(
                "claim changed the agent key, limits or payment scopes",
            ));
        }
        let input = read_call(&mut calls, CONFIGURABLE)?;
        calls.finish()?;
        let owner = abi::Decoder::new(
            input
                .get(abi::SELECTOR + 96..)
                .ok_or_else(|| Fault::config("missing passkey"))?,
        )
        .address()?;
        if owner.is_zero()
            || owner == self.account
            || owner == self.access_key()
            || input != upgrade_call(owner)
        {
            return Err(Fault::config(
                "claim must transfer ownership to one new passkey",
            ));
        }
        Ok((
            commitment(self.account, owner),
            validate_terms(&mut tx, fee)?,
            self.sign_prehash(&digest)?,
        ))
    }

    pub async fn protect(&mut self, prompt: impl FnOnce(&Approval)) -> Result<(), Fault> {
        let path = self.path.clone();
        let (_guard, cur) = blocking(move || {
            let g = lock_file(&path)?;
            g.try_lock()
                .map_err(|e| Fault::config(format!("wallet busy: {e}")))?;
            Ok((g, Self::open_at(path)?.0))
        })
        .await?;
        if cur.account != self.account || cur.access_key() != self.access_key() {
            return Err(Fault::config("wallet changed before the upgrade"));
        }
        *self = cur;
        self.reconcile().await?;
        if self.protected() {
            return Ok(());
        }
        let expiry = keys::unix_now() + YEAR;
        let claim = base64::encode_url(self.claim_request(expiry)?.to_string());
        let reply = post_form(
            "/device/code",
            &[
                ("client_id", CLIENT_ID),
                ("device", "nanocode"),
                ("scope", "openid"),
                ("claim", &claim),
            ],
        )
        .await?;
        let code = approval(TEMPO_ID_URL, reply)?;
        prompt(&code);
        let poll_fields = [
            ("client_id", CLIENT_ID),
            ("grant_type", GRANT),
            ("device_code", code.device_code.as_str()),
        ];
        let (status, body) = poll_device(
            &code,
            "wallet approval expired. Run /wallet 2fa again",
            || post_form("/oauth2/token", &poll_fields),
        )
        .await?;
        match (status, body["error"].as_str()) {
            (_, Some("claim_pending")) if !self.pending() => {
                self.submit_claim(&body["claim"], expiry).await?;
                self.reconcile().await?;
                self.protected()
                    .then_some(())
                    .ok_or_else(|| Fault::config("wallet upgrade expired without confirmation"))
            }
            (200, _) => Err(Fault::config("Tempo ID returned no claim to sign")),
            _ => Err(refused(&body)),
        }
    }

    async fn submit_claim(&mut self, pending: &Value, expiry: u64) -> Result<(), Fault> {
        let Owner::Guest { secret } = self.stored.owner else {
            return Err(Fault::config("wallet upgrade already started"));
        };
        let id = field(pending, "id")?;
        let (commitment, valid_before, sig) = self.verify_claim(pending, expiry)?;
        self.persist(Owner::Pending {
            secret,
            expiry,
            commitment,
            valid_before,
        })
        .await?;
        let (status, res) = post_json(
            TEMPO_ID_URL,
            "/v1/account/claim",
            json!({ "id": id, "signature": sig }),
        )
        .await?;
        if status != 200 {
            return Err(refused(&res));
        }
        if parse_addr(&res, "account")? != self.account
            || res["chain_id"] != CHAIN_ID
            || parse_addr(&res["access_key"], "address")? != self.access_key()
            || res["access_key"]["expiry"] != expiry
        {
            return Err(Fault::config(
                "Tempo ID confirmed different wallet upgrade terms",
            ));
        }
        Ok(())
    }

    pub async fn update_limit(
        &self,
        amount: u128,
        prompt: impl FnOnce(&Approval),
    ) -> Result<(), Fault> {
        if !self.protected() || amount == 0 {
            return Err(Fault::config(
                "use /wallet 2fa before setting a positive MACH limit",
            ));
        }
        let verifier = base64::encode_url(random()?);
        let challenge = base64::encode_url(sha256(verifier.as_bytes()));
        let data = abi::call(
            "updateSpendingLimit(address,address,uint256)",
            &[
                Token::Address(self.access_key()),
                Token::Address(MACH),
                Token::Uint(U256::from_u128(amount)),
            ],
        );
        let req = json!({
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "message": { "type": "rpc-requests", "payload": [{
                "id": 1, "jsonrpc": "2.0", "method": "eth_sendTransactionSync",
                "context": { "chainId": CHAIN_ID, "account": self.stored.account },
                "params": [{
                    "feePayer": true,
                    "from": self.stored.account,
                    "chainId": format!("{CHAIN_ID:#x}"),
                    "to": format!("{ACCOUNT_KEYCHAIN_ADDRESS:#x}"),
                    "data": hex::encode_prefixed(data),
                }],
            }]},
            "meta": { "name": "nanocode" },
        });
        let code = approval(
            WALLET_URL,
            post_json(WALLET_URL, "/api/auth/device/register", req).await?,
        )?;
        prompt(&code);
        let (status, body) = poll_device(
            &code,
            "wallet approval expired. Run /wallet to check the current allowance",
            || {
                post_json(
                    WALLET_URL,
                    "/api/auth/device/token",
                    json!({ "code_verifier": verifier, "device_code": code.device_code, "grant_type": GRANT }),
                )
            },
        )
        .await?;
        if status != 200 {
            return Err(refused(&body));
        }
        let (resp, receipt) = (&body["payload"][0], &body["payload"][0]["result"]);
        if body["type"] != "rpc-responses"
            || resp["id"] != 1
            || receipt["status"] != "0x1"
            || parse_addr(receipt, "from")? != self.account
        {
            return Err(Fault::config(
                "wallet did not confirm the limit change. Check /wallet",
            ));
        }
        if !self
            .allowance()
            .await?
            .is_some_and(|l| l.remaining == U256::from_u128(amount))
        {
            return Err(Fault::config(
                "remaining allowance differs from the request. Check /wallet",
            ));
        }
        Ok(())
    }
}

pub(crate) async fn available(
    rpc: &Rpc,
    account: Address,
    key: Address,
    required: u128,
) -> Result<u128, Fault> {
    let left = remaining(rpc, account, key)
        .await?
        .remaining
        .to_u128()
        .ok_or_else(|| Fault::config("invalid MACH allowance"))?;
    if left < required || left == 0 {
        return Err(Fault::SpendingLimitExceeded {
            token: "MACH (base units)".to_owned(),
            limit: left.to_string(),
            required: required.to_string(),
        });
    }
    Ok(left)
}

async fn remaining(rpc: &Rpc, account: Address, key: Address) -> Result<Allowance, Fault> {
    let data = abi::call(
        "getRemainingLimitWithPeriod(address,address,address)",
        &[
            Token::Address(account),
            Token::Address(key),
            Token::Address(MACH),
        ],
    );
    let answer = read(rpc, ACCOUNT_KEYCHAIN_ADDRESS, data).await?;
    let mut dec = abi::Decoder::new(&answer);
    let remaining = dec.uint()?;
    let resets_at = dec
        .uint()?
        .to_u64()
        .ok_or_else(|| Fault::config("invalid allowance reset time"))?;
    dec.finish()?;
    Ok(Allowance {
        remaining,
        resets_at,
    })
}

async fn read(rpc: &Rpc, to: Address, input: Vec<u8>) -> Result<Vec<u8>, Fault> {
    let call = tx::TempoTransactionRequest {
        to: Some(to),
        input: Some(input),
        ..Default::default()
    };
    tx::eth_call(rpc, &call).await.map_err(http_err)
}
