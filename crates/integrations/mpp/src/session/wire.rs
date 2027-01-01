use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::error::Fault;

pub(crate) const SESSION_PROTOCOL_LEGACY: &str = "v1";
pub(crate) const SESSION_PROTOCOL_TIP1034: &str = "v2";
pub(crate) const TRANSACTION: &str = "transaction";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionRequest {
    pub(crate) amount: String,
    pub(crate) currency: String,
    pub(crate) recipient: Option<String>,
    pub(crate) suggested_deposit: Option<String>,
    pub(crate) method_details: Option<Value>,
}

impl SessionRequest {
    pub(crate) fn parse_amount(&self) -> Result<u128, Fault> {
        (!self.amount.is_empty() && self.amount.bytes().all(|b| b.is_ascii_digit()))
            .then(|| self.amount.parse().ok())
            .flatten()
            .ok_or_else(|| Fault::InvalidAmount(format!("Invalid amount: {}", self.amount)))
    }

    fn detail(&self, key: &str) -> Option<&Value> {
        self.method_details.as_ref()?.get(key)
    }

    fn detail_bool(&self, key: &str) -> bool {
        self.detail(key).and_then(Value::as_bool).unwrap_or(false)
    }

    pub(crate) fn chain_id(&self) -> Option<u64> {
        self.detail("chainId")?.as_u64()
    }

    pub(crate) fn fee_payer(&self) -> bool {
        self.detail_bool("feePayer")
    }

    pub(crate) fn machine_token_enabled(&self) -> bool {
        self.detail_bool("machineTokenEnabled")
    }

    pub(crate) fn operator(&self) -> Option<&Value> {
        self.detail("operator")
    }

    pub(crate) fn session_protocol(&self) -> Option<&str> {
        self.detail("sessionProtocol")?.as_str()
    }

    pub(crate) fn escrow(&self) -> Option<nanocode_tempo::Address> {
        ["escrowContract", "escrow"]
            .into_iter()
            .find_map(|k| self.detail(k)?.as_str()?.parse().ok())
    }

    pub(crate) fn session_snapshot(&self) -> Option<SessionSnapshot> {
        serde_json::from_value(self.detail("sessionSnapshot")?.clone()).ok()
    }

    pub(crate) fn advertised_fee_token(&self) -> Option<String> {
        self.detail("escrowContract")?.as_str()?;
        self.detail("feeToken")?.as_str().map(str::to_owned)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChannelDescriptor {
    pub(crate) payer: String,
    pub(crate) payee: String,
    pub(crate) operator: String,
    pub(crate) token: String,
    pub(crate) salt: String,
    pub(crate) authorized_signer: String,
    pub(crate) expiring_nonce_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettlementRoute {
    pub(crate) adapter: String,
    pub(crate) recipient: String,
    pub(crate) target_token: String,
    pub(crate) route_salt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSnapshot {
    pub(crate) accepted_cumulative: String,
    pub(crate) chain_id: u64,
    pub(crate) channel_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) close_requested_at: Option<String>,
    pub(crate) deposit: String,
    pub(crate) descriptor: ChannelDescriptor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) settlement_route: Option<SettlementRoute>,
    pub(crate) escrow: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) highest_voucher: Option<SnapshotVoucher>,
    pub(crate) required_cumulative: String,
    pub(crate) settled: String,
    pub(crate) spent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) units: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotVoucher {
    pub(crate) channel_id: String,
    pub(crate) cumulative_amount: String,
    pub(crate) signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum SessionCredentialPayload {
    Open {
        #[serde(rename = "type")]
        payload_type: String,
        channel_id: String,
        transaction: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        descriptor: Option<ChannelDescriptor>,
        #[serde(skip_serializing_if = "Option::is_none")]
        authorized_signer: Option<String>,
        cumulative_amount: String,
        signature: String,
    },
    TopUp {
        #[serde(rename = "type")]
        payload_type: String,
        channel_id: String,
        transaction: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        descriptor: Option<ChannelDescriptor>,
        additional_deposit: String,
    },
    Voucher {
        channel_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        descriptor: Option<ChannelDescriptor>,
        cumulative_amount: String,
        signature: String,
    },
    Close {
        channel_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        descriptor: Option<ChannelDescriptor>,
        cumulative_amount: String,
        signature: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        close_signature: Option<String>,
    },
}

impl SessionCredentialPayload {
    pub(crate) fn channel_id(payload: &Value) -> Option<String> {
        match serde_json::from_value::<Self>(payload.clone()).ok()? {
            Self::Open {
                payload_type,
                channel_id,
                ..
            }
            | Self::TopUp {
                payload_type,
                channel_id,
                ..
            } => (payload_type == TRANSACTION).then_some(channel_id),
            Self::Voucher { channel_id, .. } | Self::Close { channel_id, .. } => Some(channel_id),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct SessionReceipt {
    method: String,
    intent: String,
    status: String,
    timestamp: String,
    reference: String,
    challenge_id: String,
    pub(crate) channel_id: String,
    pub(crate) accepted_cumulative: String,
    pub(crate) spent: String,
    units: Option<u64>,
    tx_hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NeedVoucherEvent {
    pub(crate) channel_id: String,
    pub(crate) required_cumulative: String,
    pub(crate) accepted_cumulative: String,
}
