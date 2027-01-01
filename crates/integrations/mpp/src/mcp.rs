use std::fmt::Write;

use nanocode_tempo::base64;
use serde_json::Value;

use super::error::Fault;
use super::flow::{self, Selection};
use super::protocol::{self, Challenge, Credential, Encoded, Receipt};
use super::provider::{ManagementTransport, PaymentContext, PaymentProvider, PendingPayment};

pub fn extract_challenges_from_data(payment_required: &Value) -> Option<Vec<Challenge>> {
    let challenges: Vec<Challenge> = payment_required
        .get("challenges")?
        .as_array()?
        .iter()
        .cloned()
        .filter_map(|mut c| {
            let obj = c.as_object_mut()?;
            let req = obj.get("request")?;
            if !req.is_string() {
                let enc = canonical_encoded(req);
                obj.insert("request".into(), Value::String(enc));
            }
            if !obj.contains_key("opaque")
                && let Some(meta) = obj.get("meta")
            {
                let enc = canonical_encoded(meta);
                obj.insert("opaque".into(), Value::String(enc));
            }
            serde_json::from_value(c).ok()
        })
        .collect();
    (!challenges.is_empty()).then_some(challenges)
}

fn decoded(encoded: &Encoded) -> Result<Value, Fault> {
    let bytes = protocol::decode_url(encoded.raw())?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Fault::InvalidChallenge(Some(format!("Invalid JSON in base64url: {e}"))))
}

pub fn credential_value(credential: &Credential) -> Result<Value, Fault> {
    let mut val = serde_json::to_value(credential).map_err(|e| Fault::Config(e.to_string()))?;
    let ch = val
        .get_mut("challenge")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| Fault::config("credential challenge is invalid"))?;
    ch.insert("request".into(), decoded(&credential.challenge.request)?);
    if let Some(opaque) = &credential.challenge.opaque {
        ch.insert("meta".into(), decoded(opaque)?);
    }
    Ok(val)
}

fn canonical_encoded(value: &Value) -> String {
    let mut out = String::new();
    canonical(value, &mut out);
    base64::encode_url(out.as_bytes())
}

fn canonical_number(number: &serde_json::Number, out: &mut String) {
    let Some(f) = number.as_f64().filter(|f| f.is_finite()) else {
        return out.push_str(&number.to_string());
    };
    if f == 0.0 {
        return out.push('0');
    }
    if f < 0.0 {
        out.push('-');
    }
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let d: String = mant.chars().filter(char::is_ascii_digit).collect();
    let (n, p) = (i32::try_from(d.len()).unwrap_or(i32::MAX), exp + 1);
    if (n..=21).contains(&p) {
        out.push_str(&d);
        out.extend(std::iter::repeat_n('0', (p - n) as usize));
    } else if (1..=21).contains(&p) {
        let (a, b) = d.split_at(p as usize);
        let _ = write!(out, "{a}.{b}");
    } else if (-5..=0).contains(&p) {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-p) as usize));
        out.push_str(&d);
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        if d.len() > 1 {
            let _ = write!(out, "{}.{}e{sign}{}", &d[..1], &d[1..], exp.abs());
        } else {
            let _ = write!(out, "{d}e{sign}{}", exp.abs());
        }
    }
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => canonical_number(n, out),
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            out.push('{');
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                canonical(v, out);
            }
            out.push('}');
        }
    }
}

#[derive(Clone)]
pub struct McpPayment<P> {
    provider: P,
    context: PaymentContext,
}

impl<P: PaymentProvider> McpPayment<P> {
    pub const fn new(provider: P, context: PaymentContext) -> Self {
        Self { provider, context }
    }

    pub const fn provider(&self) -> &P {
        &self.provider
    }

    pub async fn prepare(
        &self,
        challenges: &[Challenge],
    ) -> Result<Option<PendingPayment<P>>, Fault> {
        self.prepare_inner(challenges, None).await
    }

    pub async fn prepare_with_management(
        &self,
        challenges: &[Challenge],
        management: &dyn ManagementTransport,
    ) -> Result<Option<PendingPayment<P>>, Fault> {
        self.prepare_inner(challenges, Some(management)).await
    }

    pub fn record_receipt(&self, challenge: &Challenge, receipt: &Receipt) -> Option<u128> {
        self.provider
            .record_receipt(&self.context, challenge, receipt)
    }

    async fn prepare_inner(
        &self,
        challenges: &[Challenge],
        management: Option<&dyn ManagementTransport>,
    ) -> Result<Option<PendingPayment<P>>, Fault> {
        let mut hdrs = self.context.headers.get_all("accept-payment").iter();
        let first = hdrs.next();
        if hdrs.next().is_some() {
            return Ok(None);
        }
        let ranking = match first {
            Some(h) => {
                let bad = || Fault::config("invalid caller Accept-Payment header");
                let v = h.to_str().map_err(|_| bad())?;
                if v.split(',').all(|p| p.trim().is_empty()) {
                    return Ok(None);
                }
                protocol::preferences(v).ok_or_else(bad)?;
                Some(v.to_owned())
            }
            None => self.provider.accept_payment_header(),
        };
        let mut rem = challenges.to_vec();
        let mut fail = None;
        loop {
            let ch = match flow::select(
                &rem,
                ranking.as_deref(),
                |c| self.provider.supports(&c.method, &c.intent),
                |cs| self.provider.select_challenge(cs),
            ) {
                Selection::Chosen(c) => c,
                Selection::Expired(c) => return Err(fail.unwrap_or(Fault::Expired(c.expires))),
                Selection::None(_) => return fail.map_or(Ok(None), Err),
            };
            if flow::cross_realm_proof(&ch, &self.context.url, &self.context.headers) {
                return Err(Fault::config(
                    "refusing to sign Tempo proof for a different HTTP realm",
                ));
            }
            let paid = match management {
                Some(m) => {
                    self.provider
                        .pay_with_management(&ch, self.context.clone(), m)
                        .await
                }
                None => {
                    self.provider
                        .pay_with_context(&ch, self.context.clone())
                        .await
                }
            };
            match paid {
                Ok(cred) => return Ok(Some(PendingPayment::new(self.provider.clone(), ch, cred))),
                Err(e @ (Fault::OutcomeUnknown { .. } | Fault::SessionOutcomeUnknown { .. })) => {
                    return Err(e);
                }
                Err(e) => {
                    fail.get_or_insert(e);
                    rem.retain(|c| {
                        (&c.id, &c.method, &c.intent, &c.request)
                            != (&ch.id, &ch.method, &ch.intent, &ch.request)
                    });
                }
            }
        }
    }
}
