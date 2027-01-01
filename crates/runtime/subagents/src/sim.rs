use std::sync::atomic::{AtomicU8, Ordering};

macro_rules! mutations {
    ($($variant:ident => $name:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Mutation {
            $($variant,)*
        }

        impl Mutation {
            pub const ALL: [Self; [$(Self::$variant),*].len()] = [$(Self::$variant),*];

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
    WaitRepeatsIds => "subagents_wait_repeats_ids",
    WaitRepeatsUnread => "subagents_wait_repeats_unread",
    WaitIgnoresCarrierRelease => "subagents_wait_ignores_carrier_release",
    WaitKeepsOriginTurn => "subagents_wait_keeps_origin_turn",
    WaitForgetsDiscard => "subagents_wait_forgets_discard",
    RestoreRemembersWaits => "subagents_restore_remembers_waits",
    RouteSkipsClaim => "subagents_route_skips_claim",
    ScopeJobsOverlap => "subagents_scope_jobs_overlap",
    RestoreSharesClaim => "subagents_restore_shares_claim",
    ScopeJobsStopInline => "subagents_scope_jobs_stop_inline",
    ScopeLocksKept => "subagents_scope_locks_kept",
    CancelHoldKept => "subagents_cancel_hold_kept",
    RestoreFailureCached => "subagents_restore_failure_cached",
    CapacityUntyped => "subagents_capacity_untyped",
    DeliveryFresh => "subagents_delivery_fresh",
    CancelUnretried => "subagents_cancel_unretried",
    RemoteConversationClaimed => "subagents_remote_conversation_claimed",
    ReadyStopsRoot => "subagents_ready_stops_root",
    KeptRedelivered => "subagents_kept_redelivered",
    SubmitKeepsTurn => "subagents_submit_keeps_turn",
    FactsJournaled => "subagents_facts_journaled",
    RemoteResumeMessaged => "subagents_remote_resume_messaged",
    FactsMessageUnkeyed => "subagents_facts_message_unkeyed",
    FactsSpawnUnprobed => "subagents_facts_spawn_unprobed",
    FactsTreeFromResults => "subagents_facts_tree_from_results",
    FactsTurnUnlogged => "subagents_facts_turn_unlogged",
    FactsChildUnkeyed => "subagents_facts_child_unkeyed",
    FactsReopenRestarts => "subagents_facts_reopen_restarts",
    FactsReopenForgetsSends => "subagents_facts_reopen_forgets_sends",
    FactsProbeSkipped => "subagents_facts_probe_skipped",
    FactsSettledUnsubmitted => "subagents_facts_settled_unsubmitted",
    FactsReopenPending => "subagents_facts_reopen_pending",
    FactsMessageIdsReused => "subagents_facts_message_ids_reused",
    FactsRedeliveryRenumbered => "subagents_facts_redelivery_renumbered",
    FactsBatchSpawnUnlogged => "subagents_facts_batch_spawn_unlogged",
    FactsForkSpawnUnlogged => "subagents_facts_fork_spawn_unlogged",
    FactsSpawnIdsRandom => "subagents_facts_spawn_ids_random",
    FactsSpawnsUnread => "subagents_facts_spawns_unread",
    FactsListingResumes => "subagents_facts_listing_resumes",
    FactsReopenByNumber => "subagents_facts_reopen_by_number",
    FactsTreeUnreopened => "subagents_facts_tree_unreopened",
    FactsRemoteCallsUnread => "subagents_facts_remote_calls_unread",
    FactsRemoteCallsUnlogged => "subagents_facts_remote_calls_unlogged",
    FactsRemoteSendsUnlogged => "subagents_facts_remote_sends_unlogged",
    FactsQueuedSpawnUnlogged => "subagents_facts_queued_spawn_unlogged",
    FactsSettleUnlogged => "subagents_facts_settle_unlogged",
    FactsDispatchUnlogged => "subagents_facts_dispatch_unlogged",
    FactsDropUnlogged => "subagents_facts_drop_unlogged",
    FactsLastOutputDropped => "subagents_facts_last_output_dropped",
    FactsCutRerun => "subagents_facts_cut_rerun",
    FactsCutUnlogged => "subagents_facts_cut_unlogged",
    DirectoryIgnoresIds => "subagents_directory_ignores_ids",
    DirectoryIncludesOutput => "subagents_directory_includes_output",
    DirectoryObservesStatus => "subagents_directory_observes_status",
    WaitNeedsRootWatch => "subagents_wait_needs_root_watch",
    WaitKeepsRetiredClaim => "subagents_wait_keeps_retired_claim",
    WaitIgnoresReturnedRevision => "subagents_wait_ignores_returned_revision",
    WaitSharesAdmittedClaim => "subagents_wait_shares_admitted_claim",
    WaitReadsCutCarrier => "subagents_wait_reads_cut_carrier",
    WaitParksAnyCancel => "subagents_wait_parks_any_cancel",
    WaitReadsOmittedCarrier => "subagents_wait_reads_omitted_carrier",
    WaitDropsUnread => "subagents_wait_drops_unread",
    FactsCompactionReadAsModelOut => "subagents_facts_compaction_read_as_model_out",
    SubagentIdBeforePreamble => "subagents_id_before_preamble",
    PlainFinalMessageRejected => "subagents_plain_final_message_rejected",
    FactsUsageDropped => "subagents_facts_usage_dropped",
    FactsReattachAlways => "subagents_facts_reattach_always",
    FactsReattachIgnored => "subagents_facts_reattach_ignored",
    FactsRefusedSendReplayed => "subagents_facts_refused_send_replayed",
    FactsMessageThreadsSkipped => "subagents_facts_message_threads_skipped",
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}
