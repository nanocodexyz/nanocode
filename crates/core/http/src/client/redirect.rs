use std::fmt;

use crate::types::{StatusCode, impl_simple_error};
use nanocode_url::Url;

use super::BoxError;

const DEFAULT_REDIRECTS_MAX: usize = 10;

pub struct Policy {
    inner: PolicyKind,
}

enum PolicyKind {
    Custom(Box<dyn Fn(Attempt<'_>) -> Action + Send + Sync + 'static>),
    Limit(usize),
    None,
}

pub struct Attempt<'a> {
    status: StatusCode,
    next: &'a Url,
    previous: &'a [Url],
}

pub struct Action {
    inner: ActionKind,
}

pub(crate) enum ActionKind {
    Follow,
    Stop,
    Error(BoxError),
}

struct TooManyRedirects;
impl_simple_error!(TooManyRedirects, "too many redirects");

impl Policy {
    #[must_use]
    pub const fn limited(max: usize) -> Self {
        Self {
            inner: PolicyKind::Limit(max),
        }
    }

    #[must_use]
    pub const fn none() -> Self {
        Self {
            inner: PolicyKind::None,
        }
    }

    pub fn custom<T: Fn(Attempt<'_>) -> Action + Send + Sync + 'static>(policy: T) -> Self {
        Self {
            inner: PolicyKind::Custom(Box::new(policy)),
        }
    }

    pub(crate) const fn follows(&self) -> bool {
        !matches!(self.inner, PolicyKind::None)
    }

    pub(crate) fn check(&self, status: StatusCode, next: &Url, previous: &[Url]) -> ActionKind {
        match &self.inner {
            PolicyKind::Custom(custom) => {
                custom(Attempt {
                    status,
                    next,
                    previous,
                })
                .inner
            }
            PolicyKind::Limit(max) if previous.len() > *max => {
                ActionKind::Error(Box::new(TooManyRedirects))
            }
            PolicyKind::Limit(_) => ActionKind::Follow,
            PolicyKind::None => ActionKind::Stop,
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::limited(DEFAULT_REDIRECTS_MAX)
    }
}

impl fmt::Debug for Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            PolicyKind::Custom(_) => f.write_str("Policy(Custom)"),
            PolicyKind::Limit(max) => write!(f, "Policy(Limit({max}))"),
            PolicyKind::None => f.write_str("Policy(None)"),
        }
    }
}

impl Attempt<'_> {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        self.next
    }

    #[must_use]
    pub const fn previous(&self) -> &[Url] {
        self.previous
    }

    #[must_use]
    pub const fn follow(self) -> Action {
        Action {
            inner: ActionKind::Follow,
        }
    }

    #[must_use]
    pub const fn stop(self) -> Action {
        Action {
            inner: ActionKind::Stop,
        }
    }

    pub fn error<E: Into<BoxError>>(self, error: E) -> Action {
        Action {
            inner: ActionKind::Error(error.into()),
        }
    }
}
