use std::{future::Future, pin::Pin, sync::Arc};

use nanocode_agent_core::{NanocodeError, Result};
use nanocode_durability::{
    StoreError, agent_store_error,
    facts::{
        FactLog, FoldError, Folded, InputKind, OwnedFact, commit_fact, commit_fact_with, fold_facts,
    },
};
use nanocode_sync::{Slot, future, mpsc, oneshot};

use crate::sim::{Mutation, mutated};

use super::{CodexDecision, fold::CodexFold};

#[cfg(not(target_family = "wasm"))]
type Work<'a, R> = Pin<Box<dyn Future<Output = R> + Send + 'a>>;
#[cfg(target_family = "wasm")]
type Work<'a, R> = Pin<Box<dyn Future<Output = R> + 'a>>;

type Job = Box<dyn for<'a> FnOnce(&'a mut Owner) -> Work<'a, ()> + Send>;

#[doc(hidden)]
pub struct CodexFacts {
    jobs: mpsc::UnboundedSender<Job>,
    only: bool,
    reconciles: bool,
    replay: Slot<String>,
}

struct Owner {
    log: Arc<dyn FactLog>,
    folded: Option<Folded<CodexFold>>,
}

fn stopped() -> NanocodeError {
    NanocodeError::InvalidExecutionPolicy("the Codex fact log's owning task stopped".into())
}

async fn serve(mut owner: Owner, mut jobs: mpsc::UnboundedReceiver<Job>) {
    while let Some(job) = jobs.recv().await {
        job(&mut owner).await;
    }
    if owner.log.remembers()
        && let Some(folded) = owner.folded.take()
        && let Ok(snap) = folded.snapshot()
    {
        owner.log.remember(snap);
    }
}

fn spawn(owner: Owner) -> Result<mpsc::UnboundedSender<Job>> {
    let (jobs, received) = mpsc::unbounded_channel();
    #[cfg(not(target_family = "wasm"))]
    nanocode_platform::Handle::try_current()
        .map_err(|e| NanocodeError::InvalidExecutionPolicy(e.to_string()))?
        .spawn(serve(owner, received));
    #[cfg(target_family = "wasm")]
    nanocode_platform::spawn_local(serve(owner, received));
    Ok(jobs)
}

impl Owner {
    async fn refold(&self) -> Result<Folded<CodexFold>> {
        fold_facts::<CodexFold>(&*self.log)
            .await
            .map_err(agent_store_error)
    }

    async fn taken(&mut self) -> Result<Folded<CodexFold>> {
        if let Some(folded) = self.folded.take() {
            return Ok(folded);
        }
        if mutated(Mutation::AbandonedCommitPoisons) {
            return Err(NanocodeError::InvalidExecutionPolicy(
                "the Codex fact log could not be refolded after an abandoned commit".into(),
            ));
        }
        self.refold().await
    }

    async fn with_folded<R>(&mut self, f: impl FnOnce(&Folded<CodexFold>) -> R) -> Result<R> {
        let folded = self.taken().await?;
        let out = f(&folded);
        self.folded = Some(folded);
        Ok(out)
    }

    async fn commit(&mut self, fact: OwnedFact<CodexDecision>) -> Result<u64> {
        let folded = self.taken().await?;
        let at = folded.seq();
        let again = fact.clone();
        let refused = match commit_fact(&*self.log, folded, fact).await {
            Ok((folded, seq)) => {
                self.folded = Some(folded);
                return Ok(seq);
            }
            Err(e) => e,
        };
        if !matches!(refused, StoreError::NotCommitted(_)) || mutated(Mutation::FactsStaleFoldKept)
        {
            return Err(agent_store_error(refused));
        }
        let folded = self.refold().await?;
        if folded.seq() == at {
            self.folded = Some(folded);
            return Err(agent_store_error(refused));
        }
        let (folded, seq) = commit_fact(&*self.log, folded, again)
            .await
            .map_err(agent_store_error)?;
        self.folded = Some(folded);
        Ok(seq)
    }

    async fn close(&mut self) -> Result<()> {
        if !self.log.persists() {
            return Ok(());
        }
        let Some(folded) = self.folded.take() else {
            return Ok(());
        };
        let folded = match commit_fact_with(&*self.log, folded, |_| Ok(None::<OwnedFact<_>>)).await
        {
            Ok((folded, _)) => folded,
            Err(StoreError::NotCommitted(_)) => self.refold().await?,
            Err(e) => return Err(agent_store_error(e)),
        };
        let snap = folded
            .snapshot()
            .map_err(|e| NanocodeError::InvalidExecutionPolicy(e.to_string()))?;
        self.folded = Some(folded);
        self.log.persist(snap).await.map_err(agent_store_error)
    }
}

impl CodexFacts {
    #[doc(hidden)]
    pub fn open(log: Arc<dyn FactLog>) -> Result<Self> {
        let reconciles = log.reconciles();
        Ok(Self {
            jobs: spawn(Owner { log, folded: None })?,
            only: false,
            reconciles,
            replay: Slot::new(None),
        })
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn keeping_only_facts(mut self, only: bool) -> Self {
        self.only = only;
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn keeps_only_facts(&self) -> bool {
        self.only
    }

    pub(crate) const fn reconciles(&self) -> bool {
        self.reconciles
    }

    pub(crate) fn replay_model(&self, recorded: String) {
        drop(self.replay.put(recorded));
    }

    pub(crate) fn take_replay(&self) -> Option<String> {
        self.replay.take()
    }

    pub(crate) fn replays(&self) -> bool {
        !self.replay.is_empty()
    }

    async fn run<R: Send + 'static>(
        &self,
        work: impl for<'a> FnOnce(&'a mut Owner) -> Work<'a, R> + Send + 'static,
    ) -> Result<R> {
        let (mut reply, replied) = oneshot::channel();
        let job: Job = Box::new(move |owner| {
            Box::pin(async move {
                if !reply.is_closed() {
                    let out = match future::select(work(owner), Box::pin(reply.closed())).await {
                        future::Either::Left((out, _)) => Some(out),
                        future::Either::Right(_) => None,
                    };
                    if let Some(out) = out {
                        drop(reply.send(out));
                    }
                }
            })
        });
        self.jobs.send(job).map_err(|_| stopped())?;
        replied.await.map_err(|_| stopped())
    }

    pub(crate) async fn holds(&self, input: InputKind) -> Result<bool> {
        self.run(move |o| {
            Box::pin(async move { o.log.holds(&input).await.map_err(agent_store_error) })
        })
        .await?
    }

    #[doc(hidden)]
    pub async fn read<R: Send + 'static>(
        &self,
        read: impl FnOnce(&CodexFold) -> R + Send + 'static,
    ) -> Result<R> {
        self.run(move |o| Box::pin(o.with_folded(move |f| read(f.state()))))
            .await?
    }

    #[doc(hidden)]
    pub async fn seq(&self) -> Result<u64> {
        self.run(|o| Box::pin(o.with_folded(Folded::seq))).await?
    }

    #[doc(hidden)]
    pub async fn commit(&self, fact: OwnedFact<CodexDecision>) -> Result<u64> {
        self.run(move |o| Box::pin(o.commit(fact))).await?
    }

    pub(crate) async fn seed_fork(&self, snapshot: crate::session::SessionSnapshot) -> Result<()> {
        let seed = snapshot
            .seeded()
            .into_iter()
            .map(|d| crate::model::run::facts::decided_by(true, "", d))
            .collect::<Result<Vec<_>>>()?;
        self.run(move |o| {
            Box::pin(async move {
                for fact in seed {
                    o.commit(fact).await?;
                }
                o.log.seal_initial().await.map_err(agent_store_error)
            })
        })
        .await?
    }

    pub(crate) async fn commit_with(
        &self,
        decide: impl FnOnce(
            &CodexFold,
        ) -> std::result::Result<Option<OwnedFact<CodexDecision>>, FoldError>
        + Send
        + 'static,
    ) -> Result<Option<u64>> {
        self.run(move |o| {
            Box::pin(async move {
                let folded = o.taken().await?;
                let (folded, seq) = commit_fact_with(&*o.log, folded, decide)
                    .await
                    .map_err(agent_store_error)?;
                o.folded = Some(folded);
                Ok(seq)
            })
        })
        .await?
    }

    pub(crate) async fn refresh(&self) -> Result<()> {
        self.run(|o| {
            Box::pin(async move {
                o.folded = Some(o.refold().await?);
                Ok(())
            })
        })
        .await?
    }

    pub(crate) async fn close(&self) -> Result<()> {
        self.run(|o| Box::pin(o.close())).await?
    }
}
