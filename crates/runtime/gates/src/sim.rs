use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use nanocode_workspace_fs::Digest;

use crate::effects::Workspace;

pub use crate::waypoints::WAYPOINTS;

macro_rules! mutations {
    ($($variant:ident => $name:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Mutation {
            $($variant,)*
        }

        impl Mutation {
            pub const ALL: [Self; 68] = [$(Self::$variant,)*];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }
        }
    };
}

mutations! {
    None => "none",
    ReplyBeforeGate => "runtime_reply_before_gate",
    RedispatchOnResume => "runtime_redispatch_on_resume",
    RecoverSkipped => "runtime_recover_skipped",
    CompactionIgnored => "runtime_compaction_ignored",
    ViewInline => "workspace_view_inline",
    ViewCurrent => "workspace_view_current",
    ViewUnverified => "workspace_view_unverified",
    RootsIgnored => "workspace_roots_ignored",
    RootsKept => "workspace_roots_kept",
    SeenIgnored => "gates_seen_ignored",
    CompactionFlushed => "runtime_compaction_flushed",
    SeenUnaged => "runtime_seen_unaged",
    CompactionPromptsDropped => "runtime_compaction_prompts_dropped",
    AckSkipped => "runtime_ack_skipped",
    RebuildUnbased => "gates_rebuild_unbased",
    CompactionBuffered => "gates_compaction_buffered",
    LiveErrorMasked => "gates_live_error_masked",
    CompactionRouteDropped => "gates_compaction_route_dropped",
    SessionUnindexed => "gates_session_unindexed",
    PreviewForgotten => "gates_preview_forgotten",
    HistoryRepliesDropped => "gates_history_replies_dropped",
    NativeResultDropped => "gates_native_result_dropped",
    NativeUsesUnreconciled => "gates_native_uses_unreconciled",
    BoundaryUnpinned => "gates_boundary_unpinned",
    ResumableReread => "gates_resumable_reread",
    ClaimUnchecked => "gates_claim_unchecked",
    ToolTableDropped => "tool_table_dropped",
    SnapshotUnvalidated => "gates_snapshot_unvalidated",
    SnapshotUnchecked => "gates_snapshot_unchecked",
    SnapshotUnpriced => "gates_snapshot_unpriced",
    SnapshotReadsTip => "gates_snapshot_reads_tip",
    SnapshotDuePriced => "gates_snapshot_due_priced",
    CellsUnreplayed => "gates_cells_unreplayed",
    CellsRedispatched => "gates_cells_redispatched",
    SteerReadFromOperations => "gates_steer_read_from_operations",
    TakeoverUnclaimed => "gates_takeover_unclaimed",
    BlobsCopied => "gates_blobs_copied",
    WaypointSkipped => "gates_waypoint_skipped",
    PendingTemplateUnread => "gates_pending_template_unread",
    TurnStartPast => "gates_turn_start_past",
    CloseByPrompt => "gates_close_by_prompt",
    TurnIndexStale => "gates_turn_index_stale",
    TurnOutputSkipped => "gates_turn_output_skipped",
    SnapshotHeadMisread => "gates_snapshot_head_misread",
    StaleClaimed => "gates_stale_claimed",
    SteerOpenUnread => "gates_steer_open_unread",
    AnswersUnread => "gates_answers_unread",
    ReplayedUntipped => "gates_replayed_untipped",
    TurnCostUnread => "gates_turn_cost_unread",
    ExecNamedCell => "gates_exec_named_cell",
    HarnessDeduplicated => "gates_harness_deduplicated",
    CellPrefixRewritten => "rewrites_journal",
    CellSlotsReadEach => "gates_cell_slots_read_each",
    ReplyWhenOpen => "gates_reply_when_open",
    CompactionContextNoticeDropped => "gates_compaction_context_notice_dropped",
    PreloadedToolsUnbound => "gates_preloaded_tools_unbound",
    HistoryPendingSteersShown => "gates_history_pending_steers_shown",
    CancelLeavesExecuting => "gates_cancel_leaves_executing",
    FamilyResolvePinsBound => "gates_family_resolve_pins_bound",
    FamilyDescribedBypassesReplace => "gates_family_described_bypasses_replace",
    FamilyResolveRereadsLive => "gates_family_resolve_rereads_live",
    FamilyResolveLocksBeforeOpen => "gates_family_resolve_locks_before_open",
    FamilyBindMutatesInsideCas => "gates_family_bind_mutates_inside_cas",
    RenderedLeavesExecuting => "gates_rendered_leaves_executing",
    EventAnchorDropped => "gates_event_anchor_dropped",
    EventsRenumbered => "gates_events_renumbered",
    EventsPlacedWritten => "gates_events_placed_written",
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Version,
    Broken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Strict {
    Off,
    Current,
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);
static CONTEND_LOG_UPDATE: AtomicBool = AtomicBool::new(false);
static TURN_INDEX_VERIFIED: AtomicBool = AtomicBool::new(false);
static STRICT: AtomicU8 = AtomicU8::new(Strict::Off as u8);

std::thread_local! {
    static TURN_INDEX_USES: Cell<u64> = const { Cell::new(0) };
    static WAYPOINT_CAP: Cell<u64> = const { Cell::new(WAYPOINTS) };
    static RELEASED_WALKS: Cell<u64> = const { Cell::new(0) };
    static SECTIONS_REFUSED: Cell<u64> = const { Cell::new(0) };
    static VERSIONS_REFUSED: Cell<u64> = const { Cell::new(0) };
    static STRICT_HERE: Cell<Option<Strict>> = const { Cell::new(None) };
}

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
    if mutation == Mutation::None {
        CONTEND_LOG_UPDATE.store(false, Ordering::SeqCst);
    }
}

pub fn contend_log_update_once() {
    CONTEND_LOG_UPDATE.store(true, Ordering::SeqCst);
}

pub(crate) fn take_log_contention() -> bool {
    CONTEND_LOG_UPDATE.swap(false, Ordering::AcqRel)
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

pub fn verify_turn_index(verified: bool) {
    TURN_INDEX_VERIFIED.store(verified, Ordering::SeqCst);
}

pub(crate) fn turn_index_verified() -> bool {
    TURN_INDEX_VERIFIED.load(Ordering::Relaxed)
}

pub fn turn_index_uses() -> u64 {
    TURN_INDEX_USES.get()
}

pub(crate) fn turn_index_used() {
    TURN_INDEX_USES.set(TURN_INDEX_USES.get() + 1);
}

pub fn strict_by_default(strict: Strict) {
    STRICT.store(strict as u8, Ordering::SeqCst);
}

pub fn strict_snapshots(strict: Strict) -> Strict {
    let was = self::strict();
    STRICT_HERE.set(Some(strict));
    was
}

fn strict() -> Strict {
    STRICT_HERE
        .get()
        .unwrap_or(match STRICT.load(Ordering::SeqCst) {
            1 => Strict::Current,
            _ => Strict::Off,
        })
}

pub fn sections_refused() -> u64 {
    SECTIONS_REFUSED.get()
}

pub fn versions_refused() -> u64 {
    VERSIONS_REFUSED.get()
}

pub(crate) fn refused_sections(refusal: Refusal) {
    SECTIONS_REFUSED.set(SECTIONS_REFUSED.get() + 1);
    if refusal == Refusal::Version {
        VERSIONS_REFUSED.set(VERSIONS_REFUSED.get() + 1);
    }
    if strict() != Strict::Off {
        panic!(
            "gates_snapshot_refused: a resume refused a stored snapshot ({refusal:?}) and folded the gate log instead"
        );
    }
}

pub(crate) fn snapshot_read_failed(error: &dyn std::fmt::Display) {
    assert!(
        strict() == Strict::Off,
        "gates_snapshot_read_failed: a resume could not read its stored snapshot ({error}) and folded the gate log instead"
    );
}

pub fn cap_waypoints(count: u64) {
    assert!(count > 0, "a session keeps at least one waypoint");
    WAYPOINT_CAP.set(count);
}

pub(crate) fn waypoints() -> u64 {
    WAYPOINT_CAP.get()
}

pub fn released_walks() -> u64 {
    RELEASED_WALKS.get()
}

pub(crate) fn walked_released() {
    RELEASED_WALKS.set(RELEASED_WALKS.get() + 1);
}

pub(crate) fn viewed(workspace: &dyn Workspace, path: &str, digest: Digest) -> Digest {
    if mutated(Mutation::ViewCurrent) {
        workspace
            .manifest()
            .get(path)
            .and_then(nanocode_workspace_fs::Entry::digest)
            .unwrap_or(digest)
    } else {
        digest
    }
}
