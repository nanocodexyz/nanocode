use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    SubagentJournalKeepsRevision,
    CellJournalKeepsHead,
    CarryIgnoresEarlierRead,
    CarryIgnoresPrunedReceipts,
    AdmissionBusyFatal,
    RestoredChildTakesTurns,
    TurnRereadsSession,
    ResumableReadsHistory,
    FactsOnlyHidden,
    CommittedKeysOwned,
    ExistingRefused,
    DroppedMarkerOrdered,
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

#[must_use]
pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

std::thread_local! {
    static HYDRATED_RECEIPT_PAGES: Cell<u64> = const { Cell::new(0) };
}

#[must_use]
pub fn hydrated_receipt_pages() -> u64 {
    HYDRATED_RECEIPT_PAGES.with(Cell::get)
}

pub(crate) fn hydrated(pages: usize) {
    HYDRATED_RECEIPT_PAGES.with(|h| h.set(h.get() + pages as u64));
}
