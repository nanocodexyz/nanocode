use crate::{
    model::{
        CompactionRecord, ContextError, ContextSnapshot, IndexRange, Page, PageId, PageInput,
        PageKind, PageRef, Pin, PinEntry, PinScope, derive_preview, estimate_tokens,
        sanitize_preview,
    },
    sim::{Mutation, mutated},
};
use nanocode_bytes::Bytes;
use nanocode_sync::Atom;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    sync::Arc,
};

#[derive(Clone, Default)]
struct State {
    active: Vec<PageId>,
    objects: BTreeMap<PageId, Arc<Page>>,
    pins: BTreeMap<PageId, Pin>,
    compactions: Vec<CompactionRecord>,
    outputs: BTreeMap<String, Bytes>,
}

#[derive(Serialize)]
struct CanonicalPage<'a> {
    kind: PageKind,
    tool_call_ids: &'a [String],
    tool_result_for: Option<&'a str>,
    data: &'a Value,
}

#[derive(Clone, Default)]
pub struct ContextMemory {
    state: Arc<Atom<State>>,
}

impl ContextMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&self, input: PageInput) -> Result<PageId, ContextError> {
        let canonical = CanonicalPage {
            kind: input.kind,
            tool_call_ids: &input.tool_call_ids,
            tool_result_for: input.tool_result_for.as_deref(),
            data: &input.data,
        };
        let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
        let object_id = PageId::from_bytes(&bytes);
        let est_tokens = input.est_tokens.unwrap_or_else(|| estimate_tokens(&bytes));
        let preview = input
            .preview
            .map(|raw| sanitize_preview(&raw))
            .unwrap_or_else(|| derive_preview(&input.data));
        let page = Arc::new(Page {
            object_id: object_id.clone(),
            kind: input.kind,
            est_tokens,
            preview,
            tool_call_ids: input.tool_call_ids,
            tool_result_for: input.tool_result_for,
            data: input.data,
        });
        let pin = input.pin;
        self.state.update(|state| {
            state
                .objects
                .entry(object_id.clone())
                .or_insert_with(|| Arc::clone(&page));
            state.active.push(object_id.clone());
            if let Some(pin) = &pin {
                let keep_harness = state
                    .pins
                    .get(&object_id)
                    .is_some_and(|existing| existing.scope == PinScope::Harness);
                if !keep_harness || pin.scope == PinScope::Harness {
                    state.pins.insert(object_id.clone(), pin.clone());
                }
            }
        });
        Ok(object_id)
    }

    pub fn pin(
        &self,
        selector: &PageRef,
        scope: PinScope,
        reason: String,
    ) -> Result<PageId, ContextError> {
        self.state.modify(|state| {
            let id = resolve_ref(state, selector)?;
            if let Some(existing) = state.pins.get(&id)
                && existing.scope == PinScope::Harness
                && scope != PinScope::Harness
            {
                return Err(ContextError::HarnessPinImmutable(id));
            }
            state.pins.insert(
                id.clone(),
                Pin {
                    scope,
                    reason: sanitize_preview(&reason),
                },
            );
            Ok(id)
        })
    }

    pub fn unpin(&self, selector: &PageRef, by: PinScope) -> Result<PageId, ContextError> {
        self.state.modify(|state| {
            let id = resolve_ref(state, selector)?;
            if let Some(existing) = state.pins.get(&id)
                && existing.scope == PinScope::Harness
                && by != PinScope::Harness
                && !mutated(Mutation::AllowUnpinHarness)
            {
                return Err(ContextError::HarnessPinImmutable(id));
            }
            state.pins.remove(&id);
            Ok(id)
        })
    }

    pub fn compact(
        &self,
        range: IndexRange,
        summary: String,
    ) -> Result<CompactionRecord, ContextError> {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return Err(ContextError::EmptySummary);
        }
        let summary_text = trimmed.to_owned();
        self.state.modify(|state| {
            let len = u32::try_from(state.active.len()).unwrap_or(u32::MAX);
            if range.end >= len {
                return Err(ContextError::OutOfBounds {
                    index: range.end,
                    len,
                });
            }
            let start = usize::try_from(range.start).unwrap_or(usize::MAX);
            let end = usize::try_from(range.end).unwrap_or(usize::MAX);
            check_pins_for_range(state, start, end)?;
            check_tool_pairs(state, start, end)?;
            apply_compaction(state, start, end, &summary_text)
        })
    }

    pub fn restore(&self, selector: &PageRef) -> Result<CompactionRecord, ContextError> {
        self.state.modify(|state| {
            let id = resolve_ref(state, selector)?;
            let Some(rec_idx) = state
                .compactions
                .iter()
                .rposition(|record| record.summary_id == id)
            else {
                return Err(ContextError::NotACompaction(id));
            };
            let active_pos = state.active.iter().position(|item| *item == id);
            let Some(pos) = active_pos else {
                if mutated(Mutation::AllowBuriedRestore) {
                    let record = state.compactions.remove(rec_idx);
                    state.active.extend(record.replaced_object_ids.clone());
                    return Ok(record);
                }
                return Err(ContextError::CompactionNotAtTip(id));
            };
            let record = state.compactions.remove(rec_idx);
            state
                .active
                .splice(pos..=pos, record.replaced_object_ids.clone());
            Ok(record)
        })
    }

    pub fn evict_to_budget(&self, target_tokens: u64) -> Vec<PageId> {
        self.state.update(|state| {
            let mut evicted = Vec::new();
            while active_tokens(state) > target_tokens {
                let Some((start, end)) = find_oldest_evictable_group(state) else {
                    break;
                };
                let removed: Vec<PageId> = state.active.drain(start..=end).collect();
                evicted.extend(removed);
            }
            evicted
        })
    }

    pub fn spill_output(&self, name: String, bytes: Bytes) -> Result<String, ContextError> {
        if !valid_output_name(&name) {
            return Err(ContextError::InvalidOutputName(name));
        }
        self.state.modify(|state| {
            if state.outputs.contains_key(&name) {
                return Err(ContextError::DuplicateOutput(name.clone()));
            }
            state.outputs.insert(name.clone(), bytes.clone());
            Ok(name.clone())
        })
    }

    pub fn apply_ctl(&self, text: &str) -> Result<String, ContextError> {
        let mut replies = Vec::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let reply = self.apply_ctl_line(line)?;
            replies.push(reply);
        }
        if replies.is_empty() {
            return Err(ContextError::InvalidControlCommand(text.to_owned()));
        }
        Ok(replies.join("\n"))
    }

    fn apply_ctl_line(&self, line: &str) -> Result<String, ContextError> {
        let mut parts = line.splitn(2, char::is_whitespace);
        let verb = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default().trim();
        match verb {
            "pin" => {
                let mut args = rest.splitn(2, char::is_whitespace);
                let target = args.next().unwrap_or_default();
                let reason = args.next().unwrap_or("pinned via ctl").trim();
                let id = self.pin(&PageRef::parse(target)?, PinScope::Agent, reason.to_owned())?;
                Ok(format!("pinned {id}"))
            }
            "unpin" => {
                let id = self.unpin(&PageRef::parse(rest)?, PinScope::Agent)?;
                Ok(format!("unpinned {id}"))
            }
            "compact" => {
                let mut args = rest.splitn(2, char::is_whitespace);
                let range_raw = args.next().unwrap_or_default();
                let summary = args.next().unwrap_or_default().trim();
                let rec = self.compact(IndexRange::parse(range_raw)?, summary.to_owned())?;
                Ok(format!("compacted into {}", rec.summary_id))
            }
            "restore" => {
                let rec = self.restore(&PageRef::parse(rest)?)?;
                Ok(format!(
                    "restored {} ({} pages)",
                    rec.summary_id,
                    rec.replaced_object_ids.len()
                ))
            }
            _ => Err(ContextError::InvalidControlCommand(line.to_owned())),
        }
    }

    pub fn snapshot(&self) -> ContextSnapshot {
        let state = self.state.get();
        build_snapshot(&state)
    }

    pub fn object(&self, id: &PageId) -> Option<Arc<Page>> {
        self.state.read(|state| state.objects.get(id).cloned())
    }

    pub fn object_json(&self, id: &PageId) -> Option<Bytes> {
        let page = self.object(id)?;
        let bytes = serde_json::to_vec_pretty(page.as_ref()).ok()?;
        Some(Bytes::from(bytes))
    }

    pub fn object_ids(&self) -> Vec<PageId> {
        self.state
            .read(|state| state.objects.keys().cloned().collect())
    }

    pub fn output(&self, name: &str) -> Option<Bytes> {
        self.state.read(|state| state.outputs.get(name).cloned())
    }

    pub fn output_names(&self) -> Vec<String> {
        self.state
            .read(|state| state.outputs.keys().cloned().collect())
    }

    pub fn render_status(&self) -> String {
        let snap = self.snapshot();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "est_tokens: {}  compactions: {}",
            snap.est_tokens, snap.compaction_count
        );
        let _ = writeln!(
            out,
            "{:<4} {:<12} {:<20} {:>6}  {:<8} PREVIEW",
            "IDX", "OBJECT_ID", "KIND", "~TOK", "PIN"
        );
        let pin_map: BTreeMap<&PageId, PinScope> = snap
            .pins
            .iter()
            .map(|entry| (&entry.object_id, entry.scope))
            .collect();
        for (idx, page) in snap.pages.iter().enumerate() {
            let pin = pin_map
                .get(&page.object_id)
                .map_or("-", |scope| scope.as_str());
            let _ = writeln!(
                out,
                "{:<4} {:<12} {:<20} {:>6}  {:<8} {}",
                idx,
                page.object_id.short(),
                page.kind.as_str(),
                page.est_tokens,
                pin,
                page.preview
            );
        }
        out
    }

    pub fn render_pins(&self) -> String {
        let snap = self.snapshot();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<4} {:<12} {:<8} REASON",
            "IDX", "OBJECT_ID", "SCOPE"
        );
        for entry in &snap.pins {
            let idx = entry
                .index
                .map_or_else(|| "-".to_owned(), |idx| idx.to_string());
            let _ = writeln!(
                out,
                "{:<4} {:<12} {:<8} {}",
                idx,
                entry.object_id.short(),
                entry.scope.as_str(),
                entry.reason
            );
        }
        out
    }

    pub fn render_current_json(&self) -> Bytes {
        let snap = self.snapshot();
        let bytes = serde_json::to_vec_pretty(&snap).unwrap_or_default();
        Bytes::from(bytes)
    }
}

fn build_snapshot(state: &State) -> ContextSnapshot {
    let mut pages = Vec::with_capacity(state.active.len());
    let mut est_tokens = 0u64;
    let mut active_index: BTreeMap<&PageId, u32> = BTreeMap::new();
    for (idx, id) in state.active.iter().enumerate() {
        if let Some(page) = state.objects.get(id) {
            est_tokens = est_tokens.saturating_add(page.est_tokens);
            pages.push(page.as_ref().clone());
        }
        if let Ok(idx_u32) = u32::try_from(idx) {
            active_index.entry(id).or_insert(idx_u32);
        }
    }
    let pins = state
        .pins
        .iter()
        .map(|(id, pin)| PinEntry {
            index: active_index.get(id).copied(),
            object_id: id.clone(),
            scope: pin.scope,
            reason: pin.reason.clone(),
        })
        .collect();
    ContextSnapshot {
        est_tokens,
        compaction_count: u32::try_from(state.compactions.len()).unwrap_or(u32::MAX),
        object_count: u32::try_from(state.objects.len()).unwrap_or(u32::MAX),
        pages,
        pins,
        compactions: state.compactions.clone(),
        outputs: state.outputs.keys().cloned().collect(),
    }
}

fn active_tokens(state: &State) -> u64 {
    state
        .active
        .iter()
        .filter_map(|id| state.objects.get(id))
        .fold(0u64, |acc, page| acc.saturating_add(page.est_tokens))
}

fn resolve_ref(state: &State, selector: &PageRef) -> Result<PageId, ContextError> {
    match selector {
        PageRef::Index(idx) => {
            let pos = usize::try_from(*idx).unwrap_or(usize::MAX);
            state
                .active
                .get(pos)
                .cloned()
                .ok_or_else(|| ContextError::OutOfBounds {
                    index: *idx,
                    len: u32::try_from(state.active.len()).unwrap_or(u32::MAX),
                })
        }
        PageRef::ObjectId(prefix) => {
            if let Ok(exact) = PageId::parse(prefix)
                && state.objects.contains_key(&exact)
            {
                return Ok(exact);
            }
            let matches: Vec<PageId> = state
                .objects
                .keys()
                .filter(|id| id.as_str().starts_with(prefix.as_str()))
                .cloned()
                .collect();
            match matches.as_slice() {
                [] => Err(ContextError::PageNotFound(prefix.clone())),
                [only] => Ok(only.clone()),
                _ => Err(ContextError::AmbiguousPrefix(prefix.clone())),
            }
        }
    }
}

fn check_pins_for_range(state: &State, start: usize, end: usize) -> Result<(), ContextError> {
    if mutated(Mutation::AllowCompactPinned) {
        return Ok(());
    }
    for (offset, id) in state.active[start..=end].iter().enumerate() {
        if let Some(pin) = state.pins.get(id) {
            let index = u32::try_from(start + offset).unwrap_or(u32::MAX);
            return Err(ContextError::PinnedPage {
                index,
                object_id: id.clone(),
                scope: pin.scope,
            });
        }
    }
    Ok(())
}

fn check_tool_pairs(state: &State, start: usize, end: usize) -> Result<(), ContextError> {
    if mutated(Mutation::AllowSplitToolPair) {
        return Ok(());
    }
    let mut inside_calls = BTreeSet::new();
    let mut inside_results = BTreeSet::new();
    let mut outside_calls = BTreeSet::new();
    let mut outside_results = BTreeSet::new();
    for (idx, id) in state.active.iter().enumerate() {
        let Some(page) = state.objects.get(id) else {
            continue;
        };
        let inside = idx >= start && idx <= end;
        for call_id in &page.tool_call_ids {
            if inside {
                inside_calls.insert(call_id.as_str());
            } else {
                outside_calls.insert(call_id.as_str());
            }
        }
        if let Some(res_for) = page.tool_result_for.as_deref() {
            if inside {
                inside_results.insert(res_for);
            } else {
                outside_results.insert(res_for);
            }
        }
    }
    if let Some(split) = inside_calls.intersection(&outside_results).next() {
        return Err(ContextError::SplitToolPair {
            call_id: (*split).to_owned(),
        });
    }
    if let Some(split) = inside_results.intersection(&outside_calls).next() {
        return Err(ContextError::SplitToolPair {
            call_id: (*split).to_owned(),
        });
    }
    Ok(())
}

fn apply_compaction(
    state: &mut State,
    start: usize,
    end: usize,
    summary_text: &str,
) -> Result<CompactionRecord, ContextError> {
    let replaced_object_ids: Vec<PageId> = state.active[start..=end].to_vec();
    let est_tokens_before = replaced_object_ids
        .iter()
        .filter_map(|id| state.objects.get(id))
        .fold(0u64, |acc, page| acc.saturating_add(page.est_tokens));
    let data = json!({
        "summary": summary_text,
        "replaced_object_ids": replaced_object_ids,
    });
    let canonical = CanonicalPage {
        kind: PageKind::CompactionSummary,
        tool_call_ids: &[],
        tool_result_for: None,
        data: &data,
    };
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let summary_id = PageId::from_bytes(&bytes);
    let est_tokens_after = estimate_tokens(summary_text.as_bytes()).max(1);
    let summary_page = Arc::new(Page {
        object_id: summary_id.clone(),
        kind: PageKind::CompactionSummary,
        est_tokens: est_tokens_after,
        preview: sanitize_preview(summary_text),
        tool_call_ids: Vec::new(),
        tool_result_for: None,
        data,
    });
    state
        .objects
        .entry(summary_id.clone())
        .or_insert(summary_page);
    if mutated(Mutation::DropCompactedObjects) {
        for old_id in &replaced_object_ids {
            state.objects.remove(old_id);
        }
    }
    state
        .active
        .splice(start..=end, std::iter::once(summary_id.clone()));
    let record = CompactionRecord {
        summary_id,
        replaced_object_ids,
        est_tokens_before,
        est_tokens_after,
    };
    state.compactions.push(record.clone());
    Ok(record)
}

fn find_oldest_evictable_group(state: &State) -> Option<(usize, usize)> {
    let ignore_pins = mutated(Mutation::EvictPinnedOnFallback);
    for start in 0..state.active.len() {
        let mut end = start;
        loop {
            let group_pinned = !ignore_pins
                && state.active[start..=end]
                    .iter()
                    .any(|id| state.pins.contains_key(id));
            if group_pinned {
                break;
            }
            if check_tool_pairs(state, start, end).is_ok() {
                return Some((start, end));
            }
            if end + 1 >= state.active.len() {
                break;
            }
            end += 1;
        }
    }
    None
}

fn valid_output_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}
