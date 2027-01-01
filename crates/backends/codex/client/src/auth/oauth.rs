use std::{fmt::Write, sync::Arc};

use nanocode_platform::UNIX_EPOCH;
use nanocode_sys::base64::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{OpenAiAuthMode, OpenAiAuthSnapshot};

pub(super) const AUTH_ISSUER: &str = "https://auth.openai.com";
pub(super) const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

pub(super) struct ParsedClaims {
    pub(super) account_id: Option<String>,
    pub(super) email: Option<String>,
    pub(super) plan: Option<String>,
    pub(super) fedramp: Option<bool>,
}

#[derive(Default, Deserialize)]
struct IdClaims {
    #[serde(default)]
    email: Option<String>,
    #[serde(rename = "https://api.openai.com/profile", default)]
    profile: Option<ProfileClaims>,
    #[serde(rename = "https://api.openai.com/auth", default)]
    auth: AuthClaims,
}

#[derive(Deserialize)]
struct ProfileClaims {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Default, Deserialize)]
struct AuthClaims {
    #[serde(rename = "chatgpt_plan_type", default)]
    plan: Option<String>,
    #[serde(rename = "chatgpt_account_id", default)]
    account_id: Option<String>,
    #[serde(rename = "chatgpt_account_is_fedramp", default)]
    fedramp: Option<bool>,
}

#[derive(Default, Deserialize)]
struct ExpClaims {
    #[serde(default)]
    exp: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct OAuthTokens {
    pub(super) id_token: Option<String>,
    pub(super) access_token: Option<String>,
    pub(super) refresh_token: Option<String>,
}

#[derive(Serialize)]
pub(super) struct RefreshRequest<'a> {
    client_id: &'a str,
    grant_type: &'a str,
    refresh_token: &'a str,
}

pub(super) const fn refresh_request(refresh_token: &str) -> RefreshRequest<'_> {
    RefreshRequest {
        client_id: OAUTH_CLIENT_ID,
        grant_type: "refresh_token",
        refresh_token,
    }
}

pub(super) fn token_endpoint(issuer: &str) -> String {
    format!("{}/oauth/token", issuer.trim_end_matches('/'))
}

fn decode_jwt<T: DeserializeOwned>(jwt: &str) -> Result<T, String> {
    let payload = jwt
        .split('.')
        .nth(1)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "invalid JWT format".to_owned())?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| format!("invalid JWT payload: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JWT claims: {e}"))
}

pub(super) fn decode_id_claims(jwt: &str) -> Result<ParsedClaims, String> {
    let claims: IdClaims = decode_jwt(jwt)?;
    Ok(ParsedClaims {
        account_id: claims.auth.account_id,
        email: claims
            .email
            .or_else(|| claims.profile.and_then(|p| p.email)),
        plan: claims.auth.plan,
        fedramp: claims.auth.fedramp,
    })
}

pub(super) fn jwt_expiration(jwt: &str) -> Option<i64> {
    decode_jwt::<ExpClaims>(jwt).ok()?.exp
}

pub(super) fn jwt_expiration_millis(jwt: &str) -> Option<i64> {
    jwt_expiration(jwt)?.checked_mul(1_000)
}

pub(super) fn refresh_error_code(body: &[u8], top_level_code: bool) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let err = v.get("error").and_then(|e| match e {
        serde_json::Value::String(s) => Some(s.as_str()),
        serde_json::Value::Object(m) => m.get("code")?.as_str(),
        _ => None,
    });
    err.or_else(|| top_level_code.then(|| v.get("code")?.as_str()).flatten())
        .map(str::to_owned)
}

pub(super) fn is_permanent_refresh_error(status: u16, code: Option<&str>) -> bool {
    status == 401
        || matches!(
            code,
            Some("refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated")
        )
}

pub(super) fn chatgpt_snapshot(
    access_token: &str,
    account_id: &str,
    fedramp: bool,
    revision: u64,
) -> OpenAiAuthSnapshot {
    OpenAiAuthSnapshot::new(
        OpenAiAuthMode::ChatGpt,
        Arc::<str>::from(access_token),
        Some(Arc::<str>::from(account_id)),
        fedramp,
        revision,
    )
}

pub(super) fn form_encode(fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        for (part, sep) in [(k, '='), (v, '\0')] {
            for b in part.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        out.push(char::from(b));
                    }
                    b' ' => out.push('+'),
                    _ => {
                        let _ = write!(out, "%{b:02X}");
                    }
                }
            }
            if sep != '\0' {
                out.push(sep);
            }
        }
    }
    out
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn unix_now() -> i64 {
    nanocode_platform::system_time()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

pub(super) fn unix_millis() -> i64 {
    nanocode_platform::system_time()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
