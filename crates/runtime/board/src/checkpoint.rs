use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode_sync::Slot;
use nanocode_sys::base64::STANDARD_NO_PAD;
use nanocode_turnlog::{LogHost, StoredCheckpoint};

use crate::{
    Board, BoardError, CHECKPOINT_VERSION, END, Fold, Retain,
    sim::{Mutation, mutated},
};

pub const CHECKPOINT_EVERY: u64 = 4096;

static EVERY: AtomicU64 = AtomicU64::new(0);

pub fn checkpoint_every(events: u64) {
    EVERY.store(events, Ordering::Relaxed);
}

thread_local! {
    static HERE: Cell<Option<u64>> = const { Cell::new(None) };
}

pub fn checkpoint_every_here(events: Option<u64>) {
    HERE.with(|here| here.set(events));
}

fn every() -> u64 {
    HERE.with(Cell::get)
        .unwrap_or_else(|| EVERY.load(Ordering::Relaxed))
}

fn row_hash(body: &str) -> u64 {
    body.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub fn encode(fold: &Fold, last_body: &str) -> StoredCheckpoint {
    let snapshot = fold.snapshot();
    let mut body = format!("{:016x}:", row_hash(last_body));
    STANDARD_NO_PAD.encode_string(snapshot, &mut body);
    StoredCheckpoint {
        seq: fold.next(),
        version: CHECKPOINT_VERSION.to_owned(),
        body,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fallback {
    Unsupported,
    Missing,
    Unread(String),
    Version(String),
    Corrupt(String),
    Tail,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    Resumed,
    Checkpoint { seq: u64, tail: u64 },
    Replay(Fallback),
}

pub async fn reopen(
    host: &Arc<dyn LogHost>,
    scope: &str,
) -> Result<(Fold, Vec<(u64, String)>), Fallback> {
    let read = host.checkpoint(scope).ok_or(Fallback::Unsupported)?;
    let saved = read
        .await
        .map_err(|error| Fallback::Unread(error.to_string()))?
        .ok_or(Fallback::Missing)?;
    if saved.version != CHECKPOINT_VERSION && !mutated(Mutation::CheckpointVersionIgnored) {
        return Err(Fallback::Version(saved.version));
    }
    let corrupt = |detail: &str| Fallback::Corrupt(detail.to_owned());
    if saved.seq == 0 {
        return Err(corrupt("checkpoint at seq 0"));
    }
    let (hash, snapshot) = saved
        .body
        .split_once(':')
        .ok_or_else(|| corrupt("no row hash"))?;
    let hash = u64::from_str_radix(hash, 16).map_err(|error| corrupt(&error.to_string()))?;
    let snapshot = STANDARD_NO_PAD
        .decode(snapshot)
        .map_err(|error| corrupt(&error.to_string()))?;
    let fold = Fold::restore(&snapshot).map_err(|error| corrupt(&error.to_string()))?;
    if fold.next() != saved.seq {
        return Err(corrupt(&format!(
            "fold at seq {} under a checkpoint at {}",
            fold.next(),
            saved.seq
        )));
    }
    let mut rows = host
        .scan(scope, saved.seq - 1, END)
        .await
        .map_err(|error| Fallback::Unread(error.to_string()))?;
    let matches = rows
        .first()
        .is_some_and(|(seq, body)| *seq == saved.seq - 1 && row_hash(body) == hash);
    if !matches && !mutated(Mutation::CheckpointTailUnchecked) {
        return Err(Fallback::Tail);
    }
    rows.retain(|(seq, _)| *seq >= saved.seq);
    Ok((fold, rows))
}

pub(crate) fn adopt(mut reopened: Fold, retain: Option<&Retain>, keep: &[String]) -> Fold {
    if reopened.retain().is_none() {
        reopened.set_retain(retain.cloned());
    }
    if reopened.kept_labels().is_empty() {
        let keys: Vec<&str> = keep.iter().map(String::as_str).collect();
        reopened.keep_labels(&keys);
    }
    reopened
}

fn fresh(retain: Option<&Retain>, keep: &[String]) -> Fold {
    let mut fold = retain.cloned().map_or_else(Fold::new, Fold::retaining);
    let keys: Vec<&str> = keep.iter().map(String::as_str).collect();
    fold.keep_labels(&keys);
    fold
}

impl Board {
    pub const fn opened(&self) -> &Opened {
        &self.opened
    }

    pub async fn checkpoint(&mut self) -> Result<bool, BoardError> {
        let next = self.fold.next();
        if next == 0 || !self.checkpoints {
            return Ok(false);
        }
        let last = self.host.scan(&self.scope, next - 1, next).await?;
        let Some((_, body)) = last.first().filter(|(seq, _)| *seq == next - 1) else {
            return Ok(false);
        };
        let saved = encode(&self.fold, body);
        let Some(save) = self.host.save_checkpoint(&self.scope, &saved) else {
            self.checkpoints = false;
            return Ok(false);
        };
        save.await?;
        self.checkpointed = next;
        Ok(true)
    }

    pub(crate) fn keep_checkpoint(&mut self) {
        let every = every();
        let next = self.fold.next();
        let wait = if mutated(Mutation::CheckpointEveryFixed) || self.fold.retain().is_some() {
            every
        } else {
            every.max(self.checkpointed)
        };
        if every == 0 || !self.checkpoints || next < self.checkpointed + wait {
            return;
        }
        let Some(shadow) = self.saver.take() else {
            return;
        };
        if let Shadow::Unsupported = shadow {
            let _ = self.saver.put(shadow);
            self.checkpoints = false;
            return;
        }
        self.checkpointed = next;
        let lent = Lent {
            home: Arc::clone(&self.saver),
            shadow,
        };
        let like = Like {
            retain: self.fold.retain().cloned(),
            keep: self.fold.kept_labels().to_vec(),
        };
        spawn(save(
            Arc::clone(&self.host),
            self.scope.clone(),
            lent,
            next,
            like,
        ));
    }
}

pub(crate) enum Shadow {
    Unbuilt,
    Folded(Fold),
    Unsupported,
}

struct Like {
    retain: Option<Retain>,
    keep: Vec<String>,
}

struct Lent {
    home: Arc<Slot<Shadow>>,
    shadow: Shadow,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let shadow = std::mem::replace(&mut self.shadow, Shadow::Unbuilt);
        let _ = self.home.put(shadow);
    }
}

#[cfg(not(target_family = "wasm"))]
fn spawn(save: impl Future<Output = ()> + Send + 'static) {
    if let Ok(runtime) = nanocode_platform::Handle::try_current() {
        runtime.spawn(save);
    }
}

#[cfg(target_family = "wasm")]
fn spawn(save: impl Future<Output = ()> + 'static) {
    nanocode_platform::spawn_local(save);
}

#[cfg(not(target_family = "wasm"))]
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    if nanocode_platform::host().is_some() {
        return Some(work());
    }
    nanocode_platform::spawn_blocking(work).await.ok()
}

#[cfg(target_family = "wasm")]
async fn off_thread<T: 'static>(work: impl FnOnce() -> T + 'static) -> Option<T> {
    Some(work())
}

fn fold_and_encode(
    mut fold: Fold,
    rows: Vec<(u64, String)>,
    mut last: Option<String>,
) -> Option<(Fold, Option<StoredCheckpoint>)> {
    for (seq, body) in rows {
        fold.apply(seq, &body).ok()?;
        last = Some(body);
    }
    let saved = last.map(|last| {
        let mut saved = encode(&fold, &last);
        if mutated(Mutation::CheckpointAhead) {
            saved.seq += 1;
        }
        saved
    });
    Some((fold, saved))
}

async fn save(host: Arc<dyn LogHost>, scope: String, mut lent: Lent, target: u64, like: Like) {
    let (fold, mut rows) = match std::mem::replace(&mut lent.shadow, Shadow::Unbuilt) {
        Shadow::Folded(fold) => (fold, Vec::new()),
        Shadow::Unsupported => {
            lent.shadow = Shadow::Unsupported;
            return;
        }
        Shadow::Unbuilt => match reopen(&host, &scope).await {
            Ok((fold, mut rows)) => {
                rows.retain(|(seq, _)| *seq < target);
                (adopt(fold, like.retain.as_ref(), &like.keep), rows)
            }
            Err(Fallback::Unsupported) => {
                lent.shadow = Shadow::Unsupported;
                return;
            }
            Err(_) => (fresh(like.retain.as_ref(), &like.keep), Vec::new()),
        },
    };
    let from = rows.last().map_or(fold.next(), |(seq, _)| seq + 1);
    if from < target {
        let Ok(more) = host.scan(&scope, from, target).await else {
            if rows.is_empty() {
                lent.shadow = Shadow::Folded(fold);
            }
            return;
        };
        rows.extend(more);
    }
    if rows.is_empty() {
        lent.shadow = Shadow::Folded(fold);
        return;
    }
    let Some(Some((fold, saved))) = off_thread(move || fold_and_encode(fold, rows, None)).await
    else {
        return;
    };
    let Some(saved) = saved else {
        lent.shadow = Shadow::Folded(fold);
        return;
    };
    let Some(write) = host.save_checkpoint(&scope, &saved) else {
        lent.shadow = Shadow::Unsupported;
        return;
    };
    let _ = write.await;
    lent.shadow = Shadow::Folded(fold);
}
