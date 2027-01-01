use std::{collections::HashMap, fmt, future::Future, time::Duration};

use super::{CatalogLease, RemoteCatalog, RemoteCatalogs};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    NoCatalog,
    Outdated,
    Invalid(String),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCatalog => f.write_str(super::NO_CATALOG),
            Self::Outdated => f.write_str("first frame is not a remote code mode catalog"),
            Self::Invalid(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for CatalogError {}

async fn first_frame(
    first: impl Future<Output = Option<Option<String>>>,
    timeout: Duration,
    allow_hash: bool,
) -> Result<String, CatalogError> {
    let Ok(Some(frame)) = nanocode_platform::timeout(timeout, first).await else {
        return Err(CatalogError::NoCatalog);
    };
    let text = frame.ok_or(CatalogError::Outdated)?;
    let valid =
        serde_json::from_str::<HashMap<String, serde::de::IgnoredAny>>(&text).is_ok_and(|f| {
            f.contains_key("definitions") || (allow_hash && f.contains_key("catalog_hash"))
        });
    valid.then_some(text).ok_or(CatalogError::Outdated)
}

pub async fn read_catalog(
    first: impl Future<Output = Option<Option<String>>>,
    timeout: Duration,
    max_frame_bytes: usize,
) -> Result<RemoteCatalog, CatalogError> {
    let text = first_frame(first, timeout, false).await?;
    RemoteCatalog::decode(&text, max_frame_bytes).map_err(|e| CatalogError::Invalid(e.to_string()))
}

pub async fn read_held_catalog(
    first: impl Future<Output = Option<Option<String>>>,
    timeout: Duration,
    max_frame_bytes: usize,
    catalogs: &RemoteCatalogs,
    offered: Option<CatalogLease>,
) -> Result<(RemoteCatalog, CatalogLease), CatalogError> {
    let text = first_frame(first, timeout, true).await?;
    catalogs
        .decode(&text, max_frame_bytes, offered)
        .map_err(|e| CatalogError::Invalid(e.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Take { replaces: bool },
    Wait,
    Retry,
    Fence,
}

#[must_use]
pub fn admit_runtime(
    previous: Option<&str>,
    connected_before: bool,
    live: Option<(impl AsRef<str>, bool)>,
    advertised: &str,
) -> Admission {
    let replaces = previous.is_some_and(|p| p != advertised);
    match live {
        _ if replaces && connected_before => Admission::Fence,
        Some((current, _)) if current.as_ref() != advertised => Admission::Wait,
        Some((_, true)) => Admission::Retry,
        Some((_, false)) | None => Admission::Take { replaces },
    }
}
