use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

macro_rules! mutations {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Mutation {
            None,
            $($variant,)+
        }

        impl Mutation {
            pub const ALL: [Self; 45] = [$(Self::$variant,)+];

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    Self::None => "none",
                    $(Self::$variant => $name,)+
                }
            }

            #[must_use]
            pub fn parse(name: &str) -> Option<Self> {
                Self::ALL.into_iter().find(|m| m.name() == name)
            }
        }
    };
}

mutations!(
    ChecksumSkipped => "checksum_skipped",
    TornAccepted => "torn_accepted",
    EntryRewritten => "entry_rewritten",
    SqlFenceUnchecked => "sql_fence_unchecked",
    SqlGateSplit => "sql_gate_split",
    ClosedThinkingWritten => "closed_thinking_written",
    ShardAcksBeforeFlush => "shard_acks_before_flush",
    ShardRowPerFrame => "shard_row_per_frame",
    ShardIndexStale => "shard_index_stale",
    SpillDropsBeforePut => "spill_drops_before_put",
    PackIndexOffByOne => "pack_index_off_by_one",
    SpillDeletesRows => "spill_deletes_rows",
    SqliteDuplicateCommitted => "sqlite_duplicate_committed",
    SqliteUncertainRetried => "sqlite_uncertain_retried",
    CompactionValuesDropped => "compaction_values_dropped",
    CompactionCloseDropped => "compaction_close_dropped",
    GateVersionForgotten => "gate_version_forgotten",
    SqlLogDeferredBaseDropped => "sql_log_deferred_base_dropped",
    SoleLiveTip => "sole_live_tip",
    TemplateMarkIgnored => "template_mark_ignored",
    SnapshotColdUnchecked => "snapshot_cold_unchecked",
    SnapshotPlainUnchecked => "snapshot_plain_unchecked",
    SnapshotLiftedIdsUnseen => "snapshot_lifted_ids_unseen",
    SnapshotChunkUnchecked => "snapshot_chunk_unchecked",
    SnapshotChunkGeneration => "snapshot_chunk_generation",
    SnapshotChunkMissing => "snapshot_chunk_missing",
    AtRiskRoundsIgnored => "at_risk_rounds_ignored",
    AtRiskCancelDropsCost => "at_risk_cancel_drops_cost",
    SnapshotChunkKeysUnindexed => "snapshot_chunk_keys_unindexed",
    DeltaCheckSkipped => "delta_check_skipped",
    DeltaKeyframeSkipped => "delta_keyframe_skipped",
    DeltaCompactionChained => "delta_compaction_chained",
    SnapshotTailsUnplaced => "snapshot_tails_unplaced",
    SpillUnprobed => "spill_unprobed",
    ColdSealTakesAll => "cold_seal_takes_all",
    TemplateDictUnshipped => "template_dict_unshipped",
    SectionsUnpaged => "sections_unpaged",
    RowsUnretired => "rows_unretired",
    CompactionRowsKept => "compaction_rows_kept",
    RowsCopied => "rows_copied",
    HarnessDeduplicated => "harness_deduplicated",
    SqlChunksOrdInt4 => "sql_chunks_ord_int4",
    ReplyCancelLosesThinking => "reply_cancel_loses_thinking",
    DeltaUnboundedPredecessor => "delta_unbounded_predecessor",
    SqliteForgottenGatesKept => "sqlite_forgotten_gates_kept",
);

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);
static SECTIONS_VERIFIED: AtomicBool = AtomicBool::new(false);
static SNAPSHOTS_INLINE_BELOW: AtomicUsize = AtomicUsize::new(0);
static GATE_DELTAS_RELEASED: AtomicBool = AtomicBool::new(false);
static CODEX_TURNS_RELEASED: AtomicBool = AtomicBool::new(false);

std::thread_local! {
    static PAGED_SECTIONS: Cell<u64> = const { Cell::new(0) };
    static ROWS_LOST: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn paged_section() {
    PAGED_SECTIONS.set(PAGED_SECTIONS.get() + 1);
}

pub fn paged_sections() -> u64 {
    PAGED_SECTIONS.get()
}

pub(crate) fn row_lost() {
    ROWS_LOST.set(ROWS_LOST.get() + 1);
}

pub fn rows_lost() -> u64 {
    ROWS_LOST.get()
}

pub(crate) fn retires_rows() -> bool {
    !mutated(Mutation::RowsUnretired)
}

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

pub fn verify_sections(verified: bool) {
    SECTIONS_VERIFIED.store(verified, Ordering::SeqCst);
}

pub(crate) fn sections_verified() -> bool {
    SECTIONS_VERIFIED.load(Ordering::Relaxed)
}

pub fn inline_snapshots_below(bytes: usize) {
    SNAPSHOTS_INLINE_BELOW.store(bytes, Ordering::Release);
}

pub(crate) fn snapshots_inline_below() -> Option<usize> {
    match SNAPSHOTS_INLINE_BELOW.load(Ordering::Acquire) {
        0 => None,
        bytes => Some(bytes),
    }
}

pub fn release_gate_deltas(released: bool) {
    GATE_DELTAS_RELEASED.store(released, Ordering::SeqCst);
}

pub(crate) fn gate_deltas_released() -> bool {
    GATE_DELTAS_RELEASED.load(Ordering::Relaxed)
}

pub fn release_codex_turns(released: bool) {
    CODEX_TURNS_RELEASED.store(released, Ordering::SeqCst);
}

pub(crate) fn codex_turns_released() -> bool {
    CODEX_TURNS_RELEASED.load(Ordering::Relaxed)
}
