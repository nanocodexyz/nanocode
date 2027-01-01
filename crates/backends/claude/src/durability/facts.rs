use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode_agent_core::{NanocodeError, Result};
use nanocode_sync::{future, mpsc, oneshot};

use super::fold::ClaudeFold;
use crate::durability_rt::facts::{
    Decision, Fact, FactLog, FoldError, Folded, Input, InputKind, Intent, IntentTarget, OwnedFact,
    PackSource, SectionSource, Split, commit_fact_with, fold_facts,
};

#[cfg(not(target_family = "wasm"))]
type Work<'a, R> = Pin<Box<dyn Future<Output = R> + Send + 'a>>;
#[cfg(target_family = "wasm")]
type Work<'a, R> = Pin<Box<dyn Future<Output = R> + 'a>>;

type Job = Box<dyn for<'a> FnOnce(&'a mut Owner) -> Work<'a, ()> + Send>;

#[doc(hidden)]
pub struct ClaudeFacts {
    initial: nanocode_sync::Slot<Owner>,
    jobs: OnceLock<mpsc::UnboundedSender<Job>>,
    generation: Arc<AtomicU64>,
    facts_only: bool,
    log: Arc<dyn FactLog>,
}

const SYNCED_PAGE_LEN: usize = 4096;

#[derive(Default)]
struct SyncedLog {
    pages: Vec<Arc<nanocode_sync::ExternalBlob>>,
    tail: Vec<u64>,
}

impl SyncedLog {
    fn len(&self) -> usize {
        self.pages.len() * SYNCED_PAGE_LEN + self.tail.len()
    }

    fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.tail.is_empty()
    }

    fn clear(&mut self) {
        self.pages.clear();
        self.tail.clear();
    }

    fn flush_pages(&mut self) {
        if nanocode_sync::external_store().is_none() || self.tail.len() < SYNCED_PAGE_LEN {
            return;
        }
        let mut cursor = 0;
        let mut raw = Vec::with_capacity(SYNCED_PAGE_LEN * 8);
        while self.tail.len() - cursor >= SYNCED_PAGE_LEN {
            raw.clear();
            for &word in &self.tail[cursor..cursor + SYNCED_PAGE_LEN] {
                raw.extend_from_slice(&word.to_le_bytes());
            }
            let Some(blob) = nanocode_sync::external_put(&raw) else {
                break;
            };
            self.pages.push(blob);
            cursor += SYNCED_PAGE_LEN;
        }
        if cursor > 0 {
            self.tail.drain(..cursor);
            if self.tail.capacity() > SYNCED_PAGE_LEN * 2 {
                self.tail.shrink_to(SYNCED_PAGE_LEN);
            }
        }
    }

    fn extend(&mut self, added: Vec<u64>) {
        self.tail.extend(added);
        self.flush_pages();
    }

    fn replace(&mut self, synced: Vec<u64>) {
        self.pages.clear();
        self.tail = synced;
        self.flush_pages();
    }

    fn take(&mut self) -> Vec<u64> {
        let pages = std::mem::take(&mut self.pages);
        let tail = std::mem::take(&mut self.tail);
        if pages.is_empty() {
            return tail;
        }
        let mut out = Vec::with_capacity(pages.len() * SYNCED_PAGE_LEN + tail.len());
        for page in pages {
            let raw = page.read().expect("an external synced page is readable");
            for chunk in raw.chunks_exact(8) {
                out.push(u64::from_le_bytes(chunk.try_into().expect("eight bytes")));
            }
        }
        out.extend(tail);
        out
    }
}

struct Owner {
    log: Arc<dyn FactLog>,
    folded: Option<Folded<ClaudeFold>>,
    empty: bool,
    generation: Arc<AtomicU64>,
    synced: SyncedLog,
    index_live: bool,
    inline_outputs: bool,
    synced_stamp: Option<crate::WireStamp>,
    wire_seed: Option<Arc<[u8]>>,
    wire_body: Option<nanocode_backend_claude_client::WireBodySection>,
    skip_close_snapshot: bool,
}

fn store_error(error: crate::durability_rt::StoreError) -> NanocodeError {
    crate::durability_rt::agent_store_error(error)
}

fn raw(value: &impl serde::Serialize) -> Result<Box<serde_json::value::RawValue>> {
    serde_json::value::to_raw_value(value).map_err(|e| NanocodeError::InvalidRequest(e.to_string()))
}

fn stopped() -> NanocodeError {
    NanocodeError::InvalidRequest("the Claude fact log's owning task stopped".into())
}

fn index_if_idle(index_live: bool, folded: &mut Folded<ClaudeFold>) {
    let idle =
        folded.state().idle() || crate::sim::mutated(crate::sim::Mutation::FoldIndexedMidTurn);
    if index_live && idle && !folded.state().indexed() {
        if !folded.state().idle() {
            crate::sim::indexed_open_turn();
        }
        folded.state_mut().index();
    }
}

pub(crate) fn decided(
    facts_only: bool,
    turn: &str,
    decision: super::ClaudeDecision,
) -> Result<OwnedFact<super::ClaudeDecision>> {
    let session = match &decision {
        super::ClaudeDecision::Rendering { .. } => true,
        super::ClaudeDecision::Compacted { .. } => {
            !crate::sim::mutated(crate::sim::Mutation::CompactionStaysHarness)
        }
        _ => false,
    };
    match (facts_only, &decision) {
        (true, super::ClaudeDecision::Template { .. }) => Err(NanocodeError::InvalidRequest(
            "a facts-only Claude session renders from a rendering template".into(),
        )),
        (true, _) if !session => Ok(Fact::Input(Input {
            turn: turn.to_owned(),
            kind: InputKind::Harness,
            value: raw(&decision)?,
            metadata: raw(&())?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        })),
        _ => Ok(Fact::Decision(Decision::Backend(decision))),
    }
}

struct WireBody(nanocode_backend_claude_client::WireBodySection);

impl SectionSource for WireBody {
    fn section_len(&self) -> u64 {
        self.0.len()
    }
    fn regions(&self) -> Vec<(u64, Option<u64>)> {
        self.0.regions()
    }
    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> std::result::Result<(), FoldError>,
    ) -> std::result::Result<(), FoldError> {
        self.0.write_into(write)
    }
}

struct Deferred {
    folded: Folded<ClaudeFold>,
    packing: super::fold::Packing,
    fold_cold: Arc<super::fold::FoldCold>,
    wire_body: Option<Arc<WireBody>>,
}

impl PackSource for Deferred {
    fn packed_len(&self) -> u64 {
        self.packing.len()
    }

    fn pack_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> std::result::Result<(), FoldError>,
    ) -> std::result::Result<(), FoldError> {
        self.folded.state().pack_with(&self.packing, write)
    }

    fn split(&self) -> std::result::Result<Option<Split>, FoldError> {
        let mut split = if !self.folded.state().holds_cold() && !crate::sim::cold_section_forced() {
            let mut head = Vec::with_capacity(usize::try_from(self.packing.len()).unwrap_or(0));
            self.folded.state().pack_with(&self.packing, &mut |chunk| {
                head.extend_from_slice(chunk);
                Ok(())
            })?;
            Split {
                head,
                sections: Vec::new(),
            }
        } else {
            self.folded
                .state()
                .pack_split(Arc::clone(&self.fold_cold))?
        };
        if let Some(wire) = &self.wire_body {
            split.sections.push((
                crate::durability::v7::WIRE_BODY_KIND,
                Arc::clone(wire) as Arc<dyn SectionSource>,
            ));
        }
        Ok(Some(split))
    }
}

fn serve(mut owner: Owner, mut jobs: mpsc::UnboundedReceiver<Job>) -> impl Future<Output = ()> {
    async move {
        while let Some(job) = jobs.recv().await {
            job(&mut owner).await;
        }
        if owner.log.remembers()
            && let Some(folded) = owner.folded.take()
            && let Ok(snapshot) = folded.packed()
        {
            owner.log.remember(snapshot);
        }
    }
}

fn spawn(owner: Owner) -> Result<mpsc::UnboundedSender<Job>> {
    let (jobs, received) = mpsc::unbounded_channel();
    #[cfg(not(target_family = "wasm"))]
    nanocode_platform::Handle::try_current()
        .map_err(|e| NanocodeError::InvalidRequest(e.to_string()))?
        .spawn(serve(owner, received));
    #[cfg(target_family = "wasm")]
    nanocode_platform::spawn_local(serve(owner, received));
    Ok(jobs)
}

impl Owner {
    fn reset_sync(&mut self) {
        self.synced = SyncedLog::default();
        self.synced_stamp = None;
    }

    fn invalidate(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.synced.clear();
        self.synced_stamp = None;
    }

    async fn taken(&mut self) -> Result<Folded<ClaudeFold>> {
        if let Some(folded) = self.folded.take() {
            return Ok(folded);
        }
        if self.empty {
            self.empty = false;
            let mut folded =
                Folded::<ClaudeFold>::over(crate::durability_rt::facts::Values::default());
            index_if_idle(self.index_live, &mut folded);
            return Ok(folded);
        }
        if crate::sim::mutated(crate::sim::Mutation::AbandonedCommitPoisons) {
            return Err(NanocodeError::InvalidRequest(
                "the Claude fact log could not be refolded after an abandoned commit".into(),
            ));
        }
        self.invalidate();
        crate::sim::refolded();
        let mut folded = fold_facts::<ClaudeFold>(&*self.log)
            .await
            .map_err(store_error)?;
        index_if_idle(self.index_live, &mut folded);
        Ok(folded)
    }

    async fn commit_with<D, P>(&mut self, decide: D) -> Result<Option<u64>>
    where
        D: FnOnce(&ClaudeFold) -> std::result::Result<Option<P>, FoldError>
            + Clone
            + Send
            + 'static,
        P: std::borrow::Borrow<OwnedFact<super::ClaudeDecision>>,
    {
        let folded = self.taken().await?;
        let at = folded.seq();
        let refused = match commit_fact_with(&*self.log, folded, decide.clone()).await {
            Ok((mut folded, seq)) => {
                index_if_idle(self.index_live, &mut folded);
                self.folded = Some(folded);
                return Ok(seq);
            }
            Err(error) => error,
        };
        self.invalidate();
        if !matches!(refused, crate::durability_rt::StoreError::NotCommitted(_))
            || crate::sim::mutated(crate::sim::Mutation::FactsStaleFoldKept)
        {
            return Err(store_error(refused));
        }
        let mut folded = fold_facts::<ClaudeFold>(&*self.log)
            .await
            .map_err(store_error)?;
        index_if_idle(self.index_live, &mut folded);
        if folded.seq() == at {
            self.folded = Some(folded);
            return Err(store_error(refused));
        }
        let (mut folded, seq) = commit_fact_with(&*self.log, folded, decide)
            .await
            .map_err(store_error)?;
        index_if_idle(self.index_live, &mut folded);
        self.folded = Some(folded);
        Ok(seq)
    }

    async fn persist_fold(&mut self, folded: Folded<ClaudeFold>, retain: bool) -> Result<()> {
        let mut folded =
            match commit_fact_with(&*self.log, folded, |_| Ok(None::<OwnedFact<_>>)).await {
                Ok((folded, _)) => folded,
                Err(crate::durability_rt::StoreError::NotCommitted(_)) => {
                    fold_facts::<ClaudeFold>(&*self.log)
                        .await
                        .map_err(store_error)?
                }
                Err(error) => return Err(store_error(error)),
            };
        folded.state_mut().seed_wire(self.wire_seed.take());
        let packing = folded
            .state()
            .measure()
            .map_err(|e| NanocodeError::InvalidRequest(e.to_string()))?;
        let wire_body = self.wire_body.take();
        let wire_checks = wire_body
            .as_ref()
            .and_then(nanocode_backend_claude_client::WireBodySection::message_checks);
        let fold_cold = folded
            .state()
            .fold_cold(&packing, wire_checks)
            .map_err(|e| NanocodeError::InvalidRequest(e.to_string()))?;
        let [t, r, i, f] = fold_cold.parts();
        let w = wire_body.as_ref().map_or(
            [0; 4],
            nanocode_backend_claude_client::WireBodySection::parts,
        );
        crate::sim::record_sections([t, r, i, f, w[0], w[1], w[2], w[3]]);
        let deferred = Arc::new(Deferred {
            folded,
            packing,
            fold_cold: Arc::new(fold_cold),
            wire_body: wire_body.map(|w| Arc::new(WireBody(w))),
        });
        let snapshot = deferred
            .folded
            .packed_by(Arc::clone(&deferred) as Arc<dyn PackSource>);
        let persisted = self.log.persist(snapshot).await;
        if retain {
            match Arc::try_unwrap(deferred) {
                Ok(deferred) => self.folded = Some(deferred.folded),
                Err(_) => self.reset_sync(),
            }
        } else {
            drop(deferred);
            self.reset_sync();
        }
        persisted.map_err(store_error)
    }

    async fn snapshot(&mut self) -> Result<bool> {
        if !self.log.persists() {
            return Ok(false);
        }
        if crate::sim::mutated(crate::sim::Mutation::SnapshotDropsFold) {
            self.close().await?;
            return Ok(!self.log.snapshot_due(0, 0).await.map_err(store_error)?);
        }
        let Some(folded) = self.folded.take() else {
            return Ok(false);
        };
        self.persist_fold(folded, true).await?;
        Ok(!self.log.snapshot_due(0, 0).await.map_err(store_error)?)
    }

    async fn close(&mut self) -> Result<()> {
        if !self.log.persists() {
            return Ok(());
        }
        let Some(folded) = self.folded.take() else {
            return Ok(());
        };
        if self.skip_close_snapshot
            || matches!(self.log.snapshot_budget().await, Ok(Some(budget)) if budget == 0 || folded.state().cold_lower_bound() >= budget)
        {
            self.reset_sync();
            return Ok(());
        }
        self.persist_fold(folded, false).await
    }
}

impl ClaudeFacts {
    #[doc(hidden)]
    pub fn open(log: Arc<dyn FactLog>) -> Result<Self> {
        Self::opened(log, false)
    }

    pub(crate) fn opened(log: Arc<dyn FactLog>, facts_only: bool) -> Result<Self> {
        Self::opened_with(log, facts_only, false, false, None, false)
    }

    pub(crate) fn opened_folded(
        log: Arc<dyn FactLog>,
        facts_only: bool,
        refers: bool,
        folded: Option<Folded<ClaudeFold>>,
        empty: bool,
    ) -> Result<Self> {
        let live = !log.persists() && !log.remembers();
        Self::opened_with(log, facts_only, live, live && !refers, folded, empty)
    }

    fn opened_with(
        log: Arc<dyn FactLog>,
        facts_only: bool,
        index_live: bool,
        inline_outputs: bool,
        mut folded: Option<Folded<ClaudeFold>>,
        empty: bool,
    ) -> Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        nanocode_platform::Handle::try_current()
            .map_err(|e| NanocodeError::InvalidRequest(e.to_string()))?;
        let generation = Arc::new(AtomicU64::new(0));
        if let Some(folded) = folded.as_mut() {
            index_if_idle(index_live, folded);
        }
        let owner = Owner {
            log: Arc::clone(&log),
            folded,
            empty,
            generation: Arc::clone(&generation),
            synced: SyncedLog::default(),
            index_live,
            inline_outputs,
            synced_stamp: None,
            wire_seed: None,
            wire_body: None,
            skip_close_snapshot: false,
        };
        Ok(Self {
            initial: nanocode_sync::Slot::new(Some(owner)),
            jobs: OnceLock::new(),
            generation,
            facts_only,
            log,
        })
    }

    fn channel(&self) -> Result<&mpsc::UnboundedSender<Job>> {
        if let Some(jobs) = self.jobs.get() {
            return Ok(jobs);
        }
        if let Some(owner) = self.initial.take() {
            let _ = self.jobs.set(spawn(owner)?);
        }
        self.jobs.get().ok_or_else(stopped)
    }

    fn send_sync(&self, f: impl FnOnce(&mut Owner) + Send + 'static) {
        if let Ok(jobs) = self.channel() {
            let job: Job = Box::new(move |owner| Box::pin(async move { f(owner) }));
            drop(jobs.send(job));
        }
    }

    async fn run<R: Send + 'static>(
        &self,
        work: impl for<'a> FnOnce(&'a mut Owner) -> Work<'a, R> + Send + 'static,
    ) -> Result<R> {
        let (mut reply, replied) = oneshot::channel();
        let job: Job = Box::new(move |owner| {
            Box::pin(async move {
                if reply.is_closed() {
                    return;
                }
                let output = match future::select(work(owner), Box::pin(reply.closed())).await {
                    future::Either::Left((output, _)) => Some(output),
                    future::Either::Right(_) => None,
                };
                if let Some(output) = output {
                    drop(reply.send(output));
                }
            })
        });
        self.channel()?.send(job).map_err(|_| stopped())?;
        replied.await.map_err(|_| stopped())
    }

    async fn run_sync<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Owner) -> R + Send + 'static,
    ) -> Result<R> {
        self.run(move |owner| Box::pin(async move { f(owner) }))
            .await
    }

    async fn with_folded<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Owner, &Folded<ClaudeFold>) -> R + Send + 'static,
    ) -> Result<R> {
        self.run(move |owner| {
            Box::pin(async move {
                let folded = owner.taken().await?;
                let value = f(owner, &folded);
                owner.folded = Some(folded);
                Ok(value)
            })
        })
        .await?
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) const fn facts_only(&self) -> bool {
        self.facts_only
    }

    pub(crate) fn reconciles(&self) -> bool {
        self.log.reconciles()
    }

    pub(crate) fn pins_model_request(&self, turn: &str) -> bool {
        self.log.pins_model_request(turn)
    }

    pub(crate) async fn seed_fork(&self, messages: Vec<crate::Message>) -> Result<()> {
        if crate::sim::mutated(crate::sim::Mutation::FactsForkSeedSkipped) {
            return Ok(());
        }
        assert!(!messages.is_empty(), "a fork seeds a conversation");
        let seed = Arc::new(decided(
            true,
            "",
            super::ClaudeDecision::Splice {
                from: 0,
                to: 0,
                messages,
            },
        )?);
        self.run(move |owner| {
            Box::pin(async move {
                owner
                    .commit_with(move |fold| {
                        if fold.messages_len() != 0
                            && !crate::sim::mutated(crate::sim::Mutation::FactsForkOverHistory)
                        {
                            return Err(FoldError::Encode(
                                "a fork opened on a session that already holds history".to_owned(),
                            ));
                        }
                        Ok(Some(seed))
                    })
                    .await?;
                owner.log.seal_initial().await.map_err(store_error)
            })
        })
        .await?
    }

    pub(crate) async fn decide(&self, turn: &str, decision: super::ClaudeDecision) -> Result<u64> {
        self.commit(decided(self.facts_only, turn, decision)?).await
    }

    pub(crate) async fn decide_with<D>(&self, turn: &str, decide: D) -> Result<Option<u64>>
    where
        D: FnOnce(&ClaudeFold) -> Result<Option<super::ClaudeDecision>> + Clone + Send + 'static,
    {
        let (facts_only, turn) = (self.facts_only, turn.to_owned());
        let decide = move |fold: &ClaudeFold| {
            decide(fold)
                .and_then(|d| d.map(|d| decided(facts_only, &turn, d)).transpose())
                .map_err(|e| FoldError::Encode(e.to_string()))
        };
        self.run(move |owner| Box::pin(owner.commit_with(decide)))
            .await?
    }

    pub(crate) async fn pin(&self) -> Result<()> {
        self.run(|o| Box::pin(async move { o.log.pin().await.map_err(store_error) }))
            .await?
    }

    pub(crate) async fn holds(&self, input: InputKind) -> Result<bool> {
        self.run(move |o| Box::pin(async move { o.log.holds(&input).await.map_err(store_error) }))
            .await?
    }

    #[doc(hidden)]
    pub async fn read<R: Send + 'static>(
        &self,
        read: impl FnOnce(&ClaudeFold) -> R + Send + 'static,
    ) -> Result<R> {
        self.with_folded(move |_, folded| read(folded.state()))
            .await
    }

    pub(crate) async fn refers(&self) -> Result<bool> {
        self.with_folded(|o, f| o.log.content_refs() && !o.inline_outputs && f.state().indexed())
            .await
    }

    #[doc(hidden)]
    pub async fn seq(&self) -> Result<u64> {
        self.with_folded(|_, f| f.seq()).await
    }

    pub(crate) async fn intend(&self, turn: Option<&str>, id: &str, cell: bool) -> Result<()> {
        let (turn, id) = (turn.map(str::to_owned), id.to_owned());
        let decide = move |fold: &ClaudeFold| {
            let call = fold.open_call(&id).filter(|c| !c.intended).ok_or_else(|| {
                FoldError::Encode("no open Claude call for a tool about to run".to_owned())
            })?;
            Ok(Some(Fact::Intent(Intent {
                turn: turn.clone(),
                call_id: id.clone(),
                tool: call.name.to_owned(),
                target: IntentTarget::ToolUse(call.block),
                cell,
            })))
        };
        self.run(move |o| Box::pin(o.commit_with(decide)))
            .await?
            .map(drop)
    }

    #[doc(hidden)]
    pub async fn commit(&self, fact: OwnedFact<super::ClaudeDecision>) -> Result<u64> {
        let fact = Arc::new(fact);
        self.run(move |o| Box::pin(o.commit_with(move |_| Ok(Some(fact)))))
            .await??
            .ok_or_else(|| {
                NanocodeError::InvalidRequest("a Claude fact decided before its append".into())
            })
    }

    pub(crate) async fn refresh(&self) -> Result<()> {
        self.run(|o| {
            Box::pin(async move {
                o.empty = false;
                o.invalidate();
                let mut folded = fold_facts::<ClaudeFold>(&*o.log)
                    .await
                    .map_err(store_error)?;
                index_if_idle(o.index_live, &mut folded);
                o.folded = Some(folded);
                Ok(())
            })
        })
        .await?
    }

    pub(crate) async fn close(&self) -> Result<()> {
        if self.jobs.get().is_none() {
            return Ok(());
        }
        self.run(|o| Box::pin(o.close())).await?
    }

    pub(crate) async fn snapshot_due(&self, gates: u64, bytes: u64) -> Result<bool> {
        if self.jobs.get().is_none() {
            return Ok(false);
        }
        self.run(move |o| {
            Box::pin(async move {
                if !o.log.persists() {
                    return Ok(false);
                }
                o.log.snapshot_due(gates, bytes).await.map_err(store_error)
            })
        })
        .await?
    }

    pub(crate) async fn close_wire_budget(&self) -> Result<Option<u64>> {
        if self.jobs.get().is_none() {
            return Ok(None);
        }
        self.run(|o| {
            Box::pin(async move {
                let Some(budget) = o.log.snapshot_budget().await.map_err(store_error)? else {
                    return Ok(None);
                };
                if budget == 0 {
                    return Ok(Some(0));
                }
                let cold = o
                    .folded
                    .as_ref()
                    .map_or(0, |f| f.state().cold_lower_bound());
                Ok(Some(budget.saturating_sub(cold)))
            })
        })
        .await?
    }

    pub(crate) fn mark_skip_close_snapshot(&self) {
        self.send_sync(|o| o.skip_close_snapshot = true);
    }

    pub(crate) async fn snapshot(&self) -> Result<bool> {
        if self.jobs.get().is_none() {
            return Ok(false);
        }
        self.run(|o| Box::pin(o.snapshot())).await?
    }

    pub(crate) async fn take_synced(&self) -> Result<Vec<u64>> {
        self.run_sync(|o| {
            let synced = o.synced.take();
            o.synced_stamp = None;
            if o.folded.is_some() {
                synced
            } else {
                Vec::new()
            }
        })
        .await
    }

    pub(crate) async fn synced_known(
        &self,
        stamp: crate::WireStamp,
        len: usize,
    ) -> Result<Option<usize>> {
        self.run_sync(move |o| {
            (o.folded.is_some() && o.synced_stamp == Some(stamp) && o.synced.len() <= len)
                .then(|| o.synced.len())
        })
        .await
    }

    pub(crate) async fn extend_synced(
        &self,
        stamp: crate::WireStamp,
        added: Vec<u64>,
    ) -> Result<()> {
        self.run_sync(move |o| {
            o.synced.extend(added);
            o.synced_stamp = Some(stamp);
            if let Some(f) = o.folded.as_mut() {
                f.state_mut().settle_digests();
            }
        })
        .await
    }

    pub(crate) fn keep_wire_body(&self, section: nanocode_backend_claude_client::WireBodySection) {
        self.send_sync(move |o| o.wire_body = Some(section));
    }

    pub(crate) fn seed_wire(&self, seed: Vec<u8>) {
        let seed: Arc<[u8]> = seed.into();
        self.send_sync(move |o| o.wire_seed = Some(seed));
    }

    pub(crate) async fn put_synced(
        &self,
        stamp: Option<crate::WireStamp>,
        synced: Vec<u64>,
    ) -> Result<()> {
        self.run_sync(move |o| {
            o.synced.replace(synced);
            o.synced_stamp = stamp;
            if let Some(f) = o.folded.as_mut() {
                f.state_mut().settle_digests();
            }
        })
        .await
    }

    pub(crate) fn seed_synced(&self, stamp: Option<crate::WireStamp>, synced: Vec<u64>) {
        if stamp.is_none() && synced.is_empty() && self.jobs.get().is_none() {
            return;
        }
        self.send_sync(move |o| {
            if o.synced.is_empty() {
                o.synced.replace(synced);
                o.synced_stamp = stamp;
            }
        });
    }

    pub(crate) async fn sync_probe<R: Send + 'static>(
        &self,
        stamp: crate::WireStamp,
        len: usize,
        read: impl FnOnce(&ClaudeFold) -> R + Send + 'static,
    ) -> Result<(R, Option<usize>)> {
        self.with_folded(move |o, f| {
            let value = read(f.state());
            let known =
                (o.synced_stamp == Some(stamp) && o.synced.len() <= len).then(|| o.synced.len());
            (value, known)
        })
        .await
    }
}
