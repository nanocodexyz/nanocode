use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use nanocode_http::{
    Request, Response, StatusCode, Url,
    header::{HeaderMap, HeaderValue},
};
use nanocode_sync::{
    Atom, SingleFlight, Slot,
    mpsc::{self, UnboundedReceiver, UnboundedSender},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Listeners, accounts,
    flow::{Exchange, HttpFault},
    http_client, notify,
    protocol::{Challenge, PAYMENT_RECEIPT_HEADER, decode_url, now_seconds},
    provider::Boxed,
};

const ATTESTATION_HEADER: &str = "identity-attestation";
const REQUIRED_HEADER: &str = "identity-attestation-required";
const DEFAULT_ISSUER: &str = "https://identity.mpp.tempo.xyz";
const EMAIL: &str = "email";
const CODE_ATTEMPTS: u32 = 3;
const CLOCK_TOLERANCE: i64 = 60;
const UNASKED: &str = "nanocode exec asks for the code only on a terminal and with --identity-email: run nanocode and answer with /pass, run exec in a terminal with --identity-email <address>, or give --identity-attestation <pass>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    Pass,
    Stdin,
    Nobody,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    token: String,
    received: i64,
    email: String,
}

#[derive(Clone)]
struct Claims {
    aud: String,
    iss: String,
    kind: String,
    iat: i64,
    exp: i64,
}

impl Claims {
    fn key(&self) -> String {
        key(&self.aud, &self.iss, &self.kind)
    }
}

#[derive(Clone)]
struct Held {
    token: String,
    claims: Claims,
    received: i64,
    owner: Option<String>,
}

impl Held {
    fn decode(token: &str, received: Option<i64>, owner: Option<String>) -> Result<Self, String> {
        let claims = claims(token).ok_or("the identity attestation is malformed")?;
        let received = received.unwrap_or(claims.iat);
        Ok(Self {
            token: token.to_owned(),
            claims,
            received,
            owner,
        })
    }

    fn serves(&self, email: Option<&str>) -> bool {
        email.is_none_or(|e| self.owner.as_deref().is_none_or(|o| o == e))
    }

    fn usable(&self, now: i64, paid: bool) -> bool {
        let margin = 300.min((self.claims.exp - self.received) / 2);
        self.claims.exp > now - CLOCK_TOLERANCE && (paid || self.claims.exp - now > margin)
    }
}

enum Answer {
    Email(String),
    Code(String),
    Decline,
}

impl Answer {
    fn parse(text: &str) -> Self {
        let t = text.trim();
        match t.strip_prefix("/pass").map_or(t, str::trim) {
            "" => Self::Decline,
            s if s.contains('@') => Self::Email(s.to_owned()),
            s => Self::Code(s.to_owned()),
        }
    }
}

type Rejected = (String, Vec<Vec<String>>, Vec<String>);

pub struct Identity {
    issuers: Vec<String>,
    email: Atom<Option<String>>,
    held: Atom<BTreeMap<String, Held>>,
    flight: SingleFlight<(String, Result<Option<String>, String>)>,
    answers: UnboundedSender<Answer>,
    inbox: Slot<UnboundedReceiver<Answer>>,
    client: Arc<Atom<Option<nanocode_http::Client>>>,
    listeners: Arc<Listeners>,
    asker: Asker,
    passes: Option<PathBuf>,
}

struct Lent<'a>(
    Option<UnboundedReceiver<Answer>>,
    &'a Slot<UnboundedReceiver<Answer>>,
);

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.0.take() {
            drop(self.1.put(rx));
        }
    }
}

impl Identity {
    pub fn new(
        client: Arc<Atom<Option<nanocode_http::Client>>>,
        listeners: Arc<Listeners>,
        issuers: &[String],
        email: Option<String>,
        attestations: &[String],
        asker: Asker,
    ) -> Result<Self, String> {
        let issuers = if issuers.is_empty() {
            vec![DEFAULT_ISSUER.to_owned()]
        } else {
            issuers
                .iter()
                .map(|i| i.trim().trim_end_matches('/').to_owned())
                .collect()
        };
        if let Some(iss) = issuers.iter().find(|i| !secure_text(i)) {
            return Err(format!(
                "identity issuer {iss} must be an https URL (http only on localhost)"
            ));
        }
        let email = email.filter(|e| !e.trim().is_empty());
        let passes = super::store::default_channel_database_path()
            .ok()
            .map(|p| p.with_file_name("mpp-passes"));
        let mut held: BTreeMap<String, Held> = passes
            .as_deref()
            .map(|dir| load(dir, &issuers, email.as_deref(), now_seconds()))
            .unwrap_or_default()
            .into_iter()
            .map(|e| (e.claims.key(), e))
            .collect();
        for token in attestations.iter().flat_map(|v| tokens(v)) {
            let entry = Held::decode(&token, None, None)?;
            held.insert(entry.claims.key(), entry);
        }
        let (answers, inbox) = mpsc::unbounded_channel();
        Ok(Self {
            issuers,
            email: Atom::new(email),
            held: Atom::new(held),
            flight: SingleFlight::default(),
            answers,
            inbox: Slot::new(Some(inbox)),
            client,
            listeners,
            asker,
            passes,
        })
    }

    pub fn answer(&self, text: &str) -> Option<String> {
        let ans = Answer::parse(text);
        if let Answer::Email(email) = &ans {
            drop(self.email.set(Some(email.clone())));
            self.held
                .update(|h| h.retain(|_, e| e.owner.as_deref() == Some(email)));
        }
        let waiting = self.inbox.is_empty();
        let reply = match (&ans, waiting) {
            (Answer::Decline, true) => Some("declined the email pass".to_owned()),
            (Answer::Email(_) | Answer::Code(_), true) => None,
            (Answer::Decline, false) => Some(
                "no email pass is waiting; /pass <email> sets the address the next one goes to"
                    .to_owned(),
            ),
            (Answer::Email(e), false) => Some(format!(
                "no email pass is waiting; the next one goes to {e}"
            )),
            (Answer::Code(_), false) => {
                Some("no email pass is waiting for a code; nothing was sent".to_owned())
            }
        };
        if waiting {
            drop(self.answers.send(ans));
        }
        reply
    }

    fn notice(&self, text: impl Into<String>) {
        notify(&self.listeners, Some(text.into()));
    }

    fn prove(&self, req: &mut Request) {
        if !secure(req.url()) {
            return;
        }
        let (aud, paid, now, email) = (
            req.url().origin().ascii_serialization(),
            paid(req.headers()),
            now_seconds(),
            self.email.read(Clone::clone),
        );
        let list: Vec<String> = self.held.read(|h| {
            h.values()
                .filter(|e| {
                    e.claims.aud == aud && e.usable(now, paid) && e.serves(email.as_deref())
                })
                .map(|e| e.token.clone())
                .collect()
        });
        if !list.is_empty()
            && let Ok(v) = HeaderValue::from_str(&list.join(", "))
        {
            req.headers_mut().insert(ATTESTATION_HEADER, v);
        }
    }

    async fn rejected(&self, resp: Response, sent: &Request) -> (Response, Option<Rejected>) {
        if !matches!(
            resp.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) || resp.url().origin() != sent.url().origin()
            || !secure(sent.url())
        {
            return (resp, None);
        }
        let (resp, groups) = match resp
            .headers()
            .get(REQUIRED_HEADER)
            .map(|v| v.to_str().map(requirements))
        {
            Some(Ok(g)) => (resp, g),
            Some(Err(_)) => return (resp, None),
            None if super::sim::mutated(super::sim::Mutation::IdentityNeedsHeader) => {
                return (resp, None);
            }
            None => refusal(resp).await,
        };
        if groups.is_empty() {
            return (resp, None);
        }
        let sent_tokens = sent
            .headers()
            .get(ATTESTATION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(tokens)
            .unwrap_or_default();
        (
            resp,
            Some((
                sent.url().origin().ascii_serialization(),
                groups,
                sent_tokens,
            )),
        )
    }

    fn trusted(&self, group: &[String], aud: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for raw in group {
            let iss = raw.trim_end_matches('/');
            if !trusts(&self.issuers, iss, aud) {
                continue;
            }
            let k = key(aud, iss, EMAIL);
            if !out.iter().any(|(known, _)| *known == k) {
                out.push((k, iss.to_owned()));
            }
        }
        out
    }

    fn held(&self, key: &str) -> Option<Held> {
        let email = self.email.read(Clone::clone);
        self.held
            .read(|h| h.get(key).filter(|e| e.serves(email.as_deref())).cloned())
    }

    #[inline(never)]
    fn retry<'a>(&'a self, (aud, groups, sent): Rejected) -> Boxed<'a, Option<HeaderValue>> {
        Box::pin(async move {
            let (mut got, mut fail, mut untrusted) =
                (Vec::<(String, String)>::new(), None, Vec::new());
            for group in groups {
                let alts = self.trusted(&group, &aud);
                if alts.is_empty() {
                    untrusted.extend(group);
                    continue;
                }
                if alts.iter().any(|(k, _)| got.iter().any(|(g, _)| g == k)) {
                    continue;
                }
                let keys: Vec<String> = alts.iter().map(|(k, _)| k.clone()).collect();
                let mut met = false;
                for (k, iss) in alts {
                    match self.obtain(&k, &iss, &aud, &sent).await {
                        Ok(Some(t)) => {
                            got.push((k, t));
                            met = true;
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            fail.get_or_insert(e);
                        }
                    }
                }
                if !met {
                    let now = now_seconds();
                    if let Some(found) = keys.into_iter().find_map(|k| {
                        let e = self.held(&k)?;
                        (e.claims.exp > now + CLOCK_TOLERANCE && !sent.contains(&e.token))
                            .then_some((k, e.token))
                    }) {
                        got.push(found);
                    }
                }
            }
            if got.is_empty() {
                match (fail, untrusted.first()) {
                    (Some(e), _) => self.notice(format!("email pass for {aud}: {e}")),
                    (None, Some(iss)) => self.notice(format!(
                        "{aud} asks for an email pass from {}: nanocode sends your address only to an issuer on {aud} or one given with --identity-issuer, so run it with --identity-issuer {iss} to get one there",
                        untrusted.join(" or ")
                    )),
                    (None, None) => {}
                }
                return None;
            }
            let mut value: Vec<String> = sent
                .into_iter()
                .filter(|t| claims(t).is_none_or(|c| !got.iter().any(|(k, _)| *k == c.key())))
                .collect();
            value.extend(got.into_iter().map(|(_, t)| t));
            HeaderValue::from_str(&value.join(", ")).ok()
        })
    }

    #[inline(never)]
    fn obtain<'a>(
        &'a self,
        key: &'a str,
        iss: &'a str,
        aud: &'a str,
        sent: &'a [String],
    ) -> Boxed<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let now = now_seconds();
            let rejected = match self.held(key) {
                Some(e)
                    if e.usable(now, true)
                        && !sent.contains(&e.token)
                        && (!sent.is_empty() || e.usable(now, false)) =>
                {
                    return Ok(Some(e.token));
                }
                Some(e) if !e.usable(now, true) || sent.contains(&e.token) => {
                    self.forget(key, &e.token).await;
                    Some(e.token)
                }
                _ => None,
            };
            loop {
                let (ran, outcome) = self
                    .flight
                    .run(|| async {
                        (
                            key.to_owned(),
                            self.acquire(key, iss, aud, rejected.as_deref()).await,
                        )
                    })
                    .await;
                if ran == key {
                    return outcome;
                }
                if let Some(e) = self
                    .held(key)
                    .filter(|e| Some(&e.token) != rejected.as_ref())
                {
                    return Ok(Some(e.token));
                }
            }
        })
    }

    #[inline(never)]
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        iss: &'a str,
        aud: &'a str,
        rejected: Option<&'a str>,
    ) -> Boxed<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            if let Some(entry) = self.recall(key, rejected).await {
                let token = entry.token.clone();
                self.held
                    .update(|h| h.insert(key.to_owned(), entry.clone()));
                return Ok(Some(token));
            }
            let mut lent = Lent(self.inbox.take(), &self.inbox);
            let inbox = lent
                .0
                .as_mut()
                .ok_or("another email pass is being asked for")?;
            while inbox.try_recv().is_ok() {}
            let email = match (self.email.read(Clone::clone), self.asker) {
                (_, Asker::Nobody) | (None, Asker::Stdin) => return Err(UNASKED.to_owned()),
                (Some(email), Asker::Pass | Asker::Stdin) => email,
                (None, Asker::Pass) => {
                    self.notice(format!("{aud} asks for an email pass from {iss}: /pass <email> to get a code, or /pass alone to decline"));
                    loop {
                        match inbox.recv().await {
                            Some(Answer::Email(e)) => break e,
                            Some(Answer::Code(_)) => self.notice(
                                "an email pass needs an email address first: /pass <email>",
                            ),
                            Some(Answer::Decline) | None => return Ok(None),
                        }
                    }
                }
            };
            let client = http_client(&self.client)?;
            let id = post_field(
                &client,
                iss,
                "/email/otp",
                json!({ "email": email, "audience": aud }),
                "id",
                "the issuer returned a malformed code request",
            )
            .await?;
            let mut failure = String::new();
            for attempt in 1..=CODE_ATTEMPTS {
                let how = match self.asker {
                    Asker::Stdin => format!(
                        "type it and press Enter (attempt {attempt} of {CODE_ATTEMPTS}), or an empty line to decline"
                    ),
                    Asker::Pass | Asker::Nobody => format!(
                        "/pass <code> (attempt {attempt} of {CODE_ATTEMPTS}), or /pass alone to decline"
                    ),
                };
                self.notice(format!(
                    "{iss} sent a code to {email} for {aud}: {how}{failure}"
                ));
                let code = loop {
                    match inbox.recv().await {
                        Some(Answer::Code(c)) => break c,
                        Some(Answer::Email(_)) => self.notice(format!("the code went to {email}: /pass <code>; the new address is used for the next email pass")),
                        Some(Answer::Decline) | None => return Ok(None),
                    }
                };
                let token = match post_field(
                    &client,
                    iss,
                    "/email/verify",
                    json!({ "id": id, "code": code }),
                    "attestation",
                    "the issuer returned a malformed attestation",
                )
                .await
                {
                    Ok(t) => t,
                    Err(e) if e.starts_with("400 ") => {
                        failure = format!("; {}", &e[4..]);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let entry = Held::decode(&token, Some(now_seconds()), Some(email.clone()))?;
                if entry.claims.key() != key {
                    return Err(
                        "the issuer returned an attestation for another audience".to_owned()
                    );
                }
                self.held
                    .update(|h| h.insert(key.to_owned(), entry.clone()));
                match self.remember(key, &entry, &email).await {
                    Ok(()) => self.notice(format!("email pass for {aud} verified")),
                    Err(e) => self.notice(format!(
                        "email pass for {aud} verified, kept for this session only: {e}"
                    )),
                }
                return Ok(Some(token));
            }
            Err(format!(
                "the code was rejected {CODE_ATTEMPTS} times{failure}"
            ))
        })
    }

    async fn recall(&self, key: &str, rejected: Option<&str>) -> Option<Held> {
        let path = pass_path(&self.passes.clone()?, key);
        let (issuers, email) = (self.issuers.clone(), self.email.read(Clone::clone));
        let (entry, owner) = nanocode_platform::spawn_blocking(move || read_pass(&path))
            .await
            .ok()?
            .ok()?;
        let fresh = entry.usable(now_seconds(), false) && Some(entry.token.as_str()) != rejected;
        (fresh && admitted(&entry, &owner, &issuers, email.as_deref())).then_some(entry)
    }

    async fn remember(&self, key: &str, entry: &Held, email: &str) -> Result<(), String> {
        let dir = self
            .passes
            .clone()
            .ok_or("nanocode found no home directory to keep it in")?;
        let (key, entry, email) = (key.to_owned(), entry.clone(), email.to_owned());
        nanocode_platform::spawn_blocking(move || {
            assert_eq!(entry.claims.key(), key);
            let bytes = serde_json::to_vec(&Stored {
                token: entry.token,
                received: entry.received,
                email,
            })?;
            let path = pass_path(&dir, &key);
            let temp = path.with_extension(format!("{}.tmp", std::process::id()));
            accounts::write_private(&path, &temp, &bytes, false, true, false)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    async fn forget(&self, key: &str, token: &str) {
        let Some(dir) = self.passes.clone() else {
            return;
        };
        let (path, token) = (pass_path(&dir, key), token.to_owned());
        let res = nanocode_platform::spawn_blocking(move || match read_pass(&path) {
            Ok((e, _)) if e.token == token => fs::remove_file(&path),
            _ => Ok(()),
        })
        .await;
        if let Ok(Err(error)) = res {
            nanocode_trace::warn!(target: "nanocode", error = %error, "a refused email pass stays on disk");
        }
    }
}

fn pass_path(dir: &Path, key: &str) -> PathBuf {
    let name: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    dir.join(format!("{name}.json"))
}

fn trusts(issuers: &[String], iss: &str, aud: &str) -> bool {
    issuers.iter().any(|k| k == iss)
        || (!super::sim::mutated(super::sim::Mutation::IdentityTrustsListedOnly)
            && Url::parse(iss).is_ok_and(|u| secure(&u) && u.origin().ascii_serialization() == aud))
}

fn admitted(entry: &Held, owner: &str, issuers: &[String], email: Option<&str>) -> bool {
    entry.claims.kind == EMAIL
        && trusts(issuers, &entry.claims.iss, &entry.claims.aud)
        && email.is_none_or(|e| e == owner)
}

fn read_pass(path: &Path) -> Result<(Held, String), String> {
    let bytes = fs::read(path).map_err(|e| e.kind().to_string())?;
    let s: Stored =
        serde_json::from_slice(&bytes).map_err(|_| "the stored email pass is malformed")?;
    let entry = Held::decode(&s.token, Some(s.received), Some(s.email.clone()))?;
    let dir = path
        .parent()
        .ok_or("the stored email pass has no directory")?;
    if pass_path(dir, &entry.claims.key()) != path {
        return Err("the stored email pass names another audience or issuer".to_owned());
    }
    Ok((entry, s.email))
}

fn load(dir: &Path, issuers: &[String], email: Option<&str>, now: i64) -> Vec<Held> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut held = Vec::new();
    for path in entries
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
    {
        let (entry, owner) = match read_pass(&path) {
            Ok(read) => read,
            Err(error) => {
                nanocode_trace::warn!(target: "nanocode", path = %path.display(), error = %error, "skipped a stored email pass");
                continue;
            }
        };
        if !entry.usable(now, true) {
            if let Err(error) = fs::remove_file(&path) {
                nanocode_trace::warn!(target: "nanocode", path = %path.display(), error = %error, "an expired email pass stays on disk");
            }
            continue;
        }
        if admitted(&entry, &owner, issuers, email) {
            held.push(entry);
        }
    }
    held
}

async fn post_field(
    client: &nanocode_http::Client,
    iss: &str,
    path: &str,
    body: Value,
    field: &str,
    malformed: &str,
) -> Result<String, String> {
    let url = Url::parse(&format!("{iss}{path}")).map_err(|e| e.to_string())?;
    if !secure(&url) {
        return Err("the issuer must be an https URL (http only on localhost)".to_owned());
    }
    let resp = client
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let detail = body["error"]
            .as_str()
            .map_or_else(|| format!("the issuer answered {status}"), str::to_owned);
        return Err(format!("{} {detail}", status.as_u16()));
    }
    body[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| malformed.to_owned())
}

pub struct Proved<'a, X> {
    pub exchange: X,
    pub identity: Option<&'a Identity>,
}

impl<X: Exchange> Exchange for Proved<'_, X> {
    type Error = X::Error;

    fn check_challenge(&self, challenge: &Challenge) -> Result<(), HttpFault> {
        self.exchange.check_challenge(challenge)
    }

    fn http_client(&self) -> Option<nanocode_http::Client> {
        self.exchange.http_client()
    }

    async fn send(&mut self, mut req: Request) -> Result<Response, X::Error> {
        let Some(id) = self.identity else {
            return self.exchange.send(req).await;
        };
        id.prove(&mut req);
        let resend = req.try_clone();
        let resp = self.exchange.send(req).await?;
        let Some(mut resend) = resend else {
            return Ok(resp);
        };
        let is_paid = paid(resend.headers());
        if is_paid && resp.headers().contains_key(PAYMENT_RECEIPT_HEADER) {
            return Ok(resp);
        }
        let (resp, rejected) = id.rejected(resp, &resend).await;
        let Some(rejected) = rejected else {
            return Ok(resp);
        };
        let Some(value) = id.retry(rejected).await else {
            return Ok(resp);
        };
        resend.headers_mut().insert(ATTESTATION_HEADER, value);
        if is_paid {
            let names: Vec<_> = resend
                .headers()
                .iter()
                .filter(|(_, v)| is_payment(v))
                .map(|(k, _)| k.clone())
                .collect();
            for name in names {
                resend.headers_mut().remove(name);
            }
        }
        self.exchange.send(resend).await
    }
}

fn key(aud: &str, iss: &str, kind: &str) -> String {
    format!("{aud} {iss} {kind}")
}

fn is_payment(v: &HeaderValue) -> bool {
    v.to_str()
        .ok()
        .and_then(|s| s.get(..8))
        .is_some_and(|s| s.eq_ignore_ascii_case("payment "))
}

fn paid(headers: &HeaderMap) -> bool {
    headers.values().any(is_payment)
}

fn secure(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1")),
        _ => false,
    }
}

fn secure_text(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| secure(&u))
}

fn tokens(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

fn claims(token: &str) -> Option<Claims> {
    if token.len() > 8_192 {
        return None;
    }
    let mut parts = token.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let p: Value = serde_json::from_slice(&decode_url(payload).ok()?).ok()?;
    Some(Claims {
        aud: p["aud"].as_str()?.to_owned(),
        iss: p["iss"].as_str()?.to_owned(),
        kind: p["type"].as_str()?.to_owned(),
        iat: p["iat"].as_i64()?,
        exp: p["exp"].as_i64()?,
    })
}

async fn refusal(resp: Response) -> (Response, Vec<Vec<String>>) {
    let (status, headers, url) = (resp.status(), resp.headers().clone(), resp.url().clone());
    let body = resp.bytes().await;
    let groups = body.as_deref().map(named).unwrap_or_default();
    (
        Response::from_stream(status, headers, url, nanocode_sync::stream::iter([body])),
        groups,
    )
}

fn named(body: &[u8]) -> Vec<Vec<String>> {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    if body["error"]["code"].as_str() != Some("email_verification_required") {
        return Vec::new();
    }
    let mut group = Vec::new();
    for word in body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || "(),".contains(c))
        .map(|w| w.trim_end_matches(['.', ';', ':']))
        .filter(|w| secure_text(w))
    {
        if !group.iter().any(|r| r == word) {
            group.push(word.to_owned());
        }
    }
    if group.is_empty() {
        Vec::new()
    } else {
        vec![group]
    }
}

fn requirements(value: &str) -> Vec<Vec<String>> {
    Fields {
        b: value.as_bytes(),
        i: 0,
    }
    .list()
    .unwrap_or_default()
    .into_iter()
    .map(|items| {
        items
            .into_iter()
            .filter_map(|item| match item {
                (Bare::Token(k), Some(Bare::Str(i))) if k == EMAIL && secure_text(&i) => Some(i),
                _ => None,
            })
            .collect::<Vec<_>>()
    })
    .filter(|g| !g.is_empty())
    .collect()
}

enum Bare {
    Token(String),
    Str(String),
    Other,
}

type Item = (Bare, Option<Bare>);

struct Fields<'a> {
    b: &'a [u8],
    i: usize,
}

impl Fields<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let ok = self.peek() == Some(byte);
        self.i += usize::from(ok);
        ok
    }

    fn skip_while(&mut self, pred: impl Fn(u8) -> bool) {
        while self.peek().is_some_and(&pred) {
            self.i += 1;
        }
    }

    fn skip(&mut self, set: &[u8]) {
        self.skip_while(|c| set.contains(&c));
    }

    fn list(mut self) -> Option<Vec<Vec<Item>>> {
        let mut out = Vec::new();
        self.skip(b" ");
        if self.peek().is_none() {
            return Some(out);
        }
        loop {
            out.push(if self.peek()? == b'(' {
                self.inner()?
            } else {
                vec![self.item()?]
            });
            self.skip(b" \t");
            if self.peek().is_none() {
                return Some(out);
            }
            if !self.eat(b',') {
                return None;
            }
            self.skip(b" \t");
            self.peek()?;
        }
    }

    fn inner(&mut self) -> Option<Vec<Item>> {
        self.i += 1;
        let mut out = Vec::new();
        loop {
            self.skip(b" ");
            if self.eat(b')') {
                self.params()?;
                return Some(out);
            }
            out.push(self.item()?);
            if !matches!(self.peek()?, b' ' | b')') {
                return None;
            }
        }
    }

    fn item(&mut self) -> Option<Item> {
        Some((self.bare()?, self.params()?))
    }

    fn params(&mut self) -> Option<Option<Bare>> {
        let mut iss = None;
        while self.eat(b';') {
            self.skip(b" ");
            let start = self.i;
            if !self
                .peek()
                .is_some_and(|c| c.is_ascii_lowercase() || c == b'*')
            {
                return None;
            }
            self.skip_while(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-.*".contains(&c)
            });
            let key = std::str::from_utf8(&self.b[start..self.i]).ok()?;
            let val = if self.eat(b'=') {
                self.bare()?
            } else {
                Bare::Other
            };
            if key == "issuer" {
                iss = Some(val);
            }
        }
        Some(iss)
    }

    fn bare(&mut self) -> Option<Bare> {
        match self.peek()? {
            b'"' => {
                self.i += 1;
                let mut s = String::new();
                loop {
                    match self.peek()? {
                        b'"' => {
                            self.i += 1;
                            return Some(Bare::Str(s));
                        }
                        b'\\' => {
                            self.i += 1;
                            let esc = self.peek()?;
                            if !matches!(esc, b'"' | b'\\') {
                                return None;
                            }
                            s.push(char::from(esc));
                        }
                        c @ 0x20..0x7f => s.push(char::from(c)),
                        _ => return None,
                    }
                    self.i += 1;
                }
            }
            c if c.is_ascii_alphabetic() || c == b'*' => {
                let start = self.i;
                self.skip_while(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~:/".contains(&c));
                Some(Bare::Token(
                    std::str::from_utf8(&self.b[start..self.i]).ok()?.to_owned(),
                ))
            }
            c if c.is_ascii_digit() || c == b'-' => {
                self.i += 1;
                self.skip(b"0123456789.");
                Some(Bare::Other)
            }
            b'?' => {
                self.i += 1;
                matches!(self.peek()?, b'0' | b'1').then(|| self.i += 1)?;
                Some(Bare::Other)
            }
            b':' => {
                self.i += 1;
                self.skip_while(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c));
                self.eat(b':').then_some(Bare::Other)
            }
            _ => None,
        }
    }
}
