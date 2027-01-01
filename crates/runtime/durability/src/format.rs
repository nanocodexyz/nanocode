use std::{any::Any, borrow::Cow, collections::HashSet, fmt, future::Future, pin::Pin, sync::Arc};

use nanocode_agent_core::{
    HarnessFamily, ServiceTier, SessionCheckpoint, Thinking, session::TranscriptItem,
};
use nanocode_sync::Swap;
use serde_json::Value;

use crate::{EncodedPayload, Error, PayloadReader, Result, SessionRecord};

#[cfg(not(target_family = "wasm"))]
pub type FormatFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type FormatFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

type Render = fn(&(dyn Any + Send + Sync)) -> Result<Value>;

pub type SeedFact = crate::facts::OwnedFact<Box<serde_json::value::RawValue>>;

pub trait RenderCheckpoint: Any + Send + Sync {
    fn render(&self) -> Result<Value>;
}

#[derive(Clone)]
pub struct Hydrated {
    value: Arc<dyn Any + Send + Sync>,
    render: Option<Render>,
}

fn render_as<T: RenderCheckpoint>(value: &(dyn Any + Send + Sync)) -> Result<Value> {
    value.downcast_ref::<T>().map_or_else(
        || {
            Err(Error::InvalidState(
                "a hydrated checkpoint changed type".to_owned(),
            ))
        },
        T::render,
    )
}

impl Hydrated {
    pub fn new<T: Any + Send + Sync>(value: T) -> Self {
        Self {
            value: Arc::new(value),
            render: None,
        }
    }

    pub fn rendering<T: RenderCheckpoint>(value: T) -> Self {
        Self {
            value: Arc::new(value),
            render: Some(render_as::<T>),
        }
    }

    pub fn take<T: Any + Clone + Send + Sync>(self) -> Option<T> {
        Arc::downcast::<T>(self.value)
            .ok()
            .map(Arc::unwrap_or_clone)
    }

    #[must_use]
    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.value.downcast_ref::<T>()
    }

    fn render(&self) -> Result<Value> {
        let render = self
            .render
            .ok_or_else(|| Error::InvalidState("a typed checkpoint has no JSON form".to_owned()))?;
        render(&*self.value)
    }
}

impl fmt::Debug for Hydrated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Hydrated")
    }
}

#[derive(Clone, Debug)]
pub enum Checkpoint {
    Value(Value),
    Typed { head: Value, hydrated: Hydrated },
}

impl From<Value> for Checkpoint {
    fn from(value: Value) -> Self {
        Self::Value(value)
    }
}

impl Checkpoint {
    #[must_use]
    pub const fn typed(head: Value, hydrated: Hydrated) -> Self {
        Self::Typed { head, hydrated }
    }

    #[must_use]
    pub const fn head(&self) -> &Value {
        match self {
            Self::Value(v) | Self::Typed { head: v, .. } => v,
        }
    }

    #[must_use]
    pub const fn as_value(&self) -> Option<&Value> {
        match self {
            Self::Value(v) => Some(v),
            Self::Typed { .. } => None,
        }
    }

    #[must_use]
    pub const fn hydrated(&self) -> Option<&Hydrated> {
        match self {
            Self::Value(_) => None,
            Self::Typed { hydrated, .. } => Some(hydrated),
        }
    }

    #[must_use]
    pub fn into_hydrated(self) -> Option<Hydrated> {
        match self {
            Self::Value(_) => None,
            Self::Typed { hydrated, .. } => Some(hydrated),
        }
    }

    #[must_use]
    pub fn holds(&self, hydrated: &Hydrated) -> bool {
        self.hydrated()
            .is_some_and(|h| Arc::ptr_eq(&h.value, &hydrated.value))
    }

    pub fn value(&self) -> Result<Cow<'_, Value>> {
        match self {
            Self::Value(v) => Ok(Cow::Borrowed(v)),
            Self::Typed { hydrated, .. } => hydrated.render().map(Cow::Owned),
        }
    }

    pub fn into_value(self) -> Result<Value> {
        match self {
            Self::Value(v) => Ok(v),
            Self::Typed { hydrated, .. } => hydrated.render(),
        }
    }
}

pub struct Previous {
    pub checkpoint: Checkpoint,
    pub hydrated: Option<Hydrated>,
}

pub struct Advanced {
    pub checkpoint: Checkpoint,
    pub hydrated: Option<Hydrated>,
    pub whole: bool,
    pub reused: usize,
    pub decoded: usize,
}

impl Advanced {
    #[must_use]
    pub const fn whole(checkpoint: Checkpoint, hydrated: Option<Hydrated>) -> Self {
        Self {
            checkpoint,
            hydrated,
            whole: true,
            reused: 0,
            decoded: 0,
        }
    }
}

pub struct UnfinishedStep {
    pub key: String,
    pub kind: String,
    pub input: Value,
    pub output: Option<Value>,
}

pub struct UnfinishedSteer {
    pub index: u32,
    pub message_id: Option<String>,
    pub input: Value,
    pub accepted_after: u32,
    pub model_call: Option<u32>,
}

pub struct UnfinishedTurn {
    pub turn: String,
    pub prompt: Value,
    pub first: u64,
    pub continuation: Option<Value>,
    pub steps: Vec<UnfinishedStep>,
    pub steers: Vec<UnfinishedSteer>,
    pub retired_model_calls: u32,
}

pub struct UnfinishedFacts {
    pub settled: Vec<SeedFact>,
    pub turn: Vec<SeedFact>,
}

pub struct AdmittedTurn<'a> {
    pub input: &'a Value,
    pub steers: usize,
}

pub trait CheckpointFormat: Send + Sync {
    fn family(&self) -> HarnessFamily;

    fn owns(&self, checkpoint: &Value) -> bool;

    fn hydrate<'a>(
        &'a self,
        _reader: PayloadReader<'a>,
        stored: Value,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(async move { Ok(stored) })
    }

    fn hydrate_noting<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        _read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<Value>> {
        self.hydrate(reader, stored)
    }

    fn hydrate_deferred<'a>(
        &'a self,
        _reader: PayloadReader<'a>,
        _stored: &'a Value,
        _read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<Option<Checkpoint>>> {
        Box::pin(async { Ok(None) })
    }

    fn hydrate_typed<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<(Checkpoint, Option<Hydrated>)>> {
        Box::pin(async move {
            Ok((
                Checkpoint::Value(self.hydrate_noting(reader, stored, read).await?),
                None,
            ))
        })
    }

    fn advance_typed<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
        previous: Previous,
    ) -> FormatFuture<'a, Result<Advanced>> {
        drop(previous);
        Box::pin(async move {
            let (checkpoint, hydrated) = self.hydrate_typed(reader, stored, read).await?;
            Ok(Advanced::whole(checkpoint, hydrated))
        })
    }

    fn hydrate_continuation<'a>(
        &'a self,
        _reader: PayloadReader<'a>,
        _continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        Box::pin(async { Ok(None) })
    }

    fn hydrate_cursor<'a>(
        &'a self,
        _reader: PayloadReader<'a>,
        _continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        Box::pin(async { Ok(None) })
    }

    fn encode(&self, checkpoint: Value) -> Result<EncodedPayload> {
        EncodedPayload::encode(&checkpoint)
    }

    fn session_checkpoint(
        &self,
        record: &SessionRecord,
        checkpoint: Value,
    ) -> Result<SessionCheckpoint>;

    fn thinking(&self, record: &SessionRecord, checkpoint: &Value) -> Result<Thinking> {
        Ok(self
            .session_checkpoint(record, checkpoint.clone())?
            .thinking())
    }

    fn service_tier(&self, _checkpoint: &Value) -> Result<Option<ServiceTier>> {
        Ok(None)
    }

    fn transcript(&self, checkpoint: &Value, turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem>;

    fn seed_facts(
        &self,
        _turn: &str,
        _checkpoint: &Value,
        _prompted: &[SeedFact],
    ) -> Result<Option<Vec<SeedFact>>> {
        Ok(None)
    }

    fn unfinished_facts<'a>(
        &'a self,
        _reader: PayloadReader<'a>,
        _checkpoint: Option<&'a Value>,
        _unfinished: &'a UnfinishedTurn,
    ) -> FormatFuture<'a, Result<Option<UnfinishedFacts>>> {
        Box::pin(async { Ok(None) })
    }

    fn thinking_typed(
        &self,
        _record: &SessionRecord,
        _head: &Value,
        _hydrated: &Hydrated,
    ) -> Option<Result<Thinking>> {
        None
    }

    fn service_tier_typed(
        &self,
        _head: &Value,
        _hydrated: &Hydrated,
    ) -> Option<Result<Option<ServiceTier>>> {
        None
    }

    fn transcript_typed(
        &self,
        _hydrated: &Hydrated,
        _turns: &[AdmittedTurn<'_>],
    ) -> Option<Vec<TranscriptItem>> {
        None
    }
}

#[derive(Clone, Default)]
pub(crate) struct Formats(Arc<Swap<Vec<Arc<dyn CheckpointFormat>>>>);

impl Formats {
    pub(crate) fn register(&self, format: Arc<dyn CheckpointFormat>) -> Result<()> {
        let family = format.family();
        self.0.rcu(|formats| {
            formats
                .iter()
                .filter(|f| f.family() != family)
                .cloned()
                .chain(std::iter::once(Arc::clone(&format)))
                .collect::<Vec<_>>()
        });
        Ok(())
    }

    pub(crate) fn family(&self, family: HarnessFamily) -> Result<Arc<dyn CheckpointFormat>> {
        self.0
            .load()
            .iter()
            .find(|f| f.family() == family)
            .cloned()
            .ok_or_else(|| Error::UnsupportedFamily(family.to_string()))
    }

    pub(crate) fn owner(&self, checkpoint: &Value) -> Result<Arc<dyn CheckpointFormat>> {
        self.0
            .load()
            .iter()
            .find(|f| f.owns(checkpoint))
            .cloned()
            .ok_or_else(|| {
                Error::InvalidState("no registered checkpoint format owns this checkpoint".into())
            })
    }
}

impl fmt::Debug for Formats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.load().iter().map(|f| f.family()))
            .finish()
    }
}
