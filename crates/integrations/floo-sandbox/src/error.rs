use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Config {
        problem: String,
    },
    Transport {
        detail: String,
        retryable: bool,
    },
    Status {
        code: u16,
    },
    Service {
        raised: String,
        message: String,
    },
    TooLarge {
        bound: &'static str,
        limit: u64,
    },
    Malformed {
        problem: String,
    },
}

impl Error {
    pub fn config(problem: impl Into<String>) -> Self {
        Self::Config {
            problem: problem.into(),
        }
    }

    pub fn malformed(problem: impl Into<String>) -> Self {
        Self::Malformed {
            problem: problem.into(),
        }
    }

    pub const fn retryable(&self) -> bool {
        match self {
            Self::Transport { retryable, .. } => *retryable,
            Self::Status { code } => *code == 429 || *code >= 500,
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config { problem } => write!(formatter, "floo sandbox config: {problem}"),
            Self::Transport { detail, .. } => write!(formatter, "floo sandbox transport: {detail}"),
            Self::Status { code } => write!(formatter, "floo sandbox status {code}"),
            Self::Service { raised, message } => {
                write!(formatter, "floo sandbox {raised}: {message}")
            }
            Self::TooLarge { bound, limit } => {
                write!(formatter, "floo sandbox {bound} {limit} exceeded")
            }
            Self::Malformed { problem } => write!(formatter, "floo sandbox malformed: {problem}"),
        }
    }
}

impl std::error::Error for Error {}
