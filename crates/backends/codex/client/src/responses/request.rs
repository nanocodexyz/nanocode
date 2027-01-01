use std::{
    borrow::Cow,
    sync::{Arc, OnceLock, Weak},
};

use nanocode_bytes::Bytes;
use nanocode_http::layer::{BodyChunks, BodySource};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq};
use serde_json::value::{RawValue, to_raw_value};

use super::{
    ContentItem, FunctionOutputBody, FunctionOutputContent, JsonSchema, ResponseItem,
    StrictJsonSchema, ToolDefinition,
};
use crate::{
    client::{
        Model, ModelConfig, PromptCacheRetention, PromptCacheTtl, ReasoningMode,
        ResponsesTransport, Thinking, pricing::ServiceTier, transport::ResponsesGateway,
    },
    sim::{Mutation, mutated},
};

pub const DEFAULT_FUNCTION_NAMESPACE: &str = "functions";

struct SharedPrefix {
    encoded: [OnceLock<Option<Box<[Arc<str>]>>>; 16],
    prefix: Arc<[ResponseItem]>,
    records: Box<[OnceLock<Option<Arc<str>>>]>,
}

fn record<T: Serialize>(value: &T) -> Option<Arc<str>> {
    let mut out = vec![b'='];
    serde_json::to_writer(&mut out, value).ok()?;
    String::from_utf8(out).ok().map(Arc::from)
}

impl SharedPrefix {
    fn new(prefix: Arc<[ResponseItem]>) -> Arc<Self> {
        Arc::new(Self {
            encoded: std::array::from_fn(|_| OnceLock::new()),
            records: prefix.iter().map(|_| OnceLock::new()).collect(),
            prefix,
        })
    }

    fn record(&self, i: usize) -> Option<&Arc<str>> {
        self.records[i]
            .get_or_init(|| record(&self.prefix[i]))
            .as_ref()
    }
}

static LAST_PREFIX: nanocode_sync::SwapOption<SharedPrefix> =
    nanocode_sync::SwapOption::const_empty();

fn shared_prefix(prefix: &Arc<[ResponseItem]>) -> Arc<SharedPrefix> {
    if prefix.is_empty() {
        return SharedPrefix::new(Arc::clone(prefix));
    }
    if let Some(last) = LAST_PREFIX
        .load_full()
        .filter(|last| Arc::ptr_eq(&last.prefix, prefix))
    {
        return last;
    }
    let shared = SharedPrefix::new(Arc::clone(prefix));
    LAST_PREFIX.store(Some(Arc::clone(&shared)));
    shared
}

#[doc(hidden)]
#[must_use]
pub fn shared_prefix_records(prefix: &Arc<[ResponseItem]>) -> Option<Box<[Arc<str>]>> {
    let shared = LAST_PREFIX
        .load_full()
        .filter(|last| Arc::ptr_eq(&last.prefix, prefix))?;
    (0..prefix.len())
        .map(|i| shared.record(i).cloned())
        .collect()
}

#[derive(Clone)]
pub struct RequestProfile {
    session_id: String,
    thread_id: String,
    prompt_cache_key: String,
    prefix: Arc<[ResponseItem]>,
    shared: Arc<SharedPrefix>,
    logical_turn: u64,
    retained_config: Option<(Option<String>, ReasoningMode, bool)>,
    wire: Arc<WireMemo>,
}

impl RequestProfile {
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        prompt_cache_key: impl Into<String>,
        prefix: Arc<[ResponseItem]>,
    ) -> Self {
        let session_id = session_id.into();
        let shared = shared_prefix(&prefix);
        Self {
            shared,
            thread_id: session_id.clone(),
            session_id,
            prompt_cache_key: prompt_cache_key.into(),
            prefix,
            logical_turn: 0,
            retained_config: None,
            wire: Arc::default(),
        }
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    #[must_use]
    pub fn turn_id(&self) -> String {
        format!("{}:{}", self.thread_id, self.logical_turn)
    }

    #[must_use]
    pub const fn logical_turn(&self) -> u64 {
        self.logical_turn
    }

    #[must_use]
    pub fn with_thread_id(mut self, thread_id: impl Into<String>) -> Self {
        self.thread_id = thread_id.into();
        self
    }

    pub(crate) const fn with_logical_turn(mut self, logical_turn: u64) -> Self {
        self.logical_turn = logical_turn;
        self
    }

    #[must_use]
    pub fn prompt_cache_key(&self) -> &str {
        &self.prompt_cache_key
    }

    #[must_use]
    pub fn prefix(&self) -> &[ResponseItem] {
        &self.prefix
    }

    #[doc(hidden)]
    #[must_use]
    pub fn shared_prefix(&self) -> Arc<[ResponseItem]> {
        Arc::clone(&self.prefix)
    }

    fn encoded_prefix(&self, input: &RequestInput<'_>) -> Option<&[Arc<str>]> {
        if !std::ptr::eq(input.input.first, &*self.shared.prefix) {
            return None;
        }
        self.shared.encoded[input.rewrite.flags()]
            .get_or_init(|| {
                self.shared
                    .prefix
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| input.rewrite.supports(item))
                    .map(|(i, item)| match input.rewrite.element(item).rewritten() {
                        Some(item) => record(&item),
                        None => self.shared.record(i).cloned(),
                    })
                    .collect()
            })
            .as_deref()
    }

    pub(crate) fn with_request_content(
        mut self,
        prompt_cache_key: String,
        prefix: Arc<[ResponseItem]>,
        model_id_prefix: Option<String>,
        reasoning_mode: ReasoningMode,
        store_responses: bool,
    ) -> Self {
        self.prompt_cache_key = prompt_cache_key;
        self.shared = SharedPrefix::new(Arc::clone(&prefix));
        self.prefix = prefix;
        self.retained_config = Some((model_id_prefix, reasoning_mode, store_responses));
        self
    }
}

#[derive(Clone, Default)]
pub struct ResponseHistory {
    head: Option<Arc<HistorySegment>>,
    tail: Arc<Vec<ResponseItem>>,
}

struct HistorySegment {
    previous: Option<Arc<Self>>,
    items: Box<[ResponseItem]>,
    len: usize,
    totals: OnceLock<HistoryTotals>,
}

#[derive(Clone, Copy, Default)]
struct HistoryTotals {
    reasoning_tokens: u64,
    images: usize,
    first_image: Option<usize>,
}

impl HistoryTotals {
    fn add(mut self, items: &[ResponseItem], offset: usize) -> Self {
        for (i, item) in items.iter().enumerate() {
            if matches!(
                item,
                ResponseItem::Reasoning {
                    encrypted_content: Some(_),
                    ..
                }
            ) {
                self.reasoning_tokens = self
                    .reasoning_tokens
                    .saturating_add(crate::session::compaction::estimate_item_tokens(item));
            }
            let (images, _) = image_stats(item);
            if images > 0 {
                self.images += images;
                self.first_image.get_or_insert(offset + i);
            }
        }
        self
    }
}

impl HistorySegment {
    fn push(previous: Option<Arc<Self>>, items: Box<[ResponseItem]>) -> Arc<Self> {
        let len = previous.as_ref().map_or(0, |s| s.len) + items.len();
        Arc::new(Self {
            previous,
            items,
            len,
            totals: OnceLock::new(),
        })
    }

    fn start(&self) -> usize {
        self.previous.as_ref().map_or(0, |s| s.len)
    }

    fn totals(&self) -> HistoryTotals {
        if let Some(totals) = self.totals.get() {
            return *totals;
        }
        let mut pending = Vec::new();
        let mut base = HistoryTotals::default();
        let mut cur = Some(self);
        while let Some(seg) = cur {
            if let Some(t) = seg.totals.get() {
                base = *t;
                break;
            }
            pending.push(seg);
            cur = seg.previous.as_deref();
        }
        for seg in pending.into_iter().rev() {
            base = base.add(&seg.items, seg.start());
            let _ = seg.totals.set(base);
        }
        base
    }
}

impl ResponseHistory {
    #[must_use]
    pub fn new(items: Vec<ResponseItem>) -> Self {
        Self {
            head: None,
            tail: Arc::new(items),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn loaded(items: Vec<ResponseItem>) -> Self {
        if items.is_empty() {
            return Self::default();
        }
        Self {
            head: Some(HistorySegment::push(None, items.into_boxed_slice())),
            tail: Arc::default(),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn extended_loaded(&self, keep: usize, items: Vec<ResponseItem>) -> Self {
        let mut h = self.clone();
        if keep < h.len() {
            h.replace_suffix(keep, Vec::new());
        }
        h.commit_tail();
        if !items.is_empty() {
            h.head = Some(HistorySegment::push(
                h.head.take(),
                items.into_boxed_slice(),
            ));
        }
        h
    }

    fn committed_len(&self) -> usize {
        self.head.as_ref().map_or(0, |s| s.len)
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&ResponseItem> {
        let committed = self.committed_len();
        if index >= committed {
            return self.tail.get(index - committed);
        }
        let mut cur = self.head.as_deref();
        while let Some(seg) = cur {
            let start = seg.start();
            if index >= start {
                return seg.items.get(index - start);
            }
            cur = seg.previous.as_deref();
        }
        None
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.committed_len() + self.tail.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn tail(&self) -> &[ResponseItem] {
        &self.tail
    }

    #[must_use]
    pub fn shared_tail(&self) -> Arc<Vec<ResponseItem>> {
        Arc::clone(&self.tail)
    }

    pub fn push(&mut self, item: ResponseItem) {
        Arc::make_mut(&mut self.tail).push(item);
    }

    pub fn tail_mut(&mut self) -> &mut Vec<ResponseItem> {
        Arc::make_mut(&mut self.tail)
    }

    pub fn commit_tail(&mut self) {
        if self.tail.is_empty() {
            return;
        }
        let items = match Arc::try_unwrap(std::mem::take(&mut self.tail)) {
            Ok(v) => v.into_boxed_slice(),
            Err(s) => s.as_slice().to_vec().into_boxed_slice(),
        };
        self.head = Some(HistorySegment::push(self.head.take(), items));
    }

    fn totals_before(&self, end: usize) -> HistoryTotals {
        let committed = self.committed_len();
        if end >= committed {
            let base = self
                .head
                .as_deref()
                .map(HistorySegment::totals)
                .unwrap_or_default();
            return base.add(
                &self.tail[..(end - committed).min(self.tail.len())],
                committed,
            );
        }
        let mut cur = self.head.as_deref();
        while let Some(seg) = cur {
            let start = seg.start();
            if start <= end {
                let base = seg
                    .previous
                    .as_deref()
                    .map(HistorySegment::totals)
                    .unwrap_or_default();
                return base.add(&seg.items[..end - start], start);
            }
            cur = seg.previous.as_deref();
        }
        HistoryTotals::default()
    }

    #[must_use]
    pub fn images_before(&self, end: usize) -> (usize, Option<usize>) {
        let t = self.totals_before(end);
        (t.images, t.first_image)
    }

    pub(crate) fn reasoning_tokens_before(&self, end: usize) -> u64 {
        self.totals_before(end).reasoning_tokens
    }

    pub fn replace(&mut self, items: Vec<ResponseItem>) {
        self.head = None;
        self.tail = Arc::new(items);
    }

    #[doc(hidden)]
    pub fn replace_suffix(&mut self, start: usize, replacement: Vec<ResponseItem>) {
        let start = start.min(self.len());
        let committed = self.committed_len();
        if start >= committed {
            let prefix_len = start - committed;
            let mut tail = Vec::with_capacity(prefix_len + replacement.len());
            tail.extend(self.tail[..prefix_len].iter().cloned());
            tail.extend(replacement);
            self.tail = Arc::new(tail);
            return;
        }
        let mut cur = self.head.clone();
        while let Some(seg) = cur.take() {
            let prev = seg.start();
            if start >= prev {
                self.head.clone_from(&seg.previous);
                self.tail = Arc::new(seg.items[..start - prev].to_vec());
                break;
            }
            cur.clone_from(&seg.previous);
        }
        Arc::make_mut(&mut self.tail).extend(replacement);
    }

    #[doc(hidden)]
    #[must_use]
    pub fn shared_prefix_len(&self, other: &Self) -> usize {
        let (mut l, mut r) = (self.head.as_ref(), other.head.as_ref());
        while let (Some(a), Some(b)) = (l, r) {
            if Arc::ptr_eq(a, b) {
                return a.len;
            }
            if a.len >= b.len {
                l = a.previous.as_ref();
            } else {
                r = b.previous.as_ref();
            }
        }
        0
    }

    #[must_use]
    pub fn iter(&self) -> ResponseHistoryIter<'_> {
        self.iter_from(0)
    }

    #[must_use]
    pub fn iter_from(&self, start: usize) -> ResponseHistoryIter<'_> {
        let committed = self.committed_len();
        let start = start.min(self.len());
        let remaining = self.len() - start;
        if start >= committed {
            return ResponseHistoryIter {
                slices: Vec::new().into_iter(),
                current: self.tail[start - committed..].iter(),
                remaining,
            };
        }
        let mut slices = Vec::new();
        let mut cur = self.head.as_deref();
        while let Some(seg) = cur
            && seg.len > start
        {
            let offset = start.saturating_sub(seg.start());
            slices.push(&seg.items[offset..]);
            cur = seg.previous.as_deref();
        }
        slices.reverse();
        if !self.tail.is_empty() {
            slices.push(&self.tail);
        }
        let mut slices = slices.into_iter();
        let current = slices.next().unwrap_or(&[]).iter();
        ResponseHistoryIter {
            slices,
            current,
            remaining,
        }
    }

    #[must_use]
    pub fn iter_rev(&self) -> ResponseHistoryRevIter<'_> {
        ResponseHistoryRevIter {
            tail: self.tail.iter().rev(),
            segment: self.head.as_deref(),
            segment_items: None,
            remaining: self.len(),
        }
    }

    fn plan_segments(&self, start: usize) -> (Box<[Arc<HistorySegment>]>, usize, usize) {
        let committed = self.committed_len();
        let mut segments = Vec::new();
        let mut first = 0;
        let mut cur = self.head.as_ref();
        while let Some(seg) = cur
            && seg.len > start
        {
            first = start.saturating_sub(seg.start());
            segments.push(Arc::clone(seg));
            cur = seg.previous.as_ref();
        }
        segments.reverse();
        let tail_start = start.saturating_sub(committed).min(self.tail.len());
        assert!(segments.is_empty() || tail_start == 0);
        (segments.into_boxed_slice(), first, tail_start)
    }
}

impl<'a> IntoIterator for &'a ResponseHistory {
    type Item = &'a ResponseItem;
    type IntoIter = ResponseHistoryIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub struct ResponseHistoryIter<'a> {
    slices: std::vec::IntoIter<&'a [ResponseItem]>,
    current: std::slice::Iter<'a, ResponseItem>,
    remaining: usize,
}

impl<'a> Iterator for ResponseHistoryIter<'a> {
    type Item = &'a ResponseItem;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(item) = self.current.next() {
                self.remaining -= 1;
                return Some(item);
            }
            self.current = self.slices.next()?.iter();
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for ResponseHistoryIter<'_> {}

pub struct ResponseHistoryRevIter<'a> {
    tail: std::iter::Rev<std::slice::Iter<'a, ResponseItem>>,
    segment: Option<&'a HistorySegment>,
    segment_items: Option<std::iter::Rev<std::slice::Iter<'a, ResponseItem>>>,
    remaining: usize,
}

impl<'a> Iterator for ResponseHistoryRevIter<'a> {
    type Item = &'a ResponseItem;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(item) = self.tail.next() {
            self.remaining -= 1;
            return Some(item);
        }
        loop {
            if let Some(item) = self.segment_items.as_mut().and_then(Iterator::next) {
                self.remaining -= 1;
                return Some(item);
            }
            let seg = self.segment.take()?;
            self.segment = seg.previous.as_deref();
            self.segment_items = Some(seg.items.iter().rev());
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for ResponseHistoryRevIter<'_> {}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Continuation<'a> {
    pub previous_response_id: &'a str,
    pub sent: usize,
}

#[derive(Clone, Copy)]
pub struct ResponsesInput<'a> {
    first: &'a [ResponseItem],
    second: &'a [ResponseItem],
    history: Option<&'a ResponseHistory>,
    history_start: usize,
    tail: Option<&'a ResponseItem>,
}

impl<'a> ResponsesInput<'a> {
    #[must_use]
    pub const fn new(
        first: &'a [ResponseItem],
        second: &'a [ResponseItem],
        tail: Option<&'a ResponseItem>,
    ) -> Self {
        Self {
            first,
            second,
            history: None,
            history_start: 0,
            tail,
        }
    }

    #[must_use]
    pub const fn history(
        first: &'a [ResponseItem],
        history: &'a ResponseHistory,
        tail: Option<&'a ResponseItem>,
    ) -> Self {
        Self::history_suffix(first, history, 0, tail)
    }

    #[must_use]
    pub const fn history_suffix(
        first: &'a [ResponseItem],
        history: &'a ResponseHistory,
        history_start: usize,
        tail: Option<&'a ResponseItem>,
    ) -> Self {
        Self {
            first,
            second: &[],
            history: Some(history),
            history_start,
            tail,
        }
    }

    #[must_use]
    pub fn after(self, sent: usize) -> Self {
        let first = sent.min(self.first.len());
        let second = (sent - first).min(self.second.len());
        Self {
            first: self
                .first
                .get(first..)
                .filter(|r| !r.is_empty())
                .unwrap_or(&[]),
            second: self
                .second
                .get(second..)
                .filter(|r| !r.is_empty())
                .unwrap_or(&[]),
            history: self.history,
            history_start: self.history_start + (sent - first - second),
            tail: self.tail,
        }
    }

    #[must_use]
    pub fn iter(self) -> ResponsesInputIter<'a> {
        ResponsesInputIter {
            first: self.first.iter(),
            second: self.second.iter(),
            history: self.history.map(|h| h.iter_from(self.history_start)),
            tail: self.tail.into_iter(),
        }
    }

    #[must_use]
    pub fn len(self) -> usize {
        self.first.len()
            + self.second.len()
            + self
                .history
                .map_or(0, |h| h.len().saturating_sub(self.history_start))
            + usize::from(self.tail.is_some())
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

pub struct ResponsesInputIter<'a> {
    first: std::slice::Iter<'a, ResponseItem>,
    second: std::slice::Iter<'a, ResponseItem>,
    history: Option<ResponseHistoryIter<'a>>,
    tail: std::option::IntoIter<&'a ResponseItem>,
}

impl<'a> Iterator for ResponsesInputIter<'a> {
    type Item = &'a ResponseItem;

    fn next(&mut self) -> Option<Self::Item> {
        self.first
            .next()
            .or_else(|| self.second.next())
            .or_else(|| self.history.as_mut().and_then(Iterator::next))
            .or_else(|| self.tail.next())
    }
}

impl Serialize for ResponsesInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        let plain = Rewrite::default();
        for item in self.iter() {
            seq.serialize_element(&plain.element(item))?;
        }
        seq.end()
    }
}

#[derive(Clone, Copy, Default)]
struct Rewrite {
    strip_image_detail: bool,
    custom_tools_as_functions: bool,
    reasoning_effort_updates: bool,
    top_level_tools: bool,
}

impl Rewrite {
    const fn supports(self, item: &ResponseItem) -> bool {
        (self.reasoning_effort_updates || !matches!(item, ResponseItem::ConfigurationUpdate { .. }))
            && !(self.top_level_tools && matches!(item, ResponseItem::AdditionalTools { .. }))
    }

    const fn element(self, item: &ResponseItem) -> RequestResponseItem<'_> {
        RequestResponseItem {
            item,
            rewrite: self,
        }
    }

    fn flags(self) -> usize {
        usize::from(self.strip_image_detail)
            | (usize::from(self.custom_tools_as_functions) << 1)
            | (usize::from(self.reasoning_effort_updates) << 2)
            | (usize::from(self.top_level_tools) << 3)
    }

    fn measure<'a>(
        self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Result<(u64, u64), serde_json::Error> {
        struct Measure(u64);
        impl std::io::Write for Measure {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0 += b.len() as u64;
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (mut count, mut bytes) = (0_u64, 0_u64);
        for item in items.into_iter().filter(|i| self.supports(i)) {
            let mut m = Measure(0);
            serde_json::to_writer(&mut m, &self.element(item))?;
            count += 1;
            bytes += m.0;
        }
        Ok((count, bytes))
    }
}

#[derive(Default)]
struct WireMemo(nanocode_sync::SwapOption<(Weak<HistorySegment>, usize, (u64, u64))>);

impl WireMemo {
    fn committed(
        &self,
        head: &Arc<HistorySegment>,
        rewrite: Rewrite,
    ) -> Result<(u64, u64), serde_json::Error> {
        let flags = rewrite.flags();
        let known = self
            .0
            .load_full()
            .filter(|m| m.1 == flags)
            .and_then(|m| m.0.upgrade().map(|s| (s, m.2)));
        let mut pending = Vec::new();
        let mut base = (0_u64, 0_u64);
        let mut cur = Some(head);
        while let Some(seg) = cur {
            if let Some((k, span)) = &known
                && Arc::ptr_eq(k, seg)
            {
                base = *span;
                break;
            }
            pending.push(seg);
            cur = seg.previous.as_ref();
        }
        for seg in pending.into_iter().rev() {
            let (n, b) = rewrite.measure(seg.items.iter())?;
            base = (base.0 + n, base.1 + b);
        }
        self.0
            .store(Some(Arc::new((Arc::downgrade(head), flags, base))));
        Ok(base)
    }
}

#[derive(Clone, Copy)]
struct RequestInput<'a> {
    input: ResponsesInput<'a>,
    rewrite: Rewrite,
    prefix: Option<&'a [Arc<str>]>,
}

impl RequestInput<'_> {
    fn write_input(&self, out: &mut Vec<u8>) -> Result<(), serde_json::Error> {
        let mut sep = false;
        let mut comma = |out: &mut Vec<u8>| {
            if std::mem::replace(&mut sep, true) {
                out.push(b',');
            }
        };
        match self.prefix {
            Some(prefix) => {
                for rec in prefix {
                    comma(out);
                    out.extend_from_slice(rec[1..].as_bytes());
                }
            }
            None => {
                for item in self.input.first.iter().filter(|i| self.rewrite.supports(i)) {
                    comma(out);
                    serde_json::to_writer(&mut *out, &self.rewrite.element(item))?;
                }
            }
        }
        let history = self
            .input
            .history
            .map(|h| h.iter_from(self.input.history_start));
        for item in self
            .input
            .second
            .iter()
            .chain(history.into_iter().flatten())
            .chain(self.input.tail)
            .filter(|i| self.rewrite.supports(i))
        {
            comma(out);
            serde_json::to_writer(&mut *out, &self.rewrite.element(item))?;
        }
        Ok(())
    }
}

impl Serialize for RequestInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_seq(Some(0))?.end()
    }
}

struct RequestResponseItem<'a> {
    item: &'a ResponseItem,
    rewrite: Rewrite,
}

impl RequestResponseItem<'_> {
    fn rewritten(&self) -> Option<ResponseItem> {
        let func = self
            .rewrite
            .custom_tools_as_functions
            .then(|| crate::client::transport::freeform::function_item(self.item))
            .flatten();
        let func = functions_namespace(func.as_ref().unwrap_or(self.item)).or(func);
        let src = func.as_ref().unwrap_or(self.item);
        let drop_id = src.id().is_some_and(|id| !id.is_prefixed());
        let strip_detail = self.rewrite.strip_image_detail && image_stats(src).1;
        if drop_id || strip_detail {
            let mut item = func.unwrap_or_else(|| self.item.clone());
            if drop_id {
                item.set_id(None);
            }
            if strip_detail {
                item.strip_image_details();
            }
            Some(item)
        } else {
            func
        }
    }
}

impl Serialize for RequestResponseItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.rewritten() {
            Some(item) => item.serialize(serializer),
            None => self.item.serialize(serializer),
        }
    }
}

fn functions_namespace(item: &ResponseItem) -> Option<ResponseItem> {
    let ResponseItem::AdditionalTools { id, role, tools } = item else {
        return None;
    };
    let mut description: Arc<str> = Arc::from("");
    let mut functions = Vec::new();
    let mut index = None;
    let mut rest = Vec::with_capacity(tools.len());
    for tool in tools {
        match tool {
            ToolDefinition::Function { .. } | ToolDefinition::Custom { .. } => {
                functions.push(tool.clone());
            }
            ToolDefinition::Namespace {
                name,
                description: ns_desc,
                tools: children,
            } if &**name == DEFAULT_FUNCTION_NAMESPACE => {
                if !ns_desc.trim().is_empty() {
                    description = Arc::clone(ns_desc);
                }
                functions.extend(children.iter().cloned());
            }
            _ => {
                rest.push(tool.clone());
                continue;
            }
        }
        index.get_or_insert(rest.len());
    }
    let index = index.filter(|_| !functions.is_empty())?;
    rest.insert(
        index,
        ToolDefinition::namespace(DEFAULT_FUNCTION_NAMESPACE, description, functions),
    );
    Some(ResponseItem::AdditionalTools {
        id: id.clone(),
        role: *role,
        tools: rest,
    })
}

fn image_stats(item: &ResponseItem) -> (usize, bool) {
    let (mut count, mut detail) = (0, false);
    match item {
        ResponseItem::Message { content, .. } => {
            for p in content {
                if let ContentItem::InputImage { detail: d, .. }
                | ContentItem::InputImageFile { detail: d, .. } = p
                {
                    count += 1;
                    detail |= d.is_some();
                }
            }
        }
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => {
            for p in c {
                if let FunctionOutputContent::InputImage { detail: d, .. }
                | FunctionOutputContent::InputImageFile { detail: d, .. } = p
                {
                    count += 1;
                    detail |= d.is_some();
                }
            }
        }
        _ => {}
    }
    (count, detail)
}

fn top_level_tools(
    canonical: ResponsesInput<'_>,
    custom_tools_as_functions: bool,
) -> Option<Box<RawValue>> {
    let item = canonical
        .first
        .iter()
        .chain(canonical.second)
        .find(|i| matches!(i, ResponseItem::AdditionalTools { .. }))?;
    let converted = custom_tools_as_functions
        .then(|| crate::client::transport::freeform::function_item(item))
        .flatten();
    let ResponseItem::AdditionalTools { tools, .. } = converted.as_ref().unwrap_or(item) else {
        return None;
    };
    let mut tools = serde_json::to_value(tools).ok()?;
    if tool_schemas_canonicalized() {
        for tool in tools.as_array_mut()? {
            sort_tool_parameters(tool);
        }
    }
    to_raw_value(&tools).ok()
}

#[must_use]
pub fn tool_schemas_canonicalized() -> bool {
    !mutated(Mutation::UnsortedToolSchemaKeys)
}

#[must_use]
pub fn canonicalize_json_value(value: serde_json::Value) -> serde_json::Value {
    if tool_schemas_canonicalized() {
        sorted(value)
    } else {
        value
    }
}

fn canonicalize_json_schema(schema: &JsonSchema) -> JsonSchema {
    JsonSchema::from(Arc::new(sorted(schema.as_value().clone())))
}

#[must_use]
pub fn canonicalize_tool_definition(mut tool: ToolDefinition) -> ToolDefinition {
    if !tool_schemas_canonicalized() {
        return tool;
    }
    match &mut tool {
        ToolDefinition::Function {
            parameters,
            output_schema,
            ..
        } => {
            *parameters = canonicalize_json_schema(parameters);
            if let Some(schema) = output_schema {
                *schema = canonicalize_json_schema(schema);
            }
        }
        ToolDefinition::ToolSearch { parameters, .. } => {
            *parameters = canonicalize_json_schema(parameters);
        }
        ToolDefinition::Namespace { tools, .. } => {
            *tools = std::mem::take(tools)
                .into_iter()
                .map(canonicalize_tool_definition)
                .collect();
        }
        _ => {}
    }
    tool
}

#[must_use]
pub fn canonicalize_tool_definitions(tools: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
    if tool_schemas_canonicalized() {
        tools
            .into_iter()
            .map(canonicalize_tool_definition)
            .collect()
    } else {
        tools
    }
}

fn canonicalize_strict_json_schema(
    schema: &StrictJsonSchema,
) -> Result<Box<RawValue>, serde_json::Error> {
    if !tool_schemas_canonicalized() {
        return to_raw_value(schema);
    }
    let mut value = serde_json::to_value(schema)?;
    if let Some(inner) = value.get_mut("schema") {
        *inner = sorted(inner.take());
    }
    to_raw_value(&value)
}

fn sort_tool_parameters(tool: &mut serde_json::Value) {
    if let Some(p) = tool.get_mut("parameters") {
        *p = sorted(p.take());
    }
    if let Some(nested) = tool
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    {
        for child in nested {
            sort_tool_parameters(child);
        }
    }
}

fn sorted(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            serde_json::Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sorted).collect())
        }
        other => other,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RenderTemplate {
    websocket: bool,
    model: String,
    reasoning_mode: Option<String>,
    effort: String,
    summary: Option<String>,
    lite: bool,
    store: bool,
    max_output_tokens: Option<u64>,
    prompt_cache_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<PromptCacheRetention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_cache_ttl: Option<PromptCacheTtl>,
    verbosity: Option<String>,
    format: Option<Box<RawValue>>,
    service_tier: Option<String>,
    session_id: String,
    thread_id: String,
    reasoning_effort: String,
    access_programs: Option<Box<RawValue>>,
    provider: Option<Box<RawValue>>,
    provider_options: Option<Box<RawValue>>,
    reasoning_effort_updates: bool,
    custom_tools_as_functions: bool,
    strip_image_detail: bool,
}

impl RenderTemplate {
    #[must_use]
    pub fn prompt_cache_key(&self) -> &str {
        &self.prompt_cache_key
    }

    #[must_use]
    pub const fn prompt_cache_retention(&self) -> Option<PromptCacheRetention> {
        self.prompt_cache_retention
    }

    #[must_use]
    pub const fn prompt_cache_ttl(&self) -> Option<PromptCacheTtl> {
        self.prompt_cache_ttl
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn reasoning_effort(&self) -> &str {
        &self.reasoning_effort
    }

    #[must_use]
    pub fn service_tier(&self) -> Option<&str> {
        self.service_tier.as_deref()
    }

    #[must_use]
    pub const fn reasoning_effort_updates(&self) -> bool {
        self.reasoning_effort_updates
    }

    #[must_use]
    pub const fn stores(&self) -> bool {
        self.store
    }

    pub fn resolve(
        config: &ModelConfig,
        model: Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
        profile: &RequestProfile,
    ) -> Result<Self, serde_json::Error> {
        let policy = CreatePolicy::new(
            config.responses_transport,
            model,
            thinking,
            service_tier.into(),
        );
        Self::new(config, policy, profile)
    }

    fn new(
        cfg: &ModelConfig,
        p: CreatePolicy,
        profile: &RequestProfile,
    ) -> Result<Self, serde_json::Error> {
        let ret = profile.retained_config.as_ref();
        let model = ret.map_or_else(
            || cfg.wire_model_id(p.model),
            |(pfx, _, _)| crate::client::openai::prefixed_model_id(pfx.as_deref(), p.model),
        );
        let rmode = ret.map_or(cfg.reasoning_mode, |(_, m, _)| *m);
        let gw = cfg.responses_gateway.as_deref();
        Ok(Self {
            websocket: matches!(p.transport, ResponsesTransport::WebSocket),
            model: model.as_ref().to_owned(),
            reasoning_mode: p
                .model
                .supports_reasoning_mode(rmode)
                .then(|| rmode.request_value())
                .flatten()
                .map(str::to_owned),
            effort: p.model.wire_thinking(p.thinking).request_value().to_owned(),
            summary: cfg
                .reasoning_summary
                .filter(|_| !mutated(Mutation::ReasoningSummaryDropped))
                .map(|s| s.as_str().to_owned())
                .or_else(|| {
                    p.model
                        .requests_reasoning_summary()
                        .then(|| "auto".to_owned())
                }),
            lite: p.model.uses_responses_lite(),
            store: ret.map_or(cfg.store_responses, |(_, _, s)| *s),
            max_output_tokens: cfg.max_output_tokens,
            prompt_cache_key: profile.prompt_cache_key.clone(),
            prompt_cache_retention: (!mutated(Mutation::PromptCacheRetentionDropped))
                .then(|| cfg.effective_prompt_cache_retention(p.model, &model))
                .flatten(),
            prompt_cache_ttl: (!mutated(Mutation::PromptCacheTtlDropped))
                .then(|| cfg.effective_prompt_cache_ttl(p.model, &model))
                .flatten(),
            verbosity: p.model.supports_verbosity().then(|| "low".to_owned()),
            format: cfg
                .strict_json_schema
                .as_ref()
                .map(canonicalize_strict_json_schema)
                .transpose()?,
            service_tier: p.service_tier.request_value(p.model).map(str::to_owned),
            session_id: profile.session_id.clone(),
            thread_id: profile.thread_id.clone(),
            reasoning_effort: p.thinking.as_str().to_owned(),
            access_programs: cfg
                .cyber_access_program_for(p.model)
                .map(|cyber| to_raw_value(&serde_json::json!({ "cyber": cyber })))
                .transpose()?,
            provider: gw
                .and_then(ResponsesGateway::openrouter_provider)
                .map(to_raw_value)
                .transpose()?,
            provider_options: gw
                .and_then(ResponsesGateway::vercel_provider_options)
                .map(|o| to_raw_value(&o))
                .transpose()?,
            reasoning_effort_updates: p.model.supports_reasoning_effort_updates()
                && ret.map_or(cfg.model_id_prefix.is_none(), |(pfx, _, _)| pfx.is_none()),
            custom_tools_as_functions: cfg.sends_custom_tools_as_functions(p.model),
            strip_image_detail: matches!(
                p.model,
                Model::Sol
                    | Model::Terra
                    | Model::Luna
                    | Model::Astra
                    | Model::DaybreakBlue
                    | Model::DaybreakRed
            ),
        })
    }

    pub fn render(
        &self,
        canonical: ResponsesInput<'_>,
        continuation: Option<(&str, usize)>,
        logical_turn: u64,
    ) -> Result<String, serde_json::Error> {
        let wire = WireMemo::default();
        let cont = continuation
            .filter(|_| self.store)
            .map(|(previous_response_id, sent)| Continuation {
                previous_response_id,
                sent,
            });
        ResponseCreate::from_template(
            Cow::Borrowed(self),
            canonical,
            cont,
            None,
            format!("{}:{logical_turn}", self.thread_id),
            None,
            false,
            &wire,
            None,
        )
        .encode()
    }
}

pub(crate) struct ResponseCreate<'a> {
    template: Cow<'a, RenderTemplate>,
    previous_response_id: Option<&'a str>,
    input: RequestInput<'a>,
    tools: Option<Box<RawValue>>,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    generate: Option<bool>,
    turn_id: String,
    turn_state: Option<&'a str>,
    hedge: bool,
    wire: &'a WireMemo,
}

#[derive(Serialize)]
struct PromptCacheOptionsWire {
    ttl: PromptCacheTtl,
}

#[derive(Serialize)]
struct WireCreate<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    input: &'a RequestInput<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a RawValue>,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    reasoning: ReasoningControls<'a>,
    store: bool,
    stream: bool,
    include: [&'static str; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    prompt_cache_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<PromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<PromptCacheOptionsWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<TextControls<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generate: Option<bool>,
    client_metadata: ClientMetadata<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_programs: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'a RawValue>,
    #[serde(rename = "providerOptions", skip_serializing_if = "Option::is_none")]
    provider_options: Option<&'a RawValue>,
}

impl Serialize for ResponseCreate<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let t = &*self.template;
        let text = (t.verbosity.is_some() || t.format.is_some()).then(|| TextControls {
            verbosity: t.verbosity.as_deref(),
            format: t.format.as_deref(),
        });
        let turn_metadata = serde_json::to_string(&TurnMetadata {
            session_id: &t.session_id,
            thread_id: &t.thread_id,
            turn_id: &self.turn_id,
            request_kind: if self.generate == Some(false) {
                "prewarm"
            } else {
                "turn"
            },
            model: &t.model,
            reasoning_effort: &t.reasoning_effort,
        })
        .map_err(serde::ser::Error::custom)?;
        WireCreate {
            kind: t.websocket.then_some("response.create"),
            model: &t.model,
            previous_response_id: self.previous_response_id,
            input: &self.input,
            tools: self.tools.as_deref(),
            tool_choice: self.tool_choice,
            parallel_tool_calls: self.parallel_tool_calls,
            reasoning: ReasoningControls {
                mode: t.reasoning_mode.as_deref(),
                effort: &t.effort,
                summary: t.summary.as_deref(),
                context: t.lite.then_some("all_turns"),
            },
            store: t.store,
            stream: true,
            include: ["reasoning.encrypted_content"],
            max_output_tokens: t.max_output_tokens,
            prompt_cache_key: &t.prompt_cache_key,
            prompt_cache_retention: t.prompt_cache_retention,
            prompt_cache_options: t.prompt_cache_ttl.map(|ttl| PromptCacheOptionsWire { ttl }),
            text,
            service_tier: t.service_tier.as_deref(),
            generate: self.generate,
            client_metadata: ClientMetadata {
                session_id: &t.session_id,
                thread_id: &t.thread_id,
                responses_lite: (t.websocket && t.lite).then_some("true"),
                turn_state: t.websocket.then_some(self.turn_state).flatten(),
                turn_metadata: Some(&turn_metadata),
                hedge: self.hedge.then_some("1"),
            },
            access_programs: t.access_programs.as_deref(),
            provider: t.provider.as_deref(),
            provider_options: t.provider_options.as_deref(),
        }
        .serialize(serializer)
    }
}

impl<'a> ResponseCreate<'a> {
    pub(crate) const fn responses_lite(&self) -> bool {
        match &self.template {
            Cow::Borrowed(t) => t.lite,
            Cow::Owned(t) => t.lite,
        }
    }

    pub(crate) fn plan(&self) -> Result<Option<RequestPlan>, serde_json::Error> {
        let frame = serde_json::to_vec(self)?;
        let at = input_at(&frame)?;
        RequestPlan::new(&frame, at, &self.input, self.wire)
    }

    pub(crate) fn encode(&self) -> Result<String, serde_json::Error> {
        if let Some(plan) = self.plan()? {
            return plan.materialize();
        }
        let frame = serde_json::to_vec(self)?;
        let at = input_at(&frame)?;
        let mut json = Vec::with_capacity(frame.len());
        json.extend_from_slice(&frame[..at]);
        self.input.write_input(&mut json)?;
        json.extend_from_slice(&frame[at..]);
        utf8_json(json)
    }

    pub(crate) fn warmup(
        config: &'a ModelConfig,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        profile: &'a RequestProfile,
        turn_state: Option<&'a str>,
    ) -> Result<Self, serde_json::Error> {
        let policy = CreatePolicy::new(config.responses_transport, model, thinking, service_tier);
        Ok(Self::from_template(
            Cow::Owned(RenderTemplate::new(config, policy, profile)?),
            ResponsesInput::new(profile.prefix(), &[], None),
            None,
            Some(false),
            profile.turn_id(),
            turn_state,
            policy.hedge,
            &profile.wire,
            Some(profile),
        ))
    }

    pub(crate) fn render(
        config: &'a ModelConfig,
        policy: CreatePolicy,
        canonical: ResponsesInput<'a>,
        continuation: Option<Continuation<'a>>,
        profile: &'a RequestProfile,
        turn_state: Option<&'a str>,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::from_template(
            Cow::Owned(RenderTemplate::new(config, policy, profile)?),
            canonical,
            continuation,
            None,
            profile.turn_id(),
            turn_state,
            policy.hedge,
            &profile.wire,
            Some(profile),
        ))
    }

    pub(crate) const fn with_tool_choice_none(mut self) -> Self {
        self.tool_choice = "none";
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn from_template(
        template: Cow<'a, RenderTemplate>,
        canonical: ResponsesInput<'a>,
        continuation: Option<Continuation<'a>>,
        generate: Option<bool>,
        turn_id: String,
        turn_state: Option<&'a str>,
        hedge: bool,
        wire: &'a WireMemo,
        profile: Option<&'a RequestProfile>,
    ) -> Self {
        let (input, previous_response_id) = match continuation {
            Some(c) => (canonical.after(c.sent), Some(c.previous_response_id)),
            None => (canonical, None),
        };
        let rewrite = Rewrite {
            strip_image_detail: template.strip_image_detail,
            custom_tools_as_functions: template.custom_tools_as_functions,
            reasoning_effort_updates: template.reasoning_effort_updates,
            top_level_tools: !template.lite,
        };
        let mut req_input = RequestInput {
            input,
            rewrite,
            prefix: None,
        };
        req_input.prefix = profile.and_then(|p| p.encoded_prefix(&req_input));
        let tools = rewrite
            .top_level_tools
            .then(|| top_level_tools(canonical, rewrite.custom_tools_as_functions))
            .flatten();
        let parallel_tool_calls = !template.lite;
        Self {
            template,
            previous_response_id,
            input: req_input,
            tools,
            tool_choice: "auto",
            parallel_tool_calls,
            generate,
            turn_id,
            turn_state,
            hedge,
            wire,
        }
    }
}

fn input_at(frame: &[u8]) -> Result<usize, serde_json::Error> {
    const INPUT: &[u8] = b"\"input\":[";
    memchr::memmem::find(frame, INPUT)
        .map(|at| at + INPUT.len())
        .ok_or_else(|| {
            <serde_json::Error as serde::ser::Error>::custom("a Responses request has no input")
        })
}

fn utf8_json(bytes: Vec<u8>) -> Result<String, serde_json::Error> {
    String::from_utf8(bytes).map_err(<serde_json::Error as serde::ser::Error>::custom)
}

pub(crate) struct RequestPlan {
    head: Box<[u8]>,
    tail: Box<[u8]>,
    rewrite: Rewrite,
    records: Box<[Arc<str>]>,
    segments: Box<[Arc<HistorySegment>]>,
    seg_start: usize,
    hist_tail: Option<(Arc<Vec<ResponseItem>>, usize)>,
    trailing: Option<ResponseItem>,
    input_len: u64,
}

impl RequestPlan {
    fn new(
        frame: &[u8],
        at: usize,
        input: &RequestInput<'_>,
        memo: &WireMemo,
    ) -> Result<Option<Self>, serde_json::Error> {
        let rewrite = input.rewrite;
        let records: Box<[Arc<str>]> = match input.prefix {
            Some(records) => records.into(),
            None if input.input.first.is_empty() => Box::default(),
            None => return Ok(None),
        };
        if !input.input.second.is_empty() {
            return Ok(None);
        }
        let (mut items, mut bytes) = (0_u64, 0_u64);
        for rec in &records {
            assert!(rec.starts_with('='));
            items += 1;
            bytes += rec.len() as u64 - 1;
        }
        let (segments, seg_start, hist_tail) = match input.input.history {
            Some(h) => {
                let start = input.input.history_start.min(h.len());
                let (segs, first, tail_start) = h.plan_segments(start);
                let (n, b) = if let (0, Some(head)) = (start, h.head.as_ref()) {
                    let (cn, cb) = memo.committed(head, rewrite)?;
                    let (tn, tb) = rewrite.measure(h.tail.iter())?;
                    (cn + tn, cb + tb)
                } else {
                    rewrite.measure(h.iter_from(start))?
                };
                items += n;
                bytes += b;
                (segs, first, Some((Arc::clone(&h.tail), tail_start)))
            }
            None => (Box::default(), 0, None),
        };
        let trailing = input.input.tail.filter(|i| rewrite.supports(i)).cloned();
        let (tn, tb) = rewrite.measure(trailing.iter())?;
        items += tn;
        bytes += tb;
        let (head, tail) = frame.split_at(at);
        assert!(head.ends_with(b"[") && tail.starts_with(b"]"));
        Ok(Some(Self {
            head: head.into(),
            tail: tail.into(),
            rewrite,
            records,
            segments,
            seg_start,
            hist_tail,
            trailing,
            input_len: bytes + items.saturating_sub(1),
        }))
    }

    fn item_slice(&self, chunk: usize) -> Option<&[ResponseItem]> {
        if let Some(seg) = self.segments.get(chunk) {
            Some(
                seg.items
                    .get(if chunk == 0 { self.seg_start } else { 0 }..)
                    .unwrap_or_default(),
            )
        } else if chunk == self.segments.len() {
            Some(
                self.hist_tail
                    .as_ref()
                    .and_then(|(t, s)| t.get(*s..))
                    .unwrap_or_default(),
            )
        } else if chunk == self.segments.len() + 1 {
            Some(self.trailing.as_slice())
        } else {
            None
        }
    }

    pub(crate) fn length(&self) -> u64 {
        self.head.len() as u64 + self.input_len + self.tail.len() as u64
    }

    pub(crate) fn head(&self) -> &[u8] {
        &self.head
    }

    pub(crate) fn materialize(&self) -> Result<String, serde_json::Error> {
        let len = self.length();
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or_default());
        let mut cursor = Cursor::default();
        while cursor.step(self, &mut out)? {}
        assert_eq!(out.len() as u64, len);
        assert_eq!(cursor.written, len);
        utf8_json(out)
    }

    pub(crate) fn chunks(self: &Arc<Self>) -> Chunks {
        Chunks {
            plan: Arc::clone(self),
            cursor: Cursor::default(),
        }
    }

    pub(crate) fn input_json(&self) -> Result<String, serde_json::Error> {
        let len = self.input_len + 2;
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or_default());
        out.push(b'[');
        let mut cursor = Cursor {
            stage: Stage::Record(0),
            ..Cursor::default()
        };
        while cursor.stage != Stage::Tail {
            cursor.write_next(self, &mut out)?;
        }
        out.push(b']');
        assert_eq!(out.len() as u64, len);
        utf8_json(out)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Head,
    Record(usize),
    Item(usize, usize),
    Tail,
    Done,
}

#[derive(Default)]
struct Cursor {
    stage: Stage,
    separate: bool,
    written: u64,
}

impl Cursor {
    fn step(&mut self, plan: &RequestPlan, out: &mut Vec<u8>) -> Result<bool, serde_json::Error> {
        let start = out.len();
        let more = self.write_next(plan, out)?;
        self.written += (out.len() - start) as u64;
        assert!(self.written <= plan.length());
        Ok(more)
    }

    fn write_next(
        &mut self,
        plan: &RequestPlan,
        out: &mut Vec<u8>,
    ) -> Result<bool, serde_json::Error> {
        loop {
            match self.stage {
                Stage::Head => {
                    out.extend_from_slice(&plan.head);
                    self.stage = Stage::Record(0);
                    return Ok(true);
                }
                Stage::Record(i) => {
                    let Some(rec) = plan.records.get(i) else {
                        self.stage = Stage::Item(0, 0);
                        continue;
                    };
                    self.stage = Stage::Record(i + 1);
                    if std::mem::replace(&mut self.separate, true) {
                        out.push(b',');
                    }
                    out.extend_from_slice(rec.get(1..).unwrap_or_default().as_bytes());
                    return Ok(true);
                }
                Stage::Item(chunk, index) => {
                    let Some(part) = plan.item_slice(chunk) else {
                        self.stage = Stage::Tail;
                        continue;
                    };
                    let Some(item) = part.get(index) else {
                        self.stage = Stage::Item(chunk + 1, 0);
                        continue;
                    };
                    self.stage = Stage::Item(chunk, index + 1);
                    if plan.rewrite.supports(item) {
                        if std::mem::replace(&mut self.separate, true) {
                            out.push(b',');
                        }
                        serde_json::to_writer(&mut *out, &plan.rewrite.element(item))?;
                        return Ok(true);
                    }
                }
                Stage::Tail => {
                    out.extend_from_slice(&plan.tail);
                    self.stage = Stage::Done;
                    return Ok(true);
                }
                Stage::Done => return Ok(false),
            }
        }
    }
}

pub(crate) struct Chunks {
    plan: Arc<RequestPlan>,
    cursor: Cursor,
}

impl Iterator for Chunks {
    type Item = Result<Bytes, serde_json::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut out = Vec::new();
        loop {
            match self.cursor.step(&self.plan, &mut out) {
                Ok(true) if out.is_empty() => {}
                Ok(true) => return Some(Ok(Bytes::from(out))),
                Ok(false) => {
                    assert_eq!(self.cursor.written, self.plan.length());
                    return None;
                }
                Err(error) => {
                    self.cursor.stage = Stage::Done;
                    return Some(Err(error));
                }
            }
        }
    }
}

pub(crate) struct PlanSource(pub(crate) Arc<RequestPlan>);

impl BodySource for PlanSource {
    fn length(&self) -> u64 {
        self.0.length()
    }

    fn open(&self) -> BodyChunks {
        Box::pin(nanocode_sync::stream::iter(self.0.chunks().map(|chunk| {
            chunk.map_err(|e| {
                nanocode_http::layer::Error::new(format!("encode a Responses request: {e}"))
            })
        })))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CreatePolicy {
    transport: ResponsesTransport,
    model: Model,
    thinking: Thinking,
    service_tier: ServiceTier,
    hedge: bool,
}

impl CreatePolicy {
    pub(crate) const fn new(
        transport: ResponsesTransport,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
    ) -> Self {
        Self {
            transport,
            model,
            thinking,
            service_tier,
            hedge: false,
        }
    }

    pub(crate) const fn hedged(mut self) -> Self {
        self.hedge = true;
        self
    }
}

#[derive(Clone, Copy, Serialize)]
struct ReasoningControls<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
    effort: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'static str>,
}

#[derive(Clone, Copy, Serialize)]
struct TextControls<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'a RawValue>,
}

#[derive(Clone, Serialize)]
struct ClientMetadata<'a> {
    session_id: &'a str,
    thread_id: &'a str,
    #[serde(rename = "ws_request_header_x_openai_internal_codex_responses_lite")]
    #[serde(skip_serializing_if = "Option::is_none")]
    responses_lite: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "x-codex-turn-state")]
    turn_state: Option<&'a str>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "x-codex-turn-metadata"
    )]
    turn_metadata: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "x-nanocode-hedge")]
    hedge: Option<&'static str>,
}

#[derive(Clone, Serialize)]
struct TurnMetadata<'a> {
    session_id: &'a str,
    thread_id: &'a str,
    turn_id: &'a str,
    request_kind: &'static str,
    model: &'a str,
    reasoning_effort: &'a str,
}

fn render_sim_json(
    config: &ModelConfig,
    model: Model,
    canonical: ResponsesInput<'_>,
    continuation: Option<Continuation<'_>>,
    profile: &RequestProfile,
    tool_choice_none: bool,
) -> Result<serde_json::Value, serde_json::Error> {
    let policy = CreatePolicy::new(
        ResponsesTransport::Https,
        model,
        Thinking::Medium,
        ServiceTier::default(),
    );
    let mut c = ResponseCreate::render(config, policy, canonical, continuation, profile, None)?;
    if tool_choice_none {
        c = c.with_tool_choice_none();
    }
    serde_json::from_str(&c.encode()?)
}

#[doc(hidden)]
pub fn render_json_for_sim(
    config: &ModelConfig,
    model: Model,
    canonical: ResponsesInput<'_>,
    continuation: Option<Continuation<'_>>,
    profile: &RequestProfile,
) -> Result<serde_json::Value, serde_json::Error> {
    render_sim_json(config, model, canonical, continuation, profile, false)
}

#[doc(hidden)]
pub fn render_local_compaction_json_for_sim(
    config: &ModelConfig,
    model: Model,
    canonical: ResponsesInput<'_>,
    profile: &RequestProfile,
) -> Result<serde_json::Value, serde_json::Error> {
    render_sim_json(config, model, canonical, None, profile, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{__private::shared_request_prefix, client::MessageRole};
    use nanocode_types::responses::CustomToolFormat;
    use serde_json::{Value, from_str, json};

    fn render(
        model: Model,
        thinking: Thinking,
        tools: Vec<ToolDefinition>,
        text: &str,
        cont: Option<(&str, usize)>,
        turn: u64,
    ) -> (RequestProfile, String) {
        let mut cfg = ModelConfig::for_sim(model);
        cfg.thinking = thinking;
        let pfx = shared_request_prefix("cache-key", tools, "system").unwrap();
        let prof = RequestProfile::new("session-1", "cache-key", pfx);
        let tpl = RenderTemplate::resolve(&cfg, model, thinking, cfg.service_tier, &prof).unwrap();
        let user = [ResponseItem::message(
            MessageRole::User,
            [ContentItem::input_text(text)],
        )];
        let body = tpl
            .render(ResponsesInput::new(prof.prefix(), &user, None), cont, turn)
            .unwrap();
        (prof, body)
    }

    fn parallel_calls(model: Model, tools: Vec<ToolDefinition>) -> bool {
        let th = ModelConfig::for_sim(model).thinking;
        let (prof, first) = render(model, th, tools.clone(), "hello", None, 1);
        let val = from_str::<Value>(&first).unwrap()["parallel_tool_calls"]
            .as_bool()
            .unwrap();
        let (_, cont) = render(
            model,
            th,
            tools,
            "hello",
            Some(("resp_prev", prof.prefix().len())),
            2,
        );
        assert_eq!(
            from_str::<Value>(&cont).unwrap()["parallel_tool_calls"].as_bool(),
            Some(val)
        );
        val
    }

    #[test]
    fn lite_models_always_disable_parallel_tool_calls() {
        let empty = json!({"type": "object", "properties": {}});
        let g = CustomToolFormat::grammar("lark", "start: /.+/");
        let code = vec![
            ToolDefinition::custom("exec", "run js", g.clone()),
            ToolDefinition::function("wait", "wait for cell", empty.clone()),
        ];
        let direct = vec![
            ToolDefinition::function("exec_command", "run command", empty),
            ToolDefinition::custom("apply_patch", "edit files", g),
        ];
        let cases = [
            code.clone(),
            vec![ToolDefinition::namespace(
                DEFAULT_FUNCTION_NAMESPACE,
                "",
                code,
            )],
            direct.clone(),
            vec![ToolDefinition::namespace(
                DEFAULT_FUNCTION_NAMESPACE,
                "",
                direct.clone(),
            )],
            Vec::new(),
        ];
        for m in [Model::Sol62, Model::Astra62, Model::Astra63] {
            for tools in &cases {
                assert!(!parallel_calls(m, tools.clone()));
            }
        }
        assert!(parallel_calls("gpt-5.4".parse().unwrap(), direct));
    }

    #[test]
    fn effort_matrix_emits_wire_parameters_for_openai_and_anthropic_models() {
        let levels = [
            (Thinking::Medium, "medium"),
            (Thinking::High, "high"),
            (Thinking::Xhigh, "xhigh"),
        ];
        for m in [Model::Astra62, Model::Sol62] {
            for (th, exp) in levels {
                assert!(m.supports_thinking(th));
                let (_, body) = render(m, th, Vec::new(), "solve the task", None, 1);
                let v: Value = from_str(&body).unwrap();
                assert_eq!(v["model"], m.as_str());
                assert_eq!(v["reasoning"]["effort"], exp);
            }
        }
        for id in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
            let m: Model = id.parse().unwrap();
            for (th, exp) in levels {
                assert!(m.supports_thinking(th));
                let (_, body) = render(m, th, Vec::new(), "solve the task", None, 1);
                assert_eq!(
                    from_str::<Value>(&body).unwrap()["reasoning"]["effort"],
                    exp
                );
                for sub in [false, true] {
                    let (aj, _, _) =
                        crate::client::transport::anthropic::translate_request(&body, sub).unwrap();
                    let v: Value = from_str(&aj).unwrap();
                    assert_eq!(v["model"], id);
                    assert_eq!(v["output_config"]["effort"], exp);
                    assert_eq!(v["thinking"]["type"], "adaptive");
                    assert_eq!(
                        v["context_management"]["edits"][0]["type"],
                        "clear_thinking_20251015"
                    );
                }
            }
        }
    }
}
