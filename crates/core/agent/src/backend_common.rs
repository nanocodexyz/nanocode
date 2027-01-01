use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};

use nanocode_agent_types::usage::{
    CostStatus, EstimatedUsdCost, ReportedTurnUsage, ServiceTier, TurnUsage,
};
use nanocode_types::events::{ModelCallBilling, ModelCallCost};

#[derive(Debug, Default)]
pub struct CompletedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Default)]
struct ToolCallSlot {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct ToolCallDeltaBuffer {
    slots: BTreeMap<u32, ToolCallSlot>,
}

impl ToolCallDeltaBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_start(&mut self, index: u32, id: impl Into<String>, name: impl Into<String>) {
        let slot = self.slots.entry(index).or_default();
        slot.id = id.into();
        slot.name = name.into();
    }

    pub fn push_delta(&mut self, index: u32, arguments: &str) {
        self.slots
            .entry(index)
            .or_default()
            .arguments
            .push_str(arguments);
    }

    pub fn finish_all(&mut self) -> Vec<CompletedToolCall> {
        let entries: Vec<_> = std::mem::take(&mut self.slots)
            .into_iter()
            .map(|(_, slot)| CompletedToolCall {
                id: slot.id,
                name: slot.name,
                arguments: slot.arguments,
            })
            .collect();
        entries
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UsageAccumulator {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

impl UsageAccumulator {
    pub const fn new() -> Self {
        Self {
            input_tokens: 0,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 0,
            reasoning_output_tokens: 0,
            total_tokens: 0,
        }
    }

    pub fn add(
        &mut self,
        input: u64,
        cached_input: u64,
        cache_write: u64,
        output: u64,
        reasoning: u64,
        total: u64,
    ) {
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(cached_input);
        self.cache_write_input_tokens = self.cache_write_input_tokens.saturating_add(cache_write);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.reasoning_output_tokens = self.reasoning_output_tokens.saturating_add(reasoning);
        self.total_tokens = self.total_tokens.saturating_add(total);
    }

    pub fn into_turn_usage(self, cost: Option<EstimatedUsdCost>, status: CostStatus) -> TurnUsage {
        TurnUsage::from_reported(ReportedTurnUsage {
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            cache_write_input_tokens: self.cache_write_input_tokens,
            output_tokens: self.output_tokens,
            reasoning_output_tokens: self.reasoning_output_tokens,
            total_tokens: self.total_tokens,
            estimated_cost: cost,
            cost_status: status,
        })
    }

    pub fn into_billing(self, nano_usd: u64, service_tier: ServiceTier) -> ModelCallBilling {
        ModelCallBilling {
            service_tier,
            cost: ModelCallCost::ReportedByProvider(nano_usd),
        }
    }

    pub fn into_estimated_billing(
        self,
        nano_usd: u64,
        service_tier: ServiceTier,
    ) -> ModelCallBilling {
        ModelCallBilling {
            service_tier,
            cost: ModelCallCost::EstimatedFromUsage(nano_usd),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.total_tokens == 0
            && self.input_tokens == 0
            && self.output_tokens == 0
            && self.reasoning_output_tokens == 0
    }
}

#[derive(Debug, Default)]
pub struct CallLedger {
    active: BTreeMap<String, ()>,
    settled_count: u64,
}

impl CallLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(&mut self, id: impl Into<String>) {
        self.active.insert(id.into(), ());
    }

    pub fn settle(&mut self, id: &str) -> bool {
        if self.active.remove(id).is_some() {
            self.settled_count = self.settled_count.saturating_add(1);
            true
        } else {
            false
        }
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.active.contains_key(id)
    }

    pub fn pending_ids(&self) -> impl Iterator<Item = &str> {
        self.active.keys().map(String::as_str)
    }

    pub fn pending_count(&self) -> usize {
        self.active.len()
    }

    pub fn settled_count(&self) -> u64 {
        self.settled_count
    }

    pub fn has_pending(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn drain_pending(&mut self) -> Vec<String> {
        std::mem::take(&mut self.active).into_keys().collect()
    }
}

pub struct TurnLifecycle(AtomicU8);

const OPEN: u8 = 0;
const STOPPING: u8 = 1;
const CLOSED: u8 = 2;

impl TurnLifecycle {
    pub const fn new() -> Self {
        Self(AtomicU8::new(OPEN))
    }

    pub fn life(&self) -> u8 {
        self.0.load(Ordering::SeqCst)
    }

    pub fn is_open(&self) -> bool {
        self.life() == OPEN
    }

    pub fn begin_stop(&self) -> bool {
        self.0
            .compare_exchange(OPEN, STOPPING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn close(&self) -> bool {
        self.0.swap(CLOSED, Ordering::SeqCst) != CLOSED
    }
}

impl Default for TurnLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

pub fn elapsed_ns(started: nanocode_platform::Instant) -> u64 {
    u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX)
}
