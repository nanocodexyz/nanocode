use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    Config(String),
    Http(String),
    Json(String),
    Io(String),
    Unsupported(String),
    Expired(Option<String>),
    InvalidChallenge(Option<String>),
    ChallengeRejected {
        id: String,
        reason: String,
    },
    BadRequest(String),
    InvalidReceipt(String),
    InvalidAmount(String),
    ChainIdMismatch {
        expected: u64,
        got: u64,
    },
    InsufficientBalance(Option<String>),
    OutcomeUnknown {
        transaction_hash: String,
    },
    SessionOutcomeUnknown {
        context: String,
    },
    AccessKeyNotProvisioned,
    SpendingLimitExceeded {
        token: String,
        limit: String,
        required: String,
    },
    TokenBalance {
        token: String,
        available: String,
        required: String,
    },
    Reverted(String),
    Internal(String),
}

impl Fault {
    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    pub(crate) fn http(message: impl Into<String>) -> Self {
        Self::Http(message.into())
    }

    pub const fn is_insufficient_balance(&self) -> bool {
        matches!(
            self,
            Self::InsufficientBalance(_) | Self::TokenBalance { .. }
        )
    }
}

fn reasoned(f: &mut fmt::Formatter<'_>, label: &str, reason: Option<&str>) -> fmt::Result {
    match reason {
        Some(r) => write!(f, "{label}: {r}."),
        None => write!(f, "{label}."),
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(m) => write!(f, "Invalid configuration: {m}"),
            Self::Http(m) => write!(f, "HTTP error: {m}"),
            Self::Json(m) => write!(f, "JSON error: {m}"),
            Self::Io(m) => write!(f, "IO error: {m}"),
            Self::Unsupported(m) => write!(f, "Unsupported payment method: {m}"),
            Self::Expired(Some(e)) => write!(f, "Payment expired at {e}."),
            Self::Expired(None) => f.write_str("Payment has expired."),
            Self::InvalidChallenge(r) => reasoned(f, "Challenge is invalid", r.as_deref()),
            Self::ChallengeRejected { id, reason } => {
                write!(f, "Challenge \"{id}\" is invalid: {reason}.")
            }
            Self::BadRequest(r) => write!(f, "Bad request: {r}."),
            Self::InvalidReceipt(m) => write!(f, "Receipt is invalid: {m}."),
            Self::InvalidAmount(m) => write!(f, "Invalid amount: {m}"),
            Self::ChainIdMismatch { expected, got } => {
                write!(f, "Chain ID mismatch: expected {expected}, got {got}")
            }
            Self::InsufficientBalance(r) => reasoned(f, "Insufficient balance", r.as_deref()),
            Self::OutcomeUnknown { transaction_hash } => write!(
                f,
                "push payment outcome unknown (tx {transaction_hash}); reconcile before retrying"
            ),
            Self::SessionOutcomeUnknown { context } => write!(
                f,
                "session payment outcome unknown: {context}; reconcile before retrying"
            ),
            Self::AccessKeyNotProvisioned => f.write_str("Access key not provisioned on wallet"),
            Self::SpendingLimitExceeded {
                token,
                limit,
                required,
            } => write!(
                f,
                "Spending limit exceeded for {token}: limit is {limit}, need {required}"
            ),
            Self::TokenBalance {
                token,
                available,
                required,
            } => write!(
                f,
                "Insufficient {token} balance: have {available}, need {required}"
            ),
            Self::Reverted(m) => write!(f, "Transaction reverted: {m}"),
            Self::Internal(m) => write!(f, "Internal payment error: {m}"),
        }
    }
}

impl std::error::Error for Fault {}

impl From<serde_json::Error> for Fault {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error.to_string())
    }
}

impl From<std::io::Error> for Fault {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<nanocode_tempo::Error> for Fault {
    fn from(error: nanocode_tempo::Error) -> Self {
        Self::Config(error.to_string())
    }
}
