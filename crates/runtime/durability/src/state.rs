use std::collections::{BTreeMap, HashSet};

use nanocode_durability_core::{DurableCheckpoint, FirstReceipt, JournalState};

use crate::{EncodedPayload, Result, SessionRecord, StateReader, StateStore, StoreRecord};

pub use nanocode_durability_core::{
    IdentifiedSteerReceipt, OperationState, OperationStatus, Operations, SteerState, StepState,
    StepStatus, Transition,
};

pub(crate) type RetainedCheckpoint = nanocode_durability_core::RetainedCheckpoint<SessionRecord>;
type Ops = BTreeMap<String, OperationState>;

#[derive(Clone, Debug, Default)]
pub struct DurableState {
    journal: JournalState,
    session: Option<SessionRecord>,
}

impl DurableState {
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.journal.revision()
    }

    #[must_use]
    pub fn operations(&self) -> Operations<'_> {
        self.journal.operations()
    }

    #[must_use]
    pub fn operation(&self, operation_id: &str) -> Option<&OperationState> {
        self.journal.operation(operation_id)
    }

    #[must_use]
    pub fn has_operations(&self) -> bool {
        self.journal.has_operations()
    }

    #[must_use]
    pub fn pending_operations(&self) -> Vec<(&str, &OperationState)> {
        self.journal.pending_operations()
    }

    pub(crate) fn first_pending_operation(&self) -> Option<(&str, &OperationState)> {
        self.journal.first_pending_operation()
    }

    pub(crate) fn first_pending_operation_where(
        &self,
        predicate: impl FnMut(&str) -> bool,
    ) -> Option<(&str, &OperationState)> {
        self.journal.first_pending_operation_where(predicate)
    }

    #[must_use]
    pub const fn session(&self) -> Option<&SessionRecord> {
        self.session.as_ref()
    }

    pub(crate) fn set_session(&mut self, session: Option<SessionRecord>) {
        self.session = session;
        self.pin_if(!self.has_operations());
    }

    pub(crate) const fn session_mut(&mut self) -> Option<&mut SessionRecord> {
        self.session.as_mut()
    }

    #[must_use]
    pub fn latest_checkpoint(&self) -> Option<&EncodedPayload> {
        self.journal.latest_checkpoint()
    }

    pub(crate) fn stage_records(&mut self) -> Vec<StoreRecord> {
        self.journal.stage_records()
    }

    pub(crate) fn stage_records_unless(
        &mut self,
        known: &dyn Fn(&str) -> bool,
    ) -> Vec<StoreRecord> {
        self.journal.stage_records_unless(known)
    }

    pub(crate) fn checkpoint_payload(&self) -> Result<String> {
        self.journal.checkpoint_payload(self.session.as_ref())
    }

    const fn unpruned(&self) -> bool {
        matches!(&self.session, Some(s) if !s.history_pruned)
    }

    pub(crate) const fn receipts_complete(&self) -> bool {
        self.journal.receipts_loaded() && self.unpruned()
    }

    pub(crate) fn seal_receipts(&mut self) -> Result<()> {
        self.journal.seal_receipts()
    }

    pub(crate) const fn receipts_loaded(&self) -> bool {
        self.journal.receipts_loaded()
    }

    pub(crate) const fn receipts_indexed(&self) -> bool {
        self.journal.receipts_indexed()
    }

    pub(crate) fn receipts_exclude(&self, operation_id: &str) -> bool {
        self.journal.receipts_exclude(operation_id)
    }

    pub(crate) fn receipts_exclude_steer(&self, message_id: &str) -> bool {
        self.journal.receipts_exclude_steer(message_id)
    }

    pub(crate) fn steer_receipts_complete(&self, message_id: &str) -> bool {
        self.journal.receipts_exclude_steer(message_id) && self.unpruned()
    }

    pub(crate) async fn first_input(
        &self,
        store: &mut dyn StateStore,
        id: &str,
    ) -> Result<Option<EncodedPayload>> {
        let Some(mut page) = self.journal.first_receipt_page() else {
            return Ok(self
                .operations()
                .first_accepted()
                .map(|(_, op)| op.input.clone()));
        };
        loop {
            let loaded = page.load(store, id).await?;
            match JournalState::first_in_receipt_page(&loaded)? {
                FirstReceipt::Page(child) => page = child,
                FirstReceipt::Operation(_, op) => return Ok(Some(op.input)),
            }
        }
    }

    async fn sealed_until(
        &self,
        store: &mut dyn StateStore,
        id: &str,
        stop: Option<&str>,
    ) -> Result<Ops> {
        let mut sealed = BTreeMap::new();
        let mut pages = self.journal.receipt_pages_oldest_first();
        while let Some(page) = pages.pop() {
            let loaded = page.load(store, id).await?;
            let (ops, children) = JournalState::receipt_page(&loaded)?;
            pages.extend(children);
            let done = stop.is_some_and(|op| ops.contains_key(op));
            sealed.extend(ops);
            if done {
                break;
            }
        }
        Ok(sealed)
    }

    pub(crate) async fn sealed(&mut self, store: &mut dyn StateStore, id: &str) -> Result<Ops> {
        self.sealed_until(store, id, None).await
    }

    pub(crate) async fn sealed_since(
        &mut self,
        store: &mut dyn StateStore,
        id: &str,
        op: &str,
    ) -> Result<Ops> {
        if self.operation(op).is_some() || self.receipts_exclude(op) {
            return Ok(BTreeMap::new());
        }
        self.sealed_until(store, id, Some(op)).await
    }

    pub(crate) async fn index_steers(
        &mut self,
        store: &mut dyn StateStore,
        id: &str,
        read: &mut HashSet<String>,
    ) -> Result<()> {
        let Some(mut scan) = self.journal.steer_scan() else {
            return Ok(());
        };
        loop {
            let pages = scan.next_pages();
            if pages.is_empty() {
                break;
            }
            let loaded = EncodedPayload::load_many_noting(&pages, store, id, read).await?;
            assert_eq!(
                loaded.len(),
                pages.len(),
                "a steer scan loads every page it reads"
            );
            scan.absorb(&loaded)?;
        }
        self.journal.index_steers(scan)?;
        assert!(
            self.journal.receipts_indexed(),
            "a steer scan leaves the receipts indexed"
        );
        Ok(())
    }

    pub(crate) async fn hydrate_claimed(
        &mut self,
        store: &mut dyn StateStore,
        id: &str,
        read: &mut HashSet<String>,
        op: &str,
    ) -> Result<bool> {
        let Some(ranges) = self.journal.claimed_receipts(op) else {
            return Ok(false);
        };
        let mut pending = self.journal.receipt_pages_covering(&ranges)?;
        let mut leaves = Vec::new();
        while !pending.is_empty() {
            crate::sim::hydrated(pending.len());
            let pages: Vec<_> = pending.iter().map(|c| c.page.clone()).collect();
            let loaded = EncodedPayload::load_many_noting(&pages, store, id, read).await?;
            let mut next = Vec::new();
            for (covered, page) in pending.into_iter().zip(loaded) {
                if covered.level == 0 {
                    leaves.push((covered, page));
                } else {
                    next.extend(JournalState::receipt_children_covering(
                        &covered, &page, &ranges,
                    )?);
                }
            }
            pending = next;
        }
        self.journal.absorb_claimed(op, leaves)
    }

    pub(crate) async fn hydrate(
        &mut self,
        store: &mut dyn StateStore,
        id: &str,
        read: &mut HashSet<String>,
        receipts: bool,
    ) -> Result<()> {
        let mut pages = if receipts {
            self.journal.receipt_pages()
        } else {
            Vec::new()
        };
        while !pages.is_empty() {
            crate::sim::hydrated(pages.len());
            let loaded = EncodedPayload::load_many_noting(&pages, store, id, read).await?;
            pages = self.journal.absorb_receipt_pages(loaded)?;
        }
        for (op, mut levels) in self.journal.steer_pages() {
            let mut pages = Vec::new();
            while let Some(level) = levels.pop() {
                let loaded = EncodedPayload::load_many_noting(&pages, store, id, read).await?;
                pages = JournalState::steer_page_children(&loaded)?;
                pages.extend(level);
            }
            let slots = EncodedPayload::load_many_noting(&pages, store, id, read).await?;
            self.journal.absorb_steers(&op, &slots)?;
        }
        Ok(())
    }

    pub(crate) async fn hydrate_read(
        &mut self,
        reader: &mut dyn StateReader,
        id: &str,
    ) -> Result<()> {
        let mut pages = self.journal.receipt_pages();
        while !pages.is_empty() {
            let loaded = EncodedPayload::read_many(&pages, reader, id).await?;
            pages = self.journal.absorb_receipt_pages(loaded)?;
        }
        for (op, mut levels) in self.journal.steer_pages() {
            let mut pages = Vec::new();
            while let Some(level) = levels.pop() {
                let loaded = EncodedPayload::read_many(&pages, reader, id).await?;
                pages = JournalState::steer_page_children(&loaded)?;
                pages.extend(level);
            }
            let slots = EncodedPayload::read_many(&pages, reader, id).await?;
            self.journal.absorb_steers(&op, &slots)?;
        }
        Ok(())
    }

    pub(crate) fn retain_terminal_receipts(&mut self, limit: usize) -> bool {
        let before = self.operations().len();
        let changed = self.journal.retain_terminal_receipts(limit);
        if self.operations().len() != before
            && let Some(session) = &mut self.session
        {
            session.history_pruned = true;
        }
        changed
    }

    pub(crate) fn from_checkpoint(revision: u64, checkpoint: DurableCheckpoint) -> Result<Self> {
        Ok(Self {
            journal: JournalState::from_checkpoint(revision, checkpoint)?,
            session: None,
        })
    }

    fn pin_if(&mut self, pin: bool) {
        if pin
            && let Some(checkpoint) = self.journal.latest_checkpoint()
            && let Some(record) = &mut self.session
            && record.branch.is_none()
            && matches!(
                record.lineage.origin,
                nanocode_agent_core::Origin::Fork | nanocode_agent_core::Origin::SideConversation
            )
        {
            record.start_checkpoint = Some(checkpoint.key().to_owned());
        }
    }

    pub(crate) fn apply_transition(&mut self, revision: u64, entry: Transition) -> Result<()> {
        let pin = !self.has_operations() && matches!(entry, Transition::CheckpointCommitted { .. });
        self.journal.apply_transition(revision, entry)?;
        self.pin_if(pin);
        Ok(())
    }

    pub(crate) fn apply_within(&mut self, revision: u64, entry: Transition) -> Result<()> {
        let pin = !self.has_operations() && matches!(entry, Transition::CheckpointCommitted { .. });
        self.journal.apply_within(revision, entry)?;
        self.pin_if(pin);
        Ok(())
    }

    pub(crate) fn retracted(revision: u64) -> Self {
        Self {
            journal: JournalState::retracted(revision),
            session: None,
        }
    }

    pub(crate) fn advance_revision(&mut self, revision: u64) -> Result<()> {
        self.journal.advance_revision(revision)
    }
}
