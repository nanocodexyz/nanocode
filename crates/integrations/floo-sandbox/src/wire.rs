use serde_json::Value;

use crate::error::Error;

pub const API_URL: &str = "https://api.getfloo.com";
pub const WIRE_VERSION: u32 = 1;
pub const WIRE_HEADER: &str = "Floo-Sandbox-Wire";
pub const ORG_HEADER: &str = "X-Floo-Org-Id";

pub fn packed(fields: &Value, payload: &[u8]) -> Vec<u8> {
    let mut body = serde_json::to_vec(fields).unwrap_or_default();
    body.push(b'\n');
    body.extend_from_slice(payload);
    body
}

pub fn unpacked(body: &[u8]) -> Result<(Value, Vec<u8>), Error> {
    let Some(split) = body.iter().position(|byte| *byte == b'\n') else {
        return Err(Error::malformed("answer has no JSON line"));
    };
    let fields: Value = serde_json::from_slice(&body[..split])
        .map_err(|error| Error::malformed(format!("answer line is not JSON: {error}")))?;
    if !fields.is_object() {
        return Err(Error::malformed("answer line is not a JSON object"));
    }
    Ok((fields, body[split + 1..].to_vec()))
}
